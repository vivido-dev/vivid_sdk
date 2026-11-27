# vivid_gpu_share

Optional native GPU-frame constituent of `vivid_sdk`. On macOS it copies
completed WGPU textures into immutable IOSurfaces. On Windows it exports
D3D12 textures and fences for a D3D11 host. On Linux the `dmabuf` module
provides bounded Vulkan DMA-BUF images and explicit acquire/release fences.
The Linux Terminal renderer integration is pending.

The `gui` feature adds painting into the migrated GPUI runtime on macOS and
Windows. Default builds create no GUI or event loop.

See [the SDK contract](../docs/GUI-GPU-SHARING.md) for supported formats, limits,
threading, completion, lifetime, verification and remaining production work.
