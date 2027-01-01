//! Independent client-side DMA-BUF producer for native import qualification.
//!
//! It plays the role of a Wayland client's renderer: it allocates exportable
//! images with a driver-chosen modifier, writes exact pixels and can attach a
//! held write fence to the DMA-BUF. It shares no state with [`Importer`].

use super::*;
use std::os::fd::AsFd;

/// A client-owned exportable image and its DMA-BUF parameters.
pub struct Exported {
    context: Arc<Context>,
    image: vk::Image,
    memory: vk::DeviceMemory,
    fd: OwnedFd,
    /// DRM FourCC.
    pub fourcc: u32,
    /// Driver-selected DRM modifier.
    pub modifier: u64,
    /// Plane offset.
    pub offset: u32,
    /// Plane row pitch.
    pub stride: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    initialized: std::cell::Cell<bool>,
}

impl fmt::Debug for Exported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Exported")
            .field("modifier", &self.modifier)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

impl Exported {
    /// The exported DMA-BUF.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
    /// Describes this buffer for [`Importer::import`].
    pub fn describe(&self) -> ClientBuffer<'_> {
        ClientBuffer {
            width: self.width,
            height: self.height,
            format: ClientFormat {
                fourcc: self.fourcc,
                modifier: self.modifier,
            },
            plane: ClientPlane {
                fd: self.fd(),
                offset: self.offset,
                stride: self.stride,
            },
        }
    }
}

impl Drop for Exported {
    fn drop(&mut self) {
        // SAFETY: every producer write waits for its queue before returning or in Hold::drop.
        unsafe {
            self.context.device.destroy_image(self.image, None);
            self.context.device.free_memory(self.memory, None);
        }
    }
}

/// A write whose GPU work waits for a host gate, with its fence attached to the DMA-BUF.
pub struct Hold<'a> {
    producer: &'a Producer,
    event: vk::Event,
    semaphore: vk::Semaphore,
    released: bool,
}

impl Hold<'_> {
    /// Lets the held write run and waits for it to finish.
    ///
    /// # Errors
    /// Returns native errors from the gate or queue.
    pub fn release(mut self) -> io::Result<()> {
        self.finish()
    }

    fn finish(&mut self) -> io::Result<()> {
        if self.released {
            return Ok(());
        }
        self.released = true;
        let device = &self.producer.context.device;
        // SAFETY: the event and queue belong to the producer device.
        unsafe {
            device.set_event(self.event).map_err(vk_error)?;
            device
                .queue_wait_idle(self.producer.queue)
                .map_err(vk_error)
        }
    }
}

impl Drop for Hold<'_> {
    fn drop(&mut self) {
        let _ = self.finish();
        // SAFETY: the queue is idle after finish.
        unsafe {
            self.producer.context.device.destroy_event(self.event, None);
            self.producer
                .context
                .device
                .destroy_semaphore(self.semaphore, None);
        }
    }
}

/// A client-side renderer on its own logical device.
pub struct Producer {
    context: Arc<Context>,
    physical: vk::PhysicalDevice,
    family: u32,
    queue: vk::Queue,
    pool: vk::CommandPool,
    fd: khr::external_memory_fd::Device,
    semaphores: khr::external_semaphore_fd::Device,
    external: u32,
    retained: std::cell::RefCell<Vec<(vk::Buffer, vk::DeviceMemory)>>,
}

impl Drop for Producer {
    fn drop(&mut self) {
        // SAFETY: waits for every submission before destroying its resources.
        unsafe {
            let _ = self.context.device.queue_wait_idle(self.queue);
            for (buffer, memory) in self.retained.get_mut().drain(..) {
                self.context.device.destroy_buffer(buffer, None);
                self.context.device.free_memory(memory, None);
            }
            self.context.device.destroy_command_pool(self.pool, None);
        }
    }
}

impl fmt::Debug for Producer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Producer").finish_non_exhaustive()
    }
}

// linux/dma-buf.h
#[repr(C)]
struct ImportSyncFile {
    flags: u32,
    fd: i32,
}
const DMA_BUF_SYNC_WRITE: u32 = 2;

impl Producer {
    /// Opens a producer on the adapter with `render_node`.
    ///
    /// # Errors
    /// Returns `Unsupported` without a matching export-capable adapter.
    pub fn open(render_node: u64) -> io::Result<Self> {
        keep_drivers_loaded();
        // SAFETY: the loader is retained by the context.
        let entry = unsafe { ash::Entry::load() }.map_err(|_| unsupported("Vulkan unavailable"))?;
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
        let create = vk::InstanceCreateInfo::default().application_info(&app);
        // SAFETY: valid creation info.
        let instance = unsafe { entry.create_instance(&create, None) }.map_err(vk_error)?;
        // SAFETY: the instance is live and destroyed on failure.
        let selected = unsafe { Importer::select(&instance, Some(render_node)) };
        let (physical, family, _, api, foreign) = match selected {
            Ok(selected) => selected,
            Err(error) => {
                // SAFETY: no child objects.
                unsafe { instance.destroy_instance(None) };
                return Err(error);
            }
        };
        let mut names = required_client_extensions(api, foreign);
        names.push(khr::external_semaphore_fd::NAME);
        let pointers = names.iter().map(|name| name.as_ptr()).collect::<Vec<_>>();
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&[1.0])];
        let create = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_extension_names(&pointers);
        // SAFETY: the selected adapter supports these extensions.
        let device = match unsafe { instance.create_device(physical, &create, None) } {
            Ok(device) => device,
            Err(error) => {
                // SAFETY: no child objects.
                unsafe { instance.destroy_instance(None) };
                return Err(vk_error(error));
            }
        };
        let context = Arc::new(Context {
            instance,
            device,
            _entry: entry,
        });
        let device = &context.device;
        // SAFETY: requested queue family.
        let queue = unsafe { device.get_device_queue(family, 0) };
        let pool = vk::CommandPoolCreateInfo::default().queue_family_index(family);
        // SAFETY: valid creation info.
        let pool = unsafe { device.create_command_pool(&pool, None) }.map_err(vk_error)?;
        let fd = khr::external_memory_fd::Device::new(&context.instance, device);
        let semaphores = khr::external_semaphore_fd::Device::new(&context.instance, device);
        Ok(Self {
            context,
            physical,
            family,
            queue,
            pool,
            fd,
            semaphores,
            external: if foreign {
                vk::QUEUE_FAMILY_FOREIGN_EXT
            } else {
                vk::QUEUE_FAMILY_EXTERNAL
            },
            retained: std::cell::RefCell::new(Vec::new()),
        })
    }

    /// Reports whether a held write leaves the rest of the adapter working.
    ///
    /// A hold makes the GPU wait. NVIDIA's driver keeps running other work meanwhile.
    /// On amdgpu everything else queues up behind it, until the kernel resets the ring.
    pub fn can_hold(&self) -> bool {
        // SAFETY: read-only query of a live adapter.
        let base = unsafe {
            self.context
                .instance
                .get_physical_device_properties(self.physical)
        };
        // The driver's identity is core from Vulkan 1.2.
        if base.api_version < vk::API_VERSION_1_2 {
            return false;
        }
        let mut driver = vk::PhysicalDeviceDriverProperties::default();
        let mut query = vk::PhysicalDeviceProperties2::default().push_next(&mut driver);
        // SAFETY: as above, with a structure this adapter's version knows.
        unsafe {
            self.context
                .instance
                .get_physical_device_properties2(self.physical, &mut query)
        };
        driver.driver_id == vk::DriverId::NVIDIA_PROPRIETARY
    }

    /// Allocates an exportable image, letting the driver choose among `modifiers`.
    ///
    /// # Errors
    /// Returns native errors or `Unsupported` for an unknown format.
    pub fn allocate(
        &self,
        width: u32,
        height: u32,
        fourcc: u32,
        modifiers: &[u64],
    ) -> io::Result<Exported> {
        let format = FORMATS
            .iter()
            .find(|(code, ..)| *code == fourcc)
            .map(|(_, format, _)| *format)
            .ok_or_else(|| unsupported("unknown test format"))?;
        let device = &self.context.device;
        let mut list =
            vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(modifiers);
        let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(DMA_BUF);
        let create = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .push_next(&mut external)
            .push_next(&mut list);
        // SAFETY: valid creation info; the driver picks a supported modifier.
        let image = unsafe { device.create_image(&create, None) }.map_err(vk_error)?;
        // SAFETY: image is live.
        let requirements = unsafe { device.get_image_memory_requirements(image) };
        // SAFETY: read-only query.
        let properties = unsafe {
            self.context
                .instance
                .get_physical_device_memory_properties(self.physical)
        };
        let index = properties
            .memory_types_as_slice()
            .iter()
            .enumerate()
            .filter(|(index, _)| requirements.memory_type_bits & (1 << index) != 0)
            .max_by_key(|(_, ty)| {
                ty.property_flags
                    .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
            })
            .map(|(index, _)| index as u32)
            .ok_or_else(|| unsupported("no exportable memory type"))?;
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(DMA_BUF);
        let allocate = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(index)
            .push_next(&mut dedicated)
            .push_next(&mut export);
        // SAFETY: compatible exportable allocation.
        let memory = unsafe { device.allocate_memory(&allocate, None) }.map_err(vk_error)?;
        // SAFETY: dedicated allocation for this image.
        unsafe { device.bind_image_memory(image, memory, 0) }.map_err(vk_error)?;
        let modifier_api =
            ext::image_drm_format_modifier::Device::new(&self.context.instance, device);
        let mut chosen = vk::ImageDrmFormatModifierPropertiesEXT::default();
        // SAFETY: the image was created with DRM modifier tiling.
        unsafe { modifier_api.get_image_drm_format_modifier_properties(image, &mut chosen) }
            .map_err(vk_error)?;
        let sub =
            vk::ImageSubresource::default().aspect_mask(vk::ImageAspectFlags::MEMORY_PLANE_0_EXT);
        // SAFETY: single-plane modifier images expose memory plane 0.
        let layout = unsafe { device.get_image_subresource_layout(image, sub) };
        let info = vk::MemoryGetFdInfoKHR::default()
            .memory(memory)
            .handle_type(DMA_BUF);
        // SAFETY: exportable allocation; success yields one owned descriptor.
        let raw = unsafe { self.fd.get_memory_fd(&info) }.map_err(vk_error)?;
        // SAFETY: Vulkan transferred ownership of this descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        Ok(Exported {
            context: self.context.clone(),
            image,
            memory,
            fd,
            fourcc,
            modifier: chosen.drm_format_modifier,
            offset: u32::try_from(layout.offset).map_err(|_| invalid("offset"))?,
            stride: u32::try_from(layout.row_pitch).map_err(|_| invalid("pitch"))?,
            width,
            height,
            initialized: std::cell::Cell::new(false),
        })
    }

    /// Writes one RGBA color into `region` and waits for completion.
    ///
    /// # Errors
    /// Returns native errors.
    pub fn write(&self, target: &Exported, region: Region, rgba: [u8; 4]) -> io::Result<()> {
        self.record(target, region, rgba, None)?;
        // SAFETY: the queue belongs to this device.
        unsafe { self.context.device.queue_wait_idle(self.queue) }.map_err(vk_error)
    }

    /// Writes one color after a host gate, attaching the write's fence to the DMA-BUF.
    ///
    /// Readers polling the DMA-BUF stay blocked until [`Hold::release`].
    ///
    /// # Errors
    /// Returns native errors, including a kernel without sync-file import.
    pub fn write_held(
        &self,
        target: &Exported,
        region: Region,
        rgba: [u8; 4],
    ) -> io::Result<Hold<'_>> {
        if !self.can_hold() {
            return Err(unsupported("a held write could hang this adapter"));
        }
        let device = &self.context.device;
        // SAFETY: valid creation info.
        let event = unsafe { device.create_event(&vk::EventCreateInfo::default(), None) }
            .map_err(vk_error)?;
        let mut export = vk::ExportSemaphoreCreateInfo::default()
            .handle_types(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
        let create = vk::SemaphoreCreateInfo::default().push_next(&mut export);
        // SAFETY: SYNC_FD export was enabled on this device.
        let semaphore = unsafe { device.create_semaphore(&create, None) }.map_err(vk_error)?;
        let hold = Hold {
            producer: self,
            event,
            semaphore,
            released: false,
        };
        self.record(target, region, rgba, Some((event, semaphore)))?;
        let info = vk::SemaphoreGetFdInfoKHR::default()
            .semaphore(semaphore)
            .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
        // SAFETY: the signal operation is pending.
        let raw = unsafe { self.semaphores.get_semaphore_fd(&info) }.map_err(vk_error)?;
        // SAFETY: Vulkan transferred ownership.
        let sync = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut request = ImportSyncFile {
            flags: DMA_BUF_SYNC_WRITE,
            fd: sync.as_raw_fd(),
        };
        let code = libc::_IOW::<ImportSyncFile>(u32::from(b'b'), 3);
        // SAFETY: DMA_BUF_IOCTL_IMPORT_SYNC_FILE with its matching C layout.
        if unsafe { libc::ioctl(target.fd.as_raw_fd(), code, &mut request) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(hold)
    }

    /// Hangs the adapter on purpose, and returns how the driver ended the wait.
    ///
    /// The GPU waits for an event that nobody sets. On amdgpu the kernel resets the ring
    /// after its timeout. Other programs on the card stall until then. A driver without such
    /// a timeout gets the event after 30 seconds.
    ///
    /// # Errors
    /// Returns native errors from setting up the wait.
    pub fn hang(&self) -> io::Result<Result<(), io::Error>> {
        let device = &self.context.device;
        let allocate = vk::CommandBufferAllocateInfo::default()
            .command_pool(self.pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: the producer is the only user of its pool and queue. Every handle outlives
        // its use, because the event is set and the queue drained before any is destroyed.
        unsafe {
            let event = device
                .create_event(&vk::EventCreateInfo::default(), None)
                .map_err(vk_error)?;
            let fence = device
                .create_fence(&vk::FenceCreateInfo::default(), None)
                .map_err(vk_error)?;
            let commands = device
                .allocate_command_buffers(&allocate)
                .map_err(vk_error)?;
            device
                .begin_command_buffer(commands[0], &vk::CommandBufferBeginInfo::default())
                .map_err(vk_error)?;
            let stage = vk::PipelineStageFlags::ALL_COMMANDS;
            device.cmd_wait_events(
                commands[0],
                &[event],
                vk::PipelineStageFlags::HOST,
                stage,
                &[],
                &[],
                &[],
            );
            device.end_command_buffer(commands[0]).map_err(vk_error)?;
            let submit = vk::SubmitInfo::default().command_buffers(&commands);
            device
                .queue_submit(self.queue, &[submit], fence)
                .map_err(vk_error)?;
            let outcome = device
                .wait_for_fences(&[fence], true, 30_000_000_000)
                .map_err(vk_error);
            // A lost device completes its work, so errors here leave nothing in use.
            let _ = device.set_event(event);
            let _ = device.queue_wait_idle(self.queue);
            device.destroy_fence(fence, None);
            device.destroy_event(event, None);
            Ok(outcome)
        }
    }

    fn record(
        &self,
        target: &Exported,
        region: Region,
        rgba: [u8; 4],
        gate: Option<(vk::Event, vk::Semaphore)>,
    ) -> io::Result<()> {
        let device = &self.context.device;
        let bytes = u64::from(region.width) * u64::from(region.height) * 4;
        let swap = FORMATS.iter().any(|(code, format, _)| {
            *code == target.fourcc && *format == vk::Format::B8G8R8A8_UNORM
        });
        let pixel = if swap {
            [rgba[2], rgba[1], rgba[0], rgba[3]]
        } else {
            rgba
        };
        let create = vk::BufferCreateInfo::default()
            .size(bytes)
            .usage(vk::BufferUsageFlags::TRANSFER_SRC);
        // SAFETY: valid creation info. The buffer leaks only on device error paths of this fixture.
        let buffer = unsafe { device.create_buffer(&create, None) }.map_err(vk_error)?;
        // SAFETY: live buffer.
        let requirements = unsafe { device.get_buffer_memory_requirements(buffer) };
        // SAFETY: read-only query.
        let properties = unsafe {
            self.context
                .instance
                .get_physical_device_memory_properties(self.physical)
        };
        let index = properties
            .memory_types_as_slice()
            .iter()
            .enumerate()
            .find(|(index, ty)| {
                requirements.memory_type_bits & (1 << index) != 0
                    && ty.property_flags.contains(
                        vk::MemoryPropertyFlags::HOST_VISIBLE
                            | vk::MemoryPropertyFlags::HOST_COHERENT,
                    )
            })
            .map(|(index, _)| index as u32)
            .ok_or_else(|| unsupported("no coherent upload memory"))?;
        let allocate = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(index);
        // SAFETY: compatible host-visible allocation, mapped once and filled.
        let memory = unsafe {
            let memory = device.allocate_memory(&allocate, None).map_err(vk_error)?;
            device
                .bind_buffer_memory(buffer, memory, 0)
                .map_err(vk_error)?;
            let mapped = device
                .map_memory(memory, 0, bytes, vk::MemoryMapFlags::empty())
                .map_err(vk_error)?
                .cast::<u8>();
            let slice = std::slice::from_raw_parts_mut(mapped, bytes as usize);
            for chunk in slice.as_chunks_mut::<4>().0 {
                chunk.copy_from_slice(&pixel);
            }
            device.unmap_memory(memory);
            memory
        };
        let allocate = vk::CommandBufferAllocateInfo::default()
            .command_pool(self.pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: the producer is this pool's only user.
        let commands = unsafe { device.allocate_command_buffers(&allocate) }.map_err(vk_error)?[0];
        let range = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(1);
        let foreign = self.external;
        let first = !target.initialized.replace(true);
        let acquire = vk::ImageMemoryBarrier::default()
            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .old_layout(if first {
                vk::ImageLayout::UNDEFINED
            } else {
                vk::ImageLayout::GENERAL
            })
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .src_queue_family_index(if first {
                vk::QUEUE_FAMILY_IGNORED
            } else {
                foreign
            })
            .dst_queue_family_index(if first {
                vk::QUEUE_FAMILY_IGNORED
            } else {
                self.family
            })
            .image(target.image)
            .subresource_range(range);
        let release = vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::GENERAL)
            .src_queue_family_index(self.family)
            .dst_queue_family_index(foreign)
            .image(target.image)
            .subresource_range(range);
        let copy = vk::BufferImageCopy::default()
            .image_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .layer_count(1),
            )
            .image_offset(vk::Offset3D {
                x: region.x as i32,
                y: region.y as i32,
                z: 0,
            })
            .image_extent(vk::Extent3D {
                width: region.width,
                height: region.height,
                depth: 1,
            });
        // SAFETY: all handles are live on this device; the caller waits for idle
        // (or Hold does) before any of them is destroyed. Upload resources are
        // retained until the device is destroyed by the fixture.
        unsafe {
            device
                .begin_command_buffer(commands, &vk::CommandBufferBeginInfo::default())
                .map_err(vk_error)?;
            if let Some((event, _)) = gate {
                device.cmd_wait_events(
                    commands,
                    &[event],
                    vk::PipelineStageFlags::HOST,
                    vk::PipelineStageFlags::TRANSFER,
                    &[],
                    &[],
                    &[],
                );
            }
            device.cmd_pipeline_barrier(
                commands,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[acquire],
            );
            device.cmd_copy_buffer_to_image(
                commands,
                buffer,
                target.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[copy],
            );
            device.cmd_pipeline_barrier(
                commands,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[release],
            );
            device.end_command_buffer(commands).map_err(vk_error)?;
            let buffers = [commands];
            let signals = gate.map(|(_, semaphore)| semaphore);
            let submit = vk::SubmitInfo::default()
                .command_buffers(&buffers)
                .signal_semaphores(signals.as_slice());
            device
                .queue_submit(self.queue, &[submit], vk::Fence::null())
                .map_err(vk_error)?;
        }
        self.retained.borrow_mut().push((buffer, memory));
        Ok(())
    }
}
