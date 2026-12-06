//! Partial recompilation preserving verified [`CompletedStepSnapshot`]s whose inputs match.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::RuntimeError;
use crate::compile::{
    CompletedStepSnapshot, PlanStep, PlanStepKind, TaskPlan, compute_step_input_digest,
    validate_plan_auth_and_route, validate_plan_dag,
};
use crate::task::{TaskBudget, TaskContract, TaskOutcomeState};

// [策略] 局部重编译降级检索最小保留 Token 配额 512
const REPLAN_TOKEN_MIN: usize = 512;

/// Output of [`crate::compile::DynamicCompiler::partial_recompile`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartialRecompileResult {
    pub plan: TaskPlan,
    pub preserved_snapshots: Vec<CompletedStepSnapshot>,
    pub invalidated_step_ids: Vec<String>,
    pub replanned_step_ids: Vec<String>,
}

pub(crate) fn partial_recompile_impl(
    contract: &TaskContract,
    prev_plan: &TaskPlan,
    completed: &[CompletedStepSnapshot],
    failed_step_id: &str,
    failure_reason: &str,
    new_budget: Option<&TaskBudget>,
) -> Result<PartialRecompileResult, RuntimeError> {
    if !prev_plan.steps.iter().any(|s| s.step_id == failed_step_id) {
        return Err(RuntimeError::InvalidInput(format!(
            "failed_step_id '{failed_step_id}' does not exist in plan '{}'",
            prev_plan.plan_id
        )));
    }

    let mut forward_adj: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (from, to) in &prev_plan.edges {
        forward_adj
            .entry(from.clone())
            .or_default()
            .push(to.clone());
    }
    for step in &prev_plan.steps {
        for dep in &step.depends_on {
            forward_adj
                .entry(dep.clone())
                .or_default()
                .push(step.step_id.clone());
        }
    }

    let mut invalidated: BTreeSet<String> = BTreeSet::new();
    let mut queue = VecDeque::new();
    invalidated.insert(failed_step_id.to_owned());
    queue.push_back(failed_step_id.to_owned());
    while let Some(curr) = queue.pop_front() {
        if let Some(children) = forward_adj.get(&curr) {
            for next in children {
                if invalidated.insert(next.clone()) {
                    queue.push_back(next.clone());
                }
            }
        }
    }

    let effective_budget = new_budget.copied().unwrap_or(contract.budget);
    let completed_map: BTreeMap<&str, &CompletedStepSnapshot> =
        completed.iter().map(|c| (c.step_id.as_str(), c)).collect();

    let mut preserved_snapshots = Vec::new();
    let mut replanned_step_ids = Vec::new();
    let mut new_steps = Vec::with_capacity(prev_plan.steps.len());
    let mut digest_map: BTreeMap<String, String> = BTreeMap::new();

    for orig in &prev_plan.steps {
        if !invalidated.contains(&orig.step_id) {
            let mut kept = orig.clone();
            kept.input_digest = compute_step_input_digest(&kept, &digest_map);
            digest_map.insert(kept.step_id.clone(), kept.input_digest.clone());
            if let Some(snap) = completed_map.get(orig.step_id.as_str())
                && snap.input_digest == kept.input_digest
                && snap.outcome == TaskOutcomeState::Done
            {
                preserved_snapshots.push((*snap).clone());
            }
            new_steps.push(kept);
        } else {
            let mut updated = orig.clone();
            if orig.step_id == failed_step_id {
                updated = build_fallback_step(orig, contract, &effective_budget, failure_reason);
            }
            updated.input_digest = compute_step_input_digest(&updated, &digest_map);
            digest_map.insert(updated.step_id.clone(), updated.input_digest.clone());
            replanned_step_ids.push(updated.step_id.clone());
            new_steps.push(updated);
        }
    }

    let next_version = prev_plan.plan_version.saturating_add(1);
    let mut loop_bounds = BTreeMap::new();
    let mut edges = Vec::new();
    for s in &new_steps {
        loop_bounds.insert(s.step_id.clone(), s.max_iterations);
        for dep in &s.depends_on {
            edges.push((dep.clone(), s.step_id.clone()));
        }
    }

    let plan = TaskPlan {
        plan_id: format!("pln_{}_{}", contract.task_id, next_version),
        task_id: contract.task_id.clone(),
        plan_version: next_version,
        goal_signature_hash: prev_plan.goal_signature_hash.clone(),
        steps: new_steps,
        edges,
        loop_bounds,
        template_id: None,
    };
    validate_plan_dag(&plan)?;
    validate_plan_auth_and_route(contract, &plan)?;

    Ok(PartialRecompileResult {
        plan,
        preserved_snapshots,
        invalidated_step_ids: invalidated.into_iter().collect(),
        replanned_step_ids,
    })
}

fn build_fallback_step(
    orig: &PlanStep,
    contract: &TaskContract,
    budget: &TaskBudget,
    failure_reason: &str,
) -> PlanStep {
    let mut next = orig.clone();
    next.kind = match &orig.kind {
        PlanStepKind::LoopSync { target, .. } => {
            if contract.auth.permits_tool("context.search") {
                next.required_tool = "context.search".to_owned();
                next.required_hosts.clear();
                PlanStepKind::ContextSearchPack {
                    query: format!("{target} ({failure_reason})"),
                    max_tokens: (budget.max_tokens / 2)
                        .max(REPLAN_TOKEN_MIN)
                        .min(budget.max_tokens.max(1)),
                }
            } else {
                next.required_tool = "resolve.check".to_owned();
                next.required_hosts.clear();
                PlanStepKind::ResolveCheck {
                    conclusion_id: format!("con_fallback_{}", orig.step_id),
                    min_roots: 1,
                }
            }
        }
        PlanStepKind::ContextSearchPack { query, max_tokens } => {
            let narrowed = (*max_tokens / 2)
                .max(REPLAN_TOKEN_MIN)
                .min(budget.max_tokens.max(1));
            PlanStepKind::ContextSearchPack {
                query: format!("{query} [narrowed: {failure_reason}]"),
                max_tokens: narrowed,
            }
        }
        PlanStepKind::MeshQuery { topic, .. } => {
            if contract.auth.permits_tool("context.search") {
                next.required_tool = "context.search".to_owned();
                next.required_hosts.clear();
                PlanStepKind::ContextSearchPack {
                    query: format!("local_fallback:{topic}"),
                    max_tokens: budget.max_tokens.max(1),
                }
            } else {
                next.required_tool = "resolve.check".to_owned();
                next.required_hosts.clear();
                PlanStepKind::ResolveCheck {
                    conclusion_id: format!("con_fallback_{}", orig.step_id),
                    min_roots: 1,
                }
            }
        }
        PlanStepKind::ComputeCalc { calc_id, .. } => {
            next.required_tool = "resolve.check".to_owned();
            next.required_hosts.clear();
            PlanStepKind::ResolveCheck {
                conclusion_id: format!("con_fallback_{calc_id}"),
                min_roots: 1,
            }
        }
        PlanStepKind::ModelAssist { .. } => {
            next.required_tool = "resolve.check".to_owned();
            next.required_hosts.clear();
            PlanStepKind::ResolveCheck {
                conclusion_id: format!("con_fallback_{}", orig.step_id),
                min_roots: 1,
            }
        }
        PlanStepKind::ResolveCheck { conclusion_id, .. } => PlanStepKind::ResolveCheck {
            conclusion_id: format!("{conclusion_id}_recheck"),
            min_roots: 1,
        },
    };
    next
}
