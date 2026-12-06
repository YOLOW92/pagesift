//! Parsing helpers for 1.9 Compute JSON payloads (supporting native `CalcRequest` / `CalcOp`
//! as well as convenient scalar/series shorthand with `ContextStore` provenance enrichment).

use std::collections::BTreeMap;

use pagesift_api::ApiError;
use pagesift_compute::types::{
    AlignedInputSeries, CalcOp, CalcRequest, CalendarKind, ComputeUnit, FlowKind, MissingPolicy,
    PrecisionSpec, SeriesPoint,
};
use pagesift_graph::context::UnitStatus;
use pagesift_graph::resolve::{EpistemicKind, EvidencePolarity, EvidenceRef};
use serde_json::{Map, Value};

use crate::engine::Scraper;
use crate::graph::now_ms;
use crate::mesh::from_value_flex;

pub(super) fn parse_calc_op(obj: &Map<String, Value>) -> Result<CalcOp, ApiError> {
    let Some(op_val) = obj.get("op").or_else(|| obj.get("calcOp")) else {
        return Err(ApiError::invalid("compute request requires 'op'"));
    };
    if let Ok(parsed) = from_value_flex::<CalcOp>(op_val) {
        return Ok(parsed);
    }
    let Some(s) = op_val.as_str() else {
        return Err(ApiError::invalid(
            "'op' must be a CalcOp object or operator string",
        ));
    };
    match s.trim().to_ascii_lowercase().as_str() {
        "add" | "sum" => Ok(CalcOp::Add),
        "sub" | "diff" => Ok(CalcOp::Sub),
        "mul" | "multiply" => Ok(CalcOp::Mul),
        "div" | "divide" | "ratio" => Ok(CalcOp::Div),
        "growth_rate" | "growthrate" | "yoy" => Ok(CalcOp::GrowthRate),
        "cagr" => Ok(CalcOp::Cagr),
        "weighted_mean" | "weightedmean" | "mean" => Ok(CalcOp::WeightedMean),
        "rank" => Ok(CalcOp::Rank {
            descending: obj
                .get("descending")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        }),
        "zscore" | "z_score" | "zscorenormalize" | "z_score_normalize" => {
            Ok(CalcOp::ZScoreNormalize)
        }
        "ols" | "ols_regression" | "olsregression" | "check_regression" => {
            Ok(CalcOp::OlsRegression {
                include_intercept: obj
                    .get("includeIntercept")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            })
        }
        "matmul" | "mat_mul" => Ok(CalcOp::MatMul),
        "dot" => Ok(CalcOp::Dot),
        "moving_window" | "movingwindow" | "rolling" => {
            let window = obj
                .get("window")
                .and_then(Value::as_u64)
                .map(|w| w as usize)
                .unwrap_or(3)
                .max(1);
            Ok(CalcOp::MovingWindow { window })
        }
        other => Err(ApiError::invalid(format!(
            "unsupported compute operator '{other}'"
        ))),
    }
}

pub(super) fn parse_inputs_array(
    obj: &Map<String, Value>,
) -> Result<Vec<AlignedInputSeries>, ApiError> {
    let Some(arr) = obj.get("inputs").and_then(Value::as_array) else {
        return Err(ApiError::invalid(
            "compute request requires 'inputs' array of AlignedInputSeries",
        ));
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s: AlignedInputSeries = from_value_flex(item)
            .map_err(|e| ApiError::invalid(format!("invalid AlignedInputSeries: {e}")))?;
        out.push(s);
    }
    Ok(out)
}

pub(super) fn build_shorthand_calc_request(
    scraper: &Scraper,
    tenant: Option<&str>,
    obj: &Map<String, Value>,
) -> Result<CalcRequest, ApiError> {
    let op = parse_calc_op(obj)?;
    let now = now_ms();
    let calc_id = obj
        .get("calcId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("clc_{now}"));
    let metric = obj
        .get("metric")
        .or_else(|| obj.get("metricKey"))
        .and_then(Value::as_str)
        .unwrap_or("value")
        .to_owned();
    let formula_id = obj
        .get("formulaId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("formula:{metric}:{op:?}"));
    let entity = obj
        .get("entity")
        .or_else(|| obj.get("entityId"))
        .or_else(|| obj.get("sourceId"))
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_owned();

    let unit = parse_unit(obj.get("unit"));

    let mut inputs = if obj.get("inputs").is_some() {
        parse_inputs_array(obj)?
    } else {
        Vec::new()
    };

    if inputs.is_empty() {
        // Resolve optional source URLs from persisted Context units for rich lineage.
        let source_urls =
            load_source_urls(scraper, tenant, obj.get("sourceId").and_then(Value::as_str));

        if let (Some(base), Some(curr)) = (
            obj.get("base").and_then(Value::as_f64),
            obj.get("curr").and_then(Value::as_f64),
        ) {
            let base_period = obj
                .get("basePeriod")
                .and_then(Value::as_str)
                .unwrap_or("t0")
                .to_owned();
            let curr_period = obj
                .get("currPeriod")
                .and_then(Value::as_str)
                .unwrap_or("t1")
                .to_owned();
            let url0 = source_urls
                .first()
                .cloned()
                .unwrap_or_else(|| format!("inline://{entity}/{base_period}"));
            let url1 = source_urls
                .get(1)
                .or_else(|| source_urls.first())
                .cloned()
                .unwrap_or_else(|| format!("inline://{entity}/{curr_period}"));
            let pts = vec![
                make_point(now, base_period, base, "u_base", url0, 1),
                make_point(now + 1, curr_period, curr, "u_curr", url1, 2),
            ];
            inputs.push(AlignedInputSeries {
                series_id: format!("{entity}_{metric}"),
                entity_id: entity,
                metric_key: metric,
                unit,
                points: pts,
                max_missing_rate: None,
                fx_rates: BTreeMap::new(),
                allow_ytd_differencing: false,
                allow_forecast: false,
            });
        } else if let Some(vals) = obj.get("values").and_then(Value::as_array) {
            let mut pts = Vec::with_capacity(vals.len());
            for (i, v) in vals.iter().enumerate() {
                let f = v
                    .as_f64()
                    .ok_or_else(|| ApiError::invalid(format!("values[{i}] must be numeric")))?;
                let url = source_urls
                    .get(i)
                    .or_else(|| source_urls.first())
                    .cloned()
                    .unwrap_or_else(|| format!("inline://{entity}/p{i}"));
                pts.push(make_point(
                    now + i as u64,
                    format!("p{i}"),
                    f,
                    &format!("u_{i}"),
                    url,
                    (i + 1) as u64,
                ));
            }
            inputs.push(AlignedInputSeries {
                series_id: format!("{entity}_{metric}"),
                entity_id: entity,
                metric_key: metric,
                unit,
                points: pts,
                max_missing_rate: None,
                fx_rates: BTreeMap::new(),
                allow_ytd_differencing: false,
                allow_forecast: false,
            });
        } else {
            return Err(ApiError::invalid(
                "compute calc requires 'inputs', ('base' + 'curr'), or 'values'",
            ));
        }
    }

    let weights: Vec<f64> = obj
        .get("weights")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default();

    Ok(CalcRequest {
        calc_id,
        formula_id,
        op,
        inputs,
        weights,
        matrix_lhs: None,
        matrix_rhs: None,
        precision: PrecisionSpec::default(),
        missing_policy: MissingPolicy::Reject,
        correlation: obj
            .get("correlation")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        skip_align_check: obj
            .get("skipAlignCheck")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn parse_unit(val: Option<&Value>) -> ComputeUnit {
    let Some(v) = val else {
        return ComputeUnit::Dimensionless;
    };
    if let Ok(u) = from_value_flex::<ComputeUnit>(v) {
        return u;
    }
    match v.as_str().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("ratio") => ComputeUnit::Ratio,
        Some("%" | "percent" | "pct") => ComputeUnit::Percent,
        Some("dimensionless" | "1" | "") | None => ComputeUnit::Dimensionless,
        Some(other) => ComputeUnit::Custom(other.to_owned()),
    }
}

fn load_source_urls(
    scraper: &Scraper,
    tenant: Option<&str>,
    source_id: Option<&str>,
) -> Vec<String> {
    let Some(store) = scraper.store_ref() else {
        return Vec::new();
    };
    let Some(sid) = source_id.filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let cs = store.context_for(tenant);
    let Ok(units) = cs.load_all_live_units(sid) else {
        return Vec::new();
    };
    let mut urls = Vec::new();
    for u in units {
        if !urls.contains(&u.location.source_url) {
            urls.push(u.location.source_url);
        }
    }
    urls
}

fn make_point(
    ts: u64,
    period: String,
    value: f64,
    unit_id: &str,
    url: String,
    rev: u64,
) -> SeriesPoint {
    let rev_id = format!("rev_{rev}");
    SeriesPoint {
        timestamp_ms: ts,
        period_label: period,
        calendar: CalendarKind::Calendar,
        flow: FlowKind::PeriodStandalone,
        value: Some(value),
        std_err: None,
        interval: None,
        evidence: EvidenceRef {
            evidence_id: EvidenceRef::compute_id(unit_id, &rev_id, EvidencePolarity::Supports),
            epistemic_kind: EpistemicKind::Evidence,
            polarity: EvidencePolarity::Supports,
            unit_id: unit_id.to_owned(),
            revision_id: rev_id,
            content_hash: blake3::hash(format!("{value}").as_bytes())
                .to_hex()
                .to_string(),
            doc_id: format!("doc_{unit_id}"),
            resource_key: url.clone(),
            source_url: url.clone(),
            origin_root: url.clone(),
            origin_independent: true,
            byte_start: 0,
            byte_end: 0,
            page_number: None,
            heading_path: Vec::new(),
            observed_at_ms: ts,
            valid_from: None,
            valid_until: None,
            unit_status: UnitStatus::Active,
            excerpt: format!("{value}"),
            explicitly_cited: true,
            match_reason: "calc_input".to_owned(),
        },
        revision: rev,
        origin_root: url,
    }
}
