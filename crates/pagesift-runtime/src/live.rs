//! Persistent first-class live task state machine (`widx`, `wtsk`, `wpln`, `wliv`, `wgen`),
//! restart recovery from [`CompletedStepSnapshot`], generation fencing against ABA writes and
//! post-cancel resurrection, and [`SideEffectLog`] uncertainty tracking.

use pagesift_store::{CasOutcome, RuntimeStore, StoreWriteOp};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::RuntimeError;
use crate::compile::{CompletedStepSnapshot, TaskPlan};
pub use crate::live_resume::{ResumeClaim, ResumeReport, claim_for_resume};
use crate::task::{CompletionCoverage, ExecutionPhase, TaskContract, TaskOutcomeState};

/// Generation-fenced lease token held by an active worker instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerationToken {
    pub task_id: String,
    pub instance_id: String,
    pub generation: u64,
}

/// Delivery state of an external side effect (HTTP webhook / remote Mesh mutation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SideEffectState {
    Prepared,
    Dispatched,
    Uncertain,
}

/// Persistent idempotency log entry for external side effects (`wliv`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SideEffectLog {
    pub idempotency_key: String,
    pub target: String,
    pub state: SideEffectState,
    pub recorded_at_ms: u64,
    pub detail: String,
}

/// Compact task index record stored under `widx\x1f{task_id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskIndexEntry {
    pub task_id: String,
    pub tenant_id: String,
    pub phase: ExecutionPhase,
    pub outcome_state: TaskOutcomeState,
    pub continuous: bool,
    pub updated_at_ms: u64,
}

/// Persisted plan and completed-step snapshot bundle stored under `wpln\x1f{task_id}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedPlanBundle {
    pub plan: TaskPlan,
    pub completed_snapshots: Vec<CompletedStepSnapshot>,
}

/// Persistent runtime execution state stored under `wliv\x1f{task_id}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveTaskState {
    pub task_id: String,
    pub tenant_id: String,
    pub instance_id: String,
    pub generation: u64,
    pub phase: ExecutionPhase,
    pub outcome_state: TaskOutcomeState,
    pub coverage: CompletionCoverage,
    #[serde(default)]
    pub side_effects: Vec<SideEffectLog>,
    #[serde(default)]
    pub last_error: Option<String>,
    pub iteration_count: u32,
    pub updated_at_ms: u64,
}

/// Create and atomically claim a new persistent task with `generation = 1` via `wgen` CAS.
pub fn create_and_claim_task(
    store: &RuntimeStore<'_>,
    contract: &TaskContract,
    plan: &TaskPlan,
    initial_phase: ExecutionPhase,
    initial_outcome: TaskOutcomeState,
    now_ms: u64,
) -> Result<(LiveTaskState, GenerationToken), RuntimeError> {
    let instance_id = Uuid::new_v4().to_string();
    let expected_parts: std::collections::BTreeSet<String> =
        if contract.acceptance.expected_outputs.is_empty() {
            plan.steps.iter().map(|s| s.step_id.clone()).collect()
        } else {
            contract.acceptance.expected_outputs.clone()
        };
    let coverage = CompletionCoverage {
        completed_parts: std::collections::BTreeSet::new(),
        expected_parts,
        unsatisfied_conditions: Vec::new(),
    };

    let state = LiveTaskState {
        task_id: contract.task_id.clone(),
        tenant_id: contract.auth.tenant_id.clone(),
        instance_id: instance_id.clone(),
        generation: 1,
        phase: initial_phase,
        outcome_state: initial_outcome,
        coverage,
        side_effects: Vec::new(),
        last_error: None,
        iteration_count: 1,
        updated_at_ms: now_ms,
    };
    let index = TaskIndexEntry {
        task_id: contract.task_id.clone(),
        tenant_id: contract.auth.tenant_id.clone(),
        phase: initial_phase,
        outcome_state: initial_outcome,
        continuous: contract.continuous,
        updated_at_ms: now_ms,
    };
    let bundle = PersistedPlanBundle {
        plan: plan.clone(),
        completed_snapshots: Vec::new(),
    };

    let idx_bytes = serde_json::to_vec(&index)
        .map_err(|e| RuntimeError::InvalidInput(format!("encode widx: {e}")))?;
    let tsk_bytes = serde_json::to_vec(contract)
        .map_err(|e| RuntimeError::InvalidInput(format!("encode wtsk: {e}")))?;
    let pln_bytes = serde_json::to_vec(&bundle)
        .map_err(|e| RuntimeError::InvalidInput(format!("encode wpln: {e}")))?;
    let liv_bytes = serde_json::to_vec(&state)
        .map_err(|e| RuntimeError::InvalidInput(format!("encode wliv: {e}")))?;

    let ops = [
        StoreWriteOp::Put {
            tag: "widx".to_owned(),
            parts: vec![contract.task_id.clone()],
            payload: idx_bytes,
        },
        StoreWriteOp::Put {
            tag: "wtsk".to_owned(),
            parts: vec![contract.task_id.clone()],
            payload: tsk_bytes,
        },
        StoreWriteOp::Put {
            tag: "wpln".to_owned(),
            parts: vec![contract.task_id.clone()],
            payload: pln_bytes,
        },
        StoreWriteOp::Put {
            tag: "wliv".to_owned(),
            parts: vec![contract.task_id.clone()],
            payload: liv_bytes,
        },
    ];

    match store.cas_put_with_generation(
        "wgen",
        &[&contract.task_id],
        None,
        0,
        &instance_id,
        &ops,
    )? {
        CasOutcome::Committed { new_generation } => {
            let mut final_state = state;
            final_state.generation = new_generation;
            let token = GenerationToken {
                task_id: contract.task_id.clone(),
                instance_id,
                generation: new_generation,
            };
            Ok((final_state, token))
        }
        CasOutcome::Stale {
            current_generation, ..
        } => Err(RuntimeError::StaleGeneration {
            task_id: contract.task_id.clone(),
            expected: 0,
            actual: current_generation.unwrap_or(0),
        }),
    }
}

/// Delete all persisted records for `task_id` (used when retiring/replacing a task slot;
/// recreated tasks always receive a fresh `Uuid` `instance_id` preventing ABA collisions).
pub fn delete_task_record(store: &RuntimeStore<'_>, task_id: &str) -> Result<(), RuntimeError> {
    store.commit_batch(&[
        StoreWriteOp::Delete {
            tag: "wgen".to_owned(),
            parts: vec![task_id.to_owned()],
        },
        StoreWriteOp::Delete {
            tag: "widx".to_owned(),
            parts: vec![task_id.to_owned()],
        },
        StoreWriteOp::Delete {
            tag: "wtsk".to_owned(),
            parts: vec![task_id.to_owned()],
        },
        StoreWriteOp::Delete {
            tag: "wpln".to_owned(),
            parts: vec![task_id.to_owned()],
        },
        StoreWriteOp::Delete {
            tag: "wliv".to_owned(),
            parts: vec![task_id.to_owned()],
        },
    ])?;
    Ok(())
}

/// Atomically persist a step snapshot and state transition under generation fence `token`.
/// Rejects stale/cancelled/ABA-recreated writers with [`RuntimeError::StaleGeneration`].
#[allow(clippy::too_many_arguments)]
pub fn commit_step_with_fence(
    store: &RuntimeStore<'_>,
    token: &GenerationToken,
    snapshot: Option<CompletedStepSnapshot>,
    next_phase: ExecutionPhase,
    next_outcome: TaskOutcomeState,
    coverage: CompletionCoverage,
    side_effect: Option<SideEffectLog>,
    last_error: Option<String>,
    now_ms: u64,
) -> Result<(LiveTaskState, GenerationToken), RuntimeError> {
    let mut state =
        load_live_state(store, &token.task_id)?.ok_or_else(|| RuntimeError::StaleGeneration {
            task_id: token.task_id.clone(),
            expected: token.generation,
            actual: 0,
        })?;
    if state.phase == ExecutionPhase::Cancelled {
        return Err(RuntimeError::StaleGeneration {
            task_id: token.task_id.clone(),
            expected: token.generation,
            actual: state.generation,
        });
    }
    if state.instance_id != token.instance_id || state.generation != token.generation {
        return Err(RuntimeError::StaleGeneration {
            task_id: token.task_id.clone(),
            expected: token.generation,
            actual: state.generation,
        });
    }

    let mut bundle = load_plan_bundle(store, &token.task_id)?.ok_or_else(|| {
        RuntimeError::InvalidInput(format!("missing wpln for '{}'", token.task_id))
    })?;
    if let Some(snap) = snapshot {
        if let Some(existing) = bundle
            .completed_snapshots
            .iter_mut()
            .find(|s| s.step_id == snap.step_id)
        {
            *existing = snap;
        } else {
            bundle.completed_snapshots.push(snap);
        }
    }
    if let Some(eff) = side_effect {
        if let Some(existing) = state
            .side_effects
            .iter_mut()
            .find(|e| e.idempotency_key == eff.idempotency_key)
        {
            *existing = eff;
        } else {
            state.side_effects.push(eff);
        }
    }

    state.phase = next_phase;
    state.outcome_state = next_outcome;
    state.coverage = coverage;
    state.last_error = last_error;
    state.updated_at_ms = now_ms;
    let prospective_gen = token.generation.saturating_add(1);
    state.generation = prospective_gen;

    let index = TaskIndexEntry {
        task_id: state.task_id.clone(),
        tenant_id: state.tenant_id.clone(),
        phase: state.phase,
        outcome_state: state.outcome_state,
        continuous: load_task_contract(store, &state.task_id)?.is_some_and(|c| c.continuous),
        updated_at_ms: now_ms,
    };

    let idx_bytes = serde_json::to_vec(&index)
        .map_err(|e| RuntimeError::InvalidInput(format!("encode widx: {e}")))?;
    let pln_bytes = serde_json::to_vec(&bundle)
        .map_err(|e| RuntimeError::InvalidInput(format!("encode wpln: {e}")))?;
    let liv_bytes = serde_json::to_vec(&state)
        .map_err(|e| RuntimeError::InvalidInput(format!("encode wliv: {e}")))?;

    let ops = [
        StoreWriteOp::Put {
            tag: "widx".to_owned(),
            parts: vec![state.task_id.clone()],
            payload: idx_bytes,
        },
        StoreWriteOp::Put {
            tag: "wpln".to_owned(),
            parts: vec![state.task_id.clone()],
            payload: pln_bytes,
        },
        StoreWriteOp::Put {
            tag: "wliv".to_owned(),
            parts: vec![state.task_id.clone()],
            payload: liv_bytes,
        },
    ];

    match store.cas_put_with_generation(
        "wgen",
        &[&token.task_id],
        Some(&token.instance_id),
        token.generation,
        &token.instance_id,
        &ops,
    )? {
        CasOutcome::Committed { new_generation } => {
            state.generation = new_generation;
            let next_token = GenerationToken {
                task_id: token.task_id.clone(),
                instance_id: token.instance_id.clone(),
                generation: new_generation,
            };
            Ok((state, next_token))
        }
        CasOutcome::Stale {
            current_generation, ..
        } => Err(RuntimeError::StaleGeneration {
            task_id: token.task_id.clone(),
            expected: token.generation,
            actual: current_generation.unwrap_or(0),
        }),
    }
}

/// Update `wpln` after a partial recompile while fencing against stale workers.
pub fn commit_recompiled_plan_with_fence(
    store: &RuntimeStore<'_>,
    token: &GenerationToken,
    bundle: &PersistedPlanBundle,
    now_ms: u64,
) -> Result<(LiveTaskState, GenerationToken), RuntimeError> {
    let mut state =
        load_live_state(store, &token.task_id)?.ok_or_else(|| RuntimeError::StaleGeneration {
            task_id: token.task_id.clone(),
            expected: token.generation,
            actual: 0,
        })?;
    if state.phase == ExecutionPhase::Cancelled
        || state.instance_id != token.instance_id
        || state.generation != token.generation
    {
        return Err(RuntimeError::StaleGeneration {
            task_id: token.task_id.clone(),
            expected: token.generation,
            actual: state.generation,
        });
    }
    state.generation = token.generation.saturating_add(1);
    state.phase = ExecutionPhase::Compiling;
    state.updated_at_ms = now_ms;

    let index = TaskIndexEntry {
        task_id: state.task_id.clone(),
        tenant_id: state.tenant_id.clone(),
        phase: state.phase,
        outcome_state: state.outcome_state,
        continuous: load_task_contract(store, &state.task_id)?.is_some_and(|c| c.continuous),
        updated_at_ms: now_ms,
    };
    let idx_bytes = serde_json::to_vec(&index)
        .map_err(|e| RuntimeError::InvalidInput(format!("encode widx: {e}")))?;
    let pln_bytes = serde_json::to_vec(bundle)
        .map_err(|e| RuntimeError::InvalidInput(format!("encode wpln: {e}")))?;
    let liv_bytes = serde_json::to_vec(&state)
        .map_err(|e| RuntimeError::InvalidInput(format!("encode wliv: {e}")))?;

    match store.cas_put_with_generation(
        "wgen",
        &[&token.task_id],
        Some(&token.instance_id),
        token.generation,
        &token.instance_id,
        &[
            StoreWriteOp::Put {
                tag: "widx".to_owned(),
                parts: vec![state.task_id.clone()],
                payload: idx_bytes,
            },
            StoreWriteOp::Put {
                tag: "wpln".to_owned(),
                parts: vec![state.task_id.clone()],
                payload: pln_bytes,
            },
            StoreWriteOp::Put {
                tag: "wliv".to_owned(),
                parts: vec![state.task_id.clone()],
                payload: liv_bytes,
            },
        ],
    )? {
        CasOutcome::Committed { new_generation } => {
            state.generation = new_generation;
            let next_token = GenerationToken {
                task_id: token.task_id.clone(),
                instance_id: token.instance_id.clone(),
                generation: new_generation,
            };
            Ok((state, next_token))
        }
        CasOutcome::Stale {
            current_generation, ..
        } => Err(RuntimeError::StaleGeneration {
            task_id: token.task_id.clone(),
            expected: token.generation,
            actual: current_generation.unwrap_or(0),
        }),
    }
}

/// Pause an active task and atomically increment its generation fence.
pub fn pause_task(
    store: &RuntimeStore<'_>,
    task_id: &str,
    now_ms: u64,
) -> Result<LiveTaskState, RuntimeError> {
    transition_control_phase(
        store,
        task_id,
        ExecutionPhase::Paused,
        TaskOutcomeState::Waiting,
        None,
        now_ms,
    )
}

/// Cancel a task and atomically increment its generation fence so in-flight workers cannot resurrect it.
pub fn cancel_task(
    store: &RuntimeStore<'_>,
    task_id: &str,
    now_ms: u64,
) -> Result<LiveTaskState, RuntimeError> {
    transition_control_phase(
        store,
        task_id,
        ExecutionPhase::Cancelled,
        TaskOutcomeState::Blocked,
        Some("task cancelled".to_owned()),
        now_ms,
    )
}

fn transition_control_phase(
    store: &RuntimeStore<'_>,
    task_id: &str,
    target_phase: ExecutionPhase,
    target_outcome: TaskOutcomeState,
    last_error: Option<String>,
    now_ms: u64,
) -> Result<LiveTaskState, RuntimeError> {
    let mut state = load_live_state(store, task_id)?
        .ok_or_else(|| RuntimeError::NotFound(format!("task '{task_id}' not found")))?;
    if state.phase == ExecutionPhase::Cancelled {
        return Err(RuntimeError::StaleGeneration {
            task_id: task_id.to_owned(),
            expected: state.generation,
            actual: state.generation,
        });
    }
    if state.phase == ExecutionPhase::Finished && target_phase == ExecutionPhase::Paused {
        return Err(RuntimeError::InvalidInput(format!(
            "cannot pause already finished task '{task_id}'"
        )));
    }
    let prev_gen = state.generation;
    let prev_inst = state.instance_id.clone();
    state.phase = target_phase;
    state.outcome_state = target_outcome;
    if last_error.is_some() {
        state.last_error = last_error;
    }
    state.updated_at_ms = now_ms;
    state.generation = prev_gen.saturating_add(1);

    let index = TaskIndexEntry {
        task_id: state.task_id.clone(),
        tenant_id: state.tenant_id.clone(),
        phase: state.phase,
        outcome_state: state.outcome_state,
        continuous: load_task_contract(store, task_id)?.is_some_and(|c| c.continuous),
        updated_at_ms: now_ms,
    };
    let idx_bytes = serde_json::to_vec(&index)
        .map_err(|e| RuntimeError::InvalidInput(format!("encode widx: {e}")))?;
    let liv_bytes = serde_json::to_vec(&state)
        .map_err(|e| RuntimeError::InvalidInput(format!("encode wliv: {e}")))?;

    match store.cas_put_with_generation(
        "wgen",
        &[task_id],
        Some(&prev_inst),
        prev_gen,
        &prev_inst,
        &[
            StoreWriteOp::Put {
                tag: "widx".to_owned(),
                parts: vec![task_id.to_owned()],
                payload: idx_bytes,
            },
            StoreWriteOp::Put {
                tag: "wliv".to_owned(),
                parts: vec![task_id.to_owned()],
                payload: liv_bytes,
            },
        ],
    )? {
        CasOutcome::Committed { new_generation } => {
            state.generation = new_generation;
            Ok(state)
        }
        CasOutcome::Stale {
            current_generation, ..
        } => Err(RuntimeError::StaleGeneration {
            task_id: task_id.to_owned(),
            expected: prev_gen,
            actual: current_generation.unwrap_or(0),
        }),
    }
}

pub fn load_live_state(
    store: &RuntimeStore<'_>,
    task_id: &str,
) -> Result<Option<LiveTaskState>, RuntimeError> {
    let Some(raw) = store.get_raw("wliv", &[task_id])? else {
        return Ok(None);
    };
    let state: LiveTaskState = serde_json::from_slice(&raw)
        .map_err(|e| RuntimeError::InvalidInput(format!("decode wliv: {e}")))?;
    Ok(Some(state))
}

pub fn load_task_contract(
    store: &RuntimeStore<'_>,
    task_id: &str,
) -> Result<Option<TaskContract>, RuntimeError> {
    let Some(raw) = store.get_raw("wtsk", &[task_id])? else {
        return Ok(None);
    };
    let c: TaskContract = serde_json::from_slice(&raw)
        .map_err(|e| RuntimeError::InvalidInput(format!("decode wtsk: {e}")))?;
    Ok(Some(c))
}

pub fn load_plan_bundle(
    store: &RuntimeStore<'_>,
    task_id: &str,
) -> Result<Option<PersistedPlanBundle>, RuntimeError> {
    let Some(raw) = store.get_raw("wpln", &[task_id])? else {
        return Ok(None);
    };
    let b: PersistedPlanBundle = serde_json::from_slice(&raw)
        .map_err(|e| RuntimeError::InvalidInput(format!("decode wpln: {e}")))?;
    Ok(Some(b))
}

pub fn list_task_indices(store: &RuntimeStore<'_>) -> Result<Vec<TaskIndexEntry>, RuntimeError> {
    let parts = store.list_parts("widx", &[])?;
    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        if let Some(id) = part.first()
            && part.len() == 1
            && let Some(raw) = store.get_raw("widx", &[id])?
        {
            let entry: TaskIndexEntry = serde_json::from_slice(&raw)
                .map_err(|e| RuntimeError::InvalidInput(format!("decode widx: {e}")))?;
            out.push(entry);
        }
    }
    Ok(out)
}
