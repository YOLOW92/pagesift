//! Parameterized task composition (`wcmp`) with DFS dependency cycle rejection
//! and strict privilege intersection (`effective_auth = parent.auth ∩ child_declared_auth`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use pagesift_graph::resolve::detect_dependency_cycle;
use pagesift_store::RuntimeStore;
use serde::{Deserialize, Serialize};

use crate::RuntimeError;
use crate::task::{AuthScope, TaskBudget, TaskContract};

// [策略] 组合任务在持续调度下的最大迭代上限封顶 1024 次，防止无界循环
const MAX_COMPOSITE_ITERATIONS: u32 = 1024;

/// Single parameterized subtask inside a [`CompositeTaskSpec`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtaskNode {
    pub node_id: String,
    pub template_task_id: String,
    pub goal: String,
    #[serde(default)]
    pub target_objects: Vec<String>,
    pub declared_auth: AuthScope,
    #[serde(default)]
    pub budget_share: TaskBudget,
    #[serde(default)]
    pub parameter_bindings: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

/// Declarative multi-task composition request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompositeTaskSpec {
    pub composite_id: String,
    pub parent_contract: TaskContract,
    pub subtasks: Vec<SubtaskNode>,
    /// Bounded periodic iteration limit for `Live` execution (replaces cyclic self-references).
    #[serde(default = "default_max_iterations")]
    pub max_iterations: u32,
}

fn default_max_iterations() -> u32 {
    1
}

/// Compiled, privilege-checked subtask bound to its intersected [`AuthScope`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoundSubtask {
    pub node_id: String,
    pub effective_auth: AuthScope,
    pub contract: TaskContract,
    pub depends_on: Vec<String>,
}

/// Persisted validated composite plan (`wcmp\x1f{composite_id}`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompositePlan {
    pub composite_id: String,
    pub tenant_id: String,
    pub max_iterations: u32,
    pub bound_subtasks: Vec<BoundSubtask>,
    pub execution_order: Vec<String>,
    pub persisted_at_ms: u64,
}

/// Validate dependency acyclicity and privilege bounds, bind subtasks, and persist `wcmp`.
pub fn compose_and_persist(
    store: &RuntimeStore<'_>,
    spec: &CompositeTaskSpec,
    now_ms: u64,
) -> Result<CompositePlan, RuntimeError> {
    if spec.composite_id.trim().is_empty() {
        return Err(RuntimeError::InvalidInput(
            "composite_id must be non-empty".to_owned(),
        ));
    }
    if spec.subtasks.is_empty() {
        return Err(RuntimeError::InvalidInput(
            "CompositeTaskSpec requires at least one subtask".to_owned(),
        ));
    }
    if spec.max_iterations == 0 || spec.max_iterations > MAX_COMPOSITE_ITERATIONS {
        return Err(RuntimeError::InvalidInput(format!(
            "max_iterations {} out of bounds (1..={MAX_COMPOSITE_ITERATIONS})",
            spec.max_iterations
        )));
    }

    let mut node_ids = BTreeSet::new();
    let mut adj: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for sub in &spec.subtasks {
        if sub.node_id.trim().is_empty() {
            return Err(RuntimeError::InvalidInput(
                "subtask node_id must be non-empty".to_owned(),
            ));
        }
        if !node_ids.insert(sub.node_id.clone()) {
            return Err(RuntimeError::InvalidInput(format!(
                "duplicate subtask node_id '{}'",
                sub.node_id
            )));
        }
        adj.insert(sub.node_id.clone(), sub.depends_on.clone());
    }

    for sub in &spec.subtasks {
        for dep in &sub.depends_on {
            if !node_ids.contains(dep) {
                return Err(RuntimeError::InvalidInput(format!(
                    "subtask '{}' depends on unknown node '{dep}'",
                    sub.node_id
                )));
            }
        }
    }

    // 1. Cycle detection via `pagesift_graph::resolve::detect_dependency_cycle`.
    for sub in &spec.subtasks {
        if let Some(cycle) = detect_dependency_cycle(&sub.node_id, &sub.depends_on, |id| {
            adj.get(id).cloned().unwrap_or_default()
        }) {
            return Err(RuntimeError::CycleDetected(cycle));
        }
    }

    // 2. Strict privilege intersection & escalation rejection.
    let parent_auth = &spec.parent_contract.auth;
    let mut bound_subtasks = Vec::with_capacity(spec.subtasks.len());
    for sub in &spec.subtasks {
        if let Err(reason) = parent_auth.check_child_within_parent(&sub.declared_auth) {
            return Err(RuntimeError::PrivilegeEscalation(format!(
                "subtask '{}': {reason}",
                sub.node_id
            )));
        }
        let effective_auth = parent_auth.intersect(&sub.declared_auth);
        let clamped_budget = sub.budget_share.clamp_to(&spec.parent_contract.budget);
        let bound_goal = render_bound_goal(&sub.goal, &sub.parameter_bindings);

        let contract = TaskContract {
            task_id: format!("{}__{}", spec.composite_id, sub.node_id),
            goal: bound_goal,
            target_objects: if sub.target_objects.is_empty() {
                spec.parent_contract.target_objects.clone()
            } else {
                sub.target_objects.clone()
            },
            hard_constraints: spec.parent_contract.hard_constraints.clone(),
            preferences: spec.parent_contract.preferences.clone(),
            acceptance: spec.parent_contract.acceptance.clone(),
            auth: effective_auth.clone(),
            budget: clamped_budget,
            route_mode: spec.parent_contract.route_mode,
            continuous: spec.parent_contract.continuous,
        };

        bound_subtasks.push(BoundSubtask {
            node_id: sub.node_id.clone(),
            effective_auth,
            contract,
            depends_on: sub.depends_on.clone(),
        });
    }

    // 3. Deterministic topological ordering (Kahn's algorithm).
    let execution_order = topological_order(&spec.subtasks)?;

    let plan = CompositePlan {
        composite_id: spec.composite_id.clone(),
        tenant_id: parent_auth.tenant_id.clone(),
        max_iterations: spec.max_iterations,
        bound_subtasks,
        execution_order,
        persisted_at_ms: now_ms,
    };
    let bytes = serde_json::to_vec(&plan)
        .map_err(|e| RuntimeError::InvalidInput(format!("encode CompositePlan: {e}")))?;
    store.put_raw("wcmp", &[&plan.composite_id], &bytes)?;
    Ok(plan)
}

pub fn load_composite_plan(
    store: &RuntimeStore<'_>,
    composite_id: &str,
) -> Result<Option<CompositePlan>, RuntimeError> {
    let Some(raw) = store.get_raw("wcmp", &[composite_id])? else {
        return Ok(None);
    };
    let plan: CompositePlan = serde_json::from_slice(&raw)
        .map_err(|e| RuntimeError::InvalidInput(format!("decode CompositePlan: {e}")))?;
    Ok(Some(plan))
}

fn render_bound_goal(template: &str, params: &BTreeMap<String, serde_json::Value>) -> String {
    let mut out = template.to_owned();
    for (k, v) in params {
        let placeholder = format!("{{{{{k}}}}}");
        let rep = match v {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        out = out.replace(&placeholder, &rep);
    }
    out
}

fn topological_order(subtasks: &[SubtaskNode]) -> Result<Vec<String>, RuntimeError> {
    let mut in_degree: BTreeMap<String, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for sub in subtasks {
        in_degree.insert(sub.node_id.clone(), sub.depends_on.len());
        for dep in &sub.depends_on {
            dependents
                .entry(dep.clone())
                .or_default()
                .push(sub.node_id.clone());
        }
    }
    let mut ready: VecDeque<String> = in_degree
        .iter()
        .filter(|(_, deg)| **deg == 0)
        .map(|(id, _)| id.clone())
        .collect();
    let mut order = Vec::with_capacity(subtasks.len());
    while let Some(id) = ready.pop_front() {
        order.push(id.clone());
        if let Some(children) = dependents.get(&id) {
            for child in children {
                if let Some(deg) = in_degree.get_mut(child) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.push_back(child.clone());
                    }
                }
            }
        }
    }
    if order.len() != subtasks.len() {
        let cyclic: Vec<String> = in_degree
            .into_iter()
            .filter_map(|(id, deg)| (deg > 0).then_some(id))
            .collect();
        return Err(RuntimeError::CycleDetected(cyclic));
    }
    Ok(order)
}
