//! Additional windows on the hosted application's private display.

// Rust guideline compliant 2026-10-07

use super::{Target, scene, state::State};
use smithay::{
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::{Resource, protocol::wl_surface::WlSurface},
    },
    utils::Serial,
    wayland::shell::xdg::ToplevelSurface,
};
use std::io;

mod gesture;
use gesture::Gesture;

/// Includes the primary window. Every window also shares the display's SHM,
/// surface, callback and object budgets.
pub(super) const MAX_TOPLEVELS: usize = 8;

pub(super) struct Window {
    pub(super) role: ToplevelSurface,
    pub(super) configure: Serial,
    pub(super) configured: bool,
    // Once placed by the user, anchor each axis at its near or far edge.
    placement: Option<([i32; 2], [bool; 2])>,
    resize_serial: Option<Serial>,
}

impl Window {
    pub(super) fn new(role: ToplevelSurface, configure: Serial) -> Self {
        Self {
            role,
            configure,
            configured: false,
            placement: None,
            resize_serial: None,
        }
    }
    fn send_resize(&mut self) {
        if self.resize_serial.is_none() {
            self.resize_serial = self.role.send_pending_configure();
        }
    }
    pub(super) fn ack_resize(&mut self, serial: Serial) {
        if self.resize_serial.is_some_and(|sent| serial >= sent) {
            self.resize_serial = None;
            self.send_resize();
        }
    }
    pub(super) fn unmap(&mut self) {
        self.placement = None;
        self.resize_serial = None;
        self.role.with_pending_state(|state| {
            state.size = None;
            state.states.unset(xdg_toplevel::State::Resizing);
        });
    }
}

#[derive(Default)]
pub(super) struct Windows {
    pub(super) extra: Vec<Window>,
    active: Option<WlSurface>,
    gesture: Option<Gesture>,
    pub(super) press: Option<(Serial, Target, u32)>,
}

impl Windows {
    pub(super) fn surface(&self, surface: &WlSurface) -> Option<&Window> {
        self.extra
            .iter()
            .find(|window| window.role.wl_surface() == surface)
    }

    pub(super) fn focus(&self, surface: &WlSurface, root: &WlSurface) -> Option<WlSurface> {
        self.extra
            .iter()
            .map(|w| w.role.wl_surface())
            .chain(std::iter::once(root))
            .find(|window| scene::belongs_to(surface, window))
            .cloned()
    }

    fn window_mut(&mut self, surface: &WlSurface) -> Option<&mut Window> {
        self.extra
            .iter_mut()
            .find(|w| w.role.wl_surface() == surface)
    }
    pub(super) fn activate(&mut self, surface: WlSurface) {
        self.active = Some(surface);
    }

    pub(super) fn active<'a>(&'a self, root: &'a WlSurface, scene: &scene::Scene) -> &'a WlSurface {
        self.active
            .as_ref()
            .filter(|surface| surface.is_alive() && scene.has_tree(surface))
            .unwrap_or(root)
    }

    pub(super) fn forget(&mut self, surface: &WlSurface) {
        self.extra.retain(|w| w.role.wl_surface() != surface);
        if self.active.as_ref() == Some(surface) {
            self.active = None;
        }
    }

    pub(super) fn layouts(
        &self,
        root: &WlSurface,
        scene: &scene::Scene,
    ) -> io::Result<Vec<(WlSurface, [i32; 2])>> {
        let Some(canvas) = scene.frame(root) else {
            return Ok(Vec::new());
        };
        let mut layouts = Vec::with_capacity(self.extra.len());
        // A client may assign a later-created window as the parent. Place
        // parents before descendants, once each, using committed geometry.
        for _ in 0..self.extra.len() {
            let count = layouts.len();
            for (index, window) in self.extra.iter().enumerate() {
                let surface = window.role.wl_surface();
                if !window.configured
                    || !window.role.alive()
                    || scene.frame(surface).is_none()
                    || layouts.iter().any(|(placed, _)| placed == surface)
                {
                    continue;
                }
                let own = scene.window_geometry(surface)?;
                let parent = window.role.parent().filter(|surface| {
                    surface.is_alive()
                        && scene.frame(surface).is_some()
                        && (surface == root || self.surface(surface).is_some())
                });
                let mut location = [16 * (index as i32 + 1); 2];
                if let Some(parent) = parent {
                    let origin = if &parent == root {
                        [0, 0]
                    } else if let Some((_, origin)) =
                        layouts.iter().find(|(surface, _)| surface == &parent)
                    {
                        *origin
                    } else {
                        continue;
                    };
                    let bounds = scene.window_geometry(&parent)?;
                    location = [
                        origin[0] + bounds.loc.x + (bounds.size.w - own.size.w) / 2,
                        origin[1] + bounds.loc.y + (bounds.size.h - own.size.h) / 2,
                    ];
                }
                if let Some((edge, far)) = window.placement {
                    location = [
                        edge[0] - if far[0] { own.size.w } else { 0 },
                        edge[1] - if far[1] { own.size.h } else { 0 },
                    ];
                }
                let origin = [
                    location[0].clamp(0, (canvas.logical_size[0] as i32 - own.size.w).max(0))
                        - own.loc.x,
                    location[1].clamp(0, (canvas.logical_size[1] as i32 - own.size.h).max(0))
                        - own.loc.y,
                ];
                layouts.push((surface.clone(), origin));
            }
            if layouts.len() == count {
                break;
            }
        }
        Ok(layouts)
    }
}

impl State {
    pub(super) fn clicked_window(&self, surface: &WlSurface) -> Option<WlSurface> {
        let root = self.root.as_ref()?.wl_surface();
        let window = self.windows.focus(surface, root)?;
        (self.windows.active(root, &self.scene) != &window && !self.popups.has_grabs())
            .then_some(window)
    }
}
