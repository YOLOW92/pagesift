//! Cross-URL knowledge unit identity alignment (migration, split, merge, ambiguity) and
//! long-range Anchor/SimHash sliding-window supplemental matching for batches exceeding
//! `MAX_UOT_NODES = 64`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use pagesift_graph::context::{
    KnowledgeUnit, UnitChangeKind, UnitKind, UnitLineage, UnitLineageKind, UnitMatchMode,
    UnitStatus, UnitTransition,
};

use crate::context::tokenize_unified::{LexicalFeatures, analyze_text, sketch_similarity};
use crate::context::unit_cost::{
    MAX_ACCEPTABLE_COST, MAX_CANDIDATES_PER_UNIT, has_entity_conflict, pair_cost,
};
use crate::context::unit_uot_plan::apply_uot_plan;
use crate::context::uot::{MAX_UOT_NODES, SparseCostEdge, solve_bounded_uot};

// [协议] FNV-1a 64 位标准初始偏移基数（IETF draft-eastlake-fnv）
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
// [协议] FNV-1a 64 位标准素数乘子（IETF draft-eastlake-fnv）
const FNV_PRIME: u64 = 0x0100_0000_01b3;
// [策略] 64 位 SimHash 分为 4 个 16 位波段进行鸽巢 LSH 分桶
const SIMHASH_BANDS: usize = 4;
// [策略] 单锚点/波段桶最大扇出上限，防止高频模板词造成 O(N^2) 候选爆炸
const MAX_BUCKET_FANOUT: usize = 24;
// [策略] 64 位 SimHash 近似召回汉明距离门限（<= 20 位差异，约 >= 68.75% 位一致）
const MAX_SIMHASH_HAMMING: u32 = 20;
// [策略] SIMD 16 维特征草图长距候选召回内积下界
const MIN_SKETCH_CAND_SIM: f32 = 0.35;
// [策略] 长距重叠滑动窗口步长 = MAX_UOT_NODES / 2 = 32（50% 重叠覆盖分块边界）
const SLIDING_WINDOW_STRIDE: usize = MAX_UOT_NODES / 2;

/// Summary of cross-URL unit alignments performed over a multi-document batch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CrossDocReconcileStats {
    pub migrated_exact: usize,
    pub migrated_rewritten: usize,
    pub split_parents: usize,
    pub merged_targets: usize,
    pub ambiguous_targets: usize,
}

#[derive(Clone, Copy)]
enum UniqueSlot {
    One(usize),
    Many,
}

impl UniqueSlot {
    fn record(slot: &mut Option<Self>, idx: usize) {
        *slot = Some(match *slot {
            None => Self::One(idx),
            Some(_) => Self::Many,
        });
    }
}

/// Deterministic 64-bit SimHash over lexical terms, exact symbols, entity anchors, and heading path.
pub fn compute_unit_simhash(unit: &KnowledgeUnit, feat: &LexicalFeatures) -> u64 {
    let mut acc = [0.0f32; 64];
    let mut project = |tag: &str, token: &str, weight: f32| {
        let h = fnv1a_tagged(tag, token);
        for (bit, slot) in acc.iter_mut().enumerate() {
            if (h >> bit) & 1 == 1 {
                *slot += weight;
            } else {
                *slot -= weight;
            }
        }
    };

    for (term, &tf) in &feat.term_freqs {
        let w = 1.0 + (tf as f32).ln();
        project("t", term, w);
    }
    for sym in &feat.exact_symbols {
        // [策略] 精确代码/API 符号在 SimHash 中赋予 2.0 权重
        project("s", sym, 2.0);
    }
    for anchor in &feat.entity_anchors {
        // [策略] 实体/年份锚点赋予 2.5 权重增强跨文档对齐区分度
        project("a", anchor, 2.5);
    }
    for heading in &unit.location.heading_path {
        let low = heading.trim().to_ascii_lowercase();
        if !low.is_empty() {
            project("h", &low, 1.25);
        }
    }

    let mut hash = 0u64;
    for (bit, &val) in acc.iter().enumerate() {
        if val >= 0.0 {
            hash |= 1u64 << bit;
        }
    }
    hash
}

/// Hamming distance in `[0, 64]` between two 64-bit SimHash fingerprints.
#[inline]
pub fn simhash_hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// Normalized SimHash similarity in `[0.0, 1.0]`.
#[inline]
pub fn simhash_similarity(a: u64, b: u64) -> f32 {
    1.0 - (simhash_hamming_distance(a, b) as f32 / 64.0)
}

#[inline]
fn simhash_band(hash: u64, band: usize) -> u16 {
    ((hash >> (band * 16)) & 0xFFFF) as u16
}

fn fnv1a_tagged(tag: &str, token: &str) -> u64 {
    let mut h = FNV_OFFSET;
    for &b in tag.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h ^= u64::from(b':');
    h = h.wrapping_mul(FNV_PRIME);
    for &b in token.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

/// Anchor + 64-bit SimHash + SIMD-sketch + overlapping sliding-window supplemental matcher for
/// unmatched units that exceeded `MAX_UOT_NODES = 64` chunk boundaries (or cross-URL batches).
#[allow(clippy::too_many_arguments)]
pub(crate) fn reconcile_long_range_overflow(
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
    require_different_resource: bool,
) {
    let left_old: Vec<(usize, usize)> = rem_old
        .iter()
        .enumerate()
        .filter(|&(_, &oi)| !old_matched[oi])
        .map(|(pos, &oi)| (pos, oi))
        .collect();
    let left_new: Vec<(usize, usize)> = rem_new
        .iter()
        .enumerate()
        .filter(|&(_, &nj)| !new_matched[nj])
        .map(|(pos, &nj)| (pos, nj))
        .collect();
    if left_old.is_empty() || left_new.is_empty() {
        return;
    }

    let old_sh: Vec<u64> = left_old
        .iter()
        .map(|&(pos, oi)| compute_unit_simhash(&prev_live[oi], &old_feats[pos]))
        .collect();
    let new_sh: Vec<u64> = left_new
        .iter()
        .map(|&(pos, nj)| compute_unit_simhash(&fresh[nj], &new_feats[pos]))
        .collect();

    let mut cand_pairs: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); left_old.len()];

    // Channel 1: Exact anchor, symbol, heading-leaf, and salient-term inverted buckets on `left_new`.
    let mut new_anchor_buckets: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (ln, &(n_pos, nj)) in left_new.iter().enumerate() {
        for key in unit_anchor_keys(&fresh[nj], &new_feats[n_pos]) {
            let bucket = new_anchor_buckets.entry(key).or_default();
            if bucket.len() < MAX_BUCKET_FANOUT {
                bucket.push(ln);
            }
        }
    }
    for (lo, &(o_pos, oi)) in left_old.iter().enumerate() {
        for key in unit_anchor_keys(&prev_live[oi], &old_feats[o_pos]) {
            if let Some(bucket) = new_anchor_buckets.get(&key) {
                for &ln in bucket {
                    cand_pairs[lo].insert(ln);
                }
            }
        }
    }

    // Channel 2: 4 x 16-bit SimHash LSH band buckets + SIMD sketch similarity check.
    let mut band_buckets: [BTreeMap<u16, Vec<usize>>; SIMHASH_BANDS] =
        std::array::from_fn(|_| BTreeMap::new());
    for (ln, &sh) in new_sh.iter().enumerate() {
        for (b, map) in band_buckets.iter_mut().enumerate() {
            let bucket = map.entry(simhash_band(sh, b)).or_default();
            if bucket.len() < MAX_BUCKET_FANOUT {
                bucket.push(ln);
            }
        }
    }
    for (lo, &sh) in old_sh.iter().enumerate() {
        let o_pos = left_old[lo].0;
        for (b, map) in band_buckets.iter().enumerate() {
            if let Some(bucket) = map.get(&simhash_band(sh, b)) {
                for &ln in bucket {
                    let n_pos = left_new[ln].0;
                    let sk = sketch_similarity(&old_feats[o_pos].sketch, &new_feats[n_pos].sketch);
                    if simhash_hamming_distance(sh, new_sh[ln]) <= MAX_SIMHASH_HAMMING
                        || sk >= MIN_SKETCH_CAND_SIM
                    {
                        cand_pairs[lo].insert(ln);
                    }
                }
            }
        }
    }

    // Channel 3: Overlapping sliding windows (50% stride = 32) in both SimHash-sorted order
    // and original document order to bridge `MAX_UOT_NODES = 64` chunk boundaries.
    let mut old_by_sh: Vec<usize> = (0..left_old.len()).collect();
    old_by_sh.sort_by_key(|&lo| (old_sh[lo], left_old[lo].1));
    let mut new_by_sh: Vec<usize> = (0..left_new.len()).collect();
    new_by_sh.sort_by_key(|&ln| (new_sh[ln], left_new[ln].1));
    collect_sliding_window_candidates(
        &old_by_sh,
        &new_by_sh,
        &left_old,
        &left_new,
        old_feats,
        new_feats,
        &old_sh,
        &new_sh,
        &mut cand_pairs,
    );

    let old_by_pos: Vec<usize> = (0..left_old.len()).collect();
    let new_by_pos: Vec<usize> = (0..left_new.len()).collect();
    collect_sliding_window_candidates(
        &old_by_pos,
        &new_by_pos,
        &left_old,
        &left_new,
        old_feats,
        new_feats,
        &old_sh,
        &new_sh,
        &mut cand_pairs,
    );

    // Evaluate `unit_cost::pair_cost` over pruned candidate pairs (preserving all entity/SKU/year guards).
    let mut adj_old: Vec<Vec<(usize, f64)>> = vec![Vec::new(); left_old.len()];
    let mut adj_new: Vec<Vec<(usize, f64)>> = vec![Vec::new(); left_new.len()];
    for (lo, cands) in cand_pairs.into_iter().enumerate() {
        let (o_pos, oi) = left_old[lo];
        let mut scored: Vec<(usize, f64)> = Vec::with_capacity(cands.len());
        for ln in cands {
            let (n_pos, nj) = left_new[ln];
            if require_different_resource
                && prev_live[oi].location.resource_key == fresh[nj].location.resource_key
            {
                continue;
            }
            if let Some(cost) = pair_cost(
                &prev_live[oi],
                &fresh[nj],
                &old_feats[o_pos],
                &new_feats[n_pos],
            ) && cost <= MAX_ACCEPTABLE_COST
            {
                scored.push((ln, cost));
            }
        }
        scored.sort_by(|a, b| a.1.total_cmp(&b.1));
        scored.truncate(MAX_CANDIDATES_PER_UNIT);
        for &(ln, cost) in &scored {
            adj_old[lo].push((ln, cost));
            adj_new[ln].push((lo, cost));
        }
    }

    // Solve connected components independently with bounded UOT (chunking any oversized component
    // with overlapping sliding windows so `MAX_UOT_NODES = 64` is never breached).
    let mut vis_old = vec![false; left_old.len()];
    let mut vis_new = vec![false; left_new.len()];
    let mut queue: VecDeque<(bool, usize)> = VecDeque::new();

    for start_lo in 0..left_old.len() {
        if vis_old[start_lo] || adj_old[start_lo].is_empty() {
            continue;
        }
        let mut comp_lo: Vec<usize> = Vec::new();
        let mut comp_ln: Vec<usize> = Vec::new();
        vis_old[start_lo] = true;
        queue.push_back((true, start_lo));

        while let Some((is_old, node)) = queue.pop_front() {
            if is_old {
                comp_lo.push(node);
                for &(ln, _) in &adj_old[node] {
                    if !vis_new[ln] {
                        vis_new[ln] = true;
                        queue.push_back((false, ln));
                    }
                }
            } else {
                comp_ln.push(node);
                for &(lo, _) in &adj_new[node] {
                    if !vis_old[lo] {
                        vis_old[lo] = true;
                        queue.push_back((true, lo));
                    }
                }
            }
        }
        if comp_lo.is_empty() || comp_ln.is_empty() {
            continue;
        }

        comp_lo.sort_by_key(|&lo| (old_sh[lo], left_old[lo].1));
        comp_ln.sort_by_key(|&ln| (new_sh[ln], left_new[ln].1));

        solve_component_bounded(
            prev_live,
            fresh,
            &left_old,
            &left_new,
            old_feats,
            new_feats,
            &adj_old,
            &comp_lo,
            &comp_ln,
            now_ms,
            old_matched,
            new_matched,
            retired_units,
            transitions,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_sliding_window_candidates(
    old_order: &[usize],
    new_order: &[usize],
    left_old: &[(usize, usize)],
    left_new: &[(usize, usize)],
    old_feats: &[LexicalFeatures],
    new_feats: &[LexicalFeatures],
    old_sh: &[u64],
    new_sh: &[u64],
    cand_pairs: &mut [BTreeSet<usize>],
) {
    if old_order.is_empty() || new_order.is_empty() {
        return;
    }
    let max_len = old_order.len().max(new_order.len());
    let mut start = 0usize;
    loop {
        let o_start = (start * old_order.len()) / max_len;
        let o_end = (o_start + MAX_UOT_NODES).min(old_order.len());
        let n_start = (start * new_order.len()) / max_len;
        let n_end = (n_start + MAX_UOT_NODES).min(new_order.len());

        for &lo in &old_order[o_start..o_end] {
            let o_pos = left_old[lo].0;
            for &ln in &new_order[n_start..n_end] {
                let n_pos = left_new[ln].0;
                let sk = sketch_similarity(&old_feats[o_pos].sketch, &new_feats[n_pos].sketch);
                if sk >= MIN_SKETCH_CAND_SIM
                    || simhash_hamming_distance(old_sh[lo], new_sh[ln]) <= MAX_SIMHASH_HAMMING
                {
                    cand_pairs[lo].insert(ln);
                }
            }
        }

        if o_end >= old_order.len() && n_end >= new_order.len() {
            break;
        }
        start = start.saturating_add(SLIDING_WINDOW_STRIDE);
        if start >= max_len {
            break;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn solve_component_bounded(
    prev_live: &[KnowledgeUnit],
    fresh: &mut [KnowledgeUnit],
    left_old: &[(usize, usize)],
    left_new: &[(usize, usize)],
    old_feats: &[LexicalFeatures],
    new_feats: &[LexicalFeatures],
    adj_old: &[Vec<(usize, f64)>],
    comp_lo: &[usize],
    comp_ln: &[usize],
    now_ms: u64,
    old_matched: &mut [bool],
    new_matched: &mut [bool],
    retired_units: &mut Vec<KnowledgeUnit>,
    transitions: &mut Vec<UnitTransition>,
) {
    let max_side = comp_lo.len().max(comp_ln.len());
    let mut win_start = 0usize;
    loop {
        let o_start = (win_start * comp_lo.len()) / max_side.max(1);
        let o_end = (o_start + MAX_UOT_NODES).min(comp_lo.len());
        let n_start = (win_start * comp_ln.len()) / max_side.max(1);
        let n_end = (n_start + MAX_UOT_NODES).min(comp_ln.len());

        let slice_lo = &comp_lo[o_start..o_end];
        let slice_ln = &comp_ln[n_start..n_end];

        let mut ln_to_local: BTreeMap<usize, usize> = BTreeMap::new();
        for (local_j, &ln) in slice_ln.iter().enumerate() {
            ln_to_local.insert(ln, local_j);
        }

        let mut edges = Vec::new();
        for (local_i, &lo) in slice_lo.iter().enumerate() {
            if old_matched[left_old[lo].1] {
                continue;
            }
            for &(ln, cost) in &adj_old[lo] {
                if !new_matched[left_new[ln].1]
                    && let Some(&local_j) = ln_to_local.get(&ln)
                {
                    edges.push(SparseCostEdge {
                        old_idx: local_i,
                        new_idx: local_j,
                        cost,
                    });
                }
            }
        }

        if !edges.is_empty() {
            let sub_old: Vec<usize> = slice_lo.iter().map(|&lo| left_old[lo].1).collect();
            let sub_new: Vec<usize> = slice_ln.iter().map(|&ln| left_new[ln].1).collect();
            let sub_o_feats: Vec<LexicalFeatures> = slice_lo
                .iter()
                .map(|&lo| old_feats[left_old[lo].0].clone())
                .collect();
            let sub_n_feats: Vec<LexicalFeatures> = slice_ln
                .iter()
                .map(|&ln| new_feats[left_new[ln].0].clone())
                .collect();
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
                &sub_old,
                &sub_new,
                &sub_o_feats,
                &sub_n_feats,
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

        if o_end >= comp_lo.len() && n_end >= comp_ln.len() {
            break;
        }
        win_start = win_start.saturating_add(SLIDING_WINDOW_STRIDE);
        if win_start >= max_side {
            break;
        }
    }
}

fn unit_anchor_keys(unit: &KnowledgeUnit, feat: &LexicalFeatures) -> Vec<String> {
    let mut keys = Vec::with_capacity(8);
    for a in &unit.entity_anchors {
        keys.push(format!("anc:{a}"));
    }
    for s in feat.exact_symbols.iter().take(4) {
        keys.push(format!("sym:{s}"));
    }
    if let Some(leaf) = unit.location.heading_path.last() {
        let low = leaf.trim().to_ascii_lowercase();
        if low.len() >= 3 {
            keys.push(format!("hdr:{low}"));
        }
    }
    // Select up to 4 longest lexical tokens (>= 5 chars) as high-specificity cross-doc anchors.
    let mut terms: Vec<(&str, usize)> = feat
        .term_freqs
        .keys()
        .filter(|t| t.len() >= 5)
        .map(|t| (t.as_str(), t.len()))
        .collect();
    terms.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    for (term, _) in terms.into_iter().take(4) {
        keys.push(format!("trm:{term}"));
    }
    keys
}

/// Align unit migration, split, merge, and ambiguity across different URLs (`resource_key`s)
/// within a multi-document batch right after per-URL reconciliation.
///
/// Only genuinely `Withdrawn` units are eligible cross-URL donors (never `Unverified`/5xx/barrier),
/// and only freshly `Created` active units on a DIFFERENT `resource_key` are eligible recipients.
pub fn reconcile_cross_doc_batch(
    res_map: &mut BTreeMap<String, Vec<KnowledgeUnit>>,
    retired: &mut Vec<KnowledgeUnit>,
    transitions: &mut Vec<UnitTransition>,
    now_ms: u64,
    mode: UnitMatchMode,
) -> CrossDocReconcileStats {
    let mut stats = CrossDocReconcileStats::default();

    let donor_indices: Vec<usize> = retired
        .iter()
        .enumerate()
        .filter(|(_, u)| matches!(u.status, UnitStatus::Withdrawn { .. }))
        .map(|(i, _)| i)
        .collect();
    if donor_indices.is_empty() {
        return stats;
    }

    let appeared_ids: BTreeSet<&str> = transitions
        .iter()
        .filter(|t| t.change_kind == UnitChangeKind::Appeared)
        .map(|t| t.unit_id.as_str())
        .collect();
    let enforce_appeared = !transitions.is_empty();

    let mut recipient_locs: Vec<(String, usize)> = Vec::new();
    for (rk, units) in res_map.iter() {
        for (idx, u) in units.iter().enumerate() {
            if u.lineage.relation == UnitLineageKind::Created
                && u.status.is_verified_active()
                && (!enforce_appeared || appeared_ids.contains(u.unit_id.as_str()))
            {
                recipient_locs.push((rk.clone(), idx));
            }
        }
    }
    if recipient_locs.is_empty() {
        return stats;
    }

    // Fast exit if all donors and recipients share the same single `resource_key`.
    let has_cross_url_pair = donor_indices.iter().any(|&di| {
        let d_rk = retired[di].location.resource_key.as_str();
        recipient_locs.iter().any(|(r_rk, _)| r_rk.as_str() != d_rk)
    });
    if !has_cross_url_pair {
        return stats;
    }

    let donors: Vec<KnowledgeUnit> = donor_indices.iter().map(|&i| retired[i].clone()).collect();
    let mut recipients: Vec<KnowledgeUnit> = recipient_locs
        .iter()
        .map(|(rk, idx)| res_map[rk][*idx].clone())
        .collect();
    let orig_recipient_ids: Vec<String> = recipients.iter().map(|u| u.unit_id.clone()).collect();

    let mut old_matched = vec![false; donors.len()];
    let mut new_matched = vec![false; recipients.len()];
    let mut cross_retired: Vec<KnowledgeUnit> = Vec::new();
    let mut cross_transitions: Vec<UnitTransition> = Vec::new();

    // Stage 1: Cross-URL globally unique `(kind, content_hash)` exact migration.
    let mut exact_pairs: Vec<(usize, usize)> = Vec::new();
    {
        let mut old_hash: BTreeMap<(UnitKind, &str), Option<UniqueSlot>> = BTreeMap::new();
        for (i, u) in donors.iter().enumerate() {
            let slot = old_hash
                .entry((u.kind, u.content_hash.as_str()))
                .or_insert(None);
            UniqueSlot::record(slot, i);
        }
        let mut new_hash: BTreeMap<(UnitKind, &str), Option<UniqueSlot>> = BTreeMap::new();
        for (j, u) in recipients.iter().enumerate() {
            let slot = new_hash
                .entry((u.kind, u.content_hash.as_str()))
                .or_insert(None);
            UniqueSlot::record(slot, j);
        }
        for (key, n_slot) in &new_hash {
            if let (Some(UniqueSlot::One(j)), Some(Some(UniqueSlot::One(i)))) =
                (n_slot, old_hash.get(key))
                && donors[*i].location.resource_key != recipients[*j].location.resource_key
                && !has_entity_conflict(&donors[*i], &recipients[*j])
            {
                exact_pairs.push((*i, *j));
            }
        }
    }

    for (i, j) in exact_pairs {
        old_matched[i] = true;
        new_matched[j] = true;
        stats.migrated_exact += 1;

        let old_u = &donors[i];
        let new_u = &mut recipients[j];
        let note = format!("cross_url_migrated_from:{}", old_u.location.resource_key);
        new_u.unit_id = old_u.unit_id.clone();
        new_u.revision_id = KnowledgeUnit::compute_revision_id(
            &new_u.unit_id,
            &new_u.content_hash,
            &new_u.claim_ids,
            new_u.temporal.as_ref(),
        );
        new_u.lineage = UnitLineage {
            relation: UnitLineageKind::Relocated,
            parent_unit_ids: vec![old_u.unit_id.clone()],
            prev_revision_id: Some(old_u.revision_id.clone()),
            confidence: 1.0,
            ambiguous: false,
            candidates: Vec::new(),
            notes: Some(note.clone()),
        };
        cross_transitions.push(UnitTransition {
            unit_id: new_u.unit_id.clone(),
            change_kind: UnitChangeKind::RelocatedOnly,
            prev_revision_id: Some(old_u.revision_id.clone()),
            curr_revision_id: Some(new_u.revision_id.clone()),
            resource_key: new_u.location.resource_key.clone(),
            doc_id: Some(new_u.location.doc_id.clone()),
            parent_unit_ids: vec![old_u.unit_id.clone()],
            child_unit_ids: Vec::new(),
            reason: Some(note),
        });
    }

    // Stage 2: Cross-URL Anchor/SimHash/Sliding-Window Bounded UOT for rewrites, splits, merges, ambiguity.
    let rem_old: Vec<usize> = (0..donors.len()).filter(|&i| !old_matched[i]).collect();
    let rem_new: Vec<usize> = (0..recipients.len()).filter(|&j| !new_matched[j]).collect();
    if !rem_old.is_empty() && !rem_new.is_empty() && mode != UnitMatchMode::ExactAnchorOnly {
        let old_feats: Vec<LexicalFeatures> = rem_old
            .iter()
            .map(|&i| analyze_text(&donors[i].text))
            .collect();
        let new_feats: Vec<LexicalFeatures> = rem_new
            .iter()
            .map(|&j| analyze_text(&recipients[j].text))
            .collect();
        let pre_tr_len = cross_transitions.len();

        reconcile_long_range_overflow(
            &donors,
            &mut recipients,
            &rem_old,
            &rem_new,
            &old_feats,
            &new_feats,
            now_ms,
            &mut old_matched,
            &mut new_matched,
            &mut cross_retired,
            &mut cross_transitions,
            true,
        );

        let donor_rk_by_id: BTreeMap<&str, &str> = donors
            .iter()
            .map(|d| (d.unit_id.as_str(), d.location.resource_key.as_str()))
            .collect();

        // Annotate cross-URL provenance notes & accumulate stats on Stage 2 outcomes.
        for &j in &rem_new {
            if !new_matched[j] {
                continue;
            }
            let u = &mut recipients[j];
            let src_rks: Vec<&str> = u
                .lineage
                .parent_unit_ids
                .iter()
                .filter_map(|pid| donor_rk_by_id.get(pid.as_str()).copied())
                .collect();
            let src_join = src_rks.join(",");
            match u.lineage.relation {
                UnitLineageKind::Rewritten => {
                    stats.migrated_rewritten += 1;
                    u.lineage.notes = Some(format!("cross_url_migrated_from:{src_join}"));
                }
                UnitLineageKind::SplitFrom => {
                    u.lineage.notes = Some(format!("cross_url_split_from:{src_join}"));
                }
                UnitLineageKind::MergedFrom => {
                    stats.merged_targets += 1;
                    u.lineage.notes = Some(format!("cross_url_merged_from:{src_join}"));
                }
                UnitLineageKind::Ambiguous => {
                    stats.ambiguous_targets += 1;
                    u.lineage.notes = Some("cross_url_ambiguous_lineage".to_owned());
                }
                _ => {}
            }
        }
        for tr in &mut cross_transitions[pre_tr_len..] {
            match tr.change_kind {
                UnitChangeKind::Split => {
                    stats.split_parents += 1;
                    tr.reason = Some("cross_url_split".to_owned());
                }
                UnitChangeKind::Merged => {
                    tr.reason = Some("cross_url_merged".to_owned());
                }
                UnitChangeKind::ContentModified => {
                    let src_join = tr
                        .parent_unit_ids
                        .iter()
                        .filter_map(|pid| donor_rk_by_id.get(pid.as_str()).copied())
                        .collect::<Vec<_>>()
                        .join(",");
                    tr.reason = Some(format!("cross_url_migrated_from:{src_join}"));
                }
                UnitChangeKind::AmbiguousLineage => {
                    tr.reason =
                        Some("cross_url_ambiguous:competing_candidates_preserved".to_owned());
                }
                _ => {}
            }
        }
    }

    if !old_matched.iter().any(|&m| m) && !new_matched.iter().any(|&m| m) {
        return stats;
    }

    // Ensure no newly minted cross-URL ambiguous unit collides with non-recipient live units in `res_map`.
    let recipient_loc_set: BTreeSet<(&str, usize)> = recipient_locs
        .iter()
        .map(|(rk, idx)| (rk.as_str(), *idx))
        .collect();
    let mut existing_live_ids: BTreeSet<String> = BTreeSet::new();
    for (rk, units) in res_map.iter() {
        for (idx, u) in units.iter().enumerate() {
            if !recipient_loc_set.contains(&(rk.as_str(), idx)) {
                existing_live_ids.insert(u.unit_id.clone());
            }
        }
    }
    for (j, matched) in new_matched.iter().enumerate() {
        if !*matched {
            continue;
        }
        let u = &mut recipients[j];
        if u.lineage.ambiguous && existing_live_ids.contains(&u.unit_id) {
            let old_id = u.unit_id.clone();
            let heading_join = u.location.heading_path.join("/");
            let parents_salt = u.lineage.parent_unit_ids.join(",");
            let mut attempt = 1usize;
            loop {
                let anchor = format!("{heading_join}|cross_ambiguous:{parents_salt}#{attempt}");
                let cand = KnowledgeUnit::mint_unit_id(
                    &u.location.resource_key,
                    u.kind,
                    &anchor,
                    &u.content_hash,
                    u.location.byte_start,
                );
                if !existing_live_ids.contains(&cand) && !donors.iter().any(|d| d.unit_id == cand) {
                    u.unit_id = cand;
                    u.revision_id = KnowledgeUnit::compute_revision_id(
                        &u.unit_id,
                        &u.content_hash,
                        &u.claim_ids,
                        u.temporal.as_ref(),
                    );
                    for tr in &mut cross_transitions {
                        if tr.unit_id == old_id
                            && tr.change_kind == UnitChangeKind::AmbiguousLineage
                        {
                            tr.unit_id = u.unit_id.clone();
                            tr.curr_revision_id = Some(u.revision_id.clone());
                        }
                    }
                    break;
                }
                attempt += 1;
            }
        }
        existing_live_ids.insert(u.unit_id.clone());
    }

    // Write back matched recipients into `res_map`.
    let mut replaced_orig_new_ids: BTreeSet<String> = BTreeSet::new();
    for (j, (rk, idx)) in recipient_locs.iter().enumerate() {
        if new_matched[j] {
            replaced_orig_new_ids.insert(orig_recipient_ids[j].clone());
            if let Some(units) = res_map.get_mut(rk) {
                units[*idx] = recipients[j].clone();
            }
        }
    }

    // Update `retired`: superseded split/merge parents replace withdrawn entries;
    // 1-to-1 migrated units (whose `unit_id` is now live at the new URL) are removed from `retired`.
    let superseded_by_id: BTreeMap<String, KnowledgeUnit> = cross_retired
        .into_iter()
        .map(|u| (u.unit_id.clone(), u))
        .collect();
    let mut consumed_donor_ids: BTreeSet<String> = BTreeSet::new();
    let mut drop_retired_slots: BTreeSet<usize> = BTreeSet::new();

    for (i, &ret_slot) in donor_indices.iter().enumerate() {
        if !old_matched[i] {
            continue;
        }
        let uid = donors[i].unit_id.clone();
        consumed_donor_ids.insert(uid.clone());
        if let Some(sup) = superseded_by_id.get(&uid) {
            retired[ret_slot] = sup.clone();
        } else {
            drop_retired_slots.insert(ret_slot);
        }
    }
    if !drop_retired_slots.is_empty() {
        let mut idx = 0usize;
        retired.retain(|_| {
            let keep = !drop_retired_slots.contains(&idx);
            idx += 1;
            keep
        });
    }

    // Replace superseded `ConfirmedWithdrawn` / `Appeared` transitions with cross-URL transitions.
    transitions.retain(|t| {
        if t.change_kind == UnitChangeKind::ConfirmedWithdrawn
            && consumed_donor_ids.contains(&t.unit_id)
        {
            return false;
        }
        if t.change_kind == UnitChangeKind::Appeared && replaced_orig_new_ids.contains(&t.unit_id) {
            return false;
        }
        true
    });
    transitions.extend(cross_transitions);

    stats
}
