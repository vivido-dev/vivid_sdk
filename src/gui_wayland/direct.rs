//! Opt-in presentation of a lone DMA-BUF root without host readback.
//!
//! When the root is the only visible surface and its buffer maps one-to-one onto
//! the canvas, the delivered [`Frame`] carries the client's buffer instead of
//! pixels. The host keeps that `wl_buffer` until a newer commit replaces it and
//! the embedder drops every delivered reference, which it does after its GPU
//! copy retires. Any other tree reads the held buffer back into the ordinary
//! poster first, so composition never sees missing pixels.

// Rust guideline compliant 2026-10-07
use super::*;
use smithay::{
    reexports::wayland_server::protocol::{wl_buffer, wl_output, wl_surface::WlSurface},
    wayland::drm_syncobj::DrmSyncPoint,
};
use std::sync::Weak;
use vivid_gpu_share::dmabuf::client::OwnedClientBuffer;

/// The root buffer presented directly, held until it is superseded.
pub(super) struct Held {
    surface: WlSurface,
    buffer: wl_buffer::WlBuffer,
    owned: Arc<OwnedClientBuffer>,
    release: Option<DrmSyncPoint>,
    scale: i32,
    transform: wl_output::Transform,
}

/// A superseded buffer released once no delivery references it.
struct Retiring {
    buffer: wl_buffer::WlBuffer,
    owned: Weak<OwnedClientBuffer>,
    release: Option<DrmSyncPoint>,
}

/// Direct-presentation state for one display.
#[derive(Default)]
pub(super) struct Direct {
    pub(super) enabled: bool,
    held: Option<Held>,
    retiring: Vec<Retiring>,
    placeholder: Option<Arc<[u8]>>,
}

impl Direct {
    /// Returns a shared zeroed poster standing in for unread client pixels.
    fn placeholder(&mut self, bytes: usize) -> Arc<[u8]> {
        match &self.placeholder {
            Some(pixels) if pixels.len() == bytes => pixels.clone(),
            _ => {
                let pixels: Arc<[u8]> = vec![0; bytes].into();
                self.placeholder = Some(pixels.clone());
                pixels
            }
        }
    }

    fn retire(&mut self, held: Held) {
        self.retiring.push(Retiring {
            buffer: held.buffer,
            owned: Arc::downgrade(&held.owned),
            release: held.release,
        });
    }

    /// Whether `surface` currently presents a held client buffer.
    pub(super) fn holds(&self, surface: &WlSurface) -> bool {
        self.held
            .as_ref()
            .is_some_and(|held| held.surface == *surface)
    }

    /// The held buffer to attach to the next delivery.
    pub(super) fn delivery(&self) -> Option<Arc<OwnedClientBuffer>> {
        self.held.as_ref().map(|held| held.owned.clone())
    }

    /// Releases superseded buffers that no delivery references any longer.
    pub(super) fn poll(&mut self) {
        self.retiring.retain(|retiring| {
            if retiring.owned.strong_count() != 0 {
                return true;
            }
            retiring.buffer.release();
            if let Some(release) = &retiring.release {
                let _ = release.signal();
            }
            false
        });
    }
}

impl state::State {
    /// Builds a placeholder poster for a root buffer that can be presented directly.
    ///
    /// Returns `None` when direct presentation is disabled, the buffer is SHM,
    /// or its mapping would need host pixels.
    pub(super) fn direct_poster(
        &mut self,
        surface: &WlSurface,
        buffer: &wl_buffer::WlBuffer,
        scale: i32,
        transform: wl_output::Transform,
    ) -> io::Result<Option<(Frame, readback::Layout, Arc<OwnedClientBuffer>)>> {
        // Composed trees keep partial readback instead of reading back in full.
        if !self.direct.enabled || !self.scene.single_layer() {
            return Ok(None);
        }
        let Some(dmabufs) = self.dmabufs.as_mut() else {
            return Ok(None);
        };
        let Some(size) = dmabufs.size(buffer) else {
            return Ok(None);
        };
        let layout = readback::Layout::from_extent(surface, size?, scale, transform.into())?;
        if !layout.mapping.can_reuse_pixels() {
            return Ok(None);
        }
        if !self.scene.replacement_fits(surface, layout.bytes()) {
            return Err(invalid("retained surface pixels exceed hosted bounds"));
        }
        let owned = dmabufs.owned(buffer)?;
        self.scene.take_poster(surface);
        let rgba = self.direct.placeholder(layout.bytes());
        let frame = Frame {
            damage: FrameDamage::Full,
            base: None,
            cursor: CursorImage::Default,
            id: 0,
            target: self.current_target(),
            width: layout.width,
            height: layout.height,
            logical_size: layout.mapping.logical,
            rgba,
            direct: None,
        };
        Ok(Some((frame, layout, owned)))
    }

    /// Holds `buffer` for direct presentation, retiring the buffer it replaces.
    pub(super) fn hold_direct(
        &mut self,
        surface: &WlSurface,
        buffer: wl_buffer::WlBuffer,
        owned: Arc<OwnedClientBuffer>,
        scale: i32,
        transform: wl_output::Transform,
    ) {
        let release = self
            .dmabufs
            .as_ref()
            .and_then(|dmabufs| dmabufs.take_release(surface));
        if let Some(previous) = self.direct.held.replace(Held {
            surface: surface.clone(),
            buffer,
            owned,
            release,
            scale,
            transform,
        }) {
            self.direct.retire(previous);
        }
    }

    /// Stops presenting `surface` directly before it is read or removed.
    ///
    /// The placeholder poster is discarded so a later readback cannot patch
    /// real pixels onto it.
    pub(super) fn leave_direct(&mut self, surface: &WlSurface) {
        if !self.direct.holds(surface) {
            return;
        }
        let held = self.direct.held.take().expect("checked held buffer");
        self.scene.take_poster(surface);
        self.direct.retire(held);
    }

    /// Reads the held buffer into the ordinary poster and stops presenting it.
    pub(super) fn materialize_direct(&mut self) -> io::Result<()> {
        let Some(held) = self.direct.held.take() else {
            return Ok(());
        };
        // Without a previous poster the readback copies the complete buffer.
        self.scene.take_poster(&held.surface);
        let read = self.read_buffer(
            &held.surface,
            &held.buffer,
            held.scale,
            held.transform,
            &[],
            false,
        );
        let surface = held.surface.clone();
        self.direct.retire(held);
        let (frame, layout) = read?;
        self.scene.update(&surface, Some(frame), Some(layout));
        self.dirty = true;
        Ok(())
    }

    /// Reads a held buffer whose client destroyed it, before its import goes.
    pub(super) fn direct_buffer_destroyed(&mut self, buffer: &wl_buffer::WlBuffer) {
        if self
            .direct
            .held
            .as_ref()
            .is_some_and(|held| held.buffer == *buffer)
            && self.materialize_direct().is_err()
        {
            self.dirty = true;
        }
    }
}
