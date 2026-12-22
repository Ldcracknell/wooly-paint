//! Sparse RGBA storage. A snapshot shares the directory as well as the tiles.
//! A write detaches the directory once, then only the tiles it actually reaches.
use std::collections::HashSet;
use std::ops::{Index, IndexMut, Range};
use std::sync::{Arc, LazyLock};

pub const SIDE: usize = 64;
pub const TILE_BYTES: usize = SIDE * SIDE * 4;
pub(super) type Tile = Arc<[u8; TILE_BYTES]>;
pub(super) static CLEAR: LazyLock<Tile> = LazyLock::new(|| Arc::new([0; TILE_BYTES]));
pub(super) static WHITE: LazyLock<Tile> = LazyLock::new(|| Arc::new([255; TILE_BYTES]));

fn full_tile(color: [u8; 4]) -> Tile {
    match color {
        [0, 0, 0, 0] => CLEAR.clone(),
        [255, 255, 255, 255] => WHITE.clone(),
        _ => {
            let mut tile = [0; TILE_BYTES];
            for px in tile.as_chunks_mut::<4>().0 {
                *px = color;
            }
            Arc::new(tile)
        }
    }
}

fn edge_tile(w: usize, h: usize, color: [u8; 4]) -> Tile {
    let mut tile = [0; TILE_BYTES];
    for row in 0..h {
        let start = row * SIDE * 4;
        for px in tile[start..start + w * 4].as_chunks_mut::<4>().0 {
            *px = color;
        }
    }
    Arc::new(tile)
}

fn compact_replacement(tile: &Tile, w: usize, h: usize) -> Option<Tile> {
    if Arc::ptr_eq(tile, &CLEAR) {
        return None;
    }
    let full = w == SIDE && h == SIDE;
    if full {
        if Arc::ptr_eq(tile, &WHITE) {
            return None;
        }
        if tile.iter().all(|&v| v == 0) {
            return Some(CLEAR.clone());
        }
        if tile.iter().all(|&v| v == 255) {
            return Some(WHITE.clone());
        }
        return None;
    }
    let valid_all_zero = (0..h).all(|y| {
        tile[y * SIDE * 4..(y * SIDE + w) * 4]
            .iter()
            .all(|&v| v == 0)
    });
    if valid_all_zero {
        return Some(CLEAR.clone());
    }
    let padding_zero = (0..SIDE).all(|y| {
        if y < h {
            tile[y * SIDE * 4 + w * 4..(y + 1) * SIDE * 4]
                .iter()
                .all(|&v| v == 0)
        } else {
            tile[y * SIDE * 4..(y + 1) * SIDE * 4]
                .iter()
                .all(|&v| v == 0)
        }
    });
    if padding_zero {
        return None;
    }
    let mut normalized = [0u8; TILE_BYTES];
    for y in 0..h {
        let start = y * SIDE * 4;
        normalized[start..start + w * 4].copy_from_slice(&tile[start..start + w * 4]);
    }
    Some(Arc::new(normalized))
}

pub(super) fn compact_tile(tile: &mut Tile, w: usize, h: usize) {
    if let Some(replacement) = compact_replacement(tile, w, h) {
        *tile = replacement;
    }
}

pub(super) fn classify_result_tile(tile: [u8; TILE_BYTES], w: usize, h: usize) -> Tile {
    if w == SIDE && h == SIDE {
        if tile.iter().all(|&v| v == 0) {
            CLEAR.clone()
        } else if tile.iter().all(|&v| v == 255) {
            WHITE.clone()
        } else {
            Arc::new(tile)
        }
    } else {
        let valid_all_zero = (0..h).all(|y| {
            tile[y * SIDE * 4..(y * SIDE + w) * 4]
                .iter()
                .all(|&v| v == 0)
        });
        if valid_all_zero {
            CLEAR.clone()
        } else {
            Arc::new(tile)
        }
    }
}

pub(super) fn tile_has_hidden_rgb(tile: &[u8; TILE_BYTES]) -> bool {
    tile.as_chunks::<4>()
        .0
        .iter()
        .any(|px| px[3] == 0 && (px[0] | px[1] | px[2]) != 0)
}

fn build_tile_from_slice(
    src: &[u8],
    width: usize,
    height: usize,
    cols: usize,
    index: usize,
) -> Tile {
    let x = index % cols * SIDE;
    let y = index / cols * SIDE;
    let w = (width - x).min(SIDE);
    let h = (height - y).min(SIDE);
    let full = w == SIDE && h == SIDE;
    let first = (y * width + x) * 4;
    if src[first..first + 4].iter().all(|&v| v == 0)
        && (0..h).all(|row| {
            let from = ((y + row) * width + x) * 4;
            src[from..from + w * 4].iter().all(|&v| v == 0)
        })
    {
        return CLEAR.clone();
    }
    if full
        && src[first..first + 4].iter().all(|&v| v == 255)
        && (0..h).all(|row| {
            let from = ((y + row) * width + x) * 4;
            src[from..from + w * 4].iter().all(|&v| v == 255)
        })
    {
        return WHITE.clone();
    }
    let mut arc: Tile = Arc::new([0u8; TILE_BYTES]);
    let tile = Arc::get_mut(&mut arc).expect("fresh tile is unique");
    for row in 0..h {
        let from = ((y + row) * width + x) * 4;
        let to = row * SIDE * 4;
        tile[to..to + w * 4].copy_from_slice(&src[from..from + w * 4]);
    }
    arc
}

#[derive(Clone, Debug)]
pub struct LayerPixels {
    width: usize,
    height: usize,
    cols: usize,
    tiles: Arc<Vec<Tile>>,
}

impl LayerPixels {
    fn layout(width: u32, height: u32) -> anyhow::Result<(usize, usize, usize, usize)> {
        let (width, height) = (width as usize, height as usize);
        width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| anyhow::anyhow!("layer dimensions overflow pixel buffer size"))?;
        let cols = width.div_ceil(SIDE);
        let tile_count = cols
            .checked_mul(height.div_ceil(SIDE))
            .ok_or_else(|| anyhow::anyhow!("layer tile count overflows usize"))?;
        Ok((width, height, cols, tile_count))
    }

    pub fn try_new(width: u32, height: u32) -> anyhow::Result<Self> {
        let (width, height, cols, tile_count) = Self::layout(width, height)?;
        let tiles = vec![CLEAR.clone(); tile_count];
        Ok(Self {
            width,
            height,
            cols,
            tiles: Arc::new(tiles),
        })
    }

    pub fn new(width: u32, height: u32) -> Self {
        Self::try_new(width, height).expect("layer dimensions overflow pixel buffer size")
    }

    pub fn new_filled(width: u32, height: u32, color: [u8; 4]) -> Self {
        let (width, height, cols, tile_count) =
            Self::layout(width, height).expect("layer dimensions overflow pixel buffer size");
        let mut tiles = Vec::with_capacity(tile_count);
        let mut full: Option<Tile> = None;
        let mut edges: Vec<((usize, usize), Tile)> = Vec::new();
        for index in 0..tile_count {
            let x = index % cols * SIDE;
            let y = index / cols * SIDE;
            let w = (width - x).min(SIDE);
            let h = (height - y).min(SIDE);
            let tile = if w == SIDE && h == SIDE {
                full.get_or_insert_with(|| full_tile(color)).clone()
            } else if color == [0, 0, 0, 0] {
                CLEAR.clone()
            } else if let Some((_, cached)) = edges.iter().find(|((ew, eh), _)| *ew == w && *eh == h)
            {
                cached.clone()
            } else {
                let tile = edge_tile(w, h, color);
                edges.push(((w, h), tile.clone()));
                tile
            };
            tiles.push(tile);
        }
        Self {
            width,
            height,
            cols,
            tiles: Arc::new(tiles),
        }
    }

    pub(super) fn from_dense(width: u32, height: u32, src: &[u8]) -> Self {
        let (width_u, height_u, cols, tile_count) =
            Self::layout(width, height).expect("layer dimensions overflow pixel buffer size");
        assert_eq!(src.len(), width_u * height_u * 4);
        let mut tiles = Vec::with_capacity(tile_count);
        for index in 0..tile_count {
            tiles.push(build_tile_from_slice(
                src, width_u, height_u, cols, index,
            ));
        }
        Self {
            width: width_u,
            height: height_u,
            cols,
            tiles: Arc::new(tiles),
        }
    }

    pub(super) fn from_tiles(width: u32, height: u32, tiles: Vec<Tile>) -> Self {
        let (width, height, cols, tile_count) =
            Self::layout(width, height).expect("layer dimensions overflow pixel buffer size");
        assert_eq!(tiles.len(), tile_count);
        Self {
            width,
            height,
            cols,
            tiles: Arc::new(tiles),
        }
    }

    pub fn len(&self) -> usize {
        self.width * self.height * 4
    }

    #[inline]
    pub(crate) fn width(&self) -> usize {
        self.width
    }

    #[inline]
    pub(crate) fn height(&self) -> usize {
        self.height
    }

    /// Give this buffer its own tile directory while leaving tile contents
    /// shared until they are first modified.
    pub(crate) fn detach_directory(&mut self) {
        let _ = Arc::make_mut(&mut self.tiles);
    }

    /// Approximate heap footprint: the tile directory plus each unique non-static
    /// tile allocation referenced by this directory.
    pub fn heap_bytes(&self) -> usize {
        let directory = self.tiles.capacity() * size_of::<Tile>();
        let mut tiles = 0usize;
        let mut shared: HashSet<usize> = HashSet::new();
        for tile in self.tiles.iter() {
            if Arc::ptr_eq(tile, &CLEAR) || Arc::ptr_eq(tile, &WHITE) {
                continue;
            }
            if Arc::strong_count(tile) == 1 || shared.insert(Arc::as_ptr(tile) as usize) {
                tiles += TILE_BYTES;
            }
        }
        directory + tiles
    }

    #[allow(dead_code)]
    pub fn fill(&mut self, value: u8) {
        self.fill_color([value; 4]);
    }

    pub fn fill_color(&mut self, color: [u8; 4]) {
        let width = self.width;
        let height = self.height;
        let cols = self.cols;
        let mut full: Option<Tile> = None;
        let mut edges: Vec<((usize, usize), Tile)> = Vec::new();
        let tiles = Arc::make_mut(&mut self.tiles);
        for (index, slot) in tiles.iter_mut().enumerate() {
            let x = index % cols * SIDE;
            let y = index / cols * SIDE;
            let w = (width - x).min(SIDE);
            let h = (height - y).min(SIDE);
            *slot = if w == SIDE && h == SIDE {
                full.get_or_insert_with(|| full_tile(color)).clone()
            } else if color == [0, 0, 0, 0] {
                CLEAR.clone()
            } else if let Some((_, cached)) =
                edges.iter().find(|((ew, eh), _)| *ew == w && *eh == h)
            {
                cached.clone()
            } else {
                let tile = edge_tile(w, h, color);
                edges.push(((w, h), tile.clone()));
                tile
            };
        }
    }

    pub(crate) fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: [u8; 4]) {
        let x0 = x.max(0).min(self.width as i32);
        let y0 = y.max(0).min(self.height as i32);
        let x1 = x.saturating_add(w).max(0).min(self.width as i32);
        let y1 = y.saturating_add(h).max(0).min(self.height as i32);
        if x1 <= x0 || y1 <= y0 || color == [0, 0, 0, 0] {
            return;
        }
        let (x0, y0, x1, y1) = (x0 as usize, y0 as usize, x1 as usize, y1 as usize);
        let width = self.width;
        let height = self.height;
        let cols = self.cols;
        let mut full: Option<Tile> = None;
        let mut edges: Vec<((usize, usize), Tile)> = Vec::new();
        let tiles = Arc::make_mut(&mut self.tiles);
        let tx0 = x0 / SIDE;
        let tx1 = (x1 - 1) / SIDE;
        let ty0 = y0 / SIDE;
        let ty1 = (y1 - 1) / SIDE;
        for ty in ty0..=ty1 {
            let tile_y = ty * SIDE;
            let tile_h = (height - tile_y).min(SIDE);
            let fill_y0 = y0.max(tile_y);
            let fill_y1 = y1.min(tile_y + tile_h);
            for tx in tx0..=tx1 {
                let tile_x = tx * SIDE;
                let tile_w = (width - tile_x).min(SIDE);
                let fill_x0 = x0.max(tile_x);
                let fill_x1 = x1.min(tile_x + tile_w);
                let index = ty * cols + tx;
                let full_cover = fill_x0 == tile_x
                    && fill_x1 == tile_x + tile_w
                    && fill_y0 == tile_y
                    && fill_y1 == tile_y + tile_h;
                if full_cover {
                    tiles[index] = if tile_w == SIDE && tile_h == SIDE {
                        full.get_or_insert_with(|| full_tile(color)).clone()
                    } else if let Some((_, cached)) =
                        edges.iter().find(|((ew, eh), _)| *ew == tile_w && *eh == tile_h)
                    {
                        cached.clone()
                    } else {
                        let tile = edge_tile(tile_w, tile_h, color);
                        edges.push(((tile_w, tile_h), tile.clone()));
                        tile
                    };
                } else {
                    let tile = Arc::make_mut(&mut tiles[index]);
                    let n = (fill_x1 - fill_x0) * 4;
                    for row in fill_y0..fill_y1 {
                        let start = ((row - tile_y) * SIDE + (fill_x0 - tile_x)) * 4;
                        for px in tile[start..start + n].as_chunks_mut::<4>().0 {
                            *px = color;
                        }
                    }
                }
            }
        }
    }

    #[inline]
    pub fn tile_count(&self) -> usize {
        self.tiles.len()
    }

    #[inline]
    pub fn tile_bounds(&self, index: usize) -> (i32, i32, i32, i32) {
        let x = index % self.cols * SIDE;
        let y = index / self.cols * SIDE;
        (
            x as i32,
            y as i32,
            (self.width - x).min(SIDE) as i32,
            (self.height - y).min(SIDE) as i32,
        )
    }

    #[inline]
    pub fn tile(&self, index: usize) -> &[u8; TILE_BYTES] {
        &self.tiles[index]
    }

    #[inline]
    pub(super) fn tile_arc(&self, index: usize) -> &Tile {
        &self.tiles[index]
    }

    #[inline]
    pub fn tile_mut(&mut self, index: usize) -> &mut [u8; TILE_BYTES] {
        Arc::make_mut(&mut Arc::make_mut(&mut self.tiles)[index])
    }

    #[inline]
    pub fn same_tile(&self, other: &Self, i: usize) -> bool {
        Arc::ptr_eq(&self.tiles[i], &other.tiles[i])
    }

    pub(super) fn share_tile(&mut self, other: &Self, i: usize) {
        Arc::make_mut(&mut self.tiles)[i] = other.tiles[i].clone();
    }

    pub(super) fn share_tile_from(&mut self, dst: usize, other: &Self, src: usize) {
        Arc::make_mut(&mut self.tiles)[dst] = other.tiles[src].clone();
    }

    pub(super) fn set_tiles(&mut self, tiles: Vec<Tile>) {
        debug_assert_eq!(tiles.len(), self.tiles.len());
        self.tiles = Arc::new(tiles);
    }

    pub(super) fn tiles_all(&self) -> &[Tile] {
        &self.tiles
    }

    pub(super) fn tiles_mut_all(&mut self) -> &mut [Tile] {
        Arc::make_mut(&mut self.tiles).as_mut_slice()
    }

    /// Replace every tile slot with the corresponding tile from `src` without
    /// copying tile bytes. The directory stays uniquely owned when possible.
    pub(crate) fn share_tiles_from(&mut self, src: &Self) {
        debug_assert_eq!(self.tiles.len(), src.tiles.len());
        let tiles = Arc::make_mut(&mut self.tiles);
        for (dst, src) in tiles.iter_mut().zip(src.tiles.iter()) {
            *dst = src.clone();
        }
    }

    #[inline]
    pub fn is_clear(&self, index: usize) -> bool {
        Arc::ptr_eq(&self.tiles[index], &CLEAR)
    }

    pub(crate) fn is_white(&self, index: usize) -> bool {
        Arc::ptr_eq(&self.tiles[index], &WHITE)
    }

    pub fn is_all_clear(&self) -> bool {
        (0..self.tile_count()).all(|i| {
            self.is_clear(i) || {
                let (_, _, w, h) = self.tile_bounds(i);
                let tile = self.tile(i);
                (0..h as usize).all(|y| {
                    tile[y * SIDE * 4..(y * SIDE + w as usize) * 4]
                        .iter()
                        .all(|&v| v == 0)
                })
            }
        })
    }

    pub fn compact(&mut self, index: usize) {
        let (_, _, w, h) = self.tile_bounds(index);
        let (w, h) = (w as usize, h as usize);
        if self.is_clear(index) || (w == SIDE && h == SIDE && self.is_white(index)) {
            return;
        }
        if let Some(replacement) = compact_replacement(&self.tiles[index], w, h) {
            Arc::make_mut(&mut self.tiles)[index] = replacement;
        }
    }

    #[allow(dead_code)]
    pub fn set_tile(&mut self, index: usize, bytes: &[u8; TILE_BYTES]) {
        if self.tiles[index].as_ref() == bytes {
            return;
        }
        let replacement = classify_result_tile(*bytes, SIDE, SIDE);
        Arc::make_mut(&mut self.tiles)[index] = replacement;
    }

    #[inline]
    fn locate(&self, offset: usize) -> (usize, usize, usize) {
        Self::locate_at(self.width, self.cols, offset)
    }

    #[inline]
    fn locate_at(width: usize, cols: usize, offset: usize) -> (usize, usize, usize) {
        let p = offset >> 2;
        let (x, y) = (p % width, p / width);
        let index = y / SIDE * cols + x / SIDE;
        let sub = offset & 3;
        let start = ((y % SIDE) * SIDE + x % SIDE) * 4 + sub;
        (index, start, (width - x) * 4 - sub)
    }

    /// Visit contiguous fragments of one scanline, skipping unallocated tiles if requested.
    pub fn row(
        &self,
        y: usize,
        x: Range<usize>,
        skip_clear: bool,
        mut visit: impl FnMut(usize, &[u8]),
    ) {
        debug_assert!(y < self.height && x.end <= self.width);
        let mut col = x.start;
        while col < x.end {
            let i = y / SIDE * self.cols + col / SIDE;
            let n = (SIDE - col % SIDE).min(x.end - col);
            if !skip_clear || !self.is_clear(i) {
                let start = ((y % SIDE) * SIDE + col % SIDE) * 4;
                visit(col, &self.tiles[i][start..start + n * 4]);
            }
            col += n;
        }
    }

    /// Byte offsets are logical row-major offsets, independent of tile padding.
    pub fn edit(&mut self, range: Range<usize>, mut visit: impl FnMut(usize, &mut [u8])) {
        assert!(range.end <= self.len());
        if range.start >= range.end {
            return;
        }
        let width = self.width;
        let cols = self.cols;
        let p = range.start >> 2;
        let mut x = p % width;
        let mut y = p / width;
        let mut sub = range.start & 3;
        let mut at = range.start;
        let tiles = Arc::make_mut(&mut self.tiles);
        while at < range.end {
            let i = y / SIDE * cols + x / SIDE;
            let start = ((y % SIDE) * SIDE + x % SIDE) * 4 + sub;
            let tile_rem = (SIDE - x % SIDE) * 4 - sub;
            let row_rem = (width - x) * 4 - sub;
            let n = (range.end - at).min(tile_rem).min(row_rem);
            visit(at, &mut Arc::make_mut(&mut tiles[i])[start..start + n]);
            at += n;
            if at >= range.end {
                break;
            }
            let total = x * 4 + sub + n;
            x = total >> 2;
            sub = total & 3;
            if x == width {
                x = 0;
                y += 1;
            }
        }
    }

    pub fn read_into(&self, offset: usize, dst: &mut [u8]) {
        assert!(offset + dst.len() <= self.len());
        if dst.is_empty() {
            return;
        }
        let width = self.width;
        let cols = self.cols;
        let p = offset >> 2;
        let mut x = p % width;
        let mut y = p / width;
        let mut sub = offset & 3;
        let mut written = 0;
        while written < dst.len() {
            let i = y / SIDE * cols + x / SIDE;
            let start = ((y % SIDE) * SIDE + x % SIDE) * 4 + sub;
            let tile_rem = (SIDE - x % SIDE) * 4 - sub;
            let row_rem = (width - x) * 4 - sub;
            let n = (dst.len() - written).min(tile_rem).min(row_rem);
            dst[written..written + n].copy_from_slice(&self.tiles[i][start..start + n]);
            written += n;
            if written >= dst.len() {
                break;
            }
            let total = x * 4 + sub + n;
            x = total >> 2;
            sub = total & 3;
            if x == width {
                x = 0;
                y += 1;
            }
        }
    }

    pub fn copy_from_slice(&mut self, src: &[u8]) {
        assert_eq!(src.len(), self.len());
        let width = self.width;
        let height = self.height;
        let cols = self.cols;
        let count = self.tiles.len();
        if let Some(tiles) = Arc::get_mut(&mut self.tiles) {
            for (index, slot) in tiles.iter_mut().enumerate() {
                *slot = build_tile_from_slice(src, width, height, cols, index);
            }
        } else {
            let mut tiles = Vec::with_capacity(count);
            for index in 0..count {
                tiles.push(build_tile_from_slice(src, width, height, cols, index));
            }
            self.tiles = Arc::new(tiles);
        }
    }

    #[cfg(test)]
    pub fn as_ptr(&self) -> *const () {
        Arc::as_ptr(&self.tiles).cast()
    }

    #[cfg(test)]
    pub fn tile_ptrs(&self) -> Vec<usize> {
        self.tiles
            .iter()
            .map(|tile| Arc::as_ptr(tile) as usize)
            .collect()
    }

    #[cfg(test)]
    pub fn iter(&self) -> impl Iterator<Item = &u8> {
        (0..self.len()).map(|i| &self[i])
    }
}

impl PartialEq for LayerPixels {
    fn eq(&self, other: &Self) -> bool {
        if self.width != other.width || self.height != other.height {
            return false;
        }
        if Arc::ptr_eq(&self.tiles, &other.tiles) {
            return true;
        }
        for (i, (a, b)) in self.tiles.iter().zip(other.tiles.iter()).enumerate() {
            if Arc::ptr_eq(a, b) {
                continue;
            }
            let (_, _, w, h) = self.tile_bounds(i);
            let (w, h) = (w as usize, h as usize);
            if w == SIDE && h == SIDE {
                if a.as_ref() != b.as_ref() {
                    return false;
                }
            } else {
                for y in 0..h {
                    let start = y * SIDE * 4;
                    let end = start + w * 4;
                    if a[start..end] != b[start..end] {
                        return false;
                    }
                }
            }
        }
        true
    }
}

impl Index<usize> for LayerPixels {
    type Output = u8;
    #[inline]
    fn index(&self, at: usize) -> &u8 {
        assert!(at < self.len());
        let (i, offset, _) = self.locate(at);
        &self.tiles[i][offset]
    }
}

impl IndexMut<usize> for LayerPixels {
    #[inline]
    fn index_mut(&mut self, at: usize) -> &mut u8 {
        &mut self[at..at + 1][0]
    }
}

// A single pixel is always contiguous. Longer spans must use row/edit/read_into.
impl Index<Range<usize>> for LayerPixels {
    type Output = [u8];
    #[inline]
    fn index(&self, r: Range<usize>) -> &[u8] {
        assert!(r.end <= self.len() && r.len() + r.start % 4 <= 4);
        let (i, offset, _) = self.locate(r.start);
        &self.tiles[i][offset..offset + r.len()]
    }
}

impl IndexMut<Range<usize>> for LayerPixels {
    #[inline]
    fn index_mut(&mut self, r: Range<usize>) -> &mut [u8] {
        assert!(r.end <= self.len() && r.len() + r.start % 4 <= 4);
        let (i, offset, _) = self.locate(r.start);
        &mut self.tile_mut(i)[offset..offset + r.len()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unaligned_spans_cross_rows_tiles_and_padding_without_detaching_neighbors() {
        let mut pixels = LayerPixels::new(131, 73);
        let snapshot = pixels.clone();
        let mut expected = vec![0; pixels.len()];
        let start = (63 * 131 + 62) * 4 + 1;
        let end = (64 * 131 + 3) * 4 + 2;
        pixels.edit(start..end, |offset, dst| {
            for (i, b) in dst.iter_mut().enumerate() {
                *b = (offset + i) as u8;
            }
        });
        for (i, b) in expected[start..end].iter_mut().enumerate() {
            *b = (start + i) as u8;
        }
        let mut actual = vec![0; pixels.len()];
        pixels.read_into(0, &mut actual);
        assert_eq!(actual, expected);
        for i in 0..6 {
            assert!(snapshot.is_clear(i));
            assert_eq!(pixels.same_tile(&snapshot, i), i >= 4);
        }
    }

    #[test]
    fn heap_bytes_counts_unique_tiles_and_shared_directories() {
        let mut pixels = LayerPixels::new(8192, 8192);
        let directory = pixels.tile_count() * size_of::<Tile>();
        assert_eq!(pixels.heap_bytes(), directory);
        pixels[0] = 7;
        assert_eq!(pixels.heap_bytes(), directory + TILE_BYTES);
        pixels.fill_color([255, 255, 255, 255]);
        assert_eq!(pixels.heap_bytes(), directory);
        pixels.fill_color([10, 20, 30, 255]);
        assert_eq!(pixels.heap_bytes(), directory + TILE_BYTES);
        pixels.tile_mut(0)[0] = 11;
        assert_eq!(pixels.heap_bytes(), directory + 2 * TILE_BYTES);
        let snapshot = pixels.clone();
        assert_eq!(pixels.heap_bytes(), directory + 2 * TILE_BYTES);
        assert_eq!(snapshot.heap_bytes(), directory + 2 * TILE_BYTES);
    }

    #[test]
    fn fill_color_shares_identical_edge_tiles() {
        let mut pixels = LayerPixels::new(65, 320);
        let directory = pixels.tile_count() * size_of::<Tile>();
        pixels.fill_color([10, 20, 30, 255]);
        assert_eq!(pixels.heap_bytes(), directory + 2 * TILE_BYTES);
        for index in [0, 2, 4, 6, 8] {
            assert_eq!(pixels.tile(index), &full_tile([10, 20, 30, 255])[..]);
        }
        for index in [1, 3, 5, 7, 9] {
            assert_eq!(pixels.tile(index), pixels.tile(1));
            assert_eq!(&pixels.tile(index)[0..4], &[10, 20, 30, 255]);
            for y in 0..64 {
                assert!(pixels.tile(index)[y * SIDE * 4 + 4..(y + 1) * SIDE * 4]
                    .iter()
                    .all(|&v| v == 0));
            }
        }
        let fresh = LayerPixels::new_filled(65, 320, [10, 20, 30, 255]);
        assert_eq!(fresh, pixels);
        let fresh_clear = LayerPixels::new_filled(65, 320, [0; 4]);
        assert!(fresh_clear.is_all_clear());
        assert_eq!(fresh_clear.heap_bytes(), directory);
    }

    #[test]
    fn fill_color_and_copy_from_slice_zero_edge_padding() {
        let mut pixels = LayerPixels::new(65, 65);
        pixels.fill_color([255, 255, 255, 255]);
        assert_eq!(pixels.tile(0), &[255; TILE_BYTES]);
        let edge = pixels.tile(1);
        assert_eq!(&edge[0..4], &[255, 255, 255, 255]);
        for y in 0..64 {
            assert!(edge[y * SIDE * 4 + 4..(y + 1) * SIDE * 4]
                .iter()
                .all(|&v| v == 0));
        }
        assert_eq!(pixels.tile(2)[0..4], [255, 255, 255, 255]);
        assert!(pixels.tile(2)[SIDE * 4..].iter().all(|&v| v == 0));

        let mut copied = LayerPixels::new(65, 65);
        copied.copy_from_slice(&vec![255u8; 65 * 65 * 4]);
        assert_eq!(copied, pixels);
        assert_eq!(copied.tile(1), pixels.tile(1));
        assert!(copied.is_white(0));
        assert!(!copied.is_white(1));
        assert!(!copied.is_clear(2));

        let mut zeroed = LayerPixels::new(65, 65);
        zeroed.tile_mut(1)[4] = 9;
        zeroed.copy_from_slice(&vec![0u8; 65 * 65 * 4]);
        assert!(zeroed.is_all_clear());
        assert!((0..zeroed.tile_count()).all(|i| zeroed.is_clear(i)));
    }

    #[test]
    fn compact_normalizes_edge_padding_and_clears_zero_tiles() {
        let mut pixels = LayerPixels::new(65, 65);
        pixels.fill_color([255, 255, 255, 255]);
        pixels.tile_mut(1)[4] = 9;
        pixels.compact(1);
        for y in 0..64 {
            assert!(pixels.tile(1)[y * SIDE * 4 + 4..(y + 1) * SIDE * 4]
                .iter()
                .all(|&v| v == 0));
        }

        let mut zeroed = LayerPixels::new(65, 65);
        zeroed.tile_mut(1)[4] = 9;
        zeroed.compact(1);
        assert!(zeroed.is_clear(1));

        let mut full = LayerPixels::new(64, 64);
        full.fill_color([255, 255, 255, 255]);
        full.tile_mut(0)[0] = 0;
        full.tile_mut(0)[0] = 255;
        full.compact(0);
        assert_eq!(full.tile(0), &[255; TILE_BYTES]);

        let mut clean = LayerPixels::new(65, 65);
        clean.fill_color([255, 255, 255, 255]);
        let snapshot = clean.clone();
        clean.compact(0);
        clean.compact(1);
        clean.compact(2);
        clean.compact(3);
        assert!(Arc::ptr_eq(&clean.tiles, &snapshot.tiles));
        assert_eq!(clean, snapshot);
    }

    #[test]
    fn partial_eq_ignores_padding_and_read_into_crosses_tiles() {
        let mut a = LayerPixels::new(65, 65);
        a.fill_color([255, 255, 255, 255]);
        let mut b = a.clone();
        b.tile_mut(1)[4] = 9;
        assert_eq!(a, b);
        b[0] = 0;
        assert_ne!(a, b);

        let mut pixels = LayerPixels::new(131, 73);
        let mut expected = vec![0u8; pixels.len()];
        for (i, b) in expected.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        pixels.copy_from_slice(&expected);
        let start = (63 * 131 + 62) * 4 + 1;
        let len = 300;
        let mut actual = vec![0u8; len];
        pixels.read_into(start, &mut actual);
        assert_eq!(actual, expected[start..start + len]);
    }

    #[test]
    fn fill_rect_handles_partial_edges_full_tiles_and_shared_directories() {
        let (w, h) = (130usize, 130usize);
        let mut pixels = LayerPixels::new(w as u32, h as u32);
        let mut expected = vec![0u8; w * h * 4];
        let paint = |expected: &mut Vec<u8>, x: i32, y: i32, rw: i32, rh: i32, c: [u8; 4]| {
            let x0 = x.max(0).min(w as i32);
            let y0 = y.max(0).min(h as i32);
            let x1 = x.saturating_add(rw).max(0).min(w as i32);
            let y1 = y.saturating_add(rh).max(0).min(h as i32);
            for row in y0..y1 {
                for col in x0..x1 {
                    let i = (row as usize * w + col as usize) * 4;
                    expected[i..i + 4].copy_from_slice(&c);
                }
            }
        };
        let ops = [
            (-5, -7, 70, 9, [10, 20, 30, 255]),
            (60, 62, 8, 8, [200, 100, 50, 120]),
            (128, 0, 10, 130, [255, 255, 255, 255]),
            (0, 0, 64, 64, [255, 255, 255, 255]),
            (0, 128, 130, 10, [1, 2, 3, 4]),
        ];
        for (x, y, rw, rh, c) in ops {
            pixels.fill_rect(x, y, rw, rh, c);
            paint(&mut expected, x, y, rw, rh, c);
        }
        let mut actual = vec![0u8; pixels.len()];
        pixels.read_into(0, &mut actual);
        assert_eq!(actual, expected);
        assert!(pixels.is_white(0));
        for i in 0..pixels.tile_count() {
            let (_, _, tw, th) = pixels.tile_bounds(i);
            let (tw, th) = (tw as usize, th as usize);
            let tile = pixels.tile(i);
            for y in 0..SIDE {
                for x in 0..SIDE {
                    if x >= tw || y >= th {
                        assert_eq!(tile[(y * SIDE + x) * 4], 0, "padding tile {i}");
                    }
                }
            }
        }
        let before = pixels.clone();
        pixels.fill_rect(0, 0, 1, 1, [9, 8, 7, 6]);
        for i in 1..pixels.tile_count() {
            assert!(pixels.same_tile(&before, i));
        }
        let snap = pixels.clone();
        pixels.fill_rect(0, 0, w as i32, h as i32, [0; 4]);
        assert_eq!(pixels, snap);
    }

    #[test]
    fn detach_directory_owns_directory_but_shares_tiles_until_written() {
        let mut pixels = LayerPixels::new(128, 128);
        pixels.fill_color([255, 255, 255, 255]);
        pixels.tile_mut(0)[0] = 7;
        let mut preview = pixels.clone();
        assert!(Arc::ptr_eq(&preview.tiles, &pixels.tiles));
        preview.detach_directory();
        assert!(!Arc::ptr_eq(&preview.tiles, &pixels.tiles));
        assert!(preview.same_tile(&pixels, 0));
        assert!(preview.same_tile(&pixels, 3));
        assert_eq!(preview, pixels);

        preview.tile_mut(0)[0] = 42;
        assert_eq!(pixels.tile(0)[0], 7);
        assert_eq!(preview.tile(0)[0], 42);
        assert!(preview.same_tile(&pixels, 1));
    }

    #[test]
    fn share_tiles_from_replaces_slots_without_copying_bytes() {
        let mut src = LayerPixels::new(128, 128);
        src.fill_color([10, 20, 30, 255]);
        src.tile_mut(0)[0] = 99;
        let mut dst = LayerPixels::new(128, 128);
        dst.fill_color([200, 100, 50, 255]);
        let dir_before = Arc::as_ptr(&dst.tiles);
        dst.share_tiles_from(&src);
        assert_eq!(dst, src);
        for i in 0..src.tile_count() {
            assert!(dst.same_tile(&src, i));
        }
        assert_eq!(Arc::as_ptr(&dst.tiles), dir_before);

        dst.tile_mut(0)[0] = 5;
        assert_eq!(src.tile(0)[0], 99);
        assert_eq!(dst.tile(0)[0], 5);
        assert!(dst.same_tile(&src, 1));
    }
}
