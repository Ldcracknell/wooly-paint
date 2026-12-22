use crate::document::composite::div255;
use crate::document::pixels::{LayerPixels, SIDE};
use crate::document::Layer;
use crate::selection::{RegionMask, Selection};
use std::collections::HashMap;
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolKind {
    Brush,
    Pixel,
    Eraser,
    Eyedropper,
    Fill,
    Gradient,
    Line,
    Curve,
    Rect,
    Ellipse,
    Polygon,
    Text,
    SelectRect,
    SelectEllipse,
    SelectLasso,
    MagicSelect,
    Crop,
    Move,
    Hand,
}

impl ToolKind {
    pub const ALL: [ToolKind; 19] = [
        Self::Brush,
        Self::Pixel,
        Self::Eraser,
        Self::Eyedropper,
        Self::Fill,
        Self::Gradient,
        Self::Line,
        Self::Curve,
        Self::Rect,
        Self::Ellipse,
        Self::Polygon,
        Self::Text,
        Self::SelectRect,
        Self::SelectEllipse,
        Self::SelectLasso,
        Self::MagicSelect,
        Self::Crop,
        Self::Move,
        Self::Hand,
    ];

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Brush => "Brush",
            Self::Pixel => "Pixel",
            Self::Eraser => "Eraser",
            Self::Eyedropper => "Eyedropper",
            Self::Fill => "Fill",
            Self::Gradient => "Gradient",
            Self::Line => "Line",
            Self::Curve => "Curve",
            Self::Rect => "Rectangle",
            Self::Ellipse => "Ellipse",
            Self::Polygon => "Polygon",
            Self::Text => "Text",
            Self::SelectRect => "Select",
            Self::SelectEllipse => "Ellipse select",
            Self::SelectLasso => "Lasso",
            Self::MagicSelect => "Magic select",
            Self::Crop => "Crop",
            Self::Move => "Move",
            Self::Hand => "Hand",
        }
    }

    pub fn dropdown_index(self) -> u32 {
        match self {
            Self::Brush => 0,
            Self::Pixel => 1,
            Self::Eraser => 2,
            Self::Eyedropper => 3,
            Self::Fill => 4,
            Self::Gradient => 5,
            Self::Line => 6,
            Self::Curve => 7,
            Self::Rect => 8,
            Self::Ellipse => 9,
            Self::Polygon => 10,
            Self::Text => 11,
            Self::SelectRect => 12,
            Self::SelectEllipse => 13,
            Self::SelectLasso => 14,
            Self::MagicSelect => 15,
            Self::Crop => 16,
            Self::Move => 17,
            Self::Hand => 18,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ShapeFillMode {
    #[default]
    Outline,
    Fill,
    FillAndOutline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum GradientKind {
    #[default]
    Linear,
    Radial,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum GradientColorMode {
    #[default]
    FgToBg,
    FgToTransparent,
}

#[inline(always)]
fn straight_to_premul_rgba(r: u8, g: u8, b: u8, a: u8) -> [u8; 4] {
    if a == 255 {
        return [r, g, b, 255];
    }
    if a == 0 {
        return [0, 0, 0, 0];
    }
    let a32 = a as u32;
    [
        div255(r as u32 * a32) as u8,
        div255(g as u32 * a32) as u8,
        div255(b as u32 * a32) as u8,
        a,
    ]
}

pub type DirtyRect = (i32, i32, i32, i32);

pub(crate) fn union_dirty(a: Option<DirtyRect>, b: Option<DirtyRect>) -> Option<DirtyRect> {
    match (a, b) {
        (None, r) | (r, None) => r,
        (Some((ax, ay, aw, ah)), Some((bx, by, bw, bh))) => {
            let x0 = ax.min(bx);
            let y0 = ay.min(by);
            let x1 = (ax + aw).max(bx + bw);
            let y1 = (ay + ah).max(by + bh);
            Some((x0, y0, x1 - x0, y1 - y0))
        }
    }
}

fn clip_dirty_to_layer(layer: &Layer, x: i32, y: i32, w: i32, h: i32) -> Option<DirtyRect> {
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(layer.width as i32);
    let y1 = (y + h).min(layer.height as i32);
    if x1 <= x0 || y1 <= y0 {
        None
    } else {
        Some((x0, y0, x1 - x0, y1 - y0))
    }
}

/// Precompute rectangular clipping; skip gaps in sparse region clips by row.
struct ClipLoopBounds<'a> {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    mask: Option<&'a RegionMask>,
}

impl ClipLoopBounds<'_> {
    fn spans(&self, y: i32, x0: i32, x1: i32) -> impl Iterator<Item = Range<i32>> + '_ {
        let in_y = y >= self.y0 && y < self.y1;
        let full = (in_y && self.mask.is_none()).then_some(x0..x1);
        let masked = self.mask.filter(|_| in_y).into_iter().flat_map(move |mask| {
            mask.spans(y as usize, x0 as usize, x1 as usize)
                .map(|(a, b, _)| a as i32..b as i32)
        });
        full.into_iter().chain(masked)
    }

    #[cfg(test)]
    fn paint_row(
        &self,
        layer: &mut Layer,
        y: i32,
        color: [u8; 4],
        eraser: bool,
        coverage: impl Fn(i32) -> u8,
    ) {
        self.paint_row_ex(layer, y, color, eraser, false, coverage);
    }

    fn paint_row_ex(
        &self,
        layer: &mut Layer,
        y: i32,
        color: [u8; 4],
        eraser: bool,
        alpha_lock: bool,
        coverage: impl Fn(i32) -> u8,
    ) {
        self.paint_row_range_ex(layer, y, self.x0, self.x1, color, eraser, alpha_lock, coverage);
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_row_range_ex(
        &self,
        layer: &mut Layer,
        y: i32,
        x0: i32,
        x1: i32,
        color: [u8; 4],
        eraser: bool,
        alpha_lock: bool,
        coverage: impl Fn(i32) -> u8,
    ) {
        if alpha_lock && eraser {
            return;
        }
        let x0 = x0.max(self.x0);
        let x1 = x1.min(self.x1);
        if x1 <= x0 {
            return;
        }
        let row = y as usize * layer.width as usize;
        let mut alpha = [0; SIDE];
        for span in self.spans(y, x0, x1) {
            // Don't detach tiles in the empty interior of an outline or off a diagonal line.
            for cols in tile_spans(span.start as usize..span.end as usize) {
                if (eraser || alpha_lock) && tile_is_clear(layer, cols.start, y as usize) {
                    continue;
                }
                let mask = &mut alpha[..cols.len()];
                for (a, x) in mask.iter_mut().zip(cols.clone()) {
                    *a = coverage(x as i32);
                }
                if mask.iter().all(|&a| a == 0) {
                    continue;
                }
                let range = (row + cols.start) * 4..(row + cols.end) * 4;
                layer.pixels.edit(range, |_, dst| {
                    for (px, &a) in dst.as_chunks_mut::<4>().0.iter_mut().zip(mask.iter()) {
                        apply_brush_pixel_ex(px, color, a, eraser, alpha_lock);
                    }
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_row_stroke(
        &self,
        layer: &mut Layer,
        y: i32,
        color: [u8; 4],
        eraser: bool,
        alpha_lock: bool,
        stroke: &mut StrokeCoverage,
        coverage: impl Fn(i32) -> u8,
    ) {
        if alpha_lock && eraser {
            return;
        }
        let row = y as usize * layer.width as usize;
        let mut alpha = [0; SIDE];
        let color_a = color[3];
        for span in self.spans(y, self.x0, self.x1) {
            for cols in tile_spans(span.start as usize..span.end as usize) {
                if (eraser || alpha_lock) && tile_is_clear(layer, cols.start, y as usize) {
                    continue;
                }
                let mask = &mut alpha[..cols.len()];
                for (a, x) in mask.iter_mut().zip(cols.clone()) {
                    *a = coverage(x as i32);
                }
                if mask.iter().all(|&a| a == 0) {
                    continue;
                }
                let tile_idx = (y as usize / SIDE) * stroke.tiles_per_row + cols.start / SIDE;
                let tile_off = (y as usize % SIDE) * SIDE + cols.start % SIDE;
                let cov_tile = stroke.tile_mut(tile_idx);
                let range = (row + cols.start) * 4..(row + cols.end) * 4;
                layer.pixels.edit(range, |_, dst| {
                    for (i, (px, &m)) in dst
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(mask.iter())
                        .enumerate()
                    {
                        let a_dab = effective_alpha(m, color_a);
                        if a_dab == 0 {
                            continue;
                        }
                        let prev = cov_tile[tile_off + i];
                        if a_dab <= prev as u32 {
                            continue;
                        }
                        let a_inc = incremental_alpha(prev, a_dab as u8);
                        apply_brush_pixel_eff(px, color, a_inc, eraser, alpha_lock);
                        cov_tile[tile_off + i] = a_dab as u8;
                    }
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn rasterize_capsule_into(
        &self,
        buffer: &mut CoverageBuffer,
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
        r: f64,
        falloff: Option<&BrushFalloffCache>,
    ) {
        let min_x = (x0.min(x1) - r - 1.0).floor() as i32;
        let min_y = (y0.min(y1) - r - 1.0).floor() as i32;
        let max_x = (x0.max(x1) + r + 1.0).ceil() as i32;
        let max_y = (y0.max(y1) + r + 1.0).ceil() as i32;
        let bx0 = min_x.max(self.x0);
        let by0 = min_y.max(self.y0);
        let bx1 = max_x.min(self.x1);
        let by1 = max_y.min(self.y1);
        if bx1 <= bx0 || by1 <= by0 {
            return;
        }
        let vx = x1 - x0;
        let vy = y1 - y0;
        let seg_len2 = vx * vx + vy * vy;
        let inv_seg_len2 = if seg_len2 > 1e-12 {
            1.0 / seg_len2
        } else {
            0.0
        };
        let r2 = r * r;
        let inv_r = 1.0 / r;
        for iy in by0..by1 {
            let py = iy as f64 + 0.5;
            let apy = py - y0;
            for span in self.spans(iy, bx0, bx1) {
                for cols in tile_spans(span.start as usize..span.end as usize) {
                    let tile_idx =
                        (iy as usize / SIDE) * buffer.tiles_per_row + cols.start / SIDE;
                    let tile_off = (iy as usize % SIDE) * SIDE + cols.start % SIDE;
                    let tile = buffer.tile_mut(tile_idx);
                    for (i, ix) in cols.clone().enumerate() {
                        let px = ix as f64 + 0.5;
                        let apx = px - x0;
                        let t = if inv_seg_len2 > 0.0 {
                            ((apx * vx + apy * vy) * inv_seg_len2).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        let dx = apx - vx * t;
                        let dy = apy - vy * t;
                        let d2 = dx * dx + dy * dy;
                        if d2 > r2 {
                            continue;
                        }
                        let cov = match falloff {
                            Some(f) => f.sample_u8((1.0 - d2.sqrt() * inv_r).clamp(0.0, 1.0)),
                            None => 255,
                        };
                        let slot = &mut tile[tile_off + i];
                        if cov > *slot {
                            *slot = cov;
                        }
                    }
                }
            }
        }
    }
}

/// Split a scanline before requesting mutable access so empty tiles can stay shared.
fn tile_spans(mut cols: Range<usize>) -> impl Iterator<Item = Range<usize>> {
    std::iter::from_fn(move || {
        let start = cols.next()?;
        cols.start = cols.end.min(start + SIDE - start % SIDE);
        Some(start..cols.start)
    })
}

fn tile_is_clear(layer: &Layer, x: usize, y: usize) -> bool {
    let tiles_per_row = (layer.width as usize).div_ceil(SIDE);
    layer.pixels.is_clear(y / SIDE * tiles_per_row + x / SIDE)
}

/// Sparse per-tile coverage buffer for single-pass shape rasterization (max coverage per pixel).
struct CoverageBuffer {
    tiles_per_row: usize,
    tiles: HashMap<usize, Box<[u8; SIDE * SIDE]>>,
}

impl CoverageBuffer {
    fn new(width: usize, _height: usize) -> Self {
        Self {
            tiles_per_row: width.div_ceil(SIDE),
            tiles: HashMap::new(),
        }
    }

    fn tile_mut(&mut self, tile_idx: usize) -> &mut [u8; SIDE * SIDE] {
        self.tiles
            .entry(tile_idx)
            .or_insert_with(|| Box::new([0u8; SIDE * SIDE]))
    }

    fn write_row(&mut self, y: i32, x0: i32, covs: &[u8]) {
        if covs.is_empty() {
            return;
        }
        let start = x0 as usize;
        let end = start + covs.len();
        for cols in tile_spans(start..end) {
            let tile_idx = (y as usize / SIDE) * self.tiles_per_row + cols.start / SIDE;
            let tile_off = (y as usize % SIDE) * SIDE + cols.start % SIDE;
            let tile = self.tile_mut(tile_idx);
            let base = cols.start - start;
            for (i, &cov) in covs[base..base + cols.len()].iter().enumerate() {
                if cov > tile[tile_off + i] {
                    tile[tile_off + i] = cov;
                }
            }
        }
    }

    fn composite(
        &self,
        layer: &mut Layer,
        color: [u8; 4],
        eraser: bool,
        alpha_lock: bool,
    ) -> Option<DirtyRect> {
        if alpha_lock && eraser {
            return None;
        }
        let mut dirty = None;
        let width = layer.width as usize;
        for (&tile_idx, tile) in &self.tiles {
            if (eraser || alpha_lock) && layer.pixels.is_clear(tile_idx) {
                continue;
            }
            let (tx, ty, tw, th) = layer.pixels.tile_bounds(tile_idx);
            for row in 0..th as usize {
                let y = ty as usize + row;
                let row_base = row * SIDE;
                let mut col = 0usize;
                while col < tw as usize {
                    if tile[row_base + col] == 0 {
                        col += 1;
                        continue;
                    }
                    let start = col;
                    while col < tw as usize && tile[row_base + col] != 0 {
                        col += 1;
                    }
                    let x = tx as usize + start;
                    let range = (y * width + x) * 4..(y * width + x + (col - start)) * 4;
                    let cov_slice = &tile[row_base + start..row_base + col];
                    layer.pixels.edit(range, |_, dst| {
                        for (px, &cov) in dst.as_chunks_mut::<4>().0.iter_mut().zip(cov_slice) {
                            apply_brush_pixel_ex(px, color, cov, eraser, alpha_lock);
                        }
                    });
                    dirty = union_dirty(
                        dirty,
                        Some((x as i32, y as i32, (col - start) as i32, 1)),
                    );
                }
            }
        }
        dirty
    }

    fn composite_combined(
        &self,
        fill: &CoverageBuffer,
        layer: &mut Layer,
        fill_color: [u8; 4],
        outline_color: [u8; 4],
        alpha_lock: bool,
    ) -> Option<DirtyRect> {
        let mut dirty = None;
        let width = layer.width as usize;
        let mut tile_indices: Vec<usize> = self
            .tiles
            .keys()
            .chain(fill.tiles.keys())
            .copied()
            .collect();
        tile_indices.sort_unstable();
        tile_indices.dedup();
        for tile_idx in tile_indices {
            if alpha_lock && layer.pixels.is_clear(tile_idx) {
                continue;
            }
            let (tx, ty, tw, th) = layer.pixels.tile_bounds(tile_idx);
            let out_tile = self.tiles.get(&tile_idx);
            let fill_tile = fill.tiles.get(&tile_idx);
            for row in 0..th as usize {
                let y = ty as usize + row;
                let row_base = row * SIDE;
                let mut col = 0usize;
                while col < tw as usize {
                    let fc = fill_tile.map_or(0, |t| t[row_base + col]);
                    let sc = out_tile.map_or(0, |t| t[row_base + col]);
                    if fc == 0 && sc == 0 {
                        col += 1;
                        continue;
                    }
                    let start = col;
                    while col < tw as usize {
                        let fc = fill_tile.map_or(0, |t| t[row_base + col]);
                        let sc = out_tile.map_or(0, |t| t[row_base + col]);
                        if fc == 0 && sc == 0 {
                            break;
                        }
                        col += 1;
                    }
                    let x = tx as usize + start;
                    let len = col - start;
                    let range = (y * width + x) * 4..(y * width + x + len) * 4;
                    layer.pixels.edit(range, |_, dst| {
                        for (i, px) in dst.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                            let fc = fill_tile.map_or(0, |t| t[row_base + start + i]);
                            let sc = out_tile.map_or(0, |t| t[row_base + start + i]);
                            blend_combined_fill_and_outline(
                                px,
                                fill_color,
                                fc,
                                outline_color,
                                sc,
                                alpha_lock,
                            );
                        }
                    });
                    dirty = union_dirty(dirty, Some((x as i32, y as i32, len as i32, 1)));
                }
            }
        }
        dirty
    }
}

fn clip_loop_bounds<'a>(
    layer_w: i32,
    layer_h: i32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    clip: Option<&'a Selection>,
) -> Option<ClipLoopBounds<'a>> {
    let mut bx0 = x0.max(0);
    let mut by0 = y0.max(0);
    let mut bx1 = x1.min(layer_w);
    let mut by1 = y1.min(layer_h);
    let mut mask = None;

    if let Some(sel) = clip {
        match sel {
            Selection::Rect(sx, sy, sw, sh) => {
                bx0 = bx0.max(*sx);
                by0 = by0.max(*sy);
                bx1 = bx1.min(sx.saturating_add(*sw));
                by1 = by1.min(sy.saturating_add(*sh));
            }
            Selection::Region {
                width,
                height,
                mask: m,
                tight_bbox,
                ..
            } => {
                let rw = *width as i32;
                let rh = *height as i32;
                bx1 = bx1.min(rw);
                by1 = by1.min(rh);
                if let Some((tx, ty, tw, th)) = *tight_bbox {
                    bx0 = bx0.max(tx);
                    by0 = by0.max(ty);
                    bx1 = bx1.min(tx.saturating_add(tw));
                    by1 = by1.min(ty.saturating_add(th));
                }
                if m.matches_size(*width as usize, *height as usize) {
                    mask = Some(m.as_ref());
                } else {
                    return None;
                }
            }
        }
    }

    if bx1 <= bx0 || by1 <= by0 {
        None
    } else {
        Some(ClipLoopBounds {
            x0: bx0,
            y0: by0,
            x1: bx1,
            y1: by1,
            mask,
        })
    }
}

#[inline(always)]
fn clip_allows_point(clip: Option<&Selection>, ix: i32, iy: i32) -> bool {
    match clip {
        None => true,
        Some(Selection::Rect(sx, sy, sw, sh)) => {
            ix >= *sx && iy >= *sy && ix < sx.saturating_add(*sw) && iy < sy.saturating_add(*sh)
        }
        Some(Selection::Region {
            width,
            height,
            mask,
            ..
        }) => {
            if ix < 0 || iy < 0 || ix >= *width as i32 || iy >= *height as i32 {
                return false;
            }
            mask.get(ix as usize, iy as usize) != 0
        }
    }
}

#[inline(always)]
fn blend_premul_pixel_int(dst: &mut [u8], src: [u8; 4]) {
    let sa = src[3] as u32;
    if sa == 0 {
        return;
    }
    if sa == 255 {
        dst[0] = src[0];
        dst[1] = src[1];
        dst[2] = src[2];
        dst[3] = 255;
        return;
    }
    let inv = 255 - sa;
    dst[0] = (src[0] as u32 + div255(dst[0] as u32 * inv)).min(255) as u8;
    dst[1] = (src[1] as u32 + div255(dst[1] as u32 * inv)).min(255) as u8;
    dst[2] = (src[2] as u32 + div255(dst[2] as u32 * inv)).min(255) as u8;
    dst[3] = (sa + div255(dst[3] as u32 * inv)).min(255) as u8;
}

#[inline(always)]
fn effective_alpha(mask_a: u8, color_a: u8) -> u32 {
    if color_a == 255 {
        mask_a as u32
    } else {
        div255(mask_a as u32 * color_a as u32)
    }
}

/// Extra effective alpha needed to raise an already-applied `prev` coverage to `next`
/// without double-blending the same stroke color: `(next - prev) / (1 - prev)`.
#[inline(always)]
fn incremental_alpha(prev: u8, next: u8) -> u32 {
    if next <= prev || prev == 255 {
        return 0;
    }
    if prev == 0 {
        return next as u32;
    }
    let num = (next as u32 - prev as u32) * 255;
    let den = 255 - prev as u32;
    (num + den / 2) / den
}

#[inline(always)]
fn apply_brush_pixel_eff(
    dst: &mut [u8],
    color: [u8; 4],
    eff_a: u32,
    eraser: bool,
    alpha_lock: bool,
) {
    if eff_a == 0 || (alpha_lock && eraser) {
        return;
    }
    if !alpha_lock {
        if eraser {
            if eff_a == 255 {
                dst[0] = 0;
                dst[1] = 0;
                dst[2] = 0;
                dst[3] = 0;
            } else {
                let inv = 255 - eff_a;
                dst[0] = div255(dst[0] as u32 * inv) as u8;
                dst[1] = div255(dst[1] as u32 * inv) as u8;
                dst[2] = div255(dst[2] as u32 * inv) as u8;
                dst[3] = div255(dst[3] as u32 * inv) as u8;
            }
        } else if eff_a == 255 {
            dst[0] = color[0];
            dst[1] = color[1];
            dst[2] = color[2];
            dst[3] = 255;
        } else {
            let src = [
                div255(color[0] as u32 * eff_a) as u8,
                div255(color[1] as u32 * eff_a) as u8,
                div255(color[2] as u32 * eff_a) as u8,
                eff_a as u8,
            ];
            blend_premul_pixel_int(dst, src);
        }
        return;
    }
    if dst[3] == 0 {
        return;
    }
    let da = dst[3];
    let dr = unpremul_channel(dst[0], da) as u32;
    let dg = unpremul_channel(dst[1], da) as u32;
    let db = unpremul_channel(dst[2], da) as u32;
    let inv = 255 - eff_a;
    let r = div255(color[0] as u32 * eff_a + dr * inv) as u8;
    let g = div255(color[1] as u32 * eff_a + dg * inv) as u8;
    let b = div255(color[2] as u32 * eff_a + db * inv) as u8;
    dst[0] = div255(r as u32 * da as u32) as u8;
    dst[1] = div255(g as u32 * da as u32) as u8;
    dst[2] = div255(b as u32 * da as u32) as u8;
}

#[cfg(test)]
#[inline(always)]
fn apply_brush_pixel(dst: &mut [u8], color: [u8; 4], mask_a: u8, eraser: bool) {
    if mask_a == 0 {
        return;
    }
    let eff_a = effective_alpha(mask_a, color[3]);
    apply_brush_pixel_eff(dst, color, eff_a, eraser, false);
}

#[inline(always)]
fn unpremul_channel(c: u8, a: u8) -> u8 {
    if a == 0 {
        0
    } else if a == 255 {
        c
    } else {
        ((c as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8
    }
}

/// Alpha-lock aware brush blend. Straight `color`; `mask_a` is geometric coverage.
pub fn apply_brush_pixel_ex(
    dst: &mut [u8],
    color: [u8; 4],
    mask_a: u8,
    eraser: bool,
    alpha_lock: bool,
) {
    if mask_a == 0 || (alpha_lock && eraser) {
        return;
    }
    let eff_a = effective_alpha(mask_a, color[3]);
    apply_brush_pixel_eff(dst, color, eff_a, eraser, alpha_lock);
}

/// Falloff LUT for a fixed `(radius, hardness)` where `hardness = 0.0` is softest airbrush
/// and `hardness = 1.0` is a solid hard brush with 1px smooth anti-aliasing at the rim.
struct BrushFalloffCache {
    lut: [u8; 256],
}

impl BrushFalloffCache {
    fn new(radius: f64, hardness: f64) -> Self {
        let hard = hardness.clamp(0.0, 1.0);
        let r = radius.max(0.55);
        // Normalized rim fade width in `u = 1 - d/r` units:
        // at hard=1.0 -> 1px anti-aliased edge (`min(1.0 / r, 1.0)`),
        // at hard=0.0 -> full radius feathering (`1.0`).
        let aa_u = (1.0 / r).min(1.0);
        let fade_u = (1.0 - hard).max(aa_u);
        let power = 1.0 + 1.2 * (1.0 - hard);
        let mut lut = [0u8; 256];
        for (i, slot) in lut.iter_mut().enumerate() {
            let u = i as f64 / 255.0;
            let a_straight = if u <= 0.0 {
                0.0
            } else if u >= fade_u {
                1.0
            } else {
                (u / fade_u).powf(power).clamp(0.0, 1.0)
            };
            *slot = (a_straight * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        Self { lut }
    }

    #[inline(always)]
    fn sample_u8(&self, u: f64) -> u8 {
        if u <= 0.0 {
            return 0;
        }
        if u >= 1.0 {
            return self.lut[255];
        }
        let ui = (u * 255.0 + 0.5) as usize;
        self.lut[ui.min(255)]
    }
}

const BRUSH_SUBPIXEL_STEPS: usize = 4;
const BRUSH_SUBPIXEL_MASKS: usize = BRUSH_SUBPIXEL_STEPS * BRUSH_SUBPIXEL_STEPS;

struct BrushStampMask {
    rel_x0: i32,
    rel_y0: i32,
    width: i32,
    height: i32,
    key: u64,
    /// Pure geometric mask alpha `0..=255` (independent of paint color alpha).
    alpha: Vec<u8>,
}

impl BrushStampMask {
    fn empty() -> Self {
        Self {
            rel_x0: 0,
            rel_y0: 0,
            width: 0,
            height: 0,
            key: 0,
            alpha: Vec::new(),
        }
    }

    fn rebuild(&mut self, radius: f64, falloff: &BrushFalloffCache, qx: usize, qy: usize, key: u64) {
        // Minimum 0.55 so a 1px brush (radius 0.5) always covers the pixel under any subpixel center.
        let r = radius.max(0.55);
        let r2 = r * r;
        let inv_r = 1.0 / r;
        let cx = (qx as f64 + 0.5) / BRUSH_SUBPIXEL_STEPS as f64;
        let cy = (qy as f64 + 0.5) / BRUSH_SUBPIXEL_STEPS as f64;
        let x0 = (cx - r - 1.0).floor() as i32;
        let y0 = (cy - r - 1.0).floor() as i32;
        let x1 = (cx + r + 1.0).ceil() as i32;
        let y1 = (cy + r + 1.0).ceil() as i32;
        let width = (x1 - x0).max(0);
        let height = (y1 - y0).max(0);
        let len = (width * height) as usize;
        self.alpha.resize(len, 0);
        self.alpha.fill(0);
        self.rel_x0 = x0;
        self.rel_y0 = y0;
        self.width = width;
        self.height = height;
        self.key = key;

        for row in 0..height {
            let iy = y0 + row;
            let dy = iy as f64 + 0.5 - cy;
            let dy2 = dy * dy;
            if dy2 > r2 {
                continue;
            }
            let max_dx = (r2 - dy2).sqrt();
            let col_start = ((cx - max_dx - 0.5).floor() as i32 - x0).clamp(0, width);
            let col_end = ((cx + max_dx - 0.5).ceil() as i32 + 1 - x0).clamp(0, width);
            let row_base = (row * width) as usize;
            for col in col_start..col_end {
                let ix = x0 + col;
                let dx = ix as f64 + 0.5 - cx;
                let d2 = dx * dx + dy2;
                if d2 > r2 {
                    continue;
                }
                let u = (1.0 - d2.sqrt() * inv_r).clamp(0.0, 1.0);
                self.alpha[row_base + col as usize] = falloff.sample_u8(u);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum LastBrushCall {
    None,
    Stamp { x: f64, y: f64 },
    Spaced { end_x: f64, end_y: f64 },
}

/// Per-stroke max coverage so overlapping dabs of one stroke never accumulate opacity.
struct StrokeCoverage {
    width: usize,
    height: usize,
    tiles_per_row: usize,
    tiles: HashMap<usize, Box<[u8; SIDE * SIDE]>>,
    last_call: LastBrushCall,
    started_by_stamp: bool,
}

impl StrokeCoverage {
    fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            tiles_per_row: 0,
            tiles: HashMap::new(),
            last_call: LastBrushCall::None,
            started_by_stamp: false,
        }
    }

    fn reset(&mut self, width: usize, height: usize) {
        self.width = width;
        self.height = height;
        self.tiles_per_row = width.div_ceil(SIDE);
        self.tiles.clear();
    }

    fn ensure_size(&mut self, width: usize, height: usize) {
        if self.width != width || self.height != height {
            self.reset(width, height);
        }
    }

    fn tile_mut(&mut self, tile_idx: usize) -> &mut [u8; SIDE * SIDE] {
        self.tiles
            .entry(tile_idx)
            .or_insert_with(|| Box::new([0u8; SIDE * SIDE]))
    }
}

/// Reusable brush falloff + quantized subpixel mask cache (persisted across drag events in `AppState`).
pub struct BrushStampCache {
    key: u64,
    radius: f64,
    falloff: BrushFalloffCache,
    masks: [Option<BrushStampMask>; BRUSH_SUBPIXEL_MASKS],
    stroke: StrokeCoverage,
    #[cfg(test)]
    mask_builds: usize,
}

fn quantize_brush_radius(radius: f64) -> f64 {
    let step = if radius < 4.0 { 1.0 / 16.0 } else { 0.25 };
    (radius / step).round() * step
}

fn brush_cache_key(radius: f64, hardness: f64) -> u64 {
    let r = quantize_brush_radius(radius).to_bits();
    let h = hardness.to_bits();
    r.rotate_left(17) ^ h.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

impl BrushStampCache {
    pub fn new() -> Self {
        Self {
            key: 0,
            radius: 0.55,
            falloff: BrushFalloffCache::new(0.55, 0.85),
            masks: std::array::from_fn(|_| None),
            stroke: StrokeCoverage::new(),
            #[cfg(test)]
            mask_builds: 0,
        }
    }

    pub fn prepare(&mut self, radius: f64, hardness: f64) {
        let key = brush_cache_key(radius, hardness);
        if self.key == key {
            return;
        }
        self.key = key;
        self.radius = quantize_brush_radius(radius);
        self.falloff = BrushFalloffCache::new(self.radius, hardness);
    }

    #[inline(always)]
    fn quantized_index(cx: f64, cy: f64) -> (usize, usize, usize) {
        let fx = (cx - cx.floor()).clamp(0.0, 0.999_999);
        let fy = (cy - cy.floor()).clamp(0.0, 0.999_999);
        let qx = (fx * BRUSH_SUBPIXEL_STEPS as f64) as usize;
        let qy = (fy * BRUSH_SUBPIXEL_STEPS as f64) as usize;
        (qy * BRUSH_SUBPIXEL_STEPS + qx, qx, qy)
    }

    fn ensure_mask(&mut self, idx: usize, qx: usize, qy: usize) {
        let key = self.key;
        let radius = self.radius;
        let falloff = &self.falloff;
        let slot = &mut self.masks[idx];
        let needs_build = slot.as_ref().is_none_or(|m| m.key != key);
        if needs_build {
            let mask = slot.get_or_insert_with(BrushStampMask::empty);
            mask.rebuild(radius, falloff, qx, qy, key);
            #[cfg(test)]
            {
                self.mask_builds += 1;
            }
        }
    }

    #[cfg(test)]
    fn mask(&mut self, cx: f64, cy: f64) -> &BrushStampMask {
        let (idx, qx, qy) = Self::quantized_index(cx, cy);
        self.ensure_mask(idx, qx, qy);
        self.masks[idx].as_ref().expect("brush mask inserted")
    }

    fn with_mask_and_stroke<R>(
        &mut self,
        cx: f64,
        cy: f64,
        f: impl FnOnce(&BrushStampMask, &mut StrokeCoverage) -> R,
    ) -> R {
        let (idx, qx, qy) = Self::quantized_index(cx, cy);
        self.ensure_mask(idx, qx, qy);
        let mask = self.masks[idx].as_ref().expect("brush mask inserted");
        f(mask, &mut self.stroke)
    }
}

impl Default for BrushStampCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
fn stamp_circle_with_falloff(
    layer: &mut Layer,
    cx: f64,
    cy: f64,
    radius: f64,
    color: [u8; 4],
    eraser: bool,
    cache: &mut BrushStampCache,
    clip: Option<&Selection>,
) -> Option<DirtyRect> {
    stamp_circle_with_falloff_ex(layer, cx, cy, radius, color, eraser, cache, clip, false)
}

fn stamp_circle_with_mask(
    layer: &mut Layer,
    cx: f64,
    cy: f64,
    color: [u8; 4],
    eraser: bool,
    alpha_lock: bool,
    clip: Option<&Selection>,
    mask: &BrushStampMask,
    mut stroke: Option<&mut StrokeCoverage>,
) -> Option<DirtyRect> {
    let w = layer.width as i32;
    let h = layer.height as i32;
    let x0 = cx.floor() as i32 + mask.rel_x0;
    let y0 = cy.floor() as i32 + mask.rel_y0;
    let x1 = x0 + mask.width;
    let y1 = y0 + mask.height;

    let bounds = clip_loop_bounds(w, h, x0, y0, x1, y1, clip)?;
    let mask_w = mask.width as usize;

    for iy in bounds.y0..bounds.y1 {
        let mask_row = (iy - y0) as usize * mask_w;
        let cov = |ix: i32| mask.alpha[mask_row + (ix - x0) as usize];
        if let Some(s) = stroke.as_deref_mut() {
            bounds.paint_row_stroke(layer, iy, color, eraser, alpha_lock, s, cov);
        } else {
            bounds.paint_row_ex(layer, iy, color, eraser, alpha_lock, cov);
        }
    }
    Some((
        bounds.x0,
        bounds.y0,
        bounds.x1 - bounds.x0,
        bounds.y1 - bounds.y0,
    ))
}

#[cfg(test)]
fn stamp_circle_with_falloff_ex(
    layer: &mut Layer,
    cx: f64,
    cy: f64,
    radius: f64,
    color: [u8; 4],
    eraser: bool,
    cache: &mut BrushStampCache,
    clip: Option<&Selection>,
    alpha_lock: bool,
) -> Option<DirtyRect> {
    if radius <= 0.0 || color[3] == 0 {
        return None;
    }
    if alpha_lock && eraser {
        return None;
    }
    let mask = cache.mask(cx, cy);
    stamp_circle_with_mask(layer, cx, cy, color, eraser, alpha_lock, clip, mask, None)
}

/// `color` straight RGBA; composites with existing premultiplied canvas.
#[cfg(test)]
pub fn stamp_circle_cached(
    layer: &mut Layer,
    cx: f64,
    cy: f64,
    radius: f64,
    hardness: f64,
    color: [u8; 4],
    eraser: bool,
    clip: Option<&Selection>,
    cache: &mut BrushStampCache,
) -> Option<DirtyRect> {
    if radius <= 0.0 {
        return None;
    }
    cache.prepare(radius, hardness);
    stamp_circle_with_falloff(layer, cx, cy, radius, color, eraser, cache, clip)
}

fn brush_spacing(radius: f64, hardness: f64) -> f64 {
    let r = radius.max(0.55);
    let h = hardness.clamp(0.0, 1.0);
    // Keep chord sagitta < 0.25 px (`step <= sqrt(2 * r)`) so hard strokes never scallop while
    // large brushes stay fast (e.g. ~12px spacing at size=256 instead of sub-pixel dabs).
    let sagitta_bound = (2.0 * r).sqrt();
    let frac = 0.14 + 0.08 * h;
    (r * frac).min(sagitta_bound).max(0.35)
}

fn brush_stroke_step(radius: f64, hardness: f64) -> f64 {
    brush_spacing(radius, hardness)
}

/// Single-pass capsule SDF line rasterizer for the Line tool: exact uniform alpha even when
/// semi-transparent and O(area) regardless of line length.
#[cfg(test)]
pub fn draw_line_capsule(
    layer: &mut Layer,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    radius: f64,
    hardness: f64,
    color: [u8; 4],
    eraser: bool,
    clip: Option<&Selection>,
    cache: &mut BrushStampCache,
) -> Option<DirtyRect> {
    if radius <= 0.0 || color[3] == 0 {
        return None;
    }
    cache.prepare(radius, hardness);
    let r = radius.max(0.55);
    let r2 = r * r;
    let inv_r = 1.0 / r;

    let min_x = (x0.min(x1) - r - 1.0).floor() as i32;
    let min_y = (y0.min(y1) - r - 1.0).floor() as i32;
    let max_x = (x0.max(x1) + r + 1.0).ceil() as i32;
    let max_y = (y0.max(y1) + r + 1.0).ceil() as i32;

    let bounds = clip_loop_bounds(
        layer.width as i32,
        layer.height as i32,
        min_x,
        min_y,
        max_x,
        max_y,
        clip,
    )?;

    let vx = x1 - x0;
    let vy = y1 - y0;
    let seg_len2 = vx * vx + vy * vy;
    let inv_seg_len2 = if seg_len2 > 1e-12 {
        1.0 / seg_len2
    } else {
        0.0
    };
    let falloff = &cache.falloff;

    for iy in bounds.y0..bounds.y1 {
        let py = iy as f64 + 0.5;
        let apy = py - y0;
        bounds.paint_row(layer, iy, color, eraser, |ix| {
            let px = ix as f64 + 0.5;
            let apx = px - x0;
            let t = if inv_seg_len2 > 0.0 {
                ((apx * vx + apy * vy) * inv_seg_len2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let dx = apx - vx * t;
            let dy = apy - vy * t;
            let d2 = dx * dx + dy * dy;
            if d2 > r2 {
                return 0;
            }
            let u = (1.0 - d2.sqrt() * inv_r).clamp(0.0, 1.0);
            falloff.sample_u8(u)
        });
    }

    Some((
        bounds.x0,
        bounds.y0,
        bounds.x1 - bounds.x0,
        bounds.y1 - bounds.y0,
    ))
}

#[cfg(test)]
pub fn stroke_line_spaced_cached(
    layer: &mut Layer,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    radius: f64,
    hardness: f64,
    color: [u8; 4],
    eraser: bool,
    clip: Option<&Selection>,
    next_dab_distance: &mut f64,
    cache: &mut BrushStampCache,
) -> Option<DirtyRect> {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len = (dx * dx + dy * dy).sqrt();
    if !len.is_finite() || len <= 1e-9 {
        return None;
    }

    let spacing = brush_spacing(radius, hardness);
    if !next_dab_distance.is_finite() || *next_dab_distance <= 0.0 {
        *next_dab_distance = spacing;
    }

    cache.prepare(radius, hardness);
    let mut dirty = None;
    let mut d = *next_dab_distance;
    while d <= len {
        let t = d / len;
        let x = x0 + dx * t;
        let y = y0 + dy * t;
        dirty = union_dirty(
            dirty,
            stamp_circle_with_falloff(layer, x, y, radius, color, eraser, cache, clip),
        );
        d += spacing;
    }
    *next_dab_distance = d - len;
    dirty
}

#[cfg(test)]
pub fn stroke_quadratic_spaced_cached(
    layer: &mut Layer,
    x0: f64,
    y0: f64,
    cx: f64,
    cy: f64,
    x1: f64,
    y1: f64,
    radius: f64,
    hardness: f64,
    color: [u8; 4],
    eraser: bool,
    clip: Option<&Selection>,
    next_dab_distance: &mut f64,
    cache: &mut BrushStampCache,
) -> Option<DirtyRect> {
    let chord = ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt();
    let control_net = ((cx - x0).powi(2) + (cy - y0).powi(2)).sqrt()
        + ((x1 - cx).powi(2) + (y1 - cy).powi(2)).sqrt();
    let approx_len = (chord + control_net) * 0.5;
    if !approx_len.is_finite() || approx_len <= 1e-9 {
        return None;
    }

    let spacing = brush_spacing(radius, hardness);
    if !next_dab_distance.is_finite() || *next_dab_distance <= 0.0 {
        *next_dab_distance = spacing;
    }

    let subdivisions = (approx_len / (spacing * 0.5)).ceil().clamp(4.0, 4096.0) as usize;
    cache.prepare(radius, hardness);
    let mut dirty = None;
    let mut remaining = *next_dab_distance;
    let mut px = x0;
    let mut py = y0;

    for i in 1..=subdivisions {
        let t = i as f64 / subdivisions as f64;
        let mt = 1.0 - t;
        let qx = mt * mt * x0 + 2.0 * mt * t * cx + t * t * x1;
        let qy = mt * mt * y0 + 2.0 * mt * t * cy + t * t * y1;
        let sx = qx - px;
        let sy = qy - py;
        let seg_len = (sx * sx + sy * sy).sqrt();
        if seg_len.is_finite() && seg_len > 1e-9 {
            let mut d = remaining;
            while d <= seg_len {
                let u = d / seg_len;
                dirty = union_dirty(
                    dirty,
                    stamp_circle_with_falloff(
                        layer,
                        px + sx * u,
                        py + sy * u,
                        radius,
                        color,
                        eraser,
                        cache,
                        clip,
                    ),
                );
                d += spacing;
            }
            remaining = d - seg_len;
        }
        px = qx;
        py = qy;
    }

    *next_dab_distance = remaining;
    dirty
}

pub fn stamp_square(
    layer: &mut Layer,
    cx: f64,
    cy: f64,
    size: f64,
    color: [u8; 4],
    eraser: bool,
    clip: Option<&Selection>,
) -> Option<DirtyRect> {
    if size <= 0.0 || color[3] == 0 {
        return None;
    }
    let s = (size.floor() as i32).max(1);
    let ax = cx.floor() as i32;
    let ay = cy.floor() as i32;
    let x0 = ax - (s - 1) / 2;
    let y0 = ay - (s - 1) / 2;
    let x1 = x0 + s;
    let y1 = y0 + s;

    let bounds = clip_loop_bounds(
        layer.width as i32,
        layer.height as i32,
        x0,
        y0,
        x1,
        y1,
        clip,
    )?;
    let src = straight_to_premul_rgba(color[0], color[1], color[2], color[3]);

    for y in bounds.y0..bounds.y1 {
        for span in bounds.spans(y, bounds.x0, bounds.x1) {
            paint_square_span(layer, y, span, src, eraser);
        }
    }
    Some((
        bounds.x0,
        bounds.y0,
        bounds.x1 - bounds.x0,
        bounds.y1 - bounds.y0,
    ))
}

fn bresenham_visit(mut x0: i32, mut y0: i32, x1: i32, y1: i32, mut visit: impl FnMut(i32, i32)) {
    let dx = (x1 - x0).abs();
    let dy = (y1 - y0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx - dy;
    loop {
        visit(x0, y0);
        if x0 == x1 && y0 == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 > -dy {
            err -= dy;
            x0 += sx;
        }
        if e2 < dx {
            err += dx;
            y0 += sy;
        }
    }
}

#[inline]
fn read_pixel(pixels: &LayerPixels, idx: usize) -> [u8; 4] {
    let at = idx * 4;
    pixels[at..at + 4].try_into().unwrap()
}

fn unpremul_rgba(p: [u8; 4]) -> [u8; 4] {
    let a = p[3];
    if a == 0 {
        [0, 0, 0, 0]
    } else if a == 255 {
        p
    } else {
        [
            ((p[0] as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8,
            ((p[1] as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8,
            ((p[2] as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8,
            a,
        ]
    }
}

fn colors_match_straight(a: [u8; 4], b: [u8; 4], tol: i32) -> bool {
    let sa = unpremul_rgba(a);
    let sb = unpremul_rgba(b);
    (sa[0] as i32 - sb[0] as i32).abs() <= tol
        && (sa[1] as i32 - sb[1] as i32).abs() <= tol
        && (sa[2] as i32 - sb[2] as i32).abs() <= tol
        && (sa[3] as i32 - sb[3] as i32).abs() <= tol
}

fn paint_square_span(layer: &mut Layer, y: i32, span: Range<i32>, src: [u8; 4], eraser: bool) {
    let cols = span.start as usize..span.end as usize;
    if eraser {
        let inv = 255u32 - src[3] as u32;
        if inv == 255 {
            return;
        }
        edit_nonclear(layer, y as usize, cols, |_, dst| {
            if inv == 0 {
                dst.fill(0);
            } else {
                for channel in dst {
                    *channel = div255(*channel as u32 * inv) as u8;
                }
            }
        });
    } else {
        let row = y as usize * layer.width as usize;
        let range = (row + cols.start) * 4..(row + cols.end) * 4;
        layer.pixels.edit(range, |_, dst| {
            for px in dst.as_chunks_mut::<4>().0 {
                blend_premul_pixel_int(px, src);
            }
        });
    }
}

pub fn stroke_line_square(
    layer: &mut Layer,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    size: f64,
    color: [u8; 4],
    eraser: bool,
    clip: Option<&Selection>,
) -> Option<DirtyRect> {
    if size <= 0.0 || (!eraser && color[3] == 0) {
        return None;
    }
    let p0x = x0.floor() as i32;
    let p0y = y0.floor() as i32;
    let p1x = x1.floor() as i32;
    let p1y = y1.floor() as i32;
    let s = (size.floor() as i32).max(1);
    let before = (s - 1) / 2;
    let after = s - before;
    let bounds = clip_loop_bounds(
        layer.width as i32,
        layer.height as i32,
        p0x.min(p1x).saturating_sub(before),
        p0y.min(p1y).saturating_sub(before),
        p0x.max(p1x).saturating_add(after),
        p0y.max(p1y).saturating_add(after),
        clip,
    )?;

    // Bresenham is monotone on both axes. Record only the horizontal extent
    // of each center row that can reach the clip, excluding the first dab on drags.
    let first_y = p0y.min(p1y).max(bounds.y0 - (after - 1));
    let last_y = p0y.max(p1y).min((bounds.y1 - 1).saturating_add(before));
    let mut centers = vec![(i32::MAX, i32::MIN); (last_y - first_y + 1) as usize];
    let mut skip_first = p0x != p1x || p0y != p1y;
    bresenham_visit(p0x, p0y, p1x, p1y, |cx, cy| {
        if skip_first {
            skip_first = false;
            return;
        }
        if (first_y..=last_y).contains(&cy) {
            let row = &mut centers[(cy - first_y) as usize];
            row.0 = row.0.min(cx);
            row.1 = row.1.max(cx);
        }
    });

    // Only the skipped endpoint can leave an empty center row. Every output
    // row is a single interval: consecutive centers differ by at most one
    // pixel, and the first and last contributing rows give its two extremes.
    let first_y_used = first_y + i32::from(centers[0].0 > centers[0].1);
    let last = centers[centers.len() - 1];
    let last_y_used = last_y - i32::from(last.0 > last.1);
    let src = straight_to_premul_rgba(color[0], color[1], color[2], color[3]);
    let mut dirty = None;
    for y in bounds.y0..bounds.y1 {
        let top = first_y_used.max(y - (after - 1));
        let bottom = last_y_used.min(y.saturating_add(before));
        if top > bottom {
            continue;
        }
        let a = centers[(top - first_y) as usize];
        let b = centers[(bottom - first_y) as usize];
        let left = bounds.x0.max(a.0.min(b.0).saturating_sub(before));
        let right = bounds.x1.min(a.1.max(b.1).saturating_add(after));
        if left >= right {
            continue;
        }
        for span in bounds.spans(y, left, right) {
            dirty = union_dirty(dirty, Some((span.start, y, span.end - span.start, 1)));
            paint_square_span(layer, y, span, src, eraser);
        }
    }
    dirty
}

/// Expand the AA frontier without a document- or bounding-box-sized visited mask.
/// Only core pixels block expansion; selected fringe is re-evaluated on delete.
struct Fringe {
    seen: RegionMask,
    pending: Vec<(usize, usize)>,
    width: usize,
    height: usize,
}

impl Fringe {
    fn around_core(
        mask: &RegionMask,
        (width, height): (usize, usize),
        (x0, y0, x1, y1): (usize, usize, usize, usize),
    ) -> Self {
        let mut fringe = Self {
            seen: RegionMask::new(width, height),
            pending: Vec::new(),
            width,
            height,
        };
        for y in y0..y1 {
            for (a, b, value) in mask.spans(y, x0, x1) {
                if value != 1 {
                    continue;
                }
                if a > 0 {
                    fringe.enqueue(mask, a - 1, y);
                }
                if b < width {
                    fringe.enqueue(mask, b, y);
                }
                for ny in [y.wrapping_sub(1), y + 1] {
                    if ny < height {
                        mask.gaps(ny, a, b, true, |l, r| {
                            for nx in l..r {
                                fringe.enqueue(mask, nx, ny);
                            }
                        });
                    }
                }
            }
        }
        fringe
    }

    fn enqueue(&mut self, mask: &RegionMask, x: usize, y: usize) {
        if mask.get(x, y) != 1 && self.seen.get(x, y) == 0 {
            self.seen.insert(y, x, x + 1, 1);
            self.pending.push((x, y));
        }
    }

    fn expand(&mut self, mask: &RegionMask, x: usize, y: usize) {
        for (nx, ny) in [
            (x.wrapping_sub(1), y),
            (x + 1, y),
            (x, y.wrapping_sub(1)),
            (x, y + 1),
        ] {
            if nx < self.width && ny < self.height {
                self.enqueue(mask, nx, ny);
            }
        }
    }
}

/// Queue one seed per matching run, even when that run crosses a tile boundary.
fn enqueue_matching_runs_opt(
    layer: &Layer,
    sample: Option<&[u8]>,
    w: usize,
    y: usize,
    cols: Range<usize>,
    stack: &mut Vec<(usize, usize)>,
    matches: impl Fn(usize, [u8; 4]) -> bool,
) {
    let mut in_span = false;
    if let Some(buf) = sample {
        let base = y * w;
        for cx in cols {
            let i = (base + cx) * 4;
            let px = [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]];
            let ok = matches(cx, px);
            if ok && !in_span {
                stack.push((cx, y));
            }
            in_span = ok;
        }
    } else {
        layer.pixels.row(y, cols, false, |x, bytes| {
            for (cx, &px) in (x..).zip(bytes.as_chunks::<4>().0) {
                let ok = matches(cx, px);
                if ok && !in_span {
                    stack.push((cx, y));
                }
                in_span = ok;
            }
        });
    }
}

fn flood_select_core(
    layer: &Layer,
    x: u32,
    y: u32,
    tolerance: u8,
    contiguous: bool,
    sample_source: Option<&[u8]>,
) -> (RegionMask, Option<DirtyRect>) {
    let w = layer.width as usize;
    let h = layer.height as usize;
    let mut mask = RegionMask::new(w, h);
    if x >= layer.width || y >= layer.height {
        return (mask, None);
    }
    let sample = match sample_source {
        Some(buf) => {
            if buf.len() != w * h * 4 {
                return (mask, None);
            }
            Some(buf)
        }
        None => None,
    };
    let start = read_sample_pixel(layer, sample, w, x as usize, y as usize);
    let tol = tolerance as i32;
    let matches_at = |cx: usize, cy: usize| {
        colors_match_straight(read_sample_pixel(layer, sample, w, cx, cy), start, tol)
    };

    if contiguous {
        let mut stack = vec![(x as usize, y as usize)];
        while let Some((sx, sy)) = stack.pop() {
            if mask.get(sx, sy) != 0 || !matches_at(sx, sy) {
                continue;
            }
            let mut lx = sx;
            while lx > 0 && mask.get(lx - 1, sy) == 0 && matches_at(lx - 1, sy) {
                lx -= 1;
            }
            let mut rx = sx;
            while rx + 1 < w && mask.get(rx + 1, sy) == 0 && matches_at(rx + 1, sy) {
                rx += 1;
            }
            mask.insert(sy, lx, rx + 1, 1);
            for ny in [sy.checked_sub(1), (sy + 1 < h).then_some(sy + 1)]
                .into_iter()
                .flatten()
            {
                mask.gaps(ny, lx, rx + 1, false, |a, b| {
                    enqueue_matching_runs_opt(
                        layer,
                        sample,
                        w,
                        ny,
                        a..b,
                        &mut stack,
                        |_, px| colors_match_straight(px, start, tol),
                    );
                });
            }
        }
    } else {
        for sy in 0..h {
            let mut run_start = None;
            for sx in 0..w {
                let ok = matches_at(sx, sy);
                match (run_start, ok) {
                    (None, true) => run_start = Some(sx),
                    (Some(a), false) => {
                        mask.insert(sy, a, sx, 1);
                        run_start = None;
                    }
                    _ => {}
                }
            }
            if let Some(a) = run_start {
                mask.insert(sy, a, w, 1);
            }
        }
    }

    if tolerance > 0 && (start[3] == 255 || start[3] == 0) {
        let (x, y, bw, bh) = mask
            .tight_bbox()
            .expect("valid seed belongs to its own core");
        let bounds = (x as usize, y as usize, (x + bw) as usize, (y + bh) as usize);
        let mut fringe = Fringe::around_core(&mask, (w, h), bounds);
        for ring in 1..=2 {
            for (fx, fy) in std::mem::take(&mut fringe.pending) {
                let keep = if start[3] == 255 {
                    matches!(
                        estimate_opaque_boundary_coverage(
                            &layer.pixels,
                            |nx, ny| mask.get(nx, ny) == 1,
                            w,
                            h,
                            fx,
                            fy,
                            start,
                        ),
                        Some((_, t)) if t < 0.50
                    )
                } else {
                    matches!(layer.pixels[(fy * w + fx) * 4 + 3], 1..=127)
                };
                if keep {
                    mask.insert(fy, fx, fx + 1, 2);
                    if ring == 1 {
                        fringe.expand(&mask, fx, fy);
                    }
                }
            }
        }
    }

    let bbox = mask.tight_bbox();
    (mask, bbox)
}

/// Connected pixels matching `layer[(x,y)]` within `tolerance` (straight RGBA).
/// The selected scanlines double as the visited set; the layer stays immutable.
/// When `tolerance > 0` on opaque or transparent seeds, extends a 2-ring antialiased fringe (`2`)
/// up to the 50% coverage edge while keeping core pixels marked as `1`.
#[allow(dead_code)]
pub fn flood_select_mask(
    layer: &Layer,
    x: u32,
    y: u32,
    tolerance: u8,
) -> (RegionMask, Option<DirtyRect>) {
    flood_select_core(layer, x, y, tolerance, true, None)
}

/// Uses `hint` when present (caller must guarantee it matches `mask`), else scans the mask.
#[cfg(test)]
pub fn region_tight_bbox_or_hint(
    mask: &RegionMask,
    width: u32,
    height: u32,
    hint: Option<(i32, i32, i32, i32)>,
) -> Option<(i32, i32, i32, i32)> {
    if let Some(b) = hint {
        return Some(b);
    }
    region_tight_bbox(mask, width, height)
}

/// Tight integer bounds `(x, y, w, h)` of all non-zero mask cells.
pub fn region_tight_bbox(mask: &RegionMask, width: u32, height: u32) -> Option<DirtyRect> {
    if !mask.matches_size(width as usize, height as usize) {
        return None;
    }
    mask.tight_bbox()
}

/// Copy premultiplied RGBA from `layer` into a `bw`×`bh` buffer; only pixels where `mask` is non-zero at doc coords.
pub fn copy_region_masked(
    layer: &Layer,
    mask: &RegionMask,
    bx: i32,
    by: i32,
    bw: i32,
    bh: i32,
) -> Vec<u8> {
    let mut out = vec![0; bw.max(0) as usize * bh.max(0) as usize * 4];
    let Some((x, y, w, h)) = clip_dirty_to_layer(layer, bx, by, bw, bh) else {
        return out;
    };
    for sy in y..y + h {
        for (a, b, _) in mask.spans(sy as usize, x as usize, (x + w) as usize) {
            let src = (sy as usize * layer.width as usize + a) * 4;
            let dst = ((sy - by) as usize * bw as usize + (a as i32 - bx) as usize) * 4;
            let len = (b - a) * 4;
            layer.pixels.read_into(src, &mut out[dst..dst + len]);
        }
    }
    out
}

pub fn copy_region_selection(
    layer: &Layer,
    mask: &RegionMask,
    bx: i32,
    by: i32,
    bw: i32,
    bh: i32,
    seed_color: Option<[u8; 4]>,
) -> Vec<u8> {
    let mut out = copy_region_masked(layer, mask, bx, by, bw, bh);
    let Some(start) = seed_color.filter(|s| s[3] == 255) else {
        return out;
    };
    let Some((x, y, w, h)) = clip_dirty_to_layer(layer, bx, by, bw, bh) else {
        return out;
    };
    for sy in y..y + h {
        for (a, b, value) in mask.spans(sy as usize, x as usize, (x + w) as usize) {
            if value != 2 {
                continue;
            }
            for sx in a..b {
                if let Some((_, t)) = estimate_opaque_boundary_coverage(
                    &layer.pixels,
                    |nx, ny| mask.get(nx, ny) == 1,
                    layer.width as usize,
                    layer.height as usize,
                    sx,
                    sy as usize,
                    start,
                ) {
                    let alpha = ((1.0 - t) * 255.0).round().clamp(0.0, 255.0) as u8;
                    let px = straight_to_premul_rgba(start[0], start[1], start[2], alpha);
                    let oi = ((sy - by) as usize * bw as usize + (sx as i32 - bx) as usize) * 4;
                    out[oi..oi + 4].copy_from_slice(&px);
                }
            }
        }
    }
    out
}

/// Clearing an already transparent tile must not allocate a copy of it.
fn edit_nonclear(
    layer: &mut Layer,
    y: usize,
    cols: Range<usize>,
    mut visit: impl FnMut(usize, &mut [u8]),
) {
    let width = layer.width as usize;
    for part in tile_spans(cols) {
        if !tile_is_clear(layer, part.start, y) {
            let start = (y * width + part.start) * 4;
            layer.pixels.edit(start..start + part.len() * 4, |_, dst| {
                visit(part.start, dst);
            });
        }
    }
}

fn apply_fringe_updates(pixels: &mut LayerPixels, updates: &[(usize, [u8; 4])]) {
    for run in updates.chunk_by(|a, b| a.0 + 1 == b.0) {
        let start = run[0].0 * 4;
        pixels.edit(start..start + run.len() * 4, |at, dst| {
            let src = &run[(at - start) / 4..];
            for (px, &(_, color)) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src) {
                *px = color;
            }
        });
    }
}

pub fn clear_region_masked_rect(
    layer: &mut Layer,
    mask: &RegionMask,
    bx: i32,
    by: i32,
    bw: i32,
    bh: i32,
) {
    let w = layer.width as usize;
    let h = layer.height as usize;
    if !mask.matches_size(w, h) || bw <= 0 || bh <= 0 {
        return;
    }
    let x0 = bx.max(0) as usize;
    let y0 = by.max(0) as usize;
    let x1 = (bx + bw).min(layer.width as i32).max(0) as usize;
    let y1 = (by + bh).min(layer.height as i32).max(0) as usize;
    for y in y0..y1 {
        for (a, b, _) in mask.spans(y, x0, x1) {
            edit_nonclear(layer, y, a..b, |_, dst| dst.fill(0));
        }
    }
}

/// Clear a region selection from `layer`. When `seed_color` is provided (Magic Select with
/// `tolerance > 0`), unmixes antialiased boundary pixels against `seed_color` so deleting
/// inside soft strokes leaves smooth semi-transparent edges instead of pale halo flecks.
pub fn clear_region_selection(
    layer: &mut Layer,
    mask: &RegionMask,
    bx: i32,
    by: i32,
    bw: i32,
    bh: i32,
    seed_color: Option<[u8; 4]>,
) {
    let Some(start) = seed_color else {
        clear_region_masked_rect(layer, mask, bx, by, bw, bh);
        return;
    };
    let w = layer.width as usize;
    let h = layer.height as usize;
    if !mask.matches_size(w, h) || bw <= 0 || bh <= 0 {
        return;
    }
    let x0 = bx.max(0) as usize;
    let y0 = by.max(0) as usize;
    let x1 = (bx + bw).min(layer.width as i32).max(0) as usize;
    let y1 = (by + bh).min(layer.height as i32).max(0) as usize;
    if x1 <= x0 || y1 <= y0 {
        return;
    }

    if start[3] == 255 {
        // Evaluate the selected rings against the original layer before changing any pixels.
        // Unmixing is limited to selected pixels (mask != 0) so Delete never alters pixels
        // outside the selection.
        let mut fringe = Fringe::around_core(mask, (w, h), (x0, y0, x1, y1));
        let mut fringe_updates: Vec<(usize, [u8; 4])> = Vec::new();
        for expand_below in [0.75, 0.55, 0.0] {
            for (fx, fy) in std::mem::take(&mut fringe.pending) {
                if mask.get(fx, fy) == 0 {
                    continue;
                }
                let idx = fy * w + fx;
                if let Some((best_l, t)) = estimate_opaque_boundary_coverage(
                    &layer.pixels,
                    |nx, ny| mask.get(nx, ny) == 1,
                    w,
                    h,
                    fx,
                    fy,
                    start,
                ) {
                    let alpha = (t * 255.0).round().clamp(0.0, 255.0) as u8;
                    let new_px = straight_to_premul_rgba(best_l[0], best_l[1], best_l[2], alpha);
                    fringe_updates.push((idx, new_px));
                    if t < expand_below {
                        fringe.expand(mask, fx, fy);
                    }
                } else if mask.get(fx, fy) == 2 && layer.pixels[idx * 4 + 3] == 255 {
                    fringe_updates.push((idx, [0; 4]));
                }
            }
        }

        for y in y0..y1 {
            for (a, b, value) in mask.spans(y, x0, x1) {
                edit_nonclear(layer, y, a..b, |col, dst| {
                    if value == 1 {
                        dst.fill(0);
                        return;
                    }
                    // Selected fringe outside the reached rings (e.g. on another layer).
                    for (x, px) in (col..).zip(dst.as_chunks_mut::<4>().0) {
                        if fringe.seen.get(x, y) == 0 && px[3] == 255 {
                            px.fill(0);
                        }
                    }
                });
            }
        }
        apply_fringe_updates(&mut layer.pixels, &fringe_updates);
    } else if start[3] == 0 {
        for y in y0..y1 {
            for (a, b, value) in mask.spans(y, x0, x1) {
                edit_nonclear(layer, y, a..b, |_, dst| {
                    for px in dst.as_chunks_mut::<4>().0 {
                        if value == 1 || px[3] == 255 {
                            px.fill(0);
                        }
                    }
                });
            }
        }
    } else {
        clear_region_masked_rect(layer, mask, bx, by, bw, bh);
    }
}

fn blend_dst_over_premul(dst: [u8; 4], src: [u8; 4]) -> [u8; 4] {
    let inv_da = 255u32 - dst[3] as u32;
    if inv_da == 0 {
        return dst;
    }
    [
        (dst[0] as u32 + div255(src[0] as u32 * inv_da)).min(255) as u8,
        (dst[1] as u32 + div255(src[1] as u32 * inv_da)).min(255) as u8,
        (dst[2] as u32 + div255(src[2] as u32 * inv_da)).min(255) as u8,
        (dst[3] as u32 + div255(src[3] as u32 * inv_da)).min(255) as u8,
    ]
}

/// Estimate whether an opaque boundary pixel `orig` is an antialiased transition between the
/// seed background color `start` and a nearby non-core opaque stroke pixel `best_l`, returning
/// `Some((best_l, t))` where `t` is the stroke coverage in `[0.0, 0.98)`.
/// Only core pixels are skipped as background, not selected fringe.
fn estimate_opaque_boundary_coverage(
    pixels: &LayerPixels,
    is_core: impl Fn(usize, usize) -> bool,
    w: usize,
    h: usize,
    x: usize,
    y: usize,
    start: [u8; 4],
) -> Option<([u8; 4], f32)> {
    let orig = read_pixel(pixels, y * w + x);
    if orig[3] != 255 {
        return None;
    }

    let x0 = x.saturating_sub(2);
    let y0 = y.saturating_sub(2);
    let x1 = (x + 2).min(w - 1);
    let y1 = (y + 2).min(h - 1);
    let mut best_l = orig;
    let mut best_dist2: i32 = -1;
    for ny in y0..=y1 {
        pixels.row(ny, x0..x1 + 1, true, |col, bytes| {
            for (nx, &px) in (col..).zip(bytes.as_chunks::<4>().0) {
                if px[3] != 255 || is_core(nx, ny) {
                    continue;
                }
                let dr = px[0] as i32 - start[0] as i32;
                let dg = px[1] as i32 - start[1] as i32;
                let db = px[2] as i32 - start[2] as i32;
                let d2 = dr * dr + dg * dg + db * db;
                if d2 > best_dist2 {
                    best_dist2 = d2;
                    best_l = px;
                }
            }
        });
    }
    if best_dist2 < 16 * 16 {
        return None;
    }

    let dr = best_l[0] as f32 - start[0] as f32;
    let dg = best_l[1] as f32 - start[1] as f32;
    let db = best_l[2] as f32 - start[2] as f32;
    let vr = orig[0] as f32 - start[0] as f32;
    let vg = orig[1] as f32 - start[1] as f32;
    let vb = orig[2] as f32 - start[2] as f32;
    let denom = dr * dr + dg * dg + db * db;
    if denom < 1.0 {
        return None;
    }
    let t = ((vr * dr + vg * dg + vb * db) / denom).clamp(0.0, 1.0);
    if t >= 0.98 {
        return None;
    }
    let pr = start[0] as f32 + t * dr;
    let pg = start[1] as f32 + t * dg;
    let pb = start[2] as f32 + t * db;
    let residual = (orig[0] as f32 - pr)
        .abs()
        .max((orig[1] as f32 - pg).abs())
        .max((orig[2] as f32 - pb).abs());
    if residual > 24.0 {
        return None;
    }

    Some((best_l, t))
}

/// Estimate whether an opaque boundary pixel `orig` is an antialiased transition between the
/// filled background color `start` and a nearby opaque stroke core `L`, and if so replace the
/// `start` share with `fill_bg_rgb` while keeping the stroke's exact coverage `t`.
fn dehalo_opaque_boundary_pixel(
    pixels: &LayerPixels,
    visited: &[u8],
    w: usize,
    h: usize,
    x: usize,
    y: usize,
    start: [u8; 4],
    fill_bg_rgb: [u8; 3],
) -> Option<([u8; 4], f32)> {
    let (best_l, t) = estimate_opaque_boundary_coverage(
        pixels,
        |nx, ny| visited[ny * w + nx] == 1,
        w,
        h,
        x,
        y,
        start,
    )?;
    let inv = 1.0 - t;
    let nr = (t * best_l[0] as f32 + inv * fill_bg_rgb[0] as f32)
        .round()
        .clamp(0.0, 255.0) as u8;
    let ng = (t * best_l[1] as f32 + inv * fill_bg_rgb[1] as f32)
        .round()
        .clamp(0.0, 255.0) as u8;
    let nb = (t * best_l[2] as f32 + inv * fill_bg_rgb[2] as f32)
        .round()
        .clamp(0.0, 255.0) as u8;
    Some(([nr, ng, nb, 255], t))
}

/// One workspace for successive fills. Large one-off fills must not pin their peak
/// allocations for the rest of the session.
#[derive(Default)]
pub struct FillScratch {
    visited: Vec<u8>,
    stack: Vec<(usize, usize)>,
    ring1: Vec<(usize, usize)>,
    ring2: Vec<(usize, usize)>,
    fringe_updates: Vec<(usize, [u8; 4])>,
}

impl FillScratch {
    fn reset(&mut self, width: usize, height: usize, bounds: (usize, usize, usize, usize)) {
        // Both fringe rings can contain visited pixels that did not need repainting.
        let (x0, y0, x1, y1) = bounds;
        if self.visited.len() >= width * height {
            let left = x0.saturating_sub(2);
            let right = (x1 + 3).min(width);
            for y in y0.saturating_sub(2)..(y1 + 3).min(height) {
                self.visited[y * width + left..y * width + right].fill(0);
            }
        }
        fn recycle<T>(items: &mut Vec<T>) {
            if items.capacity() * size_of::<T>() > 1024 * 1024 {
                *items = Vec::new();
            } else {
                items.clear();
            }
        }
        recycle(&mut self.stack);
        recycle(&mut self.ring1);
        recycle(&mut self.ring2);
        recycle(&mut self.fringe_updates);
    }
}

#[cfg(test)]
fn flood_fill(
    layer: &mut Layer,
    x: u32,
    y: u32,
    fill_premul: [u8; 4],
    tolerance: u8,
    clip: Option<&Selection>,
) -> Option<DirtyRect> {
    flood_fill_with_scratch(
        layer,
        (x, y),
        fill_premul,
        tolerance,
        clip,
        &mut FillScratch::default(),
        |_, _| {},
    )
}

/// Report scanline spans and antialiased fringe pixels before mutating the layer.
#[allow(dead_code)]
pub fn flood_fill_with_scratch(
    layer: &mut Layer,
    seed: (u32, u32),
    fill_premul: [u8; 4],
    tolerance: u8,
    clip: Option<&Selection>,
    scratch: &mut FillScratch,
    capture: impl FnMut(&Layer, DirtyRect),
) -> Option<DirtyRect> {
    flood_fill_core(
        layer,
        seed,
        fill_premul,
        tolerance,
        true,
        None,
        clip,
        false,
        scratch,
        capture,
    )
}

#[allow(clippy::too_many_arguments)]
fn flood_fill_core(
    layer: &mut Layer,
    (x, y): (u32, u32),
    fill_premul: [u8; 4],
    tolerance: u8,
    contiguous: bool,
    sample_source: Option<&[u8]>,
    clip: Option<&Selection>,
    alpha_lock: bool,
    scratch: &mut FillScratch,
    mut capture: impl FnMut(&Layer, DirtyRect),
) -> Option<DirtyRect> {
    let w = layer.width as usize;
    let h = layer.height as usize;
    if x >= layer.width || y >= layer.height {
        return None;
    }
    if fill_premul[3] == 0 {
        return None;
    }
    let sample = match sample_source {
        Some(buf) => {
            if buf.len() != w * h * 4 {
                return None;
            }
            Some(buf)
        }
        None => None,
    };
    let clip_bounds = clip_loop_bounds(w as i32, h as i32, 0, 0, w as i32, h as i32, clip)?;
    if !clip_allows_point(clip, x as i32, y as i32) {
        return None;
    }
    let start = read_sample_pixel(layer, sample, w, x as usize, y as usize);
    let tol = tolerance as i32;
    if fill_premul[3] == 255 && start == fill_premul {
        return None;
    }
    if scratch.visited.len() < w * h {
        scratch.visited = vec![0; w * h];
    }
    let FillScratch {
        visited,
        stack,
        ring1,
        ring2,
        fringe_updates,
    } = scratch;
    let visited = &mut visited[..w * h];
    stack.clear();

    let mut min_x = w as i32;
    let mut min_y = h as i32;
    let mut max_x = -1i32;
    let mut max_y = -1i32;

    let matches_at = |cx: usize, cy: usize| {
        colors_match_straight(read_sample_pixel(layer, sample, w, cx, cy), start, tol)
    };

    if contiguous {
        stack.push((x as usize, y as usize));
        while let Some((sx, sy)) = stack.pop() {
            if visited[sy * w + sx] != 0 || !matches_at(sx, sy) {
                continue;
            }
            let mut span = None;
            for s in clip_bounds.spans(sy as i32, clip_bounds.x0, clip_bounds.x1) {
                if s.start <= sx as i32 && (sx as i32) < s.end {
                    span = Some(s);
                    break;
                }
                if s.start > sx as i32 {
                    break;
                }
            }
            let Some(span) = span else {
                continue;
            };
            let span_start = span.start as usize;
            let span_end = span.end as usize;
            let mut lx = sx;
            while lx > span_start && visited[sy * w + lx - 1] == 0 && matches_at(lx - 1, sy) {
                lx -= 1;
            }
            let mut rx = sx;
            while rx + 1 < span_end && visited[sy * w + rx + 1] == 0 && matches_at(rx + 1, sy) {
                rx += 1;
            }
            let row = sy * w;
            visited[row + lx..=row + rx].fill(1);
            capture(layer, (lx as i32, sy as i32, (rx - lx + 1) as i32, 1));
            min_x = min_x.min(lx as i32);
            max_x = max_x.max(rx as i32);
            min_y = min_y.min(sy as i32);
            max_y = max_y.max(sy as i32);

            for ny in [sy.checked_sub(1), (sy + 1 < h).then_some(sy + 1)]
                .into_iter()
                .flatten()
            {
                for s in clip_bounds.spans(ny as i32, lx as i32, (rx + 1) as i32) {
                    let a = s.start as usize;
                    let b = s.end as usize;
                    enqueue_matching_runs_opt(layer, sample, w, ny, a..b, stack, |cx, px| {
                        visited[ny * w + cx] == 0 && colors_match_straight(px, start, tol)
                    });
                }
            }
        }
    } else {
        for sy in clip_bounds.y0..clip_bounds.y1 {
            for s in clip_bounds.spans(sy, clip_bounds.x0, clip_bounds.x1) {
                let a = s.start as usize;
                let b = s.end as usize;
                let mut cx = a;
                while cx < b {
                    if !matches_at(cx, sy as usize) {
                        cx += 1;
                        continue;
                    }
                    let run_start = cx;
                    while cx < b && matches_at(cx, sy as usize) {
                        cx += 1;
                    }
                    let row = sy as usize * w;
                    visited[row + run_start..row + cx].fill(1);
                    capture(
                        layer,
                        (run_start as i32, sy, (cx - run_start) as i32, 1),
                    );
                    min_x = min_x.min(run_start as i32);
                    max_x = max_x.max((cx - 1) as i32);
                    min_y = min_y.min(sy);
                    max_y = max_y.max(sy);
                }
            }
        }
    }

    if max_x < min_x {
        scratch.reset(w, h, (0, 0, 0, 0));
        return None;
    }

    let scan_x0 = min_x as usize;
    let scan_y0 = min_y as usize;
    let scan_x1 = max_x as usize;
    let scan_y1 = max_y as usize;

    let fill_bg_rgb = if fill_premul[3] == 255 {
        [fill_premul[0], fill_premul[1], fill_premul[2]]
    } else {
        let mut tmp = start;
        blend_premul_pixel_int(&mut tmp, fill_premul);
        [tmp[0], tmp[1], tmp[2]]
    };

    if tolerance > 0 && (start[3] == 255 || start[3] == 0) {
        for sy in scan_y0..=scan_y1 {
            let row = sy * w;
            for sx in scan_x0..=scan_x1 {
                if visited[row + sx] != 1 {
                    continue;
                }
                let neighbors = [
                    sx.checked_sub(1).map(|nx| (nx, sy)),
                    (sx + 1 < w).then_some((sx + 1, sy)),
                    sy.checked_sub(1).map(|ny| (sx, ny)),
                    (sy + 1 < h).then_some((sx, sy + 1)),
                ];
                for (nx, ny) in neighbors.into_iter().flatten() {
                    let nidx = ny * w + nx;
                    if visited[nidx] == 0 && clip_allows_point(clip, nx as i32, ny as i32) {
                        visited[nidx] = 2;
                        ring1.push((nx, ny));
                    }
                }
            }
        }

        if start[3] == 0 {
            for &(fx, fy) in ring1.iter() {
                let idx = fy * w + fx;
                let orig = read_pixel(&layer.pixels, idx);
                if orig[3] > 0 && orig[3] < 255 {
                    let new_px = if alpha_lock {
                        let mut px = orig;
                        blend_premul_alpha_lock(&mut px, fill_premul);
                        px
                    } else {
                        blend_dst_over_premul(orig, fill_premul)
                    };
                    fringe_updates.push((idx, new_px));
                    min_x = min_x.min(fx as i32);
                    max_x = max_x.max(fx as i32);
                    min_y = min_y.min(fy as i32);
                    max_y = max_y.max(fy as i32);
                    if orig[3] < 180 {
                        let neighbors = [
                            fx.checked_sub(1).map(|nx| (nx, fy)),
                            (fx + 1 < w).then_some((fx + 1, fy)),
                            fy.checked_sub(1).map(|ny| (fx, ny)),
                            (fy + 1 < h).then_some((fx, fy + 1)),
                        ];
                        for (nx, ny) in neighbors.into_iter().flatten() {
                            let nidx = ny * w + nx;
                            if visited[nidx] == 0 && clip_allows_point(clip, nx as i32, ny as i32) {
                                visited[nidx] = 3;
                                ring2.push((nx, ny));
                            }
                        }
                    }
                }
            }
            for &(fx, fy) in ring2.iter() {
                let idx = fy * w + fx;
                let orig = read_pixel(&layer.pixels, idx);
                if orig[3] > 0 && orig[3] < 255 {
                    let new_px = if alpha_lock {
                        let mut px = orig;
                        blend_premul_alpha_lock(&mut px, fill_premul);
                        px
                    } else {
                        blend_dst_over_premul(orig, fill_premul)
                    };
                    fringe_updates.push((idx, new_px));
                    min_x = min_x.min(fx as i32);
                    max_x = max_x.max(fx as i32);
                    min_y = min_y.min(fy as i32);
                    max_y = max_y.max(fy as i32);
                }
            }
        } else {
            for &(fx, fy) in ring1.iter() {
                if let Some((new_px, t)) = dehalo_opaque_boundary_pixel(
                    &layer.pixels,
                    visited,
                    w,
                    h,
                    fx,
                    fy,
                    start,
                    fill_bg_rgb,
                ) {
                    let idx = fy * w + fx;
                    fringe_updates.push((idx, new_px));
                    min_x = min_x.min(fx as i32);
                    max_x = max_x.max(fx as i32);
                    min_y = min_y.min(fy as i32);
                    max_y = max_y.max(fy as i32);
                    if t < 0.60 {
                        let neighbors = [
                            fx.checked_sub(1).map(|nx| (nx, fy)),
                            (fx + 1 < w).then_some((fx + 1, fy)),
                            fy.checked_sub(1).map(|ny| (fx, ny)),
                            (fy + 1 < h).then_some((fx, fy + 1)),
                        ];
                        for (nx, ny) in neighbors.into_iter().flatten() {
                            let nidx = ny * w + nx;
                            if visited[nidx] == 0 && clip_allows_point(clip, nx as i32, ny as i32) {
                                visited[nidx] = 3;
                                ring2.push((nx, ny));
                            }
                        }
                    }
                }
            }
            for &(fx, fy) in ring2.iter() {
                if let Some((new_px, _)) = dehalo_opaque_boundary_pixel(
                    &layer.pixels,
                    visited,
                    w,
                    h,
                    fx,
                    fy,
                    start,
                    fill_bg_rgb,
                ) {
                    let idx = fy * w + fx;
                    fringe_updates.push((idx, new_px));
                    min_x = min_x.min(fx as i32);
                    max_x = max_x.max(fx as i32);
                    min_y = min_y.min(fy as i32);
                    max_y = max_y.max(fy as i32);
                }
            }
        }
    }

    // Also smoothly preserve faint antialiased pixels that fell inside `tolerance` (`visited == 1`).
    if tolerance > 0 && start[3] == 255 {
        for sy in scan_y0..=scan_y1 {
            let row = sy * w;
            for sx in scan_x0..=scan_x1 {
                let idx = row + sx;
                if visited[idx] != 1 {
                    continue;
                }
                let pi = idx * 4;
                if layer.pixels[pi..pi + 4] != start {
                    if let Some((new_px, _)) = dehalo_opaque_boundary_pixel(
                        &layer.pixels,
                        visited,
                        w,
                        h,
                        sx,
                        sy,
                        start,
                        fill_bg_rgb,
                    ) {
                        fringe_updates.push((idx, new_px));
                        visited[idx] = 4;
                    }
                }
            }
        }
    }

    // The fringe can cross into tiles outside every interior span.
    for &(idx, _) in fringe_updates.iter() {
        capture(layer, ((idx % w) as i32, (idx / w) as i32, 1, 1));
    }
    // Edit only interior runs: a sparse fill can leave whole tiles in its bbox untouched.
    for sy in scan_y0..=scan_y1 {
        let mut idx = sy * w + scan_x0;
        let end = sy * w + scan_x1 + 1;
        while idx < end {
            if visited[idx] != 1 {
                idx += 1;
                continue;
            }
            let first = idx;
            while idx < end && visited[idx] == 1 {
                idx += 1;
            }
            if alpha_lock {
                let x_start = first % w;
                let x_end = (idx - 1) % w + 1;
                for cols in tile_spans(x_start..x_end) {
                    if tile_is_clear(layer, cols.start, sy) {
                        continue;
                    }
                    let range = (sy * w + cols.start) * 4..(sy * w + cols.end) * 4;
                    layer.pixels.edit(range, |_, dst| {
                        for px in dst.as_chunks_mut::<4>().0 {
                            if px[3] != 0 {
                                blend_premul_alpha_lock(px, fill_premul);
                            }
                        }
                    });
                }
            } else {
                layer.pixels.edit(first * 4..idx * 4, |_, dst| {
                    for px in dst.as_chunks_mut::<4>().0 {
                        if start[3] == 0 && tolerance > 0 && matches!(px[3], 1..=254) {
                            *px = blend_dst_over_premul(*px, fill_premul);
                        } else {
                            blend_premul_pixel_int(px, fill_premul);
                        }
                    }
                });
            }
        }
    }

    apply_fringe_updates(&mut layer.pixels, fringe_updates);
    scratch.reset(w, h, (scan_x0, scan_y0, scan_x1, scan_y1));

    Some((min_x, min_y, max_x - min_x + 1, max_y - min_y + 1))
}

pub fn copy_rect(layer: &Layer, x: i32, y: i32, rw: i32, rh: i32) -> Vec<u8> {
    let mut out = vec![0u8; (rw.max(0) * rh.max(0) * 4) as usize];
    if rw <= 0 || rh <= 0 {
        return out;
    }
    let lw = layer.width as i32;
    let lh = layer.height as i32;
    let col_start = (-x).max(0);
    let col_end = (lw - x).min(rw);
    let row_start = (-y).max(0);
    let row_end = (lh - y).min(rh);
    if col_end <= col_start || row_end <= row_start {
        return out;
    }
    let span_bytes = ((col_end - col_start) * 4) as usize;
    for row in row_start..row_end {
        let li = layer.idx((x + col_start) as u32, (y + row) as u32);
        let oi = ((row * rw + col_start) * 4) as usize;
        layer.pixels.read_into(li, &mut out[oi..oi + span_bytes]);
    }
    out
}

pub fn clear_rect(layer: &mut Layer, x: i32, y: i32, rw: i32, rh: i32) {
    let Some((x0, y0, cw, ch)) = clip_dirty_to_layer(layer, x, y, rw, rh) else {
        return;
    };
    let cols = x0 as usize..(x0 + cw) as usize;
    for row in y0..y0 + ch {
        edit_nonclear(layer, row as usize, cols.clone(), |_, dst| dst.fill(0));
    }
}

pub fn paste_rect(layer: &mut Layer, x: i32, y: i32, rw: i32, rh: i32, data: &[u8]) {
    if rw <= 0 || rh <= 0 {
        return;
    }
    let lw = layer.width as i32;
    let lh = layer.height as i32;
    let col_start = (-x).max(0);
    let col_end = (lw - x).min(rw);
    let row_start = (-y).max(0);
    let row_end = (lh - y).min(rh);
    if col_end <= col_start || row_end <= row_start {
        return;
    }
    let src = data.as_chunks::<4>().0;
    let left = (x + col_start) as usize;
    let width = (col_end - col_start) as usize;
    for row in row_start..row_end {
        let first = row as usize * rw as usize + col_start as usize;
        let count = src.len().saturating_sub(first).min(width);
        if count == 0 {
            break;
        }
        let dest_row = (y + row) as usize * lw as usize;
        for cols in tile_spans(left..left + count) {
            let offset = first + (cols.start - left);
            let source = &src[offset..offset + cols.len()];
            if source.iter().all(|px| px[3] == 0) {
                continue;
            }
            let start = (dest_row + cols.start) * 4;
            layer.pixels.edit(start..start + cols.len() * 4, |_, dst| {
                for (px, &color) in dst.as_chunks_mut::<4>().0.iter_mut().zip(source) {
                    blend_premul_pixel_int(px, color);
                }
            });
        }
    }
}

/// Single-pass SDF rectangle (filled or outlined) — fast and uniform alpha with no corner/interior overlap buildup.
#[cfg(test)]
pub fn draw_rect_outline(
    layer: &mut Layer,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    radius: f64,
    hardness: f64,
    color: [u8; 4],
    filled: bool,
    eraser: bool,
    clip: Option<&Selection>,
    cache: &mut BrushStampCache,
) -> Option<DirtyRect> {
    if radius <= 0.0 || color[3] == 0 {
        return None;
    }
    cache.prepare(radius, hardness);
    let r = radius.max(0.55);
    let inv_r = 1.0 / r;
    let min_x = x0.min(x1);
    let max_x = x0.max(x1);
    let min_y = y0.min(y1);
    let max_y = y0.max(y1);

    // Filled rectangles stay inside the dragged box with crisp corners.
    // Outlined rectangles keep the brush-radius stroke around the edges.
    let (bx0, by0, bx1, by1) = if filled {
        (
            min_x.floor() as i32,
            min_y.floor() as i32,
            max_x.ceil() as i32 + 1,
            max_y.ceil() as i32 + 1,
        )
    } else {
        (
            (min_x - r - 1.0).floor() as i32,
            (min_y - r - 1.0).floor() as i32,
            (max_x + r + 1.0).ceil() as i32,
            (max_y + r + 1.0).ceil() as i32,
        )
    };

    let bounds = clip_loop_bounds(
        layer.width as i32,
        layer.height as i32,
        bx0,
        by0,
        bx1,
        by1,
        clip,
    )?;

    let falloff = &cache.falloff;

    for iy in bounds.y0..bounds.y1 {
        let py = iy as f64 + 0.5;
        let dy_out = (min_y - py).max(0.0).max(py - max_y);
        let dy_in = (py - min_y).min(max_y - py);
        bounds.paint_row(layer, iy, color, eraser, |ix| {
            let px = ix as f64 + 0.5;
            let dx_out = (min_x - px).max(0.0).max(px - max_x);
            if filled {
                if px >= min_x && px <= max_x && py >= min_y && py <= max_y {
                    255u8
                } else {
                    0
                }
            } else {
                let d = if dx_out > 0.0 || dy_out > 0.0 {
                    (dx_out * dx_out + dy_out * dy_out).sqrt()
                } else {
                    let dx_in = (px - min_x).min(max_x - px);
                    dx_in.min(dy_in).max(0.0)
                };
                if d >= r {
                    return 0;
                }
                falloff.sample_u8((1.0 - d * inv_r).clamp(0.0, 1.0))
            }
        });
    }

    Some((
        bounds.x0,
        bounds.y0,
        bounds.x1 - bounds.x0,
        bounds.y1 - bounds.y0,
    ))
}

/// Ramanujan's second approximation for ellipse circumference (a, b = semi-axes).
fn ellipse_perimeter_approx(a: f64, b: f64) -> f64 {
    let a = a.abs();
    let b = b.abs();
    if a < 1e-9 || b < 1e-9 {
        return 0.0;
    }
    let (maj, min) = if a >= b { (a, b) } else { (b, a) };
    let h = ((maj - min) / (maj + min)).powi(2);
    std::f64::consts::PI * (maj + min) * (1.0 + 3.0 * h / (10.0 + (4.0 - 3.0 * h).sqrt()))
}

/// Number of angular steps for previewing an outlined ellipse.
pub fn ellipse_outline_segment_count(rx: f64, ry: f64, brush_radius: f64, hardness: f64) -> i32 {
    let perim = ellipse_perimeter_approx(rx, ry);
    let step = brush_stroke_step(brush_radius, hardness);
    ((perim / step).ceil() as i32).clamp(8, 48_000)
}

/// Closest-point signed distance to an axis-aligned ellipse centered at the origin.
/// Negative values are inside the ellipse. Solves the Lagrange-multiplier equation
/// `u²rx²/(s+D)² + v²ry²/s² = 1` with a safeguarded Newton iteration, which stays
/// accurate for interior points near the major axis where angular Newton stalls.
fn ellipse_signed_distance(px: f64, py: f64, rx: f64, ry: f64) -> f64 {
    let rx = rx.abs().max(1e-12);
    let ry = ry.abs().max(1e-12);
    if (rx - ry).abs() <= 1e-12 {
        return (px * px + py * py).sqrt() - rx;
    }
    let (rx, ry, px, py) = if rx >= ry {
        (rx, ry, px, py)
    } else {
        (ry, rx, py, px)
    };
    let u = px.abs();
    let v = py.abs();
    if u < 1e-12 && v < 1e-12 {
        return -ry;
    }
    let inside = (u / rx) * (u / rx) + (v / ry) * (v / ry) < 1.0;
    let dist = if v < 1e-12 {
        let d = rx * rx - ry * ry;
        if u * rx >= d {
            (u - rx).abs()
        } else {
            let x = u * rx * rx / d;
            let y = ry * (1.0 - (x / rx) * (x / rx)).max(0.0).sqrt();
            ((x - u) * (x - u) + y * y).sqrt()
        }
    } else if u < 1e-12 {
        (v - ry).abs()
    } else {
        let d = rx * rx - ry * ry;
        let a = u * u * rx * rx;
        let b = v * v * ry * ry;
        let s0 = (a.sqrt() - d).max(0.0);
        let mut lo = s0.max(b.sqrt());
        let mut hi = if a < d * d {
            (b / (1.0 - a / (d * d))).sqrt()
        } else {
            (a + b).sqrt()
        };
        if hi <= lo {
            hi = lo * 1.000001 + 1e-12;
        }
        let mut s = lo;
        for _ in 0..16 {
            let sp = s + d;
            let h = a / (sp * sp) + b / (s * s) - 1.0;
            if h > 0.0 {
                lo = s;
            } else {
                hi = s;
            }
            if hi - lo <= 1e-7 * s.max(1e-12) {
                break;
            }
            let hp = -2.0 * a / (sp * sp * sp) - 2.0 * b / (s * s * s);
            let nxt = if hp != 0.0 { s - h / hp } else { 0.5 * (lo + hi) };
            s = if nxt > lo && nxt < hi {
                nxt
            } else {
                0.5 * (lo + hi)
            };
        }
        let x = u * rx * rx / (s + d);
        let y = v * ry * ry / s;
        ((x - u) * (x - u) + (y - v) * (y - v)).sqrt()
    };
    if inside {
        -dist
    } else {
        dist
    }
}

fn ellipse_fill_coverage(signed_d: f64) -> u8 {
    // 1px anti-aliased rim; interior stays fully covered and does not expand by brush radius.
    if signed_d <= -0.5 {
        255
    } else if signed_d >= 0.5 {
        0
    } else {
        ((0.5 - signed_d) * 255.0).round().clamp(0.0, 255.0) as u8
    }
}

/// Fast ellipse coverage: uses the implicit equation to skip deep interior/exterior pixels
/// and only runs the closest-point solver inside the 1px fill rim or brush-radius outline band.
#[allow(clippy::too_many_arguments)]
fn ellipse_pixel_coverage(
    px: f64,
    py: f64,
    cx: f64,
    cy: f64,
    rx: f64,
    ry: f64,
    rmin: f64,
    r: f64,
    inv_r: f64,
    falloff: &BrushFalloffCache,
    aa: bool,
    wants_fill: bool,
    wants_outline: bool,
) -> (u8, u8) {
    let u = (px - cx).abs();
    let v = (py - cy).abs();
    let q = (u / rx) * (u / rx) + (v / ry) * (v / ry);
    let f = q - 1.0;
    let sqrt_q = q.sqrt();
    let fill_band = if aa { 1.0 / rmin } else { 0.0 };
    let outline_band = if wants_outline { 2.0 * r / rmin } else { 0.0 };
    let need_fill_sdf = wants_fill && aa && f >= -fill_band && f <= sqrt_q / rmin;
    let need_outline_sdf = wants_outline && f >= -outline_band && f <= 2.0 * r * sqrt_q / rmin;
    let mut fc = 0u8;
    let mut sc = 0u8;
    if wants_fill && !need_fill_sdf {
        if aa {
            if f < -fill_band {
                fc = 255;
            }
        } else if f <= 0.0 {
            fc = 255;
        }
    }
    if need_fill_sdf || need_outline_sdf {
        let signed_d = ellipse_signed_distance(px - cx, py - cy, rx, ry);
        if wants_fill && need_fill_sdf {
            fc = if aa {
                ellipse_fill_coverage(signed_d)
            } else if signed_d <= 0.0 {
                255
            } else {
                0
            };
        }
        if wants_outline && need_outline_sdf {
            let d = signed_d.abs();
            sc = if d >= r {
                0
            } else if aa {
                falloff.sample_u8((1.0 - d * inv_r).clamp(0.0, 1.0))
            } else {
                255
            };
        }
    }
    (fc, sc)
}

/// Single-pass SDF ellipse (filled or outlined) — fast, uniform stroke width, and uniform alpha.
#[cfg(test)]
pub fn draw_ellipse(
    layer: &mut Layer,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    radius: f64,
    hardness: f64,
    color: [u8; 4],
    filled: bool,
    eraser: bool,
    clip: Option<&Selection>,
    cache: &mut BrushStampCache,
) -> Option<DirtyRect> {
    if radius <= 0.0 || color[3] == 0 {
        return None;
    }
    let cx = (x0 + x1) * 0.5;
    let cy = (y0 + y1) * 0.5;
    let rx = (x1 - x0).abs() * 0.5;
    let ry = (y1 - y0).abs() * 0.5;
    if rx < 0.25 || ry < 0.25 {
        return None;
    }
    cache.prepare(radius, hardness);
    let r = radius.max(0.55);
    let inv_r = 1.0 / r;

    let pad = if filled { 1.0 } else { r + 1.0 };
    let bx0 = (cx - rx - pad).floor() as i32;
    let bx1 = (cx + rx + pad).ceil() as i32;
    let by0 = (cy - ry - pad).floor() as i32;
    let by1 = (cy + ry + pad).ceil() as i32;

    let bounds = clip_loop_bounds(
        layer.width as i32,
        layer.height as i32,
        bx0,
        by0,
        bx1,
        by1,
        clip,
    )?;

    let falloff = &cache.falloff;
    let rmin = rx.min(ry);

    for iy in bounds.y0..bounds.y1 {
        let py = iy as f64 + 0.5;
        bounds.paint_row(layer, iy, color, eraser, |ix| {
            let (fc, sc) = ellipse_pixel_coverage(
                ix as f64 + 0.5,
                py,
                cx,
                cy,
                rx,
                ry,
                rmin,
                r,
                inv_r,
                falloff,
                true,
                filled,
                !filled,
            );
            if filled {
                fc
            } else {
                sc
            }
        });
    }

    Some((
        bounds.x0,
        bounds.y0,
        bounds.x1 - bounds.x0,
        bounds.y1 - bounds.y0,
    ))
}

/// Sample composite buffer (premul) at integer pixel → straight RGBA for UI.
/// Returns `None` if `(x, y)` is outside the canvas.
pub fn sample_composite_premul(
    comp: &[u8],
    width: u32,
    height: u32,
    x: i32,
    y: i32,
) -> Option<[u8; 4]> {
    if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
        return None;
    }
    let idx = ((y as u32 * width + x as u32) * 4) as usize;
    let pr = comp[idx];
    let pg = comp[idx + 1];
    let pb = comp[idx + 2];
    let pa = comp[idx + 3];
    if pa == 0 {
        return Some([0, 0, 0, 0]);
    }
    if pa == 255 {
        return Some([pr, pg, pb, 255]);
    }
    Some([
        ((pr as u32 * 255 + pa as u32 / 2) / pa as u32).min(255) as u8,
        ((pg as u32 * 255 + pa as u32 / 2) / pa as u32).min(255) as u8,
        ((pb as u32 * 255 + pa as u32 / 2) / pa as u32).min(255) as u8,
        pa,
    ])
}

fn scale_straight_opacity(color: [u8; 4], opacity: f64) -> [u8; 4] {
    let o = opacity.clamp(0.0, 1.0);
    let mut out = color;
    out[3] = ((color[3] as f64) * o).round().clamp(0.0, 255.0) as u8;
    out
}

fn lerp_f64(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t.clamp(0.0, 1.0)
}

fn blend_premul_alpha_lock(dst: &mut [u8], src: [u8; 4]) {
    if dst[3] == 0 || src[3] == 0 {
        return;
    }
    let da = dst[3];
    let sa = src[3] as u32;
    let inv = 255 - sa;
    let dr = unpremul_channel(dst[0], da) as u32;
    let dg = unpremul_channel(dst[1], da) as u32;
    let db = unpremul_channel(dst[2], da) as u32;
    let sr = unpremul_channel(src[0], src[3]) as u32;
    let sg = unpremul_channel(src[1], src[3]) as u32;
    let sb = unpremul_channel(src[2], src[3]) as u32;
    let r = div255(sr * sa + dr * inv) as u8;
    let g = div255(sg * sa + dg * inv) as u8;
    let b = div255(sb * sa + db * inv) as u8;
    dst[0] = div255(r as u32 * da as u32) as u8;
    dst[1] = div255(g as u32 * da as u32) as u8;
    dst[2] = div255(b as u32 * da as u32) as u8;
}

fn paint_premul_pixel(dst: &mut [u8], src: [u8; 4], alpha_lock: bool) {
    if alpha_lock {
        blend_premul_alpha_lock(dst, src);
    } else {
        blend_premul_pixel_int(dst, src);
    }
}

pub fn stamp_circle_ex(
    layer: &mut Layer,
    cx: f64,
    cy: f64,
    radius: f64,
    hardness: f64,
    color: [u8; 4],
    eraser: bool,
    opacity_scale: f64,
    alpha_lock: bool,
    clip: Option<&Selection>,
    cache: &mut BrushStampCache,
) -> Option<DirtyRect> {
    if radius <= 0.0 || (alpha_lock && eraser) {
        return None;
    }
    let color = scale_straight_opacity(color, opacity_scale);
    if color[3] == 0 {
        return None;
    }
    cache.prepare(radius, hardness);
    let lw = layer.width as usize;
    let lh = layer.height as usize;
    let continuation = matches!(
        cache.stroke.last_call,
        LastBrushCall::Spaced { end_x, end_y }
            if (end_x - cx).abs() <= 1e-6 && (end_y - cy).abs() <= 1e-6
    ) && cache.stroke.width == lw
        && cache.stroke.height == lh;
    if continuation {
        cache.stroke.started_by_stamp = false;
    } else {
        cache.stroke.reset(lw, lh);
        cache.stroke.started_by_stamp = true;
    }
    let dirty = cache.with_mask_and_stroke(cx, cy, |mask, stroke| {
        stamp_circle_with_mask(
            layer,
            cx,
            cy,
            color,
            eraser,
            alpha_lock,
            clip,
            mask,
            Some(stroke),
        )
    });
    cache.stroke.last_call = LastBrushCall::Stamp { x: cx, y: cy };
    dirty
}

pub fn stroke_line_spaced_ex(
    layer: &mut Layer,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    radius: f64,
    hardness: f64,
    color: [u8; 4],
    eraser: bool,
    opacity_start: f64,
    opacity_end: f64,
    radius_end: Option<f64>,
    alpha_lock: bool,
    clip: Option<&Selection>,
    next_dab_distance: &mut f64,
    cache: &mut BrushStampCache,
) -> Option<DirtyRect> {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len = (dx * dx + dy * dy).sqrt();
    if !len.is_finite() || len <= 1e-9 || (alpha_lock && eraser) {
        return None;
    }
    let r1 = radius_end.unwrap_or(radius);
    let spacing = brush_spacing(radius.max(r1), hardness);
    let lw = layer.width as usize;
    let lh = layer.height as usize;
    if !next_dab_distance.is_finite() || *next_dab_distance <= 0.0 {
        if cache.stroke.started_by_stamp && cache.stroke.width == lw && cache.stroke.height == lh {
            cache.stroke.started_by_stamp = false;
        } else {
            cache.stroke.reset(lw, lh);
            cache.stroke.started_by_stamp = false;
        }
        *next_dab_distance = spacing;
    } else {
        cache.stroke.ensure_size(lw, lh);
    }
    let mut dirty = None;
    let mut d = *next_dab_distance;
    while d <= len {
        let t = d / len;
        let r = lerp_f64(radius, r1, t);
        let opacity = lerp_f64(opacity_start, opacity_end, t);
        let dab = scale_straight_opacity(color, opacity);
        if r > 0.0 && dab[3] > 0 {
            cache.prepare(r, hardness);
            let x = x0 + dx * t;
            let y = y0 + dy * t;
            dirty = union_dirty(
                dirty,
                cache.with_mask_and_stroke(x, y, |mask, stroke| {
                    stamp_circle_with_mask(
                        layer,
                        x,
                        y,
                        dab,
                        eraser,
                        alpha_lock,
                        clip,
                        mask,
                        Some(stroke),
                    )
                }),
            );
        }
        d += brush_spacing(r.max(0.55), hardness);
    }
    *next_dab_distance = d - len;
    cache.stroke.last_call = LastBrushCall::Spaced { end_x: x1, end_y: y1 };
    dirty
}

pub fn stroke_quadratic_spaced_ex(
    layer: &mut Layer,
    x0: f64,
    y0: f64,
    cx: f64,
    cy: f64,
    x1: f64,
    y1: f64,
    radius: f64,
    hardness: f64,
    color: [u8; 4],
    eraser: bool,
    opacity_start: f64,
    opacity_end: f64,
    radius_end: Option<f64>,
    alpha_lock: bool,
    clip: Option<&Selection>,
    next_dab_distance: &mut f64,
    cache: &mut BrushStampCache,
) -> Option<DirtyRect> {
    let chord = ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt();
    let control_net =
        ((cx - x0).powi(2) + (cy - y0).powi(2)).sqrt() + ((x1 - cx).powi(2) + (y1 - cy).powi(2)).sqrt();
    let approx_len = (chord + control_net) * 0.5;
    if !approx_len.is_finite() || approx_len <= 1e-9 || (alpha_lock && eraser) {
        return None;
    }
    let r1 = radius_end.unwrap_or(radius);
    let spacing = brush_spacing(radius.max(r1), hardness);
    let lw = layer.width as usize;
    let lh = layer.height as usize;
    if !next_dab_distance.is_finite() || *next_dab_distance <= 0.0 {
        if cache.stroke.started_by_stamp && cache.stroke.width == lw && cache.stroke.height == lh {
            cache.stroke.started_by_stamp = false;
        } else {
            cache.stroke.reset(lw, lh);
            cache.stroke.started_by_stamp = false;
        }
        *next_dab_distance = spacing;
    } else {
        cache.stroke.ensure_size(lw, lh);
    }
    let subdivisions = (approx_len / (spacing * 0.5)).ceil().clamp(4.0, 4096.0) as usize;
    let mut dirty = None;
    let mut remaining = *next_dab_distance;
    let mut px = x0;
    let mut py = y0;
    let mut traveled = 0.0;
    for i in 1..=subdivisions {
        let t = i as f64 / subdivisions as f64;
        let mt = 1.0 - t;
        let qx = mt * mt * x0 + 2.0 * mt * t * cx + t * t * x1;
        let qy = mt * mt * y0 + 2.0 * mt * t * cy + t * t * y1;
        let sx = qx - px;
        let sy = qy - py;
        let seg_len = (sx * sx + sy * sy).sqrt();
        if seg_len.is_finite() && seg_len > 1e-9 {
            let mut d = remaining;
            while d <= seg_len {
                let u = d / seg_len;
                let along = ((traveled + d) / approx_len).clamp(0.0, 1.0);
                let r = lerp_f64(radius, r1, along);
                let opacity = lerp_f64(opacity_start, opacity_end, along);
                let dab = scale_straight_opacity(color, opacity);
                if r > 0.0 && dab[3] > 0 {
                    cache.prepare(r, hardness);
                    let x = px + sx * u;
                    let y = py + sy * u;
                    dirty = union_dirty(
                        dirty,
                        cache.with_mask_and_stroke(x, y, |mask, stroke| {
                            stamp_circle_with_mask(
                                layer,
                                x,
                                y,
                                dab,
                                eraser,
                                alpha_lock,
                                clip,
                                mask,
                                Some(stroke),
                            )
                        }),
                    );
                }
                d += brush_spacing(r.max(0.55), hardness);
            }
            remaining = d - seg_len;
            traveled += seg_len;
        }
        px = qx;
        py = qy;
    }
    *next_dab_distance = remaining;
    cache.stroke.last_call = LastBrushCall::Spaced { end_x: x1, end_y: y1 };
    dirty
}

fn paint_square_span_ex(
    layer: &mut Layer,
    y: i32,
    span: Range<i32>,
    src: [u8; 4],
    eraser: bool,
    alpha_lock: bool,
) {
    if alpha_lock && eraser {
        return;
    }
    if !alpha_lock {
        paint_square_span(layer, y, span, src, eraser);
        return;
    }
    let cols = span.start as usize..span.end as usize;
    let row = y as usize * layer.width as usize;
    for part in tile_spans(cols) {
        if tile_is_clear(layer, part.start, y as usize) {
            continue;
        }
        let range = (row + part.start) * 4..(row + part.end) * 4;
        layer.pixels.edit(range, |_, dst| {
            for px in dst.as_chunks_mut::<4>().0 {
                blend_premul_alpha_lock(px, src);
            }
        });
    }
}

pub fn stamp_square_ex(
    layer: &mut Layer,
    cx: f64,
    cy: f64,
    size: f64,
    color: [u8; 4],
    eraser: bool,
    alpha_lock: bool,
    clip: Option<&Selection>,
) -> Option<DirtyRect> {
    if size <= 0.0 || color[3] == 0 || (alpha_lock && eraser) {
        return None;
    }
    if !alpha_lock {
        return stamp_square(layer, cx, cy, size, color, eraser, clip);
    }
    let s = (size.floor() as i32).max(1);
    let ax = cx.floor() as i32;
    let ay = cy.floor() as i32;
    let x0 = ax - (s - 1) / 2;
    let y0 = ay - (s - 1) / 2;
    let bounds = clip_loop_bounds(
        layer.width as i32,
        layer.height as i32,
        x0,
        y0,
        x0 + s,
        y0 + s,
        clip,
    )?;
    let src = straight_to_premul_rgba(color[0], color[1], color[2], color[3]);
    for y in bounds.y0..bounds.y1 {
        for span in bounds.spans(y, bounds.x0, bounds.x1) {
            paint_square_span_ex(layer, y, span, src, eraser, true);
        }
    }
    Some((
        bounds.x0,
        bounds.y0,
        bounds.x1 - bounds.x0,
        bounds.y1 - bounds.y0,
    ))
}

pub fn stroke_line_square_ex(
    layer: &mut Layer,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    size: f64,
    color: [u8; 4],
    eraser: bool,
    alpha_lock: bool,
    clip: Option<&Selection>,
) -> Option<DirtyRect> {
    if !alpha_lock {
        return stroke_line_square(layer, x0, y0, x1, y1, size, color, eraser, clip);
    }
    if size <= 0.0 || eraser || color[3] == 0 {
        return None;
    }
    let p0x = x0.floor() as i32;
    let p0y = y0.floor() as i32;
    let p1x = x1.floor() as i32;
    let p1y = y1.floor() as i32;
    let s = (size.floor() as i32).max(1);
    let before = (s - 1) / 2;
    let after = s - before;
    let bounds = clip_loop_bounds(
        layer.width as i32,
        layer.height as i32,
        p0x.min(p1x).saturating_sub(before),
        p0y.min(p1y).saturating_sub(before),
        p0x.max(p1x).saturating_add(after),
        p0y.max(p1y).saturating_add(after),
        clip,
    )?;
    let first_y = p0y.min(p1y).max(bounds.y0 - (after - 1));
    let last_y = p0y.max(p1y).min((bounds.y1 - 1).saturating_add(before));
    if last_y < first_y {
        return None;
    }
    let mut centers = vec![(i32::MAX, i32::MIN); (last_y - first_y + 1) as usize];
    let mut skip_first = p0x != p1x || p0y != p1y;
    bresenham_visit(p0x, p0y, p1x, p1y, |cx, cy| {
        if skip_first {
            skip_first = false;
            return;
        }
        if (first_y..=last_y).contains(&cy) {
            let row = &mut centers[(cy - first_y) as usize];
            row.0 = row.0.min(cx);
            row.1 = row.1.max(cx);
        }
    });
    let first_y_used = first_y + i32::from(centers[0].0 > centers[0].1);
    let last = centers[centers.len() - 1];
    let last_y_used = last_y - i32::from(last.0 > last.1);
    let src = straight_to_premul_rgba(color[0], color[1], color[2], color[3]);
    let mut dirty = None;
    for y in bounds.y0..bounds.y1 {
        let top = first_y_used.max(y - (after - 1));
        let bottom = last_y_used.min(y.saturating_add(before));
        if top > bottom {
            continue;
        }
        let a = centers[(top - first_y) as usize];
        let b = centers[(bottom - first_y) as usize];
        let left = bounds.x0.max(a.0.min(b.0).saturating_sub(before));
        let right = bounds.x1.min(a.1.max(b.1).saturating_add(after));
        if left >= right {
            continue;
        }
        for span in bounds.spans(y, left, right) {
            dirty = union_dirty(dirty, Some((span.start, y, span.end - span.start, 1)));
            paint_square_span_ex(layer, y, span, src, false, true);
        }
    }
    dirty
}

pub fn paste_rect_ex(layer: &mut Layer, x: i32, y: i32, rw: i32, rh: i32, data: &[u8], alpha_lock: bool) {
    if !alpha_lock {
        paste_rect(layer, x, y, rw, rh, data);
        return;
    }
    if rw <= 0 || rh <= 0 {
        return;
    }
    let lw = layer.width as i32;
    let lh = layer.height as i32;
    let col_start = (-x).max(0);
    let col_end = (lw - x).min(rw);
    let row_start = (-y).max(0);
    let row_end = (lh - y).min(rh);
    if col_end <= col_start || row_end <= row_start {
        return;
    }
    let src = data.as_chunks::<4>().0;
    let left = (x + col_start) as usize;
    let width = (col_end - col_start) as usize;
    for row in row_start..row_end {
        let first = row as usize * rw as usize + col_start as usize;
        let count = src.len().saturating_sub(first).min(width);
        if count == 0 {
            break;
        }
        let dest_row = (y + row) as usize * lw as usize;
        for cols in tile_spans(left..left + count) {
            if tile_is_clear(layer, cols.start, (y + row) as usize) {
                continue;
            }
            let offset = first + (cols.start - left);
            let source = &src[offset..offset + cols.len()];
            if source.iter().all(|px| px[3] == 0) {
                continue;
            }
            let start = (dest_row + cols.start) * 4;
            layer.pixels.edit(start..start + cols.len() * 4, |_, dst| {
                for (px, &color) in dst.as_chunks_mut::<4>().0.iter_mut().zip(source) {
                    blend_premul_alpha_lock(px, color);
                }
            });
        }
    }
}

fn draw_line_capsule_ex(
    layer: &mut Layer,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    radius: f64,
    hardness: f64,
    color: [u8; 4],
    aa: bool,
    clip: Option<&Selection>,
    alpha_lock: bool,
    cache: &mut BrushStampCache,
) -> Option<DirtyRect> {
    if radius <= 0.0 || color[3] == 0 {
        return None;
    }
    if aa {
        cache.prepare(radius, hardness);
    }
    let r = if aa { radius.max(0.55) } else { radius.max(0.5) };
    let r2 = r * r;
    let inv_r = 1.0 / r;
    let min_x = (x0.min(x1) - r - 1.0).floor() as i32;
    let min_y = (y0.min(y1) - r - 1.0).floor() as i32;
    let max_x = (x0.max(x1) + r + 1.0).ceil() as i32;
    let max_y = (y0.max(y1) + r + 1.0).ceil() as i32;
    let bounds = clip_loop_bounds(
        layer.width as i32,
        layer.height as i32,
        min_x,
        min_y,
        max_x,
        max_y,
        clip,
    )?;
    let vx = x1 - x0;
    let vy = y1 - y0;
    let seg_len2 = vx * vx + vy * vy;
    let inv_seg_len2 = if seg_len2 > 1e-12 { 1.0 / seg_len2 } else { 0.0 };
    let falloff = &cache.falloff;
    for iy in bounds.y0..bounds.y1 {
        let py = iy as f64 + 0.5;
        let apy = py - y0;
        bounds.paint_row_ex(layer, iy, color, false, alpha_lock, |ix| {
            let px = ix as f64 + 0.5;
            let apx = px - x0;
            let t = if inv_seg_len2 > 0.0 {
                ((apx * vx + apy * vy) * inv_seg_len2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let dx = apx - vx * t;
            let dy = apy - vy * t;
            let d2 = dx * dx + dy * dy;
            if d2 > r2 {
                return 0;
            }
            if aa {
                let u = (1.0 - d2.sqrt() * inv_r).clamp(0.0, 1.0);
                falloff.sample_u8(u)
            } else {
                255
            }
        });
    }
    Some((
        bounds.x0,
        bounds.y0,
        bounds.x1 - bounds.x0,
        bounds.y1 - bounds.y0,
    ))
}

pub fn draw_line_styled(
    layer: &mut Layer,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    radius: f64,
    hardness: f64,
    color: [u8; 4],
    aa: bool,
    clip: Option<&Selection>,
    alpha_lock: bool,
    cache: &mut BrushStampCache,
) -> Option<DirtyRect> {
    if radius <= 0.0 || color[3] == 0 {
        return None;
    }
    draw_line_capsule_ex(
        layer, x0, y0, x1, y1, radius, hardness, color, aa, clip, alpha_lock, cache,
    )
}

fn rect_fill_coverage(px: f64, py: f64, min_x: f64, min_y: f64, max_x: f64, max_y: f64, aa: bool) -> u8 {
    let max_x = if max_x <= min_x { min_x + 1.0 } else { max_x };
    let max_y = if max_y <= min_y { min_y + 1.0 } else { max_y };
    if aa {
        let cov_x = ((px + 0.5).min(max_x) - (px - 0.5).max(min_x)).clamp(0.0, 1.0);
        let cov_y = ((py + 0.5).min(max_y) - (py - 0.5).max(min_y)).clamp(0.0, 1.0);
        (cov_x * cov_y * 255.0).round() as u8
    } else if px >= min_x && px < max_x && py >= min_y && py < max_y {
        255
    } else {
        0
    }
}

fn rect_outline_distance(
    px: f64,
    py: f64,
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
) -> f64 {
    let dx_out = (min_x - px).max(0.0).max(px - max_x);
    let dy_out = (min_y - py).max(0.0).max(py - max_y);
    if dx_out > 0.0 || dy_out > 0.0 {
        (dx_out * dx_out + dy_out * dy_out).sqrt()
    } else {
        let dx_in = (px - min_x).min(max_x - px);
        let dy_in = (py - min_y).min(max_y - py);
        dx_in.min(dy_in).max(0.0)
    }
}

fn blend_combined_fill_and_outline(
    dst: &mut [u8],
    fill_color: [u8; 4],
    fill_cov: u8,
    outline_color: [u8; 4],
    stroke_cov: u8,
    alpha_lock: bool,
) {
    let sa_stroke = div255(outline_color[3] as u32 * stroke_cov as u32);
    let fill_eff = div255(fill_cov as u32 * (255 - stroke_cov as u32));
    let sa_fill = div255(fill_color[3] as u32 * fill_eff);
    let sa = (sa_stroke + sa_fill).min(255);
    if sa == 0 {
        return;
    }
    let sr = (div255(outline_color[0] as u32 * sa_stroke)
        + div255(fill_color[0] as u32 * sa_fill))
    .min(sa) as u8;
    let sg = (div255(outline_color[1] as u32 * sa_stroke)
        + div255(fill_color[1] as u32 * sa_fill))
    .min(sa) as u8;
    let sb = (div255(outline_color[2] as u32 * sa_stroke)
        + div255(fill_color[2] as u32 * sa_fill))
    .min(sa) as u8;
    if alpha_lock {
        if dst[3] == 0 {
            return;
        }
        let da = dst[3] as u32;
        let dr = unpremul_channel(dst[0], dst[3]) as u32;
        let dg = unpremul_channel(dst[1], dst[3]) as u32;
        let db = unpremul_channel(dst[2], dst[3]) as u32;
        let inv = 255 - sa;
        let r = (sr as u32 + div255(dr * inv)).min(255);
        let g = (sg as u32 + div255(dg * inv)).min(255);
        let b = (sb as u32 + div255(db * inv)).min(255);
        dst[0] = div255(r * da) as u8;
        dst[1] = div255(g * da) as u8;
        dst[2] = div255(b * da) as u8;
    } else {
        blend_premul_pixel_int(dst, [sr, sg, sb, sa as u8]);
    }
}

pub fn draw_rect_styled(
    layer: &mut Layer,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    radius: f64,
    hardness: f64,
    outline_color: [u8; 4],
    fill_color: [u8; 4],
    fill_mode: ShapeFillMode,
    aa: bool,
    clip: Option<&Selection>,
    alpha_lock: bool,
    cache: &mut BrushStampCache,
) -> Option<DirtyRect> {
    let min_x = x0.min(x1);
    let max_x = x0.max(x1);
    let min_y = y0.min(y1);
    let max_y = y0.max(y1);
    let wants_fill =
        matches!(fill_mode, ShapeFillMode::Fill | ShapeFillMode::FillAndOutline) && fill_color[3] > 0;
    let wants_outline = matches!(
        fill_mode,
        ShapeFillMode::Outline | ShapeFillMode::FillAndOutline
    ) && outline_color[3] > 0
        && radius > 0.0;

    if wants_fill && wants_outline {
        let r = if aa {
            cache.prepare(radius, hardness);
            radius.max(0.55)
        } else {
            radius.max(0.5)
        };
        let inv_r = 1.0 / r;
        let bounds = clip_loop_bounds(
            layer.width as i32,
            layer.height as i32,
            (min_x - r - 1.0).floor() as i32,
            (min_y - r - 1.0).floor() as i32,
            (max_x + r + 1.0).ceil() as i32 + 1,
            (max_y + r + 1.0).ceil() as i32 + 1,
            clip,
        )?;
        let falloff = &cache.falloff;
        let w = layer.width as usize;
        for iy in bounds.y0..bounds.y1 {
            let py = iy as f64 + 0.5;
            let row = iy as usize * w;
            for span in bounds.spans(iy, bounds.x0, bounds.x1) {
                for cols in tile_spans(span.start as usize..span.end as usize) {
                    if alpha_lock && tile_is_clear(layer, cols.start, iy as usize) {
                        continue;
                    }
                    let range = (row + cols.start) * 4..(row + cols.end) * 4;
                    let mut touched = false;
                    let mut cov_pairs = [(0u8, 0u8); SIDE];
                    for (slot, x) in cov_pairs[..cols.len()].iter_mut().zip(cols.clone()) {
                        let px = x as f64 + 0.5;
                        let fc = rect_fill_coverage(px, py, min_x, min_y, max_x, max_y, aa);
                        let d = rect_outline_distance(px, py, min_x, min_y, max_x, max_y);
                        let sc = if d >= r {
                            0
                        } else if aa {
                            falloff.sample_u8((1.0 - d * inv_r).clamp(0.0, 1.0))
                        } else {
                            255
                        };
                        if fc != 0 || sc != 0 {
                            touched = true;
                        }
                        *slot = (fc, sc);
                    }
                    if !touched {
                        continue;
                    }
                    layer.pixels.edit(range, |_, dst| {
                        for (px, &(fc, sc)) in
                            dst.as_chunks_mut::<4>().0.iter_mut().zip(&cov_pairs[..cols.len()])
                        {
                            blend_combined_fill_and_outline(
                                px,
                                fill_color,
                                fc,
                                outline_color,
                                sc,
                                alpha_lock,
                            );
                        }
                    });
                }
            }
        }
        return Some((
            bounds.x0,
            bounds.y0,
            bounds.x1 - bounds.x0,
            bounds.y1 - bounds.y0,
        ));
    }

    let mut dirty = None;
    if wants_fill {
        let bounds = clip_loop_bounds(
            layer.width as i32,
            layer.height as i32,
            min_x.floor() as i32,
            min_y.floor() as i32,
            max_x.ceil() as i32 + 1,
            max_y.ceil() as i32 + 1,
            clip,
        );
        if let Some(bounds) = bounds {
            for iy in bounds.y0..bounds.y1 {
                let py = iy as f64 + 0.5;
                bounds.paint_row_ex(layer, iy, fill_color, false, alpha_lock, |ix| {
                    rect_fill_coverage(ix as f64 + 0.5, py, min_x, min_y, max_x, max_y, aa)
                });
            }
            dirty = union_dirty(
                dirty,
                Some((
                    bounds.x0,
                    bounds.y0,
                    bounds.x1 - bounds.x0,
                    bounds.y1 - bounds.y0,
                )),
            );
        }
    }
    if wants_outline {
        if aa {
            cache.prepare(radius, hardness);
        }
        let r = if aa { radius.max(0.55) } else { radius.max(0.5) };
        let inv_r = 1.0 / r;
        let left_x0 = (min_x - r - 1.0).floor() as i32;
        let left_x1 = (min_x + r + 1.0).ceil() as i32;
        let right_x0 = (max_x - r - 1.0).floor() as i32;
        let right_x1 = (max_x + r + 1.0).ceil() as i32;
        let top_y0 = (min_y - r - 1.0).floor() as i32;
        let top_y1 = (min_y + r + 1.0).ceil() as i32;
        let bottom_y0 = (max_y - r - 1.0).floor() as i32;
        let bottom_y1 = (max_y + r + 1.0).ceil() as i32;
        let bounds = clip_loop_bounds(
            layer.width as i32,
            layer.height as i32,
            left_x0,
            top_y0,
            right_x1,
            bottom_y1,
            clip,
        );
        if let Some(bounds) = bounds {
            let falloff = &cache.falloff;
            let cov = |ix: i32, py: f64| -> u8 {
                let d = rect_outline_distance(ix as f64 + 0.5, py, min_x, min_y, max_x, max_y);
                if d >= r {
                    0
                } else if aa {
                    falloff.sample_u8((1.0 - d * inv_r).clamp(0.0, 1.0))
                } else {
                    255
                }
            };
            for iy in bounds.y0..bounds.y1 {
                let py = iy as f64 + 0.5;
                let in_top_bottom =
                    (iy >= top_y0 && iy < top_y1) || (iy >= bottom_y0 && iy < bottom_y1);
                if in_top_bottom {
                    bounds.paint_row_range_ex(
                        layer,
                        iy,
                        left_x0,
                        right_x1,
                        outline_color,
                        false,
                        alpha_lock,
                        |ix| cov(ix, py),
                    );
                } else if right_x0 <= left_x1 {
                    bounds.paint_row_range_ex(
                        layer,
                        iy,
                        left_x0,
                        right_x1,
                        outline_color,
                        false,
                        alpha_lock,
                        |ix| cov(ix, py),
                    );
                } else {
                    bounds.paint_row_range_ex(
                        layer,
                        iy,
                        left_x0,
                        left_x1,
                        outline_color,
                        false,
                        alpha_lock,
                        |ix| cov(ix, py),
                    );
                    bounds.paint_row_range_ex(
                        layer,
                        iy,
                        right_x0,
                        right_x1,
                        outline_color,
                        false,
                        alpha_lock,
                        |ix| cov(ix, py),
                    );
                }
            }
            dirty = union_dirty(
                dirty,
                Some((
                    bounds.x0,
                    bounds.y0,
                    bounds.x1 - bounds.x0,
                    bounds.y1 - bounds.y0,
                )),
            );
        }
    }
    dirty
}

pub fn draw_ellipse_styled(
    layer: &mut Layer,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    radius: f64,
    hardness: f64,
    outline_color: [u8; 4],
    fill_color: [u8; 4],
    fill_mode: ShapeFillMode,
    aa: bool,
    clip: Option<&Selection>,
    alpha_lock: bool,
    cache: &mut BrushStampCache,
) -> Option<DirtyRect> {
    let cx = (x0 + x1) * 0.5;
    let cy = (y0 + y1) * 0.5;
    let rx = (x1 - x0).abs() * 0.5;
    let ry = (y1 - y0).abs() * 0.5;
    if rx < 0.25 || ry < 0.25 {
        return None;
    }
    let wants_fill =
        matches!(fill_mode, ShapeFillMode::Fill | ShapeFillMode::FillAndOutline) && fill_color[3] > 0;
    let wants_outline = matches!(
        fill_mode,
        ShapeFillMode::Outline | ShapeFillMode::FillAndOutline
    ) && outline_color[3] > 0
        && radius > 0.0;
    if !wants_fill && !wants_outline {
        return None;
    }
    let r = radius.max(0.55);
    let pad = if !wants_outline { 1.0 } else { r + 1.0 };
    let bounds = clip_loop_bounds(
        layer.width as i32,
        layer.height as i32,
        (cx - rx - pad).floor() as i32,
        (cy - ry - pad).floor() as i32,
        (cx + rx + pad).ceil() as i32,
        (cy + ry + pad).ceil() as i32,
        clip,
    )?;
    if aa {
        cache.prepare(radius.max(0.55), hardness);
    }
    let inv_r = 1.0 / r;
    let falloff = &cache.falloff;
    let rmin = rx.min(ry);
    if wants_fill && wants_outline {
        let w = layer.width as usize;
        for iy in bounds.y0..bounds.y1 {
            let py = iy as f64 + 0.5;
            let row = iy as usize * w;
            for span in bounds.spans(iy, bounds.x0, bounds.x1) {
                for cols in tile_spans(span.start as usize..span.end as usize) {
                    if alpha_lock && tile_is_clear(layer, cols.start, iy as usize) {
                        continue;
                    }
                    let range = (row + cols.start) * 4..(row + cols.end) * 4;
                    let mut touched = false;
                    let mut cov_pairs = [(0u8, 0u8); SIDE];
                    for (slot, x) in cov_pairs[..cols.len()].iter_mut().zip(cols.clone()) {
                        let (fc, sc) = ellipse_pixel_coverage(
                            x as f64 + 0.5,
                            py,
                            cx,
                            cy,
                            rx,
                            ry,
                            rmin,
                            r,
                            inv_r,
                            falloff,
                            aa,
                            true,
                            true,
                        );
                        if fc != 0 || sc != 0 {
                            touched = true;
                        }
                        *slot = (fc, sc);
                    }
                    if !touched {
                        continue;
                    }
                    layer.pixels.edit(range, |_, dst| {
                        for (px, &(fc, sc)) in
                            dst.as_chunks_mut::<4>().0.iter_mut().zip(&cov_pairs[..cols.len()])
                        {
                            blend_combined_fill_and_outline(
                                px,
                                fill_color,
                                fc,
                                outline_color,
                                sc,
                                alpha_lock,
                            );
                        }
                    });
                }
            }
        }
    } else {
        for iy in bounds.y0..bounds.y1 {
            let py = iy as f64 + 0.5;
            if wants_fill {
                bounds.paint_row_ex(layer, iy, fill_color, false, alpha_lock, |ix| {
                    ellipse_pixel_coverage(
                        ix as f64 + 0.5,
                        py,
                        cx,
                        cy,
                        rx,
                        ry,
                        rmin,
                        r,
                        inv_r,
                        falloff,
                        aa,
                        true,
                        false,
                    )
                    .0
                });
            }
            if wants_outline {
                bounds.paint_row_ex(layer, iy, outline_color, false, alpha_lock, |ix| {
                    ellipse_pixel_coverage(
                        ix as f64 + 0.5,
                        py,
                        cx,
                        cy,
                        rx,
                        ry,
                        rmin,
                        r,
                        inv_r,
                        falloff,
                        aa,
                        false,
                        true,
                    )
                    .1
                });
            }
        }
    }
    Some((
        bounds.x0,
        bounds.y0,
        bounds.x1 - bounds.x0,
        bounds.y1 - bounds.y0,
    ))
}

fn quadratic_point(x0: f64, y0: f64, cx: f64, cy: f64, x1: f64, y1: f64, t: f64) -> (f64, f64) {
    let mt = 1.0 - t;
    (
        mt * mt * x0 + 2.0 * mt * t * cx + t * t * x1,
        mt * mt * y0 + 2.0 * mt * t * cy + t * t * y1,
    )
}

pub fn draw_quadratic_curve(
    layer: &mut Layer,
    x0: f64,
    y0: f64,
    cx: f64,
    cy: f64,
    x1: f64,
    y1: f64,
    radius: f64,
    hardness: f64,
    color: [u8; 4],
    aa: bool,
    clip: Option<&Selection>,
    alpha_lock: bool,
    cache: &mut BrushStampCache,
) -> Option<DirtyRect> {
    if radius <= 0.0 || color[3] == 0 {
        return None;
    }
    let chord = ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt();
    let control_net =
        ((cx - x0).powi(2) + (cy - y0).powi(2)).sqrt() + ((x1 - cx).powi(2) + (y1 - cy).powi(2)).sqrt();
    let approx_len = (chord + control_net) * 0.5;
    if !approx_len.is_finite() || approx_len <= 1e-9 {
        return draw_line_styled(
            layer, x0, y0, x1, y1, radius, hardness, color, aa, clip, alpha_lock, cache,
        );
    }
    let r = if aa { radius.max(0.55) } else { radius.max(0.5) };
    if aa {
        cache.prepare(radius, hardness);
    }
    let falloff = if aa { Some(&cache.falloff) } else { None };
    let bounds = clip_loop_bounds(
        layer.width as i32,
        layer.height as i32,
        (x0.min(cx).min(x1) - r - 1.0).floor() as i32,
        (y0.min(cy).min(y1) - r - 1.0).floor() as i32,
        (x0.max(cx).max(x1) + r + 1.0).ceil() as i32,
        (y0.max(cy).max(y1) + r + 1.0).ceil() as i32,
        clip,
    )?;
    let mut buffer = CoverageBuffer::new(layer.width as usize, layer.height as usize);
    let chord_len = (r * 0.125).max(0.75);
    let steps = (approx_len / chord_len).ceil().clamp(4.0, 4096.0) as usize;
    let mut px = x0;
    let mut py = y0;
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let (qx, qy) = quadratic_point(x0, y0, cx, cy, x1, y1, t);
        bounds.rasterize_capsule_into(&mut buffer, px, py, qx, qy, r, falloff);
        px = qx;
        py = qy;
    }
    buffer.composite(layer, color, false, alpha_lock)
}

#[cfg(test)]
fn point_in_polygon(points: &[(f64, f64)], px: f64, py: f64) -> bool {
    let mut inside = false;
    let n = points.len();
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = points[i];
        let (xj, yj) = points[j];
        if (yi > py) != (yj > py) {
            let xint = (xj - xi) * (py - yi) / (yj - yi + 0.0) + xi;
            if px < xint {
                inside = !inside;
            }
        }
        j = i;
    }
    inside
}

/// Scanline polygon fill with analytic horizontal coverage and 8 vertical sub-scanlines.
fn rasterize_polygon_fill(
    buffer: &mut CoverageBuffer,
    points: &[(f64, f64)],
    bounds: &ClipLoopBounds,
    aa: bool,
) {
    let n = points.len();
    if n < 3 {
        return;
    }
    let edges: Vec<(f64, f64, f64, f64)> = (0..n)
        .map(|i| {
            let (x0, y0) = points[i];
            let (x1, y1) = points[(i + 1) % n];
            (x0, y0, x1, y1)
        })
        .collect();
    let subsamples = if aa { 8 } else { 1 };
    let max_w = (bounds.x1 - bounds.x0).max(0) as usize;
    let mut row_cov: Vec<u16> = vec![0; max_w];
    let mut diff: Vec<i32> = vec![0; max_w + 1];
    let mut row_u8: Vec<u8> = vec![0; max_w];
    let mut crossings: Vec<f64> = Vec::with_capacity(n);
    for iy in bounds.y0..bounds.y1 {
        let y_top = iy as f64;
        let y_bot = (iy + 1) as f64;
        let mut row_x0 = f64::INFINITY;
        let mut row_x1 = f64::NEG_INFINITY;
        for &(x0, y0, x1, y1) in &edges {
            let ymin = y0.min(y1);
            let ymax = y0.max(y1);
            if ymax < y_top || ymin > y_bot {
                continue;
            }
            for y in [y_top, y_bot] {
                if (y0 > y) != (y1 > y) {
                    let x = x0 + (y - y0) * (x1 - x0) / (y1 - y0);
                    row_x0 = row_x0.min(x);
                    row_x1 = row_x1.max(x);
                }
            }
            if y0 >= y_top && y0 <= y_bot {
                row_x0 = row_x0.min(x0);
                row_x1 = row_x1.max(x0);
            }
            if y1 >= y_top && y1 <= y_bot {
                row_x0 = row_x0.min(x1);
                row_x1 = row_x1.max(x1);
            }
        }
        if row_x0 > row_x1 {
            continue;
        }
        let rx0 = (row_x0.floor() as i32).max(bounds.x0);
        let rx1 = (row_x1.ceil() as i32).min(bounds.x1);
        if rx1 <= rx0 {
            continue;
        }
        let rw = (rx1 - rx0) as usize;
        row_cov[..rw].fill(0);
        diff[..rw + 1].fill(0);
        for s in 0..subsamples {
            let y = if aa {
                iy as f64 + (s as f64 + 0.5) / subsamples as f64
            } else {
                iy as f64 + 0.5
            };
            crossings.clear();
            for &(x0, y0, x1, y1) in &edges {
                if (y0 > y) != (y1 > y) {
                    let x = x0 + (y - y0) * (x1 - x0) / (y1 - y0);
                    crossings.push(x);
                }
            }
            crossings.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let mut k = 0;
            while k + 1 < crossings.len() {
                let xa = crossings[k];
                let xb = crossings[k + 1];
                k += 2;
                if xb <= xa {
                    continue;
                }
                if !aa {
                    let start = ((xa - 0.5).ceil() as i32).max(rx0);
                    let end = ((xb - 0.5).ceil() as i32).min(rx1);
                    if start < end {
                        row_cov[(start - rx0) as usize..(end - rx0) as usize].fill(255);
                    }
                } else {
                    let a = xa.max(rx0 as f64);
                    let b = xb.min(rx1 as f64);
                    if b <= a {
                        continue;
                    }
                    let full_start = (a.ceil() as i32).max(rx0);
                    let full_end = (b.floor() as i32).min(rx1);
                    if full_start < full_end {
                        diff[(full_start - rx0) as usize] += 255;
                        diff[(full_end - rx0) as usize] -= 255;
                    }
                    let p_start = (a.floor() as i32).max(rx0);
                    let p_end = (b.ceil() as i32).min(rx1);
                    for ix in p_start..p_end {
                        if ix >= full_start && ix < full_end {
                            continue;
                        }
                        let overlap = (b.min((ix + 1) as f64) - a.max(ix as f64)).max(0.0);
                        if overlap > 0.0 {
                            row_cov[(ix - rx0) as usize] += (overlap * 255.0).round() as u16;
                        }
                    }
                }
            }
        }
        if aa {
            let mut acc = 0i32;
            for i in 0..rw {
                acc += diff[i];
                let total = row_cov[i] as i32 + acc;
                row_u8[i] = ((total + subsamples / 2) / subsamples).clamp(0, 255) as u8;
            }
        } else {
            for i in 0..rw {
                row_u8[i] = if row_cov[i] != 0 { 255 } else { 0 };
            }
        }
        buffer.write_row(iy, rx0, &row_u8[..rw]);
    }
}

pub fn draw_polygon(
    layer: &mut Layer,
    points: &[(f64, f64)],
    radius: f64,
    hardness: f64,
    outline_color: [u8; 4],
    fill_color: [u8; 4],
    fill_mode: ShapeFillMode,
    aa: bool,
    clip: Option<&Selection>,
    alpha_lock: bool,
    cache: &mut BrushStampCache,
) -> Option<DirtyRect> {
    if points.len() < 2 {
        return None;
    }
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &(x, y) in points {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    let wants_fill = points.len() >= 3
        && matches!(fill_mode, ShapeFillMode::Fill | ShapeFillMode::FillAndOutline)
        && fill_color[3] > 0;
    let wants_outline = matches!(
        fill_mode,
        ShapeFillMode::Outline | ShapeFillMode::FillAndOutline
    ) && outline_color[3] > 0
        && radius > 0.0;
    if !wants_fill && !wants_outline {
        return None;
    }
    let r = if aa { radius.max(0.55) } else { radius.max(0.5) };
    if wants_outline && aa {
        cache.prepare(radius, hardness);
    }
    let falloff = if aa && wants_outline {
        Some(&cache.falloff)
    } else {
        None
    };
    let pad = if wants_outline { r + 1.0 } else { 1.0 };
    let bounds = clip_loop_bounds(
        layer.width as i32,
        layer.height as i32,
        (min_x - pad).floor() as i32,
        (min_y - pad).floor() as i32,
        (max_x + pad).ceil() as i32,
        (max_y + pad).ceil() as i32,
        clip,
    )?;
    let mut fill_buf = CoverageBuffer::new(layer.width as usize, layer.height as usize);
    if wants_fill {
        rasterize_polygon_fill(&mut fill_buf, points, &bounds, aa);
    }
    let mut outline_buf = CoverageBuffer::new(layer.width as usize, layer.height as usize);
    if wants_outline {
        let edge_count = if points.len() == 2 { 1 } else { points.len() };
        for i in 0..edge_count {
            let (ax, ay) = points[i];
            let (bx, by) = points[(i + 1) % points.len()];
            bounds.rasterize_capsule_into(&mut outline_buf, ax, ay, bx, by, r, falloff);
        }
    }
    match (wants_fill, wants_outline) {
        (true, true) => {
            outline_buf.composite_combined(&fill_buf, layer, fill_color, outline_color, alpha_lock)
        }
        (true, false) => fill_buf.composite(layer, fill_color, false, alpha_lock),
        (false, true) => outline_buf.composite(layer, outline_color, false, alpha_lock),
        (false, false) => None,
    }
}

fn lerp_u8(a: u8, b: u8, t: f64) -> u8 {
    (a as f64 + (b as f64 - a as f64) * t).round().clamp(0.0, 255.0) as u8
}

pub fn draw_gradient(
    layer: &mut Layer,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    kind: GradientKind,
    color0: [u8; 4],
    color1: [u8; 4],
    clip: Option<&Selection>,
    alpha_lock: bool,
) -> Option<DirtyRect> {
    let bounds = clip_loop_bounds(
        layer.width as i32,
        layer.height as i32,
        0,
        0,
        layer.width as i32,
        layer.height as i32,
        clip,
    )?;
    let vx = x1 - x0;
    let vy = y1 - y0;
    let len2 = vx * vx + vy * vy;
    let len = len2.sqrt();
    let mut any_wrote = false;
    let mut srcs = [[0u8; 4]; SIDE];
    for iy in bounds.y0..bounds.y1 {
        let py = iy as f64 + 0.5;
        for span in bounds.spans(iy, bounds.x0, bounds.x1) {
            for cols in tile_spans(span.start as usize..span.end as usize) {
                if alpha_lock && tile_is_clear(layer, cols.start, iy as usize) {
                    continue;
                }
                let mut any_src = false;
                for (slot, ix) in srcs[..cols.len()].iter_mut().zip(cols.clone()) {
                    let px = ix as f64 + 0.5;
                    let t = if len <= 1e-9 {
                        0.0
                    } else {
                        match kind {
                            GradientKind::Linear => {
                                (((px - x0) * vx + (py - y0) * vy) / len2).clamp(0.0, 1.0)
                            }
                            GradientKind::Radial => {
                                let dx = px - x0;
                                let dy = py - y0;
                                ((dx * dx + dy * dy).sqrt() / len).clamp(0.0, 1.0)
                            }
                        }
                    };
                    let straight = [
                        lerp_u8(color0[0], color1[0], t),
                        lerp_u8(color0[1], color1[1], t),
                        lerp_u8(color0[2], color1[2], t),
                        lerp_u8(color0[3], color1[3], t),
                    ];
                    if straight[3] == 0 {
                        *slot = [0; 4];
                    } else {
                        *slot = straight_to_premul_rgba(
                            straight[0], straight[1], straight[2], straight[3],
                        );
                        any_src = true;
                    }
                }
                if !any_src {
                    continue;
                }
                let row = iy as usize * layer.width as usize;
                let range = (row + cols.start) * 4..(row + cols.end) * 4;
                let mut wrote = false;
                layer.pixels.edit(range, |_, dst| {
                    for (px, &src) in dst
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(&srcs[..cols.len()])
                    {
                        if src[3] == 0 {
                            continue;
                        }
                        if alpha_lock {
                            if px[3] != 0 {
                                blend_premul_alpha_lock(px, src);
                                wrote = true;
                            }
                        } else {
                            paint_premul_pixel(px, src, false);
                            wrote = true;
                        }
                    }
                });
                if wrote {
                    any_wrote = true;
                }
            }
        }
    }
    any_wrote.then_some((
        bounds.x0,
        bounds.y0,
        bounds.x1 - bounds.x0,
        bounds.y1 - bounds.y0,
    ))
}

fn read_sample_pixel(
    layer: &Layer,
    sample_source: Option<&[u8]>,
    w: usize,
    x: usize,
    y: usize,
) -> [u8; 4] {
    if let Some(buf) = sample_source {
        let i = (y * w + x) * 4;
        return [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]];
    }
    read_pixel(&layer.pixels, y * w + x)
}

pub fn flood_fill_with_options(
    layer: &mut Layer,
    seed: (u32, u32),
    fill_premul: [u8; 4],
    tolerance: u8,
    contiguous: bool,
    sample_source: Option<&[u8]>,
    clip: Option<&Selection>,
    alpha_lock: bool,
    scratch: &mut FillScratch,
) -> Option<DirtyRect> {
    flood_fill_core(
        layer,
        seed,
        fill_premul,
        tolerance,
        contiguous,
        sample_source,
        clip,
        alpha_lock,
        scratch,
        |_, _| {},
    )
}

pub fn flood_select_with_options(
    layer: &Layer,
    x: u32,
    y: u32,
    tolerance: u8,
    contiguous: bool,
    sample_source: Option<&[u8]>,
) -> (RegionMask, Option<DirtyRect>) {
    flood_select_core(layer, x, y, tolerance, contiguous, sample_source)
}

pub fn layer_content_bbox(layer: &Layer) -> Option<(i32, i32, i32, i32)> {
    let mut min_x = layer.width as i32;
    let mut min_y = layer.height as i32;
    let mut max_x = -1i32;
    let mut max_y = -1i32;
    for index in 0..layer.pixels.tile_count() {
        if layer.pixels.is_clear(index) {
            continue;
        }
        let (tx, ty, tw, th) = layer.pixels.tile_bounds(index);
        let tile = layer.pixels.tile(index);
        let row_bytes = tw as usize * 4;
        for row in 0..th as usize {
            let row_slice = &tile[row * SIDE * 4..row * SIDE * 4 + row_bytes];
            let row_px = row_slice.as_chunks::<4>().0;
            let Some(first) = row_px.iter().position(|px| px[3] != 0) else {
                continue;
            };
            let last = row_px.iter().rposition(|px| px[3] != 0).unwrap_or(first);
            let y = ty + row as i32;
            min_x = min_x.min(tx + first as i32);
            max_x = max_x.max(tx + last as i32);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
    }
    (max_x >= min_x).then_some((min_x, min_y, max_x - min_x + 1, max_y - min_y + 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn fill_reports_sparse_spans_before_writing_and_reuses_clean_scratch() {
        let mut scratch = FillScratch::default();
        let mut layer = Layer::new(256, 192, "test");
        layer.pixels.fill(255);
        // An L with a large bounding box and only six touched 64x64 tiles
        // (four across, three down, one shared).
        clear_rect(&mut layer, 0, 0, 256, 1);
        clear_rect(&mut layer, 0, 0, 1, 192);
        let mut visited_ptr = None;
        for _ in 0..2 {
            let mut tiles = HashSet::new();
            let mut target = layer.clone();
            let dirty = flood_fill_with_scratch(
                &mut target,
                (0, 0),
                [100, 50, 10, 255],
                32,
                None,
                &mut scratch,
                |source, (x, y, w, h)| {
                    assert_eq!(source.pixels.as_ptr(), layer.pixels.as_ptr());
                    assert_eq!(h, 1);
                    for tx in x / 64..=(x + w - 1) / 64 {
                        tiles.insert((tx, y / 64));
                    }
                },
            );
            assert_eq!(dirty, Some((0, 0, 256, 192)));
            assert_eq!(tiles.len(), 6);
            for i in 0..layer.pixels.tile_count() {
                let (x, y, _, _) = layer.pixels.tile_bounds(i);
                assert_eq!(
                    target.pixels.same_tile(&layer.pixels, i),
                    !tiles.contains(&(x / 64, y / 64))
                );
            }
            assert!(scratch.visited.iter().all(|&v| v == 0));
            assert_eq!(
                *visited_ptr.get_or_insert(scratch.visited.as_ptr()),
                scratch.visited.as_ptr()
            );
        }
    }

    #[test]
    fn fill_captures_both_aa_rings_across_tile_edge_before_writing() {
        let mut layer = Layer::new(67, 1, "fringe");
        let edge = [0, 0, 0, 64, 0, 0, 0, 191, 0, 0, 0, 255];
        paste_rect(&mut layer, 64, 0, 3, 1, &edge);
        let before = layer.pixels.clone();
        let mut captured = Vec::new();
        let dirty = flood_fill_with_scratch(
            &mut layer,
            (63, 0),
            [255, 0, 0, 255],
            8,
            None,
            &mut FillScratch::default(),
            |source, rect| {
                assert_eq!(source.pixels.as_ptr(), before.as_ptr());
                captured.push(rect);
            },
        );
        assert_eq!(captured, [(0, 0, 64, 1), (64, 0, 1, 1), (65, 0, 1, 1)]);
        assert_eq!(dirty, Some((0, 0, 66, 1)));
        assert_eq!(layer.pixel_premul(63, 0), [255, 0, 0, 255]);
        assert_eq!(layer.pixel_premul(64, 0), [191, 0, 0, 255]);
        assert_eq!(layer.pixel_premul(65, 0), [64, 0, 0, 255]);
        assert_eq!(layer.pixel_premul(66, 0), [0, 0, 0, 255]);
    }

    #[test]
    fn clipped_copy_paste_and_masked_clear_cross_four_tiles() {
        let mut layer = Layer::new(66, 65, "partial tiles");
        let mut data = Vec::new();
        for y in 0..3 {
            for x in 0..5 {
                data.extend_from_slice(&[x, y, 13, 255]);
            }
        }
        paste_rect(&mut layer, 62, 63, 5, 3, &data);
        let snapshot = layer.clone();
        let mut mask = RegionMask::new(66, 65);
        mask.insert(63, 63, 66, 1);
        mask.insert(64, 62, 65, 2);
        let selected = copy_region_masked(&layer, &mask, 62, 63, 5, 3);
        clear_region_masked_rect(&mut layer, &mask, 62, 63, 5, 3);
        let rest = copy_rect(&layer, 62, 63, 5, 3);
        for y in 0..3 {
            for x in 0..5 {
                let i = (y * 5 + x) * 4;
                let px = if x < 4 && y < 2 {
                    &data[i..i + 4]
                } else {
                    &[0; 4]
                };
                let inside = (y == 0 && x >= 1) || (y == 1 && x < 3);
                assert_eq!(&selected[i..i + 4], if inside { px } else { &[0; 4] });
                assert_eq!(&rest[i..i + 4], if inside { &[0; 4] } else { px });
            }
        }
        paste_rect(&mut layer, 62, 63, 5, 3, &selected);
        assert_eq!(snapshot.pixels, layer.pixels);
        clear_rect(&mut layer, 62, 63, 5, 3);
        assert_eq!(copy_rect(&layer, 62, 63, 5, 3), vec![0; data.len()]);
    }

    #[test]
    fn clipped_brush_and_pixel_strokes_match_across_tile_corner() {
        let mut cache = BrushStampCache::new();
        let mut paint = |layer: &mut Layer, origin: usize| {
            let mut mask = RegionMask::new(layer.width as usize, layer.height as usize);
            for y in origin + 1..origin + 15 {
                mask.insert(y, origin + 1, origin + 10, 1);
                mask.insert(y, origin + 11, origin + 15, 2);
            }
            let clip = Selection::Region {
                width: layer.width,
                height: layer.height,
                tight_bbox: mask.tight_bbox(),
                mask: mask.into(),
                outline_segments: Default::default(),
                seed_color: None,
            };
            let c = origin as f64 + 8.0;
            let color = [10, 40, 80, 192];
            stamp_circle_cached(
                layer,
                c,
                c,
                7.0,
                0.65,
                color,
                false,
                Some(&clip),
                &mut cache,
            );
            let erase = [0, 0, 0, 128];
            stroke_line_square(layer, c - 7.0, c, c + 7.0, c, 3.0, erase, true, Some(&clip));
        };
        let mut single = Layer::new(16, 16, "reference");
        let mut tiled = Layer::new(73, 75, "corner");
        paint(&mut single, 0);
        paint(&mut tiled, 56);
        assert_eq!(
            copy_rect(&single, 0, 0, 16, 16),
            copy_rect(&tiled, 56, 56, 16, 16)
        );
        assert_eq!(tiled.pixel_premul(63, 63)[3], 96);
        assert_eq!(tiled.pixel_premul(64, 64)[3], 96);
        assert_eq!(tiled.pixel_premul(66, 64), [0; 4]);
        assert!(tiled.pixel_premul(67, 64)[3] > 0);
    }

    #[test]
    fn stamp_square_does_not_double_apply_alpha() {
        let mut layer = Layer::new(4, 4, "test");
        stamp_square(&mut layer, 1.5, 1.5, 1.0, [200, 100, 50, 128], false, None);
        let px = layer.pixel_premul(1, 1);
        assert_eq!(px[3], 128);
        assert!((px[0] as i32 - 100).abs() <= 1);
        assert!((px[1] as i32 - 50).abs() <= 1);
        assert!((px[2] as i32 - 25).abs() <= 1);
    }

    #[test]
    fn stamp_circle_center_does_not_double_apply_alpha() {
        let mut layer = Layer::new(16, 16, "test");
        let mut cache = BrushStampCache::new();
        stamp_circle_cached(
            &mut layer,
            8.5,
            8.5,
            4.0,
            1.0,
            [200, 100, 50, 128],
            false,
            None,
            &mut cache,
        );
        let px = layer.pixel_premul(8, 8);
        assert_eq!(px[3], 128);
        assert!((px[0] as i32 - 100).abs() <= 1);
    }

    #[test]
    fn filled_rect_has_uniform_semitransparent_alpha() {
        let mut layer = Layer::new(40, 40, "test");
        let mut cache = BrushStampCache::new();
        draw_rect_outline(
            &mut layer,
            5.0,
            5.0,
            30.0,
            30.0,
            3.0,
            0.5,
            [255, 0, 0, 128],
            true,
            false,
            None,
            &mut cache,
        );
        // Every interior pixel should have exact alpha 128 (no overlapping buildup).
        for y in 6..29 {
            for x in 6..29 {
                let px = layer.pixel_premul(x, y);
                assert_eq!(px[3], 128, "at ({x},{y}): {:?}", px);
                assert_eq!(px[0], 128, "at ({x},{y}): {:?}", px);
            }
        }
    }

    #[test]
    fn scanline_flood_fill_respects_clip_and_tolerance() {
        let mut layer = Layer::new(10, 10, "test");
        layer.pixels.fill(255);
        // Draw a vertical barrier at x=5.
        for y in 0..10 {
            let i = layer.idx(5, y);
            layer.pixels[i..i + 4].copy_from_slice(&[0, 0, 0, 255]);
        }
        let clip = Selection::Rect(1, 1, 8, 8);
        let dirty = flood_fill(&mut layer, 2, 2, [255, 0, 0, 255], 0, Some(&clip));
        assert_eq!(dirty, Some((1, 1, 4, 8)));
        assert_eq!(layer.pixel_premul(0, 0), [255, 255, 255, 255]);
        assert_eq!(layer.pixel_premul(2, 2), [255, 0, 0, 255]);
        assert_eq!(layer.pixel_premul(6, 2), [255, 255, 255, 255]);
    }

    #[test]
    fn hardness_direction_is_not_inverted() {
        let mut soft = Layer::new(32, 32, "soft");
        let mut hard = Layer::new(32, 32, "hard");
        let mut cache = BrushStampCache::new();
        stamp_circle_cached(
            &mut soft,
            16.0,
            16.0,
            10.0,
            0.0,
            [255, 0, 0, 255],
            false,
            None,
            &mut cache,
        );
        stamp_circle_cached(
            &mut hard,
            16.0,
            16.0,
            10.0,
            1.0,
            [255, 0, 0, 255],
            false,
            None,
            &mut cache,
        );
        // At 6px from center (inside 10px radius): hard brush should be solid (255), soft brush faded.
        assert_eq!(hard.pixel_premul(22, 16)[3], 255);
        assert!(soft.pixel_premul(22, 16)[3] < 100);
    }

    #[test]
    fn line_and_ellipse_have_uniform_semitransparent_alpha() {
        let mut layer = Layer::new(64, 64, "test");
        let mut cache = BrushStampCache::new();
        draw_line_capsule(
            &mut layer,
            8.0,
            32.0,
            56.0,
            32.0,
            6.0,
            1.0,
            [0, 200, 0, 128],
            false,
            None,
            &mut cache,
        );
        assert_eq!(layer.pixel_premul(32, 32)[3], 128);

        let mut layer2 = Layer::new(64, 64, "test2");
        draw_ellipse(
            &mut layer2,
            10.0,
            10.0,
            54.0,
            54.0,
            4.0,
            1.0,
            [0, 0, 255, 128],
            true,
            false,
            None,
            &mut cache,
        );
        assert_eq!(layer2.pixel_premul(32, 32)[3], 128);
    }

    #[test]
    fn scanline_flood_select_returns_exact_bbox() {
        let mut layer = Layer::new(10, 10, "test");
        for y in 2..6 {
            for x in 3..8 {
                let i = layer.idx(x, y);
                layer.pixels[i..i + 4].copy_from_slice(&[10, 20, 30, 255]);
            }
        }
        let (mask, bbox) = flood_select_mask(&layer, 4, 3, 0);
        assert_eq!(bbox, Some((3, 2, 5, 4)));
        let count: usize = (0..10)
            .flat_map(|y| mask.spans(y, 0, 10))
            .map(|(a, b, _)| b - a)
            .sum();
        assert_eq!(count, 20);
    }

    #[test]
    fn t21_tool_kind_uniqueness() {
        use std::collections::HashSet;
        let mut names = HashSet::new();
        let mut indices = HashSet::new();
        for tool in ToolKind::ALL {
            assert!(names.insert(tool.display_name()));
            assert!(indices.insert(tool.dropdown_index()));
        }
        assert_eq!(indices.len(), ToolKind::ALL.len());
        assert!((0..ToolKind::ALL.len() as u32).all(|i| indices.contains(&i)));
    }

    #[test]
    fn t21_stroke_line_spaced_cached_paint_clip_and_erase() {
        let mut layer = Layer::new(64, 64, "test");
        let mut cache = BrushStampCache::new();
        let mut next_dist = 0.0;
        let clip = Selection::Rect(0, 0, 40, 64);

        let dirty = stroke_line_spaced_cached(
            &mut layer,
            10.0,
            10.0,
            55.0,
            10.0,
            3.0,
            0.9,
            [255, 0, 0, 255],
            false,
            Some(&clip),
            &mut next_dist,
            &mut cache,
        );
        assert!(dirty.is_some());
        assert_eq!(layer.pixel_premul(20, 10)[3], 255);
        assert_eq!(layer.pixel_premul(50, 10)[3], 0);

        let mut next_erase = 0.0;
        stroke_line_spaced_cached(
            &mut layer,
            10.0,
            10.0,
            30.0,
            10.0,
            3.0,
            0.9,
            [0, 0, 0, 255],
            true,
            None,
            &mut next_erase,
            &mut cache,
        );
        assert!(layer.pixel_premul(20, 10)[3] < 255);
    }

    #[test]
    fn t21_stroke_quadratic_spaced_cached_curve_and_degenerate() {
        let mut layer = Layer::new(64, 64, "test");
        let mut cache = BrushStampCache::new();
        let mut next_dist = 0.0;
        let dirty = stroke_quadratic_spaced_cached(
            &mut layer,
            10.0,
            50.0,
            32.0,
            10.0,
            54.0,
            50.0,
            2.5,
            1.0,
            [0, 128, 255, 255],
            false,
            None,
            &mut next_dist,
            &mut cache,
        );
        assert!(dirty.is_some());
        // Quadratic midpoint at t=0.5 is (32, 30), off the chord y=50
        assert!(layer.pixel_premul(32, 30)[3] > 0);
        assert_eq!(layer.pixel_premul(32, 50)[3], 0);

        let mut layer2 = Layer::new(32, 32, "deg");
        let mut next2 = 0.0;
        let _ = stroke_quadratic_spaced_cached(
            &mut layer2,
            16.0,
            16.0,
            16.0,
            16.0,
            16.0,
            16.0,
            2.0,
            1.0,
            [255, 0, 0, 255],
            false,
            None,
            &mut next2,
            &mut cache,
        );
    }

    #[test]
    fn square_spans_match_per_cell_reference_in_all_directions() {
        let mut base = Layer::new(11, 9, "pixel parity");
        base.pixels.fill_color([65, 14, 127, 159]);
        let rect = Selection::Rect(3, 1, 5, 6);
        let mut mask = RegionMask::new(11, 9);
        for y in [1, 2, 4, 7] {
            mask.insert(y, 1, 3, 1);
            mask.insert(y, 3, 4, 2);
            mask.insert(y, 6, 10, 1);
        }
        let region = Selection::Region {
            width: 11,
            height: 9,
            tight_bbox: mask.tight_bbox(),
            mask: mask.into(),
            outline_segments: Default::default(),
            seed_color: None,
        };
        let points = [(5, 4), (1, 4), (5, -2), (10, 8), (-2, 1), (12, 2), (2, 10)];
        for (x0, y0) in points {
            for (x1, y1) in points {
                for size in [0.5_f64, 2.9, 3.0, 6.0, 17.0] {
                    // Reference: union the original square dabs, then blend each cell once.
                    let s = (size.floor() as i32).max(1);
                    let mut cells = HashSet::new();
                    bresenham_visit(x0, y0, x1, y1, |cx, cy| {
                        if (x0, y0) != (x1, y1) && (cx, cy) == (x0, y0) {
                            return;
                        }
                        let left = cx - (s - 1) / 2;
                        let top = cy - (s - 1) / 2;
                        for y in top..top + s {
                            for x in left..left + s {
                                if (0..11).contains(&x) && (0..9).contains(&y) {
                                    cells.insert((x, y));
                                }
                            }
                        }
                    });
                    for clip in [None, Some(&rect), Some(&region)] {
                        for (alpha, eraser) in [(113, false), (147, true), (255, true), (0, true)] {
                            let color = [203, 50, 17, alpha];
                            let mut expected = base.clone();
                            let mut dirty = None;
                            for &(x, y) in &cells {
                                if clip.is_some_and(|c| !c.contains_point(x as f64, y as f64)) {
                                    continue;
                                }
                                let i = expected.idx(x as u32, y as u32);
                                apply_brush_pixel(&mut expected.pixels[i..i + 4], color, 255, eraser);
                                dirty = union_dirty(dirty, Some((x, y, 1, 1)));
                            }
                            let mut actual = base.clone();
                            let got = stroke_line_square(
                                &mut actual,
                                x0 as f64 + 0.9,
                                y0 as f64 + 0.4,
                                x1 as f64 + 0.1,
                                y1 as f64 + 0.5,
                                size,
                                color,
                                eraser,
                                clip,
                            );
                            let case = (x0, y0, x1, y1, size, alpha, eraser);
                            assert_eq!(got, dirty, "{case:?}");
                            assert_eq!(actual.pixels, expected.pixels, "{case:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn t21_stroke_line_square_diagonal_clip_and_erase() {
        let mut layer = Layer::new(40, 40, "sq");
        let clip = Selection::Rect(0, 0, 30, 40);
        let dirty = stroke_line_square(
            &mut layer,
            5.0,
            5.0,
            35.0,
            35.0,
            1.0,
            [255, 0, 0, 255],
            false,
            Some(&clip),
        );
        assert!(dirty.is_some());
        assert_eq!(layer.pixel_premul(15, 15), [255, 0, 0, 255]);
        assert_eq!(layer.pixel_premul(35, 35), [0, 0, 0, 0]);

        stroke_line_square(
            &mut layer,
            5.0,
            5.0,
            25.0,
            25.0,
            1.0,
            [0, 0, 0, 255],
            true,
            None,
        );
        assert_eq!(layer.pixel_premul(15, 15)[3], 0);
    }

    #[test]
    fn magic_select_transparent_seed_stops_at_two_rings_or_half_alpha() {
        let mut layer = Layer::new(12, 7, "transparent");
        layer.pixels.fill(255);
        for (x, alpha) in (2..).zip([128, 127, 0, 45, 117, 35]) {
            let i = layer.idx(x, 3);
            layer.pixels[i..i + 4].copy_from_slice(&[0, 0, 0, alpha]);
        }
        let (mask, bbox) = flood_select_mask(&layer, 4, 3, 8);
        assert_eq!(bbox, Some((3, 3, 4, 1)));
        assert_eq!(
            mask.spans(3, 0, 12).collect::<Vec<_>>(),
            [(3, 4, 2), (4, 5, 1), (5, 7, 2)]
        );
        let before = layer.pixels.clone();
        clear_region_selection(&mut layer, &mask, 3, 3, 4, 1, Some([0; 4]));
        assert_eq!(layer.pixels, before);
        let (empty, bbox) = flood_select_mask(&layer, 12, 3, 8);
        assert!(bbox.is_none() && empty.tight_bbox().is_none());
    }

    #[test]
    fn magic_select_opaque_copy_and_delete_stay_within_selection() {
        let mut layer = Layer::new(12, 7, "opaque");
        layer.pixels.fill_color([0, 0, 0, 255]);
        for (x, v) in (5..).zip([255, 215, 155, 127, 64]) {
            let i = layer.idx(x, 2);
            layer.pixels[i..i + 4].copy_from_slice(&[v, v, v, 255]);
        }
        let (mask, bbox) = flood_select_mask(&layer, 5, 2, 8);
        assert_eq!(bbox, Some((5, 2, 3, 1)));
        let seed = Some([255; 4]);
        let copied = copy_region_selection(&layer, &mask, 4, 2, 5, 1, seed);
        assert_eq!(copied, [[0; 4], [255; 4], [215; 4], [155; 4], [0; 4]].concat());
        clear_region_selection(&mut layer, &mask, 5, 2, 3, 1, seed);
        for (x, alpha) in (5..).zip([0, 40, 100]) {
            assert_eq!(layer.pixel_premul(x, 2), [0, 0, 0, alpha]);
        }
        // Mask value 0 pixels outside the selection must stay untouched.
        assert_eq!(layer.pixel_premul(8, 2), [127, 127, 127, 255]);
        assert_eq!(layer.pixel_premul(9, 2), [64, 64, 64, 255]);
    }

    #[test]
    fn t22_region_tight_bbox_and_hint() {
        let mut mask = RegionMask::new(4, 4);
        assert_eq!(region_tight_bbox(&mask, 4, 4), None);

        mask.insert(1, 1, 2, 1);
        assert_eq!(region_tight_bbox(&mask, 4, 4), Some((1, 1, 1, 1)));
        mask.insert(2, 2, 3, 1);
        assert_eq!(region_tight_bbox(&mask, 4, 4), Some((1, 1, 2, 2)));

        assert_eq!(
            region_tight_bbox_or_hint(&mask, 4, 4, Some((0, 0, 4, 4))),
            Some((0, 0, 4, 4))
        );
        assert_eq!(
            region_tight_bbox_or_hint(&mask, 4, 4, None),
            Some((1, 1, 2, 2))
        );
    }

    #[test]
    fn t22_copy_and_clear_region_masked() {
        let mut layer = Layer::new(4, 4, "mask");
        layer.pixels.fill_color([200, 100, 50, 255]);
        let mut mask = RegionMask::new(4, 4);
        mask.insert(1, 1, 2, 1);

        let copied = copy_region_masked(&layer, &mask, 1, 1, 2, 2);
        assert_eq!(copied.len(), 16);
        assert_eq!(&copied[0..4], &[200, 100, 50, 255]);
        assert_eq!(&copied[4..8], &[0, 0, 0, 0]);

        clear_region_masked_rect(&mut layer, &mask, 0, 0, 10, 10);
        assert_eq!(layer.pixel_premul(1, 1), [0, 0, 0, 0]);
        assert_eq!(layer.pixel_premul(0, 0), [200, 100, 50, 255]);
    }

    #[test]
    fn t22_copy_clear_paste_rect() {
        let mut layer = Layer::new(4, 4, "rect");
        let i = layer.idx(1, 1);
        layer.pixels[i..i + 4].copy_from_slice(&[10, 20, 30, 255]);

        let copied = copy_rect(&layer, 1, 1, 2, 2);
        assert_eq!(copied.len(), 16);
        assert_eq!(&copied[0..4], &[10, 20, 30, 255]);

        clear_rect(&mut layer, 1, 1, 2, 2);
        assert_eq!(layer.pixel_premul(1, 1), [0, 0, 0, 0]);

        // paste_rect skips alpha == 0 pixels and clamps out-of-bounds
        let data = [
            255, 0, 0, 0, // skipped (alpha 0)
            0, 255, 0, 255, // painted at (2, 1)
        ];
        paste_rect(&mut layer, 1, 1, 2, 1, &data);
        assert_eq!(layer.pixel_premul(1, 1), [0, 0, 0, 0]);
        assert_eq!(layer.pixel_premul(2, 1), [0, 255, 0, 255]);

        paste_rect(&mut layer, 10, 10, 2, 2, &[255; 16]);
        assert_eq!(layer.pixel_premul(2, 1), [0, 255, 0, 255]);
    }

    #[test]
    fn t22_sample_composite_premul_cases() {
        let comp = [
            0, 0, 0, 0, // (0,0) transparent
            10, 20, 30, 255, // (1,0) opaque
            64, 0, 0, 128, // (0,1) semitransparent premul
            0, 0, 0, 255, // (1,1)
        ];
        assert_eq!(
            sample_composite_premul(&comp, 2, 2, 0, 0),
            Some([0, 0, 0, 0])
        );
        assert_eq!(
            sample_composite_premul(&comp, 2, 2, 1, 0),
            Some([10, 20, 30, 255])
        );
        let semi = sample_composite_premul(&comp, 2, 2, 0, 1).unwrap();
        assert_eq!(semi[3], 128);
        assert!((semi[0] as i32 - 128).abs() <= 1);
        assert_eq!(sample_composite_premul(&comp, 2, 2, -1, 0), None);
        assert_eq!(sample_composite_premul(&comp, 2, 2, 2, 0), None);
        assert_eq!(sample_composite_premul(&comp, 2, 2, 0, 2), None);
    }

    #[test]
    fn t23_flood_fill_and_magic_select_use_straight_tolerance() {
        let mut layer = Layer::new(4, 1, "tol");
        // Premultiplied low-alpha red vs blue: premul RGB is tiny, straight hues differ.
        let red = straight_to_premul_rgba(255, 0, 0, 20);
        let blue = straight_to_premul_rgba(0, 0, 255, 20);
        layer.pixels[0..4].copy_from_slice(&red);
        layer.pixels[4..8].copy_from_slice(&blue);
        layer.pixels[8..12].copy_from_slice(&red);
        layer.pixels[12..16].copy_from_slice(&red);

        let (mask, bbox) = flood_select_mask(&layer, 0, 0, 32);
        assert_eq!(bbox, Some((0, 0, 1, 1)));
        assert_eq!(mask.spans(0, 0, 4).collect::<Vec<_>>(), [(0, 1, 1)]);

        let dirty = flood_fill(&mut layer, 2, 0, [0, 255, 0, 255], 32, None);
        assert_eq!(dirty, Some((2, 0, 2, 1)));
        assert_eq!(layer.pixel_premul(0, 0), red);
        assert_eq!(layer.pixel_premul(1, 0), blue);
        assert_eq!(layer.pixel_premul(2, 0), [0, 255, 0, 255]);
        assert_eq!(layer.pixel_premul(3, 0), [0, 255, 0, 255]);
    }

    #[test]
    fn t23_flood_fill_blends_semitransparent_color() {
        let mut layer = Layer::new(2, 2, "blend");
        layer.pixels.fill(255);
        let fill = straight_to_premul_rgba(255, 0, 0, 128);
        let dirty = flood_fill(&mut layer, 0, 0, fill, 0, None);
        assert!(dirty.is_some());
        let px = layer.pixel_premul(0, 0);
        // Source-over of premul red 128 onto opaque white is not a raw overwrite.
        assert_ne!(px, fill);
        assert!(px[3] == 255);
        assert!(px[0] > 128 && px[1] > 0);
        assert_eq!(layer.pixel_premul(1, 1), px);
    }

    #[test]
    fn t23_filled_rect_stays_inside_drag_box_with_crisp_corners() {
        let mut layer = Layer::new(40, 40, "rectfill");
        let mut cache = BrushStampCache::new();
        draw_rect_outline(
            &mut layer,
            10.0,
            10.0,
            20.0,
            18.0,
            6.0,
            1.0,
            [255, 0, 0, 255],
            true,
            false,
            None,
            &mut cache,
        );
        // Outside the dragged box must stay empty, including former brush-radius feather.
        assert_eq!(layer.pixel_premul(9, 10), [0, 0, 0, 0]);
        assert_eq!(layer.pixel_premul(10, 9), [0, 0, 0, 0]);
        assert_eq!(layer.pixel_premul(21, 18), [0, 0, 0, 0]);
        assert_eq!(layer.pixel_premul(20, 19), [0, 0, 0, 0]);
        // Pixel centers inside [10,20] x [10,18] are filled solidly, including box corners.
        assert_eq!(layer.pixel_premul(10, 10), [255, 0, 0, 255]);
        assert_eq!(layer.pixel_premul(19, 10), [255, 0, 0, 255]);
        assert_eq!(layer.pixel_premul(10, 17), [255, 0, 0, 255]);
        assert_eq!(layer.pixel_premul(19, 17), [255, 0, 0, 255]);
        assert_eq!(layer.pixel_premul(15, 14), [255, 0, 0, 255]);
        // Centers past the max edge stay empty.
        assert_eq!(layer.pixel_premul(20, 10), [0, 0, 0, 0]);
        assert_eq!(layer.pixel_premul(10, 18), [0, 0, 0, 0]);
    }

    #[test]
    fn t23_small_and_eccentric_ellipses_render() {
        let mut cache = BrushStampCache::new();
        let mut small = Layer::new(8, 8, "small");
        let dirty = draw_ellipse(
            &mut small,
            3.7,
            3.7,
            4.3,
            4.3,
            1.0,
            1.0,
            [0, 255, 0, 255],
            true,
            false,
            None,
            &mut cache,
        );
        assert!(dirty.is_some(), "rx=ry=0.3 ellipse should render");
        assert!(small.pixels.iter().any(|&b| b != 0));

        let mut wide = Layer::new(64, 16, "ecc");
        draw_ellipse(
            &mut wide,
            4.0,
            6.0,
            60.0,
            10.0,
            2.0,
            1.0,
            [0, 0, 255, 255],
            false,
            false,
            None,
            &mut cache,
        );
        // High-eccentricity outline should paint both the long-axis tips and the flat sides.
        assert!(wide.pixel_premul(4, 8)[3] > 0, "left tip missing");
        assert!(wide.pixel_premul(59, 8)[3] > 0, "right tip missing");
        assert!(wide.pixel_premul(32, 6)[3] > 0, "top side missing");
        assert!(wide.pixel_premul(32, 10)[3] > 0, "bottom side missing");
        // Tips should not pinch to zero coverage relative to the sides.
        assert!(wide.pixel_premul(5, 8)[3] > 0);
    }

    #[test]
    fn t23_pixel_stroke_does_not_double_blend_overlaps() {
        let mut layer = Layer::new(16, 16, "pixel");
        // Stamp a size-3 square stroke from (4,8) to (8,8). Adjacent stamps overlap.
        stroke_line_square(
            &mut layer,
            4.5,
            8.5,
            8.5,
            8.5,
            3.0,
            [200, 0, 0, 128],
            false,
            None,
        );
        let expected = straight_to_premul_rgba(200, 0, 0, 128);
        // Interior overlap pixels must match a single stamp, not accumulated alpha.
        for x in 4..8 {
            let px = layer.pixel_premul(x, 8);
            assert_eq!(px[3], expected[3], "double-blend at ({x},8): {px:?}");
            assert_eq!(px, expected, "at ({x},8)");
        }
    }

    #[test]
    fn t24_flood_fill_eliminates_antialiased_gaps_and_preserves_crisp_lines() {
        // 1. Tilted antialiased black box on opaque white (mirrors brush/line-art fill).
        let mut layer = Layer::new(100, 80, "aa_opaque");
        layer.pixels.fill(255);
        let mut cache = BrushStampCache::new();
        let corners = [
            (18.0, 12.0),
            (84.0, 13.5),
            (81.0, 68.0),
            (15.0, 62.0),
        ];
        for i in 0..4 {
            let (x0, y0) = corners[i];
            let (x1, y1) = corners[(i + 1) % 4];
            draw_line_capsule(
                &mut layer,
                x0,
                y0,
                x1,
                y1,
                3.0,
                0.85,
                [0, 0, 0, 255],
                false,
                None,
                &mut cache,
            );
        }

        let orange = [245, 115, 20, 255];
        let dirty = flood_fill(&mut layer, 50, 40, orange, 32, None);
        assert!(dirty.is_some());

        // Save zoomed preview for visual inspection.
        let scale = 6u32;
        let mut img = image::RgbaImage::new(layer.width * scale, layer.height * scale);
        for y in 0..layer.height {
            for x in 0..layer.width {
                let p = layer.pixel_premul(x, y);
                for dy in 0..scale {
                    for dx in 0..scale {
                        img.put_pixel(x * scale + dx, y * scale + dy, image::Rgba(p));
                    }
                }
            }
        }
        let dir = std::path::Path::new("target/test-screenshots");
        let _ = std::fs::create_dir_all(dir);
        let _ = img.save(dir.join("fill_antialiased_check.png"));

        // Inside the box: zero bright neutral-gray/white halo gaps!
        for y in 17..60 {
            for x in 22..78 {
                let p = layer.pixel_premul(x, y);
                let is_bright_neutral_gap =
                    p[0] > 90 && (p[0] as i32 - p[2] as i32).abs() < 25;
                assert!(
                    !is_bright_neutral_gap,
                    "left bright gray gap pixel at ({x},{y}): {p:?}"
                );
            }
        }
        // Exterior must remain pure white (zero bleed through black outline).
        assert_eq!(layer.pixel_premul(2, 2), [255, 255, 255, 255]);
        assert_eq!(layer.pixel_premul(95, 75), [255, 255, 255, 255]);

        // Re-filling orange -> blue should also leave zero orange halo.
        let blue = [30, 120, 240, 255];
        assert!(flood_fill(&mut layer, 50, 40, blue, 32, None).is_some());
        for y in 17..60 {
            for x in 22..78 {
                let p = layer.pixel_premul(x, y);
                let is_orange_halo = p[0] > 120 && p[2] < 60;
                assert!(
                    !is_orange_halo,
                    "left orange halo after re-fill at ({x},{y}): {p:?}"
                );
            }
        }

        // 2. Crisp 1px pixel-art outline must stay untouched with zero bleed.
        let mut crisp = Layer::new(12, 12, "crisp");
        crisp.pixels.fill(255);
        for i in 3..=8 {
            for (x, y) in [(i, 3), (i, 8), (3, i), (8, i)] {
                let idx = crisp.idx(x, y);
                crisp.pixels[idx..idx + 4].copy_from_slice(&[0, 0, 0, 255]);
            }
        }
        assert!(flood_fill(&mut crisp, 5, 5, orange, 32, None).is_some());
        assert_eq!(crisp.pixel_premul(5, 5), orange);
        assert_eq!(crisp.pixel_premul(3, 5), [0, 0, 0, 255]);
        assert_eq!(crisp.pixel_premul(2, 5), [255, 255, 255, 255]);

        // 3. Transparent layer with antialiased black border: zero faint transparent gap.
        let mut trans = Layer::new(60, 60, "aa_trans");
        draw_rect_outline(
            &mut trans,
            10.0,
            10.0,
            50.0,
            50.0,
            2.5,
            0.7,
            [0, 0, 0, 255],
            false,
            false,
            None,
            &mut cache,
        );
        assert!(flood_fill(&mut trans, 30, 30, orange, 32, None).is_some());
        for y in 14..47 {
            for x in 14..47 {
                let p = trans.pixel_premul(x, y);
                assert_eq!(p[3], 255, "transparent gap left at ({x},{y}): {p:?}");
            }
        }
        assert_eq!(trans.pixel_premul(2, 2), [0, 0, 0, 0]);
    }

    #[test]
    fn t25_magic_select_delete_eliminates_antialiased_halo_and_preserves_crisp() {
        let mut cache = BrushStampCache::new();
        let mut draw_tilted_rect = |layer: &mut Layer, color: [u8; 4], radius: f64, hardness: f64| {
            let corners = [
                (18.0, 12.0),
                (84.0, 13.5),
                (81.0, 68.0),
                (15.0, 62.0),
            ];
            for i in 0..4 {
                let (x0, y0) = corners[i];
                let (x1, y1) = corners[(i + 1) % 4];
                draw_line_capsule(
                    layer, x0, y0, x1, y1, radius, hardness, color, false, None, &mut cache,
                );
            }
        };

        // 1. Tilted antialiased black rectangle on opaque white (mirrors user screenshot).
        let mut layer = Layer::new(100, 80, "aa_del");
        layer.pixels.fill(255);
        draw_tilted_rect(&mut layer, [0, 0, 0, 255], 3.0, 0.85);
        let (mask, bbox) = flood_select_mask(&layer, 50, 40, 32);
        let (bx, by, bw, bh) = bbox.expect("tilted rect interior bbox");
        assert!(
            (0..80).all(|y| mask.spans(y, 0, 100).all(|(_, _, v)| v <= 2)),
            "temporary sentinel values leaked into flood_select_mask result"
        );
        let white = [255, 255, 255, 255];
        clear_region_selection(&mut layer, &mask, bx, by, bw, bh, Some(white));

        // Render 6x zoomed composite: left half over dark checkerboard, right half over orange.
        let scale = 6u32;
        let mut img = image::RgbaImage::new(layer.width * scale, layer.height * scale);
        for y in 0..layer.height {
            for x in 0..layer.width {
                let p = layer.pixel_premul(x, y);
                let inv = 255u32 - p[3] as u32;
                let bg = if x < layer.width / 2 {
                    if ((x / 2) + (y / 2)) & 1 == 0 {
                        [56u8, 56, 56, 255]
                    } else {
                        [40u8, 40, 40, 255]
                    }
                } else {
                    [245u8, 115, 20, 255]
                };
                let comp = [
                    (p[0] as u32 + div255(bg[0] as u32 * inv)).min(255) as u8,
                    (p[1] as u32 + div255(bg[1] as u32 * inv)).min(255) as u8,
                    (p[2] as u32 + div255(bg[2] as u32 * inv)).min(255) as u8,
                    255,
                ];
                for dy in 0..scale {
                    for dx in 0..scale {
                        img.put_pixel(x * scale + dx, y * scale + dy, image::Rgba(comp));
                    }
                }
            }
        }
        let dir = std::path::Path::new("target/test-screenshots");
        let _ = std::fs::create_dir_all(dir);
        let _ = img.save(dir.join("magic_select_delete_check.png"));

        // Zero bright/gray halo pixels inside the selection (mask != 0); pixels outside
        // the selection are left untouched and smooth semi-transparent AA edges preserved.
        let mut saw_semi_alpha = false;
        let near_selection = |m: &RegionMask, x: usize, y: usize| m.get(x, y) != 0;
        let check_no_gray_halo = |l: &Layer, m: &RegionMask, label: &str| {
            let lw = l.width as usize;
            let lh = l.height as usize;
            let mut semi = 0usize;
            for y in 0..lh {
                for x in 0..lw {
                    let p = l.pixel_premul(x as u32, y as u32);
                    if p[3] > 0 && p[3] < 255 {
                        semi += 1;
                    }
                    let near_sel = near_selection(m, x, y);
                    if near_sel || p[3] < 255 {
                        assert!(
                            p[0] <= 20 && p[1] <= 20 && p[2] <= 20,
                            "{label}: bright/gray halo pixel left at ({x},{y}): {p:?}"
                        );
                    }
                }
            }
            semi
        };
        if check_no_gray_halo(&layer, &mask, "aa_del") > 0 {
            saw_semi_alpha = true;
        }
        assert!(
            saw_semi_alpha,
            "expected smooth semi-transparent AA edge pixels after unmixing"
        );
        assert_eq!(layer.pixel_premul(2, 2), white);
        assert_eq!(layer.pixel_premul(95, 75), white);

        // Idempotency: deleting the same selection a second time must be a no-op.
        let after_first_delete = layer.pixels.clone();
        clear_region_selection(&mut layer, &mask, bx, by, bw, bh, Some(white));
        assert_eq!(
            layer.pixels, after_first_delete,
            "repeated Delete on the same Magic Select region must be idempotent"
        );

        // 2. Softer brush (radius = 4.0, hardness = 0.5).
        let mut soft = Layer::new(100, 80, "aa_soft");
        soft.pixels.fill(255);
        draw_tilted_rect(&mut soft, [0, 0, 0, 255], 4.0, 0.5);
        let (smask, sbbox) = flood_select_mask(&soft, 50, 40, 32);
        let (sbx, sby, sbw, sbh) = sbbox.expect("soft rect interior bbox");
        clear_region_selection(&mut soft, &smask, sbx, sby, sbw, sbh, Some(white));
        assert!(
            check_no_gray_halo(&soft, &smask, "aa_soft") > 0,
            "expected smooth semi-transparent AA edge pixels on soft brush"
        );
        assert_eq!(soft.pixel_premul(2, 2), white);
        assert_eq!(soft.pixel_premul(95, 75), white);

        // 3. Colored antialiased red outline on white: unmix leaves pure red alpha edge.
        let mut red_layer = Layer::new(100, 80, "aa_red");
        red_layer.pixels.fill(255);
        draw_tilted_rect(&mut red_layer, [255, 0, 0, 255], 3.0, 0.85);
        let (rmask, rbbox) = flood_select_mask(&red_layer, 50, 40, 32);
        let (rbx, rby, rbw, rbh) = rbbox.expect("red rect interior bbox");
        clear_region_selection(&mut red_layer, &rmask, rbx, rby, rbw, rbh, Some(white));
        let mut red_semi = 0usize;
        for y in 0..red_layer.height as usize {
            for x in 0..red_layer.width as usize {
                let p = red_layer.pixel_premul(x as u32, y as u32);
                if p[3] > 0 && p[3] < 255 {
                    red_semi += 1;
                }
                let near_sel = near_selection(&rmask, x, y);
                if near_sel || p[3] < 255 {
                    assert!(
                        p[1] <= 12 && p[2] <= 12,
                        "pink/white halo pixel left on red outline at ({x},{y}): {p:?}"
                    );
                }
            }
        }
        assert!(red_semi > 0, "expected semi-transparent red AA edge pixels");

        // 4. Crisp 1px pixel-art outline must stay untouched with zero bleed.
        let mut crisp = Layer::new(12, 12, "crisp");
        crisp.pixels.fill(255);
        for i in 3..=8 {
            for (x, y) in [(i, 3), (i, 8), (3, i), (8, i)] {
                let idx = crisp.idx(x, y);
                crisp.pixels[idx..idx + 4].copy_from_slice(&[0, 0, 0, 255]);
            }
        }
        let (cmask, cbbox) = flood_select_mask(&crisp, 5, 5, 32);
        let (cbx, cby, cbw, cbh) = cbbox.expect("crisp interior bbox");
        clear_region_selection(&mut crisp, &cmask, cbx, cby, cbw, cbh, Some(white));
        assert_eq!(crisp.pixel_premul(5, 5), [0, 0, 0, 0]);
        for i in 3..=8 {
            assert_eq!(crisp.pixel_premul(i, 3), [0, 0, 0, 255]);
            assert_eq!(crisp.pixel_premul(i, 8), [0, 0, 0, 255]);
            assert_eq!(crisp.pixel_premul(3, i), [0, 0, 0, 255]);
            assert_eq!(crisp.pixel_premul(8, i), [0, 0, 0, 255]);
        }
        assert_eq!(crisp.pixel_premul(2, 5), white);

        // 5. Multi-layer delete: applying Layer 1's mask onto solid orange Layer 2 clears cleanly.
        let mut orange_layer = Layer::new(100, 80, "orange");
        let orange = [245, 115, 20, 255];
        orange_layer.pixels.fill_color(orange);
        clear_region_selection(&mut orange_layer, &mask, bx, by, bw, bh, Some(white));
        assert_eq!(orange_layer.pixel_premul(50, 40), [0, 0, 0, 0]);
        for y in 0..orange_layer.height {
            for x in 0..orange_layer.width {
                let p = orange_layer.pixel_premul(x, y);
                assert!(
                    p == [0, 0, 0, 0] || p == orange,
                    "unexpected pixel on second layer at ({x},{y}): {p:?}"
                );
            }
        }
    }

    fn fill_opaque(layer: &mut Layer, color: [u8; 4]) {
        layer.pixels.fill_color(color);
    }

    #[test]
    fn apply_brush_pixel_ex_alpha_lock_preserves_alpha() {
        let mut dst = [10, 20, 30, 128];
        apply_brush_pixel_ex(&mut dst, [255, 0, 0, 255], 255, false, true);
        assert_eq!(dst[3], 128);
        assert!(dst[0] > 10);
        let mut clear = [0, 0, 0, 0];
        apply_brush_pixel_ex(&mut clear, [255, 0, 0, 255], 255, false, true);
        assert_eq!(clear, [0, 0, 0, 0]);
        let mut erased = [10, 20, 30, 200];
        apply_brush_pixel_ex(&mut erased, [0, 0, 0, 255], 255, true, true);
        assert_eq!(erased, [10, 20, 30, 200]);
    }

    #[test]
    fn stamp_and_stroke_ex_pressure_and_alpha_lock() {
        let mut cache = BrushStampCache::new();
        let mut layer = Layer::new(32, 16, "pressure");
        fill_opaque(&mut layer, [0, 0, 0, 255]);
        let mut next = 0.0;
        stroke_line_spaced_ex(
            &mut layer,
            2.0,
            8.0,
            28.0,
            8.0,
            2.0,
            1.0,
            [255, 0, 0, 255],
            false,
            0.15,
            1.0,
            Some(4.0),
            false,
            None,
            &mut next,
            &mut cache,
        )
        .unwrap();
        let start = layer.pixel_premul(4, 8);
        let end = layer.pixel_premul(26, 8);
        assert!(end[0] >= start[0]);
        let mut curve_layer = Layer::new(32, 16, "quad-pressure");
        fill_opaque(&mut curve_layer, [0, 0, 0, 255]);
        let mut next_q = 0.0;
        stroke_quadratic_spaced_ex(
            &mut curve_layer,
            2.0,
            12.0,
            16.0,
            2.0,
            30.0,
            12.0,
            1.5,
            1.0,
            [0, 0, 255, 255],
            false,
            0.2,
            1.0,
            Some(3.0),
            false,
            None,
            &mut next_q,
            &mut cache,
        )
        .unwrap();
        assert!(curve_layer.pixel_premul(16, 6)[2] > 0 || curve_layer.pixel_premul(16, 7)[2] > 0);

        let mut locked = Layer::new(16, 16, "lock");
        stamp_circle_ex(
            &mut locked,
            8.0,
            8.0,
            4.0,
            1.0,
            [0, 255, 0, 255],
            false,
            1.0,
            true,
            None,
            &mut cache,
        );
        assert_eq!(locked.pixel_premul(8, 8), [0, 0, 0, 0]);
        fill_opaque(&mut locked, [20, 20, 20, 90]);
        stamp_circle_ex(
            &mut locked,
            8.0,
            8.0,
            4.0,
            1.0,
            [0, 255, 0, 255],
            false,
            1.0,
            true,
            None,
            &mut cache,
        )
        .unwrap();
        assert_eq!(locked.pixel_premul(8, 8)[3], 90);
        stamp_circle_ex(
            &mut locked,
            8.0,
            8.0,
            4.0,
            1.0,
            [0, 0, 0, 255],
            true,
            1.0,
            true,
            None,
            &mut cache,
        );
        assert_eq!(locked.pixel_premul(8, 8)[3], 90);
    }

    #[test]
    fn square_ex_and_paste_ex_honor_alpha_lock() {
        let mut layer = Layer::new(12, 12, "square");
        stamp_square_ex(&mut layer, 4.0, 4.0, 3.0, [255, 0, 0, 128], false, true, None);
        assert_eq!(layer.pixel_premul(4, 4), [0, 0, 0, 0]);
        fill_opaque(&mut layer, [0, 0, 40, 200]);
        stamp_square_ex(&mut layer, 4.0, 4.0, 3.0, [255, 0, 0, 255], false, true, None).unwrap();
        assert_eq!(layer.pixel_premul(4, 4)[3], 200);
        stroke_line_square_ex(
            &mut layer, 1.0, 8.0, 10.0, 8.0, 1.0, [0, 255, 0, 128], true, false, None,
        );
        let erased = layer.pixel_premul(6, 8);
        assert!(erased[3] < 200);
        let data = [0u8, 0, 255, 255];
        paste_rect_ex(&mut layer, 0, 0, 1, 1, &data, true);
        assert_eq!(layer.pixel_premul(0, 0)[3], 200);
    }

    #[test]
    fn styled_shapes_aa_vs_binary_and_fill_and_outline() {
        let mut cache = BrushStampCache::new();
        let mut aa = Layer::new(32, 32, "aa");
        let mut no_aa = Layer::new(32, 32, "noaa");
        draw_line_styled(
            &mut aa, 2.0, 2.0, 28.0, 18.0, 1.5, 1.0, [0, 0, 0, 255], true, None, false, &mut cache,
        );
        draw_line_styled(
            &mut no_aa, 2.0, 2.0, 28.0, 18.0, 1.5, 1.0, [0, 0, 0, 255], false, None, false,
            &mut cache,
        );
        let mut aa_partial = false;
        let mut binary = true;
        for y in 0..32 {
            for x in 0..32 {
                let a = aa.pixel_premul(x, y)[3];
                let b = no_aa.pixel_premul(x, y)[3];
                if a > 0 && a < 255 {
                    aa_partial = true;
                }
                if b != 0 && b != 255 {
                    binary = false;
                }
            }
        }
        assert!(aa_partial);
        assert!(binary);

        let mut rect = Layer::new(24, 24, "rect");
        draw_rect_styled(
            &mut rect,
            4.0,
            4.0,
            18.0,
            18.0,
            1.5,
            1.0,
            [255, 0, 0, 255],
            [0, 0, 255, 255],
            ShapeFillMode::FillAndOutline,
            true,
            None,
            false,
            &mut cache,
        )
        .unwrap();
        assert_eq!(rect.pixel_premul(11, 11)[2], 255);
        assert!(rect.pixel_premul(4, 11)[0] > 0);
        let mut filled = Layer::new(16, 16, "fill-only");
        draw_rect_styled(
            &mut filled,
            3.0,
            3.0,
            12.0,
            12.0,
            1.0,
            1.0,
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            ShapeFillMode::Fill,
            false,
            None,
            false,
            &mut cache,
        )
        .unwrap();
        assert_eq!(filled.pixel_premul(8, 8), [0, 255, 0, 255]);
        assert_eq!(filled.pixel_premul(3, 8)[0], 0);

        let mut ellipse = Layer::new(24, 24, "ellipse");
        draw_ellipse_styled(
            &mut ellipse,
            3.0,
            3.0,
            20.0,
            20.0,
            1.25,
            1.0,
            [0, 255, 0, 255],
            [255, 255, 0, 255],
            ShapeFillMode::FillAndOutline,
            false,
            None,
            false,
            &mut cache,
        )
        .unwrap();
        assert_eq!(ellipse.pixel_premul(12, 12)[0], 255);
        assert!(ellipse.pixel_premul(12, 3)[1] > 0 || ellipse.pixel_premul(11, 4)[1] > 0);
    }

    #[test]
    fn curve_polygon_and_gradient_helpers() {
        let mut cache = BrushStampCache::new();
        let mut curve = Layer::new(32, 32, "curve");
        draw_quadratic_curve(
            &mut curve,
            2.0,
            16.0,
            16.0,
            2.0,
            30.0,
            16.0,
            1.2,
            1.0,
            [255, 0, 255, 255],
            true,
            None,
            false,
            &mut cache,
        )
        .unwrap();
        assert!(curve.pixel_premul(16, 9)[3] > 0 || curve.pixel_premul(16, 10)[3] > 0);

        let mut poly = Layer::new(24, 24, "poly");
        draw_polygon(
            &mut poly,
            &[(4.0, 4.0), (20.0, 4.0), (12.0, 20.0)],
            1.0,
            1.0,
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            ShapeFillMode::FillAndOutline,
            true,
            None,
            false,
            &mut cache,
        )
        .unwrap();
        assert!(poly.pixel_premul(12, 10)[1] > 0);
        assert!(poly.pixel_premul(12, 4)[0] > 0 || poly.pixel_premul(12, 5)[0] > 0);

        let mut linear = Layer::new(16, 4, "lin");
        draw_gradient(
            &mut linear,
            0.0,
            2.0,
            16.0,
            2.0,
            GradientKind::Linear,
            [255, 0, 0, 255],
            [0, 0, 255, 255],
            None,
            false,
        )
        .unwrap();
        assert!(linear.pixel_premul(0, 2)[0] > linear.pixel_premul(15, 2)[0]);
        assert!(linear.pixel_premul(15, 2)[2] > linear.pixel_premul(0, 2)[2]);

        let mut radial = Layer::new(17, 17, "rad");
        draw_gradient(
            &mut radial,
            8.0,
            8.0,
            16.0,
            8.0,
            GradientKind::Radial,
            [255, 255, 255, 255],
            [0, 0, 0, 255],
            None,
            false,
        )
        .unwrap();
        assert!(radial.pixel_premul(8, 8)[0] > radial.pixel_premul(16, 8)[0]);

        let mut zero = Layer::new(4, 4, "zero");
        draw_gradient(
            &mut zero,
            2.0,
            2.0,
            2.0,
            2.0,
            GradientKind::Linear,
            [9, 8, 7, 255],
            [1, 2, 3, 255],
            None,
            false,
        )
        .unwrap();
        assert_eq!(zero.pixel_premul(0, 0), [9, 8, 7, 255]);
        let _ = GradientColorMode::FgToBg;
        let _ = GradientColorMode::FgToTransparent;
    }

    #[test]
    fn flood_fill_and_select_with_options() {
        let mut layer = Layer::new(8, 4, "fillopt");
        for y in 0..4 {
            for x in 0..8 {
                let color = if x < 4 { [10, 10, 10, 255] } else { [200, 0, 0, 255] };
                let i = layer.idx(x, y);
                layer.pixels.edit(i..i + 4, |_, px| px.copy_from_slice(&color));
            }
        }
        // Isolated matching pixel that contiguous fill should miss.
        let i = layer.idx(7, 3);
        layer.pixels.edit(i..i + 4, |_, px| px.copy_from_slice(&[10, 10, 10, 255]));

        let mut scratch = FillScratch::default();
        flood_fill_with_options(
            &mut layer,
            (0, 0),
            [0, 255, 0, 255],
            0,
            true,
            None,
            None,
            false,
            &mut scratch,
        )
        .unwrap();
        assert_eq!(layer.pixel_premul(0, 0), [0, 255, 0, 255]);
        assert_eq!(layer.pixel_premul(7, 3), [10, 10, 10, 255]);

        flood_fill_with_options(
            &mut layer,
            (7, 3),
            [0, 0, 255, 255],
            0,
            false,
            None,
            None,
            false,
            &mut scratch,
        )
        .unwrap();
        assert_eq!(layer.pixel_premul(7, 3), [0, 0, 255, 255]);

        let mut sample_layer = Layer::new(4, 2, "sample");
        sample_layer.pixels.fill_color([1, 2, 3, 255]);
        let mut sample = vec![0u8; 4 * 2 * 4];
        for px in sample.chunks_exact_mut(4) {
            px.copy_from_slice(&[50, 50, 50, 255]);
        }
        flood_fill_with_options(
            &mut sample_layer,
            (0, 0),
            [9, 9, 9, 255],
            0,
            false,
            Some(&sample),
            None,
            false,
            &mut scratch,
        )
        .unwrap();
        assert_eq!(sample_layer.pixel_premul(3, 1), [9, 9, 9, 255]);

        let mut locked = Layer::new(4, 2, "alphalockfill");
        locked.pixels.fill_color([20, 20, 20, 80]);
        let i = locked.idx(3, 1);
        locked.pixels.edit(i..i + 4, |_, px| px.fill(0));
        flood_fill_with_options(
            &mut locked,
            (0, 0),
            [255, 0, 0, 255],
            0,
            true,
            None,
            None,
            true,
            &mut scratch,
        )
        .unwrap();
        assert_eq!(locked.pixel_premul(0, 0)[3], 80);
        assert_eq!(locked.pixel_premul(3, 1), [0, 0, 0, 0]);

        let (mask, bbox) = flood_select_with_options(&sample_layer, 0, 0, 0, false, Some(&sample));
        assert!(bbox.is_some());
        assert_eq!(mask.get(3, 1), 1);
        let (global, _) = flood_select_with_options(&layer, 4, 0, 0, false, None);
        assert_eq!(global.get(4, 0), 1);
        assert_eq!(global.get(0, 0), 0);
    }

    #[test]
    fn layer_content_bbox_skips_clear_tiles() {
        let empty = Layer::new(130, 70, "empty");
        assert_eq!(layer_content_bbox(&empty), None);
        let mut layer = Layer::new(130, 70, "bbox");
        let i = layer.idx(70, 66);
        layer.pixels.edit(i..i + 4, |_, px| px.copy_from_slice(&[1, 2, 3, 4]));
        let j = layer.idx(2, 3);
        layer.pixels.edit(j..j + 4, |_, px| px.copy_from_slice(&[9, 8, 7, 255]));
        assert_eq!(layer_content_bbox(&layer), Some((2, 3, 69, 64)));
    }

    #[test]
    fn fill_and_outline_semitransparent_never_double_blends() {
        let c = [200u8, 40, 20, 128];
        for aa in [false, true] {
            let mut cache = BrushStampCache::new();
            let mut rect_layer = Layer::new(40, 40, "rect");
            draw_rect_styled(
                &mut rect_layer,
                8.0,
                8.0,
                30.0,
                30.0,
                3.0,
                1.0,
                c,
                c,
                ShapeFillMode::FillAndOutline,
                aa,
                None,
                false,
                &mut cache,
            );
            for y in 0..40u32 {
                for x in 0..40u32 {
                    let a = rect_layer.pixel_premul(x, y)[3];
                    assert!(a <= 128, "rect aa={aa} double-blended at ({x},{y}): a={a}");
                }
            }
            assert_eq!(rect_layer.pixel_premul(20, 20)[3], 128);

            let mut ell_layer = Layer::new(40, 40, "ell");
            draw_ellipse_styled(
                &mut ell_layer,
                6.0,
                6.0,
                32.0,
                32.0,
                3.0,
                1.0,
                c,
                c,
                ShapeFillMode::FillAndOutline,
                aa,
                None,
                false,
                &mut cache,
            );
            for y in 0..40u32 {
                for x in 0..40u32 {
                    let a = ell_layer.pixel_premul(x, y)[3];
                    assert!(a <= 128, "ellipse aa={aa} double-blended at ({x},{y}): a={a}");
                }
            }
            assert_eq!(ell_layer.pixel_premul(19, 19)[3], 128);

            let mut poly_layer = Layer::new(40, 40, "poly");
            draw_polygon(
                &mut poly_layer,
                &[(8.0, 8.0), (32.0, 8.0), (20.0, 32.0)],
                3.0,
                1.0,
                c,
                c,
                ShapeFillMode::FillAndOutline,
                aa,
                None,
                false,
                &mut cache,
            )
            .unwrap();
            for y in 0..40u32 {
                for x in 0..40u32 {
                    let a = poly_layer.pixel_premul(x, y)[3];
                    assert!(a <= 128, "polygon aa={aa} double-blended at ({x},{y}): a={a}");
                }
            }
            assert_eq!(poly_layer.pixel_premul(20, 14)[3], 128);
        }
    }

    #[test]
    fn brush_and_eraser_strokes_cap_opacity_once_per_stroke() {
        let mut cache = BrushStampCache::new();
        let mut layer = Layer::new(64, 32, "stroke-opacity");
        let mut next = 0.0;
        stroke_line_spaced_ex(
            &mut layer,
            8.0,
            16.0,
            40.0,
            16.0,
            4.0,
            0.85,
            [255, 0, 0, 255],
            false,
            0.5,
            0.5,
            None,
            false,
            None,
            &mut next,
            &mut cache,
        )
        .unwrap();
        let center = layer.pixel_premul(24, 16);
        assert!(
            (125..=131).contains(&center[3]),
            "brush center alpha {}",
            center[3]
        );
        assert!(center[0] > 0);

        let mut joint_layer = Layer::new(64, 32, "joint");
        let mut joint_next = 0.0;
        stroke_line_spaced_ex(
            &mut joint_layer,
            8.0,
            16.0,
            24.0,
            16.0,
            4.0,
            0.85,
            [255, 0, 0, 255],
            false,
            0.5,
            0.5,
            None,
            false,
            None,
            &mut joint_next,
            &mut cache,
        )
        .unwrap();
        stroke_line_spaced_ex(
            &mut joint_layer,
            24.0,
            16.0,
            40.0,
            16.0,
            4.0,
            0.85,
            [255, 0, 0, 255],
            false,
            0.5,
            0.5,
            None,
            false,
            None,
            &mut joint_next,
            &mut cache,
        )
        .unwrap();
        let joint = joint_layer.pixel_premul(24, 16);
        assert!(
            (125..=131).contains(&joint[3]),
            "joint alpha {}",
            joint[3]
        );

        let mut fresh_next = 0.0;
        stroke_line_spaced_ex(
            &mut layer,
            8.0,
            16.0,
            40.0,
            16.0,
            4.0,
            0.85,
            [255, 0, 0, 255],
            false,
            0.5,
            0.5,
            None,
            false,
            None,
            &mut fresh_next,
            &mut cache,
        )
        .unwrap();
        let twice = layer.pixel_premul(24, 16)[3];
        assert!((188..=196).contains(&twice), "two strokes alpha {twice}");

        let mut erased = Layer::new(64, 32, "erase-opacity");
        erased.pixels.fill_color([255, 255, 255, 255]);
        let mut erase_next = 0.0;
        stroke_line_spaced_ex(
            &mut erased,
            8.0,
            16.0,
            40.0,
            16.0,
            4.0,
            0.85,
            [0, 0, 0, 255],
            true,
            0.5,
            0.5,
            None,
            false,
            None,
            &mut erase_next,
            &mut cache,
        )
        .unwrap();
        let ea = erased.pixel_premul(24, 16)[3];
        assert!((124..=130).contains(&ea), "eraser center alpha {ea}");
    }

    #[test]
    fn wide_ellipse_outline_has_no_major_axis_gaps() {
        let mut cache = BrushStampCache::new();
        let mut layer = Layer::new(64, 16, "wide-ellipse");
        let dirty = draw_ellipse_styled(
            &mut layer,
            4.0,
            6.0,
            60.0,
            10.0,
            2.0,
            1.0,
            [0, 0, 0, 255],
            [0, 0, 0, 0],
            ShapeFillMode::Outline,
            true,
            None,
            false,
            &mut cache,
        );
        assert!(dirty.is_some());
        for x in [8u32, 20, 40] {
            assert!(
                layer.pixel_premul(x, 8)[3] > 0,
                "missing outline at ({x},8)"
            );
        }
        for x in 6..58u32 {
            assert!(layer.pixel_premul(x, 8)[3] > 0, "gap at ({x},8)");
        }
        assert!(layer.pixel_premul(32, 6)[3] > 0);
        assert!(layer.pixel_premul(32, 10)[3] > 0);
    }

    #[test]
    fn semitransparent_curve_polygon_and_non_aa_line_blend_once() {
        let mut cache = BrushStampCache::new();
        let color = [255, 0, 255, 128];
        let mut curve = Layer::new(32, 32, "curve-alpha");
        draw_quadratic_curve(
            &mut curve,
            2.0,
            16.0,
            16.0,
            2.0,
            30.0,
            16.0,
            1.2,
            1.0,
            color,
            true,
            None,
            false,
            &mut cache,
        )
        .unwrap();
        let mut max_curve = 0u8;
        let mut any_curve = false;
        for y in 0..32u32 {
            for x in 0..32u32 {
                let a = curve.pixel_premul(x, y)[3];
                max_curve = max_curve.max(a);
                any_curve |= a > 0;
            }
        }
        assert!(any_curve);
        assert!(
            max_curve <= 128,
            "curve double-blended: max alpha {max_curve}"
        );

        let mut poly = Layer::new(32, 32, "poly-alpha");
        let points = [(4.0, 4.0), (28.0, 4.0), (16.0, 28.0)];
        draw_polygon(
            &mut poly,
            &points,
            1.2,
            1.0,
            color,
            [0, 0, 0, 0],
            ShapeFillMode::Outline,
            true,
            None,
            false,
            &mut cache,
        )
        .unwrap();
        let mut max_poly = 0u8;
        for y in 0..32u32 {
            for x in 0..32u32 {
                max_poly = max_poly.max(poly.pixel_premul(x, y)[3]);
            }
        }
        assert!(
            max_poly > 0 && max_poly <= 128,
            "polygon outline double-blended: max alpha {max_poly}"
        );

        let mut segment = Layer::new(32, 32, "segment-alpha");
        draw_polygon(
            &mut segment,
            &[(4.0, 16.0), (28.0, 16.0)],
            2.0,
            1.0,
            color,
            [0, 0, 0, 0],
            ShapeFillMode::Outline,
            true,
            None,
            false,
            &mut cache,
        )
        .unwrap();
        let mut max_seg = 0u8;
        for y in 0..32u32 {
            for x in 0..32u32 {
                max_seg = max_seg.max(segment.pixel_premul(x, y)[3]);
            }
        }
        assert!(
            max_seg > 0 && max_seg <= 128,
            "2-point polygon double-blended: max alpha {max_seg}"
        );

        let mut line = Layer::new(32, 32, "line-noaa-alpha");
        draw_line_styled(
            &mut line,
            4.0,
            16.0,
            28.0,
            16.0,
            3.0,
            1.0,
            color,
            false,
            None,
            false,
            &mut cache,
        )
        .unwrap();
        let mut nonzero = 0usize;
        for y in 0..32u32 {
            for x in 0..32u32 {
                let a = line.pixel_premul(x, y)[3];
                if a != 0 {
                    nonzero += 1;
                    assert_eq!(a, 128, "non-AA line alpha at ({x},{y})");
                }
            }
        }
        assert!(nonzero > 0);
    }

    #[test]
    fn polygon_fill_matches_point_in_polygon_and_has_smooth_aa() {
        let mut cache = BrushStampCache::new();
        let points = [(4.0, 4.0), (28.0, 4.0), (20.0, 28.0)];
        let mut binary = Layer::new(32, 32, "poly-binary");
        draw_polygon(
            &mut binary,
            &points,
            1.0,
            1.0,
            [0, 0, 0, 0],
            [255, 0, 0, 255],
            ShapeFillMode::Fill,
            false,
            None,
            false,
            &mut cache,
        )
        .unwrap();
        for y in 0..32u32 {
            for x in 0..32u32 {
                let inside = point_in_polygon(&points, x as f64 + 0.5, y as f64 + 0.5);
                assert_eq!(
                    binary.pixel_premul(x, y)[3] != 0,
                    inside,
                    "polygon mismatch at ({x},{y})"
                );
            }
        }
        let mut aa = Layer::new(32, 32, "poly-aa");
        draw_polygon(
            &mut aa,
            &points,
            1.0,
            1.0,
            [0, 0, 0, 0],
            [255, 0, 0, 255],
            ShapeFillMode::Fill,
            true,
            None,
            false,
            &mut cache,
        )
        .unwrap();
        let mut levels = std::collections::BTreeSet::new();
        for y in 0..32u32 {
            for x in 0..32u32 {
                let a = aa.pixel_premul(x, y)[3];
                if a > 0 && a < 255 {
                    levels.insert(a);
                }
            }
        }
        assert!(
            levels.len() > 5,
            "polygon AA has only {} levels: {levels:?}",
            levels.len()
        );
    }

    #[test]
    fn filled_rect_aa_uses_fractional_coverage_and_keeps_min_width() {
        let mut cache = BrushStampCache::new();
        let mut layer = Layer::new(16, 16, "rect-aa");
        draw_rect_styled(
            &mut layer,
            5.5,
            5.5,
            10.5,
            10.5,
            1.0,
            1.0,
            [0, 0, 0, 0],
            [255, 0, 0, 255],
            ShapeFillMode::Fill,
            true,
            None,
            false,
            &mut cache,
        )
        .unwrap();
        assert_eq!(layer.pixel_premul(7, 7), [255, 0, 0, 255]);
        assert_eq!(layer.pixel_premul(5, 5)[3], 64);
        assert_eq!(layer.pixel_premul(6, 5)[3], 128);
        assert_eq!(layer.pixel_premul(9, 5)[3], 128);
        assert_eq!(layer.pixel_premul(10, 5)[3], 64);
        assert_eq!(layer.pixel_premul(10, 10)[3], 64);
        assert_eq!(layer.pixel_premul(4, 7)[3], 0);
        assert_eq!(layer.pixel_premul(11, 7)[3], 0);
        assert_eq!(layer.pixel_premul(7, 4)[3], 0);
        assert_eq!(layer.pixel_premul(7, 11)[3], 0);

        for aa in [false, true] {
            let mut zero = Layer::new(16, 16, "rect-zero");
            draw_rect_styled(
                &mut zero,
                5.0,
                5.0,
                5.0,
                5.0,
                1.0,
                1.0,
                [0, 0, 0, 0],
                [255, 0, 0, 255],
                ShapeFillMode::Fill,
                aa,
                None,
                false,
                &mut cache,
            )
            .unwrap();
            assert_eq!(
                zero.pixel_premul(5, 5),
                [255, 0, 0, 255],
                "zero-width aa={aa}"
            );
            assert_eq!(zero.pixel_premul(4, 5)[3], 0);
            assert_eq!(zero.pixel_premul(6, 5)[3], 0);
        }

        let mut thin = Layer::new(16, 16, "rect-thin");
        draw_rect_styled(
            &mut thin,
            5.75,
            5.0,
            6.25,
            6.0,
            1.0,
            1.0,
            [0, 0, 0, 0],
            [255, 0, 0, 255],
            ShapeFillMode::Fill,
            true,
            None,
            false,
            &mut cache,
        )
        .unwrap();
        assert_eq!(thin.pixel_premul(5, 5)[3], 64);
        assert_eq!(thin.pixel_premul(6, 5)[3], 64);
        assert_eq!(thin.pixel_premul(4, 5)[3], 0);
        assert_eq!(thin.pixel_premul(7, 5)[3], 0);
    }

    #[test]
    fn gradient_alpha_lock_skips_clear_tiles_and_reports_noop() {
        let mut empty = Layer::new(130, 70, "grad-empty");
        let dirty = draw_gradient(
            &mut empty,
            0.0,
            0.0,
            130.0,
            70.0,
            GradientKind::Linear,
            [255, 0, 0, 255],
            [0, 0, 255, 255],
            None,
            true,
        );
        assert!(dirty.is_none());
        for i in 0..empty.pixels.tile_count() {
            assert!(
                empty.pixels.is_clear(i),
                "tile {i} detached by no-op alpha-locked gradient"
            );
        }

        let mut partial = Layer::new(130, 70, "grad-partial");
        let i = partial.idx(10, 10);
        partial
            .pixels
            .edit(i..i + 4, |_, px| px.copy_from_slice(&[10, 20, 30, 255]));
        let dirty = draw_gradient(
            &mut partial,
            0.0,
            0.0,
            130.0,
            70.0,
            GradientKind::Linear,
            [255, 0, 0, 255],
            [0, 0, 255, 255],
            None,
            true,
        )
        .unwrap();
        assert!(dirty.0 <= 10 && dirty.1 <= 10);
        assert!(dirty.0 + dirty.2 > 10 && dirty.1 + dirty.3 > 10);
        assert_eq!(partial.pixel_premul(10, 10)[3], 255);
        assert_ne!(partial.pixel_premul(10, 10), [10, 20, 30, 255]);
        assert_eq!(partial.pixel_premul(11, 10), [0, 0, 0, 0]);
        let tiles_per_row = 130usize.div_ceil(SIDE);
        for ty in 0..2 {
            for tx in 0..tiles_per_row {
                let idx = ty * tiles_per_row + tx;
                if (tx, ty) != (10 / SIDE, 10 / SIDE) {
                    assert!(
                        partial.pixels.is_clear(idx),
                        "clear tile ({tx},{ty}) detached"
                    );
                }
            }
        }
    }

    #[test]
    fn fill_and_select_options_share_aa_fringe_behavior() {
        let mut base = Layer::new(12, 6, "aa-boundary");
        base.pixels.fill_color([255, 255, 255, 255]);
        for y in 0..6u32 {
            let i = base.idx(8, y);
            base.pixels
                .edit(i..i + 4, |_, px| px.copy_from_slice(&[128, 128, 128, 255]));
            for x in 9..12u32 {
                let j = base.idx(x, y);
                base.pixels
                    .edit(j..j + 4, |_, px| px.copy_from_slice(&[0, 0, 0, 255]));
            }
        }
        let sample = copy_rect(&base, 0, 0, 12, 6);
        let mut scratch = FillScratch::default();
        let mut default_fill = base.clone();
        flood_fill_with_options(
            &mut default_fill,
            (2, 3),
            [255, 128, 0, 255],
            32,
            true,
            None,
            None,
            false,
            &mut scratch,
        )
        .unwrap();
        assert_eq!(default_fill.pixel_premul(8, 3), [128, 64, 0, 255]);
        assert_eq!(default_fill.pixel_premul(9, 3), [0, 0, 0, 255]);
        for (contiguous, sample_source, alpha_lock) in [
            (true, Some(sample.as_slice()), false),
            (false, None, false),
            (true, None, true),
        ] {
            let mut layer = base.clone();
            flood_fill_with_options(
                &mut layer,
                (2, 3),
                [255, 128, 0, 255],
                32,
                contiguous,
                sample_source,
                None,
                alpha_lock,
                &mut scratch,
            )
            .unwrap();
            assert_eq!(
                layer.pixels,
                default_fill.pixels,
                "fill mismatch contiguous={contiguous} sample={} alpha_lock={alpha_lock}",
                sample_source.is_some()
            );
        }

        let (default_mask, _) = flood_select_with_options(&base, 2, 3, 32, true, None);
        assert_eq!(default_mask.get(2, 3), 1);
        assert_eq!(default_mask.get(8, 3), 2);
        assert_eq!(default_mask.get(10, 3), 0);
        for (contiguous, sample_source) in [
            (true, Some(sample.as_slice())),
            (false, None),
            (false, Some(sample.as_slice())),
        ] {
            let (mask, _) = flood_select_with_options(&base, 2, 3, 32, contiguous, sample_source);
            assert_eq!(mask.get(2, 3), 1);
            assert_eq!(
                mask.get(8, 3),
                2,
                "missing AA fringe contiguous={contiguous} sample={}",
                sample_source.is_some()
            );
            assert_eq!(mask.get(10, 3), 0);
        }
    }

    #[test]
    fn flood_fill_with_scratch_respects_region_clip() {
        let mut layer = Layer::new(16, 16, "region-clip");
        layer.pixels.fill_color([255, 255, 255, 255]);
        let mut carved = RegionMask::new(16, 16);
        for y in 4..12 {
            carved.insert(y, 4, 6, 1);
            carved.insert(y, 10, 12, 1);
        }
        let clip = Selection::Region {
            width: 16,
            height: 16,
            mask: std::sync::Arc::new(carved),
            tight_bbox: Some((4, 4, 8, 8)),
            outline_segments: std::sync::Arc::new(Vec::new()),
            seed_color: None,
        };
        let mut scratch = FillScratch::default();
        let dirty = flood_fill_with_scratch(
            &mut layer,
            (5, 5),
            [255, 0, 0, 255],
            0,
            Some(&clip),
            &mut scratch,
            |_, _| {},
        )
        .unwrap();
        assert_eq!(dirty, (4, 4, 2, 8));
        assert_eq!(layer.pixel_premul(5, 5), [255, 0, 0, 255]);
        assert_eq!(layer.pixel_premul(5, 11), [255, 0, 0, 255]);
        assert_eq!(layer.pixel_premul(11, 5), [255, 255, 255, 255]);
        assert_eq!(layer.pixel_premul(6, 5), [255, 255, 255, 255]);
        assert_eq!(layer.pixel_premul(3, 5), [255, 255, 255, 255]);
        assert_eq!(layer.pixel_premul(12, 5), [255, 255, 255, 255]);
        assert_eq!(layer.pixel_premul(5, 3), [255, 255, 255, 255]);
        assert_eq!(layer.pixel_premul(5, 12), [255, 255, 255, 255]);
        let before = layer.pixels.clone();
        assert!(flood_fill_with_scratch(
            &mut layer,
            (8, 5),
            [0, 0, 255, 255],
            0,
            Some(&clip),
            &mut scratch,
            |_, _| {},
        )
        .is_none());
        assert_eq!(layer.pixels, before);
    }

    #[test]
    fn fill_scratch_reset_keeps_large_visited_buffer() {
        let mut scratch = FillScratch::default();
        let size = 16 * 1024 * 1024 + 1;
        scratch.visited = vec![1u8; size];
        scratch.reset(4096, 4096, (10, 10, 20, 20));
        assert_eq!(scratch.visited.len(), size);
        assert_eq!(scratch.visited[7 * 4096 + 10], 1);
        assert_eq!(scratch.visited[10 * 4096 + 7], 1);
        assert_eq!(scratch.visited[10 * 4096 + 23], 1);
        assert_eq!(scratch.visited[8 * 4096 + 8], 0);
        assert_eq!(scratch.visited[22 * 4096 + 22], 0);
    }

    #[test]
    fn layer_content_bbox_handles_edges_and_transparent_pixels() {
        let mut layer = Layer::new(130, 70, "bbox-edges");
        let i = layer.idx(100, 50);
        layer
            .pixels
            .edit(i..i + 4, |_, px| px.copy_from_slice(&[255, 0, 0, 0]));
        assert_eq!(layer_content_bbox(&layer), None);
        let i = layer.idx(0, 0);
        layer
            .pixels
            .edit(i..i + 4, |_, px| px.copy_from_slice(&[1, 2, 3, 255]));
        assert_eq!(layer_content_bbox(&layer), Some((0, 0, 1, 1)));
        let j = layer.idx(129, 69);
        layer
            .pixels
            .edit(j..j + 4, |_, px| px.copy_from_slice(&[4, 5, 6, 1]));
        assert_eq!(layer_content_bbox(&layer), Some((0, 0, 130, 70)));
        let mut only_far = Layer::new(130, 70, "bbox-far");
        let k = only_far.idx(70, 66);
        only_far
            .pixels
            .edit(k..k + 4, |_, px| px.copy_from_slice(&[0, 0, 0, 255]));
        assert_eq!(layer_content_bbox(&only_far), Some((70, 66, 1, 1)));
    }

    #[test]
    fn brush_cache_quantizes_radius_and_reuses_mask_buffers() {
        let mut cache = BrushStampCache::new();
        cache.prepare(10.0, 0.85);
        let ptr = {
            let mask = cache.mask(1.2, 2.3);
            assert!(mask.width > 0);
            mask.alpha.as_ptr()
        };
        let builds = cache.mask_builds;
        cache.prepare(10.05, 0.85);
        let _ = cache.mask(1.2, 2.3);
        assert_eq!(cache.mask_builds, builds);

        cache.prepare(10.0, 0.5);
        let rebuilt_ptr = cache.mask(1.2, 2.3).alpha.as_ptr();
        assert_eq!(cache.mask_builds, builds + 1);
        assert_eq!(rebuilt_ptr, ptr);

        cache.prepare(12.0, 0.5);
        let _ = cache.mask(1.2, 2.3);
        assert_eq!(cache.mask_builds, builds + 2);
        let (idx, _, _) = BrushStampCache::quantized_index(1.2, 2.3);
        cache.prepare(14.0, 0.5);
        assert!(cache.masks[idx].is_some());
        assert_eq!(cache.mask_builds, builds + 2);
        let (other, _, _) = BrushStampCache::quantized_index(2.7, 3.8);
        assert_ne!(other, idx);
        assert!(cache.masks[other].is_none());
    }

    #[test]
    fn ellipse_noop_returns_none_and_outline_only_rect_paints_edges() {
        let mut cache = BrushStampCache::new();
        let mut layer = Layer::new(16, 16, "ellipse-noop");
        assert!(draw_ellipse_styled(
            &mut layer,
            2.0,
            2.0,
            14.0,
            14.0,
            1.0,
            1.0,
            [0, 0, 0, 255],
            [0, 0, 0, 0],
            ShapeFillMode::Fill,
            true,
            None,
            false,
            &mut cache,
        )
        .is_none());
        assert!(draw_ellipse_styled(
            &mut layer,
            2.0,
            2.0,
            14.0,
            14.0,
            1.0,
            1.0,
            [0, 0, 0, 0],
            [255, 0, 0, 255],
            ShapeFillMode::Outline,
            true,
            None,
            false,
            &mut cache,
        )
        .is_none());
        assert!(draw_ellipse_styled(
            &mut layer,
            2.0,
            2.0,
            14.0,
            14.0,
            0.0,
            1.0,
            [0, 0, 0, 255],
            [0, 0, 0, 0],
            ShapeFillMode::Outline,
            true,
            None,
            false,
            &mut cache,
        )
        .is_none());
        assert!(layer.pixels.is_all_clear());

        let mut rect = Layer::new(32, 32, "rect-outline-only");
        draw_rect_styled(
            &mut rect,
            4.0,
            4.0,
            28.0,
            28.0,
            1.0,
            1.0,
            [0, 0, 0, 255],
            [0, 0, 0, 0],
            ShapeFillMode::Outline,
            true,
            None,
            false,
            &mut cache,
        )
        .unwrap();
        assert_eq!(rect.pixel_premul(16, 16)[3], 0);
        assert!(rect.pixel_premul(4, 16)[3] > 0);
        assert!(rect.pixel_premul(16, 4)[3] > 0);
        assert!(rect.pixel_premul(27, 16)[3] > 0);
        assert!(rect.pixel_premul(16, 27)[3] > 0);
    }

    #[test]
    fn sample_source_length_mismatch_is_rejected() {
        let mut layer = Layer::new(4, 4, "sample-mismatch");
        layer.pixels.fill_color([10, 20, 30, 255]);
        let before = layer.pixels.clone();
        let mut scratch = FillScratch::default();
        let bad = [0u8; 12];
        assert!(flood_fill_with_options(
            &mut layer,
            (1, 1),
            [255, 0, 0, 255],
            0,
            true,
            Some(&bad),
            None,
            false,
            &mut scratch,
        )
        .is_none());
        assert_eq!(layer.pixels, before);
        let (mask, bbox) = flood_select_with_options(&layer, 1, 1, 0, true, Some(&bad));
        assert!(bbox.is_none());
        assert!(mask.tight_bbox().is_none());
    }
}
