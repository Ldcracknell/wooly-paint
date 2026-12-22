use std::{borrow::Cow, sync::Arc};

pub type RegionOutlineSegment = (i32, i32, i32, i32);

/// Sorted, disjoint half-open runs in document coordinates. Missing rows and gaps
/// are zero; equal adjacent runs are coalesced. 1 = core, 2 = selected AA fringe.
#[derive(Clone)]
pub struct RegionMask {
    size: (usize, usize),
    rows: Vec<Vec<Span>>,
    span_count: usize,
    occupied_rows: usize,
}

/// Compact span: u32 document coordinates (doc dimensions are u32) plus run value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
    start: u32,
    end: u32,
    value: u8,
}

impl Span {
    #[inline]
    fn new(start: usize, end: usize, value: u8) -> Self {
        debug_assert!(start < end && end <= u32::MAX as usize);
        debug_assert!(matches!(value, 1 | 2));
        Self {
            start: start as u32,
            end: end as u32,
            value,
        }
    }

    #[inline]
    fn start(self) -> usize {
        self.start as usize
    }

    #[inline]
    fn end(self) -> usize {
        self.end as usize
    }

    #[inline]
    fn value(self) -> u8 {
        self.value
    }

    #[inline]
    fn set_start(&mut self, start: usize) {
        debug_assert!(start <= u32::MAX as usize);
        self.start = start as u32;
    }

    #[inline]
    fn set_end(&mut self, end: usize) {
        debug_assert!(end <= u32::MAX as usize);
        self.end = end as u32;
    }
}

#[inline]
fn push_span(row: &mut Vec<Span>, span: Span) {
    if row.is_empty() {
        row.reserve_exact(1);
    }
    row.push(span);
}

#[inline]
fn push_span_run(out: &mut Vec<Span>, start: usize, end: usize, value: u8) {
    if start >= end {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.end() == start && last.value() == value {
            last.set_end(end);
            return;
        }
    }
    push_span(out, Span::new(start, end, value));
}

#[inline]
fn push_clipped_span_run(
    out: &mut Vec<Span>,
    start: usize,
    end: usize,
    value: u8,
    x0: usize,
    x1: usize,
) {
    let a = start.max(x0);
    let b = end.min(x1);
    if a < b {
        push_span_run(out, a, b, value);
    }
}

fn row_gaps(
    row: &[Span],
    x0: usize,
    x1: usize,
    core_only: bool,
    mut visit: impl FnMut(usize, usize),
) {
    let first = row.partition_point(|s| s.end() <= x0);
    let mut x = x0;
    for span in &row[first..] {
        if span.start() >= x1 {
            break;
        }
        if core_only && span.value() != 1 {
            continue;
        }
        let a = span.start().max(x0);
        let b = span.end().min(x1);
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
            rows: vec![Vec::new(); height],
            span_count: 0,
            occupied_rows: 0,
        }
    }

    pub(crate) fn matches_size(&self, width: usize, height: usize) -> bool {
        self.size == (width, height)
    }

    /// Insert only into a previously empty interval.
    pub(crate) fn insert(&mut self, y: usize, start: usize, end: usize, value: u8) {
        debug_assert!(start < end && end <= self.size.0 && y < self.size.1);
        debug_assert!(matches!(value, 1 | 2));
        let row = &mut self.rows[y];
        if row.is_empty() {
            row.reserve_exact(1);
            row.push(Span::new(start, end, value));
            self.span_count += 1;
            self.occupied_rows += 1;
            return;
        }
        let last = *row.last().expect("non-empty row");
        if last.end() <= start {
            if last.end() == start && last.value() == value {
                row.last_mut().expect("non-empty row").set_end(end);
            } else {
                row.push(Span::new(start, end, value));
                self.span_count += 1;
            }
            return;
        }
        let i = row.partition_point(|s| s.end() <= start);
        debug_assert!(i == row.len() || end <= row[i].start());
        let left = i > 0 && row[i - 1].end() == start && row[i - 1].value() == value;
        let right = i < row.len() && row[i].start() == end && row[i].value() == value;
        match (left, right) {
            (true, true) => {
                let merged_end = row[i].end();
                row[i - 1].set_end(merged_end);
                row.remove(i);
                self.span_count -= 1;
            }
            (true, false) => row[i - 1].set_end(end),
            (false, true) => row[i].set_start(start),
            (false, false) => {
                row.insert(i, Span::new(start, end, value));
                self.span_count += 1;
            }
        }
    }

    fn set_row(&mut self, y: usize, row: Vec<Span>) {
        debug_assert!(y < self.size.1);
        let new_len = row.len();
        let new_empty = row.is_empty();
        let old = std::mem::replace(&mut self.rows[y], row);
        self.span_count = self.span_count - old.len() + new_len;
        if old.is_empty() && !new_empty {
            self.occupied_rows += 1;
        } else if !old.is_empty() && new_empty {
            self.occupied_rows -= 1;
        }
    }

    #[inline]
    fn row(&self, y: usize) -> &[Span] {
        self.rows.get(y).map_or(&[], Vec::as_slice)
    }

    #[inline]
    fn row_spans_in(&self, y: usize, x0: usize, x1: usize) -> &[Span] {
        let row = self.row(y);
        let first = row.partition_point(|s| s.end() <= x0);
        let rest = &row[first..];
        let count = rest.partition_point(|s| s.start() < x1);
        &rest[..count]
    }

    fn iter_occupied_rows(&self) -> impl Iterator<Item = (usize, &[Span])> {
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, row)| !row.is_empty())
            .map(|(y, row)| (y, row.as_slice()))
    }

    #[inline]
    pub(crate) fn get(&self, x: usize, y: usize) -> u8 {
        let Some(row) = self.rows.get(y) else {
            return 0;
        };
        if row.is_empty() {
            return 0;
        }
        let i = row.partition_point(|s| s.end() <= x);
        row.get(i)
            .filter(|s| s.start() <= x)
            .map_or(0, |s| s.value())
    }

    /// Return selected spans clipped to [x0, x1).
    #[inline]
    pub(crate) fn spans(
        &self,
        y: usize,
        x0: usize,
        x1: usize,
    ) -> impl Iterator<Item = (usize, usize, u8)> + '_ {
        let row = self.row(y);
        let first = row.partition_point(|s| s.end() <= x0);
        row[first..]
            .iter()
            .take_while(move |s| s.start() < x1)
            .map(move |s| (s.start().max(x0), s.end().min(x1), s.value()))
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
        row_gaps(self.row(y), x0, x1, core_only, visit);
    }

    pub(crate) fn size(&self) -> (usize, usize) {
        self.size
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.span_count == 0
    }

    pub(crate) fn tight_bbox(&self) -> Option<(i32, i32, i32, i32)> {
        let mut y0 = usize::MAX;
        let mut y1 = 0usize;
        let mut x0 = self.size.0;
        let mut x1 = 0usize;
        for (y, row) in self.rows.iter().enumerate() {
            if let (Some(first), Some(last)) = (row.first(), row.last()) {
                if y < y0 {
                    y0 = y;
                }
                y1 = y;
                x0 = x0.min(first.start());
                x1 = x1.max(last.end());
            }
        }
        if y0 == usize::MAX {
            return None;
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
        /// When set (e.g., magic wand), tight bounds of `mask` to skip a full-mask scan.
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

fn rect_bounds(
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    doc_w: u32,
    doc_h: u32,
) -> Option<(usize, usize, usize, usize)> {
    if w <= 0 || h <= 0 {
        return None;
    }
    let (x0, x1) = clamp_doc_span(x, x.saturating_add(w), doc_w)?;
    let (y0, y1) = clamp_doc_span(y, y.saturating_add(h), doc_h)?;
    Some((x0, y0, x1, y1))
}

fn full_doc_mask(doc_w: u32, doc_h: u32) -> RegionMask {
    let w = doc_w as usize;
    let mut mask = RegionMask::new(w, doc_h as usize);
    let span = Span::new(0, w, 1);
    for y in 0..doc_h as usize {
        mask.set_row(y, vec![span]);
    }
    mask
}

fn selection_to_mask<'a>(sel: &'a Selection, doc_w: u32, doc_h: u32) -> Cow<'a, RegionMask> {
    match sel {
        Selection::Rect(x, y, w, h) => {
            let mut mask = RegionMask::new(doc_w as usize, doc_h as usize);
            let Some((x0, y0, x1, y1)) = rect_bounds(*x, *y, *w, *h, doc_w, doc_h) else {
                return Cow::Owned(mask);
            };
            let span = Span::new(x0, x1, 1);
            for row in y0..y1 {
                mask.set_row(row, vec![span]);
            }
            Cow::Owned(mask)
        }
        Selection::Region {
            width,
            height,
            mask: src,
            ..
        } => {
            if *width == doc_w
                && *height == doc_h
                && src.matches_size(doc_w as usize, doc_h as usize)
            {
                return Cow::Borrowed(src.as_ref());
            }
            let mut mask = RegionMask::new(doc_w as usize, doc_h as usize);
            if !src.matches_size(*width as usize, *height as usize) {
                return Cow::Owned(mask);
            }
            let w = (*width).min(doc_w) as usize;
            let h = (*height).min(doc_h) as usize;
            for y in 0..h {
                let row = src.row(y);
                if row.is_empty() {
                    continue;
                }
                let clipped = if row.last().is_some_and(|s| s.end() <= w) {
                    row.to_vec()
                } else {
                    let mut out: Vec<Span> = Vec::new();
                    for &span in row {
                        if span.start() >= w {
                            break;
                        }
                        let end = span.end().min(w);
                        if span.start() < end {
                            push_span(&mut out, Span::new(span.start(), end, span.value()));
                        }
                    }
                    out
                };
                if !clipped.is_empty() {
                    mask.set_row(y, clipped);
                }
            }
            Cow::Owned(mask)
        }
    }
}

fn clipped_region_bbox(
    mask: &RegionMask,
    w: usize,
    h: usize,
    cached: Option<(i32, i32, i32, i32)>,
) -> Option<(i32, i32, i32, i32)> {
    if w == 0 || h == 0 || mask.is_empty() {
        return None;
    }
    if let Some((x, y, bw, bh)) = cached {
        if x >= 0 && y >= 0 && bw > 0 && bh > 0 {
            let x1 = x as usize + bw as usize;
            let y1 = y as usize + bh as usize;
            if x1 <= w && y1 <= h {
                return Some((x, y, bw, bh));
            }
        }
    }
    let mut x0 = usize::MAX;
    let mut x1 = 0usize;
    let mut y0 = usize::MAX;
    let mut y1 = 0usize;
    for (y, row) in mask.rows.iter().enumerate().take(h) {
        if row.is_empty() {
            continue;
        }
        let count = row.partition_point(|s| s.start() < w);
        if count == 0 {
            continue;
        }
        x0 = x0.min(row[0].start());
        x1 = x1.max(row[count - 1].end().min(w));
        if y < y0 {
            y0 = y;
        }
        y1 = y;
    }
    if y0 == usize::MAX {
        return None;
    }
    Some((x0 as i32, y0 as i32, (x1 - x0) as i32, (y1 - y0 + 1) as i32))
}

fn selection_to_mask_bbox(sel: &Selection, doc_w: u32, doc_h: u32) -> Option<(i32, i32, i32, i32)> {
    match sel {
        Selection::Rect(x, y, w, h) => {
            let (x0, y0, x1, y1) = rect_bounds(*x, *y, *w, *h, doc_w, doc_h)?;
            Some((x0 as i32, y0 as i32, (x1 - x0) as i32, (y1 - y0) as i32))
        }
        Selection::Region {
            width,
            height,
            mask,
            tight_bbox,
            ..
        } => {
            if !mask.matches_size(*width as usize, *height as usize) {
                return None;
            }
            let w = (*width).min(doc_w) as usize;
            let h = (*height).min(doc_h) as usize;
            clipped_region_bbox(mask, w, h, *tight_bbox)
        }
    }
}

fn selection_from_mask(
    mask: RegionMask,
    doc_w: u32,
    doc_h: u32,
    seed_color: Option<[u8; 4]>,
) -> Option<Selection> {
    let tight = mask.tight_bbox()?;
    let outline = outline_for_mask(&mask, doc_w, doc_h, tight);
    Some(Selection::Region {
        width: doc_w,
        height: doc_h,
        mask: Arc::new(mask),
        tight_bbox: Some(tight),
        outline_segments: Arc::new(outline),
        seed_color,
    })
}

fn selection_from_rect_bounds(
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    doc_w: u32,
    doc_h: u32,
    seed_color: Option<[u8; 4]>,
) -> Option<Selection> {
    if x0 >= x1 || y0 >= y1 {
        return None;
    }
    let mut mask = RegionMask::new(doc_w as usize, doc_h as usize);
    let span = Span::new(x0, x1, 1);
    for y in y0..y1 {
        mask.set_row(y, vec![span]);
    }
    let tight = (x0 as i32, y0 as i32, (x1 - x0) as i32, (y1 - y0) as i32);
    let outline = bbox_outline(tight);
    Some(Selection::Region {
        width: doc_w,
        height: doc_h,
        mask: Arc::new(mask),
        tight_bbox: Some(tight),
        outline_segments: Arc::new(outline),
        seed_color,
    })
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

fn selection_clipped_bbox(sel: &Selection, doc_w: u32, doc_h: u32) -> Option<(i32, i32, i32, i32)> {
    match sel {
        Selection::Rect(x, y, w, h) => {
            let (x0, y0, x1, y1) = rect_bounds(*x, *y, *w, *h, doc_w, doc_h)?;
            Some((x0 as i32, y0 as i32, (x1 - x0) as i32, (y1 - y0) as i32))
        }
        Selection::Region {
            width,
            height,
            mask,
            tight_bbox,
            ..
        } => {
            if !mask.matches_size(*width as usize, *height as usize) || mask.is_empty() {
                return None;
            }
            let (x, y, w, h) = tight_bbox.or_else(|| mask.tight_bbox())?;
            let (x0, x1) = clamp_doc_span(x, x.saturating_add(w), doc_w)?;
            let (y0, y1) = clamp_doc_span(y, y.saturating_add(h), doc_h)?;
            Some((x0 as i32, y0 as i32, (x1 - x0) as i32, (y1 - y0) as i32))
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

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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
                push_valued_run(&mut out, start, b[k].0, value);
            }
            start = start.max(b[k].1);
            k += 1;
        }
    }
    out
}

fn copy_clipped_span_runs(src: &[Span], x0: usize, x1: usize, out: &mut Vec<Span>) {
    out.clear();
    for &span in src {
        push_clipped_span_run(out, span.start(), span.end(), span.value(), x0, x1);
    }
}

fn union_span_runs(a: &[Span], b: &[Span], x0: usize, x1: usize, out: &mut Vec<Span>) {
    out.clear();
    let (mut i, mut j) = (0usize, 0usize);
    let mut active_a: Option<(usize, u8)> = None;
    let mut active_b: Option<(usize, u8)> = None;
    let mut x = match (a.first(), b.first()) {
        (Some(ra), Some(rb)) => ra.start().min(rb.start()),
        (Some(ra), None) => ra.start(),
        (None, Some(rb)) => rb.start(),
        (None, None) => return,
    };
    loop {
        if active_a.is_none() && i < a.len() && a[i].start() <= x {
            active_a = Some((a[i].end(), a[i].value()));
            i += 1;
        }
        if active_b.is_none() && j < b.len() && b[j].start() <= x {
            active_b = Some((b[j].end(), b[j].value()));
            j += 1;
        }
        let next_a = active_a.map_or_else(|| a.get(i).map(|r| r.start()), |(end, _)| Some(end));
        let next_b = active_b.map_or_else(|| b.get(j).map(|r| r.start()), |(end, _)| Some(end));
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
            push_clipped_span_run(out, x, next, value, x0, x1);
        }
        if active_a.is_some_and(|(end, _)| end == next) {
            active_a = None;
        }
        if active_b.is_some_and(|(end, _)| end == next) {
            active_b = None;
        }
        x = next;
    }
}

fn intersect_span_runs(a: &[Span], b: &[Span], x0: usize, x1: usize, out: &mut Vec<Span>) {
    out.clear();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        let start = a[i].start().max(b[j].start());
        let end = a[i].end().min(b[j].end());
        if start < end {
            push_clipped_span_run(out, start, end, a[i].value().min(b[j].value()), x0, x1);
        }
        if a[i].end() < b[j].end() {
            i += 1;
        } else {
            j += 1;
        }
    }
}

fn subtract_span_runs(a: &[Span], b: &[Span], x0: usize, x1: usize, out: &mut Vec<Span>) {
    out.clear();
    let mut j = 0usize;
    for &sa in a {
        let (mut start, end, value) = (sa.start(), sa.end(), sa.value());
        while j < b.len() && b[j].end() <= start {
            j += 1;
        }
        let mut k = j;
        while start < end {
            if k >= b.len() || b[k].start() >= end {
                push_clipped_span_run(out, start, end, value, x0, x1);
                break;
            }
            if start < b[k].start() {
                push_clipped_span_run(out, start, b[k].start(), value, x0, x1);
            }
            start = start.max(b[k].end());
            k += 1;
        }
    }
}

fn bbox_bounds(bbox: Option<(i32, i32, i32, i32)>) -> (i32, i32, i32, i32) {
    match bbox {
        Some((x, y, w, h)) => (x, y, x + w, y + h),
        None => (0, 0, 0, 0),
    }
}

fn combine_masks_with_bboxes(
    existing: &RegionMask,
    incoming: &RegionMask,
    op: SelectionOp,
    doc_w: u32,
    doc_h: u32,
    existing_bbox: Option<(i32, i32, i32, i32)>,
    incoming_bbox: Option<(i32, i32, i32, i32)>,
) -> RegionMask {
    let mut out = RegionMask::new(doc_w as usize, doc_h as usize);
    let (ex0, ey0, ex1, ey1) = bbox_bounds(existing_bbox);
    let (ix0, iy0, ix1, iy1) = bbox_bounds(incoming_bbox);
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
    let y_start = y0.max(0) as usize;
    let y_end = (y1 as usize).min(doc_h as usize);
    if x1 <= x0 || y_end <= y_start {
        return out;
    }
    let mut scratch: Vec<Span> = Vec::new();
    for y in y_start..y_end {
        match op {
            SelectionOp::Replace => {
                let ir = incoming.row_spans_in(y, x0, x1);
                copy_clipped_span_runs(ir, x0, x1, &mut scratch);
            }
            SelectionOp::Add => {
                let er = existing.row_spans_in(y, x0, x1);
                let ir = incoming.row_spans_in(y, x0, x1);
                union_span_runs(er, ir, x0, x1, &mut scratch);
            }
            SelectionOp::Subtract => {
                let er = existing.row_spans_in(y, x0, x1);
                let ir = incoming.row_spans_in(y, x0, x1);
                subtract_span_runs(er, ir, x0, x1, &mut scratch);
            }
            SelectionOp::Intersect => {
                let er = existing.row_spans_in(y, x0, x1);
                let ir = incoming.row_spans_in(y, x0, x1);
                intersect_span_runs(er, ir, x0, x1, &mut scratch);
            }
        }
        if !scratch.is_empty() {
            out.set_row(y, scratch.clone());
        }
    }
    out
}

#[cfg(test)]
fn combine_masks(
    existing: &RegionMask,
    incoming: &RegionMask,
    op: SelectionOp,
    doc_w: u32,
    doc_h: u32,
) -> RegionMask {
    combine_masks_with_bboxes(
        existing,
        incoming,
        op,
        doc_w,
        doc_h,
        existing.tight_bbox(),
        incoming.tight_bbox(),
    )
}

fn combine_rect_add(
    existing: Option<(usize, usize, usize, usize)>,
    incoming: (usize, usize, usize, usize),
    doc_w: u32,
    doc_h: u32,
    seed_color: Option<[u8; 4]>,
) -> Selection {
    let (ix0, iy0, ix1, iy1) = incoming;
    let Some((ex0, ey0, ex1, ey1)) = existing else {
        return selection_from_rect_bounds(ix0, iy0, ix1, iy1, doc_w, doc_h, seed_color)
            .expect("incoming rect is non-empty");
    };
    if ex0 <= ix0 && ex1 >= ix1 && ey0 <= iy0 && ey1 >= iy1 {
        return selection_from_rect_bounds(ex0, ey0, ex1, ey1, doc_w, doc_h, seed_color)
            .expect("existing rect is non-empty");
    }
    if ix0 <= ex0 && ix1 >= ex1 && iy0 <= ey0 && iy1 >= ey1 {
        return selection_from_rect_bounds(ix0, iy0, ix1, iy1, doc_w, doc_h, seed_color)
            .expect("incoming rect is non-empty");
    }
    let mut mask = RegionMask::new(doc_w as usize, doc_h as usize);
    let y0 = ey0.min(iy0);
    let y1 = ey1.max(iy1);
    for y in y0..y1 {
        let a = (ey0 <= y && y < ey1).then_some((ex0, ex1));
        let b = (iy0 <= y && y < iy1).then_some((ix0, ix1));
        let mut row: Vec<Span> = Vec::new();
        match (a, b) {
            (Some((ax0, ax1)), Some((bx0, bx1))) => {
                let (first, second) = if ax0 <= bx0 {
                    ((ax0, ax1), (bx0, bx1))
                } else {
                    ((bx0, bx1), (ax0, ax1))
                };
                if second.0 <= first.1 {
                    push_span_run(&mut row, first.0, first.1.max(second.1), 1);
                } else {
                    push_span_run(&mut row, first.0, first.1, 1);
                    push_span_run(&mut row, second.0, second.1, 1);
                }
            }
            (Some((ax0, ax1)), None) => push_span_run(&mut row, ax0, ax1, 1),
            (None, Some((bx0, bx1))) => push_span_run(&mut row, bx0, bx1, 1),
            (None, None) => {}
        }
        if !row.is_empty() {
            mask.set_row(y, row);
        }
    }
    selection_from_mask(mask, doc_w, doc_h, seed_color).expect("union of rects is non-empty")
}

fn combine_rect_subtract(
    existing: (usize, usize, usize, usize),
    incoming: (usize, usize, usize, usize),
    doc_w: u32,
    doc_h: u32,
    seed_color: Option<[u8; 4]>,
) -> Option<Selection> {
    let (ex0, ey0, ex1, ey1) = existing;
    let (ix0, iy0, ix1, iy1) = incoming;
    if ix0 <= ex0 && ix1 >= ex1 && iy0 <= ey0 && iy1 >= ey1 {
        return None;
    }
    let mut mask = RegionMask::new(doc_w as usize, doc_h as usize);
    let full = Span::new(ex0, ex1, 1);
    for y in ey0..ey1 {
        if y >= iy0 && y < iy1 {
            let mut row: Vec<Span> = Vec::new();
            if ex0 < ix0 {
                push_span_run(&mut row, ex0, ix0, 1);
            }
            if ix1 < ex1 {
                push_span_run(&mut row, ix1, ex1, 1);
            }
            if !row.is_empty() {
                mask.set_row(y, row);
            }
        } else {
            mask.set_row(y, vec![full]);
        }
    }
    selection_from_mask(mask, doc_w, doc_h, seed_color)
}

fn combine_rect_intersect(
    existing: (usize, usize, usize, usize),
    incoming: (usize, usize, usize, usize),
    doc_w: u32,
    doc_h: u32,
    seed_color: Option<[u8; 4]>,
) -> Option<Selection> {
    let x0 = existing.0.max(incoming.0);
    let y0 = existing.1.max(incoming.1);
    let x1 = existing.2.min(incoming.2);
    let y1 = existing.3.min(incoming.3);
    selection_from_rect_bounds(x0, y0, x1, y1, doc_w, doc_h, seed_color)
}

fn ellipse_row_span(
    cx: f64,
    cy: f64,
    rx: f64,
    ry: f64,
    y: usize,
    doc_w: u32,
) -> Option<(usize, usize)> {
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
    dx: f64,
    dy: f64,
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
            dx: x1 - x0,
            dy: y1 - y0,
        });
    }
    edges.sort_unstable_by_key(|e| e.y_start);
    edges
}

fn polygon_row_spans(
    edges: &[PolygonEdge],
    active: &[usize],
    y: usize,
    doc_w: u32,
    xs: &mut Vec<f64>,
    runs: &mut Vec<(usize, usize)>,
) {
    xs.clear();
    runs.clear();
    let py = y as f64 + 0.5;
    for &ei in active {
        let e = &edges[ei];
        let t = (py - e.y0) / e.dy;
        xs.push(e.x0 + t * e.dx);
    }
    xs.sort_unstable_by(f64::total_cmp);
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
                mask.set_row(y, vec![Span::new(a, b, 1)]);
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
        let mut xs: Vec<f64> = Vec::new();
        let mut runs: Vec<(usize, usize)> = Vec::new();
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
            polygon_row_spans(&edges, &active, y, doc_w, &mut xs, &mut runs);
            if !runs.is_empty() {
                let mut row = Vec::with_capacity(runs.len());
                for &(a, b) in &runs {
                    row.push(Span::new(a, b, 1));
                }
                mask.set_row(y, row);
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
        let w = doc_w as usize;
        let h = doc_h as usize;
        let mut mask = RegionMask::new(w, h);
        match existing {
            Selection::Rect(x, y, rw, rh) => {
                if *x <= 0
                    && *y <= 0
                    && x.saturating_add(*rw) >= doc_w as i32
                    && y.saturating_add(*rh) >= doc_h as i32
                {
                    return None;
                }
                let Some((x0, y0, x1, y1)) = rect_bounds(*x, *y, *rw, *rh, doc_w, doc_h) else {
                    return selection_from_mask(full_doc_mask(doc_w, doc_h), doc_w, doc_h, None);
                };
                let full_span = Span::new(0, w, 1);
                let left_span = (x0 > 0).then(|| Span::new(0, x0, 1));
                let right_span = (x1 < w).then(|| Span::new(x1, w, 1));
                for row in 0..h {
                    if row >= y0 && row < y1 {
                        let mut spans = Vec::with_capacity(
                            usize::from(left_span.is_some()) + usize::from(right_span.is_some()),
                        );
                        if let Some(span) = left_span {
                            spans.push(span);
                        }
                        if let Some(span) = right_span {
                            spans.push(span);
                        }
                        if !spans.is_empty() {
                            mask.set_row(row, spans);
                        }
                    } else {
                        mask.set_row(row, vec![full_span]);
                    }
                }
            }
            Selection::Region {
                width,
                height,
                mask: src,
                ..
            } => {
                if !src.matches_size(*width as usize, *height as usize) {
                    return selection_from_mask(full_doc_mask(doc_w, doc_h), doc_w, doc_h, None);
                }
                let full_span = Span::new(0, w, 1);
                let mut y = 0usize;
                for (sy, row) in src.iter_occupied_rows() {
                    if sy >= h {
                        break;
                    }
                    while y < sy {
                        mask.set_row(y, vec![full_span]);
                        y += 1;
                    }
                    let mut gaps: Vec<Span> = Vec::with_capacity(row.len() + 1);
                    row_gaps(row, 0, w, false, |a, b| {
                        gaps.push(Span::new(a, b, 1));
                    });
                    if !gaps.is_empty() {
                        mask.set_row(sy, gaps);
                    }
                    y = sy + 1;
                }
                while y < h {
                    mask.set_row(y, vec![full_span]);
                    y += 1;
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
        let incoming_rect = match &incoming {
            Selection::Rect(x, y, w, h) => Some((*x, *y, *w, *h)),
            Selection::Region { .. } => None,
        };
        let existing_rect = match existing {
            Some(Selection::Rect(x, y, w, h)) => Some((*x, *y, *w, *h)),
            _ => None,
        };
        match op {
            SelectionOp::Replace => {
                if region_matches_doc(&incoming, doc_w, doc_h) {
                    return Some(incoming);
                }
                if let Some((ix, iy, iw, ih)) = incoming_rect {
                    let (x0, y0, x1, y1) = rect_bounds(ix, iy, iw, ih, doc_w, doc_h)?;
                    return selection_from_rect_bounds(x0, y0, x1, y1, doc_w, doc_h, incoming_seed);
                }
                selection_to_mask_bbox(&incoming, doc_w, doc_h)?;
                let mask = selection_to_mask(&incoming, doc_w, doc_h);
                selection_from_mask(mask.into_owned(), doc_w, doc_h, incoming_seed)
            }
            SelectionOp::Add => {
                if existing.is_none() && region_matches_doc(&incoming, doc_w, doc_h) {
                    return Some(incoming);
                }
                let incoming_bbox = selection_to_mask_bbox(&incoming, doc_w, doc_h);
                if incoming_bbox.is_none() {
                    return existing
                        .filter(|sel| selection_clipped_bbox(sel, doc_w, doc_h).is_some())
                        .cloned();
                }
                if let Some((ix, iy, iw, ih)) = incoming_rect {
                    if existing.is_none() || existing_rect.is_some() {
                        let ib = rect_bounds(ix, iy, iw, ih, doc_w, doc_h)
                            .expect("incoming bbox present");
                        let eb = existing_rect
                            .and_then(|(ex, ey, ew, eh)| rect_bounds(ex, ey, ew, eh, doc_w, doc_h));
                        return Some(combine_rect_add(
                            eb,
                            ib,
                            doc_w,
                            doc_h,
                            existing_seed.or(incoming_seed),
                        ));
                    }
                }
                let Some(existing) = existing else {
                    let incoming_mask = selection_to_mask(&incoming, doc_w, doc_h);
                    return selection_from_mask(
                        incoming_mask.into_owned(),
                        doc_w,
                        doc_h,
                        incoming_seed,
                    );
                };
                let existing_mask_bbox = selection_to_mask_bbox(existing, doc_w, doc_h);
                let existing_mask = selection_to_mask(existing, doc_w, doc_h);
                let incoming_mask = selection_to_mask(&incoming, doc_w, doc_h);
                let out_mask = combine_masks_with_bboxes(
                    &existing_mask,
                    &incoming_mask,
                    SelectionOp::Add,
                    doc_w,
                    doc_h,
                    existing_mask_bbox,
                    incoming_bbox,
                );
                selection_from_mask(out_mask, doc_w, doc_h, existing_seed.or(incoming_seed))
            }
            SelectionOp::Subtract => {
                let existing = existing?;
                let existing_bbox = selection_clipped_bbox(existing, doc_w, doc_h)?;
                let Some(incoming_bbox) = selection_to_mask_bbox(&incoming, doc_w, doc_h) else {
                    return Some(existing.clone());
                };
                if !bboxes_overlap(existing_bbox, incoming_bbox) {
                    return Some(existing.clone());
                }
                if let (Some(er), Some(ir)) = (existing_rect, incoming_rect) {
                    let eb = rect_bounds(er.0, er.1, er.2, er.3, doc_w, doc_h)
                        .expect("existing bbox present");
                    let ib = rect_bounds(ir.0, ir.1, ir.2, ir.3, doc_w, doc_h)
                        .expect("incoming bbox present");
                    return combine_rect_subtract(eb, ib, doc_w, doc_h, existing_seed);
                }
                let existing_mask_bbox = selection_to_mask_bbox(existing, doc_w, doc_h);
                let existing_mask = selection_to_mask(existing, doc_w, doc_h);
                let incoming_mask = selection_to_mask(&incoming, doc_w, doc_h);
                let out_mask = combine_masks_with_bboxes(
                    &existing_mask,
                    &incoming_mask,
                    SelectionOp::Subtract,
                    doc_w,
                    doc_h,
                    existing_mask_bbox,
                    Some(incoming_bbox),
                );
                selection_from_mask(out_mask, doc_w, doc_h, existing_seed)
            }
            SelectionOp::Intersect => {
                let existing = existing?;
                let existing_bbox = selection_clipped_bbox(existing, doc_w, doc_h)?;
                let incoming_bbox = selection_to_mask_bbox(&incoming, doc_w, doc_h)?;
                if !bboxes_overlap(existing_bbox, incoming_bbox) {
                    return None;
                }
                if let (Some(er), Some(ir)) = (existing_rect, incoming_rect) {
                    let eb = rect_bounds(er.0, er.1, er.2, er.3, doc_w, doc_h)
                        .expect("existing bbox present");
                    let ib = rect_bounds(ir.0, ir.1, ir.2, ir.3, doc_w, doc_h)
                        .expect("incoming bbox present");
                    return combine_rect_intersect(
                        eb,
                        ib,
                        doc_w,
                        doc_h,
                        existing_seed.or(incoming_seed),
                    );
                }
                let existing_mask_bbox = selection_to_mask_bbox(existing, doc_w, doc_h);
                let existing_mask = selection_to_mask(existing, doc_w, doc_h);
                let incoming_mask = selection_to_mask(&incoming, doc_w, doc_h);
                let out_mask = combine_masks_with_bboxes(
                    &existing_mask,
                    &incoming_mask,
                    SelectionOp::Intersect,
                    doc_w,
                    doc_h,
                    existing_mask_bbox,
                    Some(incoming_bbox),
                );
                selection_from_mask(out_mask, doc_w, doc_h, existing_seed.or(incoming_seed))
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

fn bbox_outline((x, y, w, h): (i32, i32, i32, i32)) -> Vec<RegionOutlineSegment> {
    let (x0, y0, x1, y1) = (x, y, x + w, y + h);
    vec![
        (x0, y0, x1, y0),
        (x0, y1, x1, y1),
        (x0, y0, x0, y1),
        (x1, y0, x1, y1),
    ]
}

fn single_rect_outline(mask: &RegionMask) -> Option<Vec<RegionOutlineSegment>> {
    if mask.span_count == 0 || mask.span_count != mask.occupied_rows {
        return None;
    }
    let mut rect: Option<(usize, usize, usize, usize)> = None;
    for (y, row) in mask.iter_occupied_rows() {
        if row.len() != 1 {
            return None;
        }
        let span = row[0];
        match rect {
            None => rect = Some((span.start(), y, span.end(), y)),
            Some((x0, y0, x1, y1)) => {
                if span.start() != x0 || span.end() != x1 || y != y1 + 1 {
                    return None;
                }
                rect = Some((x0, y0, x1, y));
            }
        }
    }
    let (x0, y0, x1, y1) = rect?;
    Some(bbox_outline((
        x0 as i32,
        y0 as i32,
        (x1 - x0) as i32,
        (y1 - y0 + 1) as i32,
    )))
}

fn outline_segments_uncapped(mask: &RegionMask) -> Vec<RegionOutlineSegment> {
    let span_count = mask.span_count;
    let mut out = Vec::new();
    let mut bottom = Vec::with_capacity(span_count);
    let mut left = Vec::with_capacity(span_count);
    let mut right = Vec::with_capacity(span_count);
    for (y, row) in mask.iter_occupied_rows() {
        let next_row = mask.row(y + 1);
        let prev_row: &[Span] = if y > 0 { mask.row(y - 1) } else { &[] };
        let top_y = y as i32;
        let bottom_y = top_y + 1;
        let mut i = 0usize;
        while i < row.len() {
            let x0 = row[i].start();
            let mut x1 = row[i].end();
            i += 1;
            while i < row.len() && row[i].start() == x1 {
                x1 = row[i].end();
                i += 1;
            }
            row_gaps(prev_row, x0, x1, false, |a, b| {
                out.push((a as i32, top_y, b as i32, top_y));
            });
            row_gaps(next_row, x0, x1, false, |a, b| {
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
    if out.len() > 1024 && out.capacity() > out.len() {
        out.shrink_to_fit();
    }
    out
}

fn outline_for_mask(
    mask: &RegionMask,
    doc_w: u32,
    doc_h: u32,
    tight: (i32, i32, i32, i32),
) -> Vec<RegionOutlineSegment> {
    if !mask.matches_size(doc_w as usize, doc_h as usize) {
        return Vec::new();
    }
    if mask.span_count > MAX_OUTLINE_SPANS {
        return bbox_outline(tight);
    }
    single_rect_outline(mask).unwrap_or_else(|| outline_segments_uncapped(mask))
}

/// Visit only occupied runs inside the tight bbox, including holes. Keep the
/// original top/bottom/left/right segment order and merge across AA boundaries.
pub fn region_mask_outline_segments(
    mask: &RegionMask,
    rw: u32,
    rh: u32,
) -> Vec<RegionOutlineSegment> {
    if mask.size() != (rw as usize, rh as usize) {
        return Vec::new();
    }
    if mask.span_count > MAX_OUTLINE_SPANS {
        let Some(tight) = mask.tight_bbox() else {
            return Vec::new();
        };
        return bbox_outline(tight);
    }
    single_rect_outline(mask).unwrap_or_else(|| outline_segments_uncapped(mask))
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
        let mut pts = Vec::with_capacity(5);
        pts.push(start);
        pts.push(cur);
        while cur != start {
            let lo = adj.partition_point(|&(v, _)| v < cur);
            if lo == adj.len() || adj[lo].0 != cur {
                break;
            }
            let dir_x = (cur.0 - prev.0).signum();
            let dir_y = (cur.1 - prev.1).signum();
            let mut chosen: Option<(usize, (i32, i32))> = None;
            for &(v, si) in &adj[lo..] {
                if v != cur {
                    break;
                }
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
        loops.push(pts);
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

    fn region_from_dense(data: &[u8], width: usize, height: usize) -> Selection {
        Selection::Region {
            width: width as u32,
            height: height as u32,
            mask: RegionMask::from_dense(data, width, height).into(),
            tight_bbox: None,
            outline_segments: Default::default(),
            seed_color: None,
        }
    }

    #[test]
    fn t02_region_mask_nonzero_zero() {
        let mut mask = vec![0u8; 4];
        mask[3] = 1; // (1, 1)
        let region = region_from_dense(&mask, 2, 2);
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
        let region = region_from_dense(&mask, 3, 3);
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
        assert_eq!(mask.rows.iter().filter(|r| !r.is_empty()).count(), 2);
        assert_eq!(mask.occupied_rows, 2);
        assert_eq!(mask.span_count, 4);
        assert_eq!(mask.rows[999_998].len(), 2);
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
            Selection::Region { mask, .. } => mask
                .rows
                .iter()
                .flat_map(|row| row.iter())
                .map(|s| s.end() - s.start())
                .sum(),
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
        let bowtie =
            Selection::from_polygon(&[(1.0, 1.0), (6.0, 6.0), (6.0, 1.0), (1.0, 6.0)], 8, 8)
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

        let added = Selection::combine(
            Some(&a),
            Selection::Rect(2, 2, 3, 3),
            SelectionOp::Add,
            8,
            8,
        )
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

        assert!(Selection::combine(
            None,
            Selection::Rect(0, 0, 2, 2),
            SelectionOp::Intersect,
            8,
            8
        )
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
        assert!(two_loops
            .iter()
            .all(|l| l.first() == l.last() && l.len() == 5));
    }

    fn region_mask_value(sel: &Selection, x: usize, y: usize) -> u8 {
        match sel {
            Selection::Region { mask, .. } => mask.get(x, y),
            Selection::Rect(..) => panic!("expected region"),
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
        assert_eq!(selection_seed_color(&added), seed);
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
        assert_eq!(selection_seed_color(&subtracted), seed);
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
        assert_eq!(selection_seed_color(&intersected), seed);
        assert_eq!(region_mask_value(&intersected, 1, 1), 1);
        assert_eq!(region_mask_value(&intersected, 3, 1), 1);
        assert_eq!(region_mask_value(&intersected, 1, 2), 0);

        let incoming_seed = Some([10, 20, 30, 255]);
        let incoming = fringe_region(8, 8, incoming_seed);
        let replaced = Selection::combine(
            Some(&existing),
            incoming.clone(),
            SelectionOp::Replace,
            8,
            8,
        )
        .unwrap();
        assert_eq!(selection_seed_color(&replaced), incoming_seed);
        assert_eq!(region_mask_value(&replaced, 3, 1), 2);

        let from_rect = Selection::combine(
            Some(&Selection::Rect(0, 0, 2, 2)),
            incoming.clone(),
            SelectionOp::Add,
            8,
            8,
        )
        .unwrap();
        assert_eq!(selection_seed_color(&from_rect), incoming_seed);
        assert_eq!(region_mask_value(&from_rect, 3, 1), 2);

        let rect_sub = Selection::combine(
            Some(&existing),
            Selection::Rect(0, 0, 1, 1),
            SelectionOp::Subtract,
            8,
            8,
        )
        .unwrap();
        assert_eq!(selection_seed_color(&rect_sub), seed);

        let other = fringe_region(8, 8, Some([1, 2, 3, 255]));
        let intersected_two =
            Selection::combine(Some(&existing), other, SelectionOp::Intersect, 8, 8).unwrap();
        assert_eq!(selection_seed_color(&intersected_two), seed);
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
            spans(&combine_masks(
                &existing,
                &incoming,
                SelectionOp::Add,
                12,
                2
            )),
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
        assert_eq!(selection_seed_color(&inv), None);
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
        let span_count: usize = mask.rows.iter().map(Vec::len).sum();
        assert_eq!(span_count, mask.span_count);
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

        let poly = Selection::from_polygon(&[(1.5, 1.5), (5.5, 1.5), (5.5, 5.5), (1.5, 5.5)], 8, 8)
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
            } => Arc::as_ptr(mask) == mask_ptr && Arc::as_ptr(outline_segments) == outline_ptr,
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
        assert_eq!(selection_seed_color(&no_overlap_sub), seed);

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

    fn mask_dense(mask: &RegionMask) -> Vec<u8> {
        let (w, h) = mask.size();
        let mut out = vec![0u8; w * h];
        for y in 0..h {
            for (a, b, v) in mask.spans(y, 0, w) {
                for x in a..b {
                    out[y * w + x] = v;
                }
            }
        }
        out
    }

    fn selection_dense(sel: &Selection, doc_w: u32, doc_h: u32) -> Vec<u8> {
        let w = doc_w as usize;
        let h = doc_h as usize;
        let mut out = vec![0u8; w * h];
        match sel {
            Selection::Rect(x, y, rw, rh) => {
                if let Some((x0, y0, x1, y1)) = rect_bounds(*x, *y, *rw, *rh, doc_w, doc_h) {
                    for yy in y0..y1 {
                        for xx in x0..x1 {
                            out[yy * w + xx] = 1;
                        }
                    }
                }
            }
            Selection::Region {
                width,
                height,
                mask,
                ..
            } => {
                if mask.matches_size(*width as usize, *height as usize) {
                    let mw = *width as usize;
                    let mh = *height as usize;
                    for y in 0..mh.min(h) {
                        for (a, b, v) in mask.spans(y, 0, mw) {
                            for x in a..b.min(w) {
                                out[y * w + x] = v;
                            }
                        }
                    }
                }
            }
        }
        out
    }

    fn ref_combine_dense(a: &[u8], b: &[u8], op: SelectionOp) -> Vec<u8> {
        a.iter()
            .zip(b.iter())
            .map(|(&va, &vb)| match op {
                SelectionOp::Replace => vb,
                SelectionOp::Add => match (va, vb) {
                    (0, 0) => 0,
                    (0, v) | (v, 0) => v,
                    (x, y) => x.min(y),
                },
                SelectionOp::Subtract => {
                    if vb == 0 {
                        va
                    } else {
                        0
                    }
                }
                SelectionOp::Intersect => {
                    if va != 0 && vb != 0 {
                        va.min(vb)
                    } else {
                        0
                    }
                }
            })
            .collect()
    }

    fn ref_invert_dense(existing: Option<&Selection>, doc_w: u32, doc_h: u32) -> Vec<u8> {
        let w = doc_w as usize;
        let h = doc_h as usize;
        let mut out = vec![1u8; w * h];
        let Some(sel) = existing else {
            return out;
        };
        match sel {
            Selection::Rect(..) => {
                let dense = selection_dense(sel, doc_w, doc_h);
                for (o, v) in out.iter_mut().zip(dense) {
                    if v != 0 {
                        *o = 0;
                    }
                }
            }
            Selection::Region {
                width,
                height,
                mask,
                ..
            } => {
                if !mask.matches_size(*width as usize, *height as usize) {
                    return out;
                }
                for y in 0..h {
                    for (a, b, _) in mask.spans(y, 0, w) {
                        for x in a..b {
                            out[y * w + x] = 0;
                        }
                    }
                }
            }
        }
        out
    }

    fn assert_combine_matches_dense(
        existing: Option<&Selection>,
        incoming: &Selection,
        op: SelectionOp,
        doc_w: u32,
        doc_h: u32,
    ) {
        let a = existing
            .map(|s| selection_dense(s, doc_w, doc_h))
            .unwrap_or_else(|| vec![0; (doc_w * doc_h) as usize]);
        let b = selection_dense(incoming, doc_w, doc_h);
        let expected = ref_combine_dense(&a, &b, op);
        let existing_seed = existing.and_then(selection_seed_color);
        let incoming_seed = selection_seed_color(incoming);
        let expected_seed = match op {
            SelectionOp::Replace => incoming_seed,
            SelectionOp::Add => {
                if b.iter().all(|&v| v == 0) {
                    existing_seed
                } else {
                    existing_seed.or(incoming_seed)
                }
            }
            SelectionOp::Subtract => existing_seed,
            SelectionOp::Intersect => existing_seed.or(incoming_seed),
        };
        let result = Selection::combine(existing, incoming.clone(), op, doc_w, doc_h);
        let all_zero = expected.iter().all(|&v| v == 0);
        match result {
            None => assert!(
                all_zero,
                "combine returned None but expected non-empty for op {op:?}"
            ),
            Some(sel) => {
                assert!(
                    !all_zero,
                    "combine returned Some but expected empty for op {op:?}"
                );
                assert_eq!(
                    selection_dense(&sel, doc_w, doc_h),
                    expected,
                    "dense mismatch for op {op:?}"
                );
                assert_eq!(
                    selection_seed_color(&sel),
                    expected_seed,
                    "seed mismatch for op {op:?}"
                );
            }
        }
    }

    fn assert_invert_matches_dense(existing: Option<&Selection>, doc_w: u32, doc_h: u32) {
        let expected = ref_invert_dense(existing, doc_w, doc_h);
        let result = Selection::invert(existing, doc_w, doc_h);
        let all_zero = expected.iter().all(|&v| v == 0);
        match result {
            None => assert!(all_zero, "invert returned None but expected non-empty"),
            Some(sel) => {
                assert!(!all_zero, "invert returned Some but expected empty");
                assert_eq!(selection_dense(&sel, doc_w, doc_h), expected);
                assert_eq!(selection_seed_color(&sel), None);
                if let Selection::Region {
                    outline_segments, ..
                } = &sel
                {
                    assert_eq!(
                        outline_segments.as_slice(),
                        ref_outline_from_dense(&expected, doc_w as usize, doc_h as usize, 0)
                            .as_slice(),
                        "invert outline mismatch"
                    );
                }
            }
        }
    }

    fn assert_selection_matches_ref(
        got: Option<Selection>,
        expected: Option<Vec<u8>>,
        doc_w: u32,
        doc_h: u32,
        label: &str,
    ) {
        match (got, expected) {
            (None, None) => {}
            (None, Some(dense)) => assert!(
                dense.iter().all(|&v| v == 0),
                "{label}: got None but expected non-empty"
            ),
            (Some(sel), Some(dense)) => {
                assert!(
                    dense.iter().any(|&v| v != 0),
                    "{label}: got Some but expected empty"
                );
                assert_eq!(selection_dense(&sel, doc_w, doc_h), dense, "{label}");
            }
            (Some(_), None) => panic!("{label}: got Some but expected None"),
        }
    }

    #[test]
    fn region_mask_dense_table_matches_reference() {
        let (w, h) = (37usize, 23usize);
        let mut mask = RegionMask::new(w, h);
        let mut dense = vec![0u8; w * h];
        let mut seed = 0x1234_5678u32;
        let mut next = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed
        };
        for y in 0..h {
            let mut x = 0usize;
            while x < w {
                let r = next();
                x += (r % 5) as usize;
                if x >= w {
                    break;
                }
                let len = 1 + ((r >> 8) % 4) as usize;
                let end = (x + len).min(w);
                let value = if (r >> 16) & 1 == 0 { 1 } else { 2 };
                mask.insert(y, x, end, value);
                for xx in x..end {
                    dense[y * w + xx] = value;
                }
                x = end;
            }
        }
        assert_eq!(
            mask.span_count,
            mask.rows.iter().map(Vec::len).sum::<usize>()
        );
        assert_eq!(
            mask.occupied_rows,
            mask.rows.iter().filter(|r| !r.is_empty()).count()
        );
        assert!(!mask.is_empty());
        assert_eq!(mask.size(), (w, h));
        assert!(mask.matches_size(w, h));
        assert!(!mask.matches_size(w + 1, h));
        for y in 0..h {
            for x in 0..w {
                assert_eq!(mask.get(x, y), dense[y * w + x], "get({x},{y})");
            }
            assert_eq!(mask.get(0, y + h), 0);
        }
        for y in 0..h {
            for &(x0, x1) in &[(0usize, w), (3, 19), (0, 1), (w, w), (5, 5), (w - 2, w)] {
                let got: Vec<_> = mask.spans(y, x0, x1).collect();
                let mut expected = Vec::new();
                let mut x = 0usize;
                while x < w {
                    let v = dense[y * w + x];
                    if v == 0 {
                        x += 1;
                        continue;
                    }
                    let start = x;
                    while x < w && dense[y * w + x] == v {
                        x += 1;
                    }
                    if x > x0 && start < x1 {
                        expected.push((start.max(x0), x.min(x1), v));
                    }
                }
                assert_eq!(got, expected, "spans y={y} [{x0},{x1})");
            }
        }
        for y in 0..h {
            for core_only in [false, true] {
                for &(x0, x1) in &[(0usize, w), (3, 19), (0, 1), (5, 5)] {
                    let mut got = Vec::new();
                    mask.gaps(y, x0, x1, core_only, |a, b| got.push((a, b)));
                    let mut expected = Vec::new();
                    let mut x = x0;
                    while x < x1 {
                        let covered =
                            dense[y * w + x] != 0 && (!core_only || dense[y * w + x] == 1);
                        if covered {
                            x += 1;
                            continue;
                        }
                        let start = x;
                        while x < x1 {
                            let covered =
                                dense[y * w + x] != 0 && (!core_only || dense[y * w + x] == 1);
                            if covered {
                                break;
                            }
                            x += 1;
                        }
                        expected.push((start, x));
                    }
                    assert_eq!(
                        got, expected,
                        "gaps y={y} core_only={core_only} [{x0},{x1})"
                    );
                }
            }
        }
        let mut x0 = w;
        let mut y0 = h;
        let mut x1 = 0;
        let mut y1 = 0;
        for y in 0..h {
            for x in 0..w {
                if dense[y * w + x] != 0 {
                    x0 = x0.min(x);
                    x1 = x1.max(x + 1);
                    y0 = y0.min(y);
                    y1 = y1.max(y + 1);
                }
            }
        }
        assert_eq!(
            mask.tight_bbox(),
            Some((x0 as i32, y0 as i32, (x1 - x0) as i32, (y1 - y0) as i32))
        );
        assert_eq!(mask_dense(&mask), dense);
        let empty = RegionMask::new(5, 4);
        assert!(empty.is_empty());
        assert_eq!(empty.tight_bbox(), None);
        assert_eq!(empty.get(0, 0), 0);
        assert_eq!(empty.spans(0, 0, 5).count(), 0);
        let mut gaps = Vec::new();
        empty.gaps(0, 0, 5, false, |a, b| gaps.push((a, b)));
        assert_eq!(gaps, vec![(0, 5)]);
    }

    #[test]
    fn region_mask_insert_merges_and_packs_spans() {
        assert_eq!(std::mem::size_of::<Span>(), 12);
        let mut mask = RegionMask::new(16, 4);
        mask.insert(1, 8, 10, 1);
        mask.insert(1, 2, 4, 1);
        mask.insert(1, 4, 6, 1);
        mask.insert(1, 6, 8, 1);
        assert_eq!(mask.spans(1, 0, 16).collect::<Vec<_>>(), vec![(2, 10, 1)]);
        assert_eq!(mask.span_count, 1);
        mask.insert(1, 12, 14, 2);
        mask.insert(1, 10, 12, 2);
        assert_eq!(
            mask.spans(1, 0, 16).collect::<Vec<_>>(),
            vec![(2, 10, 1), (10, 14, 2)]
        );
        assert_eq!(mask.span_count, 2);
        mask.insert(1, 14, 15, 2);
        assert_eq!(
            mask.spans(1, 0, 16).collect::<Vec<_>>(),
            vec![(2, 10, 1), (10, 15, 2)]
        );
        mask.insert(1, 0, 2, 1);
        assert_eq!(
            mask.spans(1, 0, 16).collect::<Vec<_>>(),
            vec![(0, 10, 1), (10, 15, 2)]
        );
        assert_eq!(mask.occupied_rows, 1);
        let mut rows = RegionMask::new(8, 3);
        for y in 0..3 {
            rows.insert(y, 1, 4, 1);
        }
        for row in rows.rows.iter().take(3) {
            assert_eq!(row.capacity(), 1);
        }
        let mut big = RegionMask::new(1_000_000, 2);
        big.insert(1, 999_998, 1_000_000, 2);
        assert_eq!(big.get(999_999, 1), 2);
        assert_eq!(big.get(999_997, 1), 0);
        assert_eq!(big.tight_bbox(), Some((999_998, 1, 2, 1)));
    }

    #[test]
    fn selection_to_mask_borrows_doc_sized_region() {
        let region = fringe_region(8, 8, None);
        let mask_ptr = match &region {
            Selection::Region { mask, .. } => Arc::as_ptr(mask),
            _ => panic!("expected region"),
        };
        match selection_to_mask(&region, 8, 8) {
            Cow::Borrowed(mask) => assert_eq!(mask as *const RegionMask, mask_ptr),
            Cow::Owned(_) => panic!("expected borrowed mask"),
        }
        match selection_to_mask(&region, 6, 8) {
            Cow::Owned(mask) => {
                assert_eq!(mask.size(), (6, 8));
                assert_eq!(
                    mask.spans(1, 0, 6).collect::<Vec<_>>(),
                    vec![(1, 3, 1), (3, 4, 2)]
                );
                assert_eq!(
                    mask.spans(2, 0, 6).collect::<Vec<_>>(),
                    vec![(1, 2, 1), (2, 4, 2)]
                );
            }
            Cow::Borrowed(_) => panic!("expected owned mask"),
        }
        let mismatched = Selection::Region {
            width: 8,
            height: 8,
            mask: Arc::new(RegionMask::new(4, 4)),
            tight_bbox: None,
            outline_segments: Arc::new(Vec::new()),
            seed_color: None,
        };
        match selection_to_mask(&mismatched, 8, 8) {
            Cow::Owned(mask) => assert!(mask.is_empty()),
            Cow::Borrowed(_) => panic!("expected owned empty mask"),
        }
        match selection_to_mask(&Selection::Rect(2, 1, 3, 2), 8, 8) {
            Cow::Owned(mask) => {
                assert_eq!(mask.size(), (8, 8));
                assert_eq!(mask.spans(1, 0, 8).collect::<Vec<_>>(), vec![(2, 5, 1)]);
                assert_eq!(mask.spans(2, 0, 8).collect::<Vec<_>>(), vec![(2, 5, 1)]);
                assert!(mask.spans(0, 0, 8).next().is_none());
                assert!(mask.spans(3, 0, 8).next().is_none());
            }
            Cow::Borrowed(_) => panic!("expected owned mask"),
        }
    }

    #[test]
    fn selection_clipped_bbox_uses_cached_tight_bbox_and_empty_guard() {
        let region = fringe_region(8, 8, None);
        assert_eq!(selection_clipped_bbox(&region, 8, 8), Some((1, 1, 3, 2)));
        assert_eq!(selection_clipped_bbox(&region, 2, 8), Some((1, 1, 1, 2)));
        let empty_with_stale = Selection::Region {
            width: 8,
            height: 8,
            mask: Arc::new(RegionMask::new(8, 8)),
            tight_bbox: Some((0, 0, 4, 4)),
            outline_segments: Arc::new(Vec::new()),
            seed_color: None,
        };
        assert_eq!(selection_clipped_bbox(&empty_with_stale, 8, 8), None);
        assert!(Selection::combine(
            Some(&empty_with_stale),
            Selection::Rect(0, 0, 2, 2),
            SelectionOp::Subtract,
            8,
            8
        )
        .is_none());
        let mut mask = RegionMask::new(8, 8);
        mask.insert(2, 2, 6, 1);
        let region = Selection::Region {
            width: 8,
            height: 8,
            mask: Arc::new(mask),
            tight_bbox: Some((2, 2, 4, 1)),
            outline_segments: Arc::new(Vec::new()),
            seed_color: None,
        };
        assert_eq!(selection_clipped_bbox(&region, 4, 8), Some((2, 2, 2, 1)));
    }

    #[test]
    fn rect_combine_fast_paths_match_dense_reference() {
        let doc_w = 9u32;
        let doc_h = 7u32;
        let rects = [
            Selection::Rect(0, 0, 9, 7),
            Selection::Rect(0, 0, 4, 3),
            Selection::Rect(2, 1, 5, 4),
            Selection::Rect(4, 3, 5, 4),
            Selection::Rect(4, 0, 5, 3),
            Selection::Rect(0, 3, 4, 4),
            Selection::Rect(-2, -1, 4, 3),
            Selection::Rect(7, 5, 5, 5),
            Selection::Rect(9, 0, 2, 2),
            Selection::Rect(0, 7, 2, 2),
            Selection::Rect(3, 2, 0, 3),
            Selection::Rect(3, 2, 3, 0),
            Selection::Rect(3, 2, -2, 3),
            Selection::Rect(1, 1, 1, 1),
            Selection::Rect(8, 6, 1, 1),
            Selection::Rect(-5, -5, 20, 20),
            Selection::Rect(2, 2, 1, 5),
            Selection::Rect(2, 2, 5, 1),
        ];
        for existing in &rects {
            for incoming in &rects {
                for op in [
                    SelectionOp::Replace,
                    SelectionOp::Add,
                    SelectionOp::Subtract,
                    SelectionOp::Intersect,
                ] {
                    assert_combine_matches_dense(Some(existing), incoming, op, doc_w, doc_h);
                }
            }
        }
        for incoming in &rects {
            for op in [
                SelectionOp::Replace,
                SelectionOp::Add,
                SelectionOp::Subtract,
                SelectionOp::Intersect,
            ] {
                assert_combine_matches_dense(None, incoming, op, doc_w, doc_h);
            }
        }
    }

    #[test]
    fn region_combine_and_invert_match_dense_reference() {
        let doc_w = 17u32;
        let doc_h = 11u32;
        let (w, h) = (doc_w as usize, doc_h as usize);
        let make_region = |seed: u32, width: u32, height: u32| -> Selection {
            let mut mask = RegionMask::new(width as usize, height as usize);
            let mut s = seed;
            for y in 0..height as usize {
                let mut x = 0usize;
                while x < width as usize {
                    s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                    x += (s % 4) as usize;
                    if x >= width as usize {
                        break;
                    }
                    let len = 1 + ((s >> 8) % 3) as usize;
                    let end = (x + len).min(width as usize);
                    let value = if (s >> 16) & 1 == 0 { 1 } else { 2 };
                    mask.insert(y, x, end, value);
                    x = end;
                }
            }
            let seed_color = Some([seed as u8, 7, 8, 255]);
            selection_from_mask(mask, doc_w, doc_h, seed_color).unwrap_or(Selection::Region {
                width: doc_w,
                height: doc_h,
                mask: Arc::new(RegionMask::new(w, h)),
                tight_bbox: None,
                outline_segments: Arc::new(Vec::new()),
                seed_color,
            })
        };
        let r1 = make_region(11, doc_w, doc_h);
        let r2 = make_region(29, doc_w, doc_h);
        let r3 = make_region(53, doc_w, doc_h);
        let empty_region = Selection::Region {
            width: doc_w,
            height: doc_h,
            mask: Arc::new(RegionMask::new(w, h)),
            tight_bbox: None,
            outline_segments: Arc::new(Vec::new()),
            seed_color: Some([9, 9, 9, 255]),
        };
        let mismatched = Selection::Region {
            width: doc_w + 2,
            height: doc_h,
            mask: Arc::new(RegionMask::new(w, h)),
            tight_bbox: None,
            outline_segments: Arc::new(Vec::new()),
            seed_color: Some([1, 2, 3, 255]),
        };
        let small_region = {
            let mut mask = RegionMask::new(5, 4);
            mask.insert(1, 1, 4, 1);
            mask.insert(2, 2, 3, 2);
            Selection::Region {
                width: 5,
                height: 4,
                mask: Arc::new(mask),
                tight_bbox: None,
                outline_segments: Arc::new(Vec::new()),
                seed_color: Some([4, 5, 6, 255]),
            }
        };
        let rects = [
            Selection::Rect(0, 0, 17, 11),
            Selection::Rect(3, 2, 8, 6),
            Selection::Rect(-2, -2, 6, 5),
            Selection::Rect(12, 7, 9, 9),
            Selection::Rect(5, 5, 0, 4),
        ];
        let mut existing_options: Vec<Option<Selection>> = vec![
            None,
            Some(empty_region.clone()),
            Some(mismatched.clone()),
            Some(small_region.clone()),
        ];
        existing_options.push(Some(r1.clone()));
        existing_options.push(Some(r2.clone()));
        for rect in &rects {
            existing_options.push(Some(rect.clone()));
        }
        let mut incoming_options: Vec<Selection> = vec![
            r1.clone(),
            r2.clone(),
            r3.clone(),
            empty_region.clone(),
            mismatched.clone(),
            small_region.clone(),
        ];
        incoming_options.extend(rects.iter().cloned());
        for existing in &existing_options {
            for incoming in &incoming_options {
                for op in [
                    SelectionOp::Replace,
                    SelectionOp::Add,
                    SelectionOp::Subtract,
                    SelectionOp::Intersect,
                ] {
                    assert_combine_matches_dense(existing.as_ref(), incoming, op, doc_w, doc_h);
                }
            }
        }
        for existing in &existing_options {
            assert_invert_matches_dense(existing.as_ref(), doc_w, doc_h);
        }
        assert!(Selection::combine(Some(&r1), r2.clone(), SelectionOp::Add, 0, 5).is_none());
        assert!(Selection::invert(Some(&r1), 0, 5).is_none());
        assert!(Selection::invert(None, 0, 5).is_none());
    }

    #[test]
    fn cross_cluster_regions_short_circuit_like_clipped_masks() {
        let doc_w = 4u32;
        let doc_h = 4u32;
        let mut cross_mask = RegionMask::new(6, 6);
        cross_mask.insert(0, 4, 5, 1);
        cross_mask.insert(4, 0, 1, 1);
        let cross = Selection::Region {
            width: 6,
            height: 6,
            mask: Arc::new(cross_mask),
            tight_bbox: Some((0, 0, 5, 5)),
            outline_segments: Arc::new(Vec::new()),
            seed_color: Some([1, 2, 3, 255]),
        };
        assert_eq!(selection_to_mask_bbox(&cross, doc_w, doc_h), None);
        let existing_rect = Selection::Rect(0, 0, 1, 1);
        let added = Selection::combine(
            Some(&existing_rect),
            cross.clone(),
            SelectionOp::Add,
            doc_w,
            doc_h,
        )
        .unwrap();
        assert!(matches!(added, Selection::Rect(0, 0, 1, 1)));
        assert!(Selection::combine(None, cross.clone(), SelectionOp::Add, doc_w, doc_h).is_none());
        let cross_ptr = match &cross {
            Selection::Region { mask, .. } => Arc::as_ptr(mask),
            _ => panic!("expected region"),
        };
        let added_same =
            Selection::combine(Some(&cross), cross.clone(), SelectionOp::Add, doc_w, doc_h)
                .unwrap();
        match &added_same {
            Selection::Region { mask, .. } => assert_eq!(Arc::as_ptr(mask), cross_ptr),
            _ => panic!("expected region"),
        }
        let sub_rect = Selection::combine(
            Some(&existing_rect),
            cross.clone(),
            SelectionOp::Subtract,
            doc_w,
            doc_h,
        )
        .unwrap();
        assert!(matches!(sub_rect, Selection::Rect(0, 0, 1, 1)));
        let sub_same = Selection::combine(
            Some(&cross),
            cross.clone(),
            SelectionOp::Subtract,
            doc_w,
            doc_h,
        )
        .unwrap();
        match &sub_same {
            Selection::Region { mask, .. } => assert_eq!(Arc::as_ptr(mask), cross_ptr),
            _ => panic!("expected region"),
        }
        assert!(Selection::combine(
            Some(&existing_rect),
            cross.clone(),
            SelectionOp::Intersect,
            doc_w,
            doc_h
        )
        .is_none());
        assert!(Selection::combine(
            Some(&cross),
            existing_rect.clone(),
            SelectionOp::Intersect,
            doc_w,
            doc_h
        )
        .is_none());
        assert!(Selection::combine(
            Some(&cross),
            existing_rect.clone(),
            SelectionOp::Subtract,
            doc_w,
            doc_h
        )
        .is_none());
        assert!(Selection::combine(
            Some(&existing_rect),
            cross.clone(),
            SelectionOp::Replace,
            doc_w,
            doc_h
        )
        .is_none());

        let mut mixed_mask = RegionMask::new(6, 6);
        mixed_mask.insert(0, 4, 5, 1);
        mixed_mask.insert(2, 1, 2, 1);
        mixed_mask.insert(4, 0, 1, 1);
        let mixed = Selection::Region {
            width: 6,
            height: 6,
            mask: Arc::new(mixed_mask),
            tight_bbox: Some((0, 0, 5, 5)),
            outline_segments: Arc::new(Vec::new()),
            seed_color: None,
        };
        assert_eq!(
            selection_to_mask_bbox(&mixed, doc_w, doc_h),
            Some((1, 2, 1, 1))
        );
        let sub_mixed = Selection::combine(
            Some(&existing_rect),
            mixed.clone(),
            SelectionOp::Subtract,
            doc_w,
            doc_h,
        )
        .unwrap();
        assert!(matches!(sub_mixed, Selection::Rect(0, 0, 1, 1)));
        let added_mixed = Selection::combine(
            Some(&existing_rect),
            mixed.clone(),
            SelectionOp::Add,
            doc_w,
            doc_h,
        )
        .unwrap();
        assert_eq!(selection_dense(&added_mixed, doc_w, doc_h)[2 * 4 + 1], 1);
        assert_eq!(selection_dense(&added_mixed, doc_w, doc_h)[0], 1);
        assert!(Selection::combine(
            Some(&existing_rect),
            mixed.clone(),
            SelectionOp::Intersect,
            doc_w,
            doc_h
        )
        .is_none());
    }

    #[test]
    fn combine_outline_matches_reference() {
        let doc_w = 17u32;
        let doc_h = 11u32;
        let (w, h) = (doc_w as usize, doc_h as usize);
        let make_region = |seed: u32| -> Selection {
            let mut mask = RegionMask::new(w, h);
            let mut s = seed;
            for y in 0..h {
                let mut x = 0usize;
                while x < w {
                    s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                    x += (s % 4) as usize;
                    if x >= w {
                        break;
                    }
                    let len = 1 + ((s >> 8) % 3) as usize;
                    let end = (x + len).min(w);
                    let value = if (s >> 16) & 1 == 0 { 1 } else { 2 };
                    mask.insert(y, x, end, value);
                    x = end;
                }
            }
            selection_from_mask(mask, doc_w, doc_h, Some([seed as u8, 7, 8, 255])).unwrap()
        };
        let r1 = make_region(11);
        let r2 = make_region(29);
        let rects = [
            Selection::Rect(0, 0, 17, 11),
            Selection::Rect(3, 2, 8, 6),
            Selection::Rect(-2, -2, 6, 5),
            Selection::Rect(12, 7, 9, 9),
        ];
        let mut existing_options = vec![r1.clone(), r2.clone()];
        existing_options.extend(rects.iter().cloned());
        let mut incoming_options = vec![r1.clone(), r2.clone()];
        incoming_options.extend(rects.iter().cloned());
        for existing in &existing_options {
            for incoming in &incoming_options {
                for op in [
                    SelectionOp::Replace,
                    SelectionOp::Add,
                    SelectionOp::Subtract,
                    SelectionOp::Intersect,
                ] {
                    let a = selection_dense(existing, doc_w, doc_h);
                    let b = selection_dense(incoming, doc_w, doc_h);
                    let expected = ref_combine_dense(&a, &b, op);
                    let result =
                        Selection::combine(Some(existing), incoming.clone(), op, doc_w, doc_h);
                    if let Some(Selection::Region {
                        outline_segments, ..
                    }) = result
                    {
                        assert_eq!(
                            outline_segments.as_slice(),
                            ref_outline_from_dense(&expected, w, h, 0).as_slice(),
                            "combine outline mismatch op {op:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn span_run_algebra_matches_tuple_reference() {
        let mut seed = 0x2468_ace1u32;
        let mut next = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed
        };
        for case in 0..40 {
            let mut make_runs = || -> Vec<(usize, usize, u8)> {
                let mut runs = Vec::new();
                let mut x = 0usize;
                let n = (next() % 8) as usize;
                for _ in 0..n {
                    x += (next() % 3) as usize;
                    let len = 1 + (next() % 4) as usize;
                    let value = if next() & 1 == 0 { 1 } else { 2 };
                    runs.push((x, x + len, value));
                    x += len;
                }
                runs
            };
            let a = make_runs();
            let b = make_runs();
            let a_spans: Vec<Span> = a.iter().map(|&(s, e, v)| Span::new(s, e, v)).collect();
            let b_spans: Vec<Span> = b.iter().map(|&(s, e, v)| Span::new(s, e, v)).collect();
            let (x0, x1) = (0usize, 512usize);
            let mut out = Vec::new();
            union_span_runs(&a_spans, &b_spans, x0, x1, &mut out);
            let got: Vec<_> = out
                .iter()
                .map(|s| (s.start(), s.end(), s.value()))
                .collect();
            assert_eq!(got, union_valued_runs(&a, &b), "union case {case}");
            intersect_span_runs(&a_spans, &b_spans, x0, x1, &mut out);
            let got: Vec<_> = out
                .iter()
                .map(|s| (s.start(), s.end(), s.value()))
                .collect();
            assert_eq!(got, intersect_valued_runs(&a, &b), "intersect case {case}");
            subtract_span_runs(&a_spans, &b_spans, x0, x1, &mut out);
            let got: Vec<_> = out
                .iter()
                .map(|s| (s.start(), s.end(), s.value()))
                .collect();
            assert_eq!(got, subtract_valued_runs(&a, &b), "subtract case {case}");
        }
    }

    fn ref_row_gaps(
        row: &[(usize, usize)],
        x0: usize,
        x1: usize,
        mut visit: impl FnMut(usize, usize),
    ) {
        let first = row.partition_point(|&(_, end)| end <= x0);
        let mut x = x0;
        for &(start, end) in &row[first..] {
            if start >= x1 {
                break;
            }
            let a = start.max(x0);
            let b = end.min(x1);
            if x < a {
                visit(x, a);
            }
            x = b;
        }
        if x < x1 {
            visit(x, x1);
        }
    }

    fn ref_outline_from_dense(
        dense: &[u8],
        w: usize,
        h: usize,
        span_count: usize,
    ) -> Vec<RegionOutlineSegment> {
        if span_count > MAX_OUTLINE_SPANS {
            let mut x0 = w;
            let mut x1 = 0;
            let mut y0 = h;
            let mut y1 = 0;
            let mut any = false;
            for y in 0..h {
                for x in 0..w {
                    if dense[y * w + x] != 0 {
                        any = true;
                        x0 = x0.min(x);
                        x1 = x1.max(x + 1);
                        y0 = y0.min(y);
                        y1 = y1.max(y + 1);
                    }
                }
            }
            if !any {
                return Vec::new();
            }
            let (x0, y0, x1, y1) = (x0 as i32, y0 as i32, x1 as i32, y1 as i32);
            return vec![
                (x0, y0, x1, y0),
                (x0, y1, x1, y1),
                (x0, y0, x0, y1),
                (x1, y0, x1, y1),
            ];
        }
        let mut rows: Vec<Vec<(usize, usize)>> = vec![Vec::new(); h];
        for y in 0..h {
            let mut x = 0;
            while x < w {
                if dense[y * w + x] == 0 {
                    x += 1;
                    continue;
                }
                let start = x;
                while x < w && dense[y * w + x] != 0 {
                    x += 1;
                }
                rows[y].push((start, x));
            }
        }
        let mut out = Vec::new();
        let mut bottom = Vec::new();
        let mut left = Vec::new();
        let mut right = Vec::new();
        for y in 0..h {
            let row = &rows[y];
            if row.is_empty() {
                continue;
            }
            let next_row: &[(usize, usize)] = if y + 1 < h { &rows[y + 1] } else { &[] };
            let prev_row: &[(usize, usize)] = if y > 0 { &rows[y - 1] } else { &[] };
            for &(x0, x1) in row {
                let top_y = y as i32;
                let bottom_y = top_y + 1;
                ref_row_gaps(prev_row, x0, x1, |a, b| {
                    out.push((a as i32, top_y, b as i32, top_y));
                });
                ref_row_gaps(next_row, x0, x1, |a, b| {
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

    fn ref_chain_outline_loops(segments: &[RegionOutlineSegment]) -> Vec<Vec<(i32, i32)>> {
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

    #[test]
    fn outline_segments_match_reference_on_fragmented_masks() {
        let mut seed = 0xdead_beefu32;
        let mut next = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed
        };
        for case in 0..24 {
            let w = 5 + (case % 9);
            let h = 4 + (case % 7);
            let mut mask = RegionMask::new(w, h);
            let mut dense = vec![0u8; w * h];
            for y in 0..h {
                let mut x = 0usize;
                while x < w {
                    let r = next();
                    x += (r % 3) as usize;
                    if x >= w {
                        break;
                    }
                    let len = 1 + ((r >> 8) % 3) as usize;
                    let end = (x + len).min(w);
                    let value = if (r >> 16) & 1 == 0 { 1 } else { 2 };
                    mask.insert(y, x, end, value);
                    for xx in x..end {
                        dense[y * w + xx] = value;
                    }
                    x = end;
                }
            }
            let span_count = mask.span_count;
            let expected = ref_outline_from_dense(&dense, w, h, span_count);
            let got = region_mask_outline_segments(&mask, w as u32, h as u32);
            assert_eq!(got, expected, "outline mismatch case {case}");
            let loops = chain_outline_loops(&got);
            let ref_loops = ref_chain_outline_loops(&expected);
            assert_eq!(loops, ref_loops, "loops mismatch case {case}");
        }
        let (cw, ch) = (64usize, 32usize);
        let mut checker = RegionMask::new(cw, ch);
        let mut dense = vec![0u8; cw * ch];
        for y in 0..ch {
            for x in (y % 2..cw).step_by(2) {
                checker.insert(y, x, x + 1, 1);
                dense[y * cw + x] = 1;
            }
        }
        assert_eq!(checker.span_count, 1024);
        assert_eq!(
            region_mask_outline_segments(&checker, cw as u32, ch as u32),
            ref_outline_from_dense(&dense, cw, ch, checker.span_count)
        );
        let (fw, fh) = (512usize, 300usize);
        let mut frag = RegionMask::new(fw, fh);
        for y in 0..fh {
            for x in (0..fw).step_by(2) {
                frag.insert(y, x, x + 1, 1);
            }
        }
        assert!(frag.span_count > MAX_OUTLINE_SPANS);
        let segs = region_mask_outline_segments(&frag, fw as u32, fh as u32);
        assert_eq!(
            segs,
            vec![
                (0, 0, 511, 0),
                (0, 300, 511, 300),
                (0, 0, 0, 300),
                (511, 0, 511, 300)
            ]
        );
        let mut rect_mask = RegionMask::new(9, 7);
        for y in 2..6 {
            rect_mask.insert(y, 3, 8, 1);
        }
        let mut rect_dense = vec![0u8; 9 * 7];
        for y in 2..6 {
            for x in 3..8 {
                rect_dense[y * 9 + x] = 1;
            }
        }
        assert_eq!(
            region_mask_outline_segments(&rect_mask, 9, 7),
            ref_outline_from_dense(&rect_dense, 9, 7, rect_mask.span_count)
        );
        assert!(region_mask_outline_segments(&rect_mask, 8, 7).is_empty());
    }

    #[test]
    fn chain_outline_loops_matches_reference_on_random_segments() {
        let mut seed = 0x1357_9bdfu32;
        let mut next = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed
        };
        for case in 0..20 {
            let mut segments = Vec::new();
            let n = 4 + (next() % 30) as usize;
            for _ in 0..n {
                let x = (next() % 8) as i32;
                let y = (next() % 8) as i32;
                if next() & 1 == 0 {
                    let len = 1 + (next() % 3) as i32;
                    segments.push((x, y, x + len, y));
                } else {
                    let len = 1 + (next() % 3) as i32;
                    segments.push((x, y, x, y + len));
                }
            }
            assert_eq!(
                chain_outline_loops(&segments),
                ref_chain_outline_loops(&segments),
                "random segments case {case}"
            );
        }
        let segs = vec![
            (0, 0, 2, 0),
            (2, 0, 2, 2),
            (2, 2, 0, 2),
            (0, 2, 0, 0),
            (0, 0, 0, 2),
            (0, 0, 2, 0),
        ];
        assert_eq!(chain_outline_loops(&segs), ref_chain_outline_loops(&segs));
        let open = vec![(0, 0, 1, 0), (1, 0, 1, 1)];
        assert_eq!(chain_outline_loops(&open), ref_chain_outline_loops(&open));
    }

    fn ref_ellipse_row_span(
        cx: f64,
        cy: f64,
        rx: f64,
        ry: f64,
        y: usize,
        doc_w: u32,
    ) -> Option<(usize, usize)> {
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

    fn ref_from_ellipse(
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
        doc_w: u32,
        doc_h: u32,
    ) -> Option<Vec<u8>> {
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
        let mut dense = vec![0u8; (doc_w * doc_h) as usize];
        for y in y_start..y_end {
            if let Some((a, b)) = ref_ellipse_row_span(cx, cy, rx, ry, y, doc_w) {
                for x in a..b {
                    dense[y * doc_w as usize + x] = 1;
                }
            }
        }
        Some(dense)
    }

    fn ref_polygon_dense(points: &[(f64, f64)], doc_w: u32, doc_h: u32) -> Option<Vec<u8>> {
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
        struct RefEdge {
            y_start: i64,
            y_end: i64,
            x0: f64,
            y0: f64,
            x1: f64,
            y1: f64,
        }
        let n = points.len();
        let mut edges = Vec::with_capacity(n);
        for i in 0..n {
            let (x0, y0) = points[i];
            let (x1, y1) = points[(i + 1) % n];
            if y0 == y1 {
                continue;
            }
            let (y_low, y_high) = if y0 < y1 { (y0, y1) } else { (y1, y0) };
            let ys = (y_low - 0.5).ceil() as i64;
            let ye = (y_high - 0.5).ceil() as i64;
            if ye <= ys {
                continue;
            }
            edges.push(RefEdge {
                y_start: ys,
                y_end: ye,
                x0,
                y0,
                x1,
                y1,
            });
        }
        edges.sort_unstable_by_key(|e| e.y_start);
        let mut dense = vec![0u8; (doc_w * doc_h) as usize];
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
            let py = y as f64 + 0.5;
            let mut xs = Vec::with_capacity(active.len());
            for &ei in &active {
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
            for (a, b) in runs {
                for x in a..b {
                    dense[y * doc_w as usize + x] = 1;
                }
            }
        }
        Some(dense)
    }

    #[test]
    fn polygon_and_ellipse_match_reference() {
        let polygons: Vec<Vec<(f64, f64)>> = vec![
            vec![(1.0, 1.0), (6.0, 1.0), (3.5, 6.0)],
            vec![(1.0, 1.0), (6.0, 6.0), (6.0, 1.0), (1.0, 6.0)],
            vec![(-4.0, -4.0), (12.0, -4.0), (4.0, 12.0)],
            vec![(1.5, 1.5), (5.5, 1.5), (5.5, 5.5), (1.5, 5.5)],
            vec![(0.0, 0.0), (8.0, 0.0), (8.0, 8.0), (0.0, 8.0)],
            vec![(2.0, 0.5), (7.0, 3.0), (4.0, 7.5), (0.5, 5.0), (3.0, 2.0)],
        ];
        for (i, points) in polygons.iter().enumerate() {
            let expected = ref_polygon_dense(points, 8, 8);
            let got = Selection::from_polygon(points, 8, 8);
            assert_selection_matches_ref(got, expected, 8, 8, &format!("polygon {i}"));
        }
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
        let expected = ref_polygon_dense(&points, 8, 8);
        let got = Selection::from_polygon(&points, 8, 8);
        assert_selection_matches_ref(got, expected, 8, 8, "polygon many points");
        assert!(
            Selection::from_polygon(&[(0.0, 0.0), (f64::NAN, 1.0), (1.0, 1.0)], 8, 8).is_none()
        );
        assert!(Selection::from_polygon(&[(0.0, 0.0), (1.0, 1.0)], 8, 8).is_none());
        assert!(Selection::from_polygon(&[(0.0, 0.0), (1.0, 1.0), (2.0, 2.0)], 0, 8).is_none());

        let ellipses = [
            (2.0, 2.0, 10.0, 8.0),
            (0.0, 0.0, 0.2, 4.0),
            (-4.0, -4.0, 4.0, 4.0),
            (0.5, 0.5, 7.5, 7.5),
            (1.0, 1.0, 7.0, 7.0),
            (3.0, 3.0, 3.0, 3.0),
            (2.0, 2.0, 2.0, 2.0),
        ];
        for &(x0, y0, x1, y1) in &ellipses {
            let expected = ref_from_ellipse(x0, y0, x1, y1, 16, 16);
            let got = Selection::from_ellipse(x0, y0, x1, y1, 16, 16);
            assert_selection_matches_ref(
                got,
                expected,
                16,
                16,
                &format!("ellipse {x0},{y0},{x1},{y1}"),
            );
        }
        for &(x0, y0, x1, y1) in &[
            (f64::NAN, 0.0, 4.0, 4.0),
            (0.0, f64::NAN, 4.0, 4.0),
            (0.0, 0.0, 1.0e9, 4.0),
            (0.0, 0.0, 11.0, f64::INFINITY),
        ] {
            let expected = ref_from_ellipse(x0, y0, x1, y1, 8, 8);
            let got = Selection::from_ellipse(x0, y0, x1, y1, 8, 8);
            assert_selection_matches_ref(
                got,
                expected,
                8,
                8,
                &format!("ellipse edge {x0},{y0},{x1},{y1}"),
            );
        }
    }

    fn bench_mask(width: usize, height: usize, spans_per_row: usize) -> RegionMask {
        let mut mask = RegionMask::new(width, height);
        let step = (width / spans_per_row).max(2);
        let span_len = (step / 2).max(1);
        for y in 0..height {
            for k in 0..spans_per_row {
                let start = k * step;
                let end = (start + span_len).min(width);
                if start < end {
                    mask.insert(y, start, end, 1);
                }
            }
        }
        mask
    }

    fn bench_checkerboard(width: usize, height: usize) -> RegionMask {
        let mut mask = RegionMask::new(width, height);
        for y in 0..height {
            for x in (y % 2..width).step_by(2) {
                mask.insert(y, x, x + 1, 1);
            }
        }
        mask
    }

    fn bench_print_mem(label: &str) {
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if line.starts_with("VmHWM:") || line.starts_with("VmRSS:") {
                    println!("BENCH mem[{label}] {line}");
                }
            }
        }
    }

    fn bench_report<T>(label: &str, f: impl FnOnce() -> T) -> T {
        let start = std::time::Instant::now();
        let out = f();
        println!(
            "BENCH {label}: {:.3} ms",
            start.elapsed().as_secs_f64() * 1000.0
        );
        out
    }

    #[test]
    #[ignore]
    fn bench_selection_operations() {
        use std::hint::black_box;
        const W: usize = 4096;
        const H: usize = 4096;
        println!(
            "BENCH sizes: Span={} RegionMask={} Selection={} Segment={}",
            std::mem::size_of::<Span>(),
            std::mem::size_of::<RegionMask>(),
            std::mem::size_of::<Selection>(),
            std::mem::size_of::<RegionOutlineSegment>(),
        );
        let mask = bench_report("build_fragmented_4096_12spans", || bench_mask(W, H, 12));
        let span_count: usize = (0..H).map(|y| mask.spans(y, 0, W).count()).sum();
        let occupied: usize = (0..H)
            .filter(|&y| mask.spans(y, 0, W).next().is_some())
            .count();
        println!(
            "BENCH fragmented: spans={span_count} occupied_rows={occupied} span_bytes={}",
            span_count * std::mem::size_of::<Span>()
        );
        bench_print_mem("after_build");

        let mut checksum = 0usize;
        bench_report("mask_get_16m", || {
            for y in 0..H {
                for x in 0..W {
                    checksum += mask.get(x, y) as usize;
                }
            }
        });
        black_box(checksum);

        let spans_sum = bench_report("mask_spans_all_rows", || {
            let mut n = 0usize;
            for y in 0..H {
                for (a, b, v) in mask.spans(y, 0, W) {
                    n += b - a + v as usize;
                }
            }
            n
        });
        black_box(spans_sum);

        let gaps_sum = bench_report("mask_gaps_all_rows", || {
            let mut n = 0usize;
            for y in 0..H {
                mask.gaps(y, 0, W, false, |a, b| n += b - a);
            }
            n
        });
        black_box(gaps_sum);

        let existing = bench_report("setup_region_12spans", || {
            selection_from_mask(bench_mask(W, H, 12), W as u32, H as u32, None).unwrap()
        });
        let rect = Selection::Rect(1000, 500, 2000, 3000);
        let add_out = bench_report("combine_add_region_rect", || {
            Selection::combine(
                Some(&existing),
                rect.clone(),
                SelectionOp::Add,
                W as u32,
                H as u32,
            )
        });
        black_box(add_out);
        let sub_out = bench_report("combine_subtract_region_rect", || {
            Selection::combine(
                Some(&existing),
                rect.clone(),
                SelectionOp::Subtract,
                W as u32,
                H as u32,
            )
        });
        black_box(sub_out);
        let int_out = bench_report("combine_intersect_region_rect", || {
            Selection::combine(
                Some(&existing),
                rect.clone(),
                SelectionOp::Intersect,
                W as u32,
                H as u32,
            )
        });
        black_box(int_out);

        let incoming_region =
            selection_from_mask(bench_mask(W, H, 12), W as u32, H as u32, None).unwrap();
        let add_rr = bench_report("combine_add_region_region", || {
            Selection::combine(
                Some(&existing),
                incoming_region.clone(),
                SelectionOp::Add,
                W as u32,
                H as u32,
            )
        });
        black_box(add_rr);
        let sub_rr = bench_report("combine_subtract_region_region", || {
            Selection::combine(
                Some(&existing),
                incoming_region.clone(),
                SelectionOp::Subtract,
                W as u32,
                H as u32,
            )
        });
        black_box(sub_rr);
        let int_rr = bench_report("combine_intersect_region_region", || {
            Selection::combine(
                Some(&existing),
                incoming_region.clone(),
                SelectionOp::Intersect,
                W as u32,
                H as u32,
            )
        });
        black_box(int_rr);

        let add_rect_rect = bench_report("combine_add_rect_rect", || {
            Selection::combine(
                Some(&Selection::Rect(100, 200, 3000, 2500)),
                Selection::Rect(1500, 1200, 2200, 2600),
                SelectionOp::Add,
                W as u32,
                H as u32,
            )
        });
        black_box(add_rect_rect);

        let inv_region = bench_report("invert_region_12spans", || {
            Selection::invert(Some(&existing), W as u32, H as u32)
        });
        black_box(inv_region);
        let inv_rect = bench_report("invert_rect", || {
            Selection::invert(
                Some(&Selection::Rect(100, 200, 3000, 2500)),
                W as u32,
                H as u32,
            )
        });
        black_box(inv_rect);

        let outline_mask = bench_mask(W, H, 12);
        let segments = bench_report("outline_fragmented_49152_spans", || {
            region_mask_outline_segments(&outline_mask, W as u32, H as u32)
        });
        println!("BENCH outline_fragmented segments={}", segments.len());
        let loops = bench_report("chain_outline_loops_fragmented", || {
            chain_outline_loops(&segments)
        });
        println!("BENCH chain_outline_loops loops={}", loops.len());
        let cap_mask = bench_mask(W, H, 64);
        let cap_segments = bench_report("outline_cap_262144_spans", || {
            region_mask_outline_segments(&cap_mask, W as u32, H as u32)
        });
        println!("BENCH outline_cap segments={}", cap_segments.len());

        let points: Vec<(f64, f64)> = {
            let corners = [
                (100.0, 100.0),
                (3996.0, 100.0),
                (3996.0, 3996.0),
                (100.0, 3996.0),
            ];
            let mut pts = Vec::with_capacity(4096);
            for i in 0..4 {
                let (x0, y0) = corners[i];
                let (x1, y1) = corners[(i + 1) % 4];
                for step in 0..1024 {
                    let t = step as f64 / 1024.0;
                    pts.push((x0 + (x1 - x0) * t, y0 + (y1 - y0) * t));
                }
            }
            pts
        };
        let polygon = bench_report("polygon_4096_points", || {
            Selection::from_polygon(&points, W as u32, H as u32)
        });
        black_box(polygon);

        const CW: usize = 256;
        const CH: usize = 128;
        let checker = bench_report("build_checkerboard_256x128", || bench_checkerboard(CW, CH));
        let checker_spans: usize = (0..CH).map(|y| checker.spans(y, 0, CW).count()).sum();
        println!("BENCH checkerboard: spans={checker_spans}");
        let checker_sel = bench_report("setup_checkerboard_region", || {
            selection_from_mask(bench_checkerboard(CW, CH), CW as u32, CH as u32, None).unwrap()
        });
        let checker_rect = Selection::Rect(40, 20, 150, 90);
        let c_add = bench_report("combine_add_checkerboard_rect", || {
            Selection::combine(
                Some(&checker_sel),
                checker_rect.clone(),
                SelectionOp::Add,
                CW as u32,
                CH as u32,
            )
        });
        black_box(c_add);
        let c_sub = bench_report("combine_subtract_checkerboard_rect", || {
            Selection::combine(
                Some(&checker_sel),
                checker_rect.clone(),
                SelectionOp::Subtract,
                CW as u32,
                CH as u32,
            )
        });
        black_box(c_sub);
        let c_int = bench_report("combine_intersect_checkerboard_rect", || {
            Selection::combine(
                Some(&checker_sel),
                checker_rect.clone(),
                SelectionOp::Intersect,
                CW as u32,
                CH as u32,
            )
        });
        black_box(c_int);
        let c_inv = bench_report("invert_checkerboard", || {
            Selection::invert(Some(&checker_sel), CW as u32, CH as u32)
        });
        black_box(c_inv);
        let checker_outline_mask = bench_checkerboard(CW, CH);
        let checker_segments = bench_report("outline_checkerboard_32768_spans", || {
            region_mask_outline_segments(&checker_outline_mask, CW as u32, CH as u32)
        });
        println!(
            "BENCH outline_checkerboard segments={}",
            checker_segments.len()
        );
        let checker_loops = bench_report("chain_outline_loops_checkerboard", || {
            chain_outline_loops(&checker_segments)
        });
        println!(
            "BENCH chain_outline_loops_checkerboard loops={}",
            checker_loops.len()
        );
        black_box(checker_loops);
        black_box(checker);
        bench_print_mem("end");
    }
}
