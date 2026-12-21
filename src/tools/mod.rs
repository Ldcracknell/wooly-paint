use crate::document::composite::div255;
use crate::document::pixels::{LayerPixels, SIDE};
use crate::document::Layer;
use crate::selection::{RegionMask, Selection};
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
        let full = self.mask.is_none().then_some(x0..x1);
        full.into_iter()
            .chain(self.mask.into_iter().flat_map(move |mask| {
                mask.spans(y as usize, x0 as usize, x1 as usize)
                    .map(|(a, b, _)| a as i32..b as i32)
            }))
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
        if alpha_lock && eraser {
            return;
        }
        let row = y as usize * layer.width as usize;
        let mut alpha = [0; SIDE];
        for span in self.spans(y, self.x0, self.x1) {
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
fn apply_brush_pixel(dst: &mut [u8], color: [u8; 4], mask_a: u8, eraser: bool) {
    if mask_a == 0 {
        return;
    }
    let color_a = color[3] as u32;
    let eff_a = if color_a == 255 {
        mask_a as u32
    } else {
        div255(mask_a as u32 * color_a)
    };
    if eff_a == 0 {
        return;
    }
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
    if mask_a == 0 {
        return;
    }
    if alpha_lock && eraser {
        return;
    }
    if !alpha_lock {
        apply_brush_pixel(dst, color, mask_a, eraser);
        return;
    }
    if dst[3] == 0 {
        return;
    }
    let color_a = color[3] as u32;
    let eff_a = if color_a == 255 {
        mask_a as u32
    } else {
        div255(mask_a as u32 * color_a)
    };
    if eff_a == 0 {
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
    /// Pure geometric mask alpha `0..=255` (independent of paint color alpha).
    alpha: Vec<u8>,
}

impl BrushStampMask {
    fn new(radius: f64, falloff: &BrushFalloffCache, qx: usize, qy: usize) -> Self {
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
        let mut alpha = vec![0u8; (width * height) as usize];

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
                alpha[row_base + col as usize] = falloff.sample_u8(u);
            }
        }

        Self {
            rel_x0: x0,
            rel_y0: y0,
            width,
            height,
            alpha,
        }
    }
}

/// Reusable brush falloff + quantized subpixel mask cache (persisted across drag events in `AppState`).
pub struct BrushStampCache {
    radius_bits: u64,
    hardness_bits: u64,
    radius: f64,
    falloff: BrushFalloffCache,
    masks: [Option<BrushStampMask>; BRUSH_SUBPIXEL_MASKS],
}

impl BrushStampCache {
    pub fn new() -> Self {
        Self {
            radius_bits: f64::NAN.to_bits(),
            hardness_bits: f64::NAN.to_bits(),
            radius: 0.55,
            falloff: BrushFalloffCache::new(0.55, 0.85),
            masks: std::array::from_fn(|_| None),
        }
    }

    pub fn prepare(&mut self, radius: f64, hardness: f64) {
        let rb = radius.to_bits();
        let hb = hardness.to_bits();
        if self.radius_bits == rb && self.hardness_bits == hb {
            return;
        }
        self.radius_bits = rb;
        self.hardness_bits = hb;
        self.radius = radius;
        self.falloff = BrushFalloffCache::new(radius, hardness);
        for slot in &mut self.masks {
            *slot = None;
        }
    }

    #[inline(always)]
    fn quantized_index(cx: f64, cy: f64) -> (usize, usize, usize) {
        let fx = (cx - cx.floor()).clamp(0.0, 0.999_999);
        let fy = (cy - cy.floor()).clamp(0.0, 0.999_999);
        let qx = (fx * BRUSH_SUBPIXEL_STEPS as f64) as usize;
        let qy = (fy * BRUSH_SUBPIXEL_STEPS as f64) as usize;
        (qy * BRUSH_SUBPIXEL_STEPS + qx, qx, qy)
    }

    fn mask(&mut self, cx: f64, cy: f64) -> &BrushStampMask {
        let (idx, qx, qy) = Self::quantized_index(cx, cy);
        if self.masks[idx].is_none() {
            self.masks[idx] = Some(BrushStampMask::new(self.radius, &self.falloff, qx, qy));
        }
        self.masks[idx].as_ref().expect("brush mask inserted")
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
    let w = layer.width as i32;
    let h = layer.height as i32;
    let mask = cache.mask(cx, cy);
    let x0 = cx.floor() as i32 + mask.rel_x0;
    let y0 = cy.floor() as i32 + mask.rel_y0;
    let x1 = x0 + mask.width;
    let y1 = y0 + mask.height;

    let bounds = clip_loop_bounds(w, h, x0, y0, x1, y1, clip)?;
    let mask_w = mask.width as usize;

    for iy in bounds.y0..bounds.y1 {
        let mask_row = (iy - y0) as usize * mask_w;
        bounds.paint_row_ex(layer, iy, color, eraser, alpha_lock, |ix| {
            mask.alpha[mask_row + (ix - x0) as usize]
        });
    }
    Some((
        bounds.x0,
        bounds.y0,
        bounds.x1 - bounds.x0,
        bounds.y1 - bounds.y0,
    ))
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
fn enqueue_matching_runs(
    pixels: &LayerPixels,
    y: usize,
    cols: Range<usize>,
    stack: &mut Vec<(usize, usize)>,
    matches: impl Fn(usize, [u8; 4]) -> bool,
) {
    let mut in_span = false;
    pixels.row(y, cols, false, |x, bytes| {
        for (cx, &px) in (x..).zip(bytes.as_chunks::<4>().0) {
            let ok = matches(cx, px);
            if ok && !in_span {
                stack.push((cx, y));
            }
            in_span = ok;
        }
    });
}

/// Connected pixels matching `layer[(x,y)]` within `tolerance` (straight RGBA).
/// The selected scanlines double as the visited set; the layer stays immutable.
/// When `tolerance > 0` on opaque or transparent seeds, extends a 2-ring antialiased fringe (`2`)
/// up to the 50% coverage edge while keeping core pixels marked as `1`.
pub fn flood_select_mask(
    layer: &Layer,
    x: u32,
    y: u32,
    tolerance: u8,
) -> (RegionMask, Option<DirtyRect>) {
    let w = layer.width as usize;
    let h = layer.height as usize;
    let mut mask = RegionMask::new(w, h);
    if x >= layer.width || y >= layer.height {
        return (mask, None);
    }
    let start = layer.pixel_premul(x, y);
    let tol = tolerance as i32;
    let pixels = &layer.pixels;
    let matches_at = |idx| colors_match_straight(read_pixel(pixels, idx), start, tol);

    let mut stack = vec![(x as usize, y as usize)];
    while let Some((sx, sy)) = stack.pop() {
        let row = sy * w;
        if mask.get(sx, sy) != 0 {
            continue;
        }
        // A previous visit would have claimed the entire matching run.
        let mut lx = sx;
        while lx > 0 && matches_at(row + lx - 1) {
            lx -= 1;
        }
        let mut rx = sx;
        while rx + 1 < w && matches_at(row + rx + 1) {
            rx += 1;
        }
        mask.insert(sy, lx, rx + 1, 1);

        for ny in [sy.checked_sub(1), (sy + 1 < h).then_some(sy + 1)]
            .into_iter()
            .flatten()
        {
            mask.gaps(ny, lx, rx + 1, false, |a, b| {
                enqueue_matching_runs(pixels, ny, a..b, &mut stack, |_, px| {
                    colors_match_straight(px, start, tol)
                });
            });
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
                            pixels, |nx, ny| mask.get(nx, ny) == 1, w, h, fx, fy, start,
                        ),
                        Some((_, t)) if t < 0.50
                    )
                } else {
                    matches!(pixels[(fy * w + fx) * 4 + 3], 1..=127)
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
        // Evaluate all three rings against the original layer before changing any pixels.
        let mut fringe = Fringe::around_core(mask, (w, h), (x0, y0, x1, y1));
        let mut fringe_updates: Vec<(usize, [u8; 4])> = Vec::new();
        for expand_below in [0.75, 0.55, 0.0] {
            for (fx, fy) in std::mem::take(&mut fringe.pending) {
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
        if self.visited.capacity() > 16 * 1024 * 1024 {
            self.visited = Vec::new();
        } else {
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
pub fn flood_fill_with_scratch(
    layer: &mut Layer,
    (x, y): (u32, u32),
    fill_premul: [u8; 4],
    tolerance: u8,
    clip: Option<&Selection>,
    scratch: &mut FillScratch,
    mut capture: impl FnMut(&Layer, DirtyRect),
) -> Option<DirtyRect> {
    let w = layer.width as usize;
    let h = layer.height as usize;
    if x >= layer.width || y >= layer.height {
        return None;
    }
    if !clip_allows_point(clip, x as i32, y as i32) {
        return None;
    }
    let start = layer.pixel_premul(x, y);
    let tol = tolerance as i32;
    if fill_premul[3] == 255 && start == fill_premul {
        return None;
    }
    if fill_premul[3] == 0 {
        return None;
    }
    if scratch.visited.len() < w * h {
        scratch.visited = vec![0; w * h];
    }
    let visited = &mut scratch.visited[..w * h];
    let stack = &mut scratch.stack;
    stack.push((x as usize, y as usize));

    let mut min_x = w as i32;
    let mut min_y = h as i32;
    let mut max_x = -1i32;
    let mut max_y = -1i32;

    let eligible = |visited: &[u8], cx: usize, cy: usize| {
        visited[cy * w + cx] == 0 && clip_allows_point(clip, cx as i32, cy as i32)
    };
    let can_fill = |visited: &[u8], cx: usize, cy: usize| {
        eligible(visited, cx, cy)
            && colors_match_straight(read_pixel(&layer.pixels, cy * w + cx), start, tol)
    };

    while let Some((sx, sy)) = stack.pop() {
        if !can_fill(visited, sx, sy) {
            continue;
        }
        let mut lx = sx;
        while lx > 0 && can_fill(visited, lx - 1, sy) {
            lx -= 1;
        }
        let mut rx = sx;
        while rx + 1 < w && can_fill(visited, rx + 1, sy) {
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
            enqueue_matching_runs(&layer.pixels, ny, lx..rx + 1, stack, |cx, px| {
                eligible(visited, cx, ny) && colors_match_straight(px, start, tol)
            });
        }
    }

    if max_x < min_x {
        return None;
    }

    let scan_x0 = min_x as usize;
    let scan_y0 = min_y as usize;
    let scan_x1 = max_x as usize;
    let scan_y1 = max_y as usize;

    let fringe_updates = &mut scratch.fringe_updates;
    let fill_bg_rgb = if fill_premul[3] == 255 {
        [fill_premul[0], fill_premul[1], fill_premul[2]]
    } else {
        let mut tmp = start;
        blend_premul_pixel_int(&mut tmp, fill_premul);
        [tmp[0], tmp[1], tmp[2]]
    };

    if tolerance > 0 && (start[3] == 255 || start[3] == 0) {
        let ring1 = &mut scratch.ring1;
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

        let ring2 = &mut scratch.ring2;
        if start[3] == 0 {
            for &(fx, fy) in ring1.iter() {
                let idx = fy * w + fx;
                let orig = read_pixel(&layer.pixels, idx);
                if orig[3] > 0 && orig[3] < 255 {
                    let new_px = blend_dst_over_premul(orig, fill_premul);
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
                    let new_px = blend_dst_over_premul(orig, fill_premul);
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
/// Negative values are inside the ellipse. Uses Newton iteration so high-eccentricity
/// ellipses keep a uniform outline instead of pinching at the tips.
fn ellipse_signed_distance(px: f64, py: f64, rx: f64, ry: f64) -> f64 {
    let rx = rx.abs().max(1e-12);
    let ry = ry.abs().max(1e-12);
    if (rx - ry).abs() <= 1e-12 {
        return (px * px + py * py).sqrt() - rx;
    }

    let u = px.abs();
    let v = py.abs();
    if u < 1e-12 && v < 1e-12 {
        return -rx.min(ry);
    }

    // Initial angle from the scaled circle mapping.
    let mut t = (rx * v)
        .atan2(ry * u)
        .clamp(0.0, std::f64::consts::FRAC_PI_2);
    for _ in 0..8 {
        let ct = t.cos();
        let st = t.sin();
        let ex = rx * ct;
        let ey = ry * st;
        let dx = ex - u;
        let dy = ey - v;
        let fp = -dx * rx * st + dy * ry * ct;
        let fpp = (rx * st) * (rx * st) - dx * rx * ct + (ry * ct) * (ry * ct) - dy * ry * st;
        if fpp.abs() < 1e-18 {
            break;
        }
        t = (t - fp / fpp).clamp(0.0, std::f64::consts::FRAC_PI_2);
    }
    let ex = rx * t.cos();
    let ey = ry * t.sin();
    let dist = ((u - ex).powi(2) + (v - ey).powi(2)).sqrt();
    let inside = (px / rx).powi(2) + (py / ry).powi(2) < 1.0;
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

    for iy in bounds.y0..bounds.y1 {
        let ey = iy as f64 + 0.5 - cy;
        bounds.paint_row(layer, iy, color, eraser, |ix| {
            let ex = ix as f64 + 0.5 - cx;
            let signed_d = ellipse_signed_distance(ex, ey, rx, ry);
            if filled {
                ellipse_fill_coverage(signed_d)
            } else {
                let d = signed_d.abs();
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
    stamp_circle_with_falloff_ex(layer, cx, cy, radius, color, eraser, cache, clip, alpha_lock)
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
    if !next_dab_distance.is_finite() || *next_dab_distance <= 0.0 {
        *next_dab_distance = spacing;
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
            dirty = union_dirty(
                dirty,
                stamp_circle_with_falloff_ex(
                    layer,
                    x0 + dx * t,
                    y0 + dy * t,
                    r,
                    dab,
                    eraser,
                    cache,
                    clip,
                    alpha_lock,
                ),
            );
        }
        d += brush_spacing(r.max(0.55), hardness);
    }
    *next_dab_distance = d - len;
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
    if !next_dab_distance.is_finite() || *next_dab_distance <= 0.0 {
        *next_dab_distance = spacing;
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
                    dirty = union_dirty(
                        dirty,
                        stamp_circle_with_falloff_ex(
                            layer,
                            px + sx * u,
                            py + sy * u,
                            r,
                            dab,
                            eraser,
                            cache,
                            clip,
                            alpha_lock,
                        ),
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

fn stamp_disk_binary(
    layer: &mut Layer,
    cx: i32,
    cy: i32,
    radius: f64,
    color: [u8; 4],
    eraser: bool,
    alpha_lock: bool,
    clip: Option<&Selection>,
) -> Option<DirtyRect> {
    let r = radius.max(0.5);
    let ri = r.ceil() as i32;
    let bounds = clip_loop_bounds(
        layer.width as i32,
        layer.height as i32,
        cx - ri,
        cy - ri,
        cx + ri + 1,
        cy + ri + 1,
        clip,
    )?;
    let r2 = r * r;
    for iy in bounds.y0..bounds.y1 {
        let dy = iy as f64 + 0.5 - (cy as f64 + 0.5);
        bounds.paint_row_ex(layer, iy, color, eraser, alpha_lock, |ix| {
            let dx = ix as f64 + 0.5 - (cx as f64 + 0.5);
            if dx * dx + dy * dy <= r2 {
                255
            } else {
                0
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

fn draw_line_capsule_ex(
    layer: &mut Layer,
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    radius: f64,
    hardness: f64,
    color: [u8; 4],
    clip: Option<&Selection>,
    alpha_lock: bool,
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
    if aa {
        return draw_line_capsule_ex(
            layer, x0, y0, x1, y1, radius, hardness, color, clip, alpha_lock, cache,
        );
    }
    let mut dirty = None;
    bresenham_visit(
        x0.floor() as i32,
        y0.floor() as i32,
        x1.floor() as i32,
        y1.floor() as i32,
        |cx, cy| {
            dirty = union_dirty(
                dirty,
                stamp_disk_binary(layer, cx, cy, radius, color, false, alpha_lock, clip),
            );
        },
    );
    dirty
}

fn rect_fill_coverage(px: f64, py: f64, min_x: f64, min_y: f64, max_x: f64, max_y: f64, aa: bool) -> u8 {
    if aa {
        if px >= min_x && px <= max_x && py >= min_y && py <= max_y {
            255
        } else {
            0
        }
    } else if px >= min_x && px < max_x.max(min_x + 1.0) && py >= min_y && py < max_y.max(min_y + 1.0)
    {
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
        let bounds = clip_loop_bounds(
            layer.width as i32,
            layer.height as i32,
            (min_x - r - 1.0).floor() as i32,
            (min_y - r - 1.0).floor() as i32,
            (max_x + r + 1.0).ceil() as i32,
            (max_y + r + 1.0).ceil() as i32,
            clip,
        );
        if let Some(bounds) = bounds {
            let falloff = &cache.falloff;
            for iy in bounds.y0..bounds.y1 {
                let py = iy as f64 + 0.5;
                bounds.paint_row_ex(layer, iy, outline_color, false, alpha_lock, |ix| {
                    let d = rect_outline_distance(ix as f64 + 0.5, py, min_x, min_y, max_x, max_y);
                    if d >= r {
                        0
                    } else if aa {
                        falloff.sample_u8((1.0 - d * inv_r).clamp(0.0, 1.0))
                    } else {
                        255
                    }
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
    if wants_fill && wants_outline {
        let w = layer.width as usize;
        for iy in bounds.y0..bounds.y1 {
            let ey = iy as f64 + 0.5 - cy;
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
                        let signed_d = ellipse_signed_distance(x as f64 + 0.5 - cx, ey, rx, ry);
                        let fc = if aa {
                            ellipse_fill_coverage(signed_d)
                        } else if signed_d <= 0.0 {
                            255
                        } else {
                            0
                        };
                        let ad = signed_d.abs();
                        let sc = if ad >= r {
                            0
                        } else if aa {
                            falloff.sample_u8((1.0 - ad * inv_r).clamp(0.0, 1.0))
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
    } else {
        for iy in bounds.y0..bounds.y1 {
            let ey = iy as f64 + 0.5 - cy;
            if wants_fill {
                bounds.paint_row_ex(layer, iy, fill_color, false, alpha_lock, |ix| {
                    let signed_d = ellipse_signed_distance(ix as f64 + 0.5 - cx, ey, rx, ry);
                    if aa {
                        ellipse_fill_coverage(signed_d)
                    } else if signed_d <= 0.0 {
                        255
                    } else {
                        0
                    }
                });
            }
            if wants_outline {
                bounds.paint_row_ex(layer, iy, outline_color, false, alpha_lock, |ix| {
                    let d = ellipse_signed_distance(ix as f64 + 0.5 - cx, ey, rx, ry).abs();
                    if aa {
                        if d >= r {
                            0
                        } else {
                            falloff.sample_u8((1.0 - d * inv_r).clamp(0.0, 1.0))
                        }
                    } else if d < r {
                        255
                    } else {
                        0
                    }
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
    let steps = (approx_len / 0.75).ceil().clamp(4.0, 4096.0) as usize;
    let mut dirty = None;
    let mut px = x0;
    let mut py = y0;
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let (qx, qy) = quadratic_point(x0, y0, cx, cy, x1, y1, t);
        dirty = union_dirty(
            dirty,
            draw_line_styled(
                layer, px, py, qx, qy, radius, hardness, color, aa, clip, alpha_lock, cache,
            ),
        );
        px = qx;
        py = qy;
    }
    dirty
}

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

fn polygon_fill_coverage(points: &[(f64, f64)], px: f64, py: f64, aa: bool) -> u8 {
    if !aa {
        return if point_in_polygon(points, px, py) { 255 } else { 0 };
    }
    let mut hits = 0u8;
    for (ox, oy) in [(-0.25, -0.25), (0.25, -0.25), (-0.25, 0.25), (0.25, 0.25)] {
        if point_in_polygon(points, px + ox, py + oy) {
            hits += 1;
        }
    }
    match hits {
        0 => 0,
        4 => 255,
        n => (n as u16 * 255 / 4) as u8,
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
    let mut dirty = None;
    if points.len() >= 3
        && matches!(fill_mode, ShapeFillMode::Fill | ShapeFillMode::FillAndOutline)
        && fill_color[3] > 0
    {
        let bounds = clip_loop_bounds(
            layer.width as i32,
            layer.height as i32,
            min_x.floor() as i32 - 1,
            min_y.floor() as i32 - 1,
            max_x.ceil() as i32 + 1,
            max_y.ceil() as i32 + 1,
            clip,
        );
        if let Some(bounds) = bounds {
            for iy in bounds.y0..bounds.y1 {
                let py = iy as f64 + 0.5;
                bounds.paint_row_ex(layer, iy, fill_color, false, alpha_lock, |ix| {
                    polygon_fill_coverage(points, ix as f64 + 0.5, py, aa)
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
    if matches!(fill_mode, ShapeFillMode::Outline | ShapeFillMode::FillAndOutline)
        && outline_color[3] > 0
        && radius > 0.0
    {
        for i in 0..points.len() {
            let (ax, ay) = points[i];
            let (bx, by) = points[(i + 1) % points.len()];
            dirty = union_dirty(
                dirty,
                draw_line_styled(
                    layer,
                    ax,
                    ay,
                    bx,
                    by,
                    radius,
                    hardness,
                    outline_color,
                    aa,
                    clip,
                    alpha_lock,
                    cache,
                ),
            );
        }
    }
    dirty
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
    let mut dirty = None;
    for iy in bounds.y0..bounds.y1 {
        let py = iy as f64 + 0.5;
        for span in bounds.spans(iy, bounds.x0, bounds.x1) {
            for ix in span {
                let px = ix as f64 + 0.5;
                let t = if len <= 1e-9 {
                    0.0
                } else {
                    match kind {
                        GradientKind::Linear => (((px - x0) * vx + (py - y0) * vy) / len2).clamp(0.0, 1.0),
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
                    continue;
                }
                if alpha_lock {
                    let i = layer.idx(ix as u32, iy as u32);
                    let mut wrote = false;
                    layer.pixels.edit(i..i + 4, |_, dst| {
                        if dst[3] != 0 {
                            let src = straight_to_premul_rgba(
                                straight[0], straight[1], straight[2], straight[3],
                            );
                            blend_premul_alpha_lock(dst, src);
                            wrote = true;
                        }
                    });
                    if wrote {
                        dirty = union_dirty(dirty, Some((ix, iy, 1, 1)));
                    }
                } else {
                    let src =
                        straight_to_premul_rgba(straight[0], straight[1], straight[2], straight[3]);
                    let i = layer.idx(ix as u32, iy as u32);
                    layer.pixels.edit(i..i + 4, |_, dst| {
                        paint_premul_pixel(dst, src, false);
                    });
                    dirty = union_dirty(dirty, Some((ix, iy, 1, 1)));
                }
            }
        }
    }
    dirty.map(|_| {
        (
            bounds.x0,
            bounds.y0,
            bounds.x1 - bounds.x0,
            bounds.y1 - bounds.y0,
        )
    })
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
        if i + 3 < buf.len() {
            return [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]];
        }
    }
    layer.pixel_premul(x as u32, y as u32)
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
    let (x, y) = seed;
    let w = layer.width as usize;
    let h = layer.height as usize;
    if x >= layer.width || y >= layer.height {
        return None;
    }
    if !clip_allows_point(clip, x as i32, y as i32) {
        return None;
    }
    let sample = sample_source.filter(|buf| buf.len() == w * h * 4);
    if fill_premul[3] == 0 {
        return None;
    }
    let start = read_sample_pixel(layer, sample, w, x as usize, y as usize);
    let tol = tolerance as i32;
    if scratch.visited.len() < w * h {
        scratch.visited = vec![0; w * h];
    }
    let visited = &mut scratch.visited[..w * h];
    visited.fill(0);
    let mut min_x = w as i32;
    let mut min_y = h as i32;
    let mut max_x = -1i32;
    let mut max_y = -1i32;

    let mark = |visited: &mut [u8],
                cx: usize,
                cy: usize,
                min_x: &mut i32,
                min_y: &mut i32,
                max_x: &mut i32,
                max_y: &mut i32| {
        visited[cy * w + cx] = 1;
        *min_x = (*min_x).min(cx as i32);
        *max_x = (*max_x).max(cx as i32);
        *min_y = (*min_y).min(cy as i32);
        *max_y = (*max_y).max(cy as i32);
    };

    if contiguous {
        let stack = &mut scratch.stack;
        stack.clear();
        stack.push((x as usize, y as usize));
        while let Some((sx, sy)) = stack.pop() {
            if visited[sy * w + sx] != 0 || !clip_allows_point(clip, sx as i32, sy as i32) {
                continue;
            }
            if !colors_match_straight(read_sample_pixel(layer, sample, w, sx, sy), start, tol) {
                continue;
            }
            let mut lx = sx;
            while lx > 0
                && visited[sy * w + lx - 1] == 0
                && clip_allows_point(clip, (lx - 1) as i32, sy as i32)
                && colors_match_straight(read_sample_pixel(layer, sample, w, lx - 1, sy), start, tol)
            {
                lx -= 1;
            }
            let mut rx = sx;
            while rx + 1 < w
                && visited[sy * w + rx + 1] == 0
                && clip_allows_point(clip, (rx + 1) as i32, sy as i32)
                && colors_match_straight(read_sample_pixel(layer, sample, w, rx + 1, sy), start, tol)
            {
                rx += 1;
            }
            for cx in lx..=rx {
                mark(visited, cx, sy, &mut min_x, &mut min_y, &mut max_x, &mut max_y);
            }
            for ny in [sy.checked_sub(1), (sy + 1 < h).then_some(sy + 1)]
                .into_iter()
                .flatten()
            {
                for cx in lx..=rx {
                    if visited[ny * w + cx] == 0
                        && clip_allows_point(clip, cx as i32, ny as i32)
                        && colors_match_straight(
                            read_sample_pixel(layer, sample, w, cx, ny),
                            start,
                            tol,
                        )
                    {
                        stack.push((cx, ny));
                    }
                }
            }
        }
    } else {
        for sy in 0..h {
            for sx in 0..w {
                if clip_allows_point(clip, sx as i32, sy as i32)
                    && colors_match_straight(read_sample_pixel(layer, sample, w, sx, sy), start, tol)
                {
                    mark(visited, sx, sy, &mut min_x, &mut min_y, &mut max_x, &mut max_y);
                }
            }
        }
    }

    if max_x < min_x {
        scratch.reset(w, h, (0, 0, 0, 0));
        return None;
    }

    if sample.is_none() && contiguous && !alpha_lock {
        scratch.visited[..w * h].fill(0);
        scratch.stack.clear();
        return flood_fill_with_scratch(
            layer,
            seed,
            fill_premul,
            tolerance,
            clip,
            scratch,
            |_, _| {},
        );
    }

    for sy in min_y as usize..=max_y as usize {
        let mut idx = sy * w + min_x as usize;
        let end = sy * w + max_x as usize + 1;
        while idx < end {
            if visited[idx] != 1 {
                idx += 1;
                continue;
            }
            let first = idx;
            while idx < end && visited[idx] == 1 {
                idx += 1;
            }
            layer.pixels.edit(first * 4..idx * 4, |_, dst| {
                for px in dst.as_chunks_mut::<4>().0 {
                    if alpha_lock {
                        if px[3] != 0 {
                            blend_premul_alpha_lock(px, fill_premul);
                        }
                    } else {
                        blend_premul_pixel_int(px, fill_premul);
                    }
                }
            });
        }
    }
    scratch.reset(
        w,
        h,
        (
            min_x as usize,
            min_y as usize,
            max_x as usize,
            max_y as usize,
        ),
    );
    Some((min_x, min_y, max_x - min_x + 1, max_y - min_y + 1))
}

pub fn flood_select_with_options(
    layer: &Layer,
    x: u32,
    y: u32,
    tolerance: u8,
    contiguous: bool,
    sample_source: Option<&[u8]>,
) -> (RegionMask, Option<DirtyRect>) {
    if contiguous && sample_source.is_none() {
        return flood_select_mask(layer, x, y, tolerance);
    }
    let w = layer.width as usize;
    let h = layer.height as usize;
    let mut mask = RegionMask::new(w, h);
    if x >= layer.width || y >= layer.height {
        return (mask, None);
    }
    let sample = sample_source.filter(|buf| buf.len() == w * h * 4);
    let start = read_sample_pixel(layer, sample, w, x as usize, y as usize);
    let tol = tolerance as i32;
    if contiguous {
        let mut stack = vec![(x as usize, y as usize)];
        while let Some((sx, sy)) = stack.pop() {
            if mask.get(sx, sy) != 0 {
                continue;
            }
            if !colors_match_straight(read_sample_pixel(layer, sample, w, sx, sy), start, tol) {
                continue;
            }
            let mut lx = sx;
            while lx > 0
                && mask.get(lx - 1, sy) == 0
                && colors_match_straight(read_sample_pixel(layer, sample, w, lx - 1, sy), start, tol)
            {
                lx -= 1;
            }
            let mut rx = sx;
            while rx + 1 < w
                && mask.get(rx + 1, sy) == 0
                && colors_match_straight(read_sample_pixel(layer, sample, w, rx + 1, sy), start, tol)
            {
                rx += 1;
            }
            mask.insert(sy, lx, rx + 1, 1);
            for ny in [sy.checked_sub(1), (sy + 1 < h).then_some(sy + 1)]
                .into_iter()
                .flatten()
            {
                mask.gaps(ny, lx, rx + 1, false, |a, b| {
                    for nx in a..b {
                        if colors_match_straight(
                            read_sample_pixel(layer, sample, w, nx, ny),
                            start,
                            tol,
                        ) {
                            stack.push((nx, ny));
                        }
                    }
                });
            }
        }
    } else {
        for sy in 0..h {
            let mut run_start = None;
            for sx in 0..w {
                let ok = colors_match_straight(read_sample_pixel(layer, sample, w, sx, sy), start, tol);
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
    let bbox = mask.tight_bbox();
    (mask, bbox)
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
        for row in 0..th as usize {
            for col in 0..tw as usize {
                let a = tile[(row * SIDE + col) * 4 + 3];
                if a != 0 {
                    let x = tx + col as i32;
                    let y = ty + row as i32;
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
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
    fn magic_select_opaque_copy_keeps_two_rings_delete_reaches_three() {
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
        for (x, alpha) in (5..).zip([0, 40, 100, 128]) {
            assert_eq!(layer.pixel_premul(x, 2), [0, 0, 0, alpha]);
        }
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

        // Zero bright/gray halo pixels anywhere inside or along the inner AA edge;
        // smooth semi-transparent AA edge preserved.
        let mut saw_semi_alpha = false;
        let near_selection = |m: &RegionMask, x: usize, y: usize| {
            m.get(x, y) != 0
                || m.get(x.wrapping_sub(1), y) == 1
                || m.get(x + 1, y) == 1
                || m.get(x, y.wrapping_sub(1)) == 1
                || m.get(x, y + 1) == 1
        };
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
        }
    }
}
