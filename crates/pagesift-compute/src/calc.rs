//! Deterministic evidence-native calculation operators (`Calc`), Taylor variance &
//! interval arithmetic error propagation, and `ComputeStore` persistence (`kclc`/`krev`/`kidx`).

use std::collections::BTreeSet;

use pagesift_graph::resolve::{EpistemicKind, EvidenceRef};
use pagesift_stat::Delta;
use pagesift_stat::moments::Moments;
use pagesift_stat::regress::RegressionSums;
use pagesift_stat::special::t_quantile;

use crate::ComputeError;
use crate::align::run_align_checks;
use crate::calc_ops::{
    ScalarSample, collect_cross_sectional, collect_weighted_samples, extract_point_sample,
    extract_regression_inputs,
};
pub use crate::calc_ops::{load_calc_artifact, make_series_point, persist_calc_artifact};
use crate::types::{
    CalcArtifact, CalcLineage, CalcOp, CalcRequest, ComputeData, ComputeUnit, MissingPolicy,
    NUMERIC_ZERO_EPS, env_fingerprint, short_id,
};

// [策略] 计算引擎方法版本号（公式/传播逻辑变更时递增，触发历史结论重验）
pub const CALC_METHOD_VERSION: &str = "compute-calc-v1";

fn check_finite(op: &str, v: f64) -> Result<f64, ComputeError> {
    if v.is_finite() {
        Ok(v)
    } else {
        Err(ComputeError::NonFiniteResult(op.to_owned()))
    }
}

fn check_interval_finite(op: &str, iv: (f64, f64)) -> Result<(f64, f64), ComputeError> {
    if iv.0.is_finite() && iv.1.is_finite() {
        Ok((iv.0.min(iv.1), iv.0.max(iv.1)))
    } else {
        Err(ComputeError::NonFiniteResult(op.to_owned()))
    }
}

fn propagate_add(
    a: ScalarSample,
    b: ScalarSample,
    corr: f64,
) -> Result<ScalarSample, ComputeError> {
    let val = check_finite("Add", a.val + b.val)?;
    let se = combine_taylor_var(1.0, a.se, 1.0, b.se, corr);
    let iv = match (a.iv, b.iv) {
        (Some((al, ah)), Some((bl, bh))) => Some(check_interval_finite("Add", (al + bl, ah + bh))?),
        (Some((al, ah)), None) => Some(check_interval_finite("Add", (al + b.val, ah + b.val))?),
        (None, Some((bl, bh))) => Some(check_interval_finite("Add", (a.val + bl, a.val + bh))?),
        (None, None) => None,
    };
    Ok(ScalarSample { val, se, iv })
}

fn propagate_sub(
    a: ScalarSample,
    b: ScalarSample,
    corr: f64,
) -> Result<ScalarSample, ComputeError> {
    let val = check_finite("Sub", a.val - b.val)?;
    let se = combine_taylor_var(1.0, a.se, -1.0, b.se, corr);
    let iv = match (a.iv, b.iv) {
        (Some((al, ah)), Some((bl, bh))) => Some(check_interval_finite("Sub", (al - bh, ah - bl))?),
        (Some((al, ah)), None) => Some(check_interval_finite("Sub", (al - b.val, ah - b.val))?),
        (None, Some((bl, bh))) => Some(check_interval_finite("Sub", (a.val - bh, a.val - bl))?),
        (None, None) => None,
    };
    Ok(ScalarSample { val, se, iv })
}

fn propagate_mul(
    a: ScalarSample,
    b: ScalarSample,
    corr: f64,
) -> Result<ScalarSample, ComputeError> {
    let val = check_finite("Mul", a.val * b.val)?;
    let se = combine_taylor_var(b.val, a.se, a.val, b.se, corr);
    let iv = match (a.iv, b.iv) {
        (Some((al, ah)), Some((bl, bh))) => Some(mul_intervals((al, ah), (bl, bh))?),
        (Some((al, ah)), None) => Some(mul_intervals((al, ah), (b.val, b.val))?),
        (None, Some((bl, bh))) => Some(mul_intervals((a.val, a.val), (bl, bh))?),
        (None, None) => None,
    };
    Ok(ScalarSample { val, se, iv })
}

fn propagate_div(
    a: ScalarSample,
    b: ScalarSample,
    corr: f64,
) -> Result<ScalarSample, ComputeError> {
    if b.val.abs() <= NUMERIC_ZERO_EPS {
        return Err(ComputeError::ZeroDenominator {
            op: "Div".to_owned(),
            denom: b.val,
        });
    }
    if let Some((bl, bh)) = b.iv
        && bl <= 0.0
        && bh >= 0.0
    {
        return Err(ComputeError::ZeroDenominator {
            op: "Div(interval)".to_owned(),
            denom: 0.0,
        });
    }
    let val = check_finite("Div", a.val / b.val)?;
    let da = 1.0 / b.val;
    let db = -a.val / (b.val * b.val);
    let se = combine_taylor_var(da, a.se, db, b.se, corr);
    let iv = match (a.iv, b.iv) {
        (Some((al, ah)), Some((bl, bh))) => Some(mul_intervals((al, ah), (1.0 / bh, 1.0 / bl))?),
        (Some((al, ah)), None) => Some(mul_intervals((al, ah), (1.0 / b.val, 1.0 / b.val))?),
        (None, Some((bl, bh))) => Some(mul_intervals((a.val, a.val), (1.0 / bh, 1.0 / bl))?),
        (None, None) => None,
    };
    Ok(ScalarSample { val, se, iv })
}

fn mul_intervals(a: (f64, f64), b: (f64, f64)) -> Result<(f64, f64), ComputeError> {
    let p = [a.0 * b.0, a.0 * b.1, a.1 * b.0, a.1 * b.1];
    let lo = p.iter().copied().fold(f64::INFINITY, f64::min);
    let hi = p.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    check_interval_finite("IntervalMul", (lo, hi))
}

fn scale_sample(mut smp: ScalarSample, factor: f64) -> Result<ScalarSample, ComputeError> {
    smp.val = check_finite("UnitScale", smp.val * factor)?;
    smp.se = match smp.se {
        Some(se) => Some(check_finite("UnitScale", se * factor.abs())?),
        None => None,
    };
    smp.iv = match smp.iv {
        Some((lo, hi)) => Some(check_interval_finite(
            "UnitScale",
            (lo * factor, hi * factor),
        )?),
        None => None,
    };
    Ok(smp)
}

fn combine_taylor_var(
    da: f64,
    se_a: Option<f64>,
    db: f64,
    se_b: Option<f64>,
    corr: f64,
) -> Option<f64> {
    let rho = corr.clamp(-1.0, 1.0);
    match (se_a, se_b) {
        (Some(sa), Some(sb)) => {
            let var = (da * sa).powi(2) + (db * sb).powi(2) + 2.0 * rho * da * db * sa * sb;
            Some(var.max(0.0).sqrt())
        }
        (Some(sa), None) => Some((da * sa).abs()),
        (None, Some(sb)) => Some((db * sb).abs()),
        (None, None) => None,
    }
}

/// Evaluate a deterministic evidence-native calculation request.
pub fn evaluate_calc(req: &CalcRequest) -> Result<CalcArtifact, ComputeError> {
    if req.calc_id.trim().is_empty() {
        return Err(ComputeError::InvalidInput(
            "calc_id cannot be empty".to_owned(),
        ));
    }

    let aligned_series = if !req.skip_align_check && !req.inputs.is_empty() {
        let report = run_align_checks(&req.inputs, &req.op);
        if !report.passed {
            return Err(ComputeError::AlignBlocked(report.blocking_issues));
        }
        report.normalized_series
    } else {
        req.inputs.clone()
    };

    let corr = if req.correlation.is_finite() {
        req.correlation.clamp(-1.0, 1.0)
    } else {
        0.0
    };

    let mut regression_s2 = None;
    let mut regression_dof = None;
    let mut min_decision_margin = None;
    let mut labels = Vec::new();
    let mut out_unit = aligned_series
        .first()
        .map(|s| s.unit.clone().reduce())
        .unwrap_or(ComputeUnit::Dimensionless);

    let (values, std_errs, intervals, output_shape) = match &req.op {
        CalcOp::Add | CalcOp::Sub | CalcOp::Mul | CalcOp::Div => {
            if aligned_series.len() < 2 {
                return Err(ComputeError::IncompleteSeries(format!(
                    "{:?} requires at least 2 input series",
                    req.op
                )));
            }
            let a = &aligned_series[0];
            let b = &aligned_series[1];
            let b_scale = if matches!(req.op, CalcOp::Add | CalcOp::Sub) {
                let scale = b.unit.additive_scale_to(&a.unit).ok_or_else(|| {
                    ComputeError::IncompatibleUnit {
                        left: a.unit.clone(),
                        right: b.unit.clone(),
                    }
                })?;
                ((scale - 1.0).abs() > NUMERIC_ZERO_EPS).then_some(scale)
            } else {
                None
            };
            out_unit = match req.op {
                CalcOp::Add | CalcOp::Sub => a.unit.clone().reduce(),
                CalcOp::Mul => a.unit.multiply(&b.unit),
                CalcOp::Div => a.unit.divide(&b.unit),
                _ => out_unit,
            };
            let n = a.points.len().min(b.points.len());
            if a.points.len() != b.points.len() {
                return Err(ComputeError::IncompleteSeries(format!(
                    "series length mismatch: {} vs {}",
                    a.points.len(),
                    b.points.len()
                )));
            }
            let mut vals = Vec::with_capacity(n);
            let mut ses = Vec::with_capacity(n);
            let mut ivs = Vec::with_capacity(n);
            for i in 0..n {
                let Some(sa) = extract_point_sample(a, i, req.missing_policy)? else {
                    continue;
                };
                let Some(sb_raw) = extract_point_sample(b, i, req.missing_policy)? else {
                    continue;
                };
                let sb = if let Some(scale) = b_scale {
                    scale_sample(sb_raw, scale)?
                } else {
                    sb_raw
                };
                let out = match req.op {
                    CalcOp::Add => propagate_add(sa, sb, corr)?,
                    CalcOp::Sub => propagate_sub(sa, sb, corr)?,
                    CalcOp::Mul => propagate_mul(sa, sb, corr)?,
                    CalcOp::Div => propagate_div(sa, sb, corr)?,
                    _ => unreachable!(),
                };
                labels.push(a.points[i].period_label.clone());
                vals.push(out.val);
                ses.push(out.se);
                ivs.push(out.iv);
            }
            let shape = ComputeData::Vector(vals.clone());
            (vals, ses, ivs, shape)
        }
        CalcOp::GrowthRate => {
            let s = aligned_series.first().ok_or_else(|| {
                ComputeError::IncompleteSeries("GrowthRate requires 1 series".to_owned())
            })?;
            if s.points.len() < 2 {
                return Err(ComputeError::IncompleteSeries(
                    "GrowthRate requires >= 2 points".to_owned(),
                ));
            }
            out_unit = ComputeUnit::Ratio;
            let mut vals = Vec::new();
            let mut ses = Vec::new();
            let mut ivs = Vec::new();
            for i in 1..s.points.len() {
                let Some(prev) = extract_point_sample(s, i - 1, req.missing_policy)? else {
                    continue;
                };
                let Some(cur) = extract_point_sample(s, i, req.missing_policy)? else {
                    continue;
                };
                if prev.val <= 0.0 || prev.val.abs() <= NUMERIC_ZERO_EPS {
                    return Err(ComputeError::ZeroDenominator {
                        op: "GrowthRate".to_owned(),
                        denom: prev.val,
                    });
                }
                let diff = propagate_sub(cur, prev, corr)?;
                let g = propagate_div(diff, prev, corr)?;
                labels.push(s.points[i].period_label.clone());
                vals.push(g.val);
                ses.push(g.se);
                ivs.push(g.iv);
            }
            let shape = ComputeData::Vector(vals.clone());
            (vals, ses, ivs, shape)
        }
        CalcOp::Cagr => {
            let s = aligned_series.first().ok_or_else(|| {
                ComputeError::IncompleteSeries("Cagr requires 1 series".to_owned())
            })?;
            if s.points.len() < 2 {
                return Err(ComputeError::IncompleteSeries(
                    "Cagr requires >= 2 points".to_owned(),
                ));
            }
            out_unit = ComputeUnit::Ratio;
            let first = extract_point_sample(s, 0, MissingPolicy::Reject)?
                .ok_or_else(|| ComputeError::MissingValue("Cagr start point".to_owned()))?;
            let last_idx = s.points.len() - 1;
            let last = extract_point_sample(s, last_idx, MissingPolicy::Reject)?
                .ok_or_else(|| ComputeError::MissingValue("Cagr end point".to_owned()))?;
            if first.val <= 0.0 || first.val.abs() <= NUMERIC_ZERO_EPS {
                return Err(ComputeError::ZeroDenominator {
                    op: "Cagr".to_owned(),
                    denom: first.val,
                });
            }
            if last.val < 0.0 {
                return Err(ComputeError::NonFiniteResult(
                    "Cagr negative ending value".to_owned(),
                ));
            }
            let n_periods = last_idx as f64;
            let ratio = last.val / first.val;
            let cagr = check_finite("Cagr", ratio.powf(1.0 / n_periods) - 1.0)?;
            let df_dlast = (1.0 / n_periods) * ratio.powf(1.0 / n_periods - 1.0) / first.val;
            let df_dfirst = -(1.0 / n_periods) * ratio.powf(1.0 / n_periods) / first.val;
            let se = combine_taylor_var(df_dfirst, first.se, df_dlast, last.se, corr);
            let iv = match (first.iv, last.iv) {
                (Some((fl, fh)), Some((ll, lh))) if fl > 0.0 && ll >= 0.0 => {
                    let lo = (ll / fh).powf(1.0 / n_periods) - 1.0;
                    let hi = (lh / fl).powf(1.0 / n_periods) - 1.0;
                    Some(check_interval_finite("Cagr", (lo, hi))?)
                }
                _ => None,
            };
            labels.push(format!(
                "{}..{}",
                s.points[0].period_label, s.points[last_idx].period_label
            ));
            let vals = vec![cagr];
            let shape = ComputeData::Vector(vals.clone());
            (vals, vec![se], vec![iv], shape)
        }
        CalcOp::WeightedMean => {
            let (samples, used_weights, sample_labels) =
                collect_weighted_samples(&aligned_series, &req.weights, req.missing_policy)?;
            if samples.is_empty() {
                return Err(ComputeError::IncompleteSeries(
                    "WeightedMean has no valid samples".to_owned(),
                ));
            }
            let w_sum: f64 = used_weights.iter().sum();
            if w_sum.abs() <= NUMERIC_ZERO_EPS || !w_sum.is_finite() {
                return Err(ComputeError::ZeroDenominator {
                    op: "WeightedMean".to_owned(),
                    denom: w_sum,
                });
            }
            let mean = check_finite(
                "WeightedMean",
                samples
                    .iter()
                    .zip(&used_weights)
                    .map(|(s, w)| s.val * *w)
                    .sum::<f64>()
                    / w_sum,
            )?;
            let mut var_sum = 0.0;
            let mut has_se = false;
            for (s, w) in samples.iter().zip(&used_weights) {
                if let Some(se) = s.se {
                    has_se = true;
                    let c = *w / w_sum;
                    var_sum += (c * se).powi(2);
                }
            }
            let out_se = has_se.then(|| var_sum.max(0.0).sqrt());
            let out_iv = if samples.iter().all(|s| s.iv.is_some())
                && used_weights.iter().all(|w| *w >= 0.0)
            {
                let lo = samples
                    .iter()
                    .zip(&used_weights)
                    .map(|(s, w)| s.iv.unwrap().0 * *w)
                    .sum::<f64>()
                    / w_sum;
                let hi = samples
                    .iter()
                    .zip(&used_weights)
                    .map(|(s, w)| s.iv.unwrap().1 * *w)
                    .sum::<f64>()
                    / w_sum;
                Some(check_interval_finite("WeightedMean", (lo, hi))?)
            } else {
                None
            };
            labels = sample_labels;
            let vals = vec![mean];
            let shape = ComputeData::Vector(vals.clone());
            (vals, vec![out_se], vec![out_iv], shape)
        }
        CalcOp::Rank { descending } => {
            let (samples, sample_labels) =
                collect_cross_sectional(&aligned_series, req.missing_policy)?;
            if samples.is_empty() {
                return Err(ComputeError::IncompleteSeries("Rank empty".to_owned()));
            }
            out_unit = ComputeUnit::Dimensionless;
            let mut indexed: Vec<(usize, f64)> = samples
                .iter()
                .enumerate()
                .map(|(i, s)| (i, s.val))
                .collect();
            indexed.sort_by(|a, b| {
                let cmp = a.1.total_cmp(&b.1);
                if *descending { cmp.reverse() } else { cmp }
            });
            let mut min_gap = f64::INFINITY;
            for w in indexed.windows(2) {
                let gap = (w[0].1 - w[1].1).abs();
                if gap < min_gap {
                    min_gap = gap;
                }
            }
            if min_gap.is_finite() {
                min_decision_margin = Some(min_gap);
            }
            let mut ranks = vec![0.0; samples.len()];
            for (rank_pos, (orig_idx, _)) in indexed.iter().enumerate() {
                ranks[*orig_idx] = (rank_pos + 1) as f64;
            }
            let ses: Vec<Option<f64>> = samples.iter().map(|s| s.se).collect();
            let ivs: Vec<Option<(f64, f64)>> = vec![None; samples.len()];
            labels = sample_labels;
            let shape = ComputeData::Vector(ranks.clone());
            (ranks, ses, ivs, shape)
        }
        CalcOp::ZScoreNormalize => {
            let (samples, sample_labels) =
                collect_cross_sectional(&aligned_series, req.missing_policy)?;
            if samples.len() < 2 {
                return Err(ComputeError::IncompleteSeries(
                    "ZScoreNormalize requires >= 2 samples".to_owned(),
                ));
            }
            out_unit = ComputeUnit::Dimensionless;
            let mut mom = Moments::default();
            for s in &samples {
                mom.push(s.val);
            }
            let sd = mom.std_dev();
            if !sd.is_finite() || sd <= NUMERIC_ZERO_EPS {
                return Err(ComputeError::ZeroDenominator {
                    op: "ZScoreNormalize".to_owned(),
                    denom: sd,
                });
            }
            let mean = mom.mean();
            let mut vals = Vec::with_capacity(samples.len());
            let mut ses = Vec::with_capacity(samples.len());
            let mut ivs = Vec::with_capacity(samples.len());
            for s in &samples {
                vals.push(check_finite("ZScoreNormalize", (s.val - mean) / sd)?);
                ses.push(s.se.map(|se| se / sd));
                ivs.push(s.iv.map(|(lo, hi)| ((lo - mean) / sd, (hi - mean) / sd)));
            }
            labels = sample_labels;
            let shape = ComputeData::Vector(vals.clone());
            (vals, ses, ivs, shape)
        }
        CalcOp::OlsRegression { include_intercept } => {
            let (rows, y_vals) = extract_regression_inputs(&aligned_series, req)?;
            if rows.is_empty() {
                return Err(ComputeError::IncompleteSeries(
                    "OlsRegression requires non-empty observations".to_owned(),
                ));
            }
            let feat_dim = rows[0].len();
            let total_k = feat_dim + usize::from(*include_intercept);
            let mut sums = RegressionSums::new(total_k);
            for (row, &y) in rows.iter().zip(&y_vals) {
                if row.len() != feat_dim || !y.is_finite() || row.iter().any(|v| !v.is_finite()) {
                    return Err(ComputeError::NonFiniteResult(
                        "OlsRegression input".to_owned(),
                    ));
                }
                if *include_intercept {
                    let mut full_row = Vec::with_capacity(total_k);
                    full_row.push(1.0);
                    full_row.extend_from_slice(row);
                    sums.push(&full_row, y);
                } else {
                    sums.push(row, y);
                }
            }
            let fit = sums.fit().ok_or_else(|| {
                ComputeError::IncompleteSeries(
                    "OlsRegression design matrix is singular or has insufficient dof".to_owned(),
                )
            })?;
            regression_s2 = Some(fit.s2);
            regression_dof = Some(fit.dof);
            out_unit = ComputeUnit::Dimensionless;
            let t_crit = t_quantile(1.0 - Delta::DEFAULT.get() * 0.5, fit.dof);
            let mut ses = Vec::with_capacity(fit.beta.len());
            let mut ivs = Vec::with_capacity(fit.beta.len());
            for i in 0..fit.beta.len() {
                check_finite("OlsRegression", fit.beta[i])?;
                let se = fit.cov(i, i).max(0.0).sqrt();
                let margin = if t_crit.is_finite() { t_crit * se } else { 0.0 };
                ses.push(Some(se));
                ivs.push(Some((fit.beta[i] - margin, fit.beta[i] + margin)));
                labels.push(if *include_intercept && i == 0 {
                    "intercept".to_owned()
                } else {
                    format!("beta_{i}")
                });
            }
            let vals = fit.beta.clone();
            let shape = ComputeData::Vector(vals.clone());
            (vals, ses, ivs, shape)
        }
        CalcOp::MatMul => {
            let (
                Some(ComputeData::Matrix {
                    rows: ar,
                    cols: ac,
                    data: ad,
                }),
                Some(ComputeData::Matrix {
                    rows: br,
                    cols: bc,
                    data: bd,
                }),
            ) = (&req.matrix_lhs, &req.matrix_rhs)
            else {
                return Err(ComputeError::InvalidInput(
                    "MatMul requires matrix_lhs and matrix_rhs Matrix inputs".to_owned(),
                ));
            };
            if *ac != *br || ad.len() != ar * ac || bd.len() != br * bc || *ar == 0 || *bc == 0 {
                return Err(ComputeError::InvalidInput(format!(
                    "MatMul incompatible dimensions ({ar}x{ac}) * ({br}x{bc})"
                )));
            }
            let mut out = vec![0.0; ar * bc];
            for i in 0..*ar {
                for p in 0..*ac {
                    let aip = ad[i * ac + p];
                    if !aip.is_finite() {
                        return Err(ComputeError::NonFiniteResult("MatMul lhs".to_owned()));
                    }
                    for j in 0..*bc {
                        let bpj = bd[p * bc + j];
                        if !bpj.is_finite() {
                            return Err(ComputeError::NonFiniteResult("MatMul rhs".to_owned()));
                        }
                        out[i * bc + j] += aip * bpj;
                    }
                }
            }
            for &v in &out {
                check_finite("MatMul", v)?;
            }
            let ses = vec![None; out.len()];
            let ivs = vec![None; out.len()];
            let shape = ComputeData::Matrix {
                rows: *ar,
                cols: *bc,
                data: out.clone(),
            };
            (out, ses, ivs, shape)
        }
        CalcOp::Dot => {
            if aligned_series.len() >= 2 {
                let a = &aligned_series[0];
                let b = &aligned_series[1];
                if a.points.len() != b.points.len() || a.points.is_empty() {
                    return Err(ComputeError::IncompleteSeries(
                        "Dot length mismatch".to_owned(),
                    ));
                }
                out_unit = a.unit.multiply(&b.unit);
                let mut total = 0.0;
                let mut var_sum = 0.0;
                let mut has_se = false;
                for i in 0..a.points.len() {
                    let Some(sa) = extract_point_sample(a, i, req.missing_policy)? else {
                        continue;
                    };
                    let Some(sb) = extract_point_sample(b, i, req.missing_policy)? else {
                        continue;
                    };
                    let prod = propagate_mul(sa, sb, corr)?;
                    total += prod.val;
                    if let Some(se) = prod.se {
                        has_se = true;
                        var_sum += se * se;
                    }
                }
                check_finite("Dot", total)?;
                let vals = vec![total];
                let shape = ComputeData::Vector(vals.clone());
                (
                    vals,
                    vec![has_se.then(|| var_sum.sqrt())],
                    vec![None],
                    shape,
                )
            } else if let (Some(ComputeData::Vector(va)), Some(ComputeData::Vector(vb))) =
                (&req.matrix_lhs, &req.matrix_rhs)
            {
                if va.len() != vb.len() || va.is_empty() {
                    return Err(ComputeError::InvalidInput(
                        "Dot vector length mismatch".to_owned(),
                    ));
                }
                let mut total = 0.0;
                for (x, y) in va.iter().zip(vb) {
                    total += x * y;
                }
                check_finite("Dot", total)?;
                let vals = vec![total];
                let shape = ComputeData::Vector(vals.clone());
                (vals, vec![None], vec![None], shape)
            } else {
                return Err(ComputeError::IncompleteSeries(
                    "Dot requires 2 series or 2 vectors".to_owned(),
                ));
            }
        }
        CalcOp::MovingWindow { window } => {
            let w = *window;
            if w == 0 {
                return Err(ComputeError::InvalidInput(
                    "MovingWindow size must be >= 1".to_owned(),
                ));
            }
            let s = aligned_series.first().ok_or_else(|| {
                ComputeError::IncompleteSeries("MovingWindow requires 1 series".to_owned())
            })?;
            if s.points.len() < w {
                return Err(ComputeError::IncompleteSeries(format!(
                    "MovingWindow({w}) exceeds series length {}",
                    s.points.len()
                )));
            }
            let mut samples = Vec::with_capacity(s.points.len());
            for i in 0..s.points.len() {
                if let Some(smp) = extract_point_sample(s, i, req.missing_policy)? {
                    samples.push((i, smp));
                }
            }
            if samples.len() < w {
                return Err(ComputeError::IncompleteSeries(
                    "MovingWindow insufficient non-missing points".to_owned(),
                ));
            }
            let mut vals = Vec::new();
            let mut ses = Vec::new();
            let mut ivs = Vec::new();
            let wf = w as f64;
            for win in samples.windows(w) {
                let mean = check_finite(
                    "MovingWindow",
                    win.iter().map(|(_, smp)| smp.val).sum::<f64>() / wf,
                )?;
                let mut vsum = 0.0;
                let mut has_se = false;
                for (_, smp) in win {
                    if let Some(se) = smp.se {
                        has_se = true;
                        vsum += (se / wf).powi(2);
                    }
                }
                let iv = if win.iter().all(|(_, smp)| smp.iv.is_some()) {
                    let lo = win.iter().map(|(_, smp)| smp.iv.unwrap().0).sum::<f64>() / wf;
                    let hi = win.iter().map(|(_, smp)| smp.iv.unwrap().1).sum::<f64>() / wf;
                    Some(check_interval_finite("MovingWindow", (lo, hi))?)
                } else {
                    None
                };
                labels.push(s.points[win[w - 1].0].period_label.clone());
                vals.push(mean);
                ses.push(has_se.then(|| vsum.sqrt()));
                ivs.push(iv);
            }
            let shape = ComputeData::Vector(vals.clone());
            (vals, ses, ivs, shape)
        }
    };

    let mut input_versions = Vec::new();
    let mut evidence_refs: Vec<EvidenceRef> = Vec::new();
    let mut seen_ev = BTreeSet::new();
    for s in &aligned_series {
        for pt in &s.points {
            input_versions.push((s.series_id.clone(), pt.revision));
            if seen_ev.insert(pt.evidence.evidence_id.clone()) {
                evidence_refs.push(pt.evidence.clone());
            }
        }
    }

    let lineage = CalcLineage {
        calc_id: req.calc_id.clone(),
        formula_id: if req.formula_id.is_empty() {
            short_id("frm", &[&req.calc_id])
        } else {
            req.formula_id.clone()
        },
        method_version: CALC_METHOD_VERSION.to_owned(),
        input_versions,
        evidence_refs,
        unit: out_unit,
        precision: req.precision,
        env_fingerprint: env_fingerprint(),
        epistemic: EpistemicKind::Inference,
    };

    Ok(CalcArtifact {
        calc_id: req.calc_id.clone(),
        version: 1,
        values,
        std_errs,
        intervals,
        labels,
        output_shape,
        lineage,
        min_decision_margin,
        regression_s2,
        regression_dof,
    })
}
