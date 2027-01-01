//! Native qualification. Run the two-device pixel test on a DMA-BUF/SYNC_FD Vulkan driver.
#![cfg(target_os = "linux")]

use ash::{Entry, vk};
use std::{
    ffi::CStr,
    io,
    time::{Duration, Instant},
};
use vivid_gpu_share::dmabuf::{
    Budget, Completion, Device, Image, Pending, Pool, required_extensions,
};

// Native tests share /proc/self/fd. Serialize them so the descriptor baseline
// covers only this fixture's logical devices.
static NATIVE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn transfer_descriptors() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .filter(|entry| {
            let target = std::fs::read_link(entry.path()).unwrap_or_default();
            let info = std::fs::read_to_string(
                std::path::Path::new("/proc/self/fdinfo").join(entry.file_name()),
            )
            .unwrap_or_default();
            target.to_string_lossy().contains("sync_file")
                || info.lines().any(|line| line.starts_with("exp_name:"))
        })
        .count()
}

struct Instance {
    instance: ash::Instance,
    _loader: Entry,
}
impl Instance {
    fn new() -> Self {
        // SAFETY: this native fixture uses the installed Vulkan loader, which is retained until drop.
        unsafe {
            let entry = Entry::load().unwrap();
            let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
            let create = vk::InstanceCreateInfo::default().application_info(&app);
            Self {
                instance: entry.create_instance(&create, None).unwrap(),
                _loader: entry,
            }
        }
    }
    /// Reports whether one waiting queue leaves the rest of the adapter working.
    ///
    /// On amdgpu other work queues up behind it, until the kernel resets the ring.
    fn can_hold(&self, physical: vk::PhysicalDevice) -> bool {
        let mut driver = vk::PhysicalDeviceDriverProperties::default();
        // SAFETY: read-only queries on a physical device enumerated by this live instance.
        // The driver's identity is core from Vulkan 1.2.
        unsafe {
            let base = self.instance.get_physical_device_properties(physical);
            if base.api_version >= vk::API_VERSION_1_2 {
                let mut query = vk::PhysicalDeviceProperties2::default().push_next(&mut driver);
                self.instance
                    .get_physical_device_properties2(physical, &mut query);
            }
        }
        driver.driver_id == vk::DriverId::NVIDIA_PROPRIETARY
    }

    fn adapter(&self, require_external: bool) -> (vk::PhysicalDevice, u32) {
        // SAFETY: read-only queries on physical devices enumerated by this live instance.
        unsafe {
            for physical in self.instance.enumerate_physical_devices().unwrap() {
                if self
                    .instance
                    .get_physical_device_properties(physical)
                    .api_version
                    < vk::API_VERSION_1_1
                {
                    continue;
                }
                let supported = self
                    .instance
                    .enumerate_device_extension_properties(physical)
                    .unwrap();
                if require_external
                    && !required_extensions(vk::API_VERSION_1_1)
                        .unwrap()
                        .iter()
                        .all(|ext| {
                            supported
                                .iter()
                                .any(|details| details.extension_name_as_c_str().unwrap() == *ext)
                        })
                {
                    continue;
                }
                let families = self
                    .instance
                    .get_physical_device_queue_family_properties(physical);
                if let Some(i) = families.iter().position(|f| {
                    f.queue_count > 0 && f.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                }) {
                    return (physical, i as u32);
                }
            }
        }
        panic!("no Vulkan adapter supports the requested terminal transfer qualification");
    }
}
impl Drop for Instance {
    fn drop(&mut self) {
        // SAFETY: logical devices borrow the instance and are destroyed before it.
        unsafe {
            self.instance.destroy_instance(None);
        }
    }
}

struct Logical<'a> {
    instance: &'a Instance,
    physical: vk::PhysicalDevice,
    family: u32,
    raw: ash::Device,
    commands: vk::CommandPool,
    enabled: &'a [&'a CStr],
}
impl<'a> Logical<'a> {
    fn new(
        instance: &'a Instance,
        physical: vk::PhysicalDevice,
        family: u32,
        enabled: &'a [&'a CStr],
    ) -> Self {
        let names = enabled.iter().map(|name| name.as_ptr()).collect::<Vec<_>>();
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&[1.0])];
        let create = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_extension_names(&names);
        // SAFETY: the fixture selected a supported queue and extension set.
        unsafe {
            let raw = instance
                .instance
                .create_device(physical, &create, None)
                .unwrap();
            let pool = vk::CommandPoolCreateInfo::default().queue_family_index(family);
            let commands = raw.create_command_pool(&pool, None).unwrap();
            Self {
                instance,
                physical,
                family,
                raw,
                commands,
                enabled,
            }
        }
    }
    fn sharing(&self) -> io::Result<Device<'_>> {
        // SAFETY: Logical owns all handles and records the actual enabled names.
        unsafe {
            Device::borrow(
                &self.instance.instance,
                self.physical,
                &self.raw,
                self.enabled,
            )
        }
    }
    fn submit(
        &self,
        wait: Option<vk::Semaphore>,
        signal: vk::Semaphore,
        record: impl FnOnce(vk::CommandBuffer),
    ) {
        drop(self.enqueue(wait, signal, record));
    }

    fn enqueue(
        &self,
        wait: Option<vk::Semaphore>,
        signal: vk::Semaphore,
        record: impl FnOnce(vk::CommandBuffer),
    ) -> Submission<'_> {
        let allocate = vk::CommandBufferAllocateInfo::default()
            .command_pool(self.commands)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: this fixture is the sole submitter to the queue and command pool.
        unsafe {
            let cmd = self.raw.allocate_command_buffers(&allocate).unwrap()[0];
            self.raw
                .begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default())
                .unwrap();
            record(cmd);
            self.raw.end_command_buffer(cmd).unwrap();
            let commands = [cmd];
            let signals = [signal];
            let mut submit = vk::SubmitInfo::default()
                .command_buffers(&commands)
                .signal_semaphores(&signals);
            if wait.is_some() {
                submit = submit
                    .wait_semaphores(wait.as_slice())
                    .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS]);
            }
            let queue = self.raw.get_device_queue(self.family, 0);
            self.raw
                .queue_submit(queue, &[submit], vk::Fence::null())
                .unwrap();
            Submission {
                raw: &self.raw,
                queue,
                pool: self.commands,
                cmd,
            }
        }
    }
}

/// Declared after all referenced resources. Unwinding retires the GPU submission
/// before those resources can be destroyed.
struct Submission<'a> {
    raw: &'a ash::Device,
    queue: vk::Queue,
    pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
}

impl Drop for Submission<'_> {
    fn drop(&mut self) {
        // SAFETY: this fixture exclusively owns the queue and command pool. A delayed
        // queue has its own independent host watchdog that releases its event on failure.
        unsafe {
            match self.raw.queue_wait_idle(self.queue) {
                Ok(()) | Err(vk::Result::ERROR_DEVICE_LOST) => {
                    self.raw.free_command_buffers(self.pool, &[self.cmd]);
                }
                Err(error) => {
                    // Retiring the image after an unknown queue state could destroy a live
                    // resource. End this qualification process if the driver cannot retire it.
                    eprintln!("Vulkan qualification queue retirement failed: {error}");
                    std::process::abort();
                }
            }
        }
    }
}

impl Drop for Logical<'_> {
    fn drop(&mut self) {
        // SAFETY: submit retires each use, and all child objects have been released.
        unsafe {
            self.raw.destroy_command_pool(self.commands, None);
            self.raw.destroy_device(None);
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan 1.1 adapter"]
fn logical_device_without_enabled_extensions_refuses_sharing() {
    let _guard = NATIVE.lock().unwrap_or_else(|error| error.into_inner());
    let instance = Instance::new();
    let (physical, family) = instance.adapter(false);
    let device = Logical::new(&instance, physical, family, &[]);
    assert_eq!(
        device.sharing().unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
}

struct Readback<'a> {
    device: &'a Logical<'a>,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
}

impl<'a> Readback<'a> {
    fn new(device: &'a Logical<'a>) -> Self {
        let info = vk::BufferCreateInfo::default()
            .size(16)
            .usage(vk::BufferUsageFlags::TRANSFER_DST);
        // SAFETY: this fixture owns a 16-byte buffer and binds supported host-coherent memory.
        unsafe {
            let buffer = device.raw.create_buffer(&info, None).unwrap();
            let req = device.raw.get_buffer_memory_requirements(buffer);
            let props = device
                .instance
                .instance
                .get_physical_device_memory_properties(device.physical);
            let flags =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let index = props
                .memory_types_as_slice()
                .iter()
                .enumerate()
                .find(|(i, t)| {
                    req.memory_type_bits & (1 << i) != 0 && t.property_flags.contains(flags)
                })
                .unwrap()
                .0;
            let alloc = vk::MemoryAllocateInfo::default()
                .memory_type_index(index as u32)
                .allocation_size(req.size);
            let memory = device.raw.allocate_memory(&alloc, None).unwrap();
            device.raw.bind_buffer_memory(buffer, memory, 0).unwrap();
            Self {
                device,
                buffer,
                memory,
            }
        }
    }

    fn pixels(&self) -> [u8; 16] {
        let mut pixels = [0; 16];
        // SAFETY: the transfer-to-host barrier and queue completion precede this coherent read.
        unsafe {
            let mapped = self
                .device
                .raw
                .map_memory(self.memory, 0, 16, vk::MemoryMapFlags::empty())
                .unwrap();
            pixels.copy_from_slice(std::slice::from_raw_parts(mapped.cast::<u8>(), 16));
            self.device.raw.unmap_memory(self.memory);
        }
        pixels
    }
}
impl Drop for Readback<'_> {
    fn drop(&mut self) {
        // SAFETY: all submissions have retired, and this object owns both handles.
        unsafe {
            self.device.raw.destroy_buffer(self.buffer, None);
            self.device.raw.free_memory(self.memory, None);
        }
    }
}

impl Logical<'_> {
    fn clear(&self, cmd: vk::CommandBuffer, image: &Image<'_>, color: [f32; 4]) {
        // SAFETY: recording on the owning queue outside a render pass, writing the entire color subresource.
        unsafe {
            image.begin_access(cmd, self.family);
            let range = vk::ImageSubresourceRange::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .level_count(1)
                .layer_count(1);
            self.raw.cmd_clear_color_image(
                cmd,
                image.raw(),
                vk::ImageLayout::GENERAL,
                &vk::ClearColorValue { float32: color },
                &[range],
            );
            image.end_access(cmd, self.family);
        }
    }

    fn publish(&self, owner: &Pool, color: [f32; 4]) -> (Image<'_>, Pending) {
        let (mut image, ticket) = owner
            .allocate(&self.sharing().unwrap(), 2, 2, vk::Format::B8G8R8A8_UNORM)
            .unwrap();
        self.submit(None, image.signal_semaphore(), |cmd| {
            self.clear(cmd, &image, color);
        });
        // SAFETY: the exact allocation's full write and release signal have completed.
        let pending = unsafe { ticket.publish(&mut image) }.unwrap();
        (image, pending)
    }
}

impl Readback<'_> {
    fn copy(&self, owner: &Pool, producer: &Image<'_>, pending: &mut Pending) -> Completion {
        let consumer_device = self.device.sharing().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut received = loop {
            if let Some(frame) = owner
                .try_import(&consumer_device, producer.key(), pending)
                .unwrap()
            {
                break frame;
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        };
        self.device.submit(
            received.wait_semaphore(),
            received.signal_semaphore(),
            |cmd| {
                // SAFETY: the consumer waits on the imported signal, acquires the image
                // and copies exactly 2x2 BGRA texels before its release and host read.
                unsafe {
                    received.begin_access(cmd, self.device.family);
                    let region = vk::BufferImageCopy::default()
                        .image_subresource(
                            vk::ImageSubresourceLayers::default()
                                .aspect_mask(vk::ImageAspectFlags::COLOR)
                                .layer_count(1),
                        )
                        .image_extent(vk::Extent3D {
                            width: 2,
                            height: 2,
                            depth: 1,
                        });
                    self.device.raw.cmd_copy_image_to_buffer(
                        cmd,
                        received.raw(),
                        vk::ImageLayout::GENERAL,
                        self.buffer,
                        &[region],
                    );
                    received.end_access(cmd, self.device.family);
                    let barrier = vk::MemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .dst_access_mask(vk::AccessFlags::HOST_READ);
                    self.device.raw.cmd_pipeline_barrier(
                        cmd,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::HOST,
                        vk::DependencyFlags::empty(),
                        &[barrier],
                        &[],
                        &[],
                    );
                }
            },
        );
        // SAFETY: the final read and the consumer's signal retired on its queue.
        unsafe { received.release() }.unwrap()
    }
}

#[test]
#[ignore = "requires linear DMA-BUF export/import and binary SYNC_FD on a native Vulkan GPU"]
fn two_logical_devices_transfer_exact_pixels_and_retire_release() {
    let _guard = NATIVE.lock().unwrap_or_else(|error| error.into_inner());
    let instance = Instance::new();
    let (physical, family) = instance.adapter(true);
    let producer = Logical::new(
        &instance,
        physical,
        family,
        required_extensions(vk::API_VERSION_1_1).unwrap(),
    );
    let consumer = Logical::new(
        &instance,
        physical,
        family,
        required_extensions(vk::API_VERSION_1_1).unwrap(),
    );
    let budget = Budget::new(2).unwrap();
    let pool = Pool::new(1, budget.clone()).unwrap();
    let peer = Pool::new(1, budget.clone()).unwrap();
    let readback = Readback::new(&consumer);

    let (held, mut delayed) = producer.publish(&pool, [0., 0., 1., 1.]);
    let (green, mut pending) = producer.publish(&peer, [0., 1., 0., 1.]);
    let destination = consumer.sharing().unwrap();
    // A matching extent cannot authorize another allocation's descriptor.
    assert!(
        pool.try_import(&destination, held.key(), &mut pending)
            .is_err()
    );
    assert!(
        peer.try_import(&destination, green.key(), &mut delayed)
            .is_err()
    );
    let release = readback.copy(&peer, &green, &mut pending);
    assert!(release.ready().unwrap());
    assert_eq!(readback.pixels().as_slice(), [0, 255, 0, 255].repeat(4));
    drop(green);
    assert_eq!(budget.allocated(), 2);
    drop(release);
    assert_eq!(budget.allocated(), 1);

    // The producer already signaled this image. Delay admission past its
    // five-second deadline and prove its pixels never replace the peer.
    std::thread::sleep(Duration::from_millis(5100));
    let expired = pool
        .try_import(&destination, held.key(), &mut delayed)
        .unwrap_err();
    assert_eq!(expired.kind(), io::ErrorKind::TimedOut);
    assert_eq!(readback.pixels().as_slice(), [0, 255, 0, 255].repeat(4));
    let replacement = pool.replace().unwrap();
    assert_eq!(budget.allocated(), 1); // the original Vulkan image is still alive
    drop(held);
    assert_eq!(budget.allocated(), 0);

    for (owner, color, pixel) in [
        (&replacement, [1., 0., 0., 1.], [0, 0, 255, 255]),
        (&peer, [0., 1., 1., 1.], [255, 255, 0, 255]),
    ] {
        let (image, mut pending) = producer.publish(owner, color);
        let release = readback.copy(owner, &image, &mut pending);
        assert!(release.ready().unwrap());
        assert_eq!(readback.pixels().as_slice(), pixel.repeat(4));
        drop(image);
        assert_eq!(budget.allocated(), 1);
        drop(release);
        assert_eq!(budget.allocated(), 0);
    }
}

struct HostEvent<'a> {
    raw: &'a ash::Device,
    event: vk::Event,
}

impl<'a> HostEvent<'a> {
    fn new(raw: &'a ash::Device) -> Self {
        // SAFETY: the logical device remains live through the event and all uses.
        let event = unsafe { raw.create_event(&vk::EventCreateInfo::default(), None) }.unwrap();
        Self { raw, event }
    }

    fn signal(&self) {
        // SAFETY: the watchdog is the only host writer; Vulkan allows concurrent device waits.
        unsafe { self.raw.set_event(self.event) }.unwrap();
    }
}

impl Drop for HostEvent<'_> {
    fn drop(&mut self) {
        // SAFETY: all commands referencing the event retired and the watchdog has joined.
        unsafe { self.raw.destroy_event(self.event, None) };
    }
}

#[test]
#[ignore = "requires linear DMA-BUF export/import and pending binary SYNC_FD on a native Vulkan GPU"]
fn unsignaled_producer_expires_while_another_device_delivers_pixels() {
    let _guard = NATIVE.lock().unwrap_or_else(|error| error.into_inner());
    let instance = Instance::new();
    let (physical, family) = instance.adapter(true);
    if !instance.can_hold(physical) {
        eprintln!("skipped, because a waiting producer could hang this adapter");
        return;
    }
    let extensions = required_extensions(vk::API_VERSION_1_1).unwrap();
    let slow = Logical::new(&instance, physical, family, extensions);
    let healthy = Logical::new(&instance, physical, family, extensions);
    let consumer = Logical::new(&instance, physical, family, extensions);
    let destination = consumer.sharing().unwrap();
    let readback = Readback::new(&consumer);
    let budget = Budget::new(2).unwrap();
    let owner = Pool::new(1, budget.clone()).unwrap();
    let peer = Pool::new(1, budget.clone()).unwrap();
    // Warm each queue and any driver caches before measuring native transfer descriptors.
    for producer in [&slow, &healthy] {
        let (image, mut pending) = producer.publish(&owner, [0., 0., 0., 1.]);
        assert!(readback.copy(&owner, &image, &mut pending).ready().unwrap());
    }
    let baseline = transfer_descriptors();
    let gate = HostEvent::new(&slow.raw);

    std::thread::scope(|scope| {
        let (release, receiver) = std::sync::mpsc::channel();
        let gate = &gate;
        let watchdog = scope.spawn(move || {
            let requested = receiver.recv_timeout(Duration::from_secs(15)).is_ok();
            gate.signal();
            requested
        });
        let (image, ticket) = owner
            .allocate(&slow.sharing().unwrap(), 2, 2, vk::Format::B8G8R8A8_UNORM)
            .unwrap();
        let submitted = slow.enqueue(None, image.signal_semaphore(), |cmd| {
            // SAFETY: this event starts reset. The scoped host thread will signal it.
            // No memory changes hands through the event; the transfer only needs execution order.
            unsafe {
                slow.raw.cmd_wait_events(
                    cmd,
                    &[gate.event],
                    vk::PipelineStageFlags::HOST,
                    vk::PipelineStageFlags::TRANSFER,
                    &[],
                    &[],
                    &[],
                );
            }
            slow.clear(cmd, &image, [0., 0., 1., 1.]);
        });
        assert!(
            transfer_descriptors() > baseline,
            "no exported DMA-BUF descriptor observed"
        );
        let key = image.key().clone();
        let (retire, retired) = std::sync::mpsc::channel();
        // SAFETY: the worker owns the submission guard and retires the actual queue before
        // executing the callback, even if the test unwinds after publication.
        let mut pending = unsafe {
            ticket.publish_after_completion(image, |complete| {
                scope.spawn(move || {
                    drop(submitted);
                    complete();
                    let _ = retire.send(());
                });
            })
        };
        assert!(peer.try_import(&destination, &key, &mut pending).is_err());
        assert!(
            owner
                .try_import(&destination, &key, &mut pending)
                .unwrap()
                .is_none(),
            "the producer acquire fence must still be unsignaled"
        );

        let (green, mut ready) = healthy.publish(&peer, [0., 1., 0., 1.]);
        let complete = readback.copy(&peer, &green, &mut ready);
        assert!(complete.ready().unwrap());
        assert_eq!(readback.pixels().as_slice(), [0, 255, 0, 255].repeat(4));
        drop((green, complete));
        assert_eq!(budget.allocated(), 1);
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            match owner.try_import(&destination, &key, &mut pending) {
                Ok(None) => {
                    assert!(Instant::now() < deadline, "pending producer did not expire");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) if error.kind() == io::ErrorKind::TimedOut => break,
                other => panic!("unexpected stalled producer state: {other:?}"),
            }
        }
        release.send(()).unwrap();
        assert!(
            watchdog.join().unwrap(),
            "producer required the watchdog to make progress"
        );
        retired.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(owner.try_import(&destination, &key, &mut pending).is_err());
        assert_eq!(readback.pixels().as_slice(), [0, 255, 0, 255].repeat(4));
        let replacement = owner.replace().unwrap();
        drop(key);
        assert_eq!(budget.allocated(), 0);
        let (red, mut pending) = slow.publish(&replacement, [1., 0., 0., 1.]);
        let complete = readback.copy(&replacement, &red, &mut pending);
        assert!(complete.ready().unwrap());
        assert_eq!(readback.pixels().as_slice(), [0, 0, 255, 255].repeat(4));
        drop((red, complete));
        assert_eq!(budget.allocated(), 0);
    });
    assert_eq!(
        transfer_descriptors(),
        baseline,
        "transfer descriptor survived cleanup"
    );
    eprintln!("DMA-BUF/sync-file descriptors returned to warmed baseline {baseline}");
}
