//! Bounded UOT plan execution, symmetric competing-candidate ambiguity preservation,
//! and split/merge/rewrite identity assignment for [`KnowledgeUnit`] reconciliation.

use std::collections::{BTreeMap, BTreeSet};

use pagesift_graph::context::{
    AmbiguousCandidate, KnowledgeUnit, UnitChangeKind, UnitLineage, UnitLineageKind, UnitStatus,
    UnitTransition,
};

use crate::context::tokenize_unified::LexicalFeatures;
use crate::context::unit_cost::{
    MAX_ACCEPTABLE_COST, build_pruned_edges, is_true_content_merge, is_true_content_split,
};
use crate::context::uot::{MAX_UOT_NODES, SparseCostEdge, TransportLink, solve_bounded_uot};

// [策略] 次优竞争候选传输质量达到最优项的 75% 以上且非拆合互补时，拒绝强猜，标记 Ambiguous
pub(crate) const AMBIGUITY_RUNNER_UP_RATIO: f64 = 0.75;
// [策略] 原始相似度比值超过 85% 时，拒绝单侧继承，显式保留 Ambiguous
pub(crate) const AMBIGUITY_RAW_SIM_RATIO: f64 = 0.85;
// [策略] 拆分/合并判定中每个子分支至少承载源/目标权重 25% 以上的传输质量且至少存在 2 个分支
const SPLIT_MERGE_SHARE_MIN: f64 = 0.25;

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_chunked_bounded_uot(
    prev_live: &[KnowledgeUnit],
    fresh: &mut [KnowledgeUnit],
    rem_old: &[usize],
    rem_new: &[usize],
    old_feats: &[LexicalFeatures],
    new_feats: &[LexicalFeatures],
    now_ms: u64,
    old_matched: &mut [bool],
    new_matched: &mut [bool],
    retired_units: &mut Vec<KnowledgeUnit>,
    transitions: &mut Vec<UnitTransition>,
) {
    // Proportional co-windowing guarantees both sides stay `<= MAX_UOT_NODES` while covering 100%
    // of `rem_old` and `rem_new` even when their lengths differ asymmetrically (e.g. 70 old vs 60 new).
    let windows = rem_old
        .len()
        .div_ceil(MAX_UOT_NODES)
        .max(rem_new.len().div_ceil(MAX_UOT_NODES))
        .max(1);

    for w in 0..windows {
        let o_start = (w * rem_old.len()) / windows;
        let o_end = ((w + 1) * rem_old.len()) / windows;
        let n_start = (w * rem_new.len()) / windows;
        let n_end = ((w + 1) * rem_new.len()) / windows;
        if o_start >= o_end || n_start >= n_end {
            continue;
        }

        let sub_old = &rem_old[o_start..o_end];
        let sub_new = &rem_new[n_start..n_end];
        let sub_o_feats = &old_feats[o_start..o_end];
        let sub_n_feats = &new_feats[n_start..n_end];

        let edges =
            build_pruned_edges(prev_live, fresh, sub_old, sub_new, sub_o_feats, sub_n_feats);
        if edges.is_empty() {
            continue;
        }
        let weights_a: Vec<f64> = sub_old
            .iter()
            .map(|&oi| (prev_live[oi].tokens.max(1) as f64).sqrt())
            .collect();
        let weights_b: Vec<f64> = sub_new
            .iter()
            .map(|&nj| (fresh[nj].tokens.max(1) as f64).sqrt())
            .collect();

        let links = solve_bounded_uot(&weights_a, &weights_b, &edges);
        apply_uot_plan(
            prev_live,
            fresh,
            sub_old,
            sub_new,
            sub_o_feats,
            sub_n_feats,
            &weights_a,
            &weights_b,
            &links,
            &edges,
            now_ms,
            old_matched,
            new_matched,
            retired_units,
            transitions,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_uot_plan(
    prev_live: &[KnowledgeUnit],
    fresh: &mut [KnowledgeUnit],
    sub_old: &[usize],
    sub_new: &[usize],
    sub_o_feats: &[LexicalFeatures],
    sub_n_feats: &[LexicalFeatures],
    weights_a: &[f64],
    weights_b: &[f64],
    links: &[TransportLink],
    edges: &[SparseCostEdge],
    now_ms: u64,
    old_matched: &mut [bool],
    new_matched: &mut [bool],
    retired_units: &mut Vec<KnowledgeUnit>,
    transitions: &mut Vec<UnitTransition>,
) {
    let mut row_links: Vec<Vec<(usize, f64)>> = vec![Vec::new(); sub_old.len()];
    let mut col_links: Vec<Vec<(usize, f64)>> = vec![Vec::new(); sub_new.len()];
    for l in links {
        row_links[l.old_idx].push((l.new_idx, l.mass));
        col_links[l.new_idx].push((l.old_idx, l.mass));
    }
    for r in &mut row_links {
        r.sort_by(|a, b| b.1.total_cmp(&a.1));
    }
    for c in &mut col_links {
        c.sort_by(|a, b| b.1.total_cmp(&a.1));
    }

    // 1. Detect Split (1 old -> k >= 2 new units where old text actually covers the union of new children)
    for (li, outs) in row_links.iter().enumerate() {
        let oi = sub_old[li];
        if old_matched[oi] {
            continue;
        }
        let children: Vec<(usize, f64)> = outs
            .iter()
            .copied()
            .filter(|&(lj, mass)| {
                !new_matched[sub_new[lj]]
                    // [推导] 1e-6 分母非零保护
                    && mass / weights_b[lj].max(1e-6) >= SPLIT_MERGE_SHARE_MIN
                    && col_links[lj].first().is_some_and(|&(top_i, _)| top_i == li)
            })
            .collect();

        if children.len() >= 2
            && is_true_content_split(
                &prev_live[oi],
                &sub_o_feats[li],
                fresh,
                sub_new,
                sub_n_feats,
                &children,
            )
        {
            old_matched[oi] = true;
            let parent_id = prev_live[oi].unit_id.clone();
            let mut child_ids = Vec::with_capacity(children.len());
            for &(lj, mass) in &children {
                let nj = sub_new[lj];
                new_matched[nj] = true;
                // [策略] 置信度裁剪至 [0.30, 0.99]
                let conf = (mass / weights_b[lj].max(1e-6)).clamp(0.3, 0.99) as f32;
                fresh[nj].lineage = UnitLineage {
                    relation: UnitLineageKind::SplitFrom,
                    parent_unit_ids: vec![parent_id.clone()],
                    prev_revision_id: Some(prev_live[oi].revision_id.clone()),
                    confidence: conf,
                    ambiguous: false,
                    candidates: Vec::new(),
                    notes: Some("split_from_parent_unit".to_owned()),
                };
                child_ids.push(fresh[nj].unit_id.clone());
                transitions.push(UnitTransition {
                    unit_id: fresh[nj].unit_id.clone(),
                    change_kind: UnitChangeKind::Appeared,
                    prev_revision_id: Some(prev_live[oi].revision_id.clone()),
                    curr_revision_id: Some(fresh[nj].revision_id.clone()),
                    resource_key: fresh[nj].location.resource_key.clone(),
                    doc_id: Some(fresh[nj].location.doc_id.clone()),
                    parent_unit_ids: vec![parent_id.clone()],
                    child_unit_ids: Vec::new(),
                    reason: Some("split_child".to_owned()),
                });
            }
            let mut retired = prev_live[oi].clone();
            retired.status = UnitStatus::Superseded {
                by_revision_id: child_ids.join(","),
                at_ms: now_ms,
            };
            retired_units.push(retired);
            transitions.push(UnitTransition {
                unit_id: parent_id,
                change_kind: UnitChangeKind::Split,
                prev_revision_id: Some(prev_live[oi].revision_id.clone()),
                curr_revision_id: None,
                resource_key: prev_live[oi].location.resource_key.clone(),
                doc_id: None,
                parent_unit_ids: Vec::new(),
                child_unit_ids: child_ids,
                reason: Some("split_into_multiple_units".to_owned()),
            });
        }
    }

    // 2. Detect Merge (k >= 2 old units -> 1 new unit covering distinct old parts)
    for (lj, ins) in col_links.iter().enumerate() {
        let nj = sub_new[lj];
        if new_matched[nj] {
            continue;
        }
        let parents: Vec<(usize, f64)> = ins
            .iter()
            .copied()
            .filter(|&(li, mass)| {
                !old_matched[sub_old[li]]
                    // [推导] 1e-6 分母非零保护
                    && mass / weights_a[li].max(1e-6) >= SPLIT_MERGE_SHARE_MIN
                    && row_links[li].first().is_some_and(|&(top_j, _)| top_j == lj)
            })
            .collect();

        if parents.len() >= 2
            && is_true_content_merge(
                prev_live,
                &fresh[nj],
                &sub_n_feats[lj],
                sub_old,
                sub_o_feats,
                &parents,
            )
        {
            new_matched[nj] = true;
            let mut parent_ids = Vec::with_capacity(parents.len());
            for &(li, _) in &parents {
                let oi = sub_old[li];
                old_matched[oi] = true;
                parent_ids.push(prev_live[oi].unit_id.clone());
                let mut retired = prev_live[oi].clone();
                retired.status = UnitStatus::Superseded {
                    by_revision_id: fresh[nj].revision_id.clone(),
                    at_ms: now_ms,
                };
                retired_units.push(retired);
            }
            fresh[nj].lineage = UnitLineage {
                relation: UnitLineageKind::MergedFrom,
                parent_unit_ids: parent_ids.clone(),
                prev_revision_id: None,
                // [策略] 多块互补合并验证通过赋 0.90 置信度
                confidence: 0.90,
                ambiguous: false,
                candidates: Vec::new(),
                notes: Some("merged_from_multiple_units".to_owned()),
            };
            transitions.push(UnitTransition {
                unit_id: fresh[nj].unit_id.clone(),
                change_kind: UnitChangeKind::Merged,
                prev_revision_id: None,
                curr_revision_id: Some(fresh[nj].revision_id.clone()),
                resource_key: fresh[nj].location.resource_key.clone(),
                doc_id: Some(fresh[nj].location.doc_id.clone()),
                parent_unit_ids: parent_ids,
                child_unit_ids: Vec::new(),
                reason: Some("merged_units".to_owned()),
            });
        }
    }

    // 3. Symmetric ambiguity pre-check Pass BEFORE mutating `old_matched`/`new_matched`.
    //    Catches both many-to-1 (competing old parents) and 1-to-many (non-split duplicate/competing
    //    new targets) symmetrically so no duplicate copy escapes ambiguity marking!
    let mut cost_lookup: BTreeMap<(usize, usize), f64> = BTreeMap::new();
    let mut raw_in_by_new: Vec<Vec<(usize, f64)>> = vec![Vec::new(); sub_new.len()];
    let mut raw_out_by_old: Vec<Vec<(usize, f64)>> = vec![Vec::new(); sub_old.len()];
    for e in edges {
        cost_lookup.insert((e.old_idx, e.new_idx), e.cost);
        if !old_matched[sub_old[e.old_idx]] && !new_matched[sub_new[e.new_idx]] {
            raw_in_by_new[e.new_idx].push((e.old_idx, e.cost));
            raw_out_by_old[e.old_idx].push((e.new_idx, e.cost));
        }
    }
    for list in &mut raw_in_by_new {
        list.sort_by(|a, b| a.1.total_cmp(&b.1));
    }
    for list in &mut raw_out_by_old {
        list.sort_by(|a, b| a.1.total_cmp(&b.1));
    }

    let mut ambiguous_new: BTreeMap<usize, Vec<(usize, f64)>> = BTreeMap::new();
    let mut old_ambiguous_involved = vec![false; sub_old.len()];

    // 3A. Many-to-1 pre-check: 1 new unit with >= 2 competing unmatched old units
    for (lj, ins) in col_links.iter().enumerate() {
        let nj = sub_new[lj];
        if new_matched[nj] {
            continue;
        }
        let avail_in: Vec<(usize, f64)> = ins
            .iter()
            .copied()
            .filter(|&(li, _)| !old_matched[sub_old[li]])
            .collect();
        let best_mass = avail_in.first().map(|x| x.1).unwrap_or(0.0);
        let second_mass = avail_in.get(1).map(|x| x.1).unwrap_or(0.0);
        let mass_ambiguous = best_mass > 0.0 && second_mass / best_mass > AMBIGUITY_RUNNER_UP_RATIO;

        let raw_in = &raw_in_by_new[lj];
        let best_raw_sim = raw_in
            .first()
            .map(|&(_, c)| (1.0 - c).max(0.0))
            .unwrap_or(0.0);
        let second_raw_sim = raw_in
            .get(1)
            .map(|&(_, c)| (1.0 - c).max(0.0))
            .unwrap_or(0.0);
        let raw_ambiguous =
            best_raw_sim > 0.0 && second_raw_sim / best_raw_sim > AMBIGUITY_RAW_SIM_RATIO;

        if mass_ambiguous || raw_ambiguous {
            let entry = ambiguous_new.entry(lj).or_default();
            for &(li, cost) in raw_in {
                entry.push((li, cost));
            }
            for &(li, _) in &avail_in {
                let cost = *cost_lookup.get(&(li, lj)).unwrap_or(&MAX_ACCEPTABLE_COST);
                entry.push((li, cost));
            }
            for &(li, cost) in entry.iter() {
                let sim_ij = (1.0 - cost).max(0.0);
                let in_sim_ok =
                    best_raw_sim > 0.0 && sim_ij >= best_raw_sim * AMBIGUITY_RAW_SIM_RATIO;
                let mass_ij = avail_in
                    .iter()
                    .find(|&&(o, _)| o == li)
                    .map(|&(_, m)| m)
                    .unwrap_or(0.0);
                let in_mass_ok =
                    best_mass > 0.0 && mass_ij >= best_mass * AMBIGUITY_RUNNER_UP_RATIO;
                if !(in_sim_ok || in_mass_ok) {
                    continue;
                }
                let li_best_out_sim = raw_out_by_old[li]
                    .first()
                    .map(|&(_, c)| (1.0 - c).max(0.0))
                    .unwrap_or(0.0);
                let out_sim_ok =
                    li_best_out_sim <= 0.0 || sim_ij >= li_best_out_sim * AMBIGUITY_RAW_SIM_RATIO;
                let li_best_out_mass = row_links[li]
                    .iter()
                    .find(|&&(n, _)| !new_matched[sub_new[n]])
                    .map(|&(_, m)| m)
                    .unwrap_or(0.0);
                let out_mass_ok = li_best_out_mass > 0.0
                    && mass_ij >= li_best_out_mass * AMBIGUITY_RUNNER_UP_RATIO;
                if out_sim_ok || out_mass_ok {
                    old_ambiguous_involved[li] = true;
                }
            }
        }
    }

    // 3B. 1-to-many pre-check: 1 old unit with >= 2 competing unmatched new units (unapproved by split)
    for (li, outs) in row_links.iter().enumerate() {
        let oi = sub_old[li];
        if old_matched[oi] {
            continue;
        }
        let avail_out: Vec<(usize, f64)> = outs
            .iter()
            .copied()
            .filter(|&(lj, _)| !new_matched[sub_new[lj]])
            .collect();
        let raw_out = &raw_out_by_old[li];

        let mut competing_ljs: BTreeSet<usize> = BTreeSet::new();

        if avail_out.len() >= 2 {
            let best_mass = avail_out[0].1;
            if best_mass > 0.0 {
                let rivals: Vec<usize> = avail_out
                    .iter()
                    .skip(1)
                    .filter(|&&(_, m)| m / best_mass > AMBIGUITY_RUNNER_UP_RATIO)
                    .map(|&(lj, _)| lj)
                    .collect();
                if !rivals.is_empty() {
                    competing_ljs.insert(avail_out[0].0);
                    competing_ljs.extend(rivals);
                }
            }
        }

        if raw_out.len() >= 2 {
            let best_raw_sim = (1.0 - raw_out[0].1).max(0.0);
            if best_raw_sim > 0.0 {
                let rivals: Vec<usize> = raw_out
                    .iter()
                    .skip(1)
                    .filter(|&&(_, c)| (1.0 - c).max(0.0) / best_raw_sim > AMBIGUITY_RAW_SIM_RATIO)
                    .map(|&(lj, _)| lj)
                    .collect();
                if !rivals.is_empty() {
                    competing_ljs.insert(raw_out[0].0);
                    competing_ljs.extend(rivals);
                }
            }
        }

        // Only include target `lj`s for which `li` is genuinely competitive (not dominated by another clean parent)
        let qualified_ljs: Vec<usize> = competing_ljs
            .into_iter()
            .filter(|&lj| {
                let cost_ij = *cost_lookup.get(&(li, lj)).unwrap_or(&MAX_ACCEPTABLE_COST);
                let sim_ij = (1.0 - cost_ij).max(0.0);
                let lj_best_sim = raw_in_by_new[lj]
                    .first()
                    .map(|&(_, c)| (1.0 - c).max(0.0))
                    .unwrap_or(0.0);
                let sim_competitive =
                    lj_best_sim > 0.0 && sim_ij >= lj_best_sim * AMBIGUITY_RAW_SIM_RATIO;
                let lj_best_mass = col_links[lj]
                    .iter()
                    .find(|&&(o, _)| !old_matched[sub_old[o]])
                    .map(|&(_, m)| m)
                    .unwrap_or(0.0);
                let mass_ij = row_links[li]
                    .iter()
                    .find(|&&(n, _)| n == lj)
                    .map(|&(_, m)| m)
                    .unwrap_or(0.0);
                let mass_competitive =
                    lj_best_mass > 0.0 && mass_ij >= lj_best_mass * AMBIGUITY_RUNNER_UP_RATIO;
                sim_competitive || mass_competitive
            })
            .collect();

        if qualified_ljs.len() >= 2 {
            old_ambiguous_involved[li] = true;
            for lj in qualified_ljs {
                let cost = *cost_lookup.get(&(li, lj)).unwrap_or(&MAX_ACCEPTABLE_COST);
                ambiguous_new.entry(lj).or_default().push((li, cost));
            }
        }
    }

    // Apply all symmetric ambiguous markings atomically before 1-to-1 rewrites,
    // tracking every batch-occupied `unit_id` so identical-offset synthetic clones stay distinct.
    let amb_new_indices: BTreeSet<usize> = ambiguous_new.keys().map(|&lj| sub_new[lj]).collect();
    let mut claimed_batch_ids: BTreeSet<String> = fresh
        .iter()
        .enumerate()
        .filter(|(idx, _)| !amb_new_indices.contains(idx))
        .map(|(_, u)| u.unit_id.clone())
        .collect();
    for (lj, cands) in ambiguous_new {
        let nj = sub_new[lj];
        if new_matched[nj] {
            continue;
        }
        new_matched[nj] = true;
        mark_ambiguous_unit(
            prev_live,
            &mut fresh[nj],
            sub_old,
            &cands,
            &mut claimed_batch_ids,
            transitions,
        );
    }

    // 4. Resolve remaining unambiguous 1-to-1 Rewrites
    for (lj, ins) in col_links.iter().enumerate() {
        let nj = sub_new[lj];
        if new_matched[nj] || ins.is_empty() {
            continue;
        }
        let Some((best_li, _)) = ins
            .iter()
            .copied()
            .find(|&(li, _)| !old_matched[sub_old[li]] && !old_ambiguous_involved[li])
        else {
            continue;
        };
        let oi = sub_old[best_li];
        let cost = *cost_lookup.get(&(best_li, lj)).unwrap_or(&1.0);
        if cost <= MAX_ACCEPTABLE_COST {
            old_matched[oi] = true;
            new_matched[nj] = true;
            // [策略] 代价转置信度限制在 [0.30, 0.99]
            let conf = (1.0 - cost).clamp(0.30, 0.99) as f32;
            inherit_rewritten(&prev_live[oi], &mut fresh[nj], conf, transitions);
        }
    }
}

pub(crate) fn inherit_rewritten(
    old_u: &KnowledgeUnit,
    new_u: &mut KnowledgeUnit,
    confidence: f32,
    transitions: &mut Vec<UnitTransition>,
) {
    new_u.unit_id = old_u.unit_id.clone();
    new_u.revision_id = KnowledgeUnit::compute_revision_id(
        &new_u.unit_id,
        &new_u.content_hash,
        &new_u.claim_ids,
        new_u.temporal.as_ref(),
    );
    new_u.lineage = UnitLineage {
        relation: UnitLineageKind::Rewritten,
        parent_unit_ids: vec![old_u.unit_id.clone()],
        prev_revision_id: Some(old_u.revision_id.clone()),
        confidence,
        ambiguous: false,
        candidates: Vec::new(),
        notes: None,
    };
    transitions.push(UnitTransition {
        unit_id: new_u.unit_id.clone(),
        change_kind: UnitChangeKind::ContentModified,
        prev_revision_id: Some(old_u.revision_id.clone()),
        curr_revision_id: Some(new_u.revision_id.clone()),
        resource_key: new_u.location.resource_key.clone(),
        doc_id: Some(new_u.location.doc_id.clone()),
        parent_unit_ids: vec![old_u.unit_id.clone()],
        child_unit_ids: Vec::new(),
        reason: None,
    });
}

pub(crate) fn mark_ambiguous_unit(
    prev_live: &[KnowledgeUnit],
    new_u: &mut KnowledgeUnit,
    sub_old: &[usize],
    raw_cands: &[(usize, f64)],
    claimed_batch_ids: &mut BTreeSet<String>,
    transitions: &mut Vec<UnitTransition>,
) {
    let mut dedup_cands: Vec<(usize, f64)> = Vec::with_capacity(raw_cands.len());
    for &(li, cost) in raw_cands {
        if let Some(existing) = dedup_cands.iter_mut().find(|(eli, _)| *eli == li) {
            if cost < existing.1 {
                existing.1 = cost;
            }
        } else {
            dedup_cands.push((li, cost));
        }
    }
    dedup_cands.sort_by(|a, b| a.1.total_cmp(&b.1));

    let cands: Vec<AmbiguousCandidate> = dedup_cands
        .iter()
        // [策略] 最多展示前 4 个竞争候选防止元数据膨胀
        .take(4)
        .map(|&(li, cost)| AmbiguousCandidate {
            unit_id: prev_live[sub_old[li]].unit_id.clone(),
            score: (1.0 - cost).clamp(0.0, 1.0) as f32,
            reason: "competing_similarity_candidates".to_owned(),
        })
        .collect();
    let competing_old_ids: Vec<String> = cands.iter().map(|c| c.unit_id.clone()).collect();
    let best_score = cands.first().map(|c| c.score).unwrap_or(0.5);
    let collides_with_old = dedup_cands
        .iter()
        .any(|&(li, _)| prev_live[sub_old[li]].unit_id == new_u.unit_id)
        || prev_live.iter().any(|u| u.unit_id == new_u.unit_id);
    let collides_with_batch = claimed_batch_ids.contains(&new_u.unit_id);
    if collides_with_old || collides_with_batch {
        let heading_join = new_u.location.heading_path.join("/");
        let parents_salt = competing_old_ids.join(",");
        let mut attempt = 0usize;
        loop {
            let anchor = if attempt == 0 {
                format!("{heading_join}|ambiguous:{parents_salt}")
            } else {
                format!("{heading_join}|ambiguous:{parents_salt}#{attempt}")
            };
            let candidate_id = KnowledgeUnit::mint_unit_id(
                &new_u.location.resource_key,
                new_u.kind,
                &anchor,
                &new_u.content_hash,
                new_u.location.byte_start,
            );
            let still_collides = dedup_cands
                .iter()
                .any(|&(li, _)| prev_live[sub_old[li]].unit_id == candidate_id)
                || prev_live.iter().any(|u| u.unit_id == candidate_id)
                || claimed_batch_ids.contains(&candidate_id);
            if !still_collides {
                new_u.unit_id = candidate_id;
                new_u.revision_id = KnowledgeUnit::compute_revision_id(
                    &new_u.unit_id,
                    &new_u.content_hash,
                    &new_u.claim_ids,
                    new_u.temporal.as_ref(),
                );
                break;
            }
            attempt += 1;
        }
    }
    claimed_batch_ids.insert(new_u.unit_id.clone());
    new_u.lineage = UnitLineage {
        relation: UnitLineageKind::Ambiguous,
        parent_unit_ids: competing_old_ids.clone(),
        prev_revision_id: None,
        confidence: best_score,
        ambiguous: true,
        candidates: cands,
        notes: Some("ambiguous_identity_not_inherited".to_owned()),
    };
    transitions.push(UnitTransition {
        unit_id: new_u.unit_id.clone(),
        change_kind: UnitChangeKind::AmbiguousLineage,
        prev_revision_id: None,
        curr_revision_id: Some(new_u.revision_id.clone()),
        resource_key: new_u.location.resource_key.clone(),
        doc_id: Some(new_u.location.doc_id.clone()),
        parent_unit_ids: competing_old_ids,
        child_unit_ids: Vec::new(),
        reason: Some("ambiguous:competing_candidates_preserved".to_owned()),
    });
}
