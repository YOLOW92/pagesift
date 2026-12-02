//! Authorized cross-agent shared research memory (`mmem`) with value/reuse-cost eviction.
//!
//! Uses `RetainValue` scoring instead of fixed TTL eviction, NEVER deletes historical evidence
//! records (`pinned_evidence`), and enforces ACL + applicability + local-verification gates on reuse.

use pagesift_graph::resolve::EpistemicKind;
use pagesift_store::{MeshStore, StoreWriteOp};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::MeshError;
use crate::trust::{AclPolicy, RevocationList, TenantContext, record_audit};

/// [策略] 默认共享内存字节容量上限 4 MiB（未在 MeshConfig 中显式覆盖时使用）。
pub const DEFAULT_MEMORY_CAPACITY_BYTES: usize = 4 * 1024 * 1024;

/// [推导] EWMA 命中率平滑系数 0.2。
const HIT_EWMA_ALPHA: f64 = 0.2;

/// Category of cross-agent shared memory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MemoryKind {
    SemanticFact,
    TaskObservation,
    ProceduralPattern,
    ResearchOutcome,
    OpenGap,
}

/// Verification status of shared memory entry relative to local node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MemoryVerificationStatus {
    UnverifiedExternal,
    LocallyVerified,
}

/// Persistent shared research memory entry (`mmem\x1f{memory_id}`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryEntry {
    pub memory_id: String,
    pub kind: MemoryKind,
    pub origin_node: String,
    pub version: u64,
    pub valid_until_ms: Option<u64>,
    pub acl: AclPolicy,
    pub entity_scope: Vec<String>,
    pub verification_status: MemoryVerificationStatus,
    pub epistemic_kind: EpistemicKind,
    pub reuse_gain_ms: f64,
    pub ewma_hit_rate: f64,
    pub reverify_cost: f64,
    pub bytes: usize,
    pub pinned_evidence: bool,
    pub payload: Value,
    pub created_at_ms: u64,
}

impl MemoryEntry {
    /// Value/reuse-cost eviction score:
    /// `RetainValue = (reuse_gain_ms * ewma_hit_rate) / (max(1, bytes) * (1 + reverify_cost)) * not_revoked`.
    pub fn retain_value(&self, revocations: &RevocationList) -> f64 {
        if revocations.revoked_epoch(&self.origin_node).is_some() {
            return 0.0;
        }
        let denom = (self.bytes.max(1) as f64) * (1.0 + self.reverify_cost.max(0.0));
        (self.reuse_gain_ms.max(0.0) * self.ewma_hit_rate.clamp(0.0, 1.0)) / denom
    }
}

/// Memory entry returned after passing ACL + applicability + local-verification gate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GatedMemoryRead {
    pub entry: MemoryEntry,
    pub effective_epistemic_kind: EpistemicKind,
    pub requires_local_verification: bool,
}

/// Eviction outcome summary when enforcing capacity bounds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryEvictionReport {
    pub evicted_ids: Vec<String>,
    pub preserved_evidence_count: usize,
    pub remaining_bytes: usize,
}

pub fn load_all_memories(store: &MeshStore<'_>) -> Result<Vec<MemoryEntry>, MeshError> {
    let parts = store.list_parts("mmem", &[])?;
    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        if let Some(id) = part.first()
            && let Some(raw) = store.get_raw("mmem", &[id])?
        {
            let entry: MemoryEntry = serde_json::from_slice(&raw)
                .map_err(|e| MeshError::Codec(format!("decode MemoryEntry: {e}")))?;
            out.push(entry);
        }
    }
    Ok(out)
}

/// Store a shared memory entry and enforce value/reuse-cost eviction if capacity exceeds `max_bytes`.
/// Never evicts `pinned_evidence` historical records.
pub fn put_memory_with_budget(
    store: &MeshStore<'_>,
    mut entry: MemoryEntry,
    max_bytes: usize,
    now_ms: u64,
) -> Result<MemoryEvictionReport, MeshError> {
    let serialized = serde_json::to_vec(&entry)
        .map_err(|e| MeshError::Codec(format!("encode MemoryEntry: {e}")))?;
    if entry.bytes == 0 {
        entry.bytes = serialized.len();
    }
    let payload = serde_json::to_vec(&entry)
        .map_err(|e| MeshError::Codec(format!("encode MemoryEntry: {e}")))?;
    store.put_raw("mmem", &[&entry.memory_id], &payload)?;

    let revocations = RevocationList::load(store)?;
    let all = load_all_memories(store)?;
    let mut total_bytes: usize = all.iter().map(|e| e.bytes.max(1)).sum();
    let preserved_evidence_count = all.iter().filter(|e| e.pinned_evidence).count();

    if total_bytes <= max_bytes {
        return Ok(MemoryEvictionReport {
            evicted_ids: Vec::new(),
            preserved_evidence_count,
            remaining_bytes: total_bytes,
        });
    }

    // Evict lowest RetainValue non-pinned entries only; NEVER delete pinned historical evidence.
    let mut evictable: Vec<(f64, MemoryEntry)> = all
        .into_iter()
        .filter(|e| !e.pinned_evidence && e.memory_id != entry.memory_id)
        .map(|e| (e.retain_value(&revocations), e))
        .collect();
    evictable.sort_by(|a, b| {
        a.0.total_cmp(&b.0)
            .then_with(|| a.1.memory_id.cmp(&b.1.memory_id))
    });

    let mut ops = Vec::new();
    let mut evicted_ids = Vec::new();
    for (_, victim) in evictable {
        if total_bytes <= max_bytes {
            break;
        }
        total_bytes = total_bytes.saturating_sub(victim.bytes.max(1));
        evicted_ids.push(victim.memory_id.clone());
        ops.push(StoreWriteOp::Delete {
            tag: "mmem".into(),
            parts: vec![victim.memory_id],
        });
    }
    // If still above max_bytes and the new entry itself isn't pinned, we keep the store bounded
    // while preserving all historical evidence records.
    if !ops.is_empty() {
        store.commit_batch(&ops)?;
    }
    let _ = now_ms;
    Ok(MemoryEvictionReport {
        evicted_ids,
        preserved_evidence_count,
        remaining_bytes: total_bytes,
    })
}

/// Read shared memory through the 3-part gate:
/// (1) Authorization (ACL + Revocation), (2) Applicability (`entity_scope` & `valid_until_ms`),
/// (3) Local verification gate (external unverified entries downgraded to `SourceClaim`).
pub fn read_authorized_memory(
    store: &MeshStore<'_>,
    auth: &TenantContext,
    required_entity: Option<&str>,
    now_ms: u64,
) -> Result<Vec<GatedMemoryRead>, MeshError> {
    let revocations = RevocationList::load(store)?;
    revocations.ensure_not_revoked(&[&auth.tenant_id, &auth.actor_id])?;

    let all = load_all_memories(store)?;
    let mut out = Vec::new();
    let mut updated_ops = Vec::new();

    for mut entry in all {
        if revocations.revoked_epoch(&entry.origin_node).is_some() {
            continue;
        }
        // Gate 1: ACL
        if !entry.acl.permits(auth) {
            continue;
        }
        // Gate 2: Applicability (validity horizon + entity scope match)
        if let Some(until) = entry.valid_until_ms
            && now_ms > until
        {
            continue;
        }
        if let Some(target) = required_entity
            && !entry.entity_scope.is_empty()
            && !entry.entity_scope.iter().any(|s| s == target)
        {
            continue;
        }
        // Gate 3: Local verification gate — never elevate unverified external memory to Evidence/Conclusion.
        let requires_local_verification =
            entry.verification_status != MemoryVerificationStatus::LocallyVerified;
        let effective_epistemic_kind = if requires_local_verification {
            match entry.epistemic_kind {
                EpistemicKind::Evidence | EpistemicKind::Conclusion => EpistemicKind::SourceClaim,
                other => other,
            }
        } else {
            entry.epistemic_kind
        };

        entry.ewma_hit_rate = (1.0 - HIT_EWMA_ALPHA) * entry.ewma_hit_rate + HIT_EWMA_ALPHA;
        let payload = serde_json::to_vec(&entry)
            .map_err(|e| MeshError::Codec(format!("encode MemoryEntry: {e}")))?;
        updated_ops.push(StoreWriteOp::Put {
            tag: "mmem".into(),
            parts: vec![entry.memory_id.clone()],
            payload,
        });

        out.push(GatedMemoryRead {
            entry,
            effective_epistemic_kind,
            requires_local_verification,
        });
    }

    if !updated_ops.is_empty() {
        store.commit_batch(&updated_ops)?;
    }
    record_audit(
        store,
        auth,
        "read_memory",
        true,
        &format!("returned={}", out.len()),
        now_ms,
    )?;
    Ok(out)
}
