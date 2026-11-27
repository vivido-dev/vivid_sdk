//! Additional windows on the hosted application's private display.

use super::{scene, state::State};
use smithay::{
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    utils::Serial,
    wayland::shell::xdg::ToplevelSurface,
};
use std::io;

/// Includes the primary window. Every window also shares the display's SHM,
/// surface, callback and object budgets.
pub(super) const MAX_TOPLEVELS: usize = 8;

pub(super) struct Window {
    pub(super) role: ToplevelSurface,
    pub(super) configure: Serial,
    pub(super) configured: bool,
}

#[derive(Default)]
pub(super) struct Windows {
    pub(super) extra: Vec<Window>,
    active: Option<WlSurface>,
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
