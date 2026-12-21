use crate::document::composite::div255;
use crate::document::Layer;
use crate::selection::Selection;
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolKind {
    Brush,
    Pixel,
    Eraser,
    Eyedropper,
    Fill,
    Line,
    Rect,
    Ellipse,
    SelectRect,
    MagicSelect,
    Move,
    Hand,
}

impl ToolKind {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Brush => "Brush",
            Self::Pixel => "Pixel",
            Self::Eraser => "Eraser",
            Self::Eyedropper => "Eyedropper",
            Self::Fill => "Fill",
            Self::Line => "Line",
            Self::Rect => "Rectangle",
            Self::Ellipse => "Ellipse",
            Self::SelectRect => "Select",
            Self::MagicSelect => "Magic select",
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
            Self::Line => 5,
            Self::Rect => 6,
            Self::Ellipse => 7,
            Self::SelectRect => 8,
            Self::MagicSelect => 9,
            Self::Move => 10,
            Self::Hand => 11,
        }
    }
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

/// Precomputed integer loop bounds + optional region mask pointer so `Selection::Rect` clipping
/// costs zero branches per pixel and `Selection::Region` uses a direct slice index.
struct ClipLoopBounds<'a> {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    mask: Option<(&'a [u8], usize)>,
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
                if m.len() == (*width as usize) * (*height as usize) {
                    mask = Some((m.as_slice(), *width as usize));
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
            mask.get((iy as u32 * width + ix as u32) as usize)
                .copied()
                .unwrap_or(0)
                != 0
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
    if radius <= 0.0 || color[3] == 0 {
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
    let layer_stride = layer.width as usize * 4;
    let mask_w = mask.width as usize;
    let pixels = &mut layer.pixels[..];

    if let Some((clip_mask, clip_w)) = bounds.mask {
        for iy in bounds.y0..bounds.y1 {
            let mask_row = (iy - y0) as usize * mask_w;
            let clip_row = iy as usize * clip_w;
            let pix_row = iy as usize * layer_stride;
            for ix in bounds.x0..bounds.x1 {
                let aq = mask.alpha[mask_row + (ix - x0) as usize];
                if aq == 0 || clip_mask[clip_row + ix as usize] == 0 {
                    continue;
                }
                let i = pix_row + ix as usize * 4;
                apply_brush_pixel(&mut pixels[i..i + 4], color, aq, eraser);
            }
        }
    } else {
        for iy in bounds.y0..bounds.y1 {
            let mask_row = (iy - y0) as usize * mask_w;
            let pix_row = iy as usize * layer_stride;
            for ix in bounds.x0..bounds.x1 {
                let aq = mask.alpha[mask_row + (ix - x0) as usize];
                if aq == 0 {
                    continue;
                }
                let i = pix_row + ix as usize * 4;
                apply_brush_pixel(&mut pixels[i..i + 4], color, aq, eraser);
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

/// `color` straight RGBA; composites with existing premultiplied canvas.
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
    let layer_stride = layer.width as usize * 4;
    let falloff = &cache.falloff;
    let pixels = &mut layer.pixels[..];

    for iy in bounds.y0..bounds.y1 {
        let py = iy as f64 + 0.5;
        let apy = py - y0;
        let pix_row = iy as usize * layer_stride;
        for ix in bounds.x0..bounds.x1 {
            if let Some((clip_mask, clip_w)) = bounds.mask {
                if clip_mask[iy as usize * clip_w + ix as usize] == 0 {
                    continue;
                }
            }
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
            let u = (1.0 - d2.sqrt() * inv_r).clamp(0.0, 1.0);
            let aq = falloff.sample_u8(u);
            if aq == 0 {
                continue;
            }
            let i = pix_row + ix as usize * 4;
            apply_brush_pixel(&mut pixels[i..i + 4], color, aq, eraser);
        }
    }

    Some((
        bounds.x0,
        bounds.y0,
        bounds.x1 - bounds.x0,
        bounds.y1 - bounds.y0,
    ))
}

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
    let inv = 255u32 - color[3] as u32;
    let layer_stride = layer.width as usize * 4;
    let pixels = &mut layer.pixels[..];

    if let Some((clip_mask, clip_w)) = bounds.mask {
        for iy in bounds.y0..bounds.y1 {
            let clip_row = iy as usize * clip_w;
            let pix_row = iy as usize * layer_stride;
            for ix in bounds.x0..bounds.x1 {
                if clip_mask[clip_row + ix as usize] == 0 {
                    continue;
                }
                let i = pix_row + ix as usize * 4;
                if eraser {
                    if inv == 0 {
                        pixels[i..i + 4].fill(0);
                    } else {
                        for c in 0..4 {
                            pixels[i + c] = div255(pixels[i + c] as u32 * inv) as u8;
                        }
                    }
                } else {
                    blend_premul_pixel_int(&mut pixels[i..i + 4], src);
                }
            }
        }
    } else {
        for iy in bounds.y0..bounds.y1 {
            let pix_row = iy as usize * layer_stride;
            for ix in bounds.x0..bounds.x1 {
                let i = pix_row + ix as usize * 4;
                if eraser {
                    if inv == 0 {
                        pixels[i..i + 4].fill(0);
                    } else {
                        for c in 0..4 {
                            pixels[i + c] = div255(pixels[i + c] as u32 * inv) as u8;
                        }
                    }
                } else {
                    blend_premul_pixel_int(&mut pixels[i..i + 4], src);
                }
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

fn paint_square_cell(
    pixels: &mut [u8],
    (width, height): (i32, i32),
    ix: i32,
    iy: i32,
    color: [u8; 4],
    eraser: bool,
    clip: Option<&Selection>,
) -> bool {
    if ix < 0 || iy < 0 || ix >= width || iy >= height {
        return false;
    }
    if !clip_allows_point(clip, ix, iy) {
        return false;
    }
    let i = (iy as usize * width as usize + ix as usize) * 4;
    let src = straight_to_premul_rgba(color[0], color[1], color[2], color[3]);
    let inv = 255u32 - color[3] as u32;
    if eraser {
        if inv == 0 {
            pixels[i..i + 4].fill(0);
        } else {
            for c in 0..4 {
                pixels[i + c] = div255(pixels[i + c] as u32 * inv) as u8;
            }
        }
    } else {
        blend_premul_pixel_int(&mut pixels[i..i + 4], src);
    }
    true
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
    let skip_first = p0x != p1x || p0y != p1y;
    let mut first = true;
    let mut seen: HashSet<(i32, i32)> = HashSet::new();
    let size = (layer.width as i32, layer.height as i32);
    let pixels = &mut layer.pixels[..];
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;

    bresenham_visit(p0x, p0y, p1x, p1y, |cx, cy| {
        if first && skip_first {
            first = false;
            return;
        }
        first = false;
        let ax = cx;
        let ay = cy;
        let sx0 = ax - (s - 1) / 2;
        let sy0 = ay - (s - 1) / 2;
        for iy in sy0..sy0 + s {
            for ix in sx0..sx0 + s {
                if !seen.insert((ix, iy)) {
                    continue;
                }
                if paint_square_cell(pixels, size, ix, iy, color, eraser, clip) {
                    min_x = min_x.min(ix);
                    min_y = min_y.min(iy);
                    max_x = max_x.max(ix);
                    max_y = max_y.max(iy);
                }
            }
        }
    });

    if max_x < min_x {
        None
    } else {
        Some((min_x, min_y, max_x - min_x + 1, max_y - min_y + 1))
    }
}

/// Connected pixels matching `layer[(x,y)]` within `tolerance` (straight RGBA).
/// Does not modify the layer. Uses a fast scanline fill (O(H) stack instead of 4× per-pixel pushes).
/// When `tolerance > 0` on opaque or transparent seeds, extends a 2-ring antialiased fringe (`2`)
/// up to the 50% coverage edge while keeping core pixels marked as `1`.
pub fn flood_select_mask(
    layer: &Layer,
    x: u32,
    y: u32,
    tolerance: u8,
) -> (Vec<u8>, Option<(i32, i32, i32, i32)>) {
    let w = layer.width as usize;
    let h = layer.height as usize;
    let mut mask = vec![0u8; w * h];
    if x >= layer.width || y >= layer.height {
        return (mask, None);
    }
    let start = layer.pixel_premul(x, y);
    let tol = tolerance as i32;
    let pixels = &layer.pixels;
    let matches_at = |idx: usize| -> bool {
        let p = idx * 4;
        colors_match_straight(
            [pixels[p], pixels[p + 1], pixels[p + 2], pixels[p + 3]],
            start,
            tol,
        )
    };

    let mut min_x = w as i32;
    let mut min_y = h as i32;
    let mut max_x = -1i32;
    let mut max_y = -1i32;

    let mut stack: Vec<(usize, usize)> = Vec::with_capacity(256);
    stack.push((x as usize, y as usize));

    while let Some((sx, sy)) = stack.pop() {
        let row = sy * w;
        if mask[row + sx] != 0 || !matches_at(row + sx) {
            continue;
        }
        let mut lx = sx;
        while lx > 0 && mask[row + lx - 1] == 0 && matches_at(row + lx - 1) {
            lx -= 1;
        }
        let mut rx = sx;
        while rx + 1 < w && mask[row + rx + 1] == 0 && matches_at(row + rx + 1) {
            rx += 1;
        }
        mask[row + lx..=row + rx].fill(1);
        min_x = min_x.min(lx as i32);
        max_x = max_x.max(rx as i32);
        min_y = min_y.min(sy as i32);
        max_y = max_y.max(sy as i32);

        for ny in [sy.checked_sub(1), (sy + 1 < h).then_some(sy + 1)]
            .into_iter()
            .flatten()
        {
            let nrow = ny * w;
            let mut in_span = false;
            for cx in lx..=rx {
                let ok = mask[nrow + cx] == 0 && matches_at(nrow + cx);
                if ok && !in_span {
                    stack.push((cx, ny));
                    in_span = true;
                } else if !ok {
                    in_span = false;
                }
            }
        }
    }

    if max_x < min_x {
        return (mask, None);
    }

    if tolerance > 0 && (start[3] == 255 || start[3] == 0) {
        let scan_x0 = min_x as usize;
        let scan_y0 = min_y as usize;
        let scan_x1 = max_x as usize;
        let scan_y1 = max_y as usize;

        let mut ring1: Vec<(usize, usize)> = Vec::new();
        for sy in scan_y0..=scan_y1 {
            let row = sy * w;
            for sx in scan_x0..=scan_x1 {
                if mask[row + sx] != 1 {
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
                    if mask[nidx] == 0 {
                        mask[nidx] = 3;
                        ring1.push((nx, ny));
                    }
                }
            }
        }

        let mut ring2: Vec<(usize, usize)> = Vec::new();
        if start[3] == 255 {
            for &(fx, fy) in &ring1 {
                let idx = fy * w + fx;
                let keep = matches!(
                    estimate_opaque_boundary_coverage(&layer.pixels, &mask, w, h, fx, fy, start),
                    Some((_, t)) if t < 0.50
                );
                if keep {
                    mask[idx] = 2;
                    min_x = min_x.min(fx as i32);
                    max_x = max_x.max(fx as i32);
                    min_y = min_y.min(fy as i32);
                    max_y = max_y.max(fy as i32);
                    let neighbors = [
                        fx.checked_sub(1).map(|nx| (nx, fy)),
                        (fx + 1 < w).then_some((fx + 1, fy)),
                        fy.checked_sub(1).map(|ny| (fx, ny)),
                        (fy + 1 < h).then_some((fx, fy + 1)),
                    ];
                    for (nx, ny) in neighbors.into_iter().flatten() {
                        let nidx = ny * w + nx;
                        if mask[nidx] == 0 {
                            mask[nidx] = 4;
                            ring2.push((nx, ny));
                        }
                    }
                } else {
                    mask[idx] = 0;
                }
            }
            for &(fx, fy) in &ring2 {
                let idx = fy * w + fx;
                let keep = matches!(
                    estimate_opaque_boundary_coverage(&layer.pixels, &mask, w, h, fx, fy, start),
                    Some((_, t)) if t < 0.50
                );
                if keep {
                    mask[idx] = 2;
                    min_x = min_x.min(fx as i32);
                    max_x = max_x.max(fx as i32);
                    min_y = min_y.min(fy as i32);
                    max_y = max_y.max(fy as i32);
                } else {
                    mask[idx] = 0;
                }
            }
        } else {
            for &(fx, fy) in &ring1 {
                let idx = fy * w + fx;
                let a = layer.pixels[idx * 4 + 3];
                if a > 0 && a < 128 {
                    mask[idx] = 2;
                    min_x = min_x.min(fx as i32);
                    max_x = max_x.max(fx as i32);
                    min_y = min_y.min(fy as i32);
                    max_y = max_y.max(fy as i32);
                    let neighbors = [
                        fx.checked_sub(1).map(|nx| (nx, fy)),
                        (fx + 1 < w).then_some((fx + 1, fy)),
                        fy.checked_sub(1).map(|ny| (fx, ny)),
                        (fy + 1 < h).then_some((fx, fy + 1)),
                    ];
                    for (nx, ny) in neighbors.into_iter().flatten() {
                        let nidx = ny * w + nx;
                        if mask[nidx] == 0 {
                            mask[nidx] = 4;
                            ring2.push((nx, ny));
                        }
                    }
                } else {
                    mask[idx] = 0;
                }
            }
            for &(fx, fy) in &ring2 {
                let idx = fy * w + fx;
                let a = layer.pixels[idx * 4 + 3];
                if a > 0 && a < 128 {
                    mask[idx] = 2;
                    min_x = min_x.min(fx as i32);
                    max_x = max_x.max(fx as i32);
                    min_y = min_y.min(fy as i32);
                    max_y = max_y.max(fy as i32);
                } else {
                    mask[idx] = 0;
                }
            }
        }
    }

    let bbox = Some((min_x, min_y, max_x - min_x + 1, max_y - min_y + 1));
    (mask, bbox)
}

/// Uses `hint` when present (caller must guarantee it matches `mask`), else scans the mask.
#[cfg(test)]
pub fn region_tight_bbox_or_hint(
    mask: &[u8],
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
pub fn region_tight_bbox(mask: &[u8], width: u32, height: u32) -> Option<(i32, i32, i32, i32)> {
    let w = width as i32;
    let h = height as i32;
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = -1i32;
    let mut max_y = -1i32;
    for y in 0..height {
        let row = (y * width) as usize;
        for x in 0..width {
            if mask[row + x as usize] != 0 {
                let xi = x as i32;
                let yi = y as i32;
                min_x = min_x.min(xi);
                min_y = min_y.min(yi);
                max_x = max_x.max(xi);
                max_y = max_y.max(yi);
            }
        }
    }
    if max_x < min_x {
        return None;
    }
    Some((min_x, min_y, max_x - min_x + 1, max_y - min_y + 1))
}

/// Copy premultiplied RGBA from `layer` into a `bw`×`bh` buffer; only pixels where `mask` is non-zero at doc coords.
pub fn copy_region_masked(
    layer: &Layer,
    mask: &[u8],
    bx: i32,
    by: i32,
    bw: i32,
    bh: i32,
) -> Vec<u8> {
    let w = layer.width;
    let h = layer.height;
    let mut out = vec![0u8; (bw * bh * 4) as usize];
    for row in 0..bh {
        for col in 0..bw {
            let sx = bx + col;
            let sy = by + row;
            let oi = ((row * bw + col) * 4) as usize;
            if sx >= 0 && sy >= 0 && sx < w as i32 && sy < h as i32 {
                let mi = (sy as u32 * w + sx as u32) as usize;
                if mi < mask.len() && mask[mi] != 0 {
                    let i = layer.idx(sx as u32, sy as u32);
                    out[oi..oi + 4].copy_from_slice(&layer.pixels[i..i + 4]);
                }
            }
        }
    }
    out
}

pub fn copy_region_selection(
    layer: &Layer,
    mask: &[u8],
    bx: i32,
    by: i32,
    bw: i32,
    bh: i32,
    seed_color: Option<[u8; 4]>,
) -> Vec<u8> {
    let Some(start) = seed_color else {
        return copy_region_masked(layer, mask, bx, by, bw, bh);
    };
    if start[3] != 255 {
        return copy_region_masked(layer, mask, bx, by, bw, bh);
    }
    let w = layer.width;
    let h = layer.height;
    let wu = w as usize;
    let hu = h as usize;
    let mut out = vec![0u8; (bw * bh * 4) as usize];
    for row in 0..bh {
        for col in 0..bw {
            let sx = bx + col;
            let sy = by + row;
            let oi = ((row * bw + col) * 4) as usize;
            if sx >= 0 && sy >= 0 && sx < w as i32 && sy < h as i32 {
                let mi = (sy as u32 * w + sx as u32) as usize;
                let mv = mask.get(mi).copied().unwrap_or(0);
                if mv == 1 {
                    let i = layer.idx(sx as u32, sy as u32);
                    out[oi..oi + 4].copy_from_slice(&layer.pixels[i..i + 4]);
                } else if mv == 2 {
                    if let Some((_, t)) = estimate_opaque_boundary_coverage(
                        &layer.pixels,
                        mask,
                        wu,
                        hu,
                        sx as usize,
                        sy as usize,
                        start,
                    ) {
                        let alpha = ((1.0 - t) * 255.0).round().clamp(0.0, 255.0) as u8;
                        let px = straight_to_premul_rgba(start[0], start[1], start[2], alpha);
                        out[oi..oi + 4].copy_from_slice(&px);
                    } else {
                        let i = layer.idx(sx as u32, sy as u32);
                        out[oi..oi + 4].copy_from_slice(&layer.pixels[i..i + 4]);
                    }
                }
            }
        }
    }
    out
}

pub fn clear_region_masked_rect(
    layer: &mut Layer,
    mask: &[u8],
    bx: i32,
    by: i32,
    bw: i32,
    bh: i32,
) {
    let w = layer.width as usize;
    let h = layer.height as usize;
    let expected = w * h;
    if mask.len() != expected || bw <= 0 || bh <= 0 {
        return;
    }
    let x0 = bx.max(0) as usize;
    let y0 = by.max(0) as usize;
    let x1 = (bx + bw).min(layer.width as i32).max(0) as usize;
    let y1 = (by + bh).min(layer.height as i32).max(0) as usize;
    let pixels = &mut layer.pixels[..];
    for y in y0..y1 {
        let row = y * w;
        for x in x0..x1 {
            let mi = row + x;
            if mask[mi] != 0 {
                let i = mi * 4;
                pixels[i..i + 4].fill(0);
            }
        }
    }
}

/// Clear a region selection from `layer`. When `seed_color` is provided (Magic Select with
/// `tolerance > 0`), unmixes antialiased boundary pixels against `seed_color` so deleting
/// inside soft strokes leaves smooth semi-transparent edges instead of pale halo flecks.
pub fn clear_region_selection(
    layer: &mut Layer,
    mask: &[u8],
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
    if mask.len() != w * h || bw <= 0 || bh <= 0 {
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
        let ex0 = x0.saturating_sub(3);
        let ey0 = y0.saturating_sub(3);
        let ex1 = (x1 + 3).min(w);
        let ey1 = (y1 + 3).min(h);
        let ew = ex1 - ex0;
        let eh = ey1 - ey0;
        let mut ring_state = vec![0u8; ew * eh];
        let mut ring1: Vec<(usize, usize)> = Vec::new();

        for sy in y0..y1 {
            let row = sy * w;
            for sx in x0..x1 {
                if mask[row + sx] != 1 {
                    continue;
                }
                let neighbors = [
                    sx.checked_sub(1).map(|nx| (nx, sy)),
                    (sx + 1 < w).then_some((sx + 1, sy)),
                    sy.checked_sub(1).map(|ny| (sx, ny)),
                    (sy + 1 < h).then_some((sx, sy + 1)),
                ];
                for (nx, ny) in neighbors.into_iter().flatten() {
                    if nx < ex0 || nx >= ex1 || ny < ey0 || ny >= ey1 {
                        continue;
                    }
                    let nidx = ny * w + nx;
                    if mask[nidx] == 1 {
                        continue;
                    }
                    let ridx = (ny - ey0) * ew + (nx - ex0);
                    if ring_state[ridx] == 0 {
                        ring_state[ridx] = 1;
                        ring1.push((nx, ny));
                    }
                }
            }
        }

        let mut fringe_updates: Vec<(usize, [u8; 4])> = Vec::new();
        let eval_fringe =
            |pixels: &[u8], fx: usize, fy: usize, updates: &mut Vec<(usize, [u8; 4])>| {
                let idx = fy * w + fx;
                if let Some((best_l, t)) =
                    estimate_opaque_boundary_coverage(pixels, mask, w, h, fx, fy, start)
                {
                    let alpha = (t * 255.0).round().clamp(0.0, 255.0) as u8;
                    let new_px = straight_to_premul_rgba(best_l[0], best_l[1], best_l[2], alpha);
                    updates.push((idx, new_px));
                    Some(t)
                } else {
                    if mask[idx] == 2 && pixels[idx * 4 + 3] == 255 {
                        updates.push((idx, [0, 0, 0, 0]));
                    }
                    None
                }
            };

        let mut ring2: Vec<(usize, usize)> = Vec::new();
        for &(fx, fy) in &ring1 {
            if let Some(t) = eval_fringe(&layer.pixels, fx, fy, &mut fringe_updates) {
                if t < 0.75 {
                    let neighbors = [
                        fx.checked_sub(1).map(|nx| (nx, fy)),
                        (fx + 1 < w).then_some((fx + 1, fy)),
                        fy.checked_sub(1).map(|ny| (fx, ny)),
                        (fy + 1 < h).then_some((fx, fy + 1)),
                    ];
                    for (nx, ny) in neighbors.into_iter().flatten() {
                        if nx < ex0 || nx >= ex1 || ny < ey0 || ny >= ey1 {
                            continue;
                        }
                        if mask[ny * w + nx] == 1 {
                            continue;
                        }
                        let ridx = (ny - ey0) * ew + (nx - ex0);
                        if ring_state[ridx] == 0 {
                            ring_state[ridx] = 2;
                            ring2.push((nx, ny));
                        }
                    }
                }
            }
        }

        let mut ring3: Vec<(usize, usize)> = Vec::new();
        for &(fx, fy) in &ring2 {
            if let Some(t) = eval_fringe(&layer.pixels, fx, fy, &mut fringe_updates) {
                if t < 0.55 {
                    let neighbors = [
                        fx.checked_sub(1).map(|nx| (nx, fy)),
                        (fx + 1 < w).then_some((fx + 1, fy)),
                        fy.checked_sub(1).map(|ny| (fx, ny)),
                        (fy + 1 < h).then_some((fx, fy + 1)),
                    ];
                    for (nx, ny) in neighbors.into_iter().flatten() {
                        if nx < ex0 || nx >= ex1 || ny < ey0 || ny >= ey1 {
                            continue;
                        }
                        if mask[ny * w + nx] == 1 {
                            continue;
                        }
                        let ridx = (ny - ey0) * ew + (nx - ex0);
                        if ring_state[ridx] == 0 {
                            ring_state[ridx] = 3;
                            ring3.push((nx, ny));
                        }
                    }
                }
            }
        }

        for &(fx, fy) in &ring3 {
            let _ = eval_fringe(&layer.pixels, fx, fy, &mut fringe_updates);
        }

        // Safety fallback for any mask==2 pixel outside the reached rings (e.g. other layers).
        for sy in y0..y1 {
            let row = sy * w;
            for sx in x0..x1 {
                let idx = row + sx;
                if mask[idx] == 2 {
                    let ridx = (sy - ey0) * ew + (sx - ex0);
                    if ring_state[ridx] == 0 && layer.pixels[idx * 4 + 3] == 255 {
                        fringe_updates.push((idx, [0, 0, 0, 0]));
                    }
                }
            }
        }

        let pixels = &mut layer.pixels[..];
        for y in y0..y1 {
            let row = y * w;
            for x in x0..x1 {
                let mi = row + x;
                if mask[mi] == 1 {
                    let i = mi * 4;
                    pixels[i..i + 4].fill(0);
                }
            }
        }
        for (idx, new_px) in fringe_updates {
            let i = idx * 4;
            pixels[i..i + 4].copy_from_slice(&new_px);
        }
    } else if start[3] == 0 {
        let pixels = &mut layer.pixels[..];
        for y in y0..y1 {
            let row = y * w;
            for x in x0..x1 {
                let mi = row + x;
                let mv = mask[mi];
                let i = mi * 4;
                if mv == 1 || (mv == 2 && pixels[i + 3] == 255) {
                    pixels[i..i + 4].fill(0);
                }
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
/// Only pixels where `core_mask[nidx] == 1` are skipped as core background.
fn estimate_opaque_boundary_coverage(
    pixels: &[u8],
    core_mask: &[u8],
    w: usize,
    h: usize,
    x: usize,
    y: usize,
    start: [u8; 4],
) -> Option<([u8; 4], f32)> {
    let pi = (y * w + x) * 4;
    let orig = [pixels[pi], pixels[pi + 1], pixels[pi + 2], pixels[pi + 3]];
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
        let nrow = ny * w;
        for nx in x0..=x1 {
            let nidx = nrow + nx;
            if core_mask[nidx] == 1 {
                continue;
            }
            let np = nidx * 4;
            if pixels[np + 3] != 255 {
                continue;
            }
            let dr = pixels[np] as i32 - start[0] as i32;
            let dg = pixels[np + 1] as i32 - start[1] as i32;
            let db = pixels[np + 2] as i32 - start[2] as i32;
            let d2 = dr * dr + dg * dg + db * db;
            if d2 > best_dist2 {
                best_dist2 = d2;
                best_l = [pixels[np], pixels[np + 1], pixels[np + 2], 255];
            }
        }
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
    pixels: &[u8],
    visited: &[u8],
    w: usize,
    h: usize,
    x: usize,
    y: usize,
    start: [u8; 4],
    fill_bg_rgb: [u8; 3],
) -> Option<([u8; 4], f32)> {
    let (best_l, t) = estimate_opaque_boundary_coverage(pixels, visited, w, h, x, y, start)?;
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

    let can_fill = |pixels: &[u8], visited: &[u8], cx: usize, cy: usize| -> bool {
        let idx = cy * w + cx;
        if visited[idx] != 0 || !clip_allows_point(clip, cx as i32, cy as i32) {
            return false;
        }
        let p = idx * 4;
        colors_match_straight(
            [pixels[p], pixels[p + 1], pixels[p + 2], pixels[p + 3]],
            start,
            tol,
        )
    };

    while let Some((sx, sy)) = stack.pop() {
        if !can_fill(&layer.pixels, visited, sx, sy) {
            continue;
        }
        let mut lx = sx;
        while lx > 0 && can_fill(&layer.pixels, visited, lx - 1, sy) {
            lx -= 1;
        }
        let mut rx = sx;
        while rx + 1 < w && can_fill(&layer.pixels, visited, rx + 1, sy) {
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
            let mut in_span = false;
            for cx in lx..=rx {
                let ok = can_fill(&layer.pixels, visited, cx, ny);
                if ok && !in_span {
                    stack.push((cx, ny));
                    in_span = true;
                } else if !ok {
                    in_span = false;
                }
            }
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
                let pi = idx * 4;
                let orig = [
                    layer.pixels[pi],
                    layer.pixels[pi + 1],
                    layer.pixels[pi + 2],
                    layer.pixels[pi + 3],
                ];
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
                let pi = idx * 4;
                let orig = [
                    layer.pixels[pi],
                    layer.pixels[pi + 1],
                    layer.pixels[pi + 2],
                    layer.pixels[pi + 3],
                ];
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
    let pixels = &mut layer.pixels[..];
    // Write interior filled pixels.
    for sy in scan_y0..=scan_y1 {
        let row = sy * w;
        for sx in scan_x0..=scan_x1 {
            let idx = row + sx;
            if visited[idx] != 1 {
                continue;
            }
            let pi = idx * 4;
            if start[3] == 0 && tolerance > 0 && pixels[pi + 3] > 0 && pixels[pi + 3] < 255 {
                let orig = [pixels[pi], pixels[pi + 1], pixels[pi + 2], pixels[pi + 3]];
                let out = blend_dst_over_premul(orig, fill_premul);
                pixels[pi..pi + 4].copy_from_slice(&out);
            } else if fill_premul[3] == 255 {
                pixels[pi..pi + 4].copy_from_slice(&fill_premul);
            } else {
                blend_premul_pixel_int(&mut pixels[pi..pi + 4], fill_premul);
            }
        }
    }

    // Apply antialiased fringe updates.
    for &(idx, px) in fringe_updates.iter() {
        let pi = idx * 4;
        pixels[pi..pi + 4].copy_from_slice(&px);
    }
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
        out[oi..oi + span_bytes].copy_from_slice(&layer.pixels[li..li + span_bytes]);
    }
    out
}

pub fn clear_rect(layer: &mut Layer, x: i32, y: i32, rw: i32, rh: i32) {
    let Some((x0, y0, cw, ch)) = clip_dirty_to_layer(layer, x, y, rw, rh) else {
        return;
    };
    let span_bytes = (cw * 4) as usize;
    let pixels = &mut layer.pixels[..];
    for row in y0..y0 + ch {
        let li = (row as usize * layer.width as usize + x0 as usize) * 4;
        pixels[li..li + span_bytes].fill(0);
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
    let pixels = &mut layer.pixels[..];
    for row in row_start..row_end {
        let sy = (y + row) as u32;
        for col in col_start..col_end {
            let si = ((row * rw + col) * 4) as usize;
            if si + 4 > data.len() {
                continue;
            }
            let src = [data[si], data[si + 1], data[si + 2], data[si + 3]];
            if src[3] == 0 {
                continue;
            }
            let li = (sy as usize * lw as usize + (x + col) as usize) * 4;
            blend_premul_pixel_int(&mut pixels[li..li + 4], src);
        }
    }
}

/// Single-pass SDF rectangle (filled or outlined) — fast and uniform alpha with no corner/interior overlap buildup.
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

    let layer_stride = layer.width as usize * 4;
    let falloff = &cache.falloff;
    let pixels = &mut layer.pixels[..];

    for iy in bounds.y0..bounds.y1 {
        let py = iy as f64 + 0.5;
        let dy_out = (min_y - py).max(0.0).max(py - max_y);
        let dy_in = (py - min_y).min(max_y - py);
        let pix_row = iy as usize * layer_stride;
        for ix in bounds.x0..bounds.x1 {
            if let Some((clip_mask, clip_w)) = bounds.mask {
                if clip_mask[iy as usize * clip_w + ix as usize] == 0 {
                    continue;
                }
            }
            let px = ix as f64 + 0.5;
            let dx_out = (min_x - px).max(0.0).max(px - max_x);
            let aq = if filled {
                if px >= min_x && px <= max_x && py >= min_y && py <= max_y {
                    255u8
                } else {
                    continue;
                }
            } else {
                let d = if dx_out > 0.0 || dy_out > 0.0 {
                    (dx_out * dx_out + dy_out * dy_out).sqrt()
                } else {
                    let dx_in = (px - min_x).min(max_x - px);
                    dx_in.min(dy_in).max(0.0)
                };
                if d >= r {
                    continue;
                }
                falloff.sample_u8((1.0 - d * inv_r).clamp(0.0, 1.0))
            };
            if aq == 0 {
                continue;
            }
            let i = pix_row + ix as usize * 4;
            apply_brush_pixel(&mut pixels[i..i + 4], color, aq, eraser);
        }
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

    let layer_stride = layer.width as usize * 4;
    let falloff = &cache.falloff;
    let pixels = &mut layer.pixels[..];

    for iy in bounds.y0..bounds.y1 {
        let ey = iy as f64 + 0.5 - cy;
        let pix_row = iy as usize * layer_stride;
        for ix in bounds.x0..bounds.x1 {
            if let Some((clip_mask, clip_w)) = bounds.mask {
                if clip_mask[iy as usize * clip_w + ix as usize] == 0 {
                    continue;
                }
            }
            let ex = ix as f64 + 0.5 - cx;
            let signed_d = ellipse_signed_distance(ex, ey, rx, ry);
            let aq = if filled {
                ellipse_fill_coverage(signed_d)
            } else {
                let d = signed_d.abs();
                if d >= r {
                    continue;
                }
                falloff.sample_u8((1.0 - d * inv_r).clamp(0.0, 1.0))
            };
            if aq == 0 {
                continue;
            }
            let i = pix_row + ix as usize * 4;
            apply_brush_pixel(&mut pixels[i..i + 4], color, aq, eraser);
        }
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

#[cfg(test)]
mod tests {
    use super::*;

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
            assert!(scratch.visited.iter().all(|&v| v == 0));
            assert_eq!(
                *visited_ptr.get_or_insert(scratch.visited.as_ptr()),
                scratch.visited.as_ptr()
            );
        }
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
        assert_eq!(mask.iter().filter(|&&v| v != 0).count(), 20);
    }

    #[test]
    fn t21_tool_kind_uniqueness() {
        use std::collections::HashSet;
        let all = [
            ToolKind::Brush,
            ToolKind::Pixel,
            ToolKind::Eraser,
            ToolKind::Eyedropper,
            ToolKind::Fill,
            ToolKind::Line,
            ToolKind::Rect,
            ToolKind::Ellipse,
            ToolKind::SelectRect,
            ToolKind::MagicSelect,
            ToolKind::Move,
            ToolKind::Hand,
        ];
        let mut names = HashSet::new();
        let mut indices = HashSet::new();
        for tool in all {
            assert!(names.insert(tool.display_name()));
            assert!(indices.insert(tool.dropdown_index()));
        }
        assert_eq!(indices.len(), 12);
        assert!((0..12).all(|i| indices.contains(&i)));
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
    fn t22_region_tight_bbox_and_hint() {
        assert_eq!(region_tight_bbox(&[0u8; 16], 4, 4), None);

        let mut mask = vec![0u8; 16];
        mask[5] = 1; // (1, 1)
        assert_eq!(region_tight_bbox(&mask, 4, 4), Some((1, 1, 1, 1)));
        mask[10] = 1; // (2, 2)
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
        layer.pixels = [200, 100, 50, 255].repeat(16).into();
        let mut mask = vec![0u8; 16];
        mask[5] = 1; // (1, 1)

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
        assert_eq!(mask.iter().filter(|&&v| v != 0).count(), 1);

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
            mask.iter().all(|&v| v <= 2),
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
        let check_no_gray_halo = |l: &Layer, m: &[u8], label: &str| {
            let lw = l.width as usize;
            let lh = l.height as usize;
            let mut semi = 0usize;
            for y in 0..lh {
                for x in 0..lw {
                    let idx = y * lw + x;
                    let p = l.pixel_premul(x as u32, y as u32);
                    if p[3] > 0 && p[3] < 255 {
                        semi += 1;
                    }
                    let near_sel = m[idx] != 0
                        || (x > 0 && m[idx - 1] == 1)
                        || (x + 1 < lw && m[idx + 1] == 1)
                        || (y > 0 && m[idx - lw] == 1)
                        || (y + 1 < lh && m[idx + lw] == 1);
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
                let idx = y * red_layer.width as usize + x;
                let p = red_layer.pixel_premul(x as u32, y as u32);
                if p[3] > 0 && p[3] < 255 {
                    red_semi += 1;
                }
                let near_sel = rmask[idx] != 0
                    || (x > 0 && rmask[idx - 1] == 1)
                    || (x + 1 < red_layer.width as usize && rmask[idx + 1] == 1)
                    || (y > 0 && rmask[idx - red_layer.width as usize] == 1)
                    || (y + 1 < red_layer.height as usize
                        && rmask[idx + red_layer.width as usize] == 1);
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
        for px in orange_layer.pixels.chunks_exact_mut(4) {
            px.copy_from_slice(&orange);
        }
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
}
