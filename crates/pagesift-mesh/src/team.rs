//! Multi-node collaborative research task division (`mtm`), Jaccard overlap deduplication,
//! and dependency-preserving synthesis DAG (strictly non-chat, preserving conflicts and OpenGaps).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use pagesift_graph::resolve::detect_dependency_cycle;
use pagesift_store::MeshStore;
use serde::{Deserialize, Serialize};

use crate::MeshError;
use crate::match_align::canonicalize_entity;
use crate::trust::{
    AclPolicy, AntiLeakageGuard, ForwardedProvenance, LeakageAggregateItem, LeakageCheckInput,
    MIN_AGG_GROUP_SIZE, RevocationList, TenantContext, record_audit,
};

/// [策略] 默认工作包 Jaccard 重叠合并阈值 0.5：重叠度 >= 50% 且时间窗口相交时合并由主责节点执行，避免重复抓取。
pub const DEFAULT_JACCARD_OVERLAP_THRESHOLD: f64 = 0.5;

/// Execution state of a research [`WorkPackage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkPackageStatus {
    Planned,
    MergedIntoPrimary,
    Completed,
    Partial,
    Blocked,
}

/// Explicit unresolved knowledge gap preserved through synthesis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenGap {
    pub gap_id: String,
    pub package_id: String,
    pub description: String,
}

/// Cross-domain/cross-node conflict preserved through synthesis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SynthesisConflict {
    pub conflict_id: String,
    pub left_package_id: String,
    pub right_package_id: String,
    pub detail: String,
}

/// Domain-tagged collaborative research work package (not chat orchestration).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkPackage {
    pub package_id: String,
    pub domain: String,
    pub subject_keys: BTreeSet<String>,
    pub topic_tokens: BTreeSet<String>,
    pub time_window_ms: Option<(u64, u64)>,
    pub assigned_node: String,
    pub depends_on: Vec<String>,
    pub status: WorkPackageStatus,
    #[serde(default)]
    pub merged_from_packages: Vec<String>,
    #[serde(default)]
    pub conclusion_id: Option<String>,
    #[serde(default)]
    pub origin_roots: BTreeSet<String>,
    #[serde(default)]
    pub open_gaps: Vec<OpenGap>,
    #[serde(default)]
    pub conflicts: Vec<SynthesisConflict>,
    pub acl: AclPolicy,
    pub provenance: ForwardedProvenance,
}

/// Collaborative research plan persisted under `mtm\x1f{team_id}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamPlan {
    pub team_id: String,
    pub goal: String,
    pub packages: Vec<WorkPackage>,
    pub merged_duplicates: usize,
    pub created_at_ms: u64,
}

/// Dependency-preserving synthesis output across work packages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamSynthesisResult {
    pub team_id: String,
    pub topological_order: Vec<String>,
    pub conclusion_ids: Vec<String>,
    pub independent_origin_roots: Vec<String>,
    pub preserved_conflicts: Vec<SynthesisConflict>,
    pub open_gaps: Vec<OpenGap>,
    pub partial: bool,
}

fn package_feature_set(pkg: &WorkPackage) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    for s in &pkg.subject_keys {
        set.insert(format!("sub:{}", canonicalize_entity(s)));
    }
    for t in &pkg.topic_tokens {
        set.insert(format!("tok:{}", t.trim().to_ascii_lowercase()));
    }
    set
}

fn time_windows_overlap(a: Option<(u64, u64)>, b: Option<(u64, u64)>) -> bool {
    match (a, b) {
        (Some((s1, e1)), Some((s2, e2))) => s1 <= e2 && s2 <= e1,
        _ => true,
    }
}

pub fn jaccard_similarity(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count();
    let union = a.union(b).count();
    if union == 0 {
        0.0
    } else {
        inter as f64 / union as f64
    }
}

/// Create and persist a [`TeamPlan`] after detecting and deduplicating overlapping work packages.
pub fn create_and_dedup_team_plan(
    store: &MeshStore<'_>,
    team_id: impl Into<String>,
    goal: impl Into<String>,
    mut packages: Vec<WorkPackage>,
    overlap_threshold: f64,
    auth: &TenantContext,
    now_ms: u64,
) -> Result<TeamPlan, MeshError> {
    let revocations = RevocationList::load(store)?;
    revocations.ensure_not_revoked(&[&auth.tenant_id, &auth.actor_id])?;

    let threshold = if overlap_threshold.is_finite() {
        overlap_threshold.clamp(0.0, 1.0)
    } else {
        DEFAULT_JACCARD_OVERLAP_THRESHOLD
    };

    let features: Vec<BTreeSet<String>> = packages.iter().map(package_feature_set).collect();
    let mut merged_into: BTreeMap<usize, usize> = BTreeMap::new();
    let mut merged_duplicates = 0usize;

    for i in 0..packages.len() {
        if merged_into.contains_key(&i) {
            continue;
        }
        for j in (i + 1)..packages.len() {
            if merged_into.contains_key(&j) {
                continue;
            }
            if !time_windows_overlap(packages[i].time_window_ms, packages[j].time_window_ms) {
                continue;
            }
            let sim = jaccard_similarity(&features[i], &features[j]);
            if sim >= threshold {
                merged_into.insert(j, i);
                merged_duplicates += 1;
            }
        }
    }

    let mut id_remap: BTreeMap<String, String> = BTreeMap::new();
    for (dup_idx, primary_idx) in &merged_into {
        let dup_id = packages[*dup_idx].package_id.clone();
        let primary_id = packages[*primary_idx].package_id.clone();
        id_remap.insert(dup_id.clone(), primary_id);
        let dup_roots = packages[*dup_idx].origin_roots.clone();
        let dup_tokens = packages[*dup_idx].topic_tokens.clone();
        packages[*primary_idx].origin_roots.extend(dup_roots);
        packages[*primary_idx].topic_tokens.extend(dup_tokens);
        packages[*primary_idx].merged_from_packages.push(dup_id);
        packages[*dup_idx].status = WorkPackageStatus::MergedIntoPrimary;
    }

    for pkg in &mut packages {
        for dep in &mut pkg.depends_on {
            if let Some(target) = id_remap.get(dep) {
                *dep = target.clone();
            }
        }
        pkg.depends_on.retain(|d| d != &pkg.package_id);
    }

    let plan = TeamPlan {
        team_id: team_id.into(),
        goal: goal.into(),
        packages,
        merged_duplicates,
        created_at_ms: now_ms,
    };
    let bytes =
        serde_json::to_vec(&plan).map_err(|e| MeshError::Codec(format!("encode TeamPlan: {e}")))?;
    store.put_raw("mtm", &[&plan.team_id], &bytes)?;
    record_audit(
        store,
        auth,
        "create_team_plan",
        true,
        &format!("team={} merged={merged_duplicates}", plan.team_id),
        now_ms,
    )?;
    Ok(plan)
}

pub fn load_team_plan(store: &MeshStore<'_>, team_id: &str) -> Result<TeamPlan, MeshError> {
    let raw = store
        .get_raw("mtm", &[team_id])?
        .ok_or_else(|| MeshError::NotFound(format!("team plan '{team_id}' not found")))?;
    serde_json::from_slice(&raw).map_err(|e| MeshError::Codec(format!("decode TeamPlan: {e}")))
}

/// Synthesize a [`TeamPlan`] into a dependency-preserving DAG result.
/// Enforces pre-aggregate [`AntiLeakageGuard`] BEFORE aggregating package outputs.
pub fn synthesize_team_plan(
    store: &MeshStore<'_>,
    team_id: &str,
    auth: &TenantContext,
    min_agg_group_size: usize,
    now_ms: u64,
) -> Result<TeamSynthesisResult, MeshError> {
    let plan = load_team_plan(store, team_id)?;
    let revocations = RevocationList::load(store)?;

    let active_packages: Vec<&WorkPackage> = plan
        .packages
        .iter()
        .filter(|p| p.status != WorkPackageStatus::MergedIntoPrimary)
        .collect();

    // Pre-aggregate ACL & derived-leakage guard across all active package outputs!
    let leakage_items: Vec<LeakageAggregateItem> = active_packages
        .iter()
        .map(|p| LeakageAggregateItem {
            item_id: p.package_id.clone(),
            acl: p.acl.clone(),
            provenance: p.provenance.clone(),
            payload_digest: p.conclusion_id.clone().unwrap_or_default(),
        })
        .collect();
    let leakage_input = LeakageCheckInput {
        action: format!("team_synthesize:{team_id}"),
        target_node_id: None,
        is_aggregate_or_derived: true,
        items: leakage_items,
    };
    let filtered = AntiLeakageGuard::filter_before_aggregate(
        auth,
        &revocations,
        &leakage_input,
        min_agg_group_size.max(MIN_AGG_GROUP_SIZE),
    )?;
    let permitted: BTreeSet<&str> = filtered
        .permitted_item_ids
        .iter()
        .map(String::as_str)
        .collect();

    let by_id: BTreeMap<&str, &WorkPackage> = active_packages
        .iter()
        .filter(|p| permitted.contains(p.package_id.as_str()))
        .map(|p| (p.package_id.as_str(), *p))
        .collect();

    // Cycle check via pagesift-graph::resolve::detect_dependency_cycle
    let mut indegree: BTreeMap<String, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for id in by_id.keys() {
        indegree.insert((*id).to_owned(), 0);
    }
    for (id, pkg) in &by_id {
        let active_deps: Vec<String> = pkg
            .depends_on
            .iter()
            .filter(|d| by_id.contains_key(d.as_str()))
            .cloned()
            .collect();
        if let Some(cycle) = detect_dependency_cycle(id, &active_deps, |node_id| {
            by_id
                .get(node_id)
                .map(|p| {
                    p.depends_on
                        .iter()
                        .filter(|d| by_id.contains_key(d.as_str()))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default()
        }) {
            return Err(MeshError::InvalidInput(format!(
                "dependency cycle in team plan '{team_id}': {cycle:?}"
            )));
        }
        for dep in active_deps {
            *indegree.entry((*id).to_owned()).or_insert(0) += 1;
            dependents.entry(dep).or_default().push((*id).to_owned());
        }
    }

    let mut queue: VecDeque<String> = indegree
        .iter()
        .filter(|(_, deg)| **deg == 0)
        .map(|(id, _)| id.clone())
        .collect();
    let mut topological_order = Vec::with_capacity(by_id.len());
    while let Some(curr) = queue.pop_front() {
        topological_order.push(curr.clone());
        if let Some(children) = dependents.get(&curr) {
            for child in children {
                if let Some(deg) = indegree.get_mut(child) {
                    *deg -= 1;
                    if *deg == 0 {
                        queue.push_back(child.clone());
                    }
                }
            }
        }
    }

    let mut conclusion_ids = Vec::new();
    let mut independent_origin_roots = BTreeSet::new();
    let mut preserved_conflicts = Vec::new();
    let mut open_gaps = Vec::new();
    let mut partial = filtered.dropped_unauthorized > 0;

    for pkg_id in &topological_order {
        if let Some(pkg) = by_id.get(pkg_id.as_str()) {
            if pkg.status != WorkPackageStatus::Completed {
                partial = true;
            }
            if let Some(cid) = &pkg.conclusion_id {
                conclusion_ids.push(cid.clone());
            }
            independent_origin_roots.extend(pkg.origin_roots.iter().cloned());
            preserved_conflicts.extend(pkg.conflicts.iter().cloned());
            open_gaps.extend(pkg.open_gaps.iter().cloned());
        }
    }

    record_audit(
        store,
        auth,
        "synthesize_team_plan",
        true,
        &format!(
            "team={} nodes={} conclusions={} conflicts={} gaps={}",
            team_id,
            topological_order.len(),
            conclusion_ids.len(),
            preserved_conflicts.len(),
            open_gaps.len()
        ),
        now_ms,
    )?;

    Ok(TeamSynthesisResult {
        team_id: team_id.to_owned(),
        topological_order,
        conclusion_ids,
        independent_origin_roots: independent_origin_roots.into_iter().collect(),
        preserved_conflicts,
        open_gaps,
        partial,
    })
}
