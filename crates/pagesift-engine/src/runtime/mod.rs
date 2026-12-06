//! Unified 2.0 Runtime dispatcher wiring [`RuntimeService`], [`ScraperStepExecutor`],
//! [`MeshService`] (`HttpMeshTransport`), and [`ComputeService`] (`EngineMeshFactsFetcher`).

pub mod step_executor;

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::sync::{Arc, Weak};

use pagesift_api::{ApiError, ErrorCode, PageBudget};
use pagesift_compute::ComputeEngine;
use pagesift_mesh::{MeshConfig, MeshProvider};
use pagesift_runtime::compose::CompositeTaskSpec;
use pagesift_runtime::learn::PlanExperienceRecord;
use pagesift_runtime::live::{
    commit_step_with_fence, create_and_claim_task, list_task_indices, load_task_contract,
};
use pagesift_runtime::route::{ControlPlaneViolationAudit, RouteRequest};
use pagesift_runtime::task::{
    AcceptanceCriteria, AuthScope, ExecutionPhase, HardConstraint, OptimizationPref, RouteMode,
    TaskBudget, TaskContract, TaskOutcomeState,
};
use pagesift_runtime::{RuntimeEngine, RuntimeError, RuntimeService, StepExecutor};
use serde_json::{Map, Value, json};

use crate::compute::build_compute_service;
use crate::context::validate::{opt_bool, opt_u64};
use crate::engine::Scraper;
use crate::graph::now_ms;
use crate::mesh::{build_mesh_service, require_store};
use crate::mesh::{from_value_flex, normalize_top_level_keys};

pub use step_executor::ScraperStepExecutor;

/// Build a long-lived cycle-free [`RuntimeService`] attached to `Arc<Scraper>` via [`Weak<Scraper>`].
pub fn build_runtime_service_weak(
    scraper: &Arc<Scraper>,
    tenant: Option<&str>,
    page_budget: Option<Arc<dyn PageBudget>>,
) -> Result<RuntimeService, ApiError> {
    let store = require_store(scraper, "runtime")?;
    let mesh = build_mesh_service(scraper, MeshConfig::default())?;
    let compute = build_compute_service(scraper, tenant, true)?;
    let exec = Arc::new(ScraperStepExecutor::from_weak(
        Arc::downgrade(scraper),
        page_budget,
    ));
    Ok(RuntimeService::with_engines(
        Arc::new(store.clone()),
        Some(mesh as Arc<dyn MeshProvider>),
        Some(compute as Arc<dyn ComputeEngine>),
    )
    .with_step_executor(exec as Arc<dyn StepExecutor>))
}

/// Build an ephemeral [`RuntimeService`] for a single `Engine::runtime` dispatch call.
fn build_runtime_service_ephemeral(
    scraper: &Scraper,
    tenant: Option<&str>,
    page_budget: Option<Arc<dyn PageBudget>>,
) -> Result<RuntimeService, ApiError> {
    let store = require_store(scraper, "runtime")?;
    let mesh = build_mesh_service(scraper, MeshConfig::default())?;
    let compute = build_compute_service(scraper, tenant, true)?;
    let ephemeral_scraper = Arc::new(scraper.shallow_clone_for_runtime());
    let exec = Arc::new(ScraperStepExecutor::from_ephemeral(
        ephemeral_scraper,
        page_budget,
    ));
    Ok(RuntimeService::with_engines(
        Arc::new(store.clone()),
        Some(mesh as Arc<dyn MeshProvider>),
        Some(compute as Arc<dyn ComputeEngine>),
    )
    .with_step_executor(exec as Arc<dyn StepExecutor>))
}

/// Unified JSON-in / JSON-out Runtime dispatcher supporting `camelCase` and `snake_case` keys.
pub async fn dispatch(
    scraper: &Scraper,
    tenant: Option<&str>,
    raw_request: Value,
) -> Result<Value, ApiError> {
    dispatch_with_budget(scraper, tenant, raw_request, None).await
}

/// Unified JSON-in / JSON-out Runtime dispatcher enforcing an optional caller-level [`PageBudget`].
pub async fn dispatch_with_budget(
    scraper: &Scraper,
    tenant: Option<&str>,
    raw_request: Value,
    page_budget: Option<Arc<dyn PageBudget>>,
) -> Result<Value, ApiError> {
    let obj = normalize_top_level_keys(raw_request)?;
    let action_field = extract_opt_str(&obj, "action")?;
    let op_field = extract_opt_str(&obj, "op")?;
    if let (Some(a), Some(o)) = (&action_field, &op_field)
        && a != o
    {
        return Err(ApiError::invalid(format!(
            "conflicting 'action' ('{a}') and 'op' ('{o}') in runtime request"
        )));
    }
    let op = action_field.or(op_field).unwrap_or_else(|| {
        if obj.contains_key("goal") || obj.contains_key("contract") {
            "submit".to_owned()
        } else {
            "tasks".to_owned()
        }
    });

    let tenant_id = tenant
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            obj.get("tenantId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "default".to_owned());

    let svc = build_runtime_service_ephemeral(scraper, Some(&tenant_id), page_budget)?;

    match op.as_str() {
        "compile" => handle_compile(&svc, &tenant_id, &obj),
        "route" => handle_route(&svc, &tenant_id, &obj),
        "submit" | "create" | "run" => handle_submit(&svc, &tenant_id, &obj).await,
        "tasks" | "list" => handle_list_tasks(&svc, &tenant_id),
        "get" => handle_get_task(&svc, &tenant_id, &obj),
        "pause" => handle_pause(&svc, &tenant_id, &obj),
        "cancel" | "delete" => handle_cancel(&svc, &tenant_id, &obj),
        "recompile" | "partial_recompile" => handle_recompile(&svc, &tenant_id, &obj),
        "resume" => handle_resume(&svc, &tenant_id, &obj).await,
        "retry" => handle_retry(&svc, &tenant_id, &obj).await,
        "compose" => handle_compose(&svc, &tenant_id, &obj),
        "events" => handle_events(&svc, &tenant_id, &obj),
        "history" => handle_history(&svc, &tenant_id, &obj),
        "templates" | "list_templates" | "learn_status" | "learnstatus" | "learn" => {
            handle_learn_or_templates(&svc, &tenant_id)
        }
        other => Err(ApiError::invalid(format!(
            "unsupported runtime action '{other}'"
        ))),
    }
}

pub(crate) fn map_runtime_error(err: RuntimeError) -> ApiError {
    match err {
        RuntimeError::ControlPlaneViolation(m)
        | RuntimeError::PrivilegeEscalation(m)
        | RuntimeError::NativeOnlyBlocked(m)
        | RuntimeError::Unauthorized(m) => ApiError::new(ErrorCode::Forbidden, m),
        RuntimeError::StaleGeneration { .. } | RuntimeError::CycleDetected(_) => {
            ApiError::new(ErrorCode::AssertionFailed, err.to_string())
        }
        RuntimeError::BudgetExhausted(m) => ApiError::new(ErrorCode::TooLarge, m),
        RuntimeError::InvalidInput(m) => ApiError::invalid(m),
        RuntimeError::NotFound(m) => ApiError::new(ErrorCode::NotFound, m),
        RuntimeError::Mesh(e) => crate::mesh::map_mesh_error(e),
        RuntimeError::Compute(e) => crate::compute::map_compute_error(e),
        RuntimeError::Store(e) => {
            ApiError::new(ErrorCode::Internal, format!("runtime store error: {e}"))
        }
    }
}

fn extract_opt_str(obj: &Map<String, Value>, key: &str) -> Result<Option<String>, ApiError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let norm = s.trim().to_ascii_lowercase();
            if norm.is_empty() {
                return Err(ApiError::invalid(format!("'{key}' must not be empty")));
            }
            Ok(Some(norm))
        }
        Some(_) => Err(ApiError::invalid(format!("'{key}' must be a string"))),
    }
}

fn parse_task_contract(
    tenant_id: &str,
    obj: &Map<String, Value>,
) -> Result<TaskContract, ApiError> {
    if let Some(cval) = obj.get("contract") {
        let mut contract: TaskContract = from_value_flex(cval)
            .map_err(|e| ApiError::invalid(format!("invalid 'contract': {e}")))?;
        contract.auth.tenant_id = tenant_id.to_owned();
        return Ok(contract);
    }
    if obj.get("auth").is_some()
        && obj.get("taskId").is_some()
        && obj.get("targetObjects").is_some()
        && let Ok(mut contract) = from_value_flex::<TaskContract>(&Value::Object(obj.clone()))
    {
        contract.auth.tenant_id = tenant_id.to_owned();
        return Ok(contract);
    }

    let goal = obj
        .get("goal")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::invalid("runtime task requires non-empty 'goal'"))?
        .to_owned();

    let task_id = obj
        .get("taskId")
        .or_else(|| obj.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("tsk_{}", now_ms()));

    let mut target_objects: Vec<String> = Vec::new();
    for key in ["targetObjects", "targetUrls", "urls"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    target_objects.push(s.to_owned());
                }
            }
        }
    }

    let route_mode = parse_route_mode(obj.get("routeMode").or_else(|| obj.get("routingMode")))?;
    let continuous = opt_bool(obj, "continuous")?.unwrap_or_else(|| {
        obj.get("mode").and_then(Value::as_str).is_some_and(|m| {
            m.eq_ignore_ascii_case("continuous") || m.eq_ignore_ascii_case("watch")
        })
    });

    let mut auth = AuthScope::deterministic_local(
        tenant_id,
        obj.get("callerId")
            .and_then(Value::as_str)
            .unwrap_or("caller"),
    );
    if let Some(arr) = obj.get("allowedHosts").and_then(Value::as_array) {
        for item in arr {
            if let Some(h) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                auth.allowed_hosts.insert(h.to_ascii_lowercase());
            }
        }
    } else if !target_objects.is_empty() {
        for target in &target_objects {
            if let Ok(parsed) = pagesift_net::Url::parse(target)
                && let Some(h) = parsed.host_str()
            {
                auth.allowed_hosts.insert(h.to_ascii_lowercase());
            }
        }
    }
    if let Some(arr) = obj.get("allowedTools").and_then(Value::as_array) {
        auth.allowed_tools.clear();
        for item in arr {
            if let Some(t) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                auth.allowed_tools.insert(t.to_owned());
            }
        }
    }
    if let Some(v) = opt_bool(obj, "allowRemoteMesh")? {
        auth.allow_remote_mesh = v;
        if v {
            auth.allowed_tools.insert("mesh.query".to_owned());
        }
    }
    if let Some(v) = opt_bool(obj, "allowExternalLlm")? {
        auth.allow_external_llm = v;
        if v {
            auth.allowed_tools.insert("model.assist".to_owned());
        }
    }
    if let Some(v) = opt_bool(obj, "allowLocalModel")? {
        auth.allow_local_model = v;
        if v {
            auth.allowed_tools.insert("model.assist".to_owned());
        }
    }

    let mut budget = TaskBudget::default();
    if let Some(bval) = obj.get("budget")
        && let Ok(parsed_b) = from_value_flex::<TaskBudget>(bval)
    {
        budget = parsed_b;
    } else {
        if let Some(ms) = opt_u64(obj, "maxWallMs")?.or(opt_u64(obj, "deadlineMs")?) {
            budget.max_wall_ms = ms.max(1);
        }
        if let Some(mp) = opt_u64(obj, "maxPages")?.or(opt_u64(obj, "maxRequests")?) {
            budget.max_pages = mp.max(1) as usize;
        }
        if let Some(mt) = opt_u64(obj, "maxTokens")? {
            budget.max_tokens = mt.max(1) as usize;
        }
        if let Some(mc) = opt_u64(obj, "maxCostUsdE4")? {
            budget.max_cost_usd_e4 = mc;
        }
    }

    let hard_constraints: Vec<HardConstraint> = obj
        .get("hardConstraints")
        .map(from_value_flex)
        .transpose()
        .map_err(|e| ApiError::invalid(format!("invalid hardConstraints: {e}")))?
        .unwrap_or_default();
    let preferences: Vec<OptimizationPref> = obj
        .get("preferences")
        .map(from_value_flex)
        .transpose()
        .map_err(|e| ApiError::invalid(format!("invalid preferences: {e}")))?
        .unwrap_or_default();
    let acceptance: AcceptanceCriteria = obj
        .get("acceptance")
        .map(from_value_flex)
        .transpose()
        .map_err(|e| ApiError::invalid(format!("invalid acceptance: {e}")))?
        .unwrap_or_default();

    Ok(TaskContract {
        task_id,
        goal,
        target_objects,
        hard_constraints,
        preferences,
        acceptance,
        auth,
        budget,
        route_mode,
        continuous,
    })
}

fn parse_route_mode(val: Option<&Value>) -> Result<RouteMode, ApiError> {
    let Some(v) = val else {
        return Ok(RouteMode::Native);
    };
    if let Ok(rm) = serde_json::from_value::<RouteMode>(v.clone()) {
        return Ok(rm);
    }
    let Some(s) = v.as_str() else {
        return Err(ApiError::invalid("'routeMode' must be a string"));
    };
    match s.trim().to_ascii_lowercase().as_str() {
        "native" => Ok(RouteMode::Native),
        "assisted" => Ok(RouteMode::Assisted),
        "model" => Ok(RouteMode::Model),
        "budget" => Ok(RouteMode::Budget),
        other => Err(ApiError::invalid(format!(
            "unsupported routeMode '{other}'; expected Native, Assisted, Model, or Budget"
        ))),
    }
}

fn handle_compile(
    svc: &RuntimeService,
    tenant_id: &str,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let contract = parse_task_contract(tenant_id, obj)?;
    let plan = svc.compile_plan(&contract).map_err(map_runtime_error)?;
    Ok(json!({
        "success": true,
        "taskId": contract.task_id,
        "plan": plan,
    }))
}

fn handle_route(
    svc: &RuntimeService,
    tenant_id: &str,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let contract = parse_task_contract(tenant_id, obj)?;
    let req: RouteRequest = if let Some(rv) = obj.get("routeRequest").or_else(|| obj.get("step")) {
        from_value_flex(rv).map_err(|e| ApiError::invalid(format!("invalid RouteRequest: {e}")))?
    } else {
        from_value_flex(&Value::Object(obj.clone()))
            .map_err(|e| ApiError::invalid(format!("invalid RouteRequest: {e}")))?
    };
    let outcome = svc.route_step(&contract, &req).map_err(map_runtime_error)?;
    Ok(json!({
        "success": true,
        "outcome": outcome,
    }))
}

async fn handle_submit(
    svc: &RuntimeService,
    tenant_id: &str,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let contract = parse_task_contract(tenant_id, obj)?;
    if let Some((blocked_url, blocked_host)) = first_disallowed_target_url(&contract) {
        let now = now_ms();
        let plan = svc.compile_plan(&contract).map_err(map_runtime_error)?;
        let rt = svc.store().runtime_for(Some(tenant_id));
        let (mut state, token) = create_and_claim_task(
            &rt,
            &contract,
            &plan,
            ExecutionPhase::Executing,
            TaskOutcomeState::Waiting,
            now,
        )
        .map_err(map_runtime_error)?;
        let reason = format!(
            "target host '{blocked_host}' ({blocked_url}) denied by AuthScope allowedHosts"
        );
        state.coverage.unsatisfied_conditions.push(reason.clone());
        let (final_state, _) = commit_step_with_fence(
            &rt,
            &token,
            None,
            ExecutionPhase::Finished,
            TaskOutcomeState::Blocked,
            state.coverage,
            None,
            Some(reason.clone()),
            now,
        )
        .map_err(map_runtime_error)?;
        return Ok(json!({
            "success": true,
            "taskId": final_state.task_id,
            "tenantId": final_state.tenant_id,
            "status": "Blocked",
            "phase": final_state.phase,
            "state": final_state,
            "plan": plan,
            "reason": reason,
            "satisfiedConditions": final_state.coverage.completed_parts,
            "unsatisfiedConditions": final_state.coverage.unsatisfied_conditions,
        }));
    }
    if let Some(calc_req_val) = obj.get("calcRequest")
        && let Ok(calc_req) = from_value_flex::<pagesift_compute::types::CalcRequest>(calc_req_val)
    {
        svc.register_calc_request(format!("clc_{}", contract.task_id), calc_req);
    }
    let res = svc.submit_task(contract).await.map_err(map_runtime_error)?;
    let status_pascal = format!("{:?}", res.state.outcome_state);
    Ok(json!({
        "success": true,
        "taskId": res.task_id,
        "tenantId": res.tenant_id,
        "status": status_pascal,
        "phase": res.state.phase,
        "state": res.state,
        "plan": res.plan,
        "usedMatureTemplate": res.used_mature_template,
        "executedStepIds": res.executed_step_ids,
        "skippedCompletedStepIds": res.skipped_completed_step_ids,
        "stepOutputs": res.step_outputs,
        "satisfiedConditions": res.state.coverage.completed_parts,
        "unsatisfiedConditions": res.state.coverage.unsatisfied_conditions,
    }))
}

fn handle_list_tasks(svc: &RuntimeService, tenant_id: &str) -> Result<Value, ApiError> {
    let rt = svc.store().runtime_for(Some(tenant_id));
    let entries = list_task_indices(&rt).map_err(map_runtime_error)?;
    Ok(json!({
        "success": true,
        "tasks": entries,
    }))
}

fn handle_get_task(
    svc: &RuntimeService,
    tenant_id: &str,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let tid = require_task_id(obj)?;
    let state = svc
        .get_live_state(tenant_id, &tid)
        .map_err(map_runtime_error)?
        .ok_or_else(|| ApiError::new(ErrorCode::NotFound, format!("task '{tid}' not found")))?;
    let bundle = svc
        .get_plan_bundle(tenant_id, &tid)
        .map_err(map_runtime_error)?;
    let status_pascal = format!("{:?}", state.outcome_state);
    Ok(json!({
        "success": true,
        "taskId": state.task_id,
        "status": status_pascal,
        "phase": state.phase,
        "state": state,
        "planBundle": bundle,
        "satisfiedConditions": state.coverage.completed_parts,
        "unsatisfiedConditions": state.coverage.unsatisfied_conditions,
    }))
}

fn handle_pause(
    svc: &RuntimeService,
    tenant_id: &str,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let tid = require_task_id(obj)?;
    let state = svc.pause_task(tenant_id, &tid).map_err(map_runtime_error)?;
    Ok(json!({
        "success": true,
        "taskId": tid,
        "status": format!("{:?}", state.outcome_state),
        "state": state,
    }))
}

fn handle_cancel(
    svc: &RuntimeService,
    tenant_id: &str,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let tid = require_task_id(obj)?;
    let state = svc
        .cancel_task(tenant_id, &tid)
        .map_err(map_runtime_error)?;
    Ok(json!({
        "success": true,
        "taskId": tid,
        "status": "Cancelled",
        "state": state,
    }))
}

fn handle_recompile(
    svc: &RuntimeService,
    tenant_id: &str,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let tid = require_task_id(obj)?;
    let failed_step_id = obj
        .get("failedStepId")
        .or_else(|| obj.get("stepId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::invalid("recompile requires 'failedStepId'"))?;
    let reason = obj
        .get("failureReason")
        .or_else(|| obj.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or("recompile requested");
    let new_budget: Option<TaskBudget> = obj
        .get("newBudget")
        .or_else(|| obj.get("budget"))
        .map(from_value_flex)
        .transpose()
        .map_err(|e| ApiError::invalid(format!("invalid newBudget: {e}")))?;

    let res = svc
        .partial_recompile_task(tenant_id, &tid, failed_step_id, reason, new_budget.as_ref())
        .map_err(map_runtime_error)?;
    Ok(json!({
        "success": true,
        "taskId": tid,
        "plan": res.plan,
        "preservedSnapshots": res.preserved_snapshots,
        "replannedStepIds": res.replanned_step_ids,
    }))
}

async fn handle_resume(
    svc: &RuntimeService,
    tenant_id: &str,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let task_id = obj
        .get("taskId")
        .or_else(|| obj.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let report = svc
        .resume_tenant_tasks(tenant_id, task_id)
        .await
        .map_err(map_runtime_error)?;
    Ok(json!({
        "success": true,
        "tenantId": tenant_id,
        "taskId": task_id,
        "report": report,
    }))
}

async fn handle_retry(
    svc: &RuntimeService,
    tenant_id: &str,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let tid = require_task_id(obj)?;
    let rt = svc.store().runtime_for(Some(tenant_id));
    let mut contract = load_task_contract(&rt, &tid)
        .map_err(map_runtime_error)?
        .ok_or_else(|| ApiError::new(ErrorCode::NotFound, format!("task '{tid}' not found")))?;
    contract.task_id = format!("{tid}_retry_{}", now_ms());
    let res = svc.submit_task(contract).await.map_err(map_runtime_error)?;
    Ok(json!({
        "success": true,
        "taskId": res.task_id,
        "status": format!("{:?}", res.state.outcome_state),
        "state": res.state,
    }))
}

fn handle_compose(
    svc: &RuntimeService,
    tenant_id: &str,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let mut spec: CompositeTaskSpec = if let Some(sv) = obj.get("spec") {
        from_value_flex(sv)
            .map_err(|e| ApiError::invalid(format!("invalid CompositeTaskSpec: {e}")))?
    } else {
        from_value_flex(&Value::Object(obj.clone()))
            .map_err(|e| ApiError::invalid(format!("invalid CompositeTaskSpec: {e}")))?
    };
    spec.parent_contract.auth.tenant_id = tenant_id.to_owned();
    let plan = svc.compose_tasks(&spec).map_err(map_runtime_error)?;
    Ok(json!({
        "success": true,
        "compositePlan": plan,
    }))
}

fn handle_events(
    svc: &RuntimeService,
    tenant_id: &str,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let tid = require_task_id(obj)?;
    let exists = svc
        .get_live_state(tenant_id, &tid)
        .map_err(map_runtime_error)?
        .is_some();
    if !exists {
        return Err(ApiError::new(
            ErrorCode::NotFound,
            format!("task '{tid}' not found"),
        ));
    }
    let after_seq = opt_u64(obj, "afterSeq")?.unwrap_or(0);
    let limit = opt_u64(obj, "limit")?
        .map(|n| n.clamp(1, 1000) as usize)
        .unwrap_or(100);
    let rt = svc.store().runtime_for(Some(tenant_id));
    let parts = rt
        .list_parts("wevt", &[])
        .map_err(|e| map_runtime_error(e.into()))?;
    let mut events = Vec::new();
    for p in parts {
        let refs: Vec<&str> = p.iter().map(String::as_str).collect();
        if let Ok(Some(raw)) = rt.get_raw("wevt", &refs)
            && let Ok(ev) = serde_json::from_slice::<ControlPlaneViolationAudit>(&raw)
            && ev.task_id.as_deref() == Some(tid.as_str())
            && ev.seq > after_seq
        {
            events.push(ev);
        }
    }
    events.sort_by_key(|e| e.seq);
    events.truncate(limit);
    Ok(json!({
        "success": true,
        "taskId": tid,
        "events": events,
    }))
}

fn handle_history(
    svc: &RuntimeService,
    tenant_id: &str,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let tid = require_task_id(obj)?;
    let bundle = svc
        .get_plan_bundle(tenant_id, &tid)
        .map_err(map_runtime_error)?
        .ok_or_else(|| ApiError::new(ErrorCode::NotFound, format!("task '{tid}' not found")))?;
    Ok(json!({
        "success": true,
        "taskId": tid,
        "planVersion": bundle.plan.plan_version,
        "completedSnapshots": bundle.completed_snapshots,
    }))
}

fn handle_learn_or_templates(svc: &RuntimeService, tenant_id: &str) -> Result<Value, ApiError> {
    let rt = svc.store().runtime_for(Some(tenant_id));
    let parts = rt
        .list_parts("wlrn", &[])
        .map_err(|e| map_runtime_error(e.into()))?;
    let mut records = Vec::new();
    let mut seen = BTreeSet::new();
    for p in parts {
        let refs: Vec<&str> = p.iter().map(String::as_str).collect();
        if let Ok(Some(raw)) = rt.get_raw("wlrn", &refs)
            && let Ok(rec) = serde_json::from_slice::<PlanExperienceRecord>(&raw)
            && seen.insert(rec.template_id.clone())
        {
            records.push(rec);
        }
    }
    Ok(json!({
        "success": true,
        "templates": records,
    }))
}

fn first_disallowed_target_url(contract: &TaskContract) -> Option<(String, String)> {
    for target in &contract.target_objects {
        let trimmed = target.trim();
        if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
            continue;
        }
        if let Ok(parsed) = pagesift_net::Url::parse(trimmed)
            && let Some(host) = parsed.host_str()
            && !contract.auth.permits_host(host)
        {
            return Some((trimmed.to_owned(), host.to_owned()));
        }
    }
    None
}

fn require_task_id(obj: &Map<String, Value>) -> Result<String, ApiError> {
    obj.get("taskId")
        .or_else(|| obj.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| ApiError::invalid("runtime operation requires 'taskId'"))
}

#[allow(dead_code)]
fn _assert_weak_no_cycle(_w: Weak<Scraper>) {}
