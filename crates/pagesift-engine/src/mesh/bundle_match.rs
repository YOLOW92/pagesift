//! 1.8 Mesh Match & Bundle JSON handlers (`match/*`, `bundle/*`).

use std::collections::BTreeMap;

use pagesift_api::{ApiError, ErrorCode};
use pagesift_compress::decompress_with_budget;
use pagesift_flow::{ExecutionBudget, MemoryPressure};
use pagesift_graph::context::KnowledgeUnit;
use pagesift_mesh::bundle::{
    BUNDLE_FORMAT_VERSION, BundleExportSpec, BundleWireFrame, DEFAULT_MAX_BUNDLE_BYTES,
    KnowledgeBundle, ManifestDigest,
};
use pagesift_mesh::match_align::{EntityMatchLink, MatchCandidate, OriginRootIndex};
use pagesift_mesh::trust::{RevocationList, TenantContext};
use pagesift_mesh::{ExecutionBudgetSnapshot, MeshProvider, MeshService};
use pagesift_net::resources::memory_pressure;
use serde_json::{Map, Value, json};

use crate::context::validate::opt_usize_bounded;
use crate::engine::Scraper;
use crate::graph::now_ms;

use super::{from_value_flex, map_mesh_error, require_store, to_snake_key};

pub(super) fn handle_match_align(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let mut candidates: Vec<MatchCandidate> = Vec::new();
    if let Some(arr) = obj.get("candidates").and_then(Value::as_array) {
        for item in arr {
            let cand: MatchCandidate = from_value_flex(item)
                .map_err(|e| ApiError::invalid(format!("invalid MatchCandidate: {e}")))?;
            candidates.push(cand);
        }
    } else if let Some(arr) = obj
        .get("claims")
        .or_else(|| obj.get("entities"))
        .and_then(Value::as_array)
    {
        for (idx, item) in arr.iter().enumerate() {
            candidates.push(candidate_from_loose_value(item, idx));
        }
    }

    let out = svc
        .match_entities(&candidates, auth)
        .map_err(map_mesh_error)?;
    let indep_count = out.independent_origin_roots.len();
    Ok(json!({
        "success": true,
        "links": out.links,
        "alignments": out.links,
        "mappings": out.links,
        "independentOriginRoots": out.independent_origin_roots,
        "independentSourceCount": indep_count,
        "collapsedOriginRoots": out.collapsed_origin_roots,
        "conflictCount": out.conflict_count,
    }))
}

fn candidate_from_loose_value(item: &Value, idx: usize) -> MatchCandidate {
    if let Ok(c) = from_value_flex::<MatchCandidate>(item) {
        return c;
    }
    let m = item.as_object();
    let get_s = |k: &str| {
        m.and_then(|o| o.get(k).or_else(|| o.get(&to_snake_key(k))))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let candidate_id = get_s("candidateId")
        .or_else(|| get_s("localEntityId"))
        .or_else(|| get_s("claimId"))
        .or_else(|| get_s("id"))
        .unwrap_or_else(|| format!("cand_{idx}"));
    let node_id = get_s("nodeId").unwrap_or_else(|| "local-node".to_owned());
    let entity_id = get_s("entityId")
        .or_else(|| get_s("ticker"))
        .or_else(|| get_s("name"))
        .or_else(|| get_s("canonicalName"))
        .unwrap_or_else(|| candidate_id.clone());
    let field_name = get_s("fieldName")
        .or_else(|| get_s("field"))
        .or_else(|| get_s("metric"))
        .unwrap_or_else(|| "identity".to_owned());
    let value = m
        .and_then(|o| o.get("value").or_else(|| o.get("text")).cloned())
        .unwrap_or_else(|| Value::String(entity_id.clone()));
    let source_url = get_s("sourceUrl")
        .or_else(|| get_s("url"))
        .unwrap_or_else(|| format!("mesh://{node_id}/{candidate_id}"));
    let origin_root = get_s("originRoot");
    let context_currency = get_s("contextCurrency").or_else(|| get_s("currency"));
    let aliases: Vec<String> = m
        .and_then(|o| o.get("aliases"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    MatchCandidate {
        candidate_id,
        node_id,
        entity_id,
        field_name,
        value,
        context_currency,
        source_url,
        origin_root,
        valid_window_ms: None,
        aliases,
    }
}

pub(super) fn handle_match_unmerge(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let match_id = obj
        .get("matchId")
        .or_else(|| obj.get("mappingId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::invalid("match/unmerge requires 'matchId' or 'mappingId'"))?;
    let link = svc.unlink_match(auth, match_id).map_err(map_mesh_error)?;
    Ok(json!({
        "success": true,
        "link": link,
        "unmerged": true,
    }))
}

pub(super) fn handle_match_entities(
    svc: &MeshService,
    auth: &TenantContext,
) -> Result<Value, ApiError> {
    let m = svc.store().mesh_for(Some(&auth.tenant_id));
    let mut links = Vec::new();
    for part in m
        .list_parts("mmtc", &[])
        .map_err(|e| map_mesh_error(e.into()))?
    {
        if let Some(id) = part.first()
            && let Some(raw) = m
                .get_raw("mmtc", &[id])
                .map_err(|e| map_mesh_error(e.into()))?
            && let Ok(link) = serde_json::from_slice::<EntityMatchLink>(&raw)
        {
            links.push(link);
        }
    }
    let origin_index = OriginRootIndex::load(&m).map_err(map_mesh_error)?;
    Ok(json!({
        "success": true,
        "links": links,
        "originRoots": origin_index.entries(),
    }))
}

pub(super) fn handle_bundle_export(
    scraper: &Scraper,
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let bundle_id = obj
        .get("bundleId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("bnd_{}", now_ms()));
    let source_node = obj
        .get("sourceNode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("local-node")
        .to_owned();

    let bundle: KnowledgeBundle = if let Some(bval) = obj.get("bundle") {
        from_value_flex(bval)
            .map_err(|e| ApiError::invalid(format!("invalid 'bundle' payload: {e}")))?
    } else {
        let source_ids: Vec<String> = obj
            .get("sourceIds")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let units = load_units_for_bundle(scraper, &auth.tenant_id, &source_ids)?;
        let mut origin_roots = BTreeMap::new();
        for u in &units {
            origin_roots.insert(u.location.resource_key.clone(), u.origin_root.clone());
        }
        KnowledgeBundle {
            format_version: BUNDLE_FORMAT_VERSION,
            bundle_id: bundle_id.clone(),
            source_node: source_node.clone(),
            created_at_ms: now_ms(),
            incremental: false,
            docs: Vec::new(),
            units,
            claims: Vec::new(),
            evidence_refs: Vec::new(),
            conclusion_deps: Vec::new(),
            origin_roots,
            derived_assets: Vec::new(),
        }
    };

    let since_manifest = if let Some(ku) = obj.get("knownUnits") {
        serde_json::from_value::<BTreeMap<String, (u64, [u8; 32])>>(ku.clone())
            .ok()
            .filter(|m| !m.is_empty())
            .map(|unit_versions| ManifestDigest { unit_versions })
    } else if let Some(sm) = obj.get("sinceManifest") {
        from_value_flex::<ManifestDigest>(sm).ok()
    } else {
        None
    };

    let max_bytes = opt_usize_bounded(obj, "maxBytes", 1024, DEFAULT_MAX_BUNDLE_BYTES)?
        .unwrap_or(DEFAULT_MAX_BUNDLE_BYTES);
    let mut budget = ExecutionBudgetSnapshot::from_flow_budget(ExecutionBudget::default());
    budget.memory_cap_bytes = budget.memory_cap_bytes.min(max_bytes);

    let spec = BundleExportSpec {
        bundle_id,
        source_node,
        bundle,
        since_manifest,
        compress_level: None,
        budget,
    };
    let encoded = svc.export_bundle(spec, auth).map_err(map_mesh_error)?;
    let b64 = pagesift_base64::STANDARD
        .encode_to_string(&encoded.wire_bytes)
        .map_err(|e| ApiError::new(ErrorCode::Internal, format!("encode bundle base64: {e}")))?;

    Ok(json!({
        "success": true,
        "bundleId": encoded.bundle_id,
        "formatVersion": BUNDLE_FORMAT_VERSION,
        "payloadBlake3": encoded.payload_blake3,
        "digest": encoded.payload_blake3,
        "exportedUnitCount": encoded.exported_unit_count,
        "uncompressedLen": encoded.uncompressed_len,
        "compressedLen": encoded.compressed_len,
        "incremental": encoded.incremental,
        "wireBytesBase64": b64,
        "bundleBytesBase64": b64,
    }))
}

fn load_units_for_bundle(
    scraper: &Scraper,
    tenant: &str,
    source_ids: &[String],
) -> Result<Vec<KnowledgeUnit>, ApiError> {
    let store = require_store(scraper, "bundle export")?;
    let cs = store.context_for(Some(tenant));
    let ids: Vec<String> = if source_ids.is_empty() {
        cs.list_indexed_sources()
            .map_err(|e| ApiError::new(ErrorCode::Internal, format!("list context sources: {e}")))?
            .into_iter()
            .map(|m| m.source_id)
            .collect()
    } else {
        source_ids.to_vec()
    };
    let mut units = Vec::new();
    for sid in ids {
        if let Ok(loaded) = cs.load_all_live_units(&sid) {
            units.extend(loaded);
        }
    }
    Ok(units)
}

fn extract_wire_bytes(obj: &Map<String, Value>) -> Result<Vec<u8>, ApiError> {
    if let Some(b64) = obj
        .get("wireBytesBase64")
        .or_else(|| obj.get("bundleBytesBase64"))
        .and_then(Value::as_str)
    {
        return pagesift_base64::STANDARD
            .decode_to_vec(b64.as_bytes())
            .map_err(|e| ApiError::invalid(format!("invalid base64 bundle bytes: {e}")));
    }
    if let Some(arr) = obj.get("wireBytes").and_then(Value::as_array) {
        let mut bytes = Vec::with_capacity(arr.len());
        for v in arr {
            let n = v.as_u64().filter(|&x| x <= 255).ok_or_else(|| {
                ApiError::invalid("wireBytes must be an array of bytes (0..=255)")
            })?;
            bytes.push(n as u8);
        }
        return Ok(bytes);
    }
    Err(ApiError::invalid(
        "bundle operation requires 'wireBytesBase64', 'bundleBytesBase64', or 'wireBytes'",
    ))
}

pub(super) fn handle_bundle_import(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let wire_bytes = extract_wire_bytes(obj)?;
    let max_bytes = opt_usize_bounded(obj, "maxBytes", 1024, DEFAULT_MAX_BUNDLE_BYTES)?
        .unwrap_or(DEFAULT_MAX_BUNDLE_BYTES);
    let mut budget = ExecutionBudgetSnapshot::from_flow_budget(ExecutionBudget::default());
    budget.memory_cap_bytes = budget.memory_cap_bytes.min(max_bytes);
    let report = svc
        .import_bundle(&wire_bytes, auth, &budget)
        .map_err(map_mesh_error)?;
    Ok(json!({
        "success": true,
        "report": report,
        "bundleId": report.bundle_id,
        "formatVersion": report.format_version,
        "integrityVerified": report.integrity_verified,
        "contentTrusted": report.content_trusted,
        "importedUnits": report.imported_units,
        "skippedExisting": report.skipped_existing,
    }))
}

pub(super) fn handle_bundle_verify(
    svc: &MeshService,
    auth: &TenantContext,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let m = svc.store().mesh_for(Some(&auth.tenant_id));
    let rev = RevocationList::load(&m).map_err(map_mesh_error)?;
    rev.ensure_not_revoked(&[&auth.tenant_id, &auth.actor_id])
        .map_err(map_mesh_error)?;

    let wire_bytes = extract_wire_bytes(obj)?;
    let frame: BundleWireFrame = serde_json::from_slice(&wire_bytes)
        .map_err(|e| ApiError::invalid(format!("corrupt bundle frame: {e}")))?;
    if frame.format_version != BUNDLE_FORMAT_VERSION {
        return Err(ApiError::unsupported(format!(
            "unsupported bundle format_version {}",
            frame.format_version
        )));
    }
    let max_bytes = opt_usize_bounded(obj, "maxBytes", 1024, DEFAULT_MAX_BUNDLE_BYTES)?
        .unwrap_or(DEFAULT_MAX_BUNDLE_BYTES);
    if frame.uncompressed_len > max_bytes || frame.compressed_bytes.len() > max_bytes {
        return Err(ApiError::new(
            ErrorCode::TooLarge,
            format!(
                "bundle '{}' exceeds memory cap {max_bytes}",
                frame.bundle_id
            ),
        ));
    }
    let pressure_high = memory_pressure() >= MemoryPressure::High;
    let decompressed = decompress_with_budget(
        &frame.compressed_bytes,
        max_bytes,
        1,
        max_bytes,
        pressure_high,
    )
    .map_err(|e| ApiError::invalid(format!("bundle zstd decompress failed: {e}")))?;
    let actual_blake3 = blake3::hash(&decompressed).to_hex().to_string();
    if actual_blake3 != frame.payload_blake3 {
        return Err(ApiError::new(
            ErrorCode::AssertionFailed,
            format!(
                "bundle integrity mismatch: expected {}, got {actual_blake3}",
                frame.payload_blake3
            ),
        ));
    }
    let bundle: KnowledgeBundle = serde_json::from_slice(&decompressed)
        .map_err(|e| ApiError::invalid(format!("corrupt KnowledgeBundle payload: {e}")))?;
    rev.ensure_not_revoked(&[&bundle.source_node])
        .map_err(map_mesh_error)?;

    Ok(json!({
        "success": true,
        "bundleId": bundle.bundle_id,
        "formatVersion": bundle.format_version,
        "sourceNode": bundle.source_node,
        "payloadBlake3": actual_blake3,
        "integrityVerified": true,
        "contentTrusted": false,
        "unitCount": bundle.units.len(),
    }))
}
