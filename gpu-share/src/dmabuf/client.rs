//! Bounded import and readback of independently supplied single-plane client DMA-BUFs.
//!
//! A nested display server owns one [`Importer`] on a dedicated Vulkan device. It
//! advertises only the formats and modifiers that device can import for transfer.
//! Each accepted buffer becomes a [`ClientImage`] that retains its own memory
//! import. [`Importer::read`] copies a region into host memory and returns only
//! after that GPU submission has retired, so the caller may release the client's
//! buffer immediately afterwards. Waiting for the client's own rendering is the
//! caller's responsibility, for example by polling the DMA-BUF for readability.

use super::*;
use std::{
    os::fd::{AsFd, BorrowedFd},
    time::Duration,
};

/// Largest accepted extent on either axis.
pub const MAX_CLIENT_DIMENSION: u32 = MAX_DIMENSION;
/// Largest backing allocation accepted for one client plane, including tiling padding.
pub const MAX_CLIENT_BYTES: u64 = 2 * MAX_BYTES;
/// Upper bound on advertised format/modifier pairs.
pub const MAX_CLIENT_FORMATS: usize = 64;
// Bound one native copy. A copy only waits for this importer's own transfer; the
// client's rendering must already have completed.
const COPY_TIMEOUT: Duration = Duration::from_secs(1);

const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*code)
}

/// DRM FourCC codes accepted from clients.
pub mod fourcc {
    /// `DRM_FORMAT_ARGB8888`: B, G, R, A bytes in memory.
    pub const ARGB8888: u32 = super::fourcc(b"AR24");
    /// `DRM_FORMAT_XRGB8888`: B, G, R, unused bytes in memory.
    pub const XRGB8888: u32 = super::fourcc(b"XR24");
    /// `DRM_FORMAT_ABGR8888`: R, G, B, A bytes in memory.
    pub const ABGR8888: u32 = super::fourcc(b"AB24");
    /// `DRM_FORMAT_XBGR8888`: R, G, B, unused bytes in memory.
    pub const XBGR8888: u32 = super::fourcc(b"XB24");
}

const FORMATS: [(u32, vk::Format, bool); 4] = [
    (fourcc::ARGB8888, vk::Format::B8G8R8A8_UNORM, true),
    (fourcc::XRGB8888, vk::Format::B8G8R8A8_UNORM, false),
    (fourcc::ABGR8888, vk::Format::R8G8B8A8_UNORM, true),
    (fourcc::XBGR8888, vk::Format::R8G8B8A8_UNORM, false),
];

/// A DRM format and modifier pair this importer can read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClientFormat {
    /// DRM FourCC code.
    pub fourcc: u32,
    /// DRM format modifier.
    pub modifier: u64,
}

/// One client plane, borrowed for the duration of [`Importer::import`].
#[derive(Clone, Copy, Debug)]
pub struct ClientPlane<'a> {
    /// The client's DMA-BUF. The importer duplicates it on success.
    pub fd: BorrowedFd<'a>,
    /// Byte offset of the plane within the DMA-BUF.
    pub offset: u32,
    /// Row pitch in bytes.
    pub stride: u32,
}

/// Client-declared buffer parameters.
#[derive(Clone, Copy, Debug)]
pub struct ClientBuffer<'a> {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Declared format and modifier.
    pub format: ClientFormat,
    /// The only plane.
    pub plane: ClientPlane<'a>,
}

/// Pixel rectangle in buffer coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    /// Left edge.
    pub x: u32,
    /// Top edge.
    pub y: u32,
    /// Width, at least one.
    pub width: u32,
    /// Height, at least one.
    pub height: u32,
}

struct Context {
    instance: ash::Instance,
    device: ash::Device,
    // Retain the loader library for the lifetime of the instance.
    _entry: ash::Entry,
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: every child object holds this context and is destroyed first; the
        // importer waits for its queue before dropping its last reference.
        unsafe {
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

struct ImageInner {
    context: Arc<Context>,
    image: vk::Image,
    memory: vk::DeviceMemory,
    width: u32,
    height: u32,
    opaque: bool,
    swap_rb: bool,
    bytes: u64,
}

impl Drop for ImageInner {
    fn drop(&mut self) {
        // SAFETY: the importer retains an in-flight clone until its submission retires.
        unsafe {
            self.context.device.destroy_image(self.image, None);
            self.context.device.free_memory(self.memory, None);
        }
    }
}

/// An accepted client buffer imported on the importer's device.
///
/// Dropping it after the owning `wl_buffer` is destroyed releases the import.
/// The importer keeps its own reference while a copy is still on the GPU.
#[derive(Clone)]
pub struct ClientImage(Arc<ImageInner>);

impl fmt::Debug for ClientImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientImage")
            .field("width", &self.0.width)
            .field("height", &self.0.height)
            .finish_non_exhaustive()
    }
}

impl ClientImage {
    /// Pixel extent.
    pub fn size(&self) -> [u32; 2] {
        [self.0.width, self.0.height]
    }
    /// Bytes of the imported backing allocation.
    pub fn bytes(&self) -> u64 {
        self.0.bytes
    }
}

struct Staging {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    size: u64,
    coherent: bool,
    mapped: *mut u8,
}

/// A dedicated Vulkan device that imports and reads client DMA-BUFs.
pub struct Importer {
    context: Arc<Context>,
    physical: vk::PhysicalDevice,
    family: u32,
    queue: vk::Queue,
    pool: vk::CommandPool,
    commands: vk::CommandBuffer,
    fence: vk::Fence,
    fd: khr::external_memory_fd::Device,
    foreign: bool,
    render_node: u64,
    formats: Vec<ClientFormat>,
    max_extent: Vec<(ClientFormat, [u32; 2])>,
    staging: Option<Staging>,
    in_flight: Option<ClientImage>,
    lost: bool,
}

// SAFETY: the raw mapping pointer is owned by the staging allocation and only
// dereferenced through `&mut self`; all Vulkan handles may move between threads.
unsafe impl Send for Importer {}

impl fmt::Debug for Importer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Importer")
            .field("render_node", &self.render_node)
            .field("formats", &self.formats.len())
            .finish_non_exhaustive()
    }
}

fn required_client_extensions(api: u32, foreign: bool) -> Vec<&'static CStr> {
    let mut names = vec![
        khr::external_memory_fd::NAME,
        ext::external_memory_dma_buf::NAME,
        ext::image_drm_format_modifier::NAME,
        ext::physical_device_drm::NAME,
    ];
    if api < vk::API_VERSION_1_2 {
        names.push(khr::image_format_list::NAME);
    }
    if foreign {
        names.push(ext::queue_family_foreign::NAME);
    }
    names
}

fn dmabuf_size(fd: BorrowedFd<'_>) -> io::Result<u64> {
    // SAFETY: lseek on a borrowed live descriptor. A DMA-BUF reports its size at
    // SEEK_END; the position of a DMA-BUF has no other meaning.
    let end = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) };
    if end < 0 {
        return Err(invalid("client plane is not a sized DMA-BUF"));
    }
    // SAFETY: as above; restore the shared file position.
    unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_SET) };
    Ok(end as u64)
}

/// A client buffer description that owns a duplicate of its plane descriptor.
///
/// It lets another thread or renderer import the same allocation after the
/// borrowed [`ClientBuffer`] that described it has gone.
#[derive(Debug)]
pub struct OwnedClientBuffer {
    fd: OwnedFd,
    width: u32,
    height: u32,
    format: ClientFormat,
    offset: u32,
    stride: u32,
}

impl OwnedClientBuffer {
    /// Duplicates the plane descriptor of `buffer`.
    ///
    /// # Errors
    /// Returns the duplication failure, or `Unsupported` for a format outside
    /// ARGB8888, XRGB8888, ABGR8888 and XBGR8888.
    pub fn new(buffer: &ClientBuffer<'_>) -> io::Result<Self> {
        if !FORMATS
            .iter()
            .any(|(code, ..)| *code == buffer.format.fourcc)
        {
            return Err(unsupported("unsupported client DMA-BUF format"));
        }
        Ok(Self {
            fd: buffer.plane.fd.try_clone_to_owned()?,
            width: buffer.width,
            height: buffer.height,
            format: buffer.format,
            offset: buffer.plane.offset,
            stride: buffer.plane.stride,
        })
    }

    /// Borrows the description for an import.
    pub fn buffer(&self) -> ClientBuffer<'_> {
        ClientBuffer {
            width: self.width,
            height: self.height,
            format: self.format,
            plane: ClientPlane {
                fd: self.fd.as_fd(),
                offset: self.offset,
                stride: self.stride,
            },
        }
    }

    /// Pixel extent.
    pub fn size(&self) -> [u32; 2] {
        [self.width, self.height]
    }

    /// Whether memory holds B, G, R, A bytes rather than R, G, B, A.
    pub fn bgra(&self) -> bool {
        matches!(self.format.fourcc, fourcc::ARGB8888 | fourcc::XRGB8888)
    }

    /// Whether the fourth byte is unused and the pixels must be treated as opaque.
    pub fn opaque(&self) -> bool {
        matches!(self.format.fourcc, fourcc::XRGB8888 | fourcc::XBGR8888)
    }
}

/// Imports client buffers on another renderer's Vulkan device for GPU copies.
///
/// Admission matches [`Importer::import`], checked against this device's adapter.
pub struct DeviceImport<'a> {
    instance: &'a ash::Instance,
    physical: vk::PhysicalDevice,
    device: &'a ash::Device,
    fd: khr::external_memory_fd::Device,
    foreign: bool,
}

impl fmt::Debug for DeviceImport<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceImport").finish_non_exhaustive()
    }
}

impl<'a> DeviceImport<'a> {
    /// Borrows the Vulkan handles of one renderer.
    ///
    /// # Errors
    /// Returns `Unsupported` unless the device enabled external memory, DMA-BUF
    /// and DRM format modifier support.
    ///
    /// # Safety
    /// The instance must support Vulkan 1.1 core queries, and the logical device
    /// must have been created on `physical` from that instance with the supplied
    /// enabled extensions. All handles must remain live for the borrow.
    pub unsafe fn borrow(
        instance: &'a ash::Instance,
        physical: vk::PhysicalDevice,
        device: &'a ash::Device,
        enabled: &[&CStr],
    ) -> io::Result<Self> {
        let required = [
            khr::external_memory_fd::NAME,
            ext::external_memory_dma_buf::NAME,
            ext::image_drm_format_modifier::NAME,
        ];
        if !required.iter().all(|name| enabled.contains(name)) {
            return Err(unsupported("renderer cannot import client DMA-BUFs"));
        }
        Ok(Self {
            instance,
            physical,
            device,
            fd: khr::external_memory_fd::Device::new(instance, device),
            foreign: enabled.contains(&ext::queue_family_foreign::NAME),
        })
    }

    /// Imports `buffer` as a transfer source on the borrowed device.
    ///
    /// # Errors
    /// Returns the same refusals as [`Importer::import`], including
    /// `Unsupported` when this adapter cannot import the format or modifier.
    pub fn import(&self, buffer: &OwnedClientBuffer) -> io::Result<DeviceImage<'a>> {
        let (_, format, _) = FORMATS
            .iter()
            .copied()
            .find(|(code, ..)| *code == buffer.format.fourcc)
            .ok_or_else(|| unsupported("unsupported client DMA-BUF format"))?;
        // SAFETY: the borrow requires a live adapter on this instance.
        let max_extent =
            unsafe { importable(self.instance, self.physical, format, buffer.format.modifier) }
                .ok_or_else(|| unsupported("unsupported client DMA-BUF modifier"))?;
        // SAFETY: the borrow checked the required extensions on this device.
        let imported =
            unsafe { import_image(self.device, &self.fd, max_extent, &buffer.buffer()) }?;
        Ok(DeviceImage {
            native: DeviceNative {
                device: self.device.clone(),
                image: imported.image,
                memory: imported.memory,
            },
            format,
            size: buffer.size(),
            foreign: self.foreign,
            _borrow: std::marker::PhantomData,
            _owner: None,
        })
    }
}

struct DeviceNative {
    device: ash::Device,
    image: vk::Image,
    memory: vk::DeviceMemory,
}

impl Drop for DeviceNative {
    fn drop(&mut self) {
        // SAFETY: this object owns both handles, and callers using them in Vulkan
        // submissions must retain it through completion.
        unsafe {
            self.device.destroy_image(self.image, None);
            self.device.free_memory(self.memory, None);
        }
    }
}

/// A client buffer imported on a renderer's own device.
pub struct DeviceImage<'a> {
    // Fields drop in order. Destroy the Vulkan resources before the retained device.
    native: DeviceNative,
    format: vk::Format,
    size: [u32; 2],
    foreign: bool,
    _borrow: std::marker::PhantomData<&'a ash::Device>,
    _owner: Option<Box<dyn Send + Sync>>,
}

impl fmt::Debug for DeviceImage<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceImage")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl DeviceImage<'_> {
    /// Keeps the native device alive when GPU work outlives its original borrow.
    ///
    /// # Safety
    /// The owner must keep this exact Vulkan device and its parent instance valid
    /// until dropped, including while the image's native resources are destroyed.
    pub unsafe fn retain_device(self, owner: impl Send + Sync + 'static) -> DeviceImage<'static> {
        DeviceImage {
            native: self.native,
            format: self.format,
            size: self.size,
            foreign: self.foreign,
            _borrow: std::marker::PhantomData,
            _owner: Some(Box::new(owner)),
        }
    }

    /// The imported image, for command recording on its device.
    pub fn raw(&self) -> vk::Image {
        self.native.image
    }

    /// The image format: B8G8R8A8 or R8G8B8A8 UNORM.
    pub fn format(&self) -> vk::Format {
        self.format
    }

    /// Pixel extent.
    pub fn size(&self) -> [u32; 2] {
        self.size
    }

    /// Records the acquire from the client's queue in `GENERAL` layout.
    ///
    /// The image is then a `TRANSFER_SRC_OPTIMAL` source on `family`. The client's
    /// writes must already be complete, as they are for a commit the display applied.
    ///
    /// # Safety
    /// `cmd` must be recording on this image's device for a queue in `family`.
    pub unsafe fn begin_access(&self, cmd: vk::CommandBuffer, family: u32) {
        let barrier = self
            .barrier(family, true)
            .dst_access_mask(vk::AccessFlags::TRANSFER_READ);
        // SAFETY: the caller supplies a recording command buffer on this device.
        unsafe {
            self.native.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier],
            );
        }
    }

    /// Records the release back to the client's queue in `GENERAL` layout.
    ///
    /// # Safety
    /// `cmd` must be recording on this image's device for a queue in `family`,
    /// after the transfer reads that followed [`Self::begin_access`].
    pub unsafe fn end_access(&self, cmd: vk::CommandBuffer, family: u32) {
        let barrier = self
            .barrier(family, false)
            .src_access_mask(vk::AccessFlags::TRANSFER_READ);
        // SAFETY: the caller supplies a recording command buffer on this device.
        unsafe {
            self.native.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier],
            );
        }
    }

    fn barrier(&self, family: u32, acquire: bool) -> vk::ImageMemoryBarrier<'static> {
        let external = if self.foreign {
            vk::QUEUE_FAMILY_FOREIGN_EXT
        } else {
            vk::QUEUE_FAMILY_EXTERNAL
        };
        let (src, dst, old, new) = if acquire {
            (
                external,
                family,
                vk::ImageLayout::GENERAL,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            )
        } else {
            (
                family,
                external,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::ImageLayout::GENERAL,
            )
        };
        vk::ImageMemoryBarrier::default()
            .image(self.native.image)
            .old_layout(old)
            .new_layout(new)
            .src_queue_family_index(src)
            .dst_queue_family_index(dst)
            .subresource_range(
                vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .level_count(1)
                    .layer_count(1),
            )
    }
}

/// Native handles of one validated client buffer import.
struct Imported {
    image: vk::Image,
    memory: vk::DeviceMemory,
    alpha: bool,
    format: vk::Format,
    bytes: u64,
}

/// Validates `buffer` against its actual DMA-BUF and imports it as a transfer source.
///
/// # Safety
/// `device` and `fd` must belong to one live logical device that enabled the DMA-BUF,
/// external-memory and DRM-modifier extensions. `max_extent` must come from
/// [`importable`] for the buffer's format and modifier on that device's adapter.
unsafe fn import_image(
    device: &ash::Device,
    fd: &khr::external_memory_fd::Device,
    max_extent: [u32; 2],
    buffer: &ClientBuffer<'_>,
) -> io::Result<Imported> {
    let (_, vk_format, alpha) = FORMATS
        .iter()
        .copied()
        .find(|(code, ..)| *code == buffer.format.fourcc)
        .ok_or_else(|| unsupported("unsupported client DMA-BUF format"))?;
    let [max_width, max_height] = max_extent;
    if !(1..=max_width).contains(&buffer.width) || !(1..=max_height).contains(&buffer.height) {
        return Err(invalid("client DMA-BUF extent exceeds hosted bounds"));
    }
    let size = dmabuf_size(buffer.plane.fd)?;
    let offset = u64::from(buffer.plane.offset);
    let stride = u64::from(buffer.plane.stride);
    let row = u64::from(buffer.width) * 4;
    if size > MAX_CLIENT_BYTES || offset >= size || stride == 0 {
        return Err(invalid("client DMA-BUF plane exceeds its allocation"));
    }
    if buffer.format.modifier == LINEAR {
        let end = stride
            .checked_mul(u64::from(buffer.height - 1))
            .and_then(|bytes| bytes.checked_add(row))
            .and_then(|bytes| bytes.checked_add(offset));
        if stride < row || end.is_none_or(|end| end > size) {
            return Err(invalid("client DMA-BUF plane exceeds its allocation"));
        }
    }
    let layout = [vk::SubresourceLayout::default()
        .offset(offset)
        .row_pitch(stride)];
    let mut explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
        .drm_format_modifier(buffer.format.modifier)
        .plane_layouts(&layout);
    let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(DMA_BUF);
    let create = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(vk_format)
        .extent(vk::Extent3D {
            width: buffer.width,
            height: buffer.height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(vk::ImageUsageFlags::TRANSFER_SRC)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .push_next(&mut external)
        .push_next(&mut explicit);
    // SAFETY: the format/modifier pair was probed for DMA-BUF import and transfer.
    let image = unsafe { device.create_image(&create, None) }.map_err(vk_error)?;
    let destroy = |memory: vk::DeviceMemory| {
        // SAFETY: neither handle has been used by any submission.
        unsafe {
            device.destroy_image(image, None);
            if memory != vk::DeviceMemory::null() {
                device.free_memory(memory, None);
            }
        }
    };
    // SAFETY: the image is live on this device.
    let requirements = unsafe { device.get_image_memory_requirements(image) };
    if requirements.size == 0 || requirements.size > size {
        destroy(vk::DeviceMemory::null());
        return Err(invalid("client DMA-BUF is smaller than its declared image"));
    }
    let mut properties = vk::MemoryFdPropertiesKHR::default();
    // SAFETY: the borrowed descriptor stays open for this synchronous query.
    if let Err(error) = unsafe {
        fd.get_memory_fd_properties(DMA_BUF, buffer.plane.fd.as_raw_fd(), &mut properties)
    } {
        destroy(vk::DeviceMemory::null());
        return Err(vk_error(error));
    }
    let types = requirements.memory_type_bits & properties.memory_type_bits;
    let Some(index) = (0..32).find(|bit| types & (1 << bit) != 0) else {
        destroy(vk::DeviceMemory::null());
        return Err(unsupported("incompatible client DMA-BUF memory"));
    };
    let owned = match buffer.plane.fd.try_clone_to_owned() {
        Ok(owned) => owned,
        Err(error) => {
            destroy(vk::DeviceMemory::null());
            return Err(error);
        }
    };
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let mut import = vk::ImportMemoryFdInfoKHR::default()
        .handle_type(DMA_BUF)
        .fd(owned.as_raw_fd());
    let allocate = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(index)
        .push_next(&mut dedicated)
        .push_next(&mut import);
    // SAFETY: the image parameters were validated against this descriptor. Vulkan
    // owns the duplicate only on success; on failure `owned` still closes it.
    let memory = match unsafe { device.allocate_memory(&allocate, None) } {
        Ok(memory) => {
            let _ = owned.into_raw_fd();
            memory
        }
        Err(error) => {
            destroy(vk::DeviceMemory::null());
            return Err(vk_error(error));
        }
    };
    // SAFETY: a dedicated compatible allocation for this image.
    if let Err(error) = unsafe { device.bind_image_memory(image, memory, 0) } {
        destroy(memory);
        return Err(vk_error(error));
    }
    Ok(Imported {
        image,
        memory,
        alpha,
        format: vk_format,
        bytes: size,
    })
}

/// Returns the largest importable extent of a single-plane transfer source.
///
/// # Safety
/// `physical` must belong to the live Vulkan 1.1 `instance` and support the DRM
/// format modifier and external memory queries.
unsafe fn importable(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    format: vk::Format,
    modifier: u64,
) -> Option<[u32; 2]> {
    let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default().handle_type(DMA_BUF);
    let mut drm = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
        .drm_format_modifier(modifier)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let query = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(format)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(vk::ImageUsageFlags::TRANSFER_SRC)
        .push_next(&mut external)
        .push_next(&mut drm);
    let mut handles = vk::ExternalImageFormatProperties::default();
    let mut result = vk::ImageFormatProperties2::default().push_next(&mut handles);
    // SAFETY: valid input/output chains for a Vulkan 1.1 physical device.
    unsafe { instance.get_physical_device_image_format_properties2(physical, &query, &mut result) }
        .ok()?;
    let limits = result.image_format_properties.max_extent;
    let memory = handles.external_memory_properties;
    (memory
        .external_memory_features
        .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
        && memory.compatible_handle_types.contains(DMA_BUF))
    .then_some([
        limits.width.min(MAX_CLIENT_DIMENSION),
        limits.height.min(MAX_CLIENT_DIMENSION),
    ])
}

/// Keeps one idle Vulkan instance alive for the rest of the process.
///
/// The loader unloads drivers when the last instance is destroyed. The NVIDIA
/// 580 driver stopped enumerating its devices after 16 such unload and reload
/// cycles in one process, so a display opened after 16 others had closed found
/// no adapter. Importers still create their own instance and device.
pub(super) fn keep_drivers_loaded() {
    // Statics are never dropped, so the instance is never destroyed.
    static RESIDENT: std::sync::OnceLock<Option<(ash::Entry, ash::Instance)>> =
        std::sync::OnceLock::new();
    RESIDENT.get_or_init(|| {
        // SAFETY: the loader stays resident with the instance created from it.
        let entry = unsafe { ash::Entry::load() }.ok()?;
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
        let create = vk::InstanceCreateInfo::default().application_info(&app);
        // SAFETY: valid creation info; the instance is intentionally never destroyed.
        let instance = unsafe { entry.create_instance(&create, None) }.ok()?;
        Some((entry, instance))
    });
}

impl Importer {
    /// Opens a dedicated device on the adapter whose DRM render node matches
    /// `render_node`, or on the first adapter exposing one.
    ///
    /// # Errors
    /// Returns `Unsupported` when no adapter can import any accepted format.
    pub fn open(render_node: Option<u64>) -> io::Result<Self> {
        keep_drivers_loaded();
        // SAFETY: the loader is retained by the context for the instance lifetime.
        let entry = unsafe { ash::Entry::load() }.map_err(|_| unsupported("Vulkan unavailable"))?;
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
        let create = vk::InstanceCreateInfo::default().application_info(&app);
        // SAFETY: valid creation info; the instance is destroyed by Context or below.
        let instance = unsafe { entry.create_instance(&create, None) }.map_err(vk_error)?;
        // SAFETY: the instance is live; on failure it is destroyed before returning.
        match unsafe { Self::select(&instance, render_node) } {
            Ok((physical, family, node, api, foreign)) => {
                let names = required_client_extensions(api, foreign);
                let pointers = names.iter().map(|name| name.as_ptr()).collect::<Vec<_>>();
                let queues = [vk::DeviceQueueCreateInfo::default()
                    .queue_family_index(family)
                    .queue_priorities(&[1.0])];
                let create = vk::DeviceCreateInfo::default()
                    .queue_create_infos(&queues)
                    .enabled_extension_names(&pointers);
                // SAFETY: the selected physical device supports every requested extension.
                let device = match unsafe { instance.create_device(physical, &create, None) } {
                    Ok(device) => device,
                    Err(error) => {
                        // SAFETY: no child objects exist.
                        unsafe { instance.destroy_instance(None) };
                        return Err(vk_error(error));
                    }
                };
                let context = Arc::new(Context {
                    instance,
                    device,
                    _entry: entry,
                });
                Self::with_context(context, physical, family, node, foreign)
            }
            Err(error) => {
                // SAFETY: no child objects exist.
                unsafe { instance.destroy_instance(None) };
                Err(error)
            }
        }
    }

    unsafe fn select(
        instance: &ash::Instance,
        wanted: Option<u64>,
    ) -> io::Result<(vk::PhysicalDevice, u32, u64, u32, bool)> {
        // SAFETY: read-only queries on the caller's live instance.
        let devices = unsafe { instance.enumerate_physical_devices() }.map_err(vk_error)?;
        let mut candidates = Vec::new();
        for physical in devices {
            // SAFETY: as above.
            let properties = unsafe { instance.get_physical_device_properties(physical) };
            let api = properties.api_version.min(vk::API_VERSION_1_2);
            if api < vk::API_VERSION_1_1 {
                continue;
            }
            // SAFETY: as above.
            let Ok(supported) =
                (unsafe { instance.enumerate_device_extension_properties(physical) })
            else {
                continue;
            };
            let has = |name: &CStr| {
                supported
                    .iter()
                    .any(|item| item.extension_name_as_c_str() == Ok(name))
            };
            let foreign = has(ext::queue_family_foreign::NAME);
            if !required_client_extensions(api, false).into_iter().all(has) {
                continue;
            }
            let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
            let mut query = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
            // SAFETY: the extension is supported and the chain is valid.
            unsafe { instance.get_physical_device_properties2(physical, &mut query) };
            if drm.has_render == vk::FALSE {
                continue;
            }
            let (Ok(major), Ok(minor)) = (
                u32::try_from(drm.render_major),
                u32::try_from(drm.render_minor),
            ) else {
                continue;
            };
            let node = libc::makedev(major, minor);
            if wanted.is_some_and(|wanted| wanted != node) {
                continue;
            }
            // SAFETY: as above.
            let families =
                unsafe { instance.get_physical_device_queue_family_properties(physical) };
            let Some(family) = families.iter().position(|family| {
                family.queue_count > 0
                    && family
                        .queue_flags
                        .intersects(vk::QueueFlags::GRAPHICS | vk::QueueFlags::TRANSFER)
            }) else {
                continue;
            };
            let rank = match properties.device_type {
                vk::PhysicalDeviceType::DISCRETE_GPU => 0,
                vk::PhysicalDeviceType::INTEGRATED_GPU => 1,
                _ => 2,
            };
            candidates.push((rank, physical, family as u32, node, api, foreign));
        }
        candidates.sort_by_key(|candidate| candidate.0);
        candidates
            .into_iter()
            .next()
            .map(|(_, physical, family, node, api, foreign)| (physical, family, node, api, foreign))
            .ok_or_else(|| unsupported("no Vulkan adapter can import client DMA-BUFs"))
    }

    fn with_context(
        context: Arc<Context>,
        physical: vk::PhysicalDevice,
        family: u32,
        render_node: u64,
        foreign: bool,
    ) -> io::Result<Self> {
        let device = &context.device;
        // SAFETY: the queue family was requested at device creation.
        let queue = unsafe { device.get_device_queue(family, 0) };
        let pool = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
            .queue_family_index(family);
        // SAFETY: valid creation info on the live device.
        let pool = unsafe { device.create_command_pool(&pool, None) }.map_err(vk_error)?;
        let allocate = vk::CommandBufferAllocateInfo::default()
            .command_pool(pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: the pool belongs to this device.
        let commands = match unsafe { device.allocate_command_buffers(&allocate) } {
            Ok(buffers) => buffers[0],
            Err(error) => {
                // SAFETY: nothing was allocated from the pool.
                unsafe { device.destroy_command_pool(pool, None) };
                return Err(vk_error(error));
            }
        };
        // SAFETY: valid creation info.
        let fence = match unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) } {
            Ok(fence) => fence,
            Err(error) => {
                // SAFETY: the command buffer was never submitted.
                unsafe { device.destroy_command_pool(pool, None) };
                return Err(vk_error(error));
            }
        };
        let fd = khr::external_memory_fd::Device::new(&context.instance, device);
        let mut importer = Self {
            context,
            physical,
            family,
            queue,
            pool,
            commands,
            fence,
            fd,
            foreign,
            render_node,
            formats: Vec::new(),
            max_extent: Vec::new(),
            staging: None,
            in_flight: None,
            lost: false,
        };
        importer.probe();
        if importer.formats.is_empty() {
            return Err(unsupported(
                "adapter imports no single-plane RGBA8 client DMA-BUF",
            ));
        }
        Ok(importer)
    }

    fn probe(&mut self) {
        let instance = &self.context.instance;
        for (code, format, _) in FORMATS {
            let mut entries = [vk::DrmFormatModifierPropertiesEXT::default(); 64];
            let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
                .drm_format_modifier_properties(&mut entries);
            let mut properties = vk::FormatProperties2::default().push_next(&mut list);
            // SAFETY: the modifier extension is enabled; the chain stays valid for the call.
            unsafe {
                instance.get_physical_device_format_properties2(
                    self.physical,
                    format,
                    &mut properties,
                )
            };
            let written = (list.drm_format_modifier_count as usize).min(entries.len());
            for entry in &entries[..written] {
                if entry.drm_format_modifier_plane_count != 1
                    || !entry
                        .drm_format_modifier_tiling_features
                        .contains(vk::FormatFeatureFlags::TRANSFER_SRC)
                    || self.formats.len() >= MAX_CLIENT_FORMATS
                {
                    continue;
                }
                let Some(extent) = self.importable(format, entry.drm_format_modifier) else {
                    continue;
                };
                let client = ClientFormat {
                    fourcc: code,
                    modifier: entry.drm_format_modifier,
                };
                if !self.formats.contains(&client) {
                    self.formats.push(client);
                    self.max_extent.push((client, extent));
                }
            }
        }
    }

    fn importable(&self, format: vk::Format, modifier: u64) -> Option<[u32; 2]> {
        // SAFETY: the adapter belongs to this importer's live instance.
        unsafe { importable(&self.context.instance, self.physical, format, modifier) }
    }

    /// DRM render node (`dev_t`) of the importing adapter, for linux-dmabuf feedback.
    pub fn render_node(&self) -> u64 {
        self.render_node
    }

    /// Format/modifier pairs this device can import and read.
    pub fn formats(&self) -> &[ClientFormat] {
        &self.formats
    }

    /// Marks the device lost without touching the GPU. Test support only.
    #[cfg(feature = "test-util")]
    pub fn simulate_device_loss(&mut self) {
        self.lost = true;
    }

    /// Reopens the import device on the same render node after device loss.
    ///
    /// Images imported on the lost device stay bound to it and must be
    /// re-imported; this importer forgets its staging and in-flight copy.
    /// A healthy importer is left unchanged.
    ///
    /// # Errors
    /// Returns the reopen failure when no replacement device can import.
    pub fn recover(&mut self) -> io::Result<()> {
        if !self.lost {
            return Ok(());
        }
        let replacement = Self::open(Some(self.render_node))?;
        *self = replacement;
        Ok(())
    }

    /// Whether the device was lost. A lost importer refuses all further work.
    pub fn is_lost(&self) -> bool {
        self.lost
    }

    /// Validates client parameters against the actual DMA-BUF and imports it.
    ///
    /// # Errors
    /// Returns `InvalidInput` for out-of-bounds extents, strides or offsets and
    /// `Unsupported` for formats, modifiers or allocations the device refuses.
    pub fn import(&self, buffer: &ClientBuffer<'_>) -> io::Result<ClientImage> {
        if self.lost {
            return Err(io::Error::other("client DMA-BUF device lost"));
        }
        let max_extent = self
            .max_extent
            .iter()
            .find(|(format, _)| *format == buffer.format)
            .map(|(_, extent)| *extent)
            .ok_or_else(|| unsupported("unsupported client DMA-BUF modifier"))?;
        // SAFETY: the device enabled the client extensions; the extent was probed on it.
        let imported = unsafe { import_image(&self.context.device, &self.fd, max_extent, buffer) }?;
        Ok(ClientImage(Arc::new(ImageInner {
            context: self.context.clone(),
            image: imported.image,
            memory: imported.memory,
            width: buffer.width,
            height: buffer.height,
            opaque: !imported.alpha,
            swap_rb: imported.format == vk::Format::B8G8R8A8_UNORM,
            bytes: imported.bytes,
        })))
    }

    fn retire(&mut self, timeout: Duration) -> io::Result<()> {
        if self.lost {
            return Err(io::Error::other("client DMA-BUF device lost"));
        }
        if self.in_flight.is_none() {
            return Ok(());
        }
        let nanos = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
        // SAFETY: the fence belongs to this device and was submitted with the in-flight copy.
        match unsafe {
            self.context
                .device
                .wait_for_fences(&[self.fence], true, nanos)
        } {
            Ok(()) => {
                self.in_flight = None;
                Ok(())
            }
            Err(vk::Result::TIMEOUT) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "client DMA-BUF copy did not retire",
            )),
            Err(error) => {
                self.lost = true;
                Err(vk_error(error))
            }
        }
    }

    fn staging(&mut self, bytes: u64) -> io::Result<&Staging> {
        if self
            .staging
            .as_ref()
            .is_some_and(|staging| staging.size >= bytes)
        {
            return Ok(self.staging.as_ref().expect("checked staging"));
        }
        self.drop_staging();
        let device = &self.context.device;
        let create = vk::BufferCreateInfo::default()
            .size(bytes)
            .usage(vk::BufferUsageFlags::TRANSFER_DST)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: valid creation info on the live device.
        let buffer = unsafe { device.create_buffer(&create, None) }.map_err(vk_error)?;
        // SAFETY: the buffer is live.
        let requirements = unsafe { device.get_buffer_memory_requirements(buffer) };
        // SAFETY: read-only physical device query.
        let memory_properties = unsafe {
            self.context
                .instance
                .get_physical_device_memory_properties(self.physical)
        };
        let visible = vk::MemoryPropertyFlags::HOST_VISIBLE;
        let choice = memory_properties
            .memory_types_as_slice()
            .iter()
            .enumerate()
            .filter(|(index, ty)| {
                requirements.memory_type_bits & (1 << index) != 0
                    && ty.property_flags.contains(visible)
            })
            .max_by_key(|(_, ty)| {
                ty.property_flags
                    .contains(vk::MemoryPropertyFlags::HOST_CACHED)
            })
            .map(|(index, ty)| (index as u32, ty.property_flags));
        let Some((index, flags)) = choice else {
            // SAFETY: unused buffer.
            unsafe { device.destroy_buffer(buffer, None) };
            return Err(unsupported("no host-visible readback memory"));
        };
        let allocate = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(index);
        // SAFETY: a compatible host-visible memory type.
        let memory = match unsafe { device.allocate_memory(&allocate, None) } {
            Ok(memory) => memory,
            Err(error) => {
                // SAFETY: unused buffer.
                unsafe { device.destroy_buffer(buffer, None) };
                return Err(vk_error(error));
            }
        };
        // SAFETY: binding and mapping a fresh, unused allocation.
        let mapped = unsafe {
            device.bind_buffer_memory(buffer, memory, 0).and_then(|()| {
                device.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
            })
        };
        let mapped = match mapped {
            Ok(mapped) => mapped.cast::<u8>(),
            Err(error) => {
                // SAFETY: unused resources.
                unsafe {
                    device.destroy_buffer(buffer, None);
                    device.free_memory(memory, None);
                }
                return Err(vk_error(error));
            }
        };
        self.staging = Some(Staging {
            buffer,
            memory,
            size: bytes,
            coherent: flags.contains(vk::MemoryPropertyFlags::HOST_COHERENT),
            mapped,
        });
        Ok(self.staging.as_ref().expect("installed staging"))
    }

    fn drop_staging(&mut self) {
        if let Some(staging) = self.staging.take() {
            // SAFETY: callers retire every submission before replacing staging.
            unsafe {
                self.context.device.destroy_buffer(staging.buffer, None);
                self.context.device.free_memory(staging.memory, None);
            }
        }
    }

    /// Copies `region` into `out` as tightly packed RGBA bytes.
    ///
    /// The client's rendering must be complete. This call returns after its own
    /// GPU copy has retired, so the caller may release the client buffer.
    ///
    /// # Errors
    /// Returns `InvalidInput` for an empty or out-of-bounds region, `TimedOut` if
    /// the copy did not retire within one second, and other errors for device loss.
    pub fn read(
        &mut self,
        image: &ClientImage,
        region: Region,
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
        if !Arc::ptr_eq(&image.0.context, &self.context) {
            return Err(invalid("client DMA-BUF imported on another device"));
        }
        let fits = |start: u32, len: u32, limit: u32| {
            len > 0 && start.checked_add(len).is_some_and(|end| end <= limit)
        };
        if !fits(region.x, region.width, image.0.width)
            || !fits(region.y, region.height, image.0.height)
        {
            return Err(invalid("client DMA-BUF region exceeds its image"));
        }
        self.retire(COPY_TIMEOUT)?;
        let bytes = u64::from(region.width) * u64::from(region.height) * 4;
        let staging = self.staging(bytes)?;
        let (buffer, memory, coherent, mapped) = (
            staging.buffer,
            staging.memory,
            staging.coherent,
            staging.mapped,
        );
        let context = self.context.clone();
        let device = &context.device;
        let external = if self.foreign {
            vk::QUEUE_FAMILY_FOREIGN_EXT
        } else {
            vk::QUEUE_FAMILY_EXTERNAL
        };
        let range = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(1);
        // Client images live in GENERAL outside this device. Acquire them for one
        // transfer read and return them without changing their contents.
        let acquire = vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::empty())
            .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
            .old_layout(vk::ImageLayout::GENERAL)
            .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
            .src_queue_family_index(external)
            .dst_queue_family_index(self.family)
            .image(image.0.image)
            .subresource_range(range);
        let release = vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_READ)
            .dst_access_mask(vk::AccessFlags::empty())
            .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
            .new_layout(vk::ImageLayout::GENERAL)
            .src_queue_family_index(self.family)
            .dst_queue_family_index(external)
            .image(image.0.image)
            .subresource_range(range);
        let host = vk::BufferMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::HOST_READ)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .buffer(buffer)
            .size(bytes);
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
        let commands = [self.commands];
        let submit = vk::SubmitInfo::default().command_buffers(&commands);
        // SAFETY: the previous submission retired, so the command buffer, fence and
        // staging buffer are idle. The image and buffer are live on this device.
        let submitted = unsafe {
            device
                .reset_fences(&[self.fence])
                .and_then(|()| {
                    device.reset_command_buffer(self.commands, vk::CommandBufferResetFlags::empty())
                })
                .and_then(|()| {
                    device.begin_command_buffer(
                        self.commands,
                        &vk::CommandBufferBeginInfo::default()
                            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                    )
                })
                .and_then(|()| {
                    device.cmd_pipeline_barrier(
                        self.commands,
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &[acquire],
                    );
                    device.cmd_copy_image_to_buffer(
                        self.commands,
                        image.0.image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        buffer,
                        &[copy],
                    );
                    device.cmd_pipeline_barrier(
                        self.commands,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::HOST | vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[host],
                        &[release],
                    );
                    device.end_command_buffer(self.commands)
                })
                .and_then(|()| device.queue_submit(self.queue, &[submit], self.fence))
        };
        if let Err(error) = submitted {
            if error == vk::Result::ERROR_DEVICE_LOST {
                self.lost = true;
            }
            return Err(vk_error(error));
        }
        self.in_flight = Some(image.clone());
        self.retire(COPY_TIMEOUT)?;
        if !coherent {
            let range = vk::MappedMemoryRange::default()
                .memory(memory)
                .size(vk::WHOLE_SIZE);
            // SAFETY: the mapped allocation is idle after the fence wait.
            unsafe { device.invalidate_mapped_memory_ranges(&[range]) }.map_err(vk_error)?;
        }
        let len = bytes as usize;
        // SAFETY: the mapping covers at least `bytes`, the copy retired, and no other
        // reference to the staging memory exists while `&mut self` is held.
        let source = unsafe { std::slice::from_raw_parts(mapped.cast_const(), len) };
        out.clear();
        out.extend_from_slice(source);
        convert(out, image.0.swap_rb, image.0.opaque);
        Ok(())
    }
}

fn convert(pixels: &mut [u8], swap_rb: bool, opaque: bool) {
    if !swap_rb && !opaque {
        return;
    }
    for pixel in pixels.as_chunks_mut::<4>().0 {
        if swap_rb {
            pixel.swap(0, 2);
        }
        if opaque {
            pixel[3] = u8::MAX;
        }
    }
}

impl Drop for Importer {
    fn drop(&mut self) {
        // Retire any in-flight copy before releasing its resources. A lost device
        // reports that promptly, and one marked lost by recovery may still run.
        if self.in_flight.is_some() {
            // SAFETY: the queue belongs to this device and this importer is its only user.
            let _ = unsafe { self.context.device.queue_wait_idle(self.queue) };
        }
        self.in_flight = None;
        self.drop_staging();
        // SAFETY: no submission remains in flight.
        unsafe {
            self.context.device.destroy_fence(self.fence, None);
            self.context.device.destroy_command_pool(self.pool, None);
        }
    }
}

/// Reports whether `fd` has no pending writers, without blocking.
///
/// A DMA-BUF is readable once all of its implicit write fences have signaled.
/// Errors and hangups count as ready so that a failed producer cannot stall its
/// own commit forever; the subsequent copy then reflects whatever the buffer holds.
pub fn writers_done(fd: BorrowedFd<'_>) -> bool {
    let mut query = libc::pollfd {
        fd: fd.as_fd().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one live pollfd with zero timeout.
    match unsafe { libc::poll(&mut query, 1, 0) } {
        1 => true,
        0 => false,
        _ => io::Error::last_os_error().kind() != io::ErrorKind::Interrupted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fourcc_codes_match_drm() {
        assert_eq!(fourcc::ARGB8888, 0x3432_5241);
        assert_eq!(fourcc::XRGB8888, 0x3432_5258);
        assert_eq!(fourcc::ABGR8888, 0x3432_4241);
        assert_eq!(fourcc::XBGR8888, 0x3432_4258);
    }

    #[test]
    fn conversion_produces_rgba_and_forces_opaque_alpha() {
        let mut bgra = vec![1, 2, 3, 4, 5, 6, 7, 8];
        convert(&mut bgra, true, false);
        assert_eq!(bgra, [3, 2, 1, 4, 7, 6, 5, 8]);
        let mut xbgr = vec![1, 2, 3, 0];
        convert(&mut xbgr, false, true);
        assert_eq!(xbgr, [1, 2, 3, 255]);
        let mut xrgb = vec![1, 2, 3, 0];
        convert(&mut xrgb, true, true);
        assert_eq!(xrgb, [3, 2, 1, 255]);
    }

    #[test]
    fn readiness_tracks_a_pipe_like_descriptor() {
        let mut fds = [0; 2];
        // SAFETY: creates two owned descriptors.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: both descriptors were just created and are owned here.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        assert!(!writers_done(read.as_fd()));
        // SAFETY: writes one byte to the owned pipe.
        assert_eq!(
            unsafe { libc::write(write.as_raw_fd(), [1u8].as_ptr().cast(), 1) },
            1
        );
        assert!(writers_done(read.as_fd()));
    }
}

#[cfg(feature = "test-util")]
#[path = "client_testing.rs"]
pub mod testing;
