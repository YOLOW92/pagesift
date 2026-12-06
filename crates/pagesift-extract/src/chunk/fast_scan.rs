#![allow(unsafe_code)]

//! SIMD / SWAR accelerated ASCII whitespace `{0x09..=0x0D, 0x20}` + non-ASCII (`>= 0x80`)
//! token boundary scanning for `tokenizer_cache`.

use super::is_cjk;

// [推导] AVX2 256 位向量宽度 32 字节
#[cfg(target_arch = "x86_64")]
const AVX2_LANES: usize = 32;
// [推导] SSE2 128 位向量宽度 16 字节
#[cfg(target_arch = "x86_64")]
const SSE2_LANES: usize = 16;
// [推导] 64 位寄存器 SWAR 宽度 8 字节
const SWAR_LANES: usize = 8;
// [策略] 初始 token 容量按每 6 字节 1 个 token 估算，最小 16 个
const TOKEN_EST_DIV: usize = 6;
const MIN_TOKEN_CAP: usize = 16; // [策略] token Vec 最小预分配容量
// [协议] ASCII 空白下界前驱 0x08（0x09 '\t' ..= 0x0D '\r'）
#[cfg(target_arch = "x86_64")]
const ASCII_WS_BELOW: i8 = 0x08;
// [协议] ASCII 空白上界后继 0x0E（0x09 '\t' ..= 0x0D '\r'）
#[cfg(target_arch = "x86_64")]
const ASCII_WS_ABOVE: i8 = 0x0E;
// [协议] ASCII 空格字节 0x20
#[cfg(target_arch = "x86_64")]
const ASCII_SPACE: u8 = 0x20;
// [协议] ASCII/UTF-8 最高位掩码 0x80（每字节）
const ASCII_HIGH_BYTE: u8 = 0x80;
// [协议] SWAR 每字节最高位掩码 0x80
const SWAR_HIGH_BIT: u64 = 0x8080_8080_8080_8080;
// [协议] SWAR 每字节低 7 位掩码 0x7F
const SWAR_LOW7_MASK: u64 = 0x7F7F_7F7F_7F7F_7F7F;
// [推导] low7 + 0x77 在无进位条件下当且仅当 b >= 0x09 时置位 bit 7
const SWAR_ADD_GE_09: u64 = 0x7777_7777_7777_7777;
// [推导] low7 + 0x72 在无进位条件下当且仅当 b >= 0x0E 时置位 bit 7
const SWAR_ADD_GE_0E: u64 = 0x7272_7272_7272_7272;
// [协议] SWAR 每字节 ASCII 空格 0x20
const SWAR_SPACE: u64 = 0x2020_2020_2020_2020;
// [协议] SSE2 16 字节全 1 掩码提取低 16 位
#[cfg(target_arch = "x86_64")]
const SSE2_MASK_16: u32 = 0xFFFF;
// [协议] 单字节位宽 8
const BITS_PER_BYTE: usize = 8;

#[derive(Clone, Copy)]
pub(super) struct CpuSimd {
    #[cfg(target_arch = "x86_64")]
    avx2: bool,
    #[cfg(target_arch = "x86_64")]
    sse2: bool,
}

#[inline]
pub(super) fn detect_simd() -> CpuSimd {
    CpuSimd {
        #[cfg(target_arch = "x86_64")]
        avx2: std::is_x86_feature_detected!("avx2"),
        #[cfg(target_arch = "x86_64")]
        sse2: std::is_x86_feature_detected!("sse2"),
    }
}

#[inline(always)]
fn is_ascii_ws(b: u8) -> bool {
    // [协议] ASCII 空白集合 {0x09..=0x0D, 0x20}
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

#[inline(always)]
fn push_tok(starts: &mut Vec<usize>, ends: &mut Option<&mut Vec<usize>>, s: usize, e: usize) {
    starts.push(s);
    if let Some(ev) = ends.as_deref_mut() {
        ev.push(e);
    }
}

#[inline(always)]
fn swar_ws_and_high(word: u64) -> (u64, u64) {
    let hi = word & SWAR_HIGH_BIT;
    let low7 = word & SWAR_LOW7_MASK;
    let ge_09 = low7.wrapping_add(SWAR_ADD_GE_09) & SWAR_HIGH_BIT;
    let ge_0e = low7.wrapping_add(SWAR_ADD_GE_0E) & SWAR_HIGH_BIT;
    let in_09_0d = ge_09 & (!ge_0e) & (!hi);
    let d_sp = low7 ^ SWAR_SPACE;
    let eq_20 = (!d_sp.wrapping_add(SWAR_LOW7_MASK)) & SWAR_HIGH_BIT & (!hi);
    (in_09_0d | eq_20, hi)
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn process_ascii_mask(
    base_pos: usize,
    ascii_len: usize,
    ws_mask: u32,
    valid: u32,
    cur_start: &mut Option<usize>,
    starts: &mut Vec<usize>,
    ends: &mut Option<&mut Vec<usize>>,
) {
    let ws = ws_mask & valid;
    let mut i = 0usize;
    while i < ascii_len {
        if let Some(s) = *cur_start {
            let rem_ws = ws >> i;
            if rem_ws == 0 {
                break;
            }
            let adv = rem_ws.trailing_zeros() as usize;
            push_tok(starts, ends, s, base_pos + i + adv);
            *cur_start = None;
            i += adv + 1;
        } else {
            let rem_word = ((!ws) & valid) >> i;
            if rem_word == 0 {
                break;
            }
            let adv = rem_word.trailing_zeros() as usize;
            *cur_start = Some(base_pos + i + adv);
            i += adv + 1;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_tokens_avx2(
    b: &[u8],
    pos: &mut usize,
    cur_start: &mut Option<usize>,
    starts: &mut Vec<usize>,
    ends: &mut Option<&mut Vec<usize>>,
) {
    use std::arch::x86_64::*;
    let sp = _mm256_set1_epi8(ASCII_SPACE as i8);
    let lo_bound = _mm256_set1_epi8(ASCII_WS_BELOW);
    let hi_bound = _mm256_set1_epi8(ASCII_WS_ABOVE);
    while *pos + AVX2_LANES <= b.len() {
        // SAFETY: `*pos + AVX2_LANES <= b.len()` ensures 32 readable bytes at `b.as_ptr().add(*pos)`;
        // `_mm256_loadu_si256` supports unaligned reads.
        let v = unsafe { _mm256_loadu_si256(b.as_ptr().add(*pos) as *const __m256i) };
        let hi = _mm256_movemask_epi8(v) as u32;
        let gt_08 = _mm256_cmpgt_epi8(v, lo_bound);
        let lt_0e = _mm256_cmpgt_epi8(hi_bound, v);
        let ws_vec = _mm256_or_si256(_mm256_and_si256(gt_08, lt_0e), _mm256_cmpeq_epi8(v, sp));
        let ws = _mm256_movemask_epi8(ws_vec) as u32;
        if hi == 0 {
            if ws == u32::MAX && cur_start.is_none() {
                *pos += AVX2_LANES;
                continue;
            }
            if ws == 0 {
                if cur_start.is_none() {
                    *cur_start = Some(*pos);
                }
                *pos += AVX2_LANES;
                continue;
            }
            process_ascii_mask(*pos, AVX2_LANES, ws, u32::MAX, cur_start, starts, ends);
            *pos += AVX2_LANES;
        } else {
            let ascii_len = hi.trailing_zeros() as usize;
            if ascii_len > 0 {
                let valid = (1u32 << ascii_len) - 1;
                process_ascii_mask(*pos, ascii_len, ws, valid, cur_start, starts, ends);
                *pos += ascii_len;
            }
            return;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn scan_tokens_sse2(
    b: &[u8],
    pos: &mut usize,
    cur_start: &mut Option<usize>,
    starts: &mut Vec<usize>,
    ends: &mut Option<&mut Vec<usize>>,
) {
    use std::arch::x86_64::*;
    let sp = _mm_set1_epi8(ASCII_SPACE as i8);
    let lo_bound = _mm_set1_epi8(ASCII_WS_BELOW);
    let hi_bound = _mm_set1_epi8(ASCII_WS_ABOVE);
    while *pos + SSE2_LANES <= b.len() {
        // SAFETY: `*pos + SSE2_LANES <= b.len()` ensures 16 readable bytes at `b.as_ptr().add(*pos)`;
        // `_mm_loadu_si128` supports unaligned reads.
        let v = unsafe { _mm_loadu_si128(b.as_ptr().add(*pos) as *const __m128i) };
        let hi = (_mm_movemask_epi8(v) as u32) & SSE2_MASK_16;
        let gt_08 = _mm_cmpgt_epi8(v, lo_bound);
        let lt_0e = _mm_cmpgt_epi8(hi_bound, v);
        let ws_vec = _mm_or_si128(_mm_and_si128(gt_08, lt_0e), _mm_cmpeq_epi8(v, sp));
        let ws = (_mm_movemask_epi8(ws_vec) as u32) & SSE2_MASK_16;
        if hi == 0 {
            if ws == SSE2_MASK_16 && cur_start.is_none() {
                *pos += SSE2_LANES;
                continue;
            }
            if ws == 0 {
                if cur_start.is_none() {
                    *cur_start = Some(*pos);
                }
                *pos += SSE2_LANES;
                continue;
            }
            process_ascii_mask(*pos, SSE2_LANES, ws, SSE2_MASK_16, cur_start, starts, ends);
            *pos += SSE2_LANES;
        } else {
            let ascii_len = hi.trailing_zeros() as usize;
            if ascii_len > 0 {
                let valid = (1u32 << ascii_len) - 1;
                process_ascii_mask(*pos, ascii_len, ws, valid, cur_start, starts, ends);
                *pos += ascii_len;
            }
            return;
        }
    }
}

fn collect_tokens_impl(text: &str, mut ends: Option<&mut Vec<usize>>) -> Vec<usize> {
    let b = text.as_bytes();
    let cap = (b.len() / TOKEN_EST_DIV).max(MIN_TOKEN_CAP);
    let mut starts = Vec::with_capacity(cap);
    if let Some(ev) = ends.as_deref_mut() {
        ev.reserve(cap);
    }
    let simd = detect_simd();
    let mut pos = 0usize;
    let mut cur_start: Option<usize> = None;

    while pos < b.len() {
        if b[pos] < ASCII_HIGH_BYTE {
            #[cfg(target_arch = "x86_64")]
            {
                if simd.avx2 && b.len() - pos >= AVX2_LANES {
                    // SAFETY: `simd.avx2` was verified via `std::is_x86_feature_detected!("avx2")`.
                    unsafe {
                        scan_tokens_avx2(b, &mut pos, &mut cur_start, &mut starts, &mut ends)
                    };
                } else if simd.sse2 && b.len() - pos >= SSE2_LANES {
                    // SAFETY: `simd.sse2` was verified via `std::is_x86_feature_detected!("sse2")`.
                    unsafe {
                        scan_tokens_sse2(b, &mut pos, &mut cur_start, &mut starts, &mut ends)
                    };
                }
            }
            #[cfg(not(target_arch = "x86_64"))]
            let _ = simd;

            while pos < b.len() && b[pos] < ASCII_HIGH_BYTE {
                if is_ascii_ws(b[pos]) {
                    if let Some(s) = cur_start.take() {
                        push_tok(&mut starts, &mut ends, s, pos);
                    }
                } else if cur_start.is_none() {
                    cur_start = Some(pos);
                }
                pos += 1;
            }
        } else {
            while pos < b.len() {
                if b[pos] < ASCII_HIGH_BYTE {
                    if is_ascii_ws(b[pos]) {
                        if let Some(s) = cur_start.take() {
                            push_tok(&mut starts, &mut ends, s, pos);
                        }
                        pos += 1;
                    }
                    break;
                }
                let Some(c) = text[pos..].chars().next() else {
                    pos = b.len();
                    break;
                };
                let next_pos = pos + c.len_utf8();
                if c.is_whitespace() {
                    if let Some(s) = cur_start.take() {
                        push_tok(&mut starts, &mut ends, s, pos);
                    }
                } else if is_cjk(c) {
                    if let Some(s) = cur_start.take() {
                        push_tok(&mut starts, &mut ends, s, pos);
                    }
                    push_tok(&mut starts, &mut ends, pos, next_pos);
                } else if cur_start.is_none() {
                    cur_start = Some(pos);
                }
                pos = next_pos;
            }
        }
    }

    if let Some(s) = cur_start.take() {
        push_tok(&mut starts, &mut ends, s, b.len());
    }
    starts
}

pub(super) fn collect_tokens(text: &str) -> (Vec<usize>, Vec<usize>) {
    let mut ends = Vec::new();
    let starts = collect_tokens_impl(text, Some(&mut ends));
    (starts, ends)
}

pub(super) fn collect_token_starts(text: &str) -> Vec<usize> {
    collect_tokens_impl(text, None)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn skip_ws_avx2(b: &[u8], mut pos: usize) -> usize {
    use std::arch::x86_64::*;
    let sp = _mm256_set1_epi8(ASCII_SPACE as i8);
    let lo_bound = _mm256_set1_epi8(ASCII_WS_BELOW);
    let hi_bound = _mm256_set1_epi8(ASCII_WS_ABOVE);
    while pos + AVX2_LANES <= b.len() {
        // SAFETY: `pos + AVX2_LANES <= b.len()` ensures 32 readable bytes; `loadu` accepts any alignment.
        let v = unsafe { _mm256_loadu_si256(b.as_ptr().add(pos) as *const __m256i) };
        let gt_08 = _mm256_cmpgt_epi8(v, lo_bound);
        let lt_0e = _mm256_cmpgt_epi8(hi_bound, v);
        let ws_vec = _mm256_or_si256(_mm256_and_si256(gt_08, lt_0e), _mm256_cmpeq_epi8(v, sp));
        let ws = _mm256_movemask_epi8(ws_vec) as u32;
        if ws == u32::MAX {
            pos += AVX2_LANES;
        } else {
            return pos + ((!ws).trailing_zeros() as usize);
        }
    }
    pos
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn skip_ws_sse2(b: &[u8], mut pos: usize) -> usize {
    use std::arch::x86_64::*;
    let sp = _mm_set1_epi8(ASCII_SPACE as i8);
    let lo_bound = _mm_set1_epi8(ASCII_WS_BELOW);
    let hi_bound = _mm_set1_epi8(ASCII_WS_ABOVE);
    while pos + SSE2_LANES <= b.len() {
        // SAFETY: `pos + SSE2_LANES <= b.len()` ensures 16 readable bytes; `loadu` accepts any alignment.
        let v = unsafe { _mm_loadu_si128(b.as_ptr().add(pos) as *const __m128i) };
        let gt_08 = _mm_cmpgt_epi8(v, lo_bound);
        let lt_0e = _mm_cmpgt_epi8(hi_bound, v);
        let ws_vec = _mm_or_si128(_mm_and_si128(gt_08, lt_0e), _mm_cmpeq_epi8(v, sp));
        let ws = (_mm_movemask_epi8(ws_vec) as u32) & SSE2_MASK_16;
        if ws == SSE2_MASK_16 {
            pos += SSE2_LANES;
        } else {
            return pos + (((!ws) & SSE2_MASK_16).trailing_zeros() as usize);
        }
    }
    pos
}

#[inline]
pub(super) fn skip_ascii_ws(b: &[u8], mut pos: usize, simd: CpuSimd) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        if simd.avx2 && b.len().saturating_sub(pos) >= AVX2_LANES {
            // SAFETY: `simd.avx2` was verified via `std::is_x86_feature_detected!("avx2")`.
            pos = unsafe { skip_ws_avx2(b, pos) };
        } else if simd.sse2 && b.len().saturating_sub(pos) >= SSE2_LANES {
            // SAFETY: `simd.sse2` was verified via `std::is_x86_feature_detected!("sse2")`.
            pos = unsafe { skip_ws_sse2(b, pos) };
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = simd;

    while pos + SWAR_LANES <= b.len() {
        // SAFETY: `pos + SWAR_LANES <= b.len()` guarantees 8 readable bytes; `read_unaligned` handles any alignment.
        let word = u64::from_le(unsafe { (b.as_ptr().add(pos) as *const u64).read_unaligned() });
        let (ws, _) = swar_ws_and_high(word);
        if ws == SWAR_HIGH_BIT {
            pos += SWAR_LANES;
        } else {
            let non_ws = (!ws) & SWAR_HIGH_BIT;
            return pos + ((non_ws.trailing_zeros() as usize) / BITS_PER_BYTE);
        }
    }
    while pos < b.len() && is_ascii_ws(b[pos]) {
        pos += 1;
    }
    pos
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_non_ws_avx2(b: &[u8], mut pos: usize) -> usize {
    use std::arch::x86_64::*;
    let sp = _mm256_set1_epi8(ASCII_SPACE as i8);
    let lo_bound = _mm256_set1_epi8(ASCII_WS_BELOW);
    let hi_bound = _mm256_set1_epi8(ASCII_WS_ABOVE);
    while pos + AVX2_LANES <= b.len() {
        // SAFETY: `pos + AVX2_LANES <= b.len()` ensures 32 readable bytes; `loadu` accepts any alignment.
        let v = unsafe { _mm256_loadu_si256(b.as_ptr().add(pos) as *const __m256i) };
        let hi = _mm256_movemask_epi8(v) as u32;
        let gt_08 = _mm256_cmpgt_epi8(v, lo_bound);
        let lt_0e = _mm256_cmpgt_epi8(hi_bound, v);
        let ws_vec = _mm256_or_si256(_mm256_and_si256(gt_08, lt_0e), _mm256_cmpeq_epi8(v, sp));
        let stop = (_mm256_movemask_epi8(ws_vec) as u32) | hi;
        if stop == 0 {
            pos += AVX2_LANES;
        } else {
            return pos + (stop.trailing_zeros() as usize);
        }
    }
    pos
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn scan_non_ws_sse2(b: &[u8], mut pos: usize) -> usize {
    use std::arch::x86_64::*;
    let sp = _mm_set1_epi8(ASCII_SPACE as i8);
    let lo_bound = _mm_set1_epi8(ASCII_WS_BELOW);
    let hi_bound = _mm_set1_epi8(ASCII_WS_ABOVE);
    while pos + SSE2_LANES <= b.len() {
        // SAFETY: `pos + SSE2_LANES <= b.len()` ensures 16 readable bytes; `loadu` accepts any alignment.
        let v = unsafe { _mm_loadu_si128(b.as_ptr().add(pos) as *const __m128i) };
        let hi = (_mm_movemask_epi8(v) as u32) & SSE2_MASK_16;
        let gt_08 = _mm_cmpgt_epi8(v, lo_bound);
        let lt_0e = _mm_cmpgt_epi8(hi_bound, v);
        let ws_vec = _mm_or_si128(_mm_and_si128(gt_08, lt_0e), _mm_cmpeq_epi8(v, sp));
        let stop = ((_mm_movemask_epi8(ws_vec) as u32) & SSE2_MASK_16) | hi;
        if stop == 0 {
            pos += SSE2_LANES;
        } else {
            return pos + (stop.trailing_zeros() as usize);
        }
    }
    pos
}

#[inline]
pub(super) fn scan_ascii_non_ws(b: &[u8], mut pos: usize, simd: CpuSimd) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        if simd.avx2 && b.len().saturating_sub(pos) >= AVX2_LANES {
            // SAFETY: `simd.avx2` was verified via `std::is_x86_feature_detected!("avx2")`.
            pos = unsafe { scan_non_ws_avx2(b, pos) };
        } else if simd.sse2 && b.len().saturating_sub(pos) >= SSE2_LANES {
            // SAFETY: `simd.sse2` was verified via `std::is_x86_feature_detected!("sse2")`.
            pos = unsafe { scan_non_ws_sse2(b, pos) };
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = simd;

    while pos + SWAR_LANES <= b.len() {
        // SAFETY: `pos + SWAR_LANES <= b.len()` guarantees 8 readable bytes; `read_unaligned` handles any alignment.
        let word = u64::from_le(unsafe { (b.as_ptr().add(pos) as *const u64).read_unaligned() });
        let (ws, hi) = swar_ws_and_high(word);
        let stop = ws | hi;
        if stop == 0 {
            pos += SWAR_LANES;
        } else {
            return pos + ((stop.trailing_zeros() as usize) / BITS_PER_BYTE);
        }
    }
    while pos < b.len() && b[pos] < ASCII_HIGH_BYTE && !is_ascii_ws(b[pos]) {
        pos += 1;
    }
    pos
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_spans(text: &str) -> Vec<(usize, usize)> {
        let b = text.as_bytes();
        let mut pos = 0;
        let mut out = Vec::new();
        while pos < b.len() {
            while pos < b.len() && is_ascii_ws(b[pos]) {
                pos += 1;
            }
            if pos >= b.len() {
                break;
            }
            if b[pos] < 128 {
                let start = pos;
                pos += 1;
                while pos < b.len() && b[pos] < 128 && !is_ascii_ws(b[pos]) {
                    pos += 1;
                }
                while pos < b.len() {
                    let Some(c) = text[pos..].chars().next() else {
                        break;
                    };
                    if c.is_whitespace() || is_cjk(c) {
                        break;
                    }
                    pos += c.len_utf8();
                    while pos < b.len() && b[pos] < 128 && !is_ascii_ws(b[pos]) {
                        pos += 1;
                    }
                }
                out.push((start, pos));
                continue;
            }
            let Some(c) = text[pos..].chars().next() else {
                break;
            };
            let start = pos;
            pos += c.len_utf8();
            if c.is_whitespace() {
                continue;
            }
            if is_cjk(c) {
                out.push((start, pos));
                continue;
            }
            while pos < b.len() {
                if b[pos] < 128 {
                    if is_ascii_ws(b[pos]) {
                        break;
                    }
                    pos += 1;
                    continue;
                }
                let Some(n) = text[pos..].chars().next() else {
                    break;
                };
                if n.is_whitespace() || is_cjk(n) {
                    break;
                }
                pos += n.len_utf8();
            }
            out.push((start, pos));
        }
        out
    }

    #[test]
    fn fast_scan_boundaries_misaligned_and_all_whitespace() {
        assert_eq!(collect_tokens(""), (vec![], vec![]));
        assert_eq!(collect_tokens(" \t\n\x0b\x0c\r"), (vec![], vec![]));

        for len in 1..=65 {
            let mut s = String::with_capacity(len);
            for i in 0..len {
                s.push(match i % 9 {
                    0 => ' ',
                    1 => '\t',
                    2 => '\n',
                    3 => '\x0b',
                    4 => '\x0c',
                    5 => '\r',
                    _ => (b'a' + (i as u8 % 26)) as char,
                });
            }
            let expected = reference_spans(&s);
            let (st, en) = collect_tokens(&s);
            let got: Vec<(usize, usize)> = st.iter().copied().zip(en.iter().copied()).collect();
            assert_eq!(got, expected, "len={len}");
            assert_eq!(collect_token_starts(&s), st, "starts len={len}");
            let span_got: Vec<(usize, usize)> = super::super::token_spans(&s)
                .map(|r| (r.start, r.end))
                .collect();
            assert_eq!(span_got, expected, "token_spans len={len}");

            for off in 1..=3.min(len) {
                if s.is_char_boundary(off) {
                    let sub = &s[off..];
                    let exp_sub = reference_spans(sub);
                    let (st2, en2) = collect_tokens(sub);
                    let got2: Vec<(usize, usize)> =
                        st2.iter().copied().zip(en2.iter().copied()).collect();
                    assert_eq!(got2, exp_sub, "len={len} off={off}");
                }
            }
        }
    }

    #[test]
    fn fast_scan_mixed_utf8_cjk_and_cross_boundary_words() {
        let long_a = "a".repeat(67);
        let samples = [
            "fooé bar\u{00A0}baz 中文\u{20000}test",
            "0123456789abcdef0123456789abcdef_long_cross_boundary_word tail",
            "éfoo中bar\x0b\x0ccafé\u{00A0}日本語テスト",
            long_a.as_str(),
        ];
        for s in samples {
            let expected = reference_spans(s);
            let (st, en) = collect_tokens(s);
            let got: Vec<(usize, usize)> = st.iter().copied().zip(en.iter().copied()).collect();
            assert_eq!(got, expected, "sample={s:?}");
            let span_got: Vec<(usize, usize)> = super::super::token_spans(s)
                .map(|r| (r.start, r.end))
                .collect();
            assert_eq!(span_got, expected, "spans sample={s:?}");
        }
    }
}
