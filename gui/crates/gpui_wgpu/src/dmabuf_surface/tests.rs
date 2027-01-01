use super::*;
use crate::{WgpuContext, WgpuHeadlessRenderer};
use gpui::{Bounds, ContentMask, PaintSurface, PlatformHeadlessRenderer, Scene, point, size};
use vivid_gpu_share::dmabuf::Budget;

type Gui = (WgpuContext, wgpu::TextureFormat);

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

/// Gives a queue over a second of copies, so that later submissions wait behind them.
///
/// Waiting for an unsent signal would be exact, but Mesa then blocks the next submission.
fn keep_busy(device: &wgpu::Device, queue: &wgpu::Queue) {
    let [from, to] = [(); 2].map(|()| {
        device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 2048,
                height: 2048,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        })
    });
    let copy = || {
        let mut encoder = device.create_command_encoder(&Default::default());
        for _ in 0..32 {
            encoder.copy_texture_to_texture(from.as_image_copy(), to.as_image_copy(), from.size());
        }
        queue.submit([encoder.finish()])
    };
    // The first rounds also wake an idle GPU, so only the last is timed.
    let mut round = Duration::ZERO;
    for _ in 0..20 {
        let started = Instant::now();
        copy();
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        round = started.elapsed();
    }
    let rounds = Duration::from_millis(1500).as_nanos() / round.as_nanos().max(1);
    for _ in 0..rounds.clamp(1, 5000) {
        copy();
    }
}

#[test]
#[ignore = "requires a Vulkan driver with linear DMA-BUF and binary SYNC_FD"]
fn a_submitted_draw_outlives_its_renderer_scene_and_panes() {
    // Neither device is the one other tests share, because one queue is held.
    let gui = WgpuContext::create_headless().unwrap();
    destroy_during_a_draw(gui, WgpuContext::create_headless().unwrap());
}

/// Opens GUI devices on every ordered pair of hardware adapters in turn.
fn for_each_adapter_pair(mut run: impl FnMut(Gui, Gui)) {
    let mut adapters = Vec::new();
    for adapter in
        gpui::block_on(WgpuContext::instance(None).enumerate_adapters(wgpu::Backends::VULKAN))
    {
        let info = adapter.get_info();
        if info.device_type != wgpu::DeviceType::Cpu {
            adapters.push((info.device_pci_bus_id, info.name));
        }
    }
    let open = |bus: &str| {
        WgpuContext::create_headless_on(|info| {
            info.backend == wgpu::Backend::Vulkan && info.device_pci_bus_id == bus
        })
        .unwrap()
    };
    for (from, from_name) in &adapters {
        for (to, to_name) in adapters.iter().filter(|(to, _)| to != from) {
            eprintln!("from {from_name} at {from} to {to_name} at {to}");
            run(open(from), open(to));
        }
    }
    if adapters.len() < 2 {
        eprintln!("no second adapter");
    }
}

#[test]
#[ignore = "requires two Vulkan adapters with linear DMA-BUF and binary SYNC_FD"]
fn a_submitted_draw_outlives_a_move_to_another_adapter() {
    for_each_adapter_pair(destroy_during_a_draw);
}

#[test]
#[ignore = "requires two Vulkan adapters with linear DMA-BUF and binary SYNC_FD"]
fn an_image_from_another_adapter_fails_beside_a_healthy_pane() {
    for_each_adapter_pair(|(context, format), (other, _)| {
        let budget = Budget::new(4).unwrap();
        let [healthy, stranded] = [&context, &other].map(|owner| {
            let (producer, queue) =
                crate::wgpu_context::open_dmabuf_device(&owner.adapter, &Default::default())
                    .unwrap();
            let pool = Pool::new(2, budget.clone()).unwrap();
            let pane = Arc::new(DmabufSurface::new(pool, [2, 2]));
            let (image, ticket) = publish(pane.pool(), &producer, &queue, [0., 0., 1., 1.]);
            assert!(pane.offer(image, ticket));
            pane
        });
        let mut renderer = WgpuHeadlessRenderer::with_context(context, format);
        let viewport = size(gpui::DevicePixels(16), gpui::DevicePixels(8));
        for _ in 0..2 {
            let image = renderer
                .render_scene_to_image(&row([healthy.clone(), stranded.clone()]), viewport)
                .unwrap();
            assert_eq!(image.get_pixel(3, 3).0, [0, 0, 255, 255]);
            assert_ne!(image.get_pixel(11, 3).0, [0, 0, 255, 255]);
        }
        assert!(!healthy.failed() && stranded.failed());
        healthy.retire();
        stranded.retire();
        drop((healthy, stranded));
        settle(|| budget.allocated() == 0);
    });
}

/// Destroys everything that drew while the draw waits, and recreates a pane on a fresh GUI.
fn destroy_during_a_draw((context, format): Gui, (fresh, fresh_format): Gui) {
    use crate::client_surface::{ClientDmabufSurface, ClientTextures};
    use vivid_gpu_share::dmabuf::client::{Importer, OwnedClientBuffer, Region, fourcc, testing};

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

    let node = crate::client_surface::render_node(&context.adapter).unwrap();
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
    // Building pipelines takes a while, so everything else is ready before the draw.
    let (producer, queue) =
        crate::wgpu_context::open_dmabuf_device(&fresh.adapter, &Default::default()).unwrap();
    let mut replacement = WgpuHeadlessRenderer::with_context(fresh, fresh_format);
    keep_busy(&context.device, &context.queue);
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
    let image = replacement
        .render_scene_to_image(&row([recreated.clone()]), viewport)
        .unwrap();
    assert_eq!(image.get_pixel(3, 3).0, [0, 0, 255, 255]);
    settle(|| !recreated.pending());
    let _ = context.device.poll(wgpu::PollType::Poll);
    assert!(
        !mapped.load(Ordering::Acquire),
        "the first draw finished too early to tell"
    );
    // The draw still uses the destroyed pane's image and texture, and the client's
    // buffer. The recreated pane has copied its image and keeps one texture.
    assert_eq!(budget.allocated(), 3);
    assert!(Arc::strong_count(&buffer) > 1);

    context
        .device
        .poll(wgpu::PollType::wait_indefinitely())
        .unwrap();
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
