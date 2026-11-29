#![cfg(any(target_os = "linux", target_os = "freebsd"))]
mod linux;

#[cfg(all(target_os = "linux", feature = "linux-dmabuf"))]
pub use gpui_wgpu::{ClientDmabufSurface, ClientTextures, DmabufSurface, gui_render_node};
pub use linux::{current_platform, linux_platform};
