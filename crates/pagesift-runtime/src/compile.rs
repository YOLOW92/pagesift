//! Dynamic dependency planner (`Loop`/`Context`/`Resolve`/`Mesh`/`Compute`/`Models`)
//! with deterministic DAG validation and partial recompilation that preserves verified
//! [`CompletedStepSnapshot`]s whose inputs are unchanged.

use std::collections::{BTreeMap, BTreeSet};

use pagesift_graph::resolve::detect_dependency_cycle;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::RuntimeError;
pub use crate::compile_replan::PartialRecompileResult;
use crate::compile_replan::partial_recompile_impl;
use crate::route::{ControlPlaneFence, RouteRequest, StepCapabilityNeed, route_step};
use crate::task::{RouteMode, TaskBudget, TaskContract, TaskOutcomeState};

// [策略] 步骤默认最大局部循环迭代上界 8 次，防止无界自旋
const DEFAULT_STEP_MAX_ITERATIONS: u32 = 8;
// [策略] 步骤输入/输出内容摘要十六进制截取 16 字节（32 hex 字符）
const DIGEST_HEX_BYTES: usize = 16;

/// Heterogeneous runtime operators spanning Loop, Context, Resolve, Mesh, Compute, and Models.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum PlanStepKind {
    LoopSync {
        target: String,
        #[serde(default)]
        host: Option<String>,
        max_pages: usize,
    },
    ContextSearchPack {
        query: String,
        max_tokens: usize,
    },
    ResolveCheck {
        conclusion_id: String,
        min_roots: usize,
    },
    MeshQuery {
        topic: String,
        entities: Vec<String>,
        domains: BTreeSet<String>,
    },
    ComputeCalc {
        calc_id: String,
        formula_id: String,
        op: String,
    },
    ModelAssist {
        prompt_template: String,
        external: bool,
    },
}

impl PlanStepKind {
    pub fn default_tool_name(&self) -> &'static str {
        match self {
            Self::LoopSync { .. } => "loop.fetch",
            Self::ContextSearchPack { .. } => "context.search",
            Self::ResolveCheck { .. } => "resolve.check",
            Self::MeshQuery { .. } => "mesh.query",
            Self::ComputeCalc { .. } => "compute.calc",
            Self::ModelAssist { .. } => "model.assist",
        }
    }

    pub fn capability_need(&self) -> StepCapabilityNeed {
        match self {
            Self::LoopSync { .. }
            | Self::ContextSearchPack { .. }
            | Self::ResolveCheck { .. }
            | Self::MeshQuery { .. }
            | Self::ComputeCalc { .. } => StepCapabilityNeed::DeterministicNative,
            Self::ModelAssist { .. } => StepCapabilityNeed::OpenSemanticGap,
        }
    }
}

/// Single step node inside a compiled [`TaskPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanStep {
    pub step_id: String,
    pub kind: PlanStepKind,
    pub required_tool: String,
    #[serde(default)]
    pub required_hosts: Vec<String>,
    pub input_digest: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub max_iterations: u32,
}

/// Compiled task execution DAG (`wpln`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskPlan {
    pub plan_id: String,
    pub task_id: String,
    pub plan_version: u64,
    pub goal_signature_hash: String,
    pub steps: Vec<PlanStep>,
    pub edges: Vec<(String, String)>,
    pub loop_bounds: BTreeMap<String, u32>,
    #[serde(default)]
    pub template_id: Option<String>,
}

/// Persisted snapshot of a completed step used for restart recovery & partial recompile reuse.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletedStepSnapshot {
    pub step_id: String,
    pub input_digest: String,
    pub output_digest: String,
    pub outcome: TaskOutcomeState,
    pub output_summary: serde_json::Value,
    pub completed_at_ms: u64,
}

/// Sanitized structural template stored in `wlrn`.
///
/// Strictly strips ALL `AuthScope` / tenant / caller credentials so reuse NEVER inherits auth.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SanitizedPlanTemplate {
    pub template_id: String,
    pub goal_signature_hash: String,
    pub steps: Vec<PlanStep>,
    pub edges: Vec<(String, String)>,
    pub loop_bounds: BTreeMap<String, u32>,
}

impl SanitizedPlanTemplate {
    pub fn from_plan(template_id: impl Into<String>, plan: &TaskPlan) -> Self {
        Self {
            template_id: template_id.into(),
            goal_signature_hash: plan.goal_signature_hash.clone(),
            steps: plan.steps.clone(),
            edges: plan.edges.clone(),
            loop_bounds: plan.loop_bounds.clone(),
        }
    }
}

/// Dynamic planner and partial recompiler across Loop/Context/Resolve/Mesh/Compute/Models.
pub struct DynamicCompiler;

impl DynamicCompiler {
    /// Compile a [`TaskPlan`] for `contract`, optionally re-binding a mature template.
    ///
    /// Zero inherited auth: every step in `mature_template` MUST pass `contract.auth` &
    /// `contract.route_mode` checks before entering the compiled plan.
    pub fn compile(
        contract: &TaskContract,
        mature_template: Option<&SanitizedPlanTemplate>,
    ) -> Result<TaskPlan, RuntimeError> {
        let sig = contract.goal_signature_hash();
        let plan = if let Some(tmpl) = mature_template {
            Self::rebind_template(contract, tmpl, &sig)?
        } else {
            Self::synthesize_dynamic(contract, &sig)?
        };
        validate_plan_dag(&plan)?;
        validate_plan_auth_and_route(contract, &plan)?;
        Ok(plan)
    }

    fn rebind_template(
        contract: &TaskContract,
        tmpl: &SanitizedPlanTemplate,
        sig: &str,
    ) -> Result<TaskPlan, RuntimeError> {
        let mut steps = Vec::with_capacity(tmpl.steps.len());
        let mut digest_map: BTreeMap<String, String> = BTreeMap::new();
        for orig in &tmpl.steps {
            let mut step = orig.clone();
            step.input_digest = compute_step_input_digest(&step, &digest_map);
            digest_map.insert(step.step_id.clone(), step.input_digest.clone());
            steps.push(step);
        }
        Ok(TaskPlan {
            plan_id: format!("pln_{}_{}", contract.task_id, 1),
            task_id: contract.task_id.clone(),
            plan_version: 1,
            goal_signature_hash: sig.to_owned(),
            steps,
            edges: tmpl.edges.clone(),
            loop_bounds: tmpl.loop_bounds.clone(),
            template_id: Some(tmpl.template_id.clone()),
        })
    }

    fn synthesize_dynamic(contract: &TaskContract, sig: &str) -> Result<TaskPlan, RuntimeError> {
        // Validate any host/tool explicitly demanded by hard constraints first.
        for hc in &contract.hard_constraints {
            for tool in &hc.required_tools {
                if !contract.auth.permits_tool(tool) {
                    return Err(RuntimeError::Unauthorized(format!(
                        "hard constraint '{}' requires tool '{tool}' denied by AuthScope",
                        hc.constraint_id
                    )));
                }
            }
            for host in &hc.required_hosts {
                if !contract.auth.permits_host(host) {
                    return Err(RuntimeError::Unauthorized(format!(
                        "hard constraint '{}' requires host '{host}' denied by AuthScope",
                        hc.constraint_id
                    )));
                }
            }
        }

        let mut steps: Vec<PlanStep> = Vec::new();
        let mut edges: Vec<(String, String)> = Vec::new();
        let mut loop_bounds: BTreeMap<String, u32> = BTreeMap::new();
        let mut digest_map: BTreeMap<String, String> = BTreeMap::new();

        let target_label = contract
            .target_objects
            .first()
            .cloned()
            .unwrap_or_else(|| contract.goal.clone());
        let primary_host = extract_host_from_target(&target_label);

        if contract.auth.permits_tool("loop.fetch")
            && primary_host
                .as_deref()
                .is_none_or(|h| contract.auth.permits_host(h))
        {
            let mut s1 = PlanStep {
                step_id: "s1_loop_sync".to_owned(),
                kind: PlanStepKind::LoopSync {
                    target: target_label.clone(),
                    host: primary_host.clone(),
                    max_pages: contract.budget.max_pages.max(1),
                },
                required_tool: "loop.fetch".to_owned(),
                required_hosts: primary_host.into_iter().collect(),
                input_digest: String::new(),
                depends_on: Vec::new(),
                max_iterations: DEFAULT_STEP_MAX_ITERATIONS,
            };
            s1.input_digest = compute_step_input_digest(&s1, &digest_map);
            digest_map.insert(s1.step_id.clone(), s1.input_digest.clone());
            loop_bounds.insert(s1.step_id.clone(), s1.max_iterations);
            steps.push(s1);
        }

        let ctx_deps: Vec<String> = steps
            .last()
            .map(|s| vec![s.step_id.clone()])
            .unwrap_or_default();
        if contract.auth.permits_tool("context.search") {
            let mut s2 = PlanStep {
                step_id: "s2_context_pack".to_owned(),
                kind: PlanStepKind::ContextSearchPack {
                    query: contract.goal.clone(),
                    max_tokens: contract.budget.max_tokens.max(1),
                },
                required_tool: "context.search".to_owned(),
                required_hosts: Vec::new(),
                input_digest: String::new(),
                depends_on: ctx_deps.clone(),
                max_iterations: 1,
            };
            s2.input_digest = compute_step_input_digest(&s2, &digest_map);
            digest_map.insert(s2.step_id.clone(), s2.input_digest.clone());
            for dep in &ctx_deps {
                edges.push((dep.clone(), s2.step_id.clone()));
            }
            loop_bounds.insert(s2.step_id.clone(), 1);
            steps.push(s2);
        }

        if contract.auth.allow_remote_mesh && contract.auth.permits_tool("mesh.query") {
            let deps: Vec<String> = steps
                .last()
                .map(|s| vec![s.step_id.clone()])
                .unwrap_or_default();
            let mut s3 = PlanStep {
                step_id: "s3_mesh_query".to_owned(),
                kind: PlanStepKind::MeshQuery {
                    topic: contract.goal.clone(),
                    entities: contract.target_objects.clone(),
                    domains: BTreeSet::new(),
                },
                required_tool: "mesh.query".to_owned(),
                required_hosts: Vec::new(),
                input_digest: String::new(),
                depends_on: deps.clone(),
                max_iterations: 1,
            };
            s3.input_digest = compute_step_input_digest(&s3, &digest_map);
            digest_map.insert(s3.step_id.clone(), s3.input_digest.clone());
            for dep in &deps {
                edges.push((dep.clone(), s3.step_id.clone()));
            }
            loop_bounds.insert(s3.step_id.clone(), 1);
            steps.push(s3);
        }

        let goal_lower = contract.goal.to_ascii_lowercase();
        let needs_compute = contract.auth.permits_tool("compute.calc")
            && (goal_lower.contains("calc")
                || goal_lower.contains("metric")
                || goal_lower.contains("growth")
                || goal_lower.contains("ratio")
                || goal_lower.contains("compute")
                || contract
                    .hard_constraints
                    .iter()
                    .any(|hc| hc.required_tools.iter().any(|t| t == "compute.calc")));
        if needs_compute {
            let deps: Vec<String> = steps
                .last()
                .map(|s| vec![s.step_id.clone()])
                .unwrap_or_default();
            let mut s4 = PlanStep {
                step_id: "s4_compute_calc".to_owned(),
                kind: PlanStepKind::ComputeCalc {
                    calc_id: format!("clc_{}", contract.task_id),
                    formula_id: sig.to_owned(),
                    op: "growth_rate".to_owned(),
                },
                required_tool: "compute.calc".to_owned(),
                required_hosts: Vec::new(),
                input_digest: String::new(),
                depends_on: deps.clone(),
                max_iterations: 1,
            };
            s4.input_digest = compute_step_input_digest(&s4, &digest_map);
            digest_map.insert(s4.step_id.clone(), s4.input_digest.clone());
            for dep in &deps {
                edges.push((dep.clone(), s4.step_id.clone()));
            }
            loop_bounds.insert(s4.step_id.clone(), 1);
            steps.push(s4);
        }

        let needs_model_step = contract.route_mode == RouteMode::Model
            || (contract.route_mode == RouteMode::Assisted
                && (goal_lower.contains("semantic_gap") || goal_lower.contains("llm")));
        if needs_model_step {
            let deps: Vec<String> = steps
                .last()
                .map(|s| vec![s.step_id.clone()])
                .unwrap_or_default();
            let mut s5 = PlanStep {
                step_id: "s5_model_assist".to_owned(),
                kind: PlanStepKind::ModelAssist {
                    prompt_template: contract.goal.clone(),
                    external: contract.auth.allow_external_llm,
                },
                required_tool: "model.assist".to_owned(),
                required_hosts: Vec::new(),
                input_digest: String::new(),
                depends_on: deps.clone(),
                max_iterations: 1,
            };
            s5.input_digest = compute_step_input_digest(&s5, &digest_map);
            digest_map.insert(s5.step_id.clone(), s5.input_digest.clone());
            for dep in &deps {
                edges.push((dep.clone(), s5.step_id.clone()));
            }
            loop_bounds.insert(s5.step_id.clone(), 1);
            steps.push(s5);
        }

        let min_roots = contract
            .hard_constraints
            .iter()
            .map(|c| c.min_independent_roots)
            .max()
            .unwrap_or(1);
        let final_deps: Vec<String> = steps
            .last()
            .map(|s| vec![s.step_id.clone()])
            .unwrap_or_default();
        let mut s_fin = PlanStep {
            step_id: "s_resolve_check".to_owned(),
            kind: PlanStepKind::ResolveCheck {
                conclusion_id: format!("con_{}", contract.task_id),
                min_roots,
            },
            required_tool: "resolve.check".to_owned(),
            required_hosts: Vec::new(),
            input_digest: String::new(),
            depends_on: final_deps.clone(),
            max_iterations: 1,
        };
        s_fin.input_digest = compute_step_input_digest(&s_fin, &digest_map);
        for dep in &final_deps {
            edges.push((dep.clone(), s_fin.step_id.clone()));
        }
        loop_bounds.insert(s_fin.step_id.clone(), 1);
        steps.push(s_fin);

        Ok(TaskPlan {
            plan_id: format!("pln_{}_{}", contract.task_id, 1),
            task_id: contract.task_id.clone(),
            plan_version: 1,
            goal_signature_hash: sig.to_owned(),
            steps,
            edges,
            loop_bounds,
            template_id: None,
        })
    }

    /// Partially recompile `prev_plan` starting from `failed_step_id`, preserving verified
    /// [`CompletedStepSnapshot`]s outside the invalidated downstream subgraph whose inputs match.
    pub fn partial_recompile(
        contract: &TaskContract,
        prev_plan: &TaskPlan,
        completed: &[CompletedStepSnapshot],
        failed_step_id: &str,
        failure_reason: &str,
        new_budget: Option<&TaskBudget>,
    ) -> Result<PartialRecompileResult, RuntimeError> {
        partial_recompile_impl(
            contract,
            prev_plan,
            completed,
            failed_step_id,
            failure_reason,
            new_budget,
        )
    }
}

pub(crate) fn validate_plan_dag(plan: &TaskPlan) -> Result<(), RuntimeError> {
    let mut deps_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for step in &plan.steps {
        deps_map.insert(step.step_id.clone(), step.depends_on.clone());
    }
    for (from, to) in &plan.edges {
        let entry = deps_map.entry(to.clone()).or_default();
        if !entry.contains(from) {
            entry.push(from.clone());
        }
    }
    for step in &plan.steps {
        let parents = deps_map.get(&step.step_id).cloned().unwrap_or_default();
        if let Some(cycle) = detect_dependency_cycle(&step.step_id, &parents, |id| {
            deps_map.get(id).cloned().unwrap_or_default()
        }) {
            return Err(RuntimeError::CycleDetected(cycle));
        }
    }
    Ok(())
}

/// Validates every step in `plan` against the newly submitted `contract.auth` and `route_mode`.
pub(crate) fn validate_plan_auth_and_route(
    contract: &TaskContract,
    plan: &TaskPlan,
) -> Result<(), RuntimeError> {
    let whitelisted_tools: BTreeSet<String> = contract.auth.allowed_tools.clone();
    for step in &plan.steps {
        ControlPlaneFence::enforce_step_whitelist(
            &contract.auth,
            &step.required_tool,
            &step.required_hosts,
            &whitelisted_tools,
        )?;
        match &step.kind {
            PlanStepKind::MeshQuery { .. } if !contract.auth.allow_remote_mesh => {
                return Err(RuntimeError::Unauthorized(format!(
                    "step '{}' requires allow_remote_mesh denied by tenant '{}'",
                    step.step_id, contract.auth.tenant_id
                )));
            }
            PlanStepKind::LoopSync { host: Some(h), .. } if !contract.auth.permits_host(h) => {
                return Err(RuntimeError::Unauthorized(format!(
                    "step '{}' target host '{h}' denied by tenant '{}'",
                    step.step_id, contract.auth.tenant_id
                )));
            }
            PlanStepKind::ModelAssist { external, .. } => {
                let req = RouteRequest {
                    step_id: step.step_id.clone(),
                    tool_name: step.required_tool.clone(),
                    target_host: None,
                    capability_need: StepCapabilityNeed::OpenSemanticGap,
                    requires_external_llm: *external,
                    requires_local_model: !*external,
                    estimated_cost_e4: 0,
                    estimated_tokens: 0,
                    reusable_template_id: None,
                };
                let _ = route_step(contract, &req)?;
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn compute_step_input_digest(
    step: &PlanStep,
    upstream_digests: &BTreeMap<String, String>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(step.step_id.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(step.required_tool.as_bytes());
    hasher.update(b"\x1f");
    if let Ok(kind_bytes) = serde_json::to_vec(&step.kind) {
        hasher.update(&kind_bytes);
    }
    for host in &step.required_hosts {
        hasher.update(b"\x1f");
        hasher.update(host.as_bytes());
    }
    let mut sorted_deps = step.depends_on.clone();
    sorted_deps.sort();
    for dep in sorted_deps {
        hasher.update(b"\x1f");
        hasher.update(dep.as_bytes());
        if let Some(d) = upstream_digests.get(&dep) {
            hasher.update(b":");
            hasher.update(d.as_bytes());
        }
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(DIGEST_HEX_BYTES * 2);
    for b in &digest[..DIGEST_HEX_BYTES] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

pub(crate) fn extract_host_from_target(target: &str) -> Option<String> {
    let trimmed = target.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let host_port = rest.split('/').next()?;
    let host = host_port.split(':').next()?.trim().to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}
