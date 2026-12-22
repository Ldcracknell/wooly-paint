//! Pure-Rust floating-selection geometry and rasterizer (replaces Cairo matrix/surface code).

use crate::state::FloatingSelection;
use rayon::prelude::*;
use std::mem::MaybeUninit;

/// Screen-space handle hit radius, in pixels.
pub const FLOAT_HANDLE_PX: f64 = 8.0;
/// Rotation handle sits this many screen pixels beyond the top edge.
pub const FLOAT_ROT_OFFSET_PX: f64 = 22.0;

/// 2D affine transform matching Cairo's `Matrix` layout:
/// `x' = xx·x + xy·y + x0`, `y' = yx·x + yy·y + y0`.
#[derive(Clone, Copy, Debug)]
pub struct Affine2 {
    pub xx: f64,
    pub yx: f64,
    pub xy: f64,
    pub yy: f64,
    pub x0: f64,
    pub y0: f64,
}

impl Affine2 {
    #[inline]
    pub fn identity() -> Self {
        Self {
            xx: 1.0,
            yx: 0.0,
            xy: 0.0,
            yy: 1.0,
            x0: 0.0,
            y0: 0.0,
        }
    }

    #[inline]
    pub fn rotate(self, radians: f64) -> Self {
        let (s, c) = radians.sin_cos();
        // Cairo: xx=cos, yx=sin, xy=-sin, yy=cos (clockwise in y-down).
        Self {
            xx: self.xx * c + self.xy * s,
            yx: self.yx * c + self.yy * s,
            xy: self.xx * (-s) + self.xy * c,
            yy: self.yx * (-s) + self.yy * c,
            x0: self.x0,
            y0: self.y0,
        }
    }

    #[inline]
    pub fn transform_point(self, x: f64, y: f64) -> (f64, f64) {
        (
            self.xx * x + self.xy * y + self.x0,
            self.yx * x + self.yy * y + self.y0,
        )
    }

    #[inline]
    pub fn transform_distance(self, dx: f64, dy: f64) -> (f64, f64) {
        (self.xx * dx + self.xy * dy, self.yx * dx + self.yy * dy)
    }

    #[inline]
    pub fn try_invert(self) -> Option<Self> {
        let det = self.xx * self.yy - self.xy * self.yx;
        if det.abs() < 1e-18 {
            return None;
        }
        let inv_det = 1.0 / det;
        let xx = self.yy * inv_det;
        let yy = self.xx * inv_det;
        let xy = -self.xy * inv_det;
        let yx = -self.yx * inv_det;
        Some(Self {
            xx,
            yx,
            xy,
            yy,
            x0: -(xx * self.x0 + xy * self.y0),
            y0: -(yx * self.x0 + yy * self.y0),
        })
    }
}

#[inline]
pub fn floating_size(f: &FloatingSelection) -> (f64, f64) {
    (f.w.max(1) as f64, f.h.max(1) as f64)
}

#[inline]
pub fn floating_image_to_doc_matrix(f: &FloatingSelection) -> Affine2 {
    let (fw, fh) = floating_size(f);
    let cx = f.x + fw * 0.5;
    let cy = f.y + fh * 0.5;
    let sx = f.scale_x * if f.flip_h { -1.0 } else { 1.0 };
    let sy = f.scale_y * if f.flip_v { -1.0 } else { 1.0 };
    let (s, c) = f.angle_deg.to_radians().sin_cos();
    // Preserve the old rotate-then-scale evaluation order, including signed zeros.
    let xx = (c + 0.0 * s) * sx;
    let yx = (0.0 * c + s) * sx;
    let xy = (-s + 0.0 * c) * sy;
    let yy = (0.0 * (-s) + c) * sy;
    let tx = -fw * 0.5;
    let ty = -fh * 0.5;
    Affine2 {
        xx,
        yx,
        xy,
        yy,
        x0: cx + (xx * tx + xy * ty),
        y0: cy + (yx * tx + yy * ty),
    }
}

pub fn floating_quad_doc(f: &FloatingSelection) -> [(f64, f64); 4] {
    let m = floating_image_to_doc_matrix(f);
    let (fw, fh) = floating_size(f);
    [(0.0, 0.0), (fw, 0.0), (fw, fh), (0.0, fh)].map(|(px, py)| m.transform_point(px, py))
}

fn doc_point_in_floating_with_matrix(
    doc_x: f64,
    doc_y: f64,
    f: &FloatingSelection,
    m: Affine2,
) -> bool {
    if f.scale_x <= 0.0 || f.scale_y <= 0.0 {
        return false;
    }
    let Some(inv) = m.try_invert() else {
        return false;
    };
    let (lx, ly) = inv.transform_point(doc_x, doc_y);
    lx >= -1e-3 && ly >= -1e-3 && lx <= f.w as f64 + 1e-3 && ly <= f.h as f64 + 1e-3
}

#[allow(dead_code)]
pub fn doc_point_in_floating(doc_x: f64, doc_y: f64, f: &FloatingSelection) -> bool {
    if f.scale_x <= 0.0 || f.scale_y <= 0.0 {
        return false;
    }
    doc_point_in_floating_with_matrix(doc_x, doc_y, f, floating_image_to_doc_matrix(f))
}

pub fn floating_transform_center(f: &FloatingSelection) -> (f64, f64) {
    let (fw, fh) = floating_size(f);
    (f.x + fw * 0.5, f.y + fh * 0.5)
}

pub fn corner_local(i: u8, w: f64, h: f64) -> (f64, f64) {
    match i % 4 {
        0 => (0.0, 0.0),
        1 => (w, 0.0),
        2 => (w, h),
        _ => (0.0, h),
    }
}

/// Opposite edge's midpoint (local) used as fixed anchor when dragging edge `e`.
pub fn edge_anchor_local_for_resize(edge: u8, fw: f64, fh: f64) -> (f64, f64) {
    match edge % 4 {
        0 => (fw * 0.5, fh),
        1 => (0.0, fh * 0.5),
        2 => (fw * 0.5, 0.0),
        _ => (fw, fh * 0.5),
    }
}

#[inline]
fn rot_vec(s: f64, c: f64, vx: f64, vy: f64) -> (f64, f64) {
    (c * vx - s * vy, s * vx + c * vy)
}

#[inline]
fn rot_vec_inv(s: f64, c: f64, vx: f64, vy: f64) -> (f64, f64) {
    (c * vx + s * vy, (-s) * vx + c * vy)
}

fn dist_point(a: (f64, f64), b: (f64, f64)) -> f64 {
    let dx = a.0 - b.0;
    let dy = a.1 - b.1;
    (dx * dx + dy * dy).sqrt()
}

fn dist_seg(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let (px, py) = p;
    let (ax, ay) = a;
    let (bx, by) = b;
    let abx = bx - ax;
    let aby = by - ay;
    let apx = px - ax;
    let apy = py - ay;
    let ab2 = abx * abx + aby * aby;
    if ab2 < 1e-18 {
        return dist_point(p, a);
    }
    let t = ((apx * abx + apy * aby) / ab2).clamp(0.0, 1.0);
    dist_point(p, (ax + t * abx, ay + t * aby))
}

pub fn floating_handle_radius_doc(zoom: f64) -> f64 {
    FLOAT_HANDLE_PX / zoom.max(0.001)
}

fn rotate_handle_with_matrix(f: &FloatingSelection, zoom: f64, m: Affine2) -> (f64, f64) {
    let (fw, _) = floating_size(f);
    let top_mid = m.transform_point(fw * 0.5, 0.0);
    let c = floating_transform_center(f);
    let offset_doc = FLOAT_ROT_OFFSET_PX / zoom.max(0.001);
    let vx = top_mid.0 - c.0;
    let vy = top_mid.1 - c.1;
    let len = (vx * vx + vy * vy).sqrt();
    if len < 1e-6 {
        return (top_mid.0, top_mid.1 - offset_doc);
    }
    (
        top_mid.0 + vx / len * offset_doc,
        top_mid.1 + vy / len * offset_doc,
    )
}

pub fn floating_rotate_handle_doc(f: &FloatingSelection, zoom: f64) -> (f64, f64) {
    rotate_handle_with_matrix(f, zoom, floating_image_to_doc_matrix(f))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloatPress {
    Outside,
    Rotate,
    Corner(u8),
    Edge(u8),
    Body,
}

pub fn float_press_at(doc_x: f64, doc_y: f64, zoom: f64, f: &FloatingSelection) -> FloatPress {
    let r = floating_handle_radius_doc(zoom);
    let m = floating_image_to_doc_matrix(f);
    let hr = rotate_handle_with_matrix(f, zoom, m);
    if dist_point((doc_x, doc_y), hr) <= r * 1.45 {
        return FloatPress::Rotate;
    }
    let (fw, fh) = floating_size(f);
    let corners = [
        m.transform_point(0.0, 0.0),
        m.transform_point(fw, 0.0),
        m.transform_point(fw, fh),
        m.transform_point(0.0, fh),
    ];
    for (i, &p) in corners.iter().enumerate() {
        if dist_point((doc_x, doc_y), p) <= r {
            return FloatPress::Corner(i as u8);
        }
    }
    for e in 0usize..4usize {
        if dist_seg((doc_x, doc_y), corners[e], corners[(e + 1) % 4]) <= r {
            return FloatPress::Edge(e as u8);
        }
    }
    if doc_point_in_floating_with_matrix(doc_x, doc_y, f, m) {
        FloatPress::Body
    } else {
        FloatPress::Outside
    }
}

#[inline]
fn resize_axis_scale(mut raw: f64, flip: &mut bool, flip_sign: &mut f64) -> f64 {
    if raw < 0.0 {
        *flip = !*flip;
        *flip_sign = -*flip_sign;
        raw = -raw;
    }
    raw.clamp(0.02, 100.0)
}

#[allow(clippy::too_many_arguments)]
fn finish_resize(
    f: &mut FloatingSelection,
    sx: f64,
    sy: f64,
    fh_s: f64,
    fv_s: f64,
    ux_a: f64,
    uy_a: f64,
    anchor_doc: (f64, f64),
    fw: f64,
    fh: f64,
    s: f64,
    c: f64,
) {
    let sxu_x = sx * fh_s * ux_a;
    let sxu_y = sy * fv_s * uy_a;
    let (rx, ry) = rot_vec(s, c, sxu_x, sxu_y);
    let cx = anchor_doc.0 - rx;
    let cy = anchor_doc.1 - ry;
    f.x = cx - fw * 0.5;
    f.y = cy - fh * 0.5;
    f.scale_x = sx;
    f.scale_y = sy;
}

pub fn apply_floating_resize_corner(
    f: &mut FloatingSelection,
    dragged_corner: u8,
    anchor_doc: (f64, f64),
    p_doc: (f64, f64),
) {
    let (fw, fh) = floating_size(f);
    let opp = (dragged_corner + 2) % 4;
    let (ax, ay) = corner_local(opp, fw, fh);
    let (dx, dy) = corner_local(dragged_corner, fw, fh);
    let ux_a = ax - fw * 0.5;
    let uy_a = ay - fh * 0.5;
    let ux_d = dx - fw * 0.5;
    let uy_d = dy - fh * 0.5;
    let dux = ux_d - ux_a;
    let duy = uy_d - uy_a;
    let mut fh_s = if f.flip_h { -1.0 } else { 1.0 };
    let mut fv_s = if f.flip_v { -1.0 } else { 1.0 };
    let vx = p_doc.0 - anchor_doc.0;
    let vy = p_doc.1 - anchor_doc.1;
    let (s, c) = f.angle_deg.to_radians().sin_cos();
    let (wx, wy) = rot_vec_inv(s, c, vx, vy);
    let raw_x = wx / (fh_s * dux);
    let sx = resize_axis_scale(raw_x, &mut f.flip_h, &mut fh_s);
    let raw_y = wy / (fv_s * duy);
    let sy = resize_axis_scale(raw_y, &mut f.flip_v, &mut fv_s);
    finish_resize(f, sx, sy, fh_s, fv_s, ux_a, uy_a, anchor_doc, fw, fh, s, c);
}

pub fn apply_floating_resize_edge(
    f: &mut FloatingSelection,
    edge: u8,
    anchor_doc: (f64, f64),
    p_doc: (f64, f64),
) {
    let (fw, fh) = floating_size(f);
    let mut fh_s = if f.flip_h { -1.0 } else { 1.0 };
    let mut fv_s = if f.flip_v { -1.0 } else { 1.0 };
    let vx = p_doc.0 - anchor_doc.0;
    let vy = p_doc.1 - anchor_doc.1;
    let (s, c) = f.angle_deg.to_radians().sin_cos();
    let (wx, wy) = rot_vec_inv(s, c, vx, vy);
    let sx = f.scale_x;
    let sy = f.scale_y;
    let (sx, sy) = match edge % 4 {
        0 => {
            let raw = -wy / (fv_s * fh);
            (sx, resize_axis_scale(raw, &mut f.flip_v, &mut fv_s))
        }
        1 => {
            let raw = wx / (fh_s * fw);
            (resize_axis_scale(raw, &mut f.flip_h, &mut fh_s), sy)
        }
        2 => {
            let raw = wy / (fv_s * fh);
            (sx, resize_axis_scale(raw, &mut f.flip_v, &mut fv_s))
        }
        _ => {
            let raw = wx / (fh_s * (-fw));
            (resize_axis_scale(raw, &mut f.flip_h, &mut fh_s), sy)
        }
    };
    let (ux_a, uy_a) = match edge % 4 {
        0 => (0.0, fh * 0.5),
        1 => (-fw * 0.5, 0.0),
        2 => (0.0, -fh * 0.5),
        _ => (fw * 0.5, 0.0),
    };
    finish_resize(f, sx, sy, fh_s, fv_s, ux_a, uy_a, anchor_doc, fw, fh, s, c);
}

/// True when rotation is a multiple of 90° (including tiny negative drift).
pub fn angle_is_axis_aligned(angle_deg: f64) -> bool {
    let r = angle_deg.rem_euclid(90.0);
    r < 1e-4 || (90.0 - r) < 1e-4
}

fn is_integer_scale(f: &FloatingSelection) -> bool {
    (f.scale_x - f.scale_x.round()).abs() < 1e-4 && (f.scale_y - f.scale_y.round()).abs() < 1e-4
}

pub fn use_nearest_filter(f: &FloatingSelection) -> bool {
    angle_is_axis_aligned(f.angle_deg) && is_integer_scale(f)
}

#[inline]
fn floor_to_i32(v: f64) -> i32 {
    let xi = v as i32;
    if v < xi as f64 {
        xi.saturating_sub(1)
    } else {
        xi
    }
}

#[inline]
fn sample_premul(data: &[u8], w: i32, h: i32, x: i32, y: i32) -> [u8; 4] {
    if x < 0 || y < 0 || x >= w || y >= h {
        return [0, 0, 0, 0];
    }
    let (pixels, _) = data.as_chunks::<4>();
    let Some(i) = (y as usize)
        .checked_mul(w as usize)
        .and_then(|v| v.checked_add(x as usize))
    else {
        return [0, 0, 0, 0];
    };
    match pixels.get(i) {
        Some(p) => *p,
        None => [0, 0, 0, 0],
    }
}

#[inline]
fn round_u8(v: f64) -> u8 {
    // 0.5.next_down(): matches `v.round().clamp(0.0, 255.0) as u8` for every f64.
    (v + 0.499_999_999_999_999_94) as u8
}

#[inline]
fn lerp_u8(a: u8, b: u8, t: f64) -> u8 {
    round_u8(a as f64 + (b as f64 - a as f64) * t)
}

// Fixed-point weights differ by ±1 LSB at rounding boundaries (see
// `fixed_point_bilinear_parity_report`), so keep the f64 formula and only skip the
// saturating cast when `t` is in [0, 1).
#[inline]
fn lerp_u8_unit(a: u8, b: u8, t: f64) -> u8 {
    let v = a as f64 + (b as f64 - a as f64) * t + 0.499_999_999_999_999_94;
    // SAFETY: `a`/`b` are u8 and `t` is in [0, 1), so `v` is in [0.5, 255.5].
    unsafe { v.to_int_unchecked::<u8>() }
}

#[inline]
fn bilinear_mix(
    p00: [u8; 4],
    p10: [u8; 4],
    p01: [u8; 4],
    p11: [u8; 4],
    tx: f64,
    ty: f64,
) -> [u8; 4] {
    let mut out = [0u8; 4];
    if (0.0..1.0).contains(&tx) && (0.0..1.0).contains(&ty) {
        for c in 0..4 {
            let a = lerp_u8_unit(p00[c], p10[c], tx);
            let b = lerp_u8_unit(p01[c], p11[c], tx);
            out[c] = lerp_u8_unit(a, b, ty);
        }
    } else {
        for c in 0..4 {
            let a = lerp_u8(p00[c], p10[c], tx);
            let b = lerp_u8(p01[c], p11[c], tx);
            out[c] = lerp_u8(a, b, ty);
        }
    }
    out
}

#[inline]
fn sample_bilinear_premul(data: &[u8], w: i32, h: i32, lx: f64, ly: f64) -> [u8; 4] {
    let x0 = floor_to_i32(lx);
    let y0 = floor_to_i32(ly);
    let tx = lx - x0 as f64;
    let ty = ly - y0 as f64;
    let x1 = x0.saturating_add(1);
    let y1 = y0.saturating_add(1);
    if x0 >= 0 && y0 >= 0 && x1 < w && y1 < h {
        let (pixels, _) = data.as_chunks::<4>();
        let stride = w as u64;
        let i00 = y0 as u64 * stride + x0 as u64;
        let i11 = i00 + stride + 1;
        if i11 < pixels.len() as u64 {
            let i00 = i00 as usize;
            let stride = stride as usize;
            return bilinear_mix(
                pixels[i00],
                pixels[i00 + 1],
                pixels[i00 + stride],
                pixels[i11 as usize],
                tx,
                ty,
            );
        }
    }
    let p00 = sample_premul(data, w, h, x0, y0);
    let p10 = sample_premul(data, w, h, x1, y0);
    let p01 = sample_premul(data, w, h, x0, y1);
    let p11 = sample_premul(data, w, h, x1, y1);
    bilinear_mix(p00, p10, p01, p11, tx, ty)
}

fn snap_near_int(v: f64) -> f64 {
    let r = v.round();
    if (v - r).abs() < 1e-9 {
        r
    } else {
        v
    }
}

fn transformed_aabb(f: &FloatingSelection) -> Option<(f64, f64, f64, f64)> {
    if f.scale_x <= 0.0 || f.scale_y <= 0.0 || f.w <= 0 || f.h <= 0 {
        return None;
    }
    let pts = floating_quad_doc(f);
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (dx, dy) in pts {
        let dx = snap_near_int(dx);
        let dy = snap_near_int(dy);
        min_x = min_x.min(dx);
        min_y = min_y.min(dy);
        max_x = max_x.max(dx);
        max_y = max_y.max(dy);
    }
    Some((min_x, min_y, max_x, max_y))
}

fn translation_fast_path(
    f: &FloatingSelection,
    inv: &Affine2,
    min_ix: i32,
    min_iy: i32,
    rw: i32,
    rh: i32,
    nearest: bool,
) -> Option<(i64, i64)> {
    if !nearest || f.flip_h || f.flip_v {
        return None;
    }
    if !((f.scale_x - 1.0).abs() <= 1e-12 && (f.scale_y - 1.0).abs() <= 1e-12) {
        return None;
    }
    let rem = f.angle_deg.rem_euclid(360.0);
    if !(rem < 1e-9 || 360.0 - rem < 1e-9) {
        return None;
    }
    let tx = inv.x0.round();
    let ty = inv.y0.round();
    if !(tx.abs() < 1e9 && ty.abs() < 1e9) {
        return None;
    }
    let max_dx = (min_ix as f64 + 0.5)
        .abs()
        .max((min_ix as f64 + rw as f64 - 0.5).abs());
    let max_dy = (min_iy as f64 + 0.5)
        .abs()
        .max((min_iy as f64 + rh as f64 - 0.5).abs());
    if !(max_dx < 1e9 && max_dy < 1e9) {
        return None;
    }
    let err_x = (inv.xx - 1.0).abs() * max_dx + inv.xy.abs() * max_dy + (inv.x0 - tx).abs();
    let err_y = inv.yx.abs() * max_dx + (inv.yy - 1.0).abs() * max_dy + (inv.y0 - ty).abs();
    if !(err_x < 0.05 && err_y < 0.05) {
        return None;
    }
    Some((min_ix as i64 + tx as i64, min_iy as i64 + ty as i64))
}

fn rasterize_into(
    f: &FloatingSelection,
    min_ix: i32,
    min_iy: i32,
    rw: i32,
    rh: i32,
    nearest: bool,
) -> Option<Vec<u8>> {
    if rw <= 0 || rh <= 0 {
        return None;
    }
    let inv = floating_image_to_doc_matrix(f).try_invert()?;
    let fw = f.w;
    let fh = f.h;
    let expected = (fw.max(0) as usize)
        .saturating_mul(fh.max(0) as usize)
        .saturating_mul(4);
    if f.data.len() < expected {
        return None;
    }
    let rw_usize = rw as usize;
    let rh_usize = rh as usize;
    let out_len = rw_usize.checked_mul(rh_usize)?.checked_mul(4)?;
    let row_bytes = rw_usize * 4;
    let step_x = (inv.xx, inv.yx);
    let step_y = (inv.xy, inv.yy);
    let min_step = step_x.0.hypot(step_x.1).min(step_y.0.hypot(step_y.1));
    let samples: usize = if nearest {
        1
    } else if min_step > 4.0 {
        4
    } else if min_step > 2.0 {
        2
    } else {
        1
    };
    let parallel = rw_usize * rh_usize >= 64 * 1024 && rh_usize >= 8;
    let min_ix_f = min_ix as f64;
    let min_iy_f = min_iy as f64;
    let mut out: Vec<u8> = Vec::with_capacity(out_len);
    {
        let spare = &mut out.spare_capacity_mut()[..out_len];
        if let Some((sx0, sy0)) = translation_fast_path(f, &inv, min_ix, min_iy, rw, rh, nearest) {
            let data = f.data.as_slice();
            let fill_row = |row: usize, out_row: &mut [MaybeUninit<u8>]| {
                let sy = sy0 + row as i64;
                if sy < 0 || sy >= fh as i64 {
                    out_row.fill(MaybeUninit::new(0));
                    return;
                }
                let c0 = (-sx0).max(0).min(rw as i64);
                let c1 = (rw as i64).min(fw as i64 - sx0).max(0);
                if c0 >= c1 {
                    out_row.fill(MaybeUninit::new(0));
                    return;
                }
                let c0 = c0 as usize;
                let c1 = c1 as usize;
                let start_byte = c0 * 4;
                let end_byte = c1 * 4;
                out_row[..start_byte].fill(MaybeUninit::new(0));
                let src_x = sx0 + c0 as i64;
                let src_off = (sy as usize * fw as usize + src_x as usize) * 4;
                let src_len = end_byte - start_byte;
                let src = &data[src_off..src_off + src_len];
                out_row[start_byte..end_byte].write_copy_of_slice(src);
                out_row[end_byte..].fill(MaybeUninit::new(0));
            };
            if parallel {
                spare
                    .par_chunks_exact_mut(row_bytes)
                    .enumerate()
                    .for_each(|(row, out_row)| fill_row(row, out_row));
            } else {
                spare
                    .chunks_exact_mut(row_bytes)
                    .enumerate()
                    .for_each(|(row, out_row)| fill_row(row, out_row));
            }
        } else {
            let data = f.data.as_slice();
            let x_start = min_ix_f + 0.5;
            let y_start = min_iy_f + 0.5;
            let inv_n = 1.0 / samples as f64;
            let sample_count = (samples * samples) as u32;
            let half = sample_count / 2;
            let shift = if samples == 4 { 4u32 } else { 2u32 };
            let offsets = [0.5 * inv_n, 1.5 * inv_n, 2.5 * inv_n, 3.5 * inv_n];
            let offsets = &offsets[..samples];
            let fill_row = |row: usize, out_row: &mut [MaybeUninit<u8>]| {
                let row_base = min_iy_f + row as f64;
                if samples == 1 {
                    let dy = y_start + row as f64;
                    if nearest {
                        for (col, dst) in out_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                            let dx = x_start + col as f64;
                            let (lx, ly) = inv.transform_point(dx, dy);
                            let px =
                                sample_premul(data, fw, fh, floor_to_i32(lx), floor_to_i32(ly));
                            dst[0].write(px[0]);
                            dst[1].write(px[1]);
                            dst[2].write(px[2]);
                            dst[3].write(px[3]);
                        }
                    } else {
                        for (col, dst) in out_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                            let dx = x_start + col as f64;
                            let (lx, ly) = inv.transform_point(dx, dy);
                            let px = sample_bilinear_premul(data, fw, fh, lx - 0.5, ly - 0.5);
                            dst[0].write(px[0]);
                            dst[1].write(px[1]);
                            dst[2].write(px[2]);
                            dst[3].write(px[3]);
                        }
                    }
                } else {
                    let mut dy_samples = [0.0f64; 4];
                    for (dy, &off) in dy_samples.iter_mut().zip(offsets) {
                        *dy = row_base + off;
                    }
                    for (col, dst) in out_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let col_base = min_ix_f + col as f64;
                        let mut sum = [0u32; 4];
                        for &dy in &dy_samples[..samples] {
                            for &off in offsets {
                                let dx = col_base + off;
                                let (lx, ly) = inv.transform_point(dx, dy);
                                let p =
                                    sample_bilinear_premul(data, fw, fh, lx - 0.5, ly - 0.5);
                                sum[0] += p[0] as u32;
                                sum[1] += p[1] as u32;
                                sum[2] += p[2] as u32;
                                sum[3] += p[3] as u32;
                            }
                        }
                        dst[0].write(((sum[0] + half) >> shift) as u8);
                        dst[1].write(((sum[1] + half) >> shift) as u8);
                        dst[2].write(((sum[2] + half) >> shift) as u8);
                        dst[3].write(((sum[3] + half) >> shift) as u8);
                    }
                }
            };
            if parallel {
                spare
                    .par_chunks_exact_mut(row_bytes)
                    .enumerate()
                    .for_each(|(row, out_row)| fill_row(row, out_row));
            } else {
                spare
                    .chunks_exact_mut(row_bytes)
                    .enumerate()
                    .for_each(|(row, out_row)| fill_row(row, out_row));
            }
        }
    }
    // SAFETY: every byte of `spare` (length `out_len`) is initialized by the row loops above.
    unsafe {
        out.set_len(out_len);
    }
    Some(out)
}

/// Rasterize a floating selection to premultiplied RGBA, clipped to the document.
/// Returns `(x, y, w, h, pixels)` in document space, or `None` if nothing lands on canvas.
pub fn rasterize_floating_to_premul_clipped(
    f: &FloatingSelection,
    doc_w: u32,
    doc_h: u32,
) -> Option<(i32, i32, i32, i32, Vec<u8>)> {
    let (min_x, min_y, max_x, max_y) = transformed_aabb(f)?;
    let mut min_ix = min_x.floor() as i32;
    let mut min_iy = min_y.floor() as i32;
    let mut max_ix = max_x.ceil() as i32;
    let mut max_iy = max_y.ceil() as i32;
    min_ix = min_ix.max(0);
    min_iy = min_iy.max(0);
    max_ix = max_ix.min(doc_w as i32);
    max_iy = max_iy.min(doc_h as i32);
    let rw = max_ix - min_ix;
    let rh = max_iy - min_iy;
    if rw <= 0 || rh <= 0 {
        return None;
    }
    let premul = rasterize_into(f, min_ix, min_iy, rw, rh, use_nearest_filter(f))?;
    Some((min_ix, min_iy, rw, rh, premul))
}

/// Rasterize an unclipped preview whose longest side is at most `max_dim`.
#[cfg(test)]
pub fn rasterize_floating_preview_rgba(
    f: &FloatingSelection,
    max_dim: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    let (min_x, min_y, max_x, max_y) = transformed_aabb(f)?;
    let min_ix = min_x.floor() as i32;
    let min_iy = min_y.floor() as i32;
    let max_ix = max_x.ceil() as i32;
    let max_iy = max_y.ceil() as i32;
    let rw = (max_ix - min_ix).max(1);
    let rh = (max_iy - min_iy).max(1);
    let max_dim = max_dim.max(1) as i32;
    let scale = (max_dim as f64 / rw.max(rh) as f64).min(1.0);
    if (scale - 1.0).abs() < 1e-9 {
        let premul = rasterize_into(f, min_ix, min_iy, rw, rh, use_nearest_filter(f))?;
        return Some((rw as u32, rh as u32, premul));
    }
    let ow = ((rw as f64 * scale).round() as i32).max(1);
    let oh = ((rh as f64 * scale).round() as i32).max(1);
    let full = rasterize_into(f, min_ix, min_iy, rw, rh, false)?;
    let mut out = vec![0u8; (ow * oh * 4) as usize];
    for y in 0..oh {
        let sy = ((y as f64 + 0.5) / scale - 0.5).clamp(0.0, (rh - 1) as f64);
        for x in 0..ow {
            let sx = ((x as f64 + 0.5) / scale - 0.5).clamp(0.0, (rw - 1) as f64);
            let px = sample_bilinear_premul(&full, rw, rh, sx, sy);
            let di = ((y * ow + x) * 4) as usize;
            out[di..di + 4].copy_from_slice(&px);
        }
    }
    Some((ow as u32, oh as u32, out))
}

/// Document-space quad corners and matching source UVs in 0..1, for GPU preview.
pub fn floating_quad_and_uvs(f: &FloatingSelection) -> ([(f64, f64); 4], [(f32, f32); 4]) {
    let quad = floating_quad_doc(f);
    let uvs = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
    (quad, uvs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: i32, h: i32, rgba: [u8; 4]) -> FloatingSelection {
        let mut data = vec![0u8; (w * h * 4) as usize];
        for px in data.chunks_exact_mut(4) {
            px.copy_from_slice(&rgba);
        }
        FloatingSelection::new_pasted(w, h, data, 0.0, 0.0)
    }

    fn pixel_at(buf: &[u8], w: i32, x: i32, y: i32) -> [u8; 4] {
        let i = ((y * w + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    }

    #[test]
    fn identity_rasterize_matches_source() {
        let mut f = solid(2, 2, [10, 20, 30, 255]);
        f.data[0..4].copy_from_slice(&[1, 2, 3, 255]);
        f.data[4..8].copy_from_slice(&[4, 5, 6, 255]);
        let (x, y, w, h, buf) = rasterize_floating_to_premul_clipped(&f, 8, 8).unwrap();
        assert_eq!((x, y, w, h), (0, 0, 2, 2));
        assert_eq!(pixel_at(&buf, w, 0, 0), [1, 2, 3, 255]);
        assert_eq!(pixel_at(&buf, w, 1, 0), [4, 5, 6, 255]);
        assert_eq!(pixel_at(&buf, w, 0, 1), [10, 20, 30, 255]);
    }

    #[test]
    fn rotate_90_180_270() {
        // 2×2:
        // A B
        // C D
        let mut data = vec![0u8; 16];
        data[0..4].copy_from_slice(&[1, 0, 0, 255]); // A
        data[4..8].copy_from_slice(&[2, 0, 0, 255]); // B
        data[8..12].copy_from_slice(&[3, 0, 0, 255]); // C
        data[12..16].copy_from_slice(&[4, 0, 0, 255]); // D
        let mut f = FloatingSelection::new_pasted(2, 2, data, 0.0, 0.0);

        f.angle_deg = 90.0;
        let (_x, _y, w, h, buf) = rasterize_floating_to_premul_clipped(&f, 8, 8).unwrap();
        assert_eq!((w, h), (2, 2));
        // 90° clockwise: C A / D B
        assert_eq!(pixel_at(&buf, w, 0, 0)[0], 3);
        assert_eq!(pixel_at(&buf, w, 1, 0)[0], 1);
        assert_eq!(pixel_at(&buf, w, 0, 1)[0], 4);
        assert_eq!(pixel_at(&buf, w, 1, 1)[0], 2);

        f.angle_deg = 180.0;
        let (_x, _y, w, h, buf) = rasterize_floating_to_premul_clipped(&f, 8, 8).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(pixel_at(&buf, w, 0, 0)[0], 4);
        assert_eq!(pixel_at(&buf, w, 1, 0)[0], 3);
        assert_eq!(pixel_at(&buf, w, 0, 1)[0], 2);
        assert_eq!(pixel_at(&buf, w, 1, 1)[0], 1);

        f.angle_deg = 270.0;
        let (_x, _y, w, h, buf) = rasterize_floating_to_premul_clipped(&f, 8, 8).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(pixel_at(&buf, w, 0, 0)[0], 2);
        assert_eq!(pixel_at(&buf, w, 1, 0)[0], 4);
        assert_eq!(pixel_at(&buf, w, 0, 1)[0], 1);
        assert_eq!(pixel_at(&buf, w, 1, 1)[0], 3);
    }

    #[test]
    fn flip_horizontal() {
        let mut f = FloatingSelection::new_pasted(
            2,
            1,
            vec![255, 0, 0, 255, 0, 255, 0, 255],
            0.0,
            0.0,
        );
        f.flip_h = true;
        let (_x, _y, w, _h, buf) = rasterize_floating_to_premul_clipped(&f, 8, 8).unwrap();
        assert_eq!(pixel_at(&buf, w, 0, 0), [0, 255, 0, 255]);
        assert_eq!(pixel_at(&buf, w, 1, 0), [255, 0, 0, 255]);
    }

    #[test]
    fn integer_scale_nearest() {
        let f = {
            let mut s = solid(1, 1, [9, 8, 7, 255]);
            s.x = 0.5;
            s.y = 0.5;
            s.scale_x = 2.0;
            s.scale_y = 2.0;
            s
        };
        let (_x, _y, w, h, buf) = rasterize_floating_to_premul_clipped(&f, 8, 8).unwrap();
        assert_eq!((w, h), (2, 2));
        for y in 0..h {
            for x in 0..w {
                assert_eq!(pixel_at(&buf, w, x, y), [9, 8, 7, 255]);
            }
        }
    }

    #[test]
    fn off_canvas_clipping() {
        let mut f = solid(4, 4, [1, 2, 3, 255]);
        f.x = -2.0;
        f.y = -2.0;
        let (x, y, w, h, buf) = rasterize_floating_to_premul_clipped(&f, 8, 8).unwrap();
        assert_eq!((x, y), (0, 0));
        assert_eq!((w, h), (2, 2));
        assert_eq!(buf.len(), 2 * 2 * 4);
        assert_eq!(pixel_at(&buf, w, 0, 0), [1, 2, 3, 255]);

        f.x = 100.0;
        f.y = 100.0;
        assert!(rasterize_floating_to_premul_clipped(&f, 8, 8).is_none());
    }

    #[test]
    fn zoom_32_hit_testing_does_not_inflate_handles() {
        let f = solid(8, 8, [0, 0, 0, 255]);
        let zoom = 32.0;
        let r = floating_handle_radius_doc(zoom);
        assert!((r - 8.0 / 32.0).abs() < 1e-9);
        assert!(r < 1.0, "handle radius must stay below 1 doc px at 32×");

        // A point 1 doc px away from the top-left corner is outside the hit radius.
        assert_ne!(
            float_press_at(-1.0, -1.0, zoom, &f),
            FloatPress::Corner(0)
        );
        assert_eq!(float_press_at(0.0, 0.0, zoom, &f), FloatPress::Corner(0));

        let stem = FLOAT_ROT_OFFSET_PX / zoom;
        assert!((stem - 22.0 / 32.0).abs() < 1e-9);
        let hr = floating_rotate_handle_doc(&f, zoom);
        assert_eq!(float_press_at(hr.0, hr.1, zoom, &f), FloatPress::Rotate);
        // Top-edge midpoint must remain an edge hit, not get swallowed by Rotate.
        assert_eq!(float_press_at(4.0, 0.0, zoom, &f), FloatPress::Edge(0));
        assert_eq!(float_press_at(4.0, 4.0, zoom, &f), FloatPress::Body);
    }

    #[test]
    fn negative_angle_drift_is_axis_aligned() {
        assert!(angle_is_axis_aligned(-1e-6));
        assert!(angle_is_axis_aligned(90.0 - 1e-6));
        assert!(angle_is_axis_aligned(360.0));
        assert!(!angle_is_axis_aligned(12.0));
    }

    #[test]
    fn preview_and_quad_helpers() {
        let f = solid(4, 2, [11, 22, 33, 255]);
        let (w, h, buf) = rasterize_floating_preview_rgba(&f, 64).unwrap();
        assert_eq!((w, h), (4, 2));
        assert_eq!(buf.len(), 4 * 2 * 4);
        let (quad, uvs) = floating_quad_and_uvs(&f);
        assert_eq!(quad[0], (0.0, 0.0));
        assert_eq!(uvs[2], (1.0, 1.0));
        assert!(doc_point_in_floating(1.0, 1.0, &f));
        assert!(!doc_point_in_floating(-1.0, 0.0, &f));
        assert_eq!(floating_transform_center(&f), (2.0, 1.0));
        assert_eq!(corner_local(2, 4.0, 2.0), (4.0, 2.0));
        assert_eq!(edge_anchor_local_for_resize(0, 4.0, 2.0), (2.0, 2.0));
    }

    #[test]
    fn resize_corner_and_edge_keep_anchor_and_track_pointer() {
        for angle in [0.0, 30.0, -45.0, 90.0] {
            for flip_h in [false, true] {
                for flip_v in [false, true] {
                    let mut f = solid(10, 6, [10, 20, 30, 255]);
                    f.x = 4.0;
                    f.y = 5.0;
                    f.angle_deg = angle;
                    f.flip_h = flip_h;
                    f.flip_v = flip_v;
                    let fw = f.w as f64;
                    let fh = f.h as f64;
                    for corner in 0u8..4 {
                        let mut g = f.clone();
                        let opp = (corner + 2) % 4;
                        let m = floating_image_to_doc_matrix(&g);
                        let (ax, ay) = corner_local(opp, fw, fh);
                        let anchor = m.transform_point(ax, ay);
                        let (dx, dy) = corner_local(corner, fw, fh);
                        let dragged = m.transform_point(dx, dy);
                        let p = (dragged.0 + 3.0, dragged.1 - 2.0);
                        apply_floating_resize_corner(&mut g, corner, anchor, p);
                        let m2 = floating_image_to_doc_matrix(&g);
                        let anchor2 = m2.transform_point(ax, ay);
                        assert!(
                            (anchor2.0 - anchor.0).abs() < 1e-6
                                && (anchor2.1 - anchor.1).abs() < 1e-6,
                            "corner anchor drifted: {angle} {flip_h} {flip_v} {corner}"
                        );
                        let dragged2 = m2.transform_point(dx, dy);
                        assert!(
                            (dragged2.0 - p.0).abs() < 1e-6
                                && (dragged2.1 - p.1).abs() < 1e-6,
                            "corner drag missed pointer: {angle} {flip_h} {flip_v} {corner}"
                        );
                    }
                    for edge in 0u8..4 {
                        let mut g = f.clone();
                        let m = floating_image_to_doc_matrix(&g);
                        let (ax, ay) = edge_anchor_local_for_resize(edge, fw, fh);
                        let anchor = m.transform_point(ax, ay);
                        let (c0x, c0y) = corner_local(edge, fw, fh);
                        let (c1x, c1y) = corner_local((edge + 1) % 4, fw, fh);
                        let mid = ((c0x + c1x) * 0.5, (c0y + c1y) * 0.5);
                        let dragged = m.transform_point(mid.0, mid.1);
                        let dir = (dragged.0 - anchor.0, dragged.1 - anchor.1);
                        let p = (anchor.0 + dir.0 * 1.5, anchor.1 + dir.1 * 1.5);
                        apply_floating_resize_edge(&mut g, edge, anchor, p);
                        let m2 = floating_image_to_doc_matrix(&g);
                        let anchor2 = m2.transform_point(ax, ay);
                        assert!(
                            (anchor2.0 - anchor.0).abs() < 1e-6
                                && (anchor2.1 - anchor.1).abs() < 1e-6,
                            "edge anchor drifted: {angle} {flip_h} {flip_v} {edge}"
                        );
                        let dragged2 = m2.transform_point(mid.0, mid.1);
                        assert!(
                            (dragged2.0 - p.0).abs() < 1e-6
                                && (dragged2.1 - p.1).abs() < 1e-6,
                            "edge drag missed pointer: {angle} {flip_h} {flip_v} {edge}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn resize_clamps_scale_and_keeps_anchor() {
        let mut f = solid(10, 6, [1, 2, 3, 255]);
        f.x = 2.0;
        f.y = 3.0;
        f.angle_deg = 25.0;
        let fw = f.w as f64;
        let fh = f.h as f64;
        let m = floating_image_to_doc_matrix(&f);
        let anchor = m.transform_point(0.0, 0.0);
        let dragged = m.transform_point(fw, fh);
        let p = (
            anchor.0 + (dragged.0 - anchor.0) * 0.001,
            anchor.1 + (dragged.1 - anchor.1) * 0.001,
        );
        apply_floating_resize_corner(&mut f, 2, anchor, p);
        assert!((f.scale_x - 0.02).abs() < 1e-9);
        assert!((f.scale_y - 0.02).abs() < 1e-9);
        let m2 = floating_image_to_doc_matrix(&f);
        let anchor2 = m2.transform_point(0.0, 0.0);
        assert!((anchor2.0 - anchor.0).abs() < 1e-6 && (anchor2.1 - anchor.1).abs() < 1e-6);
    }

    #[test]
    fn bilinear_scale_and_fractional_translation_match_hand_computed_values() {
        let mut f = FloatingSelection::new_pasted(
            3,
            1,
            vec![200, 0, 0, 200, 0, 100, 0, 100, 0, 0, 200, 200],
            -0.25,
            0.0,
        );
        f.scale_x = 1.5;
        f.scale_y = 1.5;
        let (x, y, w, h, buf) = rasterize_floating_to_premul_clipped(&f, 8, 8).unwrap();
        assert_eq!((x, y), (0, 0));
        assert_eq!((w, h), (4, 2));
        assert_eq!(pixel_at(&buf, w, 0, 0), [100, 50, 0, 150]);
        let p = pixel_at(&buf, w, 1, 0);
        assert!(p[0] <= 1);
        assert!((p[1] as i32 - 83).abs() <= 1);
        assert!((p[2] as i32 - 33).abs() <= 1);
        assert!((p[3] as i32 - 117).abs() <= 1);
    }

    #[test]
    fn rotated_quad_is_clipped_to_document_bounds() {
        let mut f = solid(6, 6, [255, 0, 0, 255]);
        f.x = -1.0;
        f.y = -1.0;
        f.angle_deg = 45.0;
        let (x, y, w, h, buf) = rasterize_floating_to_premul_clipped(&f, 4, 4).unwrap();
        assert!(x >= 0 && y >= 0 && x + w <= 4 && y + h <= 4);
        assert_eq!(buf.len(), (w * h * 4) as usize);
        let center = pixel_at(&buf, w, 2 - x, 2 - y);
        assert_eq!(center, [255, 0, 0, 255]);
        f.x = 100.0;
        f.y = 100.0;
        assert!(rasterize_floating_to_premul_clipped(&f, 4, 4).is_none());
    }

    #[test]
    fn sample_premul_handles_wide_indices_without_overflow() {
        let data = vec![0u8; 16];
        assert_eq!(sample_premul(&data, 40000, 16384, 16383, 13422), [0, 0, 0, 0]);
        assert_eq!(sample_premul(&data, 40000, 16384, 0, 0), [0, 0, 0, 0]);
    }

    #[test]
    fn downscale_prefilters_source_footprint() {
        let mut data = vec![0u8; 4 * 4 * 4];
        for y in 0..4 {
            for x in 0..4 {
                let i = (y * 4 + x) * 4;
                data[i..i + 4].copy_from_slice(if x == 0 && y == 0 {
                    &[255, 0, 0, 255]
                } else {
                    &[0, 0, 255, 255]
                });
            }
        }
        let mut f = FloatingSelection::new_pasted(4, 4, data, -1.5, -1.5);
        f.scale_x = 0.25;
        f.scale_y = 0.25;
        let (x, y, w, h, buf) = rasterize_floating_to_premul_clipped(&f, 8, 8).unwrap();
        assert_eq!((x, y, w, h), (0, 0, 1, 1));
        assert_eq!(pixel_at(&buf, w, 0, 0), [16, 0, 239, 255]);
    }

    fn old_translate(m: Affine2, tx: f64, ty: f64) -> Affine2 {
        Affine2 {
            x0: m.x0 + (m.xx * tx + m.xy * ty),
            y0: m.y0 + (m.yx * tx + m.yy * ty),
            ..m
        }
    }

    fn old_matrix(f: &FloatingSelection) -> Affine2 {
        let fw = f.w.max(1) as f64;
        let fh = f.h.max(1) as f64;
        let cx = f.x + fw * 0.5;
        let cy = f.y + fh * 0.5;
        let sx = f.scale_x * if f.flip_h { -1.0 } else { 1.0 };
        let sy = f.scale_y * if f.flip_v { -1.0 } else { 1.0 };
        let m = old_translate(Affine2::identity(), cx, cy);
        let (s, c) = f.angle_deg.to_radians().sin_cos();
        let m = Affine2 {
            xx: m.xx * c + m.xy * s,
            yx: m.yx * c + m.yy * s,
            xy: m.xx * (-s) + m.xy * c,
            yy: m.yx * (-s) + m.yy * c,
            x0: m.x0,
            y0: m.y0,
        };
        let m = Affine2 {
            xx: m.xx * sx,
            yx: m.yx * sx,
            xy: m.xy * sy,
            yy: m.yy * sy,
            x0: m.x0,
            y0: m.y0,
        };
        old_translate(m, -fw * 0.5, -fh * 0.5)
    }

    fn old_lerp_u8(a: u8, b: u8, t: f64) -> u8 {
        (a as f64 + (b as f64 - a as f64) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    }

    fn old_sample_premul(data: &[u8], w: i32, h: i32, x: i32, y: i32) -> [u8; 4] {
        if x < 0 || y < 0 || x >= w || y >= h {
            return [0, 0, 0, 0];
        }
        let Some(i) = (y as usize)
            .checked_mul(w as usize)
            .and_then(|v| v.checked_add(x as usize))
            .and_then(|v| v.checked_mul(4))
        else {
            return [0, 0, 0, 0];
        };
        if i + 3 >= data.len() {
            return [0, 0, 0, 0];
        }
        [data[i], data[i + 1], data[i + 2], data[i + 3]]
    }

    fn old_sample_bilinear_premul(data: &[u8], w: i32, h: i32, lx: f64, ly: f64) -> [u8; 4] {
        let x0 = lx.floor() as i32;
        let y0 = ly.floor() as i32;
        let tx = lx - x0 as f64;
        let ty = ly - y0 as f64;
        let p00 = old_sample_premul(data, w, h, x0, y0);
        let p10 = old_sample_premul(data, w, h, x0.saturating_add(1), y0);
        let p01 = old_sample_premul(data, w, h, x0, y0.saturating_add(1));
        let p11 = old_sample_premul(data, w, h, x0.saturating_add(1), y0.saturating_add(1));
        let mut out = [0u8; 4];
        for c in 0..4 {
            let a = old_lerp_u8(p00[c], p10[c], tx);
            let b = old_lerp_u8(p01[c], p11[c], tx);
            out[c] = old_lerp_u8(a, b, ty);
        }
        out
    }

    fn old_rasterize_into(
        f: &FloatingSelection,
        min_ix: i32,
        min_iy: i32,
        rw: i32,
        rh: i32,
        nearest: bool,
    ) -> Option<Vec<u8>> {
        if rw <= 0 || rh <= 0 {
            return None;
        }
        let inv = old_matrix(f).try_invert()?;
        let fw = f.w;
        let fh = f.h;
        let expected = (fw.max(0) as usize)
            .saturating_mul(fh.max(0) as usize)
            .saturating_mul(4);
        if f.data.len() < expected {
            return None;
        }
        let rw_usize = rw as usize;
        let rh_usize = rh as usize;
        let out_len = rw_usize.checked_mul(rh_usize)?.checked_mul(4)?;
        let mut out = vec![0u8; out_len];
        let step_x = (inv.xx, inv.yx);
        let step_y = (inv.xy, inv.yy);
        let min_step = step_x.0.hypot(step_x.1).min(step_y.0.hypot(step_y.1));
        let samples: usize = if nearest {
            1
        } else if min_step > 4.0 {
            4
        } else if min_step > 2.0 {
            2
        } else {
            1
        };
        let sample_count = (samples * samples) as u32;
        for row in 0..rh {
            for col in 0..rw {
                let px = if samples == 1 {
                    let dx = min_ix as f64 + col as f64 + 0.5;
                    let dy = min_iy as f64 + row as f64 + 0.5;
                    let (lx, ly) = inv.transform_point(dx, dy);
                    if nearest {
                        let sx = lx.floor() as i32;
                        let sy = ly.floor() as i32;
                        old_sample_premul(&f.data, fw, fh, sx, sy)
                    } else {
                        old_sample_bilinear_premul(&f.data, fw, fh, lx - 0.5, ly - 0.5)
                    }
                } else {
                    let mut sum = [0u32; 4];
                    let inv_n = 1.0 / samples as f64;
                    for sy_i in 0..samples {
                        let dy = min_iy as f64 + row as f64 + (sy_i as f64 + 0.5) * inv_n;
                        for sx_i in 0..samples {
                            let dx = min_ix as f64 + col as f64 + (sx_i as f64 + 0.5) * inv_n;
                            let (lx, ly) = inv.transform_point(dx, dy);
                            let p = old_sample_bilinear_premul(&f.data, fw, fh, lx - 0.5, ly - 0.5);
                            for c in 0..4 {
                                sum[c] += p[c] as u32;
                            }
                        }
                    }
                    let half = sample_count / 2;
                    [
                        ((sum[0] + half) / sample_count) as u8,
                        ((sum[1] + half) / sample_count) as u8,
                        ((sum[2] + half) / sample_count) as u8,
                        ((sum[3] + half) / sample_count) as u8,
                    ]
                };
                let di = (row as usize * rw_usize + col as usize) * 4;
                out[di..di + 4].copy_from_slice(&px);
            }
        }
        Some(out)
    }

    fn patterned_float(w: i32, h: i32) -> FloatingSelection {
        let mut data = vec![0u8; (w * h * 4) as usize];
        let mut state = 0x0123_4567_89ab_cdefu64;
        for px in data.as_chunks_mut::<4>().0 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let v = (state >> 33) as u32;
            px[0] = (v & 0xff) as u8;
            px[1] = ((v >> 8) & 0xff) as u8;
            px[2] = ((v >> 16) & 0xff) as u8;
            px[3] = 255;
        }
        FloatingSelection::new_pasted(w, h, data, 0.0, 0.0)
    }

    fn assert_raster_parity(
        f: &FloatingSelection,
        min_ix: i32,
        min_iy: i32,
        rw: i32,
        rh: i32,
        nearest: bool,
        label: &str,
    ) {
        let got = rasterize_into(f, min_ix, min_iy, rw, rh, nearest);
        let want = old_rasterize_into(f, min_ix, min_iy, rw, rh, nearest);
        match (got, want) {
            (Some(a), Some(b)) => assert_eq!(a, b, "{label}"),
            (None, None) => {}
            (a, b) => panic!(
                "{label}: option mismatch got={} want={}",
                a.is_some(),
                b.is_some()
            ),
        }
    }

    #[test]
    fn doc_matrix_matches_reference_composition() {
        let mut f = solid(7, 5, [10, 20, 30, 255]);
        let cases = [
            (0.0, 1.0, 1.0, false, false, 0.0, 0.0),
            (28.0, 1.5, 0.75, false, false, -3.25, 4.5),
            (-45.0, 0.5, 2.0, true, false, 10.0, 20.0),
            (90.0, 1.0, 1.0, false, true, 0.5, -0.5),
            (360.0, 1.0, 1.0, false, false, 2.0, 3.0),
            (-360.0, 3.0, 0.25, true, true, -12.75, 8.125),
            (180.0, 1.0, 1.0, true, true, 0.0, 0.0),
        ];
        for (angle, sx, sy, fh, fv, x, y) in cases {
            f.angle_deg = angle;
            f.scale_x = sx;
            f.scale_y = sy;
            f.flip_h = fh;
            f.flip_v = fv;
            f.x = x;
            f.y = y;
            let got = floating_image_to_doc_matrix(&f);
            let want = old_matrix(&f);
            assert_eq!(got.xx.to_bits(), want.xx.to_bits(), "xx {angle}");
            assert_eq!(got.yx.to_bits(), want.yx.to_bits(), "yx {angle}");
            assert_eq!(got.xy.to_bits(), want.xy.to_bits(), "xy {angle}");
            assert_eq!(got.yy.to_bits(), want.yy.to_bits(), "yy {angle}");
            assert_eq!(got.x0.to_bits(), want.x0.to_bits(), "x0 {angle}");
            assert_eq!(got.y0.to_bits(), want.y0.to_bits(), "y0 {angle}");
        }
    }

    #[test]
    fn round_u8_matches_old_rounding_at_boundaries() {
        let old_round = |v: f64| v.round().clamp(0.0, 255.0) as u8;
        for k in 0..=255u32 {
            let half = k as f64 + 0.5;
            let mut v = half;
            for _ in 0..4 {
                v = v.next_down();
                assert_eq!(round_u8(v), old_round(v), "down {v}");
            }
            assert_eq!(round_u8(half), old_round(half), "half {half}");
            let mut v = half;
            for _ in 0..4 {
                v = v.next_up();
                assert_eq!(round_u8(v), old_round(v), "up {v}");
            }
        }
        for &v in &[
            -1e9,
            -1.0,
            -0.5,
            -0.499_999_999_999_999_94,
            -0.0,
            0.0,
            0.499_999_999_999_999_94,
            0.5,
            255.5,
            255.999_999_999_999_97,
            256.0,
            1e9,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            assert_eq!(round_u8(v), old_round(v), "v={v}");
        }
    }

    #[test]
    fn lerp_u8_matches_reference_formula() {
        for &t in &[0.0, 0.25, 0.5, 0.75, 1.0, 1e-9, 1.0 - 1e-9] {
            for a in 0..=255u8 {
                for b in 0..=255u8 {
                    assert_eq!(lerp_u8(a, b, t), old_lerp_u8(a, b, t), "a={a} b={b} t={t}");
                }
            }
        }
        for a in 0..=255u8 {
            for b in 0..=255u8 {
                if a == b {
                    continue;
                }
                let t = (0.499_999_999_999_999_94 - a as f64) / (b as f64 - a as f64);
                assert_eq!(
                    lerp_u8(a, b, t),
                    old_lerp_u8(a, b, t),
                    "boundary a={a} b={b} t={t}"
                );
            }
        }
        let mut state = 0x1234_5678_9abc_def0u64;
        for _ in 0..20000 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let t = (state >> 11) as f64 / (1u64 << 53) as f64;
            let a = ((state >> 8) & 0xff) as u8;
            let b = ((state >> 16) & 0xff) as u8;
            assert_eq!(lerp_u8(a, b, t), old_lerp_u8(a, b, t));
            for &tt in &[-0.5, 1.25, 2.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                assert_eq!(
                    lerp_u8(a, b, tt),
                    old_lerp_u8(a, b, tt),
                    "a={a} b={b} t={tt}"
                );
            }
        }
    }

    fn special_ts() -> Vec<f64> {
        let mut ts = vec![0.0, 1.0, 0.5, 0.5f64.next_down(), 0.5f64.next_up()];
        for &eps in &[
            1e-15,
            1e-12,
            1e-9,
            1e-6,
            1e-4,
            1.0 / 65536.0,
            0.5 / 65536.0,
            1.0 / 16_777_216.0,
        ] {
            ts.push(0.5 - eps);
            ts.push(0.5 + eps);
        }
        ts
    }

    fn parity_pairs() -> [(u8, u8); 38] {
        [
            (0, 255),
            (255, 0),
            (0, 1),
            (1, 0),
            (0, 2),
            (2, 0),
            (0, 3),
            (3, 0),
            (0, 4),
            (4, 0),
            (0, 7),
            (7, 0),
            (0, 8),
            (8, 0),
            (0, 15),
            (15, 0),
            (0, 16),
            (16, 0),
            (0, 31),
            (31, 0),
            (0, 32),
            (32, 0),
            (0, 63),
            (63, 0),
            (0, 64),
            (64, 0),
            (0, 127),
            (127, 0),
            (0, 128),
            (128, 0),
            (0, 254),
            (254, 0),
            (1, 255),
            (255, 1),
            (100, 101),
            (101, 100),
            (10, 200),
            (200, 10),
        ]
    }

    const FX_BITS: u32 = 24;
    const FX_ONE: u32 = 1 << FX_BITS;
    const FX_HALF: u32 = 1 << (FX_BITS - 1);

    #[inline]
    fn fixed_weight(t: f64) -> u32 {
        (t.clamp(0.0, 1.0) * FX_ONE as f64) as u32
    }

    #[inline]
    fn lerp_u8_fixed24(a: u8, b: u8, w: u32) -> u8 {
        let d = b as i32 - a as i32;
        let n = ((a as u32) << FX_BITS)
            .wrapping_add((d as u32).wrapping_mul(w))
            .wrapping_add(FX_HALF);
        (n >> FX_BITS) as u8
    }

    #[inline]
    fn lerp_u8_fixed24_t(a: u8, b: u8, t: f64) -> u8 {
        lerp_u8_fixed24(a, b, fixed_weight(t))
    }

    #[inline]
    fn bilinear_mix_fixed24(
        p00: [u8; 4],
        p10: [u8; 4],
        p01: [u8; 4],
        p11: [u8; 4],
        tx: f64,
        ty: f64,
    ) -> [u8; 4] {
        let wx = fixed_weight(tx);
        let wy = fixed_weight(ty);
        let mut out = [0u8; 4];
        for c in 0..4 {
            let a = lerp_u8_fixed24(p00[c], p10[c], wx);
            let b = lerp_u8_fixed24(p01[c], p11[c], wx);
            out[c] = lerp_u8_fixed24(a, b, wy);
        }
        out
    }

    #[test]
    fn lerp_u8_unit_matches_reference_for_unit_interval() {
        let mut ts = special_ts();
        for k in 0..=64 {
            ts.push(k as f64 / 64.0);
        }
        let unit_ts: Vec<f64> = ts
            .iter()
            .copied()
            .filter(|&t| (0.0..1.0).contains(&t))
            .collect();
        for a in 0..=255u8 {
            for b in 0..=255u8 {
                for &t in &unit_ts {
                    assert_eq!(
                        lerp_u8_unit(a, b, t),
                        lerp_u8(a, b, t),
                        "a={a} b={b} t={t}"
                    );
                }
            }
        }
        for &(a, b) in &parity_pairs() {
            for k in 0..=4096 {
                let t = k as f64 / 4096.0;
                if t >= 1.0 {
                    continue;
                }
                assert_eq!(
                    lerp_u8_unit(a, b, t),
                    lerp_u8(a, b, t),
                    "dense a={a} b={b} t={t}"
                );
            }
        }
    }

    #[test]
    fn bilinear_mix_fast_path_matches_reference() {
        fn reference(
            p00: [u8; 4],
            p10: [u8; 4],
            p01: [u8; 4],
            p11: [u8; 4],
            tx: f64,
            ty: f64,
        ) -> [u8; 4] {
            let mut out = [0u8; 4];
            for c in 0..4 {
                let a = lerp_u8(p00[c], p10[c], tx);
                let b = lerp_u8(p01[c], p11[c], tx);
                out[c] = lerp_u8(a, b, ty);
            }
            out
        }
        let ts = [
            -1.0,
            -0.5,
            0.0,
            0.25,
            0.5f64.next_down(),
            0.5,
            0.5f64.next_up(),
            0.999_999_999_999_999_9,
            1.0,
            1.25,
            2.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        let mut state = 0x0bad_f00d_dead_beefu64;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state
        };
        for &tx in &ts {
            for &ty in &ts {
                let mut p = [[0u8; 4]; 4];
                for px in p.iter_mut() {
                    for b in px.iter_mut() {
                        *b = (next() >> 33) as u8;
                    }
                }
                assert_eq!(
                    bilinear_mix(p[0], p[1], p[2], p[3], tx, ty),
                    reference(p[0], p[1], p[2], p[3], tx, ty),
                    "tx={tx} ty={ty}"
                );
            }
        }
        for _ in 0..10_000 {
            let mut p = [[0u8; 4]; 4];
            for px in p.iter_mut() {
                for b in px.iter_mut() {
                    *b = (next() >> 33) as u8;
                }
            }
            let tx = (next() >> 11) as f64 / (1u64 << 53) as f64;
            let ty = (next() >> 11) as f64 / (1u64 << 53) as f64;
            assert_eq!(
                bilinear_mix(p[0], p[1], p[2], p[3], tx, ty),
                reference(p[0], p[1], p[2], p[3], tx, ty),
                "random tx={tx} ty={ty}"
            );
        }
    }

    #[test]
    fn fixed_point_bilinear_parity_report() {
        let mut ts = special_ts();
        for k in 0..=64 {
            ts.push(k as f64 / 64.0);
        }
        let mut total = 0u64;
        let mut diff = 0u64;
        let mut max_diff = 0i32;
        let mut examples = Vec::new();
        for a in 0..=255u8 {
            for b in 0..=255u8 {
                for &t in &ts {
                    let f64 = lerp_u8(a, b, t);
                    let fx = lerp_u8_fixed24_t(a, b, t);
                    total += 1;
                    if f64 != fx {
                        diff += 1;
                        let d = (f64 as i32 - fx as i32).abs();
                        max_diff = max_diff.max(d);
                        if examples.len() < 8 {
                            examples.push((a, b, t, f64, fx));
                        }
                    }
                }
            }
        }
        assert!(
            max_diff <= 1,
            "fixed-point lerp differs by more than 1 LSB: {max_diff}"
        );
        assert!(diff > 0, "fixed-point lerp unexpectedly bit-identical");
        let pairs = parity_pairs();
        let mut dense_total = 0u64;
        let mut dense_diff = 0u64;
        let mut dense_max = 0i32;
        for &(a, b) in &pairs {
            for k in 0..=100_000 {
                let t = k as f64 / 100_000.0;
                if t >= 1.0 {
                    continue;
                }
                let f64 = lerp_u8(a, b, t);
                let fx = lerp_u8_fixed24_t(a, b, t);
                dense_total += 1;
                if f64 != fx {
                    dense_diff += 1;
                    dense_max = dense_max.max((f64 as i32 - fx as i32).abs());
                }
            }
        }
        assert!(
            dense_max <= 1,
            "dense fixed-point lerp differs by more than 1 LSB: {dense_max}"
        );
        let mut crit_pairs: Vec<(u8, u8)> = Vec::new();
        for a in 0..=255u8 {
            for b in 0..=255u8 {
                let d = b as i32 - a as i32;
                if d != 0 && d.abs() <= 16 {
                    crit_pairs.push((a, b));
                }
            }
        }
        for &(a, b) in &pairs {
            if (b as i32 - a as i32).abs() > 16 {
                crit_pairs.push((a, b));
            }
        }
        let mut crit_total = 0u64;
        let mut crit_diff = 0u64;
        let mut crit_max = 0i32;
        for &(a, b) in &crit_pairs {
            let d = b as i32 - a as i32;
            let ad = d.abs();
            for k in 0..ad {
                let t0 = (k as f64 + 0.5) / ad as f64;
                if t0 >= 1.0 {
                    continue;
                }
                for t in [t0.next_down(), t0, t0.next_up()] {
                    let f64 = lerp_u8(a, b, t);
                    let fx = lerp_u8_fixed24_t(a, b, t);
                    crit_total += 1;
                    if f64 != fx {
                        crit_diff += 1;
                        crit_max = crit_max.max((f64 as i32 - fx as i32).abs());
                    }
                }
            }
        }
        assert!(
            crit_max <= 1,
            "critical fixed-point lerp differs by more than 1 LSB: {crit_max}"
        );
        let mut mix_total = 0u64;
        let mut mix_diff = 0u64;
        let mut mix_max = 0i32;
        let mut state = 0xfeed_face_cafe_beefu64;
        for _ in 0..100_000 {
            let mut p = [[0u8; 4]; 4];
            for px in p.iter_mut() {
                for b in px.iter_mut() {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    *b = (state >> 33) as u8;
                }
            }
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let tx = (state >> 11) as f64 / (1u64 << 53) as f64;
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let ty = (state >> 11) as f64 / (1u64 << 53) as f64;
            let f64 = bilinear_mix(p[0], p[1], p[2], p[3], tx, ty);
            let fx = bilinear_mix_fixed24(p[0], p[1], p[2], p[3], tx, ty);
            mix_total += 1;
            if f64 != fx {
                mix_diff += 1;
                for c in 0..4 {
                    mix_max = mix_max.max((f64[c] as i32 - fx[c] as i32).abs());
                }
            }
        }
        assert!(
            mix_max <= 1,
            "fixed-point bilinear mix differs by more than 1 LSB: {mix_max}"
        );
        assert_eq!(lerp_u8(1, 0, 0.5f64.next_up()), 0);
        assert_eq!(lerp_u8_fixed24_t(1, 0, 0.5f64.next_up()), 1);
        assert_eq!(lerp_u8(1, 2, 0.5f64.next_down()), 2);
        assert_eq!(lerp_u8_fixed24_t(1, 2, 0.5f64.next_down()), 1);
        assert_eq!(lerp_u8(0, 3, 1.0 / 6.0), 1);
        assert_eq!(lerp_u8_fixed24_t(0, 3, 1.0 / 6.0), 0);
        assert_eq!(lerp_u8(0, 255, 0.5), 128);
        assert_eq!(lerp_u8_fixed24_t(0, 255, 0.5), 128);
        println!(
            "fixed-point 24-bit parity: rep total={total} diff={diff} ({:.4}%) max={max_diff}; dense total={dense_total} diff={dense_diff} ({:.4}%) max={dense_max}; critical total={crit_total} diff={crit_diff} ({:.4}%) max={crit_max}; mix total={mix_total} diff={mix_diff} ({:.4}%) max={mix_max}",
            diff as f64 * 100.0 / total as f64,
            dense_diff as f64 * 100.0 / dense_total as f64,
            crit_diff as f64 * 100.0 / crit_total as f64,
            mix_diff as f64 * 100.0 / mix_total as f64,
        );
        for (a, b, t, f64, fx) in examples {
            println!("  example a={a} b={b} t={t:.17e} f64={f64} fixed={fx}");
        }
    }

    #[test]
    #[ignore = "timing harness; run with cargo test --release -- --ignored --nocapture"]
    fn bench_bilinear_mix() {
        use std::time::Instant;
        fn saturating(
            p00: [u8; 4],
            p10: [u8; 4],
            p01: [u8; 4],
            p11: [u8; 4],
            tx: f64,
            ty: f64,
        ) -> [u8; 4] {
            let mut out = [0u8; 4];
            for c in 0..4 {
                let a = lerp_u8(p00[c], p10[c], tx);
                let b = lerp_u8(p01[c], p11[c], tx);
                out[c] = lerp_u8(a, b, ty);
            }
            out
        }
        let n = 1_000_000usize;
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state
        };
        let mut pixels = vec![[[0u8; 4]; 4]; n];
        for p in pixels.iter_mut() {
            for px in p.iter_mut() {
                for b in px.iter_mut() {
                    *b = (next() >> 33) as u8;
                }
            }
        }
        let mut ts = vec![0.0f64; n];
        for t in ts.iter_mut() {
            *t = (next() >> 11) as f64 / (1u64 << 53) as f64;
        }
        let ty = 0.37f64;
        let mut acc = 0u64;
        for (name, f) in [
            (
                "saturating_f64",
                saturating as fn([u8; 4], [u8; 4], [u8; 4], [u8; 4], f64, f64) -> [u8; 4],
            ),
            ("unchecked_f64", bilinear_mix),
        ] {
            let mut best = f64::INFINITY;
            for _ in 0..5 {
                let t0 = Instant::now();
                let mut a = 0u64;
                for i in 0..n {
                    let p = &pixels[i];
                    let o = f(p[0], p[1], p[2], p[3], ts[i], ty);
                    a = a.wrapping_add(o[0] as u64 + o[1] as u64 + o[2] as u64 + o[3] as u64);
                }
                let d = t0.elapsed().as_secs_f64();
                acc = acc.wrapping_add(a);
                if d < best {
                    best = d;
                }
            }
            println!("{name}: {:.2} ns/sample", best * 1e9 / n as f64);
        }
        println!("acc={acc}");
    }

    #[test]
    fn sample_premul_and_bilinear_match_old_kernels() {
        let mut data = vec![0u8; 5 * 4 * 4];
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for (i, b) in data.iter_mut().enumerate() {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = ((state >> 33) as u8).wrapping_add(i as u8);
        }
        let (w, h) = (5, 4);
        for y in -2..=h + 1 {
            for x in -2..=w + 1 {
                assert_eq!(
                    sample_premul(&data, w, h, x, y),
                    old_sample_premul(&data, w, h, x, y),
                    "x={x} y={y}"
                );
            }
        }
        for len in 0..data.len() {
            let d = &data[..len];
            for y in 0..h {
                for x in 0..w {
                    assert_eq!(
                        sample_premul(d, w, h, x, y),
                        old_sample_premul(d, w, h, x, y),
                        "len={len} x={x} y={y}"
                    );
                }
            }
        }
        let coords = [
            -3.75, -1.0, -0.5, -0.01, 0.0, 0.25, 0.5, 0.999, 1.0, 2.5, 4.0, 4.99, 5.0, 6.2,
            1e12,
        ];
        for &lx in &coords {
            for &ly in &coords {
                assert_eq!(
                    sample_bilinear_premul(&data, w, h, lx, ly),
                    old_sample_bilinear_premul(&data, w, h, lx, ly),
                    "lx={lx} ly={ly}"
                );
            }
        }
        for len in [0usize, 3, 16, 20, data.len() - 1] {
            let d = &data[..len];
            for &lx in &coords {
                for &ly in &coords {
                    assert_eq!(
                        sample_bilinear_premul(d, w, h, lx, ly),
                        old_sample_bilinear_premul(d, w, h, lx, ly),
                        "len={len} lx={lx} ly={ly}"
                    );
                }
            }
        }
        for &v in &[f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                sample_bilinear_premul(&data, w, h, v, 1.5),
                old_sample_bilinear_premul(&data, w, h, v, 1.5)
            );
            assert_eq!(
                sample_bilinear_premul(&data, w, h, 1.5, v),
                old_sample_bilinear_premul(&data, w, h, 1.5, v)
            );
        }
        for &(ww, hh) in &[(0, 4), (5, 0), (-3, 4), (5, -2)] {
            for &(x, y) in &[(-1, -1), (0, 0), (1, 1)] {
                assert_eq!(
                    sample_premul(&data, ww, hh, x, y),
                    old_sample_premul(&data, ww, hh, x, y)
                );
            }
        }
    }

    #[test]
    fn rasterize_into_matches_reference_across_transforms() {
        let base = patterned_float(37, 29);
        let mut cases: Vec<(String, FloatingSelection, i32, i32, i32, i32, bool)> = Vec::new();
        let mut add = |label: &str,
                       f: FloatingSelection,
                       min_ix: i32,
                       min_iy: i32,
                       rw: i32,
                       rh: i32,
                       nearest: bool| {
            cases.push((label.to_string(), f, min_ix, min_iy, rw, rh, nearest));
        };
        add("identity", base.clone(), 0, 0, 37, 29, true);
        let mut f = base.clone();
        f.x = 5.0;
        f.y = -3.0;
        add("integer_translation", f, 0, 0, 60, 60, true);
        for &(dx, dy) in &[
            (0.03, -0.02),
            (0.25, 0.0),
            (0.98, -0.98),
            (-0.49, 0.49),
            (0.5, 0.5),
        ] {
            let mut f = base.clone();
            f.x = dx;
            f.y = dy;
            add("fractional_translation", f, -5, -5, 60, 60, true);
        }
        let mut f = base.clone();
        f.angle_deg = 360.0;
        f.x = 3.0;
        f.y = 4.0;
        add("angle_360", f, 0, 0, 50, 50, true);
        for angle in [90.0, 180.0, 270.0, -90.0] {
            let mut f = base.clone();
            f.angle_deg = angle;
            f.x = 10.0;
            f.y = 10.0;
            add("axis_rotation", f, 0, 0, 70, 70, true);
        }
        for angle in [28.0, -17.5, 45.0, 123.0] {
            let mut f = base.clone();
            f.angle_deg = angle;
            f.x = 4.25;
            f.y = -2.5;
            add("rotation", f, -10, -10, 80, 80, false);
        }
        for (sx, sy, nearest) in [
            (2.0, 2.0, true),
            (3.0, 1.0, true),
            (1.5, 1.5, false),
            (0.5, 0.5, false),
            (0.4, 0.4, false),
            (0.25, 0.25, false),
            (0.2, 0.2, false),
            (0.15, 0.3, false),
        ] {
            let mut f = base.clone();
            f.scale_x = sx;
            f.scale_y = sy;
            f.x = 2.0;
            f.y = 3.0;
            add("scale", f, -20, -20, 120, 120, nearest);
        }
        for (fh, fv, angle) in [
            (true, false, 0.0),
            (false, true, 0.0),
            (true, true, 0.0),
            (true, false, 30.0),
            (false, true, -60.0),
        ] {
            let mut f = base.clone();
            f.flip_h = fh;
            f.flip_v = fv;
            f.angle_deg = angle;
            f.x = 6.0;
            f.y = 7.0;
            add("flip", f, -10, -10, 80, 80, angle == 0.0);
        }
        let mut f = base.clone();
        f.x = -20.0;
        f.y = -15.0;
        add("off_canvas", f, 0, 0, 30, 30, true);
        let mut f = base.clone();
        f.angle_deg = 33.0;
        f.x = -5.0;
        f.y = -5.0;
        add("rotated_clip", f, 0, 0, 25, 25, false);
        add("zero_rect", base.clone(), 0, 0, 0, 10, true);
        add("negative_rect", base.clone(), 0, 0, 10, -1, true);
        let mut f = base.clone();
        f.scale_x = 0.0;
        add("singular", f, 0, 0, 10, 10, true);
        let mut f = base.clone();
        f.data.truncate(10);
        add("short_data", f, 0, 0, 10, 10, true);
        let mut f = base.clone();
        f.w = 0;
        f.h = 0;
        add("zero_size", f, 0, 0, 10, 10, true);
        for (label, f, min_ix, min_iy, rw, rh, nearest) in &cases {
            assert_raster_parity(f, *min_ix, *min_iy, *rw, *rh, *nearest, label);
        }
    }

    #[test]
    fn rasterize_into_parallel_matches_reference() {
        let base = patterned_float(260, 260);
        let mut f = base.clone();
        f.angle_deg = 28.0;
        f.x = 10.0;
        f.y = -4.0;
        assert_raster_parity(&f, -20, -20, 300, 300, false, "parallel_rotation");
        let mut f = base.clone();
        f.x = 12.0;
        f.y = 7.0;
        assert_raster_parity(&f, 0, 0, 260, 260, true, "parallel_translation");
        let mut f = base.clone();
        f.angle_deg = 360.0;
        f.x = 12.0;
        f.y = 7.0;
        assert_raster_parity(&f, 0, 0, 260, 260, true, "parallel_angle_360");
        let mut f = patterned_float(64, 64);
        f.scale_x = 0.4;
        f.scale_y = 0.4;
        assert_raster_parity(&f, 0, 0, 260, 260, false, "parallel_supersample_2x2");
        let mut f = patterned_float(64, 64);
        f.scale_x = 0.2;
        f.scale_y = 0.2;
        assert_raster_parity(&f, 0, 0, 260, 260, false, "parallel_supersample_4x4");
    }

    fn old_transformed_aabb(f: &FloatingSelection) -> Option<(f64, f64, f64, f64)> {
        if f.scale_x <= 0.0 || f.scale_y <= 0.0 || f.w <= 0 || f.h <= 0 {
            return None;
        }
        let m = old_matrix(f);
        let fw = f.w.max(1) as f64;
        let fh = f.h.max(1) as f64;
        let pts = [(0.0, 0.0), (fw, 0.0), (fw, fh), (0.0, fh)]
            .map(|(px, py)| m.transform_point(px, py));
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for (dx, dy) in pts {
            let dx = snap_near_int(dx);
            let dy = snap_near_int(dy);
            min_x = min_x.min(dx);
            min_y = min_y.min(dy);
            max_x = max_x.max(dx);
            max_y = max_y.max(dy);
        }
        Some((min_x, min_y, max_x, max_y))
    }

    fn old_rasterize_clipped(
        f: &FloatingSelection,
        doc_w: u32,
        doc_h: u32,
    ) -> Option<(i32, i32, i32, i32, Vec<u8>)> {
        let (min_x, min_y, max_x, max_y) = old_transformed_aabb(f)?;
        let mut min_ix = min_x.floor() as i32;
        let mut min_iy = min_y.floor() as i32;
        let mut max_ix = max_x.ceil() as i32;
        let mut max_iy = max_y.ceil() as i32;
        min_ix = min_ix.max(0);
        min_iy = min_iy.max(0);
        max_ix = max_ix.min(doc_w as i32);
        max_iy = max_iy.min(doc_h as i32);
        let rw = max_ix - min_ix;
        let rh = max_iy - min_iy;
        if rw <= 0 || rh <= 0 {
            return None;
        }
        let premul = old_rasterize_into(f, min_ix, min_iy, rw, rh, use_nearest_filter(f))?;
        Some((min_ix, min_iy, rw, rh, premul))
    }

    #[test]
    fn rasterize_floating_to_premul_clipped_matches_reference() {
        let base = patterned_float(41, 33);
        let mut cases = Vec::new();
        cases.push(("identity", base.clone()));
        let mut f = base.clone();
        f.x = -7.0;
        f.y = 5.0;
        cases.push(("translated", f));
        let mut f = base.clone();
        f.angle_deg = 28.0;
        f.x = 3.5;
        f.y = -2.25;
        cases.push(("rotated", f));
        let mut f = base.clone();
        f.scale_x = 0.25;
        f.scale_y = 0.25;
        f.x = 10.0;
        f.y = 10.0;
        cases.push(("downscaled", f));
        let mut f = base.clone();
        f.flip_h = true;
        f.flip_v = true;
        f.angle_deg = 90.0;
        f.x = -100.0;
        f.y = -100.0;
        cases.push(("off_canvas", f));
        for (label, f) in &cases {
            for &(dw, dh) in &[(64u32, 64u32), (16, 12), (0, 10)] {
                let got = rasterize_floating_to_premul_clipped(f, dw, dh);
                let want = old_rasterize_clipped(f, dw, dh);
                match (got, want) {
                    (Some(a), Some(b)) => assert_eq!(a, b, "{label} {dw}x{dh}"),
                    (None, None) => {}
                    (a, b) => panic!(
                        "{label} {dw}x{dh}: option mismatch {} {}",
                        a.is_some(),
                        b.is_some()
                    ),
                }
            }
        }
    }

    #[test]
    fn translation_fast_path_conditions() {
        let base = patterned_float(16, 16);
        let inv = floating_image_to_doc_matrix(&base).try_invert().unwrap();
        assert_eq!(
            translation_fast_path(&base, &inv, 0, 0, 16, 16, true),
            Some((0, 0))
        );
        assert_eq!(
            translation_fast_path(&base, &inv, 0, 0, 16, 16, false),
            None
        );
        let mut f = base.clone();
        f.x = 3.0;
        f.y = -2.0;
        let inv = floating_image_to_doc_matrix(&f).try_invert().unwrap();
        assert_eq!(
            translation_fast_path(&f, &inv, 0, 0, 16, 16, true),
            Some((-3, 2))
        );
        let mut f = base.clone();
        f.x = 0.25;
        let inv = floating_image_to_doc_matrix(&f).try_invert().unwrap();
        assert_eq!(
            translation_fast_path(&f, &inv, 0, 0, 16, 16, true),
            None
        );
        let mut f = base.clone();
        f.angle_deg = 360.0;
        f.x = 3.0;
        let inv = floating_image_to_doc_matrix(&f).try_invert().unwrap();
        assert_eq!(
            translation_fast_path(&f, &inv, 0, 0, 16, 16, true),
            Some((-3, 0))
        );
        let mut f = base.clone();
        f.angle_deg = 45.0;
        let inv = floating_image_to_doc_matrix(&f).try_invert().unwrap();
        assert_eq!(
            translation_fast_path(&f, &inv, 0, 0, 16, 16, true),
            None
        );
        let mut f = base.clone();
        f.scale_x = 2.0;
        f.scale_y = 2.0;
        let inv = floating_image_to_doc_matrix(&f).try_invert().unwrap();
        assert_eq!(
            translation_fast_path(&f, &inv, 0, 0, 16, 16, true),
            None
        );
        let mut f = base.clone();
        f.flip_h = true;
        let inv = floating_image_to_doc_matrix(&f).try_invert().unwrap();
        assert_eq!(
            translation_fast_path(&f, &inv, 0, 0, 16, 16, true),
            None
        );
    }

    fn old_rotate_handle_doc(f: &FloatingSelection, zoom: f64) -> (f64, f64) {
        let m = old_matrix(f);
        let fw = f.w.max(1) as f64;
        let top_mid = m.transform_point(fw * 0.5, 0.0);
        let c = floating_transform_center(f);
        let offset_doc = FLOAT_ROT_OFFSET_PX / zoom.max(0.001);
        let vx = top_mid.0 - c.0;
        let vy = top_mid.1 - c.1;
        let len = (vx * vx + vy * vy).sqrt();
        if len < 1e-6 {
            return (top_mid.0, top_mid.1 - offset_doc);
        }
        (
            top_mid.0 + vx / len * offset_doc,
            top_mid.1 + vy / len * offset_doc,
        )
    }

    fn old_doc_point_in_floating(doc_x: f64, doc_y: f64, f: &FloatingSelection) -> bool {
        if f.scale_x <= 0.0 || f.scale_y <= 0.0 {
            return false;
        }
        let m = old_matrix(f);
        let Some(inv) = m.try_invert() else {
            return false;
        };
        let (lx, ly) = inv.transform_point(doc_x, doc_y);
        lx >= -1e-3 && ly >= -1e-3 && lx <= f.w as f64 + 1e-3 && ly <= f.h as f64 + 1e-3
    }

    fn old_float_press_at(doc_x: f64, doc_y: f64, zoom: f64, f: &FloatingSelection) -> FloatPress {
        let r = floating_handle_radius_doc(zoom);
        let hr = old_rotate_handle_doc(f, zoom);
        if dist_point((doc_x, doc_y), hr) <= r * 1.45 {
            return FloatPress::Rotate;
        }
        let fw = f.w.max(1) as f64;
        let fh = f.h.max(1) as f64;
        let m = old_matrix(f);
        for i in 0u8..4u8 {
            let (lx, ly) = corner_local(i, fw, fh);
            let p = m.transform_point(lx, ly);
            if dist_point((doc_x, doc_y), p) <= r {
                return FloatPress::Corner(i);
            }
        }
        for e in 0u8..4u8 {
            let (ax, ay) = corner_local(e, fw, fh);
            let (bx, by) = corner_local((e + 1) % 4, fw, fh);
            let pa = m.transform_point(ax, ay);
            let pb = m.transform_point(bx, by);
            if dist_seg((doc_x, doc_y), pa, pb) <= r {
                return FloatPress::Edge(e);
            }
        }
        if old_doc_point_in_floating(doc_x, doc_y, f) {
            FloatPress::Body
        } else {
            FloatPress::Outside
        }
    }

    #[test]
    fn floating_geometry_matches_reference() {
        let base = solid(10, 6, [10, 20, 30, 255]);
        let mut transforms = Vec::new();
        transforms.push(base.clone());
        let mut f = base.clone();
        f.x = 4.0;
        f.y = 5.0;
        f.angle_deg = 28.0;
        f.scale_x = 1.5;
        f.scale_y = 0.75;
        transforms.push(f);
        let mut f = base.clone();
        f.x = -3.0;
        f.y = 2.0;
        f.angle_deg = -45.0;
        f.flip_h = true;
        transforms.push(f);
        let mut f = base.clone();
        f.x = 1.0;
        f.y = 1.0;
        f.angle_deg = 90.0;
        f.flip_v = true;
        f.scale_x = 2.0;
        f.scale_y = 2.0;
        transforms.push(f);
        let mut f = base.clone();
        f.scale_x = 0.0;
        transforms.push(f);
        for f in &transforms {
            let got = floating_image_to_doc_matrix(f);
            let want = old_matrix(f);
            assert_eq!(got.xx.to_bits(), want.xx.to_bits());
            assert_eq!(got.yx.to_bits(), want.yx.to_bits());
            assert_eq!(got.xy.to_bits(), want.xy.to_bits());
            assert_eq!(got.yy.to_bits(), want.yy.to_bits());
            assert_eq!(got.x0.to_bits(), want.x0.to_bits());
            assert_eq!(got.y0.to_bits(), want.y0.to_bits());
            let got_quad = floating_quad_doc(f);
            let want_quad = {
                let m = old_matrix(f);
                let fw = f.w.max(1) as f64;
                let fh = f.h.max(1) as f64;
                [(0.0, 0.0), (fw, 0.0), (fw, fh), (0.0, fh)]
                    .map(|(px, py)| m.transform_point(px, py))
            };
            assert_eq!(got_quad, want_quad);
            for zoom in [0.5, 1.0, 4.0, 32.0] {
                let got_hr = floating_rotate_handle_doc(f, zoom);
                let want_hr = old_rotate_handle_doc(f, zoom);
                assert_eq!(got_hr.0.to_bits(), want_hr.0.to_bits());
                assert_eq!(got_hr.1.to_bits(), want_hr.1.to_bits());
                let hr = want_hr;
                let r = floating_handle_radius_doc(zoom);
                let mut pts = vec![
                    hr,
                    (hr.0 + r * 1.45, hr.1),
                    (hr.0 - r * 1.45, hr.1),
                    (0.0, 0.0),
                    (10.0, 0.0),
                    (10.0, 6.0),
                    (0.0, 6.0),
                    (5.0, 0.0),
                    (5.0, 3.0),
                    (5.0, 6.0),
                    (0.0, 3.0),
                    (10.0, 3.0),
                    (-5.0, -5.0),
                    (15.0, 15.0),
                    (5.0, -1.0),
                    (11.0, 3.0),
                ];
                let m = old_matrix(f);
                for i in 0..4u8 {
                    let (lx, ly) = corner_local(i, f.w.max(1) as f64, f.h.max(1) as f64);
                    let p = m.transform_point(lx, ly);
                    pts.push(p);
                    pts.push((p.0 + r, p.1));
                    pts.push((p.0, p.1 + r));
                    pts.push((p.0 - r * 0.99, p.1));
                }
                for e in 0..4u8 {
                    let (ax, ay) = corner_local(e, f.w.max(1) as f64, f.h.max(1) as f64);
                    let (bx, by) = corner_local((e + 1) % 4, f.w.max(1) as f64, f.h.max(1) as f64);
                    let pa = m.transform_point(ax, ay);
                    let pb = m.transform_point(bx, by);
                    pts.push(((pa.0 + pb.0) * 0.5, (pa.1 + pb.1) * 0.5));
                    pts.push(((pa.0 + pb.0) * 0.5 + r, (pa.1 + pb.1) * 0.5));
                }
                for &(px, py) in &pts {
                    assert_eq!(
                        float_press_at(px, py, zoom, f),
                        old_float_press_at(px, py, zoom, f),
                        "press at ({px},{py}) zoom={zoom} angle={}",
                        f.angle_deg
                    );
                    assert_eq!(
                        doc_point_in_floating(px, py, f),
                        old_doc_point_in_floating(px, py, f),
                        "inside ({px},{py})"
                    );
                }
            }
        }
    }

    fn old_rot_dist(angle_deg: f64, vx: f64, vy: f64) -> (f64, f64) {
        Affine2::identity()
            .rotate(angle_deg.to_radians())
            .transform_distance(vx, vy)
    }

    fn old_rot_dist_inv(angle_deg: f64, vx: f64, vy: f64) -> (f64, f64) {
        Affine2::identity()
            .rotate(-angle_deg.to_radians())
            .transform_distance(vx, vy)
    }

    fn old_apply_floating_resize_corner(
        f: &mut FloatingSelection,
        dragged_corner: u8,
        anchor_doc: (f64, f64),
        p_doc: (f64, f64),
    ) {
        let fw = f.w.max(1) as f64;
        let fh = f.h.max(1) as f64;
        let opp = (dragged_corner + 2) % 4;
        let (ax, ay) = corner_local(opp, fw, fh);
        let (dx, dy) = corner_local(dragged_corner, fw, fh);
        let ux_a = ax - fw * 0.5;
        let uy_a = ay - fh * 0.5;
        let ux_d = dx - fw * 0.5;
        let uy_d = dy - fh * 0.5;
        let dux = ux_d - ux_a;
        let duy = uy_d - uy_a;
        let mut fh_s = if f.flip_h { -1.0 } else { 1.0 };
        let mut fv_s = if f.flip_v { -1.0 } else { 1.0 };
        let vx = p_doc.0 - anchor_doc.0;
        let vy = p_doc.1 - anchor_doc.1;
        let (wx, wy) = old_rot_dist_inv(f.angle_deg, vx, vy);
        let eps = 1e-6;
        let mut sx = f.scale_x;
        let mut sy = f.scale_y;
        if dux.abs() > eps {
            let mut raw = wx / (fh_s * dux);
            if raw < 0.0 {
                f.flip_h = !f.flip_h;
                fh_s = -fh_s;
                raw = -raw;
            }
            sx = raw.clamp(0.02, 100.0);
        }
        if duy.abs() > eps {
            let mut raw = wy / (fv_s * duy);
            if raw < 0.0 {
                f.flip_v = !f.flip_v;
                fv_s = -fv_s;
                raw = -raw;
            }
            sy = raw.clamp(0.02, 100.0);
        }
        let sxu_x = sx * fh_s * ux_a;
        let sxu_y = sy * fv_s * uy_a;
        let (rx, ry) = old_rot_dist(f.angle_deg, sxu_x, sxu_y);
        let cx = anchor_doc.0 - rx;
        let cy = anchor_doc.1 - ry;
        f.x = cx - fw * 0.5;
        f.y = cy - fh * 0.5;
        f.scale_x = sx;
        f.scale_y = sy;
    }

    fn old_apply_floating_resize_edge(
        f: &mut FloatingSelection,
        edge: u8,
        anchor_doc: (f64, f64),
        p_doc: (f64, f64),
    ) {
        let fw = f.w.max(1) as f64;
        let fh = f.h.max(1) as f64;
        let mut fh_s = if f.flip_h { -1.0 } else { 1.0 };
        let mut fv_s = if f.flip_v { -1.0 } else { 1.0 };
        let vx = p_doc.0 - anchor_doc.0;
        let vy = p_doc.1 - anchor_doc.1;
        let (wx, wy) = old_rot_dist_inv(f.angle_deg, vx, vy);
        let eps = 1e-6;
        let mut sx = f.scale_x;
        let mut sy = f.scale_y;
        let (ux_a, uy_a) = match edge % 4 {
            0 => (0.0, fh * 0.5),
            1 => (-fw * 0.5, 0.0),
            2 => (0.0, -fh * 0.5),
            _ => (fw * 0.5, 0.0),
        };
        match edge % 4 {
            0 => {
                let mut raw = -wy / (fv_s * fh);
                if raw < 0.0 {
                    f.flip_v = !f.flip_v;
                    fv_s = -fv_s;
                    raw = -raw;
                }
                sy = raw.clamp(0.02, 100.0);
            }
            1 => {
                if fw.abs() > eps {
                    let mut raw = wx / (fh_s * fw);
                    if raw < 0.0 {
                        f.flip_h = !f.flip_h;
                        fh_s = -fh_s;
                        raw = -raw;
                    }
                    sx = raw.clamp(0.02, 100.0);
                }
            }
            2 => {
                let mut raw = wy / (fv_s * fh);
                if raw < 0.0 {
                    f.flip_v = !f.flip_v;
                    fv_s = -fv_s;
                    raw = -raw;
                }
                sy = raw.clamp(0.02, 100.0);
            }
            _ => {
                if fw.abs() > eps {
                    let mut raw = wx / (fh_s * (-fw));
                    if raw < 0.0 {
                        f.flip_h = !f.flip_h;
                        fh_s = -fh_s;
                        raw = -raw;
                    }
                    sx = raw.clamp(0.02, 100.0);
                }
            }
        }
        let sxu_x = sx * fh_s * ux_a;
        let sxu_y = sy * fv_s * uy_a;
        let (rx, ry) = old_rot_dist(f.angle_deg, sxu_x, sxu_y);
        let cx = anchor_doc.0 - rx;
        let cy = anchor_doc.1 - ry;
        f.x = cx - fw * 0.5;
        f.y = cy - fh * 0.5;
        f.scale_x = sx;
        f.scale_y = sy;
    }

    #[test]
    fn resize_matches_reference_exactly() {
        let base = solid(10, 6, [10, 20, 30, 255]);
        for angle in [0.0, 30.0, -45.0, 90.0, 180.0, 360.0, 17.25] {
            for flip_h in [false, true] {
                for flip_v in [false, true] {
                    let mut f = base.clone();
                    f.x = 4.0;
                    f.y = 5.0;
                    f.angle_deg = angle;
                    f.flip_h = flip_h;
                    f.flip_v = flip_v;
                    let fw = f.w as f64;
                    let fh = f.h as f64;
                    let m = old_matrix(&f);
                    for corner in 0u8..4 {
                        let opp = (corner + 2) % 4;
                        let (ax, ay) = corner_local(opp, fw, fh);
                        let anchor = m.transform_point(ax, ay);
                        let (dx, dy) = corner_local(corner, fw, fh);
                        let dragged = m.transform_point(dx, dy);
                        for &factor in &[1.5, 0.5, -0.5, 50.0, 0.001] {
                            let p = (
                                anchor.0 + (dragged.0 - anchor.0) * factor,
                                anchor.1 + (dragged.1 - anchor.1) * factor,
                            );
                            let mut got = f.clone();
                            let mut want = f.clone();
                            apply_floating_resize_corner(&mut got, corner, anchor, p);
                            old_apply_floating_resize_corner(&mut want, corner, anchor, p);
                            assert_eq!(
                                got.x.to_bits(),
                                want.x.to_bits(),
                                "corner x {angle} {flip_h} {flip_v} {corner} {factor}"
                            );
                            assert_eq!(
                                got.y.to_bits(),
                                want.y.to_bits(),
                                "corner y {angle} {flip_h} {flip_v} {corner} {factor}"
                            );
                            assert_eq!(got.scale_x.to_bits(), want.scale_x.to_bits());
                            assert_eq!(got.scale_y.to_bits(), want.scale_y.to_bits());
                            assert_eq!(got.flip_h, want.flip_h);
                            assert_eq!(got.flip_v, want.flip_v);
                        }
                    }
                    for edge in 0u8..4 {
                        let (ax, ay) = edge_anchor_local_for_resize(edge, fw, fh);
                        let anchor = m.transform_point(ax, ay);
                        let (c0x, c0y) = corner_local(edge, fw, fh);
                        let (c1x, c1y) = corner_local((edge + 1) % 4, fw, fh);
                        let mid = ((c0x + c1x) * 0.5, (c0y + c1y) * 0.5);
                        let dragged = m.transform_point(mid.0, mid.1);
                        let dir = (dragged.0 - anchor.0, dragged.1 - anchor.1);
                        for &scale in &[1.5, 0.5, -0.5, 50.0, 0.001] {
                            let p = (anchor.0 + dir.0 * scale, anchor.1 + dir.1 * scale);
                            let mut got = f.clone();
                            let mut want = f.clone();
                            apply_floating_resize_edge(&mut got, edge, anchor, p);
                            old_apply_floating_resize_edge(&mut want, edge, anchor, p);
                            assert_eq!(
                                got.x.to_bits(),
                                want.x.to_bits(),
                                "edge x {angle} {flip_h} {flip_v} {edge} {scale}"
                            );
                            assert_eq!(
                                got.y.to_bits(),
                                want.y.to_bits(),
                                "edge y {angle} {flip_h} {flip_v} {edge} {scale}"
                            );
                            assert_eq!(got.scale_x.to_bits(), want.scale_x.to_bits());
                            assert_eq!(got.scale_y.to_bits(), want.scale_y.to_bits());
                            assert_eq!(got.flip_h, want.flip_h);
                            assert_eq!(got.flip_v, want.flip_v);
                        }
                    }
                }
            }
        }
    }

    fn synth_float(w: i32, h: i32) -> FloatingSelection {
        let mut data = vec![0u8; (w * h * 4) as usize];
        let mut state = 0x243f_6a88_85a3_08d3u64;
        for px in data.as_chunks_mut::<4>().0 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let v = (state >> 33) as u32;
            px[0] = (v & 0xff) as u8;
            px[1] = ((v >> 8) & 0xff) as u8;
            px[2] = ((v >> 16) & 0xff) as u8;
            px[3] = 255;
        }
        FloatingSelection::new_pasted(w, h, data, 0.0, 0.0)
    }

    #[test]
    #[ignore = "timing harness; run with cargo test --release -- --ignored --nocapture"]
    fn bench_rasterize_into() {
        use std::time::Instant;
        let src = synth_float(2048, 2048);
        let cases: Vec<(&str, FloatingSelection)> = vec![
            ("identity_2048", src.clone()),
            ("rotated_1x_2048", {
                let mut f = src.clone();
                f.angle_deg = 28.0;
                f
            }),
            ("downscale_4x_2048", {
                let mut f = src.clone();
                f.scale_x = 0.25;
                f.scale_y = 0.25;
                f.x = -768.0;
                f.y = -768.0;
                f
            }),
            ("downscale_5x_2048", {
                let mut f = src.clone();
                f.scale_x = 0.2;
                f.scale_y = 0.2;
                f.x = -819.2;
                f.y = -819.2;
                f
            }),
        ];
        for (name, f) in &cases {
            let (min_ix, min_iy, rw, rh, _) =
                rasterize_floating_to_premul_clipped(f, 4096, 4096).unwrap();
            let nearest = use_nearest_filter(f);
            let iters = 7;
            let new_first = {
                let t = Instant::now();
                let r = rasterize_into(f, min_ix, min_iy, rw, rh, nearest);
                std::hint::black_box(&r);
                t.elapsed().as_secs_f64() * 1000.0
            };
            let old_first = {
                let t = Instant::now();
                let r = old_rasterize_into(f, min_ix, min_iy, rw, rh, nearest);
                std::hint::black_box(&r);
                t.elapsed().as_secs_f64() * 1000.0
            };
            assert_eq!(
                rasterize_into(f, min_ix, min_iy, rw, rh, nearest),
                old_rasterize_into(f, min_ix, min_iy, rw, rh, nearest),
                "{name} parity"
            );
            let t = Instant::now();
            let mut checksum = 0u64;
            for _ in 0..iters {
                let r = rasterize_into(f, min_ix, min_iy, rw, rh, nearest);
                checksum = checksum.wrapping_add(
                    r.as_ref()
                        .map_or(0, |b| b.len() as u64 + b[b.len() / 2] as u64),
                );
                std::hint::black_box(&r);
            }
            let new_avg = t.elapsed().as_secs_f64() * 1000.0 / iters as f64;
            let t = Instant::now();
            let mut old_checksum = 0u64;
            for _ in 0..iters {
                let r = old_rasterize_into(f, min_ix, min_iy, rw, rh, nearest);
                old_checksum = old_checksum.wrapping_add(
                    r.as_ref()
                        .map_or(0, |b| b.len() as u64 + b[b.len() / 2] as u64),
                );
                std::hint::black_box(&r);
            }
            let old_avg = t.elapsed().as_secs_f64() * 1000.0 / iters as f64;
            assert_eq!(checksum, old_checksum);
            println!(
                "{name}: out=({min_ix},{min_iy},{rw},{rh}) nearest={nearest} | old first {old_first:.2} ms avg {old_avg:.2} ms | new first {new_first:.2} ms avg {new_avg:.2} ms | speedup {:.2}x | checksum={checksum}",
                old_avg / new_avg
            );
        }
    }}
