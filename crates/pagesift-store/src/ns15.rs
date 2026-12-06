//! Shared `ns::RESOLVE = 15` key-space helpers for PageSift 1.8+ extensions (`m` Mesh, `k` Compute, `w` Runtime).
//!
//! All keys follow the `resolve/mod.rs` tenant-scoped convention inside `ns::RESOLVE = 15`:
//! - Tenant-scoped: `t:{tenant}|{tag}\x1f{p0}\x1f...`
//! - Unscoped: `{tag}\x1f{p0}\x1f...`
//!
//! Domain isolation is enforced via single-character tag prefixes (`'m'`, `'k'`, `'w'`),
//! preventing collisions with 1.7 `ResolveStore` (`'r'`) and with `ns <= 14`.

use std::io;

use serde::{Deserialize, Serialize};

use crate::engine::ns;
use crate::snapshot::compress_snapshot;
use crate::sync::now_store_ms;
use crate::{Error, Result, Store};

// [策略] 单个 ns=15 扩展记录压缩前后负载上限 16 MiB（与 ResolveStore MAX_RESOLVE_BLOB 对称一致）
pub const MAX_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
// [策略] ns=15 逻辑标识符（tenant / tag / key part）最大字节长度上限 256
const MAX_IDENT_LEN: usize = 256;
// [策略] ns=15 通用 zstd 负载默认压缩级别（与 Config::snapshot_compress_level 默认值 3 一致）
const DEFAULT_COMPRESS_LEVEL: i32 = 3;
// [协议] ASCII Unit Separator (0x1F) 隔离复合键段，防止标识符含 ':' 造成跨键碰撞
pub(crate) const SEP: char = '\x1f';

/// Atomic batch write operation over `ns = 15` (`MeshStore`, `ComputeStore`, `RuntimeStore`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreWriteOp {
    Put {
        tag: String,
        parts: Vec<String>,
        payload: Vec<u8>,
    },
    Delete {
        tag: String,
        parts: Vec<String>,
    },
}

/// Outcome of an atomic generation-fenced CAS write (`cas_put_with_generation`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasOutcome {
    Committed {
        new_generation: u64,
    },
    Stale {
        current_instance: Option<String>,
        current_generation: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GenerationRecord {
    instance_id: String,
    generation: u64,
    updated_at_ms: u64,
}

fn invalid_input(msg: impl Into<String>) -> Error {
    Error::Io(io::Error::new(io::ErrorKind::InvalidInput, msg.into()))
}

/// Validate a logical key identifier (`tenant`, `tag`, `part`, `instance_id`).
pub(crate) fn validate_ident(raw: &str, field: &str) -> Result<()> {
    if raw.is_empty() || raw.len() > MAX_IDENT_LEN {
        return Err(invalid_input(format!(
            "invalid {field}: length {} out of bounds (1..={MAX_IDENT_LEN})",
            raw.len()
        )));
    }
    // [协议] US-ASCII (RFC 20)：0x00..0x1F 与 0x7F 为控制字符，禁止进入复合键标识符
    if raw
        .bytes()
        .any(|b| b == SEP as u8 || b == b'|' || b < 0x20 || b == 0x7f)
    {
        return Err(invalid_input(format!(
            "invalid {field}: contains forbidden delimiter or control byte"
        )));
    }
    Ok(())
}

pub(crate) fn normalize_tenant(tenant: Option<&str>) -> Option<&str> {
    tenant.filter(|t| !t.is_empty())
}

pub(crate) fn validate_tag(tag: &str, allowed_prefix: char) -> Result<()> {
    validate_ident(tag, "tag")?;
    if !tag.starts_with(allowed_prefix) {
        return Err(invalid_input(format!(
            "invalid ns15 tag '{tag}': must start with '{allowed_prefix}'"
        )));
    }
    Ok(())
}

pub(crate) fn scoped_tag_prefix(
    tenant: Option<&str>,
    allowed_prefix: char,
    tag: &str,
) -> Result<Vec<u8>> {
    validate_tag(tag, allowed_prefix)?;
    let prefix = match normalize_tenant(tenant) {
        Some(t) => {
            validate_ident(t, "tenant")?;
            format!("t:{t}|{tag}{SEP}")
        }
        None => format!("{tag}{SEP}"),
    };
    Ok(prefix.into_bytes())
}

pub(crate) fn scoped_key_parts(
    tenant: Option<&str>,
    allowed_prefix: char,
    tag: &str,
    parts: &[&str],
) -> Result<Vec<u8>> {
    let mut key = scoped_tag_prefix(tenant, allowed_prefix, tag)?;
    for (idx, part) in parts.iter().enumerate() {
        validate_ident(part, "key_part")?;
        if idx > 0 {
            key.push(SEP as u8);
        }
        key.extend_from_slice(part.as_bytes());
    }
    Ok(key)
}

fn check_payload_len(payload: &[u8]) -> Result<()> {
    if payload.len() > MAX_PAYLOAD_BYTES {
        return Err(Error::ValueTooLarge {
            size: payload.len(),
            limit: MAX_PAYLOAD_BYTES,
        });
    }
    Ok(())
}

/// Compress raw payload bytes with zstd while enforcing [`MAX_PAYLOAD_BYTES`].
pub fn encode_zstd_payload(raw: &[u8]) -> Result<Vec<u8>> {
    check_payload_len(raw)?;
    let comp = compress_snapshot(raw, DEFAULT_COMPRESS_LEVEL);
    check_payload_len(&comp)?;
    Ok(comp)
}

/// Decompress a zstd payload created by [`encode_zstd_payload`] with [`MAX_PAYLOAD_BYTES`] bound.
pub fn decode_zstd_payload(blob: &[u8]) -> Result<Vec<u8>> {
    check_payload_len(blob)?;
    pagesift_compress::decompress(blob, MAX_PAYLOAD_BYTES)
        .map_err(|e| Error::Corrupt(format!("ns15 payload decompress: {e}")))
}

pub(crate) fn get_raw(
    store: &Store,
    tenant: Option<&str>,
    allowed_prefix: char,
    tag: &str,
    parts: &[&str],
) -> Result<Option<Vec<u8>>> {
    let key = scoped_key_parts(tenant, allowed_prefix, tag, parts)?;
    Ok(store.get(ns::RESOLVE, &key)?.map(|(_, v)| v))
}

pub(crate) fn put_raw(
    store: &Store,
    tenant: Option<&str>,
    allowed_prefix: char,
    tag: &str,
    parts: &[&str],
    payload: &[u8],
) -> Result<()> {
    check_payload_len(payload)?;
    let key = scoped_key_parts(tenant, allowed_prefix, tag, parts)?;
    store
        .put(ns::RESOLVE, &key, payload, now_store_ms())
        .map(drop)
}

pub(crate) fn delete_key(
    store: &Store,
    tenant: Option<&str>,
    allowed_prefix: char,
    tag: &str,
    parts: &[&str],
) -> Result<bool> {
    let key = scoped_key_parts(tenant, allowed_prefix, tag, parts)?;
    store.delete(ns::RESOLVE, &key)
}

pub(crate) fn contains_key(
    store: &Store,
    tenant: Option<&str>,
    allowed_prefix: char,
    tag: &str,
    parts: &[&str],
) -> Result<bool> {
    let key = scoped_key_parts(tenant, allowed_prefix, tag, parts)?;
    store.contains(ns::RESOLVE, &key)
}

pub(crate) fn list_parts(
    store: &Store,
    tenant: Option<&str>,
    allowed_prefix: char,
    tag: &str,
    prefix_parts: &[&str],
) -> Result<Vec<Vec<String>>> {
    for p in prefix_parts {
        validate_ident(p, "prefix_part")?;
    }
    let base_prefix = scoped_tag_prefix(tenant, allowed_prefix, tag)?;
    let keys = store.keys(ns::RESOLVE, |k| k.starts_with(&base_prefix))?;
    let mut out = Vec::new();
    for key in keys {
        let tail = &key[base_prefix.len()..];
        let parts: Vec<String> = if tail.is_empty() {
            Vec::new()
        } else {
            let tail_str = std::str::from_utf8(tail)
                .map_err(|e| Error::Corrupt(format!("invalid utf8 in ns15 key: {e}")))?;
            tail_str.split(SEP).map(str::to_owned).collect()
        };
        if parts.len() >= prefix_parts.len()
            && parts
                .iter()
                .zip(prefix_parts.iter())
                .all(|(a, b)| a.as_str() == *b)
        {
            out.push(parts);
        }
    }
    Ok(out)
}

enum PreparedOp<'a> {
    Put { key: Vec<u8>, payload: &'a [u8] },
    Delete { key: Vec<u8> },
}

fn prepare_ops<'a>(
    tenant: Option<&str>,
    allowed_prefix: char,
    ops: &'a [StoreWriteOp],
) -> Result<Vec<PreparedOp<'a>>> {
    let mut prepared = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            StoreWriteOp::Put {
                tag,
                parts,
                payload,
            } => {
                check_payload_len(payload)?;
                let part_refs: Vec<&str> = parts.iter().map(String::as_str).collect();
                let key = scoped_key_parts(tenant, allowed_prefix, tag, &part_refs)?;
                prepared.push(PreparedOp::Put { key, payload });
            }
            StoreWriteOp::Delete { tag, parts } => {
                let part_refs: Vec<&str> = parts.iter().map(String::as_str).collect();
                let key = scoped_key_parts(tenant, allowed_prefix, tag, &part_refs)?;
                prepared.push(PreparedOp::Delete { key });
            }
        }
    }
    Ok(prepared)
}

pub(crate) fn commit_batch(
    store: &Store,
    tenant: Option<&str>,
    allowed_prefix: char,
    ops: &[StoreWriteOp],
) -> Result<()> {
    let prepared = prepare_ops(tenant, allowed_prefix, ops)?;
    if prepared.is_empty() {
        return Ok(());
    }
    let now = now_store_ms();
    let mut tx = store.atomic_tx();
    for op in prepared {
        match op {
            PreparedOp::Put { key, payload } => {
                tx.put(ns::RESOLVE, &key, payload, now)?;
            }
            PreparedOp::Delete { key } => {
                tx.delete(ns::RESOLVE, &key)?;
            }
        }
    }
    tx.commit()
}

pub(crate) fn append_bounded_event(
    store: &Store,
    tenant: Option<&str>,
    allowed_prefix: char,
    tag: &str,
    seq: u64,
    payload: &[u8],
    max_keep: usize,
) -> Result<()> {
    check_payload_len(payload)?;
    let seq_str = format!("{seq:020}");
    let key = scoped_key_parts(tenant, allowed_prefix, tag, &[&seq_str])?;
    let base_prefix = scoped_tag_prefix(tenant, allowed_prefix, tag)?;
    let now = now_store_ms();

    let mut tx = store.atomic_tx();
    tx.put(ns::RESOLVE, &key, payload, now)?;
    let keys = tx.keys_matching(ns::RESOLVE, &base_prefix)?;
    if keys.len() > max_keep {
        let prune = keys.len() - max_keep;
        for old_key in &keys[..prune] {
            tx.delete(ns::RESOLVE, old_key)?;
        }
    }
    tx.commit()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cas_put_with_generation(
    store: &Store,
    tenant: Option<&str>,
    allowed_prefix: char,
    gen_tag: &str,
    gen_parts: &[&str],
    expected_instance: Option<&str>,
    expected_gen: u64,
    new_instance: &str,
    extra_ops: &[StoreWriteOp],
) -> Result<CasOutcome> {
    if let Some(exp) = expected_instance {
        validate_ident(exp, "expected_instance")?;
    }
    validate_ident(new_instance, "new_instance")?;
    let gen_key = scoped_key_parts(tenant, allowed_prefix, gen_tag, gen_parts)?;
    let prepared = prepare_ops(tenant, allowed_prefix, extra_ops)?;
    for op in &prepared {
        let op_key = match op {
            PreparedOp::Put { key, .. } => key,
            PreparedOp::Delete { key } => key,
        };
        if op_key == &gen_key {
            return Err(invalid_input(
                "extra_ops must not target the CAS generation key itself",
            ));
        }
    }

    let now = now_store_ms();
    let mut tx = store.atomic_tx();
    let new_generation = match tx.get(ns::RESOLVE, &gen_key)? {
        Some((_, raw)) => {
            let current: GenerationRecord = serde_json::from_slice(&raw)
                .map_err(|e| Error::Corrupt(format!("decode ns15 generation record: {e}")))?;
            if expected_gen == 0
                || current.generation != expected_gen
                || expected_instance != Some(current.instance_id.as_str())
            {
                return Ok(CasOutcome::Stale {
                    current_instance: Some(current.instance_id),
                    current_generation: Some(current.generation),
                });
            }
            current
                .generation
                .checked_add(1)
                .ok_or_else(|| invalid_input("generation counter overflow"))?
        }
        None => {
            if expected_gen != 0 {
                return Ok(CasOutcome::Stale {
                    current_instance: None,
                    current_generation: None,
                });
            }
            1
        }
    };

    let next_rec = GenerationRecord {
        instance_id: new_instance.to_owned(),
        generation: new_generation,
        updated_at_ms: now,
    };
    let rec_bytes = serde_json::to_vec(&next_rec)
        .map_err(|e| Error::Corrupt(format!("encode ns15 generation record: {e}")))?;
    tx.put(ns::RESOLVE, &gen_key, &rec_bytes, now)?;
    for op in prepared {
        match op {
            PreparedOp::Put { key, payload } => {
                tx.put(ns::RESOLVE, &key, payload, now)?;
            }
            PreparedOp::Delete { key } => {
                tx.delete(ns::RESOLVE, &key)?;
            }
        }
    }
    tx.commit()?;
    Ok(CasOutcome::Committed { new_generation })
}

#[cfg(test)]
mod tests {
    use pagesift_graph::resolve::{
        ConclusionRecord, EpistemicKind, EvidenceBelnap, ProofStandard, RESOLVE_SCHEMA_VERSION,
        ResolutionState, ScopeDependency, ScopeDomainKind,
    };

    use super::*;
    use crate::Config;

    #[test]
    fn resolve_mesh_compute_runtime_do_not_collide_in_shared_tenant() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(Config::new(dir.path())).unwrap();
        let tenant = Some("acct:shared");

        let rs = store.resolve_for(tenant);
        let mesh = store.mesh_for(tenant);
        let comp = store.compute_for(tenant);
        let rt = store.runtime_for(tenant);

        let rec = ConclusionRecord {
            schema_version: RESOLVE_SCHEMA_VERSION,
            conclusion_id: "con_1".to_owned(),
            version: 1,
            content_digest: "dg-1".to_owned(),
            epistemic_kind: EpistemicKind::Conclusion,
            domain: None,
            query: None,
            answer_text: "ok".to_owned(),
            belnap: EvidenceBelnap::SUPPORTED,
            state: ResolutionState::Supported,
            proof_standard: ProofStandard::Preponderance,
            claims: Vec::new(),
            scope: ScopeDependency {
                domain_kind: ScopeDomainKind::OpenWorld,
                source_ids: Vec::new(),
                subject_keys: Vec::new(),
                observed_entities: Vec::new(),
                scope_predicates: Vec::new(),
                has_negative_or_universal_dependency: false,
                as_of_ms: None,
                effective_at_ms: None,
            },
            assumptions: Vec::new(),
            exceptions: Vec::new(),
            parent_conclusion_ids: Vec::new(),
            dependent_unit_ids: Vec::new(),
            dependent_resource_keys: Vec::new(),
            origin_roots: Vec::new(),
            independent_support_roots: Vec::new(),
            independent_refute_roots: Vec::new(),
            provenance: None,
            cut_set_analysis: None,
            unresolved_gaps: Vec::new(),
            counter_audit: None,
            corrections: Vec::new(),
            stale_reason: None,
            verifier_version: "v1".to_owned(),
            model_id: None,
            created_at_ms: 100,
            updated_at_ms: 100,
            checked_at_ms: 100,
        };
        rs.commit_conclusion(rec, None, "init").unwrap();

        mesh.put_raw("mcon", &["con_1"], b"mesh-data").unwrap();
        comp.put_raw("kcon", &["con_1"], b"compute-data").unwrap();
        rt.put_raw("wcon", &["con_1"], b"runtime-data").unwrap();

        assert_eq!(
            rs.get_conclusion("con_1").unwrap().unwrap().answer_text,
            "ok"
        );
        assert_eq!(
            mesh.get_raw("mcon", &["con_1"]).unwrap(),
            Some(b"mesh-data".to_vec())
        );
        assert_eq!(
            comp.get_raw("kcon", &["con_1"]).unwrap(),
            Some(b"compute-data".to_vec())
        );
        assert_eq!(
            rt.get_raw("wcon", &["con_1"]).unwrap(),
            Some(b"runtime-data".to_vec())
        );

        assert_eq!(
            mesh.list_parts("mcon", &[]).unwrap(),
            vec![vec!["con_1".to_string()]]
        );
        assert_eq!(
            comp.list_parts("kcon", &[]).unwrap(),
            vec![vec!["con_1".to_string()]]
        );
        assert_eq!(
            rt.list_parts("wcon", &[]).unwrap(),
            vec![vec!["con_1".to_string()]]
        );

        // Test ABA fence across delete + recreate and batch Delete
        assert_eq!(
            rt.cas_put_with_generation("wgen", &["job1"], None, 0, "inst-a", &[])
                .unwrap(),
            CasOutcome::Committed { new_generation: 1 }
        );
        rt.commit_batch(&[StoreWriteOp::Delete {
            tag: "wgen".into(),
            parts: vec!["job1".into()],
        }])
        .unwrap();
        assert_eq!(
            rt.cas_put_with_generation("wgen", &["job1"], None, 0, "inst-b", &[])
                .unwrap(),
            CasOutcome::Committed { new_generation: 1 }
        );
        // Old inst-a expecting (inst-a, 1) must see Stale even though generation is 1 again!
        assert_eq!(
            rt.cas_put_with_generation("wgen", &["job1"], Some("inst-a"), 1, "inst-a", &[])
                .unwrap(),
            CasOutcome::Stale {
                current_instance: Some("inst-b".into()),
                current_generation: Some(1),
            }
        );

        // Self-targeting extra_ops is rejected
        assert!(
            rt.cas_put_with_generation(
                "wgen",
                &["job1"],
                Some("inst-b"),
                1,
                "inst-b",
                &[StoreWriteOp::Put {
                    tag: "wgen".into(),
                    parts: vec!["job1".into()],
                    payload: b"corrupt".to_vec(),
                }],
            )
            .is_err()
        );
    }
}
