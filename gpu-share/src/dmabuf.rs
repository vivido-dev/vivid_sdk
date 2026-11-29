//! Dedicated Linux Vulkan images shared in process through single-plane linear DMA-BUFs.
//!
//! Both renderers may use different WGPU versions. They borrow their own Vulkan
//! device and exchange a single-use ticket. The ticket has no public FD constructor.
//! The renderer submitting native commands owns queue-family handoff, explicit
//! synchronization and retention through GPU completion.

/// Vulkan handles and formats used by the native sharing API.
pub use ash::vk;
use ash::{ext, khr};
use std::{
    ffi::CStr,
    fmt, io,
    os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

pub mod client;
mod sync;
mod workers;
#[doc(inline)]
pub use sync::{Completion, Pending};
#[doc(inline)]
pub use workers::{spawn_worker, wait_for_workers};

const MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_DIMENSION: u32 = 2048;
const LINEAR: u64 = 0; // DRM_FORMAT_MOD_LINEAR
const DMA_BUF: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;

const EXTENSIONS: [&CStr; 5] = [
    khr::external_memory_fd::NAME,
    ext::external_memory_dma_buf::NAME,
    ext::image_drm_format_modifier::NAME,
    khr::external_semaphore_fd::NAME,
    khr::image_format_list::NAME,
];

/// Returns the device extensions needed at the negotiated Vulkan API version.
/// Use the lower of the instance and physical-device versions. Vulkan 1.2
/// promoted the image format list required by explicit DRM modifiers to core.
pub fn required_extensions(api_version: u32) -> Option<&'static [&'static CStr]> {
    match api_version {
        ..vk::API_VERSION_1_1 => None,
        vk::API_VERSION_1_1..vk::API_VERSION_1_2 => Some(&EXTENSIONS),
        _ => Some(&EXTENSIONS[..4]),
    }
}

fn unsupported(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message)
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn vk_error(error: vk::Result) -> io::Error {
    if error == vk::Result::ERROR_FORMAT_NOT_SUPPORTED {
        unsupported("unsupported external image format or modifier")
    } else {
        io::Error::other(error)
    }
}

fn usage() -> vk::ImageUsageFlags {
    vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Adapter {
    device: [u8; vk::UUID_SIZE],
    driver: [u8; vk::UUID_SIZE],
}

impl Adapter {
    fn check(self, target: Self) -> io::Result<()> {
        if self == target {
            Ok(())
        } else {
            Err(unsupported("DMA-BUF adapter or driver mismatch"))
        }
    }
}

/// A renderer’s Vulkan device and the identity used for DMA-BUF imports.
pub struct Device<'a> {
    raw: &'a ash::Device,
    instance: &'a ash::Instance,
    physical: vk::PhysicalDevice,
    identity: Adapter,
    fd: khr::external_memory_fd::Device,
}

impl fmt::Debug for Device<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Device").finish_non_exhaustive()
    }
}

impl<'a> Device<'a> {
    /// Borrows the Vulkan handles of one renderer.
    ///
    /// # Errors
    /// Returns `Unsupported` for missing memory extensions or unavailable identity.
    ///
    /// # Safety
    /// The instance must support Vulkan 1.1 core queries, and the single-physical-device
    /// logical device must have been created on `physical` from that instance with the
    /// supplied enabled extensions. All native handles must remain live for the borrow.
    pub unsafe fn borrow(
        instance: &'a ash::Instance,
        physical: vk::PhysicalDevice,
        raw: &'a ash::Device,
        enabled: &[&CStr],
    ) -> io::Result<Self> {
        if !EXTENSIONS[..4].iter().all(|name| enabled.contains(name)) {
            return Err(unsupported(
                "Vulkan DMA-BUF or synchronization extensions are disabled",
            ));
        }
        // SAFETY: the constructor requires valid Vulkan 1.1 handles.
        unsafe { sync::check_support(instance, physical) }?;
        let mut ids = vk::PhysicalDeviceIDProperties::default();
        let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut ids);
        // SAFETY: the constructor requires a live Vulkan 1.1 instance and its physical device.
        unsafe { instance.get_physical_device_properties2(physical, &mut properties) };
        if ids.device_uuid == [0; vk::UUID_SIZE] || ids.driver_uuid == [0; vk::UUID_SIZE] {
            return Err(unsupported("Vulkan adapter or driver UUID unavailable"));
        }
        Ok(Self {
            raw,
            instance,
            physical,
            identity: Adapter {
                device: ids.device_uuid,
                driver: ids.driver_uuid,
            },
            fd: khr::external_memory_fd::Device::new(instance, raw),
        })
    }

    fn supports(&self, shape: Shape, role: vk::ExternalMemoryFeatureFlags) -> io::Result<()> {
        // Bound driver-reported metadata. A truncated list can only refuse a format.
        let mut entries = [vk::DrmFormatModifierPropertiesEXT::default(); 256];
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut entries);
        let mut formats = vk::FormatProperties2::default().push_next(&mut list);
        // SAFETY: the live device supports the modifier extension. The output array
        // and chained structures remain valid through the synchronous query.
        unsafe {
            self.instance.get_physical_device_format_properties2(
                self.physical,
                shape.format,
                &mut formats,
            )
        };
        let written = list.drm_format_modifier_count as usize;
        if !entries.get(..written).is_some_and(|items| {
            items.iter().any(|item| {
                item.drm_format_modifier == LINEAR
                    && item.drm_format_modifier_plane_count == 1
                    && item.drm_format_modifier_tiling_features.contains(
                        vk::FormatFeatureFlags::TRANSFER_DST | vk::FormatFeatureFlags::TRANSFER_SRC,
                    )
            })
        }) {
            return Err(unsupported(
                "single-plane linear transfer DMA-BUF unavailable",
            ));
        }
        let mut external =
            vk::PhysicalDeviceExternalImageFormatInfo::default().handle_type(DMA_BUF);
        let mut modifier = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(LINEAR)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let query = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(shape.format)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(usage())
            .push_next(&mut external)
            .push_next(&mut modifier);
        let mut handles = vk::ExternalImageFormatProperties::default();
        let mut result = vk::ImageFormatProperties2::default().push_next(&mut handles);
        // SAFETY: all input/output chains are valid for a Vulkan 1.1 physical device.
        unsafe {
            self.instance.get_physical_device_image_format_properties2(
                self.physical,
                &query,
                &mut result,
            )
        }
        .map_err(vk_error)?;
        let limits = result.image_format_properties;
        let properties = handles.external_memory_properties;
        if !properties.external_memory_features.contains(role)
            || !properties.compatible_handle_types.contains(DMA_BUF)
            || shape.width > limits.max_extent.width
            || shape.height > limits.max_extent.height
            || !limits.sample_counts.contains(vk::SampleCountFlags::TYPE_1)
        {
            return Err(unsupported(
                "DMA-BUF image usage, extent or handle role unavailable",
            ));
        }
        Ok(())
    }

    fn memory_type(&self, mask: u32) -> io::Result<u32> {
        // SAFETY: this is a read-only query on the physical device of our live instance.
        let properties = unsafe {
            self.instance
                .get_physical_device_memory_properties(self.physical)
        };
        let special = vk::MemoryPropertyFlags::LAZILY_ALLOCATED
            | vk::MemoryPropertyFlags::PROTECTED
            | vk::MemoryPropertyFlags::DEVICE_COHERENT_AMD
            | vk::MemoryPropertyFlags::DEVICE_UNCACHED_AMD;
        properties
            .memory_types_as_slice()
            .iter()
            .enumerate()
            .filter(|(index, ty)| {
                mask & (1 << index) != 0 && !ty.property_flags.intersects(special)
            })
            .max_by_key(|(_, ty)| {
                ty.property_flags
                    .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
            })
            .map(|(index, _)| index as u32)
            .ok_or_else(|| unsupported("no compatible ordinary DMA-BUF memory type"))
    }

    fn create_image(
        &self,
        shape: Shape,
        plane: Option<vk::SubresourceLayout>,
        key: FrameKey,
    ) -> io::Result<Image<'a>> {
        let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(DMA_BUF);
        let mut choose =
            vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&[LINEAR]);
        let layouts = plane.as_slice();
        let mut explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(LINEAR)
            .plane_layouts(layouts);
        let create = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(shape.format)
            .extent(vk::Extent3D {
                width: shape.width,
                height: shape.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(usage())
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .push_next(&mut external);
        let create = if plane.is_some() {
            create.push_next(&mut explicit)
        } else {
            create.push_next(&mut choose)
        };
        // SAFETY: supports() checked this exact image description, and the imported
        // plane (when provided) comes from the matching private export.
        let image = unsafe { self.raw.create_image(&create, None) }.map_err(vk_error)?;
        let mut resource = Image {
            native: NativeImage {
                device: self.raw.clone(),
                image,
                semaphores: sync::Semaphores::new(self),
                memory: vk::DeviceMemory::null(),
                key,
            },
            _borrow: std::marker::PhantomData,
            _owner: None,
        };
        resource.native.semaphores.create_signal(self.raw)?;
        Ok(resource)
    }
}

#[derive(Clone, Copy)]
struct Shape {
    width: u32,
    height: u32,
    format: vk::Format,
}

impl Shape {
    fn new(width: u32, height: u32, format: vk::Format) -> io::Result<Self> {
        if !(1..=MAX_DIMENSION).contains(&width)
            || !(1..=MAX_DIMENSION).contains(&height)
            || !matches!(
                format,
                vk::Format::B8G8R8A8_UNORM | vk::Format::R8G8B8A8_UNORM
            )
        {
            return Err(invalid(
                "expected a bounded single-plane RGBA8 or BGRA8 image",
            ));
        }
        Ok(Self {
            width,
            height,
            format,
        })
    }

    fn plane(self, layout: vk::SubresourceLayout, bytes: u64) -> io::Result<vk::SubresourceLayout> {
        let offset = layout.offset;
        let pitch = layout.row_pitch;
        let row = u64::from(self.width) * 4;
        let end = pitch
            .checked_mul(u64::from(self.height - 1))
            .and_then(|n| n.checked_add(row));
        if bytes > MAX_BYTES
            || pitch < row
            || end.is_none_or(|n| n > layout.size)
            || offset.checked_add(layout.size).is_none_or(|n| n > bytes)
        {
            return Err(invalid("DMA-BUF plane exceeds its dedicated allocation"));
        }
        // Vulkan requires size, depthPitch and arrayPitch to be zero on this import.
        Ok(vk::SubresourceLayout::default()
            .offset(offset)
            .row_pitch(pitch))
    }
}

#[derive(Debug)]
struct Capacity {
    used: AtomicUsize,
    limit: usize,
}

impl Capacity {
    fn new(limit: usize, max: usize) -> io::Result<Arc<Self>> {
        if !(1..=max).contains(&limit) {
            return Err(invalid("invalid DMA-BUF frame limit"));
        }
        Ok(Arc::new(Self {
            used: AtomicUsize::new(0),
            limit,
        }))
    }

    fn reserve(self: &Arc<Self>) -> io::Result<Permit> {
        self.used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.limit).then_some(n + 1)
            })
            .map_err(|_| {
                io::Error::new(io::ErrorKind::WouldBlock, "DMA-BUF frame budget exhausted")
            })?;
        Ok(Permit(self.clone()))
    }
}

#[derive(Debug)]
struct Permit(Arc<Capacity>);
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.used.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Shared allocation limit across live and retiring terminal owners.
#[derive(Clone, Debug)]
pub struct Budget(Arc<Capacity>);
impl Budget {
    /// Creates a budget for up to 64 resident frame allocations.
    ///
    /// # Errors
    /// Rejects limits outside 1–64.
    pub fn new(limit: usize) -> io::Result<Self> {
        Capacity::new(limit, 64).map(Self)
    }
    /// Counts unique allocations retained by either renderer, tickets or frame keys.
    pub fn allocated(&self) -> usize {
        self.0.used.load(Ordering::Acquire)
    }
}

#[derive(Debug)]
struct Allocation {
    generation: Arc<AtomicBool>,
    _local: Permit,
    _host: Permit,
}

/// Opaque allocation identity that stays unique across resize and owner replacement.
#[derive(Clone, Debug)]
pub struct FrameKey(Arc<Allocation>);

impl FrameKey {
    /// Whether the owner revoked the generation that allocated this frame.
    ///
    /// Unsubmitted work can be discarded after revocation. Submitted work must
    /// retain its resources until its own GPU queue has retired them.
    pub fn is_revoked(&self) -> bool {
        !self.0.generation.load(Ordering::Acquire)
    }
}

/// Native image on one logical device, retained through GPU completion by its renderer.
pub struct Image<'a> {
    // Fields drop in order. Destroy the Vulkan resources before the retained device.
    native: NativeImage,
    _borrow: std::marker::PhantomData<&'a ash::Device>,
    _owner: Option<Box<dyn Send + Sync>>,
}

struct NativeImage {
    device: ash::Device,
    image: vk::Image,
    semaphores: sync::Semaphores,
    memory: vk::DeviceMemory,
    key: FrameKey,
}

impl fmt::Debug for Image<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Image").finish_non_exhaustive()
    }
}

impl Image<'_> {
    /// Keeps the native device alive when GPU work outlives its original borrow.
    ///
    /// # Safety
    /// The owner must keep this exact Vulkan device and its parent instance valid
    /// until dropped, including while the image's native resources are destroyed.
    pub unsafe fn retain_device(self, owner: impl Send + Sync + 'static) -> Image<'static> {
        Image {
            native: self.native,
            _borrow: std::marker::PhantomData,
            _owner: Some(Box::new(owner)),
        }
    }

    /// Borrows the Vulkan image for command recording on its original device.
    ///
    /// The renderer must complete all GPU uses before releasing this object. The
    /// exporting queue must initialize all pixels and release external ownership.
    /// The importing queue must acquire ownership before reading them.
    pub fn raw(&self) -> vk::Image {
        self.native.image
    }
    /// Identifies this allocation independently of its dimensions and numeric handles.
    pub fn key(&self) -> &FrameKey {
        &self.native.key
    }

    fn requirements(&self) -> vk::MemoryRequirements {
        // SAFETY: image and device are live and related by construction.
        unsafe {
            self.native
                .device
                .get_image_memory_requirements(self.native.image)
        }
    }
    fn bind(&self) -> io::Result<()> {
        // SAFETY: memory is a dedicated, compatible allocation for this image.
        unsafe {
            self.native
                .device
                .bind_image_memory(self.native.image, self.native.memory, 0)
        }
        .map_err(vk_error)
    }
}

impl Drop for NativeImage {
    fn drop(&mut self) {
        // SAFETY: this object owns both native handles and callers using them in
        // unsafe Vulkan submissions must retain it through completion.
        unsafe {
            self.device.destroy_semaphore(self.semaphores.wait, None);
            self.device.destroy_semaphore(self.semaphores.signal, None);
            self.device.destroy_image(self.image, None);
            self.device.free_memory(self.memory, None);
        }
    }
}

/// Single-use DMA-BUF ticket for one allocation. Its descriptor stays private.
pub struct Ticket {
    fd: OwnedFd,
    deadline: std::time::Instant,
    key: FrameKey,
    adapter: Adapter,
    shape: Shape,
    bytes: u64,
    plane: vk::SubresourceLayout,
}
impl Ticket {
    /// Deadline after which the consumer must decline this transfer.
    pub fn deadline(&self) -> std::time::Instant {
        self.deadline
    }
}

impl fmt::Debug for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ticket").finish_non_exhaustive()
    }
}

/// One terminal incarnation sharing a host budget with its peers.
/// Clones address the same generation on the producer and consumer threads.
#[derive(Clone, Debug)]
pub struct Pool {
    generation: Arc<AtomicBool>,
    local: Arc<Capacity>,
    host: Budget,
}

impl Pool {
    /// Creates an independent owner with up to eight resident frames.
    ///
    /// # Errors
    /// Rejects limits outside 1–8.
    pub fn new(limit: usize, host: Budget) -> io::Result<Self> {
        Ok(Self {
            generation: Arc::new(AtomicBool::new(true)),
            local: Capacity::new(limit, 8)?,
            host,
        })
    }

    /// Counts host allocations, including charges from older generations.
    #[cfg(feature = "test-util")]
    pub fn host_allocations_for_test(&self) -> usize {
        self.host.allocated()
    }

    /// Revokes this generation on both threads while keeping its allocations charged.
    pub fn revoke(&self) {
        self.generation.store(false, Ordering::Release);
    }

    /// Replaces the active generation across resize or device loss.
    ///
    /// Distribute clones of the replacement to new work. Old clones stay revoked.
    /// Both generations continue charging the same per-terminal and host limits.
    ///
    /// # Errors
    /// Rejects a competing replacement or a previously revoked generation.
    pub fn replace(&self) -> io::Result<Self> {
        if !self.generation.swap(false, Ordering::AcqRel) {
            return Err(invalid("DMA-BUF generation already revoked"));
        }
        Ok(Self {
            generation: Arc::new(AtomicBool::new(true)),
            local: self.local.clone(),
            host: self.host.clone(),
        })
    }

    /// Charges a retained renderer-owned texture against the terminal and host allocation limits.
    /// Retain the key through the producer copy or the GUI texture's final draw.
    ///
    /// # Errors
    /// Returns an error for a revoked generation or a full budget.
    pub fn reserve_texture(&self) -> io::Result<FrameKey> {
        self.reserve()
    }

    fn reserve(&self) -> io::Result<FrameKey> {
        if !self.generation.load(Ordering::Acquire) {
            return Err(invalid("DMA-BUF generation revoked"));
        }
        Ok(FrameKey(Arc::new(Allocation {
            generation: self.generation.clone(),
            _local: self.local.reserve()?,
            _host: self.host.0.reserve()?,
        })))
    }

    fn accepts(&self, expected: &FrameKey, actual: &FrameKey) -> io::Result<()> {
        if !self.generation.load(Ordering::Acquire)
            || !Arc::ptr_eq(&self.generation, &actual.0.generation)
            || !Arc::ptr_eq(&expected.0, &actual.0)
        {
            return Err(invalid("stale owner or mismatched DMA-BUF allocation"));
        }
        Ok(())
    }

    /// Allocates an uninitialized producer image and exports its dedicated DMA-BUF.
    ///
    /// # Errors
    /// Refuses over-budget frames, unsupported layouts and failed Vulkan operations.
    pub fn allocate<'a>(
        &self,
        device: &Device<'a>,
        width: u32,
        height: u32,
        format: vk::Format,
    ) -> io::Result<(Image<'a>, Ticket)> {
        let shape = Shape::new(width, height, format)?;
        let key = self.reserve()?;
        device.supports(shape, vk::ExternalMemoryFeatureFlags::EXPORTABLE)?;
        let mut image = device.create_image(shape, None, key.clone())?;
        let req = image.requirements();
        if req.size == 0 || req.size > MAX_BYTES || req.memory_type_bits == 0 {
            return Err(unsupported(
                "DMA-BUF memory requirements exceed frame limits",
            ));
        }
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image.native.image);
        let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(DMA_BUF);
        let allocate = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size)
            .memory_type_index(device.memory_type(req.memory_type_bits)?)
            .push_next(&mut dedicated)
            .push_next(&mut export);
        // SAFETY: the exact handle type and a compatible memory type were checked.
        image.native.memory =
            unsafe { device.raw.allocate_memory(&allocate, None) }.map_err(vk_error)?;
        image.bind()?;
        let sub =
            vk::ImageSubresource::default().aspect_mask(vk::ImageAspectFlags::MEMORY_PLANE_0_EXT);
        // SAFETY: the only allowed modifier is LINEAR, with one queried memory plane.
        let layout = unsafe {
            device
                .raw
                .get_image_subresource_layout(image.native.image, sub)
        };
        let plane = shape.plane(layout, req.size)?;
        let get_fd = vk::MemoryGetFdInfoKHR::default()
            .memory(image.native.memory)
            .handle_type(DMA_BUF);
        // SAFETY: this allocation was made exportable; a successful call yields one owned FD.
        let raw = unsafe { device.fd.get_memory_fd(&get_fd) }.map_err(vk_error)?;
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        Ok((
            image,
            Ticket {
                fd,
                deadline: std::time::Instant::now() + std::time::Duration::from_secs(5),
                key,
                adapter: device.identity,
                shape,
                bytes: req.size,
                plane,
            },
        ))
    }

    fn import_memory<'a>(device: &Device<'a>, ticket: Ticket) -> io::Result<Image<'a>> {
        ticket.adapter.check(device.identity)?;
        device.supports(ticket.shape, vk::ExternalMemoryFeatureFlags::IMPORTABLE)?;
        let mut image = device.create_image(ticket.shape, Some(ticket.plane), ticket.key)?;
        let req = image.requirements();
        let mut properties = vk::MemoryFdPropertiesKHR::default();
        // SAFETY: this private ticket contains a live DMA-BUF exported on the same adapter.
        unsafe {
            device
                .fd
                .get_memory_fd_properties(DMA_BUF, ticket.fd.as_raw_fd(), &mut properties)
        }
        .map_err(vk_error)?;
        let types = req.memory_type_bits & properties.memory_type_bits;
        if types == 0 || req.size > ticket.bytes {
            return Err(unsupported("incompatible DMA-BUF allocation"));
        }
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image.native.image);
        let mut import = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(DMA_BUF)
            .fd(ticket.fd.as_raw_fd());
        let allocate = vk::MemoryAllocateInfo::default()
            .allocation_size(ticket.bytes)
            .memory_type_index(device.memory_type(types)?)
            .push_next(&mut dedicated)
            .push_next(&mut import);
        // SAFETY: all image parameters derive from the private export. Vulkan takes
        // the FD only on success; failure keeps the ticket responsible for close.
        image.native.memory =
            unsafe { device.raw.allocate_memory(&allocate, None) }.map_err(vk_error)?;
        let _ = ticket.fd.into_raw_fd();
        image.bind()?;
        Ok(image)
    }
}

#[cfg(test)]
mod tests;
