//! 运行时分发（AVX2 / SSE2 / 标量）的安全封装字节与字符集预扫描原语。
//!
//! 本模块仅向 `pagesift-net` 内部提供 100% safe 函数签名，所有 `unsafe` 均被隔离在本文件内并附带明确不变量。

// [协议] x86_64 AVX2 向量宽度 32 字节
#[cfg(target_arch = "x86_64")]
const AVX2_LANES: usize = 32;
// [协议] x86_64 SSE2 向量宽度 16 字节
#[cfg(target_arch = "x86_64")]
const SSE2_LANES: usize = 16;
// [协议] ASCII 最高位掩码 0x80（单字节与 8 字节 SWAR）
const ASCII_HIGH_BYTE: u8 = 0x80;
// [协议] SWAR 8 字节并行最高位掩码
const ASCII_HIGH_SWAR: u64 = 0x8080_8080_8080_8080;
// [协议] SWAR 单次步长 8 字节
const SWAR_LANES: usize = 8;
// [协议] 32B 掩码中偶数字节位（0, 2, ..., 30）
#[cfg(target_arch = "x86_64")]
const EVEN_MASK_32: u32 = 0x5555_5555;
// [协议] 32B 掩码中奇数字节位（1, 3, ..., 31）
#[cfg(target_arch = "x86_64")]
const ODD_MASK_32: u32 = 0xAAAA_AAAA;
// [协议] 32B 掩码中每 4 字节组的首字节位（0, 4, ..., 28）
#[cfg(target_arch = "x86_64")]
const QUAD_MASK_32: u32 = 0x1111_1111;
// [协议] 16B 掩码中偶数字节位
#[cfg(target_arch = "x86_64")]
const EVEN_MASK_16: u32 = 0x5555;
// [协议] 16B 掩码中奇数字节位
#[cfg(target_arch = "x86_64")]
const ODD_MASK_16: u32 = 0xAAAA;
// [协议] 16B 掩码中每 4 字节组的首字节位
#[cfg(target_arch = "x86_64")]
const QUAD_MASK_16: u32 = 0x1111;
// [协议] 16B movemask 有效低 16 位掩码
#[cfg(target_arch = "x86_64")]
const SSE2_MASK_16: u32 = 0xFFFF;
// [推导] 4 字节组（UTF-32）步长
const UTF32_STRIDE: usize = 4;
// [推导] 4 字节组中第 3 字节偏移
const UTF32_B3_OFF: usize = 3;
// [协议] ASCII 空白分隔符字节：空格
const DELIM_SPACE: u8 = 0x20;
// [协议] ASCII 空白分隔符字节：LF
const DELIM_LF: u8 = 0x0A;
// [协议] ASCII 空白分隔符字节：CR
const DELIM_CR: u8 = 0x0D;
// [协议] ASCII 空白分隔符字节：TAB
const DELIM_TAB: u8 = 0x09;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MultiByteProfile {
    pub le32: usize,
    pub be32: usize,
    pub even_zeros: usize,
    pub odd_zeros: usize,
    pub even_non_zeros: usize,
    pub odd_non_zeros: usize,
    pub le_delims: usize,
    pub be_delims: usize,
}

#[inline]
pub(crate) fn find_byte(hay: &[u8], needle: u8) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        if hay.len() >= AVX2_LANES && std::is_x86_feature_detected!("avx2") {
            // SAFETY: 已通过 is_x86_feature_detected!("avx2") 运行时确认 CPU 支持 AVX2。
            #[allow(unsafe_code)]
            return unsafe { find_byte_avx2(hay, needle) };
        }
        if hay.len() >= SSE2_LANES && std::is_x86_feature_detected!("sse2") {
            // SAFETY: 已通过 is_x86_feature_detected!("sse2") 运行时确认 CPU 支持 SSE2。
            #[allow(unsafe_code)]
            return unsafe { find_byte_sse2(hay, needle) };
        }
    }
    find_byte_scalar(hay, needle)
}

#[inline]
pub(crate) fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() == 1 {
        return find_byte(hay, needle[0]);
    }
    if needle.len() > hay.len() {
        return None;
    }
    let first = needle[0];
    let last_off = needle.len() - 1;
    let last = needle[last_off];
    let limit = hay.len() - last_off;
    let mut i = 0;
    while i < limit {
        let rel = find_byte(&hay[i..limit], first)?;
        let idx = i + rel;
        if hay[idx + last_off] == last && &hay[idx..idx + needle.len()] == needle {
            return Some(idx);
        }
        i = idx + 1;
    }
    None
}

#[inline]
pub(crate) fn is_ascii(bytes: &[u8]) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= AVX2_LANES && std::is_x86_feature_detected!("avx2") {
            // SAFETY: 已通过 is_x86_feature_detected!("avx2") 运行时确认 CPU 支持 AVX2。
            #[allow(unsafe_code)]
            return unsafe { is_ascii_avx2(bytes) };
        }
        if bytes.len() >= SSE2_LANES && std::is_x86_feature_detected!("sse2") {
            // SAFETY: 已通过 is_x86_feature_detected!("sse2") 运行时确认 CPU 支持 SSE2。
            #[allow(unsafe_code)]
            return unsafe { is_ascii_sse2(bytes) };
        }
    }
    is_ascii_scalar(bytes)
}

#[inline]
pub(crate) fn count_high_bytes_capped(bytes: &[u8], cap: usize) -> usize {
    if cap == 0 || bytes.is_empty() {
        return 0;
    }
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= AVX2_LANES && std::is_x86_feature_detected!("avx2") {
            // SAFETY: 已通过 is_x86_feature_detected!("avx2") 运行时确认 CPU 支持 AVX2。
            #[allow(unsafe_code)]
            return unsafe { count_high_avx2(bytes, cap) };
        }
        if bytes.len() >= SSE2_LANES && std::is_x86_feature_detected!("sse2") {
            // SAFETY: 已通过 is_x86_feature_detected!("sse2") 运行时确认 CPU 支持 SSE2。
            #[allow(unsafe_code)]
            return unsafe { count_high_sse2(bytes, cap) };
        }
    }
    count_high_scalar(bytes, cap)
}

#[inline]
pub(crate) fn scan_multibyte_profile(sample: &[u8]) -> MultiByteProfile {
    #[cfg(target_arch = "x86_64")]
    {
        if sample.len() >= AVX2_LANES && std::is_x86_feature_detected!("avx2") {
            // SAFETY: 已通过 is_x86_feature_detected!("avx2") 运行时确认 CPU 支持 AVX2。
            #[allow(unsafe_code)]
            return unsafe { scan_multibyte_avx2(sample) };
        }
        if sample.len() >= SSE2_LANES && std::is_x86_feature_detected!("sse2") {
            // SAFETY: 已通过 is_x86_feature_detected!("sse2") 运行时确认 CPU 支持 SSE2。
            #[allow(unsafe_code)]
            return unsafe { scan_multibyte_sse2(sample) };
        }
    }
    let mut prof = MultiByteProfile::default();
    scan_multibyte_tail_scalar(sample, 0, &mut prof);
    prof
}

#[inline]
fn find_byte_scalar(hay: &[u8], needle: u8) -> Option<usize> {
    hay.iter().position(|&b| b == needle)
}

#[inline]
fn is_ascii_scalar(bytes: &[u8]) -> bool {
    let (chunks, rem) = bytes.as_chunks::<SWAR_LANES>();
    for chunk in chunks {
        let word = u64::from_ne_bytes(*chunk);
        if (word & ASCII_HIGH_SWAR) != 0 {
            return false;
        }
    }
    rem.iter().all(|&b| b < ASCII_HIGH_BYTE)
}

#[inline]
fn count_high_scalar(bytes: &[u8], cap: usize) -> usize {
    let mut count = 0usize;
    for &b in bytes {
        if b >= ASCII_HIGH_BYTE {
            count += 1;
            if count >= cap {
                return cap;
            }
        }
    }
    count
}

#[inline]
fn scan_multibyte_tail_scalar(sample: &[u8], start_byte: usize, prof: &mut MultiByteProfile) {
    let tail = &sample[start_byte..];
    let chunks = tail.len() / UTF32_STRIDE;
    for c in 0..chunks {
        let base = c * UTF32_STRIDE;
        let b0 = tail[base];
        let b1 = tail[base + 1];
        let b2 = tail[base + 2];
        let b3 = tail[base + UTF32_B3_OFF];
        if b2 == 0 && b3 == 0 && (b0 != 0 || b1 != 0) {
            prof.le32 += 1;
        } else if b0 == 0 && b1 == 0 && (b2 != 0 || b3 != 0) {
            prof.be32 += 1;
        }
    }
    let pairs = tail.len() / 2;
    for p in 0..pairs {
        let b0 = tail[p * 2];
        let b1 = tail[p * 2 + 1];
        if b0 == 0 {
            prof.even_zeros += 1;
        } else {
            prof.even_non_zeros += 1;
        }
        if b1 == 0 {
            prof.odd_zeros += 1;
        } else {
            prof.odd_non_zeros += 1;
        }
        if matches!(b0, DELIM_SPACE | DELIM_LF | DELIM_CR | DELIM_TAB) && b1 == 0 {
            prof.le_delims += 1;
        } else if b0 == 0 && matches!(b1, DELIM_SPACE | DELIM_LF | DELIM_CR | DELIM_TAB) {
            prof.be_delims += 1;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
// SAFETY: 调用方必须已通过 std::is_x86_feature_detected!("avx2") 确认当前 CPU 支持 AVX2。
#[allow(unsafe_code)]
unsafe fn find_byte_avx2(hay: &[u8], needle: u8) -> Option<usize> {
    use core::arch::x86_64::*;
    let target = _mm256_set1_epi8(needle as i8);
    let mut i = 0;
    while i + AVX2_LANES <= hay.len() {
        // SAFETY: i + 32 <= hay.len() 保证连续 32 字节可读；_mm256_loadu_si256 支持任意非对齐地址。
        let chunk = unsafe { _mm256_loadu_si256(hay.as_ptr().add(i).cast::<__m256i>()) };
        let mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(chunk, target)) as u32;
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += AVX2_LANES;
    }
    find_byte_scalar(&hay[i..], needle).map(|off| i + off)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
// SAFETY: 调用方必须已通过 std::is_x86_feature_detected!("sse2") 确认当前 CPU 支持 SSE2。
#[allow(unsafe_code)]
unsafe fn find_byte_sse2(hay: &[u8], needle: u8) -> Option<usize> {
    use core::arch::x86_64::*;
    let target = _mm_set1_epi8(needle as i8);
    let mut i = 0;
    while i + SSE2_LANES <= hay.len() {
        // SAFETY: i + 16 <= hay.len() 保证连续 16 字节可读；_mm_loadu_si128 支持任意非对齐地址。
        let chunk = unsafe { _mm_loadu_si128(hay.as_ptr().add(i).cast::<__m128i>()) };
        let mask = (_mm_movemask_epi8(_mm_cmpeq_epi8(chunk, target)) as u32) & SSE2_MASK_16;
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += SSE2_LANES;
    }
    find_byte_scalar(&hay[i..], needle).map(|off| i + off)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
// SAFETY: 调用方必须已通过 std::is_x86_feature_detected!("avx2") 确认当前 CPU 支持 AVX2。
#[allow(unsafe_code)]
unsafe fn is_ascii_avx2(bytes: &[u8]) -> bool {
    use core::arch::x86_64::*;
    let mut i = 0;
    while i + AVX2_LANES <= bytes.len() {
        // SAFETY: i + 32 <= bytes.len() 保证连续 32 字节可读；loadu 无对齐要求。
        let chunk = unsafe { _mm256_loadu_si256(bytes.as_ptr().add(i).cast::<__m256i>()) };
        if _mm256_movemask_epi8(chunk) != 0 {
            return false;
        }
        i += AVX2_LANES;
    }
    is_ascii_scalar(&bytes[i..])
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
// SAFETY: 调用方必须已通过 std::is_x86_feature_detected!("sse2") 确认当前 CPU 支持 SSE2。
#[allow(unsafe_code)]
unsafe fn is_ascii_sse2(bytes: &[u8]) -> bool {
    use core::arch::x86_64::*;
    let mut i = 0;
    while i + SSE2_LANES <= bytes.len() {
        // SAFETY: i + 16 <= bytes.len() 保证连续 16 字节可读；loadu 无对齐要求。
        let chunk = unsafe { _mm_loadu_si128(bytes.as_ptr().add(i).cast::<__m128i>()) };
        if _mm_movemask_epi8(chunk) != 0 {
            return false;
        }
        i += SSE2_LANES;
    }
    is_ascii_scalar(&bytes[i..])
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
// SAFETY: 调用方必须已通过 std::is_x86_feature_detected!("avx2") 确认当前 CPU 支持 AVX2。
#[allow(unsafe_code)]
unsafe fn count_high_avx2(bytes: &[u8], cap: usize) -> usize {
    use core::arch::x86_64::*;
    let mut count = 0usize;
    let mut i = 0;
    while i + AVX2_LANES <= bytes.len() {
        // SAFETY: i + 32 <= bytes.len() 保证连续 32 字节可读；loadu 无对齐要求。
        let chunk = unsafe { _mm256_loadu_si256(bytes.as_ptr().add(i).cast::<__m256i>()) };
        let mask = _mm256_movemask_epi8(chunk) as u32;
        count += mask.count_ones() as usize;
        if count >= cap {
            return cap;
        }
        i += AVX2_LANES;
    }
    (count + count_high_scalar(&bytes[i..], cap - count)).min(cap)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
// SAFETY: 调用方必须已通过 std::is_x86_feature_detected!("sse2") 确认当前 CPU 支持 SSE2。
#[allow(unsafe_code)]
unsafe fn count_high_sse2(bytes: &[u8], cap: usize) -> usize {
    use core::arch::x86_64::*;
    let mut count = 0usize;
    let mut i = 0;
    while i + SSE2_LANES <= bytes.len() {
        // SAFETY: i + 16 <= bytes.len() 保证连续 16 字节可读；loadu 无对齐要求。
        let chunk = unsafe { _mm_loadu_si128(bytes.as_ptr().add(i).cast::<__m128i>()) };
        let mask = (_mm_movemask_epi8(chunk) as u32) & SSE2_MASK_16;
        count += mask.count_ones() as usize;
        if count >= cap {
            return cap;
        }
        i += SSE2_LANES;
    }
    (count + count_high_scalar(&bytes[i..], cap - count)).min(cap)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
// SAFETY: 调用方必须已通过 std::is_x86_feature_detected!("avx2") 确认当前 CPU 支持 AVX2。
#[allow(unsafe_code)]
unsafe fn scan_multibyte_avx2(sample: &[u8]) -> MultiByteProfile {
    use core::arch::x86_64::*;
    // [推导] 32B 含 16 个 2B 对
    const PAIRS_PER_AVX2: usize = 16;
    let mut prof = MultiByteProfile::default();
    let zero = _mm256_setzero_si256();
    let v_sp = _mm256_set1_epi8(DELIM_SPACE as i8);
    let v_lf = _mm256_set1_epi8(DELIM_LF as i8);
    let v_cr = _mm256_set1_epi8(DELIM_CR as i8);
    let v_tab = _mm256_set1_epi8(DELIM_TAB as i8);

    let mut i = 0;
    while i + AVX2_LANES <= sample.len() {
        // SAFETY: i + 32 <= sample.len() 保证连续 32 字节可读；loadu 支持任意对齐。
        let v = unsafe { _mm256_loadu_si256(sample.as_ptr().add(i).cast::<__m256i>()) };
        let z = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, zero)) as u32;
        let nz = !z;

        prof.le32 += (((z >> 2) & (z >> UTF32_B3_OFF)) & (nz | (nz >> 1)) & QUAD_MASK_32)
            .count_ones() as usize;
        prof.be32 += ((z & (z >> 1)) & ((nz >> 2) | (nz >> UTF32_B3_OFF)) & QUAD_MASK_32)
            .count_ones() as usize;

        let ez = (z & EVEN_MASK_32).count_ones() as usize;
        let oz = (z & ODD_MASK_32).count_ones() as usize;
        prof.even_zeros += ez;
        prof.even_non_zeros += PAIRS_PER_AVX2 - ez;
        prof.odd_zeros += oz;
        prof.odd_non_zeros += PAIRS_PER_AVX2 - oz;

        let d_vec = _mm256_or_si256(
            _mm256_or_si256(_mm256_cmpeq_epi8(v, v_sp), _mm256_cmpeq_epi8(v, v_lf)),
            _mm256_or_si256(_mm256_cmpeq_epi8(v, v_cr), _mm256_cmpeq_epi8(v, v_tab)),
        );
        let d = _mm256_movemask_epi8(d_vec) as u32;
        prof.le_delims += (d & (z >> 1) & EVEN_MASK_32).count_ones() as usize;
        prof.be_delims += (d & (z << 1) & ODD_MASK_32).count_ones() as usize;

        i += AVX2_LANES;
    }
    scan_multibyte_tail_scalar(sample, i, &mut prof);
    prof
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
// SAFETY: 调用方必须已通过 std::is_x86_feature_detected!("sse2") 确认当前 CPU 支持 SSE2。
#[allow(unsafe_code)]
unsafe fn scan_multibyte_sse2(sample: &[u8]) -> MultiByteProfile {
    use core::arch::x86_64::*;
    // [推导] 16B 含 8 个 2B 对
    const PAIRS_PER_SSE2: usize = 8;
    let mut prof = MultiByteProfile::default();
    let zero = _mm_setzero_si128();
    let v_sp = _mm_set1_epi8(DELIM_SPACE as i8);
    let v_lf = _mm_set1_epi8(DELIM_LF as i8);
    let v_cr = _mm_set1_epi8(DELIM_CR as i8);
    let v_tab = _mm_set1_epi8(DELIM_TAB as i8);

    let mut i = 0;
    while i + SSE2_LANES <= sample.len() {
        // SAFETY: i + 16 <= sample.len() 保证连续 16 字节可读；loadu 支持任意对齐。
        let v = unsafe { _mm_loadu_si128(sample.as_ptr().add(i).cast::<__m128i>()) };
        let z = (_mm_movemask_epi8(_mm_cmpeq_epi8(v, zero)) as u32) & SSE2_MASK_16;
        let nz = (!z) & SSE2_MASK_16;

        prof.le32 += (((z >> 2) & (z >> UTF32_B3_OFF)) & (nz | (nz >> 1)) & QUAD_MASK_16)
            .count_ones() as usize;
        prof.be32 += ((z & (z >> 1)) & ((nz >> 2) | (nz >> UTF32_B3_OFF)) & QUAD_MASK_16)
            .count_ones() as usize;

        let ez = (z & EVEN_MASK_16).count_ones() as usize;
        let oz = (z & ODD_MASK_16).count_ones() as usize;
        prof.even_zeros += ez;
        prof.even_non_zeros += PAIRS_PER_SSE2 - ez;
        prof.odd_zeros += oz;
        prof.odd_non_zeros += PAIRS_PER_SSE2 - oz;

        let d_vec = _mm_or_si128(
            _mm_or_si128(_mm_cmpeq_epi8(v, v_sp), _mm_cmpeq_epi8(v, v_lf)),
            _mm_or_si128(_mm_cmpeq_epi8(v, v_cr), _mm_cmpeq_epi8(v, v_tab)),
        );
        let d = (_mm_movemask_epi8(d_vec) as u32) & SSE2_MASK_16;
        prof.le_delims += (d & (z >> 1) & EVEN_MASK_16).count_ones() as usize;
        prof.be_delims += (d & (z << 1) & ODD_MASK_16).count_ones() as usize;

        i += SSE2_LANES;
    }
    scan_multibyte_tail_scalar(sample, i, &mut prof);
    prof
}
