use super::*;
use crate::WgpuContext;
use std::time::{Duration, Instant};
use vivid_gpu_share::dmabuf::client::{Importer, Region, fourcc, testing::Producer};

/// Opens a GUI device with DMA-BUF import and returns its DRM render node.
fn gui_device() -> (wgpu::Device, wgpu::Queue, u64) {
    let (context, _) = WgpuContext::new_headless().unwrap();
    let (device, queue) =
        crate::wgpu_context::open_dmabuf_device(&context.adapter, &Default::default()).unwrap();
    // SAFETY: read-only properties of this device's own adapter.
    let node = unsafe {
        let native = device.as_hal::<Vulkan>().unwrap();
        let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
        let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
        native
            .shared_instance()
            .raw_instance()
            .get_physical_device_properties2(native.raw_physical_device(), &mut properties);
        makedev(drm.render_major as u64, drm.render_minor as u64)
    };
    (device, queue, node)
}

/// glibc's `dev_t` encoding.
fn makedev(major: u64, minor: u64) -> u64 {
    ((major & 0xffff_f000) << 32)
        | ((major & 0xfff) << 8)
        | ((minor & 0xffff_ff00) << 12)
        | (minor & 0xff)
}

fn region(x: u32, y: u32, width: u32, height: u32) -> Region {
    Region {
        x,
        y,
        width,
        height,
    }
}

/// Reads a texture back as RGBA, whatever its byte order.
fn read(device: &wgpu::Device, queue: &wgpu::Queue, texture: &wgpu::Texture) -> Vec<u8> {
    let [width, height] = [texture.width(), texture.height()];
    let row = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let staging = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(row * height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &staging,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: Some(height),
            },
        },
        texture.size(),
    );
    queue.submit([encoder.finish()]);
    staging.slice(..).map_async(wgpu::MapMode::Read, |_| ());
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    let mapped = staging.slice(..).get_mapped_range().unwrap();
    let bgra = texture.format() == wgpu::TextureFormat::Bgra8Unorm;
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        let start = (y * row) as usize;
        for pixel in mapped[start..start + (width * 4) as usize].chunks_exact(4) {
            if bgra {
                pixels.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
            } else {
                pixels.extend_from_slice(pixel);
            }
        }
    }
    pixels
}

fn pixel(pixels: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let at = ((y * width + x) * 4) as usize;
    pixels[at..at + 4].try_into().unwrap()
}

fn settle(device: &wgpu::Device, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        let _ = device.poll(wgpu::PollType::Poll);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "copy never retired"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
#[ignore = "requires a Vulkan adapter with DRM render-node identity and DMA-BUF import"]
fn client_buffers_copy_exact_pixels_and_retire_on_the_gui_device() {
    let (device, queue, node) = gui_device();
    let importer = Importer::open(Some(node)).unwrap();
    let producer = Producer::open(node).unwrap();
    let textures = Arc::new(ClientTextures::default());
    for (code, alpha) in [
        (fourcc::ARGB8888, 200),
        (fourcc::XRGB8888, 255),
        (fourcc::ABGR8888, 200),
        (fourcc::XBGR8888, 255),
    ] {
        let modifiers: Vec<_> = importer
            .formats()
            .iter()
            .filter(|format| format.fourcc == code)
            .map(|format| format.modifier)
            .collect();
        let exported = producer.allocate(64, 48, code, &modifiers).unwrap();
        producer
            .write(&exported, region(0, 0, 64, 48), [10, 20, 30, 200])
            .unwrap();
        producer
            .write(&exported, region(8, 4, 16, 12), [200, 100, 50, 200])
            .unwrap();
        let buffer = Arc::new(OwnedClientBuffer::new(&exported.describe()).unwrap());
        let surface = ClientDmabufSurface::new(buffer.clone(), textures.clone());
        let lease = surface.texture(&device, &queue).expect("client copy");
        assert!(!surface.failed());
        let pixels = read(&device, &queue, lease.current().unwrap());
        assert_eq!(pixel(&pixels, 64, 0, 0), [10, 20, 30, alpha], "{code:#x}");
        assert_eq!(pixel(&pixels, 64, 63, 47), [10, 20, 30, alpha], "{code:#x}");
        assert_eq!(pixel(&pixels, 64, 8, 4), [200, 100, 50, alpha], "{code:#x}");
        assert_eq!(
            pixel(&pixels, 64, 23, 15),
            [200, 100, 50, alpha],
            "{code:#x}"
        );
        assert_eq!(pixel(&pixels, 64, 24, 16), [10, 20, 30, alpha], "{code:#x}");
        // The display may release the client buffer once the copy retired.
        settle(&device, || Arc::strong_count(&buffer) == 1);
        // A second draw of the same delivery samples the copy without recopying.
        let copies = textures.copies();
        let again = surface.texture(&device, &queue).unwrap();
        assert_eq!(textures.copies(), copies);
        assert!(std::ptr::eq(
            again.current().unwrap(),
            lease.current().unwrap()
        ));
    }
    assert_eq!(textures.copies(), 4);
}

#[test]
#[ignore = "requires a Vulkan adapter with DRM render-node identity and DMA-BUF import"]
fn successive_buffers_reuse_the_pane_texture() {
    let (device, queue, node) = gui_device();
    let importer = Importer::open(Some(node)).unwrap();
    let producer = Producer::open(node).unwrap();
    let modifiers: Vec<_> = importer
        .formats()
        .iter()
        .filter(|format| format.fourcc == fourcc::ARGB8888)
        .map(|format| format.modifier)
        .collect();
    let textures = Arc::new(ClientTextures::default());
    let first = producer
        .allocate(32, 16, fourcc::ARGB8888, &modifiers)
        .unwrap();
    let second = producer
        .allocate(32, 16, fourcc::ARGB8888, &modifiers)
        .unwrap();
    producer
        .write(&first, region(0, 0, 32, 16), [255, 0, 0, 255])
        .unwrap();
    producer
        .write(&second, region(0, 0, 32, 16), [0, 0, 255, 255])
        .unwrap();
    let a = ClientDmabufSurface::new(
        Arc::new(OwnedClientBuffer::new(&first.describe()).unwrap()),
        textures.clone(),
    );
    let b = ClientDmabufSurface::new(
        Arc::new(OwnedClientBuffer::new(&second.describe()).unwrap()),
        textures.clone(),
    );
    let first_texture = a.texture(&device, &queue).unwrap();
    let second_texture = b.texture(&device, &queue).unwrap();
    assert!(std::ptr::eq(
        first_texture.current().unwrap(),
        second_texture.current().unwrap()
    ));
    let pixels = read(&device, &queue, second_texture.current().unwrap());
    assert!(pixels.chunks_exact(4).all(|p| p == [0, 0, 255, 255]));
    // A different extent gets its own texture.
    let larger = producer
        .allocate(48, 16, fourcc::ARGB8888, &modifiers)
        .unwrap();
    producer
        .write(&larger, region(0, 0, 48, 16), [0, 255, 0, 255])
        .unwrap();
    let c = ClientDmabufSurface::new(
        Arc::new(OwnedClientBuffer::new(&larger.describe()).unwrap()),
        textures.clone(),
    );
    let third = c.texture(&device, &queue).unwrap();
    assert_eq!(third.current().unwrap().width(), 48);
    assert_eq!(textures.copies(), 3);
}

#[test]
#[ignore = "requires two Vulkan adapters with DRM render nodes"]
fn a_buffer_from_another_adapter_fails_without_holding_it() {
    let (device, queue, node) = gui_device();
    let other = [128u64, 129]
        .into_iter()
        .map(|minor| makedev(226, minor))
        .find(|candidate| *candidate != node)
        .unwrap();
    let Ok(producer) = Producer::open(other) else {
        eprintln!("no second adapter");
        return;
    };
    let foreign = producer.allocate(32, 16, fourcc::ARGB8888, &[0]).unwrap();
    let buffer = Arc::new(OwnedClientBuffer::new(&foreign.describe()).unwrap());
    let surface = ClientDmabufSurface::new(buffer.clone(), Arc::default());
    assert!(surface.texture(&device, &queue).is_none());
    assert!(surface.failed());
    assert_eq!(Arc::strong_count(&buffer), 1);
    assert!(surface.texture(&device, &queue).is_none());
}
