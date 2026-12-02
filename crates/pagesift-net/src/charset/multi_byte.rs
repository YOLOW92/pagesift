//! 纯 Rust 多字节编码识别：BOM 与无 BOM 探测（UTF-8, UTF-16LE, UTF-16BE, UTF-32LE, UTF-32BE）。

use encoding_rs::Encoding;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultiByteEncoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    Utf32Le,
    Utf32Be,
}

impl MultiByteEncoding {
    pub fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf16Le => "UTF-16LE",
            Self::Utf16Be => "UTF-16BE",
            Self::Utf32Le => "utf-32le",
            Self::Utf32Be => "utf-32be",
        }
    }

    pub fn whatwg_encoding(self) -> &'static Encoding {
        match self {
            Self::Utf8 => encoding_rs::UTF_8,
            Self::Utf16Le | Self::Utf32Le => encoding_rs::UTF_16LE,
            Self::Utf16Be | Self::Utf32Be => encoding_rs::UTF_16BE,
        }
    }
}

/// 检查明确的 BOM 标记。
pub fn detect_bom(bytes: &[u8]) -> Option<(MultiByteEncoding, usize)> {
    if bytes.len() >= 4 {
        if bytes.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
            return Some((MultiByteEncoding::Utf32Le, 4));
        }
        if bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
            return Some((MultiByteEncoding::Utf32Be, 4));
        }
    }
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Some((MultiByteEncoding::Utf8, 3));
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return Some((MultiByteEncoding::Utf16Le, 2));
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return Some((MultiByteEncoding::Utf16Be, 2));
    }
    None
}

/// 无 BOM 的多字节编码启发式探测（基于 0 字节周期性与步进特征）。
pub fn detect_bomless_multibyte(bytes: &[u8]) -> Option<MultiByteEncoding> {
    if bytes.len() < 16 {
        return None;
    }
    let sample_len = bytes.len().min(1024);
    let sample = &bytes[..sample_len];
    let prof = crate::simd::scan_multibyte_profile(sample);

    // 1. 检查 UTF-32 模式（每 4 字节块中至少有连续高位零字节）
    let chunks = sample.len() / 4;
    if chunks >= 4 {
        // [策略] 至少 70%（7/10）的四字节块呈 UTF-32 高位零特征
        if prof.le32 * 10 >= chunks * 7 {
            return Some(MultiByteEncoding::Utf32Le);
        }
        // [策略] 至少 70%（7/10）的四字节块呈 UTF-32 高位零特征
        if prof.be32 * 10 >= chunks * 7 {
            return Some(MultiByteEncoding::Utf32Be);
        }
    }

    // 2. 检查 UTF-16 模式（奇偶位零字节高频交替）
    let pairs = sample.len() / 2;
    if pairs < 4 {
        return None;
    }

    // UTF-16LE: b1 (高位) 绝大多数是 0 (针对 ASCII/Latin)，b0 是有效内容
    // [策略] 至少 60%（6/10）高位零且低位非零、低位零占比低于 1/4
    if prof.odd_zeros * 10 >= pairs * 6
        && prof.even_non_zeros * 10 >= pairs * 6
        && prof.even_zeros < pairs / 4
    {
        return Some(MultiByteEncoding::Utf16Le);
    }

    // UTF-16BE: b0 (高位) 绝大多数是 0，b1 是有效内容
    // [策略] 至少 60%（6/10）高位零且低位非零、低位零占比低于 1/4
    if prof.even_zeros * 10 >= pairs * 6
        && prof.odd_non_zeros * 10 >= pairs * 6
        && prof.odd_zeros < pairs / 4
    {
        return Some(MultiByteEncoding::Utf16Be);
    }

    // 3. 检查基于空白符与分隔符的 UTF-16 跨语言模式（适用于非拉丁语系，如阿语、希腊语、泰语、中文）
    // [策略] 至少 3 个同向空白分隔符且无反向分隔符
    if prof.le_delims >= 3 && prof.be_delims == 0 {
        return Some(MultiByteEncoding::Utf16Le);
    }
    // [策略] 至少 3 个同向空白分隔符且无反向分隔符
    if prof.be_delims >= 3 && prof.le_delims == 0 {
        return Some(MultiByteEncoding::Utf16Be);
    }

    None
}
