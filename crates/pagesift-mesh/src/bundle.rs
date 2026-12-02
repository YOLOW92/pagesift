//! Portable model/platform-agnostic knowledge bundles (`mbnd`) with set-diff incremental sync,
//! `yolowzstd` budget-bounded compression via `pagesift-compress`, and BLAKE3 integrity verification.
//!
//! Integrity verification (`integrity_verified`) NEVER implies content trustworthiness (`content_trusted == false`).

use std::collections::{BTreeMap, BTreeSet};

use pagesift_compress::{CompressOptions, compress_with_budget, decompress_with_budget};
use pagesift_flow::MemoryPressure;
use pagesift_graph::context::{KnowledgeUnit, UnitStatus};
use pagesift_graph::corroborate::ClaimRecord;
use pagesift_graph::model::DocNode;
use pagesift_graph::resolve::{EpistemicKind, EvidenceRef};
use pagesift_net::resources::memory_pressure;
use pagesift_store::MeshStore;
use serde::{Deserialize, Serialize};

use crate::trust::{RevocationList, TenantContext, record_audit};
use crate::{ExecutionBudgetSnapshot, MeshError};

/// [协议] 当前 Mesh 知识包格式版本号。
pub const BUNDLE_FORMAT_VERSION: u32 = 1;

/// [策略] 默认导出 Zstd 压缩等级 3（与 `pagesift-store` 快照压缩级别对称）。
pub const DEFAULT_BUNDLE_COMPRESS_LEVEL: i32 = 3;

/// [策略] 单包最大解压字节上限 16 MiB（防止 zstd 炸弹导致 OOM）。
pub const DEFAULT_MAX_BUNDLE_BYTES: usize = 16 * 1024 * 1024;

/// Explicit non-authoritative derived asset (e.g., local vector index or sketch).
/// Never replaces original `KnowledgeUnit`s or `EvidenceRef`s.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RebuildableDerivedAsset {
    pub asset_id: String,
    pub kind: String,
    pub rebuildable: bool,
    pub source_unit_ids: Vec<String>,
    pub hint_payload: serde_json::Value,
}

/// Conclusion dependency edge preserved inside a portable bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConclusionDepEdge {
    pub conclusion_id: String,
    pub depends_on_unit_ids: Vec<String>,
    pub depends_on_conclusion_ids: Vec<String>,
}

/// Self-contained portable knowledge bundle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeBundle {
    pub format_version: u32,
    pub bundle_id: String,
    pub source_node: String,
    pub created_at_ms: u64,
    pub incremental: bool,
    pub docs: Vec<DocNode>,
    pub units: Vec<KnowledgeUnit>,
    pub claims: Vec<ClaimRecord>,
    pub evidence_refs: Vec<EvidenceRef>,
    pub conclusion_deps: Vec<ConclusionDepEdge>,
    pub origin_roots: BTreeMap<String, String>,
    pub derived_assets: Vec<RebuildableDerivedAsset>,
}

/// Set-diff manifest mapping `unit_id -> (revision_num, blake3_32bytes)`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestDigest {
    pub unit_versions: BTreeMap<String, (u64, [u8; 32])>, // [协议] 32 字节 BLAKE3 摘要
}

impl ManifestDigest {
    pub fn from_units(units: &[KnowledgeUnit]) -> Self {
        let mut unit_versions = BTreeMap::new();
        for (idx, u) in units.iter().enumerate() {
            let digest = *blake3::hash(u.content_hash.as_bytes()).as_bytes();
            let rev = parse_revision_num(&u.revision_id).unwrap_or((idx + 1) as u64);
            unit_versions.insert(u.unit_id.clone(), (rev, digest));
        }
        Self { unit_versions }
    }
}

fn parse_revision_num(rev_id: &str) -> Option<u64> {
    rev_id
        .rsplit(['_', ':', '-'])
        .next()
        .and_then(|s| s.parse::<u64>().ok())
}

/// Specification for exporting a full or incremental `KnowledgeBundle`.
#[derive(Debug, Clone)]
pub struct BundleExportSpec {
    pub bundle_id: String,
    pub source_node: String,
    pub bundle: KnowledgeBundle,
    pub since_manifest: Option<ManifestDigest>,
    pub compress_level: Option<i32>,
    pub budget: ExecutionBudgetSnapshot,
}

/// Wire frame encapsulating `yolowzstd`-compressed canonical JSON and its BLAKE3 integrity digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleWireFrame {
    pub format_version: u32,
    pub bundle_id: String,
    pub payload_blake3: String,
    pub uncompressed_len: usize,
    pub compressed_bytes: Vec<u8>,
}

/// Encoded export output (`wire_bytes` is serialized `BundleWireFrame`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncodedBundle {
    pub bundle_id: String,
    pub payload_blake3: String,
    pub exported_unit_count: usize,
    pub uncompressed_len: usize,
    pub compressed_len: usize,
    pub incremental: bool,
    pub wire_bytes: Vec<u8>,
}

/// Outcome of importing and verifying a portable bundle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleImportReport {
    pub bundle_id: String,
    pub format_version: u32,
    pub source_node: String,
    /// Cryptographic payload integrity only — NEVER means claims are factually true.
    pub integrity_verified: bool,
    /// Strictly `false` until local verification checks each imported unit/claim.
    pub content_trusted: bool,
    pub imported_units: usize,
    pub skipped_existing: usize,
    pub derived_assets_untrusted: usize,
    pub downgraded_bundle: KnowledgeBundle,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BundleReceipt {
    bundle_id: String,
    payload_blake3: String,
    source_node: String,
    imported_at_ms: u64,
    unit_versions: ManifestDigest,
}

pub fn export_bundle(
    store: &MeshStore<'_>,
    spec: BundleExportSpec,
    auth: &TenantContext,
    now_ms: u64,
) -> Result<EncodedBundle, MeshError> {
    let revocations = RevocationList::load(store)?;
    revocations.ensure_not_revoked(&[&auth.tenant_id, &auth.actor_id, &spec.source_node])?;

    let mut bundle = spec.bundle;
    bundle.format_version = BUNDLE_FORMAT_VERSION;
    bundle.bundle_id = spec.bundle_id.clone();
    bundle.source_node = spec.source_node.clone();
    bundle.created_at_ms = now_ms;

    if let Some(remote_manifest) = &spec.since_manifest {
        bundle.incremental = true;
        let current_manifest = ManifestDigest::from_units(&bundle.units);
        let changed_unit_ids: BTreeSet<String> = bundle
            .units
            .iter()
            .filter(|u| {
                let cur = current_manifest.unit_versions.get(&u.unit_id);
                let prev = remote_manifest.unit_versions.get(&u.unit_id);
                cur != prev
            })
            .map(|u| u.unit_id.clone())
            .collect();

        bundle
            .units
            .retain(|u| changed_unit_ids.contains(&u.unit_id));
        let doc_ids: BTreeSet<String> = bundle
            .units
            .iter()
            .map(|u| u.location.doc_id.clone())
            .collect();
        let res_keys: BTreeSet<String> = bundle
            .units
            .iter()
            .map(|u| u.location.resource_key.clone())
            .collect();
        bundle.docs.retain(|d| doc_ids.contains(&d.doc_id));
        bundle.claims.retain(|c| res_keys.contains(&c.resource_key));
        bundle
            .evidence_refs
            .retain(|e| changed_unit_ids.contains(&e.unit_id));
        bundle.conclusion_deps.retain(|dep| {
            dep.depends_on_unit_ids
                .iter()
                .any(|id| changed_unit_ids.contains(id))
        });
        bundle.origin_roots.retain(|k, _| res_keys.contains(k));
        bundle.derived_assets.retain(|a| {
            a.source_unit_ids
                .iter()
                .any(|id| changed_unit_ids.contains(id))
        });
    }

    let canonical_bytes = serde_json::to_vec(&bundle)
        .map_err(|e| MeshError::Codec(format!("serialize KnowledgeBundle: {e}")))?;
    let payload_blake3 = blake3::hash(&canonical_bytes).to_hex().to_string();

    let level = spec.compress_level.unwrap_or(DEFAULT_BUNDLE_COMPRESS_LEVEL);
    let mem_cap = spec.budget.memory_cap_bytes.min(DEFAULT_MAX_BUNDLE_BYTES);
    let pressure_high = memory_pressure() >= MemoryPressure::High;
    // Enforce threads = 1 inside execution pools per ExecutionBudget contract.
    let opts = CompressOptions::new(level)
        .with_checksum(true)
        .with_threads(1);
    let compressed_bytes = compress_with_budget(&canonical_bytes, &opts, 1, mem_cap, pressure_high);
    let compressed_len = compressed_bytes.len();
    let uncompressed_len = canonical_bytes.len();
    let exported_unit_count = bundle.units.len();

    let frame = BundleWireFrame {
        format_version: BUNDLE_FORMAT_VERSION,
        bundle_id: spec.bundle_id.clone(),
        payload_blake3: payload_blake3.clone(),
        uncompressed_len,
        compressed_bytes,
    };
    let wire_bytes = serde_json::to_vec(&frame)
        .map_err(|e| MeshError::Codec(format!("encode BundleWireFrame: {e}")))?;

    record_audit(
        store,
        auth,
        "export_bundle",
        true,
        &format!(
            "bundle={} units={} incremental={}",
            spec.bundle_id, exported_unit_count, bundle.incremental
        ),
        now_ms,
    )?;

    Ok(EncodedBundle {
        bundle_id: spec.bundle_id,
        payload_blake3,
        exported_unit_count,
        uncompressed_len,
        compressed_len,
        incremental: bundle.incremental,
        wire_bytes,
    })
}

pub fn import_bundle(
    store: &MeshStore<'_>,
    wire_bytes: &[u8],
    auth: &TenantContext,
    budget: &ExecutionBudgetSnapshot,
    now_ms: u64,
) -> Result<BundleImportReport, MeshError> {
    let revocations = RevocationList::load(store)?;
    revocations.ensure_not_revoked(&[&auth.tenant_id, &auth.actor_id])?;

    let frame: BundleWireFrame = serde_json::from_slice(wire_bytes)
        .map_err(|e| MeshError::Codec(format!("decode BundleWireFrame: {e}")))?;
    if frame.format_version != BUNDLE_FORMAT_VERSION {
        return Err(MeshError::Codec(format!(
            "unsupported bundle format_version {}",
            frame.format_version
        )));
    }

    let mem_cap = budget.memory_cap_bytes.min(DEFAULT_MAX_BUNDLE_BYTES);
    if frame.uncompressed_len > mem_cap || frame.compressed_bytes.len() > mem_cap {
        return Err(MeshError::BudgetExhausted(format!(
            "bundle '{}' exceeds memory cap {} bytes",
            frame.bundle_id, mem_cap
        )));
    }
    let pressure_high = memory_pressure() >= MemoryPressure::High;
    let decompressed =
        decompress_with_budget(&frame.compressed_bytes, mem_cap, 1, mem_cap, pressure_high)
            .map_err(|e| MeshError::Codec(format!("zstd decompress bundle: {e}")))?;

    let actual_blake3 = blake3::hash(&decompressed).to_hex().to_string();
    if actual_blake3 != frame.payload_blake3 {
        return Err(MeshError::IntegrityMismatch {
            expected: frame.payload_blake3,
            actual: actual_blake3,
        });
    }

    let mut bundle: KnowledgeBundle = serde_json::from_slice(&decompressed)
        .map_err(|e| MeshError::Codec(format!("decode KnowledgeBundle: {e}")))?;
    revocations.ensure_not_revoked(&[&bundle.source_node])?;

    // Imported claims/units remain unverified / SourceClaim until locally checked!
    for unit in &mut bundle.units {
        unit.status = UnitStatus::Unverified {
            since_ms: now_ms,
            reason: format!(
                "imported from '{}' pending local verify",
                bundle.source_node
            ),
        };
    }
    for ev in &mut bundle.evidence_refs {
        ev.epistemic_kind = EpistemicKind::SourceClaim;
        ev.unit_status = UnitStatus::Unverified {
            since_ms: now_ms,
            reason: "imported bundle evidence unverified locally".into(),
        };
    }
    for asset in &mut bundle.derived_assets {
        asset.rebuildable = true;
    }

    let incoming_manifest = ManifestDigest::from_units(&bundle.units);
    let mut skipped_existing = 0usize;
    if let Some(prev_raw) = store.get_raw("mbnd", &[&bundle.bundle_id])?
        && let Ok(prev) = serde_json::from_slice::<BundleReceipt>(&prev_raw)
    {
        for (uid, ver) in &incoming_manifest.unit_versions {
            if prev.unit_versions.unit_versions.get(uid) == Some(ver) {
                skipped_existing += 1;
            }
        }
    }
    let imported_units = bundle.units.len().saturating_sub(skipped_existing);
    let derived_assets_untrusted = bundle.derived_assets.len();

    let receipt = BundleReceipt {
        bundle_id: bundle.bundle_id.clone(),
        payload_blake3: actual_blake3,
        source_node: bundle.source_node.clone(),
        imported_at_ms: now_ms,
        unit_versions: incoming_manifest,
    };
    let receipt_bytes = serde_json::to_vec(&receipt)
        .map_err(|e| MeshError::Codec(format!("encode BundleReceipt: {e}")))?;
    store.put_raw("mbnd", &[&bundle.bundle_id], &receipt_bytes)?;

    record_audit(
        store,
        auth,
        "import_bundle",
        true,
        &format!(
            "bundle={} imported={} skipped={}",
            bundle.bundle_id, imported_units, skipped_existing
        ),
        now_ms,
    )?;

    Ok(BundleImportReport {
        bundle_id: bundle.bundle_id.clone(),
        format_version: bundle.format_version,
        source_node: bundle.source_node.clone(),
        integrity_verified: true,
        content_trusted: false,
        imported_units,
        skipped_existing,
        derived_assets_untrusted,
        downgraded_bundle: bundle,
    })
}
