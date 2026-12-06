//! Secondary 1.8 Mesh JSON handlers (`memory/*`, `events/*`, `team/*`, `trust/*`, `learn/*`)
//! and local knowledge hit search over persisted Context units & Mesh memory.

use std::collections::BTreeSet;

use pagesift_api::{ApiError, ErrorCode};
use pagesift_graph::resolve::EpistemicKind;
use pagesift_mesh::events::{
    EventCheckpoint, MeshEvent, MeshEventKind, RevocationPayload, list_events_for_origin,
};
use pagesift_mesh::learn::NodeCapabilityScore;
use pagesift_mesh::link::{MatchedKnowledgeHit, list_nodes};
use pagesift_mesh::memory::{
    MemoryEntry, MemoryKind, MemoryVerificationStatus, load_all_memories, put_memory_with_budget,
};
use pagesift_mesh::team::{WorkPackage, WorkPackageStatus, load_team_plan};
use pagesift_mesh::trust::{
    AclPolicy, ForwardedProvenance, LeakageCheckInput, RevocationList, TenantContext,
};
use pagesift_mesh::{MeshProvider, MeshService};
use serde_json::{Map, Value, json};

use crate::context::validate::{opt_bool, opt_u64, opt_usize_bounded};
use crate::engine::Scraper;
use crate::graph::now_ms;

use super::{from_value_flex, hit_from_unit, map_mesh_error};

/// [策略] 本地检索单节点默认最多返回 32 条命中。
const MAX_LOCAL_HITS: usize = 32;

pub(super) fn count_local_corpus(scraper: &Scraper, tenant: &str) -> (usize, usize) {
    let Some(store) = scraper.store_ref() else {
        return (0, 0);
    };
    let cs = store.context_for(Some(tenant));
    let Ok(sources) = cs.list_indexed_sources() else {
        return (0, 0);
    };
    let mut docs = 0usize;
    let mut units = 0usize;
    for meta in sources {
        docs += 1;
        if let Ok(loaded) = cs.load_all_live_units(&meta.source_id) {
            units += loaded.len();
        }
    }
    (docs, units)
}

pub(super) fn search_local_hits(
    scraper: &Scraper,
    svc: &MeshService,
    auth: &TenantContext,
    topic: &str,
    entities: &[String],
) -> Result<Vec<MatchedKnowledgeHit>, ApiError> {
    let terms: Vec<String> = topic
        .split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s.len() >= 2)
        .collect();
    let entity_terms: Vec<String> = entities
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let mut scored: Vec<(f64, MatchedKnowledgeHit)> = Vec::new();

    if let Some(store) = scraper.store_ref() {
        let cs = store.context_for(Some(&auth.tenant_id));
        if let Ok(sources) = cs.list_indexed_sources() {
            for meta in sources {
                if let Ok(units) = cs.load_all_live_units(&meta.source_id) {
                    for u in units {
                        let hay = u.text.to_ascii_lowercase();
                        let score = score_text(&hay, &terms, &entity_terms);
                        if score > 0.0 {
                            scored.push((score, hit_from_unit(&u, &auth.tenant_id, score)));
                        }
                    }
                }
            }
        }
    }

    if let Ok(memories) = svc.read_memory(auth, None, now_ms()) {
        for mem in memories {
            let text = mem.entry.payload.to_string();
            let hay = text.to_ascii_lowercase();
            let score = score_text(&hay, &terms, &entity_terms);
            if score > 0.0 {
                let entity = mem
                    .entry
                    .entity_scope
                    .first()
                    .cloned()
                    .unwrap_or_else(|| mem.entry.memory_id.clone());
                scored.push((
                    score,
                    MatchedKnowledgeHit {
                        hit_id: mem.entry.memory_id.clone(),
                        entity_id: entity,
                        field_name: "memory".to_owned(),
                        value: mem.entry.payload,
                        context_currency: None,
                        source_url: format!(
                            "mesh://{}/memory/{}",
                            mem.entry.origin_node, mem.entry.memory_id
                        ),
                        origin_root: Some(format!(
                            "mesh://{}/memory/{}",
                            mem.entry.origin_node, mem.entry.memory_id
                        )),
                        provenance: ForwardedProvenance {
                            origin_node: mem.entry.origin_node,
                            forwarder_node: None,
                            origin_trust_tier: 5,
                            forwarder_trust_tier: 5,
                        },
                        acl: mem.entry.acl,
                        epistemic_kind: mem.effective_epistemic_kind,
                        observed_at_ms: mem.entry.created_at_ms,
                        valid_window_ms: mem
                            .entry
                            .valid_until_ms
                            .map(|u| (mem.entry.created_at_ms, u)),
                        relevance_score: score,
                    },
                ));
            }
        }
    }

    scored.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.1.hit_id.cmp(&b.1.hit_id))
    });
    scored.truncate(MAX_LOCAL_HITS);
    Ok(scored.into_iter().map(|(_, h)| h).collect())
}

fn score_text(haystack: &str, terms: &[String], entity_terms: &[String]) -> f64 {
    if terms.is_empty() && entity_terms.is_empty() {
        return 0.5;
    }
    let mut hits = 0usize;
    let total = terms.len() + entity_terms.len();
    for t in terms {
        if haystack.contains(t.as_str()) {
            hits += 1;
        }
    }
    for e in entity_terms {
        if haystack.contains(e.as_str()) {
            hits += 1;
        }
    }
    if hits == 0 {
        0.0
    } else {
        hits as f64 / total.max(1) as f64
    }
}

pub(super) fn handle_memory_put(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let entry: MemoryEntry = if let Some(ev) = obj.get("entry") {
        from_value_flex(ev).map_err(|e| ApiError::invalid(format!("invalid memory entry: {e}")))?
    } else if let Ok(direct) = from_value_flex::<MemoryEntry>(&Value::Object(obj.clone())) {
        direct
    } else {
        let memory_id = obj
            .get("memoryId")
            .or_else(|| obj.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("mem_{}", now_ms()));
        let origin_node = obj
            .get("originNode")
            .or_else(|| obj.get("sourceAgent"))
            .and_then(Value::as_str)
            .unwrap_or("local-node")
            .to_owned();
        let payload = obj
            .get("payload")
            .or_else(|| obj.get("content"))
            .cloned()
            .unwrap_or_else(|| Value::Object(obj.clone()));
        let pinned_evidence = opt_bool(obj, "pinnedEvidence")?.unwrap_or(false);
        let entity_scope: Vec<String> = obj
            .get("entityScope")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        MemoryEntry {
            memory_id,
            kind: MemoryKind::SemanticFact,
            origin_node,
            version: opt_u64(obj, "version")?.unwrap_or(1),
            valid_until_ms: opt_u64(obj, "validUntilMs")?,
            acl: AclPolicy::open_for_tenant(&auth.tenant_id),
            entity_scope,
            verification_status: MemoryVerificationStatus::UnverifiedExternal,
            epistemic_kind: EpistemicKind::SourceClaim,
            reuse_gain_ms: obj
                .get("reuseGainMs")
                .and_then(Value::as_f64)
                .unwrap_or(100.0),
            ewma_hit_rate: obj
                .get("ewmaHitRate")
                .and_then(Value::as_f64)
                .unwrap_or(0.5),
            reverify_cost: obj
                .get("reverifyCost")
                .and_then(Value::as_f64)
                .unwrap_or(1.0),
            bytes: opt_usize_bounded(obj, "bytes", 0, 16 * 1024 * 1024)?.unwrap_or(0),
            pinned_evidence,
            payload,
            created_at_ms: now_ms(),
        }
    };

    let report = svc.put_memory(auth, entry).map_err(map_mesh_error)?;
    Ok(json!({
        "success": true,
        "report": report,
    }))
}

pub(super) fn handle_memory_query(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let required_entity = obj
        .get("entity")
        .or_else(|| obj.get("requiredEntity"))
        .and_then(Value::as_str);
    let query_filter = obj
        .get("query")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let memory_id_filter = obj.get("memoryId").and_then(Value::as_str);

    let mut reads = svc
        .read_memory(auth, required_entity, now_ms())
        .map_err(map_mesh_error)?;
    if let Some(mid) = memory_id_filter {
        reads.retain(|r| r.entry.memory_id == mid);
    }
    if let Some(ref q) = query_filter {
        let terms: Vec<&str> = q.split_whitespace().collect();
        reads.retain(|r| {
            let hay = r.entry.payload.to_string().to_ascii_lowercase();
            terms.iter().any(|t| hay.contains(t))
        });
    }
    Ok(json!({
        "success": true,
        "entries": reads,
        "results": reads,
    }))
}

pub(super) fn handle_memory_stats(
    svc: &MeshService,
    auth: &TenantContext,
) -> Result<Value, ApiError> {
    let m = svc.store().mesh_for(Some(&auth.tenant_id));
    let all = load_all_memories(&m).map_err(map_mesh_error)?;
    let total_bytes: usize = all.iter().map(|e| e.bytes.max(1)).sum();
    let pinned_count = all.iter().filter(|e| e.pinned_evidence).count();
    Ok(json!({
        "success": true,
        "entryCount": all.len(),
        "totalBytes": total_bytes,
        "pinnedEvidenceCount": pinned_count,
        "capacityBytes": svc.config().memory_capacity_bytes,
    }))
}

pub(super) fn handle_memory_evict(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let budget_bytes = opt_usize_bounded(obj, "budgetBytes", 1, 64 * 1024 * 1024)?
        .unwrap_or(svc.config().memory_capacity_bytes);
    let m = svc.store().mesh_for(Some(&auth.tenant_id));
    let all = load_all_memories(&m).map_err(map_mesh_error)?;
    if let Some(first) = all.first().cloned() {
        let report =
            put_memory_with_budget(&m, first, budget_bytes, now_ms()).map_err(map_mesh_error)?;
        Ok(json!({
            "success": true,
            "report": report,
        }))
    } else {
        Ok(json!({
            "success": true,
            "report": {
                "evictedIds": [],
                "preservedEvidenceCount": 0,
                "remainingBytes": 0,
            }
        }))
    }
}

pub(super) fn handle_events_subscribe(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let subscriber_id = obj
        .get("subscriberId")
        .or_else(|| obj.get("consumerId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| auth.actor_id.clone());
    let origin_node_id = obj
        .get("originNodeId")
        .or_else(|| obj.get("fromNode"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("local-node")
        .to_owned();
    let m = svc.store().mesh_for(Some(&auth.tenant_id));
    let sub = json!({
        "subscriberId": subscriber_id,
        "originNodeId": origin_node_id,
        "createdAtMs": now_ms(),
    });
    let bytes = serde_json::to_vec(&sub)
        .map_err(|e| ApiError::new(ErrorCode::Internal, format!("encode subscription: {e}")))?;
    m.put_raw("msub", &[&subscriber_id, &origin_node_id], &bytes)
        .map_err(|e| map_mesh_error(e.into()))?;
    Ok(json!({
        "success": true,
        "subscription": sub,
    }))
}

pub(super) async fn handle_events_publish(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let wire_mode = obj
        .get("wireMode")
        .and_then(Value::as_str)
        .is_some_and(|w| w == "mesh_transport");

    // Incoming remote batch from HttpMeshTransport::push_events:
    if let Some(arr) = obj.get("events").and_then(Value::as_array) {
        let mut batch = Vec::with_capacity(arr.len());
        for item in arr {
            let ev: MeshEvent = from_value_flex(item)
                .map_err(|e| ApiError::invalid(format!("invalid MeshEvent in batch: {e}")))?;
            batch.push(ev);
        }
        let from_node = obj
            .get("fromNode")
            .or_else(|| obj.get("originNodeId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| batch.first().map(|e| e.origin_node_id.as_str()))
            .unwrap_or("remote-node")
            .to_owned();
        let report = svc
            .consume_events(&from_node, batch, auth)
            .map_err(map_mesh_error)?;
        if wire_mode {
            return Ok(json!({
                "nodeId": "local-node",
                "acceptedCount": report.applied_events.len(),
                "highWaterSeq": report.contiguous_seq,
                "revocationTriggered": report.revocation_triggered,
            }));
        }
        return Ok(json!({
            "success": true,
            "report": report,
        }));
    }

    let event: MeshEvent = if let Some(ev) = obj.get("event") {
        from_value_flex(ev).map_err(|e| ApiError::invalid(format!("invalid MeshEvent: {e}")))?
    } else if let Ok(direct) = from_value_flex::<MeshEvent>(&Value::Object(obj.clone())) {
        direct
    } else {
        let origin_node_id = obj
            .get("originNodeId")
            .and_then(Value::as_str)
            .unwrap_or("local-node")
            .to_owned();
        let seq = opt_u64(obj, "seq")?.unwrap_or(1);
        let stream_epoch = opt_u64(obj, "streamEpoch")?.unwrap_or(1);
        let kind = if let Some(sub) = obj.get("revokeSubject").and_then(Value::as_str) {
            MeshEventKind::Revocation(RevocationPayload {
                subject_id: sub.to_owned(),
                reason: obj
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("revoked")
                    .to_owned(),
            })
        } else {
            MeshEventKind::UnitChanged {
                unit_id: obj
                    .get("unitId")
                    .and_then(Value::as_str)
                    .unwrap_or("unit-1")
                    .to_owned(),
                revision_id: obj
                    .get("revisionId")
                    .and_then(Value::as_str)
                    .unwrap_or("rev-1")
                    .to_owned(),
            }
        };
        MeshEvent {
            event_id: obj
                .get("eventId")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("evt_{}_{}", now_ms(), seq)),
            origin_node_id,
            stream_epoch,
            seq,
            kind,
            affected_ids: Vec::new(),
            rev_epoch: opt_u64(obj, "revEpoch")?.unwrap_or(0),
            timestamp_ms: now_ms(),
        }
    };

    let seq_or_epoch = svc
        .publish_event(event.clone(), auth)
        .map_err(map_mesh_error)?;

    let mut pushed = Vec::new();
    if opt_bool(obj, "pushToPeers")?.unwrap_or(false) {
        let target_filter = obj.get("targetNodeId").and_then(Value::as_str);
        let peers = svc.discover_nodes(auth).map_err(map_mesh_error)?;
        for peer in peers {
            if let Some(tf) = target_filter
                && peer.node_id != tf
            {
                continue;
            }
            if peer.endpoint_url.is_some() {
                match svc
                    .push_events_to_node(&peer, std::slice::from_ref(&event), auth)
                    .await
                {
                    Ok(ack) => pushed.push(json!({ "nodeId": peer.node_id, "ack": ack })),
                    Err(e) => {
                        pushed.push(json!({ "nodeId": peer.node_id, "error": e.to_string() }))
                    }
                }
            }
        }
    }

    Ok(json!({
        "success": true,
        "seq": seq_or_epoch,
        "event": event,
        "pushed": pushed,
    }))
}

pub(super) fn handle_events_poll(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let origin = obj
        .get("originNodeId")
        .or_else(|| obj.get("fromNode"))
        .and_then(Value::as_str)
        .unwrap_or("local-node");
    let since_seq = opt_u64(obj, "sinceSeq")?
        .or(opt_u64(obj, "afterSeq")?)
        .unwrap_or(0);
    let m = svc.store().mesh_for(Some(&auth.tenant_id));
    let mut events = list_events_for_origin(&m, origin).map_err(map_mesh_error)?;
    events.retain(|e| e.seq > since_seq);
    let ckpt = EventCheckpoint::load(&m, origin).map_err(map_mesh_error)?;
    Ok(json!({
        "success": true,
        "originNodeId": origin,
        "contiguousSeq": ckpt.contiguous_seq,
        "events": events,
    }))
}

pub(super) fn handle_events_ack(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let origin = obj
        .get("originNodeId")
        .or_else(|| obj.get("fromNode"))
        .and_then(Value::as_str)
        .unwrap_or("local-node");
    let ack_seq = opt_u64(obj, "seq")?
        .or(opt_u64(obj, "ackedSeq")?)
        .unwrap_or(0);
    let m = svc.store().mesh_for(Some(&auth.tenant_id));
    let mut ckpt = EventCheckpoint::load(&m, origin).map_err(map_mesh_error)?;
    if ack_seq > ckpt.contiguous_seq {
        ckpt.contiguous_seq = ack_seq;
        ckpt.save(&m).map_err(map_mesh_error)?;
    }
    Ok(json!({
        "success": true,
        "originNodeId": origin,
        "contiguousSeq": ckpt.contiguous_seq,
    }))
}

pub(super) fn handle_team_research(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let team_id = obj
        .get("teamId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("team_{}", now_ms()));
    let goal = obj
        .get("goal")
        .and_then(Value::as_str)
        .unwrap_or("collaborative research")
        .to_owned();
    let packages: Vec<WorkPackage> =
        if let Some(arr) = obj.get("packages").and_then(Value::as_array) {
            let mut pkgs = Vec::with_capacity(arr.len());
            for item in arr {
                let pkg: WorkPackage = from_value_flex(item)
                    .map_err(|e| ApiError::invalid(format!("invalid WorkPackage: {e}")))?;
                pkgs.push(pkg);
            }
            pkgs
        } else {
            Vec::new()
        };
    let plan = svc
        .create_team_plan(auth, team_id, goal, packages)
        .map_err(map_mesh_error)?;
    Ok(json!({
        "success": true,
        "plan": plan,
    }))
}

pub(super) fn handle_team_tasks(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let m = svc.store().mesh_for(Some(&auth.tenant_id));
    if let Some(tid) = obj.get("teamId").and_then(Value::as_str) {
        let plan = load_team_plan(&m, tid).map_err(map_mesh_error)?;
        return Ok(json!({ "success": true, "plan": plan }));
    }
    let mut plans = Vec::new();
    for part in m
        .list_parts("mtm", &[])
        .map_err(|e| map_mesh_error(e.into()))?
    {
        if let Some(id) = part.first()
            && let Ok(plan) = load_team_plan(&m, id)
        {
            plans.push(plan);
        }
    }
    Ok(json!({ "success": true, "plans": plans }))
}

pub(super) fn handle_team_update(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let team_id = obj
        .get("teamId")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::invalid("team/update requires 'teamId'"))?;
    let pkg_id = obj
        .get("packageId")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::invalid("team/update requires 'packageId'"))?;
    let m = svc.store().mesh_for(Some(&auth.tenant_id));
    let mut plan = load_team_plan(&m, team_id).map_err(map_mesh_error)?;
    let pkg = plan
        .packages
        .iter_mut()
        .find(|p| p.package_id == pkg_id)
        .ok_or_else(|| {
            ApiError::new(ErrorCode::NotFound, format!("package '{pkg_id}' not found"))
        })?;
    if let Some(st_val) = obj.get("status") {
        pkg.status = from_value_flex::<WorkPackageStatus>(st_val)
            .map_err(|e| ApiError::invalid(format!("invalid WorkPackageStatus: {e}")))?;
    }
    if let Some(cid) = obj.get("conclusionId").and_then(Value::as_str) {
        pkg.conclusion_id = Some(cid.to_owned());
    }
    let bytes = serde_json::to_vec(&plan)
        .map_err(|e| ApiError::new(ErrorCode::Internal, format!("encode TeamPlan: {e}")))?;
    m.put_raw("mtm", &[team_id], &bytes)
        .map_err(|e| map_mesh_error(e.into()))?;
    Ok(json!({ "success": true, "plan": plan }))
}

pub(super) fn handle_team_synthesize(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let team_id = obj
        .get("teamId")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::invalid("team/synthesize requires 'teamId'"))?;
    let result = svc
        .synthesize_team_plan(auth, team_id)
        .map_err(map_mesh_error)?;
    Ok(json!({ "success": true, "synthesis": result }))
}

pub(super) fn handle_trust_tokens(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let m = svc.store().mesh_for(Some(&auth.tenant_id));
    let rev = RevocationList::load(&m).map_err(map_mesh_error)?;
    rev.ensure_not_revoked(&[&auth.tenant_id, &auth.actor_id])
        .map_err(map_mesh_error)?;

    if let Some(token_id) = obj.get("tokenId").and_then(Value::as_str) {
        let rec = json!({
            "tokenId": token_id,
            "tenantId": auth.tenant_id,
            "actorId": obj.get("actorId").and_then(Value::as_str).unwrap_or(&auth.actor_id),
            "scopes": obj.get("scopes").cloned().unwrap_or_else(|| json!(["*"])),
            "createdAtMs": now_ms(),
        });
        let bytes = serde_json::to_vec(&rec)
            .map_err(|e| ApiError::new(ErrorCode::Internal, format!("encode token: {e}")))?;
        m.put_raw("mtrust", &[token_id], &bytes)
            .map_err(|e| map_mesh_error(e.into()))?;
        return Ok(json!({ "success": true, "token": rec }));
    }

    let mut tokens = Vec::new();
    for part in m
        .list_parts("mtrust", &[])
        .map_err(|e| map_mesh_error(e.into()))?
    {
        if let Some(id) = part.first()
            && let Some(raw) = m
                .get_raw("mtrust", &[id])
                .map_err(|e| map_mesh_error(e.into()))?
            && let Ok(val) = serde_json::from_slice::<Value>(&raw)
        {
            tokens.push(val);
        }
    }
    Ok(json!({ "success": true, "tokens": tokens }))
}

pub(super) fn handle_trust_revoke(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let subject_id = obj
        .get("subjectId")
        .or_else(|| obj.get("nodeId"))
        .or_else(|| obj.get("tokenId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApiError::invalid("trust/revoke requires 'subjectId', 'nodeId', or 'tokenId'")
        })?;
    let reason = obj
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("revoked by policy");
    let epoch = svc
        .revoke_subject(auth, subject_id, reason)
        .map_err(map_mesh_error)?;
    Ok(json!({
        "success": true,
        "subjectId": subject_id,
        "revEpoch": epoch,
    }))
}

pub(super) fn handle_trust_audit(
    svc: &MeshService,
    auth: &TenantContext,
) -> Result<Value, ApiError> {
    let entries = svc.list_audits(auth).map_err(map_mesh_error)?;
    Ok(json!({
        "success": true,
        "audits": entries,
    }))
}

pub(super) fn handle_trust_aggregate(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let input: LeakageCheckInput = from_value_flex(&Value::Object(obj.clone()))
        .map_err(|e| ApiError::invalid(format!("invalid trust/aggregate input: {e}")))?;
    let outcome = svc
        .authorize_and_check_leakage(auth, &input)
        .map_err(map_mesh_error)?;
    Ok(json!({
        "success": true,
        "outcome": outcome,
    }))
}

pub(super) fn handle_learn_feedback(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let node_id = obj
        .get("nodeId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::invalid("learn/feedback requires 'nodeId'"))?;
    let success = opt_bool(obj, "success")?.unwrap_or(true);
    let rtt_ms = obj
        .get("rttMs")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(20.0);
    let m = svc.store().mesh_for(Some(&auth.tenant_id));
    let mut score = NodeCapabilityScore::load_or_new(&m, node_id).map_err(map_mesh_error)?;
    let changepoint = score.observe(success, rtt_ms, now_ms());
    score.save(&m).map_err(map_mesh_error)?;
    Ok(json!({
        "success": true,
        "changepoint": changepoint,
        "score": score,
    }))
}

pub(super) fn handle_learn_scores(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    if let Some(node_id) = obj.get("nodeId").and_then(Value::as_str) {
        let score = svc
            .node_capability_score(auth, node_id)
            .map_err(map_mesh_error)?;
        return Ok(json!({ "success": true, "score": score }));
    }
    let m = svc.store().mesh_for(Some(&auth.tenant_id));
    let mut ids = BTreeSet::new();
    for node in list_nodes(&m).map_err(map_mesh_error)? {
        ids.insert(node.node_id);
    }
    for part in m
        .list_parts("mlrn", &[])
        .map_err(|e| map_mesh_error(e.into()))?
    {
        if let Some(id) = part.first() {
            ids.insert(id.clone());
        }
    }
    let mut scores = Vec::with_capacity(ids.len());
    for id in ids {
        scores.push(
            svc.node_capability_score(auth, &id)
                .map_err(map_mesh_error)?,
        );
    }
    Ok(json!({
        "success": true,
        "scores": scores,
    }))
}
