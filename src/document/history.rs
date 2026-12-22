use super::{
    pixels::{LayerPixels, SIDE, TILE_BYTES},
    BlendMode, Document, Layer,
};
use crate::tools::{union_dirty, DirtyRect};
use std::collections::{HashSet, VecDeque};
use std::sync::OnceLock;

/// Per-document limits. Always keep the newest edit, even if it alone exceeds the budget.
const MAX_UNDO_ENTRIES: usize = 64;
const MAX_HISTORY_BYTES: usize = 256 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct LayerMetaSnapshot {
    pub name: Option<String>,
    pub opacity: f32,
    pub visible: bool,
    pub blend: BlendMode,
    pub alpha_lock: bool,
    pub locked: bool,
}

impl LayerMetaSnapshot {
    pub fn from_layer(layer: &Layer) -> Self {
        Self {
            name: Some(layer.name.clone()),
            opacity: layer.opacity,
            visible: layer.visible,
            blend: layer.blend,
            alpha_lock: layer.alpha_lock,
            locked: layer.locked,
        }
    }

    /// Snapshot for toggles that cannot change the name; saves a String clone and history bytes.
    pub fn from_layer_props(layer: &Layer) -> Self {
        Self {
            name: None,
            opacity: layer.opacity,
            visible: layer.visible,
            blend: layer.blend,
            alpha_lock: layer.alpha_lock,
            locked: layer.locked,
        }
    }

    pub fn from_layer_with_name(layer: &Layer, name: String) -> Self {
        Self {
            name: Some(name),
            opacity: layer.opacity,
            visible: layer.visible,
            blend: layer.blend,
            alpha_lock: layer.alpha_lock,
            locked: layer.locked,
        }
    }

    pub fn matches(&self, layer: &Layer) -> bool {
        self.name.as_ref().is_none_or(|name| name == &layer.name)
            && self.opacity == layer.opacity
            && self.visible == layer.visible
            && self.blend == layer.blend
            && self.alpha_lock == layer.alpha_lock
            && self.locked == layer.locked
    }

    pub fn swap_with(&mut self, layer: &mut Layer) {
        if let Some(name) = self.name.as_mut() {
            std::mem::swap(name, &mut layer.name);
        }
        std::mem::swap(&mut self.opacity, &mut layer.opacity);
        std::mem::swap(&mut self.visible, &mut layer.visible);
        std::mem::swap(&mut self.blend, &mut layer.blend);
        std::mem::swap(&mut self.alpha_lock, &mut layer.alpha_lock);
        std::mem::swap(&mut self.locked, &mut layer.locked);
    }

    fn bytes(&self) -> usize {
        self.name.as_ref().map_or(0, |name| name.capacity())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryRestore {
    Pixels { layer: usize, bounds: DirtyRect },
    LayerProperties(usize),
    StackChanged,
    GeometryChanged,
}

/// XOR is its own inverse: undo and redo share the same bytes, including for
/// semi-transparent pixels. Store only runs of non-zero differences.
#[derive(Clone, Copy)]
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
    #[cfg(test)]
    fn between(a: &[u8; TILE_BYTES], b: &[u8; TILE_BYTES]) -> Self {
        let mut scratch = Vec::new();
        Self::between_with_scratch(a, b, &mut scratch)
            .unwrap_or_else(|| Self::Runs(Vec::new().into_boxed_slice()))
    }

    /// Returns `None` when the tiles are byte-identical, so callers can skip the separate
    /// full-tile equality compare. Dense tiles fall back to a raw XOR early to avoid growing
    /// the run buffer on every noisy tile.
    fn between_with_scratch(
        a: &[u8; TILE_BYTES],
        b: &[u8; TILE_BYTES],
        runs: &mut Vec<Run>,
    ) -> Option<Self> {
        runs.clear();
        let mut changed = 0usize;
        for (i, (a_px, b_px)) in a
            .as_chunks::<4>()
            .0
            .iter()
            .zip(b.as_chunks::<4>().0)
            .enumerate()
        {
            if a_px == b_px {
                continue;
            }
            changed += 1;
            let xor = (u32::from_ne_bytes(*a_px) ^ u32::from_ne_bytes(*b_px)).to_ne_bytes();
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
            if runs.len() * size_of::<Run>() >= TILE_BYTES
                || (i == 255 && changed >= 240 && runs.len() >= 240)
            {
                return Some(Self::raw_between(a, b));
            }
        }
        if runs.is_empty() {
            None
        } else {
            Some(Self::Runs(runs.as_slice().into()))
        }
    }

    fn raw_between(a: &[u8; TILE_BYTES], b: &[u8; TILE_BYTES]) -> Self {
        Self::Raw(a.iter().zip(b).map(|(x, y)| x ^ y).collect())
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

const TILE_KIND_CLEAR: u32 = 0;
const TILE_KIND_WHITE: u32 = 1;
const TILE_KIND_NORMAL: u32 = 2;
const KIND_SHIFT: u32 = 30;
const COORD_MASK: u32 = (1 << KIND_SHIFT) - 1;

fn white_static_ptr() -> usize {
    static WHITE_PTR: OnceLock<usize> = OnceLock::new();
    *WHITE_PTR.get_or_init(|| {
        let mut probe = LayerPixels::new(SIDE as u32, SIDE as u32);
        probe.fill_color([255; 4]);
        probe.tile(0).as_ptr() as usize
    })
}

fn tile_kind(pixels: &LayerPixels, index: usize) -> u32 {
    if pixels.is_clear(index) {
        TILE_KIND_CLEAR
    } else if pixels.tile(index).as_ptr() as usize == white_static_ptr() {
        TILE_KIND_WHITE
    } else {
        TILE_KIND_NORMAL
    }
}

enum LayerUndoEntry {
    Full {
        layer_index: usize,
        pixels: LayerPixels,
        bounds: Option<DirtyRect>,
    },
    #[cfg(test)]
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
        // High bits of x/y carry the post-edit / pre-edit tile kind so restore can
        // skip compacting full tiles that are already normalized.
        tiles: Vec<(u32, u32, Delta)>,
    },
}

impl LayerUndoEntry {
    fn bytes(&self) -> usize {
        match self {
            Self::Full { pixels, .. } => pixels.heap_bytes(),
            #[cfg(test)]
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
            Self::Full { layer_index, .. } => *layer_index,
            #[cfg(test)]
            Self::Rect { layer_index, .. } => *layer_index,
            Self::Tiles { layer_index, .. } => *layer_index,
        }
    }

    #[cfg(test)]
    fn layer_index_mut(&mut self) -> &mut usize {
        match self {
            Self::Full { layer_index, .. }
            | Self::Tiles { layer_index, .. } => layer_index,
            #[cfg(test)]
            Self::Rect { layer_index, .. } => layer_index,
        }
    }
}

enum HistoryEntry {
    Pixels(LayerUndoEntry),
    LayerMeta {
        layer_index: usize,
        meta: LayerMetaSnapshot,
    },
    LayerAdded {
        index: usize,
        prev_active: usize,
    },
    LayerRemoved {
        index: usize,
        layer: Box<Layer>,
        prev_active: usize,
    },
    LayerMoved {
        from: usize,
        to: usize,
        prev_active: usize,
    },
    LayerTransform {
        layer_index: usize,
        forward: fn(&mut Document, usize) -> bool,
        inverse: fn(&mut Document, usize) -> bool,
    },
    DocumentSnapshot {
        width: u32,
        height: u32,
        layers: Vec<Layer>,
        active_layer: usize,
    },
}

impl HistoryEntry {
    fn bytes(&self) -> usize {
        match self {
            Self::Pixels(entry) => entry.bytes(),
            Self::LayerMeta { meta, .. } => meta.bytes(),
            Self::LayerAdded { .. }
            | Self::LayerMoved { .. }
            | Self::LayerTransform { .. } => 0,
            Self::LayerRemoved { layer, .. } => {
                layer.pixels.heap_bytes() + layer.name.capacity()
            }
            Self::DocumentSnapshot { layers, .. } => layers
                .iter()
                .map(|l| l.pixels.heap_bytes() + l.name.capacity())
                .sum(),
        }
    }
}

struct StoredEntry {
    entry: HistoryEntry,
    bytes: usize,
}

pub struct History {
    undo: VecDeque<StoredEntry>,
    redo: VecDeque<StoredEntry>,
    retained_bytes: usize,
    byte_limit: usize,
    run_scratch: Vec<Run>,
    last_meta_visual: bool,
}

impl History {
    pub fn new() -> Self {
        Self {
            undo: VecDeque::new(),
            redo: VecDeque::new(),
            retained_bytes: 0,
            byte_limit: MAX_HISTORY_BYTES,
            run_scratch: Vec::new(),
            last_meta_visual: false,
        }
    }

    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.retained_bytes = 0;
        self.run_scratch.clear();
        self.last_meta_visual = false;
    }

    fn push_undo(&mut self, entry: HistoryEntry) {
        let bytes = entry.bytes();
        self.push_undo_with_bytes(entry, bytes);
    }

    fn push_undo_with_bytes(&mut self, entry: HistoryEntry, bytes: usize) {
        for discarded in self.redo.drain(..) {
            self.retained_bytes = self.retained_bytes.saturating_sub(discarded.bytes);
        }
        while self.undo.len() >= MAX_UNDO_ENTRIES || self.retained_bytes + bytes > self.byte_limit {
            let Some(oldest) = self.undo.pop_front() else {
                break;
            };
            self.retained_bytes = self.retained_bytes.saturating_sub(oldest.bytes);
        }
        self.retained_bytes += bytes;
        self.undo.push_back(StoredEntry { entry, bytes });
    }

    pub fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    /// Whether the last restored `LayerMeta` entry changed pixels-affecting properties.
    pub fn take_meta_visual_change(&mut self) -> bool {
        std::mem::take(&mut self.last_meta_visual)
    }

    /// Discard only the far end of either chain. Keeping a gap in an XOR
    /// history would make every subsequent restore across that gap incorrect.
    /// Zero-byte entries are skipped so callers evicting for budget make progress.
    pub fn evict_oldest(&mut self) -> usize {
        loop {
            let entry = self.undo.pop_front().or_else(|| self.redo.pop_front());
            let Some(entry) = entry else {
                return 0;
            };
            self.retained_bytes = self.retained_bytes.saturating_sub(entry.bytes);
            if entry.bytes > 0 {
                return entry.bytes;
            }
        }
    }

    /// `before` is the layer pixel buffer before the edit; call after the edit is applied.
    #[cfg(test)]
    pub fn commit_change(&mut self, layer_index: usize, before: LayerPixels) {
        self.push_undo(HistoryEntry::Pixels(LayerUndoEntry::Full {
            layer_index,
            pixels: before,
            bounds: None,
        }));
    }

    /// Store a full-layer swap entry (used by clear-layer) so undo/redo is O(1).
    pub fn commit_layer_swap(&mut self, layer_index: usize, before: LayerPixels, bounds: DirtyRect) {
        self.push_undo(HistoryEntry::Pixels(LayerUndoEntry::Full {
            layer_index,
            pixels: before,
            bounds: Some(bounds),
        }));
    }

    /// `before` is a tight row-major `w * h * 4` premultiplied buffer for document rect `(x,y,w,h)`.
    #[cfg(test)]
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
        self.push_undo(HistoryEntry::Pixels(LayerUndoEntry::Rect {
            layer_index,
            x,
            y,
            w,
            h,
            pixels: before,
        }));
    }

    pub fn commit_pixels(
        &mut self,
        layer_index: usize,
        before: &LayerPixels,
        after: &mut LayerPixels,
    ) -> Option<DirtyRect> {
        let mut tiles = Vec::with_capacity(4);
        let mut bounds = None;
        for i in 0..after.tile_count() {
            if before.same_tile(after, i) {
                continue;
            }
            let Some(delta) =
                Delta::between_with_scratch(before.tile(i), after.tile(i), &mut self.run_scratch)
            else {
                after.share_tile(before, i);
                continue;
            };
            let rect = after.tile_bounds(i);
            bounds = union_dirty(bounds, Some(rect));
            let before_kind = tile_kind(before, i);
            after.compact(i);
            let after_kind = tile_kind(after, i);
            tiles.push((
                rect.0 as u32 | (after_kind << KIND_SHIFT),
                rect.1 as u32 | (before_kind << KIND_SHIFT),
                delta,
            ));
        }
        let bounds = bounds?;
        self.push_undo(HistoryEntry::Pixels(LayerUndoEntry::Tiles {
            layer_index,
            tiles,
            bounds,
        }));
        Some(bounds)
    }

    pub fn push_layer_meta(&mut self, layer_index: usize, before: LayerMetaSnapshot) {
        self.push_undo(HistoryEntry::LayerMeta {
            layer_index,
            meta: before,
        });
    }

    pub fn push_layer_added(&mut self, index: usize, prev_active: usize) {
        self.push_undo(HistoryEntry::LayerAdded { index, prev_active });
    }

    pub fn push_layer_removed(&mut self, index: usize, layer: Layer, prev_active: usize) {
        self.push_undo(HistoryEntry::LayerRemoved {
            index,
            layer: Box::new(layer),
            prev_active,
        });
    }

    pub fn push_layer_moved(&mut self, from: usize, to: usize, prev_active: usize) {
        if from == to {
            return;
        }
        self.push_undo(HistoryEntry::LayerMoved {
            from,
            to,
            prev_active,
        });
    }

    pub fn push_layer_transform(
        &mut self,
        layer_index: usize,
        forward: fn(&mut Document, usize) -> bool,
        inverse: fn(&mut Document, usize) -> bool,
    ) {
        self.push_undo(HistoryEntry::LayerTransform {
            layer_index,
            forward,
            inverse,
        });
    }

    pub fn push_document_snapshot(&mut self, doc: &Document) {
        self.push_undo(HistoryEntry::DocumentSnapshot {
            width: doc.width,
            height: doc.height,
            layers: doc.layers.clone(),
            active_layer: doc.active_layer,
        });
    }

    /// Push a snapshot that was cloned before mutating `live`; tiles still shared with
    /// the live document are not counted as retained history bytes.
    pub fn push_document_snapshot_owned(&mut self, snapshot: Document, live: &Document) {
        let bytes = snapshot_exclusive_bytes(&snapshot, live);
        self.push_undo_with_bytes(
            HistoryEntry::DocumentSnapshot {
                width: snapshot.width,
                height: snapshot.height,
                layers: snapshot.layers,
                active_layer: snapshot.active_layer,
            },
            bytes,
        );
    }

    /// Keep layer indices valid after `Document::move_layer(from, to)` when not recording a move entry.
    #[cfg(test)]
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
        for stored in &mut self.undo {
            match &mut stored.entry {
                HistoryEntry::Pixels(p) => remap(p.layer_index_mut()),
                HistoryEntry::LayerMeta { layer_index, .. }
                | HistoryEntry::LayerTransform { layer_index, .. } => remap(layer_index),
                _ => {}
            }
        }
        for stored in &mut self.redo {
            match &mut stored.entry {
                HistoryEntry::Pixels(p) => remap(p.layer_index_mut()),
                HistoryEntry::LayerMeta { layer_index, .. }
                | HistoryEntry::LayerTransform { layer_index, .. } => remap(layer_index),
                _ => {}
            }
        }
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    #[cfg(test)]
    pub fn undo(&mut self, doc: &mut Document) -> bool {
        self.restore_entry(doc, false).is_some()
    }

    #[cfg(test)]
    pub fn redo(&mut self, doc: &mut Document) -> bool {
        self.restore_entry(doc, true).is_some()
    }

    pub fn restore_entry(&mut self, doc: &mut Document, redo: bool) -> Option<HistoryRestore> {
        let stored = if redo {
            self.redo.pop_back()
        } else {
            self.undo.pop_back()
        }?;
        let StoredEntry {
            entry,
            bytes: popped_bytes,
        } = stored;
        self.retained_bytes = self.retained_bytes.saturating_sub(popped_bytes);

        let (result, inverse, inverse_bytes) = match entry {
            HistoryEntry::Pixels(mut px_entry) => {
                let idx = px_entry.layer_index();
                let layer = doc.layers.get_mut(idx)?;
                let bounds = match &px_entry {
                    LayerUndoEntry::Tiles { bounds, .. } => *bounds,
                    LayerUndoEntry::Full { bounds, .. } => bounds
                        .unwrap_or((0, 0, layer.width as i32, layer.height as i32)),
                    #[cfg(test)]
                    LayerUndoEntry::Rect { x, y, w, h, .. } => (*x, *y, *w, *h),
                };
                apply_swap(layer, &mut px_entry, redo);
                let inverse_bytes = match &px_entry {
                    LayerUndoEntry::Tiles { .. } => popped_bytes,
                    #[cfg(test)]
                    LayerUndoEntry::Rect { .. } => popped_bytes,
                    LayerUndoEntry::Full { .. } => px_entry.bytes(),
                };
                (
                    HistoryRestore::Pixels { layer: idx, bounds },
                    HistoryEntry::Pixels(px_entry),
                    inverse_bytes,
                )
            }
            HistoryEntry::LayerMeta {
                layer_index,
                mut meta,
            } => {
                let layer = doc.layers.get_mut(layer_index)?;
                self.last_meta_visual = meta.opacity != layer.opacity
                    || meta.visible != layer.visible
                    || meta.blend != layer.blend;
                meta.swap_with(layer);
                let inverse_bytes = meta.bytes();
                (
                    HistoryRestore::LayerProperties(layer_index),
                    HistoryEntry::LayerMeta { layer_index, meta },
                    inverse_bytes,
                )
            }
            HistoryEntry::LayerAdded { index, prev_active } => {
                if index >= doc.layers.len() || doc.layers.len() <= 1 {
                    return None;
                }
                let cur_active = doc.active_layer;
                let removed = doc.layers.remove(index);
                doc.active_layer = prev_active.min(doc.layers.len() - 1);
                let inverse_bytes = removed.pixels.heap_bytes() + removed.name.capacity();
                (
                    HistoryRestore::StackChanged,
                    HistoryEntry::LayerRemoved {
                        index,
                        layer: Box::new(removed),
                        prev_active: cur_active,
                    },
                    inverse_bytes,
                )
            }
            HistoryEntry::LayerRemoved {
                index,
                layer,
                prev_active,
            } => {
                let cur_active = doc.active_layer;
                let insert_at = index.min(doc.layers.len());
                doc.layers.insert(insert_at, *layer);
                doc.active_layer = prev_active.min(doc.layers.len() - 1);
                (
                    HistoryRestore::StackChanged,
                    HistoryEntry::LayerAdded {
                        index: insert_at,
                        prev_active: cur_active,
                    },
                    0,
                )
            }
            HistoryEntry::LayerMoved {
                from,
                to,
                prev_active,
            } => {
                if from >= doc.layers.len() || to >= doc.layers.len() {
                    return None;
                }
                let cur_active = doc.active_layer;
                doc.move_layer(to, from);
                doc.active_layer = prev_active.min(doc.layers.len() - 1);
                (
                    HistoryRestore::StackChanged,
                    HistoryEntry::LayerMoved {
                        from: to,
                        to: from,
                        prev_active: cur_active,
                    },
                    0,
                )
            }
            HistoryEntry::LayerTransform {
                layer_index,
                forward,
                inverse,
            } => {
                let bounds = {
                    let layer = doc.layers.get(layer_index)?;
                    (0, 0, layer.width as i32, layer.height as i32)
                };
                let op = if redo { forward } else { inverse };
                if !op(doc, layer_index) {
                    return None;
                }
                (
                    HistoryRestore::Pixels {
                        layer: layer_index,
                        bounds,
                    },
                    HistoryEntry::LayerTransform {
                        layer_index,
                        forward,
                        inverse,
                    },
                    0,
                )
            }
            HistoryEntry::DocumentSnapshot {
                mut width,
                mut height,
                mut layers,
                mut active_layer,
            } => {
                std::mem::swap(&mut doc.width, &mut width);
                std::mem::swap(&mut doc.height, &mut height);
                std::mem::swap(&mut doc.layers, &mut layers);
                std::mem::swap(&mut doc.active_layer, &mut active_layer);
                let inverse = HistoryEntry::DocumentSnapshot {
                    width,
                    height,
                    layers,
                    active_layer,
                };
                let inverse_bytes = inverse.bytes();
                (HistoryRestore::GeometryChanged, inverse, inverse_bytes)
            }
        };

        if inverse_bytes > self.byte_limit {
            return Some(result);
        }
        while self.retained_bytes + inverse_bytes > self.byte_limit
            && (!self.undo.is_empty() || !self.redo.is_empty())
        {
            self.evict_oldest();
        }
        if redo {
            while self.undo.len() >= MAX_UNDO_ENTRIES {
                let Some(oldest) = self.undo.pop_front() else {
                    break;
                };
                self.retained_bytes = self.retained_bytes.saturating_sub(oldest.bytes);
            }
            self.retained_bytes += inverse_bytes;
            self.undo.push_back(StoredEntry {
                entry: inverse,
                bytes: inverse_bytes,
            });
        } else {
            self.retained_bytes += inverse_bytes;
            self.redo.push_back(StoredEntry {
                entry: inverse,
                bytes: inverse_bytes,
            });
        }
        Some(result)
    }

}

fn apply_swap(layer: &mut Layer, entry: &mut LayerUndoEntry, redo: bool) {
    match entry {
        LayerUndoEntry::Full { pixels, .. } => {
            std::mem::swap(&mut layer.pixels, pixels);
        }
        #[cfg(test)]
        LayerUndoEntry::Rect {
            x, y, w, h, pixels, ..
        } => swap_rect_pixels(layer, *x, *y, *w, *h, pixels),
        LayerUndoEntry::Tiles { tiles, .. } => {
            let cols = (layer.width as usize).div_ceil(SIDE);
            for &(encoded_x, encoded_y, ref delta) in tiles.iter() {
                let x = encoded_x & COORD_MASK;
                let y = encoded_y & COORD_MASK;
                let target_kind = if redo {
                    encoded_x >> KIND_SHIFT
                } else {
                    encoded_y >> KIND_SHIFT
                };
                let i = y as usize / SIDE * cols + x as usize / SIDE;
                delta.apply(layer.pixels.tile_mut(i));
                let (_, _, w, h) = layer.pixels.tile_bounds(i);
                if target_kind != TILE_KIND_NORMAL || w as usize != SIDE || h as usize != SIDE {
                    layer.pixels.compact(i);
                }
            }
        }
    }
}

fn static_tile_ptrs() -> (usize, usize) {
    static PTRS: OnceLock<(usize, usize)> = OnceLock::new();
    *PTRS.get_or_init(|| {
        let clear = LayerPixels::new(SIDE as u32, SIDE as u32);
        let mut white = LayerPixels::new(SIDE as u32, SIDE as u32);
        white.fill_color([255; 4]);
        (
            clear.tile(0).as_ptr() as usize,
            white.tile(0).as_ptr() as usize,
        )
    })
}

/// Retained bytes of a pre-mutation snapshot, excluding tiles still shared with the live doc.
fn snapshot_exclusive_bytes(snapshot: &Document, live: &Document) -> usize {
    let (clear_ptr, white_ptr) = static_tile_ptrs();
    let mut live_tiles = HashSet::new();
    for layer in &live.layers {
        for i in 0..layer.pixels.tile_count() {
            live_tiles.insert(layer.pixels.tile(i).as_ptr() as usize);
        }
    }
    let mut seen = HashSet::new();
    let mut bytes = 0usize;
    for layer in &snapshot.layers {
        bytes += layer.name.capacity();
        bytes += layer.pixels.tile_count() * size_of::<usize>();
        for i in 0..layer.pixels.tile_count() {
            let ptr = layer.pixels.tile(i).as_ptr() as usize;
            if ptr == clear_ptr
                || ptr == white_ptr
                || live_tiles.contains(&ptr)
                || !seen.insert(ptr)
            {
                continue;
            }
            bytes += TILE_BYTES;
        }
    }
    bytes
}

#[cfg(test)]
fn swap_rect_pixels(
    layer: &mut Layer,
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

    fn sum_bytes(h: &History) -> usize {
        h.undo.iter().map(|e| e.bytes).sum::<usize>()
            + h.redo.iter().map(|e| e.bytes).sum::<usize>()
    }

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
        history.byte_limit = 272;
        for value in 1..=3 {
            let before = doc.layers[0].pixels.clone();
            doc.layers[0].pixels[0] = value;
            history.commit_pixels(0, &before, &mut doc.layers[0].pixels);
        }
        assert_eq!(history.retained_bytes(), 272);
        assert!(history.undo(&mut doc));
        assert!(history.undo(&mut doc));
        assert!(!history.can_undo());
        assert_eq!(doc.layers[0].pixels[0], 1);
        assert!(history.redo(&mut doc));
        assert_eq!(history.retained_bytes(), 272);
        history.commit_rect_change(0, 0, 0, 1, 1, vec![0; 4]);
        assert!(!history.can_redo());
        assert_eq!(history.retained_bytes(), 140);

        history.byte_limit = 136;
        let before = doc.layers[0].pixels.clone();
        doc.layers[0].pixels[0] = 4;
        history.commit_pixels(0, &before, &mut doc.layers[0].pixels);
        assert_eq!(history.undo.len(), 1);
        assert_eq!(history.retained_bytes(), 136);
        assert!(history.undo(&mut doc));
        assert!(history.redo(&mut doc));
        history.byte_limit = 20;
        history.commit_change(0, doc.layers[0].pixels.clone());
        assert_eq!(history.retained_bytes(), sum_bytes(&history));
        assert!(history.retained_bytes() > history.byte_limit);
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

    #[test]
    fn unified_history_roundtrips_meta_stack_and_geometry_with_exact_bytes() {
        let mut doc = Document::new(4, 4);
        let mut history = History::new();

        // Layer metadata change
        let before_meta = LayerMetaSnapshot::from_layer(&doc.layers[0]);
        doc.layers[0].name = "Painted Background With Long Name".into();
        doc.layers[0].opacity = 0.5;
        doc.layers[0].visible = false;
        doc.layers[0].blend = BlendMode::Overlay;
        doc.layers[0].alpha_lock = true;
        doc.layers[0].locked = true;
        history.push_layer_meta(0, before_meta);
        assert_eq!(history.retained_bytes(), sum_bytes(&history));

        assert_eq!(
            history.restore_entry(&mut doc, false),
            Some(HistoryRestore::LayerProperties(0))
        );
        assert_eq!(doc.layers[0].name, "Background");
        assert_eq!(doc.layers[0].opacity, 1.0);
        assert!(doc.layers[0].visible);
        assert_eq!(doc.layers[0].blend, BlendMode::Normal);
        assert!(!doc.layers[0].alpha_lock);
        assert!(!doc.layers[0].locked);
        assert_eq!(history.retained_bytes(), sum_bytes(&history));

        assert_eq!(
            history.restore_entry(&mut doc, true),
            Some(HistoryRestore::LayerProperties(0))
        );
        assert_eq!(doc.layers[0].name, "Painted Background With Long Name");
        assert_eq!(doc.layers[0].blend, BlendMode::Overlay);
        assert!(doc.layers[0].alpha_lock && doc.layers[0].locked);
        assert_eq!(history.retained_bytes(), sum_bytes(&history));

        // Add layer + pixel edit + move + remove + interleaved undo/redo
        let prev_active = doc.active_layer;
        doc.add_layer();
        history.push_layer_added(1, prev_active);
        doc.layers[1].pixels[0..4].copy_from_slice(&[11, 22, 33, 255]);
        history.commit_change(1, LayerPixels::new(4, 4));

        let prev_active = doc.active_layer;
        doc.move_layer(1, 0);
        history.push_layer_moved(1, 0, prev_active);
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [11, 22, 33, 255]);

        let prev_active = doc.active_layer;
        let removed = doc.layers.remove(0);
        doc.active_layer = 0;
        history.push_layer_removed(0, removed, prev_active);
        assert_eq!(doc.layers.len(), 1);
        assert_eq!(history.retained_bytes(), sum_bytes(&history));

        // Geometry snapshot
        history.push_document_snapshot(&doc);
        doc.resize_canvas(8, 6);
        assert_eq!((doc.width, doc.height), (8, 6));
        assert_eq!(history.retained_bytes(), sum_bytes(&history));

        assert_eq!(
            history.restore_entry(&mut doc, false),
            Some(HistoryRestore::GeometryChanged)
        );
        assert_eq!((doc.width, doc.height), (4, 4));
        assert_eq!(history.restore_entry(&mut doc, false), Some(HistoryRestore::StackChanged));
        assert_eq!(doc.layers.len(), 2);
        assert_eq!(doc.layers[0].pixel_premul(0, 0), [11, 22, 33, 255]);
        assert_eq!(history.restore_entry(&mut doc, false), Some(HistoryRestore::StackChanged));
        assert_eq!(doc.layers[1].pixel_premul(0, 0), [11, 22, 33, 255]);
        assert!(matches!(
            history.restore_entry(&mut doc, false),
            Some(HistoryRestore::Pixels { layer: 1, .. })
        ));
        assert_eq!(doc.layers[1].pixel_premul(0, 0), [0, 0, 0, 0]);
        assert_eq!(history.restore_entry(&mut doc, false), Some(HistoryRestore::StackChanged));
        assert_eq!(doc.layers.len(), 1);
        assert_eq!(history.retained_bytes(), sum_bytes(&history));

        // Redo everything forward
        while history.restore_entry(&mut doc, true).is_some() {
            assert_eq!(history.retained_bytes(), sum_bytes(&history));
        }
        assert_eq!((doc.width, doc.height), (8, 6));
        assert_eq!(doc.layers.len(), 1);
        assert_eq!(history.retained_bytes(), sum_bytes(&history));
        history.clear();
        assert_eq!(history.retained_bytes(), 0);
    }

    #[test]
    fn sparse_large_document_snapshot_and_layer_removed_account_heap_bytes() {
        let mut doc = Document::new(8192, 8192);
        let mut history = History::new();
        let layer_bytes = doc.layers[0].pixels.heap_bytes() + doc.layers[0].name.capacity();
        history.push_document_snapshot(&doc);
        assert_eq!(history.retained_bytes(), layer_bytes);
        assert_eq!(history.retained_bytes(), sum_bytes(&history));
        assert!(history.retained_bytes() < 1024 * 1024);

        doc.add_layer();
        let removed = doc.layers.remove(1);
        let removed_bytes = removed.pixels.heap_bytes() + removed.name.capacity();
        history.push_layer_removed(1, removed, 0);
        assert_eq!(history.retained_bytes(), layer_bytes + removed_bytes);
        assert_eq!(history.retained_bytes(), sum_bytes(&history));
        assert!(history.retained_bytes() < 1024 * 1024);
    }

    #[test]
    fn restore_entry_enforces_byte_budget_after_geometry_growth() {
        let mut doc = Document::new(128, 128);
        doc.layers[0].pixels.fill_color([0; 4]);
        doc.layers[0].pixels[0] = 10;
        let mut history = History::new();
        history.byte_limit = 45_000;
        history.push_document_snapshot(&doc);
        history.push_document_snapshot(&doc);
        assert_eq!(history.undo.len(), 2);
        assert_eq!(history.retained_bytes(), sum_bytes(&history));
        assert!(history.retained_bytes() <= history.byte_limit);

        doc.resize_canvas(256, 256);
        doc.layers[0].pixels[0] = 1;
        doc.layers[0].pixels[(64 * 256 + 64) * 4] = 2;
        assert!(history.undo(&mut doc));
        assert_eq!(history.retained_bytes(), sum_bytes(&history));
        assert!(history.retained_bytes() <= history.byte_limit);
        assert!(history.can_redo());
        assert!(!history.can_undo());

        let mut doc2 = Document::new(128, 128);
        doc2.layers[0].pixels.fill_color([0; 4]);
        doc2.layers[0].pixels[0] = 1;
        let mut history2 = History::new();
        history2.byte_limit = 20_000;
        history2.push_document_snapshot(&doc2);
        doc2.resize_canvas(256, 256);
        doc2.layers[0].pixels[0] = 2;
        doc2.layers[0].pixels[(64 * 256 + 64) * 4] = 3;
        assert!(history2.undo(&mut doc2));
        assert_eq!(history2.retained_bytes(), 0);
        assert!(!history2.can_redo());
    }

    #[test]
    fn delta_dense_and_sparse_parity_with_reference_xor() {
        let base = [0u8; TILE_BYTES];
        let mut sparse = base;
        sparse[0..4].copy_from_slice(&[1, 2, 3, 255]);
        sparse[4096..4100].copy_from_slice(&[9, 8, 7, 255]);
        let mut dense = base;
        for (i, px) in dense.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *px = (i as u32).to_ne_bytes();
        }
        let mut early_dense = base;
        for (i, px) in early_dense
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .take(256)
            .enumerate()
        {
            *px = ((i as u32).wrapping_mul(2_654_435_761)).to_ne_bytes();
        }
        let mut constant = base;
        for px in constant.as_chunks_mut::<4>().0.iter_mut() {
            *px = [5, 6, 7, 8];
        }
        let cases: [(&[u8; TILE_BYTES], &[u8; TILE_BYTES], bool); 4] = [
            (&base, &sparse, false),
            (&base, &dense, true),
            (&base, &early_dense, true),
            (&base, &constant, false),
        ];
        let mut scratch = Vec::new();
        for (a, b, expect_raw) in cases {
            let delta = Delta::between_with_scratch(a, b, &mut scratch).expect("tiles differ");
            assert_eq!(matches!(delta, Delta::Raw(_)), expect_raw);
            let mut pixels = *b;
            delta.apply(&mut pixels);
            assert_eq!(pixels, *a);
            delta.apply(&mut pixels);
            assert_eq!(pixels, *b);
            let mut reference = [0u8; TILE_BYTES];
            for i in 0..TILE_BYTES {
                reference[i] = a[i] ^ b[i];
            }
            let mut from_reference = *b;
            for (dst, xor) in from_reference.iter_mut().zip(reference.iter()) {
                *dst ^= xor;
            }
            assert_eq!(from_reference, *a);
        }
        assert!(Delta::between_with_scratch(&base, &base, &mut scratch).is_none());
        let _ = Delta::between_with_scratch(&base, &dense, &mut scratch);
        assert!(scratch.capacity() <= 2048);
    }

    #[test]
    fn evict_oldest_skips_zero_byte_entries_and_pops_redo_front() {
        let mut doc = Document::new(8, 8);
        let mut history = History::new();
        history.push_layer_added(1, 0);
        history.push_layer_moved(0, 1, 0);
        let before = doc.layers[0].pixels.clone();
        doc.layers[0].pixels[0..4].copy_from_slice(&[1, 2, 3, 255]);
        history.commit_pixels(0, &before, &mut doc.layers[0].pixels);
        let bytes = history.retained_bytes();
        assert!(bytes > 0);
        assert_eq!(history.evict_oldest(), bytes);
        assert_eq!(history.retained_bytes(), 0);
        assert!(!history.can_undo());

        let mut doc2 = Document::new(8, 8);
        let mut history2 = History::new();
        for value in 1..=3u8 {
            let before = doc2.layers[0].pixels.clone();
            doc2.layers[0].pixels[0] = value;
            history2.commit_pixels(0, &before, &mut doc2.layers[0].pixels);
        }
        assert!(history2.undo(&mut doc2));
        assert!(history2.undo(&mut doc2));
        assert!(history2.undo(&mut doc2));
        assert!(!history2.can_undo());
        assert_eq!(doc2.layers[0].pixels[0], 255);
        let redo_bytes = history2.retained_bytes();
        let evicted = history2.evict_oldest();
        assert!(evicted > 0 && evicted < redo_bytes);
        assert_eq!(history2.retained_bytes(), redo_bytes - evicted);
        assert!(history2.can_redo());
        assert!(history2.redo(&mut doc2));
        assert!(history2.redo(&mut doc2));
        assert!(!history2.can_redo());
        assert_eq!(doc2.layers[0].pixels[0], 2);
    }

    #[test]
    fn layer_meta_props_snapshot_skips_name_and_reports_visual_change() {
        let mut doc = Document::new(8, 8);
        let mut history = History::new();
        let before = LayerMetaSnapshot::from_layer_props(&doc.layers[0]);
        assert!(before.name.is_none());
        assert_eq!(before.bytes(), 0);
        assert!(before.matches(&doc.layers[0]));
        doc.layers[0].locked = true;
        assert!(!before.matches(&doc.layers[0]));
        history.push_layer_meta(0, before);
        assert_eq!(history.retained_bytes(), 0);
        assert_eq!(
            history.restore_entry(&mut doc, false),
            Some(HistoryRestore::LayerProperties(0))
        );
        assert!(!doc.layers[0].locked);
        assert!(!history.take_meta_visual_change());
        assert_eq!(doc.layers[0].name, "Background");

        let before = LayerMetaSnapshot::from_layer_props(&doc.layers[0]);
        doc.layers[0].opacity = 0.5;
        history.push_layer_meta(0, before);
        assert_eq!(
            history.restore_entry(&mut doc, false),
            Some(HistoryRestore::LayerProperties(0))
        );
        assert!((doc.layers[0].opacity - 1.0).abs() < 1e-6);
        assert!(history.take_meta_visual_change());

        let old = std::mem::replace(&mut doc.layers[0].name, "New".into());
        let before = LayerMetaSnapshot::from_layer_with_name(&doc.layers[0], old);
        history.push_layer_meta(0, before);
        assert_eq!(
            history.restore_entry(&mut doc, false),
            Some(HistoryRestore::LayerProperties(0))
        );
        assert_eq!(doc.layers[0].name, "Background");
        assert!(!history.take_meta_visual_change());
        assert_eq!(
            history.restore_entry(&mut doc, true),
            Some(HistoryRestore::LayerProperties(0))
        );
        assert_eq!(doc.layers[0].name, "New");
    }

    #[test]
    fn tile_commit_undo_redo_handles_partial_edge_tiles_and_static_kinds() {
        let mut doc = Document::new(70, 66);
        let len = doc.layers[0].pixels.len();
        doc.layers[0].pixels.edit(0..len, |at, dst| {
            for (i, b) in dst.iter_mut().enumerate() {
                *b = ((at + i) as u8).wrapping_mul(7).wrapping_add(1);
            }
        });
        let orig = doc.layers[0].pixels.clone();
        let mut history = History::new();
        doc.layers[0].pixels.edit(0..len, |_, dst| dst.fill(0));
        assert!(history.commit_pixels(0, &orig, &mut doc.layers[0].pixels).is_some());
        assert!(doc.layers[0].pixels.is_all_clear());
        assert!(history.undo(&mut doc));
        assert_eq!(doc.layers[0].pixels, orig);
        assert!(history.redo(&mut doc));
        assert!(doc.layers[0].pixels.is_all_clear());

        let clear = doc.layers[0].pixels.clone();
        doc.layers[0].pixels.fill_color([255; 4]);
        let white = doc.layers[0].pixels.clone();
        assert!(history.commit_pixels(0, &clear, &mut doc.layers[0].pixels).is_some());
        assert!(history.undo(&mut doc));
        assert_eq!(doc.layers[0].pixels, clear);
        assert!(history.redo(&mut doc));
        assert_eq!(doc.layers[0].pixels, white);
        assert_eq!(doc.layers[0].pixels.tile(0), &[255; TILE_BYTES]);
    }

    #[test]
    fn snapshot_exclusive_bytes_excludes_tiles_shared_with_live_doc() {
        let mut doc = Document::new(128, 128);
        let len = doc.layers[0].pixels.len();
        doc.layers[0].pixels.edit(0..len, |_, dst| {
            for (i, b) in dst.iter_mut().enumerate() {
                *b = (i as u8).wrapping_mul(31).wrapping_add(1);
            }
        });
        doc.add_layer();
        let len = doc.layers[1].pixels.len();
        doc.layers[1].pixels.edit(0..len, |_, dst| {
            for (i, b) in dst.iter_mut().enumerate() {
                *b = (i as u8).wrapping_mul(17).wrapping_add(2);
            }
        });
        let snapshot = doc.clone();
        doc.layers[1].pixels.edit(0..len, |_, dst| {
            for b in dst.iter_mut() {
                *b = b.wrapping_add(7);
            }
        });
        let mut history = History::new();
        history.push_document_snapshot_owned(snapshot.clone(), &doc);
        let exclusive = history.retained_bytes();
        let mut full_history = History::new();
        full_history.push_document_snapshot(&snapshot);
        let full = full_history.retained_bytes();
        assert_eq!(full - exclusive, 4 * TILE_BYTES);
        assert_eq!(history.retained_bytes(), sum_bytes(&history));
        assert!(history.undo(&mut doc));
        assert_eq!(doc.layers[0].pixels, snapshot.layers[0].pixels);
        assert_eq!(doc.layers[1].pixels, snapshot.layers[1].pixels);
        assert!(history.redo(&mut doc));
        assert_ne!(doc.layers[1].pixels, snapshot.layers[1].pixels);
        assert_eq!(history.retained_bytes(), sum_bytes(&history));
    }
}
