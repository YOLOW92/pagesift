//! High-contention concurrency race stress tests for `partial_recompile_task`, `cancel_task`,
//! `commit_step_with_fence`, anti-ABA `instance_id` fencing, `SideEffectState::Uncertain`,
//! and completed snapshot integrity.

use std::sync::{Arc, Barrier};
use std::thread;

use pagesift_runtime::compile::CompletedStepSnapshot;
use pagesift_runtime::live::{
    SideEffectLog, SideEffectState, commit_step_with_fence, delete_task_record, list_task_indices,
    load_live_state, load_plan_bundle,
};
use pagesift_runtime::task::{
    AcceptanceCriteria, AuthScope, ExecutionPhase, RouteMode, TaskBudget, TaskContract,
    TaskOutcomeState,
};
use pagesift_runtime::{RuntimeEngine, RuntimeError, RuntimeService};
use pagesift_store::{Config, Store};
use serde_json::json;
use tempfile::tempdir;

fn make_contract(task_id: &str, tenant: &str) -> TaskContract {
    let mut auth = AuthScope::deterministic_local(tenant, "race-caller");
    auth.allowed_hosts.insert("docs.example.com".to_owned());
    TaskContract {
        task_id: task_id.to_owned(),
        goal: "concurrent race verification".to_owned(),
        target_objects: vec!["https://docs.example.com/item".to_owned()],
        hard_constraints: Vec::new(),
        preferences: Vec::new(),
        acceptance: AcceptanceCriteria::default(),
        auth,
        budget: TaskBudget::default(),
        route_mode: RouteMode::Native,
        continuous: false,
    }
}

fn open_store(dir: &std::path::Path) -> Arc<Store> {
    let mut cfg = Config::new(dir);
    cfg.background = false;
    Arc::new(Store::open(cfg).expect("open store"))
}

#[tokio::test]
async fn stress_partial_recompile_vs_cancel_and_stale_commit_race() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(dir.path());
    let svc = Arc::new(RuntimeService::new(Arc::clone(&store)).expect("runtime"));
    let tenant = "tenant-race";

    let mut cancel_wins = 0usize;
    let mut recompile_then_cancel = 0usize;

    // Run 48 synchronized 3-way race trials!
    for trial in 0..48usize {
        let task_id = format!("t_race_{trial}");
        let contract = make_contract(&task_id, tenant);
        let plan = svc.compile_plan(&contract).expect("compile");
        assert!(plan.steps.len() >= 2);
        let step1 = plan.steps[0].clone();
        let step2 = plan.steps[1].clone();

        let (state0, tok0) = svc
            .create_and_claim(
                &contract,
                &plan,
                ExecutionPhase::Executing,
                TaskOutcomeState::Waiting,
            )
            .expect("create_and_claim");

        // Commit Step 1 completed snapshot before racing recompile vs cancel vs stale writer.
        let mut cov = state0.coverage.clone();
        cov.completed_parts.insert(step1.step_id.clone());
        let rt = store.runtime_for(Some(tenant));
        let (_state1, tok1) = commit_step_with_fence(
            &rt,
            &tok0,
            Some(CompletedStepSnapshot {
                step_id: step1.step_id.clone(),
                input_digest: step1.input_digest.clone(),
                output_digest: format!("step1_ok_{trial}"),
                outcome: TaskOutcomeState::Done,
                output_summary: json!({ "trial": trial, "step": 1 }),
                completed_at_ms: 1_000,
            }),
            ExecutionPhase::Executing,
            TaskOutcomeState::Waiting,
            cov.clone(),
            None,
            None,
            1_010,
        )
        .expect("commit step 1");

        let barrier = Arc::new(Barrier::new(3));

        // Thread 1: partial_recompile_task on step 2
        let b1 = Arc::clone(&barrier);
        let svc1 = Arc::clone(&svc);
        let tid1 = task_id.clone();
        let s2_id = step2.step_id.clone();
        let t1 = thread::spawn(move || {
            let tight = TaskBudget {
                max_tokens: 2048,
                ..Default::default()
            };
            b1.wait();
            svc1.partial_recompile_task(tenant, &tid1, &s2_id, "context overflow", Some(&tight))
        });

        // Thread 2: cancel_task
        let b2 = Arc::clone(&barrier);
        let svc2 = Arc::clone(&svc);
        let tid2 = task_id.clone();
        let t2 = thread::spawn(move || {
            b2.wait();
            svc2.cancel_task(tenant, &tid2)
        });

        // Thread 3: stale worker attempting to commit with pre-race tok1 (or tok0)
        let b3 = Arc::clone(&barrier);
        let store3 = Arc::clone(&store);
        let tok_race = tok1.clone();
        let cov3 = cov.clone();
        let t3 = thread::spawn(move || {
            let rt3 = store3.runtime_for(Some(tenant));
            b3.wait();
            commit_step_with_fence(
                &rt3,
                &tok_race,
                None,
                ExecutionPhase::Finished,
                TaskOutcomeState::Done,
                cov3,
                None,
                None,
                1_050,
            )
        });

        let r_recomp = t1.join().expect("join recompile");
        let r_cancel = t2.join().expect("join cancel");
        let r_stale = t3.join().expect("join stale commit");

        // Verify strict consistency invariants regardless of interleaving:
        let final_live = load_live_state(&rt, &task_id).unwrap().unwrap();
        let final_bundle = load_plan_bundle(&rt, &task_id).unwrap().unwrap();
        let indices = list_task_indices(&rt).unwrap();
        let idx_entry = indices
            .iter()
            .find(|e| e.task_id == task_id)
            .expect("index entry exists");

        // 1. widx and wliv MUST always agree on phase and outcome_state!
        assert_eq!(
            final_live.phase, idx_entry.phase,
            "trial {trial}: widx/wliv phase mismatch"
        );
        assert_eq!(
            final_live.outcome_state, idx_entry.outcome_state,
            "trial {trial}: widx/wliv outcome mismatch"
        );

        // 2. Step 1 completed snapshot MUST ALWAYS be preserved intact!
        assert!(
            final_bundle
                .completed_snapshots
                .iter()
                .any(|s| s.step_id == step1.step_id
                    && s.output_digest == format!("step1_ok_{trial}")),
            "trial {trial}: Step 1 completed snapshot corrupted or lost: {:?}",
            final_bundle.completed_snapshots
        );

        // 3. If cancel won, recompile and stale writes MUST NOT have resurrected the task!
        if r_cancel.is_ok() {
            assert_eq!(
                final_live.phase,
                ExecutionPhase::Cancelled,
                "trial {trial}: cancelled task was resurrected! r_recomp={r_recomp:?} r_stale={r_stale:?}"
            );
            if r_recomp.is_ok() {
                recompile_then_cancel += 1;
            } else {
                cancel_wins += 1;
            }
            // Post-cancel recompile MUST now be rejected with StaleGeneration!
            let post_err = svc
                .partial_recompile_task(tenant, &task_id, &step2.step_id, "late", None)
                .expect_err("post-cancel recompile must fail");
            assert!(matches!(post_err, RuntimeError::StaleGeneration { .. }));
        }

        // 4. Old pre-race tok0 is ALWAYS rejected!
        let err_old = commit_step_with_fence(
            &rt,
            &tok0,
            None,
            ExecutionPhase::Finished,
            TaskOutcomeState::Done,
            cov,
            None,
            None,
            2_000,
        )
        .expect_err("tok0 must always be stale");
        assert!(matches!(err_old, RuntimeError::StaleGeneration { .. }));
    }

    assert!(
        cancel_wins + recompile_then_cancel > 0,
        "expected concurrent cancel executions to complete"
    );

    // Resume sweep MUST skip every Cancelled task (zero resurrection!).
    let report = svc.resume_pending_tasks().await.expect("resume sweep");
    for cid in &report.skipped_cancelled_ids {
        let st = svc.get_live_state(tenant, cid).unwrap().unwrap();
        assert_eq!(st.phase, ExecutionPhase::Cancelled);
        assert!(
            !report.resumed_task_ids.contains(cid),
            "cancelled task {cid} resurrected during resume!"
        );
    }
}

#[tokio::test]
async fn stress_aba_instance_fence_and_uncertain_side_effect_concurrency() {
    let dir = tempdir().expect("tempdir");
    let store = open_store(dir.path());
    let svc = Arc::new(RuntimeService::new(Arc::clone(&store)).expect("runtime"));
    let tenant = "tenant-aba";
    let rt = store.runtime_for(Some(tenant));

    // 1. Anti-ABA fence: Worker A holds (inst_A, gen=1); task is deleted and recreated as (inst_B, gen=1).
    let task_id = "t_aba_slot";
    let contract = make_contract(task_id, tenant);
    let plan = svc.compile_plan(&contract).expect("compile");
    let (state_a, tok_a) = svc
        .create_and_claim(
            &contract,
            &plan,
            ExecutionPhase::Executing,
            TaskOutcomeState::Waiting,
        )
        .expect("claim A");
    delete_task_record(&rt, task_id).expect("retire A");
    let (_state_b, tok_b) = svc
        .create_and_claim(
            &contract,
            &plan,
            ExecutionPhase::Executing,
            TaskOutcomeState::Waiting,
        )
        .expect("recreate B");
    assert_eq!(tok_a.generation, tok_b.generation);
    assert_ne!(tok_a.instance_id, tok_b.instance_id);

    // Spawn 8 contending threads: 4 holding stale tok_a, 4 holding valid tok_b.
    // Exactly ONE tok_b writer may commit; ALL tok_a writers MUST fail with StaleGeneration!
    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();
    for idx in 0..8usize {
        let b = Arc::clone(&barrier);
        let st_arc = Arc::clone(&store);
        let tok = if idx < 4 {
            tok_a.clone()
        } else {
            tok_b.clone()
        };
        let cov = state_a.coverage.clone();
        handles.push(thread::spawn(move || {
            let rt_t = st_arc.runtime_for(Some(tenant));
            b.wait();
            let res = commit_step_with_fence(
                &rt_t,
                &tok,
                None,
                ExecutionPhase::Executing,
                TaskOutcomeState::Waiting,
                cov,
                Some(SideEffectLog {
                    idempotency_key: format!("eff-{idx}"),
                    target: "https://hooks.example.com/aba".to_owned(),
                    state: SideEffectState::Uncertain,
                    recorded_at_ms: 5_000 + idx as u64,
                    detail: "concurrent dispatch".to_owned(),
                }),
                None,
                5_000 + idx as u64,
            );
            (idx, res)
        }));
    }

    let mut a_succeeded = 0usize;
    let mut b_succeeded = 0usize;
    for h in handles {
        let (idx, res) = h.join().expect("join");
        if idx < 4 {
            assert!(
                matches!(res, Err(RuntimeError::StaleGeneration { .. })),
                "ABA stale instance writer {idx} must be rejected: {res:?}"
            );
            if res.is_ok() {
                a_succeeded += 1;
            }
        } else if res.is_ok() {
            b_succeeded += 1;
        } else {
            assert!(matches!(res, Err(RuntimeError::StaleGeneration { .. })));
        }
    }
    assert_eq!(a_succeeded, 0, "ABA stale instance MUST have 0 wins");
    assert_eq!(
        b_succeeded, 1,
        "exactly 1 live generation writer MUST win CAS slot"
    );

    // Because the winning commit recorded SideEffectState::Uncertain, resume MUST mark Review!
    let report = svc.resume_pending_tasks().await.expect("resume");
    assert!(
        report
            .review_required_uncertain_effects
            .iter()
            .any(|(tid, keys)| tid == task_id && !keys.is_empty()),
        "winning uncertain side effect must trigger Review on resume: {report:?}"
    );
    let final_st = svc.get_live_state(tenant, task_id).unwrap().unwrap();
    assert_eq!(final_st.outcome_state, TaskOutcomeState::Review);
}
