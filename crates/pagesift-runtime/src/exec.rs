//! Step execution engine backing [`RuntimeService`] across Loop/Context/Resolve/Mesh/Compute/Models.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use pagesift_compute::types::CalcArtifact;
use pagesift_mesh::ExecutionBudgetSnapshot;
use pagesift_mesh::link::FederatedQueryRequest;
use pagesift_mesh::trust::TenantContext;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::compile::{CompletedStepSnapshot, PlanStep, PlanStepKind, TaskPlan};
use crate::learn::PlanExperienceTable;
use crate::live::{GenerationToken, LiveTaskState, commit_step_with_fence};
use crate::route::{
    ControlPlaneFence, RouteRequest, UntrustedData, route_step as policy_route_step,
};
use crate::task::{ExecutionPhase, RouteMode, TaskContract, TaskOutcomeState};
use crate::{
    DEFAULT_MESH_MAX_NODES, OUTPUT_DIGEST_BYTES, RuntimeError, RuntimeService, StepExecutionInput,
    StepExecutionOutput, TaskExecutionResult,
};

impl RuntimeService {
    pub(crate) async fn execute_plan_from_state(
        &self,
        contract: &TaskContract,
        plan: &TaskPlan,
        initial_snapshots: &[CompletedStepSnapshot],
        mut state: LiveTaskState,
        mut token: GenerationToken,
    ) -> Result<TaskExecutionResult, RuntimeError> {
        let started = Instant::now();
        let mut executed_step_ids = Vec::new();
        let mut skipped_completed_step_ids = Vec::new();
        let mut step_outputs: BTreeMap<String, Value> = BTreeMap::new();
        let mut total_model_cost_e4 = 0u64;
        let mut total_reverify_cost = 0.0f64;

        let snap_map: BTreeMap<&str, &CompletedStepSnapshot> = initial_snapshots
            .iter()
            .map(|s| (s.step_id.as_str(), s))
            .collect();
        let whitelisted_tools: BTreeSet<String> = contract.auth.allowed_tools.clone();
        let mut committed_terminal = false;

        for step in &plan.steps {
            if let Some(prev) = snap_map.get(step.step_id.as_str())
                && prev.input_digest == step.input_digest
                && prev.outcome == TaskOutcomeState::Done
            {
                skipped_completed_step_ids.push(step.step_id.clone());
                step_outputs.insert(step.step_id.clone(), prev.output_summary.clone());
                state.coverage.completed_parts.insert(step.step_id.clone());
                continue;
            }

            if started.elapsed().as_millis() as u64 > contract.budget.max_wall_ms {
                let rt = self.store.runtime_for(Some(&contract.auth.tenant_id));
                let (next_state, _) = commit_step_with_fence(
                    &rt,
                    &token,
                    None,
                    ExecutionPhase::Finished,
                    TaskOutcomeState::Budget,
                    state.coverage.clone(),
                    None,
                    Some("wall clock budget exceeded".to_owned()),
                    Self::now_ms(),
                )?;
                return Ok(TaskExecutionResult {
                    task_id: contract.task_id.clone(),
                    tenant_id: contract.auth.tenant_id.clone(),
                    plan: plan.clone(),
                    state: next_state,
                    used_mature_template: plan.template_id.clone(),
                    executed_step_ids,
                    skipped_completed_step_ids,
                    step_outputs,
                });
            }

            ControlPlaneFence::enforce_step_whitelist(
                &contract.auth,
                &step.required_tool,
                &step.required_hosts,
                &whitelisted_tools,
            )?;

            let route_req = RouteRequest {
                step_id: step.step_id.clone(),
                tool_name: step.required_tool.clone(),
                target_host: step.required_hosts.first().cloned(),
                capability_need: step.kind.capability_need(),
                requires_external_llm: matches!(
                    step.kind,
                    PlanStepKind::ModelAssist { external: true, .. }
                ),
                requires_local_model: matches!(
                    step.kind,
                    PlanStepKind::ModelAssist {
                        external: false,
                        ..
                    }
                ),
                estimated_cost_e4: 0,
                estimated_tokens: 0,
                reusable_template_id: plan.template_id.clone(),
            };
            let route_out = policy_route_step(contract, &route_req)?;
            if !route_out.suggested_state.is_terminal_success() {
                let rt = self.store.runtime_for(Some(&contract.auth.tenant_id));
                let (next_state, _) = commit_step_with_fence(
                    &rt,
                    &token,
                    None,
                    ExecutionPhase::Finished,
                    route_out.suggested_state,
                    state.coverage.clone(),
                    None,
                    route_out.gap_report,
                    Self::now_ms(),
                )?;
                return Ok(TaskExecutionResult {
                    task_id: contract.task_id.clone(),
                    tenant_id: contract.auth.tenant_id.clone(),
                    plan: plan.clone(),
                    state: next_state,
                    used_mature_template: plan.template_id.clone(),
                    executed_step_ids,
                    skipped_completed_step_ids,
                    step_outputs,
                });
            }

            let step_res = self.run_single_step(contract, step, &step_outputs).await?;

            // Inspect any untrusted external payloads through ControlPlaneFence BEFORE touching state.
            {
                let rt = self.store.runtime_for(Some(&contract.auth.tenant_id));
                for untrusted in &step_res.untrusted_payloads {
                    let _sanitized = ControlPlaneFence::inspect_and_sanitize_for_task(
                        untrusted,
                        &contract.auth,
                        Some(&rt),
                        Some(&contract.task_id),
                        Self::now_ms(),
                    )?;
                }
            }

            total_model_cost_e4 = total_model_cost_e4.saturating_add(step_res.model_cost_e4);
            total_reverify_cost += step_res.reverify_cost;
            if total_model_cost_e4 > contract.budget.max_cost_usd_e4 {
                let rt = self.store.runtime_for(Some(&contract.auth.tenant_id));
                let (next_state, _) = commit_step_with_fence(
                    &rt,
                    &token,
                    None,
                    ExecutionPhase::Finished,
                    TaskOutcomeState::Budget,
                    state.coverage.clone(),
                    step_res.side_effect,
                    Some("cost budget exhausted".to_owned()),
                    Self::now_ms(),
                )?;
                return Ok(TaskExecutionResult {
                    task_id: contract.task_id.clone(),
                    tenant_id: contract.auth.tenant_id.clone(),
                    plan: plan.clone(),
                    state: next_state,
                    used_mature_template: plan.template_id.clone(),
                    executed_step_ids,
                    skipped_completed_step_ids,
                    step_outputs,
                });
            }

            executed_step_ids.push(step.step_id.clone());
            step_outputs.insert(step.step_id.clone(), step_res.output.clone());

            if step_res.outcome == TaskOutcomeState::Done {
                state.coverage.completed_parts.insert(step.step_id.clone());
            } else {
                state
                    .coverage
                    .unsatisfied_conditions
                    .push(format!("{}:{:?}", step.step_id, step_res.outcome));
            }

            let snapshot = CompletedStepSnapshot {
                step_id: step.step_id.clone(),
                input_digest: step.input_digest.clone(),
                output_digest: digest_value(&step_res.output),
                outcome: step_res.outcome,
                output_summary: step_res.output.clone(),
                completed_at_ms: Self::now_ms(),
            };

            let is_last = step.step_id == plan.steps.last().map_or("", |s| s.step_id.as_str());
            let (next_phase, next_outcome) = if step_res.outcome != TaskOutcomeState::Done {
                let phase = if step_res.outcome == TaskOutcomeState::Waiting {
                    ExecutionPhase::Suspended
                } else {
                    ExecutionPhase::Finished
                };
                (phase, step_res.outcome)
            } else if is_last {
                let cov = state.coverage.coverage_ratio();
                let final_outcome = if cov >= contract.acceptance.min_coverage_ratio {
                    if contract.continuous {
                        TaskOutcomeState::Waiting
                    } else {
                        TaskOutcomeState::Done
                    }
                } else {
                    TaskOutcomeState::Partial
                };
                let final_phase = if contract.continuous {
                    ExecutionPhase::Suspended
                } else {
                    ExecutionPhase::Finished
                };
                (final_phase, final_outcome)
            } else {
                (ExecutionPhase::Executing, TaskOutcomeState::Waiting)
            };

            let rt = self.store.runtime_for(Some(&contract.auth.tenant_id));
            let (next_state, next_token) = commit_step_with_fence(
                &rt,
                &token,
                Some(snapshot),
                next_phase,
                next_outcome,
                state.coverage.clone(),
                step_res.side_effect,
                step_res.detail.clone(),
                Self::now_ms(),
            )?;
            state = next_state;
            token = next_token;

            if step_res.outcome != TaskOutcomeState::Done {
                committed_terminal = true;
                break;
            }
            if is_last {
                committed_terminal = true;
            }
        }

        if !committed_terminal {
            let cov = state.coverage.coverage_ratio();
            let final_outcome = if cov >= contract.acceptance.min_coverage_ratio {
                if contract.continuous {
                    TaskOutcomeState::Waiting
                } else {
                    TaskOutcomeState::Done
                }
            } else {
                TaskOutcomeState::Partial
            };
            let final_phase = if contract.continuous {
                ExecutionPhase::Suspended
            } else {
                ExecutionPhase::Finished
            };
            let rt = self.store.runtime_for(Some(&contract.auth.tenant_id));
            let (next_state, _) = commit_step_with_fence(
                &rt,
                &token,
                None,
                final_phase,
                final_outcome,
                state.coverage.clone(),
                None,
                None,
                Self::now_ms(),
            )?;
            state = next_state;
        }

        // Update PlanExperienceTable (strictly validated template reuse/fallback; zero Forge).
        {
            let rt = self.store.runtime_for(Some(&contract.auth.tenant_id));
            let record_state =
                if state.outcome_state == TaskOutcomeState::Waiting && contract.continuous {
                    TaskOutcomeState::Done
                } else {
                    state.outcome_state
                };
            let _ = PlanExperienceTable::record_outcome(
                &rt,
                contract,
                plan,
                record_state,
                state.coverage.coverage_ratio(),
                total_reverify_cost,
                total_model_cost_e4,
                started.elapsed().as_millis() as u64,
                Self::now_ms(),
            )?;
        }

        Ok(TaskExecutionResult {
            task_id: contract.task_id.clone(),
            tenant_id: contract.auth.tenant_id.clone(),
            plan: plan.clone(),
            state,
            used_mature_template: plan.template_id.clone(),
            executed_step_ids,
            skipped_completed_step_ids,
            step_outputs,
        })
    }

    async fn run_single_step(
        &self,
        contract: &TaskContract,
        step: &PlanStep,
        prior_outputs: &BTreeMap<String, Value>,
    ) -> Result<StepExecutionOutput, RuntimeError> {
        if let PlanStepKind::ModelAssist { external, .. } = &step.kind {
            if contract.route_mode == RouteMode::Native {
                return Err(RuntimeError::NativeOnlyBlocked(format!(
                    "step '{}' blocked under RouteMode::Native",
                    step.step_id
                )));
            }
            if *external && !contract.auth.allow_external_llm {
                return Err(RuntimeError::Unauthorized(
                    "external LLM not permitted by AuthScope".to_owned(),
                ));
            }
            if !*external && !contract.auth.allow_local_model && !contract.auth.allow_external_llm {
                return Err(RuntimeError::Unauthorized(
                    "local model not permitted by AuthScope".to_owned(),
                ));
            }
        }

        if let Some(exec) = &self.step_executor
            && exec.handles_kind(&step.kind)
        {
            return exec
                .execute_step(StepExecutionInput {
                    contract,
                    step,
                    prior_outputs,
                })
                .await;
        }

        match &step.kind {
            PlanStepKind::LoopSync {
                target,
                host,
                max_pages,
            } => Ok(StepExecutionOutput {
                outcome: TaskOutcomeState::Done,
                output: json!({
                    "target": target,
                    "host": host,
                    "maxPages": max_pages,
                    "synced": true
                }),
                untrusted_payloads: Vec::new(),
                side_effect: None,
                model_cost_e4: 0,
                reverify_cost: 0.0,
                detail: None,
            }),
            PlanStepKind::ContextSearchPack { query, max_tokens } => Ok(StepExecutionOutput {
                outcome: TaskOutcomeState::Done,
                output: json!({
                    "query": query,
                    "maxTokens": max_tokens,
                    "packedUnits": prior_outputs.len()
                }),
                untrusted_payloads: Vec::new(),
                side_effect: None,
                model_cost_e4: 0,
                reverify_cost: 0.0,
                detail: None,
            }),
            PlanStepKind::MeshQuery {
                topic,
                entities,
                domains,
            } => {
                let Some(mesh) = &self.mesh else {
                    return Ok(StepExecutionOutput {
                        outcome: TaskOutcomeState::Unknown,
                        output: json!({ "mesh": "unconfigured", "topic": topic }),
                        untrusted_payloads: Vec::new(),
                        side_effect: None,
                        model_cost_e4: 0,
                        reverify_cost: 0.0,
                        detail: Some("MeshProvider not wired in standalone mode".to_owned()),
                    });
                };
                let tenant_ctx = TenantContext::new(
                    &contract.auth.tenant_id,
                    &contract.auth.caller_id,
                    contract.auth.mesh_clearance,
                    contract.auth.mesh_scopes.iter().cloned(),
                    contract.auth.allow_derived_export,
                );
                let req = FederatedQueryRequest {
                    query_id: format!("q_{}_{}", contract.task_id, step.step_id),
                    topic: topic.clone(),
                    domains: domains.clone(),
                    entities: entities.clone(),
                    time_range: None,
                    max_nodes: DEFAULT_MESH_MAX_NODES,
                    max_freshness_ms: None,
                    is_aggregate: false,
                    budget: ExecutionBudgetSnapshot::from_flow_budget(
                        contract.budget.to_flow_budget(),
                    ),
                };
                let resp = mesh.federated_query(req, &tenant_ctx).await?;
                let mut untrusted = Vec::with_capacity(resp.results.len());
                for hit in &resp.results {
                    untrusted.push(UntrustedData {
                        source_id: hit.hit_id.clone(),
                        origin_root: hit
                            .origin_root
                            .clone()
                            .unwrap_or_else(|| hit.source_url.clone()),
                        content: hit.value.clone(),
                    });
                }
                let outcome = if resp.partial && resp.results.is_empty() {
                    TaskOutcomeState::Partial
                } else {
                    TaskOutcomeState::Done
                };
                Ok(StepExecutionOutput {
                    outcome,
                    output: serde_json::to_value(&resp).unwrap_or(Value::Null),
                    untrusted_payloads: untrusted,
                    side_effect: None,
                    model_cost_e4: 0,
                    reverify_cost: 0.0,
                    detail: if resp.partial {
                        Some("federated query returned partial availability".to_owned())
                    } else {
                        None
                    },
                })
            }
            PlanStepKind::ComputeCalc {
                calc_id,
                formula_id,
                op,
            } => {
                let maybe_req = {
                    let guard = self.calc_requests.lock().unwrap_or_else(|e| e.into_inner());
                    guard.get(calc_id).cloned()
                };
                match (&self.compute, maybe_req) {
                    (Some(compute), Some(calc_req)) => {
                        let art: CalcArtifact = compute.eval_calc(&calc_req)?;
                        Ok(StepExecutionOutput {
                            outcome: TaskOutcomeState::Done,
                            output: serde_json::to_value(&art).unwrap_or(Value::Null),
                            untrusted_payloads: Vec::new(),
                            side_effect: None,
                            model_cost_e4: 0,
                            reverify_cost: 1.0,
                            detail: None,
                        })
                    }
                    _ => Ok(StepExecutionOutput {
                        outcome: TaskOutcomeState::Done,
                        output: json!({
                            "calcId": calc_id,
                            "formulaId": formula_id,
                            "op": op,
                            "status": "no_registered_calc_request"
                        }),
                        untrusted_payloads: Vec::new(),
                        side_effect: None,
                        model_cost_e4: 0,
                        reverify_cost: 0.0,
                        detail: None,
                    }),
                }
            }
            PlanStepKind::ModelAssist { .. } => Ok(StepExecutionOutput {
                outcome: TaskOutcomeState::Review,
                output: json!({ "status": "no_model_backend_configured" }),
                untrusted_payloads: Vec::new(),
                side_effect: None,
                model_cost_e4: 0,
                reverify_cost: 0.0,
                detail: Some("model backend not configured".to_owned()),
            }),
            PlanStepKind::ResolveCheck {
                conclusion_id,
                min_roots,
            } => Ok(StepExecutionOutput {
                outcome: TaskOutcomeState::Done,
                output: json!({
                    "conclusionId": conclusion_id,
                    "minRoots": min_roots,
                    "verifiedSteps": prior_outputs.len()
                }),
                untrusted_payloads: Vec::new(),
                side_effect: None,
                model_cost_e4: 0,
                reverify_cost: 1.0,
                detail: None,
            }),
        }
    }
}

fn digest_value(val: &Value) -> String {
    let mut hasher = Sha256::new();
    if let Ok(bytes) = serde_json::to_vec(val) {
        hasher.update(&bytes);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(OUTPUT_DIGEST_BYTES * 2);
    for b in &digest[..OUTPUT_DIGEST_BYTES] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}
