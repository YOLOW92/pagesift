//! 纯 Rust 的小型神经网络推理：张量、卷积与 Transformer 层、safetensors 权重读取（由 [`yolowpdf_infer`] 驱动）。

#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]

pub use yolowpdf_infer::*;

/// 返回 `yolowpdf-infer::par::PersistentPool` 在当前宿主可触发的最大 CPU 并发度（与 `available_parallelism()` 对齐）。
#[inline]
pub fn max_cpu_fanout() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// 根据预算上限计算有效 CPU 并发度（最小为 1，上限受宿主核数约束）。
#[inline]
pub fn effective_cpu_fanout(max_cpu_threads: usize) -> usize {
    max_cpu_fanout().min(max_cpu_threads.max(1)).max(1)
}

/// 估算 `f32` 形状张量的连续内存字节数，溢出时返回 `None`。
#[inline]
pub fn estimate_f32_tensor_bytes(shape: &[usize]) -> Option<usize> {
    shape
        .iter()
        .try_fold(std::mem::size_of::<f32>(), |acc, &dim| acc.checked_mul(dim))
}

/// 受显存配额约束的推理后端作用域：`gpu_vram_cap_bytes == 0` 时跳过加速后端直接走 CPU 路径。
#[inline]
pub fn scoped_with_budget<R>(
    gpu_vram_cap_bytes: usize,
    b: &dyn backend::Backend,
    f: impl FnOnce() -> R,
) -> R {
    if gpu_vram_cap_bytes == 0 {
        f()
    } else {
        backend::scoped(b, f)
    }
}

#[cfg(test)]
mod m1_2b_tests;
