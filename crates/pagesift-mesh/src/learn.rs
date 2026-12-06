//! Dynamic node capability scoring (`mlrn`) via exponential-decay Beta posterior and BOCPD.
//!
//! Strictly updates routing utility scores only — NEVER relaxes ACL, clearance, or trust policy.

use pagesift_stat::Delta;
use pagesift_stat::beta::{BetaCounts, Prior};
use pagesift_stat::bocpd::BernoulliBocpd;
use pagesift_store::MeshStore;
use serde::{Deserialize, Serialize};

use crate::MeshError;

/// [推导] 指数衰减系数 0.95（半衰期约 14 次观测），防止历史高分永久固化节点排序。
const DECAY_FACTOR: f64 = 0.95;

/// [策略] BOCPD 阶跃先验危险率 0.04（预期每 25 次连续请求允许一次体制切换检测）。
const BOCPD_HAZARD: f64 = 0.04;

/// [推导] 延迟 EWMA 平滑系数 0.25，兼顾突发抖动平滑与 RTT 趋势跟踪。
const LATENCY_EWMA_ALPHA: f64 = 0.25;

/// [策略] 变化点触发后对旧 Beta 计数保留的残留收缩比例 0.2，快速让位给新体制观测。
const CHANGEPOINT_RETAIN_RATIO: f64 = 0.2;

/// [策略] 冷启动默认 RTT 估值 50 ms。
const DEFAULT_RTT_MS: f64 = 50.0;

/// Persistent capability & reliability score for a federated node (`mlrn\x1f{node_id}`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeCapabilityScore {
    pub node_id: String,
    pub decayed_success: f64,
    pub decayed_failure: f64,
    pub ewma_rtt_ms: f64,
    pub observations: u64,
    pub changepoint_resets: u64,
    pub last_updated_ms: u64,
    #[serde(skip, default = "default_bocpd")]
    detector: BernoulliBocpd,
}

fn default_bocpd() -> BernoulliBocpd {
    BernoulliBocpd::new(BOCPD_HAZARD, Delta::DEFAULT)
}

impl NodeCapabilityScore {
    pub fn new(node_id: impl Into<String>) -> Self {
        Self {
            node_id: node_id.into(),
            decayed_success: 0.0,
            decayed_failure: 0.0,
            ewma_rtt_ms: DEFAULT_RTT_MS,
            observations: 0,
            changepoint_resets: 0,
            last_updated_ms: 0,
            detector: default_bocpd(),
        }
    }

    pub fn load_or_new(store: &MeshStore<'_>, node_id: &str) -> Result<Self, MeshError> {
        match store.get_raw("mlrn", &[node_id])? {
            Some(bytes) => {
                let mut score: Self = serde_json::from_slice(&bytes)
                    .map_err(|e| MeshError::Codec(format!("decode NodeCapabilityScore: {e}")))?;
                score.detector = default_bocpd();
                Ok(score)
            }
            None => Ok(Self::new(node_id)),
        }
    }

    pub fn save(&self, store: &MeshStore<'_>) -> Result<(), MeshError> {
        let bytes = serde_json::to_vec(self)
            .map_err(|e| MeshError::Codec(format!("encode NodeCapabilityScore: {e}")))?;
        store.put_raw("mlrn", &[&self.node_id], &bytes)?;
        Ok(())
    }

    /// Record one query/sync outcome (`success` + observed `rtt_ms`).
    /// Returns `true` if BOCPD detected a regime changepoint and reset historical weight.
    pub fn observe(&mut self, success: bool, rtt_ms: f64, now_ms: u64) -> bool {
        let shift = self.detector.push(success);
        if shift {
            self.decayed_success *= CHANGEPOINT_RETAIN_RATIO;
            self.decayed_failure *= CHANGEPOINT_RETAIN_RATIO;
            self.changepoint_resets = self.changepoint_resets.saturating_add(1);
        } else {
            self.decayed_success *= DECAY_FACTOR;
            self.decayed_failure *= DECAY_FACTOR;
        }
        if success {
            self.decayed_success += 1.0;
        } else {
            self.decayed_failure += 1.0;
        }
        if rtt_ms.is_finite() && rtt_ms >= 0.0 {
            if self.observations == 0 {
                self.ewma_rtt_ms = rtt_ms;
            } else {
                self.ewma_rtt_ms =
                    (1.0 - LATENCY_EWMA_ALPHA) * self.ewma_rtt_ms + LATENCY_EWMA_ALPHA * rtt_ms;
            }
        }
        self.observations = self.observations.saturating_add(1);
        self.last_updated_ms = now_ms;
        shift
    }

    /// Posterior success probability under Bayes-Laplace Beta(1, 1) prior.
    pub fn posterior_mean(&self) -> f64 {
        let counts = BetaCounts {
            success: self.decayed_success.max(0.0),
            failure: self.decayed_failure.max(0.0),
        };
        counts.posterior(Prior::UNIFORM).mean()
    }

    /// Adaptive node routing utility: `U_i = P(success_i) / (1 + w_lat * rtt_i)`.
    pub fn utility(&self, latency_weight: f64, hint_rtt_ms: u32) -> f64 {
        let rtt = if self.observations > 0 {
            self.ewma_rtt_ms
        } else {
            f64::from(hint_rtt_ms)
        };
        let w = if latency_weight.is_finite() && latency_weight >= 0.0 {
            latency_weight
        } else {
            0.0
        };
        self.posterior_mean() / (1.0 + w * rtt)
    }
}
