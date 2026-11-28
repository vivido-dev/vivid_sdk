//! Immutable premultiplied posters for the native Linux renderer.

use super::{LinuxSurface, LinuxSurfaceTexture};
use crate::{DevicePixels, ImageId, size, validate_offscreen_size};
use anyhow::{Result, ensure};
use parking_lot::Mutex;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

/// Counts pixel payloads submitted by one owner's posters to the GUI queue.
#[derive(Debug, Default)]
pub struct RgbaUploads(Mutex<[u64; 4]>);

impl RgbaUploads {
    /// Returns full writes, full bytes, partial writes and partial bytes.
    pub fn counts(&self) -> [u64; 4] {
        *self.0.lock()
    }

    fn record(&self, partial: bool, bytes: usize) {
        let mut counts = self.0.lock();
        let index = if partial { 2 } else { 0 };
        counts[index] = counts[index].saturating_add(1);
        counts[index + 1] = counts[index + 1].saturating_add(bytes as u64);
    }
}

#[derive(Debug)]
struct Resident {
    submissions: Arc<AtomicU64>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    texture: wgpu::Texture,
}

impl LinuxSurfaceTexture for Resident {
    fn current(&self) -> Option<&wgpu::Texture> {
        Some(&self.texture)
    }
    fn submitted(&self) {
        self.submissions.fetch_add(1, Ordering::Release);
    }
}

#[derive(Debug, Default)]
struct Cache {
    base: Option<(Arc<Resident>, [u32; 4])>,
    current: Option<Arc<Resident>>,
}

/// One immutable RGBA poster, optionally uploaded from its resident predecessor.
pub struct RgbaSurface {
    submissions: Arc<AtomicU64>,
    id: ImageId,
    dimensions: [u32; 2],
    rgba: Arc<[u8]>,
    uploads: Arc<RgbaUploads>,
    cache: Mutex<Cache>,
}

impl std::fmt::Debug for RgbaSurface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RgbaSurface")
            .field("id", &self.id)
            .field("dimensions", &self.dimensions)
            .finish_non_exhaustive()
    }
}

impl RgbaSurface {
    /// Creates a poster and optionally seeds its GPU texture from a matching base.
    ///
    /// Pixels must be tightly packed, premultiplied RGBA. A region is
    /// `[x, y, width, height]` in these physical pixels. The caller establishes
    /// the source delivery identity. A missing, foreign or nonresident base
    /// uses the complete new poster.
    ///
    /// # Errors
    /// Returns an error for invalid extents, storage or damage coordinates.
    pub fn new(
        dimensions: [u32; 2],
        rgba: Arc<[u8]>,
        damage: Option<(&Self, [u32; 4])>,
        uploads: Arc<RgbaUploads>,
    ) -> Result<Self> {
        let [w, h] = dimensions;
        let bytes = validate_offscreen_size(size(
            DevicePixels(i32::try_from(w)?),
            DevicePixels(i32::try_from(h)?),
        ))?;
        ensure!(rgba.len() == bytes, "invalid RGBA poster length");
        let mut base = None;
        if let Some((previous, rect @ [x, y, width, height])) = damage {
            ensure!(
                width > 0
                    && height > 0
                    && x.checked_add(width).is_some_and(|r| r <= w)
                    && y.checked_add(height).is_some_and(|b| b <= h),
                "invalid RGBA damage bounds"
            );
            if dimensions == previous.dimensions && Arc::ptr_eq(&previous.uploads, &uploads) {
                base = previous
                    .cache
                    .lock()
                    .current
                    .clone()
                    .map(|texture| (texture, rect));
            }
        }
        Ok(Self {
            submissions: Arc::default(),
            id: ImageId::next(),
            dimensions,
            rgba,
            uploads,
            cache: Mutex::new(Cache {
                base,
                current: None,
            }),
        })
    }

    /// Identifies the poster independently of GPU device replacement.
    pub fn id(&self) -> ImageId {
        self.id
    }
    /// Returns a sequence number advanced after a draw samples this poster.
    pub fn submissions(&self) -> u64 {
        self.submissions.load(Ordering::Acquire)
    }
    /// Returns the poster's physical pixel dimensions.
    pub fn dimensions(&self) -> [u32; 2] {
        self.dimensions
    }
    /// Returns the original premultiplied RGBA poster.
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }
}

impl LinuxSurface for RgbaSurface {
    fn texture(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Option<Arc<dyn LinuxSurfaceTexture>> {
        let mut cache = self.cache.lock();
        if let Some(current) = &cache.current
            && current.device == *device
            && current.queue == *queue
        {
            return Some(current.clone());
        }
        let [width, height] = self.dimensions;
        if width.max(height) > device.limits().max_texture_dimension_2d {
            return None;
        }
        let extent = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("RGBA poster"),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        // Each new scene writes a fresh texture. A retained older scene can be
        // redrawn after this submission without observing newer pixels.
        let mut dest = texture.as_image_copy();
        let mut written = extent;
        let packed;
        let bytes = if let Some((base, [x, y, w, h])) = cache
            .base
            .take()
            .filter(|(b, _)| b.device == *device && b.queue == *queue)
        {
            let mut encoder = device.create_command_encoder(&Default::default());
            encoder.copy_texture_to_texture(base.texture.as_image_copy(), dest, extent);
            queue.submit([encoder.finish()]);
            dest.origin = wgpu::Origin3d { x, y, z: 0 };
            written.width = w;
            written.height = h;
            let row = w as usize * 4;
            let stride = width as usize * 4;
            let mut region = Vec::with_capacity(row * h as usize);
            for line in y..y + h {
                let start = line as usize * stride + x as usize * 4;
                region.extend_from_slice(&self.rgba[start..start + row]);
            }
            packed = region;
            packed.as_slice()
        } else {
            &self.rgba
        };
        queue.write_texture(
            dest,
            bytes,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(written.width * 4),
                rows_per_image: None,
            },
            written,
        );
        self.uploads.record(written != extent, bytes.len());
        let resident = Arc::new(Resident {
            submissions: self.submissions.clone(),
            device: device.clone(),
            queue: queue.clone(),
            texture,
        });
        cache.current = Some(resident.clone());
        Some(resident)
    }
}
