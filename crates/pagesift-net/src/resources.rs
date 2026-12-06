// file-length-ok: 单一职责：进程资源（内存预算、cgroup、fd 余量）的探测与预算计算
//! 进程资源：内存预算、文件描述符余量、由内存预算推出的单页 body 上限。
//!
//! - 内存预算 = 可用内存 − 系统其余部分占用的 `1−δ` 预测上界相对当前值的增量。"其余部分" =
//!   已用 − 本进程 RSS；每次刷新记一个样本，用正态预测区间 `μ + t(1−δ, n−1)·s·√(1+1/n)`
//!   估计它下次可能涨到多少，涨出来的部分不算进预算。只有一个样本时增量取 0（先验强度一份观测）。
//! - 单页 body 上限 = `min(用户上限, 内存预算 / 期望在途页数)`；用户显式配置的值始终是硬上限。
//!   刷新之前（冷启动）等于用户上限，和 0.81 一样。
//! - 文件描述符余量：软上限减去已打开数，按"每个在途请求平均占几个描述符"换算成还能加几个在途请求。
//!
//! 可用内存按 cgroup（v2 与 v1）和地址空间上限收紧：容器或 systemd scope 里真正的上限在 cgroup 里，
//! 只看 `/proc/meminfo` 会高估。刷新由事件驱动（全局并发控制器每个观测窗调一次 [`refresh`]）。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use pagesift_stat::Delta;
use pagesift_stat::bocpd::GaussianBocpd;
use pagesift_stat::moments::Moments;
use pagesift_stat::special::t_quantile;

// [策略] 轻度内存压力保留 3/4 CPU 线程与每页预算
const ELEVATED_NUM: usize = 3;
// [策略] 分母 4（3/4 比例与 Critical 1/4 缩放）
const QUARTER_DENOM: usize = 4;
// [策略] 快尺度 REST 窗口样本上限 64
const REST_FAST_CAP: u64 = 64;
// [推导] 慢尺度 REST 指数遗忘因子 0.98
const REST_SLOW_DECAY: f64 = 0.98;
// [策略] 其余内存占用阶跃先验危险率 0.05
const REST_BOCPD_HAZARD: f64 = 0.05;
// [策略] Critical 内存压力进入阈值：可用内存占比 < 5%
const CRIT_AVAIL_ENTER: f64 = 0.05;
// [策略] Critical 退出迟滞阈值：可用内存占比 >= 10%
const CRIT_AVAIL_EXIT: f64 = 0.10;
// [策略] High 进入阈值：可用内存占比 < 12%
const HIGH_AVAIL_ENTER: f64 = 0.12;
// [策略] High 退出迟滞阈值：可用内存占比 >= 18%
const HIGH_AVAIL_EXIT: f64 = 0.18;
// [策略] Elevated 进入阈值：可用内存占比 < 22%
const ELEV_AVAIL_ENTER: f64 = 0.22;
// [策略] Elevated 退出迟滞阈值：可用内存占比 >= 28%
const ELEV_AVAIL_EXIT: f64 = 0.28;
// [策略] Critical PSI full avg10 进入阈值 25%
const CRIT_PSI_FULL_ENTER: f64 = 25.0;
// [策略] Critical PSI full avg10 退出阈值 12%
const CRIT_PSI_FULL_EXIT: f64 = 12.0;
// [策略] High PSI full avg10 进入阈值 10%
const HIGH_PSI_FULL_ENTER: f64 = 10.0;
// [策略] High PSI full avg10 退出阈值 5%
const HIGH_PSI_FULL_EXIT: f64 = 5.0;
// [策略] High PSI some avg10 进入阈值 40%
const HIGH_PSI_SOME_ENTER: f64 = 40.0;
// [策略] High PSI some avg10 退出阈值 20%
const HIGH_PSI_SOME_EXIT: f64 = 20.0;
// [策略] Elevated PSI some avg10 进入阈值 15%
const ELEV_PSI_SOME_ENTER: f64 = 15.0;
// [策略] Elevated PSI some avg10 退出阈值 8%
const ELEV_PSI_SOME_EXIT: f64 = 8.0;
// [协议] MemoryPressure::Critical 原子编码值
const PRESSURE_CRITICAL_U8: u8 = 3;

/// 进程及外部 YOLOW 组件共享的执行资源预算。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionBudget {
    pub max_cpu_threads: usize,
    pub memory_cap_bytes: usize,
    pub gpu_vram_cap_bytes: usize,
    pub deadline_ms: Option<u64>,
}

impl Default for ExecutionBudget {
    fn default() -> Self {
        Self {
            max_cpu_threads: default_cpu_threads(),
            memory_cap_bytes: usize::MAX,
            gpu_vram_cap_bytes: default_gpu_vram_cap_bytes(),
            deadline_ms: None,
        }
    }
}

impl ExecutionBudget {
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

    pub fn deadline_from(&self, started: Instant) -> Option<Instant> {
        self.deadline_ms
            .map(|ms| started + Duration::from_millis(ms))
    }

    pub fn effective_cpu_threads(&self, pressure: MemoryPressure) -> usize {
        let base = self.max_cpu_threads.max(1);
        match pressure {
            MemoryPressure::Normal => base,
            MemoryPressure::Elevated => (base * ELEVATED_NUM / QUARTER_DENOM).max(1),
            MemoryPressure::High => (base / 2).max(1),
            MemoryPressure::Critical => 1,
        }
    }
}

/// 分级内存压力状态（带滞回防抖）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MemoryPressure {
    Normal,
    Elevated,
    High,
    Critical,
}

impl MemoryPressure {
    fn to_u8(self) -> u8 {
        match self {
            Self::Normal => 0,
            Self::Elevated => 1,
            Self::High => 2,
            Self::Critical => PRESSURE_CRITICAL_U8,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Normal,
            1 => Self::Elevated,
            2 => Self::High,
            _ => Self::Critical,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct MemoryPsi {
    pub some_avg10: f64,
    pub full_avg10: f64,
}

/// 默认可用 CPU 线程数：取 `available_parallelism()`（含 cpuset/亲和集）与 cgroup CPU 配额的较小值，至少为 1。
pub fn default_cpu_threads() -> usize {
    let avail = std::thread::available_parallelism().map_or(1, |n| n.get());
    match cgroup_cpu_quota_cores() {
        Some(quota) => avail.min(quota).max(1),
        None => avail.max(1),
    }
}

fn is_gpu_disabled_env(pagesift_gpu: Option<&str>, cuda_visible_devices: Option<&str>) -> bool {
    if pagesift_gpu.is_some_and(|v| v.trim().eq_ignore_ascii_case("off")) {
        return true;
    }
    cuda_visible_devices.is_some_and(|v| v.trim().is_empty())
}

/// 是否被环境变量显式禁用本地 GPU（`PAGESIFT_GPU=off` 或 `CUDA_VISIBLE_DEVICES=""`）。
pub fn gpu_disabled_by_env() -> bool {
    let pagesift_gpu = std::env::var("PAGESIFT_GPU").ok();
    let cuda_visible = std::env::var("CUDA_VISIBLE_DEVICES").ok();
    is_gpu_disabled_env(pagesift_gpu.as_deref(), cuda_visible.as_deref())
}

/// 默认 GPU 显存配额上限：被环境变量禁用时返回 `0`，否则返回 `usize::MAX`（不限，由下游驱动与准入约束）。
pub fn default_gpu_vram_cap_bytes() -> usize {
    if gpu_disabled_by_env() { 0 } else { usize::MAX }
}

/// 一次内存读数（字节）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemorySnapshot {
    /// 本进程可用的总内存（物理内存、cgroup 上限、地址空间上限中最小的）。
    pub total_bytes: u64,
    /// 现在还能用的内存。
    pub available_bytes: u64,
    /// 本进程 RSS。
    pub process_rss_bytes: u64,
}

struct RestTracker {
    fast: Moments,
    slow_mean: f64,
    slow_var: f64,
    slow_weight: f64,
    bocpd: GaussianBocpd,
}

impl RestTracker {
    fn new() -> Self {
        Self {
            fast: Moments::default(),
            slow_mean: 0.0,
            slow_var: 0.0,
            slow_weight: 0.0,
            bocpd: GaussianBocpd::new(REST_BOCPD_HAZARD, Delta::DEFAULT),
        }
    }

    fn push_and_headroom(&mut self, rest_bytes: f64, delta: Delta) -> f64 {
        let rest_mib = (rest_bytes / (1024.0 * 1024.0)).max(0.0);
        if self.bocpd.push(rest_mib) {
            self.fast = Moments::default();
            self.slow_weight *= 0.5;
        }
        if self.fast.count() >= REST_FAST_CAP {
            self.fast = Moments::default();
        }
        self.fast.push(rest_bytes);

        if self.slow_weight <= 0.0 {
            self.slow_mean = rest_bytes;
            self.slow_var = 0.0;
            self.slow_weight = 1.0;
        } else {
            let w = self.slow_weight * REST_SLOW_DECAY + 1.0;
            let prev_mean = self.slow_mean;
            let dx = rest_bytes - prev_mean;
            let next_mean = prev_mean + dx / w;
            let next_m2 =
                self.slow_var * self.slow_weight * REST_SLOW_DECAY + dx * (rest_bytes - next_mean);
            self.slow_weight = w;
            self.slow_mean = next_mean;
            self.slow_var = (next_m2 / w).max(0.0);
        }

        let fast_h = rest_headroom(&self.fast, rest_bytes, delta);
        let slow_h = if self.slow_weight >= 2.0 && self.slow_var.is_finite() {
            let s = self.slow_var.sqrt();
            let n = self.slow_weight.max(2.0);
            let upper = self.slow_mean
                + t_quantile(1.0 - delta.get(), n - 1.0) * s * (1.0 + 1.0 / n).sqrt();
            (upper - rest_bytes).max(0.0)
        } else {
            0.0
        };
        fast_h.max(slow_h)
    }
}

/// 系统其余部分占用的双尺度跟踪器。
static REST: Mutex<Option<RestTracker>> = Mutex::new(None);
/// 最近一次算出的内存预算；`u64::MAX` 表示还没算过或读不到。
static BUDGET: AtomicU64 = AtomicU64::new(u64::MAX);
/// 内存预算推出的 body 上限；`usize::MAX` 表示不约束（冷启动）。
static BODY_CAP: AtomicUsize = AtomicUsize::new(usize::MAX);
/// 见过的最大用户 body 上限（全局并发往上探时按它算每个在途请求最多占多少内存）。
static USER_BODY_CAP: AtomicUsize = AtomicUsize::new(0);

static ACTIVE_MAX_CPU_THREADS: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_MEMORY_CAP_BYTES: AtomicUsize = AtomicUsize::new(usize::MAX);
static ACTIVE_GPU_VRAM_CAP_BYTES: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_GPU_VRAM_EXPLICIT: AtomicBool = AtomicBool::new(false);
static ACTIVE_DEADLINE_MS: AtomicU64 = AtomicU64::new(u64::MAX);
static CURRENT_PRESSURE: AtomicU8 = AtomicU8::new(0);

static PRESSURE_HOOKS: Mutex<Vec<fn(MemoryPressure)>> = Mutex::new(Vec::new());
#[cfg(not(target_os = "macos"))]
static CGROUP_MEM_PATHS: OnceLock<Vec<(PathBuf, PathBuf)>> = OnceLock::new();
static CGROUP_CPU_V2_PATHS: OnceLock<Vec<PathBuf>> = OnceLock::new();
static CGROUP_CPU_V1_PATHS: OnceLock<Vec<(PathBuf, PathBuf)>> = OnceLock::new();
static LIMITS_CACHE: OnceLock<(Option<u64>, Option<usize>)> = OnceLock::new();
static PSI_AVAILABLE: OnceLock<bool> = OnceLock::new();
#[cfg(target_os = "macos")]
static MACH_HOST_PORT: OnceLock<libc::mach_port_t> = OnceLock::new();

/// 设置进程级全局执行预算（写入原子状态并立即夹紧既有内存预算缓存）。
pub fn set_execution_budget(budget: ExecutionBudget) {
    ACTIVE_MAX_CPU_THREADS.store(budget.max_cpu_threads.max(1), Ordering::Release);
    ACTIVE_MEMORY_CAP_BYTES.store(budget.memory_cap_bytes, Ordering::Release);
    ACTIVE_GPU_VRAM_CAP_BYTES.store(budget.gpu_vram_cap_bytes, Ordering::Release);
    ACTIVE_GPU_VRAM_EXPLICIT.store(true, Ordering::Release);
    ACTIVE_DEADLINE_MS.store(budget.deadline_ms.unwrap_or(u64::MAX), Ordering::Release);
    if budget.memory_cap_bytes != usize::MAX {
        let cap64 = budget.memory_cap_bytes as u64;
        let mut cur = BUDGET.load(Ordering::Acquire);
        while cur != u64::MAX && cur > cap64 {
            match BUDGET.compare_exchange_weak(cur, cap64, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => break,
                Err(obs) => cur = obs,
            }
        }
    }
}

/// 清除进程级执行预算覆盖，恢复系统探测默认行为。
pub fn clear_execution_budget() {
    ACTIVE_MAX_CPU_THREADS.store(0, Ordering::Release);
    ACTIVE_MEMORY_CAP_BYTES.store(usize::MAX, Ordering::Release);
    ACTIVE_GPU_VRAM_CAP_BYTES.store(0, Ordering::Release);
    ACTIVE_GPU_VRAM_EXPLICIT.store(false, Ordering::Release);
    ACTIVE_DEADLINE_MS.store(u64::MAX, Ordering::Release);
    BUDGET.store(u64::MAX, Ordering::Release);
    BODY_CAP.store(usize::MAX, Ordering::Release);
    CURRENT_PRESSURE.store(MemoryPressure::Normal.to_u8(), Ordering::Release);
}

/// 当前是否通过 [`set_execution_budget`] 显式覆盖了全局执行预算。
pub fn has_explicit_budget() -> bool {
    ACTIVE_GPU_VRAM_EXPLICIT.load(Ordering::Acquire)
}

/// 无锁读取当前生效的全局执行预算。
pub fn active_budget() -> ExecutionBudget {
    let raw_threads = ACTIVE_MAX_CPU_THREADS.load(Ordering::Acquire);
    let max_cpu_threads = if raw_threads == 0 {
        default_cpu_threads()
    } else {
        raw_threads
    };
    let memory_cap_bytes = ACTIVE_MEMORY_CAP_BYTES.load(Ordering::Acquire);
    let gpu_vram_cap_bytes = if ACTIVE_GPU_VRAM_EXPLICIT.load(Ordering::Acquire) {
        ACTIVE_GPU_VRAM_CAP_BYTES.load(Ordering::Acquire)
    } else {
        default_gpu_vram_cap_bytes()
    };
    let raw_deadline = ACTIVE_DEADLINE_MS.load(Ordering::Acquire);
    ExecutionBudget {
        max_cpu_threads,
        memory_cap_bytes,
        gpu_vram_cap_bytes,
        deadline_ms: (raw_deadline != u64::MAX).then_some(raw_deadline),
    }
}

/// 读取当前滞回内存压力等级。
pub fn memory_pressure() -> MemoryPressure {
    MemoryPressure::from_u8(CURRENT_PRESSURE.load(Ordering::Acquire))
}

/// 协同当前执行预算与内存压力等级，裁剪实际可用的 CPU 并行线程数。
pub fn effective_cpu_threads(requested: usize) -> usize {
    requested
        .max(1)
        .min(active_budget().effective_cpu_threads(memory_pressure()))
}

/// 注册内存压力进入 `High` / `Critical` 时的回调钩子（例如上层 `trim_memory()`）。
pub fn register_pressure_hook(hook: fn(MemoryPressure)) {
    let mut hooks = PRESSURE_HOOKS.lock().unwrap_or_else(|e| e.into_inner());
    if !hooks.iter().any(|&h| std::ptr::fn_addr_eq(h, hook)) {
        hooks.push(hook);
    }
}

fn cached_limits() -> (Option<u64>, Option<usize>) {
    *LIMITS_CACHE.get_or_init(|| {
        let Ok(limits) = fs::read_to_string("/proc/self/limits") else {
            return (None, None);
        };
        let as_limit = parse_limit(&limits, "Max address space");
        let fd_limit = parse_limit(&limits, "Max open files").map(|v| v as usize);
        (as_limit, fd_limit)
    })
}

fn read_memory_psi() -> Option<MemoryPsi> {
    if !*PSI_AVAILABLE.get_or_init(|| Path::new("/proc/pressure/memory").exists()) {
        return None;
    }
    let text = fs::read_to_string("/proc/pressure/memory").ok()?;
    let mut psi = MemoryPsi::default();
    for line in text.lines() {
        let target = line
            .strip_prefix("some ")
            .map(|rest| (&mut psi.some_avg10, rest))
            .or_else(|| {
                line.strip_prefix("full ")
                    .map(|rest| (&mut psi.full_avg10, rest))
            });
        if let Some((slot, rest)) = target {
            for field in rest.split_whitespace() {
                if let Some(v) = field.strip_prefix("avg10=")
                    && let Ok(parsed) = v.parse::<f64>()
                    && parsed.is_finite()
                {
                    *slot = parsed;
                }
            }
        }
    }
    Some(psi)
}

pub(crate) fn update_pressure(
    prev: MemoryPressure,
    avail_ratio: f64,
    budget: u64,
    psi: Option<MemoryPsi>,
) -> MemoryPressure {
    let some = psi.map_or(0.0, |p| p.some_avg10);
    let full = psi.map_or(0.0, |p| p.full_avg10);

    let raw_target = if avail_ratio < CRIT_AVAIL_ENTER || full >= CRIT_PSI_FULL_ENTER || budget == 0
    {
        MemoryPressure::Critical
    } else if avail_ratio < HIGH_AVAIL_ENTER
        || full >= HIGH_PSI_FULL_ENTER
        || some >= HIGH_PSI_SOME_ENTER
    {
        MemoryPressure::High
    } else if avail_ratio < ELEV_AVAIL_ENTER || some >= ELEV_PSI_SOME_ENTER {
        MemoryPressure::Elevated
    } else {
        MemoryPressure::Normal
    };

    if raw_target >= prev {
        return raw_target;
    }

    match prev {
        MemoryPressure::Critical => {
            if !(avail_ratio >= CRIT_AVAIL_EXIT && full < CRIT_PSI_FULL_EXIT && budget > 0) {
                MemoryPressure::Critical
            } else if !(avail_ratio >= HIGH_AVAIL_EXIT
                && full < HIGH_PSI_FULL_EXIT
                && some < HIGH_PSI_SOME_EXIT)
            {
                MemoryPressure::High
            } else if !(avail_ratio >= ELEV_AVAIL_EXIT && some < ELEV_PSI_SOME_EXIT) {
                MemoryPressure::Elevated
            } else {
                MemoryPressure::Normal
            }
        }
        MemoryPressure::High => {
            if !(avail_ratio >= HIGH_AVAIL_EXIT
                && full < HIGH_PSI_FULL_EXIT
                && some < HIGH_PSI_SOME_EXIT)
            {
                MemoryPressure::High
            } else if !(avail_ratio >= ELEV_AVAIL_EXIT && some < ELEV_PSI_SOME_EXIT) {
                MemoryPressure::Elevated
            } else {
                MemoryPressure::Normal
            }
        }
        MemoryPressure::Elevated => {
            if !(avail_ratio >= ELEV_AVAIL_EXIT && some < ELEV_PSI_SOME_EXIT) {
                MemoryPressure::Elevated
            } else {
                MemoryPressure::Normal
            }
        }
        MemoryPressure::Normal => MemoryPressure::Normal,
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn macos_host_port() -> libc::mach_port_t {
    *MACH_HOST_PORT.get_or_init(|| {
        // SAFETY: `mach_host_self()` 无参数且返回当前宿主 Mach 端口发送权；
        // 用 `OnceLock` 进程级缓存一次，避免每次采样泄漏 Mach 端口引用计数。
        #[allow(deprecated)]
        unsafe {
            libc::mach_host_self()
        }
    })
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn read_os_memory() -> Option<(u64, u64)> {
    use std::mem::{MaybeUninit, size_of};
    use std::ptr;

    let mut mib = [libc::CTL_HW, libc::HW_MEMSIZE];
    let mut total: u64 = 0;
    let mut len = size_of::<u64>();
    // SAFETY: `mib` 为长度 2 的有效数组，`total` 为有效可写 `u64`（长度 `len = size_of::<u64>()`），
    // `newp = null` 且 `newlen = 0` 表示只读查询 `CTL_HW/HW_MEMSIZE`。
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            ptr::from_mut(&mut total).cast::<libc::c_void>(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len != size_of::<u64>() || total == 0 {
        return None;
    }

    // SAFETY: `sysconf(_SC_PAGESIZE)` 为无副作用的 POSIX 只读系统查询。
    let raw_page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_size = u64::try_from(raw_page).ok().filter(|&p| p > 0)?;

    let mut vm = MaybeUninit::<libc::vm_statistics64>::zeroed();
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: `vm` 已零初始化，缓冲区容量精确等于 `HOST_VM_INFO64_COUNT` 个 `integer_t`；
    // `macos_host_port()` 返回有效宿主 Mach 端口，仅在 `KERN_SUCCESS` 后读取。
    let kr = unsafe {
        libc::host_statistics64(
            macos_host_port(),
            libc::HOST_VM_INFO64,
            vm.as_mut_ptr().cast::<libc::integer_t>(),
            &mut count,
        )
    };
    if kr != libc::KERN_SUCCESS {
        return None;
    }
    // SAFETY: `vm` 先经 `zeroed()` 初始化，且 `host_statistics64` 返回 `KERN_SUCCESS`。
    let vm = unsafe { vm.assume_init() };
    // [协议] XNU `vm_statistics64.free_count` 已包含 `speculative_count`，与 `inactive_count` 之和为可用/可回收页
    let avail_pages = u64::from(vm.free_count).saturating_add(u64::from(vm.inactive_count));
    let available = avail_pages.saturating_mul(page_size).min(total);
    Some((total, available))
}

#[cfg(not(target_os = "macos"))]
fn read_os_memory() -> Option<(u64, u64)> {
    let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
    let mut total = None;
    let mut available = None;
    for line in meminfo.lines() {
        if let Some(v) = line.strip_prefix("MemTotal:") {
            total = parse_kb(v).map(|kb| kb * 1024);
        } else if let Some(v) = line.strip_prefix("MemAvailable:") {
            available = parse_kb(v).map(|kb| kb * 1024);
        }
    }
    let (mut total, mut available) = (total?, available?);
    let (cgroup_limit, cgroup_current) = read_cgroup_memory();
    let (address_space, _) = cached_limits();
    let limit = match (cgroup_limit, address_space) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    if let Some(limit) = limit {
        total = total.min(limit);
        available = match cgroup_current {
            Some(current) => available.min(limit.saturating_sub(current)),
            None => available.min(limit),
        };
    }
    Some((total, available))
}

/// 读当前内存状况（Linux 读 `/proc/meminfo` 与 cgroup，macOS 读 `sysctl` 与 Mach VM 统计）；读不到时为 `None`。
pub fn read_memory() -> Option<MemorySnapshot> {
    let (mut total, mut available) = read_os_memory()?;
    let rss = process_rss().unwrap_or(0);
    let cap = ACTIVE_MEMORY_CAP_BYTES.load(Ordering::Acquire);
    if cap != usize::MAX {
        let cap64 = cap as u64;
        total = total.min(cap64);
        available = available.min(cap64.saturating_sub(rss));
    }
    Some(MemorySnapshot {
        total_bytes: total,
        available_bytes: available,
        process_rss_bytes: rss,
    })
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn read_os_process_rss() -> Option<u64> {
    use std::mem::{MaybeUninit, size_of};

    let pid = i32::try_from(std::process::id()).ok()?;
    let mut info = MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let buf_size = size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: `info` 指向零初始化的 `proc_taskinfo` 缓冲区，字节容量精确等于 `buf_size`；
    // 仅当返回值等于 `buf_size` 时读取已完整填充的 `pti_resident_size`。
    let ret = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast::<libc::c_void>(),
            buf_size,
        )
    };
    if ret == buf_size {
        // SAFETY: `proc_pidinfo` 返回写入长度等于 `size_of::<proc_taskinfo>()`，结构体已完整初始化。
        let info = unsafe { info.assume_init() };
        return Some(info.pti_resident_size);
    }

    let mut usage = MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `usage` 指向零初始化的 `rusage` 缓冲区，`RUSAGE_SELF` 查询本进程资源统计。
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } == 0 {
        // SAFETY: `getrusage` 返回 0，结构体已由内核填充；macOS 上 `ru_maxrss` 单位为字节。
        let usage = unsafe { usage.assume_init() };
        return u64::try_from(usage.ru_maxrss).ok();
    }
    None
}

#[cfg(not(target_os = "macos"))]
fn read_os_process_rss() -> Option<u64> {
    let statm = fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    // [协议] statm 以页为单位；x86-64 与 aarch64 Linux 的基本页是 4 KiB
    Some(pages * 4096)
}

/// 本进程 RSS（Linux 读 `/proc/self/statm` 第二列 × 页大小；macOS 读 `proc_pidinfo`/`getrusage`）。
pub fn process_rss() -> Option<u64> {
    read_os_process_rss()
}

/// 用一次新读数刷新内存预算、压力等级和 body 上限；`expected_inflight` 是期望的在途页数（全局并发目标）。
/// 返回新的内存预算（字节）。
pub fn refresh(expected_inflight: usize) -> Option<u64> {
    let m = read_memory()?;
    let rest = m
        .total_bytes
        .saturating_sub(m.available_bytes)
        .saturating_sub(m.process_rss_bytes) as f64;
    let headroom = {
        let mut tracker = REST.lock().unwrap_or_else(|e| e.into_inner());
        let tracker = tracker.get_or_insert_with(RestTracker::new);
        tracker.push_and_headroom(rest, Delta::DEFAULT)
    };
    let budget = (m.available_bytes as f64 - headroom).max(0.0) as u64;
    let prev_budget = BUDGET.swap(budget, Ordering::AcqRel);

    let avail_ratio = if m.total_bytes > 0 {
        (m.available_bytes as f64 / m.total_bytes as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let next_pressure =
        apply_pressure_and_hooks(prev_budget, budget, avail_ratio, read_memory_psi());

    let raw_per_page = budget / expected_inflight.max(1) as u64;
    let scaled_per_page = match next_pressure {
        MemoryPressure::Normal => raw_per_page,
        MemoryPressure::Elevated => (raw_per_page * ELEVATED_NUM as u64) / QUARTER_DENOM as u64,
        MemoryPressure::High => raw_per_page / 2,
        MemoryPressure::Critical => raw_per_page / QUARTER_DENOM as u64,
    };
    // [策略] 极端内存压力或瞬时预算归零时保留 64 KiB 正文读取底线，避免 body_cap 退化为 0 导致 HTTP 静默空包
    const MIN_BODY_CAP_BYTES: usize = 64 * 1024;
    BODY_CAP.store(
        usize::try_from(scaled_per_page)
            .unwrap_or(usize::MAX)
            .max(MIN_BODY_CAP_BYTES),
        Ordering::Release,
    );
    Some(budget)
}

pub(crate) fn apply_pressure_and_hooks(
    prev_budget: u64,
    budget: u64,
    avail_ratio: f64,
    psi: Option<MemoryPsi>,
) -> MemoryPressure {
    let prev_pressure = MemoryPressure::from_u8(CURRENT_PRESSURE.load(Ordering::Acquire));
    let next_pressure = update_pressure(prev_pressure, avail_ratio, budget, psi);
    CURRENT_PRESSURE.store(next_pressure.to_u8(), Ordering::Release);

    if next_pressure >= MemoryPressure::High
        && (next_pressure > prev_pressure
            || (next_pressure == MemoryPressure::Critical
                && prev_budget != u64::MAX
                && budget < prev_budget))
    {
        let hooks = {
            let guard = PRESSURE_HOOKS.lock().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        for hook in hooks {
            hook(next_pressure);
        }
    }
    next_pressure
}

/// 系统其余部分下一次读数的 `1−δ` 预测上界比当前值高出多少（字节，≥ 0）。
fn rest_headroom(samples: &Moments, now: f64, delta: Delta) -> f64 {
    let n = samples.count();
    let s = samples.std_dev();
    if n < 2 || !s.is_finite() {
        return 0.0;
    }
    let nf = n as f64;
    let upper =
        samples.mean() + t_quantile(1.0 - delta.get(), nf - 1.0) * s * (1.0 + 1.0 / nf).sqrt();
    (upper - now).max(0.0)
}

/// 最近一次算出的内存预算（字节）；还没算过或读不到时为 `None`。
pub fn budget() -> Option<u64> {
    match BUDGET.load(Ordering::Acquire) {
        u64::MAX => None,
        b => Some(b),
    }
}

/// 单页 body 上限：`min(user, 内存预算 / 期望在途页数)`。
pub fn body_cap(user: usize) -> usize {
    USER_BODY_CAP.fetch_max(user, Ordering::Relaxed);
    user.min(BODY_CAP.load(Ordering::Acquire))
}

/// 按内存预算，全局在途数最多还能加几个：每个在途请求按最大用户 body 上限算。没有读数时不约束。
pub fn memory_room(current_inflight: f64) -> f64 {
    let Some(budget) = budget() else {
        return f64::INFINITY;
    };
    let per = USER_BODY_CAP.load(Ordering::Relaxed);
    if per == 0 {
        return f64::INFINITY;
    }
    (budget as f64 / per as f64 - current_inflight).max(0.0)
}

/// 打开文件数的软上限（`RLIMIT_NOFILE`）。
pub fn fd_soft_limit() -> Option<usize> {
    cached_limits().1
}

/// 本进程已打开的文件描述符数。
pub fn open_fds() -> Option<usize> {
    fs::read_dir("/proc/self/fd").ok().map(|d| d.count())
}

/// 按文件描述符余量，全局在途数最多还能加几个：`(软上限 − 已打开) / 每个在途请求平均占的描述符数`，
/// 后者 = 已打开 / 在途数（含空闲连接池、日志、浏览器管道等摊到每个请求上的份额）。读不到时不约束。
pub fn fd_room(inflight: f64) -> f64 {
    let (Some(limit), Some(open)) = (fd_soft_limit(), open_fds()) else {
        return f64::INFINITY;
    };
    let per = (open as f64 / inflight.max(1.0)).max(1.0);
    (limit.saturating_sub(open) as f64 / per).max(0.0)
}

#[cfg(not(target_os = "macos"))]
fn parse_kb(s: &str) -> Option<u64> {
    s.split_whitespace().next()?.parse().ok()
}

/// `/proc/self/limits` 里某一行的软上限；`unlimited` 为 `None`。
fn parse_limit(limits: &str, name: &str) -> Option<u64> {
    let line = limits.lines().find(|l| l.starts_with(name))?;
    let rest = line[name.len()..].split_whitespace().next()?;
    rest.parse::<u64>().ok().filter(|v| *v > 0)
}

#[cfg(any(not(target_os = "macos"), test))]
fn parse_cgroup_limit(value: &str) -> Option<u64> {
    let value = value.trim();
    if value == "max" {
        None
    } else {
        value.parse::<u64>().ok().filter(|limit| *limit > 0)
    }
}

/// 仅在首次调用时扫描并过滤存在的 cgroup 内存上限/用量路径对，避免高频 procfs 系统调用。
#[cfg(not(target_os = "macos"))]
fn cached_cgroup_memory_paths() -> &'static [(PathBuf, PathBuf)] {
    CGROUP_MEM_PATHS.get_or_init(|| {
        let mut candidates = Vec::new();
        if let Ok(cgroup) = fs::read_to_string("/proc/self/cgroup") {
            for line in cgroup.lines() {
                let Some(path) = line.strip_prefix("0::") else {
                    continue;
                };
                let path = path.trim();
                let base = if path == "/" {
                    "/sys/fs/cgroup".to_string()
                } else {
                    format!("/sys/fs/cgroup{path}")
                };
                candidates.push((
                    PathBuf::from(format!("{base}/memory.max")),
                    PathBuf::from(format!("{base}/memory.current")),
                ));
            }
            for line in cgroup.lines() {
                // [协议] /proc/self/cgroup 每行 "层级号:控制器:路径"（cgroups(7)）
                let mut parts = line.splitn(3, ':');
                let _id = parts.next();
                let controllers = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("").trim();
                if !controllers.split(',').any(|c| c == "memory") {
                    continue;
                }
                let base = format!("/sys/fs/cgroup/memory{path}");
                candidates.push((
                    PathBuf::from(format!("{base}/memory.limit_in_bytes")),
                    PathBuf::from(format!("{base}/memory.usage_in_bytes")),
                ));
            }
        }
        candidates.push((
            PathBuf::from("/sys/fs/cgroup/memory.max"),
            PathBuf::from("/sys/fs/cgroup/memory.current"),
        ));
        candidates.push((
            PathBuf::from("/sys/fs/cgroup/memory/memory.limit_in_bytes"),
            PathBuf::from("/sys/fs/cgroup/memory/memory.usage_in_bytes"),
        ));
        candidates.retain(|(lim, cur)| lim.exists() || cur.exists());
        candidates
    })
}

/// 各候选里最紧的有限上限，和对应的当前用量。
#[cfg(not(target_os = "macos"))]
fn read_cgroup_memory() -> (Option<u64>, Option<u64>) {
    let mut best: Option<(u64, Option<u64>)> = None;
    for (limit_path, current_path) in cached_cgroup_memory_paths() {
        let limit = fs::read_to_string(limit_path)
            .ok()
            .and_then(|v| parse_cgroup_limit(&v));
        let current = fs::read_to_string(current_path)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok());
        match limit {
            Some(limit) if best.as_ref().is_none_or(|(b, _)| limit < *b) => {
                best = Some((limit, current));
            }
            None if best.is_none() && current.is_some() => best = Some((u64::MAX, current)),
            _ => {}
        }
    }
    match best {
        Some((u64::MAX, current)) => (None, current),
        Some((limit, current)) => (Some(limit), current),
        None => (None, None),
    }
}

fn push_unique<T: PartialEq>(list: &mut Vec<T>, item: T) {
    if !list.contains(&item) {
        list.push(item);
    }
}

struct CgroupCpuMounts {
    v2: Vec<(String, PathBuf)>,
    v1_cpu: Vec<(String, PathBuf)>,
}

fn parse_mountinfo_cgroup_mounts(mountinfo: &str) -> CgroupCpuMounts {
    let mut v2 = Vec::new();
    let mut v1_cpu = Vec::new();
    for line in mountinfo.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let mut lf = left.split_whitespace();
        let (Some(_id), Some(_parent), Some(_dev), Some(fs_root), Some(mount_point)) =
            (lf.next(), lf.next(), lf.next(), lf.next(), lf.next())
        else {
            continue;
        };
        let mut rf = right.split_whitespace();
        let Some(fstype) = rf.next() else {
            continue;
        };
        let _source = rf.next();
        let super_opts = rf.next().unwrap_or("");
        if fstype == "cgroup2" {
            push_unique(&mut v2, (fs_root.to_string(), PathBuf::from(mount_point)));
        } else if fstype == "cgroup" && super_opts.split(',').any(|opt| opt == "cpu") {
            push_unique(
                &mut v1_cpu,
                (fs_root.to_string(), PathBuf::from(mount_point)),
            );
        }
    }
    CgroupCpuMounts { v2, v1_cpu }
}

fn cgroup_ancestor_dirs(mount_point: &Path, fs_root: &str, cgroup_path: &str) -> Vec<PathBuf> {
    let rel = if fs_root == "/" || cgroup_path == "/" {
        cgroup_path.trim_start_matches('/')
    } else if cgroup_path == fs_root {
        ""
    } else if let Some(rest) = cgroup_path.strip_prefix(fs_root)
        && rest.starts_with('/')
    {
        rest.trim_start_matches('/')
    } else {
        cgroup_path.trim_start_matches('/')
    };
    let leaf = if rel.is_empty() {
        mount_point.to_path_buf()
    } else {
        mount_point.join(rel)
    };
    let mut dirs = Vec::new();
    let mut cur = leaf.as_path();
    while cur.starts_with(mount_point) {
        dirs.push(cur.to_path_buf());
        if cur == mount_point {
            break;
        }
        let Some(parent) = cur.parent() else { break };
        cur = parent;
    }
    dirs
}

fn cgroup_cpu_mounts() -> CgroupCpuMounts {
    let mut mounts = fs::read_to_string("/proc/self/mountinfo")
        .ok()
        .map(|s| parse_mountinfo_cgroup_mounts(&s))
        .unwrap_or(CgroupCpuMounts {
            v2: Vec::new(),
            v1_cpu: Vec::new(),
        });
    if mounts.v2.is_empty() {
        mounts
            .v2
            .push(("/".to_string(), PathBuf::from("/sys/fs/cgroup")));
    }
    if mounts.v1_cpu.is_empty() {
        mounts
            .v1_cpu
            .push(("/".to_string(), PathBuf::from("/sys/fs/cgroup/cpu")));
        mounts
            .v1_cpu
            .push(("/".to_string(), PathBuf::from("/sys/fs/cgroup/cpu,cpuacct")));
    }
    mounts
}

fn cached_cgroup_cpu_v2_paths() -> &'static [PathBuf] {
    CGROUP_CPU_V2_PATHS.get_or_init(|| {
        let mounts = cgroup_cpu_mounts();
        let mut candidates = Vec::new();
        if let Ok(cgroup) = fs::read_to_string("/proc/self/cgroup") {
            for path in cgroup
                .lines()
                .filter_map(|l| l.strip_prefix("0::"))
                .map(str::trim)
            {
                for (fs_root, mount_point) in &mounts.v2 {
                    for dir in cgroup_ancestor_dirs(mount_point, fs_root, path) {
                        push_unique(&mut candidates, dir.join("cpu.max"));
                    }
                }
            }
        }
        for (_, mount_point) in &mounts.v2 {
            push_unique(&mut candidates, mount_point.join("cpu.max"));
        }
        push_unique(&mut candidates, PathBuf::from("/sys/fs/cgroup/cpu.max"));
        candidates.retain(|p| p.exists());
        candidates
    })
}

fn cached_cgroup_cpu_v1_paths() -> &'static [(PathBuf, PathBuf)] {
    CGROUP_CPU_V1_PATHS.get_or_init(|| {
        let mounts = cgroup_cpu_mounts();
        let mut candidates = Vec::new();
        let push_dir = |out: &mut Vec<(PathBuf, PathBuf)>, dir: &Path| {
            push_unique(
                out,
                (dir.join("cpu.cfs_quota_us"), dir.join("cpu.cfs_period_us")),
            );
        };
        if let Ok(cgroup) = fs::read_to_string("/proc/self/cgroup") {
            for line in cgroup.lines() {
                // [协议] /proc/self/cgroup 每行 "层级号:控制器:路径"（cgroups(7)）
                let mut parts = line.splitn(3, ':');
                let _id = parts.next();
                let controllers = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("").trim();
                if controllers.split(',').any(|c| c == "cpu") {
                    for (fs_root, mount_point) in &mounts.v1_cpu {
                        for dir in cgroup_ancestor_dirs(mount_point, fs_root, path) {
                            push_dir(&mut candidates, &dir);
                        }
                    }
                }
            }
        }
        for (_, mount_point) in &mounts.v1_cpu {
            push_dir(&mut candidates, mount_point);
        }
        push_dir(&mut candidates, Path::new("/sys/fs/cgroup/cpu"));
        push_dir(&mut candidates, Path::new("/sys/fs/cgroup/cpu,cpuacct"));
        candidates.retain(|(q, p)| q.exists() && p.exists());
        candidates
    })
}

pub(crate) fn parse_cpu_max_ratio(value: &str) -> Option<f64> {
    let mut parts = value.split_whitespace();
    let quota_raw = parts.next()?;
    if quota_raw == "max" {
        return None;
    }
    let quota: u64 = quota_raw.parse().ok().filter(|&q| q > 0)?;
    let period: u64 = parts.next()?.parse().ok().filter(|&p| p > 0)?;
    let ratio = quota as f64 / period as f64;
    ratio.is_finite().then_some(ratio)
}

pub(crate) fn parse_cfs_quota_ratio(quota: &str, period: &str) -> Option<f64> {
    let quota: i64 = quota.trim().parse().ok().filter(|&q| q > 0)?;
    let period: u64 = period.trim().parse().ok().filter(|&p| p > 0)?;
    let ratio = quota as f64 / period as f64;
    ratio.is_finite().then_some(ratio)
}

fn update_min_ratio(tightest: &mut Option<f64>, next: Option<f64>) {
    if let Some(r) = next
        && r.is_finite()
        && r > 0.0
    {
        *tightest = Some(tightest.map_or(r, |cur| cur.min(r)));
    }
}

#[cfg(test)]
fn quota_cores_from_readings<'a>(
    v2_values: impl IntoIterator<Item = &'a str>,
    v1_pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Option<usize> {
    let mut tightest = None;
    for v in v2_values {
        update_min_ratio(&mut tightest, parse_cpu_max_ratio(v));
    }
    for (q, p) in v1_pairs {
        update_min_ratio(&mut tightest, parse_cfs_quota_ratio(q, p));
    }
    tightest.map(|r| (r.ceil() as usize).max(1))
}

/// 读取当前进程在 cgroup（v2 `cpu.max` 与 v1 `cpu.cfs_quota_us`）祖先层级中最紧的 CPU 配额核数。
/// 无有限配额或非 Linux 环境返回 `None`。
pub fn cgroup_cpu_quota_cores() -> Option<usize> {
    let mut tightest = None;
    for path in cached_cgroup_cpu_v2_paths() {
        if let Ok(content) = fs::read_to_string(path) {
            update_min_ratio(&mut tightest, parse_cpu_max_ratio(&content));
        }
    }
    for (quota_path, period_path) in cached_cgroup_cpu_v1_paths() {
        if let (Ok(q), Ok(p)) = (
            fs::read_to_string(quota_path),
            fs::read_to_string(period_path),
        ) {
            update_min_ratio(&mut tightest, parse_cfs_quota_ratio(&q, &p));
        }
    }
    tightest.map(|r| (r.ceil() as usize).max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_limits() {
        let limits = "Limit                     Soft Limit           Hard Limit           Units\n\
                      Max open files            1024                 524288               files\n\
                      Max address space         unlimited            unlimited            bytes\n";
        assert_eq!(parse_limit(limits, "Max open files"), Some(1024));
        assert_eq!(parse_limit(limits, "Max address space"), None);
        assert_eq!(parse_cgroup_limit("max\n"), None);
        assert_eq!(parse_cgroup_limit("1073741824\n"), Some(1 << 30));
    }

    #[test]
    fn parses_cgroup_cpu_quotas_and_takes_tightest_ancestor() {
        assert_eq!(parse_cpu_max_ratio("max 100000\n"), None);
        assert_eq!(parse_cpu_max_ratio("200000 100000\n"), Some(2.0));
        assert_eq!(parse_cpu_max_ratio("150000 100000"), Some(1.5));
        assert_eq!(parse_cpu_max_ratio("100000 0"), None);
        assert_eq!(parse_cpu_max_ratio("0 100000"), None);
        assert_eq!(parse_cfs_quota_ratio("-1\n", "100000\n"), None);
        assert_eq!(parse_cfs_quota_ratio("200000\n", "100000\n"), Some(2.0));
        assert_eq!(parse_cfs_quota_ratio("50000", "100000"), Some(0.5));
        assert_eq!(parse_cfs_quota_ratio("200000", "0"), None);

        // 叶子为 max，父层级受限 200% -> 取最紧祖先配额 Some(2)
        assert_eq!(
            quota_cores_from_readings(["max 100000", "200000 100000", "400000 100000"], []),
            Some(2)
        );
        // 150% 配额向上取整到 2 核；50% 配额至少 1 核
        assert_eq!(quota_cores_from_readings(["150000 100000"], []), Some(2));
        assert_eq!(quota_cores_from_readings(["50000 100000"], []), Some(1));
        assert_eq!(
            quota_cores_from_readings(["max 100000"], [("300000", "100000"), ("-1", "100000")]),
            Some(3)
        );
        assert_eq!(
            quota_cores_from_readings(["max 100000"], [("-1", "100000")]),
            None
        );

        let mountinfo = "48 46 0:30 / /sys/fs/cgroup rw,nosuid - cgroup2 cgroup2 rw\n\
                         49 46 0:31 / /sys/fs/cgroup/cpu,cpuacct rw - cgroup cgroup rw,cpu,cpuacct\n";
        let mounts = parse_mountinfo_cgroup_mounts(mountinfo);
        assert_eq!(
            mounts.v2,
            vec![("/".to_string(), PathBuf::from("/sys/fs/cgroup"))]
        );
        assert_eq!(
            mounts.v1_cpu,
            vec![("/".to_string(), PathBuf::from("/sys/fs/cgroup/cpu,cpuacct"))]
        );
        assert_eq!(
            cgroup_ancestor_dirs(
                Path::new("/sys/fs/cgroup"),
                "/",
                "/user.slice/app.slice/run.scope"
            ),
            vec![
                PathBuf::from("/sys/fs/cgroup/user.slice/app.slice/run.scope"),
                PathBuf::from("/sys/fs/cgroup/user.slice/app.slice"),
                PathBuf::from("/sys/fs/cgroup/user.slice"),
                PathBuf::from("/sys/fs/cgroup"),
            ]
        );
        assert!(default_cpu_threads() >= 1);
    }

    #[test]
    fn headroom_is_the_prediction_bound_above_now() {
        let mut m = Moments::default();
        assert_eq!(
            rest_headroom(&m, 5.0, Delta::DEFAULT),
            0.0,
            "一份样本：不留余量"
        );
        for x in [100.0, 110.0, 90.0, 105.0, 95.0] {
            m.push(x);
        }
        // μ=100、s≈7.9、n=5：t(0.95,4)=2.132，上界 ≈ 100 + 2.132·7.9·1.095 ≈ 118.5
        let h = rest_headroom(&m, 100.0, Delta::DEFAULT);
        assert!((h - 18.5).abs() < 0.5, "{h}");
        assert_eq!(rest_headroom(&m, 200.0, Delta::DEFAULT), 0.0);
    }

    #[test]
    fn gpu_env_gating_and_default_budget_semantics() {
        assert!(!is_gpu_disabled_env(None, None));
        assert!(!is_gpu_disabled_env(Some("auto"), Some("0")));
        assert!(!is_gpu_disabled_env(Some("cuda:0"), Some("0,1")));
        assert!(is_gpu_disabled_env(Some("off"), None));
        assert!(is_gpu_disabled_env(Some(" OFF "), Some("0")));
        assert!(is_gpu_disabled_env(None, Some("")));
        assert!(is_gpu_disabled_env(Some("auto"), Some("   ")));

        let cpu = ExecutionBudget::cpu_only(2, 1 << 20, None);
        assert_eq!(cpu.gpu_vram_cap_bytes, 0);
        assert_eq!(
            ExecutionBudget::default().gpu_vram_cap_bytes,
            default_gpu_vram_cap_bytes()
        );
    }

    #[test]
    fn body_cap_never_exceeds_the_user_cap_and_starts_at_it() {
        // 冷启动（没刷新过）：等于用户上限
        if budget().is_none() {
            assert_eq!(body_cap(15 << 20), 15 << 20);
        }
        refresh(64);
        let cap = body_cap(15 << 20);
        assert!((64 * 1024..=15 << 20).contains(&cap));
        assert!(memory_room(0.0) >= 0.0 && fd_room(1.0) >= 0.0);
    }
}
