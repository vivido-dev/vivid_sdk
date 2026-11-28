//! Opt-in client DMA-BUF import on a dedicated Vulkan device.
//!
//! Accepted buffers are imported once and read back per commit through the same
//! damage, poster and upload path as SHM. A commit whose DMA-BUF still has pending
//! implicit write fences is held by a compositor blocker. The display therefore
//! never reads unfinished client rendering, and other surfaces and clients keep
//! committing meanwhile. A buffer is released only after its own GPU copy retires.

// Rust guideline compliant 2026-10-07
use super::*;
use smithay::{
    backend::allocator::{Buffer as _, Format, Fourcc, Modifier, dmabuf::Dmabuf},
    reexports::wayland_server::{
        DisplayHandle, Resource as _,
        backend::ObjectId,
        protocol::{wl_buffer, wl_surface::WlSurface},
    },
    wayland::{
        compositor::{Blocker, BlockerState, BufferAssignment, SurfaceAttributes, with_states},
        dmabuf::{DmabufFeedbackBuilder, DmabufGlobal, DmabufState, ImportNotifier, get_dmabuf},
    },
};
use std::{
    collections::HashMap,
    os::fd::{AsFd as _, OwnedFd},
    sync::atomic::{AtomicUsize, Ordering},
};
use vivid_gpu_share::dmabuf::client::{
    ClientBuffer, ClientFormat, ClientImage, ClientPlane, Importer, Region, writers_done,
};

/// Imported client buffers retained by one display.
pub(super) const MAX_DMABUF_BUFFERS: usize = 16;
/// Commits held behind unsignaled client write fences on one display.
pub(super) const MAX_PENDING_ACQUIRES: usize = 8;

pub(super) struct Dmabufs {
    pub(super) state: DmabufState,
    _global: DmabufGlobal,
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
        let mut state = DmabufState::new();
        let global = state.create_global_with_default_feedback::<state::State>(display, &feedback);
        Ok(Self {
            state,
            _global: global,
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

    pub(super) fn imported(&mut self, dmabuf: &Dmabuf, notifier: ImportNotifier) {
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
    pub(super) fn size(&self, buffer: &wl_buffer::WlBuffer) -> Option<io::Result<[u32; 2]>> {
        get_dmabuf(buffer).ok()?;
        Some(
            self.images
                .get(&buffer.id())
                .map(ClientImage::size)
                .ok_or_else(|| invalid("unadmitted hosted DMA-BUF")),
        )
    }

    /// Copies `region` and passes the RGBA rows to `consume` after the GPU copy retired.
    pub(super) fn read(
        &mut self,
        buffer: &wl_buffer::WlBuffer,
        region: Region,
        consume: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let image = self
            .images
            .get(&buffer.id())
            .ok_or_else(|| invalid("unadmitted hosted DMA-BUF"))?
            .clone();
        let mut scratch = std::mem::take(&mut self.scratch);
        let result = self
            .importer
            .read(&image, region, &mut scratch)
            .and_then(|()| consume(&scratch));
        self.scratch = scratch;
        result
    }

    /// Defers a commit whose newly attached DMA-BUF still has pending writers.
    pub(super) fn block_commit(&self, surface: &WlSurface) {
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
        // Claims and releases both run on the dispatch thread; the exchange keeps
        // the bound exact regardless.
        let count = self.pending.load(Ordering::Acquire);
        let claimed = count < MAX_PENDING_ACQUIRES
            && self
                .pending
                .compare_exchange(count, count + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok();
        if !claimed {
            surface.post_error(0u32, "hosted DMA-BUF acquire limit exceeded");
            return;
        }
        smithay::wayland::compositor::add_blocker(
            surface,
            Acquire {
                fd,
                _slot: Slot(self.pending.clone()),
            },
        );
    }
}
