//! Device polling that reports a lost device instead of panicking.

// Rust guideline compliant 2026-10-07
use std::{
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
};

/// Why a poll did not complete.
#[derive(Debug)]
pub(crate) enum PollFailure {
    /// The driver reported the device lost. Its submitted work never completes here.
    Lost,
    /// The wait ended early or named an unknown submission.
    Poll(wgpu::PollError),
}

impl fmt::Display for PollFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lost => f.write_str("the GPU device was lost"),
            Self::Poll(error) => error.fmt(f),
        }
    }
}

/// Polls a device that the driver may have lost.
///
/// # Errors
/// Returns [`PollFailure::Lost`] when the driver reports a lost device, for which wgpu
/// itself panics. An explicitly destroyed device still polls normally.
pub(crate) fn poll(
    device: &wgpu::Device,
    kind: wgpu::PollType,
) -> Result<wgpu::PollStatus, PollFailure> {
    // wgpu raises this panic only after its core has returned and released every lock, so
    // the device stays consistent and can still be dropped.
    catch_unwind(AssertUnwindSafe(|| device.poll(kind)))
        .map_err(|_| PollFailure::Lost)?
        .map_err(PollFailure::Poll)
}
