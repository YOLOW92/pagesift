//! NVIDIA GPU 推理后端：给 `pagesift-infer` 的重算子（矩阵乘、卷积、激活）提供同语义的 GPU 版本
//! （由 [`yolowpdf_gpu`] 驱动）。

#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]

pub use yolowpdf_gpu::*;

/// R4 / 预算门控：仅当显存配额大于 0 时允许访问本地 CUDA 设备。
#[inline]
pub fn gpu_allowed_by_budget(gpu_vram_cap_bytes: usize) -> bool {
    gpu_vram_cap_bytes > 0
}

/// 在预算允许且未设置 `PAGESIFT_GPU=off` 时查询可见 GPU 数量；否则绝不加载 `libcuda.so.1`。
pub fn device_count_with_budget(gpu_vram_cap_bytes: usize) -> usize {
    if !gpu_allowed_by_budget(gpu_vram_cap_bytes) || disabled_by_env().is_some() {
        return 0;
    }
    device_count()
}

/// 在预算允许时探测指定 GPU；`gpu_vram_cap_bytes == 0` 时直接返回错误且不触碰 CUDA 驱动。
pub fn probe_with_budget(index: usize, gpu_vram_cap_bytes: usize) -> Result<GpuInfo, String> {
    if !gpu_allowed_by_budget(gpu_vram_cap_bytes) {
        return Err("GPU disabled by execution budget (gpu_vram_cap_bytes == 0)".to_owned());
    }
    probe(index)
}

/// 在预算允许时打开指定 GPU 上下文；`gpu_vram_cap_bytes == 0` 时直接返回错误且不加载驱动。
pub fn open_with_budget(index: usize, gpu_vram_cap_bytes: usize) -> Result<Gpu, String> {
    if !gpu_allowed_by_budget(gpu_vram_cap_bytes) {
        return Err("GPU disabled by execution budget (gpu_vram_cap_bytes == 0)".to_owned());
    }
    Gpu::open_index(index)
}

/// 在预算允许时启动 GPU 独占工人线程；`gpu_vram_cap_bytes == 0` 时直接返回错误且不加载驱动。
pub fn spawn_worker_with_budget(index: usize, gpu_vram_cap_bytes: usize) -> Result<Worker, String> {
    if !gpu_allowed_by_budget(gpu_vram_cap_bytes) {
        return Err("GPU disabled by execution budget (gpu_vram_cap_bytes == 0)".to_owned());
    }
    Worker::spawn(index)
}

/// 判断设备空闲显存与统一预算显存配额是否同时满足估算需求。
#[inline]
pub fn fits_vram_budget(
    info: &GpuInfo,
    estimated_vram_bytes: usize,
    gpu_vram_cap_bytes: usize,
) -> bool {
    gpu_allowed_by_budget(gpu_vram_cap_bytes)
        && estimated_vram_bytes <= gpu_vram_cap_bytes
        && (estimated_vram_bytes as u64) <= info.memory_free
}

#[cfg(test)]
mod m1_2b_tests;
