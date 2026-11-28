//! One Linux Terminal generation, its imported image, and its reusable GUI texture.

use gpui::{LinuxSurface, LinuxSurfaceTexture};
use parking_lot::Mutex;
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use vivid_gpu_share::dmabuf::{self, FrameKey, Image, Pending, Pool, vk};
use wgpu::hal::api::Vulkan;

const TIMEOUT: Duration = Duration::from_secs(5);
const BUSY: u8 = 0;
const COMPLETE: u8 = 1;
const FAILED: u8 = 2;

struct Copy {
    done: Arc<AtomicU8>,
    started: Instant,
}

struct State {
    dest: Option<Arc<Destination>>,
    pending: Option<(FrameKey, Pending, Instant)>,
    copy: Option<Copy>,
    failed: bool,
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
                .is_some_and(|copy| copy.done.load(Ordering::Acquire) != COMPLETE)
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
                    .is_some_and(|c| c.done.load(Ordering::Acquire) == BUSY)
        })
    }
    /// Whether GPUI should retry a pending import.
    pub fn needs_redraw(&self) -> bool {
        self.pending()
    }
    /// Whether this generation has a GUI texture that can be sampled.
    pub fn ready(&self) -> bool {
        self.live.load(Ordering::Acquire) && self.state.lock().dest.is_some()
    }
    /// Whether this owner needs to switch to readback.
    pub fn failed(&self) -> bool {
        let Some(mut s) = self.state.try_lock() else {
            return false;
        };
        if s.pending
            .as_ref()
            .is_some_and(|(_, _, at)| at.elapsed() >= TIMEOUT)
            || s.copy
                .as_ref()
                .is_some_and(|c| match c.done.load(Ordering::Acquire) {
                    FAILED => true,
                    BUSY => c.started.elapsed() >= TIMEOUT,
                    _ => false,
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
            return Err(io::Error::other("GUI device replaced"));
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
        let Some(image) = self.pool.try_import(&sharing, key, transfer)? else {
            return Ok(());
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
            self.fail(&mut s);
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
struct Retirement {
    work: mpsc::Sender<RetirementWork>,
    pending: Arc<AtomicUsize>,
}
impl Retirement {
    fn new(device: wgpu::Device) -> io::Result<Self> {
        let (work, rx) = mpsc::channel();
        let pending = Arc::new(AtomicUsize::new(0));
        let remaining = pending.clone();
        std::thread::Builder::new()
            .name("terminal-gpu-retire".into())
            .spawn(move || {
                loop {
                    let job = if remaining.load(Ordering::Acquire) == 0 {
                        rx.recv().ok()
                    } else {
                        // Never hold the shared wgpu device lock while waiting.
                        let _ = device.poll(wgpu::PollType::Poll);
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
    fn after_submission(&self, queue: &wgpu::Queue, retire: impl FnOnce() + Send + 'static) {
        self.pending.fetch_add(1, Ordering::Relaxed);
        let work = self.work.clone();
        // The wgpu callback can run inline on the GUI thread. Vulkan fence export
        // and native destruction always run on the retirement thread.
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

    fn copy(&self, mut image: Image<'static>, fresh: bool) -> io::Result<Copy> {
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
        let accepted = |index| {
            !matches!(
                device.poll(wgpu::PollType::Wait {
                    submission_index: Some(index),
                    timeout: Some(Duration::ZERO),
                }),
                Err(wgpu::PollError::WrongSubmissionIndex(..))
            )
        };
        let done = Arc::new(AtomicU8::new(BUSY));
        let submitted = wait_consumed && accepted(copy_index) && {
            // Stage the signal only after the copy submit returned. A concurrent
            // submit may consume the signal but is also ordered after the copy.
            let signal = image.signal_semaphore();
            native_queue.add_signal_semaphore(signal, None);
            let marker = self.queue.submit([]);
            !native_queue.remove_signal_semaphore(signal) && accepted(marker)
        };
        drop(native_queue);
        let status = done.clone();
        self.retirement.after_submission(&self.queue, move || {
            // Some Vulkan drivers wait in vkGetSemaphoreFdKHR. Export only once
            // the queue completed both the ownership barrier and signal marker.
            // SAFETY: the callback follows the exact submitted signal.
            let success = submitted
                && unsafe { image.release() }.is_ok_and(|release| release.ready().unwrap_or(false));
            drop(image);
            status.store(if success { COMPLETE } else { FAILED }, Ordering::Release);
        });
        if !submitted {
            return Err(io::Error::other("DMA-BUF copy or release failed"));
        }
        Ok(Copy {
            done,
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
