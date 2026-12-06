//! Unified 1.8 Mesh dispatcher and service wiring shared across Rust `Scraper`, HTTP `/v2/mesh`,
//! CLI, MCP, Cluster gateway, Python, Node.js, and C FFI.

mod bundle_match;
pub mod http_transport;
mod ops;

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

use pagesift_api::{ApiError, ErrorCode, PageBudget};
use pagesift_flow::ExecutionBudget;
use pagesift_graph::context::KnowledgeUnit;
use pagesift_graph::resolve::EpistemicKind;
use pagesift_mesh::bundle::DEFAULT_MAX_BUNDLE_BYTES;
use pagesift_mesh::link::{
    FederatedQueryRequest, MatchedKnowledgeHit, MeshTransport, NodeAvailability, NodeDescriptor,
    NodeHitBatch, list_nodes,
};
use pagesift_mesh::trust::{AclPolicy, ForwardedProvenance, RevocationList, TenantContext};
use pagesift_mesh::{ExecutionBudgetSnapshot, MeshConfig, MeshError, MeshProvider, MeshService};
use serde_json::{Map, Value, json};

use crate::context::validate::{opt_bool, opt_u64, opt_usize_bounded};
use crate::engine::Scraper;
use crate::graph::now_ms;

pub use http_transport::{HttpMeshTransport, HttpMeshTransportConfig};

/// [策略] 默认联邦查询最多访问 8 个对端节点。
const DEFAULT_MAX_FEDERATED_NODES: usize = 8;
/// [策略] 跨节点联邦查询跳数上限（防循环放大）。
const MAX_MESH_HOPS: u64 = 4;

/// Build a [`MeshService`] backed by `scraper`'s persistent store and [`HttpMeshTransport`].
pub fn build_mesh_service(
    scraper: &Scraper,
    config: MeshConfig,
) -> Result<Arc<MeshService>, ApiError> {
    build_mesh_service_with_hop(scraper, config, 1)
}

/// Build a [`MeshService`] carrying an explicit outbound hop count (`inbound_hop + 1`).
pub fn build_mesh_service_with_hop(
    scraper: &Scraper,
    config: MeshConfig,
    hop_count: u64,
) -> Result<Arc<MeshService>, ApiError> {
    let store = require_store(scraper, "mesh")?;
    let transport = HttpMeshTransport::from_scraper_with_hop(scraper, "local-node", hop_count)
        .map_err(map_mesh_error)?;
    Ok(Arc::new(MeshService::new(
        Arc::new(store.clone()),
        Arc::new(transport) as Arc<dyn MeshTransport>,
        config,
    )))
}

/// Build a [`MeshService`] using a custom [`MeshTransport`] (e.g., pre-configured peer bearer tokens).
pub fn build_mesh_service_with_transport(
    scraper: &Scraper,
    transport: Arc<dyn MeshTransport>,
    config: MeshConfig,
) -> Result<Arc<MeshService>, ApiError> {
    let store = require_store(scraper, "mesh")?;
    Ok(Arc::new(MeshService::new(
        Arc::new(store.clone()),
        transport,
        config,
    )))
}

/// Unified JSON-in / JSON-out Mesh dispatcher supporting `camelCase` and `snake_case` keys.
pub async fn dispatch(
    scraper: &Scraper,
    tenant: Option<&str>,
    raw_request: Value,
) -> Result<Value, ApiError> {
    dispatch_with_budget(scraper, tenant, raw_request, None).await
}

/// Unified JSON-in / JSON-out Mesh dispatcher with optional caller-level [`PageBudget`].
pub async fn dispatch_with_budget(
    scraper: &Scraper,
    tenant: Option<&str>,
    raw_request: Value,
    page_budget: Option<Arc<dyn PageBudget>>,
) -> Result<Value, ApiError> {
    let obj = normalize_top_level_keys(raw_request)?;
    let action_field = extract_action_str(&obj, "action")?;
    let op_field = extract_action_str(&obj, "op")?;
    if let (Some(a), Some(o)) = (&action_field, &op_field)
        && a != o
    {
        return Err(ApiError::invalid(format!(
            "conflicting 'action' ('{a}') and 'op' ('{o}') in mesh request"
        )));
    }
    let op = action_field
        .or(op_field)
        .unwrap_or_else(|| "link_discover".to_owned());

    let inbound_hop = opt_u64(&obj, "meshHop")?.unwrap_or(0);
    let svc = build_mesh_service_with_hop(
        scraper,
        MeshConfig::default(),
        inbound_hop.saturating_add(1),
    )?;
    let auth = extract_tenant_context(tenant, &obj)?;

    match op.as_str() {
        "link_peers" | "peers" => handle_link_peers(&svc, &auth, &obj),
        "link_peers_list" => handle_link_peers_list(&svc, &auth),
        "link_discover" | "discover" => handle_link_discover(scraper, &svc, &auth),
        "link_query" | "query" => handle_link_query(scraper, &svc, &auth, &obj, page_budget).await,
        "match_align" | "align" => bundle_match::handle_match_align(&svc, &auth, &obj),
        "match_unmerge" | "unmerge" | "unlink" => {
            bundle_match::handle_match_unmerge(&svc, &auth, &obj)
        }
        "match_entities" | "entities" => bundle_match::handle_match_entities(&svc, &auth),
        "bundle_export" | "export" => {
            bundle_match::handle_bundle_export(scraper, &svc, &auth, &obj)
        }
        "bundle_import" | "import" => bundle_match::handle_bundle_import(&svc, &auth, &obj),
        "bundle_verify" | "verify" => bundle_match::handle_bundle_verify(&svc, &auth, &obj),
        "memory_put" | "put" => ops::handle_memory_put(&svc, &auth, &obj),
        "memory_query" | "read" => ops::handle_memory_query(&svc, &auth, &obj),
        "memory_stats" | "stats" => ops::handle_memory_stats(&svc, &auth),
        "memory_evict" | "evict" => ops::handle_memory_evict(&svc, &auth, &obj),
        "events_subscribe" | "subscribe" => ops::handle_events_subscribe(&svc, &auth, &obj),
        "events_publish" | "publish" => ops::handle_events_publish(&svc, &auth, &obj).await,
        "events_poll" | "poll" | "consume" => ops::handle_events_poll(&svc, &auth, &obj),
        "events_ack" | "ack" => ops::handle_events_ack(&svc, &auth, &obj),
        "team_research" | "research" | "plan" => ops::handle_team_research(&svc, &auth, &obj),
        "team_tasks" | "tasks" => ops::handle_team_tasks(&svc, &auth, &obj),
        "team_update" | "update" => ops::handle_team_update(&svc, &auth, &obj),
        "team_synthesize" | "synthesize" => ops::handle_team_synthesize(&svc, &auth, &obj),
        "trust_tokens" | "tokens" => ops::handle_trust_tokens(&svc, &auth, &obj),
        "trust_revoke" | "revoke" => ops::handle_trust_revoke(&svc, &auth, &obj),
        "trust_audit" | "audit" => ops::handle_trust_audit(&svc, &auth),
        "trust_aggregate" | "aggregate" => ops::handle_trust_aggregate(&svc, &auth, &obj),
        "learn_feedback" | "feedback" => ops::handle_learn_feedback(&svc, &auth, &obj),
        "learn_scores" | "scores" => ops::handle_learn_scores(&svc, &auth, &obj),
        other => Err(ApiError::invalid(format!(
            "unsupported mesh operation '{other}'"
        ))),
    }
}

pub(crate) fn require_store<'a>(
    scraper: &'a Scraper,
    what: &str,
) -> Result<&'a pagesift_store::Store, ApiError> {
    scraper.store_ref().ok_or_else(|| {
        ApiError::unsupported(format!(
            "{what} requires a persistent store enabled on Scraper"
        ))
    })
}

pub(crate) fn map_mesh_error(err: MeshError) -> ApiError {
    match err {
        MeshError::Unauthorized(m) => ApiError::new(ErrorCode::Unauthorized, m),
        MeshError::Revoked(sub, ep) => ApiError::new(
            ErrorCode::Forbidden,
            format!("subject '{sub}' revoked at epoch {ep}"),
        ),
        MeshError::DerivedLeakageBlocked(m) => ApiError::new(ErrorCode::Forbidden, m),
        MeshError::IntegrityMismatch { expected, actual } => ApiError::new(
            ErrorCode::AssertionFailed,
            format!("bundle integrity mismatch: expected {expected}, got {actual}"),
        ),
        MeshError::SequenceGap {
            node_id,
            expected,
            actual,
        } => ApiError::new(
            ErrorCode::AssertionFailed,
            format!("event sequence gap from '{node_id}': expected {expected}, got {actual}"),
        ),
        MeshError::BudgetExhausted(m) => ApiError::new(ErrorCode::TooLarge, m),
        MeshError::Codec(m) | MeshError::InvalidInput(m) => ApiError::invalid(m),
        MeshError::NotFound(m) => ApiError::new(ErrorCode::NotFound, m),
        MeshError::Transport {
            availability,
            detail,
        } => match availability {
            NodeAvailability::Denied => ApiError::new(ErrorCode::Forbidden, detail),
            NodeAvailability::TimedOut => ApiError::new(ErrorCode::Timeout, detail),
            NodeAvailability::Unavailable | NodeAvailability::Available => {
                ApiError::new(ErrorCode::UpstreamError, detail)
            }
        },
        MeshError::Store(e) => ApiError::new(ErrorCode::Internal, format!("mesh store error: {e}")),
    }
}

fn extract_action_str(obj: &Map<String, Value>, key: &str) -> Result<Option<String>, ApiError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let norm = s.trim().to_ascii_lowercase().replace(['/', '.', '-'], "_");
            if norm.is_empty() {
                return Err(ApiError::invalid(format!("'{key}' must not be empty")));
            }
            Ok(Some(norm))
        }
        Some(_) => Err(ApiError::invalid(format!("'{key}' must be a string"))),
    }
}

pub(crate) fn extract_tenant_context(
    tenant: Option<&str>,
    obj: &Map<String, Value>,
) -> Result<TenantContext, ApiError> {
    if let Some(auth_val) = obj.get("auth")
        && let Ok(mut ctx) = from_value_flex::<TenantContext>(auth_val)
    {
        if let Some(t) = tenant.filter(|t| !t.is_empty()) {
            ctx.tenant_id = t.to_owned();
        }
        if ctx.actor_id.trim().is_empty() {
            ctx.actor_id = "caller".to_owned();
        }
        return Ok(ctx);
    }

    let tenant_id = tenant
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            obj.get("tenantId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "default".to_owned());

    let actor_id = obj
        .get("actorId")
        .or_else(|| obj.get("agentId"))
        .or_else(|| obj.get("callerId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("caller")
        .to_owned();

    let clearance = opt_u64(obj, "clearance")?
        .unwrap_or(5)
        .min(u64::from(u8::MAX)) as u8;

    let mut scopes = BTreeSet::new();
    if let Some(arr) = obj
        .get("allowedScopes")
        .or_else(|| obj.get("scopes"))
        .and_then(Value::as_array)
    {
        for item in arr {
            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                scopes.insert(s.to_owned());
            }
        }
    }
    if scopes.is_empty() {
        scopes.insert("*".to_owned());
    }
    let allow_derived_export = opt_bool(obj, "allowDerivedExport")?.unwrap_or(true);
    Ok(TenantContext::new(
        tenant_id,
        actor_id,
        clearance,
        scopes,
        allow_derived_export,
    ))
}

fn handle_link_peers_list(svc: &MeshService, auth: &TenantContext) -> Result<Value, ApiError> {
    let nodes = svc.discover_nodes(auth).map_err(map_mesh_error)?;
    Ok(json!({
        "success": true,
        "peers": nodes,
        "nodes": nodes,
    }))
}

fn handle_link_peers(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    if obj.get("nodeId").is_none() && obj.get("node").is_none() {
        return handle_link_peers_list(svc, auth);
    }

    let mut node: NodeDescriptor = if let Some(n) = obj.get("node") {
        from_value_flex(n)
            .map_err(|e| ApiError::invalid(format!("invalid 'node' descriptor: {e}")))?
    } else {
        let node_id = obj
            .get("nodeId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ApiError::invalid("link/peers requires non-empty 'nodeId'"))?
            .to_owned();
        let endpoint_url = obj
            .get("endpointUrl")
            .or_else(|| obj.get("endpoint"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let domains: BTreeSet<String> = obj
            .get("domains")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let mut acl_tenants: BTreeSet<String> = obj
            .get("aclTenants")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if acl_tenants.is_empty() {
            acl_tenants.insert(auth.tenant_id.clone());
        }
        NodeDescriptor {
            node_id,
            endpoint_url,
            domains,
            freshness_ms: opt_u64(obj, "freshnessMs")?.unwrap_or(1_000).max(1),
            acl_tenants,
            max_bundle_bytes: opt_usize_bounded(
                obj,
                "maxBundleBytes",
                1024,
                DEFAULT_MAX_BUNDLE_BYTES,
            )?
            .unwrap_or(DEFAULT_MAX_BUNDLE_BYTES),
            avg_rtt_ms: opt_u64(obj, "avgRttMs")?
                .unwrap_or(25)
                .min(u64::from(u32::MAX)) as u32,
            capability_version: opt_u64(obj, "capabilityVersion")?.unwrap_or(1),
            trust_tier: opt_u64(obj, "trustTier")?
                .unwrap_or(5)
                .min(u64::from(u8::MAX)) as u8,
            revoked: opt_bool(obj, "revoked")?.unwrap_or(false),
        }
    };

    if let Some(raw_ep) = node.endpoint_url.as_deref() {
        let trimmed = raw_ep.trim();
        if trimmed.is_empty() {
            node.endpoint_url = None;
        } else {
            let parsed = pagesift_net::Url::parse(trimmed)
                .map_err(|_| ApiError::invalid(format!("invalid peer endpoint URL '{trimmed}'")))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(ApiError::invalid(format!(
                    "peer endpoint must use http or https scheme, got '{}'",
                    parsed.scheme()
                )));
            }
            node.endpoint_url = Some(trimmed.to_owned());
        }
    }

    svc.register_node(auth, node.clone())
        .map_err(map_mesh_error)?;
    Ok(json!({
        "success": true,
        "peer": node,
    }))
}

fn handle_link_discover(
    scraper: &Scraper,
    svc: &MeshService,
    auth: &TenantContext,
) -> Result<Value, ApiError> {
    let peers = svc.discover_nodes(auth).map_err(map_mesh_error)?;
    let (doc_count, unit_count) = ops::count_local_corpus(scraper, &auth.tenant_id);
    let mut nodes: Vec<Value> = peers
        .iter()
        .map(|p| {
            json!({
                "nodeId": p.node_id,
                "endpointUrl": p.endpoint_url,
                "domains": p.domains,
                "freshnessMs": p.freshness_ms.max(1),
                "accessPolicy": {
                    "aclTenants": p.acl_tenants,
                    "trustTier": p.trust_tier,
                },
                "docCount": doc_count.max(1),
                "unitCount": unit_count.max(1),
                "avgRttMs": p.avg_rtt_ms,
                "capabilityVersion": p.capability_version,
            })
        })
        .collect();

    if !peers.iter().any(|p| p.node_id == "local-node") {
        nodes.push(json!({
            "nodeId": "local-node",
            "domains": [],
            "freshnessMs": 1_000,
            "accessPolicy": {
                "aclTenants": [auth.tenant_id],
                "trustTier": 10,
            },
            "docCount": doc_count,
            "unitCount": unit_count,
        }));
    }

    Ok(json!({
        "success": true,
        "nodes": nodes,
        "peers": peers,
    }))
}

async fn handle_link_query(
    scraper: &Scraper,
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
    page_budget: Option<Arc<dyn PageBudget>>,
) -> Result<Value, ApiError> {
    let started = Instant::now();
    let topic = obj
        .get("topic")
        .or_else(|| obj.get("query"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::invalid("link/query requires non-empty 'query' or 'topic'"))?
        .to_owned();

    let mut domains = BTreeSet::new();
    if let Some(d) = obj.get("domain").and_then(Value::as_str)
        && !d.trim().is_empty()
    {
        domains.insert(d.trim().to_owned());
    }
    if let Some(arr) = obj.get("domains").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                domains.insert(s.to_owned());
            }
        }
    }
    let entities: Vec<String> = obj
        .get("entities")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let mesh_hop = opt_u64(obj, "meshHop")?.unwrap_or(0);
    let max_hops = opt_u64(obj, "maxHops")?.unwrap_or(2).min(MAX_MESH_HOPS);
    let wire_mode = obj
        .get("wireMode")
        .and_then(Value::as_str)
        .is_some_and(|w| w == "mesh_transport");

    // Enforce revocation barrier up-front for both wire and API callers.
    {
        let m = svc.store().mesh_for(Some(&auth.tenant_id));
        let rev = RevocationList::load(&m).map_err(map_mesh_error)?;
        rev.ensure_not_revoked(&[&auth.tenant_id, &auth.actor_id])
            .map_err(map_mesh_error)?;
    }

    let local_hits = ops::search_local_hits(scraper, svc, auth, &topic, &entities)?;

    // Remote peer responding to HttpMeshTransport::query_node: answer with local hits ONLY (no loop!).
    if wire_mode {
        let rtt_ms = started.elapsed().as_millis().min(u32::MAX as u128) as u32;
        let batch = NodeHitBatch {
            node_id: "local-node".to_owned(),
            hits: local_hits,
            rtt_ms,
        };
        return serde_json::to_value(batch)
            .map_err(|e| ApiError::new(ErrorCode::Internal, format!("encode NodeHitBatch: {e}")));
    }

    let deadline_ms = opt_u64(obj, "deadlineMs")?;
    let max_nodes =
        opt_usize_bounded(obj, "maxNodes", 1, 64)?.unwrap_or(DEFAULT_MAX_FEDERATED_NODES);
    let is_aggregate = opt_bool(obj, "isAggregate")?.unwrap_or(false);
    let require_remote = opt_bool(obj, "requireRemote")?.unwrap_or(false);
    let query_id = obj
        .get("queryId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("mq_{}", now_ms()));

    let mut budget = ExecutionBudgetSnapshot::from_flow_budget(ExecutionBudget::default());
    if let Some(dl) = deadline_ms {
        budget.deadline_ms = Some(dl.max(50));
    }

    let mut all_hits = local_hits;
    let mut queried_nodes = vec!["local-node".to_owned()];
    let mut unavailable_nodes = Vec::new();
    let mut node_statuses = Vec::new();
    let mut partial = false;
    let mut collapsed_origin_roots = 0usize;
    let mut independent_origin_roots = Vec::new();
    let mut match_conflicts = 0usize;
    let mut queried_remote_nodes = 0usize;

    let registered = {
        let m = svc.store().mesh_for(Some(&auth.tenant_id));
        list_nodes(&m).map_err(map_mesh_error)?
    };
    if mesh_hop < max_hops && !registered.is_empty() {
        let lease = if let Some(pb) = &page_budget {
            Some(pb.reserve().await?)
        } else {
            None
        };
        let req = FederatedQueryRequest {
            query_id,
            topic: topic.clone(),
            domains,
            entities,
            time_range: None,
            max_nodes,
            max_freshness_ms: opt_u64(obj, "maxFreshnessMs")?,
            is_aggregate,
            budget,
        };
        let remote = match svc.federated_query(req, auth).await {
            Ok(r) => {
                if let Some(l) = lease {
                    l.commit().await;
                }
                r
            }
            Err(e) => {
                drop(lease);
                return Err(map_mesh_error(e));
            }
        };
        partial = remote.partial;
        collapsed_origin_roots = remote.collapsed_origin_roots;
        independent_origin_roots = remote.independent_origin_roots;
        match_conflicts = remote.match_conflicts;
        for (nid, avail) in &remote.node_statuses {
            queried_remote_nodes += 1;
            if !queried_nodes.contains(nid) {
                queried_nodes.push(nid.clone());
            }
            if *avail != NodeAvailability::Available {
                unavailable_nodes.push(nid.clone());
            }
        }
        node_statuses = remote.node_statuses;
        all_hits.extend(remote.results);
    }

    if require_remote && queried_remote_nodes > 0 && unavailable_nodes.len() == queried_remote_nodes
    {
        partial = true;
    }
    let status = if partial { "partial" } else { "ok" };

    Ok(json!({
        "success": true,
        "status": status,
        "partial": partial,
        "absent": false,
        "queriedNodes": queried_nodes,
        "visitedNodes": queried_nodes,
        "queriedRemoteNodes": queried_remote_nodes,
        "unavailableNodes": unavailable_nodes,
        "failedPeers": unavailable_nodes,
        "nodeStatuses": node_statuses,
        "results": all_hits,
        "collapsedOriginRoots": collapsed_origin_roots,
        "independentOriginRoots": independent_origin_roots,
        "matchConflicts": match_conflicts,
    }))
}

pub(crate) fn hit_from_unit(
    unit: &KnowledgeUnit,
    tenant_id: &str,
    relevance_score: f64,
) -> MatchedKnowledgeHit {
    let entity_id = unit
        .entity_anchors
        .first()
        .cloned()
        .unwrap_or_else(|| unit.unit_id.clone());
    MatchedKnowledgeHit {
        hit_id: unit.unit_id.clone(),
        entity_id,
        field_name: "text".to_owned(),
        value: Value::String(unit.text.clone()),
        context_currency: None,
        source_url: unit.location.source_url.clone(),
        origin_root: Some(unit.origin_root.clone()),
        provenance: ForwardedProvenance {
            origin_node: "local-node".to_owned(),
            forwarder_node: None,
            origin_trust_tier: 8,
            forwarder_trust_tier: 8,
        },
        acl: AclPolicy::open_for_tenant(tenant_id),
        epistemic_kind: EpistemicKind::SourceClaim,
        observed_at_ms: unit.observed_at_ms,
        valid_window_ms: None,
        relevance_score,
    }
}

/// Normalize ONLY top-level JSON keys from `snake_case` to `camelCase`, leaving nested typed
/// structs (whose serde schema is `snake_case`) and user-defined maps (`payload`, `known_units`,
/// `inputs`) completely intact.
pub(crate) fn normalize_top_level_keys(raw: Value) -> Result<Map<String, Value>, ApiError> {
    let Value::Object(map) = raw else {
        return Err(ApiError::invalid("request body must be a JSON object"));
    };
    let mut out = Map::with_capacity(map.len());
    for (k, v) in map {
        let camel = to_camel_key(&k);
        if k == camel || !out.contains_key(&camel) {
            out.insert(camel, v);
        }
    }
    Ok(out)
}

/// Deserialize a typed Rust struct (`snake_case` serde schema) from either `snake_case` or
/// `camelCase` JSON without mutating already-`snake_case` user maps.
pub(crate) fn from_value_flex<T: serde::de::DeserializeOwned>(
    val: &Value,
) -> Result<T, serde_json::Error> {
    if let Ok(parsed) = serde_json::from_value::<T>(val.clone()) {
        return Ok(parsed);
    }
    serde_json::from_value::<T>(keys_to_snake(val))
}

pub(crate) fn to_camel_key(key: &str) -> String {
    if !key.contains('_') {
        return key.to_owned();
    }
    let mut out = String::with_capacity(key.len());
    let mut upper_next = false;
    for ch in key.chars() {
        if ch == '_' {
            if !out.is_empty() {
                upper_next = true;
            }
        } else if upper_next {
            out.extend(ch.to_uppercase());
            upper_next = false;
        } else {
            out.push(ch);
        }
    }
    out
}

pub(crate) fn to_snake_key(key: &str) -> String {
    let has_lower = key.bytes().any(|b| b.is_ascii_lowercase());
    let has_upper = key.bytes().any(|b| b.is_ascii_uppercase());
    if !has_lower || !has_upper {
        return key.to_owned();
    }
    let mut out = String::with_capacity(key.len() + 4);
    for (i, ch) in key.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i > 0 && !out.ends_with('_') {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

fn keys_to_snake(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                let snake = to_snake_key(k);
                // Preserve arbitrary user-defined map keys inside opaque payload/unit-digest/override maps.
                let child = if matches!(
                    snake.as_str(),
                    "payload" | "known_units" | "metadata" | "overrides" | "output_summary"
                ) {
                    v.clone()
                } else {
                    keys_to_snake(v)
                };
                if k == &snake || !out.contains_key(&snake) {
                    out.insert(snake, child);
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(keys_to_snake).collect()),
        other => other.clone(),
    }
}
