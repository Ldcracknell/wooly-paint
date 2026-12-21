use std::{collections::BTreeMap, sync::Arc};

pub type RegionOutlineSegment = (i32, i32, i32, i32);

/// Sorted, disjoint half-open runs in document coordinates. Missing rows and gaps
/// are zero; equal adjacent runs are coalesced. 1 = core, 2 = selected AA fringe.
pub struct RegionMask {
    size: (usize, usize),
    rows: BTreeMap<usize, Vec<Span>>,
}

struct Span {
    start: usize,
    end: usize,
    value: u8,
}

impl RegionMask {
    pub(crate) fn new(width: usize, height: usize) -> Self {
        Self {
            size: (width, height),
            rows: BTreeMap::new(),
        }
    }

    pub(crate) fn matches_size(&self, width: usize, height: usize) -> bool {
        self.size == (width, height)
    }

    /// Insert only into a previously empty interval.
    pub(crate) fn insert(&mut self, y: usize, start: usize, end: usize, value: u8) {
        debug_assert!(start < end && end <= self.size.0 && y < self.size.1);
        debug_assert!(matches!(value, 1 | 2));
        let row = self.rows.entry(y).or_default();
        let i = row.partition_point(|s| s.end <= start);
        debug_assert!(i == row.len() || end <= row[i].start);
        let left = i > 0 && row[i - 1].end == start && row[i - 1].value == value;
        let right = i < row.len() && row[i].start == end && row[i].value == value;
        match (left, right) {
            (true, true) => row[i - 1].end = row.remove(i).end,
            (true, false) => row[i - 1].end = end,
            (false, true) => row[i].start = start,
            (false, false) => row.insert(i, Span { start, end, value }),
        }
    }

    pub(crate) fn get(&self, x: usize, y: usize) -> u8 {
        let Some(row) = self.rows.get(&y) else {
            return 0;
        };
        let i = row.partition_point(|s| s.end <= x);
        row.get(i).filter(|s| s.start <= x).map_or(0, |s| s.value)
    }

    /// Return selected spans clipped to [x0, x1).
    pub(crate) fn spans(
        &self,
        y: usize,
        x0: usize,
        x1: usize,
    ) -> impl Iterator<Item = (usize, usize, u8)> + '_ {
        let row = self.rows.get(&y).map_or(&[][..], Vec::as_slice);
        let first = row.partition_point(|s| s.end <= x0);
        row[first..]
            .iter()
            .take_while(move |s| s.start < x1)
            .map(move |s| (s.start.max(x0), s.end.min(x1), s.value))
    }

    /// Difference against another scanline. AA detection excludes only core;
    /// for the marquee both kinds of runs are solid.
    pub(crate) fn gaps(
        &self,
        y: usize,
        x0: usize,
        x1: usize,
        core_only: bool,
        mut visit: impl FnMut(usize, usize),
    ) {
        let mut x = x0;
        for (a, b, value) in self.spans(y, x0, x1) {
            if core_only && value != 1 {
                continue;
            }
            if x < a {
                visit(x, a);
            }
            x = b;
        }
        if x < x1 {
            visit(x, x1);
        }
    }

    pub(crate) fn tight_bbox(&self) -> Option<(i32, i32, i32, i32)> {
        let (&y0, _) = self.rows.first_key_value()?;
        let (&y1, _) = self.rows.last_key_value()?;
        let mut x0 = self.size.0;
        let mut x1 = 0;
        for row in self.rows.values() {
            x0 = x0.min(row[0].start);
            x1 = x1.max(row[row.len() - 1].end);
        }
        Some((x0 as i32, y0 as i32, (x1 - x0) as i32, (y1 - y0 + 1) as i32))
    }

    #[cfg(test)]
    pub(crate) fn from_dense(data: &[u8], width: usize, height: usize) -> Self {
        let mut mask = Self::new(width, height);
        for (i, &value) in data.iter().enumerate() {
            if value != 0 {
                let x = i % width;
                mask.insert(i / width, x, x + 1, if value == 2 { 2 } else { 1 });
            }
        }
        mask
    }
}

/// Rectangular marquee or magic-wand (connected) region in document space.
#[derive(Clone)]
pub enum Selection {
    Rect(i32, i32, i32, i32),
    Region {
        width: u32,
        height: u32,
        // Share immutable region data with the clip captured at pointer-down.
        mask: Arc<RegionMask>,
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
                mask.get(xi as usize, yi as usize) != 0
            }
        }
    }
}

/// Visit only occupied runs inside the tight bbox, including holes. Keep the
/// original top/bottom/left/right segment order and merge across AA boundaries.
pub fn region_mask_outline_segments(
    mask: &RegionMask,
    rw: u32,
    rh: u32,
) -> Vec<RegionOutlineSegment> {
    if !mask.matches_size(rw as usize, rh as usize) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut bottom = Vec::new();
    let mut left = Vec::new();
    let mut right = Vec::new();
    for (&y, row) in &mask.rows {
        let mut spans = row.iter().peekable();
        while let Some(span) = spans.next() {
            let x0 = span.start;
            let mut x1 = span.end;
            while let Some(next) = spans.next_if(|s| s.start == x1) {
                x1 = next.end;
            }
            let top_y = y as i32;
            let bottom_y = top_y + 1;
            mask.gaps(y.wrapping_sub(1), x0, x1, false, |a, b| {
                out.push((a as i32, top_y, b as i32, top_y));
            });
            mask.gaps(y + 1, x0, x1, false, |a, b| {
                bottom.push((a as i32, bottom_y, b as i32, bottom_y));
            });
            left.push((x0 as i32, top_y));
            right.push((x1 as i32, top_y));
        }
    }
    out.extend(bottom);
    for mut edges in [left, right] {
        edges.sort_unstable();
        let mut edges = edges.into_iter().peekable();
        while let Some((x, y0)) = edges.next() {
            let mut y1 = y0 + 1;
            while edges.next_if_eq(&(x, y1)).is_some() {
                y1 += 1;
            }
            out.push((x, y0, x, y1));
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
            mask: RegionMask::from_dense(&mask, 2, 2).into(),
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
            mask: RegionMask::from_dense(&mask, 3, 3).into(),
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
        let mask = RegionMask::from_dense(&[255], 1, 1);
        let segments = region_mask_outline_segments(&mask, 1, 1);
        assert_eq!(segments.len(), 4);
        assert_eq!(
            segments,
            vec![(0, 0, 1, 0), (0, 1, 1, 1), (0, 0, 0, 1), (1, 0, 1, 1)]
        );
    }

    #[test]
    fn t03_2x2_solid_block_outline() {
        let mask = RegionMask::from_dense(&[255; 4], 2, 2);
        let segments = region_mask_outline_segments(&mask, 2, 2);
        assert_eq!(
            segments,
            vec![(0, 0, 2, 0), (0, 2, 2, 2), (0, 0, 0, 2), (2, 0, 2, 2)]
        );
    }

    #[test]
    fn t03_3x3_hollow_ring_outline() {
        let mask = RegionMask::from_dense(&[255, 255, 255, 255, 0, 255, 255, 255, 255], 3, 3);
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
        let mask = RegionMask::from_dense(&[255], 1, 1);
        assert!(region_mask_outline_segments(&mask, 2, 2).is_empty());
    }

    #[test]
    fn t03_empty_mask() {
        let mask = RegionMask::new(4, 4);
        assert!(region_mask_outline_segments(&mask, 4, 4).is_empty());
    }

    #[test]
    fn sparse_outline_merges_core_and_fringe_in_document_coordinates() {
        let mut mask = RegionMask::new(1_000_000, 1_000_000);
        for y in 999_998..1_000_000 {
            mask.insert(y, 45, 46, 1);
            mask.insert(y, 43, 44, 1);
            mask.insert(y, 44, 45, 1);
            mask.insert(y, 46, 47, 2);
        }
        assert_eq!(mask.rows.len(), 2);
        assert_eq!(mask.rows[&999_998].len(), 2);
        assert_eq!(mask.tight_bbox(), Some((43, 999_998, 4, 2)));
        assert_eq!(
            region_mask_outline_segments(&mask, 1_000_000, 1_000_000),
            [
                (43, 999_998, 47, 999_998),
                (43, 1_000_000, 47, 1_000_000),
                (43, 999_998, 43, 1_000_000),
                (47, 999_998, 47, 1_000_000),
            ]
        );
    }
}
