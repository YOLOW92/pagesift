//! Cross-version [`KnowledgeUnit`] identity reconciliation, counterexample guards,
//! split/merge detection via bounded UOT, and explicit ambiguity preservation.

use std::collections::{BTreeMap, BTreeSet};

use pagesift_graph::ObservationOutcome;
use pagesift_graph::context::{
    KnowledgeUnit, UnitChangeKind, UnitKind, UnitLineage, UnitLineageKind, UnitMatchMode,
    UnitStatus, UnitTransition,
};

use crate::context::tokenize_unified::{LexicalFeatures, analyze_text};
use crate::context::unit_cost::{build_pruned_edges, has_entity_conflict};
use crate::context::unit_cross_doc::reconcile_long_range_overflow;
use crate::context::unit_uot_plan::{
    AMBIGUITY_RUNNER_UP_RATIO, inherit_rewritten, mark_ambiguous_unit, run_chunked_bounded_uot,
};
use crate::context::uot::MAX_UOT_NODES;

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

/// Output of reconciling a resource's previous active units against a new observation.
#[derive(Debug, Clone)]
pub struct ReconciledUnits {
    /// Active or unverified units representing the resource after this observation.
    pub live_units: Vec<KnowledgeUnit>,
    /// Retired/withdrawn/superseded historical units updated by this observation.
    pub retired_units: Vec<KnowledgeUnit>,
    /// Granular unit-level transitions for [`pagesift_graph::context::ContextDelta`].
    pub transitions: Vec<UnitTransition>,
}

/// Reconcile cross-version [`KnowledgeUnit`]s for one resource, honoring 1.5 observation caution.
pub fn reconcile_resource_units(
    prev_live: &[KnowledgeUnit],
    fresh_scanned: Vec<KnowledgeUnit>,
    outcome: &ObservationOutcome,
    capture_unreliable: bool,
    now_ms: u64,
    mode: UnitMatchMode,
) -> ReconciledUnits {
    // 1. Handle non-content or unreliable observations without false withdrawals!
    if matches!(outcome, ObservationOutcome::NotModified304) && !capture_unreliable {
        let mut live = Vec::with_capacity(prev_live.len());
        let mut transitions = Vec::with_capacity(prev_live.len());
        for u in prev_live {
            let mut next = u.clone();
            next.observed_at_ms = now_ms;
            if matches!(next.status, UnitStatus::Unverified { .. }) {
                next.status = UnitStatus::Active;
            }
            transitions.push(UnitTransition {
                unit_id: next.unit_id.clone(),
                change_kind: UnitChangeKind::Reconfirmed,
                prev_revision_id: Some(u.revision_id.clone()),
                curr_revision_id: Some(next.revision_id.clone()),
                resource_key: next.location.resource_key.clone(),
                doc_id: Some(next.location.doc_id.clone()),
                parent_unit_ids: Vec::new(),
                child_unit_ids: Vec::new(),
                reason: Some("http_304_not_modified".to_owned()),
            });
            live.push(next);
        }
        return ReconciledUnits {
            live_units: live,
            retired_units: Vec::new(),
            transitions,
        };
    }

    if capture_unreliable
        || matches!(
            outcome,
            ObservationOutcome::SuspectEmptyOrBarrier { .. }
                | ObservationOutcome::TransientFetchError { .. }
                | ObservationOutcome::SuspectedGone { .. }
        )
    {
        let reason = if capture_unreliable {
            "capture_unreliable_or_truncated".to_owned()
        } else {
            outcome_reason(outcome)
        };
        let mut live = Vec::with_capacity(prev_live.len());
        let mut transitions = Vec::with_capacity(prev_live.len());
        for u in prev_live {
            let mut next = u.clone();
            next.status = UnitStatus::Unverified {
                since_ms: now_ms,
                reason: reason.clone(),
            };
            transitions.push(UnitTransition {
                unit_id: next.unit_id.clone(),
                change_kind: UnitChangeKind::ObservationLost,
                prev_revision_id: Some(u.revision_id.clone()),
                curr_revision_id: Some(next.revision_id.clone()),
                resource_key: next.location.resource_key.clone(),
                doc_id: Some(next.location.doc_id.clone()),
                parent_unit_ids: Vec::new(),
                child_unit_ids: Vec::new(),
                reason: Some(reason.clone()),
            });
            live.push(next);
        }
        return ReconciledUnits {
            live_units: live,
            retired_units: Vec::new(),
            transitions,
        };
    }

    if let ObservationOutcome::ConfirmedGone { reason } = outcome {
        let mut retired = Vec::with_capacity(prev_live.len());
        let mut transitions = Vec::with_capacity(prev_live.len());
        for u in prev_live {
            let mut dead = u.clone();
            dead.status = UnitStatus::Withdrawn {
                at_ms: now_ms,
                reason: reason.clone(),
            };
            transitions.push(UnitTransition {
                unit_id: dead.unit_id.clone(),
                change_kind: UnitChangeKind::ConfirmedWithdrawn,
                prev_revision_id: Some(u.revision_id.clone()),
                curr_revision_id: None,
                resource_key: dead.location.resource_key.clone(),
                doc_id: None,
                parent_unit_ids: Vec::new(),
                child_unit_ids: Vec::new(),
                reason: Some(reason.clone()),
            });
            retired.push(dead);
        }
        return ReconciledUnits {
            live_units: Vec::new(),
            retired_units: retired,
            transitions,
        };
    }

    // 2. VerifiedContent: first observation fast path
    if prev_live.is_empty() {
        let transitions = fresh_scanned
            .iter()
            .map(|u| UnitTransition {
                unit_id: u.unit_id.clone(),
                change_kind: UnitChangeKind::Appeared,
                prev_revision_id: None,
                curr_revision_id: Some(u.revision_id.clone()),
                resource_key: u.location.resource_key.clone(),
                doc_id: Some(u.location.doc_id.clone()),
                parent_unit_ids: Vec::new(),
                child_unit_ids: Vec::new(),
                reason: None,
            })
            .collect();
        return ReconciledUnits {
            live_units: fresh_scanned,
            retired_units: Vec::new(),
            transitions,
        };
    }

    reconcile_verified_content(prev_live, fresh_scanned, now_ms, mode)
}

fn reconcile_verified_content(
    prev_live: &[KnowledgeUnit],
    mut fresh: Vec<KnowledgeUnit>,
    now_ms: u64,
    mode: UnitMatchMode,
) -> ReconciledUnits {
    let n_old = prev_live.len();
    let n_new = fresh.len();
    let mut old_matched = vec![false; n_old];
    let mut new_matched = vec![false; n_new];
    let mut transitions = Vec::with_capacity(n_new + 4); // [策略] 预留全量新单元 + 少量撤回迁移记录容量
    let mut retired_units = Vec::new();

    // Stage 1A: Zero-clone borrowed `(kind, content_hash, heading_path)` unique match
    let mut stage1a_pairs: Vec<(usize, usize)> = Vec::new();
    {
        let mut old_exact: BTreeMap<(UnitKind, &str, &[String]), Option<UniqueSlot>> =
            BTreeMap::new();
        for (i, u) in prev_live.iter().enumerate() {
            let slot = old_exact
                .entry((
                    u.kind,
                    u.content_hash.as_str(),
                    u.location.heading_path.as_slice(),
                ))
                .or_insert(None);
            UniqueSlot::record(slot, i);
        }
        let mut new_exact: BTreeMap<(UnitKind, &str, &[String]), Option<UniqueSlot>> =
            BTreeMap::new();
        for (j, u) in fresh.iter().enumerate() {
            let slot = new_exact
                .entry((
                    u.kind,
                    u.content_hash.as_str(),
                    u.location.heading_path.as_slice(),
                ))
                .or_insert(None);
            UniqueSlot::record(slot, j);
        }
        for (key, new_slot) in &new_exact {
            if let (Some(UniqueSlot::One(j)), Some(Some(UniqueSlot::One(i)))) =
                (new_slot, old_exact.get(key))
                && !has_entity_conflict(&prev_live[*i], &fresh[*j])
            {
                stage1a_pairs.push((*i, *j));
            }
        }
    }
    for (i, j) in stage1a_pairs {
        old_matched[i] = true;
        new_matched[j] = true;
        inherit_exact_or_relocated(&prev_live[i], &mut fresh[j], &mut transitions);
    }

    // Stage 1B: Patience-style globally unique `(kind, content_hash)` across relocated sections
    let mut stage1b_pairs: Vec<(usize, usize)> = Vec::new();
    {
        let mut rem_old_hash: BTreeMap<(UnitKind, &str), Option<UniqueSlot>> = BTreeMap::new();
        for (i, u) in prev_live.iter().enumerate() {
            if !old_matched[i] {
                let slot = rem_old_hash
                    .entry((u.kind, u.content_hash.as_str()))
                    .or_insert(None);
                UniqueSlot::record(slot, i);
            }
        }
        let mut rem_new_hash: BTreeMap<(UnitKind, &str), Option<UniqueSlot>> = BTreeMap::new();
        for (j, u) in fresh.iter().enumerate() {
            if !new_matched[j] {
                let slot = rem_new_hash
                    .entry((u.kind, u.content_hash.as_str()))
                    .or_insert(None);
                UniqueSlot::record(slot, j);
            }
        }
        for (key, new_slot) in &rem_new_hash {
            if let (Some(UniqueSlot::One(j)), Some(Some(UniqueSlot::One(i)))) =
                (new_slot, rem_old_hash.get(key))
                && !has_entity_conflict(&prev_live[*i], &fresh[*j])
            {
                stage1b_pairs.push((*i, *j));
            }
        }
    }
    for (i, j) in stage1b_pairs {
        old_matched[i] = true;
        new_matched[j] = true;
        inherit_exact_or_relocated(&prev_live[i], &mut fresh[j], &mut transitions);
    }

    // Stage 2 & 3: Local candidate subgraph matching for remaining unmatched units
    let rem_old: Vec<usize> = (0..n_old).filter(|&i| !old_matched[i]).collect();
    let rem_new: Vec<usize> = (0..n_new).filter(|&j| !new_matched[j]).collect();

    if !rem_old.is_empty() && !rem_new.is_empty() && mode != UnitMatchMode::ExactAnchorOnly {
        let old_feats: Vec<LexicalFeatures> = rem_old
            .iter()
            .map(|&i| analyze_text(&prev_live[i].text))
            .collect();
        let new_feats: Vec<LexicalFeatures> = rem_new
            .iter()
            .map(|&j| analyze_text(&fresh[j].text))
            .collect();

        match mode {
            UnitMatchMode::ExactAnchorOnly => {}
            UnitMatchMode::GreedyDice => {
                run_greedy_dice(
                    prev_live,
                    &mut fresh,
                    &rem_old,
                    &rem_new,
                    &old_feats,
                    &new_feats,
                    &mut old_matched,
                    &mut new_matched,
                    &mut transitions,
                );
            }
            UnitMatchMode::BoundedUot => {
                run_chunked_bounded_uot(
                    prev_live,
                    &mut fresh,
                    &rem_old,
                    &rem_new,
                    &old_feats,
                    &new_feats,
                    now_ms,
                    &mut old_matched,
                    &mut new_matched,
                    &mut retired_units,
                    &mut transitions,
                );
                if rem_old.len() > MAX_UOT_NODES || rem_new.len() > MAX_UOT_NODES {
                    reconcile_long_range_overflow(
                        prev_live,
                        &mut fresh,
                        &rem_old,
                        &rem_new,
                        &old_feats,
                        &new_feats,
                        now_ms,
                        &mut old_matched,
                        &mut new_matched,
                        &mut retired_units,
                        &mut transitions,
                        false,
                    );
                }
            }
        }
    }

    // Finalize unmatched old units -> ConfirmedWithdrawn, unmatched new units -> Appeared
    for (i, old_u) in prev_live.iter().enumerate() {
        if !old_matched[i] {
            let mut dead = old_u.clone();
            dead.status = UnitStatus::Withdrawn {
                at_ms: now_ms,
                reason: "omitted_in_new_version".to_owned(),
            };
            transitions.push(UnitTransition {
                unit_id: dead.unit_id.clone(),
                change_kind: UnitChangeKind::ConfirmedWithdrawn,
                prev_revision_id: Some(old_u.revision_id.clone()),
                curr_revision_id: None,
                resource_key: dead.location.resource_key.clone(),
                doc_id: None,
                parent_unit_ids: Vec::new(),
                child_unit_ids: Vec::new(),
                reason: Some("omitted_in_new_version".to_owned()),
            });
            retired_units.push(dead);
        }
    }

    for (j, new_u) in fresh.iter().enumerate() {
        if !new_matched[j] {
            transitions.push(UnitTransition {
                unit_id: new_u.unit_id.clone(),
                change_kind: UnitChangeKind::Appeared,
                prev_revision_id: None,
                curr_revision_id: Some(new_u.revision_id.clone()),
                resource_key: new_u.location.resource_key.clone(),
                doc_id: Some(new_u.location.doc_id.clone()),
                parent_unit_ids: Vec::new(),
                child_unit_ids: Vec::new(),
                reason: None,
            });
        }
    }

    ReconciledUnits {
        live_units: fresh,
        retired_units,
        transitions,
    }
}

fn inherit_exact_or_relocated(
    old_u: &KnowledgeUnit,
    new_u: &mut KnowledgeUnit,
    transitions: &mut Vec<UnitTransition>,
) {
    let same_pos = old_u.location.byte_start == new_u.location.byte_start
        && old_u.location.heading_path == new_u.location.heading_path;
    new_u.unit_id = old_u.unit_id.clone();
    new_u.revision_id = KnowledgeUnit::compute_revision_id(
        &new_u.unit_id,
        &new_u.content_hash,
        &new_u.claim_ids,
        new_u.temporal.as_ref(),
    );
    new_u.lineage = UnitLineage {
        relation: if same_pos {
            UnitLineageKind::Unchanged
        } else {
            UnitLineageKind::Relocated
        },
        parent_unit_ids: vec![old_u.unit_id.clone()],
        prev_revision_id: Some(old_u.revision_id.clone()),
        confidence: 1.0,
        ambiguous: false,
        candidates: Vec::new(),
        notes: None,
    };
    let change_kind = if matches!(old_u.status, UnitStatus::Unverified { .. })
        || (same_pos && old_u.revision_id != new_u.revision_id)
    {
        UnitChangeKind::EvidenceStateChanged
    } else if same_pos {
        UnitChangeKind::Reconfirmed
    } else {
        UnitChangeKind::RelocatedOnly
    };
    transitions.push(UnitTransition {
        unit_id: new_u.unit_id.clone(),
        change_kind,
        prev_revision_id: Some(old_u.revision_id.clone()),
        curr_revision_id: Some(new_u.revision_id.clone()),
        resource_key: new_u.location.resource_key.clone(),
        doc_id: Some(new_u.location.doc_id.clone()),
        parent_unit_ids: vec![old_u.unit_id.clone()],
        child_unit_ids: Vec::new(),
        reason: None,
    });
}

#[allow(clippy::too_many_arguments)]
fn run_greedy_dice(
    prev_live: &[KnowledgeUnit],
    fresh: &mut [KnowledgeUnit],
    rem_old: &[usize],
    rem_new: &[usize],
    old_feats: &[LexicalFeatures],
    new_feats: &[LexicalFeatures],
    old_matched: &mut [bool],
    new_matched: &mut [bool],
    transitions: &mut Vec<UnitTransition>,
) {
    let mut sorted = build_pruned_edges(prev_live, fresh, rem_old, rem_new, old_feats, new_feats);
    sorted.sort_by(|a, b| a.cost.total_cmp(&b.cost));

    let mut per_new_costs: Vec<Vec<(usize, f64)>> = vec![Vec::new(); rem_new.len()];
    let mut per_old_costs: Vec<Vec<(usize, f64)>> = vec![Vec::new(); rem_old.len()];
    for e in &sorted {
        per_new_costs[e.new_idx].push((e.old_idx, e.cost));
        per_old_costs[e.old_idx].push((e.new_idx, e.cost));
    }

    // Symmetric ambiguity pre-check Pass BEFORE greedy mutation
    let mut ambiguous_new: BTreeMap<usize, Vec<(usize, f64)>> = BTreeMap::new();
    let mut old_ambiguous_involved = vec![false; rem_old.len()];

    // Many-to-1: 1 new unit with >= 2 competing old units
    for (new_idx, cands) in per_new_costs.iter().enumerate() {
        if cands.len() < 2 {
            continue;
        }
        let sim_best = (1.0 - cands[0].1).max(0.0);
        let runner_up = (1.0 - cands[1].1).max(0.0);
        if sim_best > 0.0 && runner_up / sim_best > AMBIGUITY_RUNNER_UP_RATIO {
            ambiguous_new
                .entry(new_idx)
                .or_default()
                .extend(cands.iter().copied());
        }
    }

    // 1-to-many: 1 old unit with >= 2 competing new units
    for (old_idx, cands) in per_old_costs.iter().enumerate() {
        if cands.len() < 2 {
            continue;
        }
        let sim_best = (1.0 - cands[0].1).max(0.0);
        if sim_best <= 0.0 {
            continue;
        }
        let competing: Vec<(usize, f64)> = cands
            .iter()
            .copied()
            .filter(|&(new_idx, cost)| {
                let s = (1.0 - cost).max(0.0);
                let new_best = per_new_costs[new_idx]
                    .first()
                    .map(|&(_, c)| (1.0 - c).max(0.0))
                    .unwrap_or(0.0);
                s > 0.0
                    && s / sim_best > AMBIGUITY_RUNNER_UP_RATIO
                    && new_best > 0.0
                    && s >= new_best * AMBIGUITY_RUNNER_UP_RATIO
            })
            .collect();
        if competing.len() >= 2 {
            old_ambiguous_involved[old_idx] = true;
            for (new_idx, cost) in competing {
                ambiguous_new
                    .entry(new_idx)
                    .or_default()
                    .push((old_idx, cost));
            }
        }
    }

    let amb_new_indices: BTreeSet<usize> = ambiguous_new.keys().map(|&ni| rem_new[ni]).collect();
    let mut claimed_batch_ids: BTreeSet<String> = fresh
        .iter()
        .enumerate()
        .filter(|(idx, _)| !amb_new_indices.contains(idx))
        .map(|(_, u)| u.unit_id.clone())
        .collect();
    for (new_idx, cands) in ambiguous_new {
        let nj = rem_new[new_idx];
        if new_matched[nj] {
            continue;
        }
        new_matched[nj] = true;
        mark_ambiguous_unit(
            prev_live,
            &mut fresh[nj],
            rem_old,
            &cands,
            &mut claimed_batch_ids,
            transitions,
        );
    }

    let mut used_new: BTreeSet<usize> = BTreeSet::new();
    for e in sorted {
        let oi = rem_old[e.old_idx];
        let nj = rem_new[e.new_idx];
        if old_matched[oi]
            || new_matched[nj]
            || old_ambiguous_involved[e.old_idx]
            || used_new.contains(&e.new_idx)
        {
            continue;
        }
        let sim_best = (1.0 - e.cost).max(0.0);
        old_matched[oi] = true;
        new_matched[nj] = true;
        used_new.insert(e.new_idx);
        inherit_rewritten(&prev_live[oi], &mut fresh[nj], sim_best as f32, transitions);
    }
}

fn outcome_reason(outcome: &ObservationOutcome) -> String {
    match outcome {
        ObservationOutcome::SuspectEmptyOrBarrier { reason } => {
            format!("barrier_or_empty:{reason}")
        }
        ObservationOutcome::TransientFetchError { error } => format!("transient_error:{error}"),
        ObservationOutcome::SuspectedGone { status_code } => match status_code {
            Some(code) => format!("suspected_gone:{code}"),
            None => "suspected_gone".to_owned(),
        },
        ObservationOutcome::ConfirmedGone { reason } => reason.clone(),
        ObservationOutcome::VerifiedContent => "verified".to_owned(),
        ObservationOutcome::NotModified304 => "not_modified_304".to_owned(),
    }
}
