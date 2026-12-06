//! Federated node discovery, adaptive selection, and partial-result querying (`mnod`).
//!
//! Strictly distinguishes `NodeAvailability::Unavailable | TimedOut | Denied` from absent evidence:
//! any unreachable/denied/budget-skipped node forces `partial = true` and preserves its status.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pagesift_graph::normalize_resource_key;
use pagesift_graph::resolve::EpistemicKind;
use pagesift_store::MeshStore;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::learn::NodeCapabilityScore;
use crate::match_align::{MatchCandidate, align_candidates};
use crate::trust::{
    AclPolicy, AntiLeakageGuard, ForwardedProvenance, LeakageAggregateItem, LeakageCheckInput,
    MIN_AGG_GROUP_SIZE, RevocationList, TenantContext,
};
use crate::{BoxFuture, ExecutionBudgetSnapshot, MeshConfig, MeshError};

/// [策略] 单节点查询默认延迟权重（每增加 100 ms RTT 效用分衰减约一半：1 / (1 + 0.01 * 100) = 0.5）。
pub const DEFAULT_LATENCY_WEIGHT: f64 = 0.01;

/// [策略] 联邦查询单节点默认超时兜底（5000 ms，当未显式提供 ExecutionBudget deadline 时使用）。
pub const DEFAULT_NODE_TIMEOUT_MS: u64 = 5000;

/// Availability status of a peer node during federated discovery/query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NodeAvailability {
    Available,
    Unavailable,
    Denied,
    TimedOut,
}

/// Federated peer node metadata persisted under `mnod\x1f{node_id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeDescriptor {
    pub node_id: String,
    #[serde(default)]
    pub endpoint_url: Option<String>,
    pub domains: BTreeSet<String>,
    pub freshness_ms: u64,
    pub acl_tenants: BTreeSet<String>,
    pub max_bundle_bytes: usize,
    pub avg_rtt_ms: u32,
    pub capability_version: u64,
    pub trust_tier: u8,
    pub revoked: bool,
}

impl NodeDescriptor {
    pub fn permits_tenant(&self, tenant_id: &str) -> bool {
        self.acl_tenants.contains("*") || self.acl_tenants.contains(tenant_id)
    }

    pub fn with_endpoint_url(mut self, endpoint_url: impl Into<String>) -> Self {
        let trimmed = endpoint_url.into().trim().to_owned();
        self.endpoint_url = (!trimmed.is_empty()).then_some(trimmed);
        self
    }
}

/// Single knowledge hit returned by a federated node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MatchedKnowledgeHit {
    pub hit_id: String,
    pub entity_id: String,
    pub field_name: String,
    pub value: Value,
    #[serde(default)]
    pub context_currency: Option<String>,
    pub source_url: String,
    #[serde(default)]
    pub origin_root: Option<String>,
    pub provenance: ForwardedProvenance,
    pub acl: AclPolicy,
    pub epistemic_kind: EpistemicKind,
    pub observed_at_ms: u64,
    #[serde(default)]
    pub valid_window_ms: Option<(u64, u64)>,
    pub relevance_score: f64,
}

/// Batch returned by [`MeshTransport::query_node`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeHitBatch {
    pub node_id: String,
    pub hits: Vec<MatchedKnowledgeHit>,
    pub rtt_ms: u32,
}

/// Request sent to `MeshProvider::federated_query`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FederatedQueryRequest {
    pub query_id: String,
    pub topic: String,
    pub domains: BTreeSet<String>,
    pub entities: Vec<String>,
    pub time_range: Option<(u64, u64)>,
    pub max_nodes: usize,
    pub max_freshness_ms: Option<u64>,
    pub is_aggregate: bool,
    pub budget: ExecutionBudgetSnapshot,
}

/// Response returned by `MeshProvider::federated_query`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FederatedQueryResponse {
    pub results: Vec<MatchedKnowledgeHit>,
    /// Explicit per-node availability: `Unavailable`/`TimedOut`/`Denied` MUST NOT be treated as empty evidence.
    pub node_statuses: Vec<(String, NodeAvailability)>,
    pub collapsed_origin_roots: usize,
    pub independent_origin_roots: Vec<String>,
    pub match_conflicts: usize,
    pub partial: bool,
}

/// Incremental bundle diff request for `MeshTransport::fetch_bundle`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleDiffRequest {
    pub bundle_id: String,
    pub known_units: BTreeMap<String, (u64, [u8; 32])>, // [协议] 32 字节 BLAKE3 摘要
    pub max_bytes: usize,
}

/// Acknowledgement returned by `MeshTransport::push_events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventAck {
    pub node_id: String,
    pub accepted_count: usize,
    pub high_water_seq: u64,
}

/// Asynchronous peer-to-peer transport abstraction.
pub trait MeshTransport: Send + Sync {
    fn query_node<'a>(
        &'a self,
        node: &'a NodeDescriptor,
        req: &'a FederatedQueryRequest,
        auth: &'a TenantContext,
    ) -> BoxFuture<'a, Result<NodeHitBatch, MeshError>>;

    fn fetch_bundle<'a>(
        &'a self,
        node: &'a NodeDescriptor,
        diff: &'a BundleDiffRequest,
        auth: &'a TenantContext,
    ) -> BoxFuture<'a, Result<Vec<u8>, MeshError>>;

    fn push_events<'a>(
        &'a self,
        node: &'a NodeDescriptor,
        events: &'a [crate::events::MeshEvent],
        auth: &'a TenantContext,
    ) -> BoxFuture<'a, Result<EventAck, MeshError>>;
}

/// Scriptable response behavior for [`InMemoryMeshTransport`].
#[derive(Debug, Clone)]
pub enum SimulatedNodeBehavior {
    Respond(NodeHitBatch),
    Unavailable(String),
    Denied(String),
    TimedOut { delay_ms: u64 },
}

/// Genuine in-memory multi-node transport for deterministic unit/integration verification.
#[derive(Default)]
pub struct InMemoryMeshTransport {
    node_responses: Mutex<BTreeMap<String, SimulatedNodeBehavior>>,
    bundles: Mutex<BTreeMap<String, Vec<u8>>>,
    pushed_events: Mutex<BTreeMap<String, Vec<crate::events::MeshEvent>>>,
}

impl InMemoryMeshTransport {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_node_behavior(&self, node_id: impl Into<String>, behavior: SimulatedNodeBehavior) {
        let mut guard = self
            .node_responses
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(node_id.into(), behavior);
    }

    pub fn set_bundle_frame(&self, bundle_id: impl Into<String>, frame: Vec<u8>) {
        let mut guard = self.bundles.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(bundle_id.into(), frame);
    }

    pub fn recorded_events(&self, node_id: &str) -> Vec<crate::events::MeshEvent> {
        let guard = self.pushed_events.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(node_id).cloned().unwrap_or_default()
    }
}

impl MeshTransport for InMemoryMeshTransport {
    fn query_node<'a>(
        &'a self,
        node: &'a NodeDescriptor,
        _req: &'a FederatedQueryRequest,
        _auth: &'a TenantContext,
    ) -> BoxFuture<'a, Result<NodeHitBatch, MeshError>> {
        let behavior = {
            let guard = self
                .node_responses
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.get(&node.node_id).cloned()
        };
        Box::pin(async move {
            match behavior {
                Some(SimulatedNodeBehavior::Respond(batch)) => Ok(batch),
                Some(SimulatedNodeBehavior::Unavailable(msg)) => Err(MeshError::Transport {
                    availability: NodeAvailability::Unavailable,
                    detail: msg,
                }),
                Some(SimulatedNodeBehavior::Denied(msg)) => Err(MeshError::Transport {
                    availability: NodeAvailability::Denied,
                    detail: msg,
                }),
                Some(SimulatedNodeBehavior::TimedOut { delay_ms }) => {
                    if delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                    Err(MeshError::Transport {
                        availability: NodeAvailability::TimedOut,
                        detail: format!("node '{}' timed out", node.node_id),
                    })
                }
                None => Ok(NodeHitBatch {
                    node_id: node.node_id.clone(),
                    hits: Vec::new(),
                    rtt_ms: node.avg_rtt_ms,
                }),
            }
        })
    }

    fn fetch_bundle<'a>(
        &'a self,
        _node: &'a NodeDescriptor,
        diff: &'a BundleDiffRequest,
        _auth: &'a TenantContext,
    ) -> BoxFuture<'a, Result<Vec<u8>, MeshError>> {
        let frame = {
            let guard = self.bundles.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(&diff.bundle_id).cloned()
        };
        Box::pin(async move {
            frame.ok_or_else(|| {
                MeshError::NotFound(format!("bundle '{}' not found", diff.bundle_id))
            })
        })
    }

    fn push_events<'a>(
        &'a self,
        node: &'a NodeDescriptor,
        events: &'a [crate::events::MeshEvent],
        _auth: &'a TenantContext,
    ) -> BoxFuture<'a, Result<EventAck, MeshError>> {
        let mut guard = self.pushed_events.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(node.node_id.clone()).or_default();
        entry.extend_from_slice(events);
        let high_water_seq = entry.iter().map(|e| e.seq).max().unwrap_or(0);
        let accepted_count = events.len();
        Box::pin(async move {
            Ok(EventAck {
                node_id: node.node_id.clone(),
                accepted_count,
                high_water_seq,
            })
        })
    }
}

pub fn register_node(store: &MeshStore<'_>, node: &NodeDescriptor) -> Result<(), MeshError> {
    let bytes = serde_json::to_vec(node)
        .map_err(|e| MeshError::Codec(format!("encode NodeDescriptor: {e}")))?;
    store.put_raw("mnod", &[&node.node_id], &bytes)?;
    Ok(())
}

pub fn list_nodes(store: &MeshStore<'_>) -> Result<Vec<NodeDescriptor>, MeshError> {
    let parts = store.list_parts("mnod", &[])?;
    let mut nodes = Vec::with_capacity(parts.len());
    for part in parts {
        if let Some(id) = part.first()
            && let Some(raw) = store.get_raw("mnod", &[id])?
        {
            let desc: NodeDescriptor = serde_json::from_slice(&raw)
                .map_err(|e| MeshError::Codec(format!("decode NodeDescriptor: {e}")))?;
            nodes.push(desc);
        }
    }
    Ok(nodes)
}

pub fn discover_authorized_nodes(
    store: &MeshStore<'_>,
    auth: &TenantContext,
) -> Result<Vec<NodeDescriptor>, MeshError> {
    crate::trust::validate_tenant_context(auth)?;
    let revocations = RevocationList::load(store)?;
    revocations.ensure_not_revoked(&[&auth.tenant_id, &auth.actor_id])?;
    let all = list_nodes(store)?;
    Ok(all
        .into_iter()
        .filter(|n| {
            !n.revoked
                && revocations.revoked_epoch(&n.node_id).is_none()
                && n.permits_tenant(&auth.tenant_id)
        })
        .collect())
}

pub(crate) type SelectedNodes = (Vec<NodeDescriptor>, Vec<(String, NodeAvailability)>);

pub(crate) fn select_top_nodes(
    store: &MeshStore<'_>,
    candidates: &[NodeDescriptor],
    req: &FederatedQueryRequest,
    latency_weight: f64,
) -> Result<SelectedNodes, MeshError> {
    let mut scored: Vec<(f64, NodeDescriptor)> = Vec::new();
    let mut pre_status: Vec<(String, NodeAvailability)> = Vec::new();

    for node in candidates {
        if let Some(max_fresh) = req.max_freshness_ms
            && node.freshness_ms > max_fresh
        {
            continue;
        }
        let domain_overlap = if req.domains.is_empty() {
            1.0
        } else {
            let hits = req.domains.intersection(&node.domains).count();
            if hits == 0 {
                continue;
            }
            hits as f64 / req.domains.len() as f64
        };
        let cap = NodeCapabilityScore::load_or_new(store, &node.node_id)?;
        let utility = domain_overlap * cap.utility(latency_weight, node.avg_rtt_ms);
        scored.push((utility, node.clone()));
    }

    scored.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.1.node_id.cmp(&b.1.node_id))
    });

    let limit = req.max_nodes.max(1).min(req.budget.max_cpu_threads.max(1));
    let mut selected = Vec::new();
    for (idx, (_, node)) in scored.into_iter().enumerate() {
        if idx < limit {
            selected.push(node);
        } else {
            pre_status.push((node.node_id, NodeAvailability::Unavailable));
        }
    }
    Ok((selected, pre_status))
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_federated_query(
    store_handle: &Arc<pagesift_store::Store>,
    transport: &Arc<dyn MeshTransport>,
    config: &MeshConfig,
    req: FederatedQueryRequest,
    auth: &TenantContext,
    now_ms: u64,
) -> Result<FederatedQueryResponse, MeshError> {
    execute_federated_query_locked(store_handle, transport, config, req, auth, now_ms, None).await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_federated_query_locked(
    store_handle: &Arc<pagesift_store::Store>,
    transport: &Arc<dyn MeshTransport>,
    config: &MeshConfig,
    req: FederatedQueryRequest,
    auth: &TenantContext,
    now_ms: u64,
    tenant_lock: Option<&Arc<Mutex<()>>>,
) -> Result<FederatedQueryResponse, MeshError> {
    crate::trust::validate_tenant_context(auth)?;
    let (all_nodes, revocations) = {
        let m = store_handle.mesh_for(Some(&auth.tenant_id));
        let rev = RevocationList::load(&m)?;
        rev.ensure_not_revoked(&[&auth.tenant_id, &auth.actor_id])?;
        (list_nodes(&m)?, rev)
    };

    let mut node_statuses = Vec::new();
    let mut partial = false;
    let mut eligible = Vec::new();
    for node in all_nodes {
        if node.revoked
            || revocations.revoked_epoch(&node.node_id).is_some()
            || !node.permits_tenant(&auth.tenant_id)
        {
            node_statuses.push((node.node_id, NodeAvailability::Denied));
            partial = true;
            continue;
        }
        eligible.push(node);
    }

    let (selected, budget_skipped) = {
        let m = store_handle.mesh_for(Some(&auth.tenant_id));
        select_top_nodes(&m, &eligible, &req, config.latency_weight)?
    };
    if !budget_skipped.is_empty() {
        partial = true;
        node_statuses.extend(budget_skipped);
    }

    let timeout_ms = req.budget.deadline_ms.unwrap_or(config.node_timeout_ms);
    let mut raw_hits: Vec<MatchedKnowledgeHit> = Vec::new();
    let mut observations: Vec<(String, bool, f64)> = Vec::new();

    for node in &selected {
        let started = Instant::now();
        let fut = transport.query_node(node, &req, auth);
        let outcome = tokio::time::timeout(Duration::from_millis(timeout_ms), fut).await;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        match outcome {
            Ok(Ok(batch)) => {
                node_statuses.push((node.node_id.clone(), NodeAvailability::Available));
                observations.push((
                    node.node_id.clone(),
                    true,
                    f64::from(batch.rtt_ms).max(elapsed_ms),
                ));
                for mut hit in batch.hits {
                    // Enforce non-transitive origin: if transport omitted origin, use queried node.
                    if hit.provenance.origin_node.is_empty() {
                        hit.provenance.origin_node = node.node_id.clone();
                    }
                    raw_hits.push(hit);
                }
            }
            Ok(Err(MeshError::Transport { availability, .. })) => {
                partial = true;
                node_statuses.push((node.node_id.clone(), availability));
                observations.push((node.node_id.clone(), false, elapsed_ms));
            }
            Ok(Err(MeshError::Revoked(_, _))) | Ok(Err(MeshError::Unauthorized(_))) => {
                partial = true;
                node_statuses.push((node.node_id.clone(), NodeAvailability::Denied));
                observations.push((node.node_id.clone(), false, elapsed_ms));
            }
            Ok(Err(_)) => {
                partial = true;
                node_statuses.push((node.node_id.clone(), NodeAvailability::Unavailable));
                observations.push((node.node_id.clone(), false, elapsed_ms));
            }
            Err(_) => {
                partial = true;
                node_statuses.push((node.node_id.clone(), NodeAvailability::TimedOut));
                observations.push((node.node_id.clone(), false, timeout_ms as f64));
            }
        }
    }

    // Update Learn capability scores and run AntiLeakageGuard + Match originRoot alignment.
    let m = store_handle.mesh_for(Some(&auth.tenant_id));
    let match_out = {
        let _guard = tenant_lock.map(|l| l.lock().unwrap_or_else(|e| e.into_inner()));
        for (node_id, ok, rtt) in observations {
            let mut score = NodeCapabilityScore::load_or_new(&m, &node_id)?;
            score.observe(ok, rtt, now_ms);
            score.save(&m)?;
        }

        let leakage_items: Vec<LeakageAggregateItem> = raw_hits
            .iter()
            .map(|h| LeakageAggregateItem {
                item_id: h.hit_id.clone(),
                acl: h.acl.clone(),
                provenance: h.provenance.clone(),
                payload_digest: normalize_resource_key(&h.source_url),
            })
            .collect();
        let guard_input = LeakageCheckInput {
            action: "federated_query".into(),
            target_node_id: None,
            is_aggregate_or_derived: req.is_aggregate,
            items: leakage_items,
        };
        let filtered = AntiLeakageGuard::filter_before_aggregate(
            auth,
            &revocations,
            &guard_input,
            config.min_agg_group_size.max(MIN_AGG_GROUP_SIZE),
        )?;
        let permitted: BTreeSet<&str> = filtered
            .permitted_item_ids
            .iter()
            .map(String::as_str)
            .collect();
        let kept_hits: Vec<MatchedKnowledgeHit> = raw_hits
            .into_iter()
            .filter(|h| permitted.contains(h.hit_id.as_str()))
            .collect();

        let candidates: Vec<MatchCandidate> = kept_hits
            .iter()
            .map(|h| MatchCandidate {
                candidate_id: h.hit_id.clone(),
                node_id: h.provenance.origin_node.clone(),
                entity_id: h.entity_id.clone(),
                field_name: h.field_name.clone(),
                value: h.value.clone(),
                context_currency: h.context_currency.clone(),
                source_url: h.source_url.clone(),
                origin_root: h.origin_root.clone(),
                valid_window_ms: h.valid_window_ms,
                aliases: Vec::new(),
            })
            .collect();
        let match_out = align_candidates(&m, &candidates, &[], &[], now_ms)?;
        (kept_hits, match_out)
    };
    let (kept_hits, match_out) = match_out;

    Ok(FederatedQueryResponse {
        results: kept_hits,
        node_statuses,
        collapsed_origin_roots: match_out.collapsed_origin_roots,
        independent_origin_roots: match_out.independent_origin_roots,
        match_conflicts: match_out.conflict_count,
        partial,
    })
}
