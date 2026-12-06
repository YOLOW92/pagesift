#![forbid(unsafe_code)]

//! `pagesift-compute` (1.9 Compute): Evidence-native analytical computation engine.
//!
//! Operates standalone with zero `pagesift-mesh` dependency while optionally accepting
//! a decoupled [`MeshFactsFetcher`] callback when federated inputs are desired.
//! All persistent state is isolated in `pagesift-store` `ns = 15` (`k*` tags).

pub mod align;
pub mod calc;
mod calc_ops;
pub mod recipe;
pub mod run_learn;
pub mod scenario;
pub mod types;
pub mod update;

#[cfg(test)]
mod compute_tests;

use std::sync::{Arc, RwLock};

use pagesift_flow::ExecutionBudget;
use pagesift_store::Store;
use thiserror::Error;

use crate::align::{AlignIssue, AlignReport, run_align_checks};
use crate::calc::{evaluate_calc, load_calc_artifact, persist_calc_artifact};
use crate::recipe::{CalcRecipe, RecipeRef, load_recipe, save_recipe_and_mark_dirty};
use crate::run_learn::{LearnState, RunComputeRequest, execute_delegated_run, load_learn_state};
use crate::scenario::{ScenarioRequest, ScenarioResult, evaluate_scenario, load_scenario};
use crate::types::{AlignedInputSeries, CalcArtifact, CalcOp, CalcRequest};
use crate::update::{ComputeDag, ComputeInputDelta, UpdateOutcome, load_dag};

/// Errors produced by `pagesift-compute`.
#[derive(Debug, Error)]
pub enum ComputeError {
    #[error("zero or negative denominator in {op}: value={denom}")]
    ZeroDenominator { op: String, denom: f64 },
    #[error("missing value at {0}")]
    MissingValue(String),
    #[error("incompatible units: {left:?} vs {right:?}")]
    IncompatibleUnit {
        left: types::ComputeUnit,
        right: types::ComputeUnit,
    },
    #[error("alignment blocked: {0:?}")]
    AlignBlocked(Vec<AlignIssue>),
    #[error("incomplete series: {0}")]
    IncompleteSeries(String),
    #[error("non-finite result produced in {0}")]
    NonFiniteResult(String),
    #[error("dependency cycle detected involving {0}")]
    CycleDetected(String),
    #[error("incremental vs full mismatch: delta={delta} > tol={tol}")]
    IncrementalMismatch { delta: f64, tol: f64 },
    #[error("scenario isolation violation: {0}")]
    ScenarioIsolationViolation(String),
    #[error("recipe not found: {0}")]
    RecipeNotFound(String),
    #[error("execution budget exceeded: {0}")]
    BudgetExceeded(String),
    #[error("invalid compute input: {0}")]
    InvalidInput(String),
    #[error("store error: {0}")]
    Store(#[from] pagesift_store::Error),
}

/// Optional decoupled callback trait allowing callers (e.g. 2.0 Runtime) to supply
/// federated inputs without coupling `pagesift-compute` to `pagesift-mesh`.
pub trait MeshFactsFetcher: Send + Sync {
    fn fetch_aligned_series(
        &self,
        tenant: Option<&str>,
        series_keys: &[String],
        budget: &ExecutionBudget,
    ) -> Result<Vec<AlignedInputSeries>, ComputeError>;
}

/// Unified interface for 1.9 Compute operations.
pub trait ComputeEngine: Send + Sync {
    fn align_check(
        &self,
        inputs: &[AlignedInputSeries],
        op: &CalcOp,
    ) -> Result<AlignReport, ComputeError>;

    fn eval_calc(&self, req: &CalcRequest) -> Result<CalcArtifact, ComputeError>;

    fn incremental_update(
        &self,
        delta: ComputeInputDelta,
        verify_against_full: bool,
    ) -> Result<UpdateOutcome, ComputeError>;

    fn run_scenario(&self, req: &ScenarioRequest) -> Result<ScenarioResult, ComputeError>;

    fn save_recipe(&self, recipe: CalcRecipe) -> Result<RecipeRef, ComputeError>;

    fn run_delegated(&self, req: &RunComputeRequest) -> Result<CalcArtifact, ComputeError>;
}

/// Thread-safe persistent implementation of [`ComputeEngine`] backed by `pagesift_store::Store`.
pub struct ComputeService {
    store: Arc<Store>,
    tenant: Option<String>,
    fetcher: Option<Arc<dyn MeshFactsFetcher>>,
    dag: RwLock<ComputeDag>,
}

impl ComputeService {
    /// Create a standalone zero-Mesh `ComputeService`, loading any persisted `ComputeDag` from `kdep`.
    pub fn new(store: Arc<Store>, tenant: Option<String>) -> Result<Self, ComputeError> {
        let cs = store.compute_for(tenant.as_deref());
        let dag = load_dag(&cs)?;
        Ok(Self {
            store,
            tenant,
            fetcher: None,
            dag: RwLock::new(dag),
        })
    }

    /// Create a `ComputeService` with an optional decoupled [`MeshFactsFetcher`].
    pub fn with_fetcher(
        store: Arc<Store>,
        tenant: Option<String>,
        fetcher: Arc<dyn MeshFactsFetcher>,
    ) -> Result<Self, ComputeError> {
        let mut svc = Self::new(store, tenant)?;
        svc.fetcher = Some(fetcher);
        Ok(svc)
    }

    pub fn tenant(&self) -> Option<&str> {
        self.tenant.as_deref()
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    /// Execute a read/write closure against the in-memory & persisted `ComputeDag`.
    pub fn with_dag_mut<F, R>(&self, f: F) -> Result<R, ComputeError>
    where
        F: FnOnce(&mut ComputeDag) -> Result<R, ComputeError>,
    {
        let mut guard = self
            .dag
            .write()
            .map_err(|_| ComputeError::InvalidInput("ComputeDag lock poisoned".to_owned()))?;
        let out = f(&mut guard)?;
        let cs = self.store.compute_for(self.tenant.as_deref());
        update::persist_dag(&cs, &guard)?;
        Ok(out)
    }

    pub fn get_calc(&self, calc_id: &str) -> Result<Option<CalcArtifact>, ComputeError> {
        let cs = self.store.compute_for(self.tenant.as_deref());
        load_calc_artifact(&cs, calc_id)
    }

    pub fn get_scenario(&self, scenario_id: &str) -> Result<Option<ScenarioResult>, ComputeError> {
        let cs = self.store.compute_for(self.tenant.as_deref());
        load_scenario(&cs, scenario_id)
    }

    pub fn get_recipe(
        &self,
        recipe_id: &str,
        version: Option<u64>,
    ) -> Result<Option<CalcRecipe>, ComputeError> {
        let cs = self.store.compute_for(self.tenant.as_deref());
        load_recipe(&cs, recipe_id, version)
    }

    pub fn get_learn_state(&self, scope_id: &str) -> Result<Option<LearnState>, ComputeError> {
        let cs = self.store.compute_for(self.tenant.as_deref());
        load_learn_state(&cs, scope_id)
    }

    /// Run a delegated calculation and return both the artifact and updated `LearnState`.
    pub fn run_delegated_with_learn(
        &self,
        req: &RunComputeRequest,
    ) -> Result<(CalcArtifact, LearnState), ComputeError> {
        let cs = self.store.compute_for(self.tenant.as_deref());
        execute_delegated_run(&cs, self.fetcher.as_deref(), req)
    }
}

impl ComputeEngine for ComputeService {
    fn align_check(
        &self,
        inputs: &[AlignedInputSeries],
        op: &CalcOp,
    ) -> Result<AlignReport, ComputeError> {
        Ok(run_align_checks(inputs, op))
    }

    fn eval_calc(&self, req: &CalcRequest) -> Result<CalcArtifact, ComputeError> {
        let mut artifact = evaluate_calc(req)?;
        let cs = self.store.compute_for(self.tenant.as_deref());
        persist_calc_artifact(&cs, &mut artifact)?;
        Ok(artifact)
    }

    fn incremental_update(
        &self,
        delta: ComputeInputDelta,
        verify_against_full: bool,
    ) -> Result<UpdateOutcome, ComputeError> {
        let mut guard = self
            .dag
            .write()
            .map_err(|_| ComputeError::InvalidInput("ComputeDag lock poisoned".to_owned()))?;
        guard.apply_delta(&delta)?;
        let cs = self.store.compute_for(self.tenant.as_deref());
        guard.evaluate_dag(verify_against_full, Some(&cs))
    }

    fn run_scenario(&self, req: &ScenarioRequest) -> Result<ScenarioResult, ComputeError> {
        let cs = self.store.compute_for(self.tenant.as_deref());
        evaluate_scenario(req, Some(&cs))
    }

    fn save_recipe(&self, recipe: CalcRecipe) -> Result<RecipeRef, ComputeError> {
        let mut guard = self
            .dag
            .write()
            .map_err(|_| ComputeError::InvalidInput("ComputeDag lock poisoned".to_owned()))?;
        let cs = self.store.compute_for(self.tenant.as_deref());
        let rref = save_recipe_and_mark_dirty(&cs, recipe, &mut guard)?;
        update::persist_dag(&cs, &guard)?;
        Ok(rref)
    }

    fn run_delegated(&self, req: &RunComputeRequest) -> Result<CalcArtifact, ComputeError> {
        let (art, _) = self.run_delegated_with_learn(req)?;
        Ok(art)
    }
}
