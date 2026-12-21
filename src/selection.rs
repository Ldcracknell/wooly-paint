use std::sync::Arc;

/// Rectangular marquee or magic-wand (connected) region in document space.
pub type RegionOutlineSegment = (i32, i32, i32, i32);

#[derive(Clone)]
pub enum Selection {
    Rect(i32, i32, i32, i32),
    /// `mask.len() == width * height`; non-zero = selected (same size as the document when created).
    Region {
        width: u32,
        height: u32,
        // Share immutable region data with the clip captured at pointer-down.
        mask: Arc<Vec<u8>>,
        /// When set (e.g. magic wand), tight bounds of `mask` to skip a full-mask scan.
        tight_bbox: Option<(i32, i32, i32, i32)>,
        /// Cached mask boundary line segments `(x0, y0, x1, y1)` for fast marquee redraws.
        outline_segments: Arc<Vec<RegionOutlineSegment>>,
        /// Clicked premultiplied seed color for Magic Select when `tolerance > 0`.
        seed_color: Option<[u8; 4]>,
    },
}

impl Selection {
    pub fn contains_point(&self, x: f64, y: f64) -> bool {
        let xi = x.floor() as i32;
        let yi = y.floor() as i32;
        match self {
            Selection::Rect(sx, sy, sw, sh) => {
                xi >= *sx && yi >= *sy && xi < sx + sw && yi < sy + sh
            }
            Selection::Region {
                width,
                height,
                mask,
                ..
            } => {
                if xi < 0 || yi < 0 || xi >= *width as i32 || yi >= *height as i32 {
                    return false;
                }
                let idx = (yi as u32 * width + xi as u32) as usize;
                mask.get(idx).copied().unwrap_or(0) != 0
            }
        }
    }
}

/// Build merged axis-aligned boundary segments for a region mask.
pub fn region_mask_outline_segments(mask: &[u8], rw: u32, rh: u32) -> Vec<RegionOutlineSegment> {
    let ww = rw as usize;
    let h = rh as usize;
    if mask.len() != ww * h {
        return Vec::new();
    }
    let mut out = Vec::new();

    for y in 0..h {
        let mut x = 0usize;
        while x < ww {
            let idx = y * ww + x;
            if mask[idx] == 0 || !(y == 0 || mask[idx - ww] == 0) {
                x += 1;
                continue;
            }
            let x0 = x;
            x += 1;
            while x < ww {
                let i2 = y * ww + x;
                if mask[i2] == 0 || !(y == 0 || mask[i2 - ww] == 0) {
                    break;
                }
                x += 1;
            }
            out.push((x0 as i32, y as i32, x as i32, y as i32));
        }
    }

    for y in 0..h {
        let mut x = 0usize;
        while x < ww {
            let idx = y * ww + x;
            if mask[idx] == 0 || !(y + 1 == h || mask[idx + ww] == 0) {
                x += 1;
                continue;
            }
            let x0 = x;
            x += 1;
            while x < ww {
                let i2 = y * ww + x;
                if mask[i2] == 0 || !(y + 1 == h || mask[i2 + ww] == 0) {
                    break;
                }
                x += 1;
            }
            out.push((x0 as i32, (y + 1) as i32, x as i32, (y + 1) as i32));
        }
    }

    for x in 0..ww {
        let mut y = 0usize;
        while y < h {
            let idx = y * ww + x;
            if mask[idx] == 0 || !(x == 0 || mask[idx - 1] == 0) {
                y += 1;
                continue;
            }
            let y0 = y;
            y += 1;
            while y < h {
                let i2 = y * ww + x;
                if mask[i2] == 0 || !(x == 0 || mask[i2 - 1] == 0) {
                    break;
                }
                y += 1;
            }
            out.push((x as i32, y0 as i32, x as i32, y as i32));
        }
    }

    for x in 0..ww {
        let mut y = 0usize;
        while y < h {
            let idx = y * ww + x;
            if mask[idx] == 0 || !(x + 1 == ww || mask[idx + 1] == 0) {
                y += 1;
                continue;
            }
            let y0 = y;
            y += 1;
            while y < h {
                let i2 = y * ww + x;
                if mask[i2] == 0 || !(x + 1 == ww || mask[i2 + 1] == 0) {
                    break;
                }
                y += 1;
            }
            out.push(((x + 1) as i32, y0 as i32, (x + 1) as i32, y as i32));
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t02_rect_bounds_inclusive_exclusive() {
        let rect = Selection::Rect(10, 10, 5, 5); // [10, 15) x [10, 15)
        assert!(rect.contains_point(10.0, 10.0));
        assert!(rect.contains_point(10.0, 10.5));
        assert!(!rect.contains_point(15.0, 10.0));
        assert!(!rect.contains_point(10.0, 15.0));
        assert!(rect.contains_point(12.5, 12.5));
        assert!(!rect.contains_point(-1.0, 10.0));
        assert!(!rect.contains_point(10.0, -1.0));
        assert!(!rect.contains_point(20.0, 10.0));
        assert!(!rect.contains_point(10.0, 20.0));
    }

    #[test]
    fn t02_rect_fractional_floor() {
        let rect = Selection::Rect(1, 1, 1, 1); // [1, 2) x [1, 2)
        assert!(rect.contains_point(1.99, 1.99));
        assert!(!rect.contains_point(2.0, 2.0));
        assert!(!rect.contains_point(-0.01, 1.5));
        assert!(rect.contains_point(1.999, 1.999));
        assert!(!rect.contains_point(2.000, 1.5));
    }

    #[test]
    fn t02_region_mask_nonzero_zero() {
        let mut mask = vec![0u8; 4];
        mask[3] = 1; // (1, 1)
        let region = Selection::Region {
            width: 2,
            height: 2,
            mask: mask.into(),
            tight_bbox: None,
            outline_segments: Default::default(),
            seed_color: None,
        };
        assert!(region.contains_point(1.0, 1.0));
        assert!(!region.contains_point(0.0, 1.0));
        assert!(!region.contains_point(1.0, 0.0));
        assert!(!region.contains_point(0.0, 0.0));
        assert!(!region.contains_point(-1.0, 0.0));
        assert!(!region.contains_point(2.0, 0.0));
    }

    #[test]
    fn t02_region_mask_truncated_safe() {
        let mask = vec![1u8]; // Only index 0 exists
        let region = Selection::Region {
            width: 3,
            height: 3,
            mask: mask.into(),
            tight_bbox: None,
            outline_segments: Default::default(),
            seed_color: None,
        };
        assert!(region.contains_point(0.0, 0.0));
        assert!(!region.contains_point(1.0, 0.0));
        assert!(!region.contains_point(2.0, 0.0));
        assert!(!region.contains_point(0.0, 1.0));
        assert!(!region.contains_point(-1.0, 0.0));
    }

    #[test]
    fn t03_1x1_pixel_outline() {
        let mask = vec![255u8];
        let segments = region_mask_outline_segments(&mask, 1, 1);
        assert_eq!(segments.len(), 4);
        assert_eq!(
            segments,
            vec![(0, 0, 1, 0), (0, 1, 1, 1), (0, 0, 0, 1), (1, 0, 1, 1)]
        );
    }

    #[test]
    fn t03_2x2_solid_block_outline() {
        let mask = vec![255u8; 4];
        let segments = region_mask_outline_segments(&mask, 2, 2);
        assert_eq!(
            segments,
            vec![(0, 0, 2, 0), (0, 2, 2, 2), (0, 0, 0, 2), (2, 0, 2, 2)]
        );
    }

    #[test]
    fn t03_3x3_hollow_ring_outline() {
        let mask = vec![255, 255, 255, 255, 0, 255, 255, 255, 255];
        let mut segments = region_mask_outline_segments(&mask, 3, 3);
        segments.sort();
        let mut expected = vec![
            (0, 0, 3, 0),
            (0, 3, 3, 3),
            (0, 0, 0, 3),
            (3, 0, 3, 3),
            (1, 1, 2, 1),
            (1, 2, 2, 2),
            (1, 1, 1, 2),
            (2, 1, 2, 2),
        ];
        expected.sort();
        assert_eq!(segments, expected);
    }

    #[test]
    fn t03_invalid_mask_length() {
        let mask = vec![255u8];
        assert!(region_mask_outline_segments(&mask, 2, 2).is_empty());
    }

    #[test]
    fn t03_empty_mask() {
        let mask = vec![0u8; 16];
        assert!(region_mask_outline_segments(&mask, 4, 4).is_empty());
    }
}
