#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]

//! Pure-Rust Zstandard (RFC 8878) codec facade over [`yolowzstd`] with exact uncompressable/raw
//! preallocation and bounded thread-local working-set retention.

#[allow(unsafe_code)]
mod fast_header;

use std::cell::RefCell;

pub use yolowzstd::{
    CompressOptions, Compressor, DecompressOptions, Decompressor, Error, compress_bound,
};

/// [策略] 单次编解码输入或输出超过此阈值（4 MiB）时，回收线程局部编解码器工作集，避免常驻线程长期占留大哈希表或字面量缓冲。
const MAX_RETAINED_TLS_BYTES: usize = 4 << 20;
/// [策略] 压缩输出尾部空闲容量超过 64 KiB 且比例超 25% 时收缩，避免不可压缩输入触发 `Vec` 倍增后长期驻留双倍内存。
const MIN_EXCESS_SHRINK_BYTES: usize = 64 << 10;

/// [策略] 高内存压力下限制初始预分配不超过 64 KiB，防止并发解压在 OOM 边缘提前申请过大缓冲区。
const HIGH_PRESSURE_PREALLOC_CAP: usize = 64 << 10;

/// [策略] 根据总内存预算推算 TLS 保留工作集与 Zstd 滑动窗口上限的保守分母（占预算 1/4）。
const BUDGET_MEM_SHARE_DIVISOR: usize = 4;

/// [协议] RFC 8878 §3.1.1.1.2 规定 Zstd Window_Log 合法范围 [10, 30]。
const MIN_WINDOW_LOG: u32 = 10;
const MAX_WINDOW_LOG: u32 = 30; // [协议] RFC 8878 最大 Window_Log

/// [策略] 小帧（<= 128B）头部占比高，直接按 RFC 8878 最坏帧上界一次分配；更大输入先按一半加 64B 冗余预分配。
const SMALL_FRAME_BOUND_THRESHOLD: usize = 128;
const FRAME_HEADER_SLACK_BYTES: usize = 64; // [策略] Zstd 常规帧头与块头预留冗余字节

thread_local! {
    static ENC_TLS: RefCell<Option<Box<Compressor>>> = const { RefCell::new(None) };
    static DEC_TLS: RefCell<Option<Box<Decompressor>>> = const { RefCell::new(None) };
}

#[inline]
fn initial_compress_capacity(len: usize, level: i32) -> usize {
    if level <= 0 || len <= SMALL_FRAME_BOUND_THRESHOLD {
        compress_bound(len)
    } else {
        len / 2 + FRAME_HEADER_SLACK_BYTES
    }
}

#[inline]
fn trim_excess_capacity(out: &mut Vec<u8>) {
    let len = out.len();
    let cap = out.capacity();
    if cap.saturating_sub(len) > MIN_EXCESS_SHRINK_BYTES && cap > len.saturating_add(len >> 2) {
        out.shrink_to_fit();
    }
}

/// 压缩成一个 Zstd 帧。`level <= 0` 精确一次预分配 Raw/RLE 上界，避免倍增重分配；大输入后自动回收 TLS 工作集。
pub fn compress(data: &[u8], level: i32) -> Vec<u8> {
    compress_with(data, &CompressOptions::new(level))
}

/// 按自定义 [`CompressOptions`] 压缩 `data` 并返回紧凑帧缓冲。
pub fn compress_with(data: &[u8], opts: &CompressOptions) -> Vec<u8> {
    let mut out = Vec::with_capacity(initial_compress_capacity(data.len(), opts.level));
    compress_into(data, &mut out, opts);
    trim_excess_capacity(&mut out);
    out
}

/// 按 [`CompressOptions`] 将 `data` 压缩写入调用方缓冲 `out`。
pub fn compress_into(data: &[u8], out: &mut Vec<u8>, opts: &CompressOptions) {
    if opts.level <= 0 {
        out.reserve(compress_bound(data.len()));
    }
    ENC_TLS.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            let cmp = guard.get_or_insert_with(|| Box::new(Compressor::new()));
            cmp.compress_into(data, out, opts);
            if data.len() > MAX_RETAINED_TLS_BYTES {
                cmp.shrink_to_fit();
            }
        } else {
            let mut cmp = Compressor::new();
            cmp.compress_into(data, out, opts);
        }
    });
}

/// 解压 `data`（支持多帧与跳过帧），输出不超过 `max_out` 字节。
pub fn decompress(data: &[u8], max_out: usize) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(fast_header::prealloc_hint(data, max_out));
    decompress_into(data, &mut out, max_out)?;
    trim_excess_capacity(&mut out);
    Ok(out)
}

/// 按 [`DecompressOptions`] 解压 `data`（多帧输入支持多线程并行）。
pub fn decompress_with(
    data: &[u8],
    opts: &DecompressOptions,
    max_out: usize,
) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(fast_header::prealloc_hint(data, max_out));
    decompress_into_with(data, &mut out, opts, max_out)?;
    trim_excess_capacity(&mut out);
    Ok(out)
}

/// 解压 `data` 并追加写入调用方缓冲 `out`。
pub fn decompress_into(data: &[u8], out: &mut Vec<u8>, max_out: usize) -> Result<(), Error> {
    decompress_into_with(data, out, &DecompressOptions::default(), max_out)
}

/// 按 [`DecompressOptions`] 解压 `data` 并追加写入调用方缓冲 `out`；超大输入/输出后自动回收 TLS 缓冲。
pub fn decompress_into_with(
    data: &[u8],
    out: &mut Vec<u8>,
    opts: &DecompressOptions,
    max_out: usize,
) -> Result<(), Error> {
    let before = out.len();
    DEC_TLS.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            let dec = guard.get_or_insert_with(|| Box::new(Decompressor::new()));
            let res = dec.decompress_into_with(data, out, opts, max_out);
            let produced = out.len().saturating_sub(before);
            if data.len() > MAX_RETAINED_TLS_BYTES || produced > MAX_RETAINED_TLS_BYTES {
                dec.shrink_to_fit();
            }
            res
        } else {
            let mut dec = Decompressor::new();
            dec.decompress_into_with(data, out, opts, max_out)
        }
    })
}

/// 受资源预算约束的 Zstd 解压：夹紧最大输出与并行线程数，在高内存压力或超预算时主动收缩并释放 TLS 缓冲。
pub fn decompress_with_budget(
    data: &[u8],
    max_out: usize,
    max_threads: usize,
    memory_cap_bytes: usize,
    pressure_high: bool,
) -> Result<Vec<u8>, Error> {
    let effective_max = max_out.min(memory_cap_bytes);
    let hint = fast_header::prealloc_hint(data, effective_max);
    let cap = if pressure_high {
        hint.min(HIGH_PRESSURE_PREALLOC_CAP)
    } else {
        hint
    };
    let mut out = Vec::with_capacity(cap);
    decompress_into_budget(
        data,
        &mut out,
        effective_max,
        max_threads,
        memory_cap_bytes,
        pressure_high,
    )?;
    if pressure_high {
        out.shrink_to_fit();
    } else {
        trim_excess_capacity(&mut out);
    }
    Ok(out)
}

/// 受资源预算约束地将 `data` 解压追加至 `out`：当 `max_threads <= 1 || pressure_high` 时强制单线程，
/// 并按 `memory_cap_bytes / 4` 收紧 TLS 保留上限；高压下执行 `shrink_to_fit` 并清空 TLS 状态。
pub fn decompress_into_budget(
    data: &[u8],
    out: &mut Vec<u8>,
    max_out: usize,
    max_threads: usize,
    memory_cap_bytes: usize,
    pressure_high: bool,
) -> Result<(), Error> {
    let effective_max = max_out.min(memory_cap_bytes);
    let threads = if pressure_high || max_threads <= 1 {
        1
    } else {
        max_threads
    };
    let opts = DecompressOptions::new().with_threads(threads);
    let retained_cap = if pressure_high {
        0
    } else {
        MAX_RETAINED_TLS_BYTES.min(memory_cap_bytes / BUDGET_MEM_SHARE_DIVISOR)
    };
    let before = out.len();
    DEC_TLS.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            let dec = guard.get_or_insert_with(|| Box::new(Decompressor::new()));
            let res = dec.decompress_into_with(data, out, &opts, effective_max);
            let produced = out.len().saturating_sub(before);
            if pressure_high {
                dec.shrink_to_fit();
                *guard = None;
            } else if data.len() > retained_cap || produced > retained_cap {
                dec.shrink_to_fit();
            }
            res
        } else {
            let mut dec = Decompressor::new();
            dec.decompress_into_with(data, out, &opts, effective_max)
        }
    })
}

#[inline]
fn bounded_compress_options(
    opts: &CompressOptions,
    max_threads: usize,
    memory_cap_bytes: usize,
    pressure_high: bool,
) -> CompressOptions {
    let mut bounded = *opts;
    bounded.threads = if pressure_high || max_threads <= 1 {
        1
    } else if opts.threads == 0 {
        max_threads
    } else {
        opts.threads.min(max_threads)
    };
    if memory_cap_bytes < usize::MAX {
        let budget_bytes = (memory_cap_bytes / BUDGET_MEM_SHARE_DIVISOR).max(1024);
        let max_wlog =
            (usize::BITS - 1 - budget_bytes.leading_zeros()).clamp(MIN_WINDOW_LOG, MAX_WINDOW_LOG);
        bounded.window_log = Some(opts.window_log.map_or(max_wlog, |w| w.min(max_wlog)));
    }
    bounded
}

/// 受资源预算约束的 Zstd 压缩：夹紧并行线程与 `window_log`，高内存压力下立即收缩缓冲与 TLS 状态。
pub fn compress_with_budget(
    data: &[u8],
    opts: &CompressOptions,
    max_threads: usize,
    memory_cap_bytes: usize,
    pressure_high: bool,
) -> Vec<u8> {
    let init_cap = initial_compress_capacity(data.len(), opts.level);
    let cap = if pressure_high {
        init_cap.min(HIGH_PRESSURE_PREALLOC_CAP)
    } else {
        init_cap.min(memory_cap_bytes)
    };
    let mut out = Vec::with_capacity(cap);
    compress_into_budget(
        data,
        &mut out,
        opts,
        max_threads,
        memory_cap_bytes,
        pressure_high,
    );
    if pressure_high {
        out.shrink_to_fit();
    } else {
        trim_excess_capacity(&mut out);
    }
    out
}

/// 受资源预算约束地将 `data` 压缩写入 `out`。
pub fn compress_into_budget(
    data: &[u8],
    out: &mut Vec<u8>,
    opts: &CompressOptions,
    max_threads: usize,
    memory_cap_bytes: usize,
    pressure_high: bool,
) {
    let bounded = bounded_compress_options(opts, max_threads, memory_cap_bytes, pressure_high);
    if bounded.level <= 0 && !pressure_high {
        out.reserve(compress_bound(data.len()).min(memory_cap_bytes));
    }
    let retained_cap = if pressure_high {
        0
    } else {
        MAX_RETAINED_TLS_BYTES.min(memory_cap_bytes / BUDGET_MEM_SHARE_DIVISOR)
    };
    ENC_TLS.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            let cmp = guard.get_or_insert_with(|| Box::new(Compressor::new()));
            cmp.compress_into(data, out, &bounded);
            if pressure_high {
                cmp.shrink_to_fit();
                *guard = None;
            } else if data.len() > retained_cap {
                cmp.shrink_to_fit();
            }
        } else {
            let mut cmp = Compressor::new();
            cmp.compress_into(data, out, &bounded);
        }
    });
}

/// 立即清空并释放当前线程局部保留的压缩与解压工作集缓冲（供系统内存压力钩子调用）。
pub fn shrink_tls_buffers() {
    ENC_TLS.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut()
            && let Some(mut cmp) = guard.take()
        {
            cmp.shrink_to_fit();
        }
    });
    DEC_TLS.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut()
            && let Some(mut dec) = guard.take()
        {
            dec.shrink_to_fit();
        }
    });
}

#[cfg(test)]
mod m1_2b_tests;
