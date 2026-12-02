//! Strictly isolated what-if assumption simulation, sensitivity sweeps, and
//! bounded constrained optimization (`Scenario`).
//!
//! R2 & Epistemic Isolation Invariant:
//! - Every `ScenarioResult` is strictly tagged `EpistemicKind::Hypothesis` and
//!   `ScenarioIsolation::AssumptionOnly`.
//! - Persisted ONLY under `kscn` in `ComputeStore`.
//! - NEVER writes to `kclc`, `krev`, `DataGraph` (`ns < 14`), `ContextStore` (`ns = 14`),
//!   or `Resolve` (`r*`), and NEVER claims World causal discovery.

use std::collections::BTreeMap;

use pagesift_graph::resolve::EpistemicKind;
use pagesift_store::ComputeStore;
use serde::{Deserialize, Serialize};

use crate::ComputeError;
use crate::types::{NUMERIC_ZERO_EPS, PrecisionSpec};

// [策略] 敏感性网格扫描最小步数 2（保证至少包含上下界端点）
const MIN_SWEEP_STEPS: usize = 2;
// [策略] 敏感性网格扫描默认步数 5
const DEFAULT_SWEEP_STEPS: usize = 5;
// [推导] 中心有限差分求数值偏导数默认扰动步长 1e-5
const FINITE_DIFF_EPS: f64 = 1e-5;
// [策略] 约束优化投影梯度默认最大迭代次数 120
const DEFAULT_OPT_ITERS: usize = 120;
// [策略] 约束投影（Dykstra/alternating projection）单步最大修正轮数 16
const MAX_CONSTRAINT_PROJECTION_PASSES: usize = 16;

/// Explicit epistemic isolation marker ensuring scenarios cannot be mistaken for observed facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ScenarioIsolation {
    AssumptionOnly,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssumptionParam {
    pub name: String,
    pub base_value: f64,
    pub scenario_value: f64,
    pub bounds: (f64, f64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConstraintKind {
    Le,
    Ge,
    Eq,
}

/// Linear constraint `sum_i coeffs[i] * params[i] {<=, >=, ==} rhs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinearConstraint {
    pub coeffs: Vec<f64>,
    pub rhs: f64,
    pub kind: ConstraintKind,
}

/// Deterministic parametric what-if model evaluated over `base_values` and `assumptions`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "modelKind", rename_all = "camelCase")]
pub enum ScenarioModel {
    /// Output = base_value * sum_i (weight_i * (1 + param_i)^power_i)
    GrowthCompound {
        base_values: Vec<f64>,
        param_name: String,
        periods: u32,
    },
    /// Output_j = bias_j + sum_i coeff[j][i] * param_i + quad[j][i] * param_i^2
    LinearQuadratic {
        biases: Vec<f64>,
        linear_coeffs: Vec<Vec<f64>>,
        #[serde(default)]
        quad_coeffs: Vec<Vec<f64>>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SensitivitySpec {
    pub param_names: Vec<String>,
    pub grid_steps: usize,
    pub step_delta: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ObjectiveKind {
    MaximizeFirstOutput,
    MinimizeFirstOutput,
    MaximizeSum,
    MinimizeSum,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptimizationSpec {
    pub objective: ObjectiveKind,
    pub linear_constraints: Vec<LinearConstraint>,
    pub max_iters: usize,
    pub step_size: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScenarioRequest {
    pub scenario_id: String,
    pub base_calc_id: String,
    pub assumptions: Vec<AssumptionParam>,
    pub model: ScenarioModel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sweep: Option<SensitivitySpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub optimize: Option<OptimizationSpec>,
    pub precision: PrecisionSpec,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SensitivityEntry {
    pub param_name: String,
    pub local_partial_first_output: f64,
    pub grid_values: Vec<f64>,
    pub grid_first_outputs: Vec<f64>,
    pub min_output: f64,
    pub max_output: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptimizationResult {
    pub optimal_params: BTreeMap<String, f64>,
    pub objective_value: f64,
    pub outputs: Vec<f64>,
    pub iterations: usize,
    pub feasible: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScenarioResult {
    pub scenario_id: String,
    pub base_calc_id: String,
    /// Strictly `EpistemicKind::Hypothesis` — never observed fact.
    pub epistemic: EpistemicKind,
    /// Strictly `ScenarioIsolation::AssumptionOnly`.
    pub isolation: ScenarioIsolation,
    pub base_outputs: Vec<f64>,
    pub scenario_outputs: Vec<f64>,
    pub delta_vs_base: Vec<f64>,
    pub sensitivity: Vec<SensitivityEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub optimized: Option<OptimizationResult>,
}

/// Evaluate an isolated what-if scenario and persist ONLY under `kscn`.
pub fn evaluate_scenario(
    req: &ScenarioRequest,
    store: Option<&ComputeStore<'_>>,
) -> Result<ScenarioResult, ComputeError> {
    if req.scenario_id.trim().is_empty() {
        return Err(ComputeError::ScenarioIsolationViolation(
            "scenario_id must not be empty".to_owned(),
        ));
    }
    for p in &req.assumptions {
        if !p.base_value.is_finite()
            || !p.scenario_value.is_finite()
            || !p.bounds.0.is_finite()
            || !p.bounds.1.is_finite()
            || p.bounds.0 > p.bounds.1
        {
            return Err(ComputeError::InvalidInput(format!(
                "invalid assumption bounds or value for '{}'",
                p.name
            )));
        }
        if p.scenario_value < p.bounds.0 - req.precision.abs_tol
            || p.scenario_value > p.bounds.1 + req.precision.abs_tol
        {
            return Err(ComputeError::InvalidInput(format!(
                "assumption '{}' value {} outside bounds [{}, {}]",
                p.name, p.scenario_value, p.bounds.0, p.bounds.1
            )));
        }
    }

    let base_map: BTreeMap<String, f64> = req
        .assumptions
        .iter()
        .map(|a| (a.name.clone(), a.base_value))
        .collect();
    let scen_map: BTreeMap<String, f64> = req
        .assumptions
        .iter()
        .map(|a| (a.name.clone(), a.scenario_value))
        .collect();

    let base_outputs = eval_model(&req.model, &req.assumptions, &base_map)?;
    let scenario_outputs = eval_model(&req.model, &req.assumptions, &scen_map)?;
    let delta_vs_base: Vec<f64> = scenario_outputs
        .iter()
        .zip(&base_outputs)
        .map(|(s, b)| s - b)
        .collect();

    let sensitivity = if let Some(spec) = &req.sweep {
        run_sensitivity_sweep(&req.model, &req.assumptions, &scen_map, spec)?
    } else {
        Vec::new()
    };

    let optimized = if let Some(opt) = &req.optimize {
        Some(run_projected_optimization(
            &req.model,
            &req.assumptions,
            opt,
            &req.precision,
        )?)
    } else {
        None
    };

    let result = ScenarioResult {
        scenario_id: req.scenario_id.clone(),
        base_calc_id: req.base_calc_id.clone(),
        epistemic: EpistemicKind::Hypothesis,
        isolation: ScenarioIsolation::AssumptionOnly,
        base_outputs,
        scenario_outputs,
        delta_vs_base,
        sensitivity,
        optimized,
    };

    if result.epistemic != EpistemicKind::Hypothesis
        || result.isolation != ScenarioIsolation::AssumptionOnly
    {
        return Err(ComputeError::ScenarioIsolationViolation(
            "scenario result violated Hypothesis / AssumptionOnly invariant".to_owned(),
        ));
    }

    if let Some(st) = store {
        let bytes = serde_json::to_vec(&result)
            .map_err(|e| ComputeError::InvalidInput(format!("serialize ScenarioResult: {e}")))?;
        // Ironclad isolation: ONLY persist under `kscn`, NEVER `kclc` or `DataGraph`.
        st.put_raw("kscn", &[&result.scenario_id], &bytes)?;
    }

    Ok(result)
}

/// Load an isolated scenario snapshot from `kscn`.
pub fn load_scenario(
    store: &ComputeStore<'_>,
    scenario_id: &str,
) -> Result<Option<ScenarioResult>, ComputeError> {
    let Some(raw) = store.get_raw("kscn", &[scenario_id])? else {
        return Ok(None);
    };
    let res: ScenarioResult = serde_json::from_slice(&raw)
        .map_err(|e| ComputeError::InvalidInput(format!("decode kscn: {e}")))?;
    if res.epistemic != EpistemicKind::Hypothesis
        || res.isolation != ScenarioIsolation::AssumptionOnly
    {
        return Err(ComputeError::ScenarioIsolationViolation(
            "stored scenario lacks Hypothesis / AssumptionOnly tag".to_owned(),
        ));
    }
    Ok(Some(res))
}

fn eval_model(
    model: &ScenarioModel,
    params: &[AssumptionParam],
    values: &BTreeMap<String, f64>,
) -> Result<Vec<f64>, ComputeError> {
    match model {
        ScenarioModel::GrowthCompound {
            base_values,
            param_name,
            periods,
        } => {
            let g = values.get(param_name).copied().unwrap_or(0.0);
            let factor = (1.0 + g).powi(*periods as i32);
            if !factor.is_finite() {
                return Err(ComputeError::NonFiniteResult(
                    "Scenario GrowthCompound".to_owned(),
                ));
            }
            let mut out = Vec::with_capacity(base_values.len());
            for &b in base_values {
                let y = b * factor;
                if !y.is_finite() {
                    return Err(ComputeError::NonFiniteResult("Scenario output".to_owned()));
                }
                out.push(y);
            }
            Ok(out)
        }
        ScenarioModel::LinearQuadratic {
            biases,
            linear_coeffs,
            quad_coeffs,
        } => {
            let p_vec: Vec<f64> = params
                .iter()
                .map(|p| values.get(&p.name).copied().unwrap_or(p.scenario_value))
                .collect();
            let mut out = Vec::with_capacity(biases.len());
            for (j, &bias) in biases.iter().enumerate() {
                let mut acc = bias;
                if let Some(lin) = linear_coeffs.get(j) {
                    for (pv, c) in p_vec.iter().zip(lin.iter()) {
                        acc += pv * c;
                    }
                }
                if let Some(quad) = quad_coeffs.get(j) {
                    for (pv, q) in p_vec.iter().zip(quad.iter()) {
                        acc += q * pv * pv;
                    }
                }
                if !acc.is_finite() {
                    return Err(ComputeError::NonFiniteResult(
                        "Scenario LinearQuadratic".to_owned(),
                    ));
                }
                out.push(acc);
            }
            Ok(out)
        }
    }
}

fn run_sensitivity_sweep(
    model: &ScenarioModel,
    params: &[AssumptionParam],
    anchor: &BTreeMap<String, f64>,
    spec: &SensitivitySpec,
) -> Result<Vec<SensitivityEntry>, ComputeError> {
    let steps = if spec.grid_steps == 0 {
        DEFAULT_SWEEP_STEPS
    } else {
        spec.grid_steps.max(MIN_SWEEP_STEPS)
    };
    let mut entries = Vec::new();
    let targets: Vec<&AssumptionParam> = if spec.param_names.is_empty() {
        params.iter().collect()
    } else {
        params
            .iter()
            .filter(|p| spec.param_names.contains(&p.name))
            .collect()
    };

    for param in targets {
        let (lo, hi) = param.bounds;
        let center = anchor
            .get(&param.name)
            .copied()
            .unwrap_or(param.scenario_value);
        let h = if spec.step_delta > 0.0 && spec.step_delta.is_finite() {
            spec.step_delta
        } else {
            FINITE_DIFF_EPS
        };

        let mut plus = anchor.clone();
        plus.insert(param.name.clone(), (center + h).min(hi));
        let mut minus = anchor.clone();
        minus.insert(param.name.clone(), (center - h).max(lo));
        let y_plus = eval_model(model, params, &plus)?
            .first()
            .copied()
            .unwrap_or(0.0);
        let y_minus = eval_model(model, params, &minus)?
            .first()
            .copied()
            .unwrap_or(0.0);
        let span = plus[&param.name] - minus[&param.name];
        let local_partial = if span.abs() > NUMERIC_ZERO_EPS {
            (y_plus - y_minus) / span
        } else {
            0.0
        };

        let mut grid_values = Vec::with_capacity(steps);
        let mut grid_first_outputs = Vec::with_capacity(steps);
        let mut min_out = f64::INFINITY;
        let mut max_out = f64::NEG_INFINITY;
        for s in 0..steps {
            let t = s as f64 / (steps - 1) as f64;
            let v = lo + t * (hi - lo);
            let mut probe = anchor.clone();
            probe.insert(param.name.clone(), v);
            let y = eval_model(model, params, &probe)?
                .first()
                .copied()
                .unwrap_or(0.0);
            min_out = min_out.min(y);
            max_out = max_out.max(y);
            grid_values.push(v);
            grid_first_outputs.push(y);
        }

        entries.push(SensitivityEntry {
            param_name: param.name.clone(),
            local_partial_first_output: local_partial,
            grid_values,
            grid_first_outputs,
            min_output: min_out,
            max_output: max_out,
        });
    }
    Ok(entries)
}

fn eval_objective(kind: ObjectiveKind, outputs: &[f64]) -> f64 {
    match kind {
        ObjectiveKind::MaximizeFirstOutput => outputs.first().copied().unwrap_or(0.0),
        ObjectiveKind::MinimizeFirstOutput => -outputs.first().copied().unwrap_or(0.0),
        ObjectiveKind::MaximizeSum => outputs.iter().sum::<f64>(),
        ObjectiveKind::MinimizeSum => -outputs.iter().sum::<f64>(),
    }
}

fn project_onto_feasible(
    x: &mut [f64],
    params: &[AssumptionParam],
    constraints: &[LinearConstraint],
) {
    for _ in 0..MAX_CONSTRAINT_PROJECTION_PASSES {
        for (xi, p) in x.iter_mut().zip(params) {
            *xi = xi.clamp(p.bounds.0, p.bounds.1);
        }
        for c in constraints {
            let dot: f64 = c.coeffs.iter().zip(x.iter()).map(|(a, b)| a * b).sum();
            let norm_sq: f64 = c.coeffs.iter().map(|a| a * a).sum();
            if norm_sq <= NUMERIC_ZERO_EPS {
                continue;
            }
            let violation = match c.kind {
                ConstraintKind::Le if dot > c.rhs => dot - c.rhs,
                ConstraintKind::Ge if dot < c.rhs => dot - c.rhs,
                ConstraintKind::Eq => dot - c.rhs,
                _ => 0.0,
            };
            if violation.abs() > NUMERIC_ZERO_EPS {
                let scale = violation / norm_sq;
                for (xi, ai) in x.iter_mut().zip(&c.coeffs) {
                    *xi -= scale * ai;
                }
            }
        }
        for (xi, p) in x.iter_mut().zip(params) {
            *xi = xi.clamp(p.bounds.0, p.bounds.1);
        }
    }
}

fn is_feasible(
    x: &[f64],
    params: &[AssumptionParam],
    constraints: &[LinearConstraint],
    tol: f64,
) -> bool {
    for (xi, p) in x.iter().zip(params) {
        if *xi < p.bounds.0 - tol || *xi > p.bounds.1 + tol {
            return false;
        }
    }
    for c in constraints {
        let dot: f64 = c.coeffs.iter().zip(x.iter()).map(|(a, b)| a * b).sum();
        let ok = match c.kind {
            ConstraintKind::Le => dot <= c.rhs + tol,
            ConstraintKind::Ge => dot >= c.rhs - tol,
            ConstraintKind::Eq => (dot - c.rhs).abs() <= tol,
        };
        if !ok {
            return false;
        }
    }
    true
}

fn run_projected_optimization(
    model: &ScenarioModel,
    params: &[AssumptionParam],
    opt: &OptimizationSpec,
    precision: &PrecisionSpec,
) -> Result<OptimizationResult, ComputeError> {
    if params.is_empty() {
        return Err(ComputeError::InvalidInput(
            "optimization requires >= 1 AssumptionParam".to_owned(),
        ));
    }
    let max_iters = if opt.max_iters == 0 {
        DEFAULT_OPT_ITERS
    } else {
        opt.max_iters
    };
    let lr = if opt.step_size > 0.0 && opt.step_size.is_finite() {
        opt.step_size
    } else {
        // [策略] 默认投影梯度步长 0.05（配合标准化盒约束参数稳定步进）
        0.05
    };

    let mut x: Vec<f64> = params.iter().map(|p| p.scenario_value).collect();
    project_onto_feasible(&mut x, params, &opt.linear_constraints);

    let to_map = |vec: &[f64]| -> BTreeMap<String, f64> {
        params
            .iter()
            .zip(vec.iter())
            .map(|(p, &v)| (p.name.clone(), v))
            .collect()
    };

    let mut best_x = x.clone();
    let mut best_outputs = eval_model(model, params, &to_map(&best_x))?;
    let mut best_obj = eval_objective(opt.objective, &best_outputs);
    let mut iters_done = 0;

    for iter in 0..max_iters {
        iters_done = iter + 1;
        let mut grad = vec![0.0; params.len()];
        for i in 0..params.len() {
            let mut x_plus = x.clone();
            let mut x_minus = x.clone();
            let span = (params[i].bounds.1 - params[i].bounds.0).max(FINITE_DIFF_EPS);
            let h = (FINITE_DIFF_EPS * span).max(FINITE_DIFF_EPS);
            x_plus[i] = (x[i] + h).min(params[i].bounds.1);
            x_minus[i] = (x[i] - h).max(params[i].bounds.0);
            let dx = x_plus[i] - x_minus[i];
            if dx.abs() > NUMERIC_ZERO_EPS {
                let fp =
                    eval_objective(opt.objective, &eval_model(model, params, &to_map(&x_plus))?);
                let fm = eval_objective(
                    opt.objective,
                    &eval_model(model, params, &to_map(&x_minus))?,
                );
                grad[i] = (fp - fm) / dx;
            }
        }

        let mut cand = x.clone();
        for (c, g) in cand.iter_mut().zip(&grad) {
            *c += lr * *g;
        }
        project_onto_feasible(&mut cand, params, &opt.linear_constraints);

        let cand_outputs = eval_model(model, params, &to_map(&cand))?;
        let cand_obj = eval_objective(opt.objective, &cand_outputs);
        let step_norm = cand
            .iter()
            .zip(&x)
            .map(|(a, b)| (a - b).powi(2))
            .sum::<f64>()
            .sqrt();

        x = cand;
        if cand_obj > best_obj {
            best_obj = cand_obj;
            best_x = x.clone();
            best_outputs = cand_outputs;
        }
        if step_norm <= precision.abs_tol {
            break;
        }
    }

    let feas_tol = precision.abs_tol.max(FINITE_DIFF_EPS);
    let feasible = is_feasible(&best_x, params, &opt.linear_constraints, feas_tol);
    let signed_obj = match opt.objective {
        ObjectiveKind::MinimizeFirstOutput | ObjectiveKind::MinimizeSum => -best_obj,
        _ => best_obj,
    };

    Ok(OptimizationResult {
        optimal_params: to_map(&best_x),
        objective_value: signed_obj,
        outputs: best_outputs,
        iterations: iters_done,
        feasible,
    })
}
