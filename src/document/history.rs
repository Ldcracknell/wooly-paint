use super::{
    pixels::{LayerPixels, SIDE, TILE_BYTES},
    Document,
};
use crate::tools::{union_dirty, DirtyRect};
use std::collections::VecDeque;

/// Per-document limits. Always keep the newest edit, even if it alone exceeds the budget.
const MAX_UNDO_ENTRIES: usize = 64;
const MAX_HISTORY_BYTES: usize = 256 * 1024 * 1024;

/// XOR is its own inverse: undo and redo share the same bytes, including for
/// semi-transparent pixels. Store only runs of non-zero differences.
struct Run {
    start: u16,
    len: u16,
    xor: [u8; 4],
}

enum Delta {
    Runs(Box<[Run]>),
    Raw(Box<[u8]>),
}

impl Delta {
    fn between(a: &[u8; TILE_BYTES], b: &[u8; TILE_BYTES]) -> Self {
        let mut runs: Vec<Run> = Vec::new();
        for (i, (a, b)) in a
            .as_chunks::<4>()
            .0
            .iter()
            .zip(b.as_chunks::<4>().0)
            .enumerate()
        {
            if a == b {
                continue;
            }
            let xor = (u32::from_ne_bytes(*a) ^ u32::from_ne_bytes(*b)).to_ne_bytes();
            if let Some(last) = runs.last_mut() {
                if last.start + last.len == i as u16 && last.xor == xor {
                    last.len += 1;
                    continue;
                }
            }
            runs.push(Run {
                start: i as u16,
                len: 1,
                xor,
            });
            if runs.len() * size_of::<Run>() >= TILE_BYTES {
                break;
            }
        }
        if runs.len() * size_of::<Run>() >= TILE_BYTES {
            Self::Raw(a.iter().zip(b).map(|(x, y)| x ^ y).collect())
        } else {
            Self::Runs(runs.into_boxed_slice())
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Self::Runs(runs) => std::mem::size_of_val(&**runs),
            Self::Raw(bytes) => bytes.len(),
        }
    }

    fn apply(&self, tile: &mut [u8; TILE_BYTES]) {
        match self {
            Self::Raw(bytes) => {
                for (dst, xor) in tile.iter_mut().zip(bytes.iter()) {
                    *dst ^= xor;
                }
            }
            Self::Runs(runs) => {
                let pixels = tile.as_chunks_mut::<4>().0;
                for run in runs.iter() {
                    let start = run.start as usize;
                    let xor = u32::from_ne_bytes(run.xor);
                    for p in &mut pixels[start..start + run.len as usize] {
                        *p = (u32::from_ne_bytes(*p) ^ xor).to_ne_bytes();
                    }
                }
            }
        }
    }
}

enum LayerUndoEntry {
    Full {
        layer_index: usize,
        pixels: LayerPixels,
    },
    Rect {
        layer_index: usize,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        pixels: Vec<u8>,
    },
    Tiles {
        layer_index: usize,
        bounds: DirtyRect,
        // A top-left anchored paste expansion can change the tile row stride.
        // Keep the original document coordinates rather than a linear index.
        tiles: Vec<(u32, u32, Delta)>,
    },
}

impl LayerUndoEntry {
    fn bytes(&self) -> usize {
        match self {
            Self::Full { pixels, .. } => pixels.len(),
            Self::Rect { pixels, .. } => pixels.capacity(),
            Self::Tiles { tiles, .. } => {
                tiles.capacity() * size_of::<(u32, u32, Delta)>()
                    + tiles
                        .iter()
                        .map(|(_, _, delta)| delta.bytes())
                        .sum::<usize>()
            }
        }
    }

    fn layer_index(&self) -> usize {
        match self {
            Self::Full { layer_index, .. }
            | Self::Rect { layer_index, .. }
            | Self::Tiles { layer_index, .. } => *layer_index,
        }
    }

    fn layer_index_mut(&mut self) -> &mut usize {
        match self {
            Self::Full { layer_index, .. }
            | Self::Rect { layer_index, .. }
            | Self::Tiles { layer_index, .. } => layer_index,
        }
    }
}

pub struct History {
    undo: VecDeque<LayerUndoEntry>,
    redo: Vec<LayerUndoEntry>,
    // Undo/redo swap equal-sized pixel data. Only a new edit changes the total.
    retained_bytes: usize,
    byte_limit: usize,
}

#[allow(dead_code)]
impl History {
    pub fn new() -> Self {
        Self {
            undo: VecDeque::new(),
            redo: Vec::new(),
            retained_bytes: 0,
            byte_limit: MAX_HISTORY_BYTES,
        }
    }

    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.retained_bytes = 0;
    }

    fn push_undo(&mut self, entry: LayerUndoEntry) {
        for discarded in self.redo.drain(..) {
            self.retained_bytes -= discarded.bytes();
        }
        let bytes = entry.bytes();
        while self.undo.len() >= MAX_UNDO_ENTRIES || self.retained_bytes + bytes > self.byte_limit {
            let Some(oldest) = self.undo.pop_front() else {
                break;
            };
            self.retained_bytes -= oldest.bytes();
        }
        self.retained_bytes += bytes;
        self.undo.push_back(entry);
    }

    pub fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    /// Discard only the far end of either chain. Keeping a gap in an XOR
    /// history would make every subsequent restore across that gap incorrect.
    pub fn evict_oldest(&mut self) -> usize {
        let entry = self.undo.pop_front().or_else(|| {
            if self.redo.is_empty() {
                None
            } else {
                Some(self.redo.remove(0))
            }
        });
        let bytes = entry.map_or(0, |e| e.bytes());
        self.retained_bytes -= bytes;
        bytes
    }

    /// `before` is the layer pixel buffer before the edit; call after the edit is applied.
    pub fn commit_change(&mut self, layer_index: usize, before: LayerPixels) {
        self.push_undo(LayerUndoEntry::Full {
            layer_index,
            pixels: before,
        });
    }

    /// `before` is a tight row-major `w * h * 4` premultiplied buffer for document rect `(x,y,w,h)`.
    pub fn commit_rect_change(
        &mut self,
        layer_index: usize,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        before: Vec<u8>,
    ) {
        if w <= 0 || h <= 0 || before.is_empty() {
            return;
        }
        self.push_undo(LayerUndoEntry::Rect {
            layer_index,
            x,
            y,
            w,
            h,
            pixels: before,
        });
    }

    pub fn commit_pixels(
        &mut self,
        layer_index: usize,
        before: &LayerPixels,
        after: &mut LayerPixels,
    ) -> Option<DirtyRect> {
        let mut tiles = Vec::new();
        let mut bounds = None;
        for i in 0..after.tile_count() {
            if before.same_tile(after, i) {
                continue;
            }
            if before.tile(i) == after.tile(i) {
                after.share_tile(before, i);
                continue;
            }
            let rect = after.tile_bounds(i);
            bounds = union_dirty(bounds, Some(rect));
            tiles.push((
                rect.0 as u32,
                rect.1 as u32,
                Delta::between(before.tile(i), after.tile(i)),
            ));
            after.compact(i);
        }
        let bounds = bounds?;
        self.push_undo(LayerUndoEntry::Tiles {
            layer_index,
            tiles,
            bounds,
        });
        Some(bounds)
    }

    /// Keep layer indices valid after `Document::move_layer(from, to)`.
    pub fn remap_layer_move(&mut self, from: usize, to: usize) {
        if from == to {
            return;
        }
        let remap = |idx: &mut usize| {
            *idx = if *idx == from {
                to
            } else if from < *idx && to >= *idx {
                *idx - 1
            } else if from > *idx && to <= *idx {
                *idx + 1
            } else {
                *idx
            };
        };
        for entry in &mut self.undo {
            remap(entry.layer_index_mut());
        }
        for entry in &mut self.redo {
            remap(entry.layer_index_mut());
        }
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo(&mut self, doc: &mut Document) -> bool {
        self.restore(doc, false).is_some()
    }

    pub fn redo(&mut self, doc: &mut Document) -> bool {
        self.restore(doc, true).is_some()
    }

    pub fn restore(&mut self, doc: &mut Document, redo: bool) -> Option<(usize, DirtyRect)> {
        let mut entry = if redo {
            self.redo.pop()
        } else {
            self.undo.pop_back()
        }?;
        let idx = entry.layer_index();
        let Some(layer) = doc.layers.get_mut(idx) else {
            self.retained_bytes -= entry.bytes();
            return None;
        };
        let bounds = match &entry {
            LayerUndoEntry::Tiles { bounds, .. } => *bounds,
            LayerUndoEntry::Rect { x, y, w, h, .. } => (*x, *y, *w, *h),
            LayerUndoEntry::Full { .. } => (0, 0, layer.width as i32, layer.height as i32),
        };
        apply_swap(layer, &mut entry);
        if redo {
            self.undo.push_back(entry);
        } else {
            self.redo.push(entry);
        }
        Some((idx, bounds))
    }
}

fn apply_swap(layer: &mut crate::document::Layer, entry: &mut LayerUndoEntry) {
    match entry {
        LayerUndoEntry::Full { pixels, .. } => {
            std::mem::swap(&mut layer.pixels, pixels);
        }
        LayerUndoEntry::Rect {
            x, y, w, h, pixels, ..
        } => swap_rect_pixels(layer, *x, *y, *w, *h, pixels),
        LayerUndoEntry::Tiles { tiles, .. } => {
            let cols = (layer.width as usize).div_ceil(SIDE);
            for &(x, y, ref delta) in tiles.iter() {
                let i = y as usize / SIDE * cols + x as usize / SIDE;
                delta.apply(layer.pixels.tile_mut(i));
                layer.pixels.compact(i);
            }
        }
    }
}

fn swap_rect_pixels(
    layer: &mut crate::document::Layer,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    pixels: &mut [u8],
) {
    if w <= 0 || h <= 0 || pixels.len() < (w * h * 4) as usize {
        return;
    }
    let lw = layer.width as i32;
    let lh = layer.height as i32;
    let col_start = (-x).max(0);
    let col_end = (lw - x).min(w);
    let row_start = (-y).max(0);
    let row_end = (lh - y).min(h);
    if col_end <= col_start || row_end <= row_start {
        return;
    }
    let span_bytes = ((col_end - col_start) * 4) as usize;
    for row in row_start..row_end {
        let sy = (y + row) as u32;
        let sx = (x + col_start) as u32;
        let li = ((sy * lw as u32 + sx) * 4) as usize;
        let pi = ((row * w + col_start) * 4) as usize;
        layer.pixels.edit(li..li + span_bytes, |at, span| {
            let src = pi + (at - li);
            span.swap_with_slice(&mut pixels[src..src + span.len()]);
        });
    }
}

impl Default for History {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Document;

    #[test]
    fn tile_delta_is_reversible_and_never_larger_than_raw_pixel_data() {
        let original = [255; TILE_BYTES];
        let mut noisy = original;
        for (i, px) in noisy.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *px = (i as u32).to_ne_bytes();
        }
        for (edited, expected) in [(noisy, TILE_BYTES), ([0; TILE_BYTES], size_of::<Run>())] {
            let delta = Delta::between(&original, &edited);
            assert_eq!(delta.bytes(), expected);
            let mut pixels = edited;
            delta.apply(&mut pixels);
            assert!(pixels == original);
            delta.apply(&mut pixels);
            assert!(pixels == edited);
        }
    }

    #[test]
    fn history_survives_top_left_canvas_expansion_across_tile_columns() {
        let mut doc = Document::new(65, 100);
        let mut history = History::new();
        let before = doc.layers[0].pixels.clone();
        let i = doc.layers[0].idx(64, 99);
        doc.layers[0].pixels[i] = 13;
        history.commit_pixels(0, &before, &mut doc.layers[0].pixels);
        doc.resize_canvas(200, 150);
        assert!(history.undo(&mut doc));
        assert_eq!(doc.layers[0].pixel_premul(64, 99), [255; 4]);
        assert_eq!(doc.layers[0].pixel_premul(65, 99), [0; 4]);
        assert!(history.redo(&mut doc));
        assert_eq!(doc.layers[0].pixel_premul(64, 99)[0], 13);
    }

    #[test]
    fn tile_undo_redo_round_trip() {
        let mut doc = Document::new(128, 128);
        let orig = doc.layers[0].pixels.clone();
        doc.layers[0].pixels[0..4].copy_from_slice(&[10, 20, 30, 255]);
        let edited = doc.layers[0].pixels.clone();

        let mut history = History::new();
        assert_eq!(
            history.commit_pixels(0, &orig, &mut doc.layers[0].pixels),
            Some((0, 0, 64, 64))
        );
        assert!(history.retained_bytes() < 256);
        assert!(history.undo(&mut doc));
        assert_eq!(doc.layers[0].pixels, orig);
        assert!(history.redo(&mut doc));
        assert_eq!(doc.layers[0].pixels, edited);
    }

    #[test]
    fn remap_layer_move_keeps_undo_targeting_same_layer() {
        let mut doc = Document::new(8, 8);
        doc.add_layer();
        let orig_top = doc.layers[1].pixels.clone();
        doc.layers[1].pixels[0..4].copy_from_slice(&[50, 60, 70, 255]);
        let mut history = History::new();
        history.commit_change(1, orig_top.clone());

        doc.move_layer(1, 0);
        history.remap_layer_move(1, 0);

        assert!(history.undo(&mut doc));
        assert_eq!(doc.layers[0].pixels, orig_top);
        assert_eq!(doc.layers[1].pixels[0..4], [255, 255, 255, 255]);
    }

    #[test]
    fn t18_full_commit_undo_redo_swap() {
        let mut doc = Document::new(4, 4);
        let mut history = History::new();
        let initial = doc.layers[0].pixels.clone();
        doc.layers[0].pixels[0..4].copy_from_slice(&[1, 2, 3, 255]);
        let edited = doc.layers[0].pixels.clone();

        history.commit_change(0, initial.clone());
        assert!(history.can_undo());
        assert!(!history.can_redo());

        assert!(history.undo(&mut doc));
        assert!(!history.can_undo());
        assert!(history.can_redo());
        assert_eq!(doc.layers[0].pixels, initial);

        assert!(history.redo(&mut doc));
        assert!(history.can_undo());
        assert!(!history.can_redo());
        assert_eq!(doc.layers[0].pixels, edited);
    }

    #[test]
    fn t18_rect_commit_clipping_and_invalid_ignored() {
        let mut doc = Document::new(4, 4);
        let mut history = History::new();

        history.commit_rect_change(0, 0, 0, 0, 4, vec![1; 16]);
        history.commit_rect_change(0, 0, 0, 4, -1, vec![1; 16]);
        history.commit_rect_change(0, 0, 0, 2, 2, vec![]);
        assert!(!history.can_undo());

        let orig = doc.layers[0].pixels.clone();
        // Rect (-1, -1, 3, 3) covers (0..2, 0..2) inside the 4x4 layer
        let before = vec![255u8; 3 * 3 * 4];
        doc.layers[0].pixels[0..4].copy_from_slice(&[9, 8, 7, 255]);
        let edited = doc.layers[0].pixels.clone();
        history.commit_rect_change(0, -1, -1, 3, 3, before);
        assert!(history.undo(&mut doc));
        assert_eq!(doc.layers[0].pixels, orig);
        assert!(history.redo(&mut doc));
        assert_eq!(doc.layers[0].pixels, edited);
    }

    #[test]
    fn t18_max_undo_entries_eviction() {
        let mut doc = Document::new(2, 2);
        let mut history = History::new();
        for i in 0..(MAX_UNDO_ENTRIES + 5) {
            let before = doc.layers[0].pixels.clone();
            doc.layers[0].pixels[0] = i as u8;
            history.commit_change(0, before);
        }
        assert_eq!(history.undo.len(), MAX_UNDO_ENTRIES);
        let mut count = 0;
        while history.undo(&mut doc) {
            count += 1;
        }
        assert_eq!(count, MAX_UNDO_ENTRIES);
        // Entries pushed for i=5..68 are kept; the snapshot before i=5 holds pixels[0] == 4
        assert_eq!(doc.layers[0].pixels[0], 4);
    }

    #[test]
    fn t18_new_commit_clears_redo_and_clear_empties_both() {
        let mut doc = Document::new(2, 2);
        let mut history = History::new();
        history.commit_change(0, doc.layers[0].pixels.clone());
        assert!(history.undo(&mut doc));
        assert!(history.can_redo());

        history.commit_change(0, doc.layers[0].pixels.clone());
        assert!(history.can_undo());
        assert!(!history.can_redo());

        assert!(history.undo(&mut doc));
        assert!(history.can_redo());
        history.clear();
        assert!(!history.can_undo());
        assert!(!history.can_redo());
    }

    #[test]
    fn byte_budget_evicts_oldest_and_accounts_for_redo_branches() {
        let mut history = History::new();
        let mut doc = Document::new(2, 2);
        history.byte_limit = 32;
        for value in 1..=3 {
            history.commit_change(0, doc.layers[0].pixels.clone());
            doc.layers[0].pixels[0] = value;
        }
        assert_eq!(history.retained_bytes(), 32);
        assert!(history.undo(&mut doc));
        assert!(history.undo(&mut doc));
        assert!(!history.can_undo());
        assert_eq!(doc.layers[0].pixels[0], 1);
        assert!(history.redo(&mut doc));
        assert_eq!(history.retained_bytes(), 32);
        history.commit_rect_change(0, 0, 0, 1, 1, vec![0; 4]);
        assert!(!history.can_redo());
        assert_eq!(history.retained_bytes(), 20);

        // A single large tile must remain undoable even under a very small budget.
        let before = doc.layers[0].pixels.clone();
        doc.layers[0].pixels[0] = 4;
        history.commit_pixels(0, &before, &mut doc.layers[0].pixels);
        assert_eq!(history.undo.len(), 1);
        assert!(history.retained_bytes() > history.byte_limit);
        assert!(history.undo(&mut doc));
        assert!(history.redo(&mut doc));
        history.commit_change(0, doc.layers[0].pixels.clone());
        assert_eq!(history.retained_bytes(), 16);
        history.clear();
        assert_eq!(history.retained_bytes(), 0);
    }

    #[test]
    fn t18_invalid_layer_index_returns_false() {
        let mut doc = Document::new(2, 2);
        let mut history = History::new();
        history.commit_change(5, LayerPixels::new(2, 2));
        assert!(!history.undo(&mut doc));
        assert_eq!(history.retained_bytes(), 0);
        doc.add_layer();
        history.commit_change(1, doc.layers[1].pixels.clone());
        assert!(history.undo(&mut doc));
        doc.remove_layer(1);
        assert!(!history.redo(&mut doc));
        assert_eq!(history.retained_bytes(), 0);
    }
}
