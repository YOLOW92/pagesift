//! Normalized `originRoot` lineage export for 1.7 Resolve (`handle_get` / `handle_graph`),
//! aligned with `pagesift-mesh` `Match` (`OriginRootEntry`, `MatchOutcome`) and `Trust`
//! (`ForwardedProvenance`, non-transitive trust tiers).
//!
//! Exports:
//! 1. Canonical independent `originRoot` list (`independentOriginRoots`),
//! 2. Reprint/mirror folding map (`reprintFoldingMap` + `collapsedOriginRoots`),
//! 3. Non-transitive forwarded provenance entries (`forwardedProvenance`), and
//! 4. Minimal-Cut-Set per-root vulnerability & SPOF scores (`rootVulnerabilities`).

use std::collections::{BTreeMap, BTreeSet};

use pagesift_graph::resolve::{
    ClaimVerdict, ConclusionRecord, ConclusionRevision, CutSetAnalysis, EvidencePolarity,
    EvidenceRef, OriginEvent, ResolutionState,
};
use serde::{Deserialize, Serialize};

use crate::context::temporal_eval::canonical_origin_root;

// [策略] 原始独立来源默认信任等级 200（0..=255）；转载/镜像转发器保守降级上限 120，体现非传递信任不放大
const PRIMARY_ORIGIN_TRUST_TIER: u8 = 200;
const MIRROR_FORWARDER_TRUST_TIER: u8 = 120;

/// Member resource/unit folded onto a canonical `originRoot` key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReprintFoldMember {
    pub resource_key: String,
    pub source_url: String,
    pub unit_id: String,
    pub origin_root: String,
    pub origin_independent: bool,
    pub is_reprint_or_mirror: bool,
    pub polarity: EvidencePolarity,
}

/// Non-transitive origin attribution entry aligned with `pagesift_mesh::trust::ForwardedProvenance`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedForwardedProvenance {
    pub origin_node: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forwarder_node: Option<String>,
    pub origin_trust_tier: u8,
    pub forwarder_trust_tier: u8,
    /// Non-transitive effective trust tier: `min(origin_trust_tier, forwarder_trust_tier)` when forwarded.
    pub effective_trust_tier: u8,
}

/// Per-`originRoot` summary entry aligned with `pagesift_mesh::match_align::OriginRootEntry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedOriginRootEntry {
    pub origin_root_key: String,
    pub member_resource_keys: Vec<String>,
    pub observing_nodes: Vec<String>,
    pub member_unit_ids: Vec<String>,
    pub support_hits: usize,
    pub refute_hits: usize,
    pub qualify_hits: usize,
    pub collapsed_reprints: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forwarded_provenance: Vec<ExportedForwardedProvenance>,
}

/// Minimal-Cut-Set structural vulnerability profile for one canonical `originRoot`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OriginRootVulnerability {
    pub origin_root_key: String,
    pub is_single_point_of_failure: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_cut_set_order: Option<usize>,
    pub cut_set_memberships: usize,
    pub structural_criticality: f32,
    pub vulnerability_tier: String,
}

/// Normalized `originRoot` lineage & vulnerability summary for one conclusion or historical revision.
/// Field names (`independentOriginRoots`, `collapsedOriginRoots`, `conflictCount`,
/// `originRootKey`, `memberResourceKeys`, `observingNodes`, `originNode`, `forwarderNode`)
/// align directly with `pagesift-mesh` `Match` and `Trust` contracts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OriginRootLineageSummary {
    pub independent_origin_roots: Vec<String>,
    pub independent_support_roots: Vec<String>,
    pub independent_refute_roots: Vec<String>,
    pub collapsed_origin_roots: usize,
    pub conflict_count: usize,
    pub total_evidence_items: usize,
    pub origin_root_entries: Vec<ExportedOriginRootEntry>,
    pub reprint_folding_map: BTreeMap<String, Vec<ReprintFoldMember>>,
    pub root_vulnerabilities: Vec<OriginRootVulnerability>,
    pub spof_origin_roots: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub non_root_spof_premises: Vec<String>,
    pub cut_set_truncated: bool,
}

/// Cross-conclusion origin-root concentration entry for full-graph export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphRootRiskEntry {
    pub origin_root_key: String,
    pub dependent_conclusion_count: usize,
    pub spof_conclusion_count: usize,
    pub collapsed_reprints: usize,
}

/// Graph-wide `originRoot` lineage & common-cause risk overview for `handle_graph` (all conclusions).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphOriginOverview {
    pub independent_origin_roots: Vec<String>,
    pub total_collapsed_origin_roots: usize,
    pub shared_origin_root_fanin: BTreeMap<String, Vec<String>>,
    pub shared_spof_roots: BTreeMap<String, Vec<String>>,
    pub highest_risk_roots: Vec<GraphRootRiskEntry>,
}

/// Build a normalized [`OriginRootLineageSummary`] for a live [`ConclusionRecord`].
pub fn build_origin_root_summary(conclusion: &ConclusionRecord) -> OriginRootLineageSummary {
    build_summary_inner(
        &conclusion.claims,
        &conclusion.origin_roots,
        &conclusion.independent_support_roots,
        &conclusion.independent_refute_roots,
        conclusion.cut_set_analysis.as_ref(),
    )
}

/// Build a normalized [`OriginRootLineageSummary`] for a historical [`ConclusionRevision`].
pub fn build_origin_root_summary_from_revision(
    revision: &ConclusionRevision,
) -> OriginRootLineageSummary {
    build_summary_inner(
        &revision.claims,
        &revision.origin_roots,
        &revision.independent_support_roots,
        &revision.independent_refute_roots,
        revision.cut_set_analysis.as_ref(),
    )
}

/// Build a graph-wide [`GraphOriginOverview`] across a slice of persisted conclusions.
pub fn build_graph_origin_overview(conclusions: &[ConclusionRecord]) -> GraphOriginOverview {
    let mut all_roots: BTreeSet<String> = BTreeSet::new();
    let mut fanin: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut spof_map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut reprints_by_root: BTreeMap<String, usize> = BTreeMap::new();
    let mut total_collapsed = 0usize;

    for rec in conclusions {
        let sum = build_origin_root_summary(rec);
        total_collapsed = total_collapsed.saturating_add(sum.collapsed_origin_roots);
        for root in &sum.independent_origin_roots {
            all_roots.insert(root.clone());
            fanin
                .entry(root.clone())
                .or_default()
                .insert(rec.conclusion_id.clone());
        }
        for spof in &sum.spof_origin_roots {
            spof_map
                .entry(spof.clone())
                .or_default()
                .insert(rec.conclusion_id.clone());
        }
        for entry in &sum.origin_root_entries {
            *reprints_by_root
                .entry(entry.origin_root_key.clone())
                .or_insert(0) += entry.collapsed_reprints;
        }
    }

    let shared_origin_root_fanin: BTreeMap<String, Vec<String>> = fanin
        .into_iter()
        .map(|(k, v)| (k, v.into_iter().collect()))
        .collect();
    let shared_spof_roots: BTreeMap<String, Vec<String>> = spof_map
        .into_iter()
        .map(|(k, v)| (k, v.into_iter().collect()))
        .collect();

    let mut highest_risk_roots: Vec<GraphRootRiskEntry> = all_roots
        .iter()
        .map(|root| GraphRootRiskEntry {
            origin_root_key: root.clone(),
            dependent_conclusion_count: shared_origin_root_fanin.get(root).map_or(0, Vec::len),
            spof_conclusion_count: shared_spof_roots.get(root).map_or(0, Vec::len),
            collapsed_reprints: reprints_by_root.get(root).copied().unwrap_or(0),
        })
        .collect();
    highest_risk_roots.sort_by(|a, b| {
        b.spof_conclusion_count
            .cmp(&a.spof_conclusion_count)
            .then_with(|| {
                b.dependent_conclusion_count
                    .cmp(&a.dependent_conclusion_count)
            })
            .then_with(|| a.origin_root_key.cmp(&b.origin_root_key))
    });

    GraphOriginOverview {
        independent_origin_roots: all_roots.into_iter().collect(),
        total_collapsed_origin_roots: total_collapsed,
        shared_origin_root_fanin,
        shared_spof_roots,
        highest_risk_roots,
    }
}

fn build_summary_inner(
    claims: &[ClaimVerdict],
    declared_origin_roots: &[String],
    declared_support_roots: &[String],
    declared_refute_roots: &[String],
    cut_set_analysis: Option<&CutSetAnalysis>,
) -> OriginRootLineageSummary {
    let mut root_buckets: BTreeMap<String, RootAccumulator> = BTreeMap::new();
    let mut seen_evidence_keys: BTreeSet<(String, String, &'static str)> = BTreeSet::new();
    let mut total_evidence_items = 0usize;
    let mut conflict_count = 0usize;

    for r in declared_origin_roots {
        let canon = canonicalize_root(r);
        if !canon.is_empty() {
            root_buckets.entry(canon).or_default();
        }
    }

    for v in claims {
        if v.state == ResolutionState::Conflicted {
            conflict_count += 1;
        }
        for ev in v
            .supporting_evidence
            .iter()
            .chain(v.refuting_evidence.iter())
            .chain(v.qualifying_evidence.iter())
        {
            let pol_tag = polarity_tag(ev.polarity);
            let dedup_key = (ev.unit_id.clone(), ev.resource_key.clone(), pol_tag);
            if !seen_evidence_keys.insert(dedup_key) {
                continue;
            }
            total_evidence_items += 1;
            let canon_root = resolve_evidence_origin_root(ev);
            let acc = root_buckets.entry(canon_root.clone()).or_default();
            acc.record_evidence(ev, &canon_root);
        }
    }

    let mut origin_root_entries = Vec::with_capacity(root_buckets.len());
    let mut reprint_folding_map: BTreeMap<String, Vec<ReprintFoldMember>> = BTreeMap::new();
    let mut collapsed_origin_roots = 0usize;

    for (root_key, acc) in root_buckets {
        let collapsed = acc.collapsed_reprints();
        collapsed_origin_roots = collapsed_origin_roots.saturating_add(collapsed);
        reprint_folding_map.insert(root_key.clone(), acc.members);
        origin_root_entries.push(ExportedOriginRootEntry {
            origin_root_key: root_key,
            member_resource_keys: acc.member_resource_keys.into_iter().collect(),
            observing_nodes: acc.observing_nodes.into_iter().collect(),
            member_unit_ids: acc.member_unit_ids.into_iter().collect(),
            support_hits: acc.support_hits,
            refute_hits: acc.refute_hits,
            qualify_hits: acc.qualify_hits,
            collapsed_reprints: collapsed,
            forwarded_provenance: acc.forwarded_provenance,
        });
    }

    let independent_origin_roots: Vec<String> = origin_root_entries
        .iter()
        .map(|e| e.origin_root_key.clone())
        .collect();
    let independent_support_roots: Vec<String> = declared_support_roots
        .iter()
        .map(|r| canonicalize_root(r))
        .filter(|r| !r.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let independent_refute_roots: Vec<String> = declared_refute_roots
        .iter()
        .map(|r| canonicalize_root(r))
        .filter(|r| !r.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let (root_vulnerabilities, spof_origin_roots, non_root_spof_premises, cut_set_truncated) =
        analyze_root_vulnerabilities(&independent_origin_roots, cut_set_analysis);

    OriginRootLineageSummary {
        independent_origin_roots,
        independent_support_roots,
        independent_refute_roots,
        collapsed_origin_roots,
        conflict_count,
        total_evidence_items,
        origin_root_entries,
        reprint_folding_map,
        root_vulnerabilities,
        spof_origin_roots,
        non_root_spof_premises,
        cut_set_truncated,
    }
}

#[derive(Default)]
struct RootAccumulator {
    member_resource_keys: BTreeSet<String>,
    observing_nodes: BTreeSet<String>,
    member_unit_ids: BTreeSet<String>,
    members: Vec<ReprintFoldMember>,
    forwarded_provenance: Vec<ExportedForwardedProvenance>,
    seen_forwarders: BTreeSet<Option<String>>,
    support_hits: usize,
    refute_hits: usize,
    qualify_hits: usize,
    explicit_mirror_count: usize,
}

impl RootAccumulator {
    fn record_evidence(&mut self, ev: &EvidenceRef, canon_root: &str) {
        let norm_rk = pagesift_graph::normalize_resource_key(&ev.resource_key);
        let observer = canonical_origin_root(&ev.source_url);
        if !norm_rk.is_empty() {
            self.member_resource_keys.insert(norm_rk.clone());
        }
        if !observer.is_empty() {
            self.observing_nodes.insert(observer.clone());
        }
        self.member_unit_ids.insert(ev.unit_id.clone());

        match ev.polarity {
            EvidencePolarity::Supports => self.support_hits += 1,
            EvidencePolarity::Refutes => self.refute_hits += 1,
            EvidencePolarity::Qualifies => self.qualify_hits += 1,
            EvidencePolarity::ContextualOnly => {}
        }

        let is_reprint = !ev.origin_independent || (!observer.is_empty() && observer != canon_root);
        if is_reprint {
            self.explicit_mirror_count += 1;
        }

        self.members.push(ReprintFoldMember {
            resource_key: norm_rk,
            source_url: ev.source_url.clone(),
            unit_id: ev.unit_id.clone(),
            origin_root: canon_root.to_owned(),
            origin_independent: ev.origin_independent,
            is_reprint_or_mirror: is_reprint,
            polarity: ev.polarity,
        });

        let forwarder = is_reprint.then(|| {
            if !observer.is_empty() {
                observer
            } else {
                ev.resource_key.clone()
            }
        });
        if self.seen_forwarders.insert(forwarder.clone()) {
            let (origin_tier, fwd_tier, eff_tier) = if forwarder.is_some() {
                let eff = PRIMARY_ORIGIN_TRUST_TIER.min(MIRROR_FORWARDER_TRUST_TIER);
                (PRIMARY_ORIGIN_TRUST_TIER, MIRROR_FORWARDER_TRUST_TIER, eff)
            } else {
                (
                    PRIMARY_ORIGIN_TRUST_TIER,
                    PRIMARY_ORIGIN_TRUST_TIER,
                    PRIMARY_ORIGIN_TRUST_TIER,
                )
            };
            self.forwarded_provenance.push(ExportedForwardedProvenance {
                origin_node: canon_root.to_owned(),
                forwarder_node: forwarder,
                origin_trust_tier: origin_tier,
                forwarder_trust_tier: fwd_tier,
                effective_trust_tier: eff_tier,
            });
        }
    }

    fn collapsed_reprints(&self) -> usize {
        let extra_members = self.members.len().saturating_sub(1);
        extra_members.max(self.explicit_mirror_count)
    }
}

fn analyze_root_vulnerabilities(
    roots: &[String],
    csa_opt: Option<&CutSetAnalysis>,
) -> (Vec<OriginRootVulnerability>, Vec<String>, Vec<String>, bool) {
    let mut spof_roots_set: BTreeSet<String> = BTreeSet::new();
    let mut non_root_spofs: BTreeSet<String> = BTreeSet::new();
    let mut min_order_by_root: BTreeMap<String, usize> = BTreeMap::new();
    let mut memberships_by_root: BTreeMap<String, usize> = BTreeMap::new();
    let mut crit_by_root: BTreeMap<String, f32> = BTreeMap::new();
    let mut truncated = false;

    if let Some(csa) = csa_opt {
        truncated = csa.truncated;
        for ev in &csa.single_points_of_failure {
            match ev {
                OriginEvent::OriginRoot { root } => {
                    let canon = canonicalize_root(root);
                    if !canon.is_empty() {
                        spof_roots_set.insert(canon);
                    }
                }
                other => {
                    non_root_spofs.insert(other.key());
                }
            }
        }
        for cs in &csa.cut_sets {
            for ev in &cs.events {
                if let OriginEvent::OriginRoot { root } = ev {
                    let canon = canonicalize_root(root);
                    if !canon.is_empty() {
                        *memberships_by_root.entry(canon.clone()).or_insert(0) += 1;
                        min_order_by_root
                            .entry(canon)
                            .and_modify(|m| *m = (*m).min(cs.order))
                            .or_insert(cs.order);
                    }
                }
            }
        }
        for (k, &score) in &csa.event_criticality {
            if let Some(raw_root) = k.strip_prefix("origin:") {
                let canon = canonicalize_root(raw_root);
                if !canon.is_empty() {
                    *crit_by_root.entry(canon).or_insert(0.0) += score;
                }
            }
        }
    }

    let mut all_vuln_roots: BTreeSet<String> = roots.iter().cloned().collect();
    all_vuln_roots.extend(spof_roots_set.iter().cloned());
    all_vuln_roots.extend(memberships_by_root.keys().cloned());

    let mut vulnerabilities: Vec<OriginRootVulnerability> = all_vuln_roots
        .into_iter()
        .map(|root| {
            let min_order = min_order_by_root.get(&root).copied();
            let is_spof = spof_roots_set.contains(&root) || min_order == Some(1);
            let memberships = memberships_by_root.get(&root).copied().unwrap_or(0);
            let crit = crit_by_root.get(&root).copied().unwrap_or(0.0);
            let tier = match min_order {
                Some(1) => "critical_spof",
                Some(2) => "elevated",
                Some(_) => "redundant",
                None if is_spof => "critical_spof",
                None => "unreferenced",
            };
            OriginRootVulnerability {
                origin_root_key: root,
                is_single_point_of_failure: is_spof,
                min_cut_set_order: min_order,
                cut_set_memberships: memberships,
                structural_criticality: crit,
                vulnerability_tier: tier.to_owned(),
            }
        })
        .collect();

    vulnerabilities.sort_by(|a, b| {
        b.is_single_point_of_failure
            .cmp(&a.is_single_point_of_failure)
            .then_with(|| {
                b.structural_criticality
                    .total_cmp(&a.structural_criticality)
            })
            .then_with(|| a.origin_root_key.cmp(&b.origin_root_key))
    });

    (
        vulnerabilities,
        spof_roots_set.into_iter().collect(),
        non_root_spofs.into_iter().collect(),
        truncated,
    )
}

fn resolve_evidence_origin_root(ev: &EvidenceRef) -> String {
    if !ev.origin_root.trim().is_empty() {
        canonicalize_root(&ev.origin_root)
    } else {
        canonicalize_root(&ev.resource_key)
    }
}

fn canonicalize_root(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    canonical_origin_root(trimmed)
}

fn polarity_tag(p: EvidencePolarity) -> &'static str {
    match p {
        EvidencePolarity::Supports => "sup",
        EvidencePolarity::Refutes => "ref",
        EvidencePolarity::Qualifies => "qual",
        EvidencePolarity::ContextualOnly => "ctx",
    }
}
