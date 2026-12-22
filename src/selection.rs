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

fn row_gaps(
    row: &[Span],
    x0: usize,
    x1: usize,
    core_only: bool,
    mut visit: impl FnMut(usize, usize),
) {
    let first = row.partition_point(|s| s.end <= x0);
    let mut x = x0;
    for span in &row[first..] {
        if span.start >= x1 {
            break;
        }
        if core_only && span.value != 1 {
            continue;
        }
        let a = span.start.max(x0);
        let b = span.end.min(x1);
        if x < a {
            visit(x, a);
        }
        x = b;
    }
    if x < x1 {
        visit(x, x1);
    }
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

    #[inline]
    pub(crate) fn get(&self, x: usize, y: usize) -> u8 {
        let Some(row) = self.rows.get(&y) else {
            return 0;
        };
        let i = row.partition_point(|s| s.end <= x);
        row.get(i).filter(|s| s.start <= x).map_or(0, |s| s.value)
    }

    /// Return selected spans clipped to [x0, x1).
    #[inline]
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
        visit: impl FnMut(usize, usize),
    ) {
        let row = self.rows.get(&y).map_or(&[][..], Vec::as_slice);
        row_gaps(row, x0, x1, core_only, visit);
    }

    pub(crate) fn size(&self) -> (usize, usize) {
        self.size
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.rows.is_empty()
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SelectionOp {
    #[default]
    Replace,
    Add,
    Subtract,
    Intersect,
}

fn clamp_doc_span(start: i32, end: i32, limit: u32) -> Option<(usize, usize)> {
    let x0 = start.max(0) as usize;
    let x1 = end.min(limit as i32).max(0) as usize;
    (x0 < x1).then_some((x0, x1))
}

fn selection_to_mask(sel: &Selection, doc_w: u32, doc_h: u32) -> RegionMask {
    let mut mask = RegionMask::new(doc_w as usize, doc_h as usize);
    match sel {
        Selection::Rect(x, y, w, h) => {
            if *w <= 0 || *h <= 0 {
                return mask;
            }
            let Some((x0, x1)) = clamp_doc_span(*x, x.saturating_add(*w), doc_w) else {
                return mask;
            };
            let y0 = (*y).max(0) as usize;
            let y1 = y.saturating_add(*h).min(doc_h as i32).max(0) as usize;
            for row in y0..y1 {
                mask.insert(row, x0, x1, 1);
            }
        }
        Selection::Region {
            width,
            height,
            mask: src,
            ..
        } => {
            let w = (*width).min(doc_w) as usize;
            let h = (*height).min(doc_h) as usize;
            if !src.matches_size(*width as usize, *height as usize) {
                return mask;
            }
            for y in 0..h {
                for (a, b, value) in src.spans(y, 0, w) {
                    mask.insert(y, a, b, value);
                }
            }
        }
    }
    mask
}

fn selection_from_mask(
    mask: RegionMask,
    doc_w: u32,
    doc_h: u32,
    seed_color: Option<[u8; 4]>,
) -> Option<Selection> {
    let tight = mask.tight_bbox()?;
    let outline = region_mask_outline_segments(&mask, doc_w, doc_h);
    Some(Selection::Region {
        width: doc_w,
        height: doc_h,
        mask: Arc::new(mask),
        tight_bbox: Some(tight),
        outline_segments: Arc::new(outline),
        seed_color,
    })
}

fn mask_covers_rect(mask: &RegionMask, w: u32, h: u32) -> bool {
    for y in 0..h as usize {
        let mut covered = 0usize;
        for (a, b, _) in mask.spans(y, 0, w as usize) {
            if a != covered {
                return false;
            }
            covered = b;
        }
        if covered != w as usize {
            return false;
        }
    }
    true
}

fn selection_seed_color(sel: &Selection) -> Option<[u8; 4]> {
    match sel {
        Selection::Region { seed_color, .. } => *seed_color,
        Selection::Rect(..) => None,
    }
}

fn region_matches_doc(sel: &Selection, doc_w: u32, doc_h: u32) -> bool {
    match sel {
        Selection::Region {
            width,
            height,
            mask,
            ..
        } => {
            *width == doc_w
                && *height == doc_h
                && mask.matches_size(doc_w as usize, doc_h as usize)
                && !mask.is_empty()
        }
        Selection::Rect(..) => false,
    }
}

fn selection_clipped_bbox(
    sel: &Selection,
    doc_w: u32,
    doc_h: u32,
) -> Option<(i32, i32, i32, i32)> {
    match sel {
        Selection::Rect(x, y, w, h) => {
            if *w <= 0 || *h <= 0 {
                return None;
            }
            let (x0, x1) = clamp_doc_span(*x, x.saturating_add(*w), doc_w)?;
            let y0 = (*y).max(0);
            let y1 = y.saturating_add(*h).min(doc_h as i32).max(0);
            (y0 < y1).then_some((x0 as i32, y0, (x1 - x0) as i32, y1 - y0))
        }
        Selection::Region {
            width,
            height,
            mask,
            ..
        } => {
            if !mask.matches_size(*width as usize, *height as usize) {
                return None;
            }
            let (x, y, w, h) = mask.tight_bbox()?;
            let x0 = x.max(0);
            let y0 = y.max(0);
            let x1 = x.saturating_add(w).min(doc_w as i32);
            let y1 = y.saturating_add(h).min(doc_h as i32);
            (x0 < x1 && y0 < y1).then_some((x0, y0, x1 - x0, y1 - y0))
        }
    }
}

fn bboxes_overlap(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
    let (ax, ay, aw, ah) = a;
    let (bx, by, bw, bh) = b;
    ax < bx.saturating_add(bw)
        && bx < ax.saturating_add(aw)
        && ay < by.saturating_add(bh)
        && by < ay.saturating_add(ah)
}

fn push_valued_run(out: &mut Vec<(usize, usize, u8)>, a: usize, b: usize, value: u8) {
    if a >= b {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.1 == a && last.2 == value {
            last.1 = b;
            return;
        }
    }
    out.push((a, b, value));
}

fn union_valued_runs(
    a: &[(usize, usize, u8)],
    b: &[(usize, usize, u8)],
) -> Vec<(usize, usize, u8)> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0usize, 0usize);
    let mut active_a: Option<(usize, u8)> = None;
    let mut active_b: Option<(usize, u8)> = None;
    let mut x = match (a.first(), b.first()) {
        (Some(ra), Some(rb)) => ra.0.min(rb.0),
        (Some(ra), None) => ra.0,
        (None, Some(rb)) => rb.0,
        (None, None) => return out,
    };
    loop {
        if active_a.is_none() && i < a.len() && a[i].0 <= x {
            active_a = Some((a[i].1, a[i].2));
            i += 1;
        }
        if active_b.is_none() && j < b.len() && b[j].0 <= x {
            active_b = Some((b[j].1, b[j].2));
            j += 1;
        }
        let next_a = active_a.map_or_else(|| a.get(i).map(|r| r.0), |(end, _)| Some(end));
        let next_b = active_b.map_or_else(|| b.get(j).map(|r| r.0), |(end, _)| Some(end));
        let next = match (next_a, next_b) {
            (Some(na), Some(nb)) => na.min(nb),
            (Some(n), None) | (None, Some(n)) => n,
            (None, None) => break,
        };
        let value = match (active_a.map(|(_, v)| v), active_b.map(|(_, v)| v)) {
            (Some(1), _) | (_, Some(1)) => 1,
            (Some(2), _) | (_, Some(2)) => 2,
            _ => 0,
        };
        if value != 0 {
            push_valued_run(&mut out, x, next, value);
        }
        if active_a.is_some_and(|(end, _)| end == next) {
            active_a = None;
        }
        if active_b.is_some_and(|(end, _)| end == next) {
            active_b = None;
        }
        x = next;
    }
    out
}

fn intersect_valued_runs(
    a: &[(usize, usize, u8)],
    b: &[(usize, usize, u8)],
) -> Vec<(usize, usize, u8)> {
    let mut out = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        let start = a[i].0.max(b[j].0);
        let end = a[i].1.min(b[j].1);
        if start < end {
            push_valued_run(&mut out, start, end, a[i].2.min(b[j].2));
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

fn subtract_valued_runs(
    a: &[(usize, usize, u8)],
    b: &[(usize, usize, u8)],
) -> Vec<(usize, usize, u8)> {
    let mut out = Vec::new();
    let mut j = 0usize;
    for &(mut start, end, value) in a {
        while j < b.len() && b[j].1 <= start {
            j += 1;
        }
        let mut k = j;
        while start < end {
            if k >= b.len() || b[k].0 >= end {
                push_valued_run(&mut out, start, end, value);
                break;
            }
            if start < b[k].0 {
                push_valued_run(&mut out, start, b[k].0.min(end), value);
            }
            start = start.max(b[k].1);
            if b[k].1 <= start {
                k += 1;
            } else {
                break;
            }
        }
    }
    out
}

fn row_valued_runs(mask: &RegionMask, y: usize) -> Vec<(usize, usize, u8)> {
    let w = mask.size().0;
    let mut runs: Vec<(usize, usize, u8)> = Vec::new();
    for (a, b, value) in mask.spans(y, 0, w) {
        push_valued_run(&mut runs, a, b, value);
    }
    runs
}

fn combine_masks(
    existing: &RegionMask,
    incoming: &RegionMask,
    op: SelectionOp,
    doc_w: u32,
    doc_h: u32,
) -> RegionMask {
    let mut out = RegionMask::new(doc_w as usize, doc_h as usize);
    let (ex0, ey0, ex1, ey1) = match existing.tight_bbox() {
        Some((x, y, w, h)) => (x, y, x + w, y + h),
        None => (0, 0, 0, 0),
    };
    let (ix0, iy0, ix1, iy1) = match incoming.tight_bbox() {
        Some((x, y, w, h)) => (x, y, x + w, y + h),
        None => (0, 0, 0, 0),
    };
    let (y0, y1, x0, x1) = match op {
        SelectionOp::Replace => (iy0, iy1, ix0, ix1),
        SelectionOp::Add => (ey0.min(iy0), ey1.max(iy1), ex0.min(ix0), ex1.max(ix1)),
        SelectionOp::Subtract => (ey0, ey1, ex0, ex1),
        SelectionOp::Intersect => (ey0.max(iy0), ey1.min(iy1), ex0.max(ix0), ex1.min(ix1)),
    };
    if y1 <= y0 || x1 <= x0 {
        return out;
    }
    let x0 = x0.max(0) as usize;
    let x1 = (x1 as usize).min(doc_w as usize);
    for y in y0.max(0) as usize..(y1 as usize).min(doc_h as usize) {
        let er = row_valued_runs(existing, y);
        let ir = row_valued_runs(incoming, y);
        let runs = match op {
            SelectionOp::Replace => ir,
            SelectionOp::Add => union_valued_runs(&er, &ir),
            SelectionOp::Subtract => subtract_valued_runs(&er, &ir),
            SelectionOp::Intersect => intersect_valued_runs(&er, &ir),
        };
        for (a, b, value) in runs {
            let a = a.max(x0);
            let b = b.min(x1);
            if a < b {
                out.insert(y, a, b, value);
            }
        }
    }
    out
}

fn ellipse_row_span(cx: f64, cy: f64, rx: f64, ry: f64, y: usize, doc_w: u32) -> Option<(usize, usize)> {
    if rx <= 0.0 || ry <= 0.0 {
        return None;
    }
    let py = y as f64 + 0.5;
    let ny = (py - cy) / ry;
    if ny.abs() > 1.0 {
        return None;
    }
    let dx = rx * (1.0 - ny * ny).max(0.0).sqrt();
    let x0 = ((cx - dx) - 0.5).ceil() as i32;
    let x1 = ((cx + dx) - 0.5).floor() as i32 + 1;
    clamp_doc_span(x0, x1, doc_w)
}

struct PolygonEdge {
    y_start: i64,
    y_end: i64,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
}

fn polygon_edges(points: &[(f64, f64)]) -> Vec<PolygonEdge> {
    let n = points.len();
    let mut edges = Vec::with_capacity(n);
    for i in 0..n {
        let (x0, y0) = points[i];
        let (x1, y1) = points[(i + 1) % n];
        if y0 == y1 {
            continue;
        }
        let (y_low, y_high) = if y0 < y1 { (y0, y1) } else { (y1, y0) };
        let y_start = (y_low - 0.5).ceil() as i64;
        let y_end = (y_high - 0.5).ceil() as i64;
        if y_end <= y_start {
            continue;
        }
        edges.push(PolygonEdge {
            y_start,
            y_end,
            x0,
            y0,
            x1,
            y1,
        });
    }
    edges.sort_unstable_by_key(|e| e.y_start);
    edges
}

fn polygon_row_spans(edges: &[PolygonEdge], active: &[usize], y: usize, doc_w: u32) -> Vec<(usize, usize)> {
    let py = y as f64 + 0.5;
    let mut xs = Vec::with_capacity(active.len());
    for &ei in active {
        let e = &edges[ei];
        let t = (py - e.y0) / (e.y1 - e.y0);
        xs.push(e.x0 + t * (e.x1 - e.x0));
    }
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for pair in xs.as_chunks::<2>().0 {
        let xa = pair[0];
        let xb = pair[1];
        if xb <= xa {
            continue;
        }
        let x0 = (xa - 0.5).ceil() as i32;
        let x1 = (xb - 0.5).floor() as i32 + 1;
        if let Some(span) = clamp_doc_span(x0, x1, doc_w) {
            if let Some(last) = runs.last_mut() {
                if last.1 >= span.0 {
                    last.1 = last.1.max(span.1);
                    continue;
                }
            }
            runs.push(span);
        }
    }
    runs
}

impl Selection {
    pub fn bounds(&self) -> Option<(i32, i32, i32, i32)> {
        match self {
            Selection::Rect(_, _, w, h) if *w <= 0 || *h <= 0 => None,
            Selection::Rect(x, y, w, h) => Some((*x, *y, *w, *h)),
            Selection::Region {
                tight_bbox, mask, ..
            } => tight_bbox.or_else(|| mask.tight_bbox()),
        }
    }

    pub fn from_ellipse(
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
        doc_w: u32,
        doc_h: u32,
    ) -> Option<Selection> {
        if doc_w == 0 || doc_h == 0 {
            return None;
        }
        let cx = (x0 + x1) * 0.5;
        let cy = (y0 + y1) * 0.5;
        let rx = (x1 - x0).abs() * 0.5;
        let ry = (y1 - y0).abs() * 0.5;
        if rx < 0.25 || ry < 0.25 {
            return None;
        }
        let y_start = ((cy - ry).floor() as i32).max(0) as usize;
        let y_end = ((cy + ry).ceil() as i32).min(doc_h as i32).max(0) as usize;
        let mut mask = RegionMask::new(doc_w as usize, doc_h as usize);
        for y in y_start..y_end {
            if let Some((a, b)) = ellipse_row_span(cx, cy, rx, ry, y, doc_w) {
                mask.insert(y, a, b, 1);
            }
        }
        selection_from_mask(mask, doc_w, doc_h, None)
    }

    pub fn from_polygon(points: &[(f64, f64)], doc_w: u32, doc_h: u32) -> Option<Selection> {
        if points.len() < 3 || doc_w == 0 || doc_h == 0 {
            return None;
        }
        let mut min_y = f64::INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for &(x, y) in points {
            if !x.is_finite() || !y.is_finite() {
                return None;
            }
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
        let y_start = (min_y.floor() as i32).max(0) as usize;
        let y_end = (max_y.ceil() as i32).min(doc_h as i32).max(0) as usize;
        let edges = polygon_edges(points);
        let mut mask = RegionMask::new(doc_w as usize, doc_h as usize);
        let mut active: Vec<usize> = Vec::new();
        let mut next_edge = 0usize;
        for y in y_start..y_end {
            let yi = y as i64;
            while next_edge < edges.len() && edges[next_edge].y_start <= yi {
                active.push(next_edge);
                next_edge += 1;
            }
            active.retain(|&ei| edges[ei].y_end > yi);
            if active.is_empty() {
                continue;
            }
            for (a, b) in polygon_row_spans(&edges, &active, y, doc_w) {
                mask.insert(y, a, b, 1);
            }
        }
        selection_from_mask(mask, doc_w, doc_h, None)
    }

    pub fn invert(existing: Option<&Selection>, doc_w: u32, doc_h: u32) -> Option<Selection> {
        if doc_w == 0 || doc_h == 0 {
            return None;
        }
        let Some(existing) = existing else {
            return Some(Selection::Rect(0, 0, doc_w as i32, doc_h as i32));
        };
        let mut mask = RegionMask::new(doc_w as usize, doc_h as usize);
        match existing {
            Selection::Rect(x, y, w, h) => {
                if *x <= 0
                    && *y <= 0
                    && x.saturating_add(*w) >= doc_w as i32
                    && y.saturating_add(*h) >= doc_h as i32
                {
                    return None;
                }
                let src = selection_to_mask(existing, doc_w, doc_h);
                for y in 0..doc_h as usize {
                    src.gaps(y, 0, doc_w as usize, false, |a, b| {
                        mask.insert(y, a, b, 1);
                    });
                }
            }
            Selection::Region {
                width,
                height,
                mask: src,
                ..
            } => {
                if !src.matches_size(*width as usize, *height as usize) {
                    for y in 0..doc_h as usize {
                        mask.insert(y, 0, doc_w as usize, 1);
                    }
                    return selection_from_mask(mask, doc_w, doc_h, None);
                }
                if *width >= doc_w && *height >= doc_h && mask_covers_rect(src, doc_w, doc_h) {
                    return None;
                }
                // Inverting selects the complement of the selected set: fringe pixels
                // were selected, so they become unselected and the result has no fringe.
                for y in 0..doc_h as usize {
                    src.gaps(y, 0, doc_w as usize, false, |a, b| {
                        mask.insert(y, a, b, 1);
                    });
                }
            }
        }
        selection_from_mask(mask, doc_w, doc_h, None)
    }

    pub fn combine(
        existing: Option<&Selection>,
        incoming: Selection,
        op: SelectionOp,
        doc_w: u32,
        doc_h: u32,
    ) -> Option<Selection> {
        if doc_w == 0 || doc_h == 0 {
            return None;
        }
        let incoming_seed = selection_seed_color(&incoming);
        let existing_seed = existing.and_then(selection_seed_color);
        match op {
            SelectionOp::Replace => {
                if region_matches_doc(&incoming, doc_w, doc_h) {
                    return Some(incoming);
                }
                let mask = selection_to_mask(&incoming, doc_w, doc_h);
                selection_from_mask(mask, doc_w, doc_h, incoming_seed)
            }
            SelectionOp::Add => {
                if existing.is_none() && region_matches_doc(&incoming, doc_w, doc_h) {
                    return Some(incoming);
                }
                let incoming_mask = selection_to_mask(&incoming, doc_w, doc_h);
                if incoming_mask.is_empty() {
                    return existing
                        .filter(|sel| selection_clipped_bbox(sel, doc_w, doc_h).is_some())
                        .cloned();
                }
                let Some(existing) = existing else {
                    return selection_from_mask(incoming_mask, doc_w, doc_h, incoming_seed);
                };
                let existing_mask = selection_to_mask(existing, doc_w, doc_h);
                selection_from_mask(
                    combine_masks(&existing_mask, &incoming_mask, SelectionOp::Add, doc_w, doc_h),
                    doc_w,
                    doc_h,
                    existing_seed.or(incoming_seed),
                )
            }
            SelectionOp::Subtract => {
                let existing = existing?;
                let existing_bbox = selection_clipped_bbox(existing, doc_w, doc_h)?;
                let incoming_mask = selection_to_mask(&incoming, doc_w, doc_h);
                let Some(incoming_bbox) = incoming_mask.tight_bbox() else {
                    return Some(existing.clone());
                };
                if !bboxes_overlap(existing_bbox, incoming_bbox) {
                    return Some(existing.clone());
                }
                let existing_mask = selection_to_mask(existing, doc_w, doc_h);
                selection_from_mask(
                    combine_masks(
                        &existing_mask,
                        &incoming_mask,
                        SelectionOp::Subtract,
                        doc_w,
                        doc_h,
                    ),
                    doc_w,
                    doc_h,
                    existing_seed,
                )
            }
            SelectionOp::Intersect => {
                let existing = existing?;
                let existing_bbox = selection_clipped_bbox(existing, doc_w, doc_h)?;
                let incoming_mask = selection_to_mask(&incoming, doc_w, doc_h);
                let incoming_bbox = incoming_mask.tight_bbox()?;
                if !bboxes_overlap(existing_bbox, incoming_bbox) {
                    return None;
                }
                let existing_mask = selection_to_mask(existing, doc_w, doc_h);
                selection_from_mask(
                    combine_masks(
                        &existing_mask,
                        &incoming_mask,
                        SelectionOp::Intersect,
                        doc_w,
                        doc_h,
                    ),
                    doc_w,
                    doc_h,
                    existing_seed.or(incoming_seed),
                )
            }
        }
    }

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

/// Above this many spans, skip exact boundary tracing and return the tight bbox
/// outline instead so fragmented selections do not allocate millions of segments.
const MAX_OUTLINE_SPANS: usize = 65_536;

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
    let span_count: usize = mask.rows.values().map(Vec::len).sum();
    if span_count > MAX_OUTLINE_SPANS {
        let Some((x, y, w, h)) = mask.tight_bbox() else {
            return Vec::new();
        };
        let (x0, y0, x1, y1) = (x, y, x + w, y + h);
        return vec![
            (x0, y0, x1, y0),
            (x0, y1, x1, y1),
            (x0, y0, x0, y1),
            (x1, y0, x1, y1),
        ];
    }
    let mut out = Vec::new();
    let mut bottom = Vec::new();
    let mut left = Vec::new();
    let mut right = Vec::new();
    let mut rows = mask.rows.iter().peekable();
    let mut prev: Option<(usize, &[Span])> = None;
    while let Some((&y, row)) = rows.next() {
        let next_row: &[Span] = match rows.peek() {
            Some(&(&ny, nr)) if ny == y + 1 => nr.as_slice(),
            _ => &[],
        };
        let prev_row: &[Span] = match prev {
            Some((py, prow)) if py + 1 == y => prow,
            _ => &[],
        };
        let mut spans = row.iter().peekable();
        while let Some(span) = spans.next() {
            let x0 = span.start;
            let mut x1 = span.end;
            while let Some(next) = spans.next_if(|s| s.start == x1) {
                x1 = next.end;
            }
            let top_y = y as i32;
            let bottom_y = top_y + 1;
            row_gaps(prev_row, x0, x1, false, |a, b| {
                out.push((a as i32, top_y, b as i32, top_y));
            });
            row_gaps(next_row, x0, x1, false, |a, b| {
                bottom.push((a as i32, bottom_y, b as i32, bottom_y));
            });
            left.push((x0 as i32, top_y));
            right.push((x1 as i32, top_y));
        }
        prev = Some((y, row.as_slice()));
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

/// Chain unordered boundary segments into closed polyline loops (preferring 90° turns at degree-4 vertices).
pub fn chain_outline_loops(segments: &[RegionOutlineSegment]) -> Vec<Vec<(i32, i32)>> {
    if segments.is_empty() {
        return Vec::new();
    }
    let mut adj: Vec<((i32, i32), usize)> = Vec::with_capacity(segments.len() * 2);
    for (i, &(x0, y0, x1, y1)) in segments.iter().enumerate() {
        adj.push(((x0, y0), i));
        adj.push(((x1, y1), i));
    }
    adj.sort_unstable();
    let mut used = vec![false; segments.len()];
    let mut loops = Vec::new();
    for start_idx in 0..segments.len() {
        if used[start_idx] {
            continue;
        }
        used[start_idx] = true;
        let (x0, y0, x1, y1) = segments[start_idx];
        let start = (x0, y0);
        let mut prev = start;
        let mut cur = (x1, y1);
        let mut pts = vec![start, cur];
        while cur != start {
            let lo = adj.partition_point(|&(v, _)| v < cur);
            let hi = adj.partition_point(|&(v, _)| v <= cur);
            if lo == hi {
                break;
            }
            let dir_x = (cur.0 - prev.0).signum();
            let dir_y = (cur.1 - prev.1).signum();
            let mut chosen: Option<(usize, (i32, i32))> = None;
            for &(_, si) in &adj[lo..hi] {
                if used[si] {
                    continue;
                }
                let (ax, ay, bx, by) = segments[si];
                let next = if (ax, ay) == cur { (bx, by) } else { (ax, ay) };
                let ndx = (next.0 - cur.0).signum();
                let ndy = (next.1 - cur.1).signum();
                let is_turn = dir_x * ndx + dir_y * ndy == 0;
                match chosen {
                    None => chosen = Some((si, next)),
                    Some(_) if is_turn => {
                        chosen = Some((si, next));
                        break;
                    }
                    Some(_) => {}
                }
            }
            let Some((si, next)) = chosen else {
                break;
            };
            used[si] = true;
            prev = cur;
            cur = next;
            pts.push(cur);
        }
        if pts.len() >= 2 {
            loops.push(pts);
        }
    }
    loops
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

    fn selected_count(sel: &Selection) -> usize {
        match sel {
            Selection::Rect(_, _, w, h) => (*w).max(0) as usize * (*h).max(0) as usize,
            Selection::Region {
                width,
                height,
                mask,
                ..
            } => {
                let mut n = 0;
                for y in 0..*height as usize {
                    for (a, b, _) in mask.spans(y, 0, *width as usize) {
                        n += b - a;
                    }
                }
                n
            }
        }
    }

    #[test]
    fn selection_bounds_rect_and_region() {
        let rect = Selection::Rect(2, 3, 4, 5);
        assert_eq!(rect.bounds(), Some((2, 3, 4, 5)));
        assert_eq!(Selection::Rect(0, 0, 0, 4).bounds(), None);
        let ellipse = Selection::from_ellipse(2.0, 2.0, 10.0, 8.0, 16, 16).unwrap();
        let (x, y, w, h) = ellipse.bounds().unwrap();
        assert!(w > 0 && h > 0);
        assert!(x >= 0 && y >= 0);
        assert!(ellipse.contains_point(6.0, 5.0));
        assert!(!ellipse.contains_point(2.0, 2.0));
    }

    #[test]
    fn selection_from_ellipse_clamps_and_rejects_degenerate() {
        assert!(Selection::from_ellipse(0.0, 0.0, 0.2, 4.0, 8, 8).is_none());
        let sel = Selection::from_ellipse(-4.0, -4.0, 4.0, 4.0, 8, 8).unwrap();
        assert!(sel.contains_point(0.0, 0.0));
        assert!(!sel.contains_point(7.0, 7.0));
        let (x, y, w, h) = sel.bounds().unwrap();
        assert!(x >= 0 && y >= 0 && x + w <= 8 && y + h <= 8);
    }

    #[test]
    fn selection_from_polygon_even_odd_and_short_input() {
        assert!(Selection::from_polygon(&[(0.0, 0.0), (4.0, 0.0)], 8, 8).is_none());
        let tri = Selection::from_polygon(&[(1.0, 1.0), (6.0, 1.0), (3.5, 6.0)], 8, 8).unwrap();
        assert!(tri.contains_point(3.5, 2.5));
        assert!(!tri.contains_point(1.0, 6.0));
        let bowtie = Selection::from_polygon(
            &[(1.0, 1.0), (6.0, 6.0), (6.0, 1.0), (1.0, 6.0)],
            8,
            8,
        )
        .unwrap();
        assert!(selected_count(&bowtie) > 0);
        let clamped =
            Selection::from_polygon(&[(-4.0, -4.0), (12.0, -4.0), (4.0, 12.0)], 8, 8).unwrap();
        let (x, y, w, h) = clamped.bounds().unwrap();
        assert!(x >= 0 && y >= 0 && x + w <= 8 && y + h <= 8);
    }

    #[test]
    fn selection_invert_none_full_and_partial() {
        let all = Selection::invert(None, 4, 3).unwrap();
        assert_eq!(all.bounds(), Some((0, 0, 4, 3)));
        assert!(Selection::invert(Some(&all), 4, 3).is_none());
        let rect = Selection::Rect(1, 1, 2, 1);
        let inv = Selection::invert(Some(&rect), 4, 3).unwrap();
        assert!(!inv.contains_point(1.0, 1.0));
        assert!(inv.contains_point(0.0, 0.0));
        assert_eq!(selected_count(&inv), 10);
    }

    #[test]
    fn selection_combine_replace_add_subtract_intersect() {
        let a = Selection::Rect(0, 0, 3, 3);
        let b = Selection::Rect(2, 2, 3, 3);
        let replaced = Selection::combine(Some(&a), b.clone(), SelectionOp::Replace, 8, 8).unwrap();
        assert!(replaced.contains_point(4.0, 4.0));
        assert!(!replaced.contains_point(0.0, 0.0));

        let added = Selection::combine(Some(&a), Selection::Rect(2, 2, 3, 3), SelectionOp::Add, 8, 8)
            .unwrap();
        assert!(added.contains_point(0.0, 0.0));
        assert!(added.contains_point(4.0, 4.0));

        let subtracted = Selection::combine(
            Some(&a),
            Selection::Rect(1, 1, 4, 4),
            SelectionOp::Subtract,
            8,
            8,
        )
        .unwrap();
        assert!(subtracted.contains_point(0.0, 0.0));
        assert!(!subtracted.contains_point(1.0, 1.0));

        let intersected = Selection::combine(
            Some(&a),
            Selection::Rect(2, 2, 3, 3),
            SelectionOp::Intersect,
            8,
            8,
        )
        .unwrap();
        assert!(intersected.contains_point(2.0, 2.0));
        assert!(!intersected.contains_point(0.0, 0.0));
        assert!(!intersected.contains_point(4.0, 4.0));

        assert!(Selection::combine(None, Selection::Rect(0, 0, 2, 2), SelectionOp::Intersect, 8, 8)
            .is_none());
        assert!(Selection::combine(
            Some(&a),
            Selection::Rect(10, 10, 2, 2),
            SelectionOp::Intersect,
            8,
            8
        )
        .is_none());
        let from_none =
            Selection::combine(None, Selection::Rect(1, 1, 2, 2), SelectionOp::Add, 8, 8).unwrap();
        assert!(from_none.contains_point(1.0, 1.0));
    }

    #[test]
    fn combine_add_y_disjoint_rects_handles_gap_rows() {
        let added = Selection::combine(
            Some(&Selection::Rect(0, 0, 2, 2)),
            Selection::Rect(0, 5, 2, 2),
            SelectionOp::Add,
            8,
            8,
        )
        .unwrap();
        assert!(added.contains_point(0.0, 0.0));
        assert!(added.contains_point(1.0, 1.0));
        assert!(!added.contains_point(0.0, 2.0));
        assert!(!added.contains_point(0.0, 4.0));
        assert!(added.contains_point(0.0, 5.0));
        assert!(added.contains_point(1.0, 6.0));
        assert!(!added.contains_point(0.0, 7.0));
        assert_eq!(selected_count(&added), 8);
    }

    #[test]
    fn union_valued_runs_handles_empty_inputs() {
        assert!(union_valued_runs(&[], &[]).is_empty());
        let runs = [(1, 3, 1), (4, 6, 2)];
        assert_eq!(union_valued_runs(&runs, &[]), runs.to_vec());
        assert_eq!(union_valued_runs(&[], &runs), runs.to_vec());
        assert_eq!(
            union_valued_runs(&[(0, 4, 2)], &[(1, 2, 1), (3, 5, 1)]),
            vec![(0, 1, 2), (1, 2, 1), (2, 3, 2), (3, 5, 1)]
        );
    }

    #[test]
    fn outline_emits_top_segments_for_rows_after_gap() {
        let mut mask = RegionMask::new(4, 3);
        mask.insert(0, 0, 4, 1);
        mask.insert(2, 0, 4, 1);
        let segments = region_mask_outline_segments(&mask, 4, 3);
        assert_eq!(
            segments,
            vec![
                (0, 0, 4, 0),
                (0, 2, 4, 2),
                (0, 1, 4, 1),
                (0, 3, 4, 3),
                (0, 0, 0, 1),
                (0, 2, 0, 3),
                (4, 0, 4, 1),
                (4, 2, 4, 3),
            ]
        );
        let loops = chain_outline_loops(&segments);
        assert_eq!(loops.len(), 2);
        for lp in &loops {
            assert_eq!(lp.first(), lp.last());
            assert_eq!(lp.len(), 5);
        }

        let inverted = Selection::invert(Some(&Selection::Rect(0, 1, 4, 1)), 4, 3).unwrap();
        let outline = match &inverted {
            Selection::Region {
                outline_segments, ..
            } => outline_segments.as_slice(),
            _ => panic!("expected region"),
        };
        assert!(outline.contains(&(0, 2, 4, 2)));
        assert_eq!(chain_outline_loops(outline).len(), 2);
    }

    #[test]
    fn chain_outline_loops_handles_squares_diagonals_and_disjoint_regions() {
        let mut sq = RegionMask::new(4, 4);
        sq.insert(1, 1, 2, 1);
        let sq_segs = region_mask_outline_segments(&sq, 4, 4);
        let sq_loops = chain_outline_loops(&sq_segs);
        assert_eq!(sq_loops.len(), 1);
        assert_eq!(sq_loops[0].first(), sq_loops[0].last());
        assert_eq!(sq_loops[0].len(), 5);

        let mut diag = RegionMask::new(6, 6);
        diag.insert(1, 1, 2, 1);
        diag.insert(2, 2, 3, 1);
        diag.insert(3, 3, 4, 1);
        let diag_segs = region_mask_outline_segments(&diag, 6, 6);
        let diag_loops = chain_outline_loops(&diag_segs);
        let total_edges: usize = diag_loops.iter().map(|l| l.len().saturating_sub(1)).sum();
        assert_eq!(total_edges, diag_segs.len());
        for lp in &diag_loops {
            assert_eq!(lp.first(), lp.last());
        }

        let mut two = RegionMask::new(8, 8);
        two.insert(0, 0, 1, 1);
        two.insert(5, 5, 6, 1);
        let two_segs = region_mask_outline_segments(&two, 8, 8);
        let two_loops = chain_outline_loops(&two_segs);
        assert_eq!(two_loops.len(), 2);
        assert!(two_loops.iter().all(|l| l.first() == l.last() && l.len() == 5));
    }

    fn region_mask_value(sel: &Selection, x: usize, y: usize) -> u8 {
        match sel {
            Selection::Region { mask, .. } => mask.get(x, y),
            Selection::Rect(..) => panic!("expected region"),
        }
    }

    fn region_seed(sel: &Selection) -> Option<[u8; 4]> {
        match sel {
            Selection::Region { seed_color, .. } => *seed_color,
            Selection::Rect(..) => None,
        }
    }

    fn fringe_region(doc_w: u32, doc_h: u32, seed: Option<[u8; 4]>) -> Selection {
        let mut mask = RegionMask::new(doc_w as usize, doc_h as usize);
        mask.insert(1, 1, 3, 1);
        mask.insert(1, 3, 4, 2);
        mask.insert(2, 1, 2, 1);
        mask.insert(2, 2, 4, 2);
        selection_from_mask(mask, doc_w, doc_h, seed).unwrap()
    }

    #[test]
    fn combine_preserves_fringe_values_and_seed_color() {
        let seed = Some([255, 255, 255, 255]);
        let existing = fringe_region(8, 8, seed);

        let added = Selection::combine(
            Some(&existing),
            Selection::Rect(0, 0, 2, 4),
            SelectionOp::Add,
            8,
            8,
        )
        .unwrap();
        assert_eq!(region_seed(&added), seed);
        assert_eq!(region_mask_value(&added, 0, 0), 1);
        assert_eq!(region_mask_value(&added, 1, 1), 1);
        assert_eq!(region_mask_value(&added, 3, 1), 2);
        assert_eq!(region_mask_value(&added, 2, 2), 2);
        assert_eq!(region_mask_value(&added, 3, 2), 2);

        let subtracted = Selection::combine(
            Some(&existing),
            Selection::Rect(1, 1, 1, 1),
            SelectionOp::Subtract,
            8,
            8,
        )
        .unwrap();
        assert_eq!(region_seed(&subtracted), seed);
        assert_eq!(region_mask_value(&subtracted, 1, 1), 0);
        assert_eq!(region_mask_value(&subtracted, 2, 1), 1);
        assert_eq!(region_mask_value(&subtracted, 3, 1), 2);

        let intersected = Selection::combine(
            Some(&existing),
            Selection::Rect(0, 1, 4, 1),
            SelectionOp::Intersect,
            8,
            8,
        )
        .unwrap();
        assert_eq!(region_seed(&intersected), seed);
        assert_eq!(region_mask_value(&intersected, 1, 1), 1);
        assert_eq!(region_mask_value(&intersected, 3, 1), 1);
        assert_eq!(region_mask_value(&intersected, 1, 2), 0);

        let incoming_seed = Some([10, 20, 30, 255]);
        let incoming = fringe_region(8, 8, incoming_seed);
        let replaced =
            Selection::combine(Some(&existing), incoming.clone(), SelectionOp::Replace, 8, 8)
                .unwrap();
        assert_eq!(region_seed(&replaced), incoming_seed);
        assert_eq!(region_mask_value(&replaced, 3, 1), 2);

        let from_rect = Selection::combine(
            Some(&Selection::Rect(0, 0, 2, 2)),
            incoming.clone(),
            SelectionOp::Add,
            8,
            8,
        )
        .unwrap();
        assert_eq!(region_seed(&from_rect), incoming_seed);
        assert_eq!(region_mask_value(&from_rect, 3, 1), 2);

        let rect_sub = Selection::combine(
            Some(&existing),
            Selection::Rect(0, 0, 1, 1),
            SelectionOp::Subtract,
            8,
            8,
        )
        .unwrap();
        assert_eq!(region_seed(&rect_sub), seed);

        let other = fringe_region(8, 8, Some([1, 2, 3, 255]));
        let intersected_two =
            Selection::combine(Some(&existing), other, SelectionOp::Intersect, 8, 8).unwrap();
        assert_eq!(region_seed(&intersected_two), seed);
        assert_eq!(region_mask_value(&intersected_two, 3, 1), 2);
    }

    #[test]
    fn combine_masks_preserves_values_for_multi_span_rows() {
        let mut existing = RegionMask::new(12, 2);
        existing.insert(0, 1, 3, 1);
        existing.insert(0, 5, 8, 2);
        existing.insert(0, 8, 10, 1);
        let mut incoming = RegionMask::new(12, 2);
        incoming.insert(0, 2, 6, 1);
        incoming.insert(0, 7, 9, 2);

        let spans = |mask: &RegionMask| mask.spans(0, 0, 12).collect::<Vec<_>>();
        assert_eq!(
            spans(&combine_masks(&existing, &incoming, SelectionOp::Add, 12, 2)),
            vec![(1, 6, 1), (6, 8, 2), (8, 10, 1)]
        );
        assert_eq!(
            spans(&combine_masks(
                &existing,
                &incoming,
                SelectionOp::Intersect,
                12,
                2
            )),
            vec![(2, 3, 1), (5, 6, 1), (7, 8, 2), (8, 9, 1)]
        );
        assert_eq!(
            spans(&combine_masks(
                &existing,
                &incoming,
                SelectionOp::Subtract,
                12,
                2
            )),
            vec![(1, 2, 1), (6, 7, 2), (9, 10, 1)]
        );
        assert_eq!(
            spans(&combine_masks(
                &existing,
                &incoming,
                SelectionOp::Replace,
                12,
                2
            )),
            vec![(2, 6, 1), (7, 9, 2)]
        );
    }

    #[test]
    fn invert_region_drops_fringe_and_preserves_complement() {
        let seed = Some([255, 255, 255, 255]);
        let region = fringe_region(4, 3, seed);
        let inv = Selection::invert(Some(&region), 4, 3).unwrap();
        assert_eq!(region_seed(&inv), None);
        assert!(!inv.contains_point(1.0, 1.0));
        assert!(!inv.contains_point(3.0, 1.0));
        assert!(!inv.contains_point(2.0, 2.0));
        assert!(!inv.contains_point(3.0, 2.0));
        assert!(inv.contains_point(0.0, 0.0));
        assert!(inv.contains_point(0.0, 2.0));
        if let Selection::Region { mask, .. } = &inv {
            for y in 0..3 {
                for (_, _, value) in mask.spans(y, 0, 4) {
                    assert_eq!(value, 1);
                }
            }
        } else {
            panic!("expected region");
        }
        assert_eq!(selected_count(&inv), 12 - 6);

        let mut full = RegionMask::new(4, 3);
        for y in 0..3 {
            full.insert(y, 0, 4, 1);
        }
        let full_sel = selection_from_mask(full, 4, 3, None).unwrap();
        assert!(Selection::invert(Some(&full_sel), 4, 3).is_none());

        let mut small = RegionMask::new(2, 2);
        small.insert(0, 0, 1, 1);
        let small_sel = selection_from_mask(small, 2, 2, None).unwrap();
        let inv_small = Selection::invert(Some(&small_sel), 4, 3).unwrap();
        assert!(!inv_small.contains_point(0.0, 0.0));
        assert!(inv_small.contains_point(3.0, 2.0));
        assert_eq!(selected_count(&inv_small), 11);
    }

    #[test]
    fn chain_outline_loops_diagonal_touch_makes_separate_loops() {
        let mut diag = RegionMask::new(4, 4);
        diag.insert(1, 1, 2, 1);
        diag.insert(2, 2, 3, 1);
        let segs = region_mask_outline_segments(&diag, 4, 4);
        assert_eq!(segs.len(), 8);
        let loops = chain_outline_loops(&segs);
        assert_eq!(loops.len(), 2);
        for lp in &loops {
            assert_eq!(lp.first(), lp.last());
            assert_eq!(lp.len(), 5);
        }
    }

    #[test]
    fn outline_falls_back_to_bbox_for_fragmented_masks() {
        let mut mask = RegionMask::new(512, 300);
        for y in 0..300 {
            for x in (0..512).step_by(2) {
                mask.insert(y, x, x + 1, 1);
            }
        }
        let span_count: usize = mask.rows.values().map(Vec::len).sum();
        assert!(span_count > MAX_OUTLINE_SPANS);
        let segs = region_mask_outline_segments(&mask, 512, 300);
        assert_eq!(
            segs,
            vec![
                (0, 0, 511, 0),
                (0, 300, 511, 300),
                (0, 0, 0, 300),
                (511, 0, 511, 300)
            ]
        );
        let loops = chain_outline_loops(&segs);
        assert_eq!(loops.len(), 1);
        assert_eq!(loops[0].len(), 5);
    }

    #[test]
    fn from_polygon_many_points_matches_simple_polygon() {
        let mut points = Vec::new();
        let corners = [(1.0, 1.0), (7.0, 1.0), (7.0, 7.0), (1.0, 7.0)];
        for i in 0..4 {
            let (x0, y0) = corners[i];
            let (x1, y1) = corners[(i + 1) % 4];
            for step in 0..1000 {
                let t = step as f64 / 1000.0;
                points.push((x0 + (x1 - x0) * t, y0 + (y1 - y0) * t));
            }
        }
        let sel = Selection::from_polygon(&points, 8, 8).unwrap();
        assert_eq!(selected_count(&sel), 36);
        assert!(sel.contains_point(1.0, 1.0));
        assert!(sel.contains_point(6.0, 6.0));
        assert!(!sel.contains_point(0.0, 1.0));
        assert!(!sel.contains_point(7.0, 7.0));
        assert!(
            Selection::from_polygon(&[(0.0, 0.0), (f64::NAN, 1.0), (1.0, 1.0)], 8, 8).is_none()
        );
    }

    #[test]
    fn ellipse_and_polygon_fractional_edges_clip_to_document() {
        let ellipse = Selection::from_ellipse(0.5, 0.5, 7.5, 7.5, 8, 8).unwrap();
        let (x, y, w, h) = ellipse.bounds().unwrap();
        assert!(x >= 0 && y >= 0 && x + w <= 8 && y + h <= 8);
        assert!(ellipse.contains_point(4.0, 4.0));
        assert!(!ellipse.contains_point(0.0, 0.0));
        assert!(!ellipse.contains_point(7.0, 7.0));

        let poly = Selection::from_polygon(
            &[(1.5, 1.5), (5.5, 1.5), (5.5, 5.5), (1.5, 5.5)],
            8,
            8,
        )
        .unwrap();
        assert_eq!(selected_count(&poly), 20);
        assert!(poly.contains_point(1.0, 1.0));
        assert!(poly.contains_point(5.0, 4.0));
        assert!(!poly.contains_point(0.0, 1.0));
        assert!(!poly.contains_point(6.0, 1.0));
        assert!(!poly.contains_point(1.0, 5.0));

        let clipped =
            Selection::from_polygon(&[(-0.5, -0.5), (8.5, 2.5), (2.5, 8.5)], 8, 8).unwrap();
        let (x, y, w, h) = clipped.bounds().unwrap();
        assert!(x >= 0 && y >= 0 && x + w <= 8 && y + h <= 8);
        assert!(selected_count(&clipped) > 0);
    }

    #[test]
    fn combine_short_circuits_noop_and_non_overlapping_ops() {
        let seed = Some([255, 255, 255, 255]);
        let existing = fringe_region(8, 8, seed);
        let (mask_ptr, outline_ptr) = match &existing {
            Selection::Region {
                mask,
                outline_segments,
                ..
            } => (Arc::as_ptr(mask), Arc::as_ptr(outline_segments)),
            _ => panic!("expected region"),
        };
        let same_region = |sel: &Selection| match sel {
            Selection::Region {
                mask,
                outline_segments,
                ..
            } => {
                Arc::as_ptr(mask) == mask_ptr && Arc::as_ptr(outline_segments) == outline_ptr
            }
            _ => false,
        };

        let no_overlap_sub = Selection::combine(
            Some(&existing),
            Selection::Rect(6, 6, 2, 2),
            SelectionOp::Subtract,
            8,
            8,
        )
        .unwrap();
        assert!(same_region(&no_overlap_sub));
        assert_eq!(region_seed(&no_overlap_sub), seed);

        let empty_sub = Selection::combine(
            Some(&existing),
            Selection::Rect(0, 0, 0, 0),
            SelectionOp::Subtract,
            8,
            8,
        )
        .unwrap();
        assert!(same_region(&empty_sub));

        let empty_add = Selection::combine(
            Some(&existing),
            Selection::Rect(0, 0, 0, 0),
            SelectionOp::Add,
            8,
            8,
        )
        .unwrap();
        assert!(same_region(&empty_add));

        assert!(Selection::combine(
            Some(&existing),
            Selection::Rect(6, 6, 2, 2),
            SelectionOp::Intersect,
            8,
            8
        )
        .is_none());

        let incoming = fringe_region(8, 8, Some([1, 2, 3, 255]));
        let incoming_mask_ptr = match &incoming {
            Selection::Region { mask, .. } => Arc::as_ptr(mask),
            _ => panic!("expected region"),
        };
        let replaced =
            Selection::combine(Some(&existing), incoming, SelectionOp::Replace, 8, 8).unwrap();
        match &replaced {
            Selection::Region {
                mask, seed_color, ..
            } => {
                assert_eq!(Arc::as_ptr(mask), incoming_mask_ptr);
                assert_eq!(*seed_color, Some([1, 2, 3, 255]));
            }
            _ => panic!("expected region"),
        }

        let incoming2 = fringe_region(8, 8, Some([4, 5, 6, 255]));
        let incoming2_mask_ptr = match &incoming2 {
            Selection::Region { mask, .. } => Arc::as_ptr(mask),
            _ => panic!("expected region"),
        };
        let added = Selection::combine(None, incoming2, SelectionOp::Add, 8, 8).unwrap();
        match &added {
            Selection::Region {
                mask, seed_color, ..
            } => {
                assert_eq!(Arc::as_ptr(mask), incoming2_mask_ptr);
                assert_eq!(*seed_color, Some([4, 5, 6, 255]));
            }
            _ => panic!("expected region"),
        }
    }
}
