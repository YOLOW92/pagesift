//! Validated plan experience reuse and BOCPD drift fallback (`wlrn`).
//!
//! R2 BOUNDARY (STRICT): This module ONLY indexes, scores, reuses, and demotes
//! previously validated [`SanitizedPlanTemplate`] instances. It NEVER synthesizes
//! new skills, NEVER performs PBE/CEGIS program induction, and NEVER generates dynamic code.

use pagesift_stat::Delta;
use pagesift_stat::beta::{BetaCounts, Prior};
use pagesift_stat::bocpd::BernoulliBocpd;
use pagesift_store::RuntimeStore;
use serde::{Deserialize, Serialize};

use crate::RuntimeError;
use crate::compile::{SanitizedPlanTemplate, TaskPlan};
use crate::task::{RouteMode, TaskContract, TaskOutcomeState};

// [策略] 计划经验晋升为 MatureReusable 所需最低历史验证样本数 5 次
const MIN_PROMOTE_TRIALS: u64 = 5;
// [δ] Beta(1,1) 后验 1-2δ 置信区间下界 >= 0.55 时允许免重规划复用既有计划模板
const MATURE_BETA_LOWER_BOUND: f64 = 0.55;
// [策略] 连续失败 3 次即触发快速回退（补充短序列冷启动阶段 BOCPD 预热窗口）
const CONSECUTIVE_FAIL_FALLBACK: u32 = 3;
// [策略] BOCPD 阶跃先验危险率 0.05（预期每 20 次任务执行允许一次分布漂移检测）
const LEARN_BOCPD_HAZARD: f64 = 0.05;
// [策略] 持久化最近二元结果窗口上限 64（对齐 BOCPD MAX_RUN，支持 Store 重开后精确重构检测器）
const RECENT_OUTCOMES_CAP: usize = 64;
// [策略] 发生漂移重置后保留旧 Beta 计数的残余衰减系数 0.25，快速让位给新体制表现
const DRIFT_RETAIN_RATIO: f64 = 0.25;

/// Lifecycle maturity state of a historical plan template.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PlanMaturity {
    Candidate,
    MatureReusable,
    DriftedFallback,
}

/// Persisted experience record keyed by `(goal_signature_hash, route_mode)` in `wlrn`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanExperienceRecord {
    pub goal_signature_hash: String,
    pub route_mode: RouteMode,
    pub template_id: String,
    /// Auth-stripped structural template; NEVER holds tenant credentials or AuthScope.
    pub sanitized_plan: SanitizedPlanTemplate,
    pub success_count: f64,
    pub failure_count: f64,
    pub total_runs: u64,
    pub consecutive_failures: u32,
    pub avg_coverage: f64,
    pub avg_reverify_cost: f64,
    pub avg_model_cost_e4: f64,
    pub avg_wall_ms: f64,
    pub maturity: PlanMaturity,
    pub drift_resets: u64,
    pub recent_outcomes: Vec<bool>,
    pub last_updated_ms: u64,
}

impl PlanExperienceRecord {
    pub fn beta_lower_bound(&self) -> f64 {
        let counts = BetaCounts {
            success: self.success_count.max(0.0),
            failure: self.failure_count.max(0.0),
        };
        let (lo, _) = counts.posterior(Prior::UNIFORM).interval(Delta::DEFAULT);
        lo
    }

    pub fn beta_mean(&self) -> f64 {
        let counts = BetaCounts {
            success: self.success_count.max(0.0),
            failure: self.failure_count.max(0.0),
        };
        counts.posterior(Prior::UNIFORM).mean()
    }

    fn rebuild_bocpd(&self) -> BernoulliBocpd {
        let mut det = BernoulliBocpd::new(LEARN_BOCPD_HAZARD, Delta::DEFAULT);
        for &ok in &self.recent_outcomes {
            let _ = det.push(ok);
        }
        det
    }
}

/// Persistent table managing validated plan reuse and drift fallback (`wlrn`).
pub struct PlanExperienceTable;

impl PlanExperienceTable {
    pub fn load(
        store: &RuntimeStore<'_>,
        goal_signature_hash: &str,
        route_mode: RouteMode,
    ) -> Result<Option<PlanExperienceRecord>, RuntimeError> {
        let mode_tag = route_mode.to_string();
        let Some(raw) = store.get_raw("wlrn", &[goal_signature_hash, &mode_tag])? else {
            return Ok(None);
        };
        let rec: PlanExperienceRecord = serde_json::from_slice(&raw)
            .map_err(|e| RuntimeError::InvalidInput(format!("decode wlrn record: {e}")))?;
        Ok(Some(rec))
    }

    pub fn save(store: &RuntimeStore<'_>, rec: &PlanExperienceRecord) -> Result<(), RuntimeError> {
        let mode_tag = rec.route_mode.to_string();
        let bytes = serde_json::to_vec(rec)
            .map_err(|e| RuntimeError::InvalidInput(format!("encode wlrn record: {e}")))?;
        store.put_raw("wlrn", &[&rec.goal_signature_hash, &mode_tag], &bytes)?;
        Ok(())
    }

    /// Look up a `MatureReusable` structural template for `(goal_signature_hash, route_mode)`.
    /// Returns `None` if no mature record exists or if drift forced fallback.
    pub fn lookup_mature_template(
        store: &RuntimeStore<'_>,
        goal_signature_hash: &str,
        route_mode: RouteMode,
    ) -> Result<Option<SanitizedPlanTemplate>, RuntimeError> {
        let Some(rec) = Self::load(store, goal_signature_hash, route_mode)? else {
            return Ok(None);
        };
        if rec.maturity == PlanMaturity::MatureReusable {
            Ok(Some(rec.sanitized_plan))
        } else {
            Ok(None)
        }
    }

    /// Record an observed task execution outcome and update maturity via Beta LCB + BOCPD.
    #[allow(clippy::too_many_arguments)]
    pub fn record_outcome(
        store: &RuntimeStore<'_>,
        contract: &TaskContract,
        plan: &TaskPlan,
        outcome: TaskOutcomeState,
        coverage: f64,
        reverify_cost: f64,
        model_cost_e4: u64,
        wall_ms: u64,
        now_ms: u64,
    ) -> Result<PlanExperienceRecord, RuntimeError> {
        let sig = contract.goal_signature_hash();
        let success =
            outcome == TaskOutcomeState::Done && coverage >= contract.acceptance.min_coverage_ratio;

        let mut rec = match Self::load(store, &sig, contract.route_mode)? {
            Some(existing) => existing,
            None => PlanExperienceRecord {
                goal_signature_hash: sig.clone(),
                route_mode: contract.route_mode,
                template_id: format!("tmpl_{}_{}", sig, contract.route_mode),
                sanitized_plan: SanitizedPlanTemplate::from_plan(
                    format!("tmpl_{}_{}", sig, contract.route_mode),
                    plan,
                ),
                success_count: 0.0,
                failure_count: 0.0,
                total_runs: 0,
                consecutive_failures: 0,
                avg_coverage: 0.0,
                avg_reverify_cost: 0.0,
                avg_model_cost_e4: 0.0,
                avg_wall_ms: 0.0,
                maturity: PlanMaturity::Candidate,
                drift_resets: 0,
                recent_outcomes: Vec::new(),
                last_updated_ms: 0,
            },
        };

        // Reconstruct BOCPD on recent history before pushing the newest observation.
        let mut bocpd = rec.rebuild_bocpd();
        let drift_detected = bocpd.push(success);

        rec.recent_outcomes.push(success);
        if rec.recent_outcomes.len() > RECENT_OUTCOMES_CAP {
            let drop_n = rec.recent_outcomes.len() - RECENT_OUTCOMES_CAP;
            rec.recent_outcomes.drain(0..drop_n);
        }

        if drift_detected {
            rec.success_count *= DRIFT_RETAIN_RATIO;
            rec.failure_count *= DRIFT_RETAIN_RATIO;
            rec.drift_resets = rec.drift_resets.saturating_add(1);
        }

        if success {
            rec.success_count += 1.0;
            rec.consecutive_failures = 0;
            // Only refresh the stored template from a validated successful execution.
            rec.sanitized_plan = SanitizedPlanTemplate::from_plan(&rec.template_id, plan);
        } else {
            rec.failure_count += 1.0;
            rec.consecutive_failures = rec.consecutive_failures.saturating_add(1);
        }

        let prev_n = rec.total_runs as f64;
        rec.total_runs = rec.total_runs.saturating_add(1);
        let next_n = rec.total_runs as f64;
        rec.avg_coverage = (rec.avg_coverage * prev_n + coverage) / next_n;
        rec.avg_reverify_cost = (rec.avg_reverify_cost * prev_n + reverify_cost) / next_n;
        rec.avg_model_cost_e4 = (rec.avg_model_cost_e4 * prev_n + model_cost_e4 as f64) / next_n;
        rec.avg_wall_ms = (rec.avg_wall_ms * prev_n + wall_ms as f64) / next_n;
        rec.last_updated_ms = now_ms;

        let lower = rec.beta_lower_bound();
        if drift_detected || rec.consecutive_failures >= CONSECUTIVE_FAIL_FALLBACK {
            rec.maturity = PlanMaturity::DriftedFallback;
        } else if rec.total_runs >= MIN_PROMOTE_TRIALS
            && lower >= MATURE_BETA_LOWER_BOUND
            && (rec.maturity != PlanMaturity::DriftedFallback || success)
        {
            rec.maturity = PlanMaturity::MatureReusable;
        } else if rec.maturity != PlanMaturity::DriftedFallback {
            rec.maturity = PlanMaturity::Candidate;
        }

        Self::save(store, &rec)?;
        Ok(rec)
    }
}
