// file-length-ok: 单一职责：上下文包的子模/DPP/MMR 选择器及其精确 token 记账
//! Optimization selectors (`SubmodularClosure`, `BoundedDpp`, `MmrGreedy`, `TopKGreedy`) for
//! [`ContextPack`] compilation with exact union-marginal token accounting over shared closure items.

use std::collections::BTreeMap;

use pagesift_graph::context::ContextSearchHit;

use crate::context::dpp::{DppCandidate, select_bounded_dpp_with_costs};
use crate::context::temporal_eval::canonical_origin_root;
use crate::context::tokenize_unified::{LexicalFeatures, QueryAnalysis, lexical_jaccard};

// [推导] 次模目标中独立源根边际覆盖凹奖励系数 alpha = 0.35（同源重复仅在 ln(1 + sum) 内缓增）
const INDEP_ROOT_REWARD_WEIGHT: f64 = 0.35;
// [策略] MMR 相关性与多样性折衷系数 lambda = 0.70（Carbonell & Goldstein 1998 常用基线）
const MMR_LAMBDA: f64 = 0.70;

pub(super) struct CandidateItem {
    pub hit_idx: usize,
    pub header_suffix: String,
    pub rendered_body: String,
    pub cost_tokens: usize,
    pub base_quality: f64,
    pub support_weight: f64,
    pub indep_root_id: Option<usize>,
    pub table_header_injected: bool,
    pub feats: LexicalFeatures,
}

/// Super-unit closure bundle grouping complementary items (e.g. claim + opposing conflict counterpart,
/// or child unit + shared table/section header). Multiple bundles may share common anchor items;
/// `primary_item` points to the substantive payload member (never the prepended shared header),
/// and marginal cost only charges items not yet in `selected_items`!
pub(super) struct ClosureBundle {
    pub members: Vec<usize>,
    pub primary_item: usize,
    pub must_keep: bool,
    pub paired_conflict: bool,
}

#[inline]
pub(super) fn marginal_bundle_cost(
    b: &ClosureBundle,
    items: &[CandidateItem],
    selected_items: &[bool],
) -> usize {
    let mut cost = 0usize;
    for &mi in &b.members {
        if !selected_items[mi] {
            cost = cost.saturating_add(items[mi].cost_tokens);
        }
    }
    cost
}

#[allow(unsafe_code)]
mod fast_index {
    use super::{
        CandidateItem, ClosureBundle, ContextSearchHit, INDEP_ROOT_REWARD_WEIGHT,
        canonical_origin_root, lexical_jaccard,
    };

    #[derive(Clone, Copy)]
    pub(super) struct BundleIdx(usize);

    impl BundleIdx {
        #[inline(always)]
        pub(super) fn raw(self) -> usize {
            self.0
        }
    }

    pub(super) struct SelectedItems {
        flags: Vec<bool>,
    }

    pub(super) struct ChosenMask {
        flags: Vec<bool>,
    }

    pub(super) struct FacetWorkspace {
        facet_cov: Vec<f64>,
        root_mass: Vec<f64>,
        scratch_cov: Vec<f64>,
        scratch_roots: Vec<f64>,
    }

    pub(super) struct ValidatedBundles<'a> {
        bundles: &'a [ClosureBundle],
        items: &'a [CandidateItem],
        hits: Option<&'a [ContextSearchHit]>,
    }

    impl<'a> ValidatedBundles<'a> {
        pub(super) fn new(
            bundles: &'a [ClosureBundle],
            items: &'a [CandidateItem],
            hits: Option<&'a [ContextSearchHit]>,
        ) -> Self {
            for b in bundles {
                assert!(
                    b.primary_item < items.len(),
                    "ClosureBundle.primary_item out of bounds"
                );
                for &mi in &b.members {
                    assert!(mi < items.len(), "ClosureBundle.members item out of bounds");
                }
            }
            if let Some(h) = hits {
                for it in items {
                    assert!(it.hit_idx < h.len(), "CandidateItem.hit_idx out of bounds");
                }
            }
            Self {
                bundles,
                items,
                hits,
            }
        }

        #[inline]
        pub(super) fn new_selected(&self) -> SelectedItems {
            SelectedItems {
                flags: vec![false; self.items.len()],
            }
        }

        #[inline]
        pub(super) fn new_chosen(&self) -> ChosenMask {
            ChosenMask {
                flags: vec![false; self.bundles.len()],
            }
        }

        #[inline]
        pub(super) fn bundle_indices(&self) -> impl Iterator<Item = BundleIdx> {
            (0..self.bundles.len()).map(BundleIdx)
        }

        #[inline]
        pub(super) fn bundle(&self, bi: BundleIdx) -> &'a ClosureBundle {
            debug_assert!(bi.0 < self.bundles.len());
            // SAFETY: `BundleIdx` is constructed exclusively from `0..self.bundles.len()`.
            unsafe { self.bundles.get_unchecked(bi.0) }
        }

        #[inline]
        pub(super) fn is_chosen(&self, chosen: &ChosenMask, bi: BundleIdx) -> bool {
            assert_eq!(chosen.flags.len(), self.bundles.len());
            debug_assert!(bi.0 < chosen.flags.len());
            // SAFETY: `chosen.flags.len() == self.bundles.len()` and `bi.0 < self.bundles.len()`.
            unsafe { *chosen.flags.get_unchecked(bi.0) }
        }

        #[inline]
        pub(super) fn mark_chosen(&self, chosen: &mut ChosenMask, bi: BundleIdx) {
            assert_eq!(chosen.flags.len(), self.bundles.len());
            debug_assert!(bi.0 < chosen.flags.len());
            // SAFETY: `chosen.flags.len() == self.bundles.len()` and `bi.0 < self.bundles.len()`.
            unsafe {
                *chosen.flags.get_unchecked_mut(bi.0) = true;
            }
        }

        #[inline]
        pub(super) fn marginal_cost(&self, bi: BundleIdx, selected: &SelectedItems) -> usize {
            assert_eq!(selected.flags.len(), self.items.len());
            let b = self.bundle(bi);
            let mut cost = 0usize;
            for &mi in &b.members {
                debug_assert!(mi < self.items.len());
                // SAFETY: `ValidatedBundles::new` verified `mi < self.items.len() == selected.flags.len()`.
                let sel = unsafe { *selected.flags.get_unchecked(mi) };
                if !sel {
                    // SAFETY: `mi < self.items.len()`.
                    let c = unsafe { self.items.get_unchecked(mi).cost_tokens };
                    cost = cost.saturating_add(c);
                }
            }
            cost
        }

        #[inline]
        pub(super) fn mark_selected(&self, bi: BundleIdx, selected: &mut SelectedItems) {
            assert_eq!(selected.flags.len(), self.items.len());
            let b = self.bundle(bi);
            for &mi in &b.members {
                debug_assert!(mi < self.items.len());
                // SAFETY: `ValidatedBundles::new` verified `mi < self.items.len() == selected.flags.len()`.
                unsafe {
                    *selected.flags.get_unchecked_mut(mi) = true;
                }
            }
        }

        #[inline]
        pub(super) fn primary_item(&self, bi: BundleIdx) -> &'a CandidateItem {
            let p = self.bundle(bi).primary_item;
            debug_assert!(p < self.items.len());
            // SAFETY: `ValidatedBundles::new` verified `b.primary_item < self.items.len()`.
            unsafe { self.items.get_unchecked(p) }
        }

        #[inline]
        pub(super) fn primary_hit(&self, bi: BundleIdx) -> &'a ContextSearchHit {
            let hits = self.hits.expect("hits required for primary_hit");
            let hit_idx = self.primary_item(bi).hit_idx;
            debug_assert!(hit_idx < hits.len());
            // SAFETY: `ValidatedBundles::new` verified `it.hit_idx < hits.len()` for all items.
            unsafe { hits.get_unchecked(hit_idx) }
        }

        #[inline]
        pub(super) fn mean_quality(&self, bi: BundleIdx) -> f64 {
            let b = self.bundle(bi);
            let mut sum = 0.0f64;
            for &mi in &b.members {
                debug_assert!(mi < self.items.len());
                // SAFETY: `ValidatedBundles::new` verified `mi < self.items.len()`.
                sum += unsafe { self.items.get_unchecked(mi).base_quality };
            }
            sum / (b.members.len().max(1) as f64)
        }

        #[inline]
        pub(super) fn bundle_similarity(&self, a: BundleIdx, b: BundleIdx) -> f64 {
            let hits = self.hits.expect("hits required for bundle_similarity");
            let ba = self.bundle(a);
            let bb = self.bundle(b);
            if !ba.paired_conflict && !bb.paired_conflict {
                return self.item_similarity(ba.primary_item, bb.primary_item, hits);
            }
            let mut max_s = 0.0f64;
            for &ma in &ba.members {
                for &mb in &bb.members {
                    if ma == mb {
                        continue;
                    }
                    max_s = max_s.max(self.item_similarity(ma, mb, hits));
                }
            }
            max_s
        }

        #[inline]
        fn item_similarity(&self, ma: usize, mb: usize, hits: &[ContextSearchHit]) -> f64 {
            debug_assert!(ma < self.items.len() && mb < self.items.len());
            // SAFETY: `ValidatedBundles::new` verified all `members` and `primary_item` are `< self.items.len()`.
            let (ia, ib) = unsafe { (self.items.get_unchecked(ma), self.items.get_unchecked(mb)) };
            let lex = f64::from(lexical_jaccard(&ia.feats.term_freqs, &ib.feats.term_freqs));
            debug_assert!(ia.hit_idx < hits.len() && ib.hit_idx < hits.len());
            // SAFETY: `ValidatedBundles::new` verified `it.hit_idx < hits.len()`.
            let (ua, ub) = unsafe {
                (
                    &hits.get_unchecked(ia.hit_idx).unit,
                    &hits.get_unchecked(ib.hit_idx).unit,
                )
            };
            let same_root = (!ua.origin_root.is_empty()
                && canonical_origin_root(&ua.origin_root)
                    == canonical_origin_root(&ub.origin_root))
                || (!ua.origin_independent && !ub.origin_independent);
            if same_root {
                // [策略] 同源转载镜像附加 0.35 相似度惩罚
                (lex + 0.35).min(1.0)
            } else {
                lex
            }
        }
    }

    pub(super) struct ValidatedSubmodular<'a> {
        vb: ValidatedBundles<'a>,
        num_facets: usize,
        item_matches: &'a [bool],
        num_indep_roots: usize,
    }

    impl<'a> ValidatedSubmodular<'a> {
        pub(super) fn new(
            bundles: &'a [ClosureBundle],
            items: &'a [CandidateItem],
            num_facets: usize,
            item_matches: &'a [bool],
            num_indep_roots: usize,
        ) -> Self {
            let vb = ValidatedBundles::new(bundles, items, None);
            assert!(num_facets >= 1, "num_facets must be >= 1");
            assert_eq!(
                Some(item_matches.len()),
                items.len().checked_mul(num_facets),
                "item_matches length mismatch"
            );
            for it in items {
                if let Some(rid) = it.indep_root_id {
                    assert!(
                        rid < num_indep_roots,
                        "CandidateItem.indep_root_id out of bounds"
                    );
                }
            }
            Self {
                vb,
                num_facets,
                item_matches,
                num_indep_roots,
            }
        }

        #[inline]
        pub(super) fn bundles(&self) -> &ValidatedBundles<'a> {
            &self.vb
        }

        #[inline]
        pub(super) fn new_workspace(&self) -> FacetWorkspace {
            FacetWorkspace {
                facet_cov: vec![0.0f64; self.num_facets],
                root_mass: vec![0.0f64; self.num_indep_roots],
                scratch_cov: vec![0.0f64; self.num_facets],
                scratch_roots: vec![0.0f64; self.num_indep_roots],
            }
        }

        fn check_state(&self, selected: &SelectedItems, ws: &FacetWorkspace) {
            assert_eq!(selected.flags.len(), self.vb.items.len());
            assert_eq!(ws.facet_cov.len(), self.num_facets);
            assert_eq!(ws.scratch_cov.len(), self.num_facets);
            assert_eq!(ws.root_mass.len(), self.num_indep_roots);
            assert_eq!(ws.scratch_roots.len(), self.num_indep_roots);
        }

        #[inline]
        pub(super) fn marginal_gain(
            &self,
            bi: BundleIdx,
            selected: &SelectedItems,
            ws: &mut FacetWorkspace,
        ) -> f64 {
            self.check_state(selected, ws);
            let b = self.vb.bundle(bi);
            if b.members.len() == 1 {
                let mi = b.members[0];
                debug_assert!(mi < self.vb.items.len());
                // SAFETY: `mi < items.len() == selected.flags.len()` verified at construction and `check_state`.
                if unsafe { *selected.flags.get_unchecked(mi) } {
                    return 0.0;
                }
                // SAFETY: `mi < items.len()`.
                let it = unsafe { self.vb.items.get_unchecked(mi) };
                let q = it.base_quality;
                let row_start = mi * self.num_facets;
                let mut cov_delta = 0.0f64;
                for fi in 0..self.num_facets {
                    // SAFETY: `row_start + fi < items.len() * num_facets == item_matches.len()` and `fi < facet_cov.len()`.
                    let matched = unsafe { *self.item_matches.get_unchecked(row_start + fi) };
                    let cur_cov = unsafe { *ws.facet_cov.get_unchecked(fi) };
                    if matched && q > cur_cov {
                        cov_delta += q - cur_cov;
                    }
                }
                let root_delta = match it.indep_root_id {
                    Some(rid) => {
                        debug_assert!(rid < ws.root_mass.len());
                        // SAFETY: `rid < num_indep_roots == ws.root_mass.len()`.
                        let old_m = unsafe { *ws.root_mass.get_unchecked(rid) };
                        let new_m = old_m + it.support_weight * q;
                        new_m.ln_1p() - old_m.ln_1p()
                    }
                    None => 0.0,
                };
                return cov_delta + INDEP_ROOT_REWARD_WEIGHT * root_delta;
            }

            ws.scratch_cov.copy_from_slice(&ws.facet_cov);
            ws.scratch_roots.copy_from_slice(&ws.root_mass);
            for &mi in &b.members {
                debug_assert!(mi < self.vb.items.len());
                // SAFETY: `mi < items.len() == selected.flags.len()`.
                if unsafe { *selected.flags.get_unchecked(mi) } {
                    continue;
                }
                // SAFETY: `mi < items.len()`.
                let it = unsafe { self.vb.items.get_unchecked(mi) };
                let q = it.base_quality;
                let row_start = mi * self.num_facets;
                for fi in 0..self.num_facets {
                    // SAFETY: `row_start + fi < item_matches.len()` and `fi < scratch_cov.len()`.
                    let matched = unsafe { *self.item_matches.get_unchecked(row_start + fi) };
                    if matched {
                        let slot = unsafe { ws.scratch_cov.get_unchecked_mut(fi) };
                        if q > *slot {
                            *slot = q;
                        }
                    }
                }
                if let Some(rid) = it.indep_root_id {
                    debug_assert!(rid < ws.scratch_roots.len());
                    // SAFETY: `rid < num_indep_roots == ws.scratch_roots.len()`.
                    unsafe {
                        *ws.scratch_roots.get_unchecked_mut(rid) += it.support_weight * q;
                    }
                }
            }
            let mut cov_delta = 0.0f64;
            for fi in 0..self.num_facets {
                // SAFETY: `fi < self.num_facets == scratch_cov.len() == facet_cov.len()`.
                unsafe {
                    cov_delta +=
                        *ws.scratch_cov.get_unchecked(fi) - *ws.facet_cov.get_unchecked(fi);
                }
            }
            let mut root_delta = 0.0f64;
            for rid in 0..self.num_indep_roots {
                // SAFETY: `rid < self.num_indep_roots == scratch_roots.len() == root_mass.len()`.
                let (s_r, m_r) = unsafe {
                    (
                        *ws.scratch_roots.get_unchecked(rid),
                        *ws.root_mass.get_unchecked(rid),
                    )
                };
                if s_r > m_r {
                    root_delta += s_r.ln_1p() - m_r.ln_1p();
                }
            }
            cov_delta + INDEP_ROOT_REWARD_WEIGHT * root_delta
        }

        #[inline]
        pub(super) fn apply_state(
            &self,
            bi: BundleIdx,
            selected: &mut SelectedItems,
            ws: &mut FacetWorkspace,
        ) {
            self.check_state(selected, ws);
            let b = self.vb.bundle(bi);
            for &mi in &b.members {
                debug_assert!(mi < self.vb.items.len());
                // SAFETY: `mi < items.len() == selected.flags.len()`.
                let flag = unsafe { selected.flags.get_unchecked_mut(mi) };
                if *flag {
                    continue;
                }
                *flag = true;
                // SAFETY: `mi < items.len()`.
                let it = unsafe { self.vb.items.get_unchecked(mi) };
                let q = it.base_quality;
                let row_start = mi * self.num_facets;
                for fi in 0..self.num_facets {
                    // SAFETY: `row_start + fi < item_matches.len()` and `fi < facet_cov.len()`.
                    let matched = unsafe { *self.item_matches.get_unchecked(row_start + fi) };
                    if matched {
                        let slot = unsafe { ws.facet_cov.get_unchecked_mut(fi) };
                        if q > *slot {
                            *slot = q;
                        }
                    }
                }
                if let Some(rid) = it.indep_root_id {
                    debug_assert!(rid < ws.root_mass.len());
                    // SAFETY: `rid < num_indep_roots == ws.root_mass.len()`.
                    unsafe {
                        *ws.root_mass.get_unchecked_mut(rid) += it.support_weight * q;
                    }
                }
            }
        }
    }
}

pub(super) fn assign_independent_root_ids(
    hits: &[ContextSearchHit],
) -> (Vec<Option<usize>>, usize) {
    let mut root_to_id: BTreeMap<String, usize> = BTreeMap::new();
    let mut out = Vec::with_capacity(hits.len());
    for h in hits {
        if h.unit.origin_independent && !h.unit.origin_root.trim().is_empty() {
            let canon = canonical_origin_root(&h.unit.origin_root);
            let next_id = root_to_id.len();
            let id = *root_to_id.entry(canon).or_insert(next_id);
            out.push(Some(id));
        } else {
            out.push(None);
        }
    }
    let count = root_to_id.len();
    (out, count)
}

pub(super) fn select_topk_bundles(
    bundles: &[ClosureBundle],
    items: &[CandidateItem],
    budget: usize,
) -> Vec<(usize, f32)> {
    let vb = fast_index::ValidatedBundles::new(bundles, items, None);
    let mut selected_items = vb.new_selected();
    let mut spent = 0usize;
    let mut out = Vec::new();

    // Pass 1: lock in affordable `must_keep` closures first
    for bi in vb.bundle_indices() {
        if !vb.bundle(bi).must_keep {
            continue;
        }
        let m_cost = vb.marginal_cost(bi, &selected_items);
        if m_cost > 0 && spent + m_cost <= budget {
            spent += m_cost;
            vb.mark_selected(bi, &mut selected_items);
            out.push((bi.raw(), 1.0));
        }
    }

    // Pass 2: rank-order greedy fill on remaining items
    for bi in vb.bundle_indices() {
        if vb.bundle(bi).must_keep {
            continue;
        }
        let m_cost = vb.marginal_cost(bi, &selected_items);
        if m_cost > 0 && spent + m_cost <= budget {
            spent += m_cost;
            vb.mark_selected(bi, &mut selected_items);
            out.push((bi.raw(), 1.0 / ((out.len() + 1) as f32)));
        }
    }
    out
}

pub(super) fn select_mmr_bundles(
    bundles: &[ClosureBundle],
    items: &[CandidateItem],
    hits: &[ContextSearchHit],
    budget: usize,
) -> Vec<(usize, f32)> {
    let vb = fast_index::ValidatedBundles::new(bundles, items, Some(hits));
    let mut chosen = vb.new_chosen();
    let mut selected_items = vb.new_selected();
    let mut selected: Vec<(fast_index::BundleIdx, f32)> = Vec::new();
    let mut spent = 0usize;

    loop {
        let mut best: Option<(fast_index::BundleIdx, f64, usize)> = None;
        for bi in vb.bundle_indices() {
            if vb.is_chosen(&chosen, bi) {
                continue;
            }
            let m_cost = vb.marginal_cost(bi, &selected_items);
            if m_cost == 0 || spent + m_cost > budget {
                continue;
            }
            let rel = vb.mean_quality(bi);
            let max_sim = selected
                .iter()
                .map(|&(prev_bi, _)| vb.bundle_similarity(bi, prev_bi))
                .fold(0.0f64, f64::max);
            let mmr = MMR_LAMBDA * rel - (1.0 - MMR_LAMBDA) * max_sim;
            let score = if vb.bundle(bi).must_keep {
                mmr + 1.0
            } else {
                mmr
            };
            if best.is_none_or(|(_, bs, _)| score > bs) {
                best = Some((bi, score, m_cost));
            }
        }
        let Some((win_bi, win_score, win_cost)) = best else {
            break;
        };
        vb.mark_chosen(&mut chosen, win_bi);
        spent += win_cost;
        vb.mark_selected(win_bi, &mut selected_items);
        selected.push((win_bi, win_score as f32));
    }
    selected
        .into_iter()
        .map(|(bi, score)| (bi.raw(), score))
        .collect()
}

pub(super) fn select_dpp_bundles(
    bundles: &[ClosureBundle],
    items: &[CandidateItem],
    hits: &[ContextSearchHit],
    budget: usize,
) -> Vec<(usize, f32)> {
    let vb = fast_index::ValidatedBundles::new(bundles, items, Some(hits));
    let mut selected_items = vb.new_selected();
    let mut chosen_must = Vec::new();
    let mut rem_indices = Vec::new();
    let mut spent = 0usize;

    for bi in vb.bundle_indices() {
        if vb.bundle(bi).must_keep {
            let m_cost = vb.marginal_cost(bi, &selected_items);
            if m_cost > 0 && spent + m_cost <= budget {
                spent += m_cost;
                vb.mark_selected(bi, &mut selected_items);
                chosen_must.push((bi.raw(), 1.0f32));
            }
        } else {
            rem_indices.push(bi);
        }
    }

    let rem_budget = budget.saturating_sub(spent);
    let mut active_rem: Vec<fast_index::BundleIdx> = Vec::with_capacity(rem_indices.len());
    let mut dpp_cands: Vec<DppCandidate<'_>> = Vec::with_capacity(rem_indices.len());

    for &bi in &rem_indices {
        let m_cost = vb.marginal_cost(bi, &selected_items);
        if m_cost == 0 {
            continue;
        }
        // Use `primary_item` (the substantive payload unit, NOT a prepended shared header `members[0]`)
        // so sibling data rows sharing the same header keep distinct sketches and are never killed as collinear!
        let primary = vb.primary_item(bi);
        let hit = vb.primary_hit(bi);
        active_rem.push(bi);
        dpp_cands.push(DppCandidate {
            quality: primary.base_quality,
            cost_tokens: m_cost,
            sketch: &primary.feats.sketch,
            origin_root: &hit.unit.origin_root,
        });
    }

    let mut dpp_selected_items = selected_items;
    let chosen_local = select_bounded_dpp_with_costs(
        &dpp_cands,
        rem_budget,
        &mut dpp_selected_items,
        |sel_items, local_i| vb.marginal_cost(active_rem[local_i], sel_items),
        |sel_items, accepted_local_i| {
            vb.mark_selected(active_rem[accepted_local_i], sel_items);
        },
    );

    for local_idx in chosen_local {
        let bi = active_rem[local_idx];
        let q = dpp_cands[local_idx].quality as f32;
        chosen_must.push((bi.raw(), q));
    }
    chosen_must
}

pub(super) fn select_submodular_closure(
    bundles: &[ClosureBundle],
    items: &[CandidateItem],
    hits: &[ContextSearchHit],
    q_analysis: &QueryAnalysis,
    num_indep_roots: usize,
    budget: usize,
) -> Vec<(usize, f32)> {
    // Precompute flat item-by-facet match table once (eliminating all inner-loop string/map allocations!)
    let (num_facets, item_matches) = precompute_facet_matrix(items, hits, q_analysis);

    // Twin-greedy submodular knapsack (Leskovec et al. 2007 / Lin & Bilmes 2011):
    // compares cost-normalized marginal gain vs pure marginal gain and picks higher total F(S)!
    let sol_ratio = greedy_submodular_pass(
        bundles,
        items,
        num_facets,
        &item_matches,
        num_indep_roots,
        budget,
        true,
    );
    let sol_unit = greedy_submodular_pass(
        bundles,
        items,
        num_facets,
        &item_matches,
        num_indep_roots,
        budget,
        false,
    );
    if sol_ratio.1 >= sol_unit.1 {
        sol_ratio.0
    } else {
        sol_unit.0
    }
}

fn precompute_facet_matrix(
    items: &[CandidateItem],
    hits: &[ContextSearchHit],
    q_analysis: &QueryAnalysis,
) -> (usize, Vec<bool>) {
    let q_concepts = &q_analysis.lexical_concepts;
    let distinct_syms: Vec<&String> = q_analysis
        .features
        .exact_symbols
        .iter()
        .filter(|sym| {
            !q_concepts
                .iter()
                .any(|(stem, alt)| stem == sym.as_str() || alt.as_deref() == Some(sym.as_str()))
        })
        .collect();

    let raw_facets = q_concepts.len() + distinct_syms.len();
    if raw_facets == 0 {
        return (1, vec![true; items.len()]);
    }

    let mut flat = vec![false; items.len() * raw_facets];
    for (ii, it) in items.iter().enumerate() {
        let hit = &hits[it.hit_idx];
        let row = &mut flat[ii * raw_facets..(ii + 1) * raw_facets];
        for (ci, (stem, alt)) in q_concepts.iter().enumerate() {
            let matched = it.feats.term_freqs.contains_key(stem)
                || alt
                    .as_deref()
                    .is_some_and(|a| it.feats.term_freqs.contains_key(a))
                || hit.matched_terms.iter().any(|t| t == stem);
            row[ci] = matched;
        }
        for (si, sym) in distinct_syms.iter().enumerate() {
            row[q_concepts.len() + si] = it.feats.exact_symbols.contains(*sym);
        }
    }
    (raw_facets, flat)
}

fn greedy_submodular_pass(
    bundles: &[ClosureBundle],
    items: &[CandidateItem],
    num_facets: usize,
    item_matches: &[bool],
    num_indep_roots: usize,
    budget: usize,
    divide_by_cost: bool,
) -> (Vec<(usize, f32)>, f64) {
    let vs = fast_index::ValidatedSubmodular::new(
        bundles,
        items,
        num_facets,
        item_matches,
        num_indep_roots,
    );
    let vb = vs.bundles();
    let mut chosen = vb.new_chosen();
    let mut selected_items = vb.new_selected();
    let mut ws = vs.new_workspace();
    let mut out = Vec::new();
    let mut spent = 0usize;
    let mut cur_obj = 0.0f64;

    // 1. Always lock in affordable `must_keep` closure bundles first
    for bi in vb.bundle_indices() {
        if !vb.bundle(bi).must_keep {
            continue;
        }
        let m_cost = vb.marginal_cost(bi, &selected_items);
        if m_cost > 0 && spent + m_cost <= budget {
            let gain = vs.marginal_gain(bi, &selected_items, &mut ws);
            vs.apply_state(bi, &mut selected_items, &mut ws);
            vb.mark_chosen(&mut chosen, bi);
            spent += m_cost;
            cur_obj += gain;
            // [策略] 最小正增益显示下界 0.01
            out.push((bi.raw(), gain.max(0.01) as f32));
        }
    }

    // 2. Zero-allocation greedy monotone submodular maximization on remaining budget
    loop {
        let mut best: Option<(fast_index::BundleIdx, f64, f64, usize)> = None;
        for bi in vb.bundle_indices() {
            if vb.is_chosen(&chosen, bi) {
                continue;
            }
            let m_cost = vb.marginal_cost(bi, &selected_items);
            if m_cost == 0 || spent + m_cost > budget {
                continue;
            }
            let gain = vs.marginal_gain(bi, &selected_items, &mut ws);
            // [推导] 边际效用增益 <= 1e-6（完全冗余的转载副本）停止塞入，节约下游模型 Token 成本
            if gain <= 1e-6 {
                continue;
            }
            let key = if divide_by_cost {
                // [推导] Lin & Bilmes 2011 ACL 块长缩放指数 r=0.65
                gain / (m_cost as f64).powf(0.65)
            } else {
                gain
            };
            if best.is_none_or(|(_, bk, _, _)| key > bk) {
                best = Some((bi, key, gain, m_cost));
            }
        }
        let Some((win_bi, _, win_gain, win_cost)) = best else {
            break;
        };
        vs.apply_state(win_bi, &mut selected_items, &mut ws);
        vb.mark_chosen(&mut chosen, win_bi);
        spent += win_cost;
        cur_obj += win_gain;
        out.push((win_bi.raw(), win_gain as f32));
    }

    (out, cur_obj)
}

#[cfg(test)]
mod m1_3a_tests {
    use super::*;
    use crate::context::tokenize_unified::analyze_text;
    use pagesift_graph::SourceKind;
    use pagesift_graph::context::{
        KnowledgeUnit, SearchDimensionScores, UnitKind, UnitLineage, UnitLocation, UnitStatus,
        ValidityStatus,
    };

    fn dummy_hit(idx: usize, root: &str, indep: bool, text: &str) -> ContextSearchHit {
        let url = format!("https://ex{idx}.test/p");
        let unit = KnowledgeUnit {
            unit_id: format!("unt_{idx:016x}"),
            revision_id: format!("urev_{idx:016x}"),
            content_hash: format!("uch_{idx:016x}"),
            kind: UnitKind::Paragraph,
            text: text.to_owned(),
            tokens: 10,
            subject_key: None,
            entity_anchors: vec![],
            has_negation_or_qualifier: false,
            has_units_or_currency: false,
            location: UnitLocation {
                doc_id: format!("d{idx}"),
                resource_key: url.clone(),
                source_url: url,
                source_kind: SourceKind::Html,
                block_ids: vec![],
                byte_start: 0,
                byte_end: text.len(),
                page_number: None,
                heading_path: vec![],
                code_language: None,
                table_meta: None,
            },
            lineage: UnitLineage::created(),
            status: UnitStatus::Active,
            temporal: None,
            origin_root: root.to_owned(),
            origin_independent: indep,
            claim_ids: vec![],
            evidence_spans: vec![],
            observed_at_ms: 1_000,
        };
        ContextSearchHit {
            unit,
            rank_score: 1.0,
            dimensions: SearchDimensionScores::default(),
            validity_status: ValidityStatus::ValidAtTarget,
            matched_terms: vec!["alpha".into()],
            matched_strategies: vec![],
            conflict_counterpart: false,
        }
    }

    fn make_item(
        hit_idx: usize,
        cost: usize,
        q: f64,
        root_id: Option<usize>,
        text: &str,
    ) -> CandidateItem {
        CandidateItem {
            hit_idx,
            header_suffix: String::new(),
            rendered_body: text.to_owned(),
            cost_tokens: cost,
            base_quality: q,
            support_weight: 1.0,
            indep_root_id: root_id,
            table_header_injected: false,
            feats: analyze_text(text),
        }
    }

    #[test]
    fn pack_select_empty_shared_header_conflict_and_concurrent_reads() {
        // Empty bundles / empty items
        assert!(select_topk_bundles(&[], &[], 100).is_empty());
        assert!(select_mmr_bundles(&[], &[], &[], 100).is_empty());
        assert!(select_dpp_bundles(&[], &[], &[], 100).is_empty());

        let hits = vec![
            dummy_hit(0, "https://a.test", true, "Table Header"),
            dummy_hit(1, "https://a.test", true, "Alpha costs $100"),
            dummy_hit(2, "https://b.test", true, "Alpha costs $120"),
            dummy_hit(3, "https://c.test", true, "Beta runtime details"),
        ];
        let items = vec![
            make_item(0, 5, 0.2, Some(0), "Table Header"),
            make_item(1, 10, 0.9, Some(0), "Alpha costs $100"),
            make_item(2, 10, 0.85, Some(1), "Alpha costs $120"),
            make_item(3, 12, 0.7, Some(2), "Beta runtime details"),
        ];
        // Bundle 0: conflict pair sharing header item 0; Bundle 1: singleton; Bundle 2: shared header + item 3
        let bundles = vec![
            ClosureBundle {
                members: vec![0, 1, 2],
                primary_item: 1,
                must_keep: true,
                paired_conflict: true,
            },
            ClosureBundle {
                members: vec![1],
                primary_item: 1,
                must_keep: false,
                paired_conflict: false,
            },
            ClosureBundle {
                members: vec![0, 3],
                primary_item: 3,
                must_keep: false,
                paired_conflict: false,
            },
        ];

        let qa = crate::context::tokenize_unified::analyze_query("Alpha Beta");
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let topk = select_topk_bundles(&bundles, &items, 40);
                    assert_eq!(topk.len(), 2); // bundle 0 (cost 25) + bundle 2 (marginal cost 12, total 37)
                    assert_eq!(topk[0].0, 0);
                    assert_eq!(topk[1].0, 2);

                    let mmr = select_mmr_bundles(&bundles, &items, &hits, 40);
                    assert_eq!(mmr[0].0, 0);

                    let dpp = select_dpp_bundles(&bundles, &items, &hits, 40);
                    assert_eq!(dpp[0].0, 0);

                    let sub = select_submodular_closure(&bundles, &items, &hits, &qa, 3, 40);
                    assert_eq!(sub[0].0, 0);
                });
            }
        });
    }

    #[test]
    #[should_panic(expected = "primary_item out of bounds")]
    fn validated_bundles_rejects_oob_primary_item() {
        let items = [make_item(0, 5, 0.5, None, "alpha")];
        let b = [ClosureBundle {
            members: vec![0],
            primary_item: 1,
            must_keep: false,
            paired_conflict: false,
        }];
        let _ = fast_index::ValidatedBundles::new(&b, &items, None);
    }

    #[test]
    #[should_panic(expected = "members item out of bounds")]
    fn validated_bundles_rejects_oob_member() {
        let items = [make_item(0, 5, 0.5, None, "alpha")];
        let b = [ClosureBundle {
            members: vec![0, 2],
            primary_item: 0,
            must_keep: false,
            paired_conflict: false,
        }];
        let _ = fast_index::ValidatedBundles::new(&b, &items, None);
    }

    #[test]
    #[should_panic(expected = "hit_idx out of bounds")]
    fn validated_bundles_rejects_oob_hit_idx() {
        let hits = [dummy_hit(0, "https://a.test", true, "alpha")];
        let items = [make_item(1, 5, 0.5, None, "alpha")];
        let b = [ClosureBundle {
            members: vec![0],
            primary_item: 0,
            must_keep: false,
            paired_conflict: false,
        }];
        let _ = fast_index::ValidatedBundles::new(&b, &items, Some(&hits));
    }

    #[test]
    #[should_panic(expected = "num_facets must be >= 1")]
    fn validated_submodular_rejects_zero_facets() {
        let items = [make_item(0, 5, 0.5, None, "alpha")];
        let b = [ClosureBundle {
            members: vec![0],
            primary_item: 0,
            must_keep: false,
            paired_conflict: false,
        }];
        let _ = fast_index::ValidatedSubmodular::new(&b, &items, 0, &[], 0);
    }

    #[test]
    #[should_panic(expected = "item_matches length mismatch")]
    fn validated_submodular_rejects_item_matches_mismatch() {
        let items = [make_item(0, 5, 0.5, None, "alpha")];
        let b = [ClosureBundle {
            members: vec![0],
            primary_item: 0,
            must_keep: false,
            paired_conflict: false,
        }];
        let _ = fast_index::ValidatedSubmodular::new(&b, &items, 2, &[true], 0);
    }

    #[test]
    #[should_panic(expected = "indep_root_id out of bounds")]
    fn validated_submodular_rejects_oob_indep_root() {
        let items = [make_item(0, 5, 0.5, Some(1), "alpha")];
        let b = [ClosureBundle {
            members: vec![0],
            primary_item: 0,
            must_keep: false,
            paired_conflict: false,
        }];
        let _ = fast_index::ValidatedSubmodular::new(&b, &items, 1, &[true], 1);
    }
}
