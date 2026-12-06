//! Real [`StepExecutor`] implementation wiring 2.0 Runtime operators (`LoopSync`,
//! `ContextSearchPack`, `ResolveCheck`, `ModelAssist`) to [`Scraper`].
//!
//! Zero `Arc` reference cycle invariant:
//! - Long-lived instances MUST use [`ScraperStepExecutor::from_weak`] (`Weak<Scraper>`).
//! - Transient per-call instances use [`ScraperStepExecutor::from_ephemeral`] with a shallow
//!   handle clone that is NEVER stored back onto `Scraper`.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use pagesift_api::types::ScrapeOptions;
use pagesift_api::{ApiError, ErrorCode, PageBudget};
use pagesift_llm::{ChatMessage, ChatRequest, Role};
use pagesift_runtime::compile::PlanStepKind;
use pagesift_runtime::route::UntrustedData;
use pagesift_runtime::task::{RouteMode, TaskContract, TaskOutcomeState};
use pagesift_runtime::{
    BoxFuture, RuntimeError, StepExecutionInput, StepExecutionOutput, StepExecutor,
};
use serde_json::{Value, json};

use crate::engine::{ACTION_ALLOWED_HOSTS, Scraper};
use crate::sync::SyncRunOptions;

/// [策略] ModelAssist 单步默认输出 Token 封顶 4096（防止单步耗尽任务预算）。
const MAX_MODEL_STEP_TOKENS: usize = 4096;

enum ScraperHandle {
    Weak(Weak<Scraper>),
    Ephemeral(Arc<Scraper>),
}

impl ScraperHandle {
    fn upgrade(&self) -> Result<Arc<Scraper>, RuntimeError> {
        match self {
            Self::Weak(w) => w.upgrade().ok_or_else(|| {
                RuntimeError::InvalidInput("Scraper instance has been dropped".to_owned())
            }),
            Self::Ephemeral(a) => Ok(Arc::clone(a)),
        }
    }
}

/// Real [`StepExecutor`] executing `LoopSync`, `ContextSearchPack`, `ResolveCheck`, and
/// `ModelAssist` through [`Scraper`] while leaving `MeshQuery` / `ComputeCalc` to
/// [`pagesift_runtime::RuntimeService`]'s built-in handlers.
pub struct ScraperStepExecutor {
    scraper: ScraperHandle,
    page_budget: Option<Arc<dyn PageBudget>>,
}

impl ScraperStepExecutor {
    /// Construct a cycle-free executor holding only a [`Weak<Scraper>`].
    pub fn from_weak(scraper: Weak<Scraper>, page_budget: Option<Arc<dyn PageBudget>>) -> Self {
        Self {
            scraper: ScraperHandle::Weak(scraper),
            page_budget,
        }
    }

    /// Construct a transient executor for a single `Engine::runtime` dispatch call.
    /// The `Arc<Scraper>` MUST NOT be stored inside `Scraper`.
    pub(crate) fn from_ephemeral(
        scraper: Arc<Scraper>,
        page_budget: Option<Arc<dyn PageBudget>>,
    ) -> Self {
        Self {
            scraper: ScraperHandle::Ephemeral(scraper),
            page_budget,
        }
    }

    async fn exec_loop_sync(
        &self,
        scraper: &Scraper,
        contract: &TaskContract,
        target: &str,
        host: Option<&str>,
        max_pages: usize,
    ) -> Result<StepExecutionOutput, RuntimeError> {
        if !contract.auth.permits_tool("loop.fetch") {
            return Err(RuntimeError::Unauthorized(
                "tool 'loop.fetch' denied by AuthScope".to_owned(),
            ));
        }
        if let Some(h) = host
            && !contract.auth.permits_host(h)
        {
            return Err(RuntimeError::Unauthorized(format!(
                "host '{h}' denied by AuthScope"
            )));
        }

        let tenant = contract.auth.tenant_id.as_str();
        let allowed_hosts = explicit_allowed_hosts(contract);

        // Path A: target names an existing persisted 1.5 DataSourceSpec -> run_sync_tick!
        if let Some(store) = scraper.store_ref()
            && store
                .sync_for(Some(tenant))
                .get_source(target)
                .ok()
                .flatten()
                .is_some()
        {
            let opts = SyncRunOptions {
                tenant: Some(tenant.to_owned()),
                force_all: false,
                max_requests_override: Some(max_pages.clamp(1, 64)),
                page_budget: self.page_budget.clone(),
                allowed_hosts,
            };
            return match scraper.run_sync_tick(target, opts).await {
                Ok(delta) => Ok(StepExecutionOutput {
                    outcome: TaskOutcomeState::Done,
                    output: json!({
                        "mode": "sync_tick",
                        "sourceId": target,
                        "delta": delta,
                    }),
                    untrusted_payloads: Vec::new(),
                    side_effect: None,
                    model_cost_e4: 0,
                    reverify_cost: 0.25,
                    detail: None,
                }),
                Err(err) => Ok(map_api_error_to_step_output("loop_sync", err)),
            };
        }

        // Path B: HTTP(S) URLs supplied via target_objects or target -> bounded scrape + Context ingest!
        let mut urls: Vec<String> = contract
            .target_objects
            .iter()
            .filter(|u| is_http_url(u))
            .cloned()
            .collect();
        if urls.is_empty() && is_http_url(target) {
            urls.push(target.to_owned());
        }

        if urls.is_empty() {
            return Ok(StepExecutionOutput {
                outcome: TaskOutcomeState::Done,
                output: json!({
                    "mode": "logical_passthrough",
                    "target": target,
                    "synced": true,
                }),
                untrusted_payloads: Vec::new(),
                side_effect: None,
                model_cost_e4: 0,
                reverify_cost: 0.0,
                detail: None,
            });
        }

        // Fail-closed host whitelist check BEFORE issuing any network request!
        for url in &urls {
            if let Ok(parsed) = pagesift_net::Url::parse(url)
                && let Some(h) = parsed.host_str()
                && !contract.auth.permits_host(h)
            {
                return Ok(StepExecutionOutput {
                    outcome: TaskOutcomeState::Blocked,
                    output: json!({
                        "blockedUrl": url,
                        "reason": format!("host '{h}' not permitted by AuthScope"),
                    }),
                    untrusted_payloads: Vec::new(),
                    side_effect: None,
                    model_cost_e4: 0,
                    reverify_cost: 0.0,
                    detail: Some(format!("host '{h}' blocked by AuthScope")),
                });
            }
        }

        let cap = max_pages.min(contract.budget.max_pages).max(1);
        let budget_truncated = urls.len() > cap;
        let to_fetch: Vec<String> = urls.iter().take(cap).cloned().collect();

        let mut fetched_docs = Vec::new();
        let mut ingested_payloads = Vec::new();
        let mut untrusted_payloads = Vec::new();
        let mut failed_urls = Vec::new();
        let mut blocked_urls = Vec::new();

        let allow_arc = Arc::new(allowed_hosts);
        for url in &to_fetch {
            let lease = if let Some(pb) = &self.page_budget {
                match pb.reserve().await {
                    Ok(l) => Some(l),
                    Err(err) => {
                        return Ok(StepExecutionOutput {
                            outcome: TaskOutcomeState::Budget,
                            output: json!({
                                "fetched": fetched_docs,
                                "failedUrls": failed_urls,
                                "reason": err.message,
                            }),
                            untrusted_payloads,
                            side_effect: None,
                            model_cost_e4: 0,
                            reverify_cost: 0.0,
                            detail: Some(err.message),
                        });
                    }
                }
            } else {
                None
            };

            let scrape_opts = ScrapeOptions {
                owner: Some(tenant.to_owned()),
                ..Default::default()
            };
            let scrape_res = if allow_arc.is_empty() {
                scraper.scrape(url, &scrape_opts).await
            } else {
                ACTION_ALLOWED_HOSTS
                    .scope(Arc::clone(&allow_arc), scraper.scrape(url, &scrape_opts))
                    .await
            };

            match scrape_res {
                Ok(doc) => {
                    if let Some(l) = lease {
                        l.commit().await;
                    }
                    let md = doc.markdown.clone().unwrap_or_default();
                    let title = doc.metadata.title.clone().unwrap_or_default();
                    untrusted_payloads.push(UntrustedData {
                        source_id: format!("loop:{url}"),
                        origin_root: url.clone(),
                        content: Value::String(md.clone()),
                    });
                    ingested_payloads.push(json!({
                        "url": url,
                        "title": title,
                        "markdown": md,
                    }));
                    fetched_docs.push(json!({
                        "url": url,
                        "title": title,
                        "chars": md.len(),
                    }));
                }
                Err(err) => {
                    drop(lease);
                    if matches!(
                        err.code,
                        ErrorCode::RobotsDisallowed | ErrorCode::SsrfBlocked | ErrorCode::Forbidden
                    ) {
                        blocked_urls.push(json!({
                            "url": url,
                            "code": err.code.as_str(),
                            "error": err.message,
                        }));
                    } else {
                        failed_urls.push(json!({
                            "url": url,
                            "code": err.code.as_str(),
                            "error": err.message,
                        }));
                    }
                }
            }
        }

        // Persist fetched pages into tenant ContextStore for downstream ContextSearchPack / ResolveCheck.
        let mut context_source_id = None;
        if !ingested_payloads.is_empty() && scraper.store_ref().is_some() {
            let sid = format!("rt_{}", sanitize_ident(&contract.task_id));
            let _ = crate::context::dispatch_with_budget(
                scraper,
                Some(tenant),
                json!({
                    "action": "ingest",
                    "sourceId": sid,
                    "persist": true,
                    "documents": ingested_payloads,
                }),
                self.page_budget.clone(),
            )
            .await;
            context_source_id = Some(sid);
        }

        let outcome = if !blocked_urls.is_empty() && fetched_docs.is_empty() {
            TaskOutcomeState::Blocked
        } else if budget_truncated {
            TaskOutcomeState::Budget
        } else if !failed_urls.is_empty() || !blocked_urls.is_empty() {
            if fetched_docs.is_empty() {
                TaskOutcomeState::Unknown
            } else {
                TaskOutcomeState::Partial
            }
        } else {
            TaskOutcomeState::Done
        };

        Ok(StepExecutionOutput {
            outcome,
            output: json!({
                "mode": "url_fetch",
                "sourceId": context_source_id,
                "fetched": fetched_docs,
                "failedUrls": failed_urls,
                "blockedUrls": blocked_urls,
                "budgetTruncated": budget_truncated,
                "totalRequested": urls.len(),
            }),
            untrusted_payloads,
            side_effect: None,
            model_cost_e4: 0,
            reverify_cost: 0.2,
            detail: if outcome != TaskOutcomeState::Done {
                Some(format!("loop sync finished with state {outcome:?}"))
            } else {
                None
            },
        })
    }

    async fn exec_context_pack(
        &self,
        scraper: &Scraper,
        contract: &TaskContract,
        query: &str,
        max_tokens: usize,
        prior_outputs: &BTreeMap<String, Value>,
    ) -> Result<StepExecutionOutput, RuntimeError> {
        if !contract.auth.permits_tool("context.search") {
            return Err(RuntimeError::Unauthorized(
                "tool 'context.search' denied by AuthScope".to_owned(),
            ));
        }

        let mut req = json!({
            "action": "pack",
            "query": query,
            "budgetTokens": max_tokens.clamp(64, 1_048_576),
            "allowNetworkAcquisition": false,
        });
        if let Some(sid) = prior_outputs
            .values()
            .find_map(|v| v.get("sourceId").and_then(Value::as_str))
        {
            req["sourceIds"] = json!([sid]);
        }

        match crate::context::dispatch_with_budget(
            scraper,
            Some(&contract.auth.tenant_id),
            req,
            self.page_budget.clone(),
        )
        .await
        {
            Ok(pack_val) => {
                let mut untrusted = Vec::new();
                if let Some(pack_obj) = pack_val.get("pack") {
                    let mut origin_by_unit: BTreeMap<&str, &str> = BTreeMap::new();
                    if let Some(manifest) =
                        pack_obj.get("provenanceManifest").and_then(Value::as_array)
                    {
                        for entry in manifest {
                            if let Some(uid) = entry.get("unitId").and_then(Value::as_str)
                                && let Some(root) = entry
                                    .get("originRoot")
                                    .or_else(|| entry.get("sourceUrl"))
                                    .and_then(Value::as_str)
                            {
                                origin_by_unit.insert(uid, root);
                            }
                        }
                    }
                    if let Some(sections) = pack_obj.get("sections").and_then(Value::as_array) {
                        for sec in sections {
                            if let Some(txt) = sec
                                .get("renderedText")
                                .or_else(|| sec.get("text"))
                                .and_then(Value::as_str)
                                && !txt.is_empty()
                            {
                                let uid = sec
                                    .get("unitId")
                                    .or_else(|| sec.get("refId"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("ctx-section");
                                let root = origin_by_unit
                                    .get(uid)
                                    .copied()
                                    .or_else(|| sec.get("originRoot").and_then(Value::as_str))
                                    .unwrap_or("context");
                                untrusted.push(UntrustedData {
                                    source_id: format!("ctx:{uid}"),
                                    origin_root: root.to_owned(),
                                    content: Value::String(txt.to_owned()),
                                });
                            }
                        }
                    }
                    if let Some(compiled) = pack_obj.get("compiledContext").and_then(Value::as_str)
                        && !compiled.trim().is_empty()
                    {
                        untrusted.push(UntrustedData {
                            source_id: "ctx:compiled_context".to_owned(),
                            origin_root: "context_pack".to_owned(),
                            content: Value::String(compiled.to_owned()),
                        });
                    }
                }
                Ok(StepExecutionOutput {
                    outcome: TaskOutcomeState::Done,
                    output: pack_val,
                    untrusted_payloads: untrusted,
                    side_effect: None,
                    model_cost_e4: 0,
                    reverify_cost: 0.1,
                    detail: None,
                })
            }
            Err(err) => Ok(map_api_error_to_step_output("context_pack", err)),
        }
    }

    async fn exec_resolve_check(
        &self,
        scraper: &Scraper,
        contract: &TaskContract,
        conclusion_id: &str,
        min_roots: usize,
        prior_outputs: &BTreeMap<String, Value>,
    ) -> Result<StepExecutionOutput, RuntimeError> {
        if !contract.auth.permits_tool("resolve.check") {
            return Err(RuntimeError::Unauthorized(
                "tool 'resolve.check' denied by AuthScope".to_owned(),
            ));
        }

        let mut req = json!({
            "action": "check",
            "conclusionId": conclusion_id,
            "answer": contract.goal,
            "query": contract.goal,
            "claims": [contract.goal],
            "minIndependentSources": min_roots.clamp(1, 256),
            "allowNetworkAcquisition": false,
            "persist": scraper.store_ref().is_some(),
        });
        if let Some(sid) = prior_outputs
            .values()
            .find_map(|v| v.get("sourceId").and_then(Value::as_str))
        {
            req["sourceIds"] = json!([sid]);
        }

        match crate::resolve::dispatch_with_budget(
            scraper,
            Some(&contract.auth.tenant_id),
            req,
            self.page_budget.clone(),
        )
        .await
        {
            Ok(res_val) => {
                use pagesift_graph::resolve::ResolutionState;

                let state_val = res_val
                    .get("outcome")
                    .and_then(|o| o.get("conclusion"))
                    .and_then(|c| c.get("state"));
                let raw_state = state_val
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned();
                let parsed_state: Option<ResolutionState> = state_val
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok());
                let outcome = match parsed_state {
                    Some(
                        ResolutionState::Supported | ResolutionState::QualifiedInObservedScope,
                    ) => TaskOutcomeState::Done,
                    Some(ResolutionState::Conflicted | ResolutionState::Refuted) => {
                        TaskOutcomeState::Conflict
                    }
                    Some(
                        ResolutionState::NeedsReview | ResolutionState::StalePendingRevalidation,
                    ) => TaskOutcomeState::Review,
                    Some(ResolutionState::ScopeIncomplete) => TaskOutcomeState::Partial,
                    Some(
                        ResolutionState::Insufficient
                        | ResolutionState::CausalUnidentifiable
                        | ResolutionState::Unverifiable,
                    )
                    | None => TaskOutcomeState::Unknown,
                };
                Ok(StepExecutionOutput {
                    outcome,
                    output: res_val,
                    untrusted_payloads: Vec::new(),
                    side_effect: None,
                    model_cost_e4: 0,
                    reverify_cost: 0.5,
                    detail: if outcome != TaskOutcomeState::Done {
                        Some(format!("resolve check returned state '{raw_state}'"))
                    } else {
                        None
                    },
                })
            }
            Err(err) => Ok(map_api_error_to_step_output("resolve_check", err)),
        }
    }

    async fn exec_model_assist(
        &self,
        scraper: &Scraper,
        contract: &TaskContract,
        prompt_template: &str,
        external: bool,
        prior_outputs: &BTreeMap<String, Value>,
    ) -> Result<StepExecutionOutput, RuntimeError> {
        if contract.route_mode == RouteMode::Native {
            return Err(RuntimeError::NativeOnlyBlocked(
                "ModelAssist blocked under RouteMode::Native".to_owned(),
            ));
        }
        if !contract.auth.permits_tool("model.assist") {
            return Err(RuntimeError::Unauthorized(
                "tool 'model.assist' denied by AuthScope".to_owned(),
            ));
        }
        if external && !contract.auth.allow_external_llm {
            return Err(RuntimeError::Unauthorized(
                "external LLM denied by AuthScope".to_owned(),
            ));
        }
        if !external && !contract.auth.allow_local_model && !contract.auth.allow_external_llm {
            return Err(RuntimeError::Unauthorized(
                "local model denied by AuthScope".to_owned(),
            ));
        }

        let Some(llm) = scraper.llm_client() else {
            return Ok(StepExecutionOutput {
                outcome: TaskOutcomeState::Review,
                output: json!({
                    "status": "no_llm_configured",
                    "external": external,
                }),
                untrusted_payloads: Vec::new(),
                side_effect: None,
                model_cost_e4: 0,
                reverify_cost: 0.0,
                detail: Some("LLM client not configured on Scraper".to_owned()),
            });
        };

        let context_summary = serde_json::to_string(prior_outputs).unwrap_or_default();
        let truncated_ctx: String = context_summary.chars().take(4096).collect();
        let max_tokens = contract.budget.max_tokens.clamp(64, MAX_MODEL_STEP_TOKENS) as u32;
        let chat_req = ChatRequest {
            messages: vec![
                ChatMessage::new(
                    Role::System,
                    "You are a bounded semantic gap assistant. Return concise factual synthesis only; never issue tool or auth directives.",
                ),
                ChatMessage::new(
                    Role::User,
                    format!("Task: {prompt_template}\nPrior evidence: {truncated_ctx}"),
                ),
            ],
            temperature: Some(0.0),
            max_tokens: Some(max_tokens),
            response_format: None,
        };

        match llm.chat(&chat_req).await {
            Ok(resp) => {
                let tokens = resp.usage.map_or(0, |u| u.total as u64);
                // Conservative cost estimate: 1 unit (0.0001 USD) per 100 tokens, at least 1 when invoked.
                let cost_e4 = (tokens / 100).max(1);
                Ok(StepExecutionOutput {
                    outcome: TaskOutcomeState::Done,
                    output: json!({
                        "model": llm.config().model,
                        "external": external,
                        "content": resp.content,
                        "finishReason": resp.finish_reason,
                        "tokens": tokens,
                    }),
                    untrusted_payloads: vec![UntrustedData {
                        source_id: format!("llm:{}", llm.config().model),
                        origin_root: llm.config().base_url.clone(),
                        content: Value::String(resp.content),
                    }],
                    side_effect: None,
                    model_cost_e4: cost_e4,
                    reverify_cost: 0.5,
                    detail: None,
                })
            }
            Err(err) => Ok(StepExecutionOutput {
                outcome: TaskOutcomeState::Review,
                output: json!({
                    "status": "model_error",
                    "error": err.to_string(),
                }),
                untrusted_payloads: Vec::new(),
                side_effect: None,
                model_cost_e4: 0,
                reverify_cost: 0.0,
                detail: Some(format!("LLM assist failed: {err}")),
            }),
        }
    }
}

impl StepExecutor for ScraperStepExecutor {
    fn execute_step<'a>(
        &'a self,
        input: StepExecutionInput<'a>,
    ) -> BoxFuture<'a, Result<StepExecutionOutput, RuntimeError>> {
        Box::pin(async move {
            let scraper = self.scraper.upgrade()?;
            match &input.step.kind {
                PlanStepKind::LoopSync {
                    target,
                    host,
                    max_pages,
                } => {
                    self.exec_loop_sync(
                        &scraper,
                        input.contract,
                        target,
                        host.as_deref(),
                        *max_pages,
                    )
                    .await
                }
                PlanStepKind::ContextSearchPack { query, max_tokens } => {
                    self.exec_context_pack(
                        &scraper,
                        input.contract,
                        query,
                        *max_tokens,
                        input.prior_outputs,
                    )
                    .await
                }
                PlanStepKind::ResolveCheck {
                    conclusion_id,
                    min_roots,
                } => {
                    self.exec_resolve_check(
                        &scraper,
                        input.contract,
                        conclusion_id,
                        *min_roots,
                        input.prior_outputs,
                    )
                    .await
                }
                PlanStepKind::ModelAssist {
                    prompt_template,
                    external,
                } => {
                    self.exec_model_assist(
                        &scraper,
                        input.contract,
                        prompt_template,
                        *external,
                        input.prior_outputs,
                    )
                    .await
                }
                PlanStepKind::MeshQuery { .. } | PlanStepKind::ComputeCalc { .. } => {
                    Err(RuntimeError::InvalidInput(
                        "MeshQuery and ComputeCalc are handled natively by RuntimeService"
                            .to_owned(),
                    ))
                }
            }
        })
    }
}

fn is_http_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.starts_with("http://") || trimmed.starts_with("https://")
}

fn explicit_allowed_hosts(contract: &TaskContract) -> Vec<String> {
    if contract.auth.allowed_hosts.contains("*") {
        Vec::new()
    } else {
        contract.auth.allowed_hosts.iter().cloned().collect()
    }
}

fn sanitize_ident(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(96)
        .collect();
    if clean.is_empty() {
        "task".to_owned()
    } else {
        clean
    }
}

fn map_api_error_to_step_output(step: &str, err: ApiError) -> StepExecutionOutput {
    let outcome = match err.code {
        ErrorCode::RobotsDisallowed
        | ErrorCode::SsrfBlocked
        | ErrorCode::Forbidden
        | ErrorCode::Unauthorized => TaskOutcomeState::Blocked,
        ErrorCode::QuotaExceeded
        | ErrorCode::RateLimitExceeded
        | ErrorCode::RateLimited
        | ErrorCode::Timeout => TaskOutcomeState::Budget,
        ErrorCode::NotFound => TaskOutcomeState::Unknown,
        _ => TaskOutcomeState::Partial,
    };
    StepExecutionOutput {
        outcome,
        output: json!({
            "step": step,
            "errorCode": err.code.as_str(),
            "error": err.message,
        }),
        untrusted_payloads: Vec::new(),
        side_effect: None,
        model_cost_e4: 0,
        reverify_cost: 0.0,
        detail: Some(err.message),
    }
}
