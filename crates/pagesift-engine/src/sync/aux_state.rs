//! 1.5 Loop 扩展状态持久化信封（`"loopAux"`，嵌入 `exp:{source_id}` JSON，向后兼容无该字段的旧库）。

use std::collections::BTreeMap;

use pagesift_stat::moments::Moments;
use pagesift_stat::{Reader, Stat, Writer};
use pagesift_store::ResourceRole;
use serde::{Deserialize, Serialize};

use super::evidence::{DiffNature, SyncImpactEvent};

// [协议] loopAux 模式版本号
pub const SYNC_AUX_SCHEMA_VERSION: u32 = 1;
// [策略] 对齐 GaussianBocpd MAX_RUN=64 的族级滑窗样本上限
pub const MAX_POST_SHIFT_FAMILY_SAMPLES: usize = 64;
// [策略] 单资源突发/体制检测滑窗样本上限
pub const MAX_POST_SHIFT_RESOURCE_SAMPLES: usize = 32;
// [策略] 单源辅助资源表 LRU 上限，防止大站无限膨胀
pub const MAX_AUX_RESOURCES: usize = 4096;
// [策略] 最近同步影响事件环缓冲区上限
pub const MAX_RECENT_IMPACTS: usize = 256;
// [策略] 跨主机冷启动迁移单族本地后验样本保留上限
pub const MAX_LOCAL_TRANSFER_SAMPLES: usize = 32;

fn default_schema_version() -> u32 {
    SYNC_AUX_SCHEMA_VERSION
}

fn default_true() -> bool {
    true
}

/// 可序列化的 Welford 充分统计量快照，可无损还原为 [`pagesift_stat::moments::Moments`]。
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SerializableMoments {
    #[serde(default)]
    pub n: u64,
    #[serde(default)]
    pub mean: f64,
    #[serde(default)]
    pub m2: f64,
}

impl SerializableMoments {
    pub fn push(&mut self, x: f64) {
        if !x.is_finite() {
            return;
        }
        self.n = self.n.saturating_add(1);
        let d = x - self.mean;
        self.mean += d / self.n as f64;
        self.m2 = (self.m2 + d * (x - self.mean)).max(0.0);
    }

    pub fn to_moments(self) -> Moments {
        if self.n == 0 || !self.mean.is_finite() || !self.m2.is_finite() || self.m2 < 0.0 {
            return Moments::default();
        }
        let mut w = Writer::new();
        w.u64(self.n);
        w.f64(self.mean);
        w.f64(self.m2);
        let mut r = Reader::new(w.as_slice());
        Moments::decode(&mut r).unwrap_or_default()
    }
}

/// 连续变化幅度、对数速率与对数延迟观测样本（用于无状态重建 BOCPD / Shiryaev-Roberts 检测器）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BurstSample {
    pub dt_secs: f64,
    pub mag: f64,
    pub log_lat_ms: f64,
    pub changed: bool,
    pub observed_at_ms: u64,
}

/// 路径族结构签名（用于同租户跨主机冷启动迁移匹配）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StructuralSignature {
    pub path_shape: String,
    pub page_type: String,
    pub dominant_role: ResourceRole,
    #[serde(default)]
    pub has_embedded_json: bool,
}

/// 跨主机迁移后纯本地采集摘要，用于在验证窗后漂移失效时重建干净的 `FamilyStats`。
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalTransferSample {
    pub observed_at_ms: u64,
    pub http_sufficient: Option<bool>,
    pub browser_gain: Option<bool>,
    pub embedded_json: Option<bool>,
    pub dt_secs: Option<f64>,
    pub substantive_changed: bool,
    pub cost_ms: f64,
    pub used_browser: bool,
    pub is_304: bool,
    pub http_cost_ms: Option<f64>,
    pub browser_cost_ms: Option<f64>,
    pub browser_failed: Option<bool>,
    pub barrier: Option<bool>,
}

/// 跨主机冷启动迁移护栏与验证窗后连续漂移状态。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossTransferAux {
    pub donor_description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeded_http_mean: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeded_lat_mean: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeded_lat_tau2: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeded_mag_mean: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeded_mag_tau2: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub post_transfer_samples: Vec<BurstSample>,
    #[serde(default)]
    pub post_transfer_drifted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_invalidated_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_samples: Vec<LocalTransferSample>,
}

impl CrossTransferAux {
    pub fn push_local_sample(&mut self, sample: LocalTransferSample) {
        self.local_samples.push(sample);
        if self.local_samples.len() > MAX_LOCAL_TRANSFER_SAMPLES {
            let drain = self.local_samples.len() - MAX_LOCAL_TRANSFER_SAMPLES;
            self.local_samples.drain(0..drain);
        }
    }
}

/// 路径族级变点、突发、延迟与跨主机迁移辅助状态。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FamilyAuxState {
    #[serde(default)]
    pub regime_epoch: u32,
    #[serde(default)]
    pub burst_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burst_started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_shift_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_shifted_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_shift_latency_ms: Option<f64>,
    #[serde(default)]
    pub unchanged_streak: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub post_shift_samples: Vec<BurstSample>,
    #[serde(default)]
    pub latency_moments: SerializableMoments,
    #[serde(default)]
    pub change_mag_moments: SerializableMoments,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_guard: Option<CrossTransferAux>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structural_sig: Option<StructuralSignature>,
    #[serde(default)]
    pub last_observed_at_ms: u64,
}

impl FamilyAuxState {
    pub fn push_sample(&mut self, sample: BurstSample) {
        self.post_shift_samples.push(sample);
        if self.post_shift_samples.len() > MAX_POST_SHIFT_FAMILY_SAMPLES {
            let drain = self.post_shift_samples.len() - MAX_POST_SHIFT_FAMILY_SAMPLES;
            self.post_shift_samples.drain(0..drain);
        }
        self.last_observed_at_ms = self.last_observed_at_ms.max(sample.observed_at_ms);
    }

    pub fn retain_tail(&mut self, keep: usize) {
        if self.post_shift_samples.len() > keep {
            let drain = self.post_shift_samples.len() - keep;
            self.post_shift_samples.drain(0..drain);
        }
    }
}

/// 单资源级变点、撤稿、差异性质与关联锚点辅助状态。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceAuxState {
    #[serde(default)]
    pub regime_epoch: u32,
    #[serde(default)]
    pub burst_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burst_started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_shift_at_ms: Option<u64>,
    #[serde(default)]
    pub unchanged_streak: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub post_shift_samples: Vec<BurstSample>,
    #[serde(default)]
    pub retracted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retraction_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_diff_nature: Option<DiffNature>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_root: Option<String>,
    #[serde(default = "default_true")]
    pub origin_independent: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subject_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub event_keys: Vec<String>,
    #[serde(default)]
    pub last_observed_at_ms: u64,
}

impl ResourceAuxState {
    pub fn push_sample(&mut self, sample: BurstSample) {
        self.post_shift_samples.push(sample);
        if self.post_shift_samples.len() > MAX_POST_SHIFT_RESOURCE_SAMPLES {
            let drain = self.post_shift_samples.len() - MAX_POST_SHIFT_RESOURCE_SAMPLES;
            self.post_shift_samples.drain(0..drain);
        }
        self.last_observed_at_ms = self.last_observed_at_ms.max(sample.observed_at_ms);
    }

    pub fn retain_tail(&mut self, keep: usize) {
        if self.post_shift_samples.len() > keep {
            let drain = self.post_shift_samples.len() - keep;
            self.post_shift_samples.drain(0..drain);
        }
    }
}

/// 持久化于 `exp:{source_id}` JSON 中 `"loopAux"` 键下的 1.5 Loop 辅助状态。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncAuxState {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub families: BTreeMap<String, FamilyAuxState>,
    #[serde(default)]
    pub resources: BTreeMap<String, ResourceAuxState>,
    #[serde(default)]
    pub recent_impacts: Vec<SyncImpactEvent>,
}

impl Default for SyncAuxState {
    fn default() -> Self {
        Self {
            schema_version: SYNC_AUX_SCHEMA_VERSION,
            families: BTreeMap::new(),
            resources: BTreeMap::new(),
            recent_impacts: Vec::new(),
        }
    }
}

impl SyncAuxState {
    /// 从不透明 `exp:{source_id}` 字节流中向后兼容地解析 `"loopAux"`；缺省或损坏时优雅退回默认值。
    pub fn decode_from_exp_bytes(bytes: &[u8]) -> Self {
        if bytes.is_empty() {
            return Self::default();
        }
        let Ok(serde_json::Value::Object(map)) = serde_json::from_slice::<serde_json::Value>(bytes)
        else {
            return Self::default();
        };
        let Some(aux_val) = map.get("loopAux") else {
            return Self::default();
        };
        serde_json::from_value::<Self>(aux_val.clone()).unwrap_or_default()
    }

    /// 将当前 `SyncAuxState` 注入 `FamilyExperienceTable::encode_json()` 生成的 JSON 对象（`"loopAux"` 字段）。
    pub fn inject_into_exp_bytes(&self, base_exp_bytes: &[u8]) -> Vec<u8> {
        let mut map = match serde_json::from_slice::<serde_json::Value>(base_exp_bytes) {
            Ok(serde_json::Value::Object(m)) => m,
            _ => serde_json::Map::new(),
        };
        if let Ok(aux_val) = serde_json::to_value(self) {
            map.insert("loopAux".to_string(), aux_val);
        }
        serde_json::to_vec(&serde_json::Value::Object(map))
            .unwrap_or_else(|_| base_exp_bytes.to_vec())
    }

    pub fn trim_resources_lru(&mut self) {
        if self.resources.len() <= MAX_AUX_RESOURCES {
            return;
        }
        let mut entries: Vec<(u64, String)> = self
            .resources
            .iter()
            .map(|(k, v)| (v.last_observed_at_ms, k.clone()))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let remove_count = entries.len().saturating_sub(MAX_AUX_RESOURCES);
        for (_, key) in entries.into_iter().take(remove_count) {
            self.resources.remove(&key);
        }
    }

    pub fn push_impact(&mut self, event: SyncImpactEvent) {
        self.recent_impacts.push(event);
        if self.recent_impacts.len() > MAX_RECENT_IMPACTS {
            let drain = self.recent_impacts.len() - MAX_RECENT_IMPACTS;
            self.recent_impacts.drain(0..drain);
        }
    }
}
