//! One-shot Vulkan binary semaphores and nonblocking Linux sync-file admission.

use super::*;
use std::{sync::mpsc, time::Instant};

const SYNC_FD: vk::ExternalSemaphoreHandleTypeFlags = vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD;

pub(super) unsafe fn check_support(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
) -> io::Result<()> {
    let query = vk::PhysicalDeviceExternalSemaphoreInfo::default().handle_type(SYNC_FD);
    let mut properties = vk::ExternalSemaphoreProperties::default();
    // SAFETY: caller supplies a live Vulkan 1.1 instance and its physical device.
    unsafe {
        instance.get_physical_device_external_semaphore_properties(
            physical,
            &query,
            &mut properties,
        )
    };
    if !properties.external_semaphore_features.contains(
        vk::ExternalSemaphoreFeatureFlags::IMPORTABLE
            | vk::ExternalSemaphoreFeatureFlags::EXPORTABLE,
    ) || !properties.compatible_handle_types.contains(SYNC_FD)
    {
        return Err(unsupported("Vulkan SYNC_FD import/export unavailable"));
    }
    Ok(())
}

pub(super) struct Semaphores {
    api: khr::external_semaphore_fd::Device,
    pub(super) signal: vk::Semaphore,
    pub(super) wait: vk::Semaphore,
    exported: bool,
}

impl Semaphores {
    pub(super) fn new(device: &Device<'_>) -> Self {
        Self {
            api: khr::external_semaphore_fd::Device::new(device.instance, device.raw),
            signal: vk::Semaphore::null(),
            wait: vk::Semaphore::null(),
            exported: false,
        }
    }

    pub(super) fn create_signal(&mut self, device: &ash::Device) -> io::Result<()> {
        let mut export = vk::ExportSemaphoreCreateInfo::default().handle_types(SYNC_FD);
        let create = vk::SemaphoreCreateInfo::default().push_next(&mut export);
        // SAFETY: this logical device has validated binary SYNC_FD export support.
        self.signal = unsafe { device.create_semaphore(&create, None) }.map_err(vk_error)?;
        Ok(())
    }
}

// Vulkan can return -1 for a fence that has already signaled.
struct SyncFile(Option<OwnedFd>);

// linux/uapi/linux/sync_file.h. A zero fence count requests only the header.
#[repr(C)]
#[derive(Default)]
struct SyncFileInfo {
    name: [u8; 32],
    status: i32,
    flags: u32,
    num_fences: u32,
    pad: u32,
    fence_info: u64,
}

impl SyncFile {
    fn ready(&self) -> io::Result<bool> {
        let Some(fd) = &self.0 else {
            return Ok(true);
        };
        let mut query = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll reads and writes one live pollfd, with zero timeout.
        if unsafe { libc::poll(&mut query, 1, 0) } == -1 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(error)
            };
        }
        if query.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Err(io::Error::other("DMA-BUF sync file failed"));
        }
        if query.revents & libc::POLLIN == 0 {
            return Ok(false);
        }
        // Readability also occurs when a fence terminates with a device error.
        let mut info = SyncFileInfo::default();
        let request = libc::_IOWR::<SyncFileInfo>(u32::from(b'>'), 4);
        // SAFETY: request is the native SYNC_IOC_FILE_INFO with the matching C
        // header. No pointed-to array is supplied or requested.
        if unsafe { libc::ioctl(fd.as_raw_fd(), request, &mut info) } < 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(error)
            };
        }
        match info.status {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(io::Error::other("DMA-BUF fence completed with an error")),
        }
    }
}

impl Image<'_> {
    /// Returns the binary semaphore to signal after this image's final queue access.
    pub fn signal_semaphore(&self) -> vk::Semaphore {
        self.native.semaphores.signal
    }

    /// Returns the imported acquire semaphore for the consumer's first queue submission.
    pub fn wait_semaphore(&self) -> Option<vk::Semaphore> {
        (self.native.semaphores.wait != vk::Semaphore::null())
            .then_some(self.native.semaphores.wait)
    }

    unsafe fn export_signal(&mut self) -> io::Result<SyncFile> {
        if self.native.semaphores.exported {
            return Err(invalid("DMA-BUF semaphore already exported"));
        }
        let info = vk::SemaphoreGetFdInfoKHR::default()
            .semaphore(self.native.semaphores.signal)
            .handle_type(SYNC_FD);
        // SAFETY: the caller has enqueued the matching binary signal with no pending waits.
        let fd = unsafe { self.native.semaphores.api.get_semaphore_fd(&info) }.map_err(vk_error)?;
        self.native.semaphores.exported = true;
        let owned = if fd == -1 {
            None
        } else {
            // SAFETY: a successful SYNC_FD export returns -1 or a newly owned open FD.
            Some(unsafe { OwnedFd::from_raw_fd(fd) })
        };
        Ok(SyncFile(owned))
    }

    fn import_wait(&mut self, acquire: SyncFile) -> io::Result<()> {
        // SAFETY: the image owns its logical device borrow and has no prior wait semaphore.
        self.native.semaphores.wait = unsafe {
            self.native
                .device
                .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
        }
        .map_err(vk_error)?;
        let info = vk::ImportSemaphoreFdInfoKHR::default()
            .semaphore(self.native.semaphores.wait)
            .handle_type(SYNC_FD)
            .flags(vk::SemaphoreImportFlags::TEMPORARY)
            .fd(acquire.0.as_ref().map_or(-1, AsRawFd::as_raw_fd));
        // SAFETY: the private FD is a readable binary semaphore export, or -1 for
        // a signaled payload. Vulkan consumes a real FD only on successful import.
        unsafe { self.native.semaphores.api.import_semaphore_fd(&info) }.map_err(vk_error)?;
        if let Some(fd) = acquire.0 {
            let _ = fd.into_raw_fd();
        }
        Ok(())
    }

    /// Exports the consumer's release fence for nonblocking retirement.
    ///
    /// # Errors
    /// Fails for a producer image, an already exported signal, or a driver error.
    ///
    /// # Safety
    /// The consumer must submit its acquire wait, external ownership barriers, reads
    /// and final signal in order. The binary signal must be pending or complete,
    /// with no pending wait on it. Retain the image through queue completion.
    pub unsafe fn release(&mut self) -> io::Result<Completion> {
        if self.wait_semaphore().is_none() {
            return Err(invalid("release requires a consumer image"));
        }
        // SAFETY: caller establishes this signal's queue state.
        let file = unsafe { self.export_signal() }?;
        Ok(Completion {
            file,
            _key: self.native.key.clone(),
        })
    }
}

/// A consumer release fence retaining the frame's allocation charge.
pub struct Completion {
    file: SyncFile,
    _key: FrameKey,
}
impl fmt::Debug for Completion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Completion").finish_non_exhaustive()
    }
}
impl Completion {
    /// Checks the release fence without waiting on the CPU or either queue.
    ///
    /// # Errors
    /// Reports a failed fence or polling error.
    pub fn ready(&self) -> io::Result<bool> {
        self.file.ready()
    }
}

/// A submitted producer transfer awaiting admission on the consumer.
pub struct Pending(Option<(Ticket, Acquire)>);

enum Acquire {
    File(SyncFile),
    Deferred(mpsc::Receiver<io::Result<SyncFile>>),
}

impl Acquire {
    fn ready(&mut self) -> io::Result<bool> {
        match self {
            Self::File(file) => file.ready(),
            Self::Deferred(receiver) => match receiver.try_recv() {
                Ok(result) => {
                    let file = result?;
                    let ready = file.ready()?;
                    *self = Self::File(file);
                    Ok(ready)
                }
                Err(mpsc::TryRecvError::Empty) => Ok(false),
                Err(mpsc::TryRecvError::Disconnected) => Err(io::ErrorKind::BrokenPipe.into()),
            },
        }
    }
}
impl fmt::Debug for Pending {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pending").finish_non_exhaustive()
    }
}

impl Ticket {
    /// Attaches this allocation's producer signal to its single-use ticket.
    ///
    /// # Errors
    /// Rejects a different allocation, an expired ticket, or a failed export.
    ///
    /// # Safety
    /// The producer must initialize the full image, release external ownership and
    /// enqueue the producer image's signal after these commands. The signal must be
    /// pending or complete with no pending wait. Retain the image through completion.
    pub unsafe fn publish(self, producer: &mut Image<'_>) -> io::Result<Pending> {
        // SAFETY: caller establishes the matching producer signal's queue state.
        let file = unsafe { self.key.export_acquire(self.deadline, producer) }?;
        Ok(Pending(Some((self, Acquire::File(file)))))
    }

    /// Returns an immediately pollable ticket and defers driver fence export to GPU completion.
    /// Some Vulkan drivers block the exporting thread until a pending signal completes.
    /// The original deadline and allocation charge apply throughout.
    ///
    /// # Safety
    /// The scheduler must retain the callback through the image's full write, external
    /// release and signal submission. Invoke it once when the signal has completed, with
    /// no pending wait. If submission fails, drop the callback only when the native image
    /// can be destroyed safely. Before submission, cancellation can drop it immediately.
    pub unsafe fn publish_after_completion<'a>(
        self,
        mut producer: Image<'a>,
        schedule: impl FnOnce(Box<dyn FnOnce() + Send + 'a>),
    ) -> Pending {
        let (sender, receiver) = mpsc::sync_channel(1);
        let key = self.key.clone();
        let deadline = self.deadline;
        schedule(Box::new(move || {
            // SAFETY: the scheduler only invokes this after the submitted signal completes.
            let result = unsafe { key.export_acquire(deadline, &mut producer) };
            let _ = sender.send(result);
        }));
        Pending(Some((self, Acquire::Deferred(receiver))))
    }
}

impl FrameKey {
    unsafe fn export_acquire(
        &self,
        deadline: Instant,
        producer: &mut Image<'_>,
    ) -> io::Result<SyncFile> {
        if !Arc::ptr_eq(&self.0, &producer.key().0) || producer.wait_semaphore().is_some() {
            return Err(invalid("wrong producer allocation for DMA-BUF acquire"));
        }
        if !self.0.generation.load(Ordering::Acquire) {
            return Err(invalid("DMA-BUF generation revoked"));
        }
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // SAFETY: caller establishes the matching producer signal's queue state.
        unsafe { producer.export_signal() }
    }
}

impl Pending {
    /// Checks the owner, allocation and full copy geometry before admitting a frame.
    pub fn matches_image(
        &self,
        pool: &Pool,
        key: &FrameKey,
        width: u32,
        height: u32,
        format: vk::Format,
    ) -> bool {
        self.0.as_ref().is_some_and(|(ticket, _)| {
            let shape = ticket.shape;
            pool.accepts(key, &ticket.key).is_ok()
                && (shape.width, shape.height, shape.format) == (width, height, format)
        })
    }

    fn take_ready(
        &mut self,
        pool: &Pool,
        expected: &FrameKey,
        now: Instant,
    ) -> io::Result<Option<(Ticket, SyncFile)>> {
        let (ticket, file) = self
            .0
            .as_mut()
            .ok_or_else(|| invalid("DMA-BUF transfer already consumed"))?;
        pool.accepts(expected, &ticket.key)?;
        let ready = if now >= ticket.deadline {
            Err(io::ErrorKind::TimedOut.into())
        } else {
            file.ready()
        };
        match ready {
            Ok(true) => match self.0.take() {
                Some((ticket, Acquire::File(file))) => Ok(Some((ticket, file))),
                _ => unreachable!("a ready acquire holds its sync file"),
            },
            Ok(false) => Ok(None),
            Err(error) => {
                self.0.take();
                Err(error)
            }
        }
    }
}

impl Pool {
    /// Imports one ready producer image without stalling the common GUI queue.
    ///
    /// Returns `None` while the producer is pending. The returned image has a
    /// signaled acquire payload. Submit its wait and matching external ownership
    /// barrier before copying pixels. Retain it through consumer queue completion.
    ///
    /// # Errors
    /// Rejects mismatched owner, allocation, adapter or layout and retires expired
    /// or failed transfers. A wrong owner's attempt leaves the ticket available.
    pub fn try_import<'a>(
        &self,
        device: &Device<'a>,
        expected: &FrameKey,
        pending: &mut Pending,
    ) -> io::Result<Option<Image<'a>>> {
        let Some((ticket, file)) = pending.take_ready(self, expected, Instant::now())? else {
            return Ok(None);
        };
        let mut image = Pool::import_memory(device, ticket)?;
        image.import_wait(file)?;
        self.accepts(expected, image.key())?;
        Ok(Some(image))
    }
}

impl Image<'_> {
    /// Records the barrier preceding the producer write or consumer read.
    ///
    /// Transfer commands between `begin_access` and `end_access` use GENERAL layout.
    ///
    /// # Safety
    /// The command buffer must be recording outside a render pass on this image's
    /// device and specified queue family. Record one access per image. Submit the
    /// consumer's wait semaphore at ALL_COMMANDS before its acquire barrier.
    pub unsafe fn begin_access(&self, cmd: vk::CommandBuffer, family: u32) {
        let consumer = self.wait_semaphore().is_some();
        let barrier = self
            .barrier()
            .old_layout(if consumer {
                vk::ImageLayout::GENERAL
            } else {
                vk::ImageLayout::UNDEFINED
            })
            .src_queue_family_index(if consumer {
                vk::QUEUE_FAMILY_EXTERNAL
            } else {
                vk::QUEUE_FAMILY_IGNORED
            })
            .dst_queue_family_index(if consumer {
                family
            } else {
                vk::QUEUE_FAMILY_IGNORED
            })
            .dst_access_mask(if consumer {
                vk::AccessFlags::TRANSFER_READ
            } else {
                vk::AccessFlags::TRANSFER_WRITE
            });
        // SAFETY: caller establishes the command buffer and external ownership state.
        unsafe {
            self.native.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier],
            );
        }
    }

    /// Releases the image to external ownership after its last transfer command.
    ///
    /// # Safety
    /// Call on the recording command buffer and queue family of `begin_access`.
    /// Submit the image's signal semaphore after this barrier.
    pub unsafe fn end_access(&self, cmd: vk::CommandBuffer, family: u32) {
        let barrier = self
            .barrier()
            .old_layout(vk::ImageLayout::GENERAL)
            .src_queue_family_index(family)
            .dst_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
            .src_access_mask(if self.wait_semaphore().is_some() {
                vk::AccessFlags::TRANSFER_READ
            } else {
                vk::AccessFlags::TRANSFER_WRITE
            });
        // SAFETY: caller establishes the command buffer and current image ownership.
        unsafe {
            self.native.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier],
            );
        }
    }

    fn barrier(&self) -> vk::ImageMemoryBarrier<'static> {
        vk::ImageMemoryBarrier::default()
            .image(self.raw())
            .new_layout(vk::ImageLayout::GENERAL)
            .subresource_range(
                vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .level_count(1)
                    .layer_count(1),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::File, io::Write, os::unix::net::UnixStream, time::Duration};

    // No synthetic descriptor constructed here is passed to Vulkan.
    fn pending(pool: &Pool, deadline: Instant, acquire: SyncFile) -> (FrameKey, Pending) {
        let key = pool.reserve().unwrap();
        let shape = Shape::new(2, 2, vk::Format::R8G8B8A8_UNORM).unwrap();
        let ticket = Ticket {
            fd: File::open("/dev/null").unwrap().into(),
            deadline,
            key: key.clone(),
            adapter: Adapter {
                device: [1; 16],
                driver: [2; 16],
            },
            shape,
            bytes: 16,
            plane: shape
                .plane(vk::SubresourceLayout::default().row_pitch(8).size(16), 16)
                .unwrap(),
        };
        (key, Pending(Some((ticket, Acquire::File(acquire)))))
    }

    #[test]
    fn equal_size_substitution_and_late_signal_cannot_displace_a_ready_peer() {
        let budget = Budget::new(3).unwrap();
        let owner = Pool::new(2, budget.clone()).unwrap();
        let peer = Pool::new(1, budget.clone()).unwrap();
        let now = Instant::now();
        let deadline = now + Duration::from_secs(5);
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let (stale, mut delayed) = pending(&owner, deadline, SyncFile(Some(reader.into())));
        let (other, mut same_size) = pending(&owner, deadline, SyncFile(None));
        let (healthy, mut ready) = pending(&peer, deadline, SyncFile(None));
        let format = vk::Format::R8G8B8A8_UNORM;
        assert!(delayed.matches_image(&owner, &stale, 2, 2, format));
        assert!(!delayed.matches_image(&peer, &stale, 2, 2, format));
        assert!(!delayed.matches_image(&owner, &other, 2, 2, format));
        assert!(!delayed.matches_image(&owner, &stale, 3, 2, format));
        assert!(!delayed.matches_image(&owner, &stale, 2, 3, format));
        assert!(!delayed.matches_image(&owner, &stale, 2, 2, vk::Format::B8G8R8A8_UNORM));
        assert!(delayed.take_ready(&owner, &stale, now).unwrap().is_none());
        assert!(same_size.take_ready(&owner, &stale, now).is_err());
        assert!(ready.take_ready(&owner, &healthy, now).is_err());
        assert!(ready.take_ready(&peer, &healthy, now).unwrap().is_some());
        assert!(same_size.take_ready(&owner, &other, now).unwrap().is_some());
        writer.write_all(b"late").unwrap();
        assert_eq!(
            delayed
                .take_ready(&owner, &stale, deadline)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert!(delayed.take_ready(&owner, &stale, now).is_err());
        drop((healthy, stale, other));
        assert_eq!(budget.allocated(), 0);
    }

    #[test]
    #[ignore = "requires a Linux DRM render node with syncobj support"]
    fn kernel_sync_file_survives_its_drm_syncobj_and_retires_one_transfer() {
        use std::os::fd::AsFd;
        let node =
            std::env::var_os("VIVID_TEST_DRM_NODE").unwrap_or_else(|| "/dev/dri/renderD128".into());
        let drm = File::options().read(true).write(true).open(node).unwrap();
        let handle = drm_ffi::syncobj::create(drm.as_fd(), true).unwrap().handle;
        let export = drm_ffi::syncobj::handle_to_fd(drm.as_fd(), handle, true).unwrap();
        // SAFETY: a successful DRM sync-file export gives the caller a new owned FD.
        let file = SyncFile(Some(unsafe { OwnedFd::from_raw_fd(export.fd) }));
        drm_ffi::syncobj::destroy(drm.as_fd(), handle).unwrap();
        drop(drm);
        let now = Instant::now();
        let budget = Budget::new(1).unwrap();
        let owner = Pool::new(1, budget.clone()).unwrap();
        let (key, mut transfer) = pending(&owner, now + Duration::from_secs(5), file);
        assert!(transfer.take_ready(&owner, &key, now).unwrap().is_some());
        assert!(transfer.take_ready(&owner, &key, now).is_err());
        drop(key);
        assert_eq!(budget.allocated(), 0);
    }

    #[test]
    fn a_readable_non_fence_is_rejected_before_import() {
        let file = SyncFile(Some(File::open("/dev/null").unwrap().into()));
        assert!(file.ready().is_err());
        assert!(SyncFile(None).ready().unwrap());
    }
}
