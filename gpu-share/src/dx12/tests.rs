//! Native DX12/D3D11 constituent test. Run explicitly on a Windows graphics host.

use super::*;
use windows::Win32::{
    Foundation::{ERROR_INVALID_HANDLE, GetHandleInformation},
    Graphics::{
        Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP},
        Dxgi::IDXGIAdapter,
    },
    System::Threading::{GetCurrentProcess, GetProcessHandleCount},
};

fn dx12_instance() -> wgpu::Instance {
    wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::DX12,
        flags: Default::default(),
        backend_options: Default::default(),
        memory_budget_thresholds: Default::default(),
        display: None,
    })
}

fn process_handle_count() -> io::Result<u32> {
    let mut count = 0;
    // SAFETY: the pseudo-handle denotes the current process and the output is writable.
    unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count)? };
    Ok(count)
}

struct Gate(ID3D12Fence);
impl Gate {
    fn hold(device: &wgpu::Device, queue: &wgpu::Queue) -> io::Result<Self> {
        // SAFETY: only this fixture's own queue waits on this device's fresh
        // fence. Drop releases it on success, early return and unwind.
        unsafe {
            let device = device.as_hal::<wgpu::hal::api::Dx12>().unwrap();
            let fence: ID3D12Fence = device.raw_device().CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            let queue = queue.as_hal::<wgpu::hal::api::Dx12>().unwrap();
            queue.as_raw().Wait(&fence, 1)?;
            Ok(Self(fence))
        }
    }
}
impl Drop for Gate {
    fn drop(&mut self) {
        // SAFETY: on unwind release the test's isolated queue before device teardown.
        let _ = unsafe { self.0.Signal(1) };
    }
}

fn source(device: &wgpu::Device, queue: &wgpu::Queue, size: u32, pixel: [u8; 4]) -> wgpu::Texture {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("terminal color sentinel"),
        size: wgpu::Extent3d {
            width: size,
            height: size,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    queue.write_texture(
        texture.as_image_copy(),
        &pixel.repeat((size * size) as usize),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(size * 4),
            rows_per_image: Some(size),
        },
        texture.size(),
    );
    texture
}

fn destination(ticket: &Dx12PendingFrame, gui: &ID3D11Device) -> io::Result<ID3D11Texture2D> {
    let ([width, height], format) = ticket.layout();
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        Format: format,
        ArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let mut texture = None;
    // SAFETY: valid descriptor for a shader-readable destination on this device.
    unsafe {
        gui.CreateTexture2D(&desc, None, Some(&mut texture))?;
    }
    Ok(texture.unwrap())
}

fn import(
    pool: &Dx12FramePool,
    ticket: &mut Dx12PendingFrame,
    gui: &ID3D11Device,
) -> io::Result<ID3D11Texture2D> {
    let texture = destination(ticket, gui)?;
    loop {
        // SAFETY: the test owns the immediate context and serializes all access on this thread.
        if unsafe { pool.try_import(ticket, &texture)? } {
            return Ok(texture);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn verify_pixels(
    gui: &ID3D11Device,
    texture: &ID3D11Texture2D,
    size: u32,
    pixel: [u8; 4],
) -> io::Result<()> {
    // SAFETY: all resources belong to gui, the immediate context is exclusively used on
    // this thread, and the mapped slice uses only Width*4 bytes from each pitched row.
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        assert_eq!((desc.Width, desc.Height), (size, size));
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging: Option<ID3D11Texture2D> = None;
        gui.CreateTexture2D(&desc, None, Some(&mut staging))?;
        let staging = staging.unwrap();
        let context = gui.GetImmediateContext()?;
        context.CopyResource(&staging, texture);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let matches = (0..size).all(|y| {
            let start = mapped
                .pData
                .cast::<u8>()
                .add(y as usize * mapped.RowPitch as usize);
            std::slice::from_raw_parts(start, (4 * size) as usize)
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| *p == pixel)
        });
        let first = *mapped.pData.cast::<[u8; 4]>();
        context.Unmap(&staging, 0);
        assert!(
            matches,
            "wrong pixels for size {size}, expected {pixel:?}, first {first:?}"
        );
    }
    Ok(())
}

fn gui_device(adapter: &wgpu::Adapter) -> io::Result<ID3D11Device> {
    // SAFETY: owned adapter reference, well-formed descriptor, live output location.
    unsafe {
        let adapter = adapter
            .as_hal::<wgpu::hal::api::Dx12>()
            .unwrap()
            .as_raw()
            .cast::<IDXGIAdapter>()?;
        let mut gui = None;
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut gui),
            None,
            None,
        )?;
        Ok(gui.unwrap())
    }
}

#[test]
#[ignore = "requires native Windows DX12 and D3D11.4 devices on one adapter"]
fn held_owner_expires_while_peer_imports_and_replacement_survives_late_signal()
-> Result<(), Box<dyn std::error::Error>> {
    let instance = dx12_instance();
    let adapter = pollster::block_on(instance.request_adapter(&Default::default()))?;
    let (first, first_queue) = pollster::block_on(adapter.request_device(&Default::default()))?;
    let (peer, peer_queue) = pollster::block_on(adapter.request_device(&Default::default()))?;
    let gui = gui_device(&adapter)?;
    let budget = Dx12FrameBudget::new(3)?;
    let mut original = Dx12FramePool::new(1, budget.clone())?;
    let surviving = Dx12FramePool::new(2, budget.clone())?;
    let red = source(&first, &first_queue, 3, [200, 1, 2, 255]);
    let green = source(&peer, &peer_queue, 3, [6, 170, 9, 255]);
    let held = Gate::hold(&first, &first_queue)?;
    let mut old = original.begin_copy(&first, &first_queue, &red)?;
    assert!(
        matches!(original.begin_copy(&first,&first_queue,&red), Err(err) if err.kind() == io::ErrorKind::WouldBlock)
    );
    let small_dest = destination(&old, &gui)?;
    // SAFETY: the test is the sole GUI immediate-context user.
    assert!(!unsafe { original.try_import(&mut old, &small_dest)? });
    let mut good = surviving.begin_copy(&peer, &peer_queue, &green)?;
    // SAFETY: same exclusive immediate-context thread; wrong owner is rejected before consuming a ticket.
    assert!(unsafe { original.try_import(&mut good, &small_dest) }.is_err());
    verify_pixels(
        &gui,
        &import(&surviving, &mut good, &gui)?,
        3,
        [6, 170, 9, 255],
    )?;
    drop(good);
    // Advance the ticket's absolute deadline without idling the test for five seconds.
    old.deadline = Instant::now();
    assert_eq!(
        import(&original, &mut old, &gui).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    original.invalidate();
    let blue = source(&peer, &peer_queue, 7, [4, 8, 191, 255]);
    let replacement = Dx12FramePool::new(1, budget.clone())?;
    let mut fresh = replacement.begin_copy(&peer, &peer_queue, &blue)?;
    verify_pixels(
        &gui,
        &import(&replacement, &mut fresh, &gui)?,
        7,
        [4, 8, 191, 255],
    )?;
    drop(held);
    for device in [&first, &peer] {
        device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(Duration::from_secs(5)),
        })?;
    }
    assert!(import(&original, &mut old, &gui).is_err());
    assert!(import(&replacement, &mut old, &gui).is_err());
    drop((old, fresh));
    assert_eq!(budget.allocated(), 0);
    Ok(())
}

#[test]
#[ignore = "requires native DX12, a private D3D11 context and a second GUI context"]
fn private_read_waits_across_expiry_without_blocking_peer_or_replacement()
-> Result<(), Box<dyn std::error::Error>> {
    let instance = dx12_instance();
    let adapter = pollster::block_on(instance.request_adapter(&Default::default()))?;
    let (first, queue) = pollster::block_on(adapter.request_device(&Default::default()))?;
    let (other, live) = pollster::block_on(adapter.request_device(&Default::default()))?;
    let gui = gui_device(&adapter)?;
    let private = gui_device(&adapter)?;
    let budget = Dx12FrameBudget::new(3)?;
    let owner = Dx12FramePool::new(2, budget.clone())?;
    let peer = Dx12FramePool::new(1, budget.clone())?;
    let red = [183, 2, 3, 255];
    let green = [4, 191, 6, 255];
    let blue = [7, 8, 202, 255];
    for expire in [false, true] {
        let src = source(&first, &queue, 3, red);
        let gate = Gate::hold(&first, &queue)?;
        let mut old = owner.begin_copy(&first, &queue, &src)?;
        let pending = destination(&old, &private)?;
        // SAFETY: only this fixture uses the private immediate context. The
        // ticket owns both handles and remains charged through readback.
        // Production try_import never queues a wait on the GUI context.
        let (opened, fence) = unsafe {
            let device = private.cast::<ID3D11Device5>()?;
            let mut fence: Option<ID3D11Fence> = None;
            device.OpenSharedFence(HANDLE(old.fence.as_raw_handle()), &mut fence)?;
            let fence = fence.unwrap();
            let opened: ID3D11Texture2D =
                device.OpenSharedResource1(HANDLE(old.texture.as_raw_handle()))?;
            let context = private
                .GetImmediateContext()?
                .cast::<ID3D11DeviceContext4>()?;
            context.Wait(&fence, 1)?;
            context.CopyResource(&pending, &opened);
            context.Flush();
            (opened, fence)
        };
        let mut good = peer.begin_copy(&other, &live, &source(&other, &live, 3, green))?;
        let dest = destination(&good, &gui)?;
        assert_eq!(old.layout(), good.layout());
        // SAFETY: the GUI context is used only on this thread. A same-size
        // foreign ticket must remain usable by its original owner.
        assert!(unsafe { owner.try_import(&mut good, &dest) }.is_err());
        let healthy = import(&peer, &mut good, &gui)?;
        verify_pixels(&gui, &healthy, 3, green)?;
        assert!(Instant::now() < old.deadline);
        if expire {
            std::thread::sleep(old.deadline.saturating_duration_since(Instant::now()));
            assert_eq!(
                import(&owner, &mut old, &gui).unwrap_err().kind(),
                io::ErrorKind::TimedOut
            );
        }
        let replacement = owner.next_generation();
        let mut new = replacement.begin_copy(&other, &live, &source(&other, &live, 3, blue))?;
        let fresh = import(&replacement, &mut new, &gui)?;
        verify_pixels(&gui, &fresh, 3, blue)?;
        assert_eq!(budget.allocated(), 3);
        // SAFETY: the imported shared fence is still owned by this scope.
        assert_eq!(unsafe { fence.GetCompletedValue() }, 0);
        drop(gate);
        verify_pixels(&private, &pending, 3, red)?;
        verify_pixels(&gui, &healthy, 3, green)?;
        verify_pixels(&gui, &fresh, 3, blue)?;
        drop((opened, fence, old, good, new));
        for device in [&first, &other] {
            device.poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(GPU_TIMEOUT),
            })?;
        }
        assert_eq!(budget.allocated(), 0);
    }
    Ok(())
}

#[test]
#[ignore = "requires native DX12 and D3D11.4 on one adapter"]
fn resized_export_waits_behind_an_importable_frame_on_one_producer_queue()
-> Result<(), Box<dyn std::error::Error>> {
    let instance = dx12_instance();
    let adapter = pollster::block_on(instance.request_adapter(&Default::default()))?;
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default()))?;
    let gui = gui_device(&adapter)?;
    let budget = Dx12FrameBudget::new(2)?;
    let owner = Dx12FramePool::new(2, budget.clone())?;
    let resized = owner.next_generation();
    let red = [203, 2, 3, 255];
    let blue = [4, 5, 196, 255];
    let mut first = owner.begin_copy(&device, &queue, &source(&device, &queue, 3, red))?;
    let src = source(&device, &queue, 7, blue);
    let gate = Gate::hold(&device, &queue)?;
    let mut second = resized.begin_copy(&device, &queue, &src)?;
    let original = import(&owner, &mut first, &gui)?;
    verify_pixels(&gui, &original, 3, red)?;
    let dest = destination(&second, &gui)?;
    // SAFETY: the test is the sole immediate context user.
    assert!(!unsafe { resized.try_import(&mut second, &dest)? });
    drop(gate);
    let fresh = import(&resized, &mut second, &gui)?;
    verify_pixels(&gui, &fresh, 7, blue)?;
    verify_pixels(&gui, &original, 3, red)?;
    device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(GPU_TIMEOUT),
    })?;
    drop(first);
    assert_eq!(budget.allocated(), 1);
    drop(second);
    assert_eq!(budget.allocated(), 0);
    Ok(())
}

#[test]
#[ignore = "requires native Windows DX12 and D3D11.4 devices on one adapter"]
fn gui_draw_retires_old_destination_and_falls_back_only_for_replaced_device()
-> Result<(), Box<dyn std::error::Error>> {
    let instance = dx12_instance();
    let adapter = pollster::block_on(instance.request_adapter(&Default::default()))?;
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default()))?;
    let gui = gui_device(&adapter)?;
    let peer_gui = gui_device(&adapter)?;
    let budget = Dx12FrameBudget::new(8)?;
    let surface = Dx12Surface::new(Dx12FramePool::new(4, budget.clone())?, [3, 3]);
    let peer = Dx12Surface::new(Dx12FramePool::new(4, budget.clone())?, [3, 3]);
    fn present(
        surface: &Dx12Surface,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        gui: &ID3D11Device,
        pixel: [u8; 4],
    ) -> io::Result<()> {
        let src = source(device, queue, 3, pixel);
        let ticket = surface.pool().begin_copy(device, queue, &src)?;
        let deadline = Instant::now() + GPU_TIMEOUT;
        // SAFETY: wait only in this fixture for this ticket's native producer signal.
        while unsafe { ticket.producer_fence.GetCompletedValue() } == 0 && Instant::now() < deadline
        {
            std::thread::yield_now();
        }
        assert!(surface.offer(ticket));
        let mut sampled = false;
        let deadline = Instant::now() + GPU_TIMEOUT;
        while !sampled && Instant::now() < deadline {
            // SAFETY: only this thread uses the test GUI context. GetResource returns
            // an owned interface and the pixel oracle samples on that same context.
            unsafe {
                surface.draw(gui, &mut |view, extent| {
                    assert_eq!(extent, [3, 3]);
                    let source: ID3D11Texture2D = view.GetResource()?.cast()?;
                    verify_pixels(gui, &source, 3, pixel)?;
                    sampled = true;
                    Ok(())
                });
            }
            assert!(!surface.failed());
            std::thread::yield_now();
        }
        assert!(sampled && surface.ready() && !surface.pending());
        Ok(())
    }
    present(&surface, &device, &queue, &gui, [2, 4, 109, 255])?;
    present(&peer, &device, &queue, &peer_gui, [67, 143, 22, 255])?;
    device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(GPU_TIMEOUT),
    })?;
    let drain = Instant::now() + GPU_TIMEOUT;
    while budget.allocated() != 2 && Instant::now() < drain {
        std::thread::yield_now();
    }
    assert_eq!(
        budget.allocated(),
        2,
        "only the two GUI destinations should remain"
    );
    // Queue a real read on this owner's private test context, ahead of GUI device
    // replacement. The second GUI context must remain responsive while it is held.
    // SAFETY: the producer's fresh shared fence is opened by a same-adapter GUI
    // device. Gate releases the separate queue on all return/unwind paths.
    let held = unsafe {
        let native = device.as_hal::<wgpu::hal::api::Dx12>().unwrap();
        let fence: ID3D12Fence = native
            .raw_device()
            .CreateFence(0, D3D12_FENCE_FLAG_SHARED)?;
        let handle = OwnedHandle::from_raw_handle(
            native
                .raw_device()
                .CreateSharedHandle(&fence, None, GENERIC_ALL.0, PCWSTR::null())?
                .0,
        );
        let mut opened: Option<ID3D11Fence> = None;
        gui.cast::<ID3D11Device5>()?
            .OpenSharedFence(HANDLE(handle.as_raw_handle()), &mut opened)?;
        gui.GetImmediateContext()?
            .cast::<ID3D11DeviceContext4>()?
            .Wait(&opened.unwrap(), 1)?;
        Gate(fence)
    };
    let mut queued_copy = None;
    // SAFETY: record a GPU copy now on the held context. CPU mapping happens only
    // after explicit release, on this same thread.
    unsafe {
        surface.draw(&gui, &mut |view, _| {
            let src: ID3D11Texture2D = view.GetResource()?.cast()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            src.GetDesc(&mut desc);
            gui.CreateTexture2D(&desc, None, Some(&mut queued_copy))?;
            gui.GetImmediateContext()?
                .CopyResource(queued_copy.as_ref().unwrap(), &src);
            Ok(())
        });
    }
    assert!(queued_copy.is_some());
    // SAFETY: both devices are owned by this thread. A retained scene cannot
    // sample on a replacement device or after explicit owner revocation.
    unsafe {
        surface.draw(&peer_gui, &mut |_, _| {
            panic!("sampled with stale GUI device")
        });
        assert!(surface.failed());
        surface.retire();
        surface.draw(&gui, &mut |_, _| panic!("sampled retired surface"));
    }
    present(&peer, &device, &queue, &peer_gui, [20, 10, 7, 255])?;
    // The retired first owner's destination must remain charged through the held read.
    device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(GPU_TIMEOUT),
    })?;
    let drain = Instant::now() + GPU_TIMEOUT;
    while budget.allocated() > 2 && Instant::now() < drain {
        std::thread::yield_now();
    }
    assert_eq!(budget.allocated(), 2);
    drop(held);
    verify_pixels(&gui, queued_copy.as_ref().unwrap(), 3, [2, 4, 109, 255])?;
    peer.retire();
    device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(GPU_TIMEOUT),
    })?;
    let deadline = Instant::now() + GPU_TIMEOUT;
    while budget.allocated() > 0 && Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert_eq!(budget.allocated(), 0);
    Ok(())
}

#[test]
#[ignore = "requires Windows DX12 and D3D11.4 on one adapter"]
fn late_gui_import_preserves_resized_pixels_after_producer_poll()
-> Result<(), Box<dyn std::error::Error>> {
    let instance = dx12_instance();
    let adapter = pollster::block_on(instance.request_adapter(&Default::default()))?;
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default()))?;
    let gui = gui_device(&adapter)?;
    let budget = Dx12FrameBudget::new(4)?;
    let mut owner = Dx12FramePool::new(2, budget.clone())?;
    let peer = Dx12FramePool::new(2, budget)?;
    for i in 0..24 {
        let size = if i % 2 == 0 { 800 } else { 920 };
        let pixel = [40, 220, i, 255];
        let src = source(&device, &queue, size, pixel);
        owner = owner.next_generation();
        let mut pending = owner.begin_copy(&device, &queue, &src)?;
        let other = [220, 40, i, 255];
        let mut live = peer.begin_copy(&device, &queue, &source(&device, &queue, 7, other))?;
        device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(GPU_TIMEOUT),
        })?;
        verify_pixels(&gui, &import(&peer, &mut live, &gui)?, 7, other)?;
        verify_pixels(&gui, &import(&owner, &mut pending, &gui)?, size, pixel)?;
    }
    Ok(())
}

#[test]
#[ignore = "requires Windows DX12; run in an isolated test process for exact handle counts"]
fn repeated_frame_retirement_restores_the_process_handle_count()
-> Result<(), Box<dyn std::error::Error>> {
    const CYCLES: u32 = 64;
    // Compare after teardown of both runs so transient driver handles have the same lifetime.
    retirement_cycles(8)?;
    std::thread::sleep(Duration::from_secs(1));
    let baseline = process_handle_count()?;
    let (active, peak) = retirement_cycles(CYCLES)?;
    let deadline = Instant::now() + Duration::from_secs(3);
    let final_count = loop {
        std::thread::sleep(Duration::from_millis(30));
        let count = process_handle_count()?;
        if count == baseline || Instant::now() >= deadline {
            break count;
        }
    };
    eprintln!(
        "cycles={CYCLES} warmup=8 baseline={baseline} active={active} peak={peak} final={final_count}"
    );
    assert_eq!(
        final_count, baseline,
        "process handle count after full GPU teardown"
    );
    Ok(())
}

fn retirement_cycles(cycles: u32) -> Result<(u32, u32), Box<dyn std::error::Error>> {
    let instance = dx12_instance();
    let adapter = pollster::block_on(instance.request_adapter(&Default::default()))?;
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default()))?;
    let gui = gui_device(&adapter)?;
    let budget = Dx12FrameBudget::new(4)?;
    let mut owner = Dx12FramePool::new(2, budget.clone())?;
    let peer = Dx12FramePool::new(2, budget.clone())?;
    let red = source(&device, &queue, 3, [191, 12, 22, 255]);
    let blue = source(&device, &queue, 7, [31, 17, 201, 255]);

    let mut cycle = || -> Result<u32, Box<dyn std::error::Error>> {
        let mut old = owner.begin_copy(&device, &queue, &red)?;
        let mut live = peer.begin_copy(&device, &queue, &blue)?;
        let peak = process_handle_count()?;
        let handles = [&old.texture, &old.fence, &live.texture, &live.fence]
            .map(|handle| HANDLE(handle.as_raw_handle()));

        old.deadline = Instant::now();
        assert_eq!(
            import(&owner, &mut old, &gui).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        owner.invalidate();
        assert!(import(&owner, &mut old, &gui).is_err());
        verify_pixels(
            &gui,
            &import(&peer, &mut live, &gui)?,
            7,
            [31, 17, 201, 255],
        )?;
        drop((old, live));
        for handle in handles {
            let mut flags = 0;
            // SAFETY: GetHandleInformation accepts a closed handle and only writes flags.
            let error = unsafe { GetHandleInformation(handle, &mut flags) }.unwrap_err();
            assert_eq!(error.code(), ERROR_INVALID_HANDLE.to_hresult());
        }
        device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(GPU_TIMEOUT),
        })?;
        let deadline = Instant::now() + GPU_TIMEOUT;
        while budget.allocated() != 0 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(budget.allocated(), 0);
        Ok(peak)
    };
    let active = process_handle_count()?;
    let mut peak = active;
    for _ in 0..cycles {
        peak = peak.max(cycle()?);
    }
    assert!(
        peak >= active + 4,
        "two live tickets must hold at least four NT handles"
    );
    Ok((active, peak))
}

#[test]
#[ignore = "requires a hardware DX12 adapter and the Windows D3D11 WARP adapter"]
fn a_distinct_adapter_rejects_the_ticket_and_preserves_the_hardware_peer()
-> Result<(), Box<dyn std::error::Error>> {
    let instance = dx12_instance();
    let adapter = pollster::block_on(instance.request_adapter(&Default::default()))?;
    assert_ne!(adapter.get_info().device_type, wgpu::DeviceType::Cpu);
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default()))?;
    let gui = gui_device(&adapter)?;
    let mut warp = None;
    // SAFETY: no explicit adapter for WARP, with a valid descriptor and live output location.
    unsafe {
        D3D11CreateDevice(
            None::<&IDXGIAdapter>,
            D3D_DRIVER_TYPE_WARP,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut warp),
            None,
            None,
        )?;
    }
    let warp = warp.expect("WARP device");
    let budget = Dx12FrameBudget::new(4)?;
    let owner = Dx12FramePool::new(2, budget.clone())?;
    let peer = Dx12FramePool::new(2, budget)?;
    let red = source(&device, &queue, 3, [203, 21, 12, 255]);
    let blue = source(&device, &queue, 3, [29, 17, 213, 255]);
    let mut refused = owner.begin_copy(&device, &queue, &red)?;
    let mut live = peer.begin_copy(&device, &queue, &blue)?;
    let error = import(&owner, &mut refused, &warp).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(error.to_string(), "shared GPU adapter mismatch");
    assert!(import(&owner, &mut refused, &gui).is_err());
    verify_pixels(
        &gui,
        &import(&peer, &mut live, &gui)?,
        3,
        [29, 17, 213, 255],
    )?;
    let surface = Dx12Surface::new(owner.next_generation(), [3, 3]);
    drop(refused);
    let ticket = surface.pool().begin_copy(&device, &queue, &red)?;
    device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(GPU_TIMEOUT),
    })?;
    assert!(surface.offer(ticket));
    let deadline = Instant::now() + GPU_TIMEOUT;
    while !surface.failed() && Instant::now() < deadline {
        // SAFETY: the test owns the WARP immediate context and never samples a foreign ticket.
        unsafe { surface.draw(&warp, &mut |_, _| panic!("sampled from a foreign adapter")) };
        std::thread::yield_now();
    }
    assert!(
        surface.failed(),
        "the GUI route must select readback after a mismatch"
    );
    let mut fresh = owner.begin_copy(&device, &queue, &red)?;
    verify_pixels(
        &gui,
        &import(&owner, &mut fresh, &gui)?,
        3,
        [203, 21, 12, 255],
    )?;
    eprintln!(
        "adapter mismatch on hardware DX12 to D3D11 WARP; peer and fresh hardware pixels passed"
    );
    Ok(())
}

#[test]
#[ignore = "requires Windows DX12; run alone because the native device is a per-adapter singleton"]
fn removed_dx12_device_rejects_pending_frame_and_reopens_on_the_same_adapter()
-> Result<(), Box<dyn std::error::Error>> {
    let instance = dx12_instance();
    let adapter = pollster::block_on(instance.request_adapter(&Default::default()))?;
    assert_ne!(adapter.get_info().device_type, wgpu::DeviceType::Cpu);
    let gui = gui_device(&adapter)?;
    let budget = Dx12FrameBudget::new(4)?;
    let mut owner = Dx12FramePool::new(2, budget.clone())?;
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default()))?;
    let red = source(&device, &queue, 3, [172, 7, 1, 255]);
    // SAFETY: the test exclusively owns the queue and always releases the gate on unwind.
    let held = unsafe {
        let native = device.as_hal::<wgpu::hal::api::Dx12>().unwrap();
        let fence: ID3D12Fence = native.raw_device().CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        queue
            .as_hal::<wgpu::hal::api::Dx12>()
            .unwrap()
            .as_raw()
            .Wait(&fence, 1)?;
        Gate(fence)
    };
    let mut old = owner.begin_copy(&device, &queue, &red)?;
    let adapter_luid = old.adapter;
    let dest = destination(&old, &gui)?;
    // SAFETY: this test thread exclusively uses the GUI immediate context.
    assert!(!unsafe { owner.try_import(&mut old, &dest)? });
    // SAFETY: the test owns every DX12 resource in this process. RemoveDevice only
    // invalidates the process's Direct3D 12 device and does not disable the adapter.
    unsafe {
        let hal = device.as_hal::<wgpu::hal::api::Dx12>().unwrap();
        let native = hal.raw_device().cast::<ID3D12Device5>()?;
        native.RemoveDevice();
        assert!(native.GetDeviceRemovedReason().is_err());
    }
    let error = import(&owner, &mut old, &gui).unwrap_err();
    assert_eq!(error.to_string(), "shared GPU producer device lost");
    owner.invalidate();
    assert!(import(&owner, &mut old, &gui).is_err());
    drop((held, old, red, queue, device, adapter, instance));
    assert_eq!(budget.allocated(), 0);

    let instance = dx12_instance();
    let adapter = pollster::block_on(instance.request_adapter(&Default::default()))?;
    let (replacement, queue) = pollster::block_on(adapter.request_device(&Default::default()))?;
    let green = source(&replacement, &queue, 7, [5, 181, 21, 255]);
    let mut fresh = owner.begin_copy(&replacement, &queue, &green)?;
    assert_eq!(fresh.adapter, adapter_luid);
    verify_pixels(
        &gui,
        &import(&owner, &mut fresh, &gui)?,
        7,
        [5, 181, 21, 255],
    )?;
    eprintln!("native DX12 device removal retired the old frame; replacement pixels passed");
    Ok(())
}
