//! Report when frames reached an output, for timing measurements.
//!
//! `VIVID_PROFILE_WAYLAND_PRESENTATION=1` prints a line for every frame shown:
//! `vv-wayland-present <submitted> <shown> <refresh interval> <flags>`, in nanoseconds on
//! the monotonic clock. A replaced frame prints `vv-wayland-discard <submitted>`.
// Rust guideline compliant 2026-10-07

use super::WaylandClientStatePtr;
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, globals::GlobalList, protocol::wl_surface::WlSurface,
};
use wayland_protocols::wp::presentation_time::client::{
    wp_presentation::{self, WpPresentation},
    wp_presentation_feedback::{self, WpPresentationFeedback},
};

/// Binds the presentation protocol when this report was requested.
pub(super) fn bind(
    globals: &GlobalList,
    qh: &QueueHandle<WaylandClientStatePtr>,
) -> Option<WpPresentation> {
    let requested = std::env::var_os("VIVID_PROFILE_WAYLAND_PRESENTATION")?;
    (requested == "1").then(|| globals.bind(qh, 1..=1, ()).ok())?
}

/// Reports the fate of the surface's next commit.
pub(super) fn record(
    presentation: &WpPresentation,
    surface: &WlSurface,
    qh: &QueueHandle<WaylandClientStatePtr>,
) {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: The clock writes a timespec to the exclusive reference.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) } == 0 {
        let submitted = now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64;
        presentation.feedback(surface, qh, submitted);
    }
}

impl Dispatch<WpPresentation, ()> for WaylandClientStatePtr {
    fn event(
        _: &mut Self,
        _: &WpPresentation,
        event: wp_presentation::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_presentation::Event::ClockId { clk_id } = event
            && clk_id != libc::CLOCK_MONOTONIC as u32
        {
            eprintln!("vv-wayland-clock {clk_id} is not the monotonic clock");
        }
    }
}

impl Dispatch<WpPresentationFeedback, u64> for WaylandClientStatePtr {
    fn event(
        _: &mut Self,
        _: &WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        submitted: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_presentation_feedback::Event::Presented {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                refresh,
                flags,
                ..
            } => {
                let seconds = u64::from(tv_sec_hi) << 32 | u64::from(tv_sec_lo);
                let shown = seconds * 1_000_000_000 + u64::from(tv_nsec);
                let flags = match flags {
                    WEnum::Value(flags) => flags.bits(),
                    WEnum::Unknown(flags) => flags,
                };
                eprintln!("vv-wayland-present {submitted} {shown} {refresh} {flags}");
            }
            wp_presentation_feedback::Event::Discarded => {
                eprintln!("vv-wayland-discard {submitted}");
            }
            _ => {}
        }
    }
}
