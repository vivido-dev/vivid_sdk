//! Client DMA-BUFs from a nested Wayland display, copied on the GUI's own device.
//!
//! The display holds each client buffer until the copy that reads it retires,
//! so the GUI never samples memory the client may be rewriting.

use crate::dmabuf_surface::Retirement;
use gpui::{LinuxSurface, LinuxSurfaceTexture};
use parking_lot::Mutex;
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use vivid_gpu_share::dmabuf::{
    client::{DeviceImport, OwnedClientBuffer},
    vk,
};
use wgpu::hal::api::Vulkan;

/// The DRM render node (`dev_t`) of the most recent GUI device opened with
/// DMA-BUF import, or `None` before one exists or when the adapter reports none.
///
/// A nested display that imports client buffers on this node lets the GUI copy
/// them without crossing adapters.
pub fn gui_render_node() -> Option<u64> {
    match GUI_RENDER_NODE.load(Ordering::Acquire) {
        0 => None,
        node => Some(node),
    }
}

static GUI_RENDER_NODE: AtomicU64 = AtomicU64::new(0);

pub(crate) fn record_render_node(adapter: &wgpu::Adapter) {
    GUI_RENDER_NODE.store(render_node(adapter).unwrap_or(0), Ordering::Release);
}

/// Returns the DRM render node (`dev_t`) of an adapter that reports one.
pub(crate) fn render_node(adapter: &wgpu::Adapter) -> Option<u64> {
    use vivid_gpu_share::dmabuf::vk::EXT_PHYSICAL_DEVICE_DRM_NAME;
    // SAFETY: read-only properties of this live adapter.
    unsafe {
        adapter.as_hal::<Vulkan>().and_then(|native| {
            if !native
                .physical_device_capabilities()
                .supports_extension(EXT_PHYSICAL_DEVICE_DRM_NAME)
            {
                return None;
            }
            let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
            let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
            native
                .shared_instance()
                .raw_instance()
                .get_physical_device_properties2(native.raw_physical_device(), &mut properties);
            (drm.has_render == vk::TRUE).then(|| {
                let (major, minor) = (drm.render_major as u64, drm.render_minor as u64);
                // glibc's dev_t encoding.
                ((major & 0xffff_f000) << 32)
                    | ((major & 0xfff) << 8)
                    | ((minor & 0xffff_ff00) << 12)
                    | (minor & 0xff)
            })
        })
    }
}

/// GUI textures reused by one pane's successive client buffers.
#[derive(Debug, Default)]
pub struct ClientTextures {
    current: Mutex<Option<Arc<ClientTexture>>>,
    copies: AtomicU64,
}

impl ClientTextures {
    /// Returns the number of client buffers copied on the GUI device.
    pub fn copies(&self) -> u64 {
        self.copies.load(Ordering::Acquire)
    }

    fn acquire(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        size: [u32; 2],
        format: wgpu::TextureFormat,
        opaque: bool,
    ) -> io::Result<(Arc<ClientTexture>, bool)> {
        let mut current = self.current.lock();
        if let Some(texture) = current.as_ref().filter(|texture| {
            &texture.device == device
                && &texture.queue == queue
                && [texture.texture.width(), texture.texture.height()] == size
                && texture.texture.format() == format
                && texture.opaque.is_some() == opaque
        }) {
            return Ok((texture.clone(), false));
        }
        let texture = Arc::new(ClientTexture::new(device, queue, size, format, opaque)?);
        *current = Some(texture.clone());
        Ok((texture, true))
    }
}

/// One delivered client buffer, copied to a GUI texture when first drawn.
pub struct ClientDmabufSurface {
    dimensions: [u32; 2],
    textures: Arc<ClientTextures>,
    pending: Mutex<Option<Arc<OwnedClientBuffer>>>,
    current: Mutex<Option<Arc<ClientTexture>>>,
    submissions: Arc<AtomicU64>,
    failed: AtomicBool,
    failure: Mutex<Option<String>>,
}

impl std::fmt::Debug for ClientDmabufSurface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientDmabufSurface")
            .field("failed", &self.failed.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl ClientDmabufSurface {
    /// Wraps a delivered buffer. `textures` carries the pane's GUI texture.
    pub fn new(buffer: Arc<OwnedClientBuffer>, textures: Arc<ClientTextures>) -> Self {
        Self {
            dimensions: buffer.size(),
            textures,
            pending: Mutex::new(Some(buffer)),
            current: Mutex::new(None),
            submissions: Arc::new(AtomicU64::new(0)),
            failed: AtomicBool::new(false),
            failure: Mutex::new(None),
        }
    }

    /// Physical pixel extent of the client buffer.
    pub fn dimensions(&self) -> [u32; 2] {
        self.dimensions
    }

    /// Returns how many submitted draws sampled this surface's copy.
    pub fn submissions(&self) -> u64 {
        self.submissions.load(Ordering::Acquire)
    }

    /// Whether the GUI device could not import or copy the buffer.
    ///
    /// The owner should fall back to host readback for later frames.
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// Why the copy failed, once [`Self::failed`] reports it.
    pub fn failure(&self) -> Option<String> {
        self.failure.lock().clone()
    }

    fn copy(
        &self,
        buffer: Arc<OwnedClientBuffer>,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> io::Result<Arc<ClientTexture>> {
        // SAFETY: all device handles come from this live wgpu Vulkan device.
        let native = unsafe { device.as_hal::<Vulkan>() }.ok_or(io::ErrorKind::Unsupported)?;
        // SAFETY: compare live native device handles only.
        let gpu_queue = unsafe { queue.as_hal::<Vulkan>() }.ok_or(io::ErrorKind::Unsupported)?;
        if gpu_queue.raw_device().handle() != native.raw_device().handle() {
            return Err(io::Error::other(
                "GUI queue belongs to a different Vulkan device",
            ));
        }
        drop(gpu_queue);
        // SAFETY: the instance, adapter and device are this wgpu device's own, and
        // `enabled_device_extensions` lists exactly the names it was opened with.
        let import = unsafe {
            DeviceImport::borrow(
                native.shared_instance().raw_instance(),
                native.raw_physical_device(),
                native.raw_device(),
                native.enabled_device_extensions(),
            )
        }?;
        let image = import.import(&buffer)?;
        // SAFETY: the wgpu device owns this exact Vulkan logical device and instance.
        let image = unsafe { image.retain_device(device.clone()) };
        let family = native.queue_family_index();
        drop(native);
        let format = if image.format() == vk::Format::B8G8R8A8_UNORM {
            wgpu::TextureFormat::Bgra8Unorm
        } else {
            wgpu::TextureFormat::Rgba8Unorm
        };
        let (texture, fresh) =
            self.textures
                .acquire(device, queue, image.size(), format, buffer.opaque())?;
        let mut commands = Vec::with_capacity(3);
        let mut encoder = device.create_command_encoder(&Default::default());
        if fresh {
            // A raw Vulkan write isn't tracked by wgpu's initialization logic.
            // Initialize once so a later sample can't clear the copied pixels.
            let view = texture.texture.create_view(&Default::default());
            drop(encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("client-dmabuf-init"),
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
                texture: &texture.texture,
                selector: None,
                state: wgpu::TextureUses::COPY_DST,
            }),
        );
        commands.push(encoder.finish());
        // wgpu requires a distinct command encoder for raw Vulkan recording.
        let mut encoder = device.create_command_encoder(&Default::default());
        // SAFETY: the source and destination belong to this device. The display
        // applied the commit only after the client's writes completed, and it keeps
        // the buffer until this copy retires. wgpu placed the destination in
        // TRANSFER_DST_OPTIMAL and keeps ownership of it.
        unsafe {
            let native = device
                .as_hal::<Vulkan>()
                .ok_or(io::ErrorKind::Unsupported)?;
            let dst = texture
                .texture
                .as_hal::<Vulkan>()
                .ok_or(io::ErrorKind::Unsupported)?;
            let range = vk::ImageSubresourceLayers::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .layer_count(1);
            let [width, height] = image.size();
            let region = vk::ImageCopy::default()
                .src_subresource(range)
                .dst_subresource(range)
                .extent(vk::Extent3D {
                    width,
                    height,
                    depth: 1,
                });
            encoder.as_hal_mut::<Vulkan, _, _>(|cmd| {
                let cmd = cmd.ok_or(io::ErrorKind::Unsupported)?.raw_handle();
                image.begin_access(cmd, family);
                native.raw_device().cmd_copy_image(
                    cmd,
                    image.raw(),
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    dst.raw_handle(),
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[region],
                );
                image.end_access(cmd, family);
                io::Result::Ok(())
            })?;
        }
        commands.push(encoder.finish());
        if let Some(opaque) = &texture.opaque {
            // The fourth byte of X formats is undefined; only alpha is written.
            let mut encoder = device.create_command_encoder(&Default::default());
            let view = texture.texture.create_view(&Default::default());
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("client-dmabuf-opaque"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(opaque);
            pass.draw(0..3, 0..1);
            drop(pass);
            commands.push(encoder.finish());
        }
        queue.submit(commands);
        // Dropping the image and the buffer after retirement lets the display
        // release the client's wl_buffer.
        texture
            .retirement
            .after_submission(queue, move || drop((image, buffer)));
        self.textures.copies.fetch_add(1, Ordering::AcqRel);
        Ok(texture)
    }
}

impl LinuxSurface for ClientDmabufSurface {
    fn texture(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Option<Arc<dyn LinuxSurfaceTexture>> {
        if self.failed() {
            return None;
        }
        let mut current = self.current.lock();
        if let Some(buffer) = self.pending.lock().take() {
            match self.copy(buffer, device, queue) {
                Ok(texture) => *current = Some(texture),
                Err(error) => {
                    log::debug!("client DMA-BUF copy failed: {error}");
                    *self.failure.lock() = Some(error.to_string());
                    self.failed.store(true, Ordering::Release);
                    *current = None;
                }
            }
        }
        let texture = current.as_ref()?.clone();
        if &texture.device != device || &texture.queue != queue {
            return None;
        }
        Some(Arc::new(Lease {
            texture,
            submissions: self.submissions.clone(),
        }))
    }
}

#[derive(Debug)]
struct Lease {
    texture: Arc<ClientTexture>,
    submissions: Arc<AtomicU64>,
}

impl LinuxSurfaceTexture for Lease {
    fn current(&self) -> Option<&wgpu::Texture> {
        Some(&self.texture.texture)
    }
    fn submitted(&self) {
        self.submissions.fetch_add(1, Ordering::Release);
    }
}

#[derive(Debug)]
struct ClientTexture {
    device: wgpu::Device,
    queue: wgpu::Queue,
    texture: wgpu::Texture,
    opaque: Option<wgpu::RenderPipeline>,
    retirement: Retirement,
}

impl ClientTexture {
    fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        [width, height]: [u32; 2],
        format: wgpu::TextureFormat,
        opaque: bool,
    ) -> io::Result<Self> {
        if width.max(height) > device.limits().max_texture_dimension_2d {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("client-dmabuf-copy"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            dimension: wgpu::TextureDimension::D2,
            mip_level_count: 1,
            sample_count: 1,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        Ok(Self {
            device: device.clone(),
            queue: queue.clone(),
            texture,
            opaque: opaque.then(|| opaque_pipeline(device, format)),
            retirement: Retirement::new(device.clone())?,
        })
    }
}

/// Writes alpha one over the whole target and leaves the color channels intact.
fn opaque_pipeline(device: &wgpu::Device, format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("client-dmabuf-opaque"),
        source: wgpu::ShaderSource::Wgsl(
            "@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
                let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
                return vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
            }
            @fragment fn fs() -> @location(0) vec4<f32> {
                return vec4<f32>(0.0, 0.0, 0.0, 1.0);
            }"
            .into(),
        ),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("client-dmabuf-opaque"),
        layout: None,
        vertex: wgpu::VertexState {
            module: &module,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALPHA,
            })],
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}

#[cfg(test)]
mod tests;
