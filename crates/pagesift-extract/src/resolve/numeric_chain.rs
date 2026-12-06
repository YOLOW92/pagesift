//! Multi-step deterministic numeric derivation verification (`Sum`, `Difference`, `Ratio`,
//! `YoY`/`QoQ`/`MoM` growth rates) with unit/currency/billing-period alignment, zero/negative
//! base-period guards, propagated tolerance bounds, and Brier/ECE calibration helpers.

use pagesift_graph::context::KnowledgeUnit;
use pagesift_graph::norm::{MoneyPeriod, NormalizedValue};
use pagesift_graph::resolve::{
    EvidencePolarity, EvidenceRef, QuantitativeCheck, QuantitativeMismatchKind,
};
use serde::{Deserialize, Serialize};

use crate::resolve::evidence_eval::build_evidence_ref;
use crate::resolve::learn::{
    CalibratedPrediction, CalibrationQuality, MAX_ALLOWED_CALIB_BRIER, MAX_ALLOWED_CALIB_ECE,
    ResolveLearnState, evaluate_calibration_metrics,
};
pub use crate::resolve::numeric_parse::{
    extract_signed_quantities, verify_claim_numeric_derivation,
};
use crate::resolve::quant::{ExtractedQuantity, UnitDim};

// [推导] 零基期判定浮点下界 1e-9，防止除零或伪造无限增长率
const BASE_ZERO_EPS: f64 = 1e-9;
// [协议] 固定点标度因子 10_000（与 NormalizedValue 保持一致）
const SCALE_E4: f64 = 10_000.0;
// [策略] 多步推导最大允许步数 16，防止病态长链导致误差无限放大
const MAX_NUMERIC_CHAIN_STEPS: usize = 16;

/// Period basis for percentage growth rate derivations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GrowthBasis {
    YoY,
    QoQ,
    MoM,
    PeriodOverPeriod,
    GenericPercentChange,
}

/// Supported deterministic arithmetic derivation operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NumericOp {
    Sum,
    Difference,
    Ratio,
    GrowthRate { basis: GrowthBasis },
}

/// Operand in a multi-step numeric chain: either a grounded literal quantity or a prior step output.
#[derive(Debug, Clone, PartialEq)]
pub enum NumericOperand {
    Literal(ExtractedQuantity),
    StepOutput(usize),
}

/// Single step in a deterministic multi-step numeric derivation chain.
#[derive(Debug, Clone, PartialEq)]
pub struct NumericStep {
    pub label: String,
    pub op: NumericOp,
    pub operands: Vec<NumericOperand>,
}

/// Tolerance policy governing rounding acceptance and propagated step error bounds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NumericTolerance {
    /// Relative tolerance applied to arithmetic magnitudes (e.g. `0.001` = 0.1%).
    pub relative_tol: f64,
    /// Absolute tolerance floor for arithmetic comparisons.
    pub abs_tol: f64,
    /// Absolute tolerance in percentage points for reported growth rates (e.g. `0.15` pp).
    pub percent_point_tol: f64,
    /// Relative tolerance for reported ratio multiples (e.g. `0.02` = 2%).
    pub ratio_relative_tol: f64,
}

impl Default for NumericTolerance {
    fn default() -> Self {
        Self {
            // [策略] 加总/差值允许 0.1% 相对舍入误差与 1e-3 绝对容差
            relative_tol: 1e-3,
            abs_tol: 1e-3,
            // [策略] 增长率允许 0.15 个百分点舍入容差（例如 33.3% 匹配 33.333%）
            percent_point_tol: 0.15,
            // [策略] 倍数/比率允许 2% 相对舍入容差（例如 2.5x 匹配 2.48x）
            ratio_relative_tol: 0.02,
        }
    }
}

/// Complete specification of a multi-step numeric derivation check.
#[derive(Debug, Clone, PartialEq)]
pub struct NumericChainSpec {
    pub steps: Vec<NumericStep>,
    pub claimed_output: ExtractedQuantity,
    pub tolerance: NumericTolerance,
}

/// Classification of multi-step numeric derivation check outcomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NumericChainStatus {
    Verified,
    ValueMismatch,
    UnitOrCurrencyMismatch,
    BillingPeriodMismatch,
    UnitOrPeriodUnspecified,
    InvalidBasePeriod,
    InvalidChainSpec,
}

impl NumericChainStatus {
    pub fn is_hard_refutation(self) -> bool {
        matches!(
            self,
            Self::ValueMismatch
                | Self::UnitOrCurrencyMismatch
                | Self::BillingPeriodMismatch
                | Self::InvalidBasePeriod
        )
    }

    pub fn to_mismatch_kind(self) -> QuantitativeMismatchKind {
        match self {
            Self::Verified => QuantitativeMismatchKind::Matched,
            Self::ValueMismatch | Self::InvalidBasePeriod | Self::InvalidChainSpec => {
                QuantitativeMismatchKind::ValueMismatch
            }
            Self::UnitOrCurrencyMismatch => QuantitativeMismatchKind::UnitOrCurrencyMismatch,
            Self::BillingPeriodMismatch => QuantitativeMismatchKind::BillingPeriodMismatch,
            Self::UnitOrPeriodUnspecified => QuantitativeMismatchKind::UnitOrPeriodUnspecified,
        }
    }
}

/// Intermediate evaluation record for one step in a multi-step chain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NumericStepResult {
    pub step_index: usize,
    pub label: String,
    pub op: NumericOp,
    pub value: f64,
    pub propagated_error: f64,
    pub unit_tag: String,
}

/// Auditable output of verifying a multi-step numeric derivation.
#[derive(Debug, Clone, PartialEq)]
pub struct NumericChainVerdict {
    pub status: NumericChainStatus,
    pub computed_value: Option<f64>,
    pub claimed_value: Option<f64>,
    pub tolerance_used: f64,
    pub step_results: Vec<NumericStepResult>,
    pub quantitative_check: QuantitativeCheck,
    pub detail: String,
}

/// Mutable claim-check state passed from `check.rs` into [`apply_claim_numeric_chain`].
pub(crate) struct ClaimNumericState<'a> {
    pub any_temporal_stale: bool,
    pub supporting: &'a mut Vec<EvidenceRef>,
    pub refuting: &'a mut Vec<EvidenceRef>,
    pub quantitative_valid: &'a mut Option<bool>,
    pub quantitative_check: &'a mut Option<QuantitativeCheck>,
    pub any_quant_unspecified: &'a mut bool,
    pub max_support_score: &'a mut f32,
    pub reasons: &'a mut Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
enum QuantityDomain {
    Money {
        currency: String,
        period: MoneyPeriod,
    },
    Dimension(UnitDim),
    UnitlessOrRatio,
    NamedUnit(String),
}

impl QuantityDomain {
    fn tag(&self) -> String {
        match self {
            Self::Money { currency, period } => format!("money:{currency}:{period:?}"),
            Self::Dimension(d) => format!("dim:{d:?}"),
            Self::UnitlessOrRatio => "ratio".to_owned(),
            Self::NamedUnit(u) => format!("unit:{u}"),
        }
    }
}

#[derive(Debug, Clone)]
struct EvalQuantity {
    scalar: f64,
    error_bound: f64,
    domain: QuantityDomain,
    raw_value: NormalizedValue,
}

/// Execute a deterministic multi-step numeric derivation verification with strict unit/currency/period
/// alignment, zero/negative base-period protection, and error-bound propagation.
pub fn verify_numeric_chain(spec: &NumericChainSpec) -> NumericChainVerdict {
    if spec.steps.is_empty() || spec.steps.len() > MAX_NUMERIC_CHAIN_STEPS {
        return fail_verdict(
            NumericChainStatus::InvalidChainSpec,
            None,
            quantity_scalar(&spec.claimed_output),
            0.0,
            Vec::new(),
            Some(spec.claimed_output.value.clone()),
            None,
            format!(
                "invalid numeric chain step count: {} (expected 1..={MAX_NUMERIC_CHAIN_STEPS})",
                spec.steps.len()
            ),
        );
    }

    let mut evaluated: Vec<EvalQuantity> = Vec::with_capacity(spec.steps.len());
    let mut step_results: Vec<NumericStepResult> = Vec::with_capacity(spec.steps.len());

    for (idx, step) in spec.steps.iter().enumerate() {
        let mut ops: Vec<EvalQuantity> = Vec::with_capacity(step.operands.len());
        for operand in &step.operands {
            match operand {
                NumericOperand::Literal(q) => {
                    let Some(eq) = to_eval_quantity(q, spec.tolerance) else {
                        return fail_verdict(
                            NumericChainStatus::InvalidChainSpec,
                            None,
                            quantity_scalar(&spec.claimed_output),
                            0.0,
                            step_results,
                            Some(spec.claimed_output.value.clone()),
                            None,
                            format!(
                                "step {idx} ('{}') has non-finite literal operand",
                                step.label
                            ),
                        );
                    };
                    ops.push(eq);
                }
                NumericOperand::StepOutput(ref_idx) => {
                    let Some(prev) = evaluated.get(*ref_idx) else {
                        return fail_verdict(
                            NumericChainStatus::InvalidChainSpec,
                            None,
                            quantity_scalar(&spec.claimed_output),
                            0.0,
                            step_results,
                            Some(spec.claimed_output.value.clone()),
                            None,
                            format!(
                                "step {idx} ('{}') references invalid step index {ref_idx}",
                                step.label
                            ),
                        );
                    };
                    ops.push(prev.clone());
                }
            }
        }

        let step_out = match eval_single_step(idx, step, &ops) {
            Ok(out) => out,
            Err((status, msg)) => {
                return fail_verdict(
                    status,
                    None,
                    quantity_scalar(&spec.claimed_output),
                    0.0,
                    step_results,
                    Some(spec.claimed_output.value.clone()),
                    ops.first().map(|o| o.raw_value.clone()),
                    msg,
                );
            }
        };

        step_results.push(NumericStepResult {
            step_index: idx,
            label: step.label.clone(),
            op: step.op,
            value: step_out.scalar,
            propagated_error: step_out.error_bound,
            unit_tag: step_out.domain.tag(),
        });
        evaluated.push(step_out);
    }

    let final_eval = evaluated.last().expect("non-empty steps verified above");
    let final_op = spec.steps.last().expect("non-empty steps").op;
    let Some(claimed_eval) = to_eval_quantity(&spec.claimed_output, spec.tolerance) else {
        return fail_verdict(
            NumericChainStatus::InvalidChainSpec,
            Some(final_eval.scalar),
            None,
            0.0,
            step_results,
            Some(spec.claimed_output.value.clone()),
            Some(final_eval.raw_value.clone()),
            "claimed output scalar is non-finite".to_owned(),
        );
    };

    if let Err((status, msg)) = check_domain_compat(&claimed_eval.domain, &final_eval.domain) {
        return fail_verdict(
            status,
            Some(final_eval.scalar),
            Some(claimed_eval.scalar),
            0.0,
            step_results,
            Some(spec.claimed_output.value.clone()),
            Some(final_eval.raw_value.clone()),
            format!("output unit/period mismatch: {msg}"),
        );
    }

    let mag = final_eval
        .scalar
        .abs()
        .max(claimed_eval.scalar.abs())
        .max(1.0);
    let base_tol = match final_op {
        NumericOp::GrowthRate { .. } => spec
            .tolerance
            .percent_point_tol
            .max(mag * spec.tolerance.relative_tol),
        NumericOp::Ratio => spec
            .tolerance
            .abs_tol
            .max(mag * spec.tolerance.ratio_relative_tol),
        NumericOp::Sum | NumericOp::Difference => spec
            .tolerance
            .abs_tol
            .max(mag * spec.tolerance.relative_tol),
    };
    let tol = base_tol + final_eval.error_bound;
    let diff = (claimed_eval.scalar - final_eval.scalar).abs();

    if diff <= tol {
        let detail = format!(
            "numeric_chain_verified:{:?} computed={:.4} claimed={:.4} tol={:.4}",
            final_op, final_eval.scalar, claimed_eval.scalar, tol
        );
        NumericChainVerdict {
            status: NumericChainStatus::Verified,
            computed_value: Some(final_eval.scalar),
            claimed_value: Some(claimed_eval.scalar),
            tolerance_used: tol,
            step_results,
            quantitative_check: QuantitativeCheck {
                kind: QuantitativeMismatchKind::Matched,
                claimed_value: Some(spec.claimed_output.value.clone()),
                observed_value: Some(final_eval.raw_value.clone()),
                detail: detail.clone(),
            },
            detail,
        }
    } else {
        let detail = format!(
            "numeric_chain_mismatch:{:?} claimed={:.4} expected={:.4} diff={:.4} tol={:.4}",
            final_op, claimed_eval.scalar, final_eval.scalar, diff, tol
        );
        fail_verdict(
            NumericChainStatus::ValueMismatch,
            Some(final_eval.scalar),
            Some(claimed_eval.scalar),
            tol,
            step_results,
            Some(spec.claimed_output.value.clone()),
            Some(final_eval.raw_value.clone()),
            detail,
        )
    }
}

/// Thin claim-level adapter called by `check.rs`. Returns `true` on deterministic refutation.
pub(crate) fn apply_claim_numeric_chain(
    claim_text: &str,
    candidate_units: &[(&KnowledgeUnit, bool)],
    st: ClaimNumericState<'_>,
) -> bool {
    let ev_texts: Vec<&str> = candidate_units
        .iter()
        .map(|(u, _)| u.text.as_str())
        .collect();
    let Some(verdict) = verify_claim_numeric_derivation(claim_text, &ev_texts) else {
        return false;
    };

    if verdict.status.is_hard_refutation() {
        *st.quantitative_valid = Some(false);
        *st.quantitative_check = Some(verdict.quantitative_check);
        st.reasons.push(verdict.detail.clone());
        if let Some((u, cited)) = candidate_units.first()
            && !st.refuting.iter().any(|r| r.unit_id == u.unit_id)
        {
            st.refuting.push(build_evidence_ref(
                u,
                EvidencePolarity::Refutes,
                *cited,
                pagesift_graph::compact_excerpt(&u.text, 220),
                verdict.detail,
            ));
        }
        return true;
    }

    if verdict.status == NumericChainStatus::UnitOrPeriodUnspecified {
        *st.any_quant_unspecified = true;
        if st.quantitative_check.is_none() {
            *st.quantitative_check = Some(verdict.quantitative_check);
        }
        st.reasons.push(verdict.detail);
        return false;
    }

    if verdict.status == NumericChainStatus::Verified {
        // A verified multi-step derivation (e.g. `25% YoY` computed from `$80M` and `$100M`, or
        // `$150` summed from `$90` and `$60`) supersedes naive 1-to-1 single-quantity mismatches
        // between the derived output and an individual raw operand in the same evidence unit.
        st.refuting
            .retain(|r| !is_naive_single_operand_mismatch(&r.match_reason));
        st.reasons.retain(|r| !is_naive_single_operand_mismatch(r));
        *st.quantitative_valid = Some(true);
        *st.quantitative_check = Some(verdict.quantitative_check);
        st.reasons.push(verdict.detail.clone());
        if !st.any_temporal_stale
            && st.supporting.is_empty()
            && st.refuting.is_empty()
            && !candidate_units.is_empty()
        {
            for &(u, cited) in candidate_units.iter().take(2) {
                if !extract_signed_quantities(&u.text).is_empty() {
                    *st.max_support_score = (*st.max_support_score).max(0.85);
                    st.supporting.push(build_evidence_ref(
                        u,
                        EvidencePolarity::Supports,
                        cited,
                        pagesift_graph::compact_excerpt(&u.text, 220),
                        format!("numeric_chain_grounded:{}", verdict.detail),
                    ));
                }
            }
        }
    }
    false
}

fn is_naive_single_operand_mismatch(reason: &str) -> bool {
    reason.starts_with("unit/currency mismatch:")
        || reason.starts_with("unit dimension mismatch:")
        || reason.starts_with("monetary amount mismatch:")
        || reason.starts_with("quantity value mismatch:")
        || reason.starts_with("value mismatch:")
}

/// Thin claim-level calibration adapter called by `check.rs` (records gate-failure reasons).
pub(crate) fn predict_calibrated_into(
    learn: &mut ResolveLearnState,
    domain: &str,
    claim_kind: &str,
    raw_score: f32,
    request_learn_enabled: bool,
    reasons: &mut Vec<String>,
) -> Option<f32> {
    let pred =
        predict_calibrated_support(learn, domain, claim_kind, raw_score, request_learn_enabled);
    if pred.probability.is_none()
        && let Some(r) = pred.abstain_reason
        && r.starts_with("calibration_gate_failed:")
    {
        reasons.push(r);
    }
    pred.probability
}

/// Thin delegation helper to perform domain-stratified calibration prediction with Brier/ECE validation.
pub fn predict_calibrated_support(
    learn: &mut ResolveLearnState,
    domain: &str,
    claim_kind: &str,
    raw_score: f32,
    request_learn_enabled: bool,
) -> CalibratedPrediction {
    learn.predict(domain, claim_kind, raw_score, request_learn_enabled)
}

/// Validate a batch of predicted probabilities and binary ground-truth labels against Brier & ECE thresholds.
pub fn validate_calibration_batch(
    domain_bucket: &str,
    probs: &[f64],
    ys: &[bool],
    max_brier: Option<f64>,
    max_ece: Option<f64>,
) -> Option<CalibrationQuality> {
    let (brier_score, bins, ece) = evaluate_calibration_metrics(probs, ys)?;
    let brier_cap = max_brier.unwrap_or(MAX_ALLOWED_CALIB_BRIER);
    let ece_cap = max_ece.unwrap_or(MAX_ALLOWED_CALIB_ECE);
    let passed =
        brier_score.is_finite() && ece.is_finite() && brier_score <= brier_cap && ece <= ece_cap;
    Some(CalibrationQuality {
        domain_bucket: domain_bucket.to_owned(),
        sample_count: probs.len(),
        brier_score,
        ece,
        bin_count: bins.len(),
        passed,
    })
}

pub(crate) fn check_same_domain(a: &ExtractedQuantity, b: &ExtractedQuantity) -> bool {
    let tol = NumericTolerance::default();
    let (Some(ea), Some(eb)) = (to_eval_quantity(a, tol), to_eval_quantity(b, tol)) else {
        return false;
    };
    check_domain_compat(&ea.domain, &eb.domain).is_ok()
}

pub(crate) fn quantity_scalar(q: &ExtractedQuantity) -> Option<f64> {
    let s = q.base_scalar.or(match &q.value {
        NormalizedValue::Money { amount_e4, .. } => Some(*amount_e4 as f64 / SCALE_E4),
        NormalizedValue::Number { value_e4, .. } => Some(*value_e4 as f64 / SCALE_E4),
        _ => None,
    })?;
    s.is_finite().then_some(s)
}

fn eval_single_step(
    step_idx: usize,
    step: &NumericStep,
    ops: &[EvalQuantity],
) -> Result<EvalQuantity, (NumericChainStatus, String)> {
    match step.op {
        NumericOp::Sum => {
            if ops.len() < 2 {
                return Err((
                    NumericChainStatus::InvalidChainSpec,
                    format!("step {step_idx} Sum requires >= 2 operands"),
                ));
            }
            let mut domain = ops[0].domain.clone();
            let mut total = ops[0].scalar;
            let mut err = ops[0].error_bound;
            for op in &ops[1..] {
                domain = check_domain_compat(&domain, &op.domain)?;
                total += op.scalar;
                err += op.error_bound;
            }
            Ok(make_eval_quantity(total, err, domain))
        }
        NumericOp::Difference => {
            if ops.len() != 2 {
                return Err((
                    NumericChainStatus::InvalidChainSpec,
                    format!("step {step_idx} Difference requires exactly 2 operands"),
                ));
            }
            let domain = check_domain_compat(&ops[0].domain, &ops[1].domain)?;
            Ok(make_eval_quantity(
                ops[0].scalar - ops[1].scalar,
                ops[0].error_bound + ops[1].error_bound,
                domain,
            ))
        }
        NumericOp::Ratio => {
            if ops.len() != 2 {
                return Err((
                    NumericChainStatus::InvalidChainSpec,
                    format!("step {step_idx} Ratio requires exactly 2 operands"),
                ));
            }
            let _ = check_domain_compat(&ops[0].domain, &ops[1].domain)?;
            let denom = ops[1].scalar;
            if denom.abs() <= BASE_ZERO_EPS {
                return Err((
                    NumericChainStatus::InvalidBasePeriod,
                    "zero_denominator_ratio_undefined".to_owned(),
                ));
            }
            let ratio = ops[0].scalar / denom;
            let num_rel = if ops[0].scalar.abs() > BASE_ZERO_EPS {
                ops[0].error_bound / ops[0].scalar.abs()
            } else {
                0.0
            };
            let err = ratio.abs() * (num_rel + ops[1].error_bound / denom.abs());
            Ok(make_eval_quantity(
                ratio,
                err,
                QuantityDomain::UnitlessOrRatio,
            ))
        }
        NumericOp::GrowthRate { basis } => {
            if ops.len() != 2 {
                return Err((
                    NumericChainStatus::InvalidChainSpec,
                    format!("step {step_idx} GrowthRate requires [base, current] operands"),
                ));
            }
            let _ = check_domain_compat(&ops[0].domain, &ops[1].domain)?;
            let base = ops[0].scalar;
            let current = ops[1].scalar;
            if base.abs() <= BASE_ZERO_EPS {
                return Err((
                    NumericChainStatus::InvalidBasePeriod,
                    format!("zero_base_period_growth_undefined:{basis:?}"),
                ));
            }
            if base < 0.0 {
                return Err((
                    NumericChainStatus::InvalidBasePeriod,
                    format!("negative_base_period_growth_invalid:{basis:?}:base={base:.4}"),
                ));
            }
            let pct = ((current - base) / base) * 100.0;
            let err = 100.0
                * (ops[1].error_bound / base + current.abs() * ops[0].error_bound / (base * base));
            Ok(make_eval_quantity(
                pct,
                err,
                QuantityDomain::Dimension(UnitDim::Percent),
            ))
        }
    }
}

fn check_domain_compat(
    a: &QuantityDomain,
    b: &QuantityDomain,
) -> Result<QuantityDomain, (NumericChainStatus, String)> {
    match (a, b) {
        (
            QuantityDomain::Money {
                currency: c1,
                period: p1,
            },
            QuantityDomain::Money {
                currency: c2,
                period: p2,
            },
        ) => {
            if c1 != "UNKNOWN" && c2 != "UNKNOWN" && c1 != c2 {
                return Err((
                    NumericChainStatus::UnitOrCurrencyMismatch,
                    format!("currency mismatch: {c1} vs {c2}"),
                ));
            }
            if *p1 != MoneyPeriod::Unknown && *p2 != MoneyPeriod::Unknown && p1 != p2 {
                return Err((
                    NumericChainStatus::BillingPeriodMismatch,
                    format!("billing period mismatch: {p1:?} vs {p2:?}"),
                ));
            }
            if c1 != c2 || p1 != p2 {
                return Err((
                    NumericChainStatus::UnitOrPeriodUnspecified,
                    format!("unspecified currency/period: ({c1},{p1:?}) vs ({c2},{p2:?})"),
                ));
            }
            Ok(QuantityDomain::Money {
                currency: c1.clone(),
                period: *p1,
            })
        }
        (QuantityDomain::Dimension(d1), QuantityDomain::Dimension(d2)) if d1 == d2 => {
            Ok(QuantityDomain::Dimension(*d1))
        }
        (QuantityDomain::Dimension(d1), QuantityDomain::Dimension(d2)) => Err((
            NumericChainStatus::UnitOrCurrencyMismatch,
            format!("unit dimension mismatch: {d1:?} vs {d2:?}"),
        )),
        (QuantityDomain::UnitlessOrRatio, QuantityDomain::UnitlessOrRatio) => {
            Ok(QuantityDomain::UnitlessOrRatio)
        }
        (QuantityDomain::NamedUnit(u1), QuantityDomain::NamedUnit(u2)) if u1 == u2 => {
            Ok(QuantityDomain::NamedUnit(u1.clone()))
        }
        _ => Err((
            NumericChainStatus::UnitOrCurrencyMismatch,
            format!("incompatible quantity domains: {} vs {}", a.tag(), b.tag()),
        )),
    }
}

fn to_eval_quantity(q: &ExtractedQuantity, tol: NumericTolerance) -> Option<EvalQuantity> {
    let scalar = quantity_scalar(q)?;
    let domain = match &q.value {
        NormalizedValue::Money {
            currency, period, ..
        } => QuantityDomain::Money {
            currency: currency.clone(),
            period: *period,
        },
        NormalizedValue::Number { unit, .. } => {
            if let Some(dim) = q.canonical_unit_dim {
                QuantityDomain::Dimension(dim)
            } else if let Some(u) = unit {
                if u == "x" {
                    QuantityDomain::UnitlessOrRatio
                } else {
                    QuantityDomain::NamedUnit(u.clone())
                }
            } else {
                QuantityDomain::UnitlessOrRatio
            }
        }
        _ => return None,
    };
    Some(EvalQuantity {
        scalar,
        error_bound: scalar.abs() * (tol.relative_tol * 0.25),
        domain,
        raw_value: q.value.clone(),
    })
}

fn make_eval_quantity(scalar: f64, error_bound: f64, domain: QuantityDomain) -> EvalQuantity {
    let raw_value = match &domain {
        QuantityDomain::Money { currency, period } => NormalizedValue::Money {
            amount_e4: (scalar * SCALE_E4).round() as i64,
            currency: currency.clone(),
            period: *period,
            raw: format!("{scalar:.4} {currency}"),
        },
        QuantityDomain::Dimension(UnitDim::Percent) => NormalizedValue::Number {
            value_e4: (scalar * SCALE_E4).round() as i64,
            unit: Some("%".to_owned()),
            raw: format!("{scalar:.2}%"),
        },
        QuantityDomain::UnitlessOrRatio => NormalizedValue::Number {
            value_e4: (scalar * SCALE_E4).round() as i64,
            unit: Some("x".to_owned()),
            raw: format!("{scalar:.2}x"),
        },
        QuantityDomain::Dimension(d) => NormalizedValue::Number {
            value_e4: (scalar * SCALE_E4).round() as i64,
            unit: Some(format!("{d:?}")),
            raw: format!("{scalar:.4}"),
        },
        QuantityDomain::NamedUnit(u) => NormalizedValue::Number {
            value_e4: (scalar * SCALE_E4).round() as i64,
            unit: Some(u.clone()),
            raw: format!("{scalar:.4} {u}"),
        },
    };
    EvalQuantity {
        scalar,
        error_bound,
        domain,
        raw_value,
    }
}

#[allow(clippy::too_many_arguments)]
fn fail_verdict(
    status: NumericChainStatus,
    computed_value: Option<f64>,
    claimed_value: Option<f64>,
    tolerance_used: f64,
    step_results: Vec<NumericStepResult>,
    claimed_norm: Option<NormalizedValue>,
    observed_norm: Option<NormalizedValue>,
    detail: String,
) -> NumericChainVerdict {
    NumericChainVerdict {
        status,
        computed_value,
        claimed_value,
        tolerance_used,
        step_results,
        quantitative_check: QuantitativeCheck {
            kind: status.to_mismatch_kind(),
            claimed_value: claimed_norm,
            observed_value: observed_norm,
            detail: detail.clone(),
        },
        detail,
    }
}
