#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]

//! Thin workspace facade re-exporting [`yolowdoc`] with pagesift's HTTP fetchability policy,
//! unwind-safe media inspection wrappers, and resource/deadline-bounded archive conversion.

use std::fmt::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub use yolowdoc::{
    Converted, Error, Format, HtmlToMarkdown, Limits, Media, MediaLocation, MemberToMarkdown,
    Options, convert, convert_csv_text, convert_text,
};

/// 单线程/有界内存 Zstd 解压钩子函数类型：参数为 `(compressed_bytes, max_output_bytes)`。
pub type ZstdDecompressFn = fn(&[u8], usize) -> Result<Vec<u8>, Error>;

static ZSTD_HOOK: OnceLock<ZstdDecompressFn> = OnceLock::new();

/// 注册全局 Zstd 解压钩子（通常由运行时初始化为 `pagesift_compress::decompress_with_budget` 的单线程有界包装）。
pub fn set_zstd_decompress_hook(hook: ZstdDecompressFn) {
    let _ = ZSTD_HOOK.set(hook);
}

/// [协议] RFC 8878 §3.1.1 Zstandard 帧魔数（小端字节序 `0x28 B5 2F FD`）。
const ZSTD_MAGIC_BYTES: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
/// [协议] RFC 8878 §3.1.2 Zstandard 跳过帧首字节高半字节掩码与目标值（`0x50..=0x5F`）。
const ZSTD_SKIP_HIGH_MASK: u8 = 0xF0;
const ZSTD_SKIP_HIGH_TAG: u8 = 0x50; // [协议] RFC 8878 §3.1.2 skippable frame prefix nibble
/// [协议] RFC 8878 §3.1.2 Zstandard 跳过帧第 1..4 字节固定后缀 `[0x2A, 0x4D, 0x18]`。
const ZSTD_SKIP_TAIL_BYTES: [u8; 3] = [0x2A, 0x4D, 0x18];
/// [协议] RFC 8878 跳过帧魔数最小长度（4 字节）。
const ZSTD_MAGIC_LEN: usize = 4;

/// [协议] POSIX/USTAR tar 块长度（512 字节）。
const TAR_BLOCK_LEN: usize = 512;
/// [协议] USTAR 魔数在 tar 头块中的字节偏移范围（257..262）。
const TAR_USTAR_START: usize = 257;
const TAR_USTAR_END: usize = 262; // [协议] USTAR 魔数结束偏移
/// [协议] tar 头块八进制校验和字段偏移范围（148..156）及校验计算占位空格（ASCII 32）。
const TAR_CHKSUM_START: usize = 148;
const TAR_CHKSUM_END: usize = 156; // [协议] tar 校验和字段结束偏移
const TAR_CHKSUM_SPACE: u64 = 32; // [协议] ASCII 空格值用于 tar 头部校验和
const TAR_OCTAL_RADIX: u32 = 8; // [协议] tar 头部八进制基数

/// [策略] 单文件 `.zst` 负载按前 8 KiB 是否含 NUL 字节判断文本或二进制，与 `yolowdoc::archive::from_compressed` 对齐。
const TEXT_SNIFF_BYTES: usize = 8 << 10;
const HUMAN_KB_THRESHOLD: u64 = 1023; // [策略] < 1 KiB 以 B 单位显示
const HUMAN_MB_THRESHOLD: u64 = 1_048_575; // [策略] < 1 MiB 以 KB 单位显示
const HUMAN_BYTES_DIV_KB: f64 = 1024.0;
const HUMAN_BYTES_DIV_MB: f64 = 1_048_576.0; // [协议] 1 MiB = 1024 * 1024 B

#[inline]
fn is_zstd(bytes: &[u8]) -> bool {
    bytes.starts_with(&ZSTD_MAGIC_BYTES)
        || (bytes.len() >= ZSTD_MAGIC_LEN
            && (bytes[0] & ZSTD_SKIP_HIGH_MASK) == ZSTD_SKIP_HIGH_TAG
            && bytes[1..ZSTD_MAGIC_LEN] == ZSTD_SKIP_TAIL_BYTES)
}

fn parse_tar_octal(field: &[u8]) -> Option<u64> {
    let s = std::str::from_utf8(field).ok()?;
    let s = s.trim_matches(|c: char| c == '\0' || c == ' ');
    if s.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(s, TAR_OCTAL_RADIX).ok()
}

fn looks_like_tar(bytes: &[u8]) -> bool {
    let Some(h) = bytes.get(..TAR_BLOCK_LEN) else {
        return false;
    };
    if &h[TAR_USTAR_START..TAR_USTAR_END] == b"ustar" {
        return true;
    }
    let Some(stored) = parse_tar_octal(&h[TAR_CHKSUM_START..TAR_CHKSUM_END]) else {
        return false;
    };
    let sum: u64 = h
        .iter()
        .enumerate()
        .map(|(i, &b)| {
            if (TAR_CHKSUM_START..TAR_CHKSUM_END).contains(&i) {
                TAR_CHKSUM_SPACE
            } else {
                u64::from(b)
            }
        })
        .sum();
    stored != 0 && stored == sum
}

fn clamp_options<'a>(
    opts: &Options<'a>,
    memory_cap_bytes: usize,
    deadline_ms: Option<u64>,
) -> Result<Options<'a>, Error> {
    let now = Instant::now();
    if deadline_ms == Some(0) || opts.deadline.is_some_and(|d| now >= d) {
        return Err(Error::Timeout);
    }
    let cap_deadline = deadline_ms.and_then(|ms| now.checked_add(Duration::from_millis(ms)));
    let deadline = match (opts.deadline, cap_deadline) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let mut limits = opts.limits.clone();
    let cap_u64 = memory_cap_bytes as u64;
    limits.max_total_bytes = limits.max_total_bytes.min(cap_u64);
    limits.max_entry_bytes = limits.max_entry_bytes.min(cap_u64);
    limits.max_output_bytes = limits.max_output_bytes.min(memory_cap_bytes);
    Ok(Options {
        limits,
        deadline,
        html: opts.html,
        member: opts.member,
    })
}

fn human_size_string(n: u64) -> String {
    let mut out = String::new();
    match n {
        0..=HUMAN_KB_THRESHOLD => {
            let _ = write!(out, "{n} B");
        }
        1024..=HUMAN_MB_THRESHOLD => {
            let _ = write!(out, "{:.1} KB", n as f64 / HUMAN_BYTES_DIV_KB);
        }
        _ => {
            let _ = write!(out, "{:.1} MB", n as f64 / HUMAN_BYTES_DIV_MB);
        }
    }
    out
}

fn truncate_markdown(text: &mut String, max: usize) {
    if text.len() <= max {
        return;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    if let Some(nl) = text[..end].rfind('\n') {
        end = nl + 1;
    }
    text.truncate(end);
}

fn render_single_zstd_payload(data: &[u8], opts: &Options<'_>) -> Result<Converted, Error> {
    if opts.deadline.is_some_and(|d| Instant::now() >= d) {
        return Err(Error::Timeout);
    }
    let textual = !data[..data.len().min(TEXT_SNIFF_BYTES)].contains(&0);
    let path = if textual { "data.txt" } else { "data" };
    let size = data.len() as u64;
    let max_out = opts.limits.max_output_bytes;
    let mut warnings = Vec::new();
    let mut converted = 0usize;
    let mut body_section: Option<String> = None;
    let mut output_truncated = false;

    let result = if size > opts.limits.max_total_bytes {
        warnings.push(format!(
            "archive_truncated: stopped after {} MB of decompressed data",
            opts.limits.max_total_bytes >> 20 // [策略] 按 MiB 展示截断告警
        ));
        "skipped: size limit"
    } else if let Some(member_fn) = opts.member {
        match member_fn(data, path, max_out) {
            Ok(Some(doc)) => {
                warnings.extend(doc.warnings.into_iter().map(|w| format!("{path}: {w}")));
                let mut body = doc.markdown;
                if body.trim().is_empty() {
                    "empty"
                } else {
                    if body.len() > max_out {
                        truncate_markdown(&mut body, max_out);
                        output_truncated = true;
                    }
                    body_section = Some(body.trim_end().to_owned());
                    converted = 1;
                    "converted"
                }
            }
            Ok(None) => "skipped: unsupported type",
            Err(e) => {
                warnings.push(format!("{path}: {e}"));
                "failed"
            }
        }
    } else {
        "listed"
    };

    if opts.deadline.is_some_and(|d| Instant::now() >= d) {
        return Err(Error::Timeout);
    }

    let size_str = human_size_string(size);
    let mut markdown = format!(
        "| File | Size | Result |\n| --- | --- | --- |\n| {path} | {size_str} | {result} |\n"
    );
    if let Some(body) = body_section {
        let _ = write!(markdown, "\n## {path}\n\n{body}\n");
    }
    let over = markdown.len() > max_out;
    truncate_markdown(&mut markdown, max_out);
    if output_truncated || over {
        warnings.push(format!(
            "output_truncated: the document holds more than {} MB of text; conversion stopped there and the rest was left out",
            max_out >> 20 // [策略] 按 MiB 展示输出截断告警，与 yolowdoc::budgeted 对齐
        ));
    }
    Ok(Converted {
        markdown,
        warnings,
        parts: converted,
        ..Default::default()
    })
}

/// 在资源预算与截止时间约束下转换文档（使用全局注册的 Zstd 钩子对单线程/内存受限的 `.zst` 归档预解压）。
pub fn convert_with_budget(
    bytes: &[u8],
    format: Format,
    opts: &Options<'_>,
    max_threads: usize,
    memory_cap_bytes: usize,
    deadline_ms: Option<u64>,
) -> Result<Converted, Error> {
    convert_with_budget_and_zstd(
        bytes,
        format,
        opts,
        max_threads,
        memory_cap_bytes,
        deadline_ms,
        None,
    )
}

/// 在资源预算与截止时间约束下转换文档，并可传入显式 Zstd 解压闭包绕过 `yolowdoc` 内部的 `with_threads(0)` 多线程解压。
#[allow(clippy::type_complexity)]
pub fn convert_with_budget_and_zstd(
    bytes: &[u8],
    format: Format,
    opts: &Options<'_>,
    max_threads: usize,
    memory_cap_bytes: usize,
    deadline_ms: Option<u64>,
    zstd_decompress: Option<&dyn Fn(&[u8], usize) -> Result<Vec<u8>, Error>>,
) -> Result<Converted, Error> {
    let clamped = clamp_options(opts, memory_cap_bytes, deadline_ms)?;
    if format == Format::Archive && is_zstd(bytes) {
        let use_global =
            zstd_decompress.is_none() && (max_threads <= 1 || memory_cap_bytes < usize::MAX);
        let hook: Option<&dyn Fn(&[u8], usize) -> Result<Vec<u8>, Error>> = zstd_decompress
            .or_else(|| {
                if use_global {
                    ZSTD_HOOK
                        .get()
                        .map(|f| f as &dyn Fn(&[u8], usize) -> Result<Vec<u8>, Error>)
                } else {
                    None
                }
            });
        if let Some(decoder) = hook {
            let limit = usize::try_from(clamped.limits.max_total_bytes)
                .unwrap_or(usize::MAX)
                .min(memory_cap_bytes);
            let decompressed = decoder(bytes, limit)?;
            if clamped.deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(Error::Timeout);
            }
            if looks_like_tar(&decompressed) {
                return catch_unwind(AssertUnwindSafe(|| {
                    yolowdoc::convert(&decompressed, Format::Archive, &clamped)
                }))
                .unwrap_or_else(|_| Err(Error::Malformed("archive reader panicked".into())));
            }
            return render_single_zstd_payload(&decompressed, &clamped);
        }
    }
    catch_unwind(AssertUnwindSafe(|| {
        yolowdoc::convert(bytes, format, &clamped)
    }))
    .unwrap_or_else(|_| Err(Error::Malformed("document converter panicked".into())))
}

/// 列出文档内嵌媒体部件与引用位置，与 [`convert`] 对齐 `catch_unwind` 边界保护。
pub fn media(bytes: &[u8], format: Format, opts: &Options<'_>) -> Result<Vec<Media>, Error> {
    catch_unwind(AssertUnwindSafe(|| yolowdoc::media(bytes, format, opts)))
        .unwrap_or_else(|_| Err(Error::Malformed("media reader panicked".into())))
}

/// 取出单个内嵌媒体部件原始字节，与 [`convert`] 对齐 `catch_unwind` 边界保护。
pub fn media_bytes(bytes: &[u8], part: &str, opts: &Options<'_>) -> Result<Option<Vec<u8>>, Error> {
    catch_unwind(AssertUnwindSafe(|| {
        yolowdoc::media_bytes(bytes, part, opts)
    }))
    .unwrap_or_else(|_| Err(Error::Malformed("media reader panicked".into())))
}

/// HTTP 抓取路径的文档格式策略扩展；与本地显式解析区分，保留在 `pagesift-office` 兼容层。
pub trait FormatExt {
    /// Whether this format should be parsed when encountered over HTTP.
    fn fetchable(self) -> bool;
}

impl FormatExt for Format {
    fn fetchable(self) -> bool {
        is_fetchable(self)
    }
}

/// Whether `format` should be parsed on HTTP crawl / fetch paths.
pub fn is_fetchable(format: Format) -> bool {
    matches!(
        format,
        Format::Docx
            | Format::Xlsx
            | Format::Pptx
            | Format::Epub
            | Format::Csv
            | Format::Rtf
            | Format::Odt
            | Format::Ods
            | Format::Odp
            | Format::Eml
            | Format::Mbox
            | Format::Msg
            | Format::Archive
            | Format::Doc
            | Format::Xls
            | Format::Ppt
            | Format::Xlsb
            | Format::Hwp
            | Format::Hwpx
            | Format::Sqlite
            | Format::Mobi
    )
}

#[cfg(test)]
mod m1_2b_tests;
