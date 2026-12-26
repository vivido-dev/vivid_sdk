//! Application windows beyond the first, composed into the one published canvas.
//!
//! The Vivid surface carries one raster canvas per application. Windows the
//! application opens later, such as dialogs and popup menus, are drawn over that
//! canvas in stacking order. Windows are modal unless explicitly configured.

// Rust guideline compliant 2026-10-07
use crate::gui::{AnyWindowHandle, App, AsyncApp, Bounds, Global, Pixels, Point, point, px, size};

/// Offset between successive secondary windows that share a center.
const CASCADE: f32 = 24.;
/// Maximum secondary windows composed; later ones are refused input and pixels.
pub(super) const MAX_WINDOWS: usize = 8;

/// One composed raster in physical pixels.
pub(super) struct Raster {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) rgba: Vec<u8>,
}

/// Input policy for a secondary window in the application's raster canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowInteraction {
    /// Block input to lower windows until this window closes.
    Modal,
    /// A press outside can activate another window without closing this one.
    NonModal,
}

#[derive(Clone, Copy)]
struct Placement {
    parent: AnyWindowHandle,
    offset: Point<Pixels>,
    interaction: WindowInteraction,
}

#[derive(Default)]
struct Placements(Vec<(AnyWindowHandle, Placement)>);
impl Global for Placements {}

/// Position a newly opened secondary window in its parent's logical coordinates.
/// Call on the producer GUI thread immediately after opening the child. The
/// placement follows the parent and is clamped to the shared canvas. Children
/// close with their parent. Ordinary unregistered windows stay centered and modal.
///
/// # Errors
/// Rejects invalid offsets, missing windows, cycles, or a full placement table.
pub fn place_secondary_window(
    cx: &mut App,
    child: AnyWindowHandle,
    parent: AnyWindowHandle,
    offset: Point<Pixels>,
    interaction: WindowInteraction,
) -> std::io::Result<()> {
    let live = cx.windows();
    if !live.contains(&child)
        || !live.contains(&parent)
        || !f32::from(offset.x).is_finite()
        || !f32::from(offset.y).is_finite()
    {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let entries = &mut cx.default_global::<Placements>().0;
    entries.retain(|(handle, _)| live.contains(handle));
    let mut ancestor = parent;
    loop {
        if ancestor == child {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let Some((_, placement)) = entries.iter().find(|(h, _)| *h == ancestor) else {
            break;
        };
        ancestor = placement.parent;
    }
    if entries.len() >= MAX_WINDOWS || entries.iter().any(|(h, _)| *h == child) {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    entries.push((
        child,
        Placement {
            parent,
            offset,
            interaction,
        },
    ));
    Ok(())
}

struct Layer {
    handle: AnyWindowHandle,
    bounds: Bounds<Pixels>,
    region: Option<Region>,
    placement: Option<Placement>,
}

/// Convert normalized window coordinates to the published canvas.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct Region {
    origin: [f64; 2],
    extent: [f64; 2],
}
impl Region {
    pub(super) const FULL: Self = Self {
        origin: [0.; 2],
        extent: [1.; 2],
    };
    pub(super) fn new(bounds: Bounds<Pixels>, logical: [f32; 2]) -> Self {
        let [w, h] = logical.map(f64::from);
        let px = |value| f64::from(f32::from(value));
        Self {
            origin: [px(bounds.origin.x) / w, px(bounds.origin.y) / h],
            extent: [px(bounds.size.width) / w, px(bounds.size.height) / h],
        }
    }
    pub(super) fn corners(self, [x0, y0, x1, y1]: [f64; 4]) -> [f64; 4] {
        let x = |v: f64| (self.origin[0] + v * self.extent[0]).clamp(0., 1.);
        let y = |v: f64| (self.origin[1] + v * self.extent[1]).clamp(0., 1.);
        [x(x0), y(y0), x(x1), y(y1)]
    }
}
impl Layer {
    fn modal(&self) -> bool {
        self.placement
            .is_none_or(|p| p.interaction == WindowInteraction::Modal)
    }
}

#[derive(Default)]
pub(super) struct Windows {
    stack: Vec<Layer>,
    active: Option<AnyWindowHandle>,
}

impl Windows {
    /// Returns true when the base image needs recomposing, including after
    /// the last secondary window closes without dirtying the main view.
    pub(super) fn refresh(&mut self, main: AnyWindowHandle, cx: &mut AsyncApp) -> bool {
        let mut live = cx.update(|cx| cx.windows());
        let old = self.stack.len();
        let placements = cx.update(|cx| {
            let entries = &mut cx.default_global::<Placements>().0;
            entries.retain(|(handle, _)| live.contains(handle));
            entries.clone()
        });
        while let Some((orphan, _)) = placements
            .iter()
            .find(|(h, p)| live.contains(h) && !live.contains(&p.parent))
        {
            live.retain(|h| h != orphan);
            let _ = orphan.update(cx, |_, window, _| window.remove_window());
        }
        self.stack.retain(|layer| live.contains(&layer.handle));
        let removed = self.stack.len() != old;
        // Register parents before descendants even if a window ID slot was reused.
        while self.stack.len() < MAX_WINDOWS {
            let added = live.iter().find_map(|&handle| {
                if handle == main || self.stack.iter().any(|layer| layer.handle == handle) {
                    return None;
                }
                let placement = placements
                    .iter()
                    .find(|(h, _)| *h == handle)
                    .map(|(_, p)| *p);
                if placement.is_some_and(|p| {
                    p.parent != main && !self.stack.iter().any(|l| l.handle == p.parent)
                }) {
                    return None;
                }
                Some(Layer {
                    handle,
                    bounds: Bounds::default(),
                    region: None,
                    placement,
                })
            });
            let Some(layer) = added else { break };
            self.active = Some(layer.handle);
            self.stack.push(layer);
        }
        if self
            .active
            .is_none_or(|h| h != main && !self.stack.iter().any(|l| l.handle == h))
        {
            self.active = Some(self.stack.last().map_or(main, |l| l.handle));
        }
        removed
    }

    pub(super) fn is_empty(&self) -> bool {
        self.stack.is_empty()
    }

    pub(super) fn target(
        &self,
        main: AnyWindowHandle,
    ) -> (AnyWindowHandle, Point<Pixels>, Option<Region>) {
        self.stack
            .iter()
            .rev()
            .find(|l| Some(l.handle) == self.active || l.modal())
            .map_or((main, Point::default(), Some(Region::FULL)), |l| {
                (l.handle, l.bounds.origin, l.region)
            })
    }

    pub(super) fn press(&mut self, main: AnyWindowHandle, position: Point<Pixels>) -> bool {
        let old = self.target(main).0;
        let next = self
            .stack
            .iter()
            .rev()
            .find(|l| l.modal() || l.bounds.contains(&position))
            .map_or(main, |l| l.handle);
        self.active = Some(next);
        old != next
    }

    /// Renders every secondary window and draws it over `canvas`.
    ///
    /// `logical` is the canvas size in logical pixels. A window larger than the
    /// canvas is resized to fit. Windows are centered, cascading by
    /// [`CASCADE`] and clamped to the canvas.
    pub(super) fn compose(
        &mut self,
        canvas: &mut Raster,
        logical: [f32; 2],
        cx: &mut AsyncApp,
    ) -> std::io::Result<()> {
        let scale = canvas.width as f32 / logical[0].max(1.);
        for index in 0..self.stack.len() {
            let (parents, layers) = self.stack.split_at_mut(index);
            let layer = &mut layers[0];
            let handle = layer.handle;
            let rendered = handle.update(cx, |_, window, cx| {
                window.advance_offscreen_frame(cx);
                let current = window.viewport_size();
                let fitted = size(
                    current.width.min(px(logical[0])),
                    current.height.min(px(logical[1])),
                );
                if fitted != current {
                    window.resize(fitted);
                    window.bounds_changed(cx);
                }
                let arena = window.needs_draw().then(|| window.draw(cx));
                let image = window.render_to_image();
                if let Some(arena) = arena {
                    arena.clear(cx);
                }
                (image, fitted)
            });
            // A window closed during this turn leaves the stack on the next refresh.
            let Ok((image, fitted)) = rendered else {
                continue;
            };
            let image = image.map_err(std::io::Error::other)?;
            let requested = layer.placement.map(|p| {
                let parent = parents
                    .iter()
                    .find(|l| l.handle == p.parent)
                    .map_or(Point::default(), |l| l.bounds.origin);
                parent + p.offset
            });
            let origin = place(logical, fitted, requested, index);
            layer.bounds = Bounds::new(origin, fitted);
            layer.region = Some(Region::new(layer.bounds, logical));
            let layer = Raster {
                width: image.width(),
                height: image.height(),
                rgba: image.into_raw(),
            };
            blend(
                canvas,
                &layer,
                [
                    (f32::from(origin.x) * scale).round() as u32,
                    (f32::from(origin.y) * scale).round() as u32,
                ],
            );
        }
        Ok(())
    }
}

fn place(
    logical: [f32; 2],
    fitted: crate::gui::Size<Pixels>,
    requested: Option<Point<Pixels>>,
    index: usize,
) -> Point<Pixels> {
    let axis = |extent: f32, window: Pixels, position: Option<Pixels>| {
        let available = (extent - f32::from(window)).max(0.);
        let desired = position.map_or(available / 2. + CASCADE * index as f32, f32::from);
        px(desired.clamp(0., available))
    };
    point(
        axis(logical[0], fitted.width, requested.map(|p| p.x)),
        axis(logical[1], fitted.height, requested.map(|p| p.y)),
    )
}

/// Draws straight-alpha `layer` over `canvas` at a physical offset, clipped.
fn blend(canvas: &mut Raster, layer: &Raster, [left, top]: [u32; 2]) {
    let right = left.saturating_add(layer.width).min(canvas.width);
    let bottom = top.saturating_add(layer.height).min(canvas.height);
    for y in top..bottom {
        for x in left..right {
            let from = (((y - top) * layer.width + (x - left)) * 4) as usize;
            let source = &layer.rgba[from..from + 4];
            let at = ((y * canvas.width + x) * 4) as usize;
            let alpha = u32::from(source[3]);
            for (channel, (under, over)) in
                canvas.rgba[at..at + 4].iter_mut().zip(source).enumerate()
            {
                let over = if channel == 3 { 255 } else { u32::from(*over) };
                *under = ((over * alpha + u32::from(*under) * (255 - alpha)) / 255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: u32, height: u32, rgba: [u8; 4]) -> Raster {
        Raster {
            width,
            height,
            rgba: rgba.repeat((width * height) as usize),
        }
    }

    #[cfg(feature = "gui-testing")]
    #[test]
    fn closing_parent_retires_nested_popup_and_preserves_peer() {
        use crate::gui::TestAppContext;
        let mut cx = TestAppContext::single();
        let [main, peer, parent, popup] = std::array::from_fn(|_| {
            cx.add_empty_window()
                .update(|window, _| window.window_handle())
        });
        let pos = point(px(6.), px(7.));
        cx.update(|cx| {
            let non_modal = WindowInteraction::NonModal;
            place_secondary_window(cx, peer, main, pos, non_modal).unwrap();
            place_secondary_window(cx, popup, parent, pos, WindowInteraction::Modal).unwrap();
            assert!(place_secondary_window(cx, parent, popup, pos, non_modal).is_err());
            assert!(
                place_secondary_window(cx, parent, main, point(px(f32::NAN), px(1.)), non_modal)
                    .is_err()
            );
            place_secondary_window(cx, parent, main, pos, non_modal).unwrap();
        });
        let mut windows = Windows::default();
        let mut app = cx.to_async();
        windows.refresh(main, &mut app);
        assert_eq!(windows.target(main).0, popup);
        assert!(!windows.press(main, pos));
        parent
            .update(&mut app, |_, window, _| window.remove_window())
            .unwrap();
        assert!(windows.refresh(main, &mut app));
        assert_eq!(windows.target(main).0, peer);
        assert!(!cx.windows().contains(&popup));
        assert!(windows.press(main, pos));
        assert_eq!(windows.target(main).0, main);
        assert!(cx.windows().contains(&peer));
    }

    #[test]
    fn anchored_origins_follow_canvas_resizes() {
        let offset = Some(point(px(90.), px(-2.)));
        let child = size(px(30.), px(20.));
        assert_eq!(place([100., 50.], child, offset, 1), point(px(70.), px(0.)));
        assert_eq!(place([120., 50.], child, offset, 1), point(px(90.), px(0.)));
        assert_eq!(place([20., 10.], child, offset, 1), Point::default());
    }

    #[test]
    fn layers_blend_over_the_canvas_and_clip_at_its_edges() {
        let mut canvas = solid(4, 3, [10, 20, 30, 255]);
        blend(&mut canvas, &solid(2, 2, [200, 100, 0, 255]), [3, 2]);
        let pixel = |canvas: &Raster, x: u32, y: u32| {
            let at = ((y * canvas.width + x) * 4) as usize;
            <[u8; 4]>::try_from(&canvas.rgba[at..at + 4]).unwrap()
        };
        assert_eq!(pixel(&canvas, 3, 2), [200, 100, 0, 255]);
        assert_eq!(pixel(&canvas, 2, 2), [10, 20, 30, 255]);
        assert_eq!(pixel(&canvas, 3, 1), [10, 20, 30, 255]);
        // Half-transparent layers mix; fully transparent ones leave the canvas.
        blend(&mut canvas, &solid(1, 1, [210, 20, 30, 128]), [0, 0]);
        assert_eq!(pixel(&canvas, 0, 0), [110, 20, 30, 255]);
        blend(&mut canvas, &solid(1, 1, [255, 255, 255, 0]), [1, 0]);
        assert_eq!(pixel(&canvas, 1, 0), [10, 20, 30, 255]);
        // An offset beyond the canvas draws nothing.
        blend(&mut canvas, &solid(2, 2, [0, 0, 0, 255]), [9, 9]);
        assert!(canvas.rgba.as_chunks::<4>().0.iter().all(|p| p[0] != 0));
    }
}
