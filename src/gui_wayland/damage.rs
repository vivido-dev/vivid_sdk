//! Physical damage in an owned Wayland poster.

// Rust guideline compliant 2026-10-07
use super::viewport::Mapping;
use smithay::utils::{Buffer, Point, Size, Transform};

/// Update needed to reconstruct a delivery from the renderer's retained pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FrameDamage {
    /// Replace the complete poster.
    Full,
    /// The retained pixels already match this delivery.
    #[default]
    Unchanged,
    /// Replace this nonempty rectangle in top-left-origin physical pixels.
    Region {
        /// Left edge in the packed RGBA poster.
        x: u32,
        /// Top edge in the packed RGBA poster.
        y: u32,
        /// Number of pixels per damaged row.
        width: u32,
        /// Number of damaged rows.
        height: u32,
    },
}

impl FrameDamage {
    /// Exclusive right and bottom edges; callers use validated poster coordinates.
    pub(super) fn bounds(self, size: [u32; 2]) -> [u32; 4] {
        match self {
            Self::Full => [0, 0, size[0], size[1]],
            Self::Unchanged => [0; 4],
            Self::Region {
                x,
                y,
                width,
                height,
            } => [x, y, x + width, y + height],
        }
    }

    pub(super) fn region([x, y, right, bottom]: [u32; 4]) -> Self {
        if x >= right || y >= bottom {
            Self::Unchanged
        } else {
            Self::Region {
                x,
                y,
                width: right - x,
                height: bottom - y,
            }
        }
    }

    pub(super) fn union(self, other: Self) -> Self {
        match (self, other) {
            (Self::Full, _) | (_, Self::Full) => Self::Full,
            (Self::Unchanged, area) | (area, Self::Unchanged) => area,
            (
                Self::Region {
                    x,
                    y,
                    width,
                    height,
                },
                Self::Region {
                    x: x2,
                    y: y2,
                    width: w2,
                    height: h2,
                },
            ) => Self::region([
                x.min(x2),
                y.min(y2),
                (x + width).max(x2 + w2),
                (y + height).max(y2 + h2),
            ]),
        }
    }
}

/// The same nearest-neighbor sampling grid drives blending and damage projection.
#[derive(Clone, Copy)]
pub(super) struct Projection {
    pub mapping: Mapping,
    pub origin: [i32; 2],
    pub physical: [u32; 2],
    pub logical: [u32; 2],
}

impl Projection {
    pub fn bounds(self) -> [u32; 4] {
        let edge = |axis: usize, offset: u32| {
            let value = i64::from(self.origin[axis]) + i64::from(offset);
            (value.clamp(0, i64::from(self.logical[axis])) * i64::from(self.physical[axis])
                / i64::from(self.logical[axis])) as u32
        };
        [
            edge(0, 0),
            edge(1, 0),
            edge(0, self.mapping.logical[0]),
            edge(1, self.mapping.logical[1]),
        ]
    }

    pub fn sample(self, axis: usize, pixel: u32) -> u64 {
        let position = i64::from(pixel) * i64::from(self.logical[axis])
            - i64::from(self.origin[axis]) * i64::from(self.physical[axis]);
        self.mapping
            .sample(axis, position.max(0) as u64, self.physical[axis])
            .min(u64::from(self.mapping.physical[axis] - 1))
    }

    pub fn project(self, raw: FrameDamage, raw_size: [u32; 2]) -> FrameDamage {
        let bounds = self.bounds();
        if raw == FrameDamage::Full {
            return FrameDamage::region(bounds);
        }
        if raw == FrameDamage::Unchanged {
            return raw;
        }
        // Invert raw_point's edge mapping. Each reflection is its own inverse.
        let inverse = match self.mapping.transform {
            Transform::_90 => Transform::_270,
            Transform::_270 => Transform::_90,
            other => other,
        };
        let [x, y, right, bottom] = raw.bounds(raw_size);
        let size: Size<u32, Buffer> = (raw_size[0], raw_size[1]).into();
        let start: Point<u32, Buffer> = inverse.transform_point_in((x, y).into(), &size);
        let end = inverse.transform_point_in((right, bottom).into(), &size);
        // Each oriented axis is monotone. Locate the first output pixel sampling
        // each damage edge in logarithmic time, including fractional viewport crops.
        let edge = |axis: usize, limit: u32| {
            let (mut lo, mut hi) = (bounds[axis], bounds[axis + 2]);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if self.sample(axis, mid) < u64::from(limit) {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            lo
        };
        FrameDamage::region([
            edge(0, start.x.min(end.x)),
            edge(1, start.y.min(end.y)),
            edge(0, start.x.max(end.x)),
            edge(1, start.y.max(end.y)),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projected_damage_matches_visible_samples_for_all_transforms() {
        let raw = [7, 5];
        for transform in [
            Transform::Normal,
            Transform::_90,
            Transform::_180,
            Transform::_270,
            Transform::Flipped,
            Transform::Flipped90,
            Transform::Flipped180,
            Transform::Flipped270,
        ] {
            let size: Size<u32, Buffer> = transform.transform_size((raw[0], raw[1]).into());
            for origin in [[-2, 1], [2, -1], [3, 4]] {
                let grid = Projection {
                    mapping: Mapping {
                        source: [
                            128,
                            64,
                            u64::from(size.w - 1) * 256,
                            u64::from(size.h - 1) * 256,
                        ],
                        physical: [size.w, size.h],
                        logical: [7, 6],
                        transform,
                    },
                    origin,
                    logical: [9, 8],
                    physical: [17, 11],
                };
                let [left, top, right, bottom] = grid.bounds();
                for y in 0..raw[1] {
                    for x in 0..raw[0] {
                        let damage = FrameDamage::region([x, y, x + 1, y + 1]);
                        let mut expected = FrameDamage::Unchanged;
                        for row in top..bottom {
                            for col in left..right {
                                let sample = grid
                                    .mapping
                                    .raw_pixel(grid.sample(0, col), grid.sample(1, row));
                                if sample == [u64::from(x), u64::from(y)] {
                                    expected = expected.union(FrameDamage::region([
                                        col,
                                        row,
                                        col + 1,
                                        row + 1,
                                    ]));
                                }
                            }
                        }
                        assert_eq!(
                            grid.project(damage, raw),
                            expected,
                            "{transform:?} {origin:?}, pixel ({x},{y})"
                        );
                    }
                }
            }
        }
    }
}
