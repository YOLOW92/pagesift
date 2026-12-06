//! Unified 1.9 Compute dispatcher, multi-tenant `ComputeService` assembly, and decoupled
//! `MeshFactsFetcher` bridge (keeping `pagesift-compute` strictly zero-Mesh-dependency).

mod ops;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use pagesift_api::{ApiError, ErrorCode};
use pagesift_compute::recipe::{CalcRecipe, load_recipe};
use pagesift_compute::run_learn::{
    ExecutionBudgetSnapshot as ComputeBudgetSnapshot, LearnState, RunComputeRequest,
    load_learn_state,
};
use pagesift_compute::scenario::{ScenarioIsolation, ScenarioRequest};
use pagesift_compute::types::{
    AlignedInputSeries, CalcRequest, CalendarKind, ComputeUnit, FlowKind, MissingPolicy,
    PrecisionSpec, SeriesPoint,
};
use pagesift_compute::update::{ComputeInputDelta, DagNode};
use pagesift_compute::{ComputeEngine, ComputeError, ComputeService, MeshFactsFetcher};
use pagesift_flow::ExecutionBudget;
use pagesift_graph::context::UnitStatus;
use pagesift_graph::resolve::{EpistemicKind, EvidencePolarity, EvidenceRef};
use pagesift_mesh::memory::load_all_memories;
use pagesift_mesh::trust::RevocationList;
use pagesift_store::Store;
use serde_json::{Map, Value, json};

use crate::context::validate::{opt_bool, opt_u64};
use crate::engine::Scraper;
use crate::graph::now_ms;
use crate::mesh::require_store;
use crate::mesh::{from_value_flex, normalize_top_level_keys};

/// Bridge implementing [`MeshFactsFetcher`] over `pagesift-store`'s `MeshStore` (`mmem`)
/// without creating any crate dependency from `pagesift-compute` to `pagesift-mesh`.
pub struct EngineMeshFactsFetcher {
    store: Arc<Store>,
}

impl EngineMeshFactsFetcher {
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }
}

impl MeshFactsFetcher for EngineMeshFactsFetcher {
    fn fetch_aligned_series(
        &self,
        tenant: Option<&str>,
        series_keys: &[String],
        budget: &ExecutionBudget,
    ) -> Result<Vec<AlignedInputSeries>, ComputeError> {
        let started = Instant::now();
        let deadline = budget.deadline_from(started);
        let mesh_store = self.store.mesh_for(tenant);
        let revocations = RevocationList::load(&mesh_store)
            .map_err(|e| ComputeError::InvalidInput(format!("load mesh revocations: {e}")))?;
        let memories = load_all_memories(&mesh_store)
            .map_err(|e| ComputeError::InvalidInput(format!("load mesh memories: {e}")))?;

        let mut out = Vec::new();
        let mut total_bytes = 0usize;

        for key in series_keys {
            if let Some(dl) = deadline
                && Instant::now() > dl
            {
                return Err(ComputeError::BudgetExceeded(
                    "mesh facts bridge deadline exceeded".to_owned(),
                ));
            }
            let norm_key = key.trim();
            if norm_key.is_empty() {
                continue;
            }
            let mut matched_points = Vec::new();
            let mut entity_id = norm_key.to_owned();
            let mut metric_key = norm_key.to_owned();

            for mem in &memories {
                if revocations.revoked_epoch(&mem.origin_node).is_some() {
                    continue;
                }
                let matches_id = mem.memory_id == norm_key
                    || mem
                        .entity_scope
                        .iter()
                        .any(|e| e.eq_ignore_ascii_case(norm_key))
                    || mem
                        .payload
                        .get("seriesId")
                        .and_then(Value::as_str)
                        .is_some_and(|s| s == norm_key);
                if !matches_id {
                    continue;
                }
                total_bytes = total_bytes.saturating_add(mem.bytes.max(1));
                if total_bytes > budget.memory_cap_bytes {
                    return Err(ComputeError::BudgetExceeded(format!(
                        "mesh facts bridge exceeded memory_cap_bytes {}",
                        budget.memory_cap_bytes
                    )));
                }

                // Direct AlignedInputSeries payload inside shared memory if present.
                if let Ok(series) =
                    serde_json::from_value::<AlignedInputSeries>(mem.payload.clone())
                {
                    out.push(series);
                    matched_points.clear();
                    break;
                }

                if let Some(val) = mem
                    .payload
                    .get("value")
                    .and_then(Value::as_f64)
                    .or_else(|| mem.payload.as_f64())
                {
                    if let Some(ent) = mem.payload.get("entityId").and_then(Value::as_str) {
                        entity_id = ent.to_owned();
                    }
                    if let Some(mk) = mem.payload.get("metricKey").and_then(Value::as_str) {
                        metric_key = mk.to_owned();
                    }
                    let period_label = mem
                        .payload
                        .get("period")
                        .or_else(|| mem.payload.get("periodLabel"))
                        .and_then(Value::as_str)
                        .unwrap_or("observed")
                        .to_owned();
                    let source_url = mem
                        .payload
                        .get("sourceUrl")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            format!("mesh://{}/memory/{}", mem.origin_node, mem.memory_id)
                        });
                    let origin_root = mem
                        .payload
                        .get("originRoot")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| source_url.clone());

                    matched_points.push(SeriesPoint {
                        timestamp_ms: mem.created_at_ms,
                        period_label,
                        calendar: CalendarKind::Calendar,
                        flow: FlowKind::PeriodStandalone,
                        value: Some(val),
                        std_err: mem.payload.get("stdErr").and_then(Value::as_f64),
                        interval: None,
                        evidence: EvidenceRef {
                            evidence_id: EvidenceRef::compute_id(
                                &mem.memory_id,
                                &format!("mrev_{}", mem.version),
                                EvidencePolarity::Supports,
                            ),
                            epistemic_kind: EpistemicKind::SourceClaim,
                            polarity: EvidencePolarity::Supports,
                            unit_id: mem.memory_id.clone(),
                            revision_id: format!("mrev_{}", mem.version),
                            content_hash: blake3::hash(mem.payload.to_string().as_bytes())
                                .to_hex()
                                .to_string(),
                            doc_id: mem.origin_node.clone(),
                            resource_key: source_url.clone(),
                            source_url,
                            origin_root: origin_root.clone(),
                            origin_independent: true,
                            byte_start: 0,
                            byte_end: 0,
                            page_number: None,
                            heading_path: Vec::new(),
                            observed_at_ms: mem.created_at_ms,
                            valid_from: None,
                            valid_until: None,
                            unit_status: UnitStatus::Unverified {
                                since_ms: mem.created_at_ms,
                                reason: "bridged from mesh memory".to_owned(),
                            },
                            excerpt: mem.payload.to_string(),
                            explicitly_cited: false,
                            match_reason: "mesh_facts_bridge".to_owned(),
                        },
                        revision: mem.version,
                        origin_root,
                    });
                }
            }

            if !matched_points.is_empty() {
                matched_points.sort_by_key(|p| p.timestamp_ms);
                out.push(AlignedInputSeries {
                    series_id: norm_key.to_owned(),
                    entity_id,
                    metric_key,
                    unit: ComputeUnit::Dimensionless,
                    points: matched_points,
                    max_missing_rate: None,
                    fx_rates: BTreeMap::new(),
                    allow_ytd_differencing: false,
                    allow_forecast: false,
                });
            }
        }

        if out.is_empty() && !series_keys.is_empty() {
            return Err(ComputeError::IncompleteSeries(format!(
                "no mesh series found for keys {series_keys:?}"
            )));
        }
        Ok(out)
    }
}

/// Build a tenant-scoped [`ComputeService`] backed by `scraper`'s persistent store,
/// optionally bridged to Mesh shared memory via [`EngineMeshFactsFetcher`].
pub fn build_compute_service(
    scraper: &Scraper,
    tenant: Option<&str>,
    enable_mesh_bridge: bool,
) -> Result<Arc<ComputeService>, ApiError> {
    let store = require_store(scraper, "compute")?;
    let store_arc = Arc::new(store.clone());
    let tenant_owned = tenant.filter(|t| !t.is_empty()).map(str::to_owned);
    let svc = if enable_mesh_bridge {
        let fetcher = Arc::new(EngineMeshFactsFetcher::new(Arc::clone(&store_arc)));
        ComputeService::with_fetcher(store_arc, tenant_owned, fetcher)
    } else {
        ComputeService::new(store_arc, tenant_owned)
    }
    .map_err(map_compute_error)?;
    Ok(Arc::new(svc))
}

/// Unified JSON-in / JSON-out Compute dispatcher supporting `camelCase` and `snake_case` keys.
pub async fn dispatch(
    scraper: &Scraper,
    tenant: Option<&str>,
    raw_request: Value,
) -> Result<Value, ApiError> {
    let obj = normalize_top_level_keys(raw_request)?;
    let action = resolve_compute_action(&obj)?;
    let svc = build_compute_service(scraper, tenant, true)?;

    match action.as_str() {
        "align" => handle_align(&svc, &obj),
        "calc" | "eval" | "eval_calc" => handle_calc(scraper, tenant, &svc, &obj),
        "update" => handle_update(&svc, &obj),
        "scenario" | "scenario_get" => handle_scenario(&svc, &obj),
        "recipes" | "recipe" | "recipe_save" | "recipe_list" => handle_recipes(&svc, &obj),
        "recipe_get" => handle_recipe_get(&svc, &obj),
        "run" | "run_delegated" => handle_run(&svc, &obj),
        "runs" | "list_runs" => handle_runs(&svc, &obj),
        "learn" | "learn_status" | "learnstatus" => handle_learn(&svc, &obj),
        other => Err(ApiError::invalid(format!(
            "unsupported compute action '{other}'; expected align, calc, update, scenario, recipes, recipe_get, run, runs, or learn"
        ))),
    }
}

fn resolve_compute_action(obj: &Map<String, Value>) -> Result<String, ApiError> {
    if let Some(val) = obj.get("action")
        && !val.is_null()
    {
        let s = val
            .as_str()
            .map(|x| x.trim().to_ascii_lowercase())
            .filter(|x| !x.is_empty())
            .ok_or_else(|| ApiError::invalid("'action' must be a non-empty string"))?;
        return Ok(s);
    }
    if let Some(op) = obj.get("op").and_then(Value::as_str) {
        let low = op.trim().to_ascii_lowercase();
        if matches!(
            low.as_str(),
            "align"
                | "calc"
                | "update"
                | "scenario"
                | "recipes"
                | "recipe_get"
                | "run"
                | "runs"
                | "learn"
                | "learn_status"
        ) {
            return Ok(low);
        }
    }
    Ok("calc".to_owned())
}

pub(crate) fn map_compute_error(err: ComputeError) -> ApiError {
    match err {
        ComputeError::ZeroDenominator { .. }
        | ComputeError::MissingValue(_)
        | ComputeError::IncompatibleUnit { .. }
        | ComputeError::AlignBlocked(_)
        | ComputeError::IncompleteSeries(_)
        | ComputeError::NonFiniteResult(_)
        | ComputeError::CycleDetected(_)
        | ComputeError::IncrementalMismatch { .. }
        | ComputeError::ScenarioIsolationViolation(_) => {
            ApiError::new(ErrorCode::AssertionFailed, err.to_string())
        }
        ComputeError::RecipeNotFound(m) => ApiError::new(ErrorCode::NotFound, m),
        ComputeError::BudgetExceeded(m) => ApiError::new(ErrorCode::TooLarge, m),
        ComputeError::InvalidInput(m) => ApiError::invalid(m),
        ComputeError::Store(e) => {
            ApiError::new(ErrorCode::Internal, format!("compute store error: {e}"))
        }
    }
}

fn handle_align(svc: &ComputeService, obj: &Map<String, Value>) -> Result<Value, ApiError> {
    let op = ops::parse_calc_op(obj)?;
    let inputs = ops::parse_inputs_array(obj)?;
    let report = svc.align_check(&inputs, &op).map_err(map_compute_error)?;
    Ok(json!({
        "success": true,
        "aligned": report.passed,
        "passed": report.passed,
        "status": if report.passed { "aligned" } else { "align_failed" },
        "blockingIssues": report.blocking_issues,
        "warnings": report.warnings,
        "report": report,
    }))
}

fn handle_calc(
    scraper: &Scraper,
    tenant: Option<&str>,
    svc: &ComputeService,
    obj: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let req: CalcRequest = if let Some(cr) = obj.get("calcRequest") {
        from_value_flex(cr).map_err(|e| ApiError::invalid(format!("invalid 'calcRequest': {e}")))?
    } else if obj.get("inputs").is_some()
        && obj.get("calcId").is_some()
        && obj.get("formulaId").is_some()
    {
        from_value_flex(&Value::Object(obj.clone()))
            .map_err(|e| ApiError::invalid(format!("invalid CalcRequest: {e}")))?
    } else {
        ops::build_shorthand_calc_request(scraper, tenant, obj)?
    };

    let artifact = svc.eval_calc(&req).map_err(map_compute_error)?;
    let primary_val = artifact.values.first().copied();
    Ok(json!({
        "success": true,
        "calcId": artifact.calc_id,
        "version": artifact.version,
        "value": primary_val,
        "values": artifact.values,
        "stdErrs": artifact.std_errs,
        "intervals": artifact.intervals,
        "labels": artifact.labels,
        "lineage": artifact.lineage,
        "artifact": artifact,
    }))
}

fn handle_update(svc: &ComputeService, obj: &Map<String, Value>) -> Result<Value, ApiError> {
    let sub_op = obj
        .get("op")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());

    if matches!(sub_op.as_deref(), Some("snapshot")) {
        let dag = svc
            .with_dag_mut(|d| Ok(d.clone()))
            .map_err(map_compute_error)?;
        return Ok(json!({ "success": true, "dag": dag }));
    }

    if let Some(nodes_val) = obj.get("nodes").and_then(Value::as_array) {
        let mut nodes = Vec::with_capacity(nodes_val.len());
        for item in nodes_val {
            let n: DagNode = from_value_flex(item)
                .map_err(|e| ApiError::invalid(format!("invalid DagNode: {e}")))?;
            nodes.push(n);
        }
        let inputs = if obj.get("inputs").is_some() {
            ops::parse_inputs_array(obj)?
        } else {
            Vec::new()
        };
        svc.with_dag_mut(|dag| {
            for inp in inputs {
                dag.register_input(inp);
            }
            for node in nodes {
                dag.add_node(node)?;
            }
            Ok(())
        })
        .map_err(map_compute_error)?;
    }

    let delta: ComputeInputDelta = if let Some(dval) = obj.get("delta") {
        from_value_flex(dval)
            .map_err(|e| ApiError::invalid(format!("invalid ComputeInputDelta: {e}")))?
    } else if obj.get("deltaKind").is_some() {
        from_value_flex(&Value::Object(obj.clone()))
            .map_err(|e| ApiError::invalid(format!("invalid ComputeInputDelta: {e}")))?
    } else {
        ComputeInputDelta::NoOpVerify
    };
    let verify_full = opt_bool(obj, "verifyAgainstFull")?.unwrap_or(true);
    let outcome = svc
        .incremental_update(delta, verify_full)
        .map_err(map_compute_error)?;
    Ok(json!({
        "success": true,
        "outcome": outcome,
    }))
}

fn handle_scenario(svc: &ComputeService, obj: &Map<String, Value>) -> Result<Value, ApiError> {
    // Reject any attempt to bypass Hypothesis / AssumptionOnly epistemic isolation!
    if let Some(ek) = obj
        .get("evidenceKind")
        .or_else(|| obj.get("classification"))
        .and_then(Value::as_str)
    {
        let low = ek.trim().to_ascii_lowercase();
        if matches!(
            low.as_str(),
            "evidence" | "fact" | "verified" | "conclusion" | "world"
        ) {
            return Err(ApiError::new(
                ErrorCode::AssertionFailed,
                format!(
                    "scenario isolation violation: cannot classify scenario as '{ek}'; scenarios are strictly Hypothesis/AssumptionOnly"
                ),
            ));
        }
    }

    let sub_op = obj
        .get("op")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    if matches!(sub_op.as_deref(), Some("get")) {
        let sid = obj
            .get("scenarioId")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::invalid("scenario get requires 'scenarioId'"))?;
        let res = svc
            .get_scenario(sid)
            .map_err(map_compute_error)?
            .ok_or_else(|| {
                ApiError::new(ErrorCode::NotFound, format!("scenario '{sid}' not found"))
            })?;
        return Ok(json!({
            "success": true,
            "epistemic": res.epistemic,
            "isolation": res.isolation,
            "scenario": res,
        }));
    }

    let req: ScenarioRequest = if let Some(sval) = obj.get("scenario") {
        from_value_flex(sval)
            .map_err(|e| ApiError::invalid(format!("invalid ScenarioRequest: {e}")))?
    } else {
        from_value_flex(&Value::Object(obj.clone()))
            .map_err(|e| ApiError::invalid(format!("invalid ScenarioRequest: {e}")))?
    };

    let result = svc.run_scenario(&req).map_err(map_compute_error)?;
    debug_assert_eq!(result.epistemic, EpistemicKind::Hypothesis);
    debug_assert_eq!(result.isolation, ScenarioIsolation::AssumptionOnly);
    Ok(json!({
        "success": true,
        "epistemic": result.epistemic,
        "isolation": result.isolation,
        "scenario": result,
    }))
}

fn handle_recipes(svc: &ComputeService, obj: &Map<String, Value>) -> Result<Value, ApiError> {
    let sub_op = obj
        .get("op")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    if matches!(sub_op.as_deref(), Some("list"))
        || (obj.get("recipe").is_none() && obj.get("dagTemplate").is_none())
    {
        let cs = svc.store().compute_for(svc.tenant());
        let parts = cs
            .list_parts("krec", &[])
            .map_err(|e| map_compute_error(e.into()))?;
        let mut recipes = Vec::new();
        for p in parts {
            if p.len() == 2
                && p[1] == "latest"
                && let Ok(Some(r)) = load_recipe(&cs, &p[0], None)
            {
                recipes.push(r);
            }
        }
        return Ok(json!({
            "success": true,
            "recipes": recipes,
        }));
    }

    let recipe: CalcRecipe = if let Some(rval) = obj.get("recipe") {
        from_value_flex(rval).map_err(|e| ApiError::invalid(format!("invalid CalcRecipe: {e}")))?
    } else {
        from_value_flex(&Value::Object(obj.clone()))
            .map_err(|e| ApiError::invalid(format!("invalid CalcRecipe: {e}")))?
    };
    let rref = svc.save_recipe(recipe).map_err(map_compute_error)?;
    Ok(json!({
        "success": true,
        "recipeRef": rref,
    }))
}

fn handle_recipe_get(svc: &ComputeService, obj: &Map<String, Value>) -> Result<Value, ApiError> {
    let rid = obj
        .get("recipeId")
        .or_else(|| obj.get("id"))
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::invalid("recipe_get requires 'recipeId'"))?;
    let version = opt_u64(obj, "version")?;
    let rec = svc
        .get_recipe(rid, version)
        .map_err(map_compute_error)?
        .ok_or_else(|| ApiError::new(ErrorCode::NotFound, format!("recipe '{rid}' not found")))?;
    Ok(json!({
        "success": true,
        "recipe": rec,
    }))
}

fn handle_run(svc: &ComputeService, obj: &Map<String, Value>) -> Result<Value, ApiError> {
    let req: RunComputeRequest = if let Some(rval) = obj.get("runRequest") {
        from_value_flex(rval)
            .map_err(|e| ApiError::invalid(format!("invalid RunComputeRequest: {e}")))?
    } else if obj.get("requestId").is_some() && obj.get("budget").is_some() {
        from_value_flex(&Value::Object(obj.clone()))
            .map_err(|e| ApiError::invalid(format!("invalid RunComputeRequest: {e}")))?
    } else {
        let request_id = obj
            .get("requestId")
            .or_else(|| obj.get("resultId"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("run_{}", now_ms()));
        let calc_request = obj
            .get("calcRequest")
            .map(from_value_flex::<CalcRequest>)
            .transpose()
            .map_err(|e| ApiError::invalid(format!("invalid calcRequest: {e}")))?;
        let recipe_id = obj
            .get("recipeId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let recipe_version = opt_u64(obj, "recipeVersion")?.or(opt_u64(obj, "version")?);
        let recipe_bindings = obj
            .get("recipeBindings")
            .map(from_value_flex::<BTreeMap<String, AlignedInputSeries>>)
            .transpose()
            .map_err(|e| ApiError::invalid(format!("invalid recipeBindings: {e}")))?
            .unwrap_or_default();
        let remote_series_keys: Vec<String> = obj
            .get("remoteSeriesKeys")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let flow_budget = ExecutionBudget::default();
        let mut budget = ComputeBudgetSnapshot::from(&flow_budget);
        if let Some(dl) = opt_u64(obj, "deadlineMs")? {
            budget.deadline_ms = Some(dl);
        }
        if let Some(mem) = opt_u64(obj, "memoryCapBytes")? {
            budget.memory_cap_bytes = mem as usize;
        }
        let precision = obj
            .get("precision")
            .map(from_value_flex::<PrecisionSpec>)
            .transpose()
            .map_err(|e| ApiError::invalid(format!("invalid precision: {e}")))?
            .unwrap_or_default();
        let decision_threshold = obj.get("decisionThreshold").and_then(Value::as_f64);
        RunComputeRequest {
            request_id,
            calc_request,
            recipe_id,
            recipe_version,
            recipe_bindings,
            remote_series_keys,
            budget,
            precision,
            decision_threshold,
        }
    };

    let (artifact, learn) = svc
        .run_delegated_with_learn(&req)
        .map_err(map_compute_error)?;
    Ok(json!({
        "success": true,
        "calcId": artifact.calc_id,
        "values": artifact.values,
        "artifact": artifact,
        "learn": learn,
    }))
}

fn handle_runs(svc: &ComputeService, obj: &Map<String, Value>) -> Result<Value, ApiError> {
    if let Some(cid) = obj.get("calcId").and_then(Value::as_str) {
        let art = svc
            .get_calc(cid)
            .map_err(map_compute_error)?
            .ok_or_else(|| ApiError::new(ErrorCode::NotFound, format!("calc '{cid}' not found")))?;
        return Ok(json!({ "success": true, "artifact": art }));
    }
    let cs = svc.store().compute_for(svc.tenant());
    let parts = cs
        .list_parts("kclc", &[])
        .map_err(|e| map_compute_error(e.into()))?;
    let mut artifacts = Vec::new();
    for p in parts {
        if let Some(id) = p.first()
            && let Ok(Some(art)) = svc.get_calc(id)
        {
            artifacts.push(art);
        }
    }
    Ok(json!({
        "success": true,
        "runs": artifacts,
    }))
}

fn handle_learn(svc: &ComputeService, obj: &Map<String, Value>) -> Result<Value, ApiError> {
    if let Some(scope_id) = obj.get("scopeId").and_then(Value::as_str) {
        let state = svc
            .get_learn_state(scope_id)
            .map_err(map_compute_error)?
            .unwrap_or_else(|| LearnState::new(scope_id));
        return Ok(json!({ "success": true, "learn": state }));
    }
    let cs = svc.store().compute_for(svc.tenant());
    let parts = cs
        .list_parts("klrn", &[])
        .map_err(|e| map_compute_error(e.into()))?;
    let mut states = Vec::new();
    for p in parts {
        if let Some(scope) = p.first()
            && let Ok(Some(st)) = load_learn_state(&cs, scope)
        {
            states.push(st);
        }
    }
    Ok(json!({
        "success": true,
        "states": states,
    }))
}

#[allow(dead_code)]
fn _missing_policy_marker() -> MissingPolicy {
    MissingPolicy::Reject
}
