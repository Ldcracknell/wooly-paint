#[cfg(target_arch = "x86")]
use std::arch::x86::*;
#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;

use crate::document::layer::Layer;

/// For byte products, high16((product + 128) * 257) equals scalar `div255`:
/// with t = product + 128, this is (t + (t >> 8)) >> 8.
#[inline]
#[target_feature(enable = "avx2")]
fn scale(values: __m256i, factors: __m256i) -> __m256i {
    let product = _mm256_mullo_epi16(values, factors);
    _mm256_mulhi_epu16(
        _mm256_add_epi16(product, _mm256_set1_epi16(128)),
        _mm256_set1_epi16(257),
    )
}

/// One `vpshufb` mask broadcasting each pixel's alpha word across its RGBA
/// words (per 128-bit lane, two pixels per lane).
#[inline]
#[target_feature(enable = "avx2")]
fn alpha_shuffle_mask() -> __m256i {
    _mm256_setr_epi8(
        6, 7, 6, 7, 6, 7, 6, 7, 14, 15, 14, 15, 14, 15, 14, 15, 6, 7, 6, 7, 6, 7, 6, 7, 14, 15, 14,
        15, 14, 15, 14, 15,
    )
}

#[inline]
#[target_feature(enable = "avx2")]
fn blend_words<const FULL: bool>(
    dst: __m256i,
    src: __m256i,
    opacity: __m256i,
    alpha_shuf: __m256i,
) -> __m256i {
    let src = if FULL { src } else { scale(src, opacity) };
    // Each group of four words is RGBA. Broadcast the *rounded* source alpha.
    let alpha = _mm256_shuffle_epi8(src, alpha_shuf);
    let inverse = _mm256_sub_epi16(_mm256_set1_epi16(255), alpha);
    // Match the scalar early return even for nonzero RGB with zero effective alpha.
    let transparent = _mm256_cmpeq_epi16(alpha, _mm256_setzero_si256());
    _mm256_add_epi16(_mm256_andnot_si256(transparent, src), scale(dst, inverse))
}

#[inline]
#[target_feature(enable = "avx2")]
fn blend_normal_strip<const FULL: bool>(
    dst: &mut [u8],
    src: &[u8],
    op_q: u32,
    opacity: __m256i,
    alpha_mask: __m256i,
    alpha_shuf: __m256i,
) {
    let len = dst.len().min(src.len());
    let (dst_chunks, dst_tail) = dst[..len].as_chunks_mut::<32>();
    let (src_chunks, src_tail) = src[..len].as_chunks::<32>();
    let zero = _mm256_setzero_si256();
    for (d, s) in dst_chunks.iter_mut().zip(src_chunks) {
        // SAFETY: s and d are disjoint 32-byte arrays; loadu/storeu allow any alignment.
        unsafe {
            let sv = _mm256_loadu_si256(s.as_ptr().cast());
            if _mm256_testz_si256(sv, alpha_mask) != 0 {
                continue;
            }
            let out = if FULL && _mm256_testc_si256(sv, alpha_mask) != 0 {
                sv
            } else {
                let dv = _mm256_loadu_si256(d.as_ptr().cast());
                // Unpack and saturating pack both operate within each 128-bit lane.
                let lo = blend_words::<FULL>(
                    _mm256_unpacklo_epi8(dv, zero),
                    _mm256_unpacklo_epi8(sv, zero),
                    opacity,
                    alpha_shuf,
                );
                let hi = blend_words::<FULL>(
                    _mm256_unpackhi_epi8(dv, zero),
                    _mm256_unpackhi_epi8(sv, zero),
                    opacity,
                    alpha_shuf,
                );
                _mm256_packus_epi16(lo, hi)
            };
            _mm256_storeu_si256(d.as_mut_ptr().cast(), out);
        }
    }
    if !dst_tail.is_empty() {
        super::blend_normal_scalar(dst_tail, src_tail, op_q);
    }
}

/// Blend eight pixels per vector. The caller must check for AVX2 support.
#[target_feature(enable = "avx2")]
pub(super) fn blend_avx2<const FULL: bool>(dst: &mut [u8], src: &[u8], op_q: u32) {
    if op_q == 0 && !FULL {
        return;
    }
    let opacity = _mm256_set1_epi16(op_q as i16);
    let alpha_mask = _mm256_set1_epi32(0xff00_0000u32 as i32);
    let alpha_shuf = alpha_shuffle_mask();
    blend_normal_strip::<FULL>(dst, src, op_q, opacity, alpha_mask, alpha_shuf);
}

/// Blend one scanline of a Normal layer. Masks and constants are built once per
/// row; the per-tile fragments call the inlined strip kernel directly.
#[target_feature(enable = "avx2")]
pub(super) fn blend_normal_row_avx2<const FULL: bool>(
    dst: &mut [u8],
    layer: &Layer,
    row: usize,
    x: usize,
    rw: usize,
    op_q: u32,
) {
    if op_q == 0 && !FULL {
        return;
    }
    let opacity = _mm256_set1_epi16(op_q as i16);
    let alpha_mask = _mm256_set1_epi32(0xff00_0000u32 as i32);
    let alpha_shuf = alpha_shuffle_mask();
    layer.pixels.row(row, x..x + rw, true, |col, src| {
        let d = &mut dst[col * 4..col * 4 + src.len()];
        blend_normal_strip::<FULL>(d, src, op_q, opacity, alpha_mask, alpha_shuf);
    });
}

/// Deinterleave 8 RGBA pixels into R/G/B/A f32 planes (values 0..=255).
/// `shuffle` maps RGBA bytes to channel planes per 128-bit lane; `permute`
/// joins the two lanes' channel dwords.
#[inline]
#[target_feature(enable = "avx2")]
fn deinterleave_rgba(
    bytes: __m256i,
    shuf: __m256i,
    perm: __m256i,
) -> (__m256, __m256, __m256, __m256) {
    let shuffled = _mm256_shuffle_epi8(bytes, shuf);
    let joined = _mm256_permutevar8x32_epi32(shuffled, perm);
    let lo = _mm256_castsi256_si128(joined);
    let hi = _mm256_extracti128_si256::<1>(joined);
    let r = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(lo));
    let g = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(_mm_srli_si128::<8>(lo)));
    let b = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(hi));
    let a = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(_mm_srli_si128::<8>(hi)));
    (r, g, b, a)
}

/// Pack four integral f32 planes (0..=255) back into 8 RGBA pixels.
#[inline]
#[target_feature(enable = "avx2")]
fn interleave_rgba(r: __m256, g: __m256, b: __m256, a: __m256, shuf: __m256i) -> __m256i {
    let r = _mm256_cvtps_epi32(r);
    let g = _mm256_cvtps_epi32(g);
    let b = _mm256_cvtps_epi32(b);
    let a = _mm256_cvtps_epi32(a);
    let rg = _mm256_packus_epi32(r, g);
    let ba = _mm256_packus_epi32(b, a);
    let packed = _mm256_packus_epi16(rg, ba);
    _mm256_shuffle_epi8(packed, shuf)
}

/// Match scalar `x.round().clamp(0.0, 255.0)` (round half away from zero).
#[inline]
#[target_feature(enable = "avx2")]
fn round_clamp_byte(x: __m256) -> __m256 {
    let floor = _mm256_floor_ps(x);
    let frac = _mm256_sub_ps(x, floor);
    let half_up = _mm256_cmp_ps::<_CMP_GE_OQ>(frac, _mm256_set1_ps(0.5));
    let rounded = _mm256_add_ps(floor, _mm256_and_ps(half_up, _mm256_set1_ps(1.0)));
    let clamped = _mm256_max_ps(rounded, _mm256_setzero_ps());
    _mm256_min_ps(clamped, _mm256_set1_ps(255.0))
}

#[inline]
#[target_feature(enable = "avx2")]
fn blend_plane<const TAG: u8>(cb: __m256, cs: __m256, one: __m256) -> __m256 {
    let two = _mm256_set1_ps(2.0);
    let half = _mm256_set1_ps(0.5);
    match TAG {
        super::MODE_MULTIPLY => _mm256_mul_ps(cb, cs),
        super::MODE_SCREEN => _mm256_sub_ps(_mm256_add_ps(cb, cs), _mm256_mul_ps(cb, cs)),
        super::MODE_OVERLAY => {
            let lo = _mm256_mul_ps(_mm256_mul_ps(two, cb), cs);
            let hi = _mm256_sub_ps(
                one,
                _mm256_mul_ps(
                    _mm256_mul_ps(two, _mm256_sub_ps(one, cb)),
                    _mm256_sub_ps(one, cs),
                ),
            );
            let mask = _mm256_cmp_ps::<_CMP_LE_OQ>(cb, half);
            _mm256_blendv_ps(hi, lo, mask)
        }
        super::MODE_DARKEN => _mm256_min_ps(cb, cs),
        super::MODE_LIGHTEN => _mm256_max_ps(cb, cs),
        super::MODE_DIFFERENCE => _mm256_and_ps(
            _mm256_sub_ps(cb, cs),
            _mm256_castsi256_ps(_mm256_set1_epi32(0x7fff_ffffu32 as i32)),
        ),
        super::MODE_SOFTLIGHT => {
            let low = _mm256_sub_ps(
                cb,
                _mm256_mul_ps(
                    _mm256_mul_ps(_mm256_sub_ps(one, _mm256_mul_ps(two, cs)), cb),
                    _mm256_sub_ps(one, cb),
                ),
            );
            let poly = _mm256_mul_ps(
                _mm256_add_ps(
                    _mm256_mul_ps(
                        _mm256_sub_ps(
                            _mm256_mul_ps(_mm256_set1_ps(16.0), cb),
                            _mm256_set1_ps(12.0),
                        ),
                        cb,
                    ),
                    _mm256_set1_ps(4.0),
                ),
                cb,
            );
            let cb_small = _mm256_cmp_ps::<_CMP_LE_OQ>(cb, _mm256_set1_ps(0.25));
            let d = _mm256_blendv_ps(_mm256_sqrt_ps(cb), poly, cb_small);
            let high = _mm256_add_ps(
                cb,
                _mm256_mul_ps(
                    _mm256_sub_ps(_mm256_mul_ps(two, cs), one),
                    _mm256_sub_ps(d, cb),
                ),
            );
            let cs_le_half = _mm256_cmp_ps::<_CMP_LE_OQ>(cs, half);
            _mm256_blendv_ps(high, low, cs_le_half)
        }
        _ => unreachable!(),
    }
}

const DEINTERLEAVE_MASK: [u8; 32] = [
    0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14, 3, 7, 11, 15, 0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14,
    3, 7, 11, 15,
];
const DEINTERLEAVE_PERMUTE: [i32; 8] = [0, 4, 1, 5, 2, 6, 3, 7];

#[inline]
#[target_feature(enable = "avx2")]
fn mode_masks() -> (__m256i, __m256i) {
    // SAFETY: both constants are exactly 32 bytes and loadu accepts any alignment.
    unsafe {
        (
            _mm256_loadu_si256(DEINTERLEAVE_MASK.as_ptr().cast()),
            _mm256_loadu_si256(DEINTERLEAVE_PERMUTE.as_ptr().cast()),
        )
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn blend_mode_words<const TAG: u8>(
    d: __m256i,
    s: __m256i,
    op: __m256,
    shuf: __m256i,
    perm: __m256i,
) -> __m256i {
    let (dr, dg, db, da) = deinterleave_rgba(d, shuf, perm);
    let (sr0, sg0, sb0, sa0) = deinterleave_rgba(s, shuf, perm);
    let zero = _mm256_setzero_ps();
    let one = _mm256_set1_ps(1.0);
    let c255 = _mm256_set1_ps(255.0);
    let sr = _mm256_mul_ps(sr0, op);
    let sg = _mm256_mul_ps(sg0, op);
    let sb = _mm256_mul_ps(sb0, op);
    let sa = _mm256_mul_ps(sa0, op);
    let nonzero_alpha = _mm256_cmp_ps::<_CMP_NEQ_OQ>(sa0, zero);
    // !(sa <= 0.0): keeps the scalar path's handling of NaN opacity.
    let positive_sa = _mm256_cmp_ps::<_CMP_NLE_UQ>(sa, zero);
    let active = _mm256_and_ps(nonzero_alpha, positive_sa);
    let (nr, ng, nb, na) = if TAG == super::MODE_ADD {
        (
            _mm256_min_ps(_mm256_add_ps(sr, dr), c255),
            _mm256_min_ps(_mm256_add_ps(sg, dg), c255),
            _mm256_min_ps(_mm256_add_ps(sb, db), c255),
            _mm256_min_ps(_mm256_add_ps(sa, da), c255),
        )
    } else {
        let as_ = _mm256_div_ps(sa, c255);
        let ad = _mm256_div_ps(da, c255);
        let inv_as = _mm256_sub_ps(one, as_);
        let inv_ad = _mm256_sub_ps(one, ad);
        let denom_s = _mm256_mul_ps(c255, as_);
        let denom_d = _mm256_mul_ps(c255, ad);
        let wa = _mm256_mul_ps(denom_s, ad);
        let as_nz = _mm256_cmp_ps::<_CMP_NEQ_OQ>(as_, zero);
        let ad_nz = _mm256_cmp_ps::<_CMP_NEQ_OQ>(ad, zero);
        let cs_r = _mm256_blendv_ps(zero, _mm256_div_ps(sr, denom_s), as_nz);
        let cs_g = _mm256_blendv_ps(zero, _mm256_div_ps(sg, denom_s), as_nz);
        let cs_b = _mm256_blendv_ps(zero, _mm256_div_ps(sb, denom_s), as_nz);
        let cb_r = _mm256_blendv_ps(zero, _mm256_div_ps(dr, denom_d), ad_nz);
        let cb_g = _mm256_blendv_ps(zero, _mm256_div_ps(dg, denom_d), ad_nz);
        let cb_b = _mm256_blendv_ps(zero, _mm256_div_ps(db, denom_d), ad_nz);
        let br = blend_plane::<TAG>(cb_r, cs_r, one);
        let bg = blend_plane::<TAG>(cb_g, cs_g, one);
        let bb = blend_plane::<TAG>(cb_b, cs_b, one);
        (
            _mm256_add_ps(
                _mm256_add_ps(_mm256_mul_ps(sr, inv_ad), _mm256_mul_ps(dr, inv_as)),
                _mm256_mul_ps(wa, br),
            ),
            _mm256_add_ps(
                _mm256_add_ps(_mm256_mul_ps(sg, inv_ad), _mm256_mul_ps(dg, inv_as)),
                _mm256_mul_ps(wa, bg),
            ),
            _mm256_add_ps(
                _mm256_add_ps(_mm256_mul_ps(sb, inv_ad), _mm256_mul_ps(db, inv_as)),
                _mm256_mul_ps(wa, bb),
            ),
            _mm256_add_ps(sa, _mm256_mul_ps(da, inv_as)),
        )
    };
    let or = round_clamp_byte(_mm256_blendv_ps(dr, nr, active));
    let og = round_clamp_byte(_mm256_blendv_ps(dg, ng, active));
    let ob = round_clamp_byte(_mm256_blendv_ps(db, nb, active));
    let oa = round_clamp_byte(_mm256_blendv_ps(da, na, active));
    interleave_rgba(or, og, ob, oa, shuf)
}

#[inline]
#[target_feature(enable = "avx2")]
fn blend_mode_strip<const TAG: u8>(
    dst: &mut [u8],
    src: &[u8],
    op: f32,
    op_v: __m256,
    shuf: __m256i,
    perm: __m256i,
) {
    let len = dst.len().min(src.len());
    let (dst_chunks, dst_tail) = dst[..len].as_chunks_mut::<32>();
    let (src_chunks, src_tail) = src[..len].as_chunks::<32>();
    let alpha_mask = _mm256_set1_epi32(0xff00_0000u32 as i32);
    for (d, s) in dst_chunks.iter_mut().zip(src_chunks) {
        // SAFETY: s and d are disjoint 32-byte arrays; loadu/storeu allow any alignment.
        unsafe {
            let sv = _mm256_loadu_si256(s.as_ptr().cast());
            if _mm256_testz_si256(sv, alpha_mask) != 0 {
                continue;
            }
            let dv = _mm256_loadu_si256(d.as_ptr().cast());
            let out = blend_mode_words::<TAG>(dv, sv, op_v, shuf, perm);
            _mm256_storeu_si256(d.as_mut_ptr().cast(), out);
        }
    }
    if !dst_tail.is_empty() {
        super::blend_scalar_mode::<TAG>(dst_tail, src_tail, op);
    }
}

/// Blend eight pixels per vector for a non-Normal mode. The caller must check
/// for AVX2 support; output is bit-identical to the scalar kernel.
#[target_feature(enable = "avx2")]
pub(super) fn blend_mode_avx2<const TAG: u8>(dst: &mut [u8], src: &[u8], op: f32) {
    let op_v = _mm256_set1_ps(op);
    let (shuf, perm) = mode_masks();
    blend_mode_strip::<TAG>(dst, src, op, op_v, shuf, perm);
}

/// Blend one scanline of a non-Normal layer; masks and the opacity vector are
/// built once per row and the per-tile fragments use the inlined strip kernel.
#[target_feature(enable = "avx2")]
pub(super) fn blend_mode_row_avx2<const TAG: u8>(
    dst: &mut [u8],
    layer: &Layer,
    row: usize,
    x: usize,
    rw: usize,
    op: f32,
) {
    let op_v = _mm256_set1_ps(op);
    let (shuf, perm) = mode_masks();
    layer.pixels.row(row, x..x + rw, true, |col, src| {
        let d = &mut dst[col * 4..col * 4 + src.len()];
        blend_mode_strip::<TAG>(d, src, op, op_v, shuf, perm);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    #[test]
    fn zero_opacity_avx2_normal_blend_leaves_dst_unchanged() {
        if !std::is_x86_feature_detected!("avx2") {
            return;
        }
        let src = vec![255u8; 64];
        let original = vec![7u8; 64];
        let mut dst = original.clone();
        // SAFETY: AVX2 support checked above.
        unsafe {
            blend_avx2::<false>(&mut dst, &src, 0);
        }
        assert_eq!(dst, original);
    }
}
