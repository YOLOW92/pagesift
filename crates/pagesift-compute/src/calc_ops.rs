//! Internal sample-extraction, regression-matrix assembly, and `ComputeStore`
//! persistence helpers for `calc.rs`.

use pagesift_graph::resolve::EvidenceRef;
use pagesift_store::{ComputeStore, StoreWriteOp};

use crate::ComputeError;
use crate::types::{
    AlignedInputSeries, CalcArtifact, CalcRequest, CalendarKind, ComputeData, FlowKind,
    MissingPolicy, SeriesPoint,
};

// [策略] 单个计算结果最大保留历史版本数 64（防止 krev 无界增长）
const MAX_CALC_REVISIONS: usize = 64;

#[derive(Debug, Clone, Copy)]
pub(crate) struct ScalarSample {
    pub(crate) val: f64,
    pub(crate) se: Option<f64>,
    pub(crate) iv: Option<(f64, f64)>,
}

pub(crate) type WeightedSampleBatch = (Vec<ScalarSample>, Vec<f64>, Vec<String>);
pub(crate) type CrossSectionalBatch = (Vec<ScalarSample>, Vec<String>);

pub(crate) fn extract_point_sample(
    series: &AlignedInputSeries,
    idx: usize,
    policy: MissingPolicy,
) -> Result<Option<ScalarSample>, ComputeError> {
    let pt = series.points.get(idx).ok_or_else(|| {
        ComputeError::IncompleteSeries(format!("series '{}' missing index {idx}", series.series_id))
    })?;
    match pt.value {
        Some(v) => {
            if !v.is_finite() {
                return Err(ComputeError::NonFiniteResult(format!(
                    "{}[{idx}]",
                    series.series_id
                )));
            }
            let se = pt.std_err.filter(|s| s.is_finite() && *s >= 0.0);
            let iv = match pt.interval {
                Some((lo, hi)) => {
                    if !lo.is_finite() || !hi.is_finite() {
                        return Err(ComputeError::NonFiniteResult(format!(
                            "{}[{idx}].interval",
                            series.series_id
                        )));
                    }
                    Some((lo.min(hi), lo.max(hi)))
                }
                None => None,
            };
            Ok(Some(ScalarSample { val: v, se, iv }))
        }
        None => match policy {
            MissingPolicy::Reject => Err(ComputeError::MissingValue(format!(
                "{}[{idx}] ({})",
                series.series_id, pt.period_label
            ))),
            MissingPolicy::DropMissingPairs => Ok(None),
        },
    }
}

pub(crate) fn collect_weighted_samples(
    inputs: &[AlignedInputSeries],
    weights: &[f64],
    policy: MissingPolicy,
) -> Result<WeightedSampleBatch, ComputeError> {
    let mut samples = Vec::new();
    let mut used_w = Vec::new();
    let mut labels = Vec::new();
    if inputs.len() == 1 {
        let s = &inputs[0];
        for i in 0..s.points.len() {
            let w = weights.get(i).copied().unwrap_or(1.0);
            if let Some(smp) = extract_point_sample(s, i, policy)? {
                samples.push(smp);
                used_w.push(w);
                labels.push(s.points[i].period_label.clone());
            }
        }
    } else {
        for (idx, s) in inputs.iter().enumerate() {
            let w = weights.get(idx).copied().unwrap_or(1.0);
            let p_idx = s.points.len().saturating_sub(1);
            if let Some(smp) = extract_point_sample(s, p_idx, policy)? {
                samples.push(smp);
                used_w.push(w);
                labels.push(s.entity_id.clone());
            }
        }
    }
    Ok((samples, used_w, labels))
}

pub(crate) fn collect_cross_sectional(
    inputs: &[AlignedInputSeries],
    policy: MissingPolicy,
) -> Result<CrossSectionalBatch, ComputeError> {
    let mut samples = Vec::new();
    let mut labels = Vec::new();
    if inputs.len() == 1 {
        let s = &inputs[0];
        for i in 0..s.points.len() {
            if let Some(smp) = extract_point_sample(s, i, policy)? {
                samples.push(smp);
                labels.push(s.points[i].period_label.clone());
            }
        }
    } else {
        for s in inputs {
            let p_idx = s.points.len().saturating_sub(1);
            if let Some(smp) = extract_point_sample(s, p_idx, policy)? {
                samples.push(smp);
                labels.push(s.entity_id.clone());
            }
        }
    }
    Ok((samples, labels))
}

pub(crate) fn extract_regression_inputs(
    inputs: &[AlignedInputSeries],
    req: &CalcRequest,
) -> Result<(Vec<Vec<f64>>, Vec<f64>), ComputeError> {
    if let Some(ComputeData::Matrix { rows, cols, data }) = &req.matrix_lhs {
        if *rows == 0 || *cols == 0 || data.len() != rows * cols {
            return Err(ComputeError::InvalidInput(
                "invalid regression matrix".to_owned(),
            ));
        }
        let y_vals: Vec<f64> = if let Some(ComputeData::Vector(v)) = &req.matrix_rhs {
            v.clone()
        } else if let Some(y_series) = inputs.first() {
            let mut out = Vec::with_capacity(y_series.points.len());
            for i in 0..y_series.points.len() {
                let Some(s) = extract_point_sample(y_series, i, MissingPolicy::Reject)? else {
                    continue;
                };
                out.push(s.val);
            }
            out
        } else {
            return Err(ComputeError::IncompleteSeries(
                "missing regression target y".to_owned(),
            ));
        };
        if y_vals.len() != *rows {
            return Err(ComputeError::IncompleteSeries(format!(
                "regression rows ({rows}) != target length ({})",
                y_vals.len()
            )));
        }
        let mut mat_rows = Vec::with_capacity(*rows);
        for r in 0..*rows {
            mat_rows.push(data[r * cols..(r + 1) * cols].to_vec());
        }
        return Ok((mat_rows, y_vals));
    }

    if inputs.len() < 2 {
        return Err(ComputeError::IncompleteSeries(
            "OlsRegression requires target series plus >= 1 predictor series".to_owned(),
        ));
    }
    let y_series = &inputs[0];
    let n = y_series.points.len();
    for x in &inputs[1..] {
        if x.points.len() != n {
            return Err(ComputeError::IncompleteSeries(
                "regression predictor series length mismatch".to_owned(),
            ));
        }
    }
    let mut rows = Vec::new();
    let mut ys = Vec::new();
    for i in 0..n {
        let Some(y_smp) = extract_point_sample(y_series, i, req.missing_policy)? else {
            continue;
        };
        let mut row = Vec::with_capacity(inputs.len() - 1);
        let mut skip = false;
        for x in &inputs[1..] {
            match extract_point_sample(x, i, req.missing_policy)? {
                Some(xs) => row.push(xs.val),
                None => {
                    skip = true;
                    break;
                }
            }
        }
        if !skip {
            rows.push(row);
            ys.push(y_smp.val);
        }
    }
    Ok((rows, ys))
}

/// Persist a `CalcArtifact` in `ComputeStore` (`kclc`, `krev`, and `kidx`).
pub fn persist_calc_artifact(
    store: &ComputeStore<'_>,
    artifact: &mut CalcArtifact,
) -> Result<(), ComputeError> {
    let next_ver = match store.get_raw("kclc", &[&artifact.calc_id])? {
        Some(prev_bytes) => {
            let prev: CalcArtifact = serde_json::from_slice(&prev_bytes)
                .map_err(|e| ComputeError::InvalidInput(format!("corrupt kclc record: {e}")))?;
            prev.version.saturating_add(1)
        }
        None => artifact.version.max(1),
    };
    artifact.version = next_ver;

    let bytes = serde_json::to_vec(artifact)
        .map_err(|e| ComputeError::InvalidInput(format!("serialize calc artifact: {e}")))?;
    let ver_str = format!("{:020}", artifact.version);

    let mut idx_ids: Vec<String> = match store.get_raw("kidx", &["calc_ids"])? {
        Some(raw) => serde_json::from_slice(&raw).unwrap_or_default(),
        None => Vec::new(),
    };
    if !idx_ids.iter().any(|id| id == &artifact.calc_id) {
        idx_ids.push(artifact.calc_id.clone());
    }
    let idx_bytes = serde_json::to_vec(&idx_ids)
        .map_err(|e| ComputeError::InvalidInput(format!("serialize kidx: {e}")))?;

    let mut ops = vec![
        StoreWriteOp::Put {
            tag: "kclc".to_owned(),
            parts: vec![artifact.calc_id.clone()],
            payload: bytes.clone(),
        },
        StoreWriteOp::Put {
            tag: "krev".to_owned(),
            parts: vec![artifact.calc_id.clone(), ver_str],
            payload: bytes,
        },
        StoreWriteOp::Put {
            tag: "kidx".to_owned(),
            parts: vec!["calc_ids".to_owned()],
            payload: idx_bytes,
        },
    ];

    let rev_parts = store.list_parts("krev", &[&artifact.calc_id])?;
    if rev_parts.len() >= MAX_CALC_REVISIONS {
        let drop_n = rev_parts.len() + 1 - MAX_CALC_REVISIONS;
        for old in rev_parts.into_iter().take(drop_n) {
            ops.push(StoreWriteOp::Delete {
                tag: "krev".to_owned(),
                parts: old,
            });
        }
    }

    store.commit_batch(&ops)?;
    Ok(())
}

/// Load a persisted calculation artifact from `kclc`.
pub fn load_calc_artifact(
    store: &ComputeStore<'_>,
    calc_id: &str,
) -> Result<Option<CalcArtifact>, ComputeError> {
    let Some(bytes) = store.get_raw("kclc", &[calc_id])? else {
        return Ok(None);
    };
    let art: CalcArtifact = serde_json::from_slice(&bytes)
        .map_err(|e| ComputeError::InvalidInput(format!("decode kclc: {e}")))?;
    Ok(Some(art))
}

/// Helper to construct a `SeriesPoint` with `origin_root` synced to its `EvidenceRef`.
#[allow(clippy::too_many_arguments)]
pub fn make_series_point(
    timestamp_ms: u64,
    period_label: impl Into<String>,
    calendar: CalendarKind,
    flow: FlowKind,
    value: Option<f64>,
    std_err: Option<f64>,
    interval: Option<(f64, f64)>,
    evidence: EvidenceRef,
    revision: u64,
) -> SeriesPoint {
    let origin_root = evidence.origin_root.clone();
    SeriesPoint {
        timestamp_ms,
        period_label: period_label.into(),
        calendar,
        flow,
        value,
        std_err,
        interval,
        evidence,
        revision,
        origin_root,
    }
}
