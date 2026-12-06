#![forbid(unsafe_code)]

//! PageSift 1.8 Mesh — Federated Knowledge & Multi-Agent Research Infrastructure.
//!
//! Built atop `pagesift-store` (`ns::RESOLVE = 15`, prefix `'m'`), `pagesift-compress` (`yolowzstd`),
//! `pagesift-graph`, `pagesift-stat`, and `pagesift-flow::ExecutionBudget`.

pub mod bundle;
pub mod events;
pub mod learn;
pub mod link;
pub mod match_align;
pub mod memory;
pub mod team;
pub mod trust;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use pagesift_flow::ExecutionBudget;
use pagesift_graph::model::DocNode;
use pagesift_graph::provenance::ProvenanceEdge;
use pagesift_store::Store;
use serde::{Deserialize, Serialize};

use crate::bundle::{
    BundleExportSpec, BundleImportReport, DEFAULT_BUNDLE_COMPRESS_LEVEL, DEFAULT_MAX_BUNDLE_BYTES,
    EncodedBundle, export_bundle, import_bundle,
};
use crate::events::{EventConsumeReport, MeshEvent, consume_event_batch, publish_local_event};
use crate::learn::NodeCapabilityScore;
use crate::link::{
    BundleDiffRequest, DEFAULT_LATENCY_WEIGHT, DEFAULT_NODE_TIMEOUT_MS, EventAck,
    FederatedQueryRequest, FederatedQueryResponse, MeshTransport, NodeDescriptor,
    discover_authorized_nodes, execute_federated_query_locked, register_node,
};
use crate::match_align::{
    EntityMatchLink, MatchCandidate, MatchOutcome, align_candidates, unlink_match,
};
use crate::memory::{
    DEFAULT_MEMORY_CAPACITY_BYTES, GatedMemoryRead, MemoryEntry, MemoryEvictionReport,
    put_memory_with_budget, read_authorized_memory,
};
use crate::team::{
    DEFAULT_JACCARD_OVERLAP_THRESHOLD, TeamPlan, TeamSynthesisResult, WorkPackage,
    create_and_dedup_team_plan, synthesize_team_plan,
};
use crate::trust::{
    AuditEntry, LeakageCheckInput, LeakageFilterOutcome, MIN_AGG_GROUP_SIZE, RevocationList,
    TenantContext, authorize_and_check_leakage, list_audits, validate_tenant_context,
};

/// Boxed future alias matching `pagesift-api` / `pagesift-engine` without adding `async-trait`.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Serializable snapshot of `pagesift_flow::ExecutionBudget`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionBudgetSnapshot {
    pub max_cpu_threads: usize,
    pub memory_cap_bytes: usize,
    pub gpu_vram_cap_bytes: usize,
    pub deadline_ms: Option<u64>,
}

impl Default for ExecutionBudgetSnapshot {
    fn default() -> Self {
        Self::from(ExecutionBudget::default())
    }
}

impl ExecutionBudgetSnapshot {
    pub fn from_flow_budget(budget: ExecutionBudget) -> Self {
        Self::from(budget)
    }

    pub fn to_flow_budget(self) -> ExecutionBudget {
        ExecutionBudget::from(self)
    }
}

impl From<ExecutionBudget> for ExecutionBudgetSnapshot {
    fn from(b: ExecutionBudget) -> Self {
        Self {
            max_cpu_threads: b.max_cpu_threads.max(1),
            memory_cap_bytes: b.memory_cap_bytes,
            gpu_vram_cap_bytes: b.gpu_vram_cap_bytes,
            deadline_ms: b.deadline_ms,
        }
    }
}

impl From<ExecutionBudgetSnapshot> for ExecutionBudget {
    fn from(s: ExecutionBudgetSnapshot) -> Self {
        let mut b =
            ExecutionBudget::cpu_only(s.max_cpu_threads.max(1), s.memory_cap_bytes, s.deadline_ms);
        b.gpu_vram_cap_bytes = s.gpu_vram_cap_bytes;
        b
    }
}

/// Configuration for [`MeshService`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeshConfig {
    pub latency_weight: f64,
    pub node_timeout_ms: u64,
    pub min_agg_group_size: usize,
    pub max_bundle_bytes: usize,
    pub bundle_compress_level: i32,
    pub memory_capacity_bytes: usize,
    pub team_jaccard_threshold: f64,
}

impl Default for MeshConfig {
    fn default() -> Self {
        Self {
            latency_weight: DEFAULT_LATENCY_WEIGHT,
            node_timeout_ms: DEFAULT_NODE_TIMEOUT_MS,
            min_agg_group_size: MIN_AGG_GROUP_SIZE,
            max_bundle_bytes: DEFAULT_MAX_BUNDLE_BYTES,
            bundle_compress_level: DEFAULT_BUNDLE_COMPRESS_LEVEL,
            memory_capacity_bytes: DEFAULT_MEMORY_CAPACITY_BYTES,
            team_jaccard_threshold: DEFAULT_JACCARD_OVERLAP_THRESHOLD,
        }
    }
}

/// Unified error type for 1.8 Mesh operations.
#[derive(Debug, thiserror::Error)]
pub enum MeshError {
    #[error("unauthorized tenant or actor: {0}")]
    Unauthorized(String),
    #[error("access revoked for subject '{0}' at epoch {1}")]
    Revoked(String, u64),
    #[error("derived leakage blocked: {0}")]
    DerivedLeakageBlocked(String),
    #[error("bundle integrity mismatch: expected {expected}, got {actual}")]
    IntegrityMismatch { expected: String, actual: String },
    #[error("out-of-order gap from '{node_id}': expected seq {expected}, got {actual}")]
    SequenceGap {
        node_id: String,
        expected: u64,
        actual: u64,
    },
    #[error("budget exhausted: {0}")]
    BudgetExhausted(String),
    #[error("codec/compression error: {0}")]
    Codec(String),
    #[error("transport failure ({availability:?}): {detail}")]
    Transport {
        availability: link::NodeAvailability,
        detail: String,
    },
    #[error("invalid mesh input: {0}")]
    InvalidInput(String),
    #[error("mesh entity not found: {0}")]
    NotFound(String),
    #[error("store error: {0}")]
    Store(#[from] pagesift_store::Error),
}

/// Core 1.8 Mesh service interface.
pub trait MeshProvider: Send + Sync {
    fn discover_nodes(&self, auth: &TenantContext) -> Result<Vec<NodeDescriptor>, MeshError>;

    fn federated_query<'a>(
        &'a self,
        req: FederatedQueryRequest,
        auth: &'a TenantContext,
    ) -> BoxFuture<'a, Result<FederatedQueryResponse, MeshError>>;

    fn match_entities(
        &self,
        items: &[MatchCandidate],
        auth: &TenantContext,
    ) -> Result<MatchOutcome, MeshError>;

    fn export_bundle(
        &self,
        spec: BundleExportSpec,
        auth: &TenantContext,
    ) -> Result<EncodedBundle, MeshError>;

    fn import_bundle(
        &self,
        bytes: &[u8],
        auth: &TenantContext,
        budget: &ExecutionBudgetSnapshot,
    ) -> Result<BundleImportReport, MeshError>;

    fn publish_event(&self, event: MeshEvent, auth: &TenantContext) -> Result<u64, MeshError>;

    fn consume_events(
        &self,
        from_node: &str,
        batch: Vec<MeshEvent>,
        auth: &TenantContext,
    ) -> Result<EventConsumeReport, MeshError>;

    fn authorize_and_check_leakage(
        &self,
        auth: &TenantContext,
        req: &LeakageCheckInput,
    ) -> Result<LeakageFilterOutcome, MeshError>;
}

/// Persistent, budget-bounded, multi-tenant 1.8 Mesh service.
pub struct MeshService {
    store: Arc<Store>,
    transport: Arc<dyn MeshTransport>,
    config: MeshConfig,
    tenant_locks: Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
}

impl MeshService {
    pub fn new(store: Arc<Store>, transport: Arc<dyn MeshTransport>, config: MeshConfig) -> Self {
        Self {
            store,
            transport,
            config,
            tenant_locks: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    pub fn config(&self) -> &MeshConfig {
        &self.config
    }

    fn tenant_lock(&self, tenant_id: &str) -> Arc<Mutex<()>> {
        let mut guard = self.tenant_locks.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .entry(tenant_id.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64)
    }

    pub fn register_node(
        &self,
        auth: &TenantContext,
        node: NodeDescriptor,
    ) -> Result<(), MeshError> {
        validate_tenant_context(auth)?;
        let lock = self.tenant_lock(&auth.tenant_id);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let m = self.store.mesh_for(Some(&auth.tenant_id));
        let rev = RevocationList::load(&m)?;
        rev.ensure_not_revoked(&[&auth.tenant_id, &auth.actor_id, &node.node_id])?;
        register_node(&m, &node)
    }

    pub fn revoke_subject(
        &self,
        auth: &TenantContext,
        subject_id: &str,
        reason: &str,
    ) -> Result<u64, MeshError> {
        validate_tenant_context(auth)?;
        let lock = self.tenant_lock(&auth.tenant_id);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let m = self.store.mesh_for(Some(&auth.tenant_id));
        let mut rev = RevocationList::load(&m)?;
        let epoch = rev.revoke(subject_id, reason, Self::now_ms());
        rev.save(&m)?;
        trust::record_audit(
            &m,
            auth,
            "revoke_subject",
            true,
            &format!("subject={subject_id} epoch={epoch} reason={reason}"),
            Self::now_ms(),
        )?;
        Ok(epoch)
    }

    pub fn match_entities_with_lineage(
        &self,
        items: &[MatchCandidate],
        nodes: &[DocNode],
        provenance: &[ProvenanceEdge],
        auth: &TenantContext,
    ) -> Result<MatchOutcome, MeshError> {
        validate_tenant_context(auth)?;
        let lock = self.tenant_lock(&auth.tenant_id);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let m = self.store.mesh_for(Some(&auth.tenant_id));
        let rev = RevocationList::load(&m)?;
        rev.ensure_not_revoked(&[&auth.tenant_id, &auth.actor_id])?;
        align_candidates(&m, items, nodes, provenance, Self::now_ms())
    }

    pub fn unlink_match(
        &self,
        auth: &TenantContext,
        match_id: &str,
    ) -> Result<EntityMatchLink, MeshError> {
        validate_tenant_context(auth)?;
        let lock = self.tenant_lock(&auth.tenant_id);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let m = self.store.mesh_for(Some(&auth.tenant_id));
        unlink_match(&m, match_id)
    }

    pub fn put_memory(
        &self,
        auth: &TenantContext,
        entry: MemoryEntry,
    ) -> Result<MemoryEvictionReport, MeshError> {
        validate_tenant_context(auth)?;
        let lock = self.tenant_lock(&auth.tenant_id);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let m = self.store.mesh_for(Some(&auth.tenant_id));
        let rev = RevocationList::load(&m)?;
        rev.ensure_not_revoked(&[&auth.tenant_id, &auth.actor_id, &entry.origin_node])?;
        put_memory_with_budget(&m, entry, self.config.memory_capacity_bytes, Self::now_ms())
    }

    pub fn read_memory(
        &self,
        auth: &TenantContext,
        required_entity: Option<&str>,
        now_ms: u64,
    ) -> Result<Vec<GatedMemoryRead>, MeshError> {
        validate_tenant_context(auth)?;
        let lock = self.tenant_lock(&auth.tenant_id);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let m = self.store.mesh_for(Some(&auth.tenant_id));
        read_authorized_memory(&m, auth, required_entity, now_ms)
    }

    pub fn create_team_plan(
        &self,
        auth: &TenantContext,
        team_id: impl Into<String>,
        goal: impl Into<String>,
        packages: Vec<WorkPackage>,
    ) -> Result<TeamPlan, MeshError> {
        validate_tenant_context(auth)?;
        let lock = self.tenant_lock(&auth.tenant_id);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let m = self.store.mesh_for(Some(&auth.tenant_id));
        create_and_dedup_team_plan(
            &m,
            team_id,
            goal,
            packages,
            self.config.team_jaccard_threshold,
            auth,
            Self::now_ms(),
        )
    }

    pub fn synthesize_team_plan(
        &self,
        auth: &TenantContext,
        team_id: &str,
    ) -> Result<TeamSynthesisResult, MeshError> {
        validate_tenant_context(auth)?;
        let lock = self.tenant_lock(&auth.tenant_id);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let m = self.store.mesh_for(Some(&auth.tenant_id));
        synthesize_team_plan(
            &m,
            team_id,
            auth,
            self.config.min_agg_group_size,
            Self::now_ms(),
        )
    }

    pub fn node_capability_score(
        &self,
        auth: &TenantContext,
        node_id: &str,
    ) -> Result<NodeCapabilityScore, MeshError> {
        validate_tenant_context(auth)?;
        let m = self.store.mesh_for(Some(&auth.tenant_id));
        NodeCapabilityScore::load_or_new(&m, node_id)
    }

    pub fn list_audits(&self, auth: &TenantContext) -> Result<Vec<AuditEntry>, MeshError> {
        validate_tenant_context(auth)?;
        let m = self.store.mesh_for(Some(&auth.tenant_id));
        list_audits(&m)
    }

    pub async fn push_events_to_node(
        &self,
        node: &NodeDescriptor,
        events: &[MeshEvent],
        auth: &TenantContext,
    ) -> Result<EventAck, MeshError> {
        validate_tenant_context(auth)?;
        {
            let m = self.store.mesh_for(Some(&auth.tenant_id));
            let rev = RevocationList::load(&m)?;
            rev.ensure_not_revoked(&[&auth.tenant_id, &auth.actor_id, &node.node_id])?;
        }
        self.transport.push_events(node, events, auth).await
    }

    pub async fn fetch_and_import_bundle(
        &self,
        node: &NodeDescriptor,
        diff: &BundleDiffRequest,
        auth: &TenantContext,
        budget: &ExecutionBudgetSnapshot,
    ) -> Result<BundleImportReport, MeshError> {
        validate_tenant_context(auth)?;
        {
            let m = self.store.mesh_for(Some(&auth.tenant_id));
            let rev = RevocationList::load(&m)?;
            rev.ensure_not_revoked(&[&auth.tenant_id, &auth.actor_id, &node.node_id])?;
        }
        let frame = self.transport.fetch_bundle(node, diff, auth).await?;
        self.import_bundle(&frame, auth, budget)
    }
}

impl MeshProvider for MeshService {
    fn discover_nodes(&self, auth: &TenantContext) -> Result<Vec<NodeDescriptor>, MeshError> {
        validate_tenant_context(auth)?;
        let m = self.store.mesh_for(Some(&auth.tenant_id));
        discover_authorized_nodes(&m, auth)
    }

    fn federated_query<'a>(
        &'a self,
        req: FederatedQueryRequest,
        auth: &'a TenantContext,
    ) -> BoxFuture<'a, Result<FederatedQueryResponse, MeshError>> {
        Box::pin(async move {
            validate_tenant_context(auth)?;
            let tenant_lock = self.tenant_lock(&auth.tenant_id);
            execute_federated_query_locked(
                &self.store,
                &self.transport,
                &self.config,
                req,
                auth,
                Self::now_ms(),
                Some(&tenant_lock),
            )
            .await
        })
    }

    fn match_entities(
        &self,
        items: &[MatchCandidate],
        auth: &TenantContext,
    ) -> Result<MatchOutcome, MeshError> {
        self.match_entities_with_lineage(items, &[], &[], auth)
    }

    fn export_bundle(
        &self,
        mut spec: BundleExportSpec,
        auth: &TenantContext,
    ) -> Result<EncodedBundle, MeshError> {
        validate_tenant_context(auth)?;
        if spec.compress_level.is_none() {
            spec.compress_level = Some(self.config.bundle_compress_level);
        }
        let lock = self.tenant_lock(&auth.tenant_id);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let m = self.store.mesh_for(Some(&auth.tenant_id));
        export_bundle(&m, spec, auth, Self::now_ms())
    }

    fn import_bundle(
        &self,
        bytes: &[u8],
        auth: &TenantContext,
        budget: &ExecutionBudgetSnapshot,
    ) -> Result<BundleImportReport, MeshError> {
        validate_tenant_context(auth)?;
        let lock = self.tenant_lock(&auth.tenant_id);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let m = self.store.mesh_for(Some(&auth.tenant_id));
        import_bundle(&m, bytes, auth, budget, Self::now_ms())
    }

    fn publish_event(&self, event: MeshEvent, auth: &TenantContext) -> Result<u64, MeshError> {
        validate_tenant_context(auth)?;
        let lock = self.tenant_lock(&auth.tenant_id);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let m = self.store.mesh_for(Some(&auth.tenant_id));
        publish_local_event(&m, event, auth)
    }

    fn consume_events(
        &self,
        from_node: &str,
        batch: Vec<MeshEvent>,
        auth: &TenantContext,
    ) -> Result<EventConsumeReport, MeshError> {
        validate_tenant_context(auth)?;
        let lock = self.tenant_lock(&auth.tenant_id);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let m = self.store.mesh_for(Some(&auth.tenant_id));
        consume_event_batch(&m, from_node, batch, auth, Self::now_ms())
    }

    fn authorize_and_check_leakage(
        &self,
        auth: &TenantContext,
        req: &LeakageCheckInput,
    ) -> Result<LeakageFilterOutcome, MeshError> {
        validate_tenant_context(auth)?;
        let lock = self.tenant_lock(&auth.tenant_id);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let m = self.store.mesh_for(Some(&auth.tenant_id));
        authorize_and_check_leakage(
            &m,
            auth,
            req,
            self.config.min_agg_group_size,
            Self::now_ms(),
        )
    }
}
