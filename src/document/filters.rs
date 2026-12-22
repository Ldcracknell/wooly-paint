use super::Layer;
use crate::{selection::Selection, tools::DirtyRect};
use rayon::prelude::*;

fn apply_row_span(
    layer: &mut Layer,
    y: i32,
    rx0: i32,
    rx1: i32,
    f: &mut impl FnMut(f32, f32, f32) -> (f32, f32, f32),
    bounds: &mut Option<DirtyRect>,
) {
    if rx1 <= rx0 {
        return;
    }
    let width = layer.width as usize;
    let row_start = y as usize * width * 4;
    let mut changes: Vec<(usize, [u8; 4])> = Vec::new();
    layer
        .pixels
        .row(y as usize, rx0 as usize..rx1 as usize, true, |col, span| {
            for (k, px) in span.as_chunks::<4>().0.iter().enumerate() {
                let a = px[3];
                if a == 0 {
                    continue;
                }
                let af = a as f32;
                let (r, g, b) = f(
                    px[0] as f32 * 255.0 / af,
                    px[1] as f32 * 255.0 / af,
                    px[2] as f32 * 255.0 / af,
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
                if next != [px[0], px[1], px[2]] {
                    changes.push((col + k, [next[0], next[1], next[2], a]));
                }
            }
        });
    if changes.is_empty() {
        return;
    }
    let mut i = 0;
    while i < changes.len() {
        let start_x = changes[i].0;
        let mut end_x = start_x + 1;
        let mut j = i + 1;
        while j < changes.len() && changes[j].0 == end_x {
            end_x += 1;
            j += 1;
        }
        let byte_start = row_start + start_x * 4;
        let byte_end = row_start + end_x * 4;
        let mut cursor = 0usize;
        layer.pixels.edit(byte_start..byte_end, |_, span| {
            let mut s = 0;
            while s < span.len() {
                let (_, px) = &changes[i + cursor];
                span[s..s + 4].copy_from_slice(px);
                s += 4;
                cursor += 1;
            }
        });
        *bounds = Some(match *bounds {
            None => (start_x as i32, y, (end_x - start_x) as i32, 1),
            Some((bx, by, bw, bh)) => {
                let nx0 = bx.min(start_x as i32);
                let ny0 = by.min(y);
                let nx1 = (bx + bw).max(end_x as i32);
                let ny1 = (by + bh).max(y + 1);
                (nx0, ny0, nx1 - nx0, ny1 - ny0)
            }
        });
        i = j;
    }
}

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
    for y in y0..y1 {
        if let Some(Selection::Region { mask, .. }) = clip {
            let spans: Vec<(i32, i32)> = mask
                .spans(y as usize, x0 as usize, x1 as usize)
                .map(|(a, b, _)| (a as i32, b as i32))
                .collect();
            for (rx0, rx1) in spans {
                apply_row_span(layer, y, rx0, rx1, &mut f, &mut bounds);
            }
        } else {
            apply_row_span(layer, y, x0, x1, &mut f, &mut bounds);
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

    let mut any_nonzero = false;
    for wy in wy0..wy1 {
        l.pixels
            .row(wy as usize, wx0 as usize..wx1 as usize, true, |_, span| {
                if span.as_chunks::<4>().0.iter().any(|px| px[3] != 0) {
                    any_nonzero = true;
                }
            });
        if any_nonzero {
            break;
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

    let ox0 = (cx0 - wx0) as usize;
    let oy0 = (cy0 - wy0) as usize;
    let cw = (cx1 - cx0) as usize;
    let ch = (cy1 - cy0) as usize;
    let kr_u = kr as usize;
    const STRIP_ROWS: usize = 32;
    let max_rows = wh.min(STRIP_ROWS + 2 * kr_u);
    let mut horiz = vec![[0.0f32; 4]; max_rows * ww];
    let mut vert = vec![[0.0f32; 4]; ch.min(STRIP_ROWS) * cw];
    let mut old_row = vec![0u8; cw * 4];
    let mut new_row = vec![0u8; cw * 4];
    let mut changed_runs: Vec<(usize, usize)> = Vec::new();
    let mut bounds: Option<DirtyRect> = None;
    let cols = l.width.div_ceil(64) as usize;
    let alpha_lock = l.alpha_lock;

    let mut strip_start = 0usize;
    while strip_start < ch {
        let strip_len = (ch - strip_start).min(STRIP_ROWS);
        let need_start = (oy0 + strip_start).saturating_sub(kr_u);
        let need_end = (oy0 + strip_start + strip_len + kr_u).min(wh);
        let rows_needed = need_end - need_start;
        {
            let pixels = &l.pixels;
            horiz[..rows_needed * ww]
                .par_chunks_mut(ww)
                .enumerate()
                .for_each(|(r, out_row)| {
                    let wy = wy0 as usize + need_start + r;
                    let mut src_row = vec![[0.0f32; 4]; ww];
                    pixels.row(wy, wx0 as usize..wx1 as usize, false, |col, span| {
                        let base = col - wx0 as usize;
                        for (k, px) in span.as_chunks::<4>().0.iter().enumerate() {
                            src_row[base + k] =
                                [px[0] as f32, px[1] as f32, px[2] as f32, px[3] as f32];
                        }
                    });
                    for (rx, out) in out_row.iter_mut().enumerate() {
                        let mut o = [0.0f32; 4];
                        for d in -kr..=kr {
                            let xx = (rx as i32 + d).clamp(0, ww as i32 - 1) as usize;
                            let s = src_row[xx];
                            let w = k[(d + kr) as usize];
                            for c in 0..4 {
                                o[c] += s[c] * w;
                            }
                        }
                        *out = o;
                    }
                });
        }
        vert[..strip_len * cw]
            .par_chunks_mut(cw)
            .enumerate()
            .for_each(|(ry, out_row)| {
                let window_row = oy0 + strip_start + ry;
                for (rx, out) in out_row.iter_mut().enumerate() {
                    let wx = ox0 + rx;
                    let mut o = [0.0f32; 4];
                    for d in -kr..=kr {
                        let yy = (window_row as i32 + d).clamp(0, wh as i32 - 1) as usize;
                        let s = horiz[(yy - need_start) * ww + wx];
                        let w = k[(d + kr) as usize];
                        for c in 0..4 {
                            o[c] += s[c] * w;
                        }
                    }
                    *out = o;
                }
            });

        for ry in 0..strip_len {
            let y = cy0 + (strip_start + ry) as i32;
            let row_start = y as usize * l.width as usize * 4;
            l.pixels
                .row(y as usize, cx0 as usize..cx1 as usize, false, |col, span| {
                    let base = (col - cx0 as usize) * 4;
                    old_row[base..base + span.len()].copy_from_slice(span);
                });
            changed_runs.clear();
            let mut run_start: Option<usize> = None;
            for rx in 0..cw {
                let x = cx0 + rx as i32;
                if let Some(sel) = clip {
                    if !sel.contains_point(x as f64 + 0.5, y as f64 + 0.5) {
                        if let Some(s) = run_start.take() {
                            changed_runs.push((s, rx));
                        }
                        continue;
                    }
                }
                let old_px = &old_row[rx * 4..rx * 4 + 4];
                let blur_px = vert[ry * cw + rx];
                let a_f = if alpha_lock {
                    old_px[3] as f32
                } else {
                    blur_px[3]
                }
                .clamp(0.0, 255.0);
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
                if new_px != [old_px[0], old_px[1], old_px[2], old_px[3]] {
                    new_row[rx * 4..rx * 4 + 4].copy_from_slice(&new_px);
                    if run_start.is_none() {
                        run_start = Some(rx);
                    }
                } else if let Some(s) = run_start.take() {
                    changed_runs.push((s, rx));
                }
            }
            if let Some(s) = run_start.take() {
                changed_runs.push((s, cw));
            }
            for (a, b) in changed_runs.iter().copied() {
                let byte_start = row_start + (cx0 as usize + a) * 4;
                let byte_end = row_start + (cx0 as usize + b) * 4;
                let mut cursor = a * 4;
                l.pixels.edit(byte_start..byte_end, |_, span| {
                    span.copy_from_slice(&new_row[cursor..cursor + span.len()]);
                    cursor += span.len();
                });
                bounds = Some(match bounds {
                    None => (cx0 + a as i32, y, (b - a) as i32, 1),
                    Some((bx, by, bw, bh)) => {
                        let nx0 = bx.min(cx0 + a as i32);
                        let ny0 = by.min(y);
                        let nx1 = (bx + bw).max(cx0 + b as i32);
                        let ny1 = (by + bh).max(y + 1);
                        (nx0, ny0, nx1 - nx0, ny1 - ny0)
                    }
                });
            }
        }
        strip_start += strip_len;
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

    #[test]
    fn apply_filters_handle_negative_and_out_of_bounds_rects() {
        let mut l = solid_layer(8, 8, [255, 0, 0, 255]);
        let dirty = invert_colors(&mut l, Some(&Selection::Rect(-2, -2, 4, 4))).unwrap();
        assert_eq!(dirty, (0, 0, 2, 2));
        assert_eq!(l.pixel_premul(0, 0), [0, 255, 255, 255]);
        assert_eq!(l.pixel_premul(1, 1), [0, 255, 255, 255]);
        assert_eq!(l.pixel_premul(2, 2), [255, 0, 0, 255]);

        let mut l = solid_layer(8, 8, [255, 0, 0, 255]);
        let dirty = invert_colors(&mut l, Some(&Selection::Rect(6, 6, 10, 10))).unwrap();
        assert_eq!(dirty, (6, 6, 2, 2));
        assert_eq!(l.pixel_premul(7, 7), [0, 255, 255, 255]);
        assert_eq!(l.pixel_premul(5, 5), [255, 0, 0, 255]);

        let mut l = solid_layer(8, 8, [255, 0, 0, 255]);
        assert_eq!(invert_colors(&mut l, Some(&Selection::Rect(-10, -10, 5, 5))), None);
        assert_eq!(invert_colors(&mut l, Some(&Selection::Rect(100, 100, 5, 5))), None);
        assert_eq!(invert_colors(&mut l, Some(&Selection::Rect(2, 2, -1, 5))), None);
        assert_eq!(l.pixel_premul(0, 0), [255, 0, 0, 255]);
    }

    #[test]
    fn gaussian_blur_rect_clip_keeps_premul_invariant_and_outside_untouched() {
        let mut l = Layer::new(16, 16, "B");
        let i = l.idx(8, 8);
        l.pixels[i..i + 4].copy_from_slice(&[200, 0, 0, 200]);
        let dirty = gaussian_blur(&mut l, 2.0, Some(&Selection::Rect(4, 4, 8, 8))).unwrap();
        assert!(dirty.0 >= 4 && dirty.1 >= 4);
        assert!(dirty.0 + dirty.2 <= 12 && dirty.1 + dirty.3 <= 12);
        assert_eq!(l.pixel_premul(0, 0), [0, 0, 0, 0]);
        assert_eq!(l.pixel_premul(15, 15), [0, 0, 0, 0]);
        for y in 0..16u32 {
            for x in 0..16u32 {
                let p = l.pixel_premul(x, y);
                assert!(p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
            }
        }
        let center = l.pixel_premul(8, 8);
        assert!(center[3] > 0 && center[0] > 0);
        let neighbor = l.pixel_premul(7, 8);
        assert!(neighbor[3] > 0 && neighbor[0] <= neighbor[3]);
    }

    #[test]
    fn gaussian_blur_strips_match_across_strip_boundaries() {
        let mut l = Layer::new(96, 96, "B");
        for y in 47..50u32 {
            for x in 47..50u32 {
                let i = l.idx(x, y);
                l.pixels[i..i + 4].copy_from_slice(&[255, 0, 0, 255]);
            }
        }
        let dirty = gaussian_blur(&mut l, 10.0, None).unwrap();
        assert!(dirty.0 <= 48 && dirty.1 <= 48);
        assert!(dirty.0 + dirty.2 > 48 && dirty.1 + dirty.3 > 48);
        let above = l.pixel_premul(48, 40);
        let below = l.pixel_premul(48, 56);
        assert!(above[3] > 0);
        assert_eq!(above, below);
        for y in 0..96u32 {
            for x in 0..96u32 {
                let p = l.pixel_premul(x, y);
                assert!(p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
            }
        }
        let mut uniform = Layer::new(96, 96, "U");
        uniform.pixels.fill_color([255, 255, 255, 255]);
        assert_eq!(gaussian_blur(&mut uniform, 10.0, None), None);
    }
}
