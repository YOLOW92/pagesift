//! Query-intent-adaptive hybrid fusion weights and bounded 2-hop [`CitationEdge`] graph recall.

use std::collections::{BTreeMap, BTreeSet};

use pagesift_graph::context::{
    ContextSearchHit, ContextSearchRequest, KnowledgeUnit, SearchDimensionScores, UnitKind,
    ValidityStatus,
};
use pagesift_graph::{CitationEdge, LinkRole};
use serde::{Deserialize, Serialize};

use crate::context::calib::ContextLearnState;
use crate::context::search::ContextIndex;
use crate::context::temporal_eval::{
    compute_unit_support, evaluate_validity, freshness_score_for_validity,
};
use crate::context::tokenize_unified::{LexicalFeatures, lexical_jaccard, sketch_similarity};

// [策略] 2 跳引文扩展每个节点最多展开前 8 条高权重非导航引文边，防止枢纽页扇出爆炸
const MAX_NEIGHBORS_PER_NODE: usize = 8;
// [策略] 仅从 Top-6 直接命中种子文档发起 2 跳引文图扩展
const MAX_SEED_RESOURCES: usize = 6;
// [策略] 第 1 跳最多向第 2 跳推进前 12 个最高路径分节点
const MAX_HOP1_FRONTIER: usize = 12;
// [推导] 1 跳与 2 跳引文图衰减系数（遵循阻尼随机游走 0.65 / 0.42）
const HOP1_DECAY: f32 = 0.65;
const HOP2_DECAY: f32 = 0.42;
// [策略] 反向引文（被引用 -> 引用者）相对正向引文的阻尼系数 0.75
const REVERSE_EDGE_DAMPING: f32 = 0.75;

/// Dominant retrieval intent inferred deterministically from query features and request constraints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QueryIntent {
    ExactSymbol,
    Temporal,
    EntityFocused,
    OpenTopic,
}

impl QueryIntent {
    pub fn strategy_tag(self) -> &'static str {
        match self {
            Self::ExactSymbol => "intent:exact_symbol",
            Self::Temporal => "intent:temporal",
            Self::EntityFocused => "intent:entity_focused",
            Self::OpenTopic => "intent:open_topic",
        }
    }
}

/// Adaptive channel boosts and 4-dimension ranking fusion weights for a classified [`QueryIntent`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HybridFusionWeights {
    pub intent: QueryIntent,
    pub lex_vs_sketch_alpha: f32,
    pub symbol_bm25_boost: f32,
    pub structure_bm25_boost: f32,
    pub entity_anchor_boost: f32,
    pub w_relevance: f32,
    pub w_support: f32,
    pub w_freshness: f32,
    pub w_independence: f32,
}

impl HybridFusionWeights {
    /// Fuse the four independent ranking signals into a bounded `[0.0, 1.0]` rank score
    /// without collapsing the stored per-dimension scores on [`SearchDimensionScores`].
    #[inline]
    pub fn fuse_rank_score(
        &self,
        relevance: f32,
        support: f32,
        freshness: f32,
        independence: f32,
    ) -> f32 {
        (self.w_relevance * relevance
            + self.w_support * support
            + self.w_freshness * freshness
            + self.w_independence * independence)
            .clamp(0.0, 1.0)
    }
}

/// Classify query intent deterministically and return dynamic hybrid fusion weights.
pub fn classify_query_intent(
    req: &ContextSearchRequest,
    q_feat: &LexicalFeatures,
    q_years: &BTreeSet<u64>,
    lexical_concepts_len: usize,
) -> HybridFusionWeights {
    let has_explicit_time =
        req.effective_at_ms.is_some() || req.as_of_ms.is_some() || !q_years.is_empty();
    let has_temporal_cue = has_temporal_query_cues(&req.query);
    let has_entity_anchor = q_feat.entity_anchors.iter().any(|a| a.starts_with("id:"));
    let has_entity_constraint =
        req.subject_key.is_some() || !req.required_fields.is_empty() || has_entity_anchor;
    let sym_count = q_feat.exact_symbols.len();
    let has_cli_or_path_sym = req.query.contains("--") || req.query.contains("::");
    let strong_symbol = sym_count > 0
        && (has_cli_or_path_sym
            || sym_count >= lexical_concepts_len.max(1)
            || (sym_count >= 1 && lexical_concepts_len <= 3));

    let intent = if has_explicit_time {
        QueryIntent::Temporal
    } else if strong_symbol {
        QueryIntent::ExactSymbol
    } else if has_entity_constraint {
        QueryIntent::EntityFocused
    } else if has_temporal_cue {
        QueryIntent::Temporal
    } else if sym_count > 0 {
        QueryIntent::ExactSymbol
    } else {
        QueryIntent::OpenTopic
    };

    weights_for_intent(intent)
}

/// Deterministic fusion profile for a specific [`QueryIntent`].
pub fn weights_for_intent(intent: QueryIntent) -> HybridFusionWeights {
    match intent {
        QueryIntent::ExactSymbol => HybridFusionWeights {
            intent,
            // [推导] 精确符号查询 92% 权重给词法/符号通道，仅 8% 给特征草图防语义漂移
            lex_vs_sketch_alpha: 0.92,
            symbol_bm25_boost: 4.0,
            structure_bm25_boost: 1.45,
            entity_anchor_boost: 1.20,
            w_relevance: 0.56,
            w_support: 0.18,
            w_freshness: 0.14,
            w_independence: 0.12,
        },
        QueryIntent::Temporal => HybridFusionWeights {
            intent,
            // [推导] 时间窗口查询显著抬高时间有效性权重至 0.36，优先命中有效期内历史事实
            lex_vs_sketch_alpha: 0.82,
            symbol_bm25_boost: 3.0,
            structure_bm25_boost: 1.25,
            entity_anchor_boost: 1.20,
            w_relevance: 0.34,
            w_support: 0.18,
            w_freshness: 0.36,
            w_independence: 0.12,
        },
        QueryIntent::EntityFocused => HybridFusionWeights {
            intent,
            // [推导] 实体/字段核验查询抬高证据支持度（0.28）与实体锚点加权（2.20）
            lex_vs_sketch_alpha: 0.85,
            symbol_bm25_boost: 3.2,
            structure_bm25_boost: 1.45,
            entity_anchor_boost: 2.20,
            w_relevance: 0.42,
            w_support: 0.28,
            w_freshness: 0.15,
            w_independence: 0.15,
        },
        QueryIntent::OpenTopic => HybridFusionWeights {
            intent,
            // [推导] 开放主题查询提升语义草图比重（0.32）与独立信源广度权重（0.22）
            lex_vs_sketch_alpha: 0.68,
            symbol_bm25_boost: 3.0,
            structure_bm25_boost: 1.30,
            entity_anchor_boost: 1.00,
            w_relevance: 0.40,
            w_support: 0.20,
            w_freshness: 0.18,
            w_independence: 0.22,
        },
    }
}

/// Count exact entity-anchor overlaps between a query and a candidate unit (`id:*`, `year:*`, etc.).
pub fn count_entity_anchor_matches(q_anchors: &[String], u_anchors: &[String]) -> usize {
    if q_anchors.is_empty() || u_anchors.is_empty() {
        return 0;
    }
    let mut hits = 0usize;
    for qa in q_anchors {
        if u_anchors.binary_search(qa).is_ok() || u_anchors.iter().any(|ua| ua == qa) {
            hits += 1;
        }
    }
    hits
}

fn has_temporal_query_cues(query: &str) -> bool {
    let lower = query.to_ascii_lowercase();
    const ASCII_CUES: &[&str] = &[
        "as of",
        "effective",
        "historical",
        "deprecated",
        "expired",
        "timeline",
        "changelog",
        "quarterly",
        "q1",
        "q2",
        "q3",
        "q4",
        "prior",
        "since",
        "until",
    ];
    if ASCII_CUES.iter().any(|cue| contains_cue(&lower, cue)) {
        return true;
    }
    const CJK_CUES: &[&str] = &["历史", "当时", "生效", "过期", "截止", "季度", "变化"];
    CJK_CUES.iter().any(|cue| query.contains(cue))
}

fn contains_cue(lower: &str, cue: &str) -> bool {
    if cue.contains(' ') {
        return lower.contains(cue);
    }
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == cue)
}

#[inline]
fn citation_role_weight(role: LinkRole) -> f32 {
    match role {
        LinkRole::Citation | LinkRole::Attachment => 1.0,
        LinkRole::Canonical | LinkRole::Alternate => 0.90,
        LinkRole::External => 0.75,
        LinkRole::Internal => 0.55,
        LinkRole::Navigation | LinkRole::Feed => 0.0,
    }
}

/// Bounded 2-hop citation-graph expansion recall over [`CitationEdge`]s, honoring all
/// `as_of_ms`, `effective_at_ms`, `include_unverified`, and `subject_key` constraints.
#[allow(clippy::too_many_arguments)]
pub fn expand_citations_two_hop(
    index: &ContextIndex,
    req: &ContextSearchRequest,
    q_feat: &LexicalFeatures,
    q_years: &BTreeSet<u64>,
    citations: &[CitationEdge],
    seed_hits: &[ContextSearchHit],
    weights: &HybridFusionWeights,
    learn: &mut ContextLearnState,
    max_expanded: usize,
) -> (Vec<ContextSearchHit>, bool) {
    if citations.is_empty() || seed_hits.is_empty() || max_expanded == 0 {
        return (Vec::new(), false);
    }

    // 1. Build bounded resource-level adjacency graph (excluding noisy Navigation/Feed links).
    let mut adj: BTreeMap<&str, Vec<(&str, f32, LinkRole)>> = BTreeMap::new();
    for edge in citations {
        let base_w = citation_role_weight(edge.role);
        if base_w <= 0.0
            || edge.from_resource_key.is_empty()
            || edge.to_resource_key.is_empty()
            || edge.from_resource_key == edge.to_resource_key
        {
            continue;
        }
        let occ_boost = (1.0 + (edge.occurrences.max(1) as f32).ln() * 0.25).min(1.5);
        let fwd_w = (base_w * occ_boost).min(1.25);
        adj.entry(edge.from_resource_key.as_str())
            .or_default()
            .push((edge.to_resource_key.as_str(), fwd_w, edge.role));
        adj.entry(edge.to_resource_key.as_str()).or_default().push((
            edge.from_resource_key.as_str(),
            fwd_w * REVERSE_EDGE_DAMPING,
            edge.role,
        ));
    }
    if adj.is_empty() {
        return (Vec::new(), false);
    }
    for nbrs in adj.values_mut() {
        nbrs.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        // Deduplicate target resource keeping strongest edge weight
        let mut dedup: Vec<(&str, f32, LinkRole)> =
            Vec::with_capacity(nbrs.len().min(MAX_NEIGHBORS_PER_NODE));
        for &(target, w, role) in nbrs.iter() {
            if !dedup.iter().any(|&(t, _, _)| t == target) {
                dedup.push((target, w, role));
                if dedup.len() >= MAX_NEIGHBORS_PER_NODE {
                    break;
                }
            }
        }
        *nbrs = dedup;
    }

    // 2. Gather top distinct seed resources from direct retrieval hits.
    let mut seed_rks: BTreeMap<&str, f32> = BTreeMap::new();
    let mut existing_uids: BTreeSet<&str> = BTreeSet::new();
    for h in seed_hits {
        existing_uids.insert(h.unit.unit_id.as_str());
        if seed_rks.len() < MAX_SEED_RESOURCES
            || seed_rks.contains_key(h.unit.location.resource_key.as_str())
        {
            let entry = seed_rks
                .entry(h.unit.location.resource_key.as_str())
                .or_insert(0.0);
            if h.rank_score > *entry {
                *entry = h.rank_score;
            }
        }
    }

    // 3. Hop-1 expansion from seed resources.
    let mut hop1_scores: BTreeMap<&str, (f32, LinkRole)> = BTreeMap::new();
    for (&seed_rk, &seed_score) in &seed_rks {
        if let Some(nbrs) = adj.get(seed_rk) {
            for &(target_rk, w, role) in nbrs {
                if seed_rks.contains_key(target_rk) {
                    continue;
                }
                let score = (seed_score.max(0.25) * w * HOP1_DECAY).clamp(0.0, 1.0);
                let entry = hop1_scores.entry(target_rk).or_insert((0.0, role));
                if score > entry.0 {
                    *entry = (score, role);
                }
            }
        }
    }
    if hop1_scores.is_empty() {
        return (Vec::new(), false);
    }

    // 4. Hop-2 expansion from top Hop-1 frontier resources.
    let mut hop1_ranked: Vec<(&str, f32, LinkRole)> = hop1_scores
        .iter()
        .map(|(&rk, &(sc, role))| (rk, sc, role))
        .collect();
    hop1_ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));

    let mut hop2_scores: BTreeMap<&str, (f32, LinkRole)> = BTreeMap::new();
    for &(h1_rk, h1_score, _) in hop1_ranked.iter().take(MAX_HOP1_FRONTIER) {
        if let Some(nbrs) = adj.get(h1_rk) {
            for &(target_rk, w, role) in nbrs {
                if seed_rks.contains_key(target_rk) || hop1_scores.contains_key(target_rk) {
                    continue;
                }
                let score = (h1_score * w * HOP2_DECAY).clamp(0.0, 1.0);
                let entry = hop2_scores.entry(target_rk).or_insert((0.0, role));
                if score > entry.0 {
                    *entry = (score, role);
                }
            }
        }
    }

    // 5. Merge and rank discovered resources `(rk, hop, path_score, role)`.
    let mut discovered: Vec<(&str, u8, f32, LinkRole)> =
        Vec::with_capacity(hop1_ranked.len() + hop2_scores.len());
    for (rk, sc, role) in hop1_ranked {
        discovered.push((rk, 1, sc, role));
    }
    for (rk, (sc, role)) in hop2_scores {
        discovered.push((rk, 2, sc, role));
    }
    discovered.sort_by(|a, b| {
        b.2.total_cmp(&a.2)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.0.cmp(b.0))
    });

    // Group eligible units in `index` by `resource_key` only for discovered targets.
    let target_rk_set: BTreeSet<&str> = discovered.iter().map(|&(rk, _, _, _)| rk).collect();
    let mut units_by_rk: BTreeMap<&str, Vec<&KnowledgeUnit>> = BTreeMap::new();
    for u in index.units.values() {
        if target_rk_set.contains(u.location.resource_key.as_str())
            && !existing_uids.contains(u.unit_id.as_str())
        {
            units_by_rk
                .entry(u.location.resource_key.as_str())
                .or_default()
                .push(u);
        }
    }

    let mut out: Vec<ContextSearchHit> = Vec::with_capacity(max_expanded);
    let mut any_learn_applied = false;

    for (rk, hop, path_score, _role) in discovered {
        if out.len() >= max_expanded {
            break;
        }
        let Some(cands) = units_by_rk.get(rk) else {
            continue;
        };

        let mut best: Option<(f32, &KnowledgeUnit, ValidityStatus, f32, f32, f32)> = None;
        for &u in cands {
            if !req.include_unverified && !u.status.is_verified_active() {
                continue;
            }
            if !u.status.is_searchable_default() {
                continue;
            }
            if let Some(cutoff) = req.as_of_ms
                && u.observed_at_ms > cutoff
            {
                continue;
            }
            if let Some(target_subj) = &req.subject_key
                && u.subject_key
                    .as_ref()
                    .is_none_or(|sk| &sk.key != target_subj)
            {
                continue;
            }
            let validity = evaluate_validity(u, req.effective_at_ms, req.as_of_ms, q_years);
            if req.effective_at_ms.is_some()
                && matches!(
                    validity,
                    ValidityStatus::ExpiredAtTarget | ValidityStatus::NotYetValidAtTarget
                )
            {
                continue;
            }

            let u_lex = index.unit_lex.get(u.unit_id.as_str());
            let q_overlap = u_lex
                .map(|ul| {
                    let lex_j = lexical_jaccard(&q_feat.term_freqs, &ul.term_freqs);
                    let sk = if req.enable_semantic_sketch {
                        sketch_similarity(&q_feat.sketch, &ul.sketch)
                    } else {
                        0.0
                    };
                    (0.65 * lex_j + 0.35 * sk).clamp(0.0, 1.0)
                })
                .unwrap_or(0.0);
            let support = compute_unit_support(u, &req.required_fields);
            let fresh_v = freshness_score_for_validity(u, validity, req.effective_at_ms);
            let non_heading = if u.kind != UnitKind::SectionHeading {
                0.10
            } else {
                0.0
            };
            let pick_score = 0.45 * q_overlap + 0.30 * support + 0.15 * fresh_v + non_heading;
            if best.is_none_or(|(bs, _, _, _, _, _)| pick_score > bs) {
                best = Some((pick_score, u, validity, q_overlap, support, fresh_v));
            }
        }

        if let Some((_, u, validity, q_overlap, support, fresh_v)) = best {
            let indep = if u.origin_independent { 1.0 } else { 0.35 };
            let relevance =
                (0.60 * path_score.clamp(0.15, 0.90) + 0.40 * q_overlap).clamp(0.0, 1.0);
            // [策略] 引文扩展命中施加跳数上限系数（1跳 <= 0.88，2跳 <= 0.78），避免压过直接高匹配单元
            let hop_cap = if hop == 1 { 0.88 } else { 0.78 };
            let rank_score = (weights.fuse_rank_score(relevance, support, fresh_v, indep)
                * hop_cap)
                .clamp(0.05, hop_cap);
            let (cal, used_l) = learn.calibrate(rank_score, req.learn_enabled);
            any_learn_applied |= used_l;
            let hop_tag = if hop == 1 {
                "citation_graph_hop1"
            } else {
                "citation_graph_hop2"
            };
            out.push(ContextSearchHit {
                unit: u.clone(),
                rank_score,
                dimensions: SearchDimensionScores {
                    relevance,
                    support,
                    coverage: q_overlap,
                    freshness_validity: fresh_v,
                    calibrated_confidence: cal,
                    source_independence: indep,
                },
                validity_status: validity,
                matched_terms: Vec::new(),
                matched_strategies: vec![hop_tag.to_owned()],
                conflict_counterpart: false,
            });
        }
    }

    (out, any_learn_applied)
}
