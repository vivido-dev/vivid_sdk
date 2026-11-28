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
    let mut scene = Scene::default();
    for (surface, x) in [(left, 0.), (right, 8.)] {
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
            linux_surface: surface.clone(),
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
