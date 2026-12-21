#[cfg(target_arch = "x86")]
use std::arch::x86::*;
#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;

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

#[inline]
#[target_feature(enable = "avx2")]
fn blend_words<const FULL: bool>(dst: __m256i, src: __m256i, opacity: __m256i) -> __m256i {
    let src = if FULL { src } else { scale(src, opacity) };
    // Each group of four words is RGBA. Broadcast the *rounded* source alpha.
    let alpha = _mm256_shufflehi_epi16::<0xff>(_mm256_shufflelo_epi16::<0xff>(src));
    let inverse = _mm256_sub_epi16(_mm256_set1_epi16(255), alpha);
    // Match the scalar early return even for nonzero RGB with zero effective alpha.
    let transparent = _mm256_cmpeq_epi16(alpha, _mm256_setzero_si256());
    _mm256_add_epi16(_mm256_andnot_si256(transparent, src), scale(dst, inverse))
}

/// Blend eight pixels per vector. The caller must check for AVX2 support.
#[target_feature(enable = "avx2")]
pub(super) fn blend_avx2<const FULL: bool>(dst: &mut [u8], src: &[u8], op_q: u32) {
    let len = dst.len().min(src.len());
    let (dst, dst_tail) = dst[..len].as_chunks_mut::<32>();
    let (src, src_tail) = src[..len].as_chunks::<32>();
    let zero = _mm256_setzero_si256();
    let alpha_mask = _mm256_set1_epi32(0xff00_0000u32 as i32);
    let opacity = _mm256_set1_epi16(op_q as i16);
    for (d, s) in dst.iter_mut().zip(src) {
        // SAFETY: s and d are disjoint 32-byte arrays; loadu/storeu allow any alignment.
        unsafe {
            let s = _mm256_loadu_si256(s.as_ptr().cast());
            if _mm256_testz_si256(s, alpha_mask) != 0 {
                continue;
            }
            let out = if FULL && _mm256_testc_si256(s, alpha_mask) != 0 {
                s
            } else {
                let d = _mm256_loadu_si256(d.as_ptr().cast());
                // Unpack and saturating pack both operate within each 128-bit lane.
                let lo = blend_words::<FULL>(
                    _mm256_unpacklo_epi8(d, zero),
                    _mm256_unpacklo_epi8(s, zero),
                    opacity,
                );
                let hi = blend_words::<FULL>(
                    _mm256_unpackhi_epi8(d, zero),
                    _mm256_unpackhi_epi8(s, zero),
                    opacity,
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
