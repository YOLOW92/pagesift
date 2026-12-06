//! Multi-process OS `SIGKILL` crash-recovery tests across `pagesift-store` `ns = 15`
//! (`m*` Mesh, `k*` Compute, `w*` Runtime).
//!
//! Spawns real child processes via `std::env::current_exe()`, lets them commit durable
//! checkpoints and enter active burst writes across `m`/`k`/`w`, terminates them mid-flight
//! with `Child::kill()` (`SIGKILL`), reopens the store, and verifies zero corruption,
//! atomic batch consistency, revocation persistence, scenario isolation, snapshot preservation,
//! `SideEffectState::Uncertain` review fencing, and anti-resurrection of cancelled tasks.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use pagesift_compute::scenario::{
    AssumptionParam, ScenarioIsolation, ScenarioModel, ScenarioRequest,
};
use pagesift_compute::types::{
    AlignedInputSeries, CalcOp, CalcRequest, CalendarKind, ComputeUnit, FlowKind, MissingPolicy,
    PrecisionSpec, SeriesPoint,
};
use pagesift_compute::{ComputeEngine, ComputeService};
use pagesift_graph::context::UnitStatus;
use pagesift_graph::resolve::{EpistemicKind, EvidencePolarity, EvidenceRef};
use pagesift_mesh::events::{MeshEvent, MeshEventKind, list_events_for_origin};
use pagesift_mesh::link::{InMemoryMeshTransport, NodeDescriptor};
use pagesift_mesh::trust::{RevocationList, TenantContext};
use pagesift_mesh::{MeshConfig, MeshProvider, MeshService};
use pagesift_runtime::compile::CompletedStepSnapshot;
use pagesift_runtime::live::{
    GenerationToken, SideEffectLog, SideEffectState, commit_step_with_fence, list_task_indices,
    load_live_state, load_plan_bundle,
};
use pagesift_runtime::task::{
    AcceptanceCriteria, AuthScope, ExecutionPhase, RouteMode, TaskBudget, TaskContract,
    TaskOutcomeState,
};
use pagesift_runtime::{
    BoxFuture, RuntimeEngine, RuntimeError, RuntimeService, StepExecutionInput,
    StepExecutionOutput, StepExecutor,
};
use pagesift_store::{Config, Store};
use serde_json::json;
use tempfile::tempdir;

const ENV_DIR: &str = "PAGESIFT_NS15_SIGKILL_DIR";
const ENV_ROUND: &str = "PAGESIFT_NS15_SIGKILL_ROUND";
const TENANT: &str = "tenant-sigkill";

fn sample_contract(task_id: &str) -> TaskContract {
    let mut auth = AuthScope::deterministic_local(TENANT, "worker-sigkill");
    auth.allowed_hosts.insert("docs.example.com".to_owned());
    TaskContract {
        task_id: task_id.to_owned(),
        goal: "verify crash recovery".to_owned(),
        target_objects: vec!["https://docs.example.com/q3".to_owned()],
        hard_constraints: Vec::new(),
        preferences: Vec::new(),
        acceptance: AcceptanceCriteria::default(),
        auth,
        budget: TaskBudget::default(),
        route_mode: RouteMode::Native,
        continuous: false,
    }
}

fn sample_calc_request(calc_id: &str, base: f64, curr: f64) -> CalcRequest {
    let mk_pt = |ts: u64, period: &str, val: f64, rev: u64| SeriesPoint {
        timestamp_ms: ts,
        period_label: period.to_owned(),
        calendar: CalendarKind::Calendar,
        flow: FlowKind::PeriodStandalone,
        value: Some(val),
        std_err: None,
        interval: None,
        evidence: EvidenceRef {
            evidence_id: EvidenceRef::compute_id(
                &format!("u_{period}"),
                &format!("rev_{rev}"),
                EvidencePolarity::Supports,
            ),
            epistemic_kind: EpistemicKind::Evidence,
            polarity: EvidencePolarity::Supports,
            unit_id: format!("u_{period}"),
            revision_id: format!("rev_{rev}"),
            content_hash: format!("hash_{period}_{rev}"),
            doc_id: format!("doc_{period}"),
            resource_key: format!("https://docs.example.com/{period}"),
            source_url: format!("https://docs.example.com/{period}"),
            origin_root: format!("https://docs.example.com/{period}"),
            origin_independent: true,
            byte_start: 0,
            byte_end: 0,
            page_number: None,
            heading_path: Vec::new(),
            observed_at_ms: ts,
            valid_from: None,
            valid_until: None,
            unit_status: UnitStatus::Active,
            excerpt: format!("{val}"),
            explicitly_cited: true,
            match_reason: "sigkill_test".to_owned(),
        },
        revision: rev,
        origin_root: format!("https://docs.example.com/{period}"),
    };
    CalcRequest {
        calc_id: calc_id.to_owned(),
        formula_id: "sigkill_growth".to_owned(),
        op: CalcOp::GrowthRate,
        inputs: vec![AlignedInputSeries {
            series_id: "s_rev".to_owned(),
            entity_id: "ALPHA".to_owned(),
            metric_key: "revenue".to_owned(),
            unit: ComputeUnit::Dimensionless,
            points: vec![
                mk_pt(1_000, "2025Q2", base, 1),
                mk_pt(2_000, "2025Q3", curr, 2),
            ],
            max_missing_rate: None,
            fx_rates: BTreeMap::new(),
            allow_ytd_differencing: false,
            allow_forecast: false,
        }],
        weights: Vec::new(),
        matrix_lhs: None,
        matrix_rhs: None,
        precision: PrecisionSpec::default(),
        missing_policy: MissingPolicy::Reject,
        correlation: 0.0,
        skip_align_check: false,
    }
}

fn open_no_bg_store(dir: &std::path::Path) -> Arc<Store> {
    let mut cfg = Config::new(dir);
    cfg.background = false;
    Arc::new(Store::open(cfg).expect("open store"))
}

/// Child helper spawned by [`ns15_multiprocess_sigkill_crash_recovery`].
/// Commits durable checkpoints across `m*`, `k*`, `w*`, prints `READY`, then performs
/// rapid concurrent-style writes until terminated mid-flight by OS `SIGKILL`.
#[test]
#[ignore]
fn child_ns15_sigkill_writer() {
    let Ok(dir_str) = std::env::var(ENV_DIR) else {
        return;
    };
    let round: u64 = std::env::var(ENV_ROUND)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let dir = PathBuf::from(dir_str);
    let store = open_no_bg_store(&dir);

    let mesh = MeshService::new(
        Arc::clone(&store),
        Arc::new(InMemoryMeshTransport::new()),
        MeshConfig::default(),
    );
    let compute =
        ComputeService::new(Arc::clone(&store), Some(TENANT.to_owned())).expect("compute");
    let runtime = RuntimeService::new(Arc::clone(&store)).expect("runtime");

    let auth = TenantContext::new(TENANT, "writer", 5, ["*".to_owned()], true);

    if round == 0 {
        // 1. Mesh (`m*`): register node + publish event + revoke subject.
        mesh.register_node(
            &auth,
            NodeDescriptor {
                node_id: "node-sigkill".to_owned(),
                endpoint_url: Some("http://127.0.0.1:4199".to_owned()),
                domains: ["finance".to_owned()].into_iter().collect(),
                freshness_ms: 500,
                acl_tenants: [TENANT.to_owned()].into_iter().collect(),
                max_bundle_bytes: 1_048_576,
                avg_rtt_ms: 10,
                capability_version: 1,
                trust_tier: 5,
                revoked: false,
            },
        )
        .expect("register node");
        mesh.revoke_subject(&auth, "revoked-peer-0", "sigkill test revocation")
            .expect("revoke subject");

        // 2. Compute (`k*`): persist CalcArtifact and isolated Hypothesis Scenario.
        compute
            .eval_calc(&sample_calc_request("clc_durable_0", 100.0, 135.0))
            .expect("durable calc");
        compute
            .run_scenario(&ScenarioRequest {
                scenario_id: "scn_durable_0".to_owned(),
                base_calc_id: "clc_durable_0".to_owned(),
                assumptions: vec![AssumptionParam {
                    name: "g".to_owned(),
                    base_value: 0.05,
                    scenario_value: 0.15,
                    bounds: (-0.5, 1.0),
                }],
                model: ScenarioModel::GrowthCompound {
                    base_values: vec![100.0],
                    param_name: "g".to_owned(),
                    periods: 2,
                },
                sweep: None,
                optimize: None,
                precision: PrecisionSpec::default(),
            })
            .expect("durable scenario");

        // 3. Runtime (`w*`):
        // (a) t_resumable_ckpt: Step 1 completed + snapshot committed, still Executing.
        let c_res = sample_contract("t_resumable_ckpt");
        let p_res = runtime.compile_plan(&c_res).expect("compile resumable");
        let (st_res, tok_res) = runtime
            .create_and_claim(
                &c_res,
                &p_res,
                ExecutionPhase::Executing,
                TaskOutcomeState::Waiting,
            )
            .expect("claim resumable");
        let s1 = &p_res.steps[0];
        let mut cov = st_res.coverage.clone();
        cov.completed_parts.insert(s1.step_id.clone());
        let rt_store = store.runtime_for(Some(TENANT));
        let _ = commit_step_with_fence(
            &rt_store,
            &tok_res,
            Some(CompletedStepSnapshot {
                step_id: s1.step_id.clone(),
                input_digest: s1.input_digest.clone(),
                output_digest: "durable_step1_digest".to_owned(),
                outcome: TaskOutcomeState::Done,
                output_summary: json!({ "durable": true }),
                completed_at_ms: 1_000,
            }),
            ExecutionPhase::Executing,
            TaskOutcomeState::Waiting,
            cov,
            None,
            None,
            1_005,
        )
        .expect("commit step1 snapshot");

        // (b) t_uncertain_eff: has SideEffectState::Uncertain committed -> MUST go to Review on resume!
        let c_unc = sample_contract("t_uncertain_eff");
        let p_unc = runtime.compile_plan(&c_unc).expect("compile uncertain");
        let (st_unc, tok_unc) = runtime
            .create_and_claim(
                &c_unc,
                &p_unc,
                ExecutionPhase::Executing,
                TaskOutcomeState::Waiting,
            )
            .expect("claim uncertain");
        let _ = commit_step_with_fence(
            &rt_store,
            &tok_unc,
            None,
            ExecutionPhase::Executing,
            TaskOutcomeState::Waiting,
            st_unc.coverage,
            Some(SideEffectLog {
                idempotency_key: "webhook-sigkill-99".to_owned(),
                target: "https://hooks.example.com/sigkill".to_owned(),
                state: SideEffectState::Uncertain,
                recorded_at_ms: 1_010,
                detail: "process killed mid-dispatch".to_owned(),
            }),
            None,
            1_015,
        )
        .expect("commit uncertain side effect");

        // (c) t_cancelled_final: cancelled -> MUST NEVER resurrect!
        let c_can = sample_contract("t_cancelled_final");
        let p_can = runtime.compile_plan(&c_can).expect("compile cancelled");
        let _ = runtime
            .create_and_claim(
                &c_can,
                &p_can,
                ExecutionPhase::Executing,
                TaskOutcomeState::Waiting,
            )
            .expect("claim cancelled");
        runtime
            .cancel_task(TENANT, "t_cancelled_final")
            .expect("cancel task");
    }

    // Create a round-specific burst task and signal READY before entering high-rate writes.
    let burst_tid = format!("t_burst_r{round}");
    let c_burst = sample_contract(&burst_tid);
    let p_burst = runtime.compile_plan(&c_burst).expect("compile burst");
    let (mut st_burst, mut tok_burst) = runtime
        .create_and_claim(
            &c_burst,
            &p_burst,
            ExecutionPhase::Executing,
            TaskOutcomeState::Waiting,
        )
        .expect("claim burst");

    // Emit READY token (including stale generation token for parent anti-ABA assertion).
    println!(
        "READY:{}:{}:{}",
        tok_burst.task_id, tok_burst.instance_id, tok_burst.generation
    );
    let _ = std::io::Write::flush(&mut std::io::stdout());

    // Tight burst loop across m*/k*/w* until parent sends SIGKILL!
    let rt_store = store.runtime_for(Some(TENANT));
    let mut seq = round * 1_000 + 1;
    loop {
        let ev = MeshEvent {
            event_id: format!("ev_r{round}_{seq}"),
            origin_node_id: "node-sigkill".to_owned(),
            stream_epoch: 1,
            seq,
            kind: MeshEventKind::UnitChanged {
                unit_id: format!("u_{seq}"),
                revision_id: format!("rev_{seq}"),
            },
            affected_ids: vec![format!("u_{seq}")],
            rev_epoch: 0,
            timestamp_ms: 2_000 + seq,
        };
        let _ = mesh.publish_event(ev, &auth);

        let _ = compute.eval_calc(&sample_calc_request(
            &format!("clc_r{round}_{}", seq % 16),
            100.0,
            100.0 + (seq % 50) as f64,
        ));

        let step = &p_burst.steps[0];
        let snap = CompletedStepSnapshot {
            step_id: step.step_id.clone(),
            input_digest: step.input_digest.clone(),
            output_digest: format!("dig_{seq}"),
            outcome: TaskOutcomeState::Done,
            output_summary: json!({ "round": round, "seq": seq }),
            completed_at_ms: 2_000 + seq,
        };
        if let Ok((next_st, next_tok)) = commit_step_with_fence(
            &rt_store,
            &tok_burst,
            Some(snap),
            ExecutionPhase::Executing,
            TaskOutcomeState::Waiting,
            st_burst.coverage.clone(),
            None,
            None,
            2_000 + seq,
        ) {
            st_burst = next_st;
            tok_burst = next_tok;
        }
        seq = seq.saturating_add(1);
    }
}

struct TrackingResumeExecutor {
    step1_runs: Arc<AtomicUsize>,
    uncertain_runs: Arc<AtomicUsize>,
}

impl StepExecutor for TrackingResumeExecutor {
    fn execute_step<'a>(
        &'a self,
        input: StepExecutionInput<'a>,
    ) -> BoxFuture<'a, Result<StepExecutionOutput, RuntimeError>> {
        if input.contract.task_id == "t_resumable_ckpt" && input.step.step_id == "s1_loop_sync" {
            self.step1_runs.fetch_add(1, Ordering::SeqCst);
        }
        if input.contract.task_id == "t_uncertain_eff" {
            self.uncertain_runs.fetch_add(1, Ordering::SeqCst);
        }
        let sid = input.step.step_id.clone();
        Box::pin(async move {
            Ok(StepExecutionOutput {
                outcome: TaskOutcomeState::Done,
                output: json!({ "resumedStep": sid }),
                untrusted_payloads: Vec::new(),
                side_effect: None,
                model_cost_e4: 0,
                reverify_cost: 0.1,
                detail: None,
            })
        })
    }
}

#[tokio::test]
async fn ns15_multiprocess_sigkill_crash_recovery() {
    let dir = tempdir().expect("tempdir");
    let exe = std::env::current_exe().expect("current_exe");
    let mut captured_stale_tokens: Vec<GenerationToken> = Vec::new();

    // Execute 4 consecutive real OS SIGKILL crash-and-reopen cycles!
    for round in 0..4u64 {
        let mut child = Command::new(&exe)
            .args([
                "--exact",
                "sigkill_recovery::child_ns15_sigkill_writer",
                "--ignored",
                "--nocapture",
            ])
            .env(ENV_DIR, dir.path())
            .env(ENV_ROUND, round.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sigkill child");

        let stdout = child.stdout.take().expect("child stdout");
        let mut reader = BufReader::new(stdout);
        let mut ready_line = String::new();
        loop {
            ready_line.clear();
            let n = reader.read_line(&mut ready_line).expect("read child line");
            assert!(n > 0, "child exited before READY in round {round}");
            if ready_line.starts_with("READY:") {
                break;
            }
        }
        let parts: Vec<&str> = ready_line.trim().split(':').collect();
        assert_eq!(parts.len(), 4, "malformed READY line: {ready_line}");
        captured_stale_tokens.push(GenerationToken {
            task_id: parts[1].to_owned(),
            instance_id: parts[2].to_owned(),
            generation: parts[3].parse::<u64>().expect("parse gen"),
        });

        // Let the child actively hammer m*/k*/w* before issuing OS SIGKILL!
        std::thread::sleep(Duration::from_millis(25 + round * 15));
        child.kill().expect("SIGKILL child");
        let status = child.wait().expect("reap killed child");
        assert!(
            !status.success(),
            "killed child should have non-zero exit status: {status:?}"
        );

        // Reopen store immediately after SIGKILL and validate zero corruption across m/k/w!
        let reopened = open_no_bg_store(dir.path());
        let ms = reopened.mesh_for(Some(TENANT));
        let rev = RevocationList::load(&ms).expect("mrev decodes cleanly after SIGKILL");
        assert!(
            rev.revoked_epoch("revoked-peer-0").is_some(),
            "revocation barrier lost after SIGKILL round {round}"
        );
        let evs = list_events_for_origin(&ms, "node-sigkill")
            .expect("mevt decodes cleanly after SIGKILL");
        for pair in evs.windows(2) {
            assert!(
                pair[0].seq <= pair[1].seq,
                "event ordering corrupted after SIGKILL"
            );
        }

        let compute =
            ComputeService::new(Arc::clone(&reopened), Some(TENANT.to_owned())).expect("compute");
        let art = compute
            .get_calc("clc_durable_0")
            .expect("decode kclc")
            .expect("durable calc must survive SIGKILL");
        assert!((art.values[0] - 0.35).abs() < 1e-9);
        let scn = compute
            .get_scenario("scn_durable_0")
            .expect("decode kscn")
            .expect("durable scenario must survive SIGKILL");
        assert_eq!(scn.epistemic, EpistemicKind::Hypothesis);
        assert_eq!(scn.isolation, ScenarioIsolation::AssumptionOnly);

        let rt = reopened.runtime_for(Some(TENANT));
        let indices = list_task_indices(&rt).expect("widx decodes cleanly after SIGKILL");
        assert!(indices.len() >= 3);
        for idx in &indices {
            let live = load_live_state(&rt, &idx.task_id)
                .expect("wliv decode")
                .expect("wliv exists for every widx entry");
            let bundle = load_plan_bundle(&rt, &idx.task_id)
                .expect("wpln decode")
                .expect("wpln exists for every widx entry");
            assert_eq!(
                live.phase, idx.phase,
                "widx/wliv torn state on task '{}' in round {round}",
                idx.task_id
            );
            assert!(
                !bundle.plan.steps.is_empty(),
                "corrupted plan for '{}' after SIGKILL",
                idx.task_id
            );
        }
    }

    // Final recovery verification via RuntimeService::resume_pending_tasks():
    let final_store = open_no_bg_store(dir.path());
    let step1_runs = Arc::new(AtomicUsize::new(0));
    let uncertain_runs = Arc::new(AtomicUsize::new(0));
    let svc = RuntimeService::new(Arc::clone(&final_store))
        .expect("final runtime")
        .with_step_executor(Arc::new(TrackingResumeExecutor {
            step1_runs: Arc::clone(&step1_runs),
            uncertain_runs: Arc::clone(&uncertain_runs),
        }));

    let report = svc
        .resume_pending_tasks()
        .await
        .expect("resume after sigkill");
    assert!(
        report
            .resumed_task_ids
            .contains(&"t_resumable_ckpt".to_owned()),
        "t_resumable_ckpt must resume: {report:?}"
    );
    assert_eq!(
        step1_runs.load(Ordering::SeqCst),
        0,
        "already-committed Step 1 snapshot MUST NOT re-execute after SIGKILL"
    );
    assert_eq!(
        uncertain_runs.load(Ordering::SeqCst),
        0,
        "task with SideEffectState::Uncertain MUST NOT blindly replay after SIGKILL"
    );
    assert!(
        report
            .review_required_uncertain_effects
            .iter()
            .any(|(tid, keys)| tid == "t_uncertain_eff"
                && keys.contains(&"webhook-sigkill-99".to_owned())),
        "uncertain task must be flagged for review: {report:?}"
    );
    assert!(
        report
            .skipped_cancelled_ids
            .contains(&"t_cancelled_final".to_owned()),
        "cancelled task must NEVER resurrect after SIGKILL: {report:?}"
    );

    let unc_state = svc
        .get_live_state(TENANT, "t_uncertain_eff")
        .unwrap()
        .unwrap();
    assert_eq!(unc_state.outcome_state, TaskOutcomeState::Review);

    let can_state = svc
        .get_live_state(TENANT, "t_cancelled_final")
        .unwrap()
        .unwrap();
    assert_eq!(can_state.phase, ExecutionPhase::Cancelled);

    // Every pre-crash GenerationToken captured from killed children MUST be rejected!
    let rt = final_store.runtime_for(Some(TENANT));
    for stale_tok in captured_stale_tokens {
        let cur = load_live_state(&rt, &stale_tok.task_id).unwrap().unwrap();
        let err = commit_step_with_fence(
            &rt,
            &stale_tok,
            None,
            ExecutionPhase::Finished,
            TaskOutcomeState::Done,
            cur.coverage,
            None,
            None,
            99_999,
        )
        .expect_err("pre-SIGKILL generation token must be fenced as StaleGeneration");
        assert!(matches!(err, RuntimeError::StaleGeneration { .. }));
    }
}
