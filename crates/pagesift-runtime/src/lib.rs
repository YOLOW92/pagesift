#![forbid(unsafe_code)]

//! PageSift 2.0 Runtime — Intelligent Information Task Execution Runtime.
//!
//! Built atop `pagesift-store` (`ns::RESOLVE = 15`, prefix `'w'`), `pagesift-graph`,
//! `pagesift-stat`, `pagesift-flow`, `pagesift-compute`, and optionally `pagesift-mesh`.
//! Standalone single-node capable with zero external LLM or network requirement.

pub mod compile;
mod compile_replan;
pub mod compose;
mod exec;
pub mod learn;
pub mod live;
mod live_resume;
pub mod route;
pub mod task;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use pagesift_compute::types::CalcRequest;
use pagesift_compute::{ComputeEngine, ComputeError, ComputeService};
use pagesift_mesh::MeshProvider;
use pagesift_store::Store;
use serde_json::Value;

use crate::compile::{DynamicCompiler, PartialRecompileResult, PlanStep, PlanStepKind, TaskPlan};
use crate::compose::{CompositePlan, CompositeTaskSpec, compose_and_persist};
use crate::learn::PlanExperienceTable;
use crate::live::{
    GenerationToken, LiveTaskState, PersistedPlanBundle, ResumeClaim, ResumeReport, SideEffectLog,
    cancel_task as live_cancel_task, claim_for_resume, commit_recompiled_plan_with_fence,
    create_and_claim_task, list_task_indices, load_live_state, load_plan_bundle,
    load_task_contract, pause_task as live_pause_task,
};
use crate::route::{RouteOutcome, RouteRequest, UntrustedData, route_step as policy_route_step};
use crate::task::{ExecutionPhase, TaskBudget, TaskContract, TaskOutcomeState};

// [策略] 输出摘要 SHA-256 截断长度 16 字节（32 个 hex 字符），与输入摘要对称
const OUTPUT_DIGEST_BYTES: usize = 16;
// [策略] 默认 Mesh 联邦查询最大节点数上限 4，避免未指定预算时无界广播
const DEFAULT_MESH_MAX_NODES: usize = 4;

/// Boxed future alias matching `pagesift-mesh` / `pagesift-api` without `async-trait`.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Unified error type for 2.0 Runtime operations.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("control plane violation (prompt injection / privilege escalation): {0}")]
    ControlPlaneViolation(String),
    #[error("stale generation fence for {task_id}: expected {expected}, got {actual}")]
    StaleGeneration {
        task_id: String,
        expected: u64,
        actual: u64,
    },
    #[error("dependency cycle in task composition: {0:?}")]
    CycleDetected(Vec<String>),
    #[error("privilege escalation rejected in composition: {0}")]
    PrivilegeEscalation(String),
    #[error("native-only constraint violated: {0}")]
    NativeOnlyBlocked(String),
    #[error("unauthorized tool or host: {0}")]
    Unauthorized(String),
    #[error("budget exhausted: {0}")]
    BudgetExhausted(String),
    #[error("invalid runtime input: {0}")]
    InvalidInput(String),
    #[error("runtime entity not found: {0}")]
    NotFound(String),
    #[error("mesh error: {0}")]
    Mesh(#[from] pagesift_mesh::MeshError),
    #[error("compute error: {0}")]
    Compute(#[from] ComputeError),
    #[error("store error: {0}")]
    Store(#[from] pagesift_store::Error),
}

/// Execution context passed to an optional pluggable [`StepExecutor`].
pub struct StepExecutionInput<'a> {
    pub contract: &'a TaskContract,
    pub step: &'a PlanStep,
    pub prior_outputs: &'a BTreeMap<String, Value>,
}

/// Output returned by [`StepExecutor::execute_step`].
#[derive(Debug, Clone)]
pub struct StepExecutionOutput {
    pub outcome: TaskOutcomeState,
    pub output: Value,
    pub untrusted_payloads: Vec<UntrustedData>,
    pub side_effect: Option<SideEffectLog>,
    pub model_cost_e4: u64,
    pub reverify_cost: f64,
    pub detail: Option<String>,
}

/// Optional step execution backend for Loop/Context/Resolve/Model operators.
pub trait StepExecutor: Send + Sync {
    /// Returns whether this executor handles the given step kind.
    ///
    /// By default, delegates `LoopSync`, `ContextSearchPack`, `ResolveCheck`, and `ModelAssist`
    /// while preserving [`RuntimeService`]'s built-in `MeshQuery` and `ComputeCalc` execution.
    fn handles_kind(&self, kind: &PlanStepKind) -> bool {
        matches!(
            kind,
            PlanStepKind::LoopSync { .. }
                | PlanStepKind::ContextSearchPack { .. }
                | PlanStepKind::ResolveCheck { .. }
                | PlanStepKind::ModelAssist { .. }
        )
    }

    fn execute_step<'a>(
        &'a self,
        input: StepExecutionInput<'a>,
    ) -> BoxFuture<'a, Result<StepExecutionOutput, RuntimeError>>;
}

/// Complete result of executing or resuming a task via [`RuntimeEngine`].
#[derive(Debug, Clone)]
pub struct TaskExecutionResult {
    pub task_id: String,
    pub tenant_id: String,
    pub plan: TaskPlan,
    pub state: LiveTaskState,
    pub used_mature_template: Option<String>,
    pub executed_step_ids: Vec<String>,
    pub skipped_completed_step_ids: Vec<String>,
    pub step_outputs: BTreeMap<String, Value>,
}

/// Core 2.0 Runtime service interface.
pub trait RuntimeEngine: Send + Sync {
    fn submit_task<'a>(
        &'a self,
        contract: TaskContract,
    ) -> BoxFuture<'a, Result<TaskExecutionResult, RuntimeError>>;

    fn compile_plan(&self, contract: &TaskContract) -> Result<TaskPlan, RuntimeError>;

    fn route_step(
        &self,
        contract: &TaskContract,
        req: &RouteRequest,
    ) -> Result<RouteOutcome, RuntimeError>;

    fn pause_task(&self, tenant_id: &str, task_id: &str) -> Result<LiveTaskState, RuntimeError>;

    fn cancel_task(&self, tenant_id: &str, task_id: &str) -> Result<LiveTaskState, RuntimeError>;

    fn resume_pending_tasks<'a>(&'a self) -> BoxFuture<'a, Result<ResumeReport, RuntimeError>>;

    fn compose_tasks(&self, spec: &CompositeTaskSpec) -> Result<CompositePlan, RuntimeError>;
}

/// Persistent, generation-fenced, standalone-capable 2.0 Runtime service.
pub struct RuntimeService {
    store: Arc<Store>,
    mesh: Option<Arc<dyn MeshProvider>>,
    compute: Option<Arc<dyn ComputeEngine>>,
    step_executor: Option<Arc<dyn StepExecutor>>,
    calc_requests: Mutex<BTreeMap<String, CalcRequest>>,
    tenant_locks: Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
}

impl RuntimeService {
    /// Construct a standalone single-node `RuntimeService` with zero Mesh or external LLM dependency.
    pub fn new(store: Arc<Store>) -> Result<Self, RuntimeError> {
        let compute: Arc<dyn ComputeEngine> =
            Arc::new(ComputeService::new(Arc::clone(&store), None)?);
        Ok(Self {
            store,
            mesh: None,
            compute: Some(compute),
            step_executor: None,
            calc_requests: Mutex::new(BTreeMap::new()),
            tenant_locks: Mutex::new(BTreeMap::new()),
        })
    }

    /// Construct a `RuntimeService` wired to optional [`MeshProvider`] and [`ComputeEngine`].
    pub fn with_engines(
        store: Arc<Store>,
        mesh: Option<Arc<dyn MeshProvider>>,
        compute: Option<Arc<dyn ComputeEngine>>,
    ) -> Self {
        Self {
            store,
            mesh,
            compute,
            step_executor: None,
            calc_requests: Mutex::new(BTreeMap::new()),
            tenant_locks: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn with_step_executor(mut self, exec: Arc<dyn StepExecutor>) -> Self {
        self.step_executor = Some(exec);
        self
    }

    /// Register a concrete [`CalcRequest`] bound to `calc_id` for [`PlanStepKind::ComputeCalc`].
    pub fn register_calc_request(&self, calc_id: impl Into<String>, req: CalcRequest) {
        let mut guard = self.calc_requests.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(calc_id.into(), req);
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    pub fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64)
    }

    fn tenant_lock(&self, tenant_id: &str) -> Arc<Mutex<()>> {
        let mut guard = self.tenant_locks.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .entry(tenant_id.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub fn register_tenant(&self, tenant_id: &str) -> Result<(), RuntimeError> {
        if tenant_id.is_empty() {
            return Ok(());
        }
        let root_rt = self.store.runtime();
        root_rt.put_raw("widx", &["tenants", tenant_id], b"1")?;
        Ok(())
    }

    /// Create and claim a persistent task under `RuntimeService`, registering its tenant for restart recovery.
    pub fn create_and_claim(
        &self,
        contract: &TaskContract,
        plan: &TaskPlan,
        initial_phase: ExecutionPhase,
        initial_outcome: TaskOutcomeState,
    ) -> Result<(LiveTaskState, GenerationToken), RuntimeError> {
        self.register_tenant(&contract.auth.tenant_id)?;
        let lock = self.tenant_lock(&contract.auth.tenant_id);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let rt = self.store.runtime_for(Some(&contract.auth.tenant_id));
        create_and_claim_task(
            &rt,
            contract,
            plan,
            initial_phase,
            initial_outcome,
            Self::now_ms(),
        )
    }

    fn registered_tenants(&self) -> Result<Vec<String>, RuntimeError> {
        let root_rt = self.store.runtime();
        let parts = root_rt.list_parts("widx", &["tenants"])?;
        let mut tenants = Vec::new();
        for part in parts {
            if part.len() == 2
                && let Some(t) = part.get(1)
            {
                tenants.push(t.clone());
            }
        }
        Ok(tenants)
    }

    pub fn get_live_state(
        &self,
        tenant_id: &str,
        task_id: &str,
    ) -> Result<Option<LiveTaskState>, RuntimeError> {
        let rt = self.store.runtime_for(Some(tenant_id));
        load_live_state(&rt, task_id)
    }

    pub fn get_plan_bundle(
        &self,
        tenant_id: &str,
        task_id: &str,
    ) -> Result<Option<PersistedPlanBundle>, RuntimeError> {
        let rt = self.store.runtime_for(Some(tenant_id));
        load_plan_bundle(&rt, task_id)
    }

    /// Resume pending/executing/interrupted tasks strictly within a single `tenant_id`,
    /// optionally scoped to a single `task_id`. Never touches or discloses tasks belonging to
    /// any other tenant.
    pub async fn resume_tenant_tasks(
        &self,
        tenant_id: &str,
        task_id: Option<&str>,
    ) -> Result<ResumeReport, RuntimeError> {
        let tenant = tenant_id.trim();
        if tenant.is_empty() {
            return Err(RuntimeError::InvalidInput(
                "tenant_id must not be empty".to_owned(),
            ));
        }
        let target_tid = task_id.map(str::trim).filter(|s| !s.is_empty());
        let mut report = ResumeReport::default();
        self.resume_for_scope(Some(tenant), target_tid, &mut report)
            .await?;
        Ok(report)
    }

    async fn resume_for_scope(
        &self,
        tenant: Option<&str>,
        target_task_id: Option<&str>,
        report: &mut ResumeReport,
    ) -> Result<(), RuntimeError> {
        let entries = {
            let rt = self.store.runtime_for(tenant);
            list_task_indices(&rt)?
        };
        if let Some(tid) = target_task_id
            && !entries.iter().any(|e| e.task_id == tid)
        {
            return Err(RuntimeError::NotFound(format!("task '{tid}' not found")));
        }
        for entry in entries {
            if let Some(tid) = target_task_id
                && entry.task_id != tid
            {
                continue;
            }
            if entry.phase == ExecutionPhase::Cancelled {
                report.skipped_cancelled_ids.push(entry.task_id);
                continue;
            }
            if !entry.phase.is_resumable_on_restart() {
                report.skipped_paused_or_finished_ids.push(entry.task_id);
                continue;
            }
            let claim = {
                let rt = self.store.runtime_for(tenant);
                claim_for_resume(&rt, &entry.task_id, Self::now_ms())?
            };
            match claim {
                ResumeClaim::Claimed {
                    contract,
                    bundle,
                    state,
                    token,
                } => {
                    let _res = self
                        .execute_plan_from_state(
                            &contract,
                            &bundle.plan,
                            &bundle.completed_snapshots,
                            *state,
                            token,
                        )
                        .await?;
                    report.resumed_task_ids.push(entry.task_id);
                }
                ResumeClaim::NeedsReviewUncertain {
                    task_id,
                    uncertain_keys,
                } => {
                    report
                        .review_required_uncertain_effects
                        .push((task_id, uncertain_keys));
                }
                ResumeClaim::Skipped => {
                    report.skipped_paused_or_finished_ids.push(entry.task_id);
                }
            }
        }
        Ok(())
    }

    /// Trigger partial recompile on a persisted task while preserving valid completed snapshots.
    pub fn partial_recompile_task(
        &self,
        tenant_id: &str,
        task_id: &str,
        failed_step_id: &str,
        failure_reason: &str,
        new_budget: Option<&TaskBudget>,
    ) -> Result<PartialRecompileResult, RuntimeError> {
        self.register_tenant(tenant_id)?;
        let lock = self.tenant_lock(tenant_id);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let rt = self.store.runtime_for(Some(tenant_id));
        let contract = load_task_contract(&rt, task_id)?
            .ok_or_else(|| RuntimeError::NotFound(format!("task '{task_id}' not found")))?;
        let bundle = load_plan_bundle(&rt, task_id)?
            .ok_or_else(|| RuntimeError::NotFound(format!("plan for '{task_id}' not found")))?;
        let state = load_live_state(&rt, task_id)?
            .ok_or_else(|| RuntimeError::NotFound(format!("state for '{task_id}' not found")))?;
        let res = DynamicCompiler::partial_recompile(
            &contract,
            &bundle.plan,
            &bundle.completed_snapshots,
            failed_step_id,
            failure_reason,
            new_budget,
        )?;
        let token = GenerationToken {
            task_id: task_id.to_owned(),
            instance_id: state.instance_id,
            generation: state.generation,
        };
        let new_bundle = PersistedPlanBundle {
            plan: res.plan.clone(),
            completed_snapshots: res.preserved_snapshots.clone(),
        };
        let _ = commit_recompiled_plan_with_fence(&rt, &token, &new_bundle, Self::now_ms())?;
        Ok(res)
    }
}

impl RuntimeEngine for RuntimeService {
    fn submit_task<'a>(
        &'a self,
        contract: TaskContract,
    ) -> BoxFuture<'a, Result<TaskExecutionResult, RuntimeError>> {
        Box::pin(async move {
            self.register_tenant(&contract.auth.tenant_id)?;
            let sig = contract.goal_signature_hash();
            let mature_template = {
                let rt = self.store.runtime_for(Some(&contract.auth.tenant_id));
                PlanExperienceTable::lookup_mature_template(&rt, &sig, contract.route_mode)?
            };
            let plan = DynamicCompiler::compile(&contract, mature_template.as_ref())?;
            let (state, token) = {
                let lock = self.tenant_lock(&contract.auth.tenant_id);
                let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
                let rt = self.store.runtime_for(Some(&contract.auth.tenant_id));
                create_and_claim_task(
                    &rt,
                    &contract,
                    &plan,
                    ExecutionPhase::Executing,
                    TaskOutcomeState::Waiting,
                    Self::now_ms(),
                )?
            };
            self.execute_plan_from_state(&contract, &plan, &[], state, token)
                .await
        })
    }

    fn compile_plan(&self, contract: &TaskContract) -> Result<TaskPlan, RuntimeError> {
        let sig = contract.goal_signature_hash();
        let rt = self.store.runtime_for(Some(&contract.auth.tenant_id));
        let mature_template =
            PlanExperienceTable::lookup_mature_template(&rt, &sig, contract.route_mode)?;
        DynamicCompiler::compile(contract, mature_template.as_ref())
    }

    fn route_step(
        &self,
        contract: &TaskContract,
        req: &RouteRequest,
    ) -> Result<RouteOutcome, RuntimeError> {
        policy_route_step(contract, req)
    }

    fn pause_task(&self, tenant_id: &str, task_id: &str) -> Result<LiveTaskState, RuntimeError> {
        let lock = self.tenant_lock(tenant_id);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let rt = self.store.runtime_for(Some(tenant_id));
        live_pause_task(&rt, task_id, Self::now_ms())
    }

    fn cancel_task(&self, tenant_id: &str, task_id: &str) -> Result<LiveTaskState, RuntimeError> {
        let lock = self.tenant_lock(tenant_id);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let rt = self.store.runtime_for(Some(tenant_id));
        live_cancel_task(&rt, task_id, Self::now_ms())
    }

    fn resume_pending_tasks<'a>(&'a self) -> BoxFuture<'a, Result<ResumeReport, RuntimeError>> {
        Box::pin(async move {
            let mut report = ResumeReport::default();
            let mut tenants: Vec<Option<String>> = vec![None];
            for t in self.registered_tenants()? {
                tenants.push(Some(t));
            }
            for tenant in tenants {
                self.resume_for_scope(tenant.as_deref(), None, &mut report)
                    .await?;
            }
            Ok(report)
        })
    }

    fn compose_tasks(&self, spec: &CompositeTaskSpec) -> Result<CompositePlan, RuntimeError> {
        let tenant = &spec.parent_contract.auth.tenant_id;
        self.register_tenant(tenant)?;
        let lock = self.tenant_lock(tenant);
        let _g = lock.lock().unwrap_or_else(|e| e.into_inner());
        let rt = self.store.runtime_for(Some(tenant));
        compose_and_persist(&rt, spec, Self::now_ms())
    }
}
