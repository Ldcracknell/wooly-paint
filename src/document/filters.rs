use super::pixels::{compact_tile, LayerPixels, Tile, SIDE};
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
    for rx in kr_u..right_start {
        let window = &src_row[rx - kr_u..=rx + kr_u];
        let mut o = [0.0f32; 4];
        for (&s, &w) in window.iter().zip(k.iter()) {
            for c in 0..4 {
                o[c] += s[c] * w;
            }
        }
        out_row[rx] = o;
    }
    for (rx, out) in out_row.iter_mut().enumerate().skip(right_start) {
        *out = clamp_edge(rx);
    }
}

#[allow(clippy::too_many_arguments)]
fn blur_pixel(
    rx: usize,
    alpha_lock: bool,
    old_row: &[u8],
    blur_px: [f32; 4],
    new_row: &mut [u8],
    changed_runs: &mut Vec<(usize, usize)>,
    run_start: &mut Option<usize>,
) {
    let old_px = &old_row[rx * 4..rx * 4 + 4];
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
    new_row[rx * 4..rx * 4 + 4].copy_from_slice(&new_px);
    if new_px != [old_px[0], old_px[1], old_px[2], old_px[3]] {
        if run_start.is_none() {
            *run_start = Some(rx);
        }
    } else if let Some(s) = run_start.take() {
        changed_runs.push((s, rx));
    }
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
    const VERT_BLOCK: usize = 64;
    let max_rows = wh.min(STRIP_ROWS + 2 * kr_u);
    let mut horiz = vec![[0.0f32; 4]; max_rows * ww];
    let mut vert = vec![[0.0f32; 4]; ch.min(STRIP_ROWS) * cw];
    let mut old_row = vec![0u8; cw * 4];
    let mut new_row = vec![0u8; cw * 4];
    let mut changed_runs: Vec<(usize, usize)> = Vec::new();
    let mut bounds: Option<DirtyRect> = None;
    let cols = l.width.div_ceil(SIDE as u32) as usize;
    let alpha_lock = l.alpha_lock;
    let region_mask = match clip {
        Some(Selection::Region { mask, .. }) => Some(mask.as_ref()),
        _ => None,
    };

    let mut prev_need_end = 0usize;
    let mut strip_start = 0usize;
    while strip_start < ch {
        let strip_len = (ch - strip_start).min(STRIP_ROWS);
        let need_start = (oy0 + strip_start).saturating_sub(kr_u);
        let need_end = (oy0 + strip_start + strip_len + kr_u).min(wh);
        let compute_start = if strip_start == 0 {
            need_start
        } else {
            prev_need_end.max(need_start)
        };
        if need_end > compute_start {
            let pixels = &l.pixels;
            let mut yy_start = compute_start;
            while yy_start < need_end {
                let slot = yy_start % max_rows;
                let rows = (need_end - yy_start).min(max_rows - slot);
                let dst = &mut horiz[slot * ww..(slot + rows) * ww];
                dst.par_chunks_mut(ww).enumerate().for_each_init(
                    || vec![[0.0f32; 4]; ww],
                    |src_row, (r, out_row)| {
                        let yy = yy_start + r;
                        let wy = wy0 as usize + yy;
                        let mut filled = 0usize;
                        pixels.row(wy, wx0 as usize..wx1 as usize, true, |col, span| {
                            let base = col - wx0 as usize;
                            if base > filled {
                                src_row[filled..base].fill([0.0f32; 4]);
                            }
                            let (chunks, _) = span.as_chunks::<4>();
                            for (dst_px, px) in
                                src_row[base..base + chunks.len()].iter_mut().zip(chunks)
                            {
                                *dst_px =
                                    [px[0] as f32, px[1] as f32, px[2] as f32, px[3] as f32];
                            }
                            filled = base + span.len() / 4;
                        });
                        if filled < ww {
                            src_row[filled..ww].fill([0.0f32; 4]);
                        }
                        convolve_row(src_row, out_row, &k, kr_u, kr);
                    },
                );
                yy_start += rows;
            }
        }
        prev_need_end = need_end;

        vert[..strip_len * cw]
            .par_chunks_mut(cw)
            .enumerate()
            .for_each(|(ry, out_row)| {
                let window_row = oy0 + strip_start + ry;
                for (bx, block) in out_row.chunks_mut(VERT_BLOCK).enumerate() {
                    let bx0 = bx * VERT_BLOCK;
                    let wx = ox0 + bx0;
                    let len = block.len();
                    let first_yy = (window_row as i32 - kr).clamp(0, wh as i32 - 1) as usize;
                    let off = (first_yy % max_rows) * ww + wx;
                    let w0 = k[0];
                    for (o, s) in block.iter_mut().zip(&horiz[off..off + len]) {
                        *o = [s[0] * w0, s[1] * w0, s[2] * w0, s[3] * w0];
                    }
                    for (idx, &w) in k.iter().enumerate().skip(1) {
                        let d = -kr + idx as i32;
                        let yy = (window_row as i32 + d).clamp(0, wh as i32 - 1) as usize;
                        let off = (yy % max_rows) * ww + wx;
                        let src = &horiz[off..off + len];
                        for (o, s) in block.iter_mut().zip(src) {
                            for c in 0..4 {
                                o[c] += s[c] * w;
                            }
                        }
                    }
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
            match region_mask {
                Some(mask) => {
                    for (a, b, _) in mask.spans(y as usize, cx0 as usize, cx1 as usize) {
                        let rx0 = a - cx0 as usize;
                        let rx1 = b - cx0 as usize;
                        let mut run_start = None;
                        for rx in rx0..rx1 {
                            blur_pixel(
                                rx,
                                alpha_lock,
                                &old_row,
                                vert[ry * cw + rx],
                                &mut new_row,
                                &mut changed_runs,
                                &mut run_start,
                            );
                        }
                        if let Some(s) = run_start.take() {
                            changed_runs.push((s, rx1));
                        }
                    }
                }
                None => {
                    let mut run_start = None;
                    for rx in 0..cw {
                        blur_pixel(
                            rx,
                            alpha_lock,
                            &old_row,
                            vert[ry * cw + rx],
                            &mut new_row,
                            &mut changed_runs,
                            &mut run_start,
                        );
                    }
                    if let Some(s) = run_start.take() {
                        changed_runs.push((s, cw));
                    }
                }
            }
            for (a, b) in changed_runs.iter().copied() {
                let byte_start = row_start + (cx0 as usize + a) * 4;
                let byte_end = row_start + (cx0 as usize + b) * 4;
                let mut cursor = a * 4;
                l.pixels.edit(byte_start..byte_end, |_, span| {
                    span.copy_from_slice(&new_row[cursor..cursor + span.len()]);
                    cursor += span.len();
                });
                bounds = union_dirty(
                    bounds,
                    Some((cx0 + a as i32, y, (b - a) as i32, 1)),
                );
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

#[allow(clippy::too_many_arguments)]
fn write_blur_row_segment(
    src: &LayerPixels,
    dst: &mut LayerPixels,
    y: usize,
    seg_x0: usize,
    seg_x1: usize,
    cx0: usize,
    old_row: &[u8],
    new_row: &[u8],
) {
    let layer_width = src.width();
    let cols = layer_width.div_ceil(SIDE);
    let mut col = seg_x0;
    while col < seg_x1 {
        let tc = col / SIDE;
        let tile_x = tc * SIDE;
        let tile_w = (layer_width - tile_x).min(SIDE);
        let within = col - tile_x;
        let n = (SIDE - within).min(seg_x1 - col).min(tile_w - within);
        let tile_idx = (y / SIDE) * cols + tc;
        let base = (col - cx0) * 4;
        let len = n * 4;
        let changed = new_row[base..base + len] != old_row[base..base + len];
        if changed || !dst.same_tile(src, tile_idx) {
            let bytes = &new_row[base..base + len];
            let byte_start = (y * layer_width + col) * 4;
            let mut cursor = 0usize;
            dst.edit(byte_start..byte_start + len, |_, span| {
                span.copy_from_slice(&bytes[cursor..cursor + span.len()]);
                cursor += span.len();
            });
        }
        col += n;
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

    let kr = (radius * 2.5).ceil().clamp(1.0, 64.0) as i32;
    let wx0 = (cx0 - kr).max(0);
    let wy0 = (cy0 - kr).max(0);
    let wx1 = (cx1 + kr).min(lw);
    let wy1 = (cy1 + kr).min(lh);
    let ww = (wx1 - wx0) as usize;
    let wh = (wy1 - wy0) as usize;

    let mut any_nonzero = false;
    for wy in wy0..wy1 {
        src.row(wy as usize, wx0 as usize..wx1 as usize, true, |_, span| {
            if span.as_chunks::<4>().0.iter().any(|px| px[3] != 0) {
                any_nonzero = true;
            }
        });
        if any_nonzero {
            break;
        }
    }
    if !any_nonzero {
        return restore_from(src, dst, clip);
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
    const VERT_BLOCK: usize = 64;
    let max_rows = wh.min(STRIP_ROWS + 2 * kr_u);
    let mut horiz = vec![[0.0f32; 4]; max_rows * ww];
    let mut vert = vec![[0.0f32; 4]; ch.min(STRIP_ROWS) * cw];
    let mut old_row = vec![0u8; cw * 4];
    let mut new_row = vec![0u8; cw * 4];
    let mut changed_runs: Vec<(usize, usize)> = Vec::new();
    let mut bounds: Option<DirtyRect> = None;
    let region_mask = match clip {
        Some(Selection::Region { mask, .. }) => Some(mask.as_ref()),
        _ => None,
    };

    let mut prev_need_end = 0usize;
    let mut strip_start = 0usize;
    while strip_start < ch {
        let strip_len = (ch - strip_start).min(STRIP_ROWS);
        let need_start = (oy0 + strip_start).saturating_sub(kr_u);
        let need_end = (oy0 + strip_start + strip_len + kr_u).min(wh);
        let compute_start = if strip_start == 0 {
            need_start
        } else {
            prev_need_end.max(need_start)
        };
        if need_end > compute_start {
            let mut yy_start = compute_start;
            while yy_start < need_end {
                let slot = yy_start % max_rows;
                let rows = (need_end - yy_start).min(max_rows - slot);
                let dst_rows = &mut horiz[slot * ww..(slot + rows) * ww];
                dst_rows.par_chunks_mut(ww).enumerate().for_each_init(
                    || vec![[0.0f32; 4]; ww],
                    |src_row, (r, out_row)| {
                        let yy = yy_start + r;
                        let wy = wy0 as usize + yy;
                        let mut filled = 0usize;
                        src.row(wy, wx0 as usize..wx1 as usize, true, |col, span| {
                            let base = col - wx0 as usize;
                            if base > filled {
                                src_row[filled..base].fill([0.0f32; 4]);
                            }
                            let (chunks, _) = span.as_chunks::<4>();
                            for (dst_px, px) in
                                src_row[base..base + chunks.len()].iter_mut().zip(chunks)
                            {
                                *dst_px =
                                    [px[0] as f32, px[1] as f32, px[2] as f32, px[3] as f32];
                            }
                            filled = base + span.len() / 4;
                        });
                        if filled < ww {
                            src_row[filled..ww].fill([0.0f32; 4]);
                        }
                        convolve_row(src_row, out_row, &k, kr_u, kr);
                    },
                );
                yy_start += rows;
            }
        }
        prev_need_end = need_end;

        vert[..strip_len * cw]
            .par_chunks_mut(cw)
            .enumerate()
            .for_each(|(ry, out_row)| {
                let window_row = oy0 + strip_start + ry;
                for (bx, block) in out_row.chunks_mut(VERT_BLOCK).enumerate() {
                    let bx0 = bx * VERT_BLOCK;
                    let wx = ox0 + bx0;
                    let len = block.len();
                    let first_yy = (window_row as i32 - kr).clamp(0, wh as i32 - 1) as usize;
                    let off = (first_yy % max_rows) * ww + wx;
                    let w0 = k[0];
                    for (o, s) in block.iter_mut().zip(&horiz[off..off + len]) {
                        *o = [s[0] * w0, s[1] * w0, s[2] * w0, s[3] * w0];
                    }
                    for (idx, &w) in k.iter().enumerate().skip(1) {
                        let d = -kr + idx as i32;
                        let yy = (window_row as i32 + d).clamp(0, wh as i32 - 1) as usize;
                        let off = (yy % max_rows) * ww + wx;
                        let src = &horiz[off..off + len];
                        for (o, s) in block.iter_mut().zip(src) {
                            for c in 0..4 {
                                o[c] += s[c] * w;
                            }
                        }
                    }
                }
            });

        for ry in 0..strip_len {
            let y = cy0 + (strip_start + ry) as i32;
            src.row(y as usize, cx0 as usize..cx1 as usize, false, |col, span| {
                let base = (col - cx0 as usize) * 4;
                old_row[base..base + span.len()].copy_from_slice(span);
            });
            changed_runs.clear();
            match region_mask {
                Some(mask) => {
                    for (a, b, _) in mask.spans(y as usize, cx0 as usize, cx1 as usize) {
                        let rx0 = a - cx0 as usize;
                        let rx1 = b - cx0 as usize;
                        let mut run_start = None;
                        for rx in rx0..rx1 {
                            blur_pixel(
                                rx,
                                alpha_lock,
                                &old_row,
                                vert[ry * cw + rx],
                                &mut new_row,
                                &mut changed_runs,
                                &mut run_start,
                            );
                        }
                        if let Some(s) = run_start.take() {
                            changed_runs.push((s, rx1));
                        }
                    }
                }
                None => {
                    let mut run_start = None;
                    for rx in 0..cw {
                        blur_pixel(
                            rx,
                            alpha_lock,
                            &old_row,
                            vert[ry * cw + rx],
                            &mut new_row,
                            &mut changed_runs,
                            &mut run_start,
                        );
                    }
                    if let Some(s) = run_start.take() {
                        changed_runs.push((s, cw));
                    }
                }
            }
            match region_mask {
                Some(mask) => {
                    for (a, b, _) in mask.spans(y as usize, cx0 as usize, cx1 as usize) {
                        write_blur_row_segment(
                            src,
                            dst,
                            y as usize,
                            a,
                            b,
                            cx0 as usize,
                            &old_row,
                            &new_row,
                        );
                    }
                }
                None => {
                    write_blur_row_segment(
                        src,
                        dst,
                        y as usize,
                        cx0 as usize,
                        cx1 as usize,
                        cx0 as usize,
                        &old_row,
                        &new_row,
                    );
                }
            }
            for (a, b) in changed_runs.iter().copied() {
                bounds = union_dirty(
                    bounds,
                    Some((cx0 + a as i32, y, (b - a) as i32, 1)),
                );
            }
        }
        strip_start += strip_len;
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
}
