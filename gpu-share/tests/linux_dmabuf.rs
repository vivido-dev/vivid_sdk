//! Native qualification. Run the two-device pixel test on a DMA-BUF/SYNC_FD Vulkan driver.
#![cfg(target_os = "linux")]

use ash::{Entry, vk};
use std::{
    ffi::CStr,
    io,
    time::{Duration, Instant},
};
use vivid_gpu_share::dmabuf::{Budget, Device, Pool, required_extensions};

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
        let allocate = vk::CommandBufferAllocateInfo::default()
            .command_pool(self.commands)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: this synchronous fixture is the sole user of the queue and command pool.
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
            // Only the qualification fixture waits synchronously.
            self.raw.queue_wait_idle(queue).unwrap();
            self.raw.free_command_buffers(self.commands, &[cmd]);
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

#[test]
#[ignore = "requires linear DMA-BUF export/import and binary SYNC_FD on a native Vulkan GPU"]
fn two_logical_devices_transfer_exact_pixels_and_retire_release() {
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
    for (owner, color, pixel) in [
        (&pool, [1.0, 0.0, 0.0, 1.0], [0, 0, 255, 255]),
        (&peer, [0.0, 1.0, 0.0, 1.0], [0, 255, 0, 255]),
    ] {
        let (mut image, ticket) = owner
            .allocate(
                &producer.sharing().unwrap(),
                2,
                2,
                vk::Format::B8G8R8A8_UNORM,
            )
            .unwrap();
        producer.submit(None, image.signal_semaphore(), |cmd| {
            // SAFETY: recording on the owning queue outside a render pass, writing the entire color subresource.
            unsafe {
                image.begin_access(cmd, family);
                let range = vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .level_count(1)
                    .layer_count(1);
                producer.raw.cmd_clear_color_image(
                    cmd,
                    image.raw(),
                    vk::ImageLayout::GENERAL,
                    &vk::ClearColorValue { float32: color },
                    &[range],
                );
                image.end_access(cmd, family);
            }
        });
        // SAFETY: the exact allocation's full write and release signal have completed.
        let mut pending = unsafe { ticket.publish(&mut image) }.unwrap();
        let consumer_device = consumer.sharing().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut received = loop {
            if let Some(frame) = owner
                .try_import(&consumer_device, image.key(), &mut pending)
                .unwrap()
            {
                break frame;
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        };
        consumer.submit(
            received.wait_semaphore(),
            received.signal_semaphore(),
            |cmd| {
                // SAFETY: the consumer waits on the imported signal, acquires the image
                // and copies exactly 2x2 BGRA texels before its release and host read.
                unsafe {
                    received.begin_access(cmd, family);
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
                    consumer.raw.cmd_copy_image_to_buffer(
                        cmd,
                        received.raw(),
                        vk::ImageLayout::GENERAL,
                        readback.buffer,
                        &[region],
                    );
                    received.end_access(cmd, family);
                    let barrier = vk::MemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .dst_access_mask(vk::AccessFlags::HOST_READ);
                    consumer.raw.cmd_pipeline_barrier(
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
        let release = unsafe { received.release() }.unwrap();
        assert!(release.ready().unwrap());
        assert_eq!(readback.pixels().as_slice(), pixel.repeat(4));
        drop((image, received));
        assert_eq!(budget.allocated(), 1);
        drop(release);
        assert_eq!(budget.allocated(), 0);
    }
}
