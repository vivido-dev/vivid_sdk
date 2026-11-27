//! Bounded native GPU frame transfers for in-process application hosts.

#[cfg(target_os = "linux")]
pub mod dmabuf;

#[cfg(target_os = "macos")]
mod metal;
#[cfg(target_os = "macos")]
pub use metal::*;

#[cfg(windows)]
mod dx12;
#[cfg(windows)]
pub use dx12::*;
