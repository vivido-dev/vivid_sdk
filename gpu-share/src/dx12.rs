//! Same-adapter, in-process D3D12 terminal exports for a D3D11 application host.

use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use windows::core::Interface;
use windows::{
    Win32::{
        Foundation::{GENERIC_ALL, HANDLE, LUID},
        Graphics::{
            Direct3D11::*,
            Direct3D12::*,
            Dxgi::{Common::*, IDXGIDevice},
        },
    },
    core::PCWSTR,
};

const MAX_FRAME_BYTES: u64 = 16 * 1024 * 1024;
const GPU_TIMEOUT: Duration = Duration::from_secs(5);

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn reserve(count: &AtomicUsize, limit: usize) -> io::Result<()> {
    count
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < limit).then_some(n + 1)
        })
        .map(|_| ())
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "shared GPU frame capacity reached",
            )
        })
}

struct Permit {
    local: Arc<AtomicUsize>,
    total: Arc<AtomicUsize>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.local.fetch_sub(1, Ordering::AcqRel);
        self.total.fetch_sub(1, Ordering::AcqRel);
    }
}

struct Reading {
    // Flush submits CopyResource but does not finish it. Keep the opened
    // D3D11 source alive through the copy fence, even after ticket retirement.
    // A destination's own final-draw fence has no imported source.
    _source: Option<ID3D11Texture2D>,
    until: u64,
    fence: ID3D11Fence,
    device: ID3D11Device,
    _permit: Arc<Permit>,
}

impl Reading {
    fn in_flight(&self) -> bool {
        // SAFETY: these are owned, live COM objects; both methods only query the device.
        unsafe {
            self.fence.GetCompletedValue() < self.until
                && self.device.GetDeviceRemovedReason().is_ok()
        }
    }
}

/// Shared admission limit across active and retiring producers.
#[derive(Clone)]
pub struct Dx12FrameBudget {
    limit: usize,
    total: Arc<AtomicUsize>,
    readers: Arc<Mutex<Vec<Reading>>>,
}

impl Dx12FrameBudget {
    /// Creates a host budget for one to 64 immutable frames, each at most 16 MiB.
    pub fn new(limit: usize) -> io::Result<Self> {
        if !(1..=64).contains(&limit) {
            return Err(invalid("invalid host frame capacity"));
        }
        Ok(Self {
            limit,
            total: Arc::default(),
            readers: Arc::new(Mutex::new(Vec::with_capacity(limit))),
        })
    }

    /// Counts charges after reclaiming completed D3D11 reads.
    pub fn allocated(&self) -> usize {
        self.readers
            .lock()
            .expect("GPU retirement mutex")
            .retain(Reading::in_flight);
        self.total.load(Ordering::Acquire)
    }
}

impl std::fmt::Debug for Dx12FrameBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dx12FrameBudget")
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

/// One producer instance, with its own generation and admission limit.
pub struct Dx12FramePool {
    limit: usize,
    local: Arc<AtomicUsize>,
    generation: Arc<()>,
    budget: Dx12FrameBudget,
}

/// An immutable resource and a private one-shot producer fence. Neither NT handle leaves the crate.
pub struct Dx12PendingFrame {
    /// Optional fixture marker and timing sink for the successful GUI import.
    #[cfg(feature = "test-util")]
    pub import_probe: Option<(u16, fn(u16))>,
    generation: Arc<()>,
    texture: OwnedHandle,
    fence: OwnedHandle,
    producer_fence: ID3D12Fence,
    adapter: LUID,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    deadline: Instant,
    closed: bool,
    charge: Arc<Permit>,
}

impl Dx12PendingFrame {
    /// Physical dimensions and native format required of the caller's D3D11 destination.
    pub fn layout(&self) -> ([u32; 2], DXGI_FORMAT) {
        ([self.width, self.height], self.format)
    }
}

impl Dx12FramePool {
    /// Creates an independent producer sharing a host budget. Local capacity is one to eight frames.
    pub fn new(limit: usize, budget: Dx12FrameBudget) -> io::Result<Self> {
        if !(1..=8).contains(&limit) {
            return Err(invalid("invalid producer frame capacity"));
        }
        Ok(Self {
            limit,
            local: Arc::default(),
            generation: Arc::new(()),
            budget,
        })
    }

    fn reserve(&self) -> io::Result<Arc<Permit>> {
        self.budget.allocated();
        reserve(&self.local, self.limit)?;
        if let Err(error) = reserve(&self.budget.total, self.budget.limit) {
            self.local.fetch_sub(1, Ordering::AcqRel);
            return Err(error);
        }
        Ok(Arc::new(Permit {
            local: self.local.clone(),
            total: self.budget.total.clone(),
        }))
    }

    /// Builds the replacement generation while keeping outstanding allocations charged
    /// to the same producer and host.
    pub fn next_generation(&self) -> Self {
        Self {
            limit: self.limit,
            local: self.local.clone(),
            generation: Arc::new(()),
            budget: self.budget.clone(),
        }
    }

    /// Revokes tickets from before resize, renderer replacement, or owner retirement.
    pub fn invalidate(&mut self) {
        self.generation = Arc::new(());
    }

    /// Queues a GPU copy from the producer's rendered, premultiplied 2D texture.
    ///
    /// A full budget yields `WouldBlock`. Call from the renderer's worker; the producer
    /// must continue servicing its usual wgpu device polls to retire submitted copies.
    pub fn begin_copy(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        source: &wgpu::Texture,
    ) -> io::Result<Dx12PendingFrame> {
        let size = source.size();
        let format = match source.format() {
            wgpu::TextureFormat::Bgra8Unorm => DXGI_FORMAT_B8G8R8A8_UNORM,
            wgpu::TextureFormat::Rgba8Unorm => DXGI_FORMAT_R8G8B8A8_UNORM,
            _ => return Err(invalid("unsupported shared texture format")),
        };
        if source.dimension() != wgpu::TextureDimension::D2
            || size.depth_or_array_layers != 1
            || source.sample_count() != 1
            || source.mip_level_count() != 1
            || !source.usage().contains(wgpu::TextureUsages::COPY_SRC)
            || u64::from(size.width) * u64::from(size.height) > MAX_FRAME_BYTES / 4
        {
            return Err(invalid("invalid shared texture geometry or usage"));
        }

        // SAFETY: only query/clone native interfaces while the HAL guards are held.
        // Check both originating devices before submitting any work on the supplied queue.
        let (native, native_queue) = unsafe {
            let native = device
                .as_hal::<wgpu::hal::api::Dx12>()
                .ok_or_else(|| invalid("DX12 device required"))?
                .raw_device()
                .clone();
            let queue = queue
                .as_hal::<wgpu::hal::api::Dx12>()
                .ok_or_else(|| invalid("DX12 queue required"))?
                .as_raw()
                .clone();
            let texture = source
                .as_hal::<wgpu::hal::api::Dx12>()
                .ok_or_else(|| invalid("DX12 texture required"))?;
            let mut source_device: Option<ID3D12Device> = None;
            texture.raw_resource().GetDevice(&mut source_device)?;
            let mut queue_device: Option<ID3D12Device> = None;
            queue.GetDevice(&mut queue_device)?;
            if source_device.as_ref() != Some(&native) || queue_device.as_ref() != Some(&native) {
                return Err(invalid("DX12 producer device mismatch"));
            }
            native.GetDeviceRemovedReason()?;
            (native, queue)
        };

        // Dispatch completed producer callbacks even if an idle renderer has produced
        // no new submissions since its last frame filled the admission budget.
        device
            .poll(wgpu::PollType::Poll)
            .map_err(io::Error::other)?;
        let charge = self.reserve()?;
        let native_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: size.width.into(),
            Height: size.height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            // D3D11 OpenSharedResource1 requires this shared texture to support a render target.
            Flags: D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS
                | D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            ..Default::default()
        };
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            CreationNodeMask: 1,
            VisibleNodeMask: 1,
            ..Default::default()
        };
        // SAFETY: descriptors and COM out-pointers are valid. Both handles are fresh,
        // unnamed, non-inheritable NT handles. OwnedHandle closes each exactly once.
        let (resource, texture, producer_fence, fence, adapter) = unsafe {
            let mut resource: Option<ID3D12Resource> = None;
            native
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_SHARED,
                    &native_desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut resource,
                )
                .map_err(|error| {
                    io::Error::other(format!("create shared DX12 texture: {error}"))
                })?;
            let resource = resource.ok_or_else(|| io::Error::other("missing DX12 resource"))?;
            let producer_fence: ID3D12Fence = native.CreateFence(0, D3D12_FENCE_FLAG_SHARED)?;
            let texture = OwnedHandle::from_raw_handle(
                native
                    .CreateSharedHandle(&resource, None, GENERIC_ALL.0, PCWSTR::null())?
                    .0,
            );
            let fence = OwnedHandle::from_raw_handle(
                native
                    .CreateSharedHandle(&producer_fence, None, GENERIC_ALL.0, PCWSTR::null())?
                    .0,
            );
            (
                resource,
                texture,
                producer_fence,
                fence,
                native.GetAdapterLuid(),
            )
        };
        let desc = wgpu::TextureDescriptor {
            label: Some("Windows shared terminal copy"),
            size,
            dimension: wgpu::TextureDimension::D2,
            mip_level_count: 1,
            sample_count: 1,
            format: source.format(),
            usage: wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        };
        // SAFETY: the fresh committed resource belongs to this device, exactly matches
        // desc and has no prior contents. The full overwrite is its only wgpu use.
        let dest = unsafe {
            let hal = wgpu::hal::dx12::Device::texture_from_raw(
                resource,
                desc.format,
                desc.dimension,
                size,
                1,
                1,
            );
            device.create_texture_from_hal::<wgpu::hal::api::Dx12>(
                hal,
                &desc,
                wgpu::TextureUses::UNINITIALIZED,
            )
        };
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_texture(source.as_image_copy(), dest.as_image_copy(), size);
        queue.submit([encoder.finish()]);
        let submitted = charge.clone();
        queue.on_submitted_work_done(move || drop(submitted));
        // SAFETY: this queue belongs to the same device as the fence. The signal is
        // issued after the wgpu copy. A simultaneous-access texture decays to COMMON
        // at the ExecuteCommandLists boundary, ready for the next D3D11 reader.
        unsafe { native_queue.Signal(&producer_fence, 1)? };
        Ok(Dx12PendingFrame {
            #[cfg(feature = "test-util")]
            import_probe: None,
            generation: self.generation.clone(),
            texture,
            fence,
            producer_fence,
            adapter,
            width: size.width,
            height: size.height,
            format,
            deadline: Instant::now() + GPU_TIMEOUT,
            closed: false,
            charge,
        })
    }

    /// Copies a completed shared frame onto the GUI device's immediate context.
    ///
    /// Returns `false` while the producer fence is pending, without queueing a GPU wait.
    /// On success the caller may sample its own shader-readable D3D11 destination.
    /// Each ticket may deliver once. An incompatible adapter, expired ticket, or device
    /// error lets the caller fall back to ordinary readback.
    ///
    /// # Safety
    /// Invoke on the GUI device's immediate-context thread and serialize with other uses
    /// of that context, as required by D3D11.
    pub unsafe fn try_import(
        &self,
        ticket: &mut Dx12PendingFrame,
        destination: &ID3D11Texture2D,
    ) -> io::Result<bool> {
        if !Arc::ptr_eq(&self.generation, &ticket.generation) {
            return Err(invalid("stale or unrelated shared GPU frame"));
        }
        if ticket.closed {
            return Err(invalid("shared GPU ticket is closed"));
        }
        if Instant::now() >= ticket.deadline {
            ticket.closed = true;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "shared GPU ticket expired",
            ));
        }
        // SAFETY: read-only query on the retained fence.
        match unsafe { ticket.producer_fence.GetCompletedValue() } {
            0 => return Ok(false),
            1 => {}
            _ => {
                ticket.closed = true;
                return Err(io::Error::other("shared GPU producer device lost"));
            }
        }
        ticket.closed = true;
        // SAFETY: caller owns immediate-context access. The resource/fence handles
        // remain valid through OpenShared*, and imported metadata is checked before copying.
        unsafe {
            let device = destination.GetDevice()?;
            device.GetDeviceRemovedReason()?;
            if device
                .cast::<IDXGIDevice>()?
                .GetAdapter()?
                .GetDesc()?
                .AdapterLuid
                != ticket.adapter
            {
                return Err(invalid("shared GPU adapter mismatch"));
            }
            let device5 = device.cast::<ID3D11Device5>()?;
            let mut producer: Option<ID3D11Fence> = None;
            device5
                .OpenSharedFence(HANDLE(ticket.fence.as_raw_handle()), &mut producer)
                .map_err(|error| io::Error::other(format!("open shared DX12 fence: {error}")))?;
            if producer
                .ok_or_else(|| io::Error::other("missing imported fence"))?
                .GetCompletedValue()
                != 1
            {
                return Err(io::Error::other("imported producer fence unavailable"));
            }
            let source: ID3D11Texture2D = device5
                .OpenSharedResource1(HANDLE(ticket.texture.as_raw_handle()))
                .map_err(|error| io::Error::other(format!("open shared DX12 texture: {error}")))?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            source.GetDesc(&mut desc);
            if desc.Width != ticket.width
                || desc.Height != ticket.height
                || desc.Format != ticket.format
                || desc.ArraySize != 1
                || desc.MipLevels != 1
                || desc.SampleDesc.Count != 1
                || desc.SampleDesc.Quality != 0
            {
                return Err(invalid("imported GPU texture descriptor mismatch"));
            }
            let mut target = D3D11_TEXTURE2D_DESC::default();
            destination.GetDesc(&mut target);
            if target.Width != desc.Width
                || target.Height != desc.Height
                || target.Format != desc.Format
                || target.MipLevels != 1
                || target.ArraySize != 1
                || target.SampleDesc != desc.SampleDesc
                || target.Usage != D3D11_USAGE_DEFAULT
                || target.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32 == 0
            {
                return Err(invalid("D3D11 destination descriptor mismatch"));
            }
            let context = device
                .GetImmediateContext()?
                .cast::<ID3D11DeviceContext4>()?;
            let mut done: Option<ID3D11Fence> = None;
            device5.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut done)?;
            let done = done.ok_or_else(|| io::Error::other("missing consumer fence"))?;
            // Reserve retirement before submitting work. If Signal fails, retain the
            // charge until device removal rather than allowing unsafe allocation growth.
            self.budget
                .readers
                .lock()
                .expect("GPU retirement mutex")
                .push(Reading {
                    _source: Some(source.clone()),
                    until: 1,
                    fence: done.clone(),
                    device: device.clone(),
                    _permit: ticket.charge.clone(),
                });
            context.CopyResource(destination, &source);
            let signal = context.Signal(&done, 1);
            context.Flush();
            signal?;
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests;

mod surface;
pub use surface::Dx12Surface;
