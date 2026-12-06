//! PDF 转干净的 Markdown（直接重导出 [`yolowpdf`]）。
//!
//! ```no_run
//! let bytes = std::fs::read("paper.pdf").unwrap();
//! let doc = pagesift_pdf::extract(&bytes).unwrap();
//! println!("{}", doc.markdown);
//! ```

#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub use yolowpdf::{
    Error, GrayImage, ImageEncoding, ImageOptions, ImagePlacement, Metadata, OcrInfo, OcrLine,
    OcrOutput, OcrReport, Options, PageOcr, PageQuality, PdfDocument, PdfImage, PdfPage, extract,
    extract_with, fuzzing, image_mime, observe_parse, parse_timeout,
};

/// [推导] `yolowpdf::ocr::fits_tensors` 允许峰值张量内存 = `max_stream_bytes * RASTER_BUDGET(4) * TENSOR_BUDGET(2) = 8x`。
const OCR_STREAM_MEM_DIVISOR: usize = 8;
/// [策略] 纯文本 PDF 解压流上限占 `memory_cap_bytes` 的 1/4，为对象表与页面排版保留余量。
const TEXT_STREAM_MEM_DIVISOR: usize = 4;
/// [策略] 独立图像解码保守按每像素 4 字节（RGBA 中间缓冲）估算峰值内存占用。
const IMAGE_DECODE_MEM_FACTOR: u64 = 4;

/// 与 `pagesift_net::ExecutionBudget` 同构的 PDF 解析预算参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PdfBudget {
    pub max_cpu_threads: usize,
    pub memory_cap_bytes: usize,
    pub gpu_vram_cap_bytes: usize,
    pub deadline_ms: Option<u64>,
}

impl Default for PdfBudget {
    fn default() -> Self {
        Self {
            max_cpu_threads: std::thread::available_parallelism().map_or(1, |n| n.get()),
            memory_cap_bytes: usize::MAX,
            gpu_vram_cap_bytes: 0,
            deadline_ms: None,
        }
    }
}

impl PdfBudget {
    /// 构造纯 CPU 预算（`gpu_vram_cap_bytes = 0`）。
    pub fn cpu_only(
        max_cpu_threads: usize,
        memory_cap_bytes: usize,
        deadline_ms: Option<u64>,
    ) -> Self {
        Self {
            max_cpu_threads: max_cpu_threads.max(1),
            memory_cap_bytes,
            gpu_vram_cap_bytes: 0,
            deadline_ms,
        }
    }

    /// 夹紧 `Options`：保留 `adaptive_timeout` 语义，并将 `timeout`、`max_input_bytes` 与
    /// `max_stream_bytes` 约束到预算上限内；必要时用 [`BudgetedOcr`] 包装 `ocr` 钩子。
    pub fn clamp_options(&self, opts: &Options) -> Options {
        let mut out = opts.clone();
        if let Some(ms) = self.deadline_ms {
            let cap = Duration::from_millis(ms);
            out.timeout = Some(out.timeout.map_or(cap, |t| t.min(cap)));
        }
        if self.memory_cap_bytes < usize::MAX {
            out.max_input_bytes = out.max_input_bytes.min(self.memory_cap_bytes);
            let div = if out.ocr.is_some() {
                OCR_STREAM_MEM_DIVISOR
            } else {
                TEXT_STREAM_MEM_DIVISOR
            };
            out.max_stream_bytes = out.max_stream_bytes.min(self.memory_cap_bytes / div);
        }
        if let Some(inner) = out.ocr.take() {
            if self.deadline_ms.is_some() || self.gpu_vram_cap_bytes == 0 {
                let deadline = self
                    .deadline_ms
                    .and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms)));
                out.ocr = Some(Arc::new(BudgetedOcr::new(
                    inner,
                    deadline,
                    self.gpu_vram_cap_bytes == 0,
                )));
            } else {
                out.ocr = Some(inner);
            }
        }
        out
    }
}

/// 为外部传入的 [`PageOcr`] 补充预算截止时间夹紧与 `gpu_vram_cap_bytes == 0` 禁 GPU 兜底守卫。
#[derive(Debug)]
pub struct BudgetedOcr {
    inner: Arc<dyn PageOcr>,
    deadline: Option<Instant>,
    forbid_gpu: bool,
}

impl BudgetedOcr {
    pub fn new(inner: Arc<dyn PageOcr>, deadline: Option<Instant>, forbid_gpu: bool) -> Self {
        Self {
            inner,
            deadline,
            forbid_gpu,
        }
    }

    #[inline]
    fn effective_deadline(&self, caller: Option<Instant>) -> Option<Instant> {
        match (self.deadline, caller) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn guard(&self, eff: Option<Instant>) -> Result<(), String> {
        if eff.is_some_and(|d| Instant::now() >= d) {
            return Err("OCR deadline passed".to_owned());
        }
        if self.forbid_gpu {
            let info = self.inner.info();
            if info.device.starts_with("cuda") {
                return Err(format!(
                    "GPU OCR device {:?} forbidden by execution budget (gpu_vram_cap_bytes == 0)",
                    info.device
                ));
            }
        }
        Ok(())
    }
}

impl PageOcr for BudgetedOcr {
    fn prepare(&self, deadline: Option<Instant>) -> Result<(), String> {
        let eff = self.effective_deadline(deadline);
        self.guard(eff)?;
        self.inner.prepare(eff)
    }

    fn recognize(
        &self,
        width: u32,
        height: u32,
        gray: &[u8],
        deadline: Option<Instant>,
    ) -> Result<OcrOutput, String> {
        let eff = self.effective_deadline(deadline);
        self.guard(eff)?;
        let out = self.inner.recognize(width, height, gray, eff)?;
        if self.forbid_gpu && out.device.as_deref().is_some_and(|d| d.starts_with("cuda")) {
            return Err(format!(
                "GPU OCR device {:?} forbidden by execution budget (gpu_vram_cap_bytes == 0)",
                out.device
            ));
        }
        Ok(out)
    }

    fn info(&self) -> OcrInfo {
        self.inner.info()
    }
}

/// 受 [`PdfBudget`] 约束的 PDF 提取入口（拦截零时间/零内存预算并夹紧 `Options`）。
pub fn extract_with_budget(
    bytes: &[u8],
    opts: &Options,
    budget: &PdfBudget,
) -> Result<PdfDocument, Error> {
    if budget.deadline_ms == Some(0) {
        return Err(Error::Timeout);
    }
    if budget.memory_cap_bytes == 0 {
        return Err(Error::TooLarge("memory budget"));
    }
    let clamped = budget.clamp_options(opts);
    extract_with(bytes, &clamped)
}

/// 受绝对截止时间约束的 PDF 提取入口（将剩余时间与 `opts.timeout` 取小）。
pub fn extract_with_deadline(
    bytes: &[u8],
    opts: &Options,
    deadline: Option<Instant>,
) -> Result<PdfDocument, Error> {
    if let Some(d) = deadline {
        let rem = d.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(Error::Timeout);
        }
        let mut clamped = opts.clone();
        clamped.timeout = Some(clamped.timeout.map_or(rem, |t| t.min(rem)));
        extract_with(bytes, &clamped)
    } else {
        extract_with(bytes, opts)
    }
}

/// 受 [`PdfBudget`] 约束的独立图像解码入口。
pub fn decode_image_file_with_budget(
    bytes: &[u8],
    max_pixels: u64,
    budget: &PdfBudget,
) -> Result<GrayImage, String> {
    if budget.deadline_ms == Some(0) {
        return Err("image decode deadline passed".to_owned());
    }
    if budget.memory_cap_bytes == 0 || bytes.len() > budget.memory_cap_bytes {
        return Err("image decode exceeds memory budget".to_owned());
    }
    let effective_max_pixels = if budget.memory_cap_bytes < usize::MAX {
        let cap_pixels = (budget.memory_cap_bytes as u64) / IMAGE_DECODE_MEM_FACTOR;
        max_pixels.min(cap_pixels)
    } else {
        max_pixels
    };
    if effective_max_pixels == 0 {
        return Err("image decode exceeds memory budget".to_owned());
    }
    decode_image_file(bytes, effective_max_pixels)
}

/// 独立图像解码（PNG、JPEG、GIF、BMP、TIFF、WebP 转灰度），与 [`extract_with`] 对齐 `catch_unwind`
/// 边界，确保畸形输入万一触发内部断言/越界时返回结构化错误而不穿透破坏 CPU 工人线程。
pub fn decode_image_file(bytes: &[u8], max_pixels: u64) -> Result<GrayImage, String> {
    catch_unwind(AssertUnwindSafe(|| {
        yolowpdf::decode_image_file(bytes, max_pixels)
    }))
    .unwrap_or_else(|_| Err("malformed image: decoder panicked".into()))
}

#[cfg(test)]
mod m1_2b_tests;
