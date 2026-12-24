use super::pixels::{compact_tile, LayerPixels, Tile, CLEAR, SIDE};
use super::Layer;
use crate::selection::{RegionMask, Selection};
use crate::tools::{union_dirty, DirtyRect};
use rayon::prelude::*;
use std::sync::Arc;

fn clip_bounds_dims(
    width: usize,
    height: usize,
    clip: Option<&Selection>,
) -> Option<(i32, i32, i32, i32, Option<&RegionMask>)> {
    let lw = width as i32;
    let lh = height as i32;
    let (mut x0, mut y0, mut x1, mut y1) = (0, 0, lw, lh);
    let mut region_mask = None;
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
            region_mask = Some(mask.as_ref());
        }
        None => {}
    }
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some((x0, y0, x1, y1, region_mask))
}

fn clip_bounds<'a>(
    layer: &Layer,
    clip: Option<&'a Selection>,
) -> Option<(i32, i32, i32, i32, Option<&'a RegionMask>)> {
    clip_bounds_dims(layer.width as usize, layer.height as usize, clip)
}

#[allow(clippy::too_many_arguments)]
fn apply_row_segment(
    band_tiles: &mut [Tile],
    layer_width: usize,
    y: usize,
    seg_x0: usize,
    seg_x1: usize,
    f: &(impl Fn([u8; 4]) -> [u8; 4] + Sync),
    scratch: &mut [[u8; 4]; SIDE],
    touched: &mut [bool],
    bounds: &mut Option<DirtyRect>,
) {
    let row_in_tile = (y % SIDE) * SIDE;
    let mut col = seg_x0;
    while col < seg_x1 {
        let tc = col / SIDE;
        let tile_x = tc * SIDE;
        let tile_w = (layer_width - tile_x).min(SIDE);
        let within = col - tile_x;
        let n = (SIDE - within).min(seg_x1 - col).min(tile_w - within);
        let start = (row_in_tile + within) * 4;
        let old_bytes = &band_tiles[tc][start..start + n * 4];
        let (chunks, _) = old_bytes.as_chunks::<4>();
        let mut first_changed: Option<usize> = None;
        let mut last_changed = 0usize;
        for (k, px) in chunks.iter().enumerate() {
            let old = *px;
            let next = f(old);
            scratch[k] = next;
            if next != old {
                if first_changed.is_none() {
                    first_changed = Some(k);
                }
                last_changed = k + 1;
            }
        }
        if let Some(first) = first_changed {
            let tile = Arc::make_mut(&mut band_tiles[tc]);
            tile[start..start + n * 4].copy_from_slice(scratch[..n].as_flattened());
            touched[tc] = true;
            *bounds = union_dirty(
                *bounds,
                Some((
                    (col + first) as i32,
                    y as i32,
                    (last_changed - first) as i32,
                    1,
                )),
            );
        }
        col += n;
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_band(
    band_tiles: &mut [Tile],
    band_tile_row: usize,
    layer_height: usize,
    layer_width: usize,
    y0: usize,
    y1: usize,
    x0: usize,
    x1: usize,
    region_mask: Option<&RegionMask>,
    f: &(impl Fn([u8; 4]) -> [u8; 4] + Sync),
    scratch: &mut [[u8; 4]; SIDE],
) -> Option<DirtyRect> {
    let mut bounds: Option<DirtyRect> = None;
    let mut touched = vec![false; band_tiles.len()];
    let y_start = y0.max(band_tile_row * SIDE);
    let y_end = y1.min((band_tile_row + 1) * SIDE);
    for y in y_start..y_end {
        if let Some(mask) = region_mask {
            for (a, b, _) in mask.spans(y, x0, x1) {
                apply_row_segment(
                    band_tiles,
                    layer_width,
                    y,
                    a,
                    b,
                    f,
                    scratch,
                    &mut touched,
                    &mut bounds,
                );
            }
        } else {
            apply_row_segment(
                band_tiles,
                layer_width,
                y,
                x0,
                x1,
                f,
                scratch,
                &mut touched,
                &mut bounds,
            );
        }
    }
    let band_y0 = band_tile_row * SIDE;
    let tile_h = layer_height.saturating_sub(band_y0).min(SIDE);
    for (tc, &was_touched) in touched.iter().enumerate() {
        if was_touched {
            let tile_w = layer_width.saturating_sub(tc * SIDE).min(SIDE);
            compact_tile(&mut band_tiles[tc], tile_w, tile_h);
        }
    }
    bounds
}

fn apply_pixel(
    layer: &mut Layer,
    clip: Option<&Selection>,
    f: impl Fn([u8; 4]) -> [u8; 4] + Sync,
) -> Option<DirtyRect> {
    let (x0, y0, x1, y1, region_mask) = clip_bounds(layer, clip)?;
    let layer_width = layer.width as usize;
    let layer_height = layer.height as usize;
    let cols = layer_width.div_ceil(SIDE);
    let x0 = x0 as usize;
    let x1 = x1 as usize;
    let y0 = y0 as usize;
    let y1 = y1 as usize;
    let tile_row_start = y0 / SIDE;
    let tile_row_end = (y1 - 1) / SIDE + 1;
    let band_count = tile_row_end - tile_row_start;
    let total_pixels = (x1 - x0) as u64 * (y1 - y0) as u64;
    let tiles = layer.pixels.tiles_mut_all();
    let band_tiles = &mut tiles[tile_row_start * cols..tile_row_end * cols];
    let mut bounds: Option<DirtyRect> = None;
    if band_count > 1 && total_pixels >= 32 * 1024 {
        let rects: Vec<Option<DirtyRect>> = band_tiles
            .par_chunks_mut(cols)
            .enumerate()
            .map(|(bi, band)| {
                let mut scratch = [[0u8; 4]; SIDE];
                apply_band(
                    band,
                    tile_row_start + bi,
                    layer_height,
                    layer_width,
                    y0,
                    y1,
                    x0,
                    x1,
                    region_mask,
                    &f,
                    &mut scratch,
                )
            })
            .collect();
        for rect in rects {
            bounds = union_dirty(bounds, rect);
        }
    } else {
        for (bi, band) in band_tiles.chunks_mut(cols).enumerate() {
            let mut scratch = [[0u8; 4]; SIDE];
            let rect = apply_band(
                band,
                tile_row_start + bi,
                layer_height,
                layer_width,
                y0,
                y1,
                x0,
                x1,
                region_mask,
                &f,
                &mut scratch,
            );
            bounds = union_dirty(bounds, rect);
        }
    }
    bounds
}

#[allow(clippy::too_many_arguments)]
fn apply_row_segment_from(
    src_tiles: &[Tile],
    dst_tiles: &mut [Tile],
    layer_width: usize,
    y: usize,
    seg_x0: usize,
    seg_x1: usize,
    f: &(impl Fn([u8; 4]) -> [u8; 4] + Sync),
    scratch: &mut [[u8; 4]; SIDE],
    changed: &mut [bool],
    clean: &mut [bool],
    bounds: &mut Option<DirtyRect>,
) {
    let row_in_tile = (y % SIDE) * SIDE;
    let mut col = seg_x0;
    while col < seg_x1 {
        let tc = col / SIDE;
        let tile_x = tc * SIDE;
        let tile_w = (layer_width - tile_x).min(SIDE);
        let within = col - tile_x;
        let n = (SIDE - within).min(seg_x1 - col).min(tile_w - within);
        let start = (row_in_tile + within) * 4;
        let old_bytes = &src_tiles[tc][start..start + n * 4];
        let (chunks, _) = old_bytes.as_chunks::<4>();
        let mut first_changed: Option<usize> = None;
        let mut last_changed = 0usize;
        for (k, px) in chunks.iter().enumerate() {
            let old = *px;
            let next = f(old);
            scratch[k] = next;
            if next != old {
                if first_changed.is_none() {
                    first_changed = Some(k);
                }
                last_changed = k + 1;
            }
        }
        if let Some(first) = first_changed {
            let tile = Arc::make_mut(&mut dst_tiles[tc]);
            tile[start..start + n * 4].copy_from_slice(scratch[..n].as_flattened());
            changed[tc] = true;
            *bounds = union_dirty(
                *bounds,
                Some((
                    (col + first) as i32,
                    y as i32,
                    (last_changed - first) as i32,
                    1,
                )),
            );
        } else if !clean[tc] {
            let tile = Arc::make_mut(&mut dst_tiles[tc]);
            tile[start..start + n * 4].copy_from_slice(old_bytes);
        }
        col += n;
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_band_from(
    src_tiles: &[Tile],
    dst_tiles: &mut [Tile],
    band_tile_row: usize,
    layer_width: usize,
    y0: usize,
    y1: usize,
    x0: usize,
    x1: usize,
    region_mask: Option<&RegionMask>,
    f: &(impl Fn([u8; 4]) -> [u8; 4] + Sync),
    scratch: &mut [[u8; 4]; SIDE],
) -> Option<DirtyRect> {
    let mut bounds: Option<DirtyRect> = None;
    let mut changed = vec![false; dst_tiles.len()];
    let mut clean: Vec<bool> = dst_tiles
        .iter()
        .zip(src_tiles.iter())
        .map(|(d, s)| Arc::ptr_eq(d, s))
        .collect();
    let y_start = y0.max(band_tile_row * SIDE);
    let y_end = y1.min((band_tile_row + 1) * SIDE);
    for y in y_start..y_end {
        if let Some(mask) = region_mask {
            for (a, b, _) in mask.spans(y, x0, x1) {
                apply_row_segment_from(
                    src_tiles,
                    dst_tiles,
                    layer_width,
                    y,
                    a,
                    b,
                    f,
                    scratch,
                    &mut changed,
                    &mut clean,
                    &mut bounds,
                );
            }
        } else {
            apply_row_segment_from(
                src_tiles,
                dst_tiles,
                layer_width,
                y,
                x0,
                x1,
                f,
                scratch,
                &mut changed,
                &mut clean,
                &mut bounds,
            );
        }
    }
    for (tc, &was_changed) in changed.iter().enumerate() {
        if !was_changed {
            dst_tiles[tc] = src_tiles[tc].clone();
        }
    }
    bounds
}

/// Apply a per-pixel filter reading from `src` and writing the complete result
/// into `dst` in place. `dst` is expected to already match `src` outside the
/// clip region; every pixel inside the clip region is overwritten, so repeated
/// preview ticks never leave stale values behind.
pub fn apply_from(
    src: &LayerPixels,
    dst: &mut LayerPixels,
    clip: Option<&Selection>,
    f: impl Fn([u8; 4]) -> [u8; 4] + Sync,
) -> Option<DirtyRect> {
    let Some((x0, y0, x1, y1, region_mask)) =
        clip_bounds_dims(src.width(), src.height(), clip)
    else {
        dst.share_tiles_from(src);
        return None;
    };
    let layer_width = src.width();
    let cols = layer_width.div_ceil(SIDE);
    let x0 = x0 as usize;
    let x1 = x1 as usize;
    let y0 = y0 as usize;
    let y1 = y1 as usize;
    let tile_row_start = y0 / SIDE;
    let tile_row_end = (y1 - 1) / SIDE + 1;
    let band_count = tile_row_end - tile_row_start;
    let total_pixels = (x1 - x0) as u64 * (y1 - y0) as u64;
    let src_tiles = src.tiles_all();
    let dst_tiles = dst.tiles_mut_all();
    let src_bands = &src_tiles[tile_row_start * cols..tile_row_end * cols];
    let dst_bands = &mut dst_tiles[tile_row_start * cols..tile_row_end * cols];
    let mut bounds: Option<DirtyRect> = None;
    if band_count > 1 && total_pixels >= 32 * 1024 {
        let rects: Vec<Option<DirtyRect>> = src_bands
            .par_chunks(cols)
            .zip(dst_bands.par_chunks_mut(cols))
            .enumerate()
            .map(|(bi, (src_band, dst_band))| {
                let mut scratch = [[0u8; 4]; SIDE];
                apply_band_from(
                    src_band,
                    dst_band,
                    tile_row_start + bi,
                    layer_width,
                    y0,
                    y1,
                    x0,
                    x1,
                    region_mask,
                    &f,
                    &mut scratch,
                )
            })
            .collect();
        for rect in rects {
            bounds = union_dirty(bounds, rect);
        }
    } else {
        for (bi, (src_band, dst_band)) in src_bands
            .chunks(cols)
            .zip(dst_bands.chunks_mut(cols))
            .enumerate()
        {
            let mut scratch = [[0u8; 4]; SIDE];
            let rect = apply_band_from(
                src_band,
                dst_band,
                tile_row_start + bi,
                layer_width,
                y0,
                y1,
                x0,
                x1,
                region_mask,
                &f,
                &mut scratch,
            );
            bounds = union_dirty(bounds, rect);
        }
    }
    bounds
}

fn copy_row_segment(
    src_tiles: &[Tile],
    dst_tiles: &mut [Tile],
    layer_width: usize,
    y: usize,
    seg_x0: usize,
    seg_x1: usize,
) {
    let row_in_tile = (y % SIDE) * SIDE;
    let mut col = seg_x0;
    while col < seg_x1 {
        let tc = col / SIDE;
        let tile_x = tc * SIDE;
        let tile_w = (layer_width - tile_x).min(SIDE);
        let within = col - tile_x;
        let n = (SIDE - within).min(seg_x1 - col).min(tile_w - within);
        let start = (row_in_tile + within) * 4;
        if !Arc::ptr_eq(&dst_tiles[tc], &src_tiles[tc]) {
            let tile = Arc::make_mut(&mut dst_tiles[tc]);
            tile[start..start + n * 4].copy_from_slice(&src_tiles[tc][start..start + n * 4]);
        }
        col += n;
    }
}

/// Restore `dst` to `src` inside the clip region (identity filter result).
fn restore_from(
    src: &LayerPixels,
    dst: &mut LayerPixels,
    clip: Option<&Selection>,
) -> Option<DirtyRect> {
    let Some((x0, y0, x1, y1, region_mask)) =
        clip_bounds_dims(src.width(), src.height(), clip)
    else {
        dst.share_tiles_from(src);
        return None;
    };
    let layer_width = src.width();
    let cols = layer_width.div_ceil(SIDE);
    let x0 = x0 as usize;
    let x1 = x1 as usize;
    let y0 = y0 as usize;
    let y1 = y1 as usize;
    let tile_row_start = y0 / SIDE;
    let tile_row_end = (y1 - 1) / SIDE + 1;
    let src_tiles = src.tiles_all();
    let dst_tiles = dst.tiles_mut_all();
    for band_row in tile_row_start..tile_row_end {
        let band_start = band_row * cols;
        let band_end = band_start + cols;
        let src_band = &src_tiles[band_start..band_end];
        let dst_band = &mut dst_tiles[band_start..band_end];
        let y_start = y0.max(band_row * SIDE);
        let y_end = y1.min((band_row + 1) * SIDE);
        for y in y_start..y_end {
            if let Some(mask) = region_mask {
                for (a, b, _) in mask.spans(y, x0, x1) {
                    copy_row_segment(src_band, dst_band, layer_width, y, a, b);
                }
            } else {
                copy_row_segment(src_band, dst_band, layer_width, y, x0, x1);
            }
        }
    }
    None
}

fn straight_px(
    px: [u8; 4],
    f: &impl Fn(f32, f32, f32) -> (f32, f32, f32),
) -> [u8; 4] {
    let a = px[3];
    if a == 0 {
        return px;
    }
    let af = a as f32;
    let (r, g, b) = f(
        px[0] as f32 * 255.0 / af,
        px[1] as f32 * 255.0 / af,
        px[2] as f32 * 255.0 / af,
    );
    [
        (r.clamp(0.0, 255.0) * af / 255.0)
            .round()
            .clamp(0.0, af) as u8,
        (g.clamp(0.0, 255.0) * af / 255.0)
            .round()
            .clamp(0.0, af) as u8,
        (b.clamp(0.0, 255.0) * af / 255.0)
            .round()
            .clamp(0.0, af) as u8,
        a,
    ]
}



fn invert_px(px: [u8; 4]) -> [u8; 4] {
    let a = px[3];
    if a == 0 {
        return px;
    }
    [
        a.saturating_sub(px[0]),
        a.saturating_sub(px[1]),
        a.saturating_sub(px[2]),
        a,
    ]
}

fn desaturate_px(px: [u8; 4]) -> [u8; 4] {
    straight_px(px, &|r, g, b| {
        let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        (y, y, y)
    })
}

fn brightness_contrast_px(px: [u8; 4], k: f32, d: f32) -> [u8; 4] {
    straight_px(px, &|r, g, b| {
        let q = |v: f32| ((v - 127.5) * k + 127.5 + d).clamp(0.0, 255.0);
        (q(r), q(g), q(b))
    })
}

fn brightness_contrast_lut(k: f32, d: f32) -> Vec<u8> {
    let mut lut = vec![0u8; 256 * 256];
    for a in 1..=255usize {
        let af = a as f32;
        let row = &mut lut[a * 256..a * 256 + 256];
        for (px, out) in row.iter_mut().enumerate() {
            let v = px as f32 * 255.0 / af;
            let q = ((v - 127.5) * k + 127.5 + d).clamp(0.0, 255.0);
            *out = (q.clamp(0.0, 255.0) * af / 255.0)
                .round()
                .clamp(0.0, af) as u8;
        }
    }
    lut
}

fn brightness_contrast_lut_px(px: [u8; 4], lut: &[u8]) -> [u8; 4] {
    let a = px[3];
    if a == 0 {
        return px;
    }
    let row = &lut[a as usize * 256..a as usize * 256 + 256];
    [
        row[px[0] as usize],
        row[px[1] as usize],
        row[px[2] as usize],
        a,
    ]
}

fn hsl_px(px: [u8; 4], hue_shift: f32, sat_shift: f32, light_shift: f32) -> [u8; 4] {
    straight_px(px, &|r, g, b| {
        let (mut h, s, mut v) = rgb_to_hsl(r / 255.0, g / 255.0, b / 255.0);
        let x = h + hue_shift;
        h = x - x.floor();
        let s = (s + sat_shift).clamp(0.0, 1.0);
        v = (v + light_shift).clamp(0.0, 1.0);
        let q = hsl_to_rgb(h, s, v);
        (q.0 * 255.0, q.1 * 255.0, q.2 * 255.0)
    })
}

pub fn invert_colors(l: &mut Layer, c: Option<&Selection>) -> Option<DirtyRect> {
    apply_pixel(l, c, invert_px)
}

#[allow(dead_code)]
pub fn invert_colors_from(
    src: &LayerPixels,
    dst: &mut LayerPixels,
    clip: Option<&Selection>,
) -> Option<DirtyRect> {
    apply_from(src, dst, clip, invert_px)
}

pub fn desaturate(l: &mut Layer, c: Option<&Selection>) -> Option<DirtyRect> {
    apply_pixel(l, c, desaturate_px)
}

#[allow(dead_code)]
pub fn desaturate_from(
    src: &LayerPixels,
    dst: &mut LayerPixels,
    clip: Option<&Selection>,
) -> Option<DirtyRect> {
    apply_from(src, dst, clip, desaturate_px)
}

#[allow(dead_code)]
pub fn adjust_brightness_contrast(
    l: &mut Layer,
    brightness: f32,
    contrast: f32,
    c: Option<&Selection>,
) -> Option<DirtyRect> {
    let brightness = brightness.clamp(-100.0, 100.0);
    let contrast = contrast.clamp(-100.0, 100.0);
    if brightness == 0.0 && contrast == 0.0 {
        return None;
    }
    let k = (contrast + 100.0).powi(2) / 10000.0;
    let d = brightness * 2.55;
    let (x0, y0, x1, y1, _) = clip_bounds(l, c)?;
    let area = (x1 - x0) as u64 * (y1 - y0) as u64;
    if area >= 64 * 1024 {
        let lut = brightness_contrast_lut(k, d);
        apply_pixel(l, c, move |px| brightness_contrast_lut_px(px, &lut))
    } else {
        apply_pixel(l, c, move |px| brightness_contrast_px(px, k, d))
    }
}

pub fn adjust_brightness_contrast_from(
    src: &LayerPixels,
    dst: &mut LayerPixels,
    brightness: f32,
    contrast: f32,
    clip: Option<&Selection>,
) -> Option<DirtyRect> {
    let brightness = brightness.clamp(-100.0, 100.0);
    let contrast = contrast.clamp(-100.0, 100.0);
    if brightness == 0.0 && contrast == 0.0 {
        return restore_from(src, dst, clip);
    }
    let k = (contrast + 100.0).powi(2) / 10000.0;
    let d = brightness * 2.55;
    let Some((x0, y0, x1, y1, _)) = clip_bounds_dims(src.width(), src.height(), clip) else {
        dst.share_tiles_from(src);
        return None;
    };
    let area = (x1 - x0) as u64 * (y1 - y0) as u64;
    if area >= 64 * 1024 {
        let lut = brightness_contrast_lut(k, d);
        apply_from(src, dst, clip, move |px| brightness_contrast_lut_px(px, &lut))
    } else {
        apply_from(src, dst, clip, move |px| brightness_contrast_px(px, k, d))
    }
}

#[allow(dead_code)]
pub fn adjust_hsl(
    l: &mut Layer,
    hue_deg: f32,
    sat_delta: f32,
    light_delta: f32,
    c: Option<&Selection>,
) -> Option<DirtyRect> {
    if hue_deg == 0.0 && sat_delta == 0.0 && light_delta == 0.0 {
        return None;
    }
    let hue_shift = hue_deg / 360.0;
    let sat_shift = sat_delta / 100.0;
    let light_shift = light_delta / 100.0;
    apply_pixel(l, c, move |px| {
        hsl_px(px, hue_shift, sat_shift, light_shift)
    })
}

pub fn adjust_hsl_from(
    src: &LayerPixels,
    dst: &mut LayerPixels,
    hue_deg: f32,
    sat_delta: f32,
    light_delta: f32,
    clip: Option<&Selection>,
) -> Option<DirtyRect> {
    if hue_deg == 0.0 && sat_delta == 0.0 && light_delta == 0.0 {
        return restore_from(src, dst, clip);
    }
    let hue_shift = hue_deg / 360.0;
    let sat_shift = sat_delta / 100.0;
    let light_shift = light_delta / 100.0;
    apply_from(src, dst, clip, move |px| {
        hsl_px(px, hue_shift, sat_shift, light_shift)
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
        let t = (g - b) / d;
        (if t < 0.0 { t + 6.0 } else { t }) / 6.0
    } else if hi == g {
        ((b - r) / d + 2.0) / 6.0
    } else {
        ((r - g) / d + 4.0) / 6.0
    };
    (h, s, l)
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (f32, f32, f32) {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let h6 = h * 6.0;
    let wrapped = h6 - 2.0 * (h6 * 0.5).floor();
    let x = c * (1.0 - (wrapped - 1.0).abs());
    let m = l - c / 2.0;
    let (r, g, b) = match h6 as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (r + m, g + m, b + m)
}

const EXACT_BLUR_MAX_RADIUS: f32 = 10.0;

fn window_has_nonzero_alpha(
    pixels: &LayerPixels,
    wx0: usize,
    wy0: usize,
    wx1: usize,
    wy1: usize,
) -> bool {
    if wx1 <= wx0 || wy1 <= wy0 {
        return false;
    }
    let cols = pixels.width().div_ceil(SIDE);
    let tx0 = wx0 / SIDE;
    let tx1 = (wx1 - 1) / SIDE;
    let ty0 = wy0 / SIDE;
    let ty1 = (wy1 - 1) / SIDE;
    for ty in ty0..=ty1 {
        let tile_y = ty * SIDE;
        let y_start = wy0.max(tile_y) - tile_y;
        let y_end = wy1.min(tile_y + SIDE) - tile_y;
        for tx in tx0..=tx1 {
            let idx = ty * cols + tx;
            if pixels.is_clear(idx) {
                continue;
            }
            if pixels.is_white(idx) {
                return true;
            }
            let tile = pixels.tile(idx);
            let tile_x = tx * SIDE;
            let x_start = wx0.max(tile_x) - tile_x;
            let x_end = wx1.min(tile_x + SIDE) - tile_x;
            for row in y_start..y_end {
                let base = (row * SIDE + x_start) * 4;
                let slice = &tile[base..base + (x_end - x_start) * 4];
                if slice.as_chunks::<4>().0.iter().any(|px| px[3] != 0) {
                    return true;
                }
            }
        }
    }
    false
}

#[inline(always)]
fn load_window_row(
    pixels: &LayerPixels,
    wy: usize,
    wx0: usize,
    wx1: usize,
    src_row: &mut [[f32; 4]],
) {
    let ww = wx1 - wx0;
    let mut filled = 0usize;
    pixels.row(wy, wx0..wx1, true, |col, span| {
        let base = col - wx0;
        if base > filled {
            src_row[filled..base].fill([0.0f32; 4]);
        }
        let (chunks, _) = span.as_chunks::<4>();
        for (dst_px, px) in src_row[base..base + chunks.len()].iter_mut().zip(chunks) {
            *dst_px = [px[0] as f32, px[1] as f32, px[2] as f32, px[3] as f32];
        }
        filled = base + chunks.len();
    });
    if filled < ww {
        src_row[filled..ww].fill([0.0f32; 4]);
    }
}

fn convolve_row(src_row: &[[f32; 4]], out_row: &mut [[f32; 4]], k: &[f32], kr_u: usize, kr: i32) {
    let ww = src_row.len();
    debug_assert_eq!(out_row.len(), ww);
    debug_assert_eq!(k.len(), (2 * kr + 1) as usize);
    let left_end = kr_u.min(ww);
    let right_start = left_end.max(ww.saturating_sub(kr_u));
    let clamp_edge = |rx: usize| -> [f32; 4] {
        let mut o = [0.0f32; 4];
        for d in -kr..=kr {
            let xx = (rx as i32 + d).clamp(0, ww as i32 - 1) as usize;
            let s = src_row[xx];
            let w = k[(d + kr) as usize];
            for c in 0..4 {
                o[c] += s[c] * w;
            }
        }
        o
    };
    for (rx, out) in out_row.iter_mut().enumerate().take(left_end) {
        *out = clamp_edge(rx);
    }
    let mut rx = kr_u;
    while rx + 4 <= right_start {
        let mut o0 = [0.0f32; 4];
        let mut o1 = [0.0f32; 4];
        let mut o2 = [0.0f32; 4];
        let mut o3 = [0.0f32; 4];
        let base = rx - kr_u;
        let window = &src_row[base..base + k.len() + 3];
        for (t, &w) in k.iter().enumerate() {
            let s0 = window[t];
            let s1 = window[t + 1];
            let s2 = window[t + 2];
            let s3 = window[t + 3];
            for c in 0..4 {
                o0[c] += s0[c] * w;
                o1[c] += s1[c] * w;
                o2[c] += s2[c] * w;
                o3[c] += s3[c] * w;
            }
        }
        out_row[rx] = o0;
        out_row[rx + 1] = o1;
        out_row[rx + 2] = o2;
        out_row[rx + 3] = o3;
        rx += 4;
    }
    while rx < right_start {
        let window = &src_row[rx - kr_u..=rx + kr_u];
        let mut o = [0.0f32; 4];
        for (&s, &w) in window.iter().zip(k.iter()) {
            for c in 0..4 {
                o[c] += s[c] * w;
            }
        }
        out_row[rx] = o;
        rx += 1;
    }
    for (rx, out) in out_row.iter_mut().enumerate().skip(right_start) {
        *out = clamp_edge(rx);
    }
}

#[inline(always)]
fn blur_px_to_u8(old: [u8; 4], blur_px: [f32; 4], alpha_lock: bool) -> [u8; 4] {
    if !alpha_lock {
        let a_f = blur_px[3].clamp(0.0, 255.0);
        let a_u8 = a_f.round() as u8;
        if a_u8 == 0 {
            return [0, 0, 0, 0];
        }
        let max_c = a_u8 as f32;
        [
            blur_px[0].round().clamp(0.0, max_c) as u8,
            blur_px[1].round().clamp(0.0, max_c) as u8,
            blur_px[2].round().clamp(0.0, max_c) as u8,
            a_u8,
        ]
    } else {
        let a_u8 = old[3];
        if a_u8 == 0 {
            return [0, 0, 0, 0];
        }
        let a_f = a_u8 as f32;
        let scale = if blur_px[3] > 0.0 {
            a_f / blur_px[3]
        } else {
            0.0
        };
        [
            (blur_px[0] * scale).round().clamp(0.0, a_f) as u8,
            (blur_px[1] * scale).round().clamp(0.0, a_f) as u8,
            (blur_px[2] * scale).round().clamp(0.0, a_f) as u8,
            a_u8,
        ]
    }
}

#[allow(clippy::too_many_arguments)]
fn write_blur_segment_in_place(
    band_tiles: &mut [Tile],
    layer_width: usize,
    y: usize,
    seg_x0: usize,
    seg_x1: usize,
    cx0: usize,
    blur_row: &[[f32; 4]],
    alpha_lock: bool,
    scratch: &mut [[u8; 4]; SIDE],
    touched: &mut [bool],
    bounds: &mut Option<DirtyRect>,
) {
    let row_in_tile = (y % SIDE) * SIDE;
    let mut col = seg_x0;
    while col < seg_x1 {
        let tc = col / SIDE;
        let tile_x = tc * SIDE;
        let tile_w = (layer_width - tile_x).min(SIDE);
        let within = col - tile_x;
        let n = (SIDE - within).min(seg_x1 - col).min(tile_w - within);
        let start = (row_in_tile + within) * 4;
        let old_bytes = &band_tiles[tc][start..start + n * 4];
        let (old_chunks, _) = old_bytes.as_chunks::<4>();
        let blur_slice = &blur_row[col - cx0..col - cx0 + n];
        let mut first_changed: Option<usize> = None;
        let mut last_changed = 0usize;
        for (k, (&old, &blur_px)) in old_chunks.iter().zip(blur_slice.iter()).enumerate() {
            let next = blur_px_to_u8(old, blur_px, alpha_lock);
            scratch[k] = next;
            if next != old {
                if first_changed.is_none() {
                    first_changed = Some(k);
                }
                last_changed = k + 1;
            }
        }
        if let Some(first) = first_changed {
            let tile = Arc::make_mut(&mut band_tiles[tc]);
            tile[start..start + n * 4].copy_from_slice(scratch[..n].as_flattened());
            touched[tc] = true;
            *bounds = union_dirty(
                *bounds,
                Some((
                    (col + first) as i32,
                    y as i32,
                    (last_changed - first) as i32,
                    1,
                )),
            );
        }
        col += n;
    }
}

#[allow(clippy::too_many_arguments)]
fn write_blur_segment_from(
    src_tiles: &[Tile],
    dst_tiles: &mut [Tile],
    layer_width: usize,
    y: usize,
    seg_x0: usize,
    seg_x1: usize,
    cx0: usize,
    blur_row: &[[f32; 4]],
    alpha_lock: bool,
    scratch: &mut [[u8; 4]; SIDE],
    changed: &mut [bool],
    clean: &[bool],
    bounds: &mut Option<DirtyRect>,
) {
    let row_in_tile = (y % SIDE) * SIDE;
    let mut col = seg_x0;
    while col < seg_x1 {
        let tc = col / SIDE;
        let tile_x = tc * SIDE;
        let tile_w = (layer_width - tile_x).min(SIDE);
        let within = col - tile_x;
        let n = (SIDE - within).min(seg_x1 - col).min(tile_w - within);
        let start = (row_in_tile + within) * 4;
        let old_bytes = &src_tiles[tc][start..start + n * 4];
        let (old_chunks, _) = old_bytes.as_chunks::<4>();
        let blur_slice = &blur_row[col - cx0..col - cx0 + n];
        let mut first_changed: Option<usize> = None;
        let mut last_changed = 0usize;
        for (k, (&old, &blur_px)) in old_chunks.iter().zip(blur_slice.iter()).enumerate() {
            let next = blur_px_to_u8(old, blur_px, alpha_lock);
            scratch[k] = next;
            if next != old {
                if first_changed.is_none() {
                    first_changed = Some(k);
                }
                last_changed = k + 1;
            }
        }
        if let Some(first) = first_changed {
            let tile = Arc::make_mut(&mut dst_tiles[tc]);
            tile[start..start + n * 4].copy_from_slice(scratch[..n].as_flattened());
            changed[tc] = true;
            *bounds = union_dirty(
                *bounds,
                Some((
                    (col + first) as i32,
                    y as i32,
                    (last_changed - first) as i32,
                    1,
                )),
            );
        } else if !clean[tc] {
            let tile = Arc::make_mut(&mut dst_tiles[tc]);
            tile[start..start + n * 4].copy_from_slice(old_bytes);
        }
        col += n;
    }
}

/// Parameters `(r, alpha, norm)` for one pass of a 3-pass symmetric extended box
/// filter whose combined variance equals `sigma^2` exactly and varies smoothly
/// with `sigma`.
fn extended_box_params(sigma: f32) -> (usize, f64, f64) {
    let s = sigma as f64;
    let s2 = s * s;
    let v = s2 / 3.0;
    let mut r = (((1.0 + 4.0 * s2).sqrt() - 1.0) * 0.5).floor().max(0.0) as usize;
    while ((r + 1) * (r + 2)) as f64 <= s2 {
        r += 1;
    }
    while r > 0 && (r * (r + 1)) as f64 > s2 {
        r -= 1;
    }
    let rf = r as f64;
    let num = (2.0 * rf + 1.0) * (v - rf * (rf + 1.0) / 3.0);
    let den = 2.0 * ((rf + 1.0) * (rf + 1.0) - v);
    let alpha = if den > 0.0 {
        (num / den).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let norm = 1.0 / (2.0 * rf + 1.0 + 2.0 * alpha);
    (r, alpha, norm)
}

/// One O(N) 1D pass of a symmetric extended box filter with clamp-to-edge
/// boundary conditions and drift-free `f64` running accumulation.
fn extended_box_1d(src: &[[f32; 4]], dst: &mut [[f32; 4]], r: usize, alpha: f64, norm: f64) {
    let n = src.len();
    debug_assert_eq!(dst.len(), n);
    if n == 0 {
        return;
    }
    if n == 1 {
        dst[0] = src[0];
        return;
    }
    let last = n - 1;
    let rf = r as f64;
    let s0 = src[0];
    let mut acc = [
        s0[0] as f64 * (rf + 1.0),
        s0[1] as f64 * (rf + 1.0),
        s0[2] as f64 * (rf + 1.0),
        s0[3] as f64 * (rf + 1.0),
    ];
    let right_in = r.min(last);
    for &p in &src[1..=right_in] {
        acc[0] += p[0] as f64;
        acc[1] += p[1] as f64;
        acc[2] += p[2] as f64;
        acc[3] += p[3] as f64;
    }
    if r > last {
        let extra = (r - last) as f64;
        let sl = src[last];
        acc[0] += sl[0] as f64 * extra;
        acc[1] += sl[1] as f64 * extra;
        acc[2] += sl[2] as f64 * extra;
        acc[3] += sl[3] as f64 * extra;
    }

    let fast_start = (r + 1).min(n);
    let fast_end = n.saturating_sub(r + 1).max(fast_start);

    for (i, out) in dst.iter_mut().enumerate().take(fast_start) {
        let ro = src[(i + r + 1).min(last)];
        *out = [
            ((acc[0] + alpha * (s0[0] as f64 + ro[0] as f64)) * norm) as f32,
            ((acc[1] + alpha * (s0[1] as f64 + ro[1] as f64)) * norm) as f32,
            ((acc[2] + alpha * (s0[2] as f64 + ro[2] as f64)) * norm) as f32,
            ((acc[3] + alpha * (s0[3] as f64 + ro[3] as f64)) * norm) as f32,
        ];
        acc[0] += ro[0] as f64 - s0[0] as f64;
        acc[1] += ro[1] as f64 - s0[1] as f64;
        acc[2] += ro[2] as f64 - s0[2] as f64;
        acc[3] += ro[3] as f64 - s0[3] as f64;
    }

    let fast_len = fast_end - fast_start;
    if fast_len > 0 {
        let left_s = &src[fast_start - r - 1..fast_end - r - 1];
        let sub_s = &src[fast_start - r..fast_end - r];
        let right_s = &src[fast_start + r + 1..fast_end + r + 1];
        let out_s = &mut dst[fast_start..fast_end];
        for k in 0..fast_len {
            let lo = left_s[k];
            let ro = right_s[k];
            let sb = sub_s[k];
            out_s[k] = [
                ((acc[0] + alpha * (lo[0] as f64 + ro[0] as f64)) * norm) as f32,
                ((acc[1] + alpha * (lo[1] as f64 + ro[1] as f64)) * norm) as f32,
                ((acc[2] + alpha * (lo[2] as f64 + ro[2] as f64)) * norm) as f32,
                ((acc[3] + alpha * (lo[3] as f64 + ro[3] as f64)) * norm) as f32,
            ];
            acc[0] += ro[0] as f64 - sb[0] as f64;
            acc[1] += ro[1] as f64 - sb[1] as f64;
            acc[2] += ro[2] as f64 - sb[2] as f64;
            acc[3] += ro[3] as f64 - sb[3] as f64;
        }
    }

    let sl = src[last];
    for (i, out) in dst.iter_mut().enumerate().skip(fast_end) {
        let lo = src[i.saturating_sub(r + 1)];
        let sb = src[i.saturating_sub(r)];
        *out = [
            ((acc[0] + alpha * (lo[0] as f64 + sl[0] as f64)) * norm) as f32,
            ((acc[1] + alpha * (lo[1] as f64 + sl[1] as f64)) * norm) as f32,
            ((acc[2] + alpha * (lo[2] as f64 + sl[2] as f64)) * norm) as f32,
            ((acc[3] + alpha * (lo[3] as f64 + sl[3] as f64)) * norm) as f32,
        ];
        acc[0] += sl[0] as f64 - sb[0] as f64;
        acc[1] += sl[1] as f64 - sb[1] as f64;
        acc[2] += sl[2] as f64 - sb[2] as f64;
        acc[3] += sl[3] as f64 - sb[3] as f64;
    }
}

const BOX_VERT_COLS: usize = 16;

/// One vertical extended box pass across `bw <= BOX_VERT_COLS` contiguous columns
/// simultaneously, keeping accumulators in L1 cache and memory access streaming.
#[allow(clippy::too_many_arguments)]
fn extended_box_vertical_strip(
    src: &[[f32; 4]],
    src_stride: usize,
    src_x0: usize,
    dst: &mut [[f32; 4]],
    wh: usize,
    bw: usize,
    r: usize,
    alpha: f64,
    norm: f64,
) {
    debug_assert!(bw <= BOX_VERT_COLS);
    debug_assert_eq!(dst.len(), wh * bw);
    if wh == 0 || bw == 0 {
        return;
    }
    if wh == 1 {
        dst[..bw].copy_from_slice(&src[src_x0..src_x0 + bw]);
        return;
    }
    let last = wh - 1;
    let rf = r as f64;
    let mut acc = [[0.0f64; 4]; BOX_VERT_COLS];
    let first_row = &src[src_x0..src_x0 + bw];
    for c in 0..bw {
        let s0 = first_row[c];
        acc[c] = [
            s0[0] as f64 * (rf + 1.0),
            s0[1] as f64 * (rf + 1.0),
            s0[2] as f64 * (rf + 1.0),
            s0[3] as f64 * (rf + 1.0),
        ];
    }
    let right_in = r.min(last);
    for d in 1..=right_in {
        let row = &src[d * src_stride + src_x0..d * src_stride + src_x0 + bw];
        for c in 0..bw {
            let p = row[c];
            acc[c][0] += p[0] as f64;
            acc[c][1] += p[1] as f64;
            acc[c][2] += p[2] as f64;
            acc[c][3] += p[3] as f64;
        }
    }
    if r > last {
        let extra = (r - last) as f64;
        let last_row = &src[last * src_stride + src_x0..last * src_stride + src_x0 + bw];
        for c in 0..bw {
            let sl = last_row[c];
            acc[c][0] += sl[0] as f64 * extra;
            acc[c][1] += sl[1] as f64 * extra;
            acc[c][2] += sl[2] as f64 * extra;
            acc[c][3] += sl[3] as f64 * extra;
        }
    }

    let last_row = &src[last * src_stride + src_x0..last * src_stride + src_x0 + bw];
    let fast_start = (r + 1).min(wh);
    let fast_end = wh.saturating_sub(r + 1).max(fast_start);

    for y in 0..fast_start {
        let ry = (y + r + 1).min(last);
        let right_row = &src[ry * src_stride + src_x0..ry * src_stride + src_x0 + bw];
        let out_row = &mut dst[y * bw..(y + 1) * bw];
        for c in 0..bw {
            let s0 = first_row[c];
            let ro = right_row[c];
            let a = &mut acc[c];
            out_row[c] = [
                ((a[0] + alpha * (s0[0] as f64 + ro[0] as f64)) * norm) as f32,
                ((a[1] + alpha * (s0[1] as f64 + ro[1] as f64)) * norm) as f32,
                ((a[2] + alpha * (s0[2] as f64 + ro[2] as f64)) * norm) as f32,
                ((a[3] + alpha * (s0[3] as f64 + ro[3] as f64)) * norm) as f32,
            ];
            a[0] += ro[0] as f64 - s0[0] as f64;
            a[1] += ro[1] as f64 - s0[1] as f64;
            a[2] += ro[2] as f64 - s0[2] as f64;
            a[3] += ro[3] as f64 - s0[3] as f64;
        }
    }

    for y in fast_start..fast_end {
        let left_row = &src[(y - r - 1) * src_stride + src_x0..(y - r - 1) * src_stride + src_x0 + bw];
        let sub_row = &src[(y - r) * src_stride + src_x0..(y - r) * src_stride + src_x0 + bw];
        let right_row = &src[(y + r + 1) * src_stride + src_x0..(y + r + 1) * src_stride + src_x0 + bw];
        let out_row = &mut dst[y * bw..(y + 1) * bw];
        for c in 0..bw {
            let lo = left_row[c];
            let sb = sub_row[c];
            let ro = right_row[c];
            let a = &mut acc[c];
            out_row[c] = [
                ((a[0] + alpha * (lo[0] as f64 + ro[0] as f64)) * norm) as f32,
                ((a[1] + alpha * (lo[1] as f64 + ro[1] as f64)) * norm) as f32,
                ((a[2] + alpha * (lo[2] as f64 + ro[2] as f64)) * norm) as f32,
                ((a[3] + alpha * (lo[3] as f64 + ro[3] as f64)) * norm) as f32,
            ];
            a[0] += ro[0] as f64 - sb[0] as f64;
            a[1] += ro[1] as f64 - sb[1] as f64;
            a[2] += ro[2] as f64 - sb[2] as f64;
            a[3] += ro[3] as f64 - sb[3] as f64;
        }
    }

    for y in fast_end..wh {
        let ly = y.saturating_sub(r + 1);
        let sy = y.saturating_sub(r);
        let left_row = &src[ly * src_stride + src_x0..ly * src_stride + src_x0 + bw];
        let sub_row = &src[sy * src_stride + src_x0..sy * src_stride + src_x0 + bw];
        let out_row = &mut dst[y * bw..(y + 1) * bw];
        for c in 0..bw {
            let lo = left_row[c];
            let sb = sub_row[c];
            let sl = last_row[c];
            let a = &mut acc[c];
            out_row[c] = [
                ((a[0] + alpha * (lo[0] as f64 + sl[0] as f64)) * norm) as f32,
                ((a[1] + alpha * (lo[1] as f64 + sl[1] as f64)) * norm) as f32,
                ((a[2] + alpha * (lo[2] as f64 + sl[2] as f64)) * norm) as f32,
                ((a[3] + alpha * (lo[3] as f64 + sl[3] as f64)) * norm) as f32,
            ];
            a[0] += sl[0] as f64 - sb[0] as f64;
            a[1] += sl[1] as f64 - sb[1] as f64;
            a[2] += sl[2] as f64 - sb[2] as f64;
            a[3] += sl[3] as f64 - sb[3] as f64;
        }
    }
}

/// Fast O(W*H) 3-pass extended box blur used for large radii (`radius > 10.0`).
/// When `src_opt` is `None`, reads and updates `dst` in place (compacting touched tiles);
/// when `Some(src)`, reads from `src` and writes into `dst` (preserving unique tiles in place).
#[allow(clippy::too_many_arguments)]
fn gaussian_blur_box3(
    src_opt: Option<&LayerPixels>,
    dst: &mut LayerPixels,
    alpha_lock: bool,
    radius: f32,
    cx0: i32,
    cy0: i32,
    cx1: i32,
    cy1: i32,
    region_mask: Option<&RegionMask>,
) -> Option<DirtyRect> {
    let lw = dst.width() as i32;
    let lh = dst.height() as i32;
    let sigma = (radius / 2.0).max(0.1);
    let (r, alpha, norm) = extended_box_params(sigma);
    let halo = (3 * (r + 1)).min(lw.max(lh) as usize) as i32;
    let wx0 = (cx0 - halo).max(0) as usize;
    let wy0 = (cy0 - halo).max(0) as usize;
    let wx1 = (cx1 + halo).min(lw) as usize;
    let wy1 = (cy1 + halo).min(lh) as usize;
    let ww = wx1 - wx0;
    let wh = wy1 - wy0;

    let read_src = src_opt.unwrap_or(dst);
    if !window_has_nonzero_alpha(read_src, wx0, wy0, wx1, wy1) {
        return None;
    }

    let cx0_u = cx0 as usize;
    let cy0_u = cy0 as usize;
    let cx1_u = cx1 as usize;
    let cy1_u = cy1 as usize;
    let ox0 = cx0_u - wx0;
    let oy0 = cy0_u - wy0;
    let cw = cx1_u - cx0_u;

    // Step 1: 3 horizontal extended-box passes per window row, keeping only the
    // `cw` clip columns needed for the vertical passes.
    let mut horiz = vec![[0.0f32; 4]; wh * cw];
    horiz.par_chunks_mut(cw).enumerate().for_each_init(
        || (vec![[0.0f32; 4]; ww], vec![[0.0f32; 4]; ww]),
        |(buf_a, buf_b), (row_idx, out_row)| {
            load_window_row(read_src, wy0 + row_idx, wx0, wx1, buf_a);
            extended_box_1d(buf_a, buf_b, r, alpha, norm);
            extended_box_1d(buf_b, buf_a, r, alpha, norm);
            extended_box_1d(buf_a, buf_b, r, alpha, norm);
            out_row.copy_from_slice(&buf_b[ox0..ox0 + cw]);
        },
    );

    // Step 2: Move affected tile columns into column-major order so every tile
    // column can run its 3 vertical passes and write back in parallel while
    // mutating unique `Arc` tiles in place.
    let layer_width = dst.width();
    let layer_height = dst.height();
    let cols = layer_width.div_ceil(SIDE);
    let tx0 = cx0_u / SIDE;
    let tx1 = (cx1_u - 1) / SIDE;
    let ty0 = cy0_u / SIDE;
    let ty1 = (cy1_u - 1) / SIDE;
    let tile_cols = tx1 - tx0 + 1;
    let tile_rows = ty1 - ty0 + 1;

    let mut col_dst: Vec<Tile> = Vec::with_capacity(tile_cols * tile_rows);
    {
        let dst_tiles = dst.tiles_mut_all();
        for tx in tx0..=tx1 {
            for ty in ty0..=ty1 {
                col_dst.push(std::mem::replace(
                    &mut dst_tiles[ty * cols + tx],
                    CLEAR.clone(),
                ));
            }
        }
    }

    let src_tiles_opt = src_opt.map(|s| s.tiles_all());
    let col_bounds: Vec<Option<DirtyRect>> = col_dst
        .par_chunks_mut(tile_rows)
        .enumerate()
        .map_init(
            || {
                (
                    vec![[0.0f32; 4]; wh * BOX_VERT_COLS],
                    vec![[0.0f32; 4]; wh * BOX_VERT_COLS],
                )
            },
            |(buf_a, buf_b), (tx_rel, col_tiles)| {
                let tx = tx0 + tx_rel;
                let tile_x = tx * SIDE;
                let tile_w = (layer_width - tile_x).min(SIDE);
                let col_x0 = cx0_u.max(tile_x);
                let col_x1 = cx1_u.min(tile_x + tile_w);
                let mut touched = vec![false; tile_rows];
                let clean: Vec<bool> = match src_tiles_opt {
                    Some(src_tiles) => col_tiles
                        .iter()
                        .enumerate()
                        .map(|(ty_rel, dt)| Arc::ptr_eq(dt, &src_tiles[(ty0 + ty_rel) * cols + tx]))
                        .collect(),
                    None => Vec::new(),
                };
                let mut bounds: Option<DirtyRect> = None;
                let mut scratch = [[0u8; 4]; BOX_VERT_COLS];

                let mut sub_x = col_x0;
                while sub_x < col_x1 {
                    let bw = (col_x1 - sub_x).min(BOX_VERT_COLS);
                    let len = wh * bw;
                    let a_slice = &mut buf_a[..len];
                    let b_slice = &mut buf_b[..len];
                    extended_box_vertical_strip(
                        &horiz,
                        cw,
                        sub_x - cx0_u,
                        a_slice,
                        wh,
                        bw,
                        r,
                        alpha,
                        norm,
                    );
                    extended_box_vertical_strip(a_slice, bw, 0, b_slice, wh, bw, r, alpha, norm);
                    extended_box_vertical_strip(b_slice, bw, 0, a_slice, wh, bw, r, alpha, norm);

                    let within_base = sub_x - tile_x;
                    for (ty_rel, dst_tile) in col_tiles.iter_mut().enumerate() {
                        let ty = ty0 + ty_rel;
                        let tile_y = ty * SIDE;
                        let y_start = cy0_u.max(tile_y);
                        let y_end = cy1_u.min(tile_y + SIDE);
                        let src_tile_opt = src_tiles_opt.map(|st| &st[ty * cols + tx]);
                        for y in y_start..y_end {
                            let blur_row = &a_slice[(oy0 + (y - cy0_u)) * bw..(oy0 + (y - cy0_u) + 1) * bw];
                            let row_in_tile = (y - tile_y) * SIDE;
                            let mut apply_span = |a: usize, b: usize| {
                                let n = b - a;
                                let local_off = a - sub_x;
                                let start = (row_in_tile + within_base + local_off) * 4;
                                let old_bytes = match src_tile_opt {
                                    Some(st) => &st[start..start + n * 4],
                                    None => &dst_tile[start..start + n * 4],
                                };
                                let (old_chunks, _) = old_bytes.as_chunks::<4>();
                                let blur_slice = &blur_row[local_off..local_off + n];
                                let mut first_changed: Option<usize> = None;
                                let mut last_changed = 0usize;
                                for (k, (&old, &blur_px)) in
                                    old_chunks.iter().zip(blur_slice.iter()).enumerate()
                                {
                                    let next = blur_px_to_u8(old, blur_px, alpha_lock);
                                    scratch[k] = next;
                                    if next != old {
                                        if first_changed.is_none() {
                                            first_changed = Some(k);
                                        }
                                        last_changed = k + 1;
                                    }
                                }
                                if let Some(first) = first_changed {
                                    let tile = Arc::make_mut(dst_tile);
                                    tile[start..start + n * 4]
                                        .copy_from_slice(scratch[..n].as_flattened());
                                    touched[ty_rel] = true;
                                    bounds = union_dirty(
                                        bounds,
                                        Some((
                                            (a + first) as i32,
                                            y as i32,
                                            (last_changed - first) as i32,
                                            1,
                                        )),
                                    );
                                } else if let Some(st) = src_tile_opt {
                                    if !clean[ty_rel] {
                                        let tile = Arc::make_mut(dst_tile);
                                        tile[start..start + n * 4]
                                            .copy_from_slice(&st[start..start + n * 4]);
                                    }
                                }
                            };
                            if let Some(mask) = region_mask {
                                for (a, b, _) in mask.spans(y, sub_x, sub_x + bw) {
                                    apply_span(a, b);
                                }
                            } else {
                                apply_span(sub_x, sub_x + bw);
                            }
                        }
                    }
                    sub_x += bw;
                }

                if let Some(src_tiles) = src_tiles_opt {
                    for (ty_rel, &was_changed) in touched.iter().enumerate() {
                        if !was_changed {
                            col_tiles[ty_rel] = src_tiles[(ty0 + ty_rel) * cols + tx].clone();
                        }
                    }
                } else {
                    for (ty_rel, &was_touched) in touched.iter().enumerate() {
                        if was_touched {
                            let tile_y = (ty0 + ty_rel) * SIDE;
                            let tile_h = layer_height.saturating_sub(tile_y).min(SIDE);
                            compact_tile(&mut col_tiles[ty_rel], tile_w, tile_h);
                        }
                    }
                }
                bounds
            },
        )
        .collect();

    {
        let dst_tiles = dst.tiles_mut_all();
        let mut iter = col_dst.into_iter();
        for tx in tx0..=tx1 {
            for ty in ty0..=ty1 {
                dst_tiles[ty * cols + tx] = iter.next().expect("column tile count matches");
            }
        }
    }

    let mut bounds: Option<DirtyRect> = None;
    for rect in col_bounds {
        bounds = union_dirty(bounds, rect);
    }
    bounds
}

/// Exact separable Gaussian convolution for small-to-medium radii (`radius <= 10.0`).
#[allow(clippy::too_many_arguments)]
fn gaussian_blur_exact(
    src_opt: Option<&LayerPixels>,
    dst: &mut LayerPixels,
    alpha_lock: bool,
    radius: f32,
    cx0: i32,
    cy0: i32,
    cx1: i32,
    cy1: i32,
    region_mask: Option<&RegionMask>,
) -> Option<DirtyRect> {
    let lw = dst.width() as i32;
    let lh = dst.height() as i32;
    let kr = (radius * 2.5).ceil().clamp(1.0, 64.0) as i32;
    let wx0 = (cx0 - kr).max(0) as usize;
    let wy0 = (cy0 - kr).max(0) as usize;
    let wx1 = (cx1 + kr).min(lw) as usize;
    let wy1 = (cy1 + kr).min(lh) as usize;
    let ww = wx1 - wx0;
    let wh = wy1 - wy0;

    let read_src_check = src_opt.unwrap_or(dst);
    if !window_has_nonzero_alpha(read_src_check, wx0, wy0, wx1, wy1) {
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

    let cx0_u = cx0 as usize;
    let cy0_u = cy0 as usize;
    let cx1_u = cx1 as usize;
    let cy1_u = cy1 as usize;
    let ox0 = cx0_u - wx0;
    let cw = cx1_u - cx0_u;
    let ch = cy1_u - cy0_u;
    let kr_u = kr as usize;

    const STRIP_BANDS: usize = 4;
    const STRIP_ROWS: usize = STRIP_BANDS * SIDE;
    const VERT_BLOCK: usize = 64;
    let max_rows = wh.min(STRIP_ROWS + 2 * kr_u);
    let mut horiz = vec![[0.0f32; 4]; max_rows * ww];
    let mut vert = vec![[0.0f32; 4]; ch.min(STRIP_ROWS) * cw];
    let layer_width = dst.width();
    let layer_height = dst.height();
    let cols = layer_width.div_ceil(SIDE);
    let tx0 = cx0_u / SIDE;
    let tx1 = (cx1_u - 1) / SIDE;
    let tile_row_start = cy0_u / SIDE;
    let tile_row_end = (cy1_u - 1) / SIDE + 1;

    let mut bounds: Option<DirtyRect> = None;
    let mut prev_need_end = 0usize;
    let mut band_start = tile_row_start;
    while band_start < tile_row_end {
        let band_end = (band_start + STRIP_BANDS).min(tile_row_end);
        let sy0 = cy0_u.max(band_start * SIDE);
        let sy1 = cy1_u.min(band_end * SIDE);
        let strip_len = sy1 - sy0;
        let strip_oy0 = sy0 - wy0;

        let need_start = strip_oy0.saturating_sub(kr_u);
        let need_end = (strip_oy0 + strip_len + kr_u).min(wh);
        let compute_start = if band_start == tile_row_start {
            need_start
        } else {
            prev_need_end.max(need_start)
        };
        if need_end > compute_start {
            let read_src = src_opt.unwrap_or(dst);
            let mut yy_start = compute_start;
            while yy_start < need_end {
                let slot = yy_start % max_rows;
                let rows = (need_end - yy_start).min(max_rows - slot);
                let dst_rows = &mut horiz[slot * ww..(slot + rows) * ww];
                dst_rows.par_chunks_mut(ww).enumerate().for_each_init(
                    || vec![[0.0f32; 4]; ww],
                    |src_row, (r, out_row)| {
                        let yy = yy_start + r;
                        load_window_row(read_src, wy0 + yy, wx0, wx1, src_row);
                        convolve_row(src_row, out_row, &k, kr_u, kr);
                    },
                );
                yy_start += rows;
            }
        }
        prev_need_end = need_end;

        let vert_slice = &mut vert[..strip_len * cw];
        vert_slice
            .par_chunks_mut(cw)
            .enumerate()
            .for_each_init(
                || vec![0usize; k.len()],
                |row_bases, (ry, out_row)| {
                    let window_row = (strip_oy0 + ry) as i32;
                    let wh_max = wh as i32 - 1;
                    for (idx, base) in row_bases.iter_mut().enumerate() {
                        let yy = (window_row - kr + idx as i32).clamp(0, wh_max) as usize;
                        *base = (yy % max_rows) * ww + ox0;
                    }
                    let base0 = row_bases[0];
                    let w0 = k[0];
                    for (bx, block) in out_row.chunks_mut(VERT_BLOCK).enumerate() {
                        let bx0 = bx * VERT_BLOCK;
                        let len = block.len();
                        let out_f = block.as_flattened_mut();
                        let src0 = horiz[base0 + bx0..base0 + bx0 + len].as_flattened();
                        for (o, &s) in out_f.iter_mut().zip(src0) {
                            *o = s * w0;
                        }
                        for (&row_base, &w) in row_bases[1..].iter().zip(&k[1..]) {
                            let src_f =
                                horiz[row_base + bx0..row_base + bx0 + len].as_flattened();
                            for (o, &s) in out_f.iter_mut().zip(src_f) {
                                *o += s * w;
                            }
                        }
                    }
                },
            );

        let dst_tiles = dst.tiles_mut_all();
        let dst_bands = &mut dst_tiles[band_start * cols..band_end * cols];
        let strip_bounds: Vec<Option<DirtyRect>> = match src_opt {
            Some(src) => {
                let src_bands = &src.tiles_all()[band_start * cols..band_end * cols];
                src_bands
                    .par_chunks(cols)
                    .zip(dst_bands.par_chunks_mut(cols))
                    .enumerate()
                    .map(|(bi, (src_band, dst_band))| {
                        let band_ty = band_start + bi;
                        let y_start = sy0.max(band_ty * SIDE);
                        let y_end = sy1.min((band_ty + 1) * SIDE);
                        let mut scratch = [[0u8; 4]; SIDE];
                        let mut changed = vec![false; cols];
                        let clean: Vec<bool> = dst_band
                            .iter()
                            .zip(src_band.iter())
                            .map(|(d, s)| Arc::ptr_eq(d, s))
                            .collect();
                        let mut b: Option<DirtyRect> = None;
                        for y in y_start..y_end {
                            let blur_row =
                                &vert_slice[(y - sy0) * cw..(y - sy0 + 1) * cw];
                            if let Some(mask) = region_mask {
                                for (seg_a, seg_b, _) in mask.spans(y, cx0_u, cx1_u) {
                                    write_blur_segment_from(
                                        src_band,
                                        dst_band,
                                        layer_width,
                                        y,
                                        seg_a,
                                        seg_b,
                                        cx0_u,
                                        blur_row,
                                        alpha_lock,
                                        &mut scratch,
                                        &mut changed,
                                        &clean,
                                        &mut b,
                                    );
                                }
                            } else {
                                write_blur_segment_from(
                                    src_band,
                                    dst_band,
                                    layer_width,
                                    y,
                                    cx0_u,
                                    cx1_u,
                                    cx0_u,
                                    blur_row,
                                    alpha_lock,
                                    &mut scratch,
                                    &mut changed,
                                    &clean,
                                    &mut b,
                                );
                            }
                        }
                        for tc in tx0..=tx1 {
                            if !changed[tc] {
                                dst_band[tc] = src_band[tc].clone();
                            }
                        }
                        b
                    })
                    .collect()
            }
            None => dst_bands
                .par_chunks_mut(cols)
                .enumerate()
                .map(|(bi, band)| {
                    let band_ty = band_start + bi;
                    let y_start = sy0.max(band_ty * SIDE);
                    let y_end = sy1.min((band_ty + 1) * SIDE);
                    let mut scratch = [[0u8; 4]; SIDE];
                    let mut touched = vec![false; cols];
                    let mut b: Option<DirtyRect> = None;
                    for y in y_start..y_end {
                        let blur_row = &vert_slice[(y - sy0) * cw..(y - sy0 + 1) * cw];
                        if let Some(mask) = region_mask {
                            for (seg_a, seg_b, _) in mask.spans(y, cx0_u, cx1_u) {
                                write_blur_segment_in_place(
                                    band,
                                    layer_width,
                                    y,
                                    seg_a,
                                    seg_b,
                                    cx0_u,
                                    blur_row,
                                    alpha_lock,
                                    &mut scratch,
                                    &mut touched,
                                    &mut b,
                                );
                            }
                        } else {
                            write_blur_segment_in_place(
                                band,
                                layer_width,
                                y,
                                cx0_u,
                                cx1_u,
                                cx0_u,
                                blur_row,
                                alpha_lock,
                                &mut scratch,
                                &mut touched,
                                &mut b,
                            );
                        }
                    }
                    let tile_h = layer_height.saturating_sub(band_ty * SIDE).min(SIDE);
                    for tc in tx0..=tx1 {
                        if touched[tc] {
                            let tile_w = layer_width.saturating_sub(tc * SIDE).min(SIDE);
                            compact_tile(&mut band[tc], tile_w, tile_h);
                        }
                    }
                    b
                })
                .collect(),
        };
        for rect in strip_bounds {
            bounds = union_dirty(bounds, rect);
        }
        band_start = band_end;
    }
    bounds
}

#[allow(dead_code)]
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
    let region_mask = match clip {
        Some(Selection::Region { mask, .. }) => Some(mask.as_ref()),
        _ => None,
    };
    let alpha_lock = l.alpha_lock;
    if radius <= EXACT_BLUR_MAX_RADIUS {
        gaussian_blur_exact(
            None,
            &mut l.pixels,
            alpha_lock,
            radius,
            cx0,
            cy0,
            cx1,
            cy1,
            region_mask,
        )
    } else {
        gaussian_blur_box3(
            None,
            &mut l.pixels,
            alpha_lock,
            radius,
            cx0,
            cy0,
            cx1,
            cy1,
            region_mask,
        )
    }
}

pub fn gaussian_blur_from(
    src: &LayerPixels,
    dst: &mut LayerPixels,
    alpha_lock: bool,
    radius: f32,
    clip: Option<&Selection>,
) -> Option<DirtyRect> {
    if !radius.is_finite() || radius <= 0.0 || src.width() == 0 || src.height() == 0 {
        return restore_from(src, dst, clip);
    }
    let lw = src.width() as i32;
    let lh = src.height() as i32;
    let (cx0, cy0, cx1, cy1) = match clip {
        None => (0, 0, lw, lh),
        Some(sel) => {
            let Some((sx, sy, sw, sh)) = sel.bounds() else {
                dst.share_tiles_from(src);
                return None;
            };
            let x0 = sx.max(0);
            let y0 = sy.max(0);
            let x1 = sx.saturating_add(sw).min(lw);
            let y1 = sy.saturating_add(sh).min(lh);
            if x1 <= x0 || y1 <= y0 {
                dst.share_tiles_from(src);
                return None;
            }
            (x0, y0, x1, y1)
        }
    };
    let region_mask = match clip {
        Some(Selection::Region { mask, .. }) => Some(mask.as_ref()),
        _ => None,
    };
    let bounds = if radius <= EXACT_BLUR_MAX_RADIUS {
        gaussian_blur_exact(
            Some(src),
            dst,
            alpha_lock,
            radius,
            cx0,
            cy0,
            cx1,
            cy1,
            region_mask,
        )
    } else {
        gaussian_blur_box3(
            Some(src),
            dst,
            alpha_lock,
            radius,
            cx0,
            cy0,
            cx1,
            cy1,
            region_mask,
        )
    };
    if bounds.is_none() {
        // Ensure any stale preview pixels inside the clip are restored if the
        // window was empty or the blur produced no pixel changes.
        let _ = restore_from(src, dst, clip);
    }
    bounds
}

/// Active color channel for Levels, Curves, and Histogram views.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ToneChannel {
    #[default]
    Rgb,
    Red,
    Green,
    Blue,
}

impl ToneChannel {
    pub const ALL: [ToneChannel; 4] = [Self::Rgb, Self::Red, Self::Green, Self::Blue];

    pub fn index(self) -> usize {
        self as usize
    }

    pub fn from_index(idx: usize) -> Self {
        Self::ALL.get(idx).copied().unwrap_or_default()
    }
}

/// 256-bin histogram of non-transparent pixels across luminance and RGB channels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Histogram {
    pub luma: [u32; 256],
    pub r: [u32; 256],
    pub g: [u32; 256],
    pub b: [u32; 256],
    pub total_pixels: u64,
}

impl Default for Histogram {
    fn default() -> Self {
        Self {
            luma: [0; 256],
            r: [0; 256],
            g: [0; 256],
            b: [0; 256],
            total_pixels: 0,
        }
    }
}

impl Histogram {
    pub fn bins(&self, channel: ToneChannel) -> &[u32; 256] {
        match channel {
            ToneChannel::Rgb => &self.luma,
            ToneChannel::Red => &self.r,
            ToneChannel::Green => &self.g,
            ToneChannel::Blue => &self.b,
        }
    }

    /// Compute 0.5% / 99.5% clipped percentile `(in_black, in_white)` for Auto Levels.
    pub fn auto_levels(&self, channel: ToneChannel) -> (u8, u8) {
        if self.total_pixels == 0 {
            return (0, 255);
        }
        let bins = self.bins(channel);
        let clip_lo = ((self.total_pixels as f64) * 0.005).floor() as u64;
        let clip_hi = ((self.total_pixels as f64) * 0.995).ceil() as u64;
        let mut acc = 0u64;
        let mut black = 0u8;
        let mut white = 255u8;
        let mut found_black = false;
        for (i, &count) in bins.iter().enumerate() {
            acc += count as u64;
            if !found_black && acc > clip_lo {
                black = i as u8;
                found_black = true;
            }
            if acc >= clip_hi {
                white = i as u8;
                break;
            }
        }
        if white <= black {
            if black < 255 {
                white = black + 1;
            } else {
                black = 254;
                white = 255;
            }
        }
        (black, white)
    }
}

/// Compute a 256-bin histogram for the clipped region of `src` (skipping clear tiles).
pub fn compute_histogram(src: &LayerPixels, clip: Option<&Selection>) -> Histogram {
    let mut hist = Histogram::default();
    let Some((x0, y0, x1, y1, region_mask)) =
        clip_bounds_dims(src.width(), src.height(), clip)
    else {
        return hist;
    };
    let layer_width = src.width();
    let cols = layer_width.div_ceil(SIDE);
    let x0 = x0 as usize;
    let x1 = x1 as usize;
    let y0 = y0 as usize;
    let y1 = y1 as usize;
    let src_tiles = src.tiles_all();

    let mut sample_row_segment = |y: usize, a: usize, b: usize| {
        let ty = y / SIDE;
        let ry = y % SIDE;
        let mut col = a;
        while col < b {
            let tx = col / SIDE;
            let rx = col % SIDE;
            let n = (SIDE - rx).min(b - col);
            let tile_idx = ty * cols + tx;
            if !src.is_clear(tile_idx) {
                let tile = &src_tiles[tile_idx];
                let start = (ry * SIDE + rx) * 4;
                for px in tile[start..start + n * 4].chunks_exact(4) {
                    let a8 = px[3];
                    if a8 == 0 {
                        continue;
                    }
                    let (r, g, b) = if a8 == 255 {
                        (px[0], px[1], px[2])
                    } else {
                        let af = a8 as f32;
                        (
                            ((px[0] as f32 * 255.0 / af).round().clamp(0.0, 255.0)) as u8,
                            ((px[1] as f32 * 255.0 / af).round().clamp(0.0, 255.0)) as u8,
                            ((px[2] as f32 * 255.0 / af).round().clamp(0.0, 255.0)) as u8,
                        )
                    };
                    let luma = ((77u32 * r as u32 + 150u32 * g as u32 + 29u32 * b as u32 + 128)
                        >> 8) as usize;
                    hist.luma[luma] = hist.luma[luma].saturating_add(1);
                    hist.r[r as usize] = hist.r[r as usize].saturating_add(1);
                    hist.g[g as usize] = hist.g[g as usize].saturating_add(1);
                    hist.b[b as usize] = hist.b[b as usize].saturating_add(1);
                    hist.total_pixels += 1;
                }
            }
            col += n;
        }
    };

    for y in y0..y1 {
        if let Some(mask) = region_mask {
            for (a, b, _) in mask.spans(y, x0, x1) {
                sample_row_segment(y, a, b);
            }
        } else {
            sample_row_segment(y, x0, x1);
        }
    }
    hist
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LevelsChannel {
    pub in_black: u8,
    pub in_white: u8,
    pub gamma: f32,
    pub out_black: u8,
    pub out_white: u8,
}

impl Default for LevelsChannel {
    fn default() -> Self {
        Self {
            in_black: 0,
            in_white: 255,
            gamma: 1.0,
            out_black: 0,
            out_white: 255,
        }
    }
}

impl LevelsChannel {
    pub fn is_identity(self) -> bool {
        self.in_black == 0
            && self.in_white == 255
            && (self.gamma - 1.0).abs() < 1e-4
            && self.out_black == 0
            && self.out_white == 255
    }

    pub fn lut(self) -> [u8; 256] {
        let in_lo = self.in_black as f64;
        let in_hi = (self.in_white as f64).max(in_lo + 1.0);
        let inv_gamma = 1.0 / (self.gamma as f64).clamp(0.1, 10.0);
        let out_lo = self.out_black as f64;
        let out_hi = self.out_white as f64;
        let mut out = [0u8; 256];
        for (i, slot) in out.iter_mut().enumerate() {
            let t = ((i as f64 - in_lo) / (in_hi - in_lo)).clamp(0.0, 1.0);
            let mapped = out_lo + t.powf(inv_gamma) * (out_hi - out_lo);
            *slot = mapped.round().clamp(0.0, 255.0) as u8;
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct LevelsParams {
    pub rgb: LevelsChannel,
    pub r: LevelsChannel,
    pub g: LevelsChannel,
    pub b: LevelsChannel,
}

impl LevelsParams {
    pub fn channel_mut(&mut self, channel: ToneChannel) -> &mut LevelsChannel {
        match channel {
            ToneChannel::Rgb => &mut self.rgb,
            ToneChannel::Red => &mut self.r,
            ToneChannel::Green => &mut self.g,
            ToneChannel::Blue => &mut self.b,
        }
    }

    pub fn is_identity(&self) -> bool {
        self.rgb.is_identity()
            && self.r.is_identity()
            && self.g.is_identity()
            && self.b.is_identity()
    }

    pub fn combined_luts(&self) -> ([u8; 256], [u8; 256], [u8; 256]) {
        let m = self.rgb.lut();
        let rl = self.r.lut();
        let gl = self.g.lut();
        let bl = self.b.lut();
        let mut r = [0u8; 256];
        let mut g = [0u8; 256];
        let mut b = [0u8; 256];
        for i in 0..256 {
            r[i] = m[rl[i] as usize];
            g[i] = m[gl[i] as usize];
            b[i] = m[bl[i] as usize];
        }
        (r, g, b)
    }
}

pub fn adjust_levels_from(
    src: &LayerPixels,
    dst: &mut LayerPixels,
    params: &LevelsParams,
    clip: Option<&Selection>,
) -> Option<DirtyRect> {
    if params.is_identity() {
        return restore_from(src, dst, clip);
    }
    let (lut_r, lut_g, lut_b) = params.combined_luts();
    apply_rgb_luts_from(src, dst, &lut_r, &lut_g, &lut_b, clip)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CurvesParams {
    pub rgb: Vec<(u8, u8)>,
    pub r: Vec<(u8, u8)>,
    pub g: Vec<(u8, u8)>,
    pub b: Vec<(u8, u8)>,
}

impl Default for CurvesParams {
    fn default() -> Self {
        let linear = vec![(0, 0), (255, 255)];
        Self {
            rgb: linear.clone(),
            r: linear.clone(),
            g: linear.clone(),
            b: linear,
        }
    }
}

impl CurvesParams {
    pub fn channel_mut(&mut self, channel: ToneChannel) -> &mut Vec<(u8, u8)> {
        match channel {
            ToneChannel::Rgb => &mut self.rgb,
            ToneChannel::Red => &mut self.r,
            ToneChannel::Green => &mut self.g,
            ToneChannel::Blue => &mut self.b,
        }
    }

    pub fn combined_luts(&self) -> ([u8; 256], [u8; 256], [u8; 256]) {
        let m = curve_points_to_lut(&self.rgb);
        let rl = curve_points_to_lut(&self.r);
        let gl = curve_points_to_lut(&self.g);
        let bl = curve_points_to_lut(&self.b);
        let mut r = [0u8; 256];
        let mut g = [0u8; 256];
        let mut b = [0u8; 256];
        for i in 0..256 {
            r[i] = m[rl[i] as usize];
            g[i] = m[gl[i] as usize];
            b[i] = m[bl[i] as usize];
        }
        (r, g, b)
    }
}

/// Evaluate sorted control points via Fritsch–Carlson monotone cubic Hermite spline.
pub fn curve_points_to_lut(points: &[(u8, u8)]) -> [u8; 256] {
    let mut pts: Vec<(f64, f64)> = points
        .iter()
        .map(|&(x, y)| (x as f64, y as f64))
        .collect();
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    pts.dedup_by(|b, a| (a.0 - b.0).abs() < 0.5);

    let mut lut = [0u8; 256];
    if pts.is_empty() {
        for (i, slot) in lut.iter_mut().enumerate() {
            *slot = i as u8;
        }
        return lut;
    }
    if pts.len() == 1 {
        lut.fill(pts[0].1.round().clamp(0.0, 255.0) as u8);
        return lut;
    }

    let n = pts.len();
    let mut h = vec![0.0f64; n - 1];
    let mut delta = vec![0.0f64; n - 1];
    for i in 0..(n - 1) {
        h[i] = (pts[i + 1].0 - pts[i].0).max(1e-6);
        delta[i] = (pts[i + 1].1 - pts[i].1) / h[i];
    }

    let mut m = vec![0.0f64; n];
    m[0] = delta[0];
    m[n - 1] = delta[n - 2];
    for i in 1..(n - 1) {
        if delta[i - 1] * delta[i] <= 0.0 {
            m[i] = 0.0;
        } else {
            m[i] = 0.5 * (delta[i - 1] + delta[i]);
        }
    }

    // Fritsch–Carlson monotonicity clamping so curves never overshoot.
    for i in 0..(n - 1) {
        if delta[i].abs() < 1e-9 {
            m[i] = 0.0;
            m[i + 1] = 0.0;
        } else {
            let a = m[i] / delta[i];
            let b = m[i + 1] / delta[i];
            let norm2 = a * a + b * b;
            if norm2 > 9.0 {
                let tau = 3.0 / norm2.sqrt();
                m[i] = tau * a * delta[i];
                m[i + 1] = tau * b * delta[i];
            }
        }
    }

    let mut seg = 0usize;
    for (xi, slot) in lut.iter_mut().enumerate() {
        let x = xi as f64;
        if x <= pts[0].0 {
            *slot = pts[0].1.round().clamp(0.0, 255.0) as u8;
            continue;
        }
        if x >= pts[n - 1].0 {
            *slot = pts[n - 1].1.round().clamp(0.0, 255.0) as u8;
            continue;
        }
        while seg + 1 < n - 1 && x > pts[seg + 1].0 {
            seg += 1;
        }
        let t = ((x - pts[seg].0) / h[seg]).clamp(0.0, 1.0);
        let t2 = t * t;
        let t3 = t2 * t;
        let h00 = 2.0 * t3 - 3.0 * t2 + 1.0;
        let h10 = t3 - 2.0 * t2 + t;
        let h01 = -2.0 * t3 + 3.0 * t2;
        let h11 = t3 - t2;
        let y = h00 * pts[seg].1 + h10 * h[seg] * m[seg] + h01 * pts[seg + 1].1 + h11 * h[seg] * m[seg + 1];
        *slot = y.round().clamp(0.0, 255.0) as u8;
    }
    lut
}

pub fn adjust_curves_from(
    src: &LayerPixels,
    dst: &mut LayerPixels,
    params: &CurvesParams,
    clip: Option<&Selection>,
) -> Option<DirtyRect> {
    let (lut_r, lut_g, lut_b) = params.combined_luts();
    let identity = (0..256usize).all(|i| {
        lut_r[i] == i as u8 && lut_g[i] == i as u8 && lut_b[i] == i as u8
    });
    if identity {
        return restore_from(src, dst, clip);
    }
    apply_rgb_luts_from(src, dst, &lut_r, &lut_g, &lut_b, clip)
}

fn apply_rgb_luts_from(
    src: &LayerPixels,
    dst: &mut LayerPixels,
    lut_r: &[u8; 256],
    lut_g: &[u8; 256],
    lut_b: &[u8; 256],
    clip: Option<&Selection>,
) -> Option<DirtyRect> {
    apply_from(src, dst, clip, |px| {
        let a = px[3];
        if a == 0 {
            return px;
        }
        if a == 255 {
            return [
                lut_r[px[0] as usize],
                lut_g[px[1] as usize],
                lut_b[px[2] as usize],
                255,
            ];
        }
        let af = a as f32;
        let sr = (px[0] as f32 * 255.0 / af).round().clamp(0.0, 255.0) as usize;
        let sg = (px[1] as f32 * 255.0 / af).round().clamp(0.0, 255.0) as usize;
        let sb = (px[2] as f32 * 255.0 / af).round().clamp(0.0, 255.0) as usize;
        let a32 = a as u32;
        [
            ((lut_r[sr] as u32 * a32 + 127) / 255) as u8,
            ((lut_g[sg] as u32 * a32 + 127) / 255) as u8,
            ((lut_b[sb] as u32 * a32 + 127) / 255) as u8,
            a,
        ]
    })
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

    fn region_selection(mask: RegionMask, w: u32, h: u32) -> Selection {
        Selection::Region {
            width: w,
            height: h,
            tight_bbox: mask.tight_bbox(),
            outline_segments: Arc::new(Vec::new()),
            mask: Arc::new(mask),
            seed_color: None,
        }
    }

    fn assert_premul_invariant(l: &Layer) {
        for y in 0..l.height {
            for x in 0..l.width {
                let p = l.pixel_premul(x, y);
                assert!(p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]);
            }
        }
    }

    fn set_pixel(l: &mut Layer, x: u32, y: u32, px: [u8; 4]) {
        let i = l.idx(x, y);
        l.pixels[i..i + 4].copy_from_slice(&px);
    }

    fn raw_pixels(l: &Layer) -> Vec<u8> {
        let mut raw = vec![0u8; l.pixels.len()];
        l.pixels.read_into(0, &mut raw);
        raw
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
        let region = region_selection(mask, 8, 8);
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
        let snapshot = l.pixels.clone();
        assert_eq!(adjust_hsl(&mut l, 0.0, 0.0, 0.0, None), None);
        assert!(l.pixels.same_tile(&snapshot, 0));
    }

    #[test]
    fn gaussian_blur_handles_zero_radius_clip_alpha_lock_and_region_bbox() {
        let mut l = Layer::new(16, 16, "B");
        assert_eq!(gaussian_blur(&mut l, 0.0, None), None);
        assert_eq!(gaussian_blur(&mut l, f32::NAN, None), None);
        assert_eq!(gaussian_blur(&mut l, 2.0, None), None);

        set_pixel(&mut l, 7, 8, [255, 0, 0, 255]);
        set_pixel(&mut l, 8, 8, [0, 0, 255, 255]);
        let mut locked = l.clone();
        locked.alpha_lock = true;
        let dirty = gaussian_blur(&mut locked, 2.0, None).unwrap();
        assert!(dirty.0 <= 7 && dirty.0 + dirty.2 > 8);
        assert_eq!(locked.pixel_premul(6, 8)[3], 0);
        assert_eq!(locked.pixel_premul(7, 8)[3], 255);
        assert_eq!(locked.pixel_premul(8, 8)[3], 255);
        let mixed = locked.pixel_premul(7, 8);
        assert!(mixed[0] > 0 && mixed[2] > 0, "rgb should blend: {mixed:?}");

        let mut l = Layer::new(16, 16, "B");
        set_pixel(&mut l, 8, 8, [255, 0, 0, 255]);
        let mut mask = RegionMask::new(16, 16);
        mask.insert(7, 9, 10, 1);
        mask.insert(8, 7, 10, 1);
        let region = region_selection(mask, 16, 16);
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
        set_pixel(&mut l, 8, 8, [200, 0, 0, 200]);
        let dirty = gaussian_blur(&mut l, 2.0, Some(&Selection::Rect(4, 4, 8, 8))).unwrap();
        assert!(dirty.0 >= 4 && dirty.1 >= 4);
        assert!(dirty.0 + dirty.2 <= 12 && dirty.1 + dirty.3 <= 12);
        assert_eq!(l.pixel_premul(0, 0), [0, 0, 0, 0]);
        assert_eq!(l.pixel_premul(15, 15), [0, 0, 0, 0]);
        assert_premul_invariant(&l);
        let center = l.pixel_premul(8, 8);
        assert!(center[3] > 0 && center[0] > 0);
        let neighbor = l.pixel_premul(7, 8);
        assert!(neighbor[3] > 0 && neighbor[0] <= neighbor[3]);
    }

    fn reference_blur(
        src: &Layer,
        radius: f32,
        clip: Option<&Selection>,
    ) -> Option<(Layer, Option<DirtyRect>)> {
        let lw = src.width as i32;
        let lh = src.height as i32;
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
        let mut horiz = vec![[0.0f32; 4]; wh * ww];
        for row in 0..wh {
            let wy = wy0 as usize + row;
            let mut src_row = vec![[0.0f32; 4]; ww];
            src.pixels.row(wy, wx0 as usize..wx1 as usize, false, |col, span| {
                let base = col - wx0 as usize;
                for (k, px) in span.as_chunks::<4>().0.iter().enumerate() {
                    src_row[base + k] =
                        [px[0] as f32, px[1] as f32, px[2] as f32, px[3] as f32];
                }
            });
            let out_row = &mut horiz[row * ww..(row + 1) * ww];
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
        }
        let mut out = src.clone();
        let mut bounds: Option<DirtyRect> = None;
        for y in cy0..cy1 {
            let mut old_row = vec![0u8; cw * 4];
            src.pixels
                .row(y as usize, cx0 as usize..cx1 as usize, false, |col, span| {
                    let base = (col - cx0 as usize) * 4;
                    old_row[base..base + span.len()].copy_from_slice(span);
                });
            for x in cx0..cx1 {
                if let Some(sel) = clip {
                    if !sel.contains_point(x as f64 + 0.5, y as f64 + 0.5) {
                        continue;
                    }
                }
                let rx = (x - cx0) as usize;
                let mut blur_px = [0.0f32; 4];
                let window_row = oy0 + (y - cy0) as usize;
                for d in -kr..=kr {
                    let yy = (window_row as i32 + d).clamp(0, wh as i32 - 1) as usize;
                    let s = horiz[yy * ww + ox0 + rx];
                    let w = k[(d + kr) as usize];
                    for c in 0..4 {
                        blur_px[c] += s[c] * w;
                    }
                }
                let old_px = &old_row[rx * 4..rx * 4 + 4];
                let a_f = if src.alpha_lock {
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
                    let i = out.idx(x as u32, y as u32);
                    out.pixels[i..i + 4].copy_from_slice(&new_px);
                    bounds = union_dirty(bounds, Some((x, y, 1, 1)));
                }
            }
        }
        Some((out, bounds))
    }

    #[test]
    fn gaussian_blur_strips_match_across_strip_boundaries() {
        let mut l = Layer::new(96, 96, "B");
        for y in 31..34u32 {
            for x in 47..50u32 {
                set_pixel(&mut l, x, y, [255, 0, 0, 255]);
            }
        }
        let dirty = gaussian_blur(&mut l, 10.0, None).unwrap();
        assert!(dirty.0 <= 48 && dirty.1 <= 24);
        assert!(dirty.0 + dirty.2 > 48 && dirty.1 + dirty.3 > 40);
        let above = l.pixel_premul(48, 24);
        let below = l.pixel_premul(48, 40);
        assert!(above[3] > 0);
        assert_eq!(above, below);
        assert_premul_invariant(&l);
        let mut uniform = solid_layer(40, 40, [255, 255, 255, 255]);
        assert_eq!(gaussian_blur(&mut uniform, 10.0, None), None);
    }

    #[test]
    fn gaussian_blur_matches_reference_across_strips_clips_and_alpha_lock() {
        let mut l = Layer::new(131, 69, "B");
        let mut raw = vec![0u8; l.pixels.len()];
        for y in 0..69usize {
            for x in 0..131usize {
                let i = (y * 131 + x) * 4;
                let a = if (x / 11 + y / 7) % 4 == 0 {
                    0
                } else if (x + y) % 3 == 0 {
                    160
                } else {
                    255
                };
                raw[i] = ((x * 5 + y) % (a as usize + 1).max(1)) as u8;
                raw[i + 1] = ((x + y * 3) % (a as usize + 1).max(1)) as u8;
                raw[i + 2] = ((x * 2 + y * 7) % (a as usize + 1).max(1)) as u8;
                raw[i + 3] = a;
            }
        }
        l.pixels.copy_from_slice(&raw);

        for (radius, clip) in [
            (5.0f32, None),
            (10.0, None),
            (5.0, Some(Selection::Rect(13, 9, 71, 43))),
            (7.5, Some(Selection::Rect(5, 5, 100, 50))),
        ] {
            let mut actual = l.clone();
            let actual_dirty = gaussian_blur(&mut actual, radius, clip.as_ref());
            let (expected, expected_dirty) = reference_blur(&l, radius, clip.as_ref()).unwrap();
            assert_eq!(actual_dirty, expected_dirty, "radius {radius}");
            assert_eq!(raw_pixels(&actual), raw_pixels(&expected), "radius {radius}");
        }

        let mut mask = RegionMask::new(131, 69);
        mask.insert(20, 15, 60, 1);
        mask.insert(21, 30, 90, 2);
        mask.insert(40, 5, 120, 1);
        let region = region_selection(mask, 131, 69);
        let mut actual = l.clone();
        let dirty = gaussian_blur(&mut actual, 6.0, Some(&region));
        let (expected, expected_dirty) = reference_blur(&l, 6.0, Some(&region)).unwrap();
        assert_eq!(dirty, expected_dirty);
        assert_eq!(raw_pixels(&actual), raw_pixels(&expected));

        let mut locked = l.clone();
        locked.alpha_lock = true;
        let mut locked_actual = locked.clone();
        let (locked_expected, _) = reference_blur(&locked, 6.0, None).unwrap();
        let _ = gaussian_blur(&mut locked_actual, 6.0, None);
        assert_eq!(raw_pixels(&locked_actual), raw_pixels(&locked_expected));
    }

    #[test]
    fn color_filters_match_reference_formula_on_pattern() {
        let mut l = Layer::new(200, 200, "P");
        let mut raw = vec![0u8; l.pixels.len()];
        for y in 0..200usize {
            for x in 0..200usize {
                let i = (y * 200 + x) * 4;
                let a = if (x / 13 + y / 17) % 5 == 0 {
                    0
                } else if (x + y) % 4 == 0 {
                    180
                } else {
                    255
                };
                let a_us = a as usize;
                raw[i] = ((x * 7 + y * 3) % (a_us + 1).max(1)) as u8;
                raw[i + 1] = ((x * 3 + y * 11) % (a_us + 1).max(1)) as u8;
                raw[i + 2] = ((x ^ y) % (a_us + 1).max(1)) as u8;
                raw[i + 3] = a;
            }
        }
        l.pixels.copy_from_slice(&raw);

        let rb = 100usize;
        let tb = 120usize;
        let mut mask = RegionMask::new(200, 200);
        mask.insert(10, 20, 120, 1);
        mask.insert(11, 60, 150, 2);
        mask.insert(rb + 5, 0, 70, 1);
        mask.insert(tb, 10, 40, 1);
        let region = region_selection(mask, 200, 200);
        let clips: [Option<Selection>; 3] = [
            None,
            Some(Selection::Rect(20, 15, 110, 90)),
            Some(region),
        ];
        for clip in clips.iter() {
            let clip_ref = clip.as_ref();

            let mut expected = l.clone();
            let exp_dirty = reference_filter(&mut expected, clip_ref, |px| {
                let a = px[3];
                if a == 0 {
                    return px;
                }
                [
                    a.saturating_sub(px[0]),
                    a.saturating_sub(px[1]),
                    a.saturating_sub(px[2]),
                    a,
                ]
            });
            let mut actual = l.clone();
            let act_dirty = invert_colors(&mut actual, clip_ref);
            assert_eq!(act_dirty, exp_dirty, "invert dirty");
            assert_eq!(raw_pixels(&actual), raw_pixels(&expected), "invert pixels");

            let mut expected = l.clone();
            let exp_dirty = reference_filter(&mut expected, clip_ref, |px| {
                let a = px[3];
                if a == 0 {
                    return px;
                }
                let af = a as f32;
                let (r, g, b) = (
                    px[0] as f32 * 255.0 / af,
                    px[1] as f32 * 255.0 / af,
                    px[2] as f32 * 255.0 / af,
                );
                let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                f32_to_px(y, y, y, af, a)
            });
            let mut actual = l.clone();
            let act_dirty = desaturate(&mut actual, clip_ref);
            assert_eq!(act_dirty, exp_dirty, "desaturate dirty");
            assert_eq!(raw_pixels(&actual), raw_pixels(&expected), "desaturate pixels");

            let mut expected = l.clone();
            let exp_dirty = reference_filter(&mut expected, clip_ref, |px| {
                let a = px[3];
                if a == 0 {
                    return px;
                }
                let af = a as f32;
                let (r, g, b) = (
                    px[0] as f32 * 255.0 / af,
                    px[1] as f32 * 255.0 / af,
                    px[2] as f32 * 255.0 / af,
                );
                let k = (15.0f32 + 100.0).powi(2) / 10000.0;
                let d = 20.0f32 * 2.55;
                let q = |v: f32| ((v - 127.5) * k + 127.5 + d).clamp(0.0, 255.0);
                f32_to_px(q(r), q(g), q(b), af, a)
            });
            let mut actual = l.clone();
            let act_dirty = adjust_brightness_contrast(&mut actual, 20.0, 15.0, clip_ref);
            assert_eq!(act_dirty, exp_dirty, "brightness dirty");
            assert_eq!(raw_pixels(&actual), raw_pixels(&expected), "brightness pixels");

            let mut expected = l.clone();
            let exp_dirty = reference_filter(&mut expected, clip_ref, |px| {
                let a = px[3];
                if a == 0 {
                    return px;
                }
                let af = a as f32;
                let (r, g, b) = (
                    px[0] as f32 * 255.0 / af,
                    px[1] as f32 * 255.0 / af,
                    px[2] as f32 * 255.0 / af,
                );
                let (mut h, s, mut v) = rgb_to_hsl(r / 255.0, g / 255.0, b / 255.0);
                h = (h + 30.0f32 / 360.0).rem_euclid(1.0);
                let s = (s + 10.0f32 / 100.0).clamp(0.0, 1.0);
                v = (v + -5.0f32 / 100.0).clamp(0.0, 1.0);
                let q = hsl_to_rgb(h, s, v);
                f32_to_px(q.0 * 255.0, q.1 * 255.0, q.2 * 255.0, af, a)
            });
            let mut actual = l.clone();
            let act_dirty = adjust_hsl(&mut actual, 30.0, 10.0, -5.0, clip_ref);
            assert_eq!(act_dirty, exp_dirty, "hsl dirty");
            assert_eq!(raw_pixels(&actual), raw_pixels(&expected), "hsl pixels");
        }
    }

    fn f32_to_px(r: f32, g: f32, b: f32, af: f32, a: u8) -> [u8; 4] {
        [
            (r.clamp(0.0, 255.0) * af / 255.0)
                .round()
                .clamp(0.0, af) as u8,
            (g.clamp(0.0, 255.0) * af / 255.0)
                .round()
                .clamp(0.0, af) as u8,
            (b.clamp(0.0, 255.0) * af / 255.0)
                .round()
                .clamp(0.0, af) as u8,
            a,
        ]
    }

    fn reference_filter(
        l: &mut Layer,
        clip: Option<&Selection>,
        f: impl Fn([u8; 4]) -> [u8; 4],
    ) -> Option<DirtyRect> {
        let (x0, y0, x1, y1, region_mask) = clip_bounds(l, clip)?;
        let mut bounds: Option<DirtyRect> = None;
        for y in y0..y1 {
            if let Some(mask) = region_mask {
                for (a, b, _) in mask.spans(y as usize, x0 as usize, x1 as usize) {
                    for x in a as i32..b as i32 {
                        let i = l.idx(x as u32, y as u32);
                        let old = [
                            l.pixels[i],
                            l.pixels[i + 1],
                            l.pixels[i + 2],
                            l.pixels[i + 3],
                        ];
                        let next = f(old);
                        if next != old {
                            l.pixels[i..i + 4].copy_from_slice(&next);
                            bounds = union_dirty(bounds, Some((x, y, 1, 1)));
                        }
                    }
                }
            } else {
                for x in x0..x1 {
                    let i = l.idx(x as u32, y as u32);
                    let old = [
                        l.pixels[i],
                        l.pixels[i + 1],
                        l.pixels[i + 2],
                        l.pixels[i + 3],
                    ];
                    let next = f(old);
                    if next != old {
                        l.pixels[i..i + 4].copy_from_slice(&next);
                        bounds = union_dirty(bounds, Some((x, y, 1, 1)));
                    }
                }
            }
        }
        bounds
    }

    #[test]
    fn gaussian_blur_ring_buffer_wraps_on_tall_image() {
        let mut l = Layer::new(67, 160, "Tall");
        let mut raw = vec![0u8; l.pixels.len()];
        for y in 0..160usize {
            for x in 0..67usize {
                let i = (y * 67 + x) * 4;
                let a = if (x / 9 + y / 13) % 5 == 0 {
                    0
                } else if (x + y) % 4 == 0 {
                    140
                } else {
                    255
                };
                let a_us = a as usize;
                raw[i] = ((x * 3 + y * 5) % (a_us + 1).max(1)) as u8;
                raw[i + 1] = ((x * 7 + y) % (a_us + 1).max(1)) as u8;
                raw[i + 2] = ((x + y * 11) % (a_us + 1).max(1)) as u8;
                raw[i + 3] = a;
            }
        }
        l.pixels.copy_from_slice(&raw);
        let mut mask = RegionMask::new(67, 160);
        mask.insert(10, 5, 40, 1);
        mask.insert(11, 20, 60, 2);
        mask.insert(90, 10, 55, 1);
        let region = region_selection(mask, 67, 160);
        for (radius, clip) in [
            (2.0f32, None),
            (10.0, None),
            (10.0, Some(Selection::Rect(4, 20, 50, 120))),
            (3.0, Some(region)),
        ] {
            let mut actual = l.clone();
            let actual_dirty = gaussian_blur(&mut actual, radius, clip.as_ref());
            let (expected, expected_dirty) = reference_blur(&l, radius, clip.as_ref()).unwrap();
            assert_eq!(actual_dirty, expected_dirty, "radius {radius}");
            assert_eq!(raw_pixels(&actual), raw_pixels(&expected), "radius {radius}");
        }
    }

    #[test]
    fn brightness_contrast_lut_matches_reference_on_large_pattern() {
        let mut l = Layer::new(260, 260, "P");
        let mut raw = vec![0u8; l.pixels.len()];
        for y in 0..260usize {
            for x in 0..260usize {
                let i = (y * 260 + x) * 4;
                let a = if (x / 17 + y / 19) % 6 == 0 {
                    0
                } else if (x + y) % 5 == 0 {
                    1
                } else if (x * 3 + y) % 7 == 0 {
                    180
                } else {
                    255
                };
                let a_us = a as usize;
                raw[i] = ((x * 7 + y * 3) % (a_us + 1).max(1)) as u8;
                raw[i + 1] = ((x * 3 + y * 11) % (a_us + 1).max(1)) as u8;
                raw[i + 2] = ((x ^ y) % (a_us + 1).max(1)) as u8;
                raw[i + 3] = a;
            }
        }
        l.pixels.copy_from_slice(&raw);
        let mut expected = l.clone();
        let exp_dirty = reference_filter(&mut expected, None, |px| {
            let a = px[3];
            if a == 0 {
                return px;
            }
            let af = a as f32;
            let (r, g, b) = (
                px[0] as f32 * 255.0 / af,
                px[1] as f32 * 255.0 / af,
                px[2] as f32 * 255.0 / af,
            );
            let k = (15.0f32 + 100.0).powi(2) / 10000.0;
            let d = 20.0f32 * 2.55;
            let q = |v: f32| ((v - 127.5) * k + 127.5 + d).clamp(0.0, 255.0);
            f32_to_px(q(r), q(g), q(b), af, a)
        });
        let mut actual = l.clone();
        let act_dirty = adjust_brightness_contrast(&mut actual, 20.0, 15.0, None);
        assert_eq!(act_dirty, exp_dirty);
        assert_eq!(raw_pixels(&actual), raw_pixels(&expected));
    }

    fn pattern_layer(w: u32, h: u32) -> Layer {
        let mut l = Layer::new(w, h, "P");
        let mut raw = vec![0u8; l.pixels.len()];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let i = (y * w as usize + x) * 4;
                let a = if (x / 13 + y / 17) % 5 == 0 {
                    0
                } else if (x + y) % 4 == 0 {
                    180
                } else {
                    255
                };
                let a_us = a as usize;
                raw[i] = ((x * 7 + y * 3) % (a_us + 1).max(1)) as u8;
                raw[i + 1] = ((x * 3 + y * 11) % (a_us + 1).max(1)) as u8;
                raw[i + 2] = ((x ^ y) % (a_us + 1).max(1)) as u8;
                raw[i + 3] = a;
            }
        }
        l.pixels.copy_from_slice(&raw);
        l
    }

    fn owned_preview(src: &LayerPixels) -> LayerPixels {
        let mut preview = src.clone();
        preview.detach_directory();
        preview
    }

    fn dense_copy(src: &LayerPixels) -> LayerPixels {
        let mut raw = vec![0u8; src.len()];
        src.read_into(0, &mut raw);
        let mut out = LayerPixels::new(src.width() as u32, src.height() as u32);
        out.copy_from_slice(&raw);
        out
    }

    #[test]
    fn from_filters_match_in_place_on_pattern_with_clips() {
        let src = pattern_layer(131, 69);
        let mut mask = RegionMask::new(131, 69);
        mask.insert(20, 15, 60, 1);
        mask.insert(21, 30, 90, 2);
        mask.insert(40, 5, 120, 1);
        let region = region_selection(mask, 131, 69);
        let clips: [Option<Selection>; 3] = [
            None,
            Some(Selection::Rect(13, 9, 71, 43)),
            Some(region),
        ];
        for clip in clips.iter() {
            let clip_ref = clip.as_ref();

            let mut expected = src.clone();
            let exp_dirty = invert_colors(&mut expected, clip_ref);
            let mut dst = owned_preview(&src.pixels);
            let act_dirty = invert_colors_from(&src.pixels, &mut dst, clip_ref);
            assert_eq!(act_dirty, exp_dirty, "invert dirty");
            assert_eq!(dst, expected.pixels, "invert pixels");

            let mut expected = src.clone();
            let exp_dirty = desaturate(&mut expected, clip_ref);
            let mut dst = owned_preview(&src.pixels);
            let act_dirty = desaturate_from(&src.pixels, &mut dst, clip_ref);
            assert_eq!(act_dirty, exp_dirty, "desaturate dirty");
            assert_eq!(dst, expected.pixels, "desaturate pixels");

            let mut expected = src.clone();
            let exp_dirty = adjust_brightness_contrast(&mut expected, 20.0, 15.0, clip_ref);
            let mut dst = owned_preview(&src.pixels);
            let act_dirty =
                adjust_brightness_contrast_from(&src.pixels, &mut dst, 20.0, 15.0, clip_ref);
            assert_eq!(act_dirty, exp_dirty, "brightness dirty");
            assert_eq!(dst, expected.pixels, "brightness pixels");

            let mut expected = src.clone();
            let exp_dirty = adjust_hsl(&mut expected, 30.0, 10.0, -5.0, clip_ref);
            let mut dst = owned_preview(&src.pixels);
            let act_dirty =
                adjust_hsl_from(&src.pixels, &mut dst, 30.0, 10.0, -5.0, clip_ref);
            assert_eq!(act_dirty, exp_dirty, "hsl dirty");
            assert_eq!(dst, expected.pixels, "hsl pixels");

            for (radius, alpha_lock) in [(5.0f32, false), (10.0, false), (6.0, true)] {
                let mut expected = src.clone();
                expected.alpha_lock = alpha_lock;
                let exp_dirty = gaussian_blur(&mut expected, radius, clip_ref);
                let mut dst = owned_preview(&src.pixels);
                let act_dirty =
                    gaussian_blur_from(&src.pixels, &mut dst, alpha_lock, radius, clip_ref);
                assert_eq!(
                    act_dirty, exp_dirty,
                    "blur dirty r={radius} lock={alpha_lock}"
                );
                assert_eq!(
                    dst, expected.pixels,
                    "blur pixels r={radius} lock={alpha_lock}"
                );
            }
        }

        let large = pattern_layer(260, 260);
        let mut expected = large.clone();
        let exp_dirty = adjust_brightness_contrast(&mut expected, 20.0, 15.0, None);
        let mut dst = owned_preview(&large.pixels);
        let act_dirty = adjust_brightness_contrast_from(&large.pixels, &mut dst, 20.0, 15.0, None);
        assert_eq!(act_dirty, exp_dirty, "large lut brightness dirty");
        assert_eq!(dst, expected.pixels, "large lut brightness pixels");
    }

    #[test]
    fn from_filters_restore_stale_preview_on_identity_and_repeated_ticks() {
        let src = pattern_layer(131, 69);
        let mut mask = RegionMask::new(131, 69);
        mask.insert(20, 15, 60, 1);
        mask.insert(21, 30, 90, 2);
        let region = region_selection(mask, 131, 69);
        for clip in [None, Some(Selection::Rect(13, 9, 71, 43)), Some(region)] {
            let clip_ref = clip.as_ref();
            let mut dst = owned_preview(&src.pixels);

            let mut expected = src.clone();
            let exp_dirty = adjust_brightness_contrast(&mut expected, 40.0, 10.0, clip_ref);
            let act_dirty =
                adjust_brightness_contrast_from(&src.pixels, &mut dst, 40.0, 10.0, clip_ref);
            assert_eq!(act_dirty, exp_dirty);
            assert_eq!(dst, expected.pixels);

            assert_eq!(
                adjust_brightness_contrast_from(&src.pixels, &mut dst, 0.0, 0.0, clip_ref),
                None
            );
            assert_eq!(dst, src.pixels, "identity brightness restores src");

            let mut expected = src.clone();
            let exp_dirty = adjust_hsl(&mut expected, 30.0, 10.0, -5.0, clip_ref);
            let act_dirty =
                adjust_hsl_from(&src.pixels, &mut dst, 30.0, 10.0, -5.0, clip_ref);
            assert_eq!(act_dirty, exp_dirty);
            assert_eq!(dst, expected.pixels);

            assert_eq!(
                adjust_hsl_from(&src.pixels, &mut dst, 0.0, 0.0, 0.0, clip_ref),
                None
            );
            assert_eq!(dst, src.pixels, "identity hsl restores src");

            for radius in [4.0f32, 0.0, 2.0, 1.0] {
                let mut expected = src.clone();
                let exp_dirty = gaussian_blur(&mut expected, radius, clip_ref);
                let act_dirty =
                    gaussian_blur_from(&src.pixels, &mut dst, false, radius, clip_ref);
                assert_eq!(act_dirty, exp_dirty, "blur r={radius}");
                assert_eq!(dst, expected.pixels, "blur pixels r={radius}");
            }

            let empty = Selection::Rect(1000, 1000, 5, 5);
            let _ = adjust_brightness_contrast_from(&src.pixels, &mut dst, 30.0, 0.0, clip_ref);
            assert_eq!(
                adjust_brightness_contrast_from(&src.pixels, &mut dst, 30.0, 0.0, Some(&empty)),
                None
            );
            assert_eq!(dst, src.pixels, "empty selection restores src");
        }
    }

    #[test]
    fn apply_from_overwrites_unique_dst_tiles_in_place_without_cloning() {
        let mut src = Layer::new(256, 256, "P");
        let len = src.pixels.len();
        src.pixels.edit(0..len, |_, dst| {
            for (i, b) in dst.iter_mut().enumerate() {
                *b = (i as u8).wrapping_mul(31).wrapping_add(7);
            }
        });
        let ptrs = |p: &LayerPixels| -> Vec<usize> {
            p.tiles_all()
                .iter()
                .map(|t| Arc::as_ptr(t) as usize)
                .collect()
        };

        let mut dst = dense_copy(&src.pixels);
        let before_ptrs = ptrs(&dst);
        let mut expected = src.clone();
        let exp_dirty = adjust_brightness_contrast(&mut expected, 20.0, 10.0, None);
        let act_dirty = adjust_brightness_contrast_from(&src.pixels, &mut dst, 20.0, 10.0, None);
        assert_eq!(act_dirty, exp_dirty);
        assert_eq!(dst, expected.pixels);
        assert_eq!(
            ptrs(&dst),
            before_ptrs,
            "unique preview tiles must be overwritten in place"
        );

        let mut expected = src.clone();
        let exp_dirty = adjust_brightness_contrast(&mut expected, -15.0, 5.0, None);
        let act_dirty = adjust_brightness_contrast_from(&src.pixels, &mut dst, -15.0, 5.0, None);
        assert_eq!(act_dirty, exp_dirty);
        assert_eq!(dst, expected.pixels);
        assert_eq!(ptrs(&dst), before_ptrs, "second tick must not clone tiles");

        let mut blur_dst = dense_copy(&src.pixels);
        let blur_ptrs = ptrs(&blur_dst);
        let mut expected = src.clone();
        let exp_dirty = gaussian_blur(&mut expected, 2.0, None);
        let act_dirty = gaussian_blur_from(&src.pixels, &mut blur_dst, false, 2.0, None);
        assert_eq!(act_dirty, exp_dirty);
        assert_eq!(blur_dst, expected.pixels);
        assert_eq!(
            ptrs(&blur_dst),
            blur_ptrs,
            "blur must overwrite unique preview tiles in place"
        );

        let mut cow = src.pixels.clone();
        let _ = adjust_brightness_contrast_from(&src.pixels, &mut cow, 20.0, 0.0, None);
        let cow_ptrs = ptrs(&cow);
        let _ = adjust_brightness_contrast_from(&src.pixels, &mut cow, 30.0, 0.0, None);
        assert_eq!(ptrs(&cow), cow_ptrs, "subsequent ticks reuse detached tiles");
    }

    #[test]
    fn histogram_levels_and_curves_math_and_clipping() {
        // Build an 8x4 layer spanning midtones [40..200] plus a transparent border.
        let mut src = Layer::new(8, 4, "L");
        src.pixels.fill(0);
        for y in 0..4u32 {
            for x in 1..7u32 {
                let v = (40 + (x - 1) * 32) as u8;
                let idx = src.idx(x, y);
                src.pixels[idx..idx + 4].copy_from_slice(&[v, v / 2, 240 - v, 255]);
            }
        }
        let hist = compute_histogram(&src.pixels, None);
        assert_eq!(hist.total_pixels, 24);
        assert_eq!(hist.r[40], 4);
        assert_eq!(hist.r[200], 4);
        let (ab, aw) = hist.auto_levels(ToneChannel::Red);
        assert_eq!((ab, aw), (40, 200));

        // Levels identity shares tiles (no-op).
        let mut dst = src.pixels.clone();
        let dirty = adjust_levels_from(&src.pixels, &mut dst, &LevelsParams::default(), None);
        assert!(dirty.is_none());

        // Levels stretch red [40..200] -> [0..255] inside rect selection (1,0,3,4).
        let mut params = LevelsParams::default();
        params.r.in_black = 40;
        params.r.in_white = 200;
        let sel = Selection::Rect(1, 0, 3, 4);
        let dirty = adjust_levels_from(&src.pixels, &mut dst, &params, Some(&sel));
        assert!(dirty.is_some());
        let p_in = dst[src.idx(1, 0)..src.idx(1, 0) + 4].to_vec();
        assert_eq!(p_in[0], 0, "red 40 stretched to 0");
        let p_out = dst[src.idx(6, 0)..src.idx(6, 0) + 4].to_vec();
        assert_eq!(p_out[0], 200, "outside selection untouched");

        // Curves monotone cubic spline: S-curve stays strictly non-decreasing without overshoot.
        let s_curve = curve_points_to_lut(&[(0, 0), (64, 48), (192, 208), (255, 255)]);
        assert_eq!(s_curve[0], 0);
        assert_eq!(s_curve[64], 48);
        assert_eq!(s_curve[192], 208);
        assert_eq!(s_curve[255], 255);
        for w in s_curve.windows(2) {
            assert!(w[1] >= w[0], "S-curve must remain monotonic");
        }

        // Curves invert matches invert_colors.
        let mut inv_params = CurvesParams::default();
        inv_params.rgb = vec![(0, 255), (255, 0)];
        let mut inv_dst = src.pixels.clone();
        let dirty = adjust_curves_from(&src.pixels, &mut inv_dst, &inv_params, None);
        assert!(dirty.is_some());
        assert_eq!(inv_dst[src.idx(1, 0)], 255 - 40);
        assert_eq!(inv_dst[src.idx(0, 0) + 3], 0, "transparent pixels stay transparent");
    }

    #[test]
    fn gaussian_blur_large_radius_parity_symmetry_invariants_and_accuracy() {
        let src = pattern_layer(149, 137);
        let mut mask = RegionMask::new(149, 137);
        mask.insert(15, 10, 80, 1);
        mask.insert(64, 30, 120, 2);
        mask.insert(110, 5, 140, 1);
        let region = region_selection(mask, 149, 137);
        let clips: [Option<Selection>; 3] = [
            None,
            Some(Selection::Rect(17, 13, 95, 89)),
            Some(region),
        ];

        for clip in &clips {
            let clip_ref = clip.as_ref();
            let mut preview = owned_preview(&src.pixels);
            for (radius, alpha_lock) in [
                (10.5f32, false),
                (16.0, false),
                (32.0, false),
                (18.5, true),
                (0.0, false),
                (12.0, false),
            ] {
                let mut expected = src.clone();
                expected.alpha_lock = alpha_lock;
                let exp_dirty = gaussian_blur(&mut expected, radius, clip_ref);
                let act_dirty =
                    gaussian_blur_from(&src.pixels, &mut preview, alpha_lock, radius, clip_ref);
                assert_eq!(
                    act_dirty, exp_dirty,
                    "large blur dirty r={radius} lock={alpha_lock}"
                );
                assert_eq!(
                    preview, expected.pixels,
                    "large blur pixels r={radius} lock={alpha_lock}"
                );
                assert_premul_invariant(&expected);
            }
        }

        // Unique preview tiles must be reused in place without reallocation.
        let mut reuse_dst = dense_copy(&src.pixels);
        let before_ptrs: Vec<usize> = reuse_dst
            .tiles_all()
            .iter()
            .map(|t| Arc::as_ptr(t) as usize)
            .collect();
        let _ = gaussian_blur_from(&src.pixels, &mut reuse_dst, false, 24.0, None);
        let after_ptrs: Vec<usize> = reuse_dst
            .tiles_all()
            .iter()
            .map(|t| Arc::as_ptr(t) as usize)
            .collect();
        assert_eq!(after_ptrs, before_ptrs, "large blur reuses unique tiles");

        // Uniform solid layers must be a no-op.
        for color in [[255, 255, 255, 255], [40, 80, 120, 200]] {
            let mut uniform = solid_layer(96, 96, color);
            assert_eq!(gaussian_blur(&mut uniform, 16.0, None), None);
            assert_eq!(gaussian_blur(&mut uniform, 32.0, None), None);
        }

        // Symmetry around a centered square impulse.
        let mut sym = Layer::new(129, 129, "Sym");
        for y in 62..=66u32 {
            for x in 62..=66u32 {
                set_pixel(&mut sym, x, y, [255, 120, 40, 255]);
            }
        }
        let dirty = gaussian_blur(&mut sym, 24.0, None).unwrap();
        assert!(dirty.2 > 30 && dirty.3 > 30);
        assert_eq!(sym.pixel_premul(64, 44), sym.pixel_premul(64, 84));
        assert_eq!(sym.pixel_premul(44, 64), sym.pixel_premul(84, 64));
        assert_eq!(sym.pixel_premul(44, 64), sym.pixel_premul(64, 44));
        assert_premul_invariant(&sym);

        // Edge dimensions: 1x1 and tiny canvas with radius larger than canvas.
        let mut one = solid_layer(1, 1, [100, 50, 25, 200]);
        assert_eq!(gaussian_blur(&mut one, 32.0, None), None);
        let mut tiny = pattern_layer(7, 5);
        let mut tiny_dst = owned_preview(&tiny.pixels);
        let tiny_dirty_from = gaussian_blur_from(&tiny.pixels, &mut tiny_dst, false, 80.0, None);
        let tiny_dirty = gaussian_blur(&mut tiny, 80.0, None);
        assert_eq!(tiny_dirty_from, tiny_dirty);
        assert_eq!(tiny_dst, tiny.pixels);

        // Close match to exact reference Gaussian across the transition radius.
        let step = {
            let mut l = Layer::new(128, 128, "Step");
            for y in 0..128u32 {
                for x in 0..128u32 {
                    let px = if x < 64 {
                        [240, 60, 20, 255]
                    } else {
                        [20, 180, 240, 255]
                    };
                    set_pixel(&mut l, x, y, px);
                }
            }
            l
        };
        for radius in [10.5f32, 16.0, 24.0] {
            let mut fast = step.clone();
            let _ = gaussian_blur(&mut fast, radius, None);
            let (exact, _) = reference_blur(&step, radius, None).unwrap();
            let a = raw_pixels(&fast);
            let b = raw_pixels(&exact);
            let mut max_diff = 0u8;
            let mut sum_diff = 0u64;
            for (&x, &y) in a.iter().zip(b.iter()) {
                let d = x.abs_diff(y);
                max_diff = max_diff.max(d);
                sum_diff += d as u64;
            }
            let mean_diff = sum_diff as f64 / a.len() as f64;
            assert!(
                max_diff <= 4 && mean_diff < 0.5,
                "radius {radius}: max_diff={max_diff}, mean_diff={mean_diff:.3}"
            );
        }
    }
}
