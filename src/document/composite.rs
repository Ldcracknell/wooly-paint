use super::layer::{BlendMode, Layer};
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
    composite_layers_into(&mut out, width, height, layers);
    out
}

/// Composite into `out` (length must be `width * height * 4`). Reuses allocation.
pub fn composite_layers_into(out: &mut [u8], width: u32, height: u32, layers: &[Layer]) {
    composite_layers_from_below_into(out, width, height, layers, 0, None);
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

/// `below` must equal `composite_layers_prefix(..., active)` (or `None` when no visible layers exist
/// below `active`). Copies/zeros it into `out`, then blends `layers[active]` and every layer above.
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
    let x0 = x.max(0).min(width as i32);
    let y0 = y.max(0).min(height as i32);
    let x1 = (x + w).max(0).min(width as i32);
    let y1 = (y + h).max(0).min(height as i32);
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
    let layers = &layers[active.min(layers.len())..];
    let render = |(row, dst): (usize, &mut [u8])| {
        let row = y + row;
        let region = &mut dst[x * 4..x * 4 + row_bytes];
        if let Some(below) = below {
            let start = row * stride + x * 4;
            region.copy_from_slice(&below[start..start + row_bytes]);
        } else {
            region.fill(0);
        }
        for layer in layers {
            if !layer.visible || layer.opacity <= 0.0 {
                continue;
            }
            debug_assert_eq!((layer.width, layer.height), (width, height));
            let op = layer.opacity.clamp(0.0, 1.0);
            let op_q = (op * 255.0 + 0.5) as u32;
            if layer.blend == BlendMode::Normal && op_q == 0 {
                continue;
            }
            layer.pixels.row(row, x..x + rw, true, |col, src| {
                let dst = &mut dst[col * 4..col * 4 + src.len()];
                blend_slice(dst, src, op, op_q, layer.blend);
            });
        }
    };
    let rows = &mut out[y * stride..(y + rh) * stride];
    if rw * rh >= PAR_REGION_PIXELS && rh >= 8 {
        rows.par_chunks_exact_mut(stride)
            .enumerate()
            .for_each(render);
    } else {
        rows.chunks_exact_mut(stride).enumerate().for_each(render);
    }
}

/// Byte count threshold for Rayon parallelism (pixels are independent).
const PAR_BLEND_BYTES: usize = 256 * 1024 * 4;
/// Row-count / pixel threshold for parallel region blending.
const PAR_REGION_PIXELS: usize = 64 * 1024;

#[inline(always)]
fn blend_premul_normal_full_opacity_px(dst: &mut [u8], src: &[u8]) {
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
fn blend_premul_normal_px(dst: &mut [u8], src: &[u8], op_q: u32) {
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
    if op_q == 255 {
        for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            blend_premul_normal_full_opacity_px(d, s);
        }
    } else {
        for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            blend_premul_normal_px(d, s, op_q);
        }
    }
}

#[inline(always)]
fn blend_premul_multiply_add_px(dst: &mut [u8], src: &[u8], op: f32, mode: BlendMode) {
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

#[inline]
fn blend_slice(dst: &mut [u8], src: &[u8], op: f32, op_q: u32, mode: BlendMode) {
    if mode == BlendMode::Normal {
        blend_normal_slice(dst, src, op_q);
    } else {
        for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            blend_premul_multiply_add_px(d, s, op, mode);
        }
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
    let mut out = vec![0u8; premul.len()];
    premul_to_straight_rgba_into(&mut out, premul);
    out
}

/// Write straight RGBA into `dst` (same length as `premul`). Reuses `dst` allocation.
pub fn premul_to_straight_rgba_into(dst: &mut [u8], premul: &[u8]) {
    assert_eq!(dst.len(), premul.len());
    let (dst, _) = dst.as_chunks_mut::<4>();
    for (d, s) in dst.iter_mut().zip(premul.as_chunks::<4>().0) {
        *d = *s;
        unpremultiply_pixel(d);
    }
}

fn unpremultiply_pixel(px: &mut [u8; 4]) {
    let a = px[3] as u32;
    if a == 0 {
        px.fill(0);
    } else if a != 255 {
        for c in &mut px[..3] {
            *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
        }
    }
}

pub fn unpremultiply_in_place(pixels: &mut [u8]) {
    for px in pixels.as_chunks_mut::<4>().0 {
        unpremultiply_pixel(px);
    }
}

/// Convert straight RGBA → premultiplied (for loading PNG into a layer).
pub fn straight_to_premul(straight: &[u8]) -> Vec<u8> {
    let mut out = straight.to_vec();
    premultiply_in_place(&mut out);
    out
}

pub fn premultiply_in_place(pixels: &mut [u8]) {
    for px in pixels.as_chunks_mut::<4>().0 {
        let a = px[3] as u32;
        if a != 255 {
            for c in &mut px[..3] {
                *c = div255(*c as u32 * a) as u8;
            }
        }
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
        assert_eq!(composite_pair(blue, red, BlendMode::Screen), vec![255, 0, 255, 255]);
        assert_eq!(composite_pair(blue, red, BlendMode::Multiply), vec![0, 0, 0, 255]);
        assert_eq!(composite_pair(blue, red, BlendMode::Overlay), vec![0, 0, 255, 255]);
        assert_eq!(composite_pair(blue, red, BlendMode::Darken), vec![0, 0, 0, 255]);
        assert_eq!(composite_pair(blue, red, BlendMode::Lighten), vec![255, 0, 255, 255]);
        assert_eq!(composite_pair(blue, red, BlendMode::Difference), vec![255, 0, 255, 255]);
        // SoftLight: white over mid-gray brightens to ~181; black over mid-gray darkens to ~64.
        assert_eq!(composite_pair([128, 128, 128, 255], [255, 255, 255, 255], BlendMode::SoftLight), vec![181, 181, 181, 255]);
        assert_eq!(composite_pair([128, 128, 128, 255], [0, 0, 0, 255], BlendMode::SoftLight), vec![64, 64, 64, 255]);
    }

    #[test]
    fn non_normal_blend_modes_handle_semi_transparent_pixels() {
        // 50% premultiplied red destination, 50% premultiplied blue source.
        let dst = [128, 0, 0, 128];
        let src = [0, 0, 128, 128];
        assert_eq!(composite_pair(dst, src, BlendMode::Screen), vec![128, 0, 128, 192]);
        assert_eq!(composite_pair(dst, src, BlendMode::Multiply), vec![64, 0, 64, 192]);
        assert_eq!(composite_pair(dst, src, BlendMode::Overlay), vec![128, 0, 64, 192]);
        assert_eq!(composite_pair(dst, src, BlendMode::Difference), vec![128, 0, 128, 192]);
        assert_eq!(composite_pair(dst, src, BlendMode::Darken), vec![64, 0, 64, 192]);
        assert_eq!(composite_pair(dst, src, BlendMode::Lighten), vec![128, 0, 128, 192]);
        assert_eq!(composite_pair(dst, src, BlendMode::SoftLight), vec![128, 0, 64, 192]);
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

    /// CPU reference of composite.wgsl's integer source-over loop.
    fn wgsl_reference_composite(layers: &[Layer], opacities: &[u32]) -> Vec<u8> {
        let w = layers[0].width as usize;
        let h = layers[0].height as usize;
        let mut out = vec![0u8; w * h * 4];
        for i in 0..w * h {
            let mut dst = [0u32; 4];
            for (layer, &op) in layers.iter().zip(opacities) {
                if op == 0 {
                    continue;
                }
                let i4 = i * 4;
                let src = [
                    div255(layer.pixels[i4] as u32 * op),
                    div255(layer.pixels[i4 + 1] as u32 * op),
                    div255(layer.pixels[i4 + 2] as u32 * op),
                    div255(layer.pixels[i4 + 3] as u32 * op),
                ];
                if src[3] != 0 {
                    let inv = 255 - src[3];
                    for c in 0..4 {
                        dst[c] = (src[c] + div255(dst[c] * inv)).min(255);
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
        let mut opacities = Vec::new();
        for (li, opacity) in [1.0f32, 0.5, 0.86, 0.0, 0.001, 1.0].into_iter().enumerate() {
            let mut layer = Layer::new(w, h, "layer");
            for p in 0..(w * h) as usize {
                let a = ((p * 31 + li * 17) % 256) as u8;
                let i = p * 4;
                layer.pixels[i..i + 4].copy_from_slice(&[a / 5, a / 3, a, a]);
            }
            layer.opacity = opacity;
            layers.push(layer);
            opacities.push((opacity.clamp(0.0, 1.0) * 255.0 + 0.5) as u32);
        }
        let expected = composite_layers(w, h, &layers);
        let actual = wgsl_reference_composite(&layers, &opacities);
        assert_eq!(actual, expected);
    }
}
