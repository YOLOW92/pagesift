//! Dynamic Howard-VOI revalidation scheduler for 1.7 Resolve Live:
//! decides between `Incremental` and `Full` revalidation using affected ratio, upstream fanout,
//! `ProofStandard` risk weights, and `Scraper::shadow_prices()`, orders targets in
//! VOI-prioritized topological order, and verifies incremental-vs-full state consistency.

use std::collections::{BTreeMap, BTreeSet};

use pagesift_graph::resolve::{ConclusionRecord, ProofStandard, ResolutionState, RevalidateMode};
use pagesift_stat::beta::Posterior;
use pagesift_stat::decide::{Cost, Resource, ShadowPrices, value_of_information};
use serde::{Deserialize, Serialize};

// [策略] 当受影响结论比例达到 >= 70% 且总结论数 >= 2 时，全量重验边际成本低且可消除跨结论漏检
const FULL_ESCALATION_AFFECTED_RATIO: f64 = 0.70;
// [策略] Howard VOI 驱动升阶全量重验的最低受影响比例门槛 40%
const VOI_ESCALATION_MIN_RATIO: f64 = 0.40;
// [策略] 单条结论本地重验基准 CPU 归一化成本 0.02
const PER_CONCLUSION_CPU_COST: f64 = 0.02;
// [策略] 单条结论本地重验基准内存归一化成本 0.01
const PER_CONCLUSION_MEM_COST: f64 = 0.01;
// [策略] 允许联网补采时单条结论附加礼貌配额成本 0.08
const PER_CONCLUSION_NET_COST: f64 = 0.08;
// [推导] 无队列拥塞时的最小重验机会成本底线 0.02，避免零价格除零/退化
const MIN_REVAL_CHARGE_FLOOR: f64 = 0.02;
// [策略] 下游扇出传递 BFS 最大深度 32（与 ResolveStore 传递展开上限一致）
const MAX_FANOUT_HOPS: usize = 32;

/// One scheduled conclusion with its VOI priority, fanout, and risk breakdown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledConclusion {
    pub conclusion_id: String,
    pub downstream_fanout: usize,
    pub risk_weight: f64,
    pub voi_score: f64,
    pub estimated_charge: f64,
    pub priority_score: f64,
}

/// Complete revalidation schedule produced by [`plan_revalidation`].
#[derive(Debug, Clone)]
pub struct RevalidateSchedulePlan {
    pub requested_mode: RevalidateMode,
    pub effective_mode: RevalidateMode,
    pub escalated_to_full: bool,
    pub total_in_scope: usize,
    pub stale_count: usize,
    pub affected_ratio: f64,
    pub max_upstream_fanout: usize,
    pub high_risk_stale_ratio: f64,
    pub escalation_voi: f64,
    pub extra_full_charge: f64,
    pub rationale: String,
    pub scheduled: Vec<ScheduledConclusion>,
    pub ordered_records: Vec<ConclusionRecord>,
}

/// Discrepancy discovered when comparing Incremental vs Full revalidation outputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConsistencyMismatch {
    pub conclusion_id: String,
    pub incremental_state: ResolutionState,
    pub full_state: ResolutionState,
    pub incremental_digest: String,
    pub full_digest: String,
}

/// Audit report verifying that Incremental revalidation agrees with Full revalidation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConsistencyReport {
    pub consistent: bool,
    pub compared_count: usize,
    pub mismatches: Vec<ConsistencyMismatch>,
}

/// Compute transitive downstream child fanout count for every conclusion in `all`.
pub fn compute_downstream_fanout(all: &[ConclusionRecord]) -> BTreeMap<String, usize> {
    let mut children_map: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for rec in all {
        children_map.entry(rec.conclusion_id.as_str()).or_default();
        for pid in &rec.parent_conclusion_ids {
            children_map
                .entry(pid.as_str())
                .or_default()
                .push(rec.conclusion_id.as_str());
        }
    }

    let mut fanout = BTreeMap::new();
    for rec in all {
        let root = rec.conclusion_id.as_str();
        let mut visited: BTreeSet<&str> = BTreeSet::new();
        let mut frontier: Vec<&str> = children_map.get(root).cloned().unwrap_or_default();
        for _ in 0..MAX_FANOUT_HOPS {
            if frontier.is_empty() {
                break;
            }
            let mut next = Vec::new();
            for c in frontier {
                if c != root
                    && visited.insert(c)
                    && let Some(gc) = children_map.get(c)
                {
                    next.extend(gc.iter().copied());
                }
            }
            frontier = next;
        }
        fanout.insert(rec.conclusion_id.clone(), visited.len());
    }
    fanout
}

/// Dynamically plan `Incremental` vs `Full` revalidation and prioritize targets in
/// VOI-prioritized topological order using `Scraper::shadow_prices()` and Howard VOI.
pub fn plan_revalidation(
    requested_mode: RevalidateMode,
    explicit_ids_requested: bool,
    all_in_scope: Vec<ConclusionRecord>,
    stale_in_scope: Vec<ConclusionRecord>,
    shadow_prices: ShadowPrices,
    allow_network_acquisition: bool,
) -> RevalidateSchedulePlan {
    let fanout_map = compute_downstream_fanout(&all_in_scope);
    let total_in_scope = all_in_scope.len();
    let stale_count = stale_in_scope.len();
    let affected_ratio = if total_in_scope > 0 {
        stale_count as f64 / total_in_scope as f64
    } else {
        0.0
    };

    let max_upstream_fanout = stale_in_scope
        .iter()
        .map(|r| fanout_map.get(&r.conclusion_id).copied().unwrap_or(0))
        .max()
        .unwrap_or(0);

    let high_risk_stale = stale_in_scope
        .iter()
        .filter(|r| is_high_risk_conclusion(r))
        .count();
    let high_risk_stale_ratio = if stale_count > 0 {
        high_risk_stale as f64 / stale_count as f64
    } else {
        0.0
    };

    let per_unit_charge = estimate_conclusion_charge(shadow_prices, allow_network_acquisition);
    let stale_ids: BTreeSet<&str> = stale_in_scope
        .iter()
        .map(|r| r.conclusion_id.as_str())
        .collect();

    // Compute clean-sibling risk utility & marginal cost of escalating from Incremental to Full
    let mut clean_count = 0usize;
    let mut clean_high_risk_count = 0usize;
    let mut clean_latent_utility = 0.0f64;
    for rec in &all_in_scope {
        if !stale_ids.contains(rec.conclusion_id.as_str()) {
            clean_count += 1;
            let fanout = fanout_map.get(&rec.conclusion_id).copied().unwrap_or(0);
            if is_high_risk_conclusion(rec) || fanout >= 2 {
                clean_high_risk_count += 1;
                clean_latent_utility += proof_standard_risk(rec.proof_standard)
                    * (1.0 + 0.25 * (fanout as f64).ln_1p());
            }
        }
    }
    let extra_full_charge = (clean_count as f64) * per_unit_charge;

    // Howard VOI of performing a full sweep over remaining clean high-risk / high-fanout conclusions
    let p_latent = Posterior {
        alpha: 1.0 + 3.5 * affected_ratio + 1.5 * high_risk_stale_ratio,
        beta: 5.5 + 3.5 * (1.0 - affected_ratio),
    };
    let escalation_voi =
        if clean_count > 0 && clean_latent_utility > 0.0 && extra_full_charge.is_finite() {
            value_of_information(
                &p_latent,
                clean_latent_utility,
                extra_full_charge.max(MIN_REVAL_CHARGE_FLOOR),
            )
        } else {
            0.0
        };

    let (effective_mode, escalated_to_full, decision_tag) =
        if requested_mode == RevalidateMode::Full {
            (RevalidateMode::Full, false, "caller_requested_full")
        } else if explicit_ids_requested {
            (
                RevalidateMode::Incremental,
                false,
                "explicit_conclusion_ids",
            )
        } else if stale_count == 0 || total_in_scope <= 1 {
            (
                RevalidateMode::Incremental,
                false,
                "incremental_minimal_or_clean",
            )
        } else if stale_count == total_in_scope {
            (RevalidateMode::Full, true, "all_in_scope_stale")
        } else if affected_ratio >= FULL_ESCALATION_AFFECTED_RATIO
            && extra_full_charge.is_finite()
            && extra_full_charge <= clean_latent_utility.max(0.5) * 2.0
        {
            (RevalidateMode::Full, true, "affected_ratio_threshold_full")
        } else if affected_ratio >= VOI_ESCALATION_MIN_RATIO
            && clean_high_risk_count > 0
            && extra_full_charge.is_finite()
            && escalation_voi > extra_full_charge * 0.15
        {
            (RevalidateMode::Full, true, "howard_voi_escalated_full")
        } else {
            (
                RevalidateMode::Incremental,
                false,
                "incremental_voi_optimal",
            )
        };

    let chosen_records = match effective_mode {
        RevalidateMode::Full if !explicit_ids_requested => all_in_scope,
        _ => stale_in_scope,
    };

    let (ordered_records, scheduled) = order_conclusions_by_voi(
        chosen_records,
        &fanout_map,
        shadow_prices,
        allow_network_acquisition,
    );

    let rationale = format!(
        "decision={decision_tag},requested={requested_mode:?},effective={effective_mode:?},stale={stale_count}/{total_in_scope}({affected_ratio:.2}),max_fanout={max_upstream_fanout},high_risk_stale={high_risk_stale_ratio:.2},esc_voi={escalation_voi:.4},extra_charge={extra_full_charge:.4}"
    );

    RevalidateSchedulePlan {
        requested_mode,
        effective_mode,
        escalated_to_full,
        total_in_scope,
        stale_count,
        affected_ratio,
        max_upstream_fanout,
        high_risk_stale_ratio,
        escalation_voi,
        extra_full_charge,
        rationale,
        scheduled,
        ordered_records,
    }
}

/// Order conclusions in a strict topological order (parents before children) while breaking
/// ready-set ties by descending Howard-VOI priority (upstream fanout + ProofStandard + SPOF risk).
pub fn order_conclusions_by_voi(
    records: Vec<ConclusionRecord>,
    fanout_map: &BTreeMap<String, usize>,
    shadow_prices: ShadowPrices,
    allow_network_acquisition: bool,
) -> (Vec<ConclusionRecord>, Vec<ScheduledConclusion>) {
    let mut by_id: BTreeMap<String, ConclusionRecord> = records
        .into_iter()
        .map(|r| (r.conclusion_id.clone(), r))
        .collect();
    if by_id.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let scores: BTreeMap<String, ScheduledConclusion> = by_id
        .iter()
        .map(|(cid, rec)| {
            let fanout = fanout_map.get(cid).copied().unwrap_or(0);
            let sc = score_single_conclusion(rec, fanout, shadow_prices, allow_network_acquisition);
            (cid.clone(), sc)
        })
        .collect();

    // Kahn's algorithm with VOI priority selection among ready nodes
    let mut in_degree: BTreeMap<String, usize> = BTreeMap::new();
    let mut children: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (cid, rec) in &by_id {
        let mut deg = 0usize;
        for pid in &rec.parent_conclusion_ids {
            if by_id.contains_key(pid) && pid != cid {
                deg += 1;
                children.entry(pid.clone()).or_default().push(cid.clone());
            }
        }
        in_degree.insert(cid.clone(), deg);
    }

    let mut ready: Vec<String> = in_degree
        .iter()
        .filter(|&(_, &deg)| deg == 0)
        .map(|(cid, _)| cid.clone())
        .collect();

    let mut ordered_ids = Vec::with_capacity(by_id.len());
    while !ready.is_empty() {
        ready.sort_by(|a, b| {
            let sa = scores.get(a).map_or(0.0, |s| s.priority_score);
            let sb = scores.get(b).map_or(0.0, |s| s.priority_score);
            // Sort ascending so `pop()` yields the highest priority (and lexicographically smallest ID on tie)
            sa.total_cmp(&sb).then_with(|| b.cmp(a))
        });
        let next = ready.pop().expect("ready non-empty");
        ordered_ids.push(next.clone());
        if let Some(ch_list) = children.get(&next) {
            for ch in ch_list {
                if let Some(d) = in_degree.get_mut(ch) {
                    *d = d.saturating_sub(1);
                    if *d == 0 {
                        ready.push(ch.clone());
                    }
                }
            }
        }
    }

    // Defensive fallback if any malformed cyclic data remained: append remaining in priority order
    if ordered_ids.len() < by_id.len() {
        let placed: BTreeSet<&str> = ordered_ids.iter().map(String::as_str).collect();
        let mut rem: Vec<String> = by_id
            .keys()
            .filter(|k| !placed.contains(k.as_str()))
            .cloned()
            .collect();
        rem.sort_by(|a, b| {
            let sa = scores.get(a).map_or(0.0, |s| s.priority_score);
            let sb = scores.get(b).map_or(0.0, |s| s.priority_score);
            sb.total_cmp(&sa).then_with(|| a.cmp(b))
        });
        ordered_ids.extend(rem);
    }

    let mut ordered_records = Vec::with_capacity(ordered_ids.len());
    let mut ordered_scores = Vec::with_capacity(ordered_ids.len());
    for cid in ordered_ids {
        if let Some(rec) = by_id.remove(&cid) {
            ordered_records.push(rec);
        }
        if let Some(sc) = scores.get(&cid) {
            ordered_scores.push(sc.clone());
        }
    }
    (ordered_records, ordered_scores)
}

/// Compare two post-revalidation snapshots (`incremental` vs `full`) to verify that incremental
/// revalidation produces identical `state` and `content_digest` to a full revalidation.
pub fn verify_incremental_full_consistency(
    incremental_snapshot: &[ConclusionRecord],
    full_snapshot: &[ConclusionRecord],
) -> ConsistencyReport {
    let inc_map: BTreeMap<&str, &ConclusionRecord> = incremental_snapshot
        .iter()
        .map(|r| (r.conclusion_id.as_str(), r))
        .collect();
    let full_map: BTreeMap<&str, &ConclusionRecord> = full_snapshot
        .iter()
        .map(|r| (r.conclusion_id.as_str(), r))
        .collect();

    let mut mismatches = Vec::new();
    let mut compared_count = 0usize;
    for (cid, full_rec) in &full_map {
        if let Some(inc_rec) = inc_map.get(cid) {
            compared_count += 1;
            if inc_rec.state != full_rec.state || inc_rec.content_digest != full_rec.content_digest
            {
                mismatches.push(ConsistencyMismatch {
                    conclusion_id: (*cid).to_owned(),
                    incremental_state: inc_rec.state,
                    full_state: full_rec.state,
                    incremental_digest: inc_rec.content_digest.clone(),
                    full_digest: full_rec.content_digest.clone(),
                });
            }
        }
    }
    ConsistencyReport {
        consistent: mismatches.is_empty()
            && compared_count == full_map.len()
            && compared_count == inc_map.len(),
        compared_count,
        mismatches,
    }
}

fn score_single_conclusion(
    rec: &ConclusionRecord,
    downstream_fanout: usize,
    shadow_prices: ShadowPrices,
    allow_network_acquisition: bool,
) -> ScheduledConclusion {
    let base_risk = proof_standard_risk(rec.proof_standard);
    let spof_count = rec
        .cut_set_analysis
        .as_ref()
        .map_or(0, |csa| csa.single_points_of_failure.len());
    let spof_boost = 0.10 * (spof_count.min(4) as f64);
    let scope_boost = if rec.scope.has_negative_or_universal_dependency {
        0.15
    } else {
        0.0
    };
    let stale_boost = stale_reason_urgency(rec.stale_reason.as_deref());
    let fanout_mult = 1.0 + 0.30 * (downstream_fanout as f64).ln_1p();
    let risk_weight = (base_risk + spof_boost + scope_boost + stale_boost) * fanout_mult;

    let charge = estimate_conclusion_charge(shadow_prices, allow_network_acquisition);
    let posterior = if rec.state == ResolutionState::StalePendingRevalidation {
        Posterior {
            alpha: 4.0 + stale_boost * 4.0,
            beta: 2.5,
        }
    } else {
        Posterior {
            alpha: 1.5,
            beta: 5.5,
        }
    };

    let eff_charge = if charge.is_finite() {
        charge
    } else {
        // Under saturated shadow price, still produce finite deterministic ordering by risk & fanout
        risk_weight * 0.5
    };
    let voi_score = value_of_information(&posterior, risk_weight, eff_charge);
    let net_ev = (posterior.mean() * risk_weight - eff_charge).max(0.0);
    let priority_score = voi_score + 0.5 * net_ev + 0.05 * risk_weight;

    ScheduledConclusion {
        conclusion_id: rec.conclusion_id.clone(),
        downstream_fanout,
        risk_weight,
        voi_score,
        estimated_charge: charge,
        priority_score,
    }
}

fn estimate_conclusion_charge(shadow_prices: ShadowPrices, allow_network_acquisition: bool) -> f64 {
    let mut cost = Cost::default()
        .with(Resource::Cpu, PER_CONCLUSION_CPU_COST)
        .with(Resource::Memory, PER_CONCLUSION_MEM_COST);
    if allow_network_acquisition {
        cost = cost.with(Resource::Politeness, PER_CONCLUSION_NET_COST);
    }
    let c = shadow_prices.charge(&cost);
    if c.is_finite() {
        c.max(MIN_REVAL_CHARGE_FLOOR)
    } else {
        f64::INFINITY
    }
}

fn proof_standard_risk(standard: ProofStandard) -> f64 {
    match standard {
        ProofStandard::StrictUniversal => 1.0,
        ProofStandard::ClearAndConvincing => 0.85,
        ProofStandard::Preponderance => 0.60,
        ProofStandard::Scintilla => 0.40,
    }
}

fn is_high_risk_conclusion(rec: &ConclusionRecord) -> bool {
    matches!(
        rec.proof_standard,
        ProofStandard::StrictUniversal | ProofStandard::ClearAndConvincing
    ) || rec.scope.has_negative_or_universal_dependency
        || rec
            .cut_set_analysis
            .as_ref()
            .is_some_and(|csa| !csa.single_points_of_failure.is_empty())
}

fn stale_reason_urgency(reason: Option<&str>) -> f64 {
    let Some(r) = reason else {
        return 0.0;
    };
    if r.contains("superseded") || r.contains("aba_") || r.contains("delta_gap") {
        0.25
    } else if r.contains("scope_expanded") {
        0.20
    } else if r.contains("upstream_evidence_changed") {
        0.15
    } else if r.contains("observation_lost") {
        0.10
    } else {
        0.05
    }
}
