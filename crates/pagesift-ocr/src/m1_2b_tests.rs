use std::path::PathBuf;

use pagesift_pdf::PageOcr;

use crate::device::{Device, ModelChoice, ModelSuite, Quality, RecScript};
use crate::models::{FORMULA, LAYOUT};
use crate::pdf::{
    OcrBudget, PdfOcr, PdfOcrConfig, estimated_cpu_tensor_bytes, estimated_vram_bytes_for,
    select_models_with_budget,
};

#[test]
fn preserves_7_field_config_models_and_r4_cpu_only_budget() {
    // 7-field PdfOcrConfig literal compatibility
    let cfg = PdfOcrConfig {
        root: PathBuf::from("/nonexistent/pagesift-ocr-models"),
        quality: Quality::Auto,
        device: Device::Gpu { index: 0 },
        gpu_required: true,
        formulas: false,
        fetch: None,
        background_download: false,
    };
    let _compat_models = (LAYOUT.repo, FORMULA.repo);

    // select_models_with_budget with gpu_vram_cap_bytes == 0 forces CPU & Fast tier without probing GPU
    let choice: ModelChoice = select_models_with_budget(
        ModelSuite::Yolow,
        Quality::Auto,
        RecScript::Multi,
        Device::Gpu { index: 0 },
        0,
    );
    assert_eq!(choice.tier, "fast");
    assert!(estimated_vram_bytes_for(&choice, false) > 0);
    assert_eq!(estimated_cpu_tensor_bytes(100, 100), Some(140_000));
    assert_eq!(estimated_cpu_tensor_bytes(u32::MAX, u32::MAX), None);

    // PdfOcr::new_with_budget enforces CPU-only and never invokes libcuda.so.1
    let ocr = PdfOcr::new_with_budget(cfg, OcrBudget::cpu_only(2, 1 << 20, Some(500)));
    assert_eq!(ocr.estimated_vram_bytes(), 0);
    assert!(ocr.cpu_fanout_threads() >= 1);
    assert_eq!(ocr.gpu_oom_splits(), 0);

    let info = ocr.info();
    assert_eq!(info.device, "cpu");
    assert!(info.fallback.is_some());

    // Memory cap rejects oversized image before touching model files
    let mem_err = ocr.recognize(1000, 1000, &[], None).unwrap_err();
    assert!(mem_err.contains("memory budget"));

    // Missing model files return structured error cleanly without panic
    assert!(ocr.prepare(None).is_err());

    // Zero deadline fails immediately
    let zero_ocr = PdfOcr::new_with_budget(
        PdfOcrConfig {
            root: PathBuf::from("/nonexistent/pagesift-ocr-models"),
            quality: Quality::Fast,
            device: Device::Cpu,
            gpu_required: false,
            formulas: false,
            fetch: None,
            background_download: false,
        },
        OcrBudget::cpu_only(1, usize::MAX, Some(0)),
    );
    assert!(
        zero_ocr
            .prepare(None)
            .unwrap_err()
            .contains("deadline passed")
    );
}
