//! 1.8 Mesh HTTP routes (`/v2/mesh` and sub-endpoints) with tenant isolation,
//! fixed-route operation conflict checks, loop-prevention hop propagation, and page quota enforcement.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Extension, Query, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Map, Value, json};

use crate::error::ApiError;
use crate::limits::{Caller, QuotaBudget, caller_graph_tenant};
use crate::server::AppState;

/// [策略] 知识包导入/校验接口请求体上限 24 MiB（覆盖 Base64 编码的 16 MiB zstd 包）。
const MAX_BUNDLE_HTTP_BODY_BYTES: usize = 24 * 1024 * 1024;

/// Mesh peer-to-peer hop counter header used to prevent cyclic query amplification.
pub const MESH_HOP_HEADER: &str = "x-pagesift-mesh-hop";

pub(crate) fn routes() -> Router<AppState> {
    let bundle_routes = Router::new()
        .route("/v2/mesh/bundle/import", post(handle_bundle_import))
        .route("/v2/mesh/bundle/verify", post(handle_bundle_verify))
        .layer(DefaultBodyLimit::max(MAX_BUNDLE_HTTP_BODY_BYTES));

    Router::new()
        .route("/v2/mesh", post(handle_generic))
        .route(
            "/v2/mesh/link/peers",
            get(handle_link_peers_get).post(handle_link_peers_post),
        )
        .route(
            "/v2/mesh/link/discover",
            get(handle_link_discover_get).post(handle_link_discover_post),
        )
        .route("/v2/mesh/link/query", post(handle_link_query))
        .route("/v2/mesh/match/align", post(handle_match_align))
        .route("/v2/mesh/match/unmerge", post(handle_match_unmerge))
        .route(
            "/v2/mesh/match/entities",
            get(handle_match_entities_get).post(handle_match_entities_post),
        )
        .route("/v2/mesh/bundle/export", post(handle_bundle_export))
        .merge(bundle_routes)
        .route("/v2/mesh/memory/put", post(handle_memory_put))
        .route(
            "/v2/mesh/memory/query",
            get(handle_memory_query_get).post(handle_memory_query_post),
        )
        .route(
            "/v2/mesh/memory/stats",
            get(handle_memory_stats_get).post(handle_memory_stats_post),
        )
        .route("/v2/mesh/memory/evict", post(handle_memory_evict))
        .route("/v2/mesh/events/subscribe", post(handle_events_subscribe))
        .route("/v2/mesh/events/publish", post(handle_events_publish))
        .route(
            "/v2/mesh/events/poll",
            get(handle_events_poll_get).post(handle_events_poll_post),
        )
        .route("/v2/mesh/events/ack", post(handle_events_ack))
        .route("/v2/mesh/team/research", post(handle_team_research))
        .route(
            "/v2/mesh/team/tasks",
            get(handle_team_tasks_get).post(handle_team_tasks_post),
        )
        .route("/v2/mesh/team/update", post(handle_team_update))
        .route("/v2/mesh/team/synthesize", post(handle_team_synthesize))
        .route(
            "/v2/mesh/trust/tokens",
            get(handle_trust_tokens_get).post(handle_trust_tokens_post),
        )
        .route("/v2/mesh/trust/revoke", post(handle_trust_revoke))
        .route(
            "/v2/mesh/trust/audit",
            get(handle_trust_audit_get).post(handle_trust_audit_post),
        )
        .route("/v2/mesh/trust/aggregate", post(handle_trust_aggregate))
        .route("/v2/mesh/learn/feedback", post(handle_learn_feedback))
        .route(
            "/v2/mesh/learn/scores",
            get(handle_learn_scores_get).post(handle_learn_scores_post),
        )
}

fn normalize_mesh_action(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .replace(['/', '.', '-'], "_")
}

fn fixed_route_accepts_op(fixed_op: &str, supplied: &str) -> bool {
    let s = normalize_mesh_action(supplied);
    match fixed_op {
        "link_peers" => matches!(s.as_str(), "link_peers" | "link_peers_list" | "peers"),
        "link_peers_list" => matches!(s.as_str(), "link_peers_list" | "link_peers" | "peers"),
        "link_discover" => matches!(s.as_str(), "link_discover" | "discover"),
        "link_query" => matches!(s.as_str(), "link_query" | "query"),
        "match_align" => matches!(s.as_str(), "match_align" | "align"),
        "match_unmerge" => matches!(s.as_str(), "match_unmerge" | "unmerge" | "unlink"),
        "match_entities" => matches!(s.as_str(), "match_entities" | "entities"),
        "bundle_export" => matches!(s.as_str(), "bundle_export" | "export"),
        "bundle_import" => matches!(s.as_str(), "bundle_import" | "import"),
        "bundle_verify" => matches!(s.as_str(), "bundle_verify" | "verify"),
        "memory_put" => matches!(s.as_str(), "memory_put" | "put"),
        "memory_query" => matches!(s.as_str(), "memory_query" | "query" | "read"),
        "memory_stats" => matches!(s.as_str(), "memory_stats" | "stats"),
        "memory_evict" => matches!(s.as_str(), "memory_evict" | "evict"),
        "events_subscribe" => matches!(s.as_str(), "events_subscribe" | "subscribe"),
        "events_publish" => matches!(s.as_str(), "events_publish" | "publish"),
        "events_poll" => matches!(s.as_str(), "events_poll" | "poll" | "consume"),
        "events_ack" => matches!(s.as_str(), "events_ack" | "ack"),
        "team_research" => matches!(s.as_str(), "team_research" | "research" | "plan"),
        "team_tasks" => matches!(s.as_str(), "team_tasks" | "tasks"),
        "team_update" => matches!(s.as_str(), "team_update" | "update"),
        "team_synthesize" => matches!(s.as_str(), "team_synthesize" | "synthesize"),
        "trust_tokens" => matches!(s.as_str(), "trust_tokens" | "tokens"),
        "trust_revoke" => matches!(s.as_str(), "trust_revoke" | "revoke"),
        "trust_audit" => matches!(s.as_str(), "trust_audit" | "audit"),
        "trust_aggregate" => matches!(s.as_str(), "trust_aggregate" | "aggregate"),
        "learn_feedback" => matches!(s.as_str(), "learn_feedback" | "feedback"),
        "learn_scores" => matches!(s.as_str(), "learn_scores" | "scores"),
        _ => s == fixed_op,
    }
}

fn extract_opt_op(map: &Map<String, Value>, key: &str) -> Result<Option<String>, ApiError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let norm = s.trim();
            if norm.is_empty() {
                return Err(ApiError::invalid(format!("'{key}' must not be empty")));
            }
            Ok(Some(norm.to_owned()))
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
                    && normalize_mesh_action(a) != normalize_mesh_action(o)
                {
                    return Err(ApiError::invalid(format!(
                        "conflicting 'action' ('{a}') and 'op' ('{o}') in mesh request"
                    )));
                }
                if let Some(sup) = supplied_action.or(supplied_op)
                    && !fixed_route_accepts_op(op, &sup)
                {
                    return Err(ApiError::invalid(format!(
                        "fixed mesh route '{op}' rejects conflicting operation '{sup}'"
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
                return Err(ApiError::invalid("mesh request body must be a JSON object"));
            }
        }
    }

    if let Value::Object(m) = &mut body
        && let Some(hop_hdr) = headers
            .get(MESH_HOP_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
    {
        let existing = m.get("meshHop").and_then(Value::as_u64).unwrap_or(0);
        m.insert("meshHop".to_owned(), json!(existing.max(hop_hdr)));
    }

    let caller_ref = caller.as_ref().map(|Extension(c)| c);
    let tenant = caller_graph_tenant(caller_ref, &headers);
    let out = if let Some(c) = caller_ref
        && c.limits.pages_per_day.is_some()
    {
        let budget = Arc::new(QuotaBudget::new(s.limiter.clone(), c.clone()));
        s.engine.mesh_budgeted(Some(&tenant), body, budget).await?
    } else {
        s.engine.mesh(Some(&tenant), body).await?
    };
    Ok(Json(out))
}

fn is_int_query_param(key: &str) -> bool {
    matches!(
        key,
        "limit"
            | "sinceSeq"
            | "since_seq"
            | "afterSeq"
            | "after_seq"
            | "version"
            | "maxNodes"
            | "max_nodes"
            | "maxHops"
            | "max_hops"
            | "deadlineMs"
            | "deadline_ms"
            | "budgetBytes"
            | "budget_bytes"
            | "clearance"
    )
}

fn is_bool_query_param(key: &str) -> bool {
    matches!(
        key,
        "includeHistory"
            | "include_history"
            | "includeRevoked"
            | "include_revoked"
            | "requireRemote"
            | "require_remote"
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
    run_with_op(s, caller, headers, body, None).await
}

macro_rules! mesh_post_handler {
    ($fn_name:ident, $op:literal) => {
        async fn $fn_name(
            State(s): State<AppState>,
            caller: Option<Extension<Caller>>,
            headers: HeaderMap,
            bytes: Bytes,
        ) -> Result<Json<Value>, ApiError> {
            let body = parse_optional_json(&bytes)?;
            run_with_op(s, caller, headers, body, Some($op)).await
        }
    };
}

macro_rules! mesh_get_handler {
    ($fn_name:ident, $op:literal) => {
        async fn $fn_name(
            State(s): State<AppState>,
            caller: Option<Extension<Caller>>,
            headers: HeaderMap,
            Query(params): Query<HashMap<String, String>>,
        ) -> Result<Json<Value>, ApiError> {
            run_with_op(s, caller, headers, query_map_to_value(params), Some($op)).await
        }
    };
}

mesh_get_handler!(handle_link_peers_get, "link_peers_list");
mesh_post_handler!(handle_link_peers_post, "link_peers");
mesh_get_handler!(handle_link_discover_get, "link_discover");
mesh_post_handler!(handle_link_discover_post, "link_discover");
mesh_post_handler!(handle_link_query, "link_query");
mesh_post_handler!(handle_match_align, "match_align");
mesh_post_handler!(handle_match_unmerge, "match_unmerge");
mesh_get_handler!(handle_match_entities_get, "match_entities");
mesh_post_handler!(handle_match_entities_post, "match_entities");
mesh_post_handler!(handle_bundle_export, "bundle_export");
mesh_post_handler!(handle_bundle_import, "bundle_import");
mesh_post_handler!(handle_bundle_verify, "bundle_verify");
mesh_post_handler!(handle_memory_put, "memory_put");
mesh_get_handler!(handle_memory_query_get, "memory_query");
mesh_post_handler!(handle_memory_query_post, "memory_query");
mesh_get_handler!(handle_memory_stats_get, "memory_stats");
mesh_post_handler!(handle_memory_stats_post, "memory_stats");
mesh_post_handler!(handle_memory_evict, "memory_evict");
mesh_post_handler!(handle_events_subscribe, "events_subscribe");
mesh_post_handler!(handle_events_publish, "events_publish");
mesh_get_handler!(handle_events_poll_get, "events_poll");
mesh_post_handler!(handle_events_poll_post, "events_poll");
mesh_post_handler!(handle_events_ack, "events_ack");
mesh_post_handler!(handle_team_research, "team_research");
mesh_get_handler!(handle_team_tasks_get, "team_tasks");
mesh_post_handler!(handle_team_tasks_post, "team_tasks");
mesh_post_handler!(handle_team_update, "team_update");
mesh_post_handler!(handle_team_synthesize, "team_synthesize");
mesh_post_handler!(handle_trust_tokens_post, "trust_tokens");
mesh_post_handler!(handle_trust_revoke, "trust_revoke");
mesh_get_handler!(handle_trust_audit_get, "trust_audit");
mesh_post_handler!(handle_trust_audit_post, "trust_audit");
mesh_post_handler!(handle_trust_aggregate, "trust_aggregate");
mesh_post_handler!(handle_learn_feedback, "learn_feedback");
mesh_get_handler!(handle_learn_scores_get, "learn_scores");
mesh_post_handler!(handle_learn_scores_post, "learn_scores");

async fn handle_trust_tokens_get(
    State(s): State<AppState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    for k in params.keys() {
        let low = k.to_ascii_lowercase();
        if matches!(low.as_str(), "tokenid" | "token_id") {
            return Err(ApiError::invalid(format!(
                "GET /v2/mesh/trust/tokens is read-only and rejects mutating parameter '{k}'; use POST /v2/mesh/trust/tokens to issue tokens"
            )));
        }
    }
    run_with_op(
        s,
        caller,
        headers,
        query_map_to_value(params),
        Some("trust_tokens"),
    )
    .await
}
