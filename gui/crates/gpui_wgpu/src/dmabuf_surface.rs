//! One Linux Terminal generation, its imported image, and its reusable GUI texture.

use crate::poll::{PollFailure, poll};
use gpui::{LinuxSurface, LinuxSurfaceTexture};
use parking_lot::Mutex;
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use vivid_gpu_share::dmabuf::{self, FrameKey, Image, Pending, Pool, vk};
use wgpu::hal::api::Vulkan;

const TIMEOUT: Duration = Duration::from_secs(5);

struct Copy {
    retired: Arc<AtomicBool>,
    started: Instant,
}

struct State {
    dest: Option<Arc<Destination>>,
    pending: Option<(FrameKey, Pending, Instant)>,
    copy: Option<Copy>,
    failed: bool,
    device_changed: bool,
}

/// One Linux Terminal owner and geometry generation with a reusable GUI texture.
pub struct DmabufSurface {
    pool: Pool,
    size: [u32; 2],
    live: Arc<AtomicBool>,
    state: Mutex<State>,
}

impl std::fmt::Debug for DmabufSurface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DmabufSurface")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl DmabufSurface {
    /// Creates an owner generation at a fixed physical pixel size.
    pub fn new(pool: Pool, size: [u32; 2]) -> Self {
        Self {
            pool,
            size,
            live: Arc::new(AtomicBool::new(true)),
            state: Mutex::new(State {
                dest: None,
                pending: None,
                copy: None,
                failed: false,
                device_changed: false,
            }),
        }
    }
    /// Returns the producer's allocation pool for this generation.
    pub fn pool(&self) -> &Pool {
        &self.pool
    }
    /// Offers one matching allocation without waiting on the graphics thread.
    pub fn offer(&self, key: FrameKey, transfer: Pending) -> bool {
        let Some(mut s) = self.state.try_lock() else {
            return false;
        };
        if !self.live.load(Ordering::Acquire)
            || s.failed
            || s.pending.is_some()
            || s.copy
                .as_ref()
                .is_some_and(|copy| !copy.retired.load(Ordering::Acquire))
            || !transfer.matches_image(
                &self.pool,
                &key,
                self.size[0],
                self.size[1],
                vk::Format::R8G8B8A8_UNORM,
            )
        {
            return false;
        }
        s.pending = Some((key, transfer, Instant::now()));
        true
    }
    /// Whether a transfer is waiting for import or copy completion.
    pub fn pending(&self) -> bool {
        self.state.try_lock().is_none_or(|s| {
            s.pending.is_some()
                || s.copy
                    .as_ref()
                    .is_some_and(|c| !c.retired.load(Ordering::Acquire))
        })
    }
    /// Whether GPUI should retry a pending import.
    pub fn needs_redraw(&self) -> bool {
        self.state.try_lock().is_none_or(|s| s.pending.is_some())
    }
    /// Whether this generation has a GUI texture that can be sampled.
    pub fn ready(&self) -> bool {
        self.live.load(Ordering::Acquire) && self.state.lock().dest.is_some()
    }
    /// Whether a replacement GUI device requires a fresh surface generation.
    pub fn device_changed(&self) -> bool {
        self.state.try_lock().is_some_and(|s| s.device_changed)
    }
    /// Whether this owner needs to switch to readback.
    pub fn failed(&self) -> bool {
        let Some(mut s) = self.state.try_lock() else {
            return false;
        };
        if s.pending
            .as_ref()
            .is_some_and(|(_, _, at)| at.elapsed() >= TIMEOUT)
            || s.copy.as_ref().is_some_and(|c| {
                !c.retired.load(Ordering::Acquire) && c.started.elapsed() >= TIMEOUT
            })
        {
            self.fail(&mut s);
        }
        s.failed
    }
    fn fail(&self, s: &mut State) {
        self.live.store(false, Ordering::Release);
        s.failed = true;
        s.pending = None;
        s.dest = None;
    }
    /// Ends this generation, whose textures belong to a device the GUI no longer uses.
    fn leave_device(&self, s: &mut State) {
        self.live.store(false, Ordering::Release);
        s.device_changed = true;
        s.copy = None;
        s.pending = None;
        s.dest = None;
    }
    /// Invalidates this generation, including surfaces retained by earlier scenes.
    pub fn retire(&self) {
        self.live.store(false, Ordering::Release);
        self.pool.revoke();
        let mut s = self.state.lock();
        s.pending = None;
        s.dest = None;
    }

    fn prepare(&self, s: &mut State, device: &wgpu::Device, queue: &wgpu::Queue) -> io::Result<()> {
        if s.dest
            .as_ref()
            .is_some_and(|dest| &dest.device != device || &dest.queue != queue)
        {
            self.leave_device(s);
            return Ok(());
        }
        let Some((key, transfer, offered)) = s.pending.as_mut() else {
            return Ok(());
        };
        if offered.elapsed() >= TIMEOUT {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // SAFETY: all device handles come from this live wgpu Vulkan device.
        let native = unsafe { device.as_hal::<Vulkan>() }.ok_or(io::ErrorKind::Unsupported)?;
        // A public surface may be asked to draw on a foreign queue.
        // SAFETY: compare live native device handles only.
        let gpu_queue = unsafe { queue.as_hal::<Vulkan>() }.ok_or(io::ErrorKind::Unsupported)?;
        if gpu_queue.raw_device().handle() != native.raw_device().handle() {
            return Err(io::Error::other(
                "GUI queue belongs to a different Vulkan device",
            ));
        }
        drop(gpu_queue);
        let sharing = unsafe {
            dmabuf::Device::borrow(
                native.shared_instance().raw_instance(),
                native.raw_physical_device(),
                native.raw_device(),
                native.enabled_device_extensions(),
            )
        }?;
        // Reserve room before consuming the one-shot import. A peer or an old
        // generation can still have the last texture charged to this pool.
        let charge = if s.dest.is_none() {
            match self.pool.reserve_texture() {
                Ok(charge) => Some(charge),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let image = match self.pool.try_import(&sharing, key, transfer) {
            Ok(Some(image)) => image,
            Ok(None) => return Ok(()),
            // A cancelled producer never published this frame. Its replacement
            // can still use the owner's pool, and the last good texture is valid.
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
                s.pending = None;
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        // SAFETY: the wgpu device owns this exact Vulkan logical device and its instance.
        let image = unsafe { image.retain_device(device.clone()) };
        drop(native);
        s.pending = None;
        let fresh = charge.is_some();
        if let Some(charge) = charge {
            s.dest = Some(Arc::new(Destination::new(device, queue, self, charge)?));
        }
        let dest = s.dest.as_ref().expect("GUI destination initialized");
        s.copy = Some(dest.copy(image, fresh)?);
        Ok(())
    }
}

impl LinuxSurface for DmabufSurface {
    fn texture(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Option<Arc<dyn LinuxSurfaceTexture>> {
        let mut s = self.state.lock();
        if !self.live.load(Ordering::Acquire) {
            return None;
        }
        if let Err(error) = self.prepare(&mut s, device, queue) {
            log::debug!("Terminal DMA-BUF import failed: {error}");
            // A lost device says nothing about this owner, which continues on the next one.
            if matches!(poll(device, wgpu::PollType::Poll), Err(PollFailure::Lost)) {
                self.leave_device(&mut s);
            } else {
                self.fail(&mut s);
            }
            return None;
        }
        s.dest.as_ref().map(|dest| dest.clone() as _)
    }
}

enum RetirementWork {
    Poll,
    Complete(Box<dyn FnOnce() + Send>),
}

/// The owner admits one copy at a time, then one final texture charge at drop.
/// Only those two operations can enqueue a poll and a completion here.
#[derive(Debug)]
pub(crate) struct Retirement {
    work: mpsc::Sender<RetirementWork>,
    pending: Arc<AtomicUsize>,
}
impl Retirement {
    pub(crate) fn new(device: wgpu::Device) -> io::Result<Self> {
        let (work, rx) = mpsc::channel();
        let pending = Arc::new(AtomicUsize::new(0));
        let remaining = pending.clone();
        dmabuf::spawn_worker("terminal-gpu-retire", move || {
            let mut lost = false;
            loop {
                let job = if lost || remaining.load(Ordering::Acquire) == 0 {
                    rx.recv().ok()
                } else {
                    // Never hold the shared wgpu device lock while waiting.
                    // After a loss, dropping the queue delivers what is left.
                    lost = matches!(poll(&device, wgpu::PollType::Poll), Err(PollFailure::Lost));
                    match rx.recv_timeout(Duration::from_millis(2)) {
                        Ok(work) => Some(work),
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => None,
                    }
                };
                match job {
                    Some(RetirementWork::Poll) => (),
                    Some(RetirementWork::Complete(cleanup)) => {
                        cleanup();
                        remaining.fetch_sub(1, Ordering::Release);
                    }
                    None => break,
                }
            }
        })?;
        Ok(Self { work, pending })
    }
    pub(crate) fn after_submission(
        &self,
        queue: &wgpu::Queue,
        retire: impl FnOnce() + Send + 'static,
    ) {
        self.pending.fetch_add(1, Ordering::Relaxed);
        let work = self.work.clone();
        // The wgpu callback can run inline on the GUI thread. Native destruction
        // runs on the retirement thread.
        queue.on_submitted_work_done(move || {
            let _ = work.send(RetirementWork::Complete(Box::new(retire)));
        });
        let _ = self.work.send(RetirementWork::Poll);
    }
}

#[derive(Debug)]
struct Destination {
    device: wgpu::Device,
    queue: wgpu::Queue,
    texture: wgpu::Texture,
    charge: Option<FrameKey>,
    live: Arc<AtomicBool>,
    retirement: Retirement,
}

impl Destination {
    fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface: &DmabufSurface,
        charge: FrameKey,
    ) -> io::Result<Self> {
        let [width, height] = surface.size;
        if width.max(height) > device.limits().max_texture_dimension_2d {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let retirement = Retirement::new(device.clone())?;
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("terminal-dmabuf-copy"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            dimension: wgpu::TextureDimension::D2,
            mip_level_count: 1,
            sample_count: 1,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        Ok(Self {
            device: device.clone(),
            queue: queue.clone(),
            texture,
            charge: Some(charge),
            live: surface.live.clone(),
            retirement,
        })
    }

    fn copy(&self, image: Image<'static>, fresh: bool) -> io::Result<Copy> {
        let device = &self.device;
        let mut encoder = device.create_command_encoder(&Default::default());
        if fresh {
            // A raw Vulkan write isn't tracked by wgpu's initialization logic.
            // Initialize once so a subsequent sample can't clear the populated image.
            let view = self.texture.create_view(&Default::default());
            drop(encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("terminal-dmabuf-init"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            }));
        }
        encoder.transition_resources(
            std::iter::empty(),
            std::iter::once(wgpu::TextureTransition {
                texture: &self.texture,
                selector: None,
                state: wgpu::TextureUses::COPY_DST,
            }),
        );
        let transition = encoder.finish();
        // wgpu requires a distinct command encoder for raw Vulkan recording.
        let mut encoder = device.create_command_encoder(&Default::default());
        let wait = image.wait_semaphore().ok_or(io::ErrorKind::InvalidData)?;
        // SAFETY: the destination and command buffer belong to this Vulkan device.
        // try_import validated the source's RGBA layout, extent and signaled acquire.
        // wgpu transitions the destination to TRANSFER_DST_OPTIMAL and keeps ownership.
        unsafe {
            let native = device
                .as_hal::<Vulkan>()
                .ok_or(io::ErrorKind::Unsupported)?;
            let dst = self
                .texture
                .as_hal::<Vulkan>()
                .ok_or(io::ErrorKind::Unsupported)?;
            let range = vk::ImageSubresourceLayers::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .layer_count(1);
            let region = vk::ImageCopy::default()
                .src_subresource(range)
                .dst_subresource(range)
                .extent(vk::Extent3D {
                    width: self.texture.width(),
                    height: self.texture.height(),
                    depth: 1,
                });
            encoder.as_hal_mut::<Vulkan, _, _>(|cmd| {
                let cmd = cmd.ok_or(io::ErrorKind::Unsupported)?.raw_handle();
                image.begin_access(cmd, native.queue_family_index());
                native.raw_device().cmd_copy_image(
                    cmd,
                    image.raw(),
                    vk::ImageLayout::GENERAL,
                    dst.raw_handle(),
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[region],
                );
                image.end_access(cmd, native.queue_family_index());
                io::Result::Ok(())
            })?;
        }
        let cmd = encoder.finish();
        // SAFETY: queue and logical device identity were checked before recording.
        let native_queue =
            unsafe { self.queue.as_hal::<Vulkan>() }.ok_or(io::ErrorKind::Unsupported)?;
        native_queue.add_wait_semaphore(wait, None, vk::PipelineStageFlags::ALL_COMMANDS);
        let copy_index = self.queue.submit([transition, cmd]);
        let wait_consumed = !native_queue.remove_wait_semaphore(wait);
        drop(native_queue);
        let submitted = wait_consumed
            && !matches!(
                poll(
                    device,
                    wgpu::PollType::Wait {
                        submission_index: Some(copy_index),
                        timeout: Some(Duration::ZERO),
                    }
                ),
                Err(PollFailure::Lost
                    | PollFailure::Poll(wgpu::PollError::WrongSubmissionIndex(..)))
            );
        let retired = Arc::new(AtomicBool::new(false));
        let complete = retired.clone();
        self.retirement.after_submission(&self.queue, move || {
            // Queue teardown also drains callbacks on device loss. This copy is
            // the final use of a single-use allocation; no owner will reacquire it.
            // The callback only releases resources, including on a failed device.
            drop(image);
            complete.store(true, Ordering::Release);
        });
        if !submitted {
            return Err(io::Error::other("GUI queue rejected DMA-BUF copy"));
        }
        Ok(Copy {
            retired,
            started: Instant::now(),
        })
    }
}

impl LinuxSurfaceTexture for Destination {
    fn current(&self) -> Option<&wgpu::Texture> {
        self.live.load(Ordering::Acquire).then_some(&self.texture)
    }
}

impl Drop for Destination {
    fn drop(&mut self) {
        if let Some(charge) = self.charge.take() {
            self.retirement
                .after_submission(&self.queue, move || drop(charge));
        }
    }
}

#[cfg(test)]
mod tests;
