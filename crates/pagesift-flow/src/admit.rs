//! 统一准入门面：CPU、网络在途、浏览器标签、内存四种资源的当前用量、上限和影子价格。
//!
//! | 资源 | 上限从哪来 | 实际执行在哪 |
//! |---|---|---|
//! | CPU | 工人数 = 允许的核数（[`crate::cpu::Pool`]） | 工人队列 |
//! | 网络在途 | USL 峰值的 `1−δ` 下界；每站点延迟梯度（[`pagesift_policy::RateLimiter`]） | 限速器名额 |
//! | 内存 | 可用内存 − 系统其余部分的 `1−δ` 预测增量（[`pagesift_net::resources`]） | 单页 body 上限、全局并发的探测余量 |
//! | 浏览器标签 | 冷启动 = 各内核标签数之和，之后由渲染路径按需调整 | [`Admission::tab`] 的名额 |
//!
//! 影子价格 `λ_r = W_r / (1 − ρ_r)`（M/M/c 近似，见 [`pagesift_stat::decide::shadow_price`]）：
//! 空闲时趋于服务时间本身，饱和时趋于无穷，供计划器在"做不做"之间权衡。
//! CPU 没有直接的利用率读数，用工人池实测的派发往返（排队 + 唤醒）作为占用一份 CPU 的边际等待。

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub use pagesift_net::resources::{ExecutionBudget, MemoryPressure};
use pagesift_policy::{RateLimiter, Slot, Slots};
use pagesift_stat::Stat;
use pagesift_stat::decide::{Resource, ShadowPrices, shadow_price, shadow_price_mmc};
use pagesift_stat::moments::Moments;
use pagesift_stat::usl::UslFit;

use crate::cpu::Pool;

// [策略] 每次 GPU OOM 分裂惩罚系数 0.25
const GPU_OOM_PENALTY_PER_SPLIT: f64 = 0.25;
// [策略] GPU OOM 分裂累计惩罚次数封顶 16 次
const GPU_OOM_MAX_SPLITS: u64 = 16;

/// 某一时刻四种核心资源与外部算力/GPU 预算状态。
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub cpu_workers: usize,
    /// 工人池的派发往返（还没有样本时为 `None`）。
    pub cpu_round_trip: Option<Duration>,
    pub net_limit: usize,
    pub net_active: usize,
    /// 最近一个观测窗里网络名额的平均占用时长。
    pub net_service: Option<Duration>,
    pub net_fit: Option<UslFit>,
    /// 内存预算（字节）；读不到时为 `None`。
    pub memory_budget: Option<u64>,
    pub memory_total: Option<u64>,
    pub tab_limit: usize,
    pub tab_active: usize,
    /// 标签的平均占用时长。
    pub tab_service: Option<Duration>,
    pub cpu_active: usize,
    pub cpu_effective_workers: usize,
    pub external_cpu_reserved: usize,
    pub memory_pressure: MemoryPressure,
    pub gpu_vram_limit_bytes: usize,
    pub gpu_vram_used_bytes: usize,
    pub gpu_active_jobs: usize,
    pub gpu_service: Option<Duration>,
    pub gpu_oom_splits: u64,
}

impl Snapshot {
    /// 各资源的影子价格（秒）。没有服务时间读数的资源价格为 0（没有证据说明它稀缺）。
    pub fn prices(&self) -> ShadowPrices {
        let secs = |d: Option<Duration>| d.map_or(0.0, |d| d.as_secs_f64());
        let cpu_c = self.cpu_effective_workers.max(1);
        let cpu_denom = self.cpu_workers.max(cpu_c).max(1) as f64;
        let cpu_rho = (self.cpu_active + self.external_cpu_reserved) as f64 / cpu_denom;
        let net_rho = self.net_active as f64 / self.net_limit.max(1) as f64;
        let tab_rho = self.tab_active as f64 / self.tab_limit.max(1) as f64;
        let mem_rho = match (self.memory_budget, self.memory_total) {
            (Some(b), Some(t)) if t > 0 => 1.0 - b as f64 / t as f64,
            _ => 0.0,
        };
        let mem_price = if self.memory_pressure == MemoryPressure::Critical {
            f64::INFINITY
        } else {
            shadow_price(mem_rho, secs(self.net_service))
        };
        ShadowPrices::default()
            .with(
                Resource::Cpu,
                shadow_price_mmc(cpu_rho, secs(self.cpu_round_trip), cpu_c),
            )
            .with(
                Resource::Politeness,
                shadow_price(net_rho, secs(self.net_service)),
            )
            // 内存按字节秒计价，持有时长取网络名额的占用时长（页面在途期间占着它的 body）
            .with(Resource::Memory, mem_price)
            .with(
                Resource::Browser,
                shadow_price_mmc(tab_rho, secs(self.tab_service), self.tab_limit.max(1)),
            )
    }

    /// GPU 显存与并发队列的边际影子价格；当 `gpu_vram_limit_bytes == 0` 时返回无穷大（禁止 GPU 执行）。
    pub fn gpu_shadow_price(&self) -> f64 {
        if self.gpu_vram_limit_bytes == 0 {
            return f64::INFINITY;
        }
        let vram_rho =
            (self.gpu_vram_used_bytes as f64 / self.gpu_vram_limit_bytes as f64).clamp(0.0, 1.0);
        let service = self
            .gpu_service
            .map_or(if self.gpu_active_jobs > 0 { 1.0 } else { 0.0 }, |d| {
                d.as_secs_f64()
            });
        let base = shadow_price(vram_rho, service);
        base * (1.0
            + GPU_OOM_PENALTY_PER_SPLIT * self.gpu_oom_splits.min(GPU_OOM_MAX_SPLITS) as f64)
    }
}

/// 准入门面。网络名额在限速器里（每个请求都过它），这里持有浏览器标签、外部并行算力与 GPU 显存防超卖闸门。
#[derive(Debug)]
pub struct Admission {
    tabs: Slots,
    tab_hold: Arc<Mutex<Moments>>,
    total_cpu_capacity: usize,
    external_cpu_reserved: Arc<AtomicUsize>,
    external_cpu_notify: Arc<tokio::sync::Notify>,
    external_cpu_gate: Arc<tokio::sync::Mutex<()>>,
    gpu_vram_used_bytes: Arc<AtomicUsize>,
    gpu_active_jobs: Arc<AtomicUsize>,
    gpu_hold: Arc<Mutex<Moments>>,
    gpu_oom_splits: Arc<AtomicU64>,
    gpu_notify: Arc<tokio::sync::Notify>,
    gpu_gate: Arc<tokio::sync::Mutex<()>>,
}

/// 一个浏览器标签名额；丢弃时归还并记下占用时长。
#[derive(Debug)]
pub struct TabPermit {
    _slot: Slot,
    since: Instant,
    hold: Arc<Mutex<Moments>>,
}

impl Drop for TabPermit {
    fn drop(&mut self) {
        if let Ok(mut m) = self.hold.lock() {
            m.push(self.since.elapsed().as_secs_f64());
        }
    }
}

/// 外部 YOLOW 并行池（`yolowpdf-infer` / `yolowpdf-ocr` / `yolowdoc`）的防超卖 CPU 配额许可。
#[derive(Debug)]
pub struct ComputePermit {
    threads: usize,
    reserved: Arc<AtomicUsize>,
    notify: Arc<tokio::sync::Notify>,
}

impl ComputePermit {
    pub fn reserved_threads(&self) -> usize {
        self.threads
    }
}

impl Drop for ComputePermit {
    fn drop(&mut self) {
        self.reserved.fetch_sub(self.threads, Ordering::AcqRel);
        self.notify.notify_waiters();
    }
}

/// GPU 显存与任务并发许可；丢弃时归还显存配额并记录执行耗时。
#[derive(Debug)]
pub struct GpuPermit {
    vram_bytes: usize,
    since: Instant,
    vram_used: Arc<AtomicUsize>,
    active_jobs: Arc<AtomicUsize>,
    hold: Arc<Mutex<Moments>>,
    notify: Arc<tokio::sync::Notify>,
}

impl GpuPermit {
    pub fn reserved_vram_bytes(&self) -> usize {
        self.vram_bytes
    }
}

impl Drop for GpuPermit {
    fn drop(&mut self) {
        self.vram_used.fetch_sub(self.vram_bytes, Ordering::AcqRel);
        self.active_jobs.fetch_sub(1, Ordering::AcqRel);
        if let Ok(mut m) = self.hold.lock() {
            m.push(self.since.elapsed().as_secs_f64());
        }
        self.notify.notify_waiters();
    }
}

impl Admission {
    /// `tabs` 是标签名额的冷启动值（先验包 v0：0.81 各内核"浏览器数 × 每个浏览器的标签数"之和）。
    pub fn new(tabs: usize) -> Self {
        let cpus = pagesift_net::resources::default_cpu_threads();
        Self::with_cpu_capacity(tabs, cpus)
    }

    /// 显式指定机器可用 CPU 核数上限构造准入门面。
    pub fn with_cpu_capacity(tabs: usize, cpus: usize) -> Self {
        Self {
            tabs: Slots::new(tabs),
            tab_hold: Arc::new(Mutex::new(Moments::default())),
            total_cpu_capacity: cpus.max(1),
            external_cpu_reserved: Arc::new(AtomicUsize::new(0)),
            external_cpu_notify: Arc::new(tokio::sync::Notify::new()),
            external_cpu_gate: Arc::new(tokio::sync::Mutex::new(())),
            gpu_vram_used_bytes: Arc::new(AtomicUsize::new(0)),
            gpu_active_jobs: Arc::new(AtomicUsize::new(0)),
            gpu_hold: Arc::new(Mutex::new(Moments::default())),
            gpu_oom_splits: Arc::new(AtomicU64::new(0)),
            gpu_notify: Arc::new(tokio::sync::Notify::new()),
            gpu_gate: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// 排队拿一个浏览器标签名额（先进先出）。
    pub async fn tab(&self) -> TabPermit {
        TabPermit {
            _slot: self.tabs.acquire().await,
            since: Instant::now(),
            hold: self.tab_hold.clone(),
        }
    }

    /// 调整标签名额（渲染路径按内存预测或 USL 得出新值时调用）。
    pub fn set_tab_limit(&self, n: usize) {
        self.tabs.set_limit(n);
    }

    /// 非阻塞尝试申请外部并行池 CPU 配额（防止嵌套并行超卖）。
    pub fn try_acquire_compute(
        &self,
        requested_fanout: usize,
        budget: &ExecutionBudget,
    ) -> Option<ComputePermit> {
        let cap = self
            .total_cpu_capacity
            .min(budget.max_cpu_threads.max(1))
            .max(1);
        let reserve = requested_fanout.clamp(1, cap);
        let mut cur = self.external_cpu_reserved.load(Ordering::Acquire);
        loop {
            if cur.saturating_add(reserve) > cap {
                return None;
            }
            match self.external_cpu_reserved.compare_exchange_weak(
                cur,
                cur + reserve,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(ComputePermit {
                        threads: reserve,
                        reserved: Arc::clone(&self.external_cpu_reserved),
                        notify: Arc::clone(&self.external_cpu_notify),
                    });
                }
                Err(obs) => cur = obs,
            }
        }
    }

    /// FIFO 排队等待并获取外部并行池 CPU 配额。
    pub async fn acquire_compute(
        &self,
        requested_fanout: usize,
        budget: &ExecutionBudget,
    ) -> ComputePermit {
        let _fifo = self.external_cpu_gate.lock().await;
        loop {
            let notified = self.external_cpu_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(permit) = self.try_acquire_compute(requested_fanout, budget) {
                return permit;
            }
            notified.await;
        }
    }

    /// 结合执行预算、内存压力与当前外部池预约核数，计算留给 `Pool` 的推荐有效工人数。
    pub fn effective_cpu_workers(&self, budget: &ExecutionBudget) -> usize {
        let pressure = pagesift_net::resources::memory_pressure();
        let bud_eff = budget.effective_cpu_threads(pressure);
        let reserved = self.external_cpu_reserved.load(Ordering::Acquire);
        self.total_cpu_capacity
            .min(bud_eff)
            .saturating_sub(reserved)
            .max(1)
    }

    /// 非阻塞尝试申请 GPU 显存配额；若 `gpu_vram_cap_bytes == 0` 或需求超限直接返回 `None`（退回 CPU）。
    pub fn try_acquire_gpu(
        &self,
        estimated_vram_bytes: usize,
        budget: &ExecutionBudget,
    ) -> Option<GpuPermit> {
        if budget.gpu_vram_cap_bytes == 0 || estimated_vram_bytes > budget.gpu_vram_cap_bytes {
            return None;
        }
        let mut cur = self.gpu_vram_used_bytes.load(Ordering::Acquire);
        loop {
            if cur.saturating_add(estimated_vram_bytes) > budget.gpu_vram_cap_bytes {
                return None;
            }
            match self.gpu_vram_used_bytes.compare_exchange_weak(
                cur,
                cur + estimated_vram_bytes,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    self.gpu_active_jobs.fetch_add(1, Ordering::AcqRel);
                    return Some(GpuPermit {
                        vram_bytes: estimated_vram_bytes,
                        since: Instant::now(),
                        vram_used: Arc::clone(&self.gpu_vram_used_bytes),
                        active_jobs: Arc::clone(&self.gpu_active_jobs),
                        hold: Arc::clone(&self.gpu_hold),
                        notify: Arc::clone(&self.gpu_notify),
                    });
                }
                Err(obs) => cur = obs,
            }
        }
    }

    /// FIFO 排队等待并获取 GPU 显存配额；若 `gpu_vram_cap_bytes == 0` 或单任务需求超总上限立即返回 `None`。
    pub async fn acquire_gpu(
        &self,
        estimated_vram_bytes: usize,
        budget: &ExecutionBudget,
    ) -> Option<GpuPermit> {
        if budget.gpu_vram_cap_bytes == 0 || estimated_vram_bytes > budget.gpu_vram_cap_bytes {
            return None;
        }
        let _fifo = self.gpu_gate.lock().await;
        loop {
            let notified = self.gpu_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(permit) = self.try_acquire_gpu(estimated_vram_bytes, budget) {
                return Some(permit);
            }
            notified.await;
        }
    }

    /// 记录外部 GPU OCR/推理发生的 OOM 分裂重试次数，用于提高 `gpu_shadow_price()` 惩罚。
    pub fn note_gpu_stats(&self, oom_splits: u64) {
        self.gpu_oom_splits.fetch_add(oom_splits, Ordering::Relaxed);
    }

    /// 当前资源状态快照（使用全局生效的 [`ExecutionBudget`]）。
    pub fn snapshot(&self, net: &RateLimiter, cpu: Option<&Pool>) -> Snapshot {
        let budget = pagesift_net::resources::active_budget();
        self.snapshot_with_budget(net, cpu, &budget)
    }

    /// 按显式传入的 [`ExecutionBudget`] 生成资源状态快照。
    pub fn snapshot_with_budget(
        &self,
        net: &RateLimiter,
        cpu: Option<&Pool>,
        budget: &ExecutionBudget,
    ) -> Snapshot {
        let tab_service = self
            .tab_hold
            .lock()
            .ok()
            .and_then(|m| (m.count() > 0).then(|| Duration::from_secs_f64(m.mean().max(0.0))));
        let gpu_service = self
            .gpu_hold
            .lock()
            .ok()
            .and_then(|m| (m.count() > 0).then(|| Duration::from_secs_f64(m.mean().max(0.0))));
        let cpu_workers = cpu.map_or(0, Pool::workers);
        let cpu_effective_workers = cpu.map_or_else(
            || self.effective_cpu_workers(budget),
            Pool::effective_workers,
        );
        Snapshot {
            cpu_workers,
            cpu_round_trip: cpu.and_then(Pool::round_trip),
            net_limit: net.global_limit(),
            net_active: net.global_active(),
            net_service: net.global_service_time(),
            net_fit: net.global_fit(),
            memory_budget: pagesift_net::resources::budget(),
            memory_total: pagesift_net::resources::read_memory().map(|m| m.total_bytes),
            tab_limit: self.tabs.limit(),
            tab_active: self.tabs.active(),
            tab_service,
            cpu_active: cpu.map_or(0, Pool::active),
            cpu_effective_workers,
            external_cpu_reserved: self.external_cpu_reserved.load(Ordering::Acquire),
            memory_pressure: pagesift_net::resources::memory_pressure(),
            gpu_vram_limit_bytes: budget.gpu_vram_cap_bytes,
            gpu_vram_used_bytes: self.gpu_vram_used_bytes.load(Ordering::Acquire),
            gpu_active_jobs: self.gpu_active_jobs.load(Ordering::Acquire),
            gpu_service,
            gpu_oom_splits: self.gpu_oom_splits.load(Ordering::Relaxed),
        }
    }

    /// 浏览器标签的利用率 `ρ = 在用 / 上限`（推测执行用它定浏览器的影子价格）。
    pub fn tab_utilization(&self) -> f64 {
        self.tabs.active() as f64 / self.tabs.limit().max(1) as f64
    }

    /// 合并另一份标签占用统计（多进程汇总用）。
    pub fn absorb_tab_stats(&self, other: &Moments) {
        if let Ok(mut m) = self.tab_hold.lock() {
            m.merge(other);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn prices_rise_with_utilization_and_tabs_are_bounded() {
        let net = RateLimiter::new(Default::default());
        let adm = Admission::new(2);
        let a = adm.tab().await;
        let _b = adm.tab().await;
        let full = adm.snapshot(&net, None);
        assert_eq!((full.tab_limit, full.tab_active), (2, 2));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), adm.tab())
                .await
                .is_err(),
            "名额用满时排队"
        );
        drop(a);
        let snap = adm.snapshot(&net, None);
        assert!(snap.tab_service.is_some());
        let idle = Snapshot {
            tab_active: 0,
            ..snap.clone()
        };
        let busy = Snapshot {
            tab_active: 2,
            ..snap
        };
        assert!(busy.prices().get(Resource::Browser).is_infinite());
        assert!(idle.prices().get(Resource::Browser) >= 0.0);
        assert_eq!(full.net_limit, 64);
    }
}
