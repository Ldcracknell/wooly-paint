//! Sparse RGBA storage. A snapshot shares the directory as well as the tiles.
//! A write detaches the directory once, then only the tiles it actually reaches.
use std::ops::{Index, IndexMut, Range};
use std::sync::{Arc, LazyLock};

pub const SIDE: usize = 64;
pub const TILE_BYTES: usize = SIDE * SIDE * 4;
type Tile = Arc<[u8; TILE_BYTES]>;
static CLEAR: LazyLock<Tile> = LazyLock::new(|| Arc::new([0; TILE_BYTES]));
static WHITE: LazyLock<Tile> = LazyLock::new(|| Arc::new([255; TILE_BYTES]));

#[derive(Clone, Debug)]
pub struct LayerPixels {
    width: usize,
    height: usize,
    cols: usize,
    tiles: Arc<Vec<Tile>>,
}

impl LayerPixels {
    pub fn try_new(width: u32, height: u32) -> anyhow::Result<Self> {
        let (width, height) = (width as usize, height as usize);
        width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| anyhow::anyhow!("layer dimensions overflow pixel buffer size"))?;
        let cols = width.div_ceil(SIDE);
        let tile_count = cols
            .checked_mul(height.div_ceil(SIDE))
            .ok_or_else(|| anyhow::anyhow!("layer tile count overflows usize"))?;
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

    pub fn len(&self) -> usize {
        self.width * self.height * 4
    }

    pub fn fill(&mut self, value: u8) {
        self.fill_color([value; 4]);
    }

    pub fn fill_color(&mut self, color: [u8; 4]) {
        let tile = match color {
            [0, 0, 0, 0] => CLEAR.clone(),
            [255, 255, 255, 255] => WHITE.clone(),
            _ => {
                let mut tile = [0; TILE_BYTES];
                for px in tile.as_chunks_mut::<4>().0 {
                    *px = color;
                }
                Arc::new(tile)
            }
        };
        self.tiles = Arc::new(vec![tile; self.tiles.len()]);
    }

    pub fn tile_count(&self) -> usize {
        self.tiles.len()
    }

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

    pub fn tile(&self, index: usize) -> &[u8; TILE_BYTES] {
        &self.tiles[index]
    }

    pub fn tile_mut(&mut self, index: usize) -> &mut [u8; TILE_BYTES] {
        Arc::make_mut(&mut Arc::make_mut(&mut self.tiles)[index])
    }

    pub fn same_tile(&self, other: &Self, i: usize) -> bool {
        Arc::ptr_eq(&self.tiles[i], &other.tiles[i])
    }

    pub(super) fn share_tile(&mut self, other: &Self, i: usize) {
        Arc::make_mut(&mut self.tiles)[i] = other.tiles[i].clone();
    }

    pub fn is_clear(&self, index: usize) -> bool {
        Arc::ptr_eq(&self.tiles[index], &CLEAR)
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
        let tile = self.tile(index);
        let replacement = if tile.iter().all(|&v| v == 0) {
            CLEAR.clone()
        } else if tile.iter().all(|&v| v == 255) {
            WHITE.clone()
        } else {
            return;
        };
        Arc::make_mut(&mut self.tiles)[index] = replacement;
    }

    #[inline]
    fn locate(&self, offset: usize) -> (usize, usize) {
        let p = offset / 4;
        let (x, y) = (p % self.width, p / self.width);
        let index = y / SIDE * self.cols + x / SIDE;
        (index, ((y % SIDE) * SIDE + x % SIDE) * 4 + offset % 4)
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
        let mut at = range.start;
        while at < range.end {
            let (i, start) = self.locate(at);
            let n = (range.end - at)
                .min(SIDE * 4 - start % (SIDE * 4))
                .min(self.width * 4 - at % (self.width * 4));
            visit(at, &mut self.tile_mut(i)[start..start + n]);
            at += n;
        }
    }

    pub fn read_into(&self, offset: usize, dst: &mut [u8]) {
        assert!(offset + dst.len() <= self.len());
        let mut written = 0;
        while written < dst.len() {
            let at = offset + written;
            let (i, start) = self.locate(at);
            let n = (dst.len() - written)
                .min(SIDE * 4 - start % (SIDE * 4))
                .min(self.width * 4 - at % (self.width * 4));
            dst[written..written + n].copy_from_slice(&self.tiles[i][start..start + n]);
            written += n;
        }
    }

    pub fn copy_from_slice(&mut self, src: &[u8]) {
        assert_eq!(src.len(), self.len());
        // Skip transparent tiles on import rather than materializing the whole image.
        for index in 0..self.tile_count() {
            let (x, y, w, h) = self.tile_bounds(index);
            let mut tile = [0; TILE_BYTES];
            for row in 0..h as usize {
                let from = ((y as usize + row) * self.width + x as usize) * 4;
                let to = row * SIDE * 4;
                let n = w as usize * 4;
                tile[to..to + n].copy_from_slice(&src[from..from + n]);
            }
            Arc::make_mut(&mut self.tiles)[index] = if tile.iter().all(|&v| v == 0) {
                CLEAR.clone()
            } else if tile.iter().all(|&v| v == 255) {
                WHITE.clone()
            } else {
                Arc::new(tile)
            };
        }
    }

    #[cfg(test)]
    pub fn as_ptr(&self) -> *const () {
        Arc::as_ptr(&self.tiles).cast()
    }

    #[cfg(test)]
    pub fn iter(&self) -> impl Iterator<Item = &u8> {
        (0..self.len()).map(|i| &self[i])
    }
}

impl PartialEq for LayerPixels {
    fn eq(&self, other: &Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && (Arc::ptr_eq(&self.tiles, &other.tiles)
                || (0..self.tile_count()).all(|i| {
                    if self.same_tile(other, i) {
                        return true;
                    }
                    let (_, _, w, h) = self.tile_bounds(i);
                    (0..h as usize).all(|y| {
                        let r = y * SIDE * 4..(y * SIDE + w as usize) * 4;
                        self.tile(i)[r.clone()] == other.tile(i)[r]
                    })
                }))
    }
}

impl Index<usize> for LayerPixels {
    type Output = u8;
    fn index(&self, at: usize) -> &u8 {
        assert!(at < self.len());
        let (i, offset) = self.locate(at);
        &self.tiles[i][offset]
    }
}

impl IndexMut<usize> for LayerPixels {
    fn index_mut(&mut self, at: usize) -> &mut u8 {
        &mut self[at..at + 1][0]
    }
}

// A single pixel is always contiguous. Longer spans must use row/edit/read_into.
impl Index<Range<usize>> for LayerPixels {
    type Output = [u8];
    fn index(&self, r: Range<usize>) -> &[u8] {
        assert!(r.end <= self.len() && r.len() + r.start % 4 <= 4);
        let (i, offset) = self.locate(r.start);
        &self.tiles[i][offset..offset + r.len()]
    }
}

impl IndexMut<Range<usize>> for LayerPixels {
    fn index_mut(&mut self, r: Range<usize>) -> &mut [u8] {
        assert!(r.end <= self.len() && r.len() + r.start % 4 <= 4);
        let (i, offset) = self.locate(r.start);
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
}
