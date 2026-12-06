//! 1.9 Compute HTTP routes (`/v2/compute` and sub-endpoints) with tenant isolation.
//!
//! Preserves the inner `"op"` field on fixed routes (e.g., `"op": "growth_rate"` on `/calc`
//! or `"op": "create"` on `/scenario`) while routing via the `"action"` field.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Map, Value, json};

use crate::error::ApiError;
use crate::limits::{Caller, caller_graph_tenant};
use crate::server::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/v2/compute", post(handle_generic))
        .route("/v2/compute/align", post(handle_align))
        .route("/v2/compute/calc", post(handle_calc))
        .route("/v2/compute/update", post(handle_update))
        .route(
            "/v2/compute/scenario",
            get(handle_scenario_get).post(handle_scenario_post),
        )
        .route(
            "/v2/compute/recipes",
            get(handle_recipes_get).post(handle_recipes_post),
        )
        .route("/v2/compute/recipes/{id}", get(handle_recipe_by_id))
        .route("/v2/compute/run", post(handle_run))
        .route(
            "/v2/compute/runs",
            get(handle_runs_get).post(handle_runs_post),
        )
        .route(
            "/v2/compute/learn",
            get(handle_learn_get).post(handle_learn_post),
        )
}

fn fixed_route_accepts_action(fixed_action: &str, supplied: &str) -> bool {
    match fixed_action {
        "align" => supplied == "align",
        "calc" => matches!(supplied, "calc" | "eval" | "eval_calc"),
        "update" => supplied == "update",
        "scenario" => matches!(supplied, "scenario" | "scenario_get"),
        "recipes" => matches!(
            supplied,
            "recipes" | "recipe" | "recipe_save" | "recipe_list"
        ),
        "recipe_get" => matches!(supplied, "recipe_get" | "recipes" | "recipe"),
        "run" => matches!(supplied, "run" | "run_delegated"),
        "runs" => matches!(supplied, "runs" | "list_runs"),
        "learn" | "learn_status" => matches!(supplied, "learn" | "learn_status" | "learnstatus"),
        _ => supplied == fixed_action,
    }
}

fn extract_opt_action(map: &Map<String, Value>) -> Result<Option<String>, ApiError> {
    match map.get("action") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let norm = s.trim().to_ascii_lowercase();
            if norm.is_empty() {
                return Err(ApiError::invalid("'action' must not be empty"));
            }
            Ok(Some(norm))
        }
        Some(_) => Err(ApiError::invalid("'action' must be a string")),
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

async fn run_with_action(
    s: AppState,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    mut body: Value,
    fixed_action: Option<&'static str>,
) -> Result<Json<Value>, ApiError> {
    if let Some(action) = fixed_action {
        match &mut body {
            Value::Object(m) => {
                if let Some(sup) = extract_opt_action(m)?
                    && !fixed_route_accepts_action(action, &sup)
                {
                    return Err(ApiError::invalid(format!(
                        "fixed compute route '{action}' rejects conflicting action '{sup}'"
                    )));
                }
                // Deliberately keep `"op"` intact (operator or sub-op for calc/align/update/scenario/recipes).
                m.insert("action".to_owned(), Value::String(action.to_owned()));
            }
            Value::Null => {
                let mut m = Map::new();
                m.insert("action".to_owned(), Value::String(action.to_owned()));
                body = Value::Object(m);
            }
            _ => {
                return Err(ApiError::invalid(
                    "compute request body must be a JSON object",
                ));
            }
        }
    }
    let caller_ref = caller.as_ref().map(|Extension(c)| c);
    let tenant = caller_graph_tenant(caller_ref, &headers);
    let out = s.engine.compute(Some(&tenant), body).await?;
    Ok(Json(out))
}

fn is_int_query_param(key: &str) -> bool {
    matches!(key, "limit" | "version" | "ddof")
}

fn is_bool_query_param(key: &str) -> bool {
    matches!(
        key,
        "verifyAgainstFull"
            | "verify_against_full"
            | "allowApproximate"
            | "allow_approximate"
            | "enabled"
            | "frozen"
            | "reset"
    )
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

async fn handle_generic(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    run_with_action(s, caller, headers, body, None).await
}

async fn handle_align(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    run_with_action(
        s,
        caller,
        headers,
        parse_optional_json(&bytes)?,
        Some("align"),
    )
    .await
}

async fn handle_calc(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    run_with_action(
        s,
        caller,
        headers,
        parse_optional_json(&bytes)?,
        Some("calc"),
    )
    .await
}

async fn handle_update(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    run_with_action(
        s,
        caller,
        headers,
        parse_optional_json(&bytes)?,
        Some("update"),
    )
    .await
}

async fn handle_scenario_get(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    for (k, v) in &params {
        let low_k = k.to_ascii_lowercase();
        if low_k == "op" {
            let low_v = v.trim().to_ascii_lowercase();
            if !matches!(low_v.as_str(), "get" | "list" | "status") {
                return Err(ApiError::invalid(format!(
                    "GET /v2/compute/scenario is read-only and rejects op '{v}'; use POST /v2/compute/scenario to run or mutate scenarios"
                )));
            }
        } else if matches!(
            low_k.as_str(),
            "scenario" | "overrides" | "assumptions" | "basecalcid" | "base_calc_id" | "dag"
        ) {
            return Err(ApiError::invalid(format!(
                "GET /v2/compute/scenario is read-only and rejects mutating parameter '{k}'; use POST /v2/compute/scenario"
            )));
        }
    }
    let mut val = query_map_to_value(params);
    if let Value::Object(m) = &mut val {
        m.insert("op".to_owned(), Value::String("get".to_owned()));
    }
    run_with_action(s, caller, headers, val, Some("scenario")).await
}

async fn handle_scenario_post(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    run_with_action(
        s,
        caller,
        headers,
        parse_optional_json(&bytes)?,
        Some("scenario"),
    )
    .await
}

async fn handle_recipes_get(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    for (k, v) in &params {
        let low_k = k.to_ascii_lowercase();
        if low_k == "op" {
            let low_v = v.trim().to_ascii_lowercase();
            if !matches!(low_v.as_str(), "list" | "get") {
                return Err(ApiError::invalid(format!(
                    "GET /v2/compute/recipes is read-only and rejects op '{v}'; use POST /v2/compute/recipes to save recipes"
                )));
            }
        } else if matches!(
            low_k.as_str(),
            "recipe" | "dagtemplate" | "dag_template" | "nodes" | "steps"
        ) {
            return Err(ApiError::invalid(format!(
                "GET /v2/compute/recipes is read-only and rejects mutating parameter '{k}'; use POST /v2/compute/recipes"
            )));
        }
    }
    let mut val = query_map_to_value(params);
    if let Value::Object(m) = &mut val {
        m.insert("op".to_owned(), Value::String("list".to_owned()));
    }
    run_with_action(s, caller, headers, val, Some("recipes")).await
}

async fn handle_recipes_post(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    run_with_action(
        s,
        caller,
        headers,
        parse_optional_json(&bytes)?,
        Some("recipes"),
    )
    .await
}

async fn handle_recipe_by_id(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let mut val = query_map_to_value(params);
    if let Value::Object(m) = &mut val {
        m.insert("recipeId".to_owned(), Value::String(id));
    }
    run_with_action(s, caller, headers, val, Some("recipe_get")).await
}

async fn handle_run(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    run_with_action(
        s,
        caller,
        headers,
        parse_optional_json(&bytes)?,
        Some("run"),
    )
    .await
}

async fn handle_runs_get(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    run_with_action(s, caller, headers, query_map_to_value(params), Some("runs")).await
}

async fn handle_runs_post(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, ApiError> {
    run_with_action(
        s,
        caller,
        headers,
        parse_optional_json(&bytes)?,
        Some("runs"),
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
                "GET /v2/compute/learn is read-only and rejects mutating parameter '{k}'; use POST /v2/compute/learn to update learn state"
            )));
        }
    }
    run_with_action(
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
    run_with_action(
        s,
        caller,
        headers,
        parse_optional_json(&bytes)?,
        Some("learn"),
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use crate::server::{Config, router};
    use crate::test_engine::FakeEngine;

    #[tokio::test]
    async fn get_scenario_and_recipes_reject_mutating_ops_and_params() {
        let app = router(Arc::new(FakeEngine::open()), Config::default());
        for uri in [
            "/v2/compute/scenario?op=run&scenarioId=s1",
            "/v2/compute/scenario?op=create&scenarioId=s1",
            "/v2/compute/scenario?overrides=rev:100",
            "/v2/compute/recipes?op=save&recipeId=r1",
            "/v2/compute/recipes?dagTemplate=abc",
            "/v2/compute/learn?reset=true",
        ] {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 Bad Request for mutating GET {uri}"
            );
        }
    }
}
