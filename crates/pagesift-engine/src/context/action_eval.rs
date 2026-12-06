//! Coverage diagnosis, gap utility scoring, `ActionMode::Verify` deterministic field verification,
//! and automatic hard-ground-truth feedback ingestion into [`ContextLearnState`].

use std::collections::BTreeMap;
use std::time::Instant;

use pagesift_api::ApiError;
use pagesift_extract::context::{
    ContextLearnState, FieldClaimInput, FieldVerificationReport, FieldVerificationStatus,
    PackAdaptHints, PackTaskKind, verify_fields_against_report,
};
use pagesift_graph::CitationEdge;
use pagesift_graph::context::{
    ActionMode, ContextActionOutcome, ContextActionRequest, ContextPack, ContextSearchReport,
    CoverageDiagnosis, InformationGap, StoppingReason,
};
use pagesift_stat::Delta;
use pagesift_stat::coverage::{CoverageEstimate, chapman_capture_recapture, good_turing_unseen};
use pagesift_store::now_store_ms;
use serde_json::{Map, Value};

use crate::context::feedback::{
    FeedbackIngestSummary, FeedbackSample, FeedbackSignalKind, persist_hard_feedback,
    record_feedback_samples,
};
use crate::context::ingest::{LoadedContextCorpus, affinity_key};
use crate::engine::{Scraper, cpu_task_keyed};

/// Extended Action result carrying optional deterministic field verification and feedback summary.
#[derive(Debug, Clone)]
pub struct ActionExecutionResult {
    pub outcome: ContextActionOutcome,
    pub field_verification: Option<FieldVerificationReport>,
    pub feedback_summary: Option<FeedbackIngestSummary>,
}

/// Outcome of evaluating `ActionMode::Verify` fields and deriving hard-GT feedback samples.
#[derive(Debug, Clone, Default)]
pub struct VerifyEvalOutcome {
    pub field_report: Option<FieldVerificationReport>,
    pub field_gaps: Vec<InformationGap>,
    pub feedback_samples: Vec<FeedbackSample>,
    pub feedback_summary: Option<FeedbackIngestSummary>,
}

/// Build [`PackAdaptHints`] for an Action request, preserving caller-explicit selector/ordering choices.
pub fn pack_hints_for_action(
    req: &ContextActionRequest,
    selector_explicit: bool,
    ordering_explicit: bool,
) -> PackAdaptHints {
    let task_kind = match req.mode {
        ActionMode::Verify => Some(PackTaskKind::Verify),
        ActionMode::Research => Some(PackTaskKind::Research),
        ActionMode::Context | ActionMode::Watch | ActionMode::Changes => None,
    };
    PackAdaptHints {
        task_kind,
        selector_explicit,
        ordering_explicit,
    }
}

/// Inspect a normalized JSON request map to determine whether `selector` or `ordering`
/// was explicitly specified by the caller (either at top-level or inside nested `pack`).
pub(crate) fn detect_explicit_pack_overrides(obj: &Map<String, Value>) -> (bool, bool) {
    let target = obj.get("pack").and_then(Value::as_object).unwrap_or(obj);
    let sel_exp = target.get("selector").is_some_and(|v| !v.is_null());
    let ord_exp = target.get("ordering").is_some_and(|v| !v.is_null());
    (sel_exp, ord_exp)
}

/// Parse optional `verifyFields` / `candidateFields` array from a JSON Context Verify request.
pub(crate) fn parse_verify_fields(
    obj: &Map<String, Value>,
) -> Result<Vec<FieldClaimInput>, ApiError> {
    let raw = obj
        .get("verifyFields")
        .or_else(|| obj.get("candidateFields"));
    let Some(val) = raw else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let arr = val.as_array().ok_or_else(|| {
        ApiError::invalid("'verifyFields' must be an array of field claim objects")
    })?;
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let claim: FieldClaimInput = serde_json::from_value(item.clone())
            .map_err(|e| ApiError::invalid(format!("invalid 'verifyFields[{idx}]': {e}")))?;
        if claim.field_name.trim().is_empty() {
            return Err(ApiError::invalid(format!(
                "'verifyFields[{idx}].fieldName' must not be empty"
            )));
        }
        out.push(claim);
    }
    Ok(out)
}

/// Execute retrieval (with dynamic intent fusion + 2-hop citation recall), required-field coverage,
/// gated Good-Turing / Chapman diagnostics, and information-gap detection on the resident CPU pool.
pub(crate) async fn evaluate_corpus_and_gaps(
    corpus: &LoadedContextCorpus,
    citations: &[CitationEdge],
    req: &ContextActionRequest,
    closed_scope: bool,
    learn: &mut ContextLearnState,
) -> Result<
    (
        ContextSearchReport,
        u64,
        CoverageDiagnosis,
        Vec<InformationGap>,
    ),
    ApiError,
> {
    // O(1) `Arc::clone` — zero deep copy of `ContextIndex` across worker threads!
    let idx = corpus.index.clone();
    let conflicts = corpus.conflicts.clone();
    let clusters = corpus.fact_clusters.clone();
    let vis = corpus.visibilities.clone();
    let cit_owned = citations.to_vec();
    let sreq = req.pack.search.clone();
    let mut learn_clone = learn.clone();
    let min_indep = req.min_independent_sources;
    let max_stale = req.max_staleness_ms;
    let now = now_store_ms();

    let key = affinity_key(&sreq.query);
    let (report, elapsed_us, cov, gaps, learn_after) = cpu_task_keyed(key, move || {
        let t0 = Instant::now();
        let rep = idx.search_with_citations(
            &sreq,
            &conflicts,
            &clusters,
            &cit_owned,
            vis,
            &mut learn_clone,
        );
        let elapsed_us = t0.elapsed().as_micros() as u64;

        // Evaluate required field coverage
        let req_fields = &sreq.required_fields;
        let mut missing_fields = Vec::new();
        for f in req_fields {
            let low = f.to_ascii_lowercase();
            let covered = rep.hits.iter().any(|h| {
                h.unit.status.is_verified_active()
                    && (h
                        .unit
                        .evidence_spans
                        .iter()
                        .any(|ev| ev.field_path.to_ascii_lowercase().contains(&low))
                        || h.unit.text.to_ascii_lowercase().contains(&low))
            });
            if !covered {
                missing_fields.push(f.clone());
            }
        }
        let field_cov = if req_fields.is_empty() {
            if rep.hits.is_empty() { 0.0 } else { 1.0 }
        } else {
            ((req_fields.len() - missing_fields.len()) as f32 / req_fields.len() as f32)
                .clamp(0.0, 1.0)
        };

        // Gated Good–Turing over independent origin roots & Chapman dual-strategy overlap
        let mut root_counts: BTreeMap<&str, u64> = BTreeMap::new();
        let mut n_lex = 0u64;
        let mut n_sketch = 0u64;
        let mut n_both = 0u64;
        for h in &rep.hits {
            if h.unit.origin_independent {
                *root_counts.entry(h.unit.origin_root.as_str()).or_insert(0) += 1;
            }
            let has_lex = h
                .matched_strategies
                .iter()
                .any(|s| s == "lexical_bm25" || s == "exact_symbol");
            let has_sk = h.matched_strategies.iter().any(|s| s == "semantic_sketch");
            if has_lex {
                n_lex += 1;
            }
            if has_sk {
                n_sketch += 1;
            }
            if has_lex && has_sk {
                n_both += 1;
            }
        }
        let counts_vec: Vec<u64> = root_counts.values().copied().collect();
        let gt = good_turing_unseen(closed_scope, &counts_vec, None, Delta::DEFAULT);
        let arm_union = (n_lex + n_sketch).saturating_sub(n_both);
        let corr = if arm_union == 0 {
            1.0
        } else {
            n_both as f64 / arm_union as f64
        };
        let cr =
            chapman_capture_recapture(closed_scope, n_lex, n_sketch, n_both, corr, Delta::DEFAULT);

        let (estimable, gt_pt, gt_hi, not_est_reason) = match gt {
            CoverageEstimate::Estimable { point, ci_high, .. } => {
                (true, Some(point), Some(ci_high), None)
            }
            CoverageEstimate::NotEstimable { reason } => {
                (false, None, None, Some(reason.to_owned()))
            }
        };

        let cov = CoverageDiagnosis {
            term_coverage: rep.dimensions.coverage,
            required_field_coverage: field_cov,
            independent_sources_observed: rep.independent_source_count,
            min_independent_sources_required: min_indep,
            estimable,
            good_turing_unseen: gt_pt,
            good_turing_ci_high: gt_hi,
            capture_recapture_total: cr.point(),
            not_estimable_reason: not_est_reason,
        };

        let mut gaps = Vec::new();
        if rep.hits.is_empty() {
            gaps.push(InformationGap {
                kind: "no_matching_units".to_owned(),
                target: sreq.query.clone(),
                detail: "no verified knowledge units matched query".to_owned(),
            });
        // [策略] 查询核心词覆盖率低于 75% 时报告词面覆盖缺口
        } else if rep.dimensions.coverage < 0.75 {
            gaps.push(InformationGap {
                kind: "partial_query_coverage".to_owned(),
                target: sreq.query.clone(),
                detail: format!("query term coverage {:.2} < 0.75", rep.dimensions.coverage),
            });
        }
        for mf in missing_fields {
            gaps.push(InformationGap {
                kind: "missing_required_field".to_owned(),
                target: mf,
                detail: "required field lacks verified unit evidence".to_owned(),
            });
        }
        if rep.independent_source_count < min_indep {
            gaps.push(InformationGap {
                kind: "insufficient_independent_sources".to_owned(),
                target: format!(
                    "observed={},required={min_indep}",
                    rep.independent_source_count
                ),
                detail: "independent origin roots below threshold".to_owned(),
            });
        }
        if let Some(stale_limit) = max_stale {
            let any_stale = rep.hits.is_empty()
                || rep
                    .hits
                    .iter()
                    .any(|h| now.saturating_sub(h.unit.observed_at_ms) > stale_limit);
            if any_stale {
                gaps.push(InformationGap {
                    kind: "stale_evidence".to_owned(),
                    target: format!("maxStalenessMs={stale_limit}"),
                    detail: "existing units exceed requested freshness window".to_owned(),
                });
            }
        }

        (rep, elapsed_us, cov, gaps, learn_clone)
    })
    .await?;

    *learn = learn_after;
    Ok((report, elapsed_us, cov, gaps))
}

/// Compute expected information utility for Howard VOI acquisition decisions.
pub(crate) fn compute_gap_utility(gaps: &[InformationGap], req: &ContextActionRequest) -> f64 {
    if gaps.is_empty() {
        return 0.0;
    }
    let mut u = 0.0f64;
    for g in gaps {
        u += match g.kind.as_str() {
            "no_matching_units" | "missing_required_field" | "contradicted_field" => 1.0,
            "insufficient_independent_sources" | "stale_evidence" | "unverified_field" => 0.85, // [策略] 独立信源不足/陈旧证据/字段未核验效用权重 0.85
            _ => 0.45, // [策略] 一般词面覆盖不足效用权重 0.45
        };
    }
    if req.mode == ActionMode::Verify {
        u *= 1.5; // [策略] Verify 核验模式提升信息价值权重 1.5 倍防止过早停止
    }
    u
}

/// Deterministically evaluate `ActionMode::Verify` explicit field claims and produce
/// hard-ground-truth [`FeedbackSample`]s ONLY when deterministic field checks actually ran.
///
/// Never self-bootstraps retriever lexical coverage as ground truth when `candidate_fields` is empty.
pub fn evaluate_verify_mode(
    req: &ContextActionRequest,
    report: &ContextSearchReport,
    candidate_fields: &[FieldClaimInput],
) -> VerifyEvalOutcome {
    if req.mode != ActionMode::Verify || candidate_fields.is_empty() {
        return VerifyEvalOutcome::default();
    }

    let mut field_gaps = Vec::new();
    let mut feedback_samples = Vec::new();

    let field_report = verify_fields_against_report(candidate_fields, report);
    let hit_score_by_uid: BTreeMap<&str, f32> = report
        .hits
        .iter()
        .map(|h| (h.unit.unit_id.as_str(), h.rank_score))
        .collect();
    let top_score = report.hits.first().map(|h| h.rank_score).unwrap_or(0.5);

    for f in &field_report.fields {
        match f.status {
            FieldVerificationStatus::Verified => {}
            FieldVerificationStatus::Unverified => {
                field_gaps.push(InformationGap {
                    kind: "unverified_field".to_owned(),
                    target: f.field_name.clone(),
                    detail: if f.reasons.is_empty() {
                        "field could not be deterministically verified; downgraded to null"
                            .to_owned()
                    } else {
                        f.reasons.join("; ")
                    },
                });
            }
            FieldVerificationStatus::Contradicted => {
                field_gaps.push(InformationGap {
                    kind: "contradicted_field".to_owned(),
                    target: f.field_name.clone(),
                    detail: if f.reasons.is_empty() {
                        "field contradicted by verified source evidence; downgraded to null"
                            .to_owned()
                    } else {
                        f.reasons.join("; ")
                    },
                });
            }
        }

        if field_report.is_hard_ground_truth {
            let raw_score = f
                .evidence_unit_id
                .as_deref()
                .and_then(|uid| hit_score_by_uid.get(uid).copied())
                .unwrap_or(top_score);
            feedback_samples.push(FeedbackSample {
                raw_score,
                grounded_correct: f.status == FieldVerificationStatus::Verified,
                signal_kind: FeedbackSignalKind::DeterministicFieldVerify,
                reason: Some(format!("field:{}:{:?}", f.field_name, f.status)),
            });
        }
    }

    VerifyEvalOutcome {
        field_report: Some(field_report),
        field_gaps,
        feedback_samples,
        feedback_summary: None,
    }
}

/// Finalize `ActionMode::Verify` deterministic field verification, update gaps/stopping reason,
/// and automatically persist hard-ground-truth feedback into [`ContextLearnState`].
#[allow(clippy::too_many_arguments)]
pub(crate) async fn finalize_verify_and_feedback(
    scraper: &Scraper,
    tenant: Option<&str>,
    req: &ContextActionRequest,
    report: &ContextSearchReport,
    candidate_fields: &[FieldClaimInput],
    learn_healthy: bool,
    gaps: &mut Vec<InformationGap>,
    stopping_reason: &mut StoppingReason,
    pack: &mut Option<ContextPack>,
    learn: &mut ContextLearnState,
) -> Result<VerifyEvalOutcome, ApiError> {
    if req.mode != ActionMode::Verify {
        return Ok(VerifyEvalOutcome::default());
    }

    let mut eval = evaluate_verify_mode(req, report, candidate_fields);
    if !eval.field_gaps.is_empty() {
        gaps.extend(eval.field_gaps.clone());
        if *stopping_reason == StoppingReason::Sufficient {
            *stopping_reason = if req.allow_network_acquisition {
                StoppingReason::NoNewEvidence
            } else {
                StoppingReason::PermissionRestricted
            };
        }
    }

    if let Some(ref frep) = eval.field_report
        && !frep.all_verified
        && let Some(p) = pack.as_mut()
    {
        p.warnings.push(format!(
            "field_verify:verified={},unverified={},contradicted={}",
            frep.verified_count, frep.unverified_count, frep.contradicted_count
        ));
    }

    if !eval.feedback_samples.is_empty() && req.pack.search.learn_enabled && learn_healthy {
        let summary = if scraper.store_ref().is_some() {
            let (sum, updated_state) =
                persist_hard_feedback(scraper, tenant, &eval.feedback_samples).await?;
            *learn = updated_state;
            sum
        } else {
            record_feedback_samples(learn, &eval.feedback_samples)
        };
        if summary.drift_triggered
            && let Some(p) = pack.as_mut()
        {
            p.warnings.push("learn_drift_fallback_triggered".to_owned());
        }
        eval.feedback_summary = Some(summary);
    }

    Ok(eval)
}
