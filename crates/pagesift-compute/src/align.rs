//! 8-point deterministic pre-computation alignment guard (`Align`).
//!
//! Validates entity/metric match, currency/unit compatibility (`pagesift_graph::norm` +
//! `ComputeUnit` algebra), fiscal vs calendar consistency, cumulative YTD vs standalone flow
//! semantics, forecast vs actual separation, zero/negative growth bases, missingness rates,
//! MAD outliers, and duplicate `origin_root` sample weighting.

use std::collections::{BTreeMap, BTreeSet};

use pagesift_graph::norm::{
    MoneyPeriod, NormalizedValue, ValueComparison, canonical_currency_code, compare_normalized,
    normalize_field_key,
};
use serde::{Deserialize, Serialize};

use crate::types::{
    AlignedInputSeries, CalcOp, CalendarKind, ComputeUnit, FlowKind, NUMERIC_ZERO_EPS, SeriesPoint,
};

// [推导] 正态分布一致性常数 1.4826 = 1 / Φ⁻¹(0.75)，使 MAD 与标准差在正态分布下渐近一致（Rousseeuw & Croux 1993）
const MAD_CONSISTENCY_SCALE: f64 = 1.4826;
// [策略] 修正 Z 分数异常值告警阈值 3.5（Iglewicz & Hoaglin 1993 推荐阈值）
const MAD_OUTLIER_Z_THRESHOLD: f64 = 3.5;
// [策略] 最小异常值样本量 3（样本数 < 3 时中位数绝对偏差无统计意义）
const MIN_MAD_SAMPLE_COUNT: usize = 3;
// [策略] 币种比较定点数放大因子 10_000（对齐 pagesift_graph::norm::NormalizedValue::Money { amount_e4 }）
const E4_SCALE: f64 = 10_000.0;

/// Specific semantic or mathematical issue detected during pre-calculation alignment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AlignIssueKind {
    EntityOrMetricMismatch,
    CurrencyOrUnitIncompatible,
    FiscalCalendarMismatch,
    FlowKindMismatch,
    ForecastActualMixed,
    ZeroOrNegativeBase,
    ExcessiveMissingness,
    MadOutlierWarning,
    DuplicateOriginRootWarning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AlignSeverity {
    Blocking,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlignIssue {
    pub kind: AlignIssueKind,
    pub severity: AlignSeverity,
    pub series_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlignReport {
    pub passed: bool,
    pub blocking_issues: Vec<AlignIssue>,
    pub warnings: Vec<AlignIssue>,
    pub normalized_series: Vec<AlignedInputSeries>,
}

/// Execute all 8 deterministic alignment checks before running `op`.
pub fn run_align_checks(inputs: &[AlignedInputSeries], op: &CalcOp) -> AlignReport {
    let mut blocking = Vec::new();
    let mut warnings = Vec::new();
    let mut normalized: Vec<AlignedInputSeries> = inputs.to_vec();

    if inputs.is_empty() {
        blocking.push(AlignIssue {
            kind: AlignIssueKind::EntityOrMetricMismatch,
            severity: AlignSeverity::Blocking,
            series_id: "<none>".to_owned(),
            index: None,
            detail: "no input series supplied".to_owned(),
        });
        return AlignReport {
            passed: false,
            blocking_issues: blocking,
            warnings,
            normalized_series: normalized,
        };
    }

    // Check 1: Entity & metric consistency
    check_entity_and_metric(inputs, op, &mut blocking);

    // Check 2: Currency & unit compatibility (+ optional explicit FX conversion)
    check_currency_and_units(&mut normalized, op, &mut blocking);

    // Check 3: Fiscal vs calendar mismatch
    check_calendars(&normalized, &mut blocking);

    // Check 4: Cumulative YTD vs standalone flow mismatch (or explicit differencing)
    check_and_normalize_flows(&mut normalized, &mut blocking);

    // Check 5: Forecast vs actual separation
    check_forecast_separation(&normalized, &mut blocking);

    // Check 6: Zero or negative base before growth/CAGR/ratio ops
    check_zero_or_negative_base(&normalized, op, &mut blocking);

    // Check 7: Missingness rate check (strictly no silent zero-fill)
    check_missingness(&normalized, &mut blocking);

    // Check 8: MAD outlier warning + duplicate origin_root sample warning
    check_outliers_and_duplicate_origins(&normalized, &mut warnings);

    let passed = blocking.is_empty();
    AlignReport {
        passed,
        blocking_issues: blocking,
        warnings,
        normalized_series: normalized,
    }
}

fn check_entity_and_metric(
    inputs: &[AlignedInputSeries],
    op: &CalcOp,
    blocking: &mut Vec<AlignIssue>,
) {
    for s in inputs {
        if s.entity_id.trim().is_empty() || s.metric_key.trim().is_empty() {
            blocking.push(AlignIssue {
                kind: AlignIssueKind::EntityOrMetricMismatch,
                severity: AlignSeverity::Blocking,
                series_id: s.series_id.clone(),
                index: None,
                detail: "entity_id and metric_key must both be non-empty".to_owned(),
            });
        }
    }

    if inputs.len() <= 1 {
        return;
    }

    let first_metric = normalize_field_key(&inputs[0].metric_key);
    let first_entity = inputs[0].entity_id.trim().to_ascii_lowercase();

    match op {
        CalcOp::Rank { .. } | CalcOp::ZScoreNormalize | CalcOp::WeightedMean => {
            // Cross-sectional comparison across entities requires identical normalized metric.
            for s in &inputs[1..] {
                let m = normalize_field_key(&s.metric_key);
                if m != first_metric {
                    blocking.push(AlignIssue {
                        kind: AlignIssueKind::EntityOrMetricMismatch,
                        severity: AlignSeverity::Blocking,
                        series_id: s.series_id.clone(),
                        index: None,
                        detail: format!(
                            "cross-entity operator {op:?} requires matching metric '{first_metric}', got '{m}'"
                        ),
                    });
                }
            }
        }
        CalcOp::Add
        | CalcOp::Sub
        | CalcOp::GrowthRate
        | CalcOp::Cagr
        | CalcOp::MovingWindow { .. } => {
            for s in &inputs[1..] {
                let m = normalize_field_key(&s.metric_key);
                if m != first_metric {
                    blocking.push(AlignIssue {
                        kind: AlignIssueKind::EntityOrMetricMismatch,
                        severity: AlignSeverity::Blocking,
                        series_id: s.series_id.clone(),
                        index: None,
                        detail: format!(
                            "metric mismatch for {op:?}: expected '{first_metric}', got '{m}'"
                        ),
                    });
                }
            }
        }
        CalcOp::Mul | CalcOp::Div | CalcOp::Dot | CalcOp::MatMul | CalcOp::OlsRegression { .. } => {
            // Multi-metric formulas are allowed (e.g. revenue / headcount), but if entities differ
            // inside pairwise ops without cross-entity regression, check entity alignment.
            if matches!(op, CalcOp::Mul | CalcOp::Div) {
                for s in &inputs[1..] {
                    let e = s.entity_id.trim().to_ascii_lowercase();
                    if e != first_entity {
                        blocking.push(AlignIssue {
                            kind: AlignIssueKind::EntityOrMetricMismatch,
                            severity: AlignSeverity::Blocking,
                            series_id: s.series_id.clone(),
                            index: None,
                            detail: format!(
                                "pairwise operator {op:?} entity mismatch: '{first_entity}' vs '{e}'"
                            ),
                        });
                    }
                }
            }
        }
    }
}

fn unit_to_norm_probe(unit: &ComputeUnit, sample_val: f64) -> NormalizedValue {
    let scaled = (sample_val * E4_SCALE).round() as i64;
    match unit.clone().reduce() {
        ComputeUnit::Money { currency, period } => NormalizedValue::Money {
            amount_e4: scaled,
            currency,
            period,
            raw: format!("{sample_val}"),
        },
        ComputeUnit::Dimensionless | ComputeUnit::Ratio => NormalizedValue::Number {
            value_e4: scaled,
            unit: None,
            raw: format!("{sample_val}"),
        },
        other => NormalizedValue::Number {
            value_e4: scaled,
            unit: Some(other.to_string()),
            raw: format!("{sample_val}"),
        },
    }
}

fn check_currency_and_units(
    inputs: &mut [AlignedInputSeries],
    op: &CalcOp,
    blocking: &mut Vec<AlignIssue>,
) {
    // Canonicalize units first.
    for s in inputs.iter_mut() {
        s.unit = s.unit.clone().reduce();
        if let ComputeUnit::Money { currency, .. } = &s.unit
            && (currency == "UNKNOWN" || canonical_currency_code(currency).is_none())
        {
            blocking.push(AlignIssue {
                kind: AlignIssueKind::CurrencyOrUnitIncompatible,
                severity: AlignSeverity::Blocking,
                series_id: s.series_id.clone(),
                index: None,
                detail: format!("unspecified or unrecognized currency '{currency}'"),
            });
        }
    }

    if inputs.len() <= 1 {
        return;
    }

    let additive_or_comparative = matches!(
        op,
        CalcOp::Add
            | CalcOp::Sub
            | CalcOp::GrowthRate
            | CalcOp::Cagr
            | CalcOp::WeightedMean
            | CalcOp::Rank { .. }
            | CalcOp::ZScoreNormalize
            | CalcOp::MovingWindow { .. }
    );
    if !additive_or_comparative {
        return;
    }

    let target_unit = inputs[0].unit.clone();
    for s in inputs.iter_mut().skip(1) {
        if let Some(scale) = s.unit.additive_scale_to(&target_unit) {
            if (scale - 1.0).abs() > NUMERIC_ZERO_EPS {
                scale_series_points(&mut s.points, scale);
                s.unit = target_unit.clone();
            }
            continue;
        }

        // Check explicit FX conversion table when both are Money with compatible period.
        if let (
            ComputeUnit::Money {
                currency: src_c,
                period: src_p,
            },
            ComputeUnit::Money {
                currency: dst_c,
                period: dst_p,
            },
        ) = (&s.unit, &target_unit)
            && (*src_p == *dst_p
                || *src_p == MoneyPeriod::Unknown
                || *dst_p == MoneyPeriod::Unknown)
            && let Some(&fx) = s.fx_rates.get(&(src_c.clone(), dst_c.clone()))
            && fx.is_finite()
            && fx > 0.0
        {
            scale_series_points(&mut s.points, fx);
            s.unit = target_unit.clone();
            continue;
        }

        let probe_a = unit_to_norm_probe(&target_unit, 1.0);
        let probe_b = unit_to_norm_probe(&s.unit, 1.0);
        let cmp = compare_normalized(&probe_a, &probe_b);
        let detail = match cmp {
            ValueComparison::UnitOrCurrencyMismatch => {
                format!("unit/currency mismatch: {} vs {}", target_unit, s.unit)
            }
            ValueComparison::UnitOrCurrencyUnspecified => {
                format!(
                    "unspecified unit/currency/period: {} vs {}",
                    target_unit, s.unit
                )
            }
            _ => format!("incompatible units: {} vs {}", target_unit, s.unit),
        };
        blocking.push(AlignIssue {
            kind: AlignIssueKind::CurrencyOrUnitIncompatible,
            severity: AlignSeverity::Blocking,
            series_id: s.series_id.clone(),
            index: None,
            detail,
        });
    }
}

fn scale_series_points(points: &mut [SeriesPoint], factor: f64) {
    for pt in points {
        if let Some(v) = pt.value.as_mut() {
            *v *= factor;
        }
        if let Some(se) = pt.std_err.as_mut() {
            *se *= factor.abs();
        }
        if let Some((lo, hi)) = pt.interval.as_mut() {
            let a = *lo * factor;
            let b = *hi * factor;
            if a.is_finite() && b.is_finite() {
                *lo = a.min(b);
                *hi = a.max(b);
            } else {
                *lo = a;
                *hi = b;
            }
        }
    }
}

fn check_calendars(inputs: &[AlignedInputSeries], blocking: &mut Vec<AlignIssue>) {
    let mut reference: Option<CalendarKind> = None;
    for s in inputs {
        for (idx, pt) in s.points.iter().enumerate() {
            if !pt.calendar.is_valid() {
                blocking.push(AlignIssue {
                    kind: AlignIssueKind::FiscalCalendarMismatch,
                    severity: AlignSeverity::Blocking,
                    series_id: s.series_id.clone(),
                    index: Some(idx),
                    detail: format!("invalid fiscal calendar {:?}", pt.calendar),
                });
                continue;
            }
            match reference {
                None => reference = Some(pt.calendar),
                Some(ref_cal) if ref_cal != pt.calendar => {
                    blocking.push(AlignIssue {
                        kind: AlignIssueKind::FiscalCalendarMismatch,
                        severity: AlignSeverity::Blocking,
                        series_id: s.series_id.clone(),
                        index: Some(idx),
                        detail: format!(
                            "calendar mismatch: expected {:?}, found {:?}",
                            ref_cal, pt.calendar
                        ),
                    });
                }
                _ => {}
            }
        }
    }
}

fn check_and_normalize_flows(inputs: &mut [AlignedInputSeries], blocking: &mut Vec<AlignIssue>) {
    let mut global_flow: Option<FlowKind> = None;

    for s in inputs.iter_mut() {
        let has_ytd = s.points.iter().any(|p| p.flow == FlowKind::CumulativeYtd);
        let has_standalone = s
            .points
            .iter()
            .any(|p| p.flow == FlowKind::PeriodStandalone);
        let has_stock = s
            .points
            .iter()
            .any(|p| p.flow == FlowKind::PointInTimeStock);

        if has_stock && (has_ytd || has_standalone) {
            blocking.push(AlignIssue {
                kind: AlignIssueKind::FlowKindMismatch,
                severity: AlignSeverity::Blocking,
                series_id: s.series_id.clone(),
                index: None,
                detail: "cannot mix PointInTimeStock with flow series".to_owned(),
            });
            continue;
        }

        if has_ytd && has_standalone {
            if s.allow_ytd_differencing && can_difference_contiguous_ytd(&s.points) {
                difference_ytd_points(&mut s.points);
            } else {
                blocking.push(AlignIssue {
                    kind: AlignIssueKind::FlowKindMismatch,
                    severity: AlignSeverity::Blocking,
                    series_id: s.series_id.clone(),
                    index: None,
                    detail: "mixed CumulativeYtd and PeriodStandalone within series without contiguous differencing".to_owned(),
                });
                continue;
            }
        } else if has_ytd && s.allow_ytd_differencing && can_difference_contiguous_ytd(&s.points) {
            difference_ytd_points(&mut s.points);
        }

        for (idx, pt) in s.points.iter().enumerate() {
            if pt.flow == FlowKind::Forecast {
                continue; // Handled by check_forecast_separation
            }
            match global_flow {
                None => global_flow = Some(pt.flow),
                Some(ref_flow) if ref_flow != pt.flow => {
                    blocking.push(AlignIssue {
                        kind: AlignIssueKind::FlowKindMismatch,
                        severity: AlignSeverity::Blocking,
                        series_id: s.series_id.clone(),
                        index: Some(idx),
                        detail: format!(
                            "flow mismatch across inputs: expected {:?}, found {:?}",
                            ref_flow, pt.flow
                        ),
                    });
                }
                _ => {}
            }
        }
    }
}

fn can_difference_contiguous_ytd(points: &[SeriesPoint]) -> bool {
    if points.len() < 2 {
        return false;
    }
    let mut prev_ts = points[0].timestamp_ms;
    for pt in &points[1..] {
        if pt.timestamp_ms <= prev_ts {
            return false;
        }
        prev_ts = pt.timestamp_ms;
    }
    true
}

fn difference_ytd_points(points: &mut [SeriesPoint]) {
    if points.is_empty() {
        return;
    }
    let prev_vals: Vec<Option<f64>> = points.iter().map(|p| p.value).collect();
    let prev_ses: Vec<Option<f64>> = points.iter().map(|p| p.std_err).collect();
    points[0].flow = FlowKind::PeriodStandalone;
    for i in 1..points.len() {
        if points[i].flow == FlowKind::CumulativeYtd {
            points[i].value = match (prev_vals[i], prev_vals[i - 1]) {
                (Some(cur), Some(prev)) => Some(cur - prev),
                _ => None,
            };
            points[i].std_err = match (prev_ses[i], prev_ses[i - 1]) {
                (Some(a), Some(b)) => Some((a * a + b * b).sqrt()),
                (Some(a), None) | (None, Some(a)) => Some(a),
                (None, None) => None,
            };
            points[i].interval = None;
            points[i].flow = FlowKind::PeriodStandalone;
        }
    }
}

fn check_forecast_separation(inputs: &[AlignedInputSeries], blocking: &mut Vec<AlignIssue>) {
    let mut saw_forecast = false;
    let mut saw_actual = false;
    for s in inputs {
        for (idx, pt) in s.points.iter().enumerate() {
            if pt.flow == FlowKind::Forecast {
                saw_forecast = true;
                if !s.allow_forecast {
                    blocking.push(AlignIssue {
                        kind: AlignIssueKind::ForecastActualMixed,
                        severity: AlignSeverity::Blocking,
                        series_id: s.series_id.clone(),
                        index: Some(idx),
                        detail: "forecast point present when allow_forecast is false".to_owned(),
                    });
                }
            } else {
                saw_actual = true;
            }
        }
    }
    if saw_forecast && saw_actual {
        blocking.push(AlignIssue {
            kind: AlignIssueKind::ForecastActualMixed,
            severity: AlignSeverity::Blocking,
            series_id: inputs[0].series_id.clone(),
            index: None,
            detail: "cannot mix Forecast and actual observations in the same calculation"
                .to_owned(),
        });
    }
}

fn check_zero_or_negative_base(
    inputs: &[AlignedInputSeries],
    op: &CalcOp,
    blocking: &mut Vec<AlignIssue>,
) {
    match op {
        CalcOp::GrowthRate => {
            for s in inputs {
                for i in 0..s.points.len().saturating_sub(1) {
                    if let Some(base) = s.points[i].value
                        && base <= 0.0
                    {
                        blocking.push(AlignIssue {
                            kind: AlignIssueKind::ZeroOrNegativeBase,
                            severity: AlignSeverity::Blocking,
                            series_id: s.series_id.clone(),
                            index: Some(i),
                            detail: format!(
                                "growth base at index {i} is {base} <= 0; use absolute delta instead"
                            ),
                        });
                    }
                }
            }
        }
        CalcOp::Cagr => {
            for s in inputs {
                if let Some(first) = s.points.first()
                    && let Some(base) = first.value
                    && base <= 0.0
                {
                    blocking.push(AlignIssue {
                        kind: AlignIssueKind::ZeroOrNegativeBase,
                        severity: AlignSeverity::Blocking,
                        series_id: s.series_id.clone(),
                        index: Some(0),
                        detail: format!("CAGR base value {base} <= 0"),
                    });
                }
            }
        }
        _ => {}
    }
}

fn check_missingness(inputs: &[AlignedInputSeries], blocking: &mut Vec<AlignIssue>) {
    for s in inputs {
        let total = s.points.len();
        if total == 0 {
            blocking.push(AlignIssue {
                kind: AlignIssueKind::ExcessiveMissingness,
                severity: AlignSeverity::Blocking,
                series_id: s.series_id.clone(),
                index: None,
                detail: "empty series".to_owned(),
            });
            continue;
        }
        let missing = s.points.iter().filter(|p| p.value.is_none()).count();
        let rate = missing as f64 / total as f64;
        let allowed = s.max_missing_rate.unwrap_or(0.0);
        if rate > allowed {
            blocking.push(AlignIssue {
                kind: AlignIssueKind::ExcessiveMissingness,
                severity: AlignSeverity::Blocking,
                series_id: s.series_id.clone(),
                index: None,
                detail: format!(
                    "missingness rate {rate:.4} ({missing}/{total}) exceeds limit {allowed:.4}"
                ),
            });
        }
    }
}

fn median_sorted(sorted: &[f64]) -> f64 {
    let n = sorted.len();
    if n == 0 {
        return 0.0;
    }
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        0.5 * (sorted[n / 2 - 1] + sorted[n / 2])
    }
}

fn check_outliers_and_duplicate_origins(
    inputs: &[AlignedInputSeries],
    warnings: &mut Vec<AlignIssue>,
) {
    let mut period_origins: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for s in inputs {
        let mut vals: Vec<(usize, f64)> = s
            .points
            .iter()
            .enumerate()
            .filter_map(|(i, p)| p.value.filter(|v| v.is_finite()).map(|v| (i, v)))
            .collect();

        if vals.len() >= MIN_MAD_SAMPLE_COUNT {
            let mut sorted: Vec<f64> = vals.iter().map(|(_, v)| *v).collect();
            sorted.sort_by(f64::total_cmp);
            let med = median_sorted(&sorted);
            let mut devs: Vec<f64> = sorted.iter().map(|v| (*v - med).abs()).collect();
            devs.sort_by(f64::total_cmp);
            let mad = MAD_CONSISTENCY_SCALE * median_sorted(&devs);
            if mad > NUMERIC_ZERO_EPS {
                for (idx, val) in vals.drain(..) {
                    let mod_z = (val - med).abs() / mad;
                    if mod_z > MAD_OUTLIER_Z_THRESHOLD {
                        warnings.push(AlignIssue {
                            kind: AlignIssueKind::MadOutlierWarning,
                            severity: AlignSeverity::Warning,
                            series_id: s.series_id.clone(),
                            index: Some(idx),
                            detail: format!(
                                "MAD outlier at index {idx}: value={val}, median={med}, mod_z={mod_z:.2}"
                            ),
                        });
                    }
                }
            }
        }

        // Duplicate origin_root sample detection per period label across points/series
        for (idx, pt) in s.points.iter().enumerate() {
            let root = pt.effective_origin_root().trim();
            if root.is_empty() {
                continue;
            }
            let key = format!(
                "{}::{}",
                normalize_field_key(&s.metric_key),
                pt.period_label
            );
            let seen = period_origins.entry(key).or_default();
            if !seen.insert(root.to_owned()) {
                warnings.push(AlignIssue {
                    kind: AlignIssueKind::DuplicateOriginRootWarning,
                    severity: AlignSeverity::Warning,
                    series_id: s.series_id.clone(),
                    index: Some(idx),
                    detail: format!(
                        "duplicate origin_root '{root}' in period '{}' may overweight dependent samples",
                        pt.period_label
                    ),
                });
            }
        }
    }
}
