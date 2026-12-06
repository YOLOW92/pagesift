#![allow(unsafe_code)]

//! SIMD-accelerated 16-dimensional f32 sketch dot-product and L2 normalization.
//! Uses exclusively unaligned loads/stores (`loadu_ps`/`storeu_ps`) and pure `mul`/`add`
//! (no unguarded FMA instructions) with runtime CPUID dispatch and scalar fallback.

// [推导] 与 tokenize_unified::SKETCH_DIM = 16 对齐
const DIM: usize = 16;
// [推导] AVX2 单次处理 8 个 f32（256 位）
#[cfg(target_arch = "x86_64")]
const AVX2_F32_LANES: usize = 8;
// [推导] SSE2 单次处理 4 个 f32（128 位）
#[cfg(target_arch = "x86_64")]
const SSE2_F32_LANES: usize = 4;
// [推导] SSE2 水平规约第一趟 shuffle 掩码 (2,3,0,1) = 0x4E
#[cfg(target_arch = "x86_64")]
const SHUFFLE_HI_LO_PAIRS: i32 = 0x4E;
// [推导] SSE2 水平规约第二趟 shuffle 掩码 (lane 1 -> lane 0) = 0x01
#[cfg(target_arch = "x86_64")]
const SHUFFLE_LANE1_TO_0: i32 = 0x01;

#[inline]
fn dot_16_scalar(a: &[f32; DIM], b: &[f32; DIM]) -> f32 {
    let mut dot = 0.0f32;
    for i in 0..DIM {
        dot += a[i] * b[i];
    }
    dot
}

#[inline]
fn normalize_l2_16_scalar(sketch: &mut [f32; DIM]) {
    let norm_sq = dot_16_scalar(sketch, sketch);
    if norm_sq > 0.0 && norm_sq.is_finite() {
        let inv = 1.0 / norm_sq.sqrt();
        for v in sketch.iter_mut() {
            *v *= inv;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn dot_16_avx2(a: &[f32; DIM], b: &[f32; DIM]) -> f32 {
    use std::arch::x86_64::*;
    // SAFETY: `a` and `b` have length `DIM = 16 >= 2 * AVX2_F32_LANES`; `_mm256_loadu_ps` supports 4-byte alignment.
    let (a0, b0, a1, b1) = unsafe {
        (
            _mm256_loadu_ps(a.as_ptr()),
            _mm256_loadu_ps(b.as_ptr()),
            _mm256_loadu_ps(a.as_ptr().add(AVX2_F32_LANES)),
            _mm256_loadu_ps(b.as_ptr().add(AVX2_F32_LANES)),
        )
    };
    let sum8 = _mm256_add_ps(_mm256_mul_ps(a0, b0), _mm256_mul_ps(a1, b1));
    let hi = _mm256_extractf128_ps(sum8, 1);
    let lo = _mm256_castps256_ps128(sum8);
    let sum4 = _mm_add_ps(lo, hi);
    let sum2 = _mm_add_ps(sum4, _mm_shuffle_ps(sum4, sum4, SHUFFLE_HI_LO_PAIRS));
    let sum1 = _mm_add_ss(sum2, _mm_shuffle_ps(sum2, sum2, SHUFFLE_LANE1_TO_0));
    _mm_cvtss_f32(sum1)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn normalize_l2_16_avx2(sketch: &mut [f32; DIM]) {
    use std::arch::x86_64::*;
    // SAFETY: `sketch` has length `DIM = 16 >= 2 * AVX2_F32_LANES`; `loadu`/`storeu` handle 4-byte alignment.
    let v0 = unsafe { _mm256_loadu_ps(sketch.as_ptr()) };
    // SAFETY: `sketch.as_ptr().add(AVX2_F32_LANES)` is within the 16-element array.
    let v1 = unsafe { _mm256_loadu_ps(sketch.as_ptr().add(AVX2_F32_LANES)) };
    let sum8 = _mm256_add_ps(_mm256_mul_ps(v0, v0), _mm256_mul_ps(v1, v1));
    let hi = _mm256_extractf128_ps(sum8, 1);
    let lo = _mm256_castps256_ps128(sum8);
    let sum4 = _mm_add_ps(lo, hi);
    let sum2 = _mm_add_ps(sum4, _mm_shuffle_ps(sum4, sum4, SHUFFLE_HI_LO_PAIRS));
    let norm_sq = _mm_cvtss_f32(_mm_add_ss(
        sum2,
        _mm_shuffle_ps(sum2, sum2, SHUFFLE_LANE1_TO_0),
    ));
    if norm_sq > 0.0 && norm_sq.is_finite() {
        let inv = _mm256_set1_ps(1.0 / norm_sq.sqrt());
        // SAFETY: `sketch` holds 16 `f32` elements and no aliasing references exist to `sketch`.
        unsafe {
            _mm256_storeu_ps(sketch.as_mut_ptr(), _mm256_mul_ps(v0, inv));
            _mm256_storeu_ps(
                sketch.as_mut_ptr().add(AVX2_F32_LANES),
                _mm256_mul_ps(v1, inv),
            );
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn dot_16_sse2(a: &[f32; DIM], b: &[f32; DIM]) -> f32 {
    use std::arch::x86_64::*;
    let mut acc = _mm_setzero_ps();
    let mut i = 0usize;
    while i < DIM {
        // SAFETY: `i + SSE2_F32_LANES <= DIM = 16`, and `_mm_loadu_ps` accepts 4-byte aligned pointers.
        let (va, vb) = unsafe {
            (
                _mm_loadu_ps(a.as_ptr().add(i)),
                _mm_loadu_ps(b.as_ptr().add(i)),
            )
        };
        acc = _mm_add_ps(acc, _mm_mul_ps(va, vb));
        i += SSE2_F32_LANES;
    }
    let sum2 = _mm_add_ps(acc, _mm_shuffle_ps(acc, acc, SHUFFLE_HI_LO_PAIRS));
    _mm_cvtss_f32(_mm_add_ss(
        sum2,
        _mm_shuffle_ps(sum2, sum2, SHUFFLE_LANE1_TO_0),
    ))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn normalize_l2_16_sse2(sketch: &mut [f32; DIM]) {
    use std::arch::x86_64::*;
    let mut acc = _mm_setzero_ps();
    let mut i = 0usize;
    while i < DIM {
        // SAFETY: `i + SSE2_F32_LANES <= DIM = 16`, and `_mm_loadu_ps` accepts 4-byte aligned pointers.
        let v = unsafe { _mm_loadu_ps(sketch.as_ptr().add(i)) };
        acc = _mm_add_ps(acc, _mm_mul_ps(v, v));
        i += SSE2_F32_LANES;
    }
    let sum2 = _mm_add_ps(acc, _mm_shuffle_ps(acc, acc, SHUFFLE_HI_LO_PAIRS));
    let norm_sq = _mm_cvtss_f32(_mm_add_ss(
        sum2,
        _mm_shuffle_ps(sum2, sum2, SHUFFLE_LANE1_TO_0),
    ));
    if norm_sq > 0.0 && norm_sq.is_finite() {
        let inv = _mm_set1_ps(1.0 / norm_sq.sqrt());
        let mut j = 0usize;
        while j < DIM {
            // SAFETY: `j + SSE2_F32_LANES <= DIM = 16`, exclusive `&mut` access to `sketch`, unaligned load/store.
            unsafe {
                let v = _mm_loadu_ps(sketch.as_ptr().add(j));
                _mm_storeu_ps(sketch.as_mut_ptr().add(j), _mm_mul_ps(v, inv));
            }
            j += SSE2_F32_LANES;
        }
    }
}

#[inline]
pub(super) fn dot_16(a: &[f32; DIM], b: &[f32; DIM]) -> f32 {
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: `std::is_x86_feature_detected!("avx2")` guarantees AVX2 support at runtime.
            return unsafe { dot_16_avx2(a, b) };
        }
        if std::is_x86_feature_detected!("sse2") {
            // SAFETY: `std::is_x86_feature_detected!("sse2")` guarantees SSE2 support at runtime.
            return unsafe { dot_16_sse2(a, b) };
        }
    }
    dot_16_scalar(a, b)
}

#[inline]
pub(super) fn normalize_l2_16(sketch: &mut [f32; DIM]) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: `std::is_x86_feature_detected!("avx2")` guarantees AVX2 support at runtime.
            unsafe { normalize_l2_16_avx2(sketch) };
            return;
        }
        if std::is_x86_feature_detected!("sse2") {
            // SAFETY: `std::is_x86_feature_detected!("sse2")` guarantees SSE2 support at runtime.
            unsafe { normalize_l2_16_sse2(sketch) };
            return;
        }
    }
    normalize_l2_16_scalar(sketch);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sketch_simd_parity_and_edge_cases() {
        let a = [
            0.1, -0.2, 0.3, -0.4, 0.5, -0.6, 0.7, -0.8, 0.9, -1.0, 1.1, -1.2, 1.3, -1.4, 1.5, -1.6,
        ];
        let b = [
            -0.5, 0.4, 0.3, -0.2, 0.1, 0.9, -0.8, 0.7, -0.6, 0.5, -0.4, 0.3, -0.2, 0.1, 0.0, 0.2,
        ];
        let scalar = dot_16_scalar(&a, &b);
        let simd = dot_16(&a, &b);
        assert!((simd - scalar).abs() < 1e-5, "simd={simd} scalar={scalar}");

        let mut s_simd = a;
        let mut s_scalar = a;
        normalize_l2_16(&mut s_simd);
        normalize_l2_16_scalar(&mut s_scalar);
        for i in 0..DIM {
            assert!(
                (s_simd[i] - s_scalar[i]).abs() < 1e-5,
                "idx={i} simd={} scalar={}",
                s_simd[i],
                s_scalar[i]
            );
        }

        // All zeros, NaN, Inf, overflow (1e30), underflow (1e-30)
        let mut zeros = [0.0f32; DIM];
        normalize_l2_16(&mut zeros);
        assert_eq!(zeros, [0.0f32; DIM]);
        assert_eq!(dot_16(&zeros, &a), 0.0);

        let mut with_nan = a;
        with_nan[5] = f32::NAN;
        let orig_nan = with_nan;
        normalize_l2_16(&mut with_nan);
        assert!(with_nan[5].is_nan());
        assert_eq!(with_nan[0], orig_nan[0]);
        assert!(dot_16(&with_nan, &a).is_nan());

        let mut with_inf = a;
        with_inf[12] = f32::INFINITY;
        normalize_l2_16(&mut with_inf);
        assert_eq!(with_inf[0], a[0]);

        let mut big = [1e30f32; DIM];
        let mut big_scalar = big;
        normalize_l2_16(&mut big);
        normalize_l2_16_scalar(&mut big_scalar);
        assert_eq!(big, big_scalar); // 1e30^2 overflows f32 -> norm_sq is Inf -> unchanged

        let mut tiny = [1e-30f32; DIM];
        let mut tiny_scalar = tiny;
        normalize_l2_16(&mut tiny);
        normalize_l2_16_scalar(&mut tiny_scalar);
        assert_eq!(tiny, tiny_scalar); // 1e-30^2 underflows to 0 -> unchanged
    }
}
