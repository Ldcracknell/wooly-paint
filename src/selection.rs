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

fn selection_from_mask(mask: RegionMask, doc_w: u32, doc_h: u32) -> Option<Selection> {
    let tight = mask.tight_bbox()?;
    let outline = region_mask_outline_segments(&mask, doc_w, doc_h);
    Some(Selection::Region {
        width: doc_w,
        height: doc_h,
        mask: Arc::new(mask),
        tight_bbox: Some(tight),
        outline_segments: Arc::new(outline),
        seed_color: None,
    })
}

fn mask_covers_document(mask: &RegionMask, doc_w: u32, doc_h: u32) -> bool {
    if mask.size() != (doc_w as usize, doc_h as usize) {
        return false;
    }
    for y in 0..doc_h as usize {
        let mut covered = 0usize;
        for (a, b, _) in mask.spans(y, 0, doc_w as usize) {
            if a != covered {
                return false;
            }
            covered = b;
        }
        if covered != doc_w as usize {
            return false;
        }
    }
    true
}

fn selection_is_full(sel: &Selection, doc_w: u32, doc_h: u32) -> bool {
    match sel {
        Selection::Rect(x, y, w, h) => {
            *x <= 0
                && *y <= 0
                && x.saturating_add(*w) >= doc_w as i32
                && y.saturating_add(*h) >= doc_h as i32
        }
        Selection::Region { .. } => mask_covers_document(&selection_to_mask(sel, doc_w, doc_h), doc_w, doc_h),
    }
}

fn insert_merged_runs(mask: &mut RegionMask, y: usize, runs: &[(usize, usize)]) {
    for &(a, b) in runs {
        if a < b {
            mask.insert(y, a, b, 1);
        }
    }
}

fn union_runs(a: &[(usize, usize)], b: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut events: Vec<(usize, i32)> = Vec::with_capacity((a.len() + b.len()) * 2);
    for &(s, e) in a.iter().chain(b.iter()) {
        events.push((s, 1));
        events.push((e, -1));
    }
    events.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (x, delta) in events {
        if depth == 0 && delta > 0 {
            start = x;
        }
        depth += delta;
        if depth == 0 {
            if start < x {
                if let Some(last) = out.last_mut() {
                    if last.1 == start {
                        last.1 = x;
                        continue;
                    }
                }
                out.push((start, x));
            }
        }
    }
    out
}

fn intersect_runs(a: &[(usize, usize)], b: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        let start = a[i].0.max(b[j].0);
        let end = a[i].1.min(b[j].1);
        if start < end {
            out.push((start, end));
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

fn subtract_runs(a: &[(usize, usize)], b: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut j = 0usize;
    for &(mut start, end) in a {
        while j < b.len() && b[j].1 <= start {
            j += 1;
        }
        let mut k = j;
        while start < end {
            if k >= b.len() || b[k].0 >= end {
                out.push((start, end));
                break;
            }
            if start < b[k].0 {
                out.push((start, b[k].0.min(end)));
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

fn row_runs(mask: &RegionMask, y: usize) -> Vec<(usize, usize)> {
    let w = mask.size().0;
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (a, b, _) in mask.spans(y, 0, w) {
        if let Some(last) = runs.last_mut() {
            if last.1 == a {
                last.1 = b;
                continue;
            }
        }
        runs.push((a, b));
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
        let er = row_runs(existing, y);
        let ir = row_runs(incoming, y);
        let runs = match op {
            SelectionOp::Replace => ir,
            SelectionOp::Add => union_runs(&er, &ir),
            SelectionOp::Subtract => subtract_runs(&er, &ir),
            SelectionOp::Intersect => intersect_runs(&er, &ir),
        };
        let clipped: Vec<(usize, usize)> = runs
            .into_iter()
            .filter_map(|(a, b)| {
                let a = a.max(x0);
                let b = b.min(x1);
                (a < b).then_some((a, b))
            })
            .collect();
        insert_merged_runs(&mut out, y, &clipped);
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

fn polygon_row_spans(points: &[(f64, f64)], y: usize, doc_w: u32) -> Vec<(usize, usize)> {
    let py = y as f64 + 0.5;
    let mut xs = Vec::new();
    let n = points.len();
    for i in 0..n {
        let (x0, y0) = points[i];
        let (x1, y1) = points[(i + 1) % n];
        if (y0 <= py && y1 > py) || (y1 <= py && y0 > py) {
            let t = (py - y0) / (y1 - y0);
            xs.push(x0 + t * (x1 - x0));
        }
    }
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for pair in xs.chunks_exact(2) {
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
        selection_from_mask(mask, doc_w, doc_h)
    }

    pub fn from_polygon(points: &[(f64, f64)], doc_w: u32, doc_h: u32) -> Option<Selection> {
        if points.len() < 3 || doc_w == 0 || doc_h == 0 {
            return None;
        }
        let mut min_y = f64::INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for &(_, y) in points {
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
        if !min_y.is_finite() || !max_y.is_finite() {
            return None;
        }
        let y_start = (min_y.floor() as i32).max(0) as usize;
        let y_end = (max_y.ceil() as i32).min(doc_h as i32).max(0) as usize;
        let mut mask = RegionMask::new(doc_w as usize, doc_h as usize);
        for y in y_start..y_end {
            insert_merged_runs(&mut mask, y, &polygon_row_spans(points, y, doc_w));
        }
        selection_from_mask(mask, doc_w, doc_h)
    }

    pub fn invert(existing: Option<&Selection>, doc_w: u32, doc_h: u32) -> Option<Selection> {
        if doc_w == 0 || doc_h == 0 {
            return None;
        }
        let Some(existing) = existing else {
            return Some(Selection::Rect(0, 0, doc_w as i32, doc_h as i32));
        };
        if selection_is_full(existing, doc_w, doc_h) {
            return None;
        }
        let src = selection_to_mask(existing, doc_w, doc_h);
        let mut mask = RegionMask::new(doc_w as usize, doc_h as usize);
        for y in 0..doc_h as usize {
            src.gaps(y, 0, doc_w as usize, false, |a, b| {
                mask.insert(y, a, b, 1);
            });
        }
        selection_from_mask(mask, doc_w, doc_h)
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
        match op {
            SelectionOp::Replace => {
                let mask = selection_to_mask(&incoming, doc_w, doc_h);
                selection_from_mask(mask, doc_w, doc_h)
            }
            SelectionOp::Add => {
                let incoming_mask = selection_to_mask(&incoming, doc_w, doc_h);
                if incoming_mask.is_empty() {
                    return existing.and_then(|sel| {
                        selection_from_mask(selection_to_mask(sel, doc_w, doc_h), doc_w, doc_h)
                    });
                }
                let Some(existing) = existing else {
                    return selection_from_mask(incoming_mask, doc_w, doc_h);
                };
                let existing_mask = selection_to_mask(existing, doc_w, doc_h);
                selection_from_mask(
                    combine_masks(&existing_mask, &incoming_mask, SelectionOp::Add, doc_w, doc_h),
                    doc_w,
                    doc_h,
                )
            }
            SelectionOp::Subtract => {
                let existing = existing?;
                let existing_mask = selection_to_mask(existing, doc_w, doc_h);
                let incoming_mask = selection_to_mask(&incoming, doc_w, doc_h);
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
                )
            }
            SelectionOp::Intersect => {
                let existing = existing?;
                let existing_mask = selection_to_mask(existing, doc_w, doc_h);
                let incoming_mask = selection_to_mask(&incoming, doc_w, doc_h);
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

/// Chain unordered boundary segments into closed polyline loops (preferring 90° turns at degree-4 vertices).
pub fn chain_outline_loops(segments: &[RegionOutlineSegment]) -> Vec<Vec<(i32, i32)>> {
    use std::collections::HashMap;
    if segments.is_empty() {
        return Vec::new();
    }
    let mut adj: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
    for (i, &(x0, y0, x1, y1)) in segments.iter().enumerate() {
        adj.entry((x0, y0)).or_default().push(i);
        adj.entry((x1, y1)).or_default().push(i);
    }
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
            let Some(cands) = adj.get(&cur) else {
                break;
            };
            let dir_x = (cur.0 - prev.0).signum();
            let dir_y = (cur.1 - prev.1).signum();
            let mut chosen: Option<(usize, (i32, i32))> = None;
            for &si in cands {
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
}
