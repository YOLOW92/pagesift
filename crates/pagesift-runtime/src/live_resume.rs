//! Restart recovery claim logic with [`SideEffectState::Uncertain`] review guarding.

use pagesift_store::{CasOutcome, RuntimeStore, StoreWriteOp};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::RuntimeError;
use crate::live::{
    GenerationToken, LiveTaskState, PersistedPlanBundle, SideEffectState, TaskIndexEntry,
    load_live_state, load_plan_bundle, load_task_contract,
};
use crate::task::{ExecutionPhase, TaskContract, TaskOutcomeState};

/// Outcome of claiming a persisted task during restart recovery.
#[derive(Debug, Clone, PartialEq)]
pub enum ResumeClaim {
    Claimed {
        contract: Box<TaskContract>,
        bundle: Box<PersistedPlanBundle>,
        state: Box<LiveTaskState>,
        token: GenerationToken,
    },
    NeedsReviewUncertain {
        task_id: String,
        uncertain_keys: Vec<String>,
    },
    Skipped,
}

/// Summary returned by [`crate::RuntimeEngine::resume_pending_tasks`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeReport {
    pub resumed_task_ids: Vec<String>,
    pub skipped_cancelled_ids: Vec<String>,
    pub skipped_paused_or_finished_ids: Vec<String>,
    pub review_required_uncertain_effects: Vec<(String, Vec<String>)>,
}

/// Attempt to claim a persisted task on restart recovery.
///
/// Never resumes `Cancelled`/`Finished`/`Paused` tasks, and refuses to blindly replay any task
/// with [`SideEffectState::Uncertain`] (marking it [`TaskOutcomeState::Review`] instead).
pub fn claim_for_resume(
    store: &RuntimeStore<'_>,
    task_id: &str,
    now_ms: u64,
) -> Result<ResumeClaim, RuntimeError> {
    let Some(mut state) = load_live_state(store, task_id)? else {
        return Ok(ResumeClaim::Skipped);
    };
    if !state.phase.is_resumable_on_restart() {
        return Ok(ResumeClaim::Skipped);
    }

    let uncertain_keys: Vec<String> = state
        .side_effects
        .iter()
        .filter(|e| e.state == SideEffectState::Uncertain)
        .map(|e| e.idempotency_key.clone())
        .collect();

    let prev_inst = state.instance_id.clone();
    let prev_gen = state.generation;
    let new_inst = Uuid::new_v4().to_string();

    if !uncertain_keys.is_empty() {
        state.instance_id = new_inst.clone();
        state.phase = ExecutionPhase::Suspended;
        state.outcome_state = TaskOutcomeState::Review;
        state.last_error = Some(format!(
            "uncertain external side effects require idempotency probe/review: {}",
            uncertain_keys.join(", ")
        ));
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
            &new_inst,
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
            CasOutcome::Committed { .. } => {
                return Ok(ResumeClaim::NeedsReviewUncertain {
                    task_id: task_id.to_owned(),
                    uncertain_keys,
                });
            }
            CasOutcome::Stale {
                current_generation, ..
            } => {
                return Err(RuntimeError::StaleGeneration {
                    task_id: task_id.to_owned(),
                    expected: prev_gen,
                    actual: current_generation.unwrap_or(0),
                });
            }
        }
    }

    let contract = load_task_contract(store, task_id)?
        .ok_or_else(|| RuntimeError::InvalidInput(format!("missing wtsk for '{task_id}'")))?;
    let bundle = load_plan_bundle(store, task_id)?
        .ok_or_else(|| RuntimeError::InvalidInput(format!("missing wpln for '{task_id}'")))?;

    state.instance_id = new_inst.clone();
    state.phase = ExecutionPhase::Executing;
    state.updated_at_ms = now_ms;
    state.generation = prev_gen.saturating_add(1);

    let index = TaskIndexEntry {
        task_id: state.task_id.clone(),
        tenant_id: state.tenant_id.clone(),
        phase: state.phase,
        outcome_state: state.outcome_state,
        continuous: contract.continuous,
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
        &new_inst,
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
            let token = GenerationToken {
                task_id: task_id.to_owned(),
                instance_id: new_inst,
                generation: new_generation,
            };
            Ok(ResumeClaim::Claimed {
                contract: Box::new(contract),
                bundle: Box::new(bundle),
                state: Box::new(state),
                token,
            })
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
