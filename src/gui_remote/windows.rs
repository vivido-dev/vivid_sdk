//! Application windows beyond the first, composed into the one published canvas.
//!
//! The Vivid surface carries one raster canvas per application. Windows the
//! application opens later, such as dialogs and popup menus, are drawn over that
//! canvas in opening order. The newest window receives all input, as a modal
//! window would; closing it returns input to the window beneath.

// Rust guideline compliant 2026-10-07
use crate::gui::{AnyWindowHandle, AsyncApp, Pixels, Point, point, px, size};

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

/// Secondary windows in stacking order, with their canvas positions.
#[derive(Default)]
pub(super) struct Windows {
    stack: Vec<(AnyWindowHandle, Point<Pixels>)>,
}

impl Windows {
    /// Tracks the application's live windows other than `main`.
    ///
    /// New windows go on top; closed windows leave the stack.
    pub(super) fn refresh(&mut self, main: AnyWindowHandle, cx: &mut AsyncApp) {
        let live = cx.update(|cx| cx.windows());
        self.stack.retain(|(handle, _)| live.contains(handle));
        for handle in live {
            if handle != main
                && self.stack.len() < MAX_WINDOWS
                && !self.stack.iter().any(|(known, _)| *known == handle)
            {
                self.stack.push((handle, point(px(0.), px(0.))));
            }
        }
    }

    /// Whether any secondary window is open.
    pub(super) fn is_empty(&self) -> bool {
        self.stack.is_empty()
    }

    /// The window that receives input and its canvas position.
    pub(super) fn target(&self, main: AnyWindowHandle) -> (AnyWindowHandle, Point<Pixels>) {
        self.stack
            .last()
            .copied()
            .unwrap_or((main, point(px(0.), px(0.))))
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
        for (index, (handle, origin)) in self.stack.iter_mut().enumerate() {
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
            let offset = CASCADE * index as f32;
            let place = |extent: f32, window: Pixels| {
                ((extent - f32::from(window)) / 2. + offset)
                    .clamp(0., (extent - f32::from(window)).max(0.))
            };
            *origin = point(
                px(place(logical[0], fitted.width)),
                px(place(logical[1], fitted.height)),
            );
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
        assert!(canvas.rgba.chunks_exact(4).all(|p| p[0] != 0));
    }
}
