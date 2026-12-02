//! Trust, ACL, revocation barrier, audit trail, and anti-derived-leakage guards (`mrev`, `maud`, `mtrust`).

use std::collections::BTreeSet;

use pagesift_store::MeshStore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::MeshError;

/// [策略] 最小聚合基数下限：含受限私有来源的跨租户/跨节点聚合至少需要 3 个独立实体，防止单/双样本差分反推。
pub const MIN_AGG_GROUP_SIZE: usize = 3;

/// [策略] 审计日志环形保留上限 512 条，兼顾事后溯源与 ns=15 有界存储。
pub const MAX_AUDIT_ENTRIES: usize = 512;

/// [策略] 跨节点转发默认最高信任等级上限（非传递信任下不可借中间节点抬升原始来源权限）。
pub const DEFAULT_MAX_TRUST_TIER: u8 = 255; // [协议] u8 权限等级最大值

/// Authenticated caller context for every Mesh operation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TenantContext {
    pub tenant_id: String,
    pub actor_id: String,
    pub clearance: u8,
    pub allowed_scopes: BTreeSet<String>,
    /// When `false`, derived summaries or aggregate statistics MUST NOT be exported externally.
    pub allow_derived_export: bool,
}

impl TenantContext {
    pub fn new(
        tenant_id: impl Into<String>,
        actor_id: impl Into<String>,
        clearance: u8,
        allowed_scopes: impl IntoIterator<Item = String>,
        allow_derived_export: bool,
    ) -> Self {
        Self {
            tenant_id: tenant_id.into(),
            actor_id: actor_id.into(),
            clearance,
            allowed_scopes: allowed_scopes.into_iter().collect(),
            allow_derived_export,
        }
    }

    pub fn allows_scope(&self, scope: &str) -> bool {
        self.allowed_scopes.contains("*") || self.allowed_scopes.contains(scope)
    }
}

/// Access control policy attached to a knowledge item, node, or memory entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AclPolicy {
    pub owner_tenant: String,
    pub required_clearance: u8,
    pub allowed_tenants: BTreeSet<String>,
    pub required_scopes: BTreeSet<String>,
    pub restricted_private: bool,
    pub allow_derived_aggregation: bool,
}

impl AclPolicy {
    pub fn open_for_tenant(tenant: impl Into<String>) -> Self {
        let t = tenant.into();
        let mut allowed_tenants = BTreeSet::new();
        allowed_tenants.insert(t.clone());
        Self {
            owner_tenant: t,
            required_clearance: 0,
            allowed_tenants,
            required_scopes: BTreeSet::new(),
            restricted_private: false,
            allow_derived_aggregation: true,
        }
    }

    pub fn private_for(
        owner_tenant: impl Into<String>,
        required_clearance: u8,
        required_scopes: impl IntoIterator<Item = String>,
    ) -> Self {
        let t = owner_tenant.into();
        let mut allowed_tenants = BTreeSet::new();
        allowed_tenants.insert(t.clone());
        Self {
            owner_tenant: t,
            required_clearance,
            allowed_tenants,
            required_scopes: required_scopes.into_iter().collect(),
            restricted_private: true,
            allow_derived_aggregation: false,
        }
    }

    /// Strict pre-filter predicate evaluated BEFORE any summary or aggregation.
    pub fn permits(&self, auth: &TenantContext) -> bool {
        let tenant_ok = self.allowed_tenants.contains("*")
            || self.allowed_tenants.contains(&auth.tenant_id)
            || self.owner_tenant == auth.tenant_id;
        if !tenant_ok || auth.clearance < self.required_clearance {
            return false;
        }
        self.required_scopes.iter().all(|s| auth.allows_scope(s))
    }
}

/// Non-transitive origin attribution preserving true `origin_node` when forwarded via intermediaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardedProvenance {
    pub origin_node: String,
    pub forwarder_node: Option<String>,
    pub origin_trust_tier: u8,
    pub forwarder_trust_tier: u8,
}

impl ForwardedProvenance {
    /// Trust never amplifies across hops: effective tier is bounded by `min(origin, forwarder)`.
    pub fn effective_trust_tier(&self) -> u8 {
        if self.forwarder_node.is_some() {
            self.origin_trust_tier.min(self.forwarder_trust_tier)
        } else {
            self.origin_trust_tier
        }
    }

    pub fn true_origin(&self) -> &str {
        &self.origin_node
    }
}

/// Persistent revocation record stored under `mrev`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevocationRecord {
    pub subject_id: String,
    pub rev_epoch: u64,
    pub reason: String,
    pub revoked_at_ms: u64,
}

/// Persistent revocation barrier state (`mrev\x1fstate`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevocationList {
    pub current_epoch: u64,
    pub revoked_subjects: Vec<RevocationRecord>,
}

impl RevocationList {
    pub fn load(store: &MeshStore<'_>) -> Result<Self, MeshError> {
        match store.get_raw("mrev", &["state"])? {
            Some(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| MeshError::Codec(format!("decode revocation list: {e}"))),
            None => Ok(Self::default()),
        }
    }

    pub fn save(&self, store: &MeshStore<'_>) -> Result<(), MeshError> {
        let bytes = serde_json::to_vec(self)
            .map_err(|e| MeshError::Codec(format!("encode revocation list: {e}")))?;
        store.put_raw("mrev", &["state"], &bytes)?;
        Ok(())
    }

    pub fn revoke(
        &mut self,
        subject_id: impl Into<String>,
        reason: impl Into<String>,
        revoked_at_ms: u64,
    ) -> u64 {
        let subject_id = subject_id.into();
        self.current_epoch = self.current_epoch.saturating_add(1);
        if let Some(existing) = self
            .revoked_subjects
            .iter_mut()
            .find(|r| r.subject_id == subject_id)
        {
            existing.rev_epoch = self.current_epoch;
            existing.reason = reason.into();
            existing.revoked_at_ms = revoked_at_ms;
        } else {
            self.revoked_subjects.push(RevocationRecord {
                subject_id,
                rev_epoch: self.current_epoch,
                reason: reason.into(),
                revoked_at_ms,
            });
        }
        self.current_epoch
    }

    pub fn revoked_epoch(&self, subject_id: &str) -> Option<u64> {
        self.revoked_subjects
            .iter()
            .find(|r| r.subject_id == subject_id)
            .map(|r| r.rev_epoch)
    }

    pub fn ensure_not_revoked(&self, subjects: &[&str]) -> Result<(), MeshError> {
        for s in subjects {
            if let Some(epoch) = self.revoked_epoch(s) {
                return Err(MeshError::Revoked((*s).to_owned(), epoch));
            }
        }
        Ok(())
    }
}

/// Audit log entry stored under `maud`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditEntry {
    pub seq: u64,
    pub tenant_id: String,
    pub actor_id: String,
    pub action: String,
    pub allowed: bool,
    pub detail: String,
    pub timestamp_ms: u64,
}

/// Input item for pre-aggregate anti-leakage filtering.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeakageAggregateItem {
    pub item_id: String,
    pub acl: AclPolicy,
    pub provenance: ForwardedProvenance,
    pub payload_digest: String,
}

/// Input request to [`AntiLeakageGuard`] / `authorize_and_check_leakage`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeakageCheckInput {
    pub action: String,
    pub target_node_id: Option<String>,
    pub is_aggregate_or_derived: bool,
    pub items: Vec<LeakageAggregateItem>,
}

/// Result of pre-aggregate ACL filtering.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeakageFilterOutcome {
    pub permitted_item_ids: Vec<String>,
    pub dropped_unauthorized: usize,
    pub preserved_origins: Vec<(String, String, u8)>,
}

/// Pre-aggregate ACL and non-transitive trust guard.
pub struct AntiLeakageGuard;

impl AntiLeakageGuard {
    /// Filter items BEFORE aggregation; block derived/small-group leakage when private sources
    /// would be exposed or inferred via cardinality `< MIN_AGG_GROUP_SIZE`.
    pub fn filter_before_aggregate(
        auth: &TenantContext,
        revocations: &RevocationList,
        input: &LeakageCheckInput,
        min_group_size: usize,
    ) -> Result<LeakageFilterOutcome, MeshError> {
        revocations.ensure_not_revoked(&[&auth.tenant_id, &auth.actor_id])?;
        if let Some(node_id) = input.target_node_id.as_deref() {
            revocations.ensure_not_revoked(&[node_id])?;
        }
        if input.is_aggregate_or_derived && !auth.allow_derived_export {
            return Err(MeshError::DerivedLeakageBlocked(format!(
                "caller '{}' does not permit derived export",
                auth.actor_id
            )));
        }

        let mut permitted_item_ids = Vec::new();
        let mut dropped_unauthorized = 0usize;
        let mut preserved_origins = Vec::new();
        let mut any_restricted_in_pool = false;
        let mut any_disallowed_derived = false;

        for item in &input.items {
            if item.acl.restricted_private {
                any_restricted_in_pool = true;
            }
            let origin = item.provenance.true_origin();
            if revocations.revoked_epoch(origin).is_some()
                || item
                    .provenance
                    .forwarder_node
                    .as_deref()
                    .is_some_and(|f| revocations.revoked_epoch(f).is_some())
            {
                dropped_unauthorized += 1;
                continue;
            }
            if !item.acl.permits(auth) {
                dropped_unauthorized += 1;
                continue;
            }
            if input.is_aggregate_or_derived && !item.acl.allow_derived_aggregation {
                any_disallowed_derived = true;
            }
            let eff_tier = item.provenance.effective_trust_tier();
            permitted_item_ids.push(item.item_id.clone());
            preserved_origins.push((item.item_id.clone(), origin.to_owned(), eff_tier));
        }

        if input.is_aggregate_or_derived {
            if any_disallowed_derived {
                return Err(MeshError::DerivedLeakageBlocked(
                    "one or more source policies forbid derived aggregation".into(),
                ));
            }
            if dropped_unauthorized > 0 && any_restricted_in_pool && permitted_item_ids.is_empty() {
                return Err(MeshError::DerivedLeakageBlocked(
                    "all items filtered out by pre-aggregate ACL; refusing empty-set probe".into(),
                ));
            }
            let threshold = min_group_size.max(MIN_AGG_GROUP_SIZE);
            if !permitted_item_ids.is_empty()
                && any_restricted_in_pool
                && permitted_item_ids.len() < threshold
            {
                return Err(MeshError::DerivedLeakageBlocked(format!(
                    "aggregate group size {} below MIN_AGG_GROUP_SIZE ({threshold}) with private source",
                    permitted_item_ids.len()
                )));
            }
        }

        Ok(LeakageFilterOutcome {
            permitted_item_ids,
            dropped_unauthorized,
            preserved_origins,
        })
    }
}

pub fn record_audit(
    store: &MeshStore<'_>,
    auth: &TenantContext,
    action: &str,
    allowed: bool,
    detail: &str,
    timestamp_ms: u64,
) -> Result<u64, MeshError> {
    let seq = next_audit_seq(store)?;
    let entry = AuditEntry {
        seq,
        tenant_id: auth.tenant_id.clone(),
        actor_id: auth.actor_id.clone(),
        action: action.to_owned(),
        allowed,
        detail: detail.to_owned(),
        timestamp_ms,
    };
    let bytes = serde_json::to_vec(&entry)
        .map_err(|e| MeshError::Codec(format!("encode audit entry: {e}")))?;
    store.append_bounded_event("maud", seq, &bytes, MAX_AUDIT_ENTRIES)?;
    Ok(seq)
}

fn next_audit_seq(store: &MeshStore<'_>) -> Result<u64, MeshError> {
    let parts = store.list_parts("maud", &[])?;
    let max_seq = parts
        .iter()
        .filter_map(|p| p.first().and_then(|s| s.parse::<u64>().ok()))
        .max()
        .unwrap_or(0);
    Ok(max_seq.saturating_add(1))
}

pub fn list_audits(store: &MeshStore<'_>) -> Result<Vec<AuditEntry>, MeshError> {
    let parts = store.list_parts("maud", &[])?;
    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        let refs: Vec<&str> = part.iter().map(String::as_str).collect();
        if let Some(raw) = store.get_raw("maud", &refs)? {
            let entry: AuditEntry = serde_json::from_slice(&raw)
                .map_err(|e| MeshError::Codec(format!("decode audit entry: {e}")))?;
            out.push(entry);
        }
    }
    Ok(out)
}

/// Deterministic short ID helper (`<prefix>_<16hex>` via SHA-256).
pub(crate) fn short_id(prefix: &str, parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update(b"\x1f");
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16); // [策略] 64-bit 截断十六进制标识固定 16 字符
    for b in &digest[..8] {
        // [策略] 取 SHA-256 前 8 字节 (64 bits) 生成紧凑确定性短标识
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    format!("{prefix}_{hex}")
}

pub(crate) fn validate_tenant_context(auth: &TenantContext) -> Result<(), MeshError> {
    if auth.tenant_id.trim().is_empty() || auth.actor_id.trim().is_empty() {
        return Err(MeshError::Unauthorized(
            "tenant_id and actor_id must be non-empty".into(),
        ));
    }
    Ok(())
}

pub fn authorize_and_check_leakage(
    store: &MeshStore<'_>,
    auth: &TenantContext,
    input: &LeakageCheckInput,
    min_group_size: usize,
    timestamp_ms: u64,
) -> Result<LeakageFilterOutcome, MeshError> {
    validate_tenant_context(auth)?;
    let revocations = RevocationList::load(store)?;
    match AntiLeakageGuard::filter_before_aggregate(auth, &revocations, input, min_group_size) {
        Ok(outcome) => {
            record_audit(
                store,
                auth,
                &input.action,
                true,
                &format!(
                    "permitted={} dropped={}",
                    outcome.permitted_item_ids.len(),
                    outcome.dropped_unauthorized
                ),
                timestamp_ms,
            )?;
            Ok(outcome)
        }
        Err(err) => {
            let _ = record_audit(
                store,
                auth,
                &input.action,
                false,
                &err.to_string(),
                timestamp_ms,
            );
            Err(err)
        }
    }
}
