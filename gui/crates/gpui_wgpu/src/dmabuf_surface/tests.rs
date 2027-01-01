use super::*;
use crate::{WgpuContext, WgpuHeadlessRenderer};
use gpui::{Bounds, ContentMask, PaintSurface, PlatformHeadlessRenderer, Scene, point, size};
use vivid_gpu_share::dmabuf::Budget;

fn publish(
    pool: &Pool,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    color: [f32; 4],
) -> (FrameKey, Pending) {
    produce(pool, device, queue, color, false)
}

fn produce(
    pool: &Pool,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    color: [f32; 4],
    cancelled: bool,
) -> (FrameKey, Pending) {
    // SAFETY: the fixture uses the WGPU logical device with its actual enabled names.
    let native = unsafe { device.as_hal::<Vulkan>() }.unwrap();
    let sharing = unsafe {
        dmabuf::Device::borrow(
            native.shared_instance().raw_instance(),
            native.raw_physical_device(),
            native.raw_device(),
            native.enabled_device_extensions(),
        )
    }
    .unwrap();
    let (mut image, ticket) = pool
        .allocate(&sharing, 2, 2, vk::Format::R8G8B8A8_UNORM)
        .unwrap();
    let mut encoder = device.create_command_encoder(&Default::default());
    // SAFETY: the command buffer belongs to the producer. Initialize the complete
    // subresource and release ownership before signaling the external semaphore.
    unsafe {
        encoder.as_hal_mut::<Vulkan, _, _>(|cmd| {
            let cmd = cmd.unwrap().raw_handle();
            image.begin_access(cmd, native.queue_family_index());
            native.raw_device().cmd_clear_color_image(
                cmd,
                image.raw(),
                vk::ImageLayout::GENERAL,
                &vk::ClearColorValue { float32: color },
                &[vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .level_count(1)
                    .layer_count(1)],
            );
            image.end_access(cmd, native.queue_family_index());
        });
    }
    queue.submit([encoder.finish()]);
    // SAFETY: borrow the matching queue to stage the already-ordered signal.
    let hal_queue = unsafe { queue.as_hal::<Vulkan>() }.unwrap();
    let signal = image.signal_semaphore();
    hal_queue.add_signal_semaphore(signal, None);
    let marker = queue.submit([]);
    assert!(!hal_queue.remove_signal_semaphore(signal));
    device
        .poll(wgpu::PollType::Wait {
            submission_index: Some(marker),
            timeout: Some(TIMEOUT),
        })
        .unwrap();
    // SAFETY: the GPU completed the full write, release barrier and signal.
    let key = image.key().clone();
    let pending = if cancelled {
        // SAFETY: the write is complete and cancellation never publishes its signal.
        unsafe { ticket.publish_after_completion(image, drop) }
    } else {
        unsafe { ticket.publish(&mut image) }.unwrap()
    };
    (key, pending)
}

fn scene(left: &Arc<DmabufSurface>, right: &Arc<DmabufSurface>) -> Scene {
    row([left.clone(), right.clone()])
}

/// Places surfaces side by side in clipped 8×8 cells.
fn row<const N: usize>(surfaces: [Arc<dyn LinuxSurface>; N]) -> Scene {
    let mut scene = Scene::default();
    for (index, surface) in surfaces.into_iter().enumerate() {
        let x = index as f32 * 8.;
        let bounds = Bounds::new(point(x.into(), 0.0.into()), size(8.0.into(), 8.0.into()));
        let clip = Bounds::new(
            point((x + 1.).into(), 1.0.into()),
            size(6.0.into(), 6.0.into()),
        );
        scene.insert_primitive(PaintSurface {
            order: 0,
            bounds,
            content_mask: ContentMask { bounds: clip },
            opacity: 1.,
            linux_surface: surface,
        });
    }
    scene.finish();
    scene
}

fn settle(mut predicate: impl FnMut() -> bool) {
    let start = Instant::now();
    while !predicate() {
        assert!(start.elapsed() < TIMEOUT);
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Holds a queue's later submissions until released or dropped.
struct Hold {
    device: wgpu::Device,
    semaphore: vk::Semaphore,
}
impl Hold {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        // SAFETY: the semaphore belongs to this live device, which wgpu opens with
        // timeline semaphores. Each wgpu submission waits for the one before it.
        let semaphore = unsafe {
            let native = device.as_hal::<Vulkan>().unwrap();
            let mut kind =
                vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
            let info = vk::SemaphoreCreateInfo::default().push_next(&mut kind);
            let semaphore = native.raw_device().create_semaphore(&info, None).unwrap();
            queue.as_hal::<Vulkan>().unwrap().add_wait_semaphore(
                semaphore,
                Some(1),
                vk::PipelineStageFlags::ALL_COMMANDS,
            );
            semaphore
        };
        queue.submit([]);
        Self {
            device: device.clone(),
            semaphore,
        }
    }
}
impl Drop for Hold {
    fn drop(&mut self) {
        // SAFETY: this signals the value the queue waits for once, and destroys the
        // semaphore only after every submission finished.
        unsafe {
            let native = self.device.as_hal::<Vulkan>().unwrap();
            let info = vk::SemaphoreSignalInfo::default()
                .semaphore(self.semaphore)
                .value(1);
            native.raw_device().signal_semaphore(&info).unwrap();
            drop(native);
            self.device
                .poll(wgpu::PollType::wait_indefinitely())
                .unwrap();
            let native = self.device.as_hal::<Vulkan>().unwrap();
            native.raw_device().destroy_semaphore(self.semaphore, None);
        }
    }
}

#[test]
#[ignore = "requires a Vulkan driver with linear DMA-BUF and binary SYNC_FD"]
fn a_submitted_draw_outlives_its_renderer_scene_and_panes() {
    use crate::client_surface::{ClientDmabufSurface, ClientTextures};
    use vivid_gpu_share::dmabuf::client::{Importer, OwnedClientBuffer, Region, fourcc, testing};

    // Neither device is the one other tests share, because one queue is held.
    let (context, format) = WgpuContext::create_headless().unwrap();
    let (fresh, fresh_format) = WgpuContext::create_headless().unwrap();
    let (producer, queue) =
        crate::wgpu_context::open_dmabuf_device(&context.adapter, &Default::default()).unwrap();
    // Two images for the draw in progress and two for the recreated pane.
    let budget = Budget::new(4).unwrap();
    let pane = Arc::new(DmabufSurface::new(
        Pool::new(4, budget.clone()).unwrap(),
        [2, 2],
    ));
    let (red, ticket) = publish(pane.pool(), &producer, &queue, [1., 0., 0., 1.]);
    assert!(pane.offer(red, ticket));

    let node = crate::client_surface::gui_render_node().unwrap();
    let client = testing::Producer::open(node).unwrap();
    let importer = Importer::open(Some(node)).unwrap();
    let modifiers: Vec<_> = importer
        .formats()
        .iter()
        .filter(|format| format.fourcc == fourcc::XRGB8888)
        .map(|format| format.modifier)
        .collect();
    let exported = client
        .allocate(64, 64, fourcc::XRGB8888, &modifiers)
        .unwrap();
    let all = Region {
        x: 0,
        y: 0,
        width: 64,
        height: 64,
    };
    client.write(&exported, all, [0, 255, 0, 255]).unwrap();
    let buffer = Arc::new(OwnedClientBuffer::new(&exported.describe()).unwrap());
    let nested = Arc::new(ClientDmabufSurface::new(
        buffer.clone(),
        Arc::new(ClientTextures::default()),
    ));

    let viewport = size(gpui::DevicePixels(16), gpui::DevicePixels(8));
    let drawn = row([pane.clone(), nested.clone()]);
    let mut renderer = WgpuHeadlessRenderer::with_context(context.clone(), format);
    let hold = Hold::new(&context.device, &context.queue);
    renderer.render_scene(&drawn, viewport).unwrap();
    assert!(!pane.failed() && !nested.failed());

    // Read the target behind the same held queue, then drop everything that drew.
    let staging = context.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 256 * 8,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = context.device.create_command_encoder(&Default::default());
    let target = renderer.target().unwrap();
    encoder.copy_texture_to_buffer(
        target.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &staging,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(256),
                rows_per_image: Some(8),
            },
        },
        target.size(),
    );
    context.queue.submit([encoder.finish()]);
    let mapped = Arc::new(AtomicBool::new(false));
    let complete = mapped.clone();
    staging
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            complete.store(result.is_ok(), Ordering::Release);
        });
    let replacement_pool = pane.pool().replace().unwrap();
    pane.retire();
    drop((renderer, drawn, pane, nested));

    // The recreated pane draws on a new device while the first draw still waits.
    let recreated = Arc::new(DmabufSurface::new(replacement_pool, [2, 2]));
    let (blue, ticket) = publish(recreated.pool(), &producer, &queue, [0., 0., 1., 1.]);
    assert!(recreated.offer(blue, ticket));
    let mut replacement = WgpuHeadlessRenderer::with_context(fresh, fresh_format);
    let image = replacement
        .render_scene_to_image(&row([recreated.clone()]), viewport)
        .unwrap();
    assert_eq!(image.get_pixel(3, 3).0, [0, 0, 255, 255]);
    settle(|| !recreated.pending());
    let _ = context.device.poll(wgpu::PollType::Poll);
    assert!(!mapped.load(Ordering::Acquire), "the queue was not held");
    // The draw still uses the destroyed pane's image and texture, and the client's
    // buffer. The recreated pane has copied its image and keeps one texture.
    assert_eq!(budget.allocated(), 3);
    assert!(Arc::strong_count(&buffer) > 1);

    drop(hold);
    settle(|| mapped.load(Ordering::Acquire));
    let data = staging.slice(..).get_mapped_range().unwrap();
    let pixel = |x: usize| {
        let at = 3 * 256 + x * 4;
        let [a, green, b, alpha] = data[at..at + 4].try_into().unwrap();
        if format.remove_srgb_suffix() == wgpu::TextureFormat::Bgra8Unorm {
            [b, green, a, alpha]
        } else {
            [a, green, b, alpha]
        }
    };
    assert_eq!(pixel(3), [255, 0, 0, 255]);
    assert_eq!(pixel(11), [0, 255, 0, 255]);
    settle(|| budget.allocated() == 1 && Arc::strong_count(&buffer) == 1);
    recreated.retire();
    settle(|| budget.allocated() == 0);
}

#[test]
#[ignore = "requires a Vulkan driver with linear DMA-BUF and binary SYNC_FD"]
fn two_surface_scene_imports_clips_and_retires_on_the_shared_gui_queue() {
    let (context, _) = WgpuContext::new_headless().unwrap();
    let (producer, queue) =
        crate::wgpu_context::open_dmabuf_device(&context.adapter, &Default::default()).unwrap();
    let budget = Budget::new(6).unwrap();
    let left = Arc::new(DmabufSurface::new(
        Pool::new(3, budget.clone()).unwrap(),
        [2, 2],
    ));
    let right = Arc::new(DmabufSurface::new(
        Pool::new(3, budget.clone()).unwrap(),
        [2, 2],
    ));
    let (red, red_ticket) = publish(left.pool(), &producer, &queue, [1., 0., 0., 1.]);
    let (green, green_ticket) = publish(right.pool(), &producer, &queue, [0., 1., 0., 1.]);
    let (_, wrong) = publish(right.pool(), &producer, &queue, [0., 0., 1., 1.]);
    assert!(!left.offer(red.clone(), wrong));
    assert!(left.offer(red, red_ticket));
    assert!(right.offer(green, green_ticket));
    let retained = scene(&left, &right);
    let mut renderer = WgpuHeadlessRenderer::new().unwrap();
    let viewport = size(gpui::DevicePixels(16), gpui::DevicePixels(8));
    let held = [
        left.pool().reserve_texture().unwrap(),
        left.pool().reserve_texture().unwrap(),
    ];
    let saturated = renderer.render_scene_to_image(&retained, viewport).unwrap();
    assert!(left.pending() && !left.ready() && !left.failed());
    assert_eq!(saturated.get_pixel(3, 3), saturated.get_pixel(0, 3));
    assert_eq!(saturated.get_pixel(11, 3).0, [0, 255, 0, 255]);
    drop(held);
    let first = renderer.render_scene_to_image(&retained, viewport).unwrap();
    assert!(!left.failed() && !right.failed());
    assert_eq!(first.get_pixel(3, 3).0, [255, 0, 0, 255]);
    assert_eq!(first.get_pixel(11, 3).0, [0, 255, 0, 255]);
    assert_ne!(first.get_pixel(0, 3), first.get_pixel(3, 3));
    assert_ne!(first.get_pixel(8, 3), first.get_pixel(11, 3));
    settle(|| !left.pending() && !right.pending() && budget.allocated() == 2);
    let (key, cancelled) = produce(left.pool(), &producer, &queue, [0., 0., 0., 1.], true);
    assert!(left.offer(key, cancelled));
    let unchanged = renderer.render_scene_to_image(&retained, viewport).unwrap();
    assert_eq!(unchanged.get_pixel(3, 3), first.get_pixel(3, 3));
    assert!(!left.failed() && !left.pending());
    let (key, next) = publish(left.pool(), &producer, &queue, [1., 0., 1., 1.]);
    assert!(left.offer(key, next));
    let updated = renderer.render_scene_to_image(&retained, viewport).unwrap();
    assert_eq!(updated.get_pixel(3, 3).0, [255, 0, 255, 255]);
    assert_eq!(updated.get_pixel(11, 3), first.get_pixel(11, 3));
    settle(|| !left.pending() && budget.allocated() == 2);
    let new_pool = left.pool().replace().unwrap();
    left.retire();
    // A fresh logical device opened without sharing extensions must fail only
    // the owner that tried to draw on it. The peer then updates on the GUI queue.
    let incompatible = DmabufSurface::new(Pool::new(3, budget.clone()).unwrap(), [2, 2]);
    let (key, pending) = publish(incompatible.pool(), &producer, &queue, [1., 1., 0., 1.]);
    assert!(incompatible.offer(key, pending));
    let (ordinary_device, ordinary_queue) =
        gpui::block_on(context.adapter.request_device(&Default::default())).unwrap();
    assert!(
        incompatible
            .texture(&ordinary_device, &ordinary_queue)
            .is_none()
    );
    assert!(incompatible.failed() && !incompatible.ready() && !incompatible.pending());
    let (cyan, pending) = publish(right.pool(), &producer, &queue, [0., 1., 1., 1.]);
    assert!(right.offer(cyan, pending));
    let after = renderer.render_scene_to_image(&retained, viewport).unwrap();
    assert_eq!(after.get_pixel(3, 3), first.get_pixel(0, 3));
    assert_eq!(after.get_pixel(11, 3).0, [0, 255, 255, 255]);
    let replacement = Arc::new(DmabufSurface::new(new_pool, [2, 2]));
    let (blue, pending) = publish(replacement.pool(), &producer, &queue, [0., 0., 1., 1.]);
    assert!(replacement.offer(blue, pending));
    let restored = renderer
        .render_scene_to_image(&scene(&replacement, &right), viewport)
        .unwrap();
    assert_eq!(restored.get_pixel(3, 3).0, [0, 0, 255, 255]);
    assert_eq!(restored.get_pixel(11, 3).0, [0, 255, 255, 255]);
    replacement.retire();
    right.retire();
    settle(|| budget.allocated() == 0);
}
