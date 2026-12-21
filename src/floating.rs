//! Pure-Rust floating-selection geometry and rasterizer (replaces Cairo matrix/surface code).

use crate::state::FloatingSelection;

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

    pub fn translate(mut self, tx: f64, ty: f64) -> Self {
        self.x0 += self.xx * tx + self.xy * ty;
        self.y0 += self.yx * tx + self.yy * ty;
        self
    }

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

    pub fn scale(self, sx: f64, sy: f64) -> Self {
        Self {
            xx: self.xx * sx,
            yx: self.yx * sx,
            xy: self.xy * sy,
            yy: self.yy * sy,
            x0: self.x0,
            y0: self.y0,
        }
    }

    pub fn transform_point(self, x: f64, y: f64) -> (f64, f64) {
        (
            self.xx * x + self.xy * y + self.x0,
            self.yx * x + self.yy * y + self.y0,
        )
    }

    pub fn transform_distance(self, dx: f64, dy: f64) -> (f64, f64) {
        (self.xx * dx + self.xy * dy, self.yx * dx + self.yy * dy)
    }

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

pub fn floating_image_to_doc_matrix(f: &FloatingSelection) -> Affine2 {
    let fw = f.w.max(1) as f64;
    let fh = f.h.max(1) as f64;
    let cx = f.x + fw * 0.5;
    let cy = f.y + fh * 0.5;
    let sx = f.scale_x * if f.flip_h { -1.0 } else { 1.0 };
    let sy = f.scale_y * if f.flip_v { -1.0 } else { 1.0 };
    Affine2::identity()
        .translate(cx, cy)
        .rotate(f.angle_deg.to_radians())
        .scale(sx, sy)
        .translate(-fw * 0.5, -fh * 0.5)
}

pub fn floating_quad_doc(f: &FloatingSelection) -> [(f64, f64); 4] {
    let m = floating_image_to_doc_matrix(f);
    let fw = f.w.max(1) as f64;
    let fh = f.h.max(1) as f64;
    [(0.0, 0.0), (fw, 0.0), (fw, fh), (0.0, fh)].map(|(px, py)| m.transform_point(px, py))
}

pub fn doc_point_in_floating(doc_x: f64, doc_y: f64, f: &FloatingSelection) -> bool {
    if f.scale_x <= 0.0 || f.scale_y <= 0.0 {
        return false;
    }
    let m = floating_image_to_doc_matrix(f);
    let Some(inv) = m.try_invert() else {
        return false;
    };
    let (lx, ly) = inv.transform_point(doc_x, doc_y);
    lx >= -1e-3 && ly >= -1e-3 && lx <= f.w as f64 + 1e-3 && ly <= f.h as f64 + 1e-3
}

pub fn floating_transform_center(f: &FloatingSelection) -> (f64, f64) {
    let fw = f.w.max(1) as f64;
    let fh = f.h.max(1) as f64;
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

fn rot_dist(angle_deg: f64, vx: f64, vy: f64) -> (f64, f64) {
    Affine2::identity()
        .rotate(angle_deg.to_radians())
        .transform_distance(vx, vy)
}

fn rot_dist_inv(angle_deg: f64, vx: f64, vy: f64) -> (f64, f64) {
    Affine2::identity()
        .rotate(-angle_deg.to_radians())
        .transform_distance(vx, vy)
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

pub fn floating_rotate_handle_doc(f: &FloatingSelection, zoom: f64) -> (f64, f64) {
    let m = floating_image_to_doc_matrix(f);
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
    let hr = floating_rotate_handle_doc(f, zoom);
    if dist_point((doc_x, doc_y), hr) <= r * 1.45 {
        return FloatPress::Rotate;
    }
    let fw = f.w.max(1) as f64;
    let fh = f.h.max(1) as f64;
    let m = floating_image_to_doc_matrix(f);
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
    if doc_point_in_floating(doc_x, doc_y, f) {
        FloatPress::Body
    } else {
        FloatPress::Outside
    }
}

pub fn apply_floating_resize_corner(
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
    let (wx, wy) = rot_dist_inv(f.angle_deg, vx, vy);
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
    let (rx, ry) = rot_dist(f.angle_deg, sxu_x, sxu_y);
    let cx = anchor_doc.0 - rx;
    let cy = anchor_doc.1 - ry;
    f.x = cx - fw * 0.5;
    f.y = cy - fh * 0.5;
    f.scale_x = sx;
    f.scale_y = sy;
}

pub fn apply_floating_resize_edge(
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
    let (wx, wy) = rot_dist_inv(f.angle_deg, vx, vy);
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
    let (rx, ry) = rot_dist(f.angle_deg, sxu_x, sxu_y);
    let cx = anchor_doc.0 - rx;
    let cy = anchor_doc.1 - ry;
    f.x = cx - fw * 0.5;
    f.y = cy - fh * 0.5;
    f.scale_x = sx;
    f.scale_y = sy;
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

fn sample_premul(data: &[u8], w: i32, h: i32, x: i32, y: i32) -> [u8; 4] {
    if x < 0 || y < 0 || x >= w || y >= h {
        return [0, 0, 0, 0];
    }
    let i = ((y * w + x) * 4) as usize;
    if i + 3 >= data.len() {
        return [0, 0, 0, 0];
    }
    [data[i], data[i + 1], data[i + 2], data[i + 3]]
}

fn lerp_u8(a: u8, b: u8, t: f64) -> u8 {
    (a as f64 + (b as f64 - a as f64) * t).round().clamp(0.0, 255.0) as u8
}

fn sample_bilinear_premul(data: &[u8], w: i32, h: i32, lx: f64, ly: f64) -> [u8; 4] {
    let x0 = lx.floor() as i32;
    let y0 = ly.floor() as i32;
    let tx = lx - x0 as f64;
    let ty = ly - y0 as f64;
    let p00 = sample_premul(data, w, h, x0, y0);
    let p10 = sample_premul(data, w, h, x0 + 1, y0);
    let p01 = sample_premul(data, w, h, x0, y0 + 1);
    let p11 = sample_premul(data, w, h, x0 + 1, y0 + 1);
    let mut out = [0u8; 4];
    for c in 0..4 {
        let a = lerp_u8(p00[c], p10[c], tx);
        let b = lerp_u8(p01[c], p11[c], tx);
        out[c] = lerp_u8(a, b, ty);
    }
    out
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
    let mut out = vec![0u8; (rw * rh * 4) as usize];
    for row in 0..rh {
        for col in 0..rw {
            let dx = min_ix as f64 + col as f64 + 0.5;
            let dy = min_iy as f64 + row as f64 + 0.5;
            let (lx, ly) = inv.transform_point(dx, dy);
            let px = if nearest {
                let sx = lx.floor() as i32;
                let sy = ly.floor() as i32;
                sample_premul(&f.data, fw, fh, sx, sy)
            } else {
                // Sample at pixel centers in source space.
                sample_bilinear_premul(&f.data, fw, fh, lx - 0.5, ly - 0.5)
            };
            let di = ((row * rw + col) * 4) as usize;
            out[di..di + 4].copy_from_slice(&px);
        }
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
}
