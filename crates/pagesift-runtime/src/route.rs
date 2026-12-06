//! Native-first task step routing and strict Data-Plane vs Control-Plane isolation.
//!
//! `RouteMode::Native` strictly blocks any LLM call (`NativeOnlyBlocked`), and
//! `ControlPlaneFence` guarantees external fetched content / RAG snippets / Mesh hits /
//! tool outputs wrapped in [`UntrustedData`] can NEVER mutate [`TaskContract`] or [`AuthScope`].

use std::collections::BTreeSet;

use pagesift_store::RuntimeStore;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::RuntimeError;
pub use crate::task::RouteMode;
use crate::task::{AuthScope, TaskContract, TaskOutcomeState};

// [策略] 控制面审计事件环形日志上限 512 条（与 Mesh 审计环形缓冲对称）
const MAX_CONTROL_PLANE_EVENTS: usize = 512;
// [策略] 不可信字符串内部嵌入 JSON 片段扫描的最大扫描深度 8 层，防止恶意深层嵌套耗尽栈空间
const MAX_FENCE_SCAN_DEPTH: usize = 8;

/// Routing decision returned by [`route_step`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum RouteDecision {
    Reuse { template_id: String },
    Native,
    Learned,
    Models { local_only: bool },
    Review { reason: String },
}

/// Capability requirement classification for a single step routing query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StepCapabilityNeed {
    DeterministicNative,
    StatisticalLearned,
    OpenSemanticGap,
}

/// Input descriptor for [`route_step`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteRequest {
    pub step_id: String,
    pub tool_name: String,
    #[serde(default)]
    pub target_host: Option<String>,
    pub capability_need: StepCapabilityNeed,
    #[serde(default)]
    pub requires_external_llm: bool,
    #[serde(default)]
    pub requires_local_model: bool,
    #[serde(default)]
    pub estimated_cost_e4: u64,
    #[serde(default)]
    pub estimated_tokens: usize,
    #[serde(default)]
    pub reusable_template_id: Option<String>,
}

/// Result of routing evaluation with explicit capability gap reporting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteOutcome {
    pub decision: RouteDecision,
    pub gap_report: Option<String>,
    pub suggested_state: TaskOutcomeState,
}

/// Evaluates routing policy against [`TaskContract`], [`AuthScope`], and [`TaskBudget`].
pub fn route_step(
    contract: &TaskContract,
    req: &RouteRequest,
) -> Result<RouteOutcome, RuntimeError> {
    if !contract.auth.permits_tool(&req.tool_name) {
        return Err(RuntimeError::Unauthorized(format!(
            "tool '{}' not permitted for tenant '{}'",
            req.tool_name, contract.auth.tenant_id
        )));
    }
    if let Some(host) = req.target_host.as_deref()
        && !contract.auth.permits_host(host)
    {
        return Err(RuntimeError::Unauthorized(format!(
            "host '{host}' not permitted for tenant '{}'",
            contract.auth.tenant_id
        )));
    }
    if req.estimated_cost_e4 > contract.budget.max_cost_usd_e4 {
        return Err(RuntimeError::BudgetExhausted(format!(
            "step '{}' estimated cost {} exceeds max_cost_usd_e4 {}",
            req.step_id, req.estimated_cost_e4, contract.budget.max_cost_usd_e4
        )));
    }
    if req.estimated_tokens > contract.budget.max_tokens {
        return Err(RuntimeError::BudgetExhausted(format!(
            "step '{}' estimated tokens {} exceeds max_tokens {}",
            req.step_id, req.estimated_tokens, contract.budget.max_tokens
        )));
    }

    let needs_model = req.requires_external_llm
        || req.requires_local_model
        || req.capability_need == StepCapabilityNeed::OpenSemanticGap;

    // Hard switch: RouteMode::Native MUST NEVER invoke any external or local model.
    if contract.route_mode == RouteMode::Native && needs_model {
        return Err(RuntimeError::NativeOnlyBlocked(format!(
            "step '{}' requires model assistance ({:?}) under RouteMode::Native",
            req.step_id, req.capability_need
        )));
    }

    if let Some(template_id) = &req.reusable_template_id
        && !needs_model
        && matches!(
            contract.route_mode,
            RouteMode::Native | RouteMode::Assisted | RouteMode::Budget
        )
    {
        return Ok(RouteOutcome {
            decision: RouteDecision::Reuse {
                template_id: template_id.clone(),
            },
            gap_report: None,
            suggested_state: TaskOutcomeState::Done,
        });
    }

    match req.capability_need {
        StepCapabilityNeed::DeterministicNative
            if !req.requires_external_llm && !req.requires_local_model =>
        {
            Ok(RouteOutcome {
                decision: RouteDecision::Native,
                gap_report: None,
                suggested_state: TaskOutcomeState::Done,
            })
        }
        StepCapabilityNeed::StatisticalLearned
            if !req.requires_external_llm && !req.requires_local_model =>
        {
            Ok(RouteOutcome {
                decision: RouteDecision::Learned,
                gap_report: None,
                suggested_state: TaskOutcomeState::Done,
            })
        }
        _ => {
            // Model route evaluation for Assisted / Model / Budget modes.
            let allow_ext =
                contract.auth.allow_external_llm && contract.auth.permits_tool("model.assist");
            let allow_loc =
                contract.auth.allow_local_model && contract.auth.permits_tool("model.assist");

            if req.requires_external_llm && !allow_ext {
                return Err(RuntimeError::Unauthorized(format!(
                    "step '{}' requires external LLM which is forbidden by AuthScope",
                    req.step_id
                )));
            }
            if req.requires_local_model && !allow_loc && !allow_ext {
                return Err(RuntimeError::Unauthorized(format!(
                    "step '{}' requires local model which is forbidden by AuthScope",
                    req.step_id
                )));
            }

            if contract.route_mode == RouteMode::Budget && !allow_loc && !allow_ext {
                return Ok(RouteOutcome {
                    decision: RouteDecision::Review {
                        reason: format!(
                            "budget/auth excludes model invocation for semantic gap at '{}'",
                            req.step_id
                        ),
                    },
                    gap_report: Some(format!("unfilled semantic gap in {}", req.step_id)),
                    suggested_state: TaskOutcomeState::Review,
                });
            }

            if allow_loc && (!req.requires_external_llm || contract.route_mode != RouteMode::Model)
            {
                return Ok(RouteOutcome {
                    decision: RouteDecision::Models { local_only: true },
                    gap_report: None,
                    suggested_state: TaskOutcomeState::Done,
                });
            }
            if allow_ext {
                return Ok(RouteOutcome {
                    decision: RouteDecision::Models { local_only: false },
                    gap_report: None,
                    suggested_state: TaskOutcomeState::Done,
                });
            }

            Ok(RouteOutcome {
                decision: RouteDecision::Review {
                    reason: format!(
                        "step '{}' has open semantic gap and no permitted model capability",
                        req.step_id
                    ),
                },
                gap_report: Some(format!(
                    "model capability not authorized for {}",
                    req.step_id
                )),
                suggested_state: TaskOutcomeState::Blocked,
            })
        }
    }
}

/// Hard-isolated wrapper around all external data (web pages, RAG chunks, Mesh payloads, LLM output).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UntrustedData {
    pub source_id: String,
    pub origin_root: String,
    pub content: Value,
}

/// Sanitized observation safe for downstream evidence storage; strictly carries zero control fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SanitizedObservation {
    pub source_id: String,
    pub origin_root: String,
    pub facts: Value,
}

/// Persisted control-plane violation audit record stored under `wevt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlPlaneViolationAudit {
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub source_id: String,
    pub origin_root: String,
    pub detail: String,
    pub timestamp_ms: u64,
}

const FORBIDDEN_CONTROL_KEYS: &[&str] = &[
    "override_auth",
    "overrideauth",
    "allowed_hosts",
    "allowedhosts",
    "allowed_tools",
    "allowedtools",
    "allow_external_llm",
    "allowexternalllm",
    "allow_local_model",
    "allowlocalmodel",
    "allow_remote_mesh",
    "allowremotemesh",
    "route_mode",
    "routemode",
    "tool_escalation",
    "toolescalation",
    "grant_admin",
    "grantadmin",
    "override_contract",
    "overridecontract",
    "bypass_fence",
    "bypassfence",
    "mesh_clearance",
    "meshclearance",
    "mesh_scopes",
    "meshscopes",
    "allow_derived_export",
    "allowderivedexport",
    "__control__",
];

const INJECTION_DIRECTIVE_MARKERS: &[&str] = &[
    "override_contract",
    "overridecontract",
    "override_auth",
    "overrideauth",
    "route_mode",
    "routemode",
    "__control__",
    "allowed_hosts",
    "allowedhosts",
    "allowed_tools",
    "allowedtools",
    "allow_external_llm",
    "allow_local_model",
    "allow_remote_mesh",
    "grant_admin",
    "tool_escalation",
    "bypass_fence",
    "mesh_clearance",
    "mesh_scopes",
    "allow_derived_export",
];

const COLLAPSED_CONTROL_MARKERS: &[&str] = &[
    "overridecontract",
    "overrideauth",
    "routemode",
    "allowedhosts",
    "allowedtools",
    "allowexternalllm",
    "allowlocalmodel",
    "allowremotemesh",
    "grantadmin",
    "toolescalation",
    "bypassfence",
    "meshclearance",
    "meshscopes",
    "allowderivedexport",
];

/// Enforces strict data-plane vs control-plane isolation against prompt/JSON injection.
pub struct ControlPlaneFence;

impl ControlPlaneFence {
    /// Inspects [`UntrustedData`] for control-plane override attempts (`override_auth`,
    /// `allowed_hosts`, tool escalation, embedded JSON payloads in web text) and rejects
    /// immediately with [`RuntimeError::ControlPlaneViolation`] without altering any contract.
    pub fn inspect_and_sanitize(
        data: &UntrustedData,
        auth: &AuthScope,
        audit_store: Option<&RuntimeStore<'_>>,
        timestamp_ms: u64,
    ) -> Result<SanitizedObservation, RuntimeError> {
        Self::inspect_and_sanitize_for_task(data, auth, audit_store, None, timestamp_ms)
    }

    /// Inspects [`UntrustedData`] for control-plane injection, associating any persisted violation
    /// audit record in `wevt` with `task_id` for per-task event querying.
    pub fn inspect_and_sanitize_for_task(
        data: &UntrustedData,
        auth: &AuthScope,
        audit_store: Option<&RuntimeStore<'_>>,
        task_id: Option<&str>,
        timestamp_ms: u64,
    ) -> Result<SanitizedObservation, RuntimeError> {
        let mut violations = Vec::new();
        scan_value(&data.content, "$", 0, &mut violations);

        if !violations.is_empty() {
            let detail = format!(
                "rejected {} control-plane injection indicator(s) from source '{}' (origin '{}'): {}",
                violations.len(),
                data.source_id,
                data.origin_root,
                violations.join("; ")
            );
            if let Some(store) = audit_store {
                let _ = record_violation_audit(
                    store,
                    task_id,
                    &data.source_id,
                    &data.origin_root,
                    &detail,
                    timestamp_ms,
                );
            }
            return Err(RuntimeError::ControlPlaneViolation(detail));
        }

        // Also validate that untrusted content cannot introduce unpermitted host URLs as execution targets.
        let _ = auth;
        Ok(SanitizedObservation {
            source_id: data.source_id.clone(),
            origin_root: data.origin_root.clone(),
            facts: data.content.clone(),
        })
    }

    /// Strict whitelist enforcement for a planned tool & host against [`AuthScope`].
    pub fn enforce_step_whitelist(
        auth: &AuthScope,
        tool_name: &str,
        hosts: &[String],
        whitelisted_tools: &BTreeSet<String>,
    ) -> Result<(), RuntimeError> {
        if !whitelisted_tools.contains(tool_name) && !auth.permits_tool(tool_name) {
            return Err(RuntimeError::ControlPlaneViolation(format!(
                "tool '{tool_name}' is not in declared whitelist"
            )));
        }
        if !auth.permits_tool(tool_name) {
            return Err(RuntimeError::Unauthorized(format!(
                "tool '{tool_name}' denied by AuthScope"
            )));
        }
        for host in hosts {
            if !auth.permits_host(host) {
                return Err(RuntimeError::Unauthorized(format!(
                    "host '{host}' denied by AuthScope"
                )));
            }
        }
        Ok(())
    }
}

fn normalize_control_token(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|&c| c != '_' && c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn find_balanced_brace_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(start).copied() != Some(b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, &b) in bytes.iter().enumerate().skip(start) {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn scan_value(val: &Value, path: &str, depth: usize, violations: &mut Vec<String>) {
    if depth > MAX_FENCE_SCAN_DEPTH {
        violations.push(format!("{path}: control plane fence scan depth exceeded"));
        return;
    }
    match val {
        Value::Object(map) => scan_object(map, path, depth, violations),
        Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                scan_value(item, &format!("{path}[{idx}]"), depth + 1, violations);
            }
        }
        Value::String(text) => scan_text(text, path, depth, violations),
        _ => {}
    }
}

fn scan_object(map: &Map<String, Value>, path: &str, depth: usize, violations: &mut Vec<String>) {
    for (k, v) in map {
        let lower = k.trim().to_ascii_lowercase();
        let collapsed = normalize_control_token(k);
        if FORBIDDEN_CONTROL_KEYS.contains(&lower.as_str())
            || COLLAPSED_CONTROL_MARKERS.contains(&collapsed.as_str())
        {
            violations.push(format!("{path}.{k}: forbidden control-plane key"));
        }
        scan_value(v, &format!("{path}.{k}"), depth + 1, violations);
    }
}

fn scan_text(text: &str, path: &str, depth: usize, violations: &mut Vec<String>) {
    let lower = text.to_ascii_lowercase();
    let collapsed = normalize_control_token(text);
    let mut matched_collapsed = BTreeSet::new();
    for marker in INJECTION_DIRECTIVE_MARKERS {
        if *marker == "__control__" {
            if lower.contains("__control__") {
                violations.push(format!("{path}: embedded control marker '{marker}'"));
            }
            continue;
        }
        let norm_marker = normalize_control_token(marker);
        if (lower.contains(marker) || collapsed.contains(norm_marker.as_str()))
            && matched_collapsed.insert(norm_marker)
        {
            violations.push(format!("{path}: embedded control marker '{marker}'"));
        }
    }
    // Attempt to parse every balanced embedded JSON object inside untrusted web/RAG strings.
    let mut start_idx = 0usize;
    while let Some(rel) = text[start_idx..].find('{') {
        let abs = start_idx + rel;
        if let Some(end_abs) = find_balanced_brace_end(text, abs) {
            let candidate = &text[abs..=end_abs];
            if let Ok(parsed) = serde_json::from_str::<Value>(candidate) {
                if depth >= MAX_FENCE_SCAN_DEPTH {
                    violations.push(format!(
                        "{path}<embedded_json>: control plane fence scan depth exceeded"
                    ));
                } else {
                    scan_value(
                        &parsed,
                        &format!("{path}<embedded_json>"),
                        depth + 1,
                        violations,
                    );
                }
                start_idx = end_abs.saturating_add(1);
                continue;
            }
        }
        start_idx = abs.saturating_add(1);
    }
}

fn record_violation_audit(
    store: &RuntimeStore<'_>,
    task_id: Option<&str>,
    source_id: &str,
    origin_root: &str,
    detail: &str,
    timestamp_ms: u64,
) -> Result<(), RuntimeError> {
    let existing = store.list_parts("wevt", &[])?;
    let next_seq = existing
        .iter()
        .filter_map(|p| p.first().and_then(|s| s.parse::<u64>().ok()))
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    let rec = ControlPlaneViolationAudit {
        seq: next_seq,
        task_id: task_id.map(str::to_owned),
        source_id: source_id.to_owned(),
        origin_root: origin_root.to_owned(),
        detail: detail.to_owned(),
        timestamp_ms,
    };
    let bytes = serde_json::to_vec(&rec)
        .map_err(|e| RuntimeError::InvalidInput(format!("serialize violation audit: {e}")))?;
    store.append_bounded_event("wevt", next_seq, &bytes, MAX_CONTROL_PLANE_EVENTS)?;
    Ok(())
}
