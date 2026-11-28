# Experimental native GPU frames

The optional `gpu-share` feature exposes `vivid_sdk::gpu_share` on macOS,
Windows and Linux. Native FFI lives in the separate `vivid_gpu_share`
constituent. The SDK crate keeps `forbid(unsafe_code)`. Transfers stay within
one host process.

## Linux Vulkan DMA-BUF storage and synchronization

The `dmabuf` module takes the live Vulkan instance, physical device, logical
device and enabled extension list from each renderer. Both devices must
support Vulkan 1.1 queries, explicit DRM modifiers, DMA-BUF memory FDs and
binary SYNC_FD semaphore import/export. The pool accepts single-plane linear
BGRA8/RGBA8 UNORM images for GPU transfer. Each axis is bounded to 2048 and
the actual dedicated allocation, including row padding, is limited to 16 MiB.

Create a host `Budget` and a `Pool` for each terminal. Send a pool clone to
each renderer. The producer allocates an image and ticket, records a full GPU
write between the image’s access barriers, and signals its semaphore. Publishing
the ticket exports that allocation’s acquire fence. Give the consumer the pending
transfer and the expected frame key from the producer image.

`Pool::try_import` returns `Ok(None)` while the producer is pending. The
caller can draw another pane immediately. A ticket expires five seconds after
allocation. Admission checks the owner generation, allocation identity, physical
device and driver. The consumer waits on the imported semaphore at ALL_COMMANDS,
records its own acquire barrier, copies the pixels into a local GUI texture,
and releases ownership after the copy. Retain each native image until its queue
use completes. The consumer can export its final signal with `Image::release`
and poll `Completion::ready` on later passes. On replacement, distribute the new
pool generation to both renderers. Outstanding images retain their original
charges and older pool clones can no longer admit frames.

### Client buffers from nested Wayland applications

`dmabuf::client::Importer` reads DMA-BUFs that an independent client allocated.
It opens its own instance and device with `VK_EXT_physical_device_drm`. It
reports the adapter's render node, and `formats()` lists the importable
single-plane RGBA8 format/modifier pairs. `import` checks client parameters
against the DMA-BUF's size from `lseek` and duplicates the descriptor.
`read` acquires the image from the foreign queue family in `GENERAL` layout,
copies one region to staging memory, releases it back and waits for the fence.
`writers_done` polls a DMA-BUF for completed implicit writes without blocking.
With the `test-util` feature, `client::testing::Producer` plays the client
renderer, including a held write fence attached through
`DMA_BUF_IOCTL_IMPORT_SYNC_FILE`.

Vivido’s offscreen producer and the GPUI renderer request sharing extensions
when opening compatible Linux Vulkan devices. The registered Terminal selects
this path with the compositor’s `gpu-sharing` feature and the per-pane option
`frame_transfer = "gpu"`. Readback is the default.

`Display::begin_linux_shared_frame` queues a copy of the complete RGBA8 terminal
render target and returns its frame key and pending transfer. Vivido keeps the
source immutable until the copy is submitted. The source and exported image
each hold a pool allocation permit. A device worker submits the copy and drives
completion so that a pending driver fence can expire without blocking the PTY.
The GUI stores one offer
per surface generation. When the acquire fence is ready, the renderer copies
the image into a GUI-owned RGBA texture and samples it on its own queue. The
destination and in-flight copies share the pane and host allocation limits.
GPUI is the final consumer of each single-use imported allocation. Its copy
waits on the producer's acquire fence and records the release ownership barrier.
Queue completion or device teardown retires the image. The producer never
reuses this allocation, so there is no outgoing fence recipient. Consumers
that hand storage back for reuse must submit the release signal, export it with
`Image::release` and wait for `Completion::ready` before returning the storage.
Resize, visibility changes and close retire the surface. When Wayland replaces the
GUI's logical device, the host gives each pane a fresh pool generation and keeps
its terminal process. A producer that withdraws an unpublished offer drops that
frame. An incompatible or expired import selects readback for the affected pane.
[Linux qualification](../../docs/plans/2026-11-26-vivid-stack/r02-linux-sharing.md)

## Windows DX12 to D3D11 embedding

Create a `Dx12FrameBudget` for the host and a `Dx12FramePool` for each
producer lifetime. On the Vivido render worker, `Display::begin_windows_shared_frame`
exports the completed terminal render target. Raw wgpu producers can use
`Dx12FramePool::begin_copy` directly. The source must be single-sample,
single-mip 2D RGBA8Unorm or BGRA8Unorm with `COPY_SRC`. The limit is 16 MiB
per frame, one to eight frames per producer and up to 64 across the host.
Invalidate the pool on resize, hide or device replacement. Restarted producers
get a fresh pool. Keep the host budget across all these transitions.

On the GUI immediate-context thread, supply a caller-owned, shader-readable
D3D11 default-usage texture matching `Dx12PendingFrame::layout()` to
`Dx12FramePool::try_import`. A pending fence yields `Ok(false)`; after five
seconds its ticket expires. A successful copy yields `Ok(true)` and the GUI
can sample the destination on the same context. Unsupported formats, devices
or adapters, stale tickets, and driver errors return an error so the embedder
can choose readback. The source allocation stays charged during both producer
work and the submitted consumer copy. The optional `Dx12Surface` scene adapter
shares the producer budget with its single reusable GUI destination. It accepts one pending ticket and two outstanding
draws, retains the destination charge through the last draw fence, and revokes
retained scenes on close or replacement. The packaged Windows Terminal selects
this adapter when built with `gpu-sharing` and configured with
`frame_transfer = "gpu"`. Export/import failures switch only that pane to readback.

Run the constituent check on a Windows graphics host with
`cargo test --locked --manifest-path gpu-share/Cargo.toml held_owner_expires -- --ignored`
from the SDK directory. It holds one real producer queue, samples an independent
peer, forces the held ticket's deadline, verifies a replacement of a different
size, then releases the old queue and checks retirement. Its staging readback
is a pixel oracle. The additional native `gui_draw_retires` test checks the GUI sampling callback,
device replacement fallback and a surviving peer. Native driver execution and
end-to-end Windows GPUI display qualification remain open.

## macOS Metal and IOSurface

Enabling both `gpu-share` and `gui` adds `Frame::paint` for the GPUI runtime.

Create one `Pool` per producer and call `Pool::begin_copy(device, queue, source)`
on its native renderer worker after drawing. Poll the returned `Pending` from
the event pump. Sources must be complete,
premultiplied-alpha, single-sample, single-mip, two-dimensional RGBA8Unorm or
BGRA8Unorm images. Both formats require COPY_SRC; RGBA also requires
TEXTURE_BINDING. Use resources from the same logical WGPU device. Physical
Metal device checks reject mismatches; ordinary WGPU validation still applies.

Each pool lazily caches one RGBA conversion pipeline, sampler and bind-group
layout for its most recent logical WGPU device. Pool clones share that cache;
resizing does not rebuild it. Logical device equality is required even when two
devices have the same Metal registry ID. An export on another logical device
evicts the old cache, including a direct BGRA export that needs no conversion.
On the native worker, call `Pool::clear_cache` when hiding or retiring the
renderer so caches do not prolong device ownership. The next export rebuilds
lazily. Clearing or dropping caches does not revoke frames or encoded work;
WGPU command ownership preserves pending pipelines through completion.
Allocation permits retain no cache/device, avoiding completion-callback cycles.

Each live frame owns an immutable BGRA IOSurface lease. BGRA sources use a GPU
texture copy; RGBA sources use WGPU's texture blitter for GPU conversion. Neither
transfer maps pixels into CPU memory. Later producer redraws cannot mutate a
retained frame. Only the last producer/HAL/scene/consumer-GPU reference can return
a successful lease's allocation and CoreVideo mapping to the idle cache. Each new
lease starts ineligible for reuse; cancellation, expiry or failed completion
discards it after submitted work retires, including a previously recycled image.

Idle images belong to one pool generation for the current logical device and
physical size. Resize, device change or `clear_cache` retires that generation.
Late references can release their charged allocation but cannot refill a new
generation. Each pool permits one through eight resident allocations, including
idle images and older retiring generations; each image is limited to 2048 pixels
per axis and 16 MiB. Exhaustion returns WouldBlock before native allocation.
IDs increase for every successful export, including reused allocations, and are
not complete app identities. The host must retain its ordinary owner identity
and reject closed-owner publication.

Use `Pool::with_budget` with a cloned `Budget` to bound active and retiring
producers together. Aggregate budgets allow one through 64 resident allocations,
bounding pixel payload to at most 1 GiB before driver overhead. Both local and
aggregate slots follow the native allocation through consumer retirement and
idle caching. `allocated()` reports charged resident slots; `retained()` reports
active leases, excluding idle entries. Neither is a physical memory measurement.
An idle cache can consume budget while `retained()` is zero. Clear unused pools'
caches to return idle capacity; a producer cannot evict another producer's cache.
Dropping a pool releases its idle entries while outstanding work stays charged.
Failed admission does not mint a frame serial or increase allocation counts;
geometry changes may first evict idle images from the old generation.

Publication requires completion of the exact producer submission, under an
absolute five-second deadline. `Pending::poll` observes progress without waiting
by polling the copy’s submission index with a zero timeout. The blocking path waits
for the same index with the remaining deadline. Both recheck the deadline before
returning the frame. Completion or error consumes the operation; late
polls fail. Producer redraws may proceed after submission because queue ordering
precedes those later writes. `Pool::copy` and `Pending::wait` supply synchronous
worker-only convenience and teardown paths. Native objects and both quotas remain
retained through submitted work, including cancellation and error retirement.
The native resize regression submits two sizes on the same producer queue.
A withheld Metal event stalls the second copy while the first lease can finish.
Both IOSurfaces preserve their respective pixels after the resize completes.
Keep the producer's device-loss/error monitor: WGPU completion callbacks alone
do not prove successful rendering. During the GUI paint phase, call
`frame.paint(bounds, window)` on an `Arc<Frame>`. The scene and renderer retain
that lease, its pixel buffer and its Metal mapping until the consumer GPU
command finishes. The renderer checks the producer's physical device identity.
The Apple renderer regressions hold a submitted draw behind a Metal event
while dropping its scene and renderer. A fresh renderer draws a different size
and color before the old command completes. Both packed BGRA and NV12 retain
their surface lease through teardown, reproduce the reference pixels, and
release the lease after completion.
For SDK packed frames the Apple renderer samples the very CoreVideo Metal
mapping that the export worker prepared before GPU submission. It checks the
native device, backing IOSurface identity, plane, pixel format, texture type
and extent. The checked lease still gates publication. A same-size mapping
from another allocation is rejected. Packed surfaces supplied without a
mapping use a separate cache from NV12 video surfaces. The shader samples
premultiplied pixels and converts the filtered sample to the renderer's existing
blend convention, including zero alpha.

Native ownership follows Apple's
[Core Video texture-cache contract](https://developer.apple.com/documentation/corevideo/cvmetaltexturecachecreatetexturefromimage(_:_:_:_:_:_:_:_:_:)),
which requires keeping the CoreVideo Metal texture alive while GPU commands use
it. Holding only the underlying Metal texture does not replace that ownership.

This proves a transfer/lifetime mechanism, not physical display completion or a
performance advantage. The prototype now reuses released native images and
CoreVideo mappings, while importing them into WGPU for each lease. Each native allocation owns a Metal shared event. The WGPU submission
contains the export and a trailing command buffer that signals the pool-local
frame serial. Recycling an IOSurface advances its event value. A replacement
pool owns a separate event even when its serial matches. Before publication the
worker checks both WGPU retirement and the exact Metal event value.

The native regression queues a GPU read on an independent Metal queue while a
recycled allocation still has its previous value. It holds the producer past
the publication deadline, verifies a replacement with the same serial, then
releases the producer. A prompt release yields the original pixels. With the
full five-second deadline on Apple M4 a retired read can instead finish with
Metal command-buffer error 2 (GPU timeout). Its destination must be discarded.
The same consumer queue must subsequently read the replacement's exact pixels. Registered
Terminal views can now prepare a pending import on the GUI thread. A private Metal queue
waits on that lease's handoff event while the common draw queue remains available. Canceling
the lease can release this wait without advancing the original producer event. Sampling the
original mapping still requires successful producer retirement and the exact revision.
Physical device-loss acceptance across two renderers, cross-device
behavior and native Linux/Windows paths still need production acceptance.
The compositor's optional Terminal adapter now supplies runtime/revision guards
and bounded asynchronous export across resize, hide, close and replacement.

Run the native constituent regression explicitly from `gpu-share/`:

```sh
cargo test --all-targets --all-features -- --include-ignored
```

It checks both formats, immutable content after source redraw, capacity charged
through cloned leases, returned capacity, monotonic IDs and rejection of invalid
geometry/format/usage. Further regressions cover queue ordering through later
redraws, one-time polling, absolute expiry, cancellation and aggregate admission
across dropped producers/replacements reusing local frame IDs. Its CPU readback
is a test oracle only. Cache regressions cover reuse through resize, distinct
logical devices on one Metal device, BGRA eviction, clearing/drop during pending
work, cloned pools, retained frames and peer isolation.
Image reuse regressions additionally cover idle quota charging, final-reference
retirement, native buffer reuse with increasing serials, old-generation rejection
across resize/clear/owner drop, and discard on expiry/cancellation. The compositor's
`--terminal-gpu-sharing-check` is the independent native-renderer/GUI acceptance
fixture. Its `--gpu-panes-render-check` additionally exercises normal registered
Terminal views in a mixed tiling shell, full-quota input, resize, hide/show,
replacement and retirement, with independent full-frame source comparisons.
See the compositor performance document for scope and invocation.

The compositor's `--gpu-panes-loss-check` additionally destroys one producer's
logical WGPU device with a submitted export still unpublished. It requires a
real loss notification and the normal export-health failure path. It checks a
consumer-held old image through explicit Restart, fresh owner identity, stale
request rejection, peer input/rendering, recovered pixels and final allocation
retirement. The developer build enables Vivido's existing `test-util` feature;
ordinary builds contain no destruction hook. This is controlled producer-device
failure on one Metal device, not physical GPU removal, a driver reset or failure
of the GUI consumer device. Those platform acceptance gates remain open.

`cargo run --release --locked --example export_cost` from `gpu-share/` measures
isolated native submission and completion cost for both formats at three sizes.
It completes a fixed source upload before timing, warms up four exports, then
records 24 sequential samples per case. It excludes source rendering, GUI
adoption and consumer/display presentation; it is not an application latency or
throughput benchmark. The compositor performance document preserves the measured
before/after pipeline-cache and image-reuse comparisons, exact source patches
and build records.
