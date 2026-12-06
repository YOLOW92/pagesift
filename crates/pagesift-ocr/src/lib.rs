//! 扫描页 OCR：纯 Rust 实现的文字检测、文字识别、版面检测与公式识别，CPU 或 NVIDIA GPU 上跑
//! （由 [`yolowpdf_ocr`] 驱动，保留 PageSift 模型缓存目录与 7 字段配置兼容）。

#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]

pub mod models;
pub mod pdf;

pub use yolowpdf_ocr::device::{
    Device, DeviceStatus, ModelChoice, ModelSuite, Quality, RecScript, select_models,
    select_models_with,
};
pub use yolowpdf_ocr::{
    GpuStats, Image, Line, Quad, det, device, formula, formula_enc, layout, lcnet, math, pipeline,
    rec,
};

#[cfg(test)]
mod m1_2b_tests;
