//! 2.0 Runtime HTTP routes (`/v2/runtime` and sub-endpoints) with tenant isolation,
//! fixed-route operation conflict checks, read-only GET `/learn`, and daily page quota enforcement.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Map, Value, json};

use crate::error::ApiError;
use crate::limits::{Caller, QuotaBudget, caller_graph_tenant};
use crate::server::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/v2/runtime", post(handle_generic))
        .route("/v2/runtime/compile", post(handle_compile))
        .route("/v2/runtime/route", post(handle_route))
        .route(
            "/v2/runtime/tasks",
            get(handle_tasks_list).post(handle_task_submit),
        )
        .route(
            "/v2/runtime/tasks/{id}",
            get(handle_task_get).delete(handle_task_delete),
        )
        .route("/v2/runtime/tasks/{id}/pause", post(handle_task_pause))
        .route("/v2/runtime/tasks/{id}/cancel", post(handle_task_cancel))
        .route(
            "/v2/runtime/tasks/{id}/recompile",
            post(handle_task_recompile),
        )
        .route("/v2/runtime/tasks/{id}/resume", post(handle_task_resume))
        .route("/v2/runtime/tasks/{id}/retry", post(handle_task_retry))
        .route("/v2/runtime/tasks/{id}/events", get(handle_task_events))
        .route("/v2/runtime/tasks/{id}/history", get(handle_task_history))
        .route("/v2/runtime/resume", post(handle_resume_all))
        .route("/v2/runtime/compose", post(handle_compose))
        .route(
            "/v2/runtime/learn",
            get(handle_learn_get).post(handle_learn_post),
        )
        .route("/v2/runtime/templates", get(handle_templates_get))
}

fn fixed_route_accepts_op(fixed_op: &str, supplied: &str) -> bool {
    match fixed_op {
        "compile" => supplied == "compile",
        "route" => supplied == "route",
        "submit" => matches!(supplied, "submit" | "create" | "run"),
        "tasks" => matches!(supplied, "tasks" | "list"),
        "get" => supplied == "get",
        "pause" => supplied == "pause",
        "cancel" => matches!(supplied, "cancel" | "delete"),
        "recompile" => matches!(supplied, "recompile" | "partial_recompile"),
        "resume" => supplied == "resume",
        "retry" => supplied == "retry",
        "compose" => supplied == "compose",
        "events" => supplied == "events",
        "history" => supplied == "history",
        "templates" => matches!(supplied, "templates" | "list_templates"),
        "learn" | "learn_status" => matches!(supplied, "learn" | "learn_status" | "learnstatus"),
        _ => supplied == fixed_op,
    }
}

fn extract_opt_op(map: &Map<String, Value>, key: &str) -> Result<Option<String>, ApiError> {
    match map.get(key) {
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

fn parse_optional_json(bytes: &[u8]) -> Result<Value, ApiError> {
    let trimmed = bytes.trim_ascii();
    if trimmed.is_empty() {
        Ok(Value::Object(Map::new()))
    } else {
        serde_json::from_slice(trimmed)
            .map_err(|e| ApiError::invalid(format!("invalid request body: {e}")))
    }
}

async fn run_with_op(
    s: AppState,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    mut body: Value,
    fixed_op: Option<&'static str>,
) -> Result<Json<Value>, ApiError> {
    if let Some(op) = fixed_op {
        match &mut body {
            Value::Object(m) => {
                let supplied_action = extract_opt_op(m, "action")?;
                let supplied_op = extract_opt_op(m, "op")?;
                if let (Some(a), Some(o)) = (&supplied_action, &supplied_op)
                    && a != o
                {
                    return Err(ApiError::invalid(format!(
                        "conflicting 'action' ('{a}') and 'op' ('{o}') in runtime request"
                    )));
                }
                if let Some(sup) = supplied_action.or(supplied_op)
                    && !fixed_route_accepts_op(op, &sup)
                {
                    return Err(ApiError::invalid(format!(
                        "fixed runtime route '{op}' rejects conflicting operation '{sup}'"
                    )));
                }
                m.remove("op");
                m.insert("action".to_owned(), Value::String(op.to_owned()));
            }
            Value::Null => {
                let mut m = Map::new();
                m.insert("action".to_owned(), Value::String(op.to_owned()));
                body = Value::Object(m);
            }
            _ => {
                return Err(ApiError::invalid(
                    "runtime request body must be a JSON object",
                ));
            }
        }
    }
    let caller_ref = caller.as_ref().map(|Extension(c)| c);
    let tenant = caller_graph_tenant(caller_ref, &headers);
    let out = if let Some(c) = caller_ref
        && c.limits.pages_per_day.is_some()
    {
        let budget = Arc::new(QuotaBudget::new(s.limiter.clone(), c.clone()));
        s.engine
            .runtime_budgeted(Some(&tenant), body, budget)
            .await?
    } else {
        s.engine.runtime(Some(&tenant), body).await?
    };
    Ok(Json(out))
}

fn is_int_query_param(key: &str) -> bool {
    matches!(key, "limit" | "afterSeq" | "after_seq" | "version")
}

fn is_bool_query_param(key: &str) -> bool {
    matches!(key, "enabled" | "frozen" | "reset" | "continuous")
}

fn query_map_to_value(params: HashMap<String, String>) -> Value {
    let mut m = Map::with_capacity(params.len());
    for (k, v) in params {
        if is_int_query_param(&k) {
            if let Ok(n) = v.trim().parse::<u64>() {
                m.insert(k, json!(n));
            } else {
                m.insert(k, Value::String(v));
            }
        } else if is_bool_query_param(&k) {
            if let Ok(b) = v.trim().parse::<bool>() {
                m.insert(k, json!(b));
            } else {
                m.insert(k, Value::String(v));
            }
        } else {
            m.insert(k, Value::String(v));
        }
    }
    Value::Object(m)
}

fn inject_task_id(val: &mut Value, id: String) -> Result<(), ApiError> {
    match val {
        Value::Object(m) => {
            m.insert("taskId".to_owned(), Value::String(id));
            Ok(())
        }
        Value::Null => {
            let mut m = Map::new();
            m.insert("taskId".to_owned(), Value::String(id));
            *val = Value::Object(m);
            Ok(())
        }
        _ => Err(ApiError::invalid(
            "runtime request body must be a JSON object",
        )),
    }
}

async fn handle_generic(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    run_with_op(s, caller, headers, body, None).await
}

async fn handle_compile(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    run_with_op(
        s,
        caller,
        headers,
        parse_optional_json(&bytes)?,
        Some("compile"),
    )
    .await
}

async fn handle_route(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    run_with_op(
        s,
        caller,
        headers,
        parse_optional_json(&bytes)?,
        Some("route"),
    )
    .await
}

async fn handle_tasks_list(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    run_with_op(
        s,
        caller,
        headers,
        query_map_to_value(params),
        Some("tasks"),
    )
    .await
}

async fn handle_task_submit(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    run_with_op(
        s,
        caller,
        headers,
        parse_optional_json(&bytes)?,
        Some("submit"),
    )
    .await
}

async fn handle_task_get(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let mut val = query_map_to_value(params);
    inject_task_id(&mut val, id)?;
    run_with_op(s, caller, headers, val, Some("get")).await
}

async fn handle_task_delete(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let mut val = query_map_to_value(params);
    inject_task_id(&mut val, id)?;
    run_with_op(s, caller, headers, val, Some("cancel")).await
}

async fn handle_task_pause(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    let mut val = parse_optional_json(&bytes)?;
    inject_task_id(&mut val, id)?;
    run_with_op(s, caller, headers, val, Some("pause")).await
}

async fn handle_task_cancel(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    let mut val = parse_optional_json(&bytes)?;
    inject_task_id(&mut val, id)?;
    run_with_op(s, caller, headers, val, Some("cancel")).await
}

async fn handle_task_recompile(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    let mut val = parse_optional_json(&bytes)?;
    inject_task_id(&mut val, id)?;
    run_with_op(s, caller, headers, val, Some("recompile")).await
}

async fn handle_task_resume(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    let mut val = parse_optional_json(&bytes)?;
    inject_task_id(&mut val, id)?;
    run_with_op(s, caller, headers, val, Some("resume")).await
}

async fn handle_task_retry(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    let mut val = parse_optional_json(&bytes)?;
    inject_task_id(&mut val, id)?;
    run_with_op(s, caller, headers, val, Some("retry")).await
}

async fn handle_task_events(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let mut val = query_map_to_value(params);
    inject_task_id(&mut val, id)?;
    run_with_op(s, caller, headers, val, Some("events")).await
}

async fn handle_task_history(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let mut val = query_map_to_value(params);
    inject_task_id(&mut val, id)?;
    run_with_op(s, caller, headers, val, Some("history")).await
}

async fn handle_resume_all(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    run_with_op(
        s,
        caller,
        headers,
        parse_optional_json(&bytes)?,
        Some("resume"),
    )
    .await
}

async fn handle_compose(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    run_with_op(
        s,
        caller,
        headers,
        parse_optional_json(&bytes)?,
        Some("compose"),
    )
    .await
}

async fn handle_learn_get(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    for k in params.keys() {
        let low = k.to_ascii_lowercase();
        if matches!(low.as_str(), "enabled" | "frozen" | "reset" | "feedback") {
            return Err(ApiError::invalid(format!(
                "GET /v2/runtime/learn is read-only and rejects mutating parameter '{k}'; use POST /v2/runtime/learn to update learn state"
            )));
        }
    }
    run_with_op(
        s,
        caller,
        headers,
        query_map_to_value(params),
        Some("learn_status"),
    )
    .await
}

async fn handle_learn_post(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    run_with_op(
        s,
        caller,
        headers,
        parse_optional_json(&bytes)?,
        Some("learn"),
    )
    .await
}

async fn handle_templates_get(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    run_with_op(
        s,
        caller,
        headers,
        query_map_to_value(params),
        Some("templates"),
    )
    .await
}
