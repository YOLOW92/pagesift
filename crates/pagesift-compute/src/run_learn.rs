//! Standalone zero-Mesh delegated compute (`Run`) and adaptive precision /
//! error-margin conclusion-flip guard (`Learn`, persisted in `klrn`).

use std::collections::BTreeMap;
use std::time::Instant;

use pagesift_flow::ExecutionBudget;
use pagesift_store::ComputeStore;
use serde::{Deserialize, Serialize};

use crate::calc::{evaluate_calc, persist_calc_artifact};
use crate::recipe::{bind_recipe_requests, load_recipe};
use crate::types::{AlignedInputSeries, CalcArtifact, CalcRequest, PrecisionSpec};
use crate::{ComputeError, MeshFactsFetcher};

// [推导] 结论翻转风险阈值系数 2.0：当决策边界余量 <= 2 * 传播误差时自动升级为高精度路径
const CONCLUSION_FLIP_ERROR_MULTIPLIER: f64 = 2.0;
// [策略] 高精度升级后的收敛容差收紧系数 1e-12
const HIGH_PRECISION_TOL: f64 = 1e-12;
// [协议] f64 标量字节大小 8（用于估算执行内存需求是否超出 ExecutionBudget）
const F64_BYTES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExecutionPath {
    ExactScalar,
    BlockedTiled,
    HighPrecision,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunComputeRequest {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calc_request: Option<CalcRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe_version: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub recipe_bindings: BTreeMap<String, AlignedInputSeries>,
    #[serde(default)]
    pub remote_series_keys: Vec<String>,
    pub budget: ExecutionBudgetSnapshot,
    pub precision: PrecisionSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_threshold: Option<f64>,
}

/// Serializable snapshot mirroring `pagesift_flow::ExecutionBudget`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionBudgetSnapshot {
    pub max_cpu_threads: usize,
    pub memory_cap_bytes: usize,
    pub gpu_vram_cap_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
}

impl From<&ExecutionBudget> for ExecutionBudgetSnapshot {
    fn from(b: &ExecutionBudget) -> Self {
        Self {
            max_cpu_threads: b.max_cpu_threads,
            memory_cap_bytes: b.memory_cap_bytes,
            gpu_vram_cap_bytes: b.gpu_vram_cap_bytes,
            deadline_ms: b.deadline_ms,
        }
    }
}

impl ExecutionBudgetSnapshot {
    pub fn to_flow_budget(self) -> ExecutionBudget {
        ExecutionBudget::cpu_only(
            self.max_cpu_threads.max(1),
            self.memory_cap_bytes,
            self.deadline_ms,
        )
    }
}

/// Persisted adaptive precision & performance feedback record (`klrn`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LearnState {
    pub scope_id: String,
    pub runs: u64,
    pub precision_upgrades: u64,
    pub preferred_path: ExecutionPath,
    pub last_prop_error: f64,
    pub last_margin: Option<f64>,
    pub last_elapsed_us: u64,
}

impl LearnState {
    pub fn new(scope_id: impl Into<String>) -> Self {
        Self {
            scope_id: scope_id.into(),
            runs: 0,
            precision_upgrades: 0,
            preferred_path: ExecutionPath::ExactScalar,
            last_prop_error: 0.0,
            last_margin: None,
            last_elapsed_us: 0,
        }
    }
}

/// Execute a constrained delegated compute task (works standalone with `fetcher = None`).
pub fn execute_delegated_run(
    store: &ComputeStore<'_>,
    fetcher: Option<&dyn MeshFactsFetcher>,
    req: &RunComputeRequest,
) -> Result<(CalcArtifact, LearnState), ComputeError> {
    let started = Instant::now();
    let flow_budget = req.budget.to_flow_budget();
    let deadline = flow_budget.deadline_from(started);

    let mut calc_req = if let Some(cr) = &req.calc_request {
        cr.clone()
    } else if let Some(rid) = &req.recipe_id {
        let recipe = load_recipe(store, rid, req.recipe_version)?
            .ok_or_else(|| ComputeError::RecipeNotFound(rid.clone()))?;
        let mut reqs = bind_recipe_requests(&recipe, &req.recipe_bindings, &req.request_id)?;
        reqs.pop().ok_or_else(|| {
            ComputeError::IncompleteSeries(format!("recipe '{rid}' has empty dag_template"))
        })?
    } else {
        return Err(ComputeError::InvalidInput(
            "RunComputeRequest requires calc_request or recipe_id".to_owned(),
        ));
    };

    if !req.remote_series_keys.is_empty() {
        let Some(mesh_fetcher) = fetcher else {
            return Err(ComputeError::InvalidInput(
                "remote_series_keys requested without a MeshFactsFetcher".to_owned(),
            ));
        };
        let fetched = mesh_fetcher.fetch_aligned_series(
            store.tenant(),
            &req.remote_series_keys,
            &flow_budget,
        )?;
        calc_req.inputs.extend(fetched);
    }

    check_budget_limits(&calc_req, &flow_budget, deadline)?;

    let scope_id = calc_req.formula_id.clone();
    let mut learn =
        load_learn_state(store, &scope_id)?.unwrap_or_else(|| LearnState::new(&scope_id));

    calc_req.precision = req.precision;
    let mut artifact = evaluate_calc(&calc_req)?;

    let prop_error = max_propagated_error(&artifact);
    let margin = compute_decision_margin(&artifact, req.decision_threshold);
    let mut path = if calc_req
        .inputs
        .iter()
        .map(|s| s.points.len())
        .sum::<usize>()
        > 1024
    {
        ExecutionPath::BlockedTiled
    } else {
        ExecutionPath::ExactScalar
    };

    let flip_risk = match margin {
        Some(m) => m <= CONCLUSION_FLIP_ERROR_MULTIPLIER * prop_error,
        None => false,
    };

    if flip_risk || (!req.precision.allow_approximate && learn.precision_upgrades > 0) {
        // Conclusion-flip guard: upgrade to strict HighPrecision & re-evaluate without approximation.
        path = ExecutionPath::HighPrecision;
        calc_req.precision = PrecisionSpec {
            abs_tol: req.precision.abs_tol.min(HIGH_PRECISION_TOL),
            rel_tol: req.precision.rel_tol.min(HIGH_PRECISION_TOL),
            allow_approximate: false,
            max_conclusion_flip_risk: req.precision.max_conclusion_flip_risk,
        };
        check_budget_limits(&calc_req, &flow_budget, deadline)?;
        artifact = evaluate_calc(&calc_req)?;
        if flip_risk {
            learn.precision_upgrades = learn.precision_upgrades.saturating_add(1);
        }
    }

    persist_calc_artifact(store, &mut artifact)?;

    learn.runs = learn.runs.saturating_add(1);
    learn.preferred_path = path;
    learn.last_prop_error = prop_error;
    learn.last_margin = margin;
    learn.last_elapsed_us = started.elapsed().as_micros() as u64;
    persist_learn_state(store, &learn)?;

    Ok((artifact, learn))
}

fn check_budget_limits(
    req: &CalcRequest,
    budget: &ExecutionBudget,
    deadline: Option<Instant>,
) -> Result<(), ComputeError> {
    if let Some(dl) = deadline
        && Instant::now() > dl
    {
        return Err(ComputeError::BudgetExceeded(
            "compute execution deadline exceeded".to_owned(),
        ));
    }
    let point_count: usize = req.inputs.iter().map(|s| s.points.len()).sum();
    let mat_elems = match (&req.matrix_lhs, &req.matrix_rhs) {
        (Some(a), Some(b)) => a.len().saturating_add(b.len()),
        (Some(a), None) => a.len(),
        _ => 0,
    };
    let est_bytes = point_count
        .saturating_add(mat_elems)
        .saturating_mul(F64_BYTES);
    if est_bytes > budget.memory_cap_bytes {
        return Err(ComputeError::BudgetExceeded(format!(
            "estimated compute working set {est_bytes} bytes exceeds memory_cap_bytes {}",
            budget.memory_cap_bytes
        )));
    }
    Ok(())
}

fn max_propagated_error(art: &CalcArtifact) -> f64 {
    let mut max_err = 0.0f64;
    for se in art.std_errs.iter().flatten() {
        if se.is_finite() {
            max_err = max_err.max(*se);
        }
    }
    for iv in art.intervals.iter().flatten() {
        let half = 0.5 * (iv.1 - iv.0).abs();
        if half.is_finite() {
            max_err = max_err.max(half);
        }
    }
    max_err
}

fn compute_decision_margin(art: &CalcArtifact, threshold: Option<f64>) -> Option<f64> {
    if let Some(th) = threshold {
        let mut min_dist = f64::INFINITY;
        for &v in &art.values {
            min_dist = min_dist.min((v - th).abs());
        }
        return min_dist.is_finite().then_some(min_dist);
    }
    art.min_decision_margin
}

pub fn persist_learn_state(
    store: &ComputeStore<'_>,
    learn: &LearnState,
) -> Result<(), ComputeError> {
    let bytes = serde_json::to_vec(learn)
        .map_err(|e| ComputeError::InvalidInput(format!("serialize LearnState: {e}")))?;
    store.put_raw("klrn", &[&learn.scope_id], &bytes)?;
    Ok(())
}

pub fn load_learn_state(
    store: &ComputeStore<'_>,
    scope_id: &str,
) -> Result<Option<LearnState>, ComputeError> {
    let Some(raw) = store.get_raw("klrn", &[scope_id])? else {
        return Ok(None);
    };
    let l: LearnState = serde_json::from_slice(&raw)
        .map_err(|e| ComputeError::InvalidInput(format!("decode klrn: {e}")))?;
    Ok(Some(l))
}
