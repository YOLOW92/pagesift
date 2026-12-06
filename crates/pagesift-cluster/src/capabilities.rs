//! 异构节点硬件能力画像与任务资源需求匹配（`SPEC-R3-02`）。
//!
//! - [`NodeCapabilities`]：在工人握手帧 `Msg::Hello { profile, .. }` 中以 `PSNC\x01` 二进制前缀传输；
//! - [`TaskResourceNeed`]：随 [`Task`](crate::Task) 在账本与调度器内传输；
//! - [`admits`] 与 [`score_worker`]：执行 `< 1 GiB` 边缘节点防 OOM 保护、GPU/VRAM/浏览器硬门禁与加权自适应评分。

use std::fs;
use std::ops::BitOr;
use std::path::Path;

use pagesift_stat::{DecodeError, Reader, Writer};

use crate::codec::Codec;

/// [协议] 节点硬件画像二进制魔数（PageSift Node Capabilities）。
const PROFILE_MAGIC: &[u8; 4] = b"PSNC";
/// [协议] 节点硬件画像编码格式版本。
const PROFILE_VERSION: u8 = 1;

/// [策略] `< 1 GiB` 低内存边缘节点阈值（MiB）：禁止调度重计算、GPU OCR、浏览器渲染。
const EDGE_LOW_RAM_MB: u64 = 1024;
/// [策略] 单任务最小内存不得超过节点可用内存的 70%（分子 7 / 分母 10）。
const RAM_HEADROOM_NUM: u64 = 7;
/// [策略] 单任务最小内存可用余量比例分母（7/10）。
const RAM_HEADROOM_DEN: u64 = 10;

/// [策略] 网络延迟惩罚特征尺度（毫秒）。
const RTT_SCALE_MS: f64 = 100.0;
/// [策略] 每命中一项首选 ISA 特性时的加权系数（+15%）。
const ISA_MATCH_BONUS: f64 = 0.15;
/// [策略] 轻量边缘任务下，节点自适应权重下界，防止算力差异过大导致零概率。
const MIN_SCORE: f64 = 0.01;
/// [策略] 可用内存归一区间下界（GiB）。
const RAM_CLAMP_MIN_GB: f64 = 0.25;
/// [策略] 可用内存归一区间上界（GiB）。
const RAM_CLAMP_MAX_GB: f64 = 64.0;
/// [策略] 同步任务可用磁盘归一上界（GiB）。
const DISK_CLAMP_MAX_GB: f64 = 256.0;
/// [策略] 评分融合基线偏移 0.5（确保低硬件特性节点对兼容任务保持正权重）。
const HALF_BASE: f64 = 0.5;
/// [策略] 轻量边缘任务低 RTT 放大因子 1.5。
const EDGE_RTT_GAIN: f64 = 1.5;

/// 运行模式：独立单机或自适应服务器集群。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RuntimeMode {
    #[default]
    Standalone,
    Server,
}

impl Codec for RuntimeMode {
    fn put(&self, w: &mut Writer) {
        let tag: u8 = match self {
            Self::Standalone => 0,
            Self::Server => 1,
        };
        w.u8(tag);
    }

    fn get(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        match r.u8()? {
            0 => Ok(Self::Standalone),
            1 => Ok(Self::Server),
            _ => Err(DecodeError::Invalid("runtime mode")),
        }
    }
}

/// CPU 指令集扩展位掩码（安全探测，无 `unsafe`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct IsaFlags(pub u16);

impl IsaFlags {
    pub const NONE: Self = Self(0);
    pub const AVX2: Self = Self(1 << 0);
    pub const AVX512F: Self = Self(1 << 1);
    /// [协议] ISA 位掩码：bit 2 = AVX-512 VBMI。
    pub const AVX512VBMI: Self = Self(1 << 2);
    /// [协议] ISA 位掩码：bit 3 = SHA-NI。
    pub const SHA_NI: Self = Self(1 << 3);

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// 计算本节点指令集命中的首选特性数量。
    #[must_use]
    pub const fn match_count(self, preferred: Self) -> u32 {
        (self.0 & preferred.0).count_ones()
    }

    /// 探测当前宿主机支持的指令集特性。
    #[must_use]
    pub fn detect_host() -> Self {
        #[allow(unused_mut)]
        let mut flags = Self::NONE;
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        {
            if std::arch::is_x86_feature_detected!("avx2") {
                flags = flags.union(Self::AVX2);
            }
            if std::arch::is_x86_feature_detected!("avx512f") {
                flags = flags.union(Self::AVX512F);
            }
            if std::arch::is_x86_feature_detected!("avx512vbmi") {
                flags = flags.union(Self::AVX512VBMI);
            }
            if std::arch::is_x86_feature_detected!("sha") {
                flags = flags.union(Self::SHA_NI);
            }
        }
        flags
    }
}

impl BitOr for IsaFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        self.union(rhs)
    }
}

impl Codec for IsaFlags {
    fn put(&self, w: &mut Writer) {
        let bytes = self.0.to_le_bytes();
        w.u8(bytes[0]);
        w.u8(bytes[1]);
    }

    fn get(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let lo = r.u8()?;
        let hi = r.u8()?;
        Ok(Self(u16::from_le_bytes([lo, hi])))
    }
}

/// 节点 GPU 能力。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GpuCapability {
    pub model: String,
    pub vram_mb: u64,
}

impl Codec for GpuCapability {
    fn put(&self, w: &mut Writer) {
        self.model.put(w);
        self.vram_mb.put(w);
    }

    fn get(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            model: String::get(r)?,
            vram_mb: u64::get(r)?,
        })
    }
}

/// 节点硬件与运行环境能力画像。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeCapabilities {
    pub node_id: String,
    pub mode: RuntimeMode,
    pub vcpus: u16,
    pub isa_flags: IsaFlags,
    pub total_ram_mb: u64,
    pub avail_ram_mb: u64,
    pub swap_mb: u64,
    pub disk_avail_mb: u64,
    pub gpu: Option<GpuCapability>,
    pub has_local_browser: bool,
    pub has_docker: bool,
    pub region: String,
    pub rtt_ms_estimate: u32,
}

impl Default for NodeCapabilities {
    fn default() -> Self {
        Self {
            node_id: String::new(),
            mode: RuntimeMode::Server,
            vcpus: 1,
            isa_flags: IsaFlags::NONE,
            total_ram_mb: 0,
            avail_ram_mb: 0,
            swap_mb: 0,
            disk_avail_mb: 0,
            gpu: None,
            has_local_browser: false,
            has_docker: false,
            region: "default".into(),
            rtt_ms_estimate: 0,
        }
    }
}

impl Codec for NodeCapabilities {
    fn put(&self, w: &mut Writer) {
        self.node_id.put(w);
        self.mode.put(w);
        let vb = self.vcpus.to_le_bytes();
        w.u8(vb[0]);
        w.u8(vb[1]);
        self.isa_flags.put(w);
        self.total_ram_mb.put(w);
        self.avail_ram_mb.put(w);
        self.swap_mb.put(w);
        self.disk_avail_mb.put(w);
        self.gpu.put(w);
        self.has_local_browser.put(w);
        self.has_docker.put(w);
        self.region.put(w);
        self.rtt_ms_estimate.put(w);
    }

    fn get(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let node_id = String::get(r)?;
        let mode = RuntimeMode::get(r)?;
        let v_lo = r.u8()?;
        let v_hi = r.u8()?;
        let vcpus = u16::from_le_bytes([v_lo, v_hi]);
        let isa_flags = IsaFlags::get(r)?;
        let total_ram_mb = u64::get(r)?;
        let avail_ram_mb = u64::get(r)?;
        let swap_mb = u64::get(r)?;
        let disk_avail_mb = u64::get(r)?;
        let gpu = Option::<GpuCapability>::get(r)?;
        let has_local_browser = bool::get(r)?;
        let has_docker = bool::get(r)?;
        let region = String::get(r)?;
        let rtt_ms_estimate = u32::get(r)?;
        Ok(Self {
            node_id,
            mode,
            vcpus,
            isa_flags,
            total_ram_mb,
            avail_ram_mb,
            swap_mb,
            disk_avail_mb,
            gpu,
            has_local_browser,
            has_docker,
            region,
            rtt_ms_estimate,
        })
    }
}

impl NodeCapabilities {
    /// 编码为带有 `PSNC\x01` 魔数头的握手画像字节串。
    #[must_use]
    pub fn encode_profile(&self) -> Vec<u8> {
        let mut w = Writer::new();
        for &b in PROFILE_MAGIC {
            w.u8(b);
        }
        w.u8(PROFILE_VERSION);
        self.put(&mut w);
        w.into_inner()
    }

    /// 从握手 `profile` 字节串解码硬件画像；空或旧版载荷返回 `None`。
    #[must_use]
    pub fn decode_profile(bytes: &[u8]) -> Option<Self> {
        let rest = bytes.strip_prefix(PROFILE_MAGIC)?;
        let (&ver, payload) = rest.split_first()?;
        if ver != PROFILE_VERSION {
            return None;
        }
        let mut r = Reader::new(payload);
        let caps = Self::get(&mut r).ok()?;
        if !r.is_empty() {
            return None;
        }
        Some(caps)
    }

    /// 仅使用标准库探测基础硬件与容器环境指标。
    #[must_use]
    pub fn probe_basic(node_id: impl Into<String>, mode: RuntimeMode) -> Self {
        let vcpus = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(u16::MAX as usize) as u16;
        let (mut total_ram_mb, mut avail_ram_mb, swap_mb) = read_proc_meminfo();
        if let Some(cg_max_mb) = read_cgroup_limit_mb()
            && (total_ram_mb == 0 || cg_max_mb < total_ram_mb)
        {
            total_ram_mb = cg_max_mb;
            if let Some(cg_cur_mb) = read_cgroup_current_mb() {
                avail_ram_mb = avail_ram_mb.min(cg_max_mb.saturating_sub(cg_cur_mb));
            } else {
                avail_ram_mb = avail_ram_mb.min(cg_max_mb);
            }
        }
        let region = std::env::var("PAGESIFT_REGION")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "default".to_owned());
        Self {
            node_id: node_id.into(),
            mode,
            vcpus: vcpus.max(1),
            isa_flags: IsaFlags::detect_host(),
            total_ram_mb,
            avail_ram_mb,
            swap_mb,
            disk_avail_mb: 0,
            gpu: None,
            has_local_browser: false,
            has_docker: detect_docker(),
            region,
            rtt_ms_estimate: 0,
        }
    }
}

/// 任务工作负载分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum WorkloadClass {
    #[default]
    LightEdge,
    CpuParse,
    HeavyCompute,
    GpuOcr,
    BrowserRender,
    MeshSync,
}

impl Codec for WorkloadClass {
    fn put(&self, w: &mut Writer) {
        let tag: u8 = match self {
            Self::LightEdge => 0,
            Self::CpuParse => 1,
            Self::HeavyCompute => 2,
            // [协议] WorkloadClass 编码标签：3=GpuOcr, 4=BrowserRender, 5=MeshSync
            Self::GpuOcr => 3,
            // [协议] 同上
            Self::BrowserRender => 4,
            // [协议] 同上
            Self::MeshSync => 5,
        };
        w.u8(tag);
    }

    fn get(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        match r.u8()? {
            0 => Ok(Self::LightEdge),
            1 => Ok(Self::CpuParse),
            2 => Ok(Self::HeavyCompute),
            // [协议] WorkloadClass 解码标签
            3 => Ok(Self::GpuOcr),
            // [协议] 同上
            4 => Ok(Self::BrowserRender),
            // [协议] 同上
            5 => Ok(Self::MeshSync),
            _ => Err(DecodeError::Invalid("workload class")),
        }
    }
}

/// 任务声明的硬件与运行环境需求。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct TaskResourceNeed {
    pub min_ram_mb: u64,
    pub preferred_isa: IsaFlags,
    pub requires_gpu: bool,
    pub min_vram_mb: u64,
    pub requires_browser: bool,
    pub workload_class: WorkloadClass,
}

impl Codec for TaskResourceNeed {
    fn put(&self, w: &mut Writer) {
        self.min_ram_mb.put(w);
        self.preferred_isa.put(w);
        self.requires_gpu.put(w);
        self.min_vram_mb.put(w);
        self.requires_browser.put(w);
        self.workload_class.put(w);
    }

    fn get(r: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            min_ram_mb: u64::get(r)?,
            preferred_isa: IsaFlags::get(r)?,
            requires_gpu: bool::get(r)?,
            min_vram_mb: u64::get(r)?,
            requires_browser: bool::get(r)?,
            workload_class: WorkloadClass::get(r)?,
        })
    }
}

/// 准入判定：节点硬件画像是否允许承接该任务。
#[must_use]
pub fn admits(caps: &NodeCapabilities, need: &TaskResourceNeed) -> bool {
    // 1. `< 1 GiB` 低内存边缘节点保护：禁止调度重计算 / GPU OCR / 浏览器渲染
    if caps.total_ram_mb > 0
        && caps.total_ram_mb < EDGE_LOW_RAM_MB
        && matches!(
            need.workload_class,
            WorkloadClass::HeavyCompute | WorkloadClass::GpuOcr | WorkloadClass::BrowserRender
        )
    {
        return false;
    }
    // 2. 可用内存安全余量（仅在内存信息已知时生效；未知 `(0, 0)` 放行，已知耗尽 `total > 0 && avail == 0` 严格拒收）：
    //    min_ram_mb 不得超过 avail_ram_mb 的 70%
    let ram_known = caps.total_ram_mb > 0 || caps.avail_ram_mb > 0;
    if need.min_ram_mb > 0
        && ram_known
        && (caps.avail_ram_mb == 0
            || need.min_ram_mb.saturating_mul(RAM_HEADROOM_DEN)
                > caps.avail_ram_mb.saturating_mul(RAM_HEADROOM_NUM))
    {
        return false;
    }
    // 3. GPU 与显存门禁
    if need.requires_gpu || need.min_vram_mb > 0 {
        let ok = caps
            .gpu
            .as_ref()
            .is_some_and(|g| g.vram_mb >= need.min_vram_mb);
        if !ok {
            return false;
        }
    }
    // 4. 浏览器渲染门禁
    if need.requires_browser && !caps.has_local_browser {
        return false;
    }
    true
}

/// 计算异构节点对该任务的自适应 HRW 有效权重（不准入返回 `0.0`）。
#[must_use]
pub fn score_worker(
    caps: &NodeCapabilities,
    need: &TaskResourceNeed,
    base_weight: f64,
    rtt_ms: u32,
) -> f64 {
    if !admits(caps, need) {
        return 0.0;
    }
    let base = if base_weight.is_finite() && base_weight > 0.0 {
        base_weight
    } else {
        1.0
    };
    let eff_rtt = rtt_ms.max(caps.rtt_ms_estimate) as f64;
    let rtt_factor = 1.0 / (1.0 + eff_rtt / RTT_SCALE_MS);
    let isa_bonus =
        1.0 + ISA_MATCH_BONUS * f64::from(caps.isa_flags.match_count(need.preferred_isa));
    let ram_gb = (caps.avail_ram_mb as f64 / 1024.0).clamp(RAM_CLAMP_MIN_GB, RAM_CLAMP_MAX_GB);
    let vcpu_factor = f64::from(caps.vcpus.max(1)).sqrt();

    let raw = match need.workload_class {
        // [推导] 轻量边缘任务对大节点并发权重开方抑制，避免小节点完全饿死且优先低延迟节点
        WorkloadClass::LightEdge => base.sqrt() * (HALF_BASE + EDGE_RTT_GAIN * rtt_factor),
        WorkloadClass::CpuParse => {
            base * isa_bonus
                * (HALF_BASE + HALF_BASE * vcpu_factor)
                * (HALF_BASE + HALF_BASE * rtt_factor)
        }
        WorkloadClass::HeavyCompute => {
            base * isa_bonus * vcpu_factor * (HALF_BASE + HALF_BASE * ram_gb.sqrt())
        }
        WorkloadClass::GpuOcr => {
            let vram_factor = caps
                .gpu
                .as_ref()
                .map_or(0.0, |g| (g.vram_mb as f64 / 1024.0).max(1.0));
            base * isa_bonus * (1.0 + vram_factor)
        }
        WorkloadClass::BrowserRender => {
            base * (HALF_BASE + HALF_BASE * ram_gb.sqrt())
                * (HALF_BASE + HALF_BASE * vcpu_factor)
                * (HALF_BASE + HALF_BASE * rtt_factor)
        }
        WorkloadClass::MeshSync => {
            let disk_gb = (caps.disk_avail_mb as f64 / 1024.0).clamp(1.0, DISK_CLAMP_MAX_GB);
            base * rtt_factor * (HALF_BASE + HALF_BASE * disk_gb.ln().max(1.0))
        }
    };
    if raw.is_finite() {
        raw.max(MIN_SCORE)
    } else {
        MIN_SCORE
    }
}

/// 探测是否运行在容器环境内。
#[must_use]
pub fn detect_docker() -> bool {
    if Path::new("/.dockerenv").exists() {
        return true;
    }
    fs::read_to_string("/proc/1/cgroup")
        .map(|s| s.contains("docker") || s.contains("containerd") || s.contains("kubepods"))
        .unwrap_or(false)
}

/// 从 `/proc/meminfo` 读取总内存、可用内存与 Swap 总量（MiB）。
#[must_use]
pub fn read_proc_meminfo() -> (u64, u64, u64) {
    let Ok(text) = fs::read_to_string("/proc/meminfo") else {
        return (0, 0, 0);
    };
    let (mut total_kb, mut avail_kb, mut free_kb, mut swap_kb) = (0u64, 0u64, 0u64, 0u64);
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else { continue };
        let Some(val_str) = parts.next() else {
            continue;
        };
        let Ok(val) = val_str.parse::<u64>() else {
            continue;
        };
        match key {
            "MemTotal:" => total_kb = val,
            "MemAvailable:" => avail_kb = val,
            "MemFree:" => free_kb = val,
            "SwapTotal:" => swap_kb = val,
            _ => {}
        }
    }
    if avail_kb == 0 {
        avail_kb = free_kb;
    }
    (total_kb / 1024, avail_kb / 1024, swap_kb / 1024)
}

fn read_cgroup_limit_mb() -> Option<u64> {
    for path in [
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ] {
        if let Ok(raw) = fs::read_to_string(path) {
            let trimmed = raw.trim();
            if trimmed == "max" {
                continue;
            }
            if let Ok(bytes) = trimmed.parse::<u64>() {
                // [策略] cgroup v1 无限制时常为接近 u64::MAX 的大数，超过 64 TiB 视作无上限
                const UNBOUNDED_BYTES: u64 = 64 * 1024 * 1024 * 1024 * 1024;
                if bytes > 0 && bytes < UNBOUNDED_BYTES {
                    return Some(bytes / (1024 * 1024));
                }
            }
        }
    }
    None
}

fn read_cgroup_current_mb() -> Option<u64> {
    for path in [
        "/sys/fs/cgroup/memory.current",
        "/sys/fs/cgroup/memory/memory.usage_in_bytes",
    ] {
        if let Ok(raw) = fs::read_to_string(path)
            && let Ok(bytes) = raw.trim().parse::<u64>()
        {
            return Some(bytes / (1024 * 1024));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge_node() -> NodeCapabilities {
        NodeCapabilities {
            node_id: "edge-node".into(),
            mode: RuntimeMode::Server,
            vcpus: 1,
            isa_flags: IsaFlags::AVX2,
            total_ram_mb: 900,
            avail_ram_mb: 550,
            swap_mb: 512,
            disk_avail_mb: 4096,
            gpu: None,
            has_local_browser: true,
            has_docker: true,
            region: "ap-northeast-1".into(),
            rtt_ms_estimate: 12,
        }
    }

    fn compute_node() -> NodeCapabilities {
        NodeCapabilities {
            node_id: "compute-node".into(),
            mode: RuntimeMode::Server,
            vcpus: 16,
            isa_flags: IsaFlags::AVX2 | IsaFlags::AVX512F | IsaFlags::SHA_NI,
            total_ram_mb: 32768,
            avail_ram_mb: 24576,
            swap_mb: 4096,
            disk_avail_mb: 102_400,
            gpu: None,
            has_local_browser: true,
            has_docker: false,
            region: "us-east".into(),
            rtt_ms_estimate: 40,
        }
    }

    fn gpu_node() -> NodeCapabilities {
        NodeCapabilities {
            node_id: "gpu-node".into(),
            mode: RuntimeMode::Server,
            vcpus: 4,
            isa_flags: IsaFlags::AVX2,
            total_ram_mb: 12_288,
            avail_ram_mb: 10_240,
            swap_mb: 0,
            disk_avail_mb: 40_960,
            gpu: Some(GpuCapability {
                model: "NVIDIA Tesla T4".into(),
                vram_mb: 15_360,
            }),
            has_local_browser: false,
            has_docker: false,
            region: "remote-gpu".into(),
            rtt_ms_estimate: 85,
        }
    }

    #[test]
    fn profile_roundtrip_and_legacy_fallback() {
        let caps = gpu_node();
        let encoded = caps.encode_profile();
        assert!(encoded.starts_with(b"PSNC\x01"));
        let decoded = NodeCapabilities::decode_profile(&encoded).expect("valid profile");
        assert_eq!(decoded, caps);
        assert_eq!(NodeCapabilities::decode_profile(&[]), None);
        assert_eq!(NodeCapabilities::decode_profile(&[1]), None);
        assert_eq!(NodeCapabilities::decode_profile(b"PSNC\x02bad"), None);
        let mut truncated = encoded.clone();
        truncated.pop();
        assert_eq!(NodeCapabilities::decode_profile(&truncated), None);
    }

    #[test]
    fn edge_node_blocks_heavy_gpu_browser_and_ram_excess() {
        let edge = edge_node();
        let compute = compute_node();
        let gpu = gpu_node();

        let light = TaskResourceNeed {
            min_ram_mb: 64,
            workload_class: WorkloadClass::LightEdge,
            ..Default::default()
        };
        assert!(admits(&edge, &light));

        let heavy = TaskResourceNeed {
            min_ram_mb: 256,
            workload_class: WorkloadClass::HeavyCompute,
            ..Default::default()
        };
        assert!(!admits(&edge, &heavy));
        assert!(admits(&compute, &heavy));

        let browser = TaskResourceNeed {
            min_ram_mb: 256,
            requires_browser: true,
            workload_class: WorkloadClass::BrowserRender,
            ..Default::default()
        };
        assert!(!admits(&edge, &browser));
        assert!(admits(&compute, &browser));
        assert!(!admits(&gpu, &browser));

        let ocr = TaskResourceNeed {
            min_ram_mb: 512,
            requires_gpu: true,
            min_vram_mb: 4096,
            workload_class: WorkloadClass::GpuOcr,
            ..Default::default()
        };
        assert!(!admits(&edge, &ocr));
        assert!(!admits(&compute, &ocr));
        assert!(admits(&gpu, &ocr));

        // 70% RAM headroom check on 550 MiB avail (70% = 385 MiB)
        let too_big_ram = TaskResourceNeed {
            min_ram_mb: 400,
            workload_class: WorkloadClass::CpuParse,
            ..Default::default()
        };
        assert!(!admits(&edge, &too_big_ram));
    }

    #[test]
    fn adaptive_scoring_matches_hardware() {
        let compute = compute_node();
        let weak = NodeCapabilities {
            node_id: "worker-small".into(),
            vcpus: 2,
            isa_flags: IsaFlags::NONE,
            avail_ram_mb: 2048,
            total_ram_mb: 2048,
            ..Default::default()
        };
        let heavy = TaskResourceNeed {
            min_ram_mb: 512,
            preferred_isa: IsaFlags::AVX2 | IsaFlags::AVX512F,
            workload_class: WorkloadClass::HeavyCompute,
            ..Default::default()
        };
        assert!(score_worker(&compute, &heavy, 4.0, 40) > score_worker(&weak, &heavy, 4.0, 40));

        let fast_edge = edge_node();
        let slow_edge = NodeCapabilities {
            rtt_ms_estimate: 250,
            ..edge_node()
        };
        let light = TaskResourceNeed {
            min_ram_mb: 64,
            workload_class: WorkloadClass::LightEdge,
            ..Default::default()
        };
        assert!(
            score_worker(&fast_edge, &light, 2.0, 12) > score_worker(&slow_edge, &light, 2.0, 250)
        );
    }

    #[test]
    fn unknown_ram_admits_while_known_exhausted_ram_rejects() {
        let unknown_ram = NodeCapabilities {
            node_id: "unknown-ram".into(),
            total_ram_mb: 0,
            avail_ram_mb: 0,
            has_local_browser: false,
            ..Default::default()
        };
        let exhausted_ram = NodeCapabilities {
            node_id: "exhausted-ram".into(),
            total_ram_mb: 8192,
            avail_ram_mb: 0,
            has_local_browser: true,
            ..Default::default()
        };
        let avail_only = NodeCapabilities {
            node_id: "avail-only".into(),
            total_ram_mb: 0,
            avail_ram_mb: 100,
            ..Default::default()
        };

        let cpu_task = TaskResourceNeed {
            min_ram_mb: 256,
            workload_class: WorkloadClass::CpuParse,
            ..Default::default()
        };
        assert!(admits(&unknown_ram, &cpu_task));
        assert!(!admits(&exhausted_ram, &cpu_task));

        // 内存未知节点仍须严格遵守浏览器与 GPU 门禁
        let browser_task = TaskResourceNeed {
            min_ram_mb: 256,
            requires_browser: true,
            workload_class: WorkloadClass::BrowserRender,
            ..Default::default()
        };
        assert!(!admits(&unknown_ram, &browser_task));

        // 仅 avail_ram_mb > 0 时按 70% 余量判定
        let fits_70 = TaskResourceNeed {
            min_ram_mb: 70,
            workload_class: WorkloadClass::LightEdge,
            ..Default::default()
        };
        let over_70 = TaskResourceNeed {
            min_ram_mb: 71,
            workload_class: WorkloadClass::LightEdge,
            ..Default::default()
        };
        assert!(admits(&avail_only, &fits_70));
        assert!(!admits(&avail_only, &over_70));
    }

    #[test]
    fn probe_basic_populates_host_metadata() {
        let caps = NodeCapabilities::probe_basic("local-test", RuntimeMode::Standalone);
        assert_eq!(caps.node_id, "local-test");
        assert_eq!(caps.mode, RuntimeMode::Standalone);
        assert!(caps.vcpus >= 1);
    }
}
