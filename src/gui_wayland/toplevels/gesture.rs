//! Pointer-initiated placement and resizing for floating xdg toplevels.

// Rust guideline compliant 2026-10-07

use crate::gui_wayland::{Input, Target, invalid, scene, state::State};
use smithay::{
    input::{Seat, pointer::MotionEvent},
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::protocol::{wl_seat::WlSeat, wl_surface::WlSurface},
    },
    utils::{SERIAL_COUNTER, Serial},
    wayland::{
        compositor::with_states,
        shell::xdg::{SurfaceCachedState, ToplevelSurface},
    },
};
use std::io;

pub(super) struct Gesture {
    surface: WlSurface,
    target: Target,
    button: u32,
    pointer: [i32; 2],
    origin: [i32; 2],
    size: [i32; 2],
    canvas: [u32; 2],
    // -1 and +1 are the low and high resize edge, zero leaves that axis fixed.
    edges: Option<[i32; 2]>,
}

impl State {
    pub(in crate::gui_wayland) fn begin_window_gesture(
        &mut self,
        role: &ToplevelSurface,
        seat: &WlSeat,
        serial: Serial,
        edge: Option<xdg_toplevel::ResizeEdge>,
    ) {
        let surface = role.wl_surface();
        if Seat::<Self>::from_resource(seat).as_ref() != Some(&self.seat)
            || self.dragging
            || self.popups.has_grabs()
            || self.windows.gesture.is_some()
            || self.windows.surface(surface).is_none()
            || self.keyboard_focus().as_ref() != Some(surface)
        {
            return;
        }
        let Some((press, target, time)) = self.windows.press else {
            return;
        };
        if press != serial || self.target() != Some(target) {
            return;
        }
        let pointer = self.seat.get_pointer().expect("nested pointer");
        let Some(start) = pointer
            .grab_start_data()
            .filter(|_| pointer.has_grab(serial))
        else {
            return;
        };
        if !start
            .focus
            .as_ref()
            .is_some_and(|(focus, _)| scene::belongs_to(focus, surface))
        {
            return;
        }
        let (Some(origin), Ok(bounds)) = (
            self.scene.origin(surface),
            self.scene.window_geometry(surface),
        ) else {
            return;
        };
        use xdg_toplevel::ResizeEdge as E;
        let edges = match edge {
            None => None,
            Some(E::Left) => Some([-1, 0]),
            Some(E::Right) => Some([1, 0]),
            Some(E::Top) => Some([0, -1]),
            Some(E::Bottom) => Some([0, 1]),
            Some(E::TopLeft) => Some([-1, -1]),
            Some(E::TopRight) => Some([1, -1]),
            Some(E::BottomLeft) => Some([-1, 1]),
            Some(E::BottomRight) => Some([1, 1]),
            Some(_) => return,
        };
        self.windows.gesture = Some(Gesture {
            surface: surface.clone(),
            target,
            button: start.button,
            pointer: [
                start.location.x.floor() as i32,
                start.location.y.floor() as i32,
            ],
            origin: [origin[0] + bounds.loc.x, origin[1] + bounds.loc.y],
            size: [bounds.size.w, bounds.size.h],
            canvas: self.logical_size,
            edges,
        });
        // The window manager now owns motion and release. Leave the requesting
        // client so a release on its decoration cannot activate a widget.
        let serial = SERIAL_COUNTER.next_serial();
        pointer.unset_grab(self, serial, time);
        pointer.motion(
            self,
            None,
            &MotionEvent {
                location: start.location,
                serial,
                time,
            },
        );
        pointer.frame(self);
    }

    pub(in crate::gui_wayland) fn retire_window_gesture(&mut self, surface: &WlSurface) {
        if self
            .root
            .as_ref()
            .is_some_and(|role| role.wl_surface() == surface)
            || self
                .windows
                .gesture
                .as_ref()
                .is_some_and(|gesture| &gesture.surface == surface)
        {
            self.cancel_window_gesture();
        }
    }

    pub(in crate::gui_wayland) fn cancel_window_gesture(&mut self) {
        if let Some(gesture) = self.windows.gesture.take()
            && gesture.edges.is_some()
            && let Some(window) = self.windows.window_mut(&gesture.surface)
            && window.role.alive()
            && window.configured
        {
            window
                .role
                .with_pending_state(|state| state.states.unset(xdg_toplevel::State::Resizing));
            window.send_resize();
        }
    }

    pub(in crate::gui_wayland) fn check_window_gesture(&mut self) {
        if let Some(g) = &self.windows.gesture
            && (self.root_serial != g.target.root
                || self.logical_size != g.canvas
                || self.keyboard_focus().as_ref() != Some(&g.surface)
                || self.scene.frame(&g.surface).is_none()
                || self.windows.surface(&g.surface).is_none()
                || self.popups.has_grabs())
        {
            self.cancel_window_gesture();
        }
    }

    /// A captured gesture consumes only compositor actions under its original press target.
    pub(in crate::gui_wayland) fn window_gesture_input(
        &mut self,
        original: Target,
        current: bool,
        event: Input,
    ) -> io::Result<Option<bool>> {
        let Some(g) = &self.windows.gesture else {
            return Ok(None);
        };
        if original != g.target && !current {
            return Ok(Some(false));
        }
        match event {
            Input::Motion { x, y } => {
                if !x.is_finite()
                    || !y.is_finite()
                    || x < 0.
                    || y < 0.
                    || x >= f64::from(g.canvas[0])
                    || y >= f64::from(g.canvas[1])
                {
                    return Err(invalid("pointer outside Wayland canvas"));
                }
                let diff = [
                    x.floor() as i32 - g.pointer[0],
                    y.floor() as i32 - g.pointer[1],
                ];
                let mut anchor = g.origin;
                let mut far = [false; 2];
                let mut size = g.size;
                let Some(window) = self
                    .windows
                    .extra
                    .iter_mut()
                    .find(|w| w.role.wl_surface() == &g.surface)
                else {
                    return Ok(Some(false));
                };
                if let Some(edges) = g.edges {
                    let limits = with_states(&g.surface, |states| {
                        *states.cached_state.get::<SurfaceCachedState>().current()
                    });
                    for i in 0..2 {
                        if edges[i] == 0 {
                            continue;
                        }
                        far[i] = edges[i] < 0;
                        if far[i] {
                            anchor[i] += size[i];
                        }
                        let available = if far[i] {
                            anchor[i]
                        } else {
                            g.canvas[i] as i32 - anchor[i]
                        };
                        let client_min = [limits.min_size.w, limits.min_size.h][i];
                        let client_max = [limits.max_size.w, limits.max_size.h][i];
                        let high = if client_max > 0 {
                            available.min(client_max)
                        } else {
                            available
                        }
                        .max(1);
                        size[i] =
                            (size[i] + edges[i] * diff[i]).clamp(client_min.clamp(1, high), high);
                    }
                    window.role.with_pending_state(|state| {
                        state.size = Some((size[0], size[1]).into());
                        state.states.set(xdg_toplevel::State::Resizing);
                    });
                    window.send_resize();
                } else {
                    for i in 0..2 {
                        anchor[i] =
                            (anchor[i] + diff[i]).clamp(0, (g.canvas[i] as i32 - size[i]).max(0));
                    }
                }
                if window.placement != Some((anchor, far)) {
                    window.placement = Some((anchor, far));
                    self.dirty = true;
                }
            }
            Input::Button {
                code,
                pressed: false,
            } if code == g.button => self.cancel_window_gesture(),
            Input::Leave | Input::DismissPopups => self.cancel_window_gesture(),
            Input::Key { .. } => return Ok(None),
            _ => return Ok(Some(false)),
        }
        Ok(Some(true))
    }
}
