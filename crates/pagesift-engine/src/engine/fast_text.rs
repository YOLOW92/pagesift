#![allow(unsafe_code)]

//! SIMD / SWAR accelerated ASCII whitespace and non-ASCII text weight scanning.
//! Preserves exact parity with `char::is_whitespace()` on ASCII (`{0x09..=0x0D, 0x20}`)
//! and delegates `>= 0x80` runs to `super::is_cjk` + `super::CJK_WEIGHT`.

// [推导] AVX2 256 位向量宽度 32 字节
#[cfg(target_arch = "x86_64")]
const AVX2_LANES: usize = 32;
// [推导] SSE2 128 位向量宽度 16 字节
#[cfg(target_arch = "x86_64")]
const SSE2_LANES: usize = 16;
// [推导] 64 位寄存器 SWAR 宽度 8 字节
const SWAR_LANES: usize = 8;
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

#[inline(always)]
fn is_ascii_ws(b: u8) -> bool {
    // [协议] ASCII 空白集合 {0x09..=0x0D, 0x20}，与 char::is_whitespace 在 0..=127 一致
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn count_ascii_avx2(b: &[u8], pos: &mut usize) -> usize {
    use std::arch::x86_64::*;
    let sp = _mm256_set1_epi8(ASCII_SPACE as i8);
    let lo_bound = _mm256_set1_epi8(ASCII_WS_BELOW);
    let hi_bound = _mm256_set1_epi8(ASCII_WS_ABOVE);
    let mut w = 0usize;
    while *pos + AVX2_LANES <= b.len() {
        // SAFETY: `*pos + AVX2_LANES <= b.len()` ensures 32 readable bytes at `b.as_ptr().add(*pos)`;
        // `_mm256_loadu_si256` permits arbitrary byte alignment.
        let v = unsafe { _mm256_loadu_si256(b.as_ptr().add(*pos) as *const __m256i) };
        let hi = _mm256_movemask_epi8(v) as u32;
        let gt_08 = _mm256_cmpgt_epi8(v, lo_bound);
        let lt_0e = _mm256_cmpgt_epi8(hi_bound, v);
        let ws_vec = _mm256_or_si256(_mm256_and_si256(gt_08, lt_0e), _mm256_cmpeq_epi8(v, sp));
        let ws = _mm256_movemask_epi8(ws_vec) as u32;
        if hi == 0 {
            w += AVX2_LANES - (ws.count_ones() as usize);
            *pos += AVX2_LANES;
        } else {
            let ascii_len = hi.trailing_zeros() as usize;
            let mask = if ascii_len == 0 {
                0
            } else {
                (1u32 << ascii_len) - 1
            };
            w += ascii_len - ((ws & mask).count_ones() as usize);
            *pos += ascii_len;
            return w;
        }
    }
    w
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn count_ascii_sse2(b: &[u8], pos: &mut usize) -> usize {
    use std::arch::x86_64::*;
    let sp = _mm_set1_epi8(ASCII_SPACE as i8);
    let lo_bound = _mm_set1_epi8(ASCII_WS_BELOW);
    let hi_bound = _mm_set1_epi8(ASCII_WS_ABOVE);
    let mut w = 0usize;
    while *pos + SSE2_LANES <= b.len() {
        // SAFETY: `*pos + SSE2_LANES <= b.len()` ensures 16 readable bytes at `b.as_ptr().add(*pos)`;
        // `_mm_loadu_si128` permits arbitrary byte alignment.
        let v = unsafe { _mm_loadu_si128(b.as_ptr().add(*pos) as *const __m128i) };
        let hi = (_mm_movemask_epi8(v) as u32) & SSE2_MASK_16;
        let gt_08 = _mm_cmpgt_epi8(v, lo_bound);
        let lt_0e = _mm_cmpgt_epi8(hi_bound, v);
        let ws_vec = _mm_or_si128(_mm_and_si128(gt_08, lt_0e), _mm_cmpeq_epi8(v, sp));
        let ws = (_mm_movemask_epi8(ws_vec) as u32) & SSE2_MASK_16;
        if hi == 0 {
            w += SSE2_LANES - (ws.count_ones() as usize);
            *pos += SSE2_LANES;
        } else {
            let ascii_len = hi.trailing_zeros() as usize;
            let mask = if ascii_len == 0 {
                0
            } else {
                (1u32 << ascii_len) - 1
            };
            w += ascii_len - ((ws & mask).count_ones() as usize);
            *pos += ascii_len;
            return w;
        }
    }
    w
}

#[inline]
fn count_ascii_swar(b: &[u8], pos: &mut usize) -> usize {
    let mut w = 0usize;
    while *pos + SWAR_LANES <= b.len() {
        // SAFETY: `*pos + SWAR_LANES <= b.len()` guarantees 8 readable bytes at `b.as_ptr().add(*pos)`;
        // `read_unaligned` handles arbitrary byte alignment.
        let word = u64::from_le(unsafe { (b.as_ptr().add(*pos) as *const u64).read_unaligned() });
        let hi = word & SWAR_HIGH_BIT;
        let low7 = word & SWAR_LOW7_MASK;
        let ge_09 = low7.wrapping_add(SWAR_ADD_GE_09) & SWAR_HIGH_BIT;
        let ge_0e = low7.wrapping_add(SWAR_ADD_GE_0E) & SWAR_HIGH_BIT;
        let in_09_0d = ge_09 & (!ge_0e) & (!hi);
        let d_sp = low7 ^ SWAR_SPACE;
        let eq_20 = (!d_sp.wrapping_add(SWAR_LOW7_MASK)) & SWAR_HIGH_BIT & (!hi);
        let ws = in_09_0d | eq_20;
        if hi == 0 {
            w += SWAR_LANES - (ws.count_ones() as usize);
            *pos += SWAR_LANES;
        } else {
            let ascii_len = (hi.trailing_zeros() as usize) / BITS_PER_BYTE;
            let valid = if ascii_len == 0 {
                0
            } else {
                (1u64 << (ascii_len * BITS_PER_BYTE)) - 1
            };
            w += ascii_len - ((ws & valid).count_ones() as usize);
            *pos += ascii_len;
            return w;
        }
    }
    w
}

/// Compute weighted character length of `s`: whitespace is 0, CJK (narrow range `super::is_cjk`)
/// is `super::CJK_WEIGHT`, and all other non-whitespace characters are 1.
pub(super) fn text_weight(s: &str) -> usize {
    let b = s.as_bytes();
    if b.is_empty() {
        return 0;
    }
    #[cfg(target_arch = "x86_64")]
    let (has_avx2, has_sse2) = (
        std::is_x86_feature_detected!("avx2"),
        std::is_x86_feature_detected!("sse2"),
    );

    let mut pos = 0usize;
    let mut weight = 0usize;
    while pos < b.len() {
        if b[pos] < ASCII_HIGH_BYTE {
            #[cfg(target_arch = "x86_64")]
            {
                if has_avx2 && b.len() - pos >= AVX2_LANES {
                    // SAFETY: `has_avx2` was verified via `std::is_x86_feature_detected!("avx2")`.
                    weight += unsafe { count_ascii_avx2(b, &mut pos) };
                } else if has_sse2 && b.len() - pos >= SSE2_LANES {
                    // SAFETY: `has_sse2` was verified via `std::is_x86_feature_detected!("sse2")`.
                    weight += unsafe { count_ascii_sse2(b, &mut pos) };
                }
            }
            if pos < b.len() && b[pos] < ASCII_HIGH_BYTE && b.len() - pos >= SWAR_LANES {
                weight += count_ascii_swar(b, &mut pos);
            }
            while pos < b.len() && b[pos] < ASCII_HIGH_BYTE {
                if !is_ascii_ws(b[pos]) {
                    weight += 1;
                }
                pos += 1;
            }
        } else {
            while pos < b.len() && b[pos] >= ASCII_HIGH_BYTE {
                let Some(c) = s[pos..].chars().next() else {
                    break;
                };
                pos += c.len_utf8();
                if !c.is_whitespace() {
                    weight += if super::is_cjk(c) {
                        super::CJK_WEIGHT
                    } else {
                        1
                    };
                }
            }
        }
    }
    weight
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_weight_scalar(s: &str) -> usize {
        s.chars()
            .filter(|c| !c.is_whitespace())
            .map(|c| {
                if super::super::is_cjk(c) {
                    super::super::CJK_WEIGHT
                } else {
                    1
                }
            })
            .sum()
    }

    #[test]
    fn fast_text_weight_boundaries_and_misaligned_slices() {
        assert_eq!(text_weight(""), 0);
        let ws_all = " \t\n\x0b\x0c\r";
        assert_eq!(text_weight(ws_all), 0);

        // Cover 1..=65 byte boundary lengths (15, 16, 17, 31, 32, 33, 63, 64, 65)
        for len in 1..=65 {
            let mut s = String::with_capacity(len);
            for i in 0..len {
                let ch = match i % 7 {
                    0 => ' ',
                    1 => '\t',
                    2 => '\x0b',
                    3 => '\x0c',
                    _ => b'a' as char,
                };
                s.push(ch);
            }
            assert_eq!(text_weight(&s), text_weight_scalar(&s), "len={len}");
            for off in 1..=3.min(len) {
                if s.is_char_boundary(off) {
                    assert_eq!(
                        text_weight(&s[off..]),
                        text_weight_scalar(&s[off..]),
                        "len={len} off={off}"
                    );
                }
            }
        }
    }

    #[test]
    fn fast_text_weight_mixed_utf8_narrow_cjk_and_swar() {
        // Note: 0x3000..=0x303F (CJK punctuation like '。') and 0xFF00..=0xFFEF are NOT in engine::is_cjk!
        let samples = [
            "hello world",
            "fooé bar\u{00A0}baz",
            "中文测试\u{20000}扩展B",
            "日本語テスト。全角！",
            "  \x0b\x0c prefix_0123456789_abcdef_0123456789 中文 mixed \u{20001} tail_0123456789  ",
            "\u{1100}\u{2E80}\u{3000}\u{FF01}", // outside engine's narrower is_cjk -> weight 1 each (except U+3000 whitespace)
        ];
        for s in samples {
            assert_eq!(text_weight(s), text_weight_scalar(s), "sample={s:?}");
        }
        // Explicitly test SWAR helper directly across misaligned slices
        let raw = "  a\tb\nc\x0bd\x0ce\rf  ghijklmno中文xyz012345678901234567";
        for off in 0..8 {
            if raw.is_char_boundary(off) {
                let sub = &raw[off..];
                let mut p = 0usize;
                let swar_w = count_ascii_swar(sub.as_bytes(), &mut p);
                assert_eq!(swar_w, text_weight_scalar(&sub[..p]), "off={off}");
            }
        }
    }

    #[test]
    fn fast_text_weight_concurrent_stress() {
        let corpus: Vec<String> = (0..32)
            .map(|i| {
                format!(
                    "row_{i} \x0b\x0c café 東京 \u{20000} {}",
                    "abc ".repeat(i + 1)
                )
            })
            .collect();
        let expected: Vec<usize> = corpus.iter().map(|s| text_weight_scalar(s)).collect();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for (s, &exp) in corpus.iter().zip(expected.iter()) {
                        assert_eq!(text_weight(s), exp);
                    }
                });
            }
        });
    }
}
