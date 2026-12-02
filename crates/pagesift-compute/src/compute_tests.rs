use std::collections::BTreeMap;
use std::sync::Arc;

use pagesift_graph::MoneyPeriod;
use pagesift_graph::context::UnitStatus;
use pagesift_graph::resolve::{EpistemicKind, EvidencePolarity, EvidenceRef};
use pagesift_store::{Config, Store};

use crate::align::{AlignIssueKind, AlignSeverity};
use crate::calc::make_series_point;
use crate::recipe::{CalcRecipe, RecipeInputSlot, RecipeStepTemplate, attach_recipe_to_dag};
use crate::run_learn::{ExecutionBudgetSnapshot, ExecutionPath, RunComputeRequest};
use crate::scenario::{
    AssumptionParam, ConstraintKind, LinearConstraint, ObjectiveKind, OptimizationSpec,
    ScenarioIsolation, ScenarioModel, ScenarioRequest, SensitivitySpec,
};
use crate::types::{
    AlignedInputSeries, CalcOp, CalcRequest, CalendarKind, ComputeData, ComputeUnit, FlowKind,
    MissingPolicy, PrecisionSpec, SeriesPoint, UnitDim,
};
use crate::update::{ComputeInputDelta, DagNode, StrategyUsed};
use crate::{ComputeEngine, ComputeError, ComputeService};

fn test_evidence(id: &str, origin_root: &str) -> EvidenceRef {
    EvidenceRef {
        evidence_id: id.to_owned(),
        epistemic_kind: EpistemicKind::Observation,
        polarity: EvidencePolarity::Supports,
        unit_id: format!("u_{id}"),
        revision_id: "rev_1".to_owned(),
        content_hash: format!("hash_{id}"),
        doc_id: format!("doc_{id}"),
        resource_key: format!("https://{origin_root}/doc"),
        source_url: format!("https://{origin_root}/doc"),
        origin_root: origin_root.to_owned(),
        origin_independent: true,
        byte_start: 0,
        byte_end: 10,
        page_number: Some(1),
        heading_path: vec!["Financials".to_owned()],
        observed_at_ms: 1_700_000_000_000,
        valid_from: None,
        valid_until: None,
        unit_status: UnitStatus::Active,
        excerpt: "sample".to_owned(),
        explicitly_cited: true,
        match_reason: "unit_test".to_owned(),
    }
}

fn pt(
    ts: u64,
    label: &str,
    val: Option<f64>,
    se: Option<f64>,
    iv: Option<(f64, f64)>,
    origin: &str,
) -> SeriesPoint {
    make_series_point(
        ts,
        label,
        CalendarKind::Calendar,
        FlowKind::PeriodStandalone,
        val,
        se,
        iv,
        test_evidence(&format!("{label}_{origin}_{ts}"), origin),
        1,
    )
}

fn series(
    id: &str,
    entity: &str,
    metric: &str,
    unit: ComputeUnit,
    points: Vec<SeriesPoint>,
) -> AlignedInputSeries {
    AlignedInputSeries {
        series_id: id.to_owned(),
        entity_id: entity.to_owned(),
        metric_key: metric.to_owned(),
        unit,
        points,
        max_missing_rate: None,
        fx_rates: BTreeMap::new(),
        allow_ytd_differencing: false,
        allow_forecast: false,
    }
}

fn open_service(tenant: Option<&str>) -> (tempfile::TempDir, Arc<Store>, ComputeService) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(Config::new(dir.path())).unwrap());
    let svc = ComputeService::new(Arc::clone(&store), tenant.map(str::to_owned)).unwrap();
    (dir, store, svc)
}

#[test]
fn calc_zero_denominator_and_missing_value_explicit_errors() {
    let (_dir, _store, svc) = open_service(Some("t1"));

    let num = series(
        "num",
        "acme",
        "revenue",
        ComputeUnit::Money {
            currency: "USD".into(),
            period: MoneyPeriod::QuarterlyPlaceholderOrCustom(),
        },
        vec![pt(1, "Q1", Some(100.0), None, None, "sec.gov")],
    );
    let _ = num;

    let rev = series(
        "rev",
        "acme",
        "revenue",
        ComputeUnit::Money {
            currency: "USD".into(),
            period: MoneyPeriod::Yearly,
        },
        vec![pt(1, "2025", Some(100.0), None, None, "sec.gov")],
    );
    let zero_shares = series(
        "shares",
        "acme",
        "shares",
        ComputeUnit::Base(UnitDim::COUNT),
        vec![pt(1, "2025", Some(0.0), None, None, "sec.gov")],
    );

    let err_zero = svc
        .eval_calc(&CalcRequest {
            calc_id: "c_zero".into(),
            formula_id: "rev_per_share".into(),
            op: CalcOp::Div,
            inputs: vec![rev.clone(), zero_shares],
            weights: vec![],
            matrix_lhs: None,
            matrix_rhs: None,
            precision: PrecisionSpec::default(),
            missing_policy: MissingPolicy::Reject,
            correlation: 0.0,
            skip_align_check: false,
        })
        .unwrap_err();
    assert!(matches!(err_zero, ComputeError::ZeroDenominator { .. }));

    // Interval containing zero must also fail Div cleanly
    let iv_zero = series(
        "iv_zero",
        "acme",
        "shares",
        ComputeUnit::Base(UnitDim::COUNT),
        vec![pt(1, "2025", Some(2.0), None, Some((-1.0, 1.0)), "sec.gov")],
    );
    let err_iv_zero = svc
        .eval_calc(&CalcRequest {
            calc_id: "c_iv_zero".into(),
            formula_id: "rev_per_share_iv".into(),
            op: CalcOp::Div,
            inputs: vec![rev, iv_zero],
            weights: vec![],
            matrix_lhs: None,
            matrix_rhs: None,
            precision: PrecisionSpec::default(),
            missing_policy: MissingPolicy::Reject,
            correlation: 0.0,
            skip_align_check: false,
        })
        .unwrap_err();
    assert!(matches!(err_iv_zero, ComputeError::ZeroDenominator { .. }));

    // Missing value (None) must NEVER silently zero-fill
    let mut missing_rev = series(
        "m_rev",
        "acme",
        "revenue",
        ComputeUnit::Money {
            currency: "USD".into(),
            period: MoneyPeriod::Yearly,
        },
        vec![
            pt(1, "2024", Some(100.0), None, None, "sec.gov"),
            pt(2, "2025", None, None, None, "sec.gov"),
        ],
    );
    missing_rev.max_missing_rate = Some(0.5);
    let ok_cost = series(
        "ok_cost",
        "acme",
        "revenue",
        ComputeUnit::Money {
            currency: "USD".into(),
            period: MoneyPeriod::Yearly,
        },
        vec![
            pt(1, "2024", Some(60.0), None, None, "sec.gov"),
            pt(2, "2025", Some(70.0), None, None, "sec.gov"),
        ],
    );
    let err_missing = svc
        .eval_calc(&CalcRequest {
            calc_id: "c_missing".into(),
            formula_id: "net".into(),
            op: CalcOp::Sub,
            inputs: vec![missing_rev, ok_cost],
            weights: vec![],
            matrix_lhs: None,
            matrix_rhs: None,
            precision: PrecisionSpec::default(),
            missing_policy: MissingPolicy::Reject,
            correlation: 0.0,
            skip_align_check: false,
        })
        .unwrap_err();
    assert!(matches!(err_missing, ComputeError::MissingValue(_)));
}

trait PeriodHelper {
    #[allow(non_snake_case)]
    fn QuarterlyPlaceholderOrCustom() -> Self;
}
impl PeriodHelper for MoneyPeriod {
    fn QuarterlyPlaceholderOrCustom() -> Self {
        MoneyPeriod::Unknown
    }
}

#[test]
fn align_blocks_currency_fiscal_cumulative_and_negative_base() {
    let (_dir, _store, svc) = open_service(Some("t_align"));

    // 1. USD vs EUR without FX table -> blocked
    let usd = series(
        "a_usd",
        "a",
        "revenue",
        ComputeUnit::Money {
            currency: "USD".into(),
            period: MoneyPeriod::Yearly,
        },
        vec![pt(1, "2025", Some(100.0), None, None, "a.com")],
    );
    let eur = series(
        "b_eur",
        "b",
        "revenue",
        ComputeUnit::Money {
            currency: "EUR".into(),
            period: MoneyPeriod::Yearly,
        },
        vec![pt(1, "2025", Some(90.0), None, None, "b.com")],
    );
    let rep_fx = svc
        .align_check(
            &[usd.clone(), eur.clone()],
            &CalcOp::Rank { descending: true },
        )
        .unwrap();
    assert!(!rep_fx.passed);
    assert!(
        rep_fx
            .blocking_issues
            .iter()
            .any(|i| i.kind == AlignIssueKind::CurrencyOrUnitIncompatible)
    );

    // With explicit FX rate table, USD/EUR aligns cleanly
    let mut eur_fx = eur;
    eur_fx.fx_rates.insert(("EUR".into(), "USD".into()), 1.1);
    let rep_fx_ok = svc
        .align_check(&[usd.clone(), eur_fx], &CalcOp::Rank { descending: true })
        .unwrap();
    assert!(rep_fx_ok.passed);
    assert!((rep_fx_ok.normalized_series[1].points[0].value.unwrap() - 99.0).abs() < 1e-9);

    // 2. Fiscal vs Calendar mismatch -> blocked
    let mut fiscal_pt = pt(1, "FY25", Some(100.0), None, None, "f.com");
    fiscal_pt.calendar = CalendarKind::Fiscal { start_month: 4 };
    let fiscal = series(
        "b_fiscal",
        "b",
        "revenue",
        ComputeUnit::Money {
            currency: "USD".into(),
            period: MoneyPeriod::Yearly,
        },
        vec![fiscal_pt],
    );
    let rep_cal = svc.align_check(&[usd, fiscal], &CalcOp::Add).unwrap();
    assert!(!rep_cal.passed);
    assert!(
        rep_cal
            .blocking_issues
            .iter()
            .any(|i| i.kind == AlignIssueKind::FiscalCalendarMismatch)
    );

    // 3. Cumulative YTD vs Standalone mixed -> blocked unless contiguous differencing allowed
    let mut ytd_q1 = pt(1, "Q1", Some(100.0), Some(2.0), None, "s.com");
    ytd_q1.flow = FlowKind::CumulativeYtd;
    let mut ytd_q2 = pt(2, "Q2", Some(250.0), Some(3.0), None, "s.com");
    ytd_q2.flow = FlowKind::CumulativeYtd;
    let standalone_q3 = pt(3, "Q3", Some(180.0), Some(2.0), None, "s.com");
    let mut mixed_flow = series(
        "mixed",
        "a",
        "revenue",
        ComputeUnit::Money {
            currency: "USD".into(),
            period: MoneyPeriod::Unknown,
        },
        vec![ytd_q1, ytd_q2, standalone_q3],
    );
    let rep_flow_block = svc
        .align_check(&[mixed_flow.clone()], &CalcOp::MovingWindow { window: 2 })
        .unwrap();
    assert!(!rep_flow_block.passed);
    assert!(
        rep_flow_block
            .blocking_issues
            .iter()
            .any(|i| i.kind == AlignIssueKind::FlowKindMismatch)
    );

    mixed_flow.allow_ytd_differencing = true;
    let rep_flow_diff = svc
        .align_check(&[mixed_flow], &CalcOp::MovingWindow { window: 2 })
        .unwrap();
    assert!(rep_flow_diff.passed);
    assert!((rep_flow_diff.normalized_series[0].points[1].value.unwrap() - 150.0).abs() < 1e-9);

    // 4. Negative base before GrowthRate -> blocked with ZeroOrNegativeBase
    let neg_base = series(
        "neg",
        "a",
        "net_income",
        ComputeUnit::Money {
            currency: "USD".into(),
            period: MoneyPeriod::Yearly,
        },
        vec![
            pt(1, "2024", Some(-20.0), None, None, "a.com"),
            pt(2, "2025", Some(30.0), None, None, "a.com"),
        ],
    );
    let rep_neg = svc.align_check(&[neg_base], &CalcOp::GrowthRate).unwrap();
    assert!(!rep_neg.passed);
    assert!(
        rep_neg
            .blocking_issues
            .iter()
            .any(|i| i.kind == AlignIssueKind::ZeroOrNegativeBase)
    );

    // 5. Forecast mixed with actual -> blocked
    let mut fc_pt = pt(2, "2026E", Some(200.0), None, None, "est.com");
    fc_pt.flow = FlowKind::Forecast;
    let mut fc_series = series(
        "fc",
        "a",
        "revenue",
        ComputeUnit::Money {
            currency: "USD".into(),
            period: MoneyPeriod::Yearly,
        },
        vec![pt(1, "2025", Some(150.0), None, None, "sec.gov"), fc_pt],
    );
    fc_series.allow_forecast = true;
    let rep_fc = svc.align_check(&[fc_series], &CalcOp::GrowthRate).unwrap();
    assert!(!rep_fc.passed);
    assert!(
        rep_fc
            .blocking_issues
            .iter()
            .any(|i| i.kind == AlignIssueKind::ForecastActualMixed)
    );

    // 6. MAD outlier + duplicate origin_root warnings (non-blocking)
    let outlier_dup = series(
        "out_dup",
        "a",
        "revenue",
        ComputeUnit::Dimensionless,
        vec![
            pt(1, "2025", Some(10.0), None, None, "same-origin.org"),
            pt(2, "2025", Some(11.0), None, None, "same-origin.org"),
            pt(3, "2025", Some(10.5), None, None, "other1.org"),
            pt(4, "2025", Some(10.2), None, None, "other2.org"),
            pt(5, "2025", Some(999.0), None, None, "other3.org"),
        ],
    );
    let rep_warn = svc
        .align_check(&[outlier_dup], &CalcOp::WeightedMean)
        .unwrap();
    assert!(rep_warn.passed);
    assert!(rep_warn.warnings.iter().any(
        |w| w.severity == AlignSeverity::Warning && w.kind == AlignIssueKind::MadOutlierWarning
    ));
    assert!(
        rep_warn
            .warnings
            .iter()
            .any(|w| w.kind == AlignIssueKind::DuplicateOriginRootWarning)
    );
}

#[test]
fn update_incremental_matches_full_recompute_within_tol() {
    let (_dir, _store, svc) = open_service(Some("t_dag"));

    let u = ComputeUnit::Money {
        currency: "USD".into(),
        period: MoneyPeriod::Yearly,
    };
    let s_a = series(
        "a",
        "co_a",
        "revenue",
        u.clone(),
        vec![pt(1, "2025", Some(100.0), None, None, "a.com")],
    );
    let s_b = series(
        "b",
        "co_b",
        "revenue",
        u.clone(),
        vec![pt(1, "2025", Some(250.0), None, None, "b.com")],
    );
    let s_c = series(
        "c",
        "co_c",
        "revenue",
        u.clone(),
        vec![pt(1, "2025", Some(150.0), None, None, "c.com")],
    );
    let s_local_x = series(
        "lx",
        "co_x",
        "cost",
        u.clone(),
        vec![pt(1, "2025", Some(40.0), None, None, "x.com")],
    );
    let s_local_y = series(
        "ly",
        "co_x",
        "cost",
        u.clone(),
        vec![pt(1, "2025", Some(10.0), None, None, "y.com")],
    );

    svc.with_dag_mut(|dag| {
        dag.register_input(s_a);
        dag.register_input(s_b);
        dag.register_input(s_c);
        dag.register_input(s_local_x);
        dag.register_input(s_local_y);

        // Global Rank node
        dag.add_node(DagNode::new(
            "rank_rev",
            CalcOp::Rank { descending: true },
            vec!["a".into(), "b".into(), "c".into()],
            ComputeUnit::Dimensionless,
        ))?;
        // Global ZScore node
        dag.add_node(DagNode::new(
            "z_rev",
            CalcOp::ZScoreNormalize,
            vec!["a".into(), "b".into(), "c".into()],
            ComputeUnit::Dimensionless,
        ))?;
        // Independent local node (should cache-hit when only `a` changes!)
        dag.add_node(DagNode::new(
            "local_sum",
            CalcOp::Add,
            vec!["lx".into(), "ly".into()],
            u,
        ))?;
        // Additional clean local node so dirty_ratio < 0.65 (2/4 = 0.5)
        dag.add_node(DagNode::new(
            "local_diff",
            CalcOp::Sub,
            vec!["lx".into(), "ly".into()],
            ComputeUnit::Money {
                currency: "USD".into(),
                period: MoneyPeriod::Yearly,
            },
        ))?;
        Ok(())
    })
    .unwrap();

    // Initial full evaluation
    let init = svc
        .incremental_update(ComputeInputDelta::NoOpVerify, true)
        .unwrap();
    assert_eq!(init.recomputed_nodes.len(), 4);
    assert_eq!(init.outputs["rank_rev"].values, vec![3.0, 1.0, 2.0]);

    // Modify single input `a` -> 300.0 (now highest!), verify incremental matches full & local nodes cache hit
    let s_a_new = series(
        "a",
        "co_a",
        "revenue",
        ComputeUnit::Money {
            currency: "USD".into(),
            period: MoneyPeriod::Yearly,
        },
        vec![pt(2, "2025", Some(300.0), None, None, "a.com")],
    );
    let inc = svc
        .incremental_update(
            ComputeInputDelta::InputModified {
                series_id: "a".into(),
                series: s_a_new,
            },
            true,
        )
        .unwrap();
    assert_eq!(inc.strategy, StrategyUsed::Incremental);
    assert!(inc.verified_against_full);
    assert!(inc.max_verification_delta <= 1e-9);
    assert_eq!(inc.outputs["rank_rev"].values, vec![1.0, 2.0, 3.0]);
    assert!(inc.cache_hits.contains(&"local_sum".to_owned()));
    assert!(inc.cache_hits.contains(&"local_diff".to_owned()));

    // Retract `c` from Global Rank/ZScore -> verified against full
    let ret = svc
        .incremental_update(
            ComputeInputDelta::InputRetracted {
                series_id: "c".into(),
            },
            true,
        )
        .unwrap();
    assert!(ret.verified_against_full);
    assert_eq!(ret.outputs["rank_rev"].values, vec![1.0, 2.0]);

    // Cycle detection
    let cyc_err = svc
        .with_dag_mut(|dag| {
            dag.add_node(DagNode::new(
                "local_sum",
                CalcOp::Add,
                vec!["local_sum".into()],
                ComputeUnit::Dimensionless,
            ))
        })
        .unwrap_err();
    assert!(matches!(cyc_err, ComputeError::CycleDetected(_)));
}

#[test]
fn scenario_strictly_isolated_from_observed_facts() {
    let (_dir, store, svc) = open_service(Some("t_scen"));

    let req = ScenarioRequest {
        scenario_id: "whatif_margin_opt".into(),
        base_calc_id: "calc_rev_2025".into(),
        assumptions: vec![
            AssumptionParam {
                name: "price_uplift".into(),
                base_value: 0.0,
                scenario_value: 0.1,
                bounds: (0.0, 0.3),
            },
            AssumptionParam {
                name: "volume_drop".into(),
                base_value: 0.0,
                scenario_value: 0.05,
                bounds: (0.0, 0.2),
            },
        ],
        model: ScenarioModel::LinearQuadratic {
            biases: vec![100.0],
            linear_coeffs: vec![vec![50.0, -30.0]],
            quad_coeffs: vec![vec![-40.0, 0.0]],
        },
        sweep: Some(SensitivitySpec {
            param_names: vec!["price_uplift".into()],
            grid_steps: 5,
            step_delta: 1e-4,
        }),
        optimize: Some(OptimizationSpec {
            objective: ObjectiveKind::MaximizeFirstOutput,
            linear_constraints: vec![LinearConstraint {
                coeffs: vec![1.0, 1.0],
                rhs: 0.25,
                kind: ConstraintKind::Le,
            }],
            max_iters: 100,
            step_size: 0.05,
        }),
        precision: PrecisionSpec::default(),
    };

    let res = svc.run_scenario(&req).unwrap();
    assert_eq!(res.epistemic, EpistemicKind::Hypothesis);
    assert_eq!(res.isolation, ScenarioIsolation::AssumptionOnly);
    assert_eq!(res.sensitivity.len(), 1);
    assert_eq!(res.sensitivity[0].grid_values.len(), 5);
    let opt = res.optimized.as_ref().unwrap();
    assert!(opt.feasible);
    assert!(opt.objective_value > res.base_outputs[0]);

    // Persisted in kscn, NEVER in kclc or DataGraph/Resolve!
    assert!(svc.get_scenario("whatif_margin_opt").unwrap().is_some());
    assert!(svc.get_calc("whatif_margin_opt").unwrap().is_none());
    let cs = store.compute_for(Some("t_scen"));
    assert!(cs.list_parts("kclc", &[]).unwrap().is_empty());
    assert!(!cs.list_parts("kscn", &[]).unwrap().is_empty());
}

#[test]
fn recipe_version_bump_and_standalone_zero_mesh_run() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(Config::new(dir.path())).unwrap());
    let svc = ComputeService::new(Arc::clone(&store), Some("t_rec".into())).unwrap();

    let u = ComputeUnit::Money {
        currency: "USD".into(),
        period: MoneyPeriod::Yearly,
    };
    let recipe_v1 = CalcRecipe {
        recipe_id: "gross_margin_pipe".into(),
        version: 1,
        description: "Gross profit and growth".into(),
        input_schema: vec![
            RecipeInputSlot {
                slot_name: "rev".into(),
                metric_key: "revenue".into(),
                expected_unit: u.clone(),
                required_flow: Some(FlowKind::PeriodStandalone),
                max_missing_rate: Some(0.0),
            },
            RecipeInputSlot {
                slot_name: "cogs".into(),
                metric_key: "revenue".into(),
                expected_unit: u.clone(),
                required_flow: Some(FlowKind::PeriodStandalone),
                max_missing_rate: Some(0.0),
            },
        ],
        dag_template: vec![RecipeStepTemplate {
            step_id: "gross_profit".into(),
            op: CalcOp::Sub,
            input_slots: vec!["rev".into(), "cogs".into()],
            output_unit: u.clone(),
            weights: vec![],
            missing_policy: Some(MissingPolicy::Reject),
        }],
        default_precision: PrecisionSpec::default(),
        applicability_bounds: BTreeMap::new(),
        validation_rules: vec!["rev >= cogs".into()],
    };

    let ref1 = svc.save_recipe(recipe_v1.clone()).unwrap();
    assert_eq!(ref1.version, 1);

    let mut bindings = BTreeMap::new();
    bindings.insert(
        "rev".into(),
        series(
            "rev_s",
            "acme",
            "revenue",
            u.clone(),
            vec![pt(1, "2025", Some(200.0), Some(1.0), None, "sec.gov")],
        ),
    );
    bindings.insert(
        "cogs".into(),
        series(
            "cogs_s",
            "acme",
            "revenue",
            u,
            vec![pt(1, "2025", Some(120.0), Some(1.0), None, "sec.gov")],
        ),
    );

    svc.with_dag_mut(|dag| {
        attach_recipe_to_dag(&recipe_v1, &bindings, "acme_2025", dag)?;
        Ok(())
    })
    .unwrap();

    let eval1 = svc
        .incremental_update(ComputeInputDelta::NoOpVerify, true)
        .unwrap();
    assert!((eval1.outputs["acme_2025::gross_profit"].values[0] - 80.0).abs() < 1e-9);

    // Bump recipe version -> dependent DAG node automatically marked dirty and re-evaluated
    let mut recipe_v2 = recipe_v1;
    recipe_v2.version = 2;
    recipe_v2.description = "Gross profit v2".into();
    let ref2 = svc.save_recipe(recipe_v2).unwrap();
    assert_eq!(ref2.version, 2);
    assert!(
        ref2.dirtied_dependents
            .contains(&"acme_2025::gross_profit".to_owned())
    );

    let eval2 = svc
        .incremental_update(ComputeInputDelta::NoOpVerify, true)
        .unwrap();
    assert!(
        eval2
            .recomputed_nodes
            .contains(&"acme_2025::gross_profit".to_owned())
    );

    // Standalone zero-Mesh delegated run + adaptive precision conclusion-flip guard
    let close_rank = series(
        "close_1",
        "e1",
        "score",
        ComputeUnit::Dimensionless,
        vec![pt(1, "2025", Some(10.0), Some(0.4), None, "s1.org")],
    );
    let close_rank_2 = series(
        "close_2",
        "e2",
        "score",
        ComputeUnit::Dimensionless,
        vec![pt(1, "2025", Some(10.2), Some(0.4), None, "s2.org")],
    );
    // margin = 0.2 <= 2 * 0.4 = 0.8 => triggers precision upgrade in klrn!
    let (delegated_art, learn_state) = svc
        .run_delegated_with_learn(&RunComputeRequest {
            request_id: "delegated_rank".into(),
            calc_request: Some(CalcRequest {
                calc_id: "delegated_rank_calc".into(),
                formula_id: "close_rank".into(),
                op: CalcOp::Rank { descending: true },
                inputs: vec![close_rank, close_rank_2],
                weights: vec![],
                matrix_lhs: None,
                matrix_rhs: None,
                precision: PrecisionSpec {
                    abs_tol: 1e-3,
                    rel_tol: 1e-3,
                    allow_approximate: true,
                    max_conclusion_flip_risk: 0.05,
                },
                missing_policy: MissingPolicy::Reject,
                correlation: 0.0,
                skip_align_check: false,
            }),
            recipe_id: None,
            recipe_version: None,
            recipe_bindings: BTreeMap::new(),
            remote_series_keys: vec![],
            budget: ExecutionBudgetSnapshot {
                max_cpu_threads: 2,
                memory_cap_bytes: 64 * 1024 * 1024,
                gpu_vram_cap_bytes: 0,
                deadline_ms: Some(5_000),
            },
            precision: PrecisionSpec {
                abs_tol: 1e-3,
                rel_tol: 1e-3,
                allow_approximate: true,
                max_conclusion_flip_risk: 0.05,
            },
            decision_threshold: None,
        })
        .unwrap();
    assert_eq!(delegated_art.values, vec![2.0, 1.0]);
    assert_eq!(learn_state.preferred_path, ExecutionPath::HighPrecision);
    assert_eq!(learn_state.precision_upgrades, 1);

    // Reopen Store from disk and verify persisted artifacts/recipes/learn/DAG survive!
    drop(svc);
    drop(store);
    let reopened = Arc::new(Store::open(Config::new(dir.path())).unwrap());
    let svc2 = ComputeService::new(reopened, Some("t_rec".into())).unwrap();
    assert_eq!(
        svc2.get_recipe("gross_margin_pipe", None)
            .unwrap()
            .unwrap()
            .version,
        2
    );
    assert_eq!(
        svc2.get_calc("delegated_rank_calc")
            .unwrap()
            .unwrap()
            .values,
        vec![2.0, 1.0]
    );
    assert_eq!(
        svc2.get_learn_state("close_rank")
            .unwrap()
            .unwrap()
            .precision_upgrades,
        1
    );
    let replay = svc2
        .incremental_update(ComputeInputDelta::NoOpVerify, true)
        .unwrap();
    assert!(
        replay
            .cache_hits
            .contains(&"acme_2025::gross_profit".to_owned())
    );
}

#[test]
fn error_propagation_taylor_and_interval_arithmetic() {
    let (_dir, _store, svc) = open_service(Some("t_err"));

    // 1. WeightedMean: x = [10 +/- 1, 20 +/- 2], weights = [1, 3]
    // mean = (10 + 60)/4 = 17.5
    // se = sqrt((0.25*1)^2 + (0.75*2)^2) = sqrt(0.0625 + 2.25) = sqrt(2.3125)
    let wm_series = series(
        "wm",
        "e1",
        "score",
        ComputeUnit::Dimensionless,
        vec![
            pt(1, "p1", Some(10.0), Some(1.0), Some((9.0, 11.0)), "s1"),
            pt(2, "p2", Some(20.0), Some(2.0), Some((18.0, 22.0)), "s2"),
        ],
    );
    let wm_art = svc
        .eval_calc(&CalcRequest {
            calc_id: "wm_1".into(),
            formula_id: "wm".into(),
            op: CalcOp::WeightedMean,
            inputs: vec![wm_series],
            weights: vec![1.0, 3.0],
            matrix_lhs: None,
            matrix_rhs: None,
            precision: PrecisionSpec::default(),
            missing_policy: MissingPolicy::Reject,
            correlation: 0.0,
            skip_align_check: false,
        })
        .unwrap();
    assert!((wm_art.values[0] - 17.5).abs() < 1e-12);
    assert!((wm_art.std_errs[0].unwrap() - 2.3125f64.sqrt()).abs() < 1e-12);
    let (iv_lo, iv_hi) = wm_art.intervals[0].unwrap();
    assert!((iv_lo - 15.75).abs() < 1e-12);
    assert!((iv_hi - 19.25).abs() < 1e-12);

    // 2. Ratio Div: a = 100 +/- 3 in [95, 105], b = 20 +/- 1 in [19, 21]
    // y = 5.0
    // se_y = sqrt((3/20)^2 + (100*1/400)^2) = sqrt(0.0225 + 0.0625) = sqrt(0.085)
    // interval = [95/21, 105/19]
    let a = series(
        "a",
        "e1",
        "rev",
        ComputeUnit::Money {
            currency: "USD".into(),
            period: MoneyPeriod::Yearly,
        },
        vec![pt(
            1,
            "2025",
            Some(100.0),
            Some(3.0),
            Some((95.0, 105.0)),
            "s1",
        )],
    );
    let b = series(
        "b",
        "e1",
        "shares",
        ComputeUnit::Base(UnitDim::COUNT),
        vec![pt(
            1,
            "2025",
            Some(20.0),
            Some(1.0),
            Some((19.0, 21.0)),
            "s2",
        )],
    );
    let div_art = svc
        .eval_calc(&CalcRequest {
            calc_id: "div_1".into(),
            formula_id: "eps".into(),
            op: CalcOp::Div,
            inputs: vec![a, b],
            weights: vec![],
            matrix_lhs: None,
            matrix_rhs: None,
            precision: PrecisionSpec::default(),
            missing_policy: MissingPolicy::Reject,
            correlation: 0.0,
            skip_align_check: false,
        })
        .unwrap();
    assert!((div_art.values[0] - 5.0).abs() < 1e-12);
    assert!((div_art.std_errs[0].unwrap() - 0.085f64.sqrt()).abs() < 1e-12);
    let (d_lo, d_hi) = div_art.intervals[0].unwrap();
    assert!((d_lo - 95.0 / 21.0).abs() < 1e-12);
    assert!((d_hi - 105.0 / 19.0).abs() < 1e-12);
}

#[test]
fn ols_regression_matmul_dot_and_moving_window() {
    let (_dir, _store, svc) = open_service(Some("t_mat"));

    // OLS: y = 3 + 2*x1 - 1*x2 + noise
    let x_mat = ComputeData::Matrix {
        rows: 5,
        cols: 2,
        data: vec![1.0, 0.0, 2.0, 1.0, 3.0, 0.0, 4.0, 2.0, 5.0, 1.0],
    };
    let y_vec = ComputeData::Vector(vec![5.0, 6.0, 9.0, 9.0, 12.0]);
    let ols_art = svc
        .eval_calc(&CalcRequest {
            calc_id: "ols_1".into(),
            formula_id: "ols".into(),
            op: CalcOp::OlsRegression {
                include_intercept: true,
            },
            inputs: vec![],
            weights: vec![],
            matrix_lhs: Some(x_mat),
            matrix_rhs: Some(y_vec),
            precision: PrecisionSpec::default(),
            missing_policy: MissingPolicy::Reject,
            correlation: 0.0,
            skip_align_check: true,
        })
        .unwrap();
    assert!((ols_art.values[0] - 3.0).abs() < 1e-9);
    assert!((ols_art.values[1] - 2.0).abs() < 1e-9);
    assert!((ols_art.values[2] + 1.0).abs() < 1e-9);
    assert!(ols_art.regression_dof.unwrap() > 0.0);

    // MatMul: (2x3) * (3x2)
    let lhs = ComputeData::Matrix {
        rows: 2,
        cols: 3,
        data: vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0],
    };
    let rhs = ComputeData::Matrix {
        rows: 3,
        cols: 2,
        data: vec![7.0, 8.0, 9.0, 10.0, 11.0, 12.0],
    };
    let mm_art = svc
        .eval_calc(&CalcRequest {
            calc_id: "mm_1".into(),
            formula_id: "mm".into(),
            op: CalcOp::MatMul,
            inputs: vec![],
            weights: vec![],
            matrix_lhs: Some(lhs),
            matrix_rhs: Some(rhs),
            precision: PrecisionSpec::default(),
            missing_policy: MissingPolicy::Reject,
            correlation: 0.0,
            skip_align_check: true,
        })
        .unwrap();
    assert_eq!(mm_art.values, vec![58.0, 64.0, 139.0, 154.0]);

    // MovingWindow(2)
    let mw_series = series(
        "mw",
        "e1",
        "price",
        ComputeUnit::Dimensionless,
        vec![
            pt(1, "d1", Some(10.0), Some(1.0), None, "s1"),
            pt(2, "d2", Some(20.0), Some(1.0), None, "s1"),
            pt(3, "d3", Some(30.0), Some(1.0), None, "s1"),
        ],
    );
    let mw_art = svc
        .eval_calc(&CalcRequest {
            calc_id: "mw_1".into(),
            formula_id: "mw".into(),
            op: CalcOp::MovingWindow { window: 2 },
            inputs: vec![mw_series],
            weights: vec![],
            matrix_lhs: None,
            matrix_rhs: None,
            precision: PrecisionSpec::default(),
            missing_policy: MissingPolicy::Reject,
            correlation: 0.0,
            skip_align_check: false,
        })
        .unwrap();
    assert_eq!(mw_art.values, vec![15.0, 25.0]);
}

#[test]
fn decoupled_fetcher_budget_growth_cagr_dot_and_missingness() {
    struct MockFetcher;
    impl crate::MeshFactsFetcher for MockFetcher {
        fn fetch_aligned_series(
            &self,
            _tenant: Option<&str>,
            series_keys: &[String],
            _budget: &pagesift_flow::ExecutionBudget,
        ) -> Result<Vec<AlignedInputSeries>, ComputeError> {
            Ok(series_keys
                .iter()
                .map(|k| {
                    series(
                        k,
                        "remote_co",
                        "revenue",
                        ComputeUnit::Money {
                            currency: "USD".into(),
                            period: MoneyPeriod::Yearly,
                        },
                        vec![
                            pt(
                                1,
                                "2023",
                                Some(100.0),
                                Some(1.0),
                                Some((99.0, 101.0)),
                                "sec.gov",
                            ),
                            pt(
                                2,
                                "2024",
                                Some(121.0),
                                Some(1.2),
                                Some((119.0, 123.0)),
                                "sec.gov",
                            ),
                            pt(
                                3,
                                "2025",
                                Some(144.0),
                                Some(1.5),
                                Some((141.0, 147.0)),
                                "sec.gov",
                            ),
                        ],
                    )
                })
                .collect())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(Config::new(dir.path())).unwrap());
    let svc =
        ComputeService::with_fetcher(store, Some("t_fetch".into()), Arc::new(MockFetcher)).unwrap();

    // 1. Decoupled MeshFactsFetcher + CAGR: (144 / 100)^(1/2) - 1 = 0.2
    let cagr_art = svc
        .run_delegated(&RunComputeRequest {
            request_id: "fetch_cagr".into(),
            calc_request: Some(CalcRequest {
                calc_id: "cagr_remote".into(),
                formula_id: "cagr_2yr".into(),
                op: CalcOp::Cagr,
                inputs: vec![],
                weights: vec![],
                matrix_lhs: None,
                matrix_rhs: None,
                precision: PrecisionSpec::default(),
                missing_policy: MissingPolicy::Reject,
                correlation: 0.0,
                skip_align_check: false,
            }),
            recipe_id: None,
            recipe_version: None,
            recipe_bindings: BTreeMap::new(),
            remote_series_keys: vec!["remote_rev".into()],
            budget: ExecutionBudgetSnapshot {
                max_cpu_threads: 1,
                memory_cap_bytes: 16 * 1024 * 1024,
                gpu_vram_cap_bytes: 0,
                deadline_ms: Some(2_000),
            },
            precision: PrecisionSpec::default(),
            decision_threshold: None,
        })
        .unwrap();
    assert!((cagr_art.values[0] - 0.2).abs() < 1e-12);
    assert!(cagr_art.std_errs[0].unwrap() > 0.0);
    assert!(cagr_art.intervals[0].is_some());

    // 2. GrowthRate: [100 -> 121 -> 144] => [0.21, 23/121]
    let g_series = series(
        "g",
        "co",
        "revenue",
        ComputeUnit::Money {
            currency: "USD".into(),
            period: MoneyPeriod::Yearly,
        },
        vec![
            pt(1, "2023", Some(100.0), Some(1.0), None, "s"),
            pt(2, "2024", Some(121.0), Some(1.0), None, "s"),
            pt(3, "2025", Some(144.0), Some(1.0), None, "s"),
        ],
    );
    let g_art = svc
        .eval_calc(&CalcRequest {
            calc_id: "g_1".into(),
            formula_id: "growth".into(),
            op: CalcOp::GrowthRate,
            inputs: vec![g_series.clone()],
            weights: vec![],
            matrix_lhs: None,
            matrix_rhs: None,
            precision: PrecisionSpec::default(),
            missing_policy: MissingPolicy::Reject,
            correlation: 0.0,
            skip_align_check: false,
        })
        .unwrap();
    assert!((g_art.values[0] - 0.21).abs() < 1e-12);
    assert!((g_art.values[1] - 23.0 / 121.0).abs() < 1e-12);

    // 3. BudgetExceeded when memory_cap_bytes is smaller than input working set
    let budget_err = svc
        .run_delegated(&RunComputeRequest {
            request_id: "over_budget".into(),
            calc_request: Some(CalcRequest {
                calc_id: "g_over".into(),
                formula_id: "growth".into(),
                op: CalcOp::GrowthRate,
                inputs: vec![g_series],
                weights: vec![],
                matrix_lhs: None,
                matrix_rhs: None,
                precision: PrecisionSpec::default(),
                missing_policy: MissingPolicy::Reject,
                correlation: 0.0,
                skip_align_check: false,
            }),
            recipe_id: None,
            recipe_version: None,
            recipe_bindings: BTreeMap::new(),
            remote_series_keys: vec![],
            budget: ExecutionBudgetSnapshot {
                max_cpu_threads: 1,
                memory_cap_bytes: 8,
                gpu_vram_cap_bytes: 0,
                deadline_ms: None,
            },
            precision: PrecisionSpec::default(),
            decision_threshold: None,
        })
        .unwrap_err();
    assert!(matches!(budget_err, ComputeError::BudgetExceeded(_)));

    // 4. ExcessiveMissingness blocked in Align
    let miss_s = series(
        "miss",
        "co",
        "revenue",
        ComputeUnit::Dimensionless,
        vec![
            pt(1, "2024", Some(10.0), None, None, "s"),
            pt(2, "2025", None, None, None, "s"),
        ],
    );
    let rep = svc.align_check(&[miss_s], &CalcOp::WeightedMean).unwrap();
    assert!(!rep.passed);
    assert!(
        rep.blocking_issues
            .iter()
            .any(|i| i.kind == AlignIssueKind::ExcessiveMissingness)
    );

    // 5. Dot product with Taylor std_err
    let d1 = series(
        "d1",
        "co",
        "qty",
        ComputeUnit::Base(UnitDim::COUNT),
        vec![
            pt(1, "p1", Some(2.0), Some(0.1), None, "s1"),
            pt(2, "p2", Some(3.0), Some(0.2), None, "s1"),
        ],
    );
    let d2 = series(
        "d2",
        "co",
        "price",
        ComputeUnit::Money {
            currency: "USD".into(),
            period: MoneyPeriod::OneTime,
        },
        vec![
            pt(1, "p1", Some(10.0), Some(0.5), None, "s2"),
            pt(2, "p2", Some(20.0), Some(1.0), None, "s2"),
        ],
    );
    let dot_art = svc
        .eval_calc(&CalcRequest {
            calc_id: "dot_1".into(),
            formula_id: "dot".into(),
            op: CalcOp::Dot,
            inputs: vec![d1, d2],
            weights: vec![],
            matrix_lhs: None,
            matrix_rhs: None,
            precision: PrecisionSpec::default(),
            missing_policy: MissingPolicy::Reject,
            correlation: 0.0,
            skip_align_check: false,
        })
        .unwrap();
    assert!((dot_art.values[0] - 80.0).abs() < 1e-12);
    assert!(dot_art.std_errs[0].unwrap() > 0.0);
}

#[test]
fn default_diamond_dag_align_enabled_and_preserves_mismatch_guards() {
    let (_dir, _store, svc) = open_service(Some("t_diamond"));
    let usd = ComputeUnit::Money {
        currency: "USD".into(),
        period: MoneyPeriod::Yearly,
    };
    let s1 = series(
        "s1",
        "acme",
        "revenue",
        usd.clone(),
        vec![pt(
            1,
            "2025",
            Some(100.0),
            Some(1.0),
            Some((98.0, 102.0)),
            "s1.gov",
        )],
    );
    let s2 = series(
        "s2",
        "acme",
        "revenue",
        usd.clone(),
        vec![pt(
            1,
            "2025",
            Some(50.0),
            Some(1.0),
            Some((49.0, 51.0)),
            "s2.gov",
        )],
    );
    let s3 = series(
        "s3",
        "acme",
        "multiplier",
        ComputeUnit::Ratio,
        vec![pt(1, "2025", Some(2.0), None, None, "s3.gov")],
    );

    svc.with_dag_mut(|dag| {
        dag.register_input(s1);
        dag.register_input(s2);
        dag.register_input(s3);
        dag.add_node(DagNode::new(
            "b1",
            CalcOp::Add,
            vec!["s1".into(), "s2".into()],
            usd.clone(),
        ))?;
        dag.add_node(DagNode::new(
            "b2",
            CalcOp::Mul,
            vec!["s1".into(), "s3".into()],
            usd.clone(),
        ))?;
        dag.add_node(DagNode::new(
            "d_top",
            CalcOp::Add,
            vec!["b1".into(), "b2".into()],
            usd.clone(),
        ))?;
        dag.add_node(DagNode::new(
            "d_mul",
            CalcOp::Mul,
            vec!["b1".into(), "b2".into()],
            usd.multiply(&usd),
        ))?;
        // Clean siblings so modifying `s2` yields dirty_ratio = 3/6 = 0.50 < 0.65 (Incremental).
        dag.add_node(DagNode::new(
            "c1",
            CalcOp::Add,
            vec!["s1".into(), "s1".into()],
            usd.clone(),
        ))?;
        dag.add_node(DagNode::new(
            "c2",
            CalcOp::Mul,
            vec!["s1".into(), "s3".into()],
            usd.clone(),
        ))?;
        Ok(())
    })
    .unwrap();

    // Default DagNode::new has skip_align_check = false; full + verify_against_full must pass.
    let init = svc
        .incremental_update(ComputeInputDelta::NoOpVerify, true)
        .unwrap();
    assert!(init.verified_against_full);
    assert!((init.outputs["d_top"].values[0] - 350.0).abs() < 1e-9);
    assert!((init.outputs["d_mul"].values[0] - 30_000.0).abs() < 1e-9);

    // Modifying only s2 keeps b2 as a cache hit while verifying incremental == full.
    let s2_upd = series(
        "s2",
        "acme",
        "revenue",
        usd.clone(),
        vec![pt(
            2,
            "2025",
            Some(80.0),
            Some(1.0),
            Some((79.0, 81.0)),
            "s2.gov",
        )],
    );
    let inc = svc
        .incremental_update(
            ComputeInputDelta::InputModified {
                series_id: "s2".into(),
                series: s2_upd,
            },
            true,
        )
        .unwrap();
    assert_eq!(inc.strategy, StrategyUsed::Incremental);
    assert!(inc.verified_against_full);
    assert!(inc.cache_hits.contains(&"b2".to_owned()));
    assert!((inc.outputs["d_top"].values[0] - 380.0).abs() < 1e-9);

    // Alignment guards remain active: EUR branch vs USD branch must still fail AlignBlocked.
    let eur = ComputeUnit::Money {
        currency: "EUR".into(),
        period: MoneyPeriod::Yearly,
    };
    let s_eur = series(
        "s_eur",
        "acme",
        "revenue",
        eur.clone(),
        vec![pt(1, "2025", Some(40.0), None, None, "eur.gov")],
    );
    let err_unit = svc
        .with_dag_mut(|dag| {
            dag.register_input(s_eur);
            dag.add_node(DagNode::new(
                "b_eur",
                CalcOp::Add,
                vec!["s_eur".into(), "s_eur".into()],
                eur,
            ))?;
            dag.add_node(DagNode::new(
                "bad_top",
                CalcOp::Add,
                vec!["b1".into(), "b_eur".into()],
                usd.clone(),
            ))?;
            dag.evaluate_dag(true, None)
        })
        .unwrap_err();
    assert!(matches!(err_unit, ComputeError::AlignBlocked(_)));

    // Mismatched raw leaf metrics in a DagNode must still fail AlignBlocked(EntityOrMetricMismatch).
    let mut bad_dag = crate::update::ComputeDag::new();
    bad_dag.register_input(series(
        "r1",
        "acme",
        "revenue",
        usd.clone(),
        vec![pt(1, "2025", Some(10.0), None, None, "a.gov")],
    ));
    bad_dag.register_input(series(
        "c1",
        "acme",
        "headcount",
        usd.clone(),
        vec![pt(1, "2025", Some(5.0), None, None, "b.gov")],
    ));
    bad_dag
        .add_node(DagNode::new(
            "bad_leaf",
            CalcOp::Add,
            vec!["r1".into(), "c1".into()],
            usd,
        ))
        .unwrap();
    let err_leaf = bad_dag.evaluate_dag(true, None).unwrap_err();
    assert!(matches!(
        err_leaf,
        ComputeError::AlignBlocked(ref issues)
            if issues.iter().any(|i| i.kind == AlignIssueKind::EntityOrMetricMismatch)
    ));
}

#[test]
fn nan_interval_rejected_with_non_finite_result() {
    let (_dir, _store, svc) = open_service(Some("t_nan_iv"));
    let a = series(
        "a",
        "acme",
        "margin",
        ComputeUnit::Percent,
        vec![pt(
            1,
            "2025",
            Some(50.0),
            None,
            Some((f64::NAN, 10.0)),
            "s1.gov",
        )],
    );
    let b = series(
        "b",
        "acme",
        "margin",
        ComputeUnit::Ratio,
        vec![pt(1, "2025", Some(0.5), None, Some((0.4, 0.6)), "s2.gov")],
    );

    for skip_align_check in [false, true] {
        let err = svc
            .eval_calc(&CalcRequest {
                calc_id: format!("nan_iv_{skip_align_check}"),
                formula_id: "margin_sum".into(),
                op: CalcOp::Add,
                inputs: vec![a.clone(), b.clone()],
                weights: vec![],
                matrix_lhs: None,
                matrix_rhs: None,
                precision: PrecisionSpec::default(),
                missing_policy: MissingPolicy::Reject,
                correlation: 0.0,
                skip_align_check,
            })
            .unwrap_err();
        assert!(matches!(err, ComputeError::NonFiniteResult(_)));
    }
}

#[test]
fn percent_ratio_scaling_applied_when_skip_align_check_true() {
    let (_dir, _store, svc) = open_service(Some("t_pct_ratio"));
    let pct = series(
        "pct",
        "acme",
        "margin",
        ComputeUnit::Percent,
        vec![pt(
            1,
            "2025",
            Some(50.0),
            Some(1.0),
            Some((48.0, 52.0)),
            "s1.gov",
        )],
    );
    let ratio = series(
        "rat",
        "acme",
        "margin",
        ComputeUnit::Ratio,
        vec![pt(
            1,
            "2025",
            Some(0.5),
            Some(0.02),
            Some((0.45, 0.55)),
            "s2.gov",
        )],
    );

    // 50% + 0.5 (skip_align_check = true) => 100% (with std_err & interval scaled by 100)
    let add_pct = svc
        .eval_calc(&CalcRequest {
            calc_id: "pct_plus_ratio".into(),
            formula_id: "pct_ratio_add".into(),
            op: CalcOp::Add,
            inputs: vec![pct.clone(), ratio.clone()],
            weights: vec![],
            matrix_lhs: None,
            matrix_rhs: None,
            precision: PrecisionSpec::default(),
            missing_policy: MissingPolicy::Reject,
            correlation: 0.0,
            skip_align_check: true,
        })
        .unwrap();
    assert_eq!(add_pct.lineage.unit, ComputeUnit::Percent);
    assert!((add_pct.values[0] - 100.0).abs() < 1e-12);
    assert!((add_pct.std_errs[0].unwrap() - 5.0f64.sqrt()).abs() < 1e-12);
    let (lo, hi) = add_pct.intervals[0].unwrap();
    assert!((lo - 93.0).abs() < 1e-12);
    assert!((hi - 107.0).abs() < 1e-12);

    // 0.5 - 25% (skip_align_check = true) => 0.25 Ratio
    let pct_sub = series(
        "pct_sub",
        "acme",
        "margin",
        ComputeUnit::Percent,
        vec![pt(
            1,
            "2025",
            Some(25.0),
            None,
            Some((20.0, 30.0)),
            "s3.gov",
        )],
    );
    let sub_ratio = svc
        .eval_calc(&CalcRequest {
            calc_id: "ratio_minus_pct".into(),
            formula_id: "ratio_pct_sub".into(),
            op: CalcOp::Sub,
            inputs: vec![ratio, pct_sub],
            weights: vec![],
            matrix_lhs: None,
            matrix_rhs: None,
            precision: PrecisionSpec::default(),
            missing_policy: MissingPolicy::Reject,
            correlation: 0.0,
            skip_align_check: true,
        })
        .unwrap();
    assert_eq!(sub_ratio.lineage.unit, ComputeUnit::Ratio);
    assert!((sub_ratio.values[0] - 0.25).abs() < 1e-12);
    let (slo, shi) = sub_ratio.intervals[0].unwrap();
    assert!((slo - 0.15).abs() < 1e-12);
    assert!((shi - 0.35).abs() < 1e-12);
}
