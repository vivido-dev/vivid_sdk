//! Native DX12/D3D11 constituent test. Run explicitly on a Windows graphics host.

use super::*;
use windows::Win32::Graphics::{Direct3D::D3D_DRIVER_TYPE_UNKNOWN, Dxgi::IDXGIAdapter};

struct Gate(ID3D12Fence);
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
        context.Unmap(&staging, 0);
        assert!(matches, "consumer sampled the wrong producer or revision");
    }
    Ok(())
}

#[test]
#[ignore = "requires native Windows DX12 and D3D11.4 devices on one adapter"]
fn held_owner_expires_while_peer_imports_and_replacement_survives_late_signal()
-> Result<(), Box<dyn std::error::Error>> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::DX12,
        flags: Default::default(),
        backend_options: Default::default(),
        memory_budget_thresholds: Default::default(),
        display: None,
    });
    let adapter = pollster::block_on(instance.request_adapter(&Default::default()))?;
    let (first, first_queue) = pollster::block_on(adapter.request_device(&Default::default()))?;
    let (peer, peer_queue) = pollster::block_on(adapter.request_device(&Default::default()))?;
    // SAFETY: owned adapter reference, well-formed descriptor, live output location.
    let gui = unsafe {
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
        gui.unwrap()
    };
    let budget = Dx12FrameBudget::new(3)?;
    let mut original = Dx12FramePool::new(1, budget.clone())?;
    let surviving = Dx12FramePool::new(2, budget.clone())?;
    let red = source(&first, &first_queue, 3, [200, 1, 2, 255]);
    let green = source(&peer, &peer_queue, 3, [6, 170, 9, 255]);
    // SAFETY: only the isolated first producer queue waits. The GUI and the peer use
    // separate queues. Gate signals even if an assertion unwinds.
    let held = unsafe {
        let device = first.as_hal::<wgpu::hal::api::Dx12>().unwrap();
        let fence: ID3D12Fence = device.raw_device().CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let queue = first_queue.as_hal::<wgpu::hal::api::Dx12>().unwrap();
        queue.as_raw().Wait(&fence, 1)?;
        Gate(fence)
    };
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
