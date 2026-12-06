//! 单页同步采集结果的证据与清单状态调和（Step 4 & Step 5）。

use std::collections::BTreeMap;

use pagesift_api::ApiError;
use pagesift_api::types::Document;
use pagesift_graph::{
    ClaimTransitionKind, DocNode, ObservationOutcome, ProvenanceEdge, RedirectKind,
    parse_timestamp_ms,
};
use pagesift_plan::experience::{FamilyExperienceTable, FamilyObservation};
use pagesift_plan::render::family;
use pagesift_plan::strategy::{AcquisitionStrategy, CaptureAssessment};
use pagesift_store::{
    DataSourceSpec, GraphStore, PreparedVersionBundle, ResourceChangeEntry, ResourceLifecycleState,
    ResourceRecord, SyncTickStats,
};

use super::aux_state::{LocalTransferSample, SyncAuxState};
use super::burst_detector::{
    BurstObservationOutcome, compute_change_magnitude, observe_burst_and_regime,
};
use super::capture::{
    assess_capture_reliability, has_embedded_json_signal, is_barrier_doc,
    sync_learner_into_experience,
};
use super::evidence::{
    DiffNature, SyncEvidenceClass, SyncImpactEvent, classify_diff_nature, classify_observation,
};
use super::inventory::{InventoryObservation, apply_observation_to_record, normalize_in_scope_url};
use super::propagate::{RelatedResourceIndex, trigger_related_supplemental_checks};
use super::scheduler::{ScheduledCandidate, compute_next_due_at_ms_with_aux};
use super::transfer::{
    infer_structural_signature_from_url, observe_post_transfer_drift,
    rebuild_experience_purging_drifted_family, update_structural_signature_from_doc,
};
use crate::frontier::Learner;
use crate::graph::stage::StagedGraphCommit;

#[path = "reconcile_stage.rs"]
mod stage;
pub(super) use stage::reconcile_candidate_failure_with_aux;
use stage::{insert_discovered_resource, stage_bundle_for_candidate};

/// 沿重定向尾部检查仅当通向 `final_url` 的连续永久重定向链成立时返回迁移目标（C22）。
pub(super) fn permanent_redirect_target_from_provenance(
    provenance: &[ProvenanceEdge],
    requested_url: &str,
    final_url: &str,
) -> Option<String> {
    let mut expected_to = DocNode::derive_resource_key(None, final_url);
    let mut found_perm_for_requested = false;
    let req_key = DocNode::derive_resource_key(None, requested_url);

    let redirects: Vec<(&str, &str, RedirectKind)> = provenance
        .iter()
        .filter_map(|e| match e {
            ProvenanceEdge::Redirect {
                from_url,
                to_url,
                redirect_kind,
                ..
            } => Some((from_url.as_str(), to_url.as_str(), *redirect_kind)),
            _ => None,
        })
        .collect();

    for (from_u, to_u, kind) in redirects.into_iter().rev() {
        let to_key = DocNode::derive_resource_key(None, to_u);
        if to_key != expected_to || kind != RedirectKind::HttpPermanent {
            break;
        }
        let from_key = DocNode::derive_resource_key(None, from_u);
        if from_key == req_key {
            found_perm_for_requested = true;
        }
        expected_to = from_key;
    }
    found_perm_for_requested.then(|| final_url.to_string())
}

#[derive(Debug, Clone, Copy)]
pub(super) struct HttpAttemptMeta {
    pub http_ok: bool,
    pub not_modified_304: bool,
    pub sufficient: bool,
    pub has_embedded_json: bool,
    pub http_unreliable: bool,
    pub http_cost_ms: f64,
}

#[derive(Debug, Clone, Default)]
pub(super) struct ExecutionTelemetry {
    pub used_browser: bool,
    pub browser_cost_ms: Option<f64>,
    pub browser_failed: Option<bool>,
    pub browser_unreliable: bool,
    pub tenant_id: Option<String>,
}

/// 解析并校验服务端 `Last-Modified` 响应头的可信度，严格区分真实内容更新时间与动态伪造/滞后头。
fn validate_credible_last_modified(
    rec: &ResourceRecord,
    lm_raw: Option<&str>,
    obs_time_ms: u64,
    substantive_changed: bool,
    not_modified_304: bool,
) -> (Option<u64>, bool) {
    if rec.last_modified_dynamic {
        return (None, false);
    }
    let Some(raw) = lm_raw else {
        return if not_modified_304 {
            (rec.last_modified_at_ms, false)
        } else {
            (None, false)
        };
    };
    let Some(parsed) = parse_timestamp_ms(raw) else {
        return (None, false);
    };
    if parsed > obs_time_ms.saturating_add(5_000) {
        return (None, false);
    }
    let bounded = parsed.min(obs_time_ms);
    if not_modified_304 {
        return (Some(bounded), false);
    }
    if !substantive_changed {
        let hugs_now = obs_time_ms.saturating_sub(bounded) <= 1_500 && rec.latest_doc_id.is_some();
        let drifted_without_content_change = rec
            .last_modified_at_ms
            .is_some_and(|prev_lm| bounded > prev_lm.saturating_add(2_000));
        if hugs_now || drifted_without_content_change {
            return (None, true);
        }
    } else {
        let froze_across_edit = rec
            .last_modified_at_ms
            .is_some_and(|prev_lm| bounded <= prev_lm);
        let older_than_unchanged = rec
            .learn
            .last_confirmed_unchanged_at_ms
            .is_some_and(|unch| bounded < unch);
        if froze_across_edit || older_than_unchanged {
            return (None, false);
        }
    }
    (Some(bounded), false)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn reconcile_candidate_success(
    spec: &DataSourceSpec,
    cand: &ScheduledCandidate,
    doc: &Document,
    staged: Option<StagedGraphCommit>,
    strategy_used: AcquisitionStrategy,
    http_meta: Option<HttpAttemptMeta>,
    final_assessment: &CaptureAssessment,
    browser_gain_obs: Option<bool>,
    exec: &ExecutionTelemetry,
    step_cost_ms: f64,
    obs_time_ms: u64,
    prev_state: Option<ResourceLifecycleState>,
    prev_doc_id: Option<String>,
    inventory: &mut BTreeMap<String, ResourceRecord>,
    experience: &mut FamilyExperienceTable,
    aux_state: &mut SyncAuxState,
    related_index: &mut RelatedResourceIndex,
    learner: &mut Learner,
    graph_store: &GraphStore<'_>,
    prepared_bundles: &mut Vec<PreparedVersionBundle>,
    stats: &mut SyncTickStats,
    added_resources: &mut Vec<ResourceChangeEntry>,
    modified_resources: &mut Vec<ResourceChangeEntry>,
    migrated_resources: &mut Vec<ResourceChangeEntry>,
    disappeared_resources: &mut Vec<ResourceChangeEntry>,
    adapt_decisions: &mut Vec<serde_json::Value>,
) -> Result<(), ApiError> {
    let rec_key = cand.record.resource_key.clone();
    let status_code = doc.metadata.status_code;
    let reliability = assess_capture_reliability(doc);
    let not_modified_304 = doc
        .metadata
        .pagesift
        .as_ref()
        .is_some_and(|p| p.not_modified)
        && !reliability.invalid_304;
    let is_barrier = is_barrier_doc(doc);
    let unreliable = reliability.is_unreliable();
    let http_ok = !is_barrier && status_code < 400;
    let capture_sufficient = final_assessment.sufficient && !unreliable;

    if unreliable {
        stats.uncertain_observations += 1;
    }
    if cand.decision.exploration_probe && !exec.used_browser && http_ok && capture_sufficient {
        stats.probe_recoveries += 1;
    }
    if not_modified_304 && capture_sufficient {
        stats.conditional_304_hits += 1;
    }
    if is_barrier {
        stats.access_restricted_count += 1;
    } else if status_code >= 500 {
        stats.transient_failures += 1;
    } else if !unreliable && !not_modified_304 && status_code < 400 && !capture_sufficient {
        stats.insufficient_captures += 1;
    }

    let slice = doc.graph.as_ref();
    let (sub_blocks, noise_blocks, moved_blocks, total_blocks) = slice
        .and_then(|g| g.version.as_ref())
        .and_then(|v| v.diff_stats.as_ref())
        .map_or((0, 0, 0, 1), |d| {
            (
                d.substantive,
                d.noise,
                d.moved,
                d.new_blocks.max(d.old_blocks).max(1),
            )
        });
    let page_transitions = slice.map(|g| &g.claim_transitions[..]).unwrap_or(&[]);
    let claim_count = slice.map_or(0, |g| g.claims.len());

    let non_confirm_transition = page_transitions
        .iter()
        .any(|t| !matches!(t.kind, ClaimTransitionKind::Confirmed));
    let has_links = doc.links.as_ref().is_some_and(|l| !l.is_empty());
    let has_embedded = has_embedded_json_signal(doc);
    let md_str = doc.markdown.as_deref().unwrap_or_default();
    let text_sig = (!unreliable && http_ok && capture_sufficient && !not_modified_304)
        .then(|| Learner::content_signature(md_str));

    let embedded_flipped = prev_doc_id.is_some() && has_embedded != cand.record.has_embedded_json;
    let sufficient_flipped =
        prev_doc_id.is_some() && capture_sufficient != cand.record.baseline_sufficient;
    let text_sig_flipped = prev_doc_id.is_some()
        && text_sig.is_some()
        && cand.record.text_signature.is_some()
        && text_sig != cand.record.text_signature;

    let diff_nature = classify_diff_nature(
        prev_doc_id.is_some(),
        unreliable,
        not_modified_304,
        http_ok,
        capture_sufficient,
        sub_blocks,
        noise_blocks,
        moved_blocks,
        non_confirm_transition,
        embedded_flipped,
        sufficient_flipped,
        text_sig_flipped,
    );
    let ev_class = classify_observation(
        spec,
        &cand.record,
        doc,
        unreliable,
        is_barrier,
        not_modified_304,
        capture_sufficient,
        related_index.lineage_map(),
    );
    let is_retraction = matches!(
        ev_class.evidence_class,
        SyncEvidenceClass::GenuineRetraction { .. }
    );
    let substantive_changed = !is_retraction && diff_nature.is_content_substantive();
    let noise_only = !is_retraction
        && !unreliable
        && !not_modified_304
        && http_ok
        && capture_sufficient
        && !substantive_changed
        && matches!(diff_nature, DiffNature::NoiseOnly);

    if !is_retraction && !unreliable && !not_modified_304 && http_ok && capture_sufficient {
        stats.authoritative_successes += 1;
        if prev_doc_id.is_some() {
            if substantive_changed {
                stats.substantive_updates += 1;
            } else if noise_only {
                stats.noise_only_updates += 1;
            } else {
                stats.unchanged_200_hits += 1;
            }
        }
    } else if not_modified_304 && capture_sufficient {
        stats.authoritative_successes += 1;
    }

    let fam_name = family(&cand.record.url);
    let dt_secs = cand
        .record
        .valid_observation_anchor_ms()
        .map(|last| (obs_time_ms.saturating_sub(last) as f64 / 1000.0).max(1.0));

    if !is_retraction && !unreliable && http_ok && capture_sufficient && !not_modified_304 {
        sync_learner_into_experience(learner, experience, &cand.record.url, md_str, obs_time_ms);
    }

    let final_url = doc
        .metadata
        .url
        .clone()
        .unwrap_or_else(|| cand.record.url.clone());
    let perm_target = slice.and_then(|g| {
        permanent_redirect_target_from_provenance(&g.provenance, &cand.record.url, &final_url)
            .and_then(|t| normalize_in_scope_url(spec, &t))
    });
    let ps_meta = doc.metadata.pagesift.as_ref();
    let doc_id = slice.map(|g| g.doc_id.clone());
    let contract_id = spec.contract_id();

    let (trusted_lm_ms, mark_lm_dynamic) = if !unreliable && http_ok && capture_sufficient {
        validate_credible_last_modified(
            &cand.record,
            ps_meta.and_then(|p| p.last_modified.as_deref()),
            obs_time_ms,
            substantive_changed,
            not_modified_304,
        )
    } else {
        (None, false)
    };

    let mut migrated_to_url = None;
    let mut current_state = cand.record.state;
    let mut detected_res_period = None;
    let mut burst_outcome = BurstObservationOutcome::default();
    let min_secs = spec.freshness.min_interval_secs.max(1) as f64;
    let authoritative_non_retracted = !unreliable
        && !is_barrier
        && !is_retraction
        && (http_ok || not_modified_304)
        && capture_sufficient;

    let mut fam_aux = aux_state
        .families
        .get(&fam_name)
        .cloned()
        .unwrap_or_default();
    let mut res_aux = aux_state
        .resources
        .get(&rec_key)
        .cloned()
        .unwrap_or_default();
    res_aux.last_diff_nature = Some(diff_nature);
    res_aux.origin_root = ev_class.origin_root.clone();
    res_aux.origin_independent = ev_class.origin_independent;
    if is_retraction {
        res_aux.retracted = true;
        res_aux.retraction_reason = ev_class.soft_retraction_reason.clone();
    } else if authoritative_non_retracted && !not_modified_304 {
        res_aux.retracted = false;
        res_aux.retraction_reason = None;
    }

    if let Some(rec_mut) = inventory.get_mut(&rec_key) {
        migrated_to_url = apply_observation_to_record(
            spec,
            rec_mut,
            &InventoryObservation {
                now_ms: obs_time_ms,
                status_code,
                not_modified_304,
                is_barrier_or_error: is_barrier,
                had_transport_error: false,
                unreliable_observation: unreliable,
                last_modified_at_ms: trusted_lm_ms,
                mark_last_modified_dynamic: mark_lm_dynamic,
                final_url: final_url.clone(),
                canonical_url: doc.metadata.canonical_url.clone(),
                permanent_redirect_target: perm_target,
                etag: ps_meta.and_then(|p| p.etag.clone()),
                last_modified: ps_meta.and_then(|p| p.last_modified.clone()),
                contract_id: contract_id.clone(),
                capture_sufficient,
                has_embedded_json: has_embedded,
                text_signature: text_sig,
                content_hash: ps_meta.and_then(|p| p.content_hash.clone()),
                doc_id: doc_id.clone(),
                title: doc.metadata.title.clone(),
                claim_count,
                substantive_changed,
                strategy_used: strategy_used.as_str().to_string(),
            },
        );
        if is_retraction {
            rec_mut.state = ResourceLifecycleState::ConfirmedGone;
            rec_mut.confirmed_gone_at_ms.get_or_insert(obs_time_ms);
            rec_mut.consecutive_failures = 0;
        }
        if authoritative_non_retracted {
            burst_outcome = observe_burst_and_regime(
                &mut fam_aux,
                &mut res_aux,
                Some(rec_mut),
                min_secs,
                obs_time_ms,
                dt_secs.unwrap_or(min_secs),
                diff_nature,
                sub_blocks,
                total_blocks,
                page_transitions.len(),
                cand.record.claim_count,
                step_cost_ms,
                not_modified_304,
            );
            if !burst_outcome.regime_shifted_up {
                detected_res_period = rec_mut
                    .learn
                    .detected_period()
                    .map(|p| (p.mean_secs, p.std_secs));
            }
        }
    }

    if burst_outcome.regime_shifted_up
        || burst_outcome.regime_shifted_down
        || burst_outcome.latency_shifted
    {
        adapt_decisions.push(serde_json::json!({
            "family": fam_name,
            "resourceKey": rec_key,
            "action": if burst_outcome.regime_shifted_up {
                "burst_regime_shift_up"
            } else if burst_outcome.regime_shifted_down {
                "burst_regime_shift_down"
            } else {
                "latency_regime_shift"
            },
            "burstActive": fam_aux.burst_active || res_aux.burst_active,
            "regimeEpoch": res_aux.regime_epoch,
        }));
    }

    if !is_retraction && !unreliable && http_ok && capture_sufficient && !not_modified_304 {
        let sig = fam_aux.structural_sig.get_or_insert_with(|| {
            infer_structural_signature_from_url(&cand.record.url, cand.record.role)
        });
        update_structural_signature_from_doc(sig, doc, cand.record.role, has_embedded);
    }

    let encountered_barrier = if is_barrier {
        Some(true)
    } else if status_code < 400 && !unreliable {
        Some(false)
    } else {
        None
    };

    let obs_http_sufficient = http_meta
        .filter(|m| m.http_ok && !m.not_modified_304 && !m.http_unreliable)
        .map(|m| m.sufficient);
    let obs_browser_gain = browser_gain_obs.filter(|_| !exec.browser_unreliable);
    let obs_embedded_json = http_meta
        .filter(|m| m.http_ok && !m.not_modified_304 && !m.http_unreliable)
        .map(|m| m.has_embedded_json);
    let obs_http_cost = http_meta
        .filter(|m| !m.http_unreliable)
        .map(|m| m.http_cost_ms);
    let obs_browser_failed = exec.browser_failed.map(|f| f || exec.browser_unreliable);

    // 独立判断 HTTP 模态与 Browser 模态可靠性：
    // - HTTP 可靠信号由 http_meta.http_unreliable 单独控制，不因 Browser 成功/失败或不可靠而连坐或误信任；
    // - Browser 增益仅在 HTTP 与 Browser 均可靠时进入统计。
    experience.record_observation_for_tenant(
        &fam_name,
        exec.tenant_id.as_deref(),
        &FamilyObservation {
            observed_at_ms: obs_time_ms,
            http_sufficient: obs_http_sufficient,
            browser_gain: obs_browser_gain,
            conditional_hit: (!unreliable
                && strategy_used == AcquisitionStrategy::ConditionalHttp
                && http_ok)
                .then_some(not_modified_304 && capture_sufficient),
            embedded_json_observed: obs_embedded_json,
            substantive_change: (!is_retraction
                && !unreliable
                && http_ok
                && capture_sufficient
                && prev_doc_id.is_some())
            .then(|| dt_secs.map(|dt| (dt, substantive_changed)))
            .flatten(),
            yielded_claims_or_links: (!is_retraction
                && !unreliable
                && http_ok
                && capture_sufficient
                && !not_modified_304)
                .then_some(claim_count > 0 || has_links),
            encountered_barrier,
            cost_ms: step_cost_ms,
            unreliable_observation: unreliable,
            used_browser: exec.used_browser,
            is_304: not_modified_304 && capture_sufficient,
            http_cost_ms: obs_http_cost,
            browser_cost_ms: exec.browser_cost_ms,
            browser_failed: obs_browser_failed,
            last_modified_at_ms: (!unreliable && http_ok && capture_sufficient)
                .then_some(trusted_lm_ms)
                .flatten(),
            resource_detected_period_secs: detected_res_period,
        },
    );

    if authoritative_non_retracted && prev_doc_id.is_some() {
        let local_sample = LocalTransferSample {
            observed_at_ms: obs_time_ms,
            http_sufficient: obs_http_sufficient,
            browser_gain: obs_browser_gain,
            embedded_json: obs_embedded_json,
            dt_secs,
            substantive_changed,
            cost_ms: step_cost_ms,
            used_browser: exec.used_browser,
            is_304: not_modified_304 && capture_sufficient,
            http_cost_ms: obs_http_cost,
            browser_cost_ms: exec.browser_cost_ms,
            browser_failed: obs_browser_failed,
            barrier: encountered_barrier,
        };
        if observe_post_transfer_drift(
            &mut fam_aux,
            burst_outcome.sample,
            local_sample,
            not_modified_304,
            obs_time_ms,
        ) && let Some(ref guard) = fam_aux.transfer_guard
        {
            *experience = rebuild_experience_purging_drifted_family(experience, &fam_name, guard);
            adapt_decisions.push(serde_json::json!({
                "family": fam_name,
                "resourceKey": rec_key,
                "action": "cross_transfer_post_window_drift_invalidated",
            }));
        }
    }

    let fam_stats = experience.get_family(&fam_name);
    if let Some(rec_mut) = inventory.get_mut(&rec_key) {
        // C19: 状态、连续失败与权重迁移完毕并更新族经验后，再基于最新状态计算 next_due_at_ms
        rec_mut.next_due_at_ms = compute_next_due_at_ms_with_aux(
            spec,
            rec_mut,
            fam_stats.as_ref(),
            obs_time_ms,
            substantive_changed,
            Some(&res_aux),
            Some(&fam_aux),
        );
        current_state = rec_mut.state;
    }

    let obs_outcome = if unreliable {
        // 不确定解码或截断观测不具备权威性，既有 Active 声明转为 Unverified 而非误撤销（G1/G5）
        ObservationOutcome::TransientFetchError {
            error: "unreliable_capture: uncertain_decode_or_truncated".to_string(),
        }
    } else if not_modified_304 && capture_sufficient {
        ObservationOutcome::NotModified304
    } else if status_code == 410 // [协议] HTTP 410 Gone
        || is_retraction
        || current_state == ResourceLifecycleState::ConfirmedGone
    {
        ObservationOutcome::ConfirmedGone {
            reason: ev_class
                .soft_retraction_reason
                .clone()
                .unwrap_or_else(|| format!("HTTP {status_code}")),
        }
    } else if status_code == 404 {
        ObservationOutcome::SuspectedGone {
            status_code: Some(404),
        }
    } else if is_barrier || status_code >= 400 || !capture_sufficient {
        ObservationOutcome::TransientFetchError {
            error: if !capture_sufficient {
                format!("capture_insufficient: {:?}", final_assessment.reasons)
            } else {
                format!("HTTP {status_code}")
            },
        }
    } else {
        ObservationOutcome::VerifiedContent
    };

    stage_bundle_for_candidate(
        graph_store,
        prepared_bundles,
        &rec_key,
        &contract_id,
        &obs_outcome,
        slice,
        staged.as_ref(),
        doc,
        obs_time_ms,
    )?;

    let (subj_keys, ev_keys) = related_index.update_from_document(
        &rec_key,
        &cand.record.url,
        doc,
        ev_class.origin_root.as_deref(),
    );
    if !subj_keys.is_empty() {
        res_aux.subject_keys = subj_keys;
    }
    if !ev_keys.is_empty() {
        res_aux.event_keys = ev_keys;
    }
    res_aux.last_observed_at_ms = res_aux.last_observed_at_ms.max(obs_time_ms);
    let change_mag = compute_change_magnitude(
        diff_nature,
        sub_blocks,
        total_blocks,
        page_transitions.len(),
        cand.record.claim_count,
    );
    let burst_active = fam_aux.burst_active || res_aux.burst_active;
    let res_subjects = res_aux.subject_keys.clone();
    let res_events = res_aux.event_keys.clone();

    if !matches!(ev_class.evidence_class, SyncEvidenceClass::Unobserved)
        || diff_nature.is_content_substantive()
        || diff_nature.is_structural_only()
    {
        aux_state.push_impact(SyncImpactEvent {
            resource_key: rec_key.clone(),
            url: cand.record.url.clone(),
            origin_root: ev_class.origin_root.clone(),
            mirror_only: ev_class.mirror_only,
            evidence_class: ev_class.evidence_class.clone(),
            diff_nature,
            observed_at_ms: obs_time_ms,
            subject_keys: res_subjects.clone(),
        });
    }
    aux_state.families.insert(fam_name, fam_aux);
    aux_state.resources.insert(rec_key.clone(), res_aux);
    aux_state.trim_resources_lru();

    let change_entry = ResourceChangeEntry {
        resource_key: rec_key.clone(),
        url: cand.record.url.clone(),
        previous_state: prev_state,
        current_state,
        migrated_to: migrated_to_url.clone(),
        doc_id,
        prev_doc_id: prev_doc_id.clone(),
        substantive_blocks_changed: sub_blocks,
        noise_blocks_changed: noise_blocks,
        strategy_used: strategy_used.as_str().to_string(),
        not_modified_304: not_modified_304 && capture_sufficient,
    };

    match current_state {
        ResourceLifecycleState::Migrated
            if prev_state != Some(ResourceLifecycleState::Migrated) =>
        {
            migrated_resources.push(change_entry);
        }
        ResourceLifecycleState::SuspectedGone | ResourceLifecycleState::ConfirmedGone
            if prev_state != Some(current_state) =>
        {
            disappeared_resources.push(change_entry);
        }
        ResourceLifecycleState::Active if http_ok && capture_sufficient => {
            if prev_state == Some(ResourceLifecycleState::Discovered) || prev_doc_id.is_none() {
                added_resources.push(change_entry);
            } else if substantive_changed
                || matches!(
                    prev_state,
                    Some(
                        ResourceLifecycleState::ConfirmedGone
                            | ResourceLifecycleState::SuspectedGone
                            | ResourceLifecycleState::Migrated
                    )
                )
            {
                modified_resources.push(change_entry);
            }
        }
        _ => {}
    }

    if let Some(target_u) = migrated_to_url
        && let Some(norm_target) = normalize_in_scope_url(spec, &target_u)
    {
        insert_discovered_resource(
            inventory,
            norm_target,
            Some(cand.record.url.clone()),
            cand.record.depth,
            cand.record.importance_weight,
            obs_time_ms,
        );
    }

    if cand.record.depth < spec.max_depth && http_ok && capture_sufficient && !is_retraction {
        let next_depth = cand.record.depth + 1;
        let hub_propagates = cand.record.role.is_hub_like() && substantive_changed && !unreliable;
        let min_interval_ms = spec.freshness.min_interval_secs.max(1).saturating_mul(1000);
        for link in doc.links.as_deref().unwrap_or(&[]) {
            if let Some(norm_link) = normalize_in_scope_url(spec, link) {
                if hub_propagates {
                    let child_key = DocNode::derive_resource_key(None, &norm_link);
                    if let Some(child) = inventory.get_mut(&child_key)
                        && child.state == ResourceLifecycleState::Active
                        && child.next_due_at_ms > obs_time_ms.saturating_add(min_interval_ms)
                    {
                        let remaining = child.next_due_at_ms.saturating_sub(obs_time_ms);
                        let pulled = obs_time_ms.saturating_add(min_interval_ms.max(remaining / 4)); // [待迁移] Hub 传播默认 1/4 剩余等待下拉
                        if pulled < child.next_due_at_ms {
                            child.next_due_at_ms = pulled;
                            stats.co_changed_triggered += 1;
                        }
                    }
                }
                insert_discovered_resource(
                    inventory,
                    norm_link,
                    Some(cand.record.url.clone()),
                    next_depth,
                    1.0,
                    obs_time_ms,
                );
            }
        }
    }

    trigger_related_supplemental_checks(
        related_index,
        spec,
        &rec_key,
        &cand.record.url,
        &res_subjects,
        &res_events,
        ev_class.origin_root.as_deref(),
        ev_class.origin_independent,
        &ev_class.evidence_class,
        substantive_changed,
        change_mag,
        burst_active,
        obs_time_ms,
        inventory,
        stats,
    );
    Ok(())
}
