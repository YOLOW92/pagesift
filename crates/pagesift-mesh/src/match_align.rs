//! Cross-node / cross-lingual entity, unit, and claim alignment (`mmtc`, `mort`).
//!
//! Uses `pagesift_graph::norm` for deterministic unit/currency/period comparison and
//! `pagesift_graph::independence` for `originRoot` lineage deduplication.
//! Never force-merges incompatible units, currencies, or periods based on text similarity.

use std::collections::{BTreeMap, BTreeSet};

use pagesift_graph::independence::{OriginRelation, SourceLineage, compute_source_lineage};
use pagesift_graph::model::DocNode;
use pagesift_graph::norm::{
    NormalizedValue, ValueComparison, compare_normalized, normalize_field_key,
    normalize_field_value_with_currency,
};
use pagesift_graph::normalize_resource_key;
use pagesift_graph::provenance::ProvenanceEdge;
use pagesift_store::{MeshStore, StoreWriteOp};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::MeshError;
use crate::trust::short_id;

/// [策略] 跨语言常见字段别名映射表，用于无模型确定性对齐（如价格/营收/版本/容量）。
const FIELD_ALIAS_MAP: &[(&str, &str)] = &[
    ("价格", "price"),
    ("售价", "price"),
    ("単価", "price"),
    ("precio", "price"),
    ("prix", "price"),
    ("营收", "revenue"),
    ("收入", "revenue"),
    ("売上", "revenue"),
    ("ingresos", "revenue"),
    ("内存", "memory"),
    ("メモリ", "memory"),
    ("memoria", "memory"),
    ("版本", "version"),
    ("发布日期", "published_date"),
];

/// Input candidate claim/entity from a federated node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MatchCandidate {
    pub candidate_id: String,
    pub node_id: String,
    pub entity_id: String,
    pub field_name: String,
    pub value: Value,
    #[serde(default)]
    pub context_currency: Option<String>,
    pub source_url: String,
    #[serde(default)]
    pub origin_root: Option<String>,
    #[serde(default)]
    pub valid_window_ms: Option<(u64, u64)>,
    #[serde(default)]
    pub aliases: Vec<String>,
}

/// Alignment relation between two candidates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MatchRelation {
    ExactMatch,
    EquivalentAlias,
    Conflict,
    Uncertain,
}

/// Reversible match link persisted under `mmtc\x1f{match_id}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntityMatchLink {
    pub match_id: String,
    pub left_candidate_id: String,
    pub right_candidate_id: String,
    pub canonical_entity: String,
    pub canonical_field: String,
    pub relation: MatchRelation,
    pub reason: String,
    pub active: bool,
    pub created_at_ms: u64,
}

/// Persistent `originRoot` index entry stored under `mort\x1f{origin_key}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OriginRootEntry {
    pub origin_root_key: String,
    pub member_resource_keys: BTreeSet<String>,
    pub observing_nodes: BTreeSet<String>,
}

/// Persistent cross-node `originRoot` lineage index.
#[derive(Debug, Clone, Default)]
pub struct OriginRootIndex {
    entries: BTreeMap<String, OriginRootEntry>,
}

impl OriginRootIndex {
    pub fn load(store: &MeshStore<'_>) -> Result<Self, MeshError> {
        let mut entries = BTreeMap::new();
        for parts in store.list_parts("mort", &[])? {
            if let Some(key) = parts.first()
                && let Some(raw) = store.get_raw("mort", &[key])?
            {
                let entry: OriginRootEntry = serde_json::from_slice(&raw)
                    .map_err(|e| MeshError::Codec(format!("decode OriginRootEntry: {e}")))?;
                entries.insert(entry.origin_root_key.clone(), entry);
            }
        }
        Ok(Self { entries })
    }

    pub fn register_observation(
        &mut self,
        origin_root_key: impl Into<String>,
        resource_key: impl Into<String>,
        node_id: impl Into<String>,
    ) {
        let root = normalize_resource_key(&origin_root_key.into());
        let res = normalize_resource_key(&resource_key.into());
        let entry = self
            .entries
            .entry(root.clone())
            .or_insert_with(|| OriginRootEntry {
                origin_root_key: root,
                member_resource_keys: BTreeSet::new(),
                observing_nodes: BTreeSet::new(),
            });
        entry.member_resource_keys.insert(res);
        entry.observing_nodes.insert(node_id.into());
    }

    pub fn persist(&self, store: &MeshStore<'_>) -> Result<(), MeshError> {
        let mut ops = Vec::with_capacity(self.entries.len());
        for (k, entry) in &self.entries {
            let payload = serde_json::to_vec(entry)
                .map_err(|e| MeshError::Codec(format!("encode OriginRootEntry: {e}")))?;
            ops.push(StoreWriteOp::Put {
                tag: "mort".into(),
                parts: vec![k.clone()],
                payload,
            });
        }
        store.commit_batch(&ops)?;
        Ok(())
    }

    pub fn entries(&self) -> &BTreeMap<String, OriginRootEntry> {
        &self.entries
    }
}

/// Output of aligning cross-node candidates and folding `originRoot` lineages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MatchOutcome {
    pub links: Vec<EntityMatchLink>,
    pub independent_origin_roots: Vec<String>,
    pub collapsed_origin_roots: usize,
    pub conflict_count: usize,
}

pub fn canonicalize_field(field_name: &str) -> String {
    let trimmed = field_name.trim();
    for (alias, canonical) in FIELD_ALIAS_MAP {
        if trimmed.eq_ignore_ascii_case(alias) || trimmed == *alias {
            return (*canonical).to_owned();
        }
    }
    normalize_field_key(trimmed)
}

pub fn canonicalize_entity(entity_id: &str) -> String {
    entity_id
        .trim()
        .to_ascii_uppercase()
        .replace([' ', '_'], "-")
}

fn windows_overlap(a: Option<(u64, u64)>, b: Option<(u64, u64)>) -> bool {
    match (a, b) {
        (Some((s1, e1)), Some((s2, e2))) => s1 <= e2 && s2 <= e1,
        _ => true,
    }
}

fn same_entity_anchor(a: &MatchCandidate, b: &MatchCandidate) -> bool {
    let ca = canonicalize_entity(&a.entity_id);
    let cb = canonicalize_entity(&b.entity_id);
    if ca == cb {
        return true;
    }
    let a_aliases: BTreeSet<String> = a
        .aliases
        .iter()
        .chain(std::iter::once(&a.entity_id))
        .map(|s| canonicalize_entity(s))
        .collect();
    let b_aliases: BTreeSet<String> = b
        .aliases
        .iter()
        .chain(std::iter::once(&b.entity_id))
        .map(|s| canonicalize_entity(s))
        .collect();
    !a_aliases.is_disjoint(&b_aliases)
}

pub fn resolve_candidate_origin_root(
    c: &MatchCandidate,
    lineage: &BTreeMap<String, SourceLineage>,
) -> String {
    if let Some(explicit) = c.origin_root.as_deref()
        && !explicit.trim().is_empty()
    {
        return normalize_resource_key(explicit);
    }
    let res_key = normalize_resource_key(&c.source_url);
    lineage
        .get(&res_key)
        .map(|l| l.origin_root_key.clone())
        .unwrap_or(res_key)
}

pub fn align_candidates(
    store: &MeshStore<'_>,
    items: &[MatchCandidate],
    nodes: &[DocNode],
    provenance: &[ProvenanceEdge],
    now_ms: u64,
) -> Result<MatchOutcome, MeshError> {
    let lineage = compute_source_lineage(nodes, provenance);
    let mut origin_index = OriginRootIndex::load(store)?;
    let mut roots_seen = BTreeSet::new();
    let mut normalized: Vec<(&MatchCandidate, String, NormalizedValue, String)> =
        Vec::with_capacity(items.len());

    for item in items {
        let field = canonicalize_field(&item.field_name);
        let norm_val = normalize_field_value_with_currency(
            &field,
            &item.value,
            item.context_currency.as_deref(),
        );
        let root = resolve_candidate_origin_root(item, &lineage);
        let res_key = normalize_resource_key(&item.source_url);
        origin_index.register_observation(&root, &res_key, &item.node_id);
        roots_seen.insert(root.clone());
        normalized.push((item, field, norm_val, root));
    }

    let mut links = Vec::new();
    let mut conflict_count = 0usize;
    let mut write_ops = Vec::new();

    for i in 0..normalized.len() {
        for j in (i + 1)..normalized.len() {
            let (left, l_field, l_val, l_root) = &normalized[i];
            let (right, r_field, r_val, r_root) = &normalized[j];
            if l_field != r_field || !same_entity_anchor(left, right) {
                continue;
            }
            let (relation, reason) = if !windows_overlap(
                left.valid_window_ms,
                right.valid_window_ms,
            ) {
                (
                    MatchRelation::Conflict,
                    "incompatible valid time windows; refusing forced merge".to_owned(),
                )
            } else {
                match compare_normalized(l_val, r_val) {
                    ValueComparison::Equal => {
                        if left.field_name == right.field_name && left.entity_id == right.entity_id
                        {
                            (
                                MatchRelation::ExactMatch,
                                format!("exact normalized match under root {l_root}"),
                            )
                        } else {
                            (
                                MatchRelation::EquivalentAlias,
                                format!(
                                    "aligned alias/field '{l_field}' across roots ({l_root}, {r_root})"
                                ),
                            )
                        }
                    }
                    ValueComparison::UnitOrCurrencyMismatch => (
                        MatchRelation::Conflict,
                        "unit/currency/period mismatch; never force-merged".to_owned(),
                    ),
                    ValueComparison::ValueMismatch => (
                        MatchRelation::Conflict,
                        "value mismatch for identical entity/field".to_owned(),
                    ),
                    ValueComparison::UnitOrCurrencyUnspecified => (
                        MatchRelation::Uncertain,
                        "unit or currency unspecified on at least one side".to_owned(),
                    ),
                }
            };
            if relation == MatchRelation::Conflict {
                conflict_count += 1;
            }
            let match_id = short_id("mtc", &[&left.candidate_id, &right.candidate_id, l_field]);
            let link = EntityMatchLink {
                match_id: match_id.clone(),
                left_candidate_id: left.candidate_id.clone(),
                right_candidate_id: right.candidate_id.clone(),
                canonical_entity: canonicalize_entity(&left.entity_id),
                canonical_field: l_field.clone(),
                relation,
                reason,
                active: true,
                created_at_ms: now_ms,
            };
            let payload = serde_json::to_vec(&link)
                .map_err(|e| MeshError::Codec(format!("encode EntityMatchLink: {e}")))?;
            write_ops.push(StoreWriteOp::Put {
                tag: "mmtc".into(),
                parts: vec![match_id],
                payload,
            });
            links.push(link);
        }
    }

    // Count collapsed mirrors/citations across nodes.
    let mut collapsed_origin_roots = 0usize;
    let mut root_claims: BTreeMap<String, usize> = BTreeMap::new();
    for (_, _, _, root) in &normalized {
        *root_claims.entry(root.clone()).or_insert(0) += 1;
    }
    for count in root_claims.values() {
        if *count > 1 {
            collapsed_origin_roots += count - 1;
        }
    }
    // Also count provenance mirrors/redirects explicitly detected by OriginRelation.
    for (_, _, _, root) in &normalized {
        if let Some(lin) = lineage.get(root)
            && !matches!(lin.relation, OriginRelation::Independent)
        {
            collapsed_origin_roots = collapsed_origin_roots.max(1);
        }
    }

    origin_index.persist(store)?;
    store.commit_batch(&write_ops)?;

    Ok(MatchOutcome {
        links,
        independent_origin_roots: roots_seen.into_iter().collect(),
        collapsed_origin_roots,
        conflict_count,
    })
}

/// Reversible unlink: marks a match link inactive without deleting audit history.
pub fn unlink_match(store: &MeshStore<'_>, match_id: &str) -> Result<EntityMatchLink, MeshError> {
    let raw = store
        .get_raw("mmtc", &[match_id])?
        .ok_or_else(|| MeshError::NotFound(format!("match '{match_id}' not found")))?;
    let mut link: EntityMatchLink = serde_json::from_slice(&raw)
        .map_err(|e| MeshError::Codec(format!("decode EntityMatchLink: {e}")))?;
    link.active = false;
    let payload = serde_json::to_vec(&link)
        .map_err(|e| MeshError::Codec(format!("encode EntityMatchLink: {e}")))?;
    store.put_raw("mmtc", &[match_id], &payload)?;
    Ok(link)
}
