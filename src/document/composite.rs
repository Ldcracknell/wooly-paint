use super::layer::{BlendMode, Layer};
use super::pixels::{SIDE, TILE_BYTES};
use rayon::prelude::*;

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
mod simd;

/// Exact `round(x / 255.0)` for all `x in 0..=65025` (`255 * 255`), avoiding integer division.
#[inline(always)]
pub(crate) fn div255(x: u32) -> u32 {
    let t = x + 128;
    (t + (t >> 8)) >> 8
}

/// Composite visible layers bottom → top into premultiplied RGBA8 (same size as document).
pub fn composite_layers(width: u32, height: u32, layers: &[Layer]) -> Vec<u8> {
    let len = width as usize * height as usize * 4;
    let mut out = vec![0u8; len];
    composite_layers_from_below_region_inner(
        &mut out,
        width,
        height,
        layers,
        0,
        None,
        (0, 0, width as i32, height as i32),
        true,
    );
    out
}

/// Composite into `out` (length must be `width * height * 4`). Reuses allocation.
pub fn composite_layers_into(out: &mut [u8], width: u32, height: u32, layers: &[Layer]) {
    composite_layers_from_below_region_inner(
        out,
        width,
        height,
        layers,
        0,
        None,
        (0, 0, width as i32, height as i32),
        false,
    );
}

/// Composite only layers with indices `0..prefix_len` (i.e. strictly below `active_layer` when
/// `prefix_len == active_layer`).
pub fn composite_layers_prefix_into(
    out: &mut [u8],
    width: u32,
    height: u32,
    layers: &[Layer],
    prefix_len: usize,
) {
    let end = prefix_len.min(layers.len());
    composite_layers_into(out, width, height, &layers[..end]);
}

/// `below` must equal the composite of the layers strictly below `active` (or `None` when no
/// visible layers exist below `active`). Copies/zeros it into `out`, then blends `layers[active]`
/// and every layer above.
pub fn composite_layers_from_below_into(
    out: &mut [u8],
    width: u32,
    height: u32,
    layers: &[Layer],
    active: usize,
    below: Option<&[u8]>,
) {
    composite_layers_from_below_region_into(
        out,
        width,
        height,
        layers,
        active,
        below,
        (0, 0, width as i32, height as i32),
    );
}

fn clipped_region(
    width: u32,
    height: u32,
    rect: (i32, i32, i32, i32),
) -> Option<(usize, usize, usize, usize)> {
    let (x, y, w, h) = rect;
    let w_max = i64::from(width);
    let h_max = i64::from(height);
    let x0 = i64::from(x).clamp(0, w_max);
    let y0 = i64::from(y).clamp(0, h_max);
    let x1 = (i64::from(x) + i64::from(w)).clamp(0, w_max);
    let y1 = (i64::from(y) + i64::from(h)).clamp(0, h_max);
    if x1 <= x0 || y1 <= y0 {
        None
    } else {
        Some((
            x0 as usize,
            y0 as usize,
            (x1 - x0) as usize,
            (y1 - y0) as usize,
        ))
    }
}

#[derive(Clone, Copy)]
struct ActiveLayer<'a> {
    layer: &'a Layer,
    op: f32,
    op_q: u32,
    blend: BlendMode,
}

#[inline]
fn active_layer(layer: &Layer) -> Option<ActiveLayer<'_>> {
    if !layer.visible || layer.opacity <= 0.0 {
        return None;
    }
    let op = layer.opacity.clamp(0.0, 1.0);
    let op_q = (op * 255.0 + 0.5) as u32;
    if layer.blend == BlendMode::Normal && op_q == 0 {
        return None;
    }
    Some(ActiveLayer {
        layer,
        op,
        op_q,
        blend: layer.blend,
    })
}

/// Recompute one document rectangle from a cached "below active layer" composite (`None` when no
/// visible layers exist below `active`).
pub fn composite_layers_from_below_region_into(
    out: &mut [u8],
    width: u32,
    height: u32,
    layers: &[Layer],
    active: usize,
    below: Option<&[u8]>,
    rect: (i32, i32, i32, i32),
) {
    composite_layers_from_below_region_inner(
        out, width, height, layers, active, below, rect, false,
    );
}

#[allow(clippy::too_many_arguments)]
fn composite_layers_from_below_region_inner(
    out: &mut [u8],
    width: u32,
    height: u32,
    layers: &[Layer],
    active: usize,
    below: Option<&[u8]>,
    rect: (i32, i32, i32, i32),
    out_zeroed: bool,
) {
    let len = width as usize * height as usize * 4;
    assert_eq!(out.len(), len);
    if let Some(b) = below {
        assert_eq!(b.len(), len);
    }
    let Some((x, y, rw, rh)) = clipped_region(width, height, rect) else {
        return;
    };
    let stride = width as usize * 4;
    let row_bytes = rw * 4;

    // Finish all layers of a row while the destination is hot. Tile fragments
    // index the full scanline, including when the dirty rect starts mid-tile.
    let active_layers: Vec<ActiveLayer<'_>> = layers[active.min(layers.len())..]
        .iter()
        .filter_map(active_layer)
        .collect();
    if active_layers.is_empty() {
        if let Some(below) = below {
            if x == 0 && row_bytes == stride {
                let start = y * stride;
                out[start..start + rh * stride].copy_from_slice(&below[start..start + rh * stride]);
            } else {
                for row in y..y + rh {
                    let start = row * stride + x * 4;
                    out[start..start + row_bytes].copy_from_slice(&below[start..start + row_bytes]);
                }
            }
        } else if !out_zeroed {
            if x == 0 && row_bytes == stride {
                let start = y * stride;
                out[start..start + rh * stride].fill(0);
            } else {
                for row in y..y + rh {
                    let start = row * stride + x * 4;
                    out[start..start + row_bytes].fill(0);
                }
            }
        }
        return;
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    let avx2 = std::is_x86_feature_detected!("avx2");
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    let avx2 = false;

    let render = |(row, dst): (usize, &mut [u8])| {
        let row = y + row;
        let region = &mut dst[x * 4..x * 4 + row_bytes];
        if let Some(below) = below {
            let start = row * stride + x * 4;
            region.copy_from_slice(&below[start..start + row_bytes]);
        } else if !out_zeroed {
            region.fill(0);
        }
        for desc in &active_layers {
            debug_assert_eq!((desc.layer.width, desc.layer.height), (width, height));
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            if avx2 {
                blend_layer_row_avx2(*desc, dst, row, x, rw);
                continue;
            }
            blend_layer_row_scalar(*desc, dst, row, x, rw);
        }
    };
    let cost: usize = active_layers
        .iter()
        .map(|desc| {
            if desc.blend == BlendMode::Normal {
                1
            } else if avx2 {
                2
            } else {
                4
            }
        })
        .sum();
    let work = rw * rh * cost.max(1);
    let parallel =
        rh >= 2 && ((rh >= 8 && work >= PAR_REGION_PIXELS) || work >= PAR_REGION_PIXELS * 4);
    let rows = &mut out[y * stride..(y + rh) * stride];
    if parallel {
        let row_cost = row_bytes * cost.max(1);
        let rows_per_chunk = (64 * 1024 / row_cost.max(1)).max(1);
        rows.par_chunks_mut(stride * rows_per_chunk)
            .enumerate()
            .for_each(|(chunk_idx, chunk)| {
                let base = chunk_idx * rows_per_chunk;
                for (ri, row_slice) in chunk.chunks_exact_mut(stride).enumerate() {
                    render((base + ri, row_slice));
                }
            });
    } else {
        rows.chunks_exact_mut(stride).enumerate().for_each(render);
    }
}

/// Active (visible, non-zero-opacity) layers in bottom → top order, with the
/// AVX2 capability resolved once. Reused across tiles by `composite_doc_tiles`.
pub(crate) struct ActiveLayers<'a> {
    layers: Vec<ActiveLayer<'a>>,
    avx2: bool,
}

impl<'a> ActiveLayers<'a> {
    pub(crate) fn new(layers: &'a [Layer]) -> Self {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        let avx2 = std::is_x86_feature_detected!("avx2");
        #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
        let avx2 = false;
        Self {
            layers: layers.iter().filter_map(active_layer).collect(),
            avx2,
        }
    }

    /// Composite one tile column (`x..x + tile_w`) of document rows `y0..y0 + rows`
    /// into `tile` (64×64 padded tile storage), using `row_buf` (length `width * 4`)
    /// as a reusable full-width scanline scratch buffer. Runs on the calling thread.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn composite_tile_band_into(
        &self,
        tile: &mut [u8; TILE_BYTES],
        row_buf: &mut [u8],
        width: u32,
        height: u32,
        x: usize,
        y0: usize,
        rows: usize,
        tile_w: usize,
    ) {
        let stride = width as usize * 4;
        assert_eq!(row_buf.len(), stride);
        assert!(x + tile_w <= width as usize);
        assert!(y0 + rows <= height as usize);
        if rows == 0 || tile_w == 0 {
            return;
        }
        let row_bytes = tile_w * 4;
        let x_off = x * 4;
        if self.layers.is_empty() {
            for row in 0..rows {
                let dst_start = row * SIDE * 4;
                tile[dst_start..dst_start + row_bytes].fill(0);
            }
            return;
        }
        for row in 0..rows {
            let doc_row = y0 + row;
            row_buf[x_off..x_off + row_bytes].fill(0);
            for desc in &self.layers {
                debug_assert_eq!((desc.layer.width, desc.layer.height), (width, height));
                #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
                if self.avx2 {
                    blend_layer_row_avx2(*desc, row_buf, doc_row, x, tile_w);
                    continue;
                }
                blend_layer_row_scalar(*desc, row_buf, doc_row, x, tile_w);
            }
            let dst_start = row * SIDE * 4;
            tile[dst_start..dst_start + row_bytes]
                .copy_from_slice(&row_buf[x_off..x_off + row_bytes]);
        }
    }
}

/// Byte count threshold for Rayon parallelism (pixels are independent).
const PAR_BLEND_BYTES: usize = 256 * 1024 * 4;
/// Work threshold (pixels × layer cost) for parallel region blending.
const PAR_REGION_PIXELS: usize = 64 * 1024;

const MODE_MULTIPLY: u8 = 1;
const MODE_SCREEN: u8 = 2;
const MODE_OVERLAY: u8 = 3;
const MODE_DARKEN: u8 = 4;
const MODE_LIGHTEN: u8 = 5;
const MODE_SOFTLIGHT: u8 = 6;
const MODE_DIFFERENCE: u8 = 7;
const MODE_ADD: u8 = 8;

#[inline]
fn blend_layer_row_scalar(desc: ActiveLayer<'_>, dst: &mut [u8], row: usize, x: usize, rw: usize) {
    match desc.blend {
        BlendMode::Normal => desc.layer.pixels.row(row, x..x + rw, true, |col, src| {
            let d = &mut dst[col * 4..col * 4 + src.len()];
            blend_normal_scalar(d, src, desc.op_q);
        }),
        BlendMode::Multiply => {
            blend_scalar_mode_row::<MODE_MULTIPLY>(desc.layer, dst, row, x, rw, desc.op)
        }
        BlendMode::Screen => {
            blend_scalar_mode_row::<MODE_SCREEN>(desc.layer, dst, row, x, rw, desc.op)
        }
        BlendMode::Overlay => {
            blend_scalar_mode_row::<MODE_OVERLAY>(desc.layer, dst, row, x, rw, desc.op)
        }
        BlendMode::Darken => {
            blend_scalar_mode_row::<MODE_DARKEN>(desc.layer, dst, row, x, rw, desc.op)
        }
        BlendMode::Lighten => {
            blend_scalar_mode_row::<MODE_LIGHTEN>(desc.layer, dst, row, x, rw, desc.op)
        }
        BlendMode::SoftLight => {
            blend_scalar_mode_row::<MODE_SOFTLIGHT>(desc.layer, dst, row, x, rw, desc.op)
        }
        BlendMode::Difference => {
            blend_scalar_mode_row::<MODE_DIFFERENCE>(desc.layer, dst, row, x, rw, desc.op)
        }
        BlendMode::Add => blend_scalar_mode_row::<MODE_ADD>(desc.layer, dst, row, x, rw, desc.op),
    }
}

#[inline]
fn blend_scalar_mode_row<const TAG: u8>(
    layer: &Layer,
    dst: &mut [u8],
    row: usize,
    x: usize,
    rw: usize,
    op: f32,
) {
    layer.pixels.row(row, x..x + rw, true, |col, src| {
        let d = &mut dst[col * 4..col * 4 + src.len()];
        blend_scalar_mode::<TAG>(d, src, op);
    });
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[inline]
fn blend_layer_row_avx2(desc: ActiveLayer<'_>, dst: &mut [u8], row: usize, x: usize, rw: usize) {
    match desc.blend {
        // SAFETY: AVX2 support was checked once before the row loop.
        BlendMode::Normal => unsafe {
            if desc.op_q == 255 {
                simd::blend_normal_row_avx2::<true>(dst, desc.layer, row, x, rw, desc.op_q);
            } else {
                simd::blend_normal_row_avx2::<false>(dst, desc.layer, row, x, rw, desc.op_q);
            }
        },
        BlendMode::Multiply => unsafe {
            simd::blend_mode_row_avx2::<MODE_MULTIPLY>(dst, desc.layer, row, x, rw, desc.op);
        },
        BlendMode::Screen => unsafe {
            simd::blend_mode_row_avx2::<MODE_SCREEN>(dst, desc.layer, row, x, rw, desc.op);
        },
        BlendMode::Overlay => unsafe {
            simd::blend_mode_row_avx2::<MODE_OVERLAY>(dst, desc.layer, row, x, rw, desc.op);
        },
        BlendMode::Darken => unsafe {
            simd::blend_mode_row_avx2::<MODE_DARKEN>(dst, desc.layer, row, x, rw, desc.op);
        },
        BlendMode::Lighten => unsafe {
            simd::blend_mode_row_avx2::<MODE_LIGHTEN>(dst, desc.layer, row, x, rw, desc.op);
        },
        BlendMode::SoftLight => unsafe {
            simd::blend_mode_row_avx2::<MODE_SOFTLIGHT>(dst, desc.layer, row, x, rw, desc.op);
        },
        BlendMode::Difference => unsafe {
            simd::blend_mode_row_avx2::<MODE_DIFFERENCE>(dst, desc.layer, row, x, rw, desc.op);
        },
        BlendMode::Add => unsafe {
            simd::blend_mode_row_avx2::<MODE_ADD>(dst, desc.layer, row, x, rw, desc.op);
        },
    }
}

#[inline(always)]
fn blend_premul_normal_full_opacity_px(dst: &mut [u8; 4], src: &[u8; 4]) {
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
    let inv_sa = 255u32 - sa;
    dst[0] = (src[0] as u32 + div255(dst[0] as u32 * inv_sa)).min(255) as u8;
    dst[1] = (src[1] as u32 + div255(dst[1] as u32 * inv_sa)).min(255) as u8;
    dst[2] = (src[2] as u32 + div255(dst[2] as u32 * inv_sa)).min(255) as u8;
    dst[3] = (sa + div255(dst[3] as u32 * inv_sa)).min(255) as u8;
}

#[inline(always)]
fn blend_premul_normal_px(dst: &mut [u8; 4], src: &[u8; 4], op_q: u32) {
    let src_a = src[3] as u32;
    if src_a == 0 {
        return;
    }
    let sa = div255(src_a * op_q);
    if sa == 0 {
        return;
    }
    let sb = div255(src[0] as u32 * op_q);
    let sg = div255(src[1] as u32 * op_q);
    let sr = div255(src[2] as u32 * op_q);
    let inv_sa = 255u32 - sa;
    dst[0] = (sb + div255(dst[0] as u32 * inv_sa)).min(255) as u8;
    dst[1] = (sg + div255(dst[1] as u32 * inv_sa)).min(255) as u8;
    dst[2] = (sr + div255(dst[2] as u32 * inv_sa)).min(255) as u8;
    dst[3] = (sa + div255(dst[3] as u32 * inv_sa)).min(255) as u8;
}

#[inline]
fn blend_normal_slice(dst: &mut [u8], src: &[u8], op_q: u32) {
    if op_q == 0 {
        return;
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if dst.len().min(src.len()) >= 32 && std::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 is available; the kernel only loads/stores complete 32-byte chunks.
        unsafe {
            if op_q == 255 {
                simd::blend_avx2::<true>(dst, src, op_q);
            } else {
                simd::blend_avx2::<false>(dst, src, op_q);
            }
        }
        return;
    }
    blend_normal_scalar(dst, src, op_q);
}

#[inline]
fn blend_normal_scalar(dst: &mut [u8], src: &[u8], op_q: u32) {
    let (dst, _) = dst.as_chunks_mut::<4>();
    let (src, _) = src.as_chunks::<4>();
    if op_q == 255 {
        for (d, s) in dst.iter_mut().zip(src) {
            blend_premul_normal_full_opacity_px(d, s);
        }
    } else {
        for (d, s) in dst.iter_mut().zip(src) {
            blend_premul_normal_px(d, s, op_q);
        }
    }
}

#[inline(always)]
fn blend_channel<const TAG: u8>(cb: f32, cs: f32) -> f32 {
    match TAG {
        MODE_MULTIPLY => cb * cs,
        MODE_SCREEN => cb + cs - cb * cs,
        MODE_OVERLAY => {
            if cb <= 0.5 {
                2.0 * cb * cs
            } else {
                1.0 - 2.0 * (1.0 - cb) * (1.0 - cs)
            }
        }
        MODE_DARKEN => cb.min(cs),
        MODE_LIGHTEN => cb.max(cs),
        MODE_DIFFERENCE => (cb - cs).abs(),
        MODE_SOFTLIGHT => {
            if cs <= 0.5 {
                cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb)
            } else {
                let d = if cb <= 0.25 {
                    ((16.0 * cb - 12.0) * cb + 4.0) * cb
                } else {
                    cb.sqrt()
                };
                cb + (2.0 * cs - 1.0) * (d - cb)
            }
        }
        _ => unreachable!(),
    }
}

#[inline(always)]
fn blend_premul_multiply_add_px<const TAG: u8>(dst: &mut [u8; 4], src: &[u8; 4], op: f32) {
    if src[3] == 0 {
        return;
    }
    let sa = src[3] as f32 * op;
    if sa <= 0.0 {
        return;
    }
    let sr = src[0] as f32 * op;
    let sg = src[1] as f32 * op;
    let sb = src[2] as f32 * op;

    let dr = dst[0] as f32;
    let dg = dst[1] as f32;
    let db = dst[2] as f32;
    let da = dst[3] as f32;

    let (nr, ng, nb, na) = if TAG == MODE_ADD {
        (
            (sr + dr).min(255.0),
            (sg + dg).min(255.0),
            (sb + db).min(255.0),
            (sa + da).min(255.0),
        )
    } else {
        let as_ = sa / 255.0;
        let ad = da / 255.0;
        let inv_as = 1.0 - as_;
        let inv_ad = 1.0 - ad;
        let denom_s = 255.0 * as_;
        let denom_d = 255.0 * ad;
        let wa = 255.0 * as_ * ad;
        let (cs_r, cs_g, cs_b) = if as_ == 0.0 {
            (0.0, 0.0, 0.0)
        } else {
            (sr / denom_s, sg / denom_s, sb / denom_s)
        };
        let (cb_r, cb_g, cb_b) = if ad == 0.0 {
            (0.0, 0.0, 0.0)
        } else {
            (dr / denom_d, dg / denom_d, db / denom_d)
        };
        (
            sr * inv_ad + dr * inv_as + wa * blend_channel::<TAG>(cb_r, cs_r),
            sg * inv_ad + dg * inv_as + wa * blend_channel::<TAG>(cb_g, cs_g),
            sb * inv_ad + db * inv_as + wa * blend_channel::<TAG>(cb_b, cs_b),
            sa + da * inv_as,
        )
    };

    dst[0] = nr.round().clamp(0.0, 255.0) as u8;
    dst[1] = ng.round().clamp(0.0, 255.0) as u8;
    dst[2] = nb.round().clamp(0.0, 255.0) as u8;
    dst[3] = na.round().clamp(0.0, 255.0) as u8;
}

#[inline]
fn blend_scalar_mode<const TAG: u8>(dst: &mut [u8], src: &[u8], op: f32) {
    let len = dst.len().min(src.len());
    let (dst, _) = dst[..len].as_chunks_mut::<4>();
    let (src, _) = src[..len].as_chunks::<4>();
    for (d, s) in dst.iter_mut().zip(src) {
        blend_premul_multiply_add_px::<TAG>(d, s, op);
    }
}

#[inline]
fn blend_mode_slice<const TAG: u8>(dst: &mut [u8], src: &[u8], op: f32) {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if dst.len().min(src.len()) >= 32 && std::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 is available; the kernel only loads/stores complete 32-byte chunks.
        unsafe {
            simd::blend_mode_avx2::<TAG>(dst, src, op);
        }
        return;
    }
    blend_scalar_mode::<TAG>(dst, src, op);
}

#[inline]
fn blend_slice(dst: &mut [u8], src: &[u8], op: f32, op_q: u32, mode: BlendMode) {
    match mode {
        BlendMode::Normal => blend_normal_slice(dst, src, op_q),
        BlendMode::Multiply => blend_mode_slice::<MODE_MULTIPLY>(dst, src, op),
        BlendMode::Screen => blend_mode_slice::<MODE_SCREEN>(dst, src, op),
        BlendMode::Overlay => blend_mode_slice::<MODE_OVERLAY>(dst, src, op),
        BlendMode::Darken => blend_mode_slice::<MODE_DARKEN>(dst, src, op),
        BlendMode::Lighten => blend_mode_slice::<MODE_LIGHTEN>(dst, src, op),
        BlendMode::SoftLight => blend_mode_slice::<MODE_SOFTLIGHT>(dst, src, op),
        BlendMode::Difference => blend_mode_slice::<MODE_DIFFERENCE>(dst, src, op),
        BlendMode::Add => blend_mode_slice::<MODE_ADD>(dst, src, op),
    }
}

pub fn blend_layer_premul(dst: &mut [u8], src: &[u8], opacity: f32, mode: BlendMode) {
    let op = opacity.clamp(0.0, 1.0);
    let op_q = (op * 255.0 + 0.5) as u32;
    if op <= 0.0 || (mode == BlendMode::Normal && op_q == 0) {
        return;
    }
    if dst.len() >= PAR_BLEND_BYTES {
        const CHUNK: usize = 64 * 1024;
        dst.par_chunks_mut(CHUNK)
            .zip(src.par_chunks(CHUNK))
            .for_each(|(d, s)| blend_slice(d, s, op, op_q, mode));
    } else {
        blend_slice(dst, src, op, op_q, mode);
    }
}

/// Straight RGBA (unpremultiply). `premul` is premultiplied RGBA.
pub fn premul_to_straight_rgba(premul: &[u8]) -> Vec<u8> {
    let mut out = premul.to_vec();
    let full = premul.len() / 4 * 4;
    if full < out.len() {
        out[full..].fill(0);
    }
    unpremultiply_in_place(&mut out);
    out
}

/// Write straight RGBA into `dst` (same length as `premul`). Reuses `dst` allocation.
pub fn premul_to_straight_rgba_into(dst: &mut [u8], premul: &[u8]) {
    assert_eq!(dst.len(), premul.len());
    if dst.len() >= PAR_BLEND_BYTES {
        const CHUNK: usize = 64 * 1024;
        dst.par_chunks_mut(CHUNK)
            .zip(premul.par_chunks(CHUNK))
            .for_each(|(d, s)| {
                for (dp, sp) in d
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(s.as_chunks::<4>().0)
                {
                    *dp = *sp;
                    unpremultiply_pixel(dp);
                }
            });
    } else {
        let (dst, _) = dst.as_chunks_mut::<4>();
        for (d, s) in dst.iter_mut().zip(premul.as_chunks::<4>().0) {
            *d = *s;
            unpremultiply_pixel(d);
        }
    }
}

const fn unpremul_recip_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut a = 1u32;
    while a < 256 {
        table[a as usize] = (1u32 << 24).div_ceil(a);
        a += 1;
    }
    table
}

/// `ceil(2^24 / a)` per alpha: `floor((c * 255 + a / 2) / a)` equals
/// `(n * recip) >> 24` for every `a in 1..=255`, `c in 0..=255`.
static UNPREMUL_RECIP: [u32; 256] = unpremul_recip_table();

fn unpremultiply_pixel(px: &mut [u8; 4]) {
    let a = px[3] as u32;
    if a == 0 {
        px.fill(0);
    } else if a != 255 {
        let recip = u64::from(UNPREMUL_RECIP[a as usize]);
        let half = a / 2;
        for c in &mut px[..3] {
            let n = u64::from(*c as u32 * 255 + half);
            *c = ((n * recip) >> 24).min(255) as u8;
        }
    }
}

fn unpremultiply_chunk(chunk: &mut [u8]) {
    for px in chunk.as_chunks_mut::<4>().0 {
        unpremultiply_pixel(px);
    }
}

pub fn unpremultiply_in_place(pixels: &mut [u8]) {
    if pixels.len() >= PAR_BLEND_BYTES {
        const CHUNK: usize = 64 * 1024;
        pixels.par_chunks_mut(CHUNK).for_each(unpremultiply_chunk);
    } else {
        unpremultiply_chunk(pixels);
    }
}

/// Convert straight RGBA → premultiplied (for loading PNG into a layer).
pub fn straight_to_premul(straight: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(straight.len());
    let (pixels, tail) = straight.as_chunks::<4>();
    for px in pixels {
        let a = px[3] as u32;
        if a == 255 {
            out.extend_from_slice(px);
        } else {
            out.extend_from_slice(&[
                div255(px[0] as u32 * a) as u8,
                div255(px[1] as u32 * a) as u8,
                div255(px[2] as u32 * a) as u8,
                px[3],
            ]);
        }
    }
    out.extend_from_slice(tail);
    out
}

fn premultiply_chunk(chunk: &mut [u8]) {
    for px in chunk.as_chunks_mut::<4>().0 {
        let a = px[3] as u32;
        px[0] = div255(px[0] as u32 * a) as u8;
        px[1] = div255(px[1] as u32 * a) as u8;
        px[2] = div255(px[2] as u32 * a) as u8;
    }
}

pub fn premultiply_in_place(pixels: &mut [u8]) {
    if pixels.len() >= PAR_BLEND_BYTES {
        const CHUNK: usize = 64 * 1024;
        pixels.par_chunks_mut(CHUNK).for_each(premultiply_chunk);
    } else {
        premultiply_chunk(pixels);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::layer::Layer;

    #[test]
    fn div255_exact_for_all_byte_products() {
        for x in 0u32..=(255 * 255) {
            assert_eq!(div255(x), (x + 127) / 255, "mismatch at x={x}");
        }
    }

    #[test]
    fn normal_slice_matches_scalar_for_every_alpha_and_opacity() {
        let mut src = Vec::new();
        let mut dst = Vec::new();
        for a in 0..=255u8 {
            src.extend([a, a / 3, a.wrapping_mul(71).min(a), a]);
            dst.extend([255 - a, a.wrapping_mul(37), a, a.wrapping_mul(13)]);
        }
        for op_q in 0..=255 {
            let mut expected = dst.clone();
            let mut actual = dst.clone();
            blend_normal_scalar(&mut expected, &src, op_q);
            blend_normal_slice(&mut actual, &src, op_q);
            assert_eq!(actual, expected, "opacity={op_q}");
        }
    }

    #[test]
    fn normal_slice_matches_scalar_for_uniform_mixed_and_unaligned_tails() {
        let mut src = vec![11; 3];
        src.extend([0, 0, 0, 0].repeat(8));
        src.extend([211, 52, 23, 255].repeat(8));
        // Include hidden RGB and an alpha which can round to zero at partial opacity.
        src.extend(
            [
                [201, 22, 32, 0],
                [255, 0, 0, 1],
                [10, 0, 90, 128],
                [8, 2, 1, 255],
            ]
            .repeat(14)
            .into_iter()
            .flatten(),
        );
        let dst: Vec<u8> = (0..src.len() + 8).map(|i| (i * 91) as u8).collect();
        for op_q in [0, 1, 63, 127, 128, 199, 254, 255] {
            for len in 0..=src.len() - 3 {
                let src = &src[3..3 + len];
                let mut expected = dst.clone();
                let mut actual = dst.clone();
                blend_normal_scalar(&mut expected[5..5 + len], src, op_q);
                blend_normal_slice(&mut actual[5..5 + len], src, op_q);
                assert_eq!(actual, expected, "opacity={op_q}, bytes={len}");
            }
        }
    }

    #[test]
    fn normal_opacity_half_over_white() {
        let w = 1u32;
        let h = 1u32;
        let mut base = Layer::new(w, h, "base");
        base.pixels.copy_from_slice(&[255, 255, 255, 255]);
        let mut top = Layer::new(w, h, "top");
        top.pixels.copy_from_slice(&[128, 0, 0, 128]);
        top.opacity = 1.0;
        let layers = vec![base, top];
        let out = composite_layers(w, h, &layers);
        assert_eq!(out[0], 255);
        assert!((out[1] as i32 - 127).abs() <= 1);
        assert!((out[2] as i32 - 127).abs() <= 1);
        assert_eq!(out[3], 255);
    }

    #[test]
    fn incremental_from_below_matches_full_composite() {
        let w = 8u32;
        let h = 8u32;
        let mut bottom = Layer::new(w, h, "bottom");
        bottom.pixels[0..4].copy_from_slice(&[80, 0, 0, 128]);
        let mut top = Layer::new(w, h, "top");
        top.pixels.fill(0);
        let layers = vec![bottom, top];

        let mut below = vec![0u8; (w * h * 4) as usize];
        composite_layers_prefix_into(&mut below, w, h, &layers, 1);

        let mut layers_edited = layers.clone();
        layers_edited[1].pixels[16..20].copy_from_slice(&[0, 100, 0, 200]);

        let mut inc = vec![0u8; (w * h * 4) as usize];
        composite_layers_from_below_into(&mut inc, w, h, &layers_edited, 1, Some(&below));

        let mut full = vec![0u8; (w * h * 4) as usize];
        composite_layers_into(&mut full, w, h, &layers_edited);

        assert_eq!(inc, full);
    }

    #[test]
    fn incremental_region_from_below_matches_full_composite_region() {
        let w = 8u32;
        let h = 8u32;
        let mut bottom = Layer::new(w, h, "bottom");
        bottom.pixels.fill(0);
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                bottom.pixels[i..i + 4].copy_from_slice(&[40 + x as u8, 20 + y as u8, 0, 180]);
            }
        }
        let mut top = Layer::new(w, h, "top");
        top.pixels.fill(0);
        let layers = vec![bottom, top];

        let mut below = vec![0u8; (w * h * 4) as usize];
        composite_layers_prefix_into(&mut below, w, h, &layers, 1);

        let mut layers_edited = layers.clone();
        for y in 2..6 {
            for x in 1..5 {
                let i = ((y * w + x) * 4) as usize;
                layers_edited[1].pixels[i..i + 4].copy_from_slice(&[0, 120, 0, 160]);
            }
        }

        let mut region = below.clone();
        composite_layers_from_below_region_into(
            &mut region,
            w,
            h,
            &layers_edited,
            1,
            Some(&below),
            (1, 2, 4, 4),
        );

        let mut full = vec![0u8; (w * h * 4) as usize];
        composite_layers_into(&mut full, w, h, &layers_edited);
        for y in 2..6 {
            let start = ((y * w + 1) * 4) as usize;
            let end = ((y * w + 5) * 4) as usize;
            assert_eq!(&region[start..end], &full[start..end]);
        }
    }

    #[test]
    fn incremental_region_with_no_below_matches_full_composite() {
        let w = 8u32;
        let h = 8u32;
        let mut base = Layer::new(w, h, "base");
        for y in 1..5 {
            for x in 2..6 {
                let i = ((y * w + x) * 4) as usize;
                base.pixels[i..i + 4].copy_from_slice(&[100, 50, 20, 200]);
            }
        }
        let layers = vec![base];
        let mut region = vec![99u8; (w * h * 4) as usize];
        composite_layers_from_below_region_into(&mut region, w, h, &layers, 0, None, (2, 1, 4, 4));
        let full = composite_layers(w, h, &layers);
        for y in 1..5 {
            let start = ((y * w + 2) * 4) as usize;
            let end = ((y * w + 6) * 4) as usize;
            assert_eq!(&region[start..end], &full[start..end]);
        }
    }

    #[test]
    fn multiply_red_on_white() {
        let w = 1u32;
        let h = 1u32;
        let mut base = Layer::new(w, h, "base");
        base.pixels.copy_from_slice(&[255, 255, 255, 255]);
        let mut top = Layer::new(w, h, "top");
        top.pixels.copy_from_slice(&[255, 0, 0, 255]);
        top.blend = BlendMode::Multiply;
        let layers = vec![base, top];
        let out = composite_layers(w, h, &layers);
        assert_eq!(out[0..3].to_vec(), vec![255, 0, 0]);
    }

    #[test]
    fn multiply_over_transparent_preserves_source_color() {
        let w = 1u32;
        let h = 1u32;
        let base = Layer::new(w, h, "base");
        let mut top = Layer::new(w, h, "top");
        top.pixels.copy_from_slice(&[200, 50, 10, 255]);
        top.blend = BlendMode::Multiply;
        let layers = vec![base, top];
        let out = composite_layers(w, h, &layers);
        assert_eq!(out, vec![200, 50, 10, 255]);
    }

    #[test]
    fn add_preserves_premultiplied_invariant() {
        let w = 1u32;
        let h = 1u32;
        let mut base = Layer::new(w, h, "base");
        base.pixels.copy_from_slice(&[120, 0, 0, 120]);
        let mut top = Layer::new(w, h, "top");
        top.pixels.copy_from_slice(&[120, 0, 0, 120]);
        top.blend = BlendMode::Add;
        let layers = vec![base, top];
        let out = composite_layers(w, h, &layers);
        assert!(out[0] <= out[3], "premul violated: {:?}", out);
        assert_eq!(out, vec![240, 0, 0, 240]);
    }

    fn composite_pair(dst: [u8; 4], src: [u8; 4], mode: BlendMode) -> Vec<u8> {
        let mut base = Layer::new(1, 1, "base");
        base.pixels.copy_from_slice(&dst);
        let mut top = Layer::new(1, 1, "top");
        top.pixels.copy_from_slice(&src);
        top.blend = mode;
        composite_layers(1, 1, &[base, top])
    }

    #[test]
    fn non_normal_blend_modes_match_known_values() {
        let blue = [0, 0, 255, 255];
        let red = [255, 0, 0, 255];
        assert_eq!(
            composite_pair(blue, red, BlendMode::Screen),
            vec![255, 0, 255, 255]
        );
        assert_eq!(
            composite_pair(blue, red, BlendMode::Multiply),
            vec![0, 0, 0, 255]
        );
        assert_eq!(
            composite_pair(blue, red, BlendMode::Overlay),
            vec![0, 0, 255, 255]
        );
        assert_eq!(
            composite_pair(blue, red, BlendMode::Darken),
            vec![0, 0, 0, 255]
        );
        assert_eq!(
            composite_pair(blue, red, BlendMode::Lighten),
            vec![255, 0, 255, 255]
        );
        assert_eq!(
            composite_pair(blue, red, BlendMode::Difference),
            vec![255, 0, 255, 255]
        );
        // SoftLight: white over mid-gray brightens to ~181; black over mid-gray darkens to ~64.
        assert_eq!(
            composite_pair(
                [128, 128, 128, 255],
                [255, 255, 255, 255],
                BlendMode::SoftLight
            ),
            vec![181, 181, 181, 255]
        );
        assert_eq!(
            composite_pair([128, 128, 128, 255], [0, 0, 0, 255], BlendMode::SoftLight),
            vec![64, 64, 64, 255]
        );
    }

    #[test]
    fn non_normal_blend_modes_handle_semi_transparent_pixels() {
        // 50% premultiplied red destination, 50% premultiplied blue source.
        let dst = [128, 0, 0, 128];
        let src = [0, 0, 128, 128];
        assert_eq!(
            composite_pair(dst, src, BlendMode::Screen),
            vec![128, 0, 128, 192]
        );
        assert_eq!(
            composite_pair(dst, src, BlendMode::Multiply),
            vec![64, 0, 64, 192]
        );
        assert_eq!(
            composite_pair(dst, src, BlendMode::Overlay),
            vec![128, 0, 64, 192]
        );
        assert_eq!(
            composite_pair(dst, src, BlendMode::Difference),
            vec![128, 0, 128, 192]
        );
        assert_eq!(
            composite_pair(dst, src, BlendMode::Darken),
            vec![64, 0, 64, 192]
        );
        assert_eq!(
            composite_pair(dst, src, BlendMode::Lighten),
            vec![128, 0, 128, 192]
        );
        assert_eq!(
            composite_pair(dst, src, BlendMode::SoftLight),
            vec![128, 0, 64, 192]
        );
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    #[test]
    fn avx2_kernel_matches_scalar_when_supported() {
        if !std::is_x86_feature_detected!("avx2") {
            return;
        }
        let mut src = Vec::new();
        for i in 0..64u32 {
            let a = (i * 37) as u8;
            src.extend_from_slice(&[a / 5, a / 3, a, a]);
        }
        let dst: Vec<u8> = (0..src.len()).map(|i| (i * 91 + 7) as u8).collect();
        for op_q in [0, 1, 63, 127, 128, 199, 254, 255] {
            for len in [0usize, 3, 31, 32, 33, 64, 96] {
                let src = &src[..len.min(src.len())];
                let mut expected = dst[..src.len()].to_vec();
                let mut actual = expected.clone();
                blend_normal_scalar(&mut expected, src, op_q);
                // SAFETY: AVX2 support checked above; the kernel handles tails via scalar.
                unsafe {
                    simd::blend_avx2::<false>(&mut actual, src, op_q);
                }
                assert_eq!(actual, expected, "opacity={op_q}, bytes={len}");
            }
            let mut expected = dst.clone();
            let mut actual = dst.clone();
            blend_normal_scalar(&mut expected, &src, 255);
            // SAFETY: AVX2 support checked above.
            unsafe {
                simd::blend_avx2::<true>(&mut actual, &src, 255);
            }
            assert_eq!(actual, expected, "full opacity");
        }
    }

    /// CPU reference of the compacted composite.wgsl layer loop.
    fn wgsl_reference_composite(layers: &[Layer]) -> Vec<u8> {
        let Some(first) = layers.first() else {
            return Vec::new();
        };
        let w = first.width as usize;
        let h = first.height as usize;
        let mut out = vec![0u8; w * h * 4];
        let ops: Vec<(usize, u32)> = layers
            .iter()
            .enumerate()
            .filter_map(|(i, layer)| {
                let op = if layer.visible {
                    (layer.opacity.clamp(0.0, 1.0) * 255.0 + 0.5) as u32
                } else {
                    0
                };
                (op != 0).then_some((i, op))
            })
            .collect();
        for i in 0..w * h {
            let mut dst = [0u32; 4];
            let i4 = i * 4;
            for &(li, op) in &ops {
                let layer = &layers[li];
                let texel = [
                    layer.pixels[i4] as u32,
                    layer.pixels[i4 + 1] as u32,
                    layer.pixels[i4 + 2] as u32,
                    layer.pixels[i4 + 3] as u32,
                ];
                if texel[3] == 0 {
                    continue;
                }
                let mut src = texel;
                if op != 255 {
                    for c in 0..4 {
                        src[c] = div255(texel[c] * op);
                    }
                    if src[3] == 0 {
                        continue;
                    }
                }
                if src[3] == 255 {
                    dst = src;
                } else {
                    let inv = 255 - src[3];
                    for c in 0..4 {
                        dst[c] = src[c] + div255(dst[c] * inv);
                    }
                }
            }
            for c in 0..4 {
                out[i * 4 + c] = dst[c] as u8;
            }
        }
        out
    }

    #[test]
    fn wgsl_reference_matches_cpu_composite() {
        let w = 8u32;
        let h = 6u32;
        let mut layers = Vec::new();
        for (li, (opacity, visible)) in [
            (1.0f32, true),
            (0.5, true),
            (0.86, true),
            (0.0, true),
            (0.001, true),
            (1.0, true),
            (1.0, false),
            (0.33, false),
        ]
        .into_iter()
        .enumerate()
        {
            let mut layer = Layer::new(w, h, "layer");
            for p in 0..(w * h) as usize {
                let a = ((p * 31 + li * 17) % 256) as u8;
                let i = p * 4;
                layer.pixels[i..i + 4].copy_from_slice(&[a / 5, a / 3, a, a]);
            }
            layer.opacity = opacity;
            layer.visible = visible;
            layers.push(layer);
        }
        let expected = composite_layers(w, h, &layers);
        let actual = wgsl_reference_composite(&layers);
        assert_eq!(actual, expected);
    }

    #[test]
    fn shader_unorm_scale_preserves_every_byte() {
        let scale = 1.0f32 / 255.0;
        for d in 0..=255u32 {
            let via_mul = (d as f32) * scale;
            let via_div = (d as f32) / 255.0;
            assert_eq!((via_mul * 255.0).round() as u32, d);
            assert_eq!((via_div * 255.0).round() as u32, d);
        }
    }

    #[test]
    fn unpremultiply_recip_matches_division_exhaustively() {
        for a in 1..=255u32 {
            let recip = u64::from(UNPREMUL_RECIP[a as usize]);
            for c in 0..=255u32 {
                let n = c * 255 + a / 2;
                let expected = (n / a).min(255) as u8;
                let actual = (((u64::from(n) * recip) >> 24).min(255)) as u8;
                assert_eq!(actual, expected, "a={a}, c={c}");
            }
        }
    }

    fn unpremultiply_pixel_ref(px: &mut [u8; 4]) {
        let a = px[3] as u32;
        if a == 0 {
            px.fill(0);
        } else if a != 255 {
            for c in &mut px[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }

    #[test]
    fn premul_straight_and_unpremultiply_parity() {
        let mut premul = Vec::new();
        for a in 0..=255u8 {
            premul.extend_from_slice(&[
                a,
                255,
                a.wrapping_mul(37),
                a,
                a / 2,
                a.wrapping_mul(13),
                a,
                a,
            ]);
        }
        // Include a non-multiple-of-4 tail to match the `as_chunks` boundary behavior.
        premul.extend_from_slice(&[1, 2, 3]);
        let mut ref_full = premul.clone();
        for px in ref_full.as_chunks_mut::<4>().0 {
            unpremultiply_pixel_ref(px);
        }
        // premul_to_straight_rgba zeroes the trailing partial pixel.
        let full = premul.len() / 4 * 4;
        ref_full[full..].fill(0);
        assert_eq!(premul_to_straight_rgba(&premul), ref_full);
        let mut into = vec![0xEEu8; premul.len()];
        premul_to_straight_rgba_into(&mut into, &premul);
        let mut ref_into = vec![0xEEu8; premul.len()];
        ref_into[..full].copy_from_slice(&premul[..full]);
        for px in ref_into.as_chunks_mut::<4>().0 {
            unpremultiply_pixel_ref(px);
        }
        assert_eq!(into, ref_into);
        let mut in_place = premul.clone();
        unpremultiply_in_place(&mut in_place);
        let mut ref_place = premul.clone();
        for px in ref_place.as_chunks_mut::<4>().0 {
            unpremultiply_pixel_ref(px);
        }
        assert_eq!(in_place, ref_place);
    }

    #[test]
    fn straight_to_premul_and_premultiply_parity() {
        let mut straight = Vec::new();
        for a in 0..=255u8 {
            straight.extend_from_slice(&[255, a, a.wrapping_mul(37), a, 0, 128, 255, a]);
        }
        straight.extend_from_slice(&[9, 8, 7]);
        let mut expected = straight.clone();
        for px in expected.as_chunks_mut::<4>().0 {
            let a = px[3] as u32;
            if a != 255 {
                for c in &mut px[..3] {
                    *c = div255(*c as u32 * a) as u8;
                }
            }
        }
        assert_eq!(straight_to_premul(&straight), expected);
        let mut in_place = straight.clone();
        premultiply_in_place(&mut in_place);
        assert_eq!(in_place, expected);
    }

    #[test]
    fn clipped_region_handles_extreme_rects() {
        assert_eq!(clipped_region(64, 64, (-3, -2, 5, 5)), Some((0, 0, 2, 3)));
        assert_eq!(
            clipped_region(64, 64, (60, 60, 10, 10)),
            Some((60, 60, 4, 4))
        );
        assert_eq!(clipped_region(64, 64, (70, 0, 5, 5)), None);
        assert_eq!(clipped_region(64, 64, (0, 0, 0, 10)), None);
        assert_eq!(
            clipped_region(64, 64, (i32::MAX - 2, i32::MIN, 10, 10)),
            None
        );
        assert_eq!(
            clipped_region(64, 64, (i32::MIN, i32::MIN, i32::MAX, i32::MAX)),
            None
        );
    }

    fn blend_premul_multiply_add_px_ref(dst: &mut [u8], src: &[u8], op: f32, mode: BlendMode) {
        if src[3] == 0 {
            return;
        }
        let sa = src[3] as f32 * op;
        if sa <= 0.0 {
            return;
        }
        let sr = src[0] as f32 * op;
        let sg = src[1] as f32 * op;
        let sb = src[2] as f32 * op;

        let dr = dst[0] as f32;
        let dg = dst[1] as f32;
        let db = dst[2] as f32;
        let da = dst[3] as f32;

        let (nr, ng, nb, na) = match mode {
            BlendMode::Add => (
                (sr + dr).min(255.0),
                (sg + dg).min(255.0),
                (sb + db).min(255.0),
                (sa + da).min(255.0),
            ),
            mode => {
                let as_ = sa / 255.0;
                let ad = da / 255.0;
                let blend = |sp: f32, dp: f32| {
                    let cs = if as_ == 0.0 { 0.0 } else { sp / (255.0 * as_) };
                    let cb = if ad == 0.0 { 0.0 } else { dp / (255.0 * ad) };
                    let b = match mode {
                        BlendMode::Multiply => cb * cs,
                        BlendMode::Screen => cb + cs - cb * cs,
                        BlendMode::Overlay => {
                            if cb <= 0.5 {
                                2.0 * cb * cs
                            } else {
                                1.0 - 2.0 * (1.0 - cb) * (1.0 - cs)
                            }
                        }
                        BlendMode::Darken => cb.min(cs),
                        BlendMode::Lighten => cb.max(cs),
                        BlendMode::Difference => (cb - cs).abs(),
                        BlendMode::SoftLight => {
                            if cs <= 0.5 {
                                cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb)
                            } else {
                                let d = if cb <= 0.25 {
                                    ((16.0 * cb - 12.0) * cb + 4.0) * cb
                                } else {
                                    cb.sqrt()
                                };
                                cb + (2.0 * cs - 1.0) * (d - cb)
                            }
                        }
                        _ => unreachable!(),
                    };
                    sp * (1.0 - ad) + dp * (1.0 - as_) + 255.0 * as_ * ad * b
                };
                (
                    blend(sr, dr),
                    blend(sg, dg),
                    blend(sb, db),
                    (sa + da * (1.0 - sa / 255.0)),
                )
            }
        };
        dst[0] = nr.round().clamp(0.0, 255.0) as u8;
        dst[1] = ng.round().clamp(0.0, 255.0) as u8;
        dst[2] = nb.round().clamp(0.0, 255.0) as u8;
        dst[3] = na.round().clamp(0.0, 255.0) as u8;
    }

    fn non_normal_sample_pixels() -> Vec<([u8; 4], [u8; 4])> {
        let mut pixels = Vec::new();
        let mut seed = 0x1234_5678u32;
        let mut next = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 24) as u8
        };
        let edges = [0u8, 1, 2, 32, 63, 64, 127, 128, 129, 191, 254, 255];
        for &sa in &edges {
            for &da in &edges {
                pixels.push((
                    [sa, sa / 2, sa.saturating_sub(17), sa],
                    [da, da / 3, da.saturating_sub(5), da],
                ));
                pixels.push(([255, 128, 0, sa], [0, 128, 255, da]));
                pixels.push((
                    [sa / 3, sa, sa / 2, sa],
                    [da.saturating_sub(9), da, da / 2, da],
                ));
            }
        }
        for _ in 0..512 {
            let sa = next();
            let da = next();
            pixels.push(([next(), next(), next(), sa], [next(), next(), next(), da]));
        }
        pixels
    }

    #[test]
    fn non_normal_scalar_matches_reference_for_all_modes_and_opacities() {
        let modes = [
            BlendMode::Multiply,
            BlendMode::Screen,
            BlendMode::Overlay,
            BlendMode::Darken,
            BlendMode::Lighten,
            BlendMode::SoftLight,
            BlendMode::Difference,
            BlendMode::Add,
        ];
        let pixels = non_normal_sample_pixels();
        let ops = [0.0f32, 0.001, 0.25, 0.5, 0.86, 1.0];
        for mode in modes {
            for op in ops {
                for (src, dst0) in &pixels {
                    let mut expected = *dst0;
                    blend_premul_multiply_add_px_ref(&mut expected, src, op, mode);
                    let mut scalar = *dst0;
                    match mode {
                        BlendMode::Multiply => {
                            blend_premul_multiply_add_px::<MODE_MULTIPLY>(&mut scalar, src, op)
                        }
                        BlendMode::Screen => {
                            blend_premul_multiply_add_px::<MODE_SCREEN>(&mut scalar, src, op)
                        }
                        BlendMode::Overlay => {
                            blend_premul_multiply_add_px::<MODE_OVERLAY>(&mut scalar, src, op)
                        }
                        BlendMode::Darken => {
                            blend_premul_multiply_add_px::<MODE_DARKEN>(&mut scalar, src, op)
                        }
                        BlendMode::Lighten => {
                            blend_premul_multiply_add_px::<MODE_LIGHTEN>(&mut scalar, src, op)
                        }
                        BlendMode::SoftLight => {
                            blend_premul_multiply_add_px::<MODE_SOFTLIGHT>(&mut scalar, src, op)
                        }
                        BlendMode::Difference => {
                            blend_premul_multiply_add_px::<MODE_DIFFERENCE>(&mut scalar, src, op)
                        }
                        BlendMode::Add => {
                            blend_premul_multiply_add_px::<MODE_ADD>(&mut scalar, src, op)
                        }
                        BlendMode::Normal => unreachable!(),
                    }
                    assert_eq!(
                        scalar, expected,
                        "mode={mode:?} op={op} src={src:?} dst={dst0:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn non_normal_slice_matches_reference_for_all_modes_and_lengths() {
        let modes = [
            BlendMode::Multiply,
            BlendMode::Screen,
            BlendMode::Overlay,
            BlendMode::Darken,
            BlendMode::Lighten,
            BlendMode::SoftLight,
            BlendMode::Difference,
            BlendMode::Add,
        ];
        let samples = non_normal_sample_pixels();
        let mut src = Vec::new();
        let mut dst = Vec::new();
        for (s, d) in &samples {
            src.extend_from_slice(s);
            dst.extend_from_slice(d);
        }
        for mode in modes {
            for op in [0.001f32, 0.5, 0.86, 1.0] {
                let op = op.clamp(0.0, 1.0);
                let op_q = (op * 255.0 + 0.5) as u32;
                for len in [0usize, 3, 4, 31, 32, 33, 64, 96, 257, 1024] {
                    let len = len.min(src.len());
                    let mut expected = dst[..len].to_vec();
                    let expected_px = expected.as_chunks_mut::<4>().0;
                    let src_px = src[..len].as_chunks::<4>().0;
                    for (d, s) in expected_px.iter_mut().zip(src_px) {
                        blend_premul_multiply_add_px_ref(d, s, op, mode);
                    }
                    let mut actual = dst[..len].to_vec();
                    blend_slice(&mut actual, &src[..len], op, op_q, mode);
                    assert_eq!(actual, expected, "mode={mode:?} op={op} bytes={len}");
                }
            }
        }
    }

    #[test]
    fn composite_into_prefix_and_region_preserve_out_of_rect_bytes() {
        let w = 72u32;
        let h = 10u32;
        let len = (w * h * 4) as usize;
        let mut bottom = Layer::new(w, h, "bottom");
        for p in 0..(w * h) as usize {
            let a = ((p * 13 + 5) % 256) as u8;
            bottom.pixels[p * 4..p * 4 + 4].copy_from_slice(&[a / 2, a, a / 3, a]);
        }
        bottom.opacity = 0.75;
        let mut top = Layer::new(w, h, "top");
        for p in 0..(w * h) as usize {
            let a = ((p * 29 + 91) % 256) as u8;
            top.pixels[p * 4..p * 4 + 4].copy_from_slice(&[a, a / 4, a / 2, a]);
        }
        top.blend = BlendMode::Multiply;
        top.opacity = 0.5;
        let layers = vec![bottom, top];

        let full = composite_layers(w, h, &layers);
        let mut into = vec![0xAAu8; len];
        composite_layers_into(&mut into, w, h, &layers);
        assert_eq!(into, full);

        let mut empty_prefix = vec![0xAAu8; len];
        composite_layers_prefix_into(&mut empty_prefix, w, h, &layers, 0);
        assert!(empty_prefix.iter().all(|&b| b == 0));

        let mut below = vec![0xAAu8; len];
        composite_layers_prefix_into(&mut below, w, h, &layers, 1);
        let expected_below = composite_layers(w, h, &layers[..1]);
        assert_eq!(below, expected_below);

        // Dirty rect crossing the 64-pixel tile boundary with a non-Normal layer.
        let rect = (60, 2, 10, 5);
        let mut region = full.clone();
        for row in rect.1..rect.1 + rect.3 {
            let start = (row * w as i32 + rect.0) as usize * 4;
            region[start..start + rect.2 as usize * 4].fill(0xAA);
        }
        composite_layers_from_below_region_into(&mut region, w, h, &layers, 1, Some(&below), rect);
        assert_eq!(region, full);

        // No below: clear only the dirty rect, leave other bytes untouched.
        let mut only_rect = vec![0xAAu8; len];
        composite_layers_from_below_region_into(&mut only_rect, w, h, &layers, 0, None, rect);
        for row in 0..h as i32 {
            for x in 0..w as i32 {
                let at = ((row * w as i32 + x) as usize) * 4;
                let inside =
                    x >= rect.0 && x < rect.0 + rect.2 && row >= rect.1 && row < rect.1 + rect.3;
                if inside {
                    assert_eq!(&only_rect[at..at + 4], &full[at..at + 4]);
                } else {
                    assert_eq!(&only_rect[at..at + 4], &[0xAA; 4]);
                }
            }
        }
    }

    #[test]
    fn parallel_region_blend_matches_serial_rows() {
        let w = 200u32;
        let h = 200u32;
        let mut bottom = Layer::new(w, h, "bottom");
        for p in 0..(w * h) as usize {
            let a = ((p * 7 + 19) % 256) as u8;
            bottom.pixels[p * 4..p * 4 + 4].copy_from_slice(&[a, a / 2, a / 3, a]);
        }
        let mut top = Layer::new(w, h, "top");
        for p in 0..(w * h) as usize {
            let a = ((p * 23 + 61) % 256) as u8;
            top.pixels[p * 4..p * 4 + 4].copy_from_slice(&[a / 2, a / 4, a, a]);
        }
        top.blend = BlendMode::Screen;
        top.opacity = 0.7;
        let layers = vec![bottom, top];
        let expected = composite_layers(w, h, &layers);
        let mut actual = vec![0u8; (w * h * 4) as usize];
        for y in 0..h as i32 {
            composite_layers_from_below_region_into(
                &mut actual,
                w,
                h,
                &layers,
                0,
                None,
                (0, y, w as i32, 1),
            );
        }
        assert_eq!(actual, expected);
    }

    #[test]
    fn tile_band_composite_matches_full_composite_for_all_tiles() {
        let cases = [
            (1u32, 1u32),
            (7, 5),
            (64, 64),
            (65, 65),
            (130, 130),
            (72, 10),
            (200, 200),
        ];
        for (w, h) in cases {
            let mut bottom = Layer::new(w, h, "bottom");
            for p in 0..(w * h) as usize {
                let a = ((p * 13 + 5) % 256) as u8;
                bottom.pixels[p * 4..p * 4 + 4].copy_from_slice(&[a / 2, a, a / 3, a]);
            }
            bottom.opacity = 0.75;
            let mut middle = Layer::new(w, h, "middle");
            for p in 0..(w * h) as usize {
                let a = ((p * 29 + 91) % 256) as u8;
                middle.pixels[p * 4..p * 4 + 4].copy_from_slice(&[a, a / 4, a / 2, a]);
            }
            middle.blend = BlendMode::Multiply;
            middle.opacity = 0.5;
            let mut top = Layer::new(w, h, "top");
            for p in 0..(w * h) as usize {
                let a = ((p * 7 + 3) % 256) as u8;
                top.pixels[p * 4..p * 4 + 4].copy_from_slice(&[a / 3, a / 2, a, a]);
            }
            top.blend = BlendMode::Screen;
            top.opacity = 0.8;
            let mut hidden = Layer::new(w, h, "hidden");
            hidden.pixels.fill_color([10, 20, 30, 255]);
            hidden.visible = false;
            let layers = vec![bottom, middle, top, hidden];

            let full = composite_layers(w, h, &layers);
            let cols = (w as usize).div_ceil(SIDE);
            let rows = (h as usize).div_ceil(SIDE);
            for ty in 0..rows {
                for tx in 0..cols {
                    let tile_w = (w as usize - tx * SIDE).min(SIDE);
                    let tile_h = (h as usize - ty * SIDE).min(SIDE);
                    let mut tile = [0xAAu8; TILE_BYTES];
                    let mut row_buf = vec![0xAAu8; w as usize * 4];
                    ActiveLayers::new(&layers).composite_tile_band_into(
                        &mut tile,
                        &mut row_buf,
                        w,
                        h,
                        tx * SIDE,
                        ty * SIDE,
                        tile_h,
                        tile_w,
                    );
                    for r in 0..tile_h {
                        let src = ((ty * SIDE + r) * w as usize + tx * SIDE) * 4;
                        let dst = r * SIDE * 4;
                        assert_eq!(
                            &tile[dst..dst + tile_w * 4],
                            &full[src..src + tile_w * 4],
                            "w={w} h={h} tile=({tx},{ty}) row={r}"
                        );
                        assert!(
                            tile[dst + tile_w * 4..dst + SIDE * 4]
                                .iter()
                                .all(|&b| b == 0xAA),
                            "padding modified w={w} h={h} tile=({tx},{ty}) row={r}"
                        );
                    }
                    for r in tile_h..SIDE {
                        let dst = r * SIDE * 4;
                        assert!(tile[dst..dst + SIDE * 4].iter().all(|&b| b == 0xAA));
                    }
                }
            }
        }
    }

    #[test]
    fn tile_band_composite_zeroes_tile_when_no_active_layers() {
        let w = 70u32;
        let h = 66u32;
        let mut hidden = Layer::new(w, h, "hidden");
        hidden.pixels.fill_color([10, 20, 30, 255]);
        hidden.visible = false;
        let mut zero_opacity = Layer::new(w, h, "zero");
        zero_opacity.pixels.fill_color([40, 50, 60, 255]);
        zero_opacity.opacity = 0.0;
        let layers = vec![hidden, zero_opacity];
        let mut row_buf = vec![0xAAu8; w as usize * 4];
        let mut tile = [0xAAu8; TILE_BYTES];
        ActiveLayers::new(&layers).composite_tile_band_into(
            &mut tile,
            &mut row_buf,
            w,
            h,
            64,
            64,
            2,
            6,
        );
        for r in 0..2 {
            let dst = r * SIDE * 4;
            assert!(tile[dst..dst + 6 * 4].iter().all(|&b| b == 0));
            assert!(tile[dst + 6 * 4..dst + SIDE * 4].iter().all(|&b| b == 0xAA));
        }
        for r in 2..SIDE {
            let dst = r * SIDE * 4;
            assert!(tile[dst..dst + SIDE * 4].iter().all(|&b| b == 0xAA));
        }
    }

    #[test]
    fn tile_band_composite_drops_hidden_rgb_like_full_composite() {
        let w = 130u32;
        let h = 66u32;
        let mut bottom = Layer::new(w, h, "bottom");
        bottom.pixels.fill_color([0, 0, 0, 0]);
        let mut top = Layer::new(w, h, "top");
        for p in 0..(w * h) as usize {
            let a = if p % 3 == 0 { 0 } else { 255 };
            top.pixels[p * 4..p * 4 + 4].copy_from_slice(&[90, 80, 70, a]);
        }
        let layers = vec![bottom, top];
        let full = composite_layers(w, h, &layers);
        let active = ActiveLayers::new(&layers);
        let mut row_buf = vec![0u8; w as usize * 4];
        for (tx, ty, tile_w, tile_h) in [(0usize, 0usize, 64usize, 64usize), (2, 1, 2, 2)] {
            let mut tile = [0u8; TILE_BYTES];
            active.composite_tile_band_into(
                &mut tile,
                &mut row_buf,
                w,
                h,
                tx * SIDE,
                ty * SIDE,
                tile_h,
                tile_w,
            );
            for r in 0..tile_h {
                let src = ((ty * SIDE + r) * w as usize + tx * SIDE) * 4;
                let dst = r * SIDE * 4;
                assert_eq!(
                    &tile[dst..dst + tile_w * 4],
                    &full[src..src + tile_w * 4],
                    "tile=({tx},{ty}) row={r}"
                );
            }
        }
        let mut tile = [0u8; TILE_BYTES];
        active.composite_tile_band_into(&mut tile, &mut row_buf, w, h, 0, 0, 64, 64);
        assert_eq!(&tile[0..4], &[0, 0, 0, 0]);
    }

    #[test]
    fn tile_band_composite_matches_full_composite_for_all_blend_modes() {
        let w = 70u32;
        let h = 70u32;
        for (idx, mode) in BlendMode::ALL.into_iter().enumerate() {
            let mut bottom = Layer::new(w, h, "bottom");
            for p in 0..(w * h) as usize {
                let a = ((p * 11 + idx * 17 + 3) % 256) as u8;
                bottom.pixels[p * 4..p * 4 + 4].copy_from_slice(&[a, a / 2, a / 3, a]);
            }
            bottom.opacity = 0.85;
            let mut top = Layer::new(w, h, "top");
            for p in 0..(w * h) as usize {
                let a = ((p * 23 + idx * 13 + 7) % 256) as u8;
                top.pixels[p * 4..p * 4 + 4].copy_from_slice(&[a / 2, a / 4, a, a]);
            }
            top.blend = mode;
            top.opacity = 0.65;
            let layers = vec![bottom, top];
            let full = composite_layers(w, h, &layers);
            let active = ActiveLayers::new(&layers);
            let mut row_buf = vec![0u8; w as usize * 4];
            for (tx, ty, tile_w, tile_h) in [(0usize, 0usize, 64usize, 64usize), (1, 1, 6, 6)] {
                let mut tile = [0u8; TILE_BYTES];
                active.composite_tile_band_into(
                    &mut tile,
                    &mut row_buf,
                    w,
                    h,
                    tx * SIDE,
                    ty * SIDE,
                    tile_h,
                    tile_w,
                );
                for r in 0..tile_h {
                    let src = ((ty * SIDE + r) * w as usize + tx * SIDE) * 4;
                    let dst = r * SIDE * 4;
                    assert_eq!(
                        &tile[dst..dst + tile_w * 4],
                        &full[src..src + tile_w * 4],
                        "mode={mode:?} tile=({tx},{ty}) row={r}"
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "timing harness; run with --release --ignored --nocapture"]
    fn bench_composite_4096() {
        use std::time::Instant;
        let w = 4096u32;
        let h = 4096u32;
        let len = w as usize * h as usize * 4;
        let mut pixels = vec![0u8; len];
        let mut seed = 0x9e37_79b9u32;
        for px in pixels.as_chunks_mut::<4>().0 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let a = (seed >> 24) as u8;
            px[0] = a / 2;
            px[1] = a / 3;
            px[2] = a;
            px[3] = a;
        }
        let mut layers = vec![Layer::new(w, h, "bottom"), Layer::new(w, h, "top")];
        for layer in &mut layers {
            layer.pixels.copy_from_slice(&pixels);
        }
        layers[1].opacity = 0.75;
        let _ = composite_layers(w, h, &layers);
        for (name, blend) in [
            ("normal", BlendMode::Normal),
            ("multiply", BlendMode::Multiply),
            ("screen", BlendMode::Screen),
        ] {
            layers[1].blend = blend;
            let mut best = f64::MAX;
            for _ in 0..3 {
                let t = Instant::now();
                let out = composite_layers(w, h, &layers);
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                std::hint::black_box(&out);
                if ms < best {
                    best = ms;
                }
            }
            println!("bench composite_layers 4096x4096 {name}: {best:.2} ms");
        }
        let src = &pixels[..];
        let dst_base = pixels.clone();
        for mode in [BlendMode::Multiply, BlendMode::Screen] {
            let op = 0.75f32;
            let op_q = (op * 255.0 + 0.5) as u32;
            let mut best_ref = f64::MAX;
            for _ in 0..2 {
                let mut d = dst_base.clone();
                let t = Instant::now();
                for (dp, sp) in d
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(src.as_chunks::<4>().0)
                {
                    blend_premul_multiply_add_px_ref(dp, sp, op, mode);
                }
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                std::hint::black_box(&d);
                if ms < best_ref {
                    best_ref = ms;
                }
            }
            let mut best_new = f64::MAX;
            for _ in 0..2 {
                let mut d = dst_base.clone();
                let t = Instant::now();
                blend_slice(&mut d, src, op, op_q, mode);
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                std::hint::black_box(&d);
                if ms < best_new {
                    best_new = ms;
                }
            }
            println!(
                "bench kernel 4096x4096 {mode:?}: old_scalar={best_ref:.1} ms new={best_new:.1} ms"
            );
        }
        {
            let op_q = (0.75f32 * 255.0 + 0.5) as u32;
            let mut best = f64::MAX;
            for _ in 0..2 {
                let mut d = dst_base.clone();
                let t = Instant::now();
                blend_normal_slice(&mut d, src, op_q);
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                std::hint::black_box(&d);
                if ms < best {
                    best = ms;
                }
            }
            println!("bench normal kernel 4096x4096: new_avx2={best:.1} ms");
        }
        let premul = pixels.clone();
        let mut best_ref = f64::MAX;
        for _ in 0..2 {
            let mut d = premul.clone();
            let t = Instant::now();
            for px in d.as_chunks_mut::<4>().0 {
                unpremultiply_pixel_ref(px);
            }
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            std::hint::black_box(&d);
            if ms < best_ref {
                best_ref = ms;
            }
        }
        let mut best_new = f64::MAX;
        for _ in 0..2 {
            let mut d = premul.clone();
            let t = Instant::now();
            unpremultiply_in_place(&mut d);
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            std::hint::black_box(&d);
            if ms < best_new {
                best_new = ms;
            }
        }
        println!("bench unpremultiply 4096x4096: old_scalar={best_ref:.1} ms new={best_new:.1} ms");
    }
}
