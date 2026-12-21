use super::Layer;
use crate::{selection::Selection, tools::DirtyRect};
use rayon::prelude::*;

fn apply(
    layer: &mut Layer,
    clip: Option<&Selection>,
    mut f: impl FnMut(f32, f32, f32) -> (f32, f32, f32),
) -> Option<DirtyRect> {
    let mut bounds: Option<DirtyRect> = None;
    let lw = layer.width as i32;
    let lh = layer.height as i32;
    let (mut x0, mut y0, mut x1, mut y1) = (0, 0, lw, lh);
    match clip {
        Some(Selection::Rect(x, y, w, h)) => {
            x0 = (*x).max(0);
            y0 = (*y).max(0);
            x1 = x.saturating_add(*w).min(lw);
            y1 = y.saturating_add(*h).min(lh);
        }
        Some(Selection::Region {
            width,
            height,
            mask,
            tight_bbox,
            ..
        }) => {
            if !mask.matches_size(*width as usize, *height as usize) {
                return None;
            }
            x1 = x1.min(*width as i32);
            y1 = y1.min(*height as i32);
            if let Some((bx, by, bw, bh)) = tight_bbox.or_else(|| mask.tight_bbox()) {
                x0 = x0.max(bx);
                y0 = y0.max(by);
                x1 = x1.min(bx.saturating_add(bw));
                y1 = y1.min(by.saturating_add(bh));
            } else {
                return None;
            }
        }
        None => {}
    }
    if x1 <= x0 || y1 <= y0 {
        return None;
    }

    let cols = layer.width.div_ceil(64) as usize;
    let mut process_span = |y: i32, rx0: i32, rx1: i32| {
        for x in rx0..rx1 {
            let ti = y as usize / 64 * cols + x as usize / 64;
            if layer.pixels.is_clear(ti) {
                continue;
            }
            let i = layer.idx(x as u32, y as u32);
            let a = layer.pixels[i + 3];
            if a == 0 {
                continue;
            }
            let old = [layer.pixels[i], layer.pixels[i + 1], layer.pixels[i + 2]];
            let af = a as f32;
            let (r, g, b) = f(
                old[0] as f32 * 255.0 / af,
                old[1] as f32 * 255.0 / af,
                old[2] as f32 * 255.0 / af,
            );
            let next = [
                (r.clamp(0.0, 255.0) * af / 255.0)
                    .round()
                    .clamp(0.0, af) as u8,
                (g.clamp(0.0, 255.0) * af / 255.0)
                    .round()
                    .clamp(0.0, af) as u8,
                (b.clamp(0.0, 255.0) * af / 255.0)
                    .round()
                    .clamp(0.0, af) as u8,
            ];
            if next != old {
                layer.pixels[i] = next[0];
                layer.pixels[i + 1] = next[1];
                layer.pixels[i + 2] = next[2];
                bounds = Some(match bounds {
                    None => (x, y, 1, 1),
                    Some((bx, by, bw, bh)) => {
                        let nx0 = bx.min(x);
                        let ny0 = by.min(y);
                        let nx1 = (bx + bw).max(x + 1);
                        let ny1 = (by + bh).max(y + 1);
                        (nx0, ny0, nx1 - nx0, ny1 - ny0)
                    }
                });
            }
        }
    };

    for y in y0..y1 {
        if let Some(Selection::Region { mask, .. }) = clip {
            let mut spans = Vec::new();
            for (a, b, _) in mask.spans(y as usize, x0 as usize, x1 as usize) {
                spans.push((a as i32, b as i32));
            }
            for (rx0, rx1) in spans {
                process_span(y, rx0, rx1);
            }
        } else {
            process_span(y, x0, x1);
        }
    }

    if let Some((x, y, w, h)) = bounds {
        let sx = x.max(0) as u32;
        let sy = y.max(0) as u32;
        let ex = (x + w).min(lw) as u32;
        let ey = (y + h).min(lh) as u32;
        for ty in sy / 64..=(ey.saturating_sub(1)) / 64 {
            for tx in sx / 64..=(ex.saturating_sub(1)) / 64 {
                layer.pixels.compact(ty as usize * cols + tx as usize);
            }
        }
    }
    bounds
}

pub fn invert_colors(l: &mut Layer, c: Option<&Selection>) -> Option<DirtyRect> {
    apply(l, c, |r, g, b| (255.0 - r, 255.0 - g, 255.0 - b))
}

pub fn desaturate(l: &mut Layer, c: Option<&Selection>) -> Option<DirtyRect> {
    apply(l, c, |r, g, b| {
        let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        (y, y, y)
    })
}

pub fn adjust_brightness_contrast(
    l: &mut Layer,
    brightness: f32,
    contrast: f32,
    c: Option<&Selection>,
) -> Option<DirtyRect> {
    let k = (contrast.clamp(-100.0, 100.0) + 100.0).powi(2) / 10000.0;
    let d = brightness.clamp(-100.0, 100.0) * 2.55;
    apply(l, c, |r, g, b| {
        let q = |v: f32| ((v - 127.5) * k + 127.5 + d).clamp(0.0, 255.0);
        (q(r), q(g), q(b))
    })
}

pub fn adjust_hsl(
    l: &mut Layer,
    hue_deg: f32,
    sat_delta: f32,
    light_delta: f32,
    c: Option<&Selection>,
) -> Option<DirtyRect> {
    apply(l, c, |r, g, b| {
        let (mut h, s, mut v) = rgb_to_hsl(r / 255.0, g / 255.0, b / 255.0);
        h = (h + hue_deg / 360.0).rem_euclid(1.0);
        let s = (s + sat_delta / 100.0).clamp(0.0, 1.0);
        v = (v + light_delta / 100.0).clamp(0.0, 1.0);
        let q = hsl_to_rgb(h, s, v);
        (q.0 * 255.0, q.1 * 255.0, q.2 * 255.0)
    })
}

fn rgb_to_hsl(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let hi = r.max(g).max(b);
    let lo = r.min(g).min(b);
    let d = hi - lo;
    let l = (hi + lo) / 2.0;
    let s = if d == 0.0 {
        0.0
    } else {
        d / (1.0 - (2.0 * l - 1.0).abs())
    };
    let h = if d == 0.0 {
        0.0
    } else if hi == r {
        ((g - b) / d).rem_euclid(6.0) / 6.0
    } else if hi == g {
        ((b - r) / d + 2.0) / 6.0
    } else {
        ((r - g) / d + 4.0) / 6.0
    };
    (h, s, l)
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (f32, f32, f32) {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h * 6.0).rem_euclid(2.0) - 1.0).abs());
    let m = l - c / 2.0;
    let (r, g, b) = match (h * 6.0) as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (r + m, g + m, b + m)
}

pub fn gaussian_blur(l: &mut Layer, radius: f32, clip: Option<&Selection>) -> Option<DirtyRect> {
    if !radius.is_finite() || radius <= 0.0 || l.width == 0 || l.height == 0 {
        return None;
    }
    let lw = l.width as i32;
    let lh = l.height as i32;
    let (cx0, cy0, cx1, cy1) = match clip {
        None => (0, 0, lw, lh),
        Some(sel) => {
            let (sx, sy, sw, sh) = sel.bounds()?;
            let x0 = sx.max(0);
            let y0 = sy.max(0);
            let x1 = sx.saturating_add(sw).min(lw);
            let y1 = sy.saturating_add(sh).min(lh);
            if x1 <= x0 || y1 <= y0 {
                return None;
            }
            (x0, y0, x1, y1)
        }
    };

    let kr = (radius * 2.5).ceil().clamp(1.0, 64.0) as i32;
    let wx0 = (cx0 - kr).max(0);
    let wy0 = (cy0 - kr).max(0);
    let wx1 = (cx1 + kr).min(lw);
    let wy1 = (cy1 + kr).min(lh);
    let ww = (wx1 - wx0) as usize;
    let wh = (wy1 - wy0) as usize;
    let mut src = vec![[0.0f32; 4]; ww * wh];
    let mut any_nonzero = false;
    for ry in 0..wh {
        let y = (wy0 + ry as i32) as u32;
        for rx in 0..ww {
            let x = (wx0 + rx as i32) as u32;
            let p = l.pixel_premul(x, y);
            if p[3] != 0 {
                any_nonzero = true;
            }
            src[ry * ww + rx] = [p[0] as f32, p[1] as f32, p[2] as f32, p[3] as f32];
        }
    }
    if !any_nonzero {
        return None;
    }

    let sigma = (radius / 2.0).max(0.1);
    let mut k: Vec<f32> = (-kr..=kr)
        .map(|i| (-((i * i) as f32) / (2.0 * sigma * sigma)).exp())
        .collect();
    let sum: f32 = k.iter().sum();
    for v in &mut k {
        *v /= sum;
    }

    let horiz: Vec<[f32; 4]> = (0..ww * wh)
        .into_par_iter()
        .map(|p| {
            let (rx, ry) = (p % ww, p / ww);
            let mut o = [0.0f32; 4];
            for d in -kr..=kr {
                let xx = (rx as i32 + d).clamp(0, ww as i32 - 1) as usize;
                let s = src[ry * ww + xx];
                let w = k[(d + kr) as usize];
                for c in 0..4 {
                    o[c] += s[c] * w;
                }
            }
            o
        })
        .collect();

    let ox0 = (cx0 - wx0) as usize;
    let oy0 = (cy0 - wy0) as usize;
    let cw = (cx1 - cx0) as usize;
    let ch = (cy1 - cy0) as usize;
    let vert: Vec<[f32; 4]> = (0..cw * ch)
        .into_par_iter()
        .map(|p| {
            let rx = ox0 + p % cw;
            let ry = oy0 + p / cw;
            let mut o = [0.0f32; 4];
            for d in -kr..=kr {
                let yy = (ry as i32 + d).clamp(0, wh as i32 - 1) as usize;
                let s = horiz[yy * ww + rx];
                let w = k[(d + kr) as usize];
                for c in 0..4 {
                    o[c] += s[c] * w;
                }
            }
            o
        })
        .collect();

    let mut bounds: Option<DirtyRect> = None;
    let cols = l.width.div_ceil(64) as usize;
    for ry in 0..ch {
        let y = cy0 + ry as i32;
        for rx in 0..cw {
            let x = cx0 + rx as i32;
            if let Some(sel) = clip {
                if !sel.contains_point(x as f64 + 0.5, y as f64 + 0.5) {
                    continue;
                }
            }
            let src_px = src[(oy0 + ry) * ww + (ox0 + rx)];
            let blur_px = vert[ry * cw + rx];
            let a_f = if l.alpha_lock { src_px[3] } else { blur_px[3] }.clamp(0.0, 255.0);
            let a_u8 = a_f.round().clamp(0.0, 255.0) as u8;
            let new_px = if a_u8 == 0 {
                [0, 0, 0, 0]
            } else {
                let mut px = [0u8; 4];
                for c in 0..3 {
                    let straight = if blur_px[3] > 0.0 {
                        blur_px[c] * 255.0 / blur_px[3]
                    } else {
                        0.0
                    };
                    px[c] = (straight * a_f / 255.0)
                        .round()
                        .clamp(0.0, a_u8 as f32) as u8;
                }
                px[3] = a_u8;
                px
            };
            let old_px = l.pixel_premul(x as u32, y as u32);
            if new_px != old_px {
                let i = l.idx(x as u32, y as u32);
                l.pixels[i..i + 4].copy_from_slice(&new_px);
                bounds = Some(match bounds {
                    None => (x, y, 1, 1),
                    Some((bx, by, bw, bh)) => {
                        let nx0 = bx.min(x);
                        let ny0 = by.min(y);
                        let nx1 = (bx + bw).max(x + 1);
                        let ny1 = (by + bh).max(y + 1);
                        (nx0, ny0, nx1 - nx0, ny1 - ny0)
                    }
                });
            }
        }
    }

    if let Some((x, y, bw, bh)) = bounds {
        let sx = x.max(0) as u32;
        let sy = y.max(0) as u32;
        let ex = (x + bw).min(lw) as u32;
        let ey = (y + bh).min(lh) as u32;
        for ty in sy / 64..=(ey.saturating_sub(1)) / 64 {
            for tx in sx / 64..=(ex.saturating_sub(1)) / 64 {
                l.pixels.compact(ty as usize * cols + tx as usize);
            }
        }
    }
    bounds
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection::RegionMask;
    use std::sync::Arc;

    fn solid_layer(w: u32, h: u32, px: [u8; 4]) -> Layer {
        let mut l = Layer::new(w, h, "L");
        l.pixels.fill_color(px);
        l
    }

    #[test]
    fn invert_and_desaturate_respect_rect_and_region_clips() {
        let mut l = solid_layer(8, 8, [255, 0, 0, 255]);
        let dirty = invert_colors(&mut l, Some(&Selection::Rect(2, 2, 2, 2))).unwrap();
        assert_eq!(dirty, (2, 2, 2, 2));
        assert_eq!(l.pixel_premul(2, 2), [0, 255, 255, 255]);
        assert_eq!(l.pixel_premul(1, 1), [255, 0, 0, 255]);

        let mut mask = RegionMask::new(8, 8);
        mask.insert(1, 3, 5, 1);
        mask.insert(2, 1, 2, 1);
        let region = Selection::Region {
            width: 8,
            height: 8,
            tight_bbox: mask.tight_bbox(),
            outline_segments: Arc::new(Vec::new()),
            mask: Arc::new(mask),
            seed_color: None,
        };
        let dirty = desaturate(&mut l, Some(&region)).unwrap();
        assert_eq!(dirty, (1, 1, 4, 2));
        let p = l.pixel_premul(3, 1);
        assert_eq!(p[0], p[1]);
        assert_eq!(p[1], p[2]);
        assert_eq!(p[3], 255);
        assert_eq!(l.pixel_premul(0, 0), [255, 0, 0, 255]);
    }

    #[test]
    fn brightness_contrast_noop_preserves_shared_tiles() {
        let mut l = solid_layer(128, 128, [120, 80, 40, 200]);
        let before = l.pixels.clone();
        assert_eq!(adjust_brightness_contrast(&mut l, 0.0, 0.0, None), None);
        assert!(l.pixels.same_tile(&before, 0));
        assert!(adjust_brightness_contrast(&mut l, 40.0, 20.0, None).is_some());
        assert!(l.pixel_premul(0, 0)[0] > 120);
        assert_eq!(l.pixel_premul(0, 0)[3], 200);
    }

    #[test]
    fn adjust_hsl_rotates_hue_and_preserves_alpha() {
        let mut l = solid_layer(4, 4, [255, 0, 0, 255]);
        assert!(adjust_hsl(&mut l, 120.0, 0.0, 0.0, None).is_some());
        let p = l.pixel_premul(0, 0);
        assert!(p[1] > 240 && p[0] < 15 && p[2] < 15 && p[3] == 255);
        assert_eq!(adjust_hsl(&mut l, 0.0, 0.0, 0.0, None), None);
    }

    #[test]
    fn gaussian_blur_handles_zero_radius_clip_alpha_lock_and_region_bbox() {
        let mut l = Layer::new(16, 16, "B");
        assert_eq!(gaussian_blur(&mut l, 0.0, None), None);
        assert_eq!(gaussian_blur(&mut l, f32::NAN, None), None);
        assert_eq!(gaussian_blur(&mut l, 2.0, None), None);

        let i = l.idx(8, 8);
        l.pixels[i..i + 4].copy_from_slice(&[255, 0, 0, 255]);
        let mut locked = l.clone();
        locked.alpha_lock = true;
        let _ = gaussian_blur(&mut locked, 2.0, None);
        assert_eq!(locked.pixel_premul(7, 8)[3], 0);
        assert_eq!(locked.pixel_premul(8, 8)[3], 255);

        let mut mask = RegionMask::new(16, 16);
        mask.insert(7, 9, 10, 1);
        mask.insert(8, 7, 10, 1);
        let region = Selection::Region {
            width: 16,
            height: 16,
            tight_bbox: mask.tight_bbox(),
            outline_segments: Arc::new(Vec::new()),
            mask: Arc::new(mask),
            seed_color: None,
        };
        let dirty = gaussian_blur(&mut l, 1.5, Some(&region)).unwrap();
        assert_eq!(dirty.0, 7);
        assert_eq!(dirty.1, 7);
        assert!(dirty.2 <= 3 && dirty.3 <= 2);
        assert_eq!(l.pixel_premul(0, 0), [0, 0, 0, 0]);
        let p = l.pixel_premul(7, 8);
        assert!(p[3] > 0 && p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
    }
}
