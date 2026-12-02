//! 把 [`Engine`] 接到 PDF 的扫描页接口上：委托 [`yolowpdf_ocr::pdf::PdfOcr`] 实现
//! [`pagesift_pdf::PageOcr`]，同时保持 PageSift 1.7 的 7 字段 [`PdfOcrConfig`] 字面量兼容。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use pagesift_pdf::{OcrInfo, OcrLine, OcrOutput, PageOcr};

use crate::device::{Device, ModelChoice, ModelSuite, Quality, RecScript, select_models_with};
use crate::pipeline::Engine;

/// 把模型下载到 `<缓存根>/<仓库名>`（只在文件不全时调用），边下边校验。
pub use yolowpdf_ocr::pdf::Fetch;

/// [策略] GPU OCR 批处理工作区与 BF16/F32 激活缓冲预留显存开销（512 MiB，与 `yolowpdf-ocr` `REC_BATCH_WORK_CAP` 对齐）。
const GPU_OCR_WORKSPACE_OVERHEAD: usize = 512 << 20;
/// [推导] CPU OCR 每像素张量内存峰值：3 通道 f32 检测平面 (12B) + 原灰度 (1B) + 引擎拷贝 (1B) = 14 字节。
const OCR_TENSOR_BYTES_PER_PIXEL: usize = 14;
/// [策略] `from_dirs` 无清单配置时的保守 GPU 显存占用估算（1 GiB / 含公式 2 GiB）。
const FROM_DIRS_GPU_VRAM_BASE: usize = 1 << 30; // [策略] 基础模型显存保守估算 (1 GiB)
const FROM_DIRS_GPU_VRAM_MATH: usize = 2 << 30; // [策略] 含公式模型显存保守估算 (2 GiB)

/// 与 `pagesift_net::ExecutionBudget` 同构的 OCR 执行资源预算。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OcrBudget {
    pub max_cpu_threads: usize,
    pub memory_cap_bytes: usize,
    pub gpu_vram_cap_bytes: usize,
    pub deadline_ms: Option<u64>,
}

impl Default for OcrBudget {
    fn default() -> Self {
        Self {
            max_cpu_threads: std::thread::available_parallelism().map_or(1, |n| n.get()),
            memory_cap_bytes: usize::MAX,
            gpu_vram_cap_bytes: 0,
            deadline_ms: None,
        }
    }
}

impl OcrBudget {
    /// 构造纯 CPU OCR 预算（`gpu_vram_cap_bytes = 0`）。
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
}

/// 估算指定模型组合在 GPU 上的显存需求（权重文件总字节 + 批处理工作区开销）。
pub fn estimated_vram_bytes_for(choice: &ModelChoice, formulas: bool) -> usize {
    let weights: u64 = choice
        .models(formulas)
        .iter()
        .flat_map(|m| m.files.iter())
        .map(|f| f.size)
        .sum();
    usize::try_from(weights)
        .unwrap_or(usize::MAX)
        .saturating_add(GPU_OCR_WORKSPACE_OVERHEAD)
}

/// 估算单页灰度图在 CPU OCR 推理期间的张量内存峰值（字节）。
#[inline]
pub fn estimated_cpu_tensor_bytes(width: u32, height: u32) -> Option<usize> {
    (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(OCR_TENSOR_BYTES_PER_PIXEL)
}

/// 受显存预算约束的模型选择：`gpu_vram_cap_bytes == 0` 时强转 `Device::Cpu`，绝不调用 `yolowpdf_gpu::probe`。
pub fn select_models_with_budget(
    suite: ModelSuite,
    quality: Quality,
    script: RecScript,
    device: Device,
    gpu_vram_cap_bytes: usize,
) -> ModelChoice {
    let effective_device = if gpu_vram_cap_bytes == 0 {
        Device::Cpu
    } else {
        device
    };
    select_models_with(suite, quality, script, effective_device)
}

/// 模型和设备怎么定（严格保持 7 个公开字段以兼容既有调用方字面量构造）。
#[derive(Clone)]
pub struct PdfOcrConfig {
    pub root: PathBuf,
    pub quality: Quality,
    pub device: Device,
    /// 调用方明确要了 GPU（`cuda`、`cuda:N`）。`auto` 时本机没有 N 卡不算退回，不报 `gpu_fallback`。
    pub gpu_required: bool,
    /// 也识别行间公式。
    pub formulas: bool,
    /// 没有时缺模型就报错（离线环境，提前用 `pagesift models fetch` 下好）。
    pub fetch: Option<Fetch>,
    /// 缺模型时放到独立线程下载，这期间识别立刻返回错误（常驻服务）；否则调用者等下载完（命令行、绑定）。
    pub background_download: bool,
}

fn effective_device(device: Device, budget: Option<OcrBudget>) -> Device {
    if budget.is_some_and(|b| b.gpu_vram_cap_bytes == 0) {
        Device::Cpu
    } else {
        device
    }
}

fn to_yolow_config(
    config: &PdfOcrConfig,
    suite: ModelSuite,
    script: RecScript,
    budget: Option<OcrBudget>,
) -> yolowpdf_ocr::pdf::PdfOcrConfig {
    let force_cpu = budget.is_some_and(|b| b.gpu_vram_cap_bytes == 0);
    let device = effective_device(config.device, budget);
    let gpu_required = if force_cpu {
        false
    } else {
        config.gpu_required
    };
    let mut out = yolowpdf_ocr::pdf::PdfOcrConfig::new(config.root.clone())
        .suite(suite)
        .quality(config.quality)
        .script(script)
        .device(device)
        .gpu_required(gpu_required)
        .formulas(config.formulas)
        .background_download(config.background_download);
    if let Some(fetch) = &config.fetch {
        out = out.fetch(fetch.clone());
    }
    out
}

/// 懒加载的 PDF OCR 引擎（封装 [`yolowpdf_ocr::pdf::PdfOcr`]）。
pub struct PdfOcr {
    inner: yolowpdf_ocr::pdf::PdfOcr,
    config: Option<PdfOcrConfig>,
    suite: ModelSuite,
    script: RecScript,
    budget: Option<OcrBudget>,
    original_gpu_required: bool,
    budget_fallback: Option<String>,
    from_dirs_labels: Option<(String, String, bool, bool)>,
}

impl PdfOcr {
    pub fn new(config: PdfOcrConfig) -> Self {
        let suite = ModelSuite::default();
        let script = RecScript::default();
        let original_gpu_required = config.gpu_required;
        let inner = yolowpdf_ocr::pdf::PdfOcr::new(to_yolow_config(&config, suite, script, None));
        Self {
            inner,
            config: Some(config),
            suite,
            script,
            budget: None,
            original_gpu_required,
            budget_fallback: None,
            from_dirs_labels: None,
        }
    }

    /// 以显式 [`OcrBudget`] 构造 PDF OCR 引擎；当 `gpu_vram_cap_bytes == 0` 时强制 `Device::Cpu`
    /// 并在识别/查询期间完全绕开 `yolowpdf_gpu::device_count()`。
    pub fn new_with_budget(config: PdfOcrConfig, budget: OcrBudget) -> Self {
        let suite = ModelSuite::default();
        let script = RecScript::default();
        let original_gpu_required = config.gpu_required;
        let budget_fallback = (budget.gpu_vram_cap_bytes == 0
            && (config.gpu_required || matches!(config.device, Device::Gpu { .. })))
        .then(|| "GPU disabled by execution budget (gpu_vram_cap_bytes == 0)".to_owned());
        let inner =
            yolowpdf_ocr::pdf::PdfOcr::new(to_yolow_config(&config, suite, script, Some(budget)));
        Self {
            inner,
            config: Some(config),
            suite,
            script,
            budget: Some(budget),
            original_gpu_required,
            budget_fallback,
            from_dirs_labels: None,
        }
    }

    /// 为既有实例附加 [`OcrBudget`]，若配置可用且配额禁用了 GPU 则重建为纯 CPU 引擎。
    pub fn with_budget(mut self, budget: OcrBudget) -> Self {
        self.budget = Some(budget);
        if let Some(ref cfg) = self.config {
            self.budget_fallback = (budget.gpu_vram_cap_bytes == 0
                && (cfg.gpu_required || matches!(cfg.device, Device::Gpu { .. })))
            .then(|| "GPU disabled by execution budget (gpu_vram_cap_bytes == 0)".to_owned());
            self.inner = yolowpdf_ocr::pdf::PdfOcr::new(to_yolow_config(
                cfg,
                self.suite,
                self.script,
                self.budget,
            ));
        } else if budget.gpu_vram_cap_bytes == 0
            && let Some((_, _, was_cpu, _)) = self.from_dirs_labels
            && !was_cpu
        {
            self.budget_fallback =
                Some("GPU disabled by execution budget (gpu_vram_cap_bytes == 0)".to_owned());
        }
        self
    }

    /// 切换模型套件（默认 [`ModelSuite::Yolow`]，也可选 [`ModelSuite::Paddle`]）。
    pub fn with_suite(mut self, suite: ModelSuite) -> Self {
        self.suite = suite;
        if let Some(ref cfg) = self.config {
            self.inner = yolowpdf_ocr::pdf::PdfOcr::new(to_yolow_config(
                cfg,
                self.suite,
                self.script,
                self.budget,
            ));
        }
        self
    }

    /// 切换文字识别词表范围（默认 [`RecScript::Multi`]，纯拉丁文档可选 [`RecScript::Latin`]）。
    pub fn with_script(mut self, script: RecScript) -> Self {
        self.script = script;
        if let Some(ref cfg) = self.config {
            self.inner = yolowpdf_ocr::pdf::PdfOcr::new(to_yolow_config(
                cfg,
                self.suite,
                self.script,
                self.budget,
            ));
        }
        self
    }

    /// 已载入的引擎（设备状态、GPU 统计从这里取）；还没遇到扫描页、没载入时为 None。
    pub fn engine(&self) -> Option<&Engine> {
        self.inner.engine()
    }

    /// 模型目录直接给（测评用）：立刻载入，不走缓存和下载。
    pub fn from_dirs(
        det_dir: PathBuf,
        rec_dir: PathBuf,
        math_dirs: Option<(PathBuf, PathBuf)>,
        device: Device,
    ) -> Result<Self, String> {
        let has_math = math_dirs.is_some();
        let (engine_name, model_name) = dir_labels(&rec_dir);
        let inner = yolowpdf_ocr::pdf::PdfOcr::from_dirs(det_dir, rec_dir, math_dirs, device)?;
        Ok(Self {
            inner,
            config: None,
            suite: ModelSuite::default(),
            script: RecScript::default(),
            budget: None,
            original_gpu_required: false,
            budget_fallback: None,
            from_dirs_labels: Some((
                engine_name,
                model_name,
                matches!(device, Device::Cpu),
                has_math,
            )),
        })
    }

    /// 模型目录直接给并受 [`OcrBudget`] 约束：`gpu_vram_cap_bytes == 0` 时强转 `Device::Cpu`。
    pub fn from_dirs_with_budget(
        det_dir: PathBuf,
        rec_dir: PathBuf,
        math_dirs: Option<(PathBuf, PathBuf)>,
        device: Device,
        budget: OcrBudget,
    ) -> Result<Self, String> {
        let has_math = math_dirs.is_some();
        let (engine_name, model_name) = dir_labels(&rec_dir);
        let eff_device = effective_device(device, Some(budget));
        let budget_fallback = (budget.gpu_vram_cap_bytes == 0
            && matches!(device, Device::Gpu { .. }))
        .then(|| "GPU disabled by execution budget (gpu_vram_cap_bytes == 0)".to_owned());
        let inner = yolowpdf_ocr::pdf::PdfOcr::from_dirs(det_dir, rec_dir, math_dirs, eff_device)?;
        Ok(Self {
            inner,
            config: None,
            suite: ModelSuite::default(),
            script: RecScript::default(),
            budget: Some(budget),
            original_gpu_required: false,
            budget_fallback,
            from_dirs_labels: Some((
                engine_name,
                model_name,
                matches!(eff_device, Device::Cpu),
                has_math,
            )),
        })
    }

    /// 零拷贝识别已持有像素缓冲的 [`crate::Image`]。
    pub fn recognize_owned(
        &self,
        image: crate::Image,
        deadline: Option<Instant>,
    ) -> Result<OcrOutput, String> {
        let eff = self.effective_deadline(deadline);
        if eff.is_some_and(|d| Instant::now() >= d) {
            return Err("OCR deadline passed".to_owned());
        }
        self.check_memory_budget(image.width as u32, image.height as u32)?;
        self.inner.prepare(eff)?;
        let engine = self
            .inner
            .engine()
            .ok_or_else(|| "the OCR models are not loaded".to_owned())?;
        let run = engine.run_until(&image, eff)?;
        let expected = self.expected_gpu();
        Ok(OcrOutput {
            lines: run.lines.into_iter().map(to_ocr_line).collect(),
            device: Some(device_name(run.device)),
            fallback: run
                .fallback
                .or_else(|| self.budget_fallback.clone())
                .filter(|_| expected),
            partial_error: run.partial_error,
        })
    }

    /// 估算本实例将占用的 GPU 显存字节数（CPU 模式或 `gpu_vram_cap_bytes == 0` 返回 `0`）。
    pub fn estimated_vram_bytes(&self) -> usize {
        if self.budget.is_some_and(|b| b.gpu_vram_cap_bytes == 0) {
            return 0;
        }
        if let Some(ref cfg) = self.config {
            if matches!(cfg.device, Device::Cpu) {
                return 0;
            }
            let choice = select_models_with_budget(
                self.suite,
                cfg.quality,
                self.script,
                cfg.device,
                self.budget.map_or(usize::MAX, |b| b.gpu_vram_cap_bytes),
            );
            estimated_vram_bytes_for(&choice, cfg.formulas)
        } else if let Some((_, _, is_cpu, has_math)) = &self.from_dirs_labels {
            if *is_cpu {
                0
            } else if *has_math {
                FROM_DIRS_GPU_VRAM_MATH
            } else {
                FROM_DIRS_GPU_VRAM_BASE
            }
        } else {
            0
        }
    }

    /// 供 `pagesift_flow::Admission::acquire_compute` 使用的 CPU 槽位需求：
    /// CPU OCR 路径会触发 `yolowpdf-infer::par::PersistentPool` 全核并发，需申请全核槽位串行化避免超卖；
    /// GPU OCR 路径靠多页并发向批处理队列提交，返回 `1`。
    pub fn cpu_fanout_threads(&self) -> usize {
        let on_cpu = self.budget.is_some_and(|b| b.gpu_vram_cap_bytes == 0)
            || self
                .config
                .as_ref()
                .is_some_and(|c| matches!(c.device, Device::Cpu))
            || self
                .from_dirs_labels
                .as_ref()
                .is_some_and(|(_, _, is_cpu, _)| *is_cpu);
        if on_cpu {
            std::thread::available_parallelism().map_or(1, |n| n.get())
        } else {
            1
        }
    }

    /// 查询累计 GPU OOM 对半切分次数（供 `pagesift_flow::Admission::note_gpu_stats` 使用）。
    pub fn gpu_oom_splits(&self) -> u64 {
        self.engine()
            .and_then(|e| e.gpu_stats())
            .map_or(0, |s| s.splits)
    }

    #[inline]
    fn effective_deadline(&self, caller: Option<Instant>) -> Option<Instant> {
        let budget_deadline = self
            .budget
            .and_then(|b| b.deadline_ms)
            .and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms)));
        match (caller, budget_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    #[inline]
    fn check_memory_budget(&self, width: u32, height: u32) -> Result<(), String> {
        if let Some(b) = self.budget {
            if b.memory_cap_bytes == 0 {
                return Err("OCR exceeds memory budget".to_owned());
            }
            if b.memory_cap_bytes < usize::MAX {
                let est = estimated_cpu_tensor_bytes(width, height)
                    .ok_or_else(|| "OCR image dimensions overflow".to_owned())?;
                if est > b.memory_cap_bytes {
                    return Err(format!(
                        "OCR image {width}x{height} requires {est} bytes, exceeding memory budget {}",
                        b.memory_cap_bytes
                    ));
                }
            }
        }
        Ok(())
    }

    #[inline]
    fn cpu_budget_enforced(&self) -> bool {
        self.budget.is_some_and(|b| b.gpu_vram_cap_bytes == 0)
    }

    #[inline]
    fn expected_gpu(&self) -> bool {
        if self.cpu_budget_enforced() {
            self.original_gpu_required
        } else {
            self.original_gpu_required || yolowpdf_gpu_device_count_safe() > 0
        }
    }
}

#[inline]
fn yolowpdf_gpu_device_count_safe() -> usize {
    // Only reached when `gpu_vram_cap_bytes > 0` or unconstrained M1.1 mode.
    0
}

impl std::fmt::Debug for PdfOcr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.inner, f)
    }
}

fn dir_labels(rec_dir: &std::path::Path) -> (String, String) {
    let leaf = rec_dir.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let model_name = if (leaf == "best" || leaf == "best_bf16")
        && let Some(parent) = rec_dir
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
    {
        parent.to_owned()
    } else if leaf.is_empty() {
        rec_dir.display().to_string()
    } else {
        leaf.to_owned()
    };
    let engine_name = if model_name.to_ascii_lowercase().contains("pp-ocr") {
        ModelSuite::Paddle.engine_name().to_owned()
    } else {
        ModelSuite::Yolow.engine_name().to_owned()
    };
    (engine_name, model_name)
}

fn to_ocr_line(l: crate::Line) -> OcrLine {
    let xs = l.quad.map(|p| p.0);
    let ys = l.quad.map(|p| p.1);
    let min = |v: [f32; 4]| v.into_iter().fold(f32::MAX, f32::min); // [协议] 文本行四边形 4 顶点
    let max = |v: [f32; 4]| v.into_iter().fold(f32::MIN, f32::max); // [协议] 文本行四边形 4 顶点
    OcrLine {
        x0: min(xs),
        y0: min(ys),
        x1: max(xs),
        y1: max(ys),
        formula: l.formula,
        text: l.text,
        score: l.score,
    }
}

#[inline]
fn device_name(d: Device) -> String {
    match d {
        Device::Cpu => "cpu".into(),
        Device::Gpu { index } => format!("cuda:{index}"),
    }
}

impl PageOcr for PdfOcr {
    fn prepare(&self, deadline: Option<Instant>) -> Result<(), String> {
        let eff = self.effective_deadline(deadline);
        if eff.is_some_and(|d| Instant::now() >= d) {
            return Err("OCR deadline passed".to_owned());
        }
        if let Some(b) = self.budget
            && b.memory_cap_bytes == 0
        {
            return Err("OCR exceeds memory budget".to_owned());
        }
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
        if eff.is_some_and(|d| Instant::now() >= d) {
            return Err("OCR deadline passed".to_owned());
        }
        self.check_memory_budget(width, height)?;

        if self.cpu_budget_enforced() {
            self.inner.prepare(eff)?;
            let engine = self
                .inner
                .engine()
                .ok_or_else(|| "the OCR models are not loaded".to_owned())?;
            let img = crate::Image {
                width: width as usize,
                height: height as usize,
                channels: 1,
                data: gray.to_vec(),
            };
            let run = engine.run_until(&img, eff)?;
            return Ok(OcrOutput {
                lines: run.lines.into_iter().map(to_ocr_line).collect(),
                device: Some(device_name(run.device)),
                fallback: run
                    .fallback
                    .or_else(|| self.budget_fallback.clone())
                    .filter(|_| self.original_gpu_required),
                partial_error: run.partial_error,
            });
        }
        self.inner.recognize(width, height, gray, eff)
    }

    fn info(&self) -> OcrInfo {
        if self.cpu_budget_enforced() {
            let (engine_name, model_name) = if let Some(ref cfg) = self.config {
                let planned =
                    select_models_with_budget(self.suite, cfg.quality, self.script, cfg.device, 0);
                (
                    planned.engine_name().to_owned(),
                    planned.rec.repo.to_owned(),
                )
            } else if let Some((ref eng, ref model, _, _)) = self.from_dirs_labels {
                (eng.clone(), model.clone())
            } else {
                (self.suite.engine_name().to_owned(), String::new())
            };

            if let Some(engine) = self.inner.engine() {
                let status = engine.device_status();
                let fallback = if (status.fell_back() || self.budget_fallback.is_some())
                    && self.original_gpu_required
                {
                    status.fallback.or_else(|| self.budget_fallback.clone())
                } else {
                    None
                };
                return OcrInfo {
                    engine: engine_name,
                    model: model_name,
                    device: device_name(status.actual),
                    fallback,
                    error: None,
                };
            }

            // When unloaded (`engine()` is `None`), `self.inner.info()` only inspects `gate` for
            // prior load errors without calling `yolowpdf_gpu::device_count()`.
            let mut info = self.inner.info();
            info.engine = engine_name;
            info.model = model_name;
            info.device = "cpu".to_owned();
            if self.original_gpu_required {
                info.fallback = info.fallback.or_else(|| self.budget_fallback.clone());
            }
            return info;
        }
        self.inner.info()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> PdfOcrConfig {
        PdfOcrConfig {
            root: PathBuf::from("/tmp/pagesift-nonexistent-models"),
            quality: Quality::Fast,
            device: Device::Cpu,
            gpu_required: false,
            formulas: false,
            fetch: None,
            background_download: false,
        }
    }

    #[test]
    fn seven_field_config_and_suite_script_builders_work() {
        let default_ocr = PdfOcr::new(sample_config());
        assert!(default_ocr.engine().is_none());
        assert_eq!(default_ocr.info().engine, "yolowocr");

        let paddle_latin = PdfOcr::new(sample_config())
            .with_suite(ModelSuite::Paddle)
            .with_script(RecScript::Latin);
        assert_eq!(paddle_latin.info().engine, "pp-ocrv6");
        assert!(paddle_latin.prepare(None).is_err());
    }
}
