//! Adaptive selection of [`PackSelector`] and [`PackOrdering`] based on task type,
//! candidate density, active conflict count, and budget ratio while strictly honoring
//! caller-explicit overrides.

use std::collections::BTreeSet;

use pagesift_graph::context::{
    ContextPackRequest, ContextSearchReport, PackOrdering, PackSelector, UnitKind,
};
use serde::{Deserialize, Serialize};

use crate::context::tokenize_unified::analyze_query;

// [策略] 有界 DPP L-ensemble 在候选数 <= 32 时兼具谱多样性与极低 Cholesky 开销
const DPP_MAX_CANDIDATES: usize = 32;
// [策略] 候选供给超过预算容量 1.50x 且预算比 < 0.75 时视为高密度紧预算竞争场景
const HIGH_DENSITY_THRESHOLD: f32 = 1.50;
const TIGHT_BUDGET_RATIO: f32 = 0.75;
// [策略] 预算比 >= 1.05（所有候选均宽裕可容纳）时直接走 TopKGreedy 零开销保序
const PLENTIFUL_BUDGET_RATIO: f32 = 1.05;

/// High-level task archetype driving adaptive context packing strategy selection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PackTaskKind {
    #[default]
    General,
    Verify,
    Research,
    CodeOrSymbol,
    TemporalTimeline,
    ExtractStructured,
}

/// Optional caller hints controlling adaptive pack strategy and explicit override preservation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PackAdaptHints {
    /// Optional explicit task kind (inferred deterministically from request/report when `None`).
    pub task_kind: Option<PackTaskKind>,
    /// When `true`, `req.selector` was explicitly requested and MUST NOT be overridden.
    pub selector_explicit: bool,
    /// When `true`, `req.ordering` was explicitly requested and MUST NOT be overridden.
    pub ordering_explicit: bool,
}

impl PackAdaptHints {
    /// Fully adaptive mode (allows adapting both selector and ordering).
    pub const fn auto() -> Self {
        Self {
            task_kind: None,
            selector_explicit: false,
            ordering_explicit: false,
        }
    }

    /// Infer explicitness from non-default fields on [`ContextPackRequest`]:
    /// any non-default selector or ordering is treated as caller-explicit and never overridden.
    pub fn from_request_defaults(req: &ContextPackRequest) -> Self {
        Self {
            task_kind: None,
            selector_explicit: req.selector != PackSelector::default(),
            ordering_explicit: req.ordering != PackOrdering::default(),
        }
    }

    /// Preserve both `req.selector` and `req.ordering` unconditionally.
    pub const fn explicit_only() -> Self {
        Self {
            task_kind: None,
            selector_explicit: true,
            ordering_explicit: true,
        }
    }
}

/// Auditable decision record emitted by [`adapt_pack_strategy`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PackAdaptDecision {
    pub selector: PackSelector,
    pub ordering: PackOrdering,
    pub task_kind: PackTaskKind,
    pub candidate_density: f32,
    pub budget_ratio: f32,
    pub conflict_count: usize,
    pub selector_adapted: bool,
    pub ordering_adapted: bool,
    pub reason: &'static str,
}

/// Deterministically infer [`PackTaskKind`] from query features, temporal constraints,
/// required fields, conflicts, and retrieved hit structure.
pub fn infer_pack_task_kind(
    req: &ContextPackRequest,
    report: &ContextSearchReport,
) -> PackTaskKind {
    let q_analysis = analyze_query(&req.search.query);
    let q_feat = &q_analysis.features;
    let lower_q = req.search.query.to_ascii_lowercase();

    let has_verify_cue = !report.conflicts.is_empty()
        || lower_q.contains("verify")
        || lower_q.contains("audit")
        || lower_q.contains("contradict")
        || req.search.query.contains("核验")
        || req.search.query.contains("冲突");
    if has_verify_cue {
        return PackTaskKind::Verify;
    }

    let has_year_anchor = q_feat.entity_anchors.iter().any(|a| a.starts_with("year:"));
    if req.search.as_of_ms.is_some() || req.search.effective_at_ms.is_some() || has_year_anchor {
        return PackTaskKind::TemporalTimeline;
    }

    let table_hits = report
        .hits
        .iter()
        .filter(|h| h.unit.kind == UnitKind::Table)
        .count();
    if !req.search.required_fields.is_empty()
        || (!report.hits.is_empty() && table_hits * 2 >= report.hits.len())
    {
        return PackTaskKind::ExtractStructured;
    }

    let code_hits = report
        .hits
        .iter()
        .filter(|h| h.unit.kind == UnitKind::CodeBlock)
        .count();
    if (!q_feat.exact_symbols.is_empty()
        && q_feat.exact_symbols.len() >= q_analysis.lexical_concepts.len().max(1))
        || (!report.hits.is_empty() && code_hits * 2 >= report.hits.len())
    {
        return PackTaskKind::CodeOrSymbol;
    }

    if report.hits.len() >= 6 && report.independent_source_count >= 3 {
        return PackTaskKind::Research;
    }

    PackTaskKind::General
}

/// Dynamically choose [`PackSelector`] and [`PackOrdering`] from task kind, candidate density,
/// conflict load, and budget ratio while strictly preserving explicit caller choices.
pub fn adapt_pack_strategy(
    req: &ContextPackRequest,
    report: &ContextSearchReport,
    effective_budget: usize,
    total_candidate_tokens: usize,
    hints: PackAdaptHints,
) -> PackAdaptDecision {
    let task_kind = hints
        .task_kind
        .unwrap_or_else(|| infer_pack_task_kind(req, report));
    let n_hits = report.hits.len();
    let conflict_count = report.conflicts.len();

    let budget_ratio = if total_candidate_tokens == 0 {
        1.0
    } else {
        (effective_budget as f32) / (total_candidate_tokens as f32)
    };
    let candidate_density = if effective_budget == 0 {
        n_hits as f32
    } else {
        (total_candidate_tokens as f32) / (effective_budget as f32)
    };

    let distinct_resources: BTreeSet<&str> = report
        .hits
        .iter()
        .map(|h| h.unit.location.resource_key.as_str())
        .collect();
    let single_doc_narrative = distinct_resources.len() <= 1 && n_hits >= 2;

    let (selector, sel_reason) = if hints.selector_explicit {
        (req.selector, "explicit_selector_preserved")
    } else if conflict_count > 0
        || matches!(
            task_kind,
            PackTaskKind::Verify | PackTaskKind::ExtractStructured
        )
    {
        (
            PackSelector::SubmodularClosure,
            "conflicts_or_structured_closure",
        )
    } else if n_hits <= 3 || budget_ratio >= PLENTIFUL_BUDGET_RATIO {
        (PackSelector::TopKGreedy, "low_pressure_or_plentiful_budget")
    } else if task_kind == PackTaskKind::CodeOrSymbol
        && candidate_density <= 1.80
        && report.independent_source_count <= 2
    {
        (PackSelector::TopKGreedy, "exact_symbol_precision_first")
    } else if candidate_density >= HIGH_DENSITY_THRESHOLD
        && budget_ratio < TIGHT_BUDGET_RATIO
        && n_hits > DPP_MAX_CANDIDATES
    {
        (PackSelector::MmrGreedy, "large_dense_pool_linear_mmr")
    } else if (task_kind == PackTaskKind::Research || report.independent_source_count >= 3)
        && candidate_density >= HIGH_DENSITY_THRESHOLD
        && budget_ratio < TIGHT_BUDGET_RATIO
        && n_hits <= DPP_MAX_CANDIDATES
    {
        (
            PackSelector::BoundedDpp,
            "dense_multi_source_spectral_diversity",
        )
    } else {
        (
            PackSelector::SubmodularClosure,
            "balanced_submodular_default",
        )
    };

    let ordering = if hints.ordering_explicit {
        req.ordering
    } else if conflict_count > 0 || task_kind == PackTaskKind::Verify {
        PackOrdering::EdgeSalience
    } else if task_kind == PackTaskKind::TemporalTimeline || single_doc_narrative {
        PackOrdering::DocumentOrder
    } else if task_kind == PackTaskKind::CodeOrSymbol || n_hits <= 2 {
        PackOrdering::ScoreDescending
    } else if n_hits >= 5 && budget_ratio < 0.85 {
        PackOrdering::EdgeSalience
    } else {
        PackOrdering::ScoreDescending
    };

    PackAdaptDecision {
        selector,
        ordering,
        task_kind,
        candidate_density,
        budget_ratio,
        conflict_count,
        selector_adapted: !hints.selector_explicit && selector != req.selector,
        ordering_adapted: !hints.ordering_explicit && ordering != req.ordering,
        reason: sel_reason,
    }
}
