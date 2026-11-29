//! Opt-in client DMA-BUF import on a dedicated Vulkan device.
//!
//! Accepted buffers are imported once and read back per commit through the same
//! damage, poster and upload path as SHM. A commit whose DMA-BUF still has pending
//! implicit write fences is held by a compositor blocker. The display therefore
//! never reads unfinished client rendering, and other surfaces and clients keep
//! committing meanwhile. A buffer is released only after its own GPU copy retires.
//!
//! When the DRM device supports syncobj eventfds the display also advertises
//! `linux-drm-syncobj-v1`. An explicit acquire point replaces the implicit fence
//! for its commit, and the paired release point is signaled after the copy
//! retires and the buffer is released. After import-device loss the importer is
//! reopened on the same render node and buffers are re-imported from their
//! retained Wayland parameters on their next commit.

// Rust guideline compliant 2026-10-07
use super::*;
use smithay::{
    backend::{
        allocator::{Buffer as _, Format, Fourcc, Modifier, dmabuf::Dmabuf},
        drm::DrmDeviceFd,
    },
    reexports::wayland_server::{
        DisplayHandle, Resource as _,
        backend::ObjectId,
        protocol::{wl_buffer, wl_surface::WlSurface},
    },
    utils::DeviceFd,
    wayland::{
        compositor::{Blocker, BlockerState, BufferAssignment, SurfaceAttributes, with_states},
        dmabuf::{DmabufFeedbackBuilder, DmabufGlobal, DmabufState, ImportNotifier, get_dmabuf},
        drm_syncobj::{
            DrmSyncPoint, DrmSyncobjCachedState, DrmSyncobjState, supports_syncobj_eventfd,
        },
    },
};
use std::{
    collections::HashMap,
    os::fd::{AsFd as _, OwnedFd},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use vivid_gpu_share::dmabuf::client::{
    ClientBuffer, ClientFormat, ClientImage, ClientPlane, Importer, OwnedClientBuffer, Region,
    writers_done,
};

/// Imported client buffers retained by one display.
pub(super) const MAX_DMABUF_BUFFERS: usize = 16;
/// Commits held behind unsignaled client write fences on one display.
pub(super) const MAX_PENDING_ACQUIRES: usize = 8;
/// Client descriptors added to buffer params that have not created a buffer.
pub(super) const MAX_PENDING_PLANES: usize = 16;
/// Live imported explicit-sync timelines, each a kernel syncobj handle.
pub(super) const MAX_SYNCOBJ_TIMELINES: usize = 64;

fn limit(value: usize) -> std::num::NonZeroUsize {
    std::num::NonZeroUsize::new(value).expect("nonzero DMA-BUF limit")
}

pub(super) struct Dmabufs {
    pub(super) state: DmabufState,
    global: DmabufGlobal,
    pub(super) syncobj: Option<DrmSyncobjState>,
    importer: Importer,
    images: HashMap<ObjectId, ClientImage>,
    pending: Arc<AtomicUsize>,
    refusals: u64,
    scratch: Vec<u8>,
}

struct Slot(Arc<AtomicUsize>);
impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Holds one surface commit until its DMA-BUF has no pending writers.
struct Acquire {
    fd: OwnedFd,
    _slot: Slot,
}
impl Blocker for Acquire {
    fn state(&self) -> BlockerState {
        if writers_done(self.fd.as_fd()) {
            BlockerState::Released
        } else {
            BlockerState::Pending
        }
    }
}

/// Holds one surface commit until its explicit acquire point signals.
struct ExplicitAcquire {
    fd: Arc<OwnedFd>,
    _slot: Slot,
}
impl Blocker for ExplicitAcquire {
    fn state(&self) -> BlockerState {
        if writers_done(self.fd.as_fd()) {
            BlockerState::Released
        } else {
            BlockerState::Pending
        }
    }
}

/// Opens the DRM render node for `render_node` (a `dev_t`), when present.
fn drm_device(render_node: u64) -> io::Result<DrmDeviceFd> {
    let minor = rustix::fs::minor(render_node);
    let file = std::fs::File::open(format!("/dev/dri/renderD{minor}"))?;
    Ok(DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file))))
}

impl Dmabufs {
    pub(super) fn open(display: &DisplayHandle, render_node: Option<u64>) -> io::Result<Self> {
        let importer = Importer::open(render_node)?;
        let formats = importer
            .formats()
            .iter()
            .filter_map(|format| {
                Some(Format {
                    code: Fourcc::try_from(format.fourcc).ok()?,
                    modifier: Modifier::from(format.modifier),
                })
            })
            .collect::<Vec<_>>();
        let feedback = DmabufFeedbackBuilder::new(importer.render_node(), formats).build()?;
        let mut state = DmabufState::with_plane_limit(limit(MAX_PENDING_PLANES));
        let global = state.create_global_with_default_feedback::<state::State>(display, &feedback);
        // Explicit sync is advertised only when this device can arm an
        // eventfd per acquire point; otherwise clients keep implicit fences.
        let syncobj = drm_device(importer.render_node()).ok().and_then(|device| {
            supports_syncobj_eventfd(&device).then(|| {
                DrmSyncobjState::new::<state::State>(display, device)
                    .with_timeline_limit(limit(MAX_SYNCOBJ_TIMELINES))
            })
        });
        Ok(Self {
            state,
            global,
            syncobj,
            importer,
            images: HashMap::new(),
            pending: Arc::new(AtomicUsize::new(0)),
            refusals: 0,
            scratch: Vec::new(),
        })
    }

    pub(super) fn render_node(&self) -> u64 {
        self.importer.render_node()
    }

    pub(super) fn has_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire) != 0
    }

    pub(super) fn account(&self, usage: &mut ResourceUsage) {
        usage.dmabuf_buffers = self.images.len();
        usage.dmabuf_bytes = self.images.values().map(ClientImage::bytes).sum();
        usage.dmabuf_pending_acquires = self.pending.load(Ordering::Acquire);
        usage.dmabuf_refusals = self.refusals;
        usage.dmabuf_pending_planes = self.state.pending_planes(&self.global).unwrap_or(0);
        usage.syncobj_timelines = self
            .syncobj
            .as_ref()
            .map_or(0, DrmSyncobjState::live_timelines);
    }

    fn admit(&self, dmabuf: &Dmabuf) -> io::Result<ClientImage> {
        if self.images.len() >= MAX_DMABUF_BUFFERS {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "hosted DMA-BUF limit reached",
            ));
        }
        if dmabuf.num_planes() != 1 || dmabuf.y_inverted() {
            return Err(invalid("unsupported hosted DMA-BUF layout"));
        }
        let (Some(fd), Some(offset), Some(stride)) = (
            dmabuf.handles().next(),
            dmabuf.offsets().next(),
            dmabuf.strides().next(),
        ) else {
            return Err(invalid("hosted DMA-BUF has no plane"));
        };
        let size = dmabuf.size();
        let (Ok(width), Ok(height)) = (u32::try_from(size.w), u32::try_from(size.h)) else {
            return Err(invalid("invalid hosted DMA-BUF extent"));
        };
        let format = dmabuf.format();
        self.importer.import(&ClientBuffer {
            width,
            height,
            format: ClientFormat {
                fourcc: format.code as u32,
                modifier: format.modifier.into(),
            },
            plane: ClientPlane { fd, offset, stride },
        })
    }

    /// Reopens a lost import device and drops its stale images.
    ///
    /// Live timelines are moved to the replacement DRM device. Buffers are
    /// re-imported lazily from their retained parameters by [`Self::ensure`].
    fn recover(&mut self) -> io::Result<()> {
        if !self.importer.is_lost() {
            return Ok(());
        }
        // Old images own the lost device context; release them first.
        self.images.clear();
        self.importer.recover()?;
        if let Some(syncobj) = &mut self.syncobj
            && let Ok(device) = drm_device(self.importer.render_node())
        {
            syncobj.update_device(device);
        }
        Ok(())
    }

    #[cfg(feature = "gpu-share-testing")]
    pub(super) fn simulate_device_loss(&mut self) {
        self.importer.simulate_device_loss();
    }

    /// Returns this buffer's image, re-importing it after device recovery.
    fn ensure(&mut self, buffer: &wl_buffer::WlBuffer) -> io::Result<ClientImage> {
        self.recover()?;
        if let Some(image) = self.images.get(&buffer.id()) {
            return Ok(image.clone());
        }
        let dmabuf = get_dmabuf(buffer).map_err(|_| invalid("unadmitted hosted DMA-BUF"))?;
        let dmabuf = dmabuf.clone();
        let image = self.admit(&dmabuf)?;
        self.images.insert(buffer.id(), image.clone());
        Ok(image)
    }

    pub(super) fn imported(&mut self, dmabuf: &Dmabuf, notifier: ImportNotifier) {
        if self.recover().is_err() {
            self.refusals = self.refusals.saturating_add(1);
            notifier.failed();
            return;
        }
        let image = match self.admit(dmabuf) {
            Ok(image) => image,
            Err(_) => {
                self.refusals = self.refusals.saturating_add(1);
                notifier.failed();
                return;
            }
        };
        if let Ok(buffer) = notifier.successful::<state::State>() {
            self.images.insert(buffer.id(), image);
        }
    }

    pub(super) fn destroyed(&mut self, buffer: &wl_buffer::WlBuffer) {
        self.images.remove(&buffer.id());
    }

    /// Returns the imported extent of a DMA-BUF `wl_buffer`, or `None` for SHM.
    pub(super) fn size(&mut self, buffer: &wl_buffer::WlBuffer) -> Option<io::Result<[u32; 2]>> {
        get_dmabuf(buffer).ok()?;
        Some(self.ensure(buffer).map(|image| image.size()))
    }

    /// Copies `region` and passes the RGBA rows to `consume` after the GPU copy retired.
    pub(super) fn read(
        &mut self,
        buffer: &wl_buffer::WlBuffer,
        region: Region,
        consume: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        // One retry covers a copy that itself reports device loss: reopen and
        // re-import, then copy from the same client allocation again.
        for attempt in 0..2 {
            let image = self.ensure(buffer)?;
            let mut scratch = std::mem::take(&mut self.scratch);
            let result = self
                .importer
                .read(&image, region, &mut scratch)
                .and_then(|()| consume(&scratch));
            self.scratch = scratch;
            match result {
                Err(_) if attempt == 0 && self.importer.is_lost() => {
                    self.recover()?;
                }
                other => return other,
            }
        }
        unreachable!("the retry returns or recovers exactly once")
    }

    /// Signals the explicit release point paired with this surface's commit.
    ///
    /// The point is taken so neither the next merge nor surface destruction
    /// signals it a second time.
    pub(super) fn signal_release(&self, surface: &WlSurface) {
        if let Some(release) = self.take_release(surface) {
            let _ = release.signal();
        }
    }

    /// Takes the explicit release point of the surface's applied commit.
    pub(super) fn take_release(&self, surface: &WlSurface) -> Option<DrmSyncPoint> {
        with_states(surface, |states| {
            let mut cached = states.cached_state.get::<DrmSyncobjCachedState>();
            cached.current().release_point.take()
        })
    }

    /// Duplicates an admitted buffer's description for another device.
    pub(super) fn owned(
        &mut self,
        buffer: &wl_buffer::WlBuffer,
    ) -> io::Result<Arc<OwnedClientBuffer>> {
        let dmabuf = get_dmabuf(buffer).map_err(|_| invalid("unadmitted hosted DMA-BUF"))?;
        let (Some(fd), Some(offset), Some(stride)) = (
            dmabuf.handles().next(),
            dmabuf.offsets().next(),
            dmabuf.strides().next(),
        ) else {
            return Err(invalid("hosted DMA-BUF has no plane"));
        };
        let size = dmabuf.size();
        let format = dmabuf.format();
        OwnedClientBuffer::new(&ClientBuffer {
            width: u32::try_from(size.w).map_err(|_| invalid("invalid hosted DMA-BUF extent"))?,
            height: u32::try_from(size.h).map_err(|_| invalid("invalid hosted DMA-BUF extent"))?,
            format: ClientFormat {
                fourcc: format.code as u32,
                modifier: format.modifier.into(),
            },
            plane: ClientPlane { fd, offset, stride },
        })
        .map(Arc::new)
    }

    /// Claims one pending-acquire slot, or posts the limit error.
    fn claim(&self, surface: &WlSurface) -> Option<Slot> {
        // Claims and releases both run on the dispatch thread; the exchange keeps
        // the bound exact regardless.
        let count = self.pending.load(Ordering::Acquire);
        let claimed = count < MAX_PENDING_ACQUIRES
            && self
                .pending
                .compare_exchange(count, count + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok();
        if claimed {
            Some(Slot(self.pending.clone()))
        } else {
            surface.post_error(0u32, "hosted DMA-BUF acquire limit exceeded");
            None
        }
    }

    /// Defers a commit whose newly attached DMA-BUF still has pending writers.
    pub(super) fn block_commit(&self, surface: &WlSurface) {
        // An explicit acquire point is authoritative for its commit and
        // replaces the buffer's implicit write fence.
        let explicit = with_states(surface, |states| {
            let mut cached = states.cached_state.get::<DrmSyncobjCachedState>();
            cached.pending().acquire_point.clone()
        });
        if let Some(acquire) = explicit {
            let Ok(fd) = acquire.eventfd() else {
                return;
            };
            if writers_done(fd.as_fd()) {
                return;
            }
            let Some(slot) = self.claim(surface) else {
                return;
            };
            smithay::wayland::compositor::add_blocker(surface, ExplicitAcquire { fd, _slot: slot });
            return;
        }
        let fd = with_states(surface, |states| {
            let mut cached = states.cached_state.get::<SurfaceAttributes>();
            match cached.pending().buffer.as_ref() {
                Some(BufferAssignment::NewBuffer(buffer)) => get_dmabuf(buffer)
                    .ok()
                    .and_then(|dmabuf| dmabuf.handles().next()?.try_clone_to_owned().ok()),
                _ => None,
            }
        });
        let Some(fd) = fd else {
            return;
        };
        if writers_done(fd.as_fd()) {
            return;
        }
        let Some(slot) = self.claim(surface) else {
            return;
        };
        smithay::wayland::compositor::add_blocker(surface, Acquire { fd, _slot: slot });
    }
}
