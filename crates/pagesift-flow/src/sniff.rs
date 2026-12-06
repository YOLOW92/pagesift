//! 不建 DOM 的字节扫描：判断"值不值得为短页面再开一次浏览器"够用了。
//!
//! 两个扫描都只在需要时做（调用方在短页面上才调），大页面不白扫。

// [协议] "<script" 在 '<' 之后剩余 6 字节（"script"）
const SCRIPT_REST_LEN: usize = 6;
// [协议] "location" 长度 8 字节
const LOCATION_LEN: usize = 8;
// [协议] "window" 长度 6 字节
const WINDOW_LEN: usize = 6;
// [协议] ".location" 长度 9 字节
const DOT_LOCATION_LEN: usize = 9;

/// 页面里有没有 `<script`（不区分大小写）。
pub fn has_script_tag(html: &str) -> bool {
    let bytes = html.as_bytes();
    let mut i = 0;
    while let Some(pos) = simd_scan::find_byte(bytes, i, b'<') {
        if let Some(rest) = bytes.get(pos + 1..pos + 1 + SCRIPT_REST_LEN)
            && rest.eq_ignore_ascii_case(b"script")
        {
            return true;
        }
        i = pos + 1;
    }
    false
}

/// 页面本身几乎没有正文，只是用脚本跳到另一个地址。这样的页面可以给导航
/// 设一个按本页标签页获取耗时缩放的上限；真正的 JS 应用不适用。
pub fn has_client_redirect(html: &str) -> bool {
    let bytes = html.as_bytes();
    let mut i = 0;
    while let Some(dot) = simd_scan::find_byte(bytes, i, b'.') {
        if dot >= LOCATION_LEN && bytes[dot - LOCATION_LEN..dot].eq_ignore_ascii_case(b"location") {
            let after = &bytes[dot + 1..];
            if starts_with_ignore_ascii_case(after, b"href")
                || starts_with_ignore_ascii_case(after, b"replace")
                || starts_with_ignore_ascii_case(after, b"assign")
            {
                return true;
            }
        }
        if dot >= WINDOW_LEN
            && bytes[dot - WINDOW_LEN..dot].eq_ignore_ascii_case(b"window")
            && let Some(after) = bytes.get(dot + 1..dot + DOT_LOCATION_LEN)
            && after.eq_ignore_ascii_case(b"location")
        {
            return true;
        }
        i = dot + 1;
    }
    false
}

#[inline]
fn starts_with_ignore_ascii_case(hay: &[u8], prefix: &[u8]) -> bool {
    hay.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

#[allow(unsafe_code)]
mod simd_scan {
    // [协议] x86_64 AVX2 向量宽度 32 字节
    #[cfg(target_arch = "x86_64")]
    const AVX2_LANES: usize = 32;
    // [协议] x86_64 SSE2 向量宽度 16 字节
    #[cfg(target_arch = "x86_64")]
    const SSE2_LANES: usize = 16;
    // [协议] SSE2 movemask 有效低 16 位掩码
    #[cfg(target_arch = "x86_64")]
    const SSE2_MASK_16: u32 = 0xFFFF;

    #[inline]
    pub(super) fn find_byte(hay: &[u8], start: usize, needle: u8) -> Option<usize> {
        let slice = hay.get(start..)?;
        #[cfg(target_arch = "x86_64")]
        {
            if slice.len() >= AVX2_LANES && std::is_x86_feature_detected!("avx2") {
                // SAFETY: 已通过 is_x86_feature_detected!("avx2") 运行时确认支持 AVX2。
                return unsafe { find_byte_avx2(slice, needle) }.map(|p| start + p);
            }
            if slice.len() >= SSE2_LANES && std::is_x86_feature_detected!("sse2") {
                // SAFETY: 已通过 is_x86_feature_detected!("sse2") 运行时确认支持 SSE2。
                return unsafe { find_byte_sse2(slice, needle) }.map(|p| start + p);
            }
        }
        slice.iter().position(|&b| b == needle).map(|p| start + p)
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn find_byte_avx2(hay: &[u8], needle: u8) -> Option<usize> {
        use core::arch::x86_64::*;
        let target = _mm256_set1_epi8(needle as i8);
        let mut i = 0;
        while i + AVX2_LANES <= hay.len() {
            // SAFETY: i + 32 <= hay.len() 保证连续 32 字节可读；loadu 无对齐要求。
            let chunk = unsafe { _mm256_loadu_si256(hay.as_ptr().add(i).cast::<__m256i>()) };
            let mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(chunk, target)) as u32;
            if mask != 0 {
                return Some(i + mask.trailing_zeros() as usize);
            }
            i += AVX2_LANES;
        }
        hay[i..].iter().position(|&b| b == needle).map(|p| i + p)
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "sse2")]
    unsafe fn find_byte_sse2(hay: &[u8], needle: u8) -> Option<usize> {
        use core::arch::x86_64::*;
        let target = _mm_set1_epi8(needle as i8);
        let mut i = 0;
        while i + SSE2_LANES <= hay.len() {
            // SAFETY: i + 16 <= hay.len() 保证连续 16 字节可读；loadu 无对齐要求。
            let chunk = unsafe { _mm_loadu_si128(hay.as_ptr().add(i).cast::<__m128i>()) };
            let mask = (_mm_movemask_epi8(_mm_cmpeq_epi8(chunk, target)) as u32) & SSE2_MASK_16;
            if mask != 0 {
                return Some(i + mask.trailing_zeros() as usize);
            }
            i += SSE2_LANES;
        }
        hay[i..].iter().position(|&b| b == needle).map(|p| i + p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_are_case_insensitive() {
        assert!(has_script_tag("<p>x</p><SCRIPT src=a.js>"));
        assert!(!has_script_tag("<p>scripted</p>"));
        assert!(has_client_redirect("<script>Window.Location='/x'</script>"));
        assert!(!has_client_redirect("<a href=/x>location</a>"));
    }
}
