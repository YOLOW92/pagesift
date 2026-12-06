//! `pagesift compute` subcommands for 1.9 Compute alignment, quantitative calculations,
//! incremental DAG updates, isolated Hypothesis scenarios, versioned recipes, delegated runs,
//! and compute calibration inspection.

use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use pagesift::mcr_ops::{compute_for_tenant, load_request_object, parse_finite_f64};
use serde_json::{Map, Value, json};

use crate::commands::mesh::{McrCommonArgs, execute_mcr, print_mcr_json};

#[derive(Args)]
pub(crate) struct ComputeArgs {
    #[command(flatten)]
    pub(crate) common: McrCommonArgs,
    #[command(subcommand)]
    pub(crate) action: Option<ComputeCommand>,
}

#[derive(Subcommand)]
pub(crate) enum ComputeCommand {
    /// Send a raw JSON Compute request (via positional JSON/"-", --file, or --input-json)
    #[command(visible_alias = "request", alias = "call")]
    Raw {
        /// Optional inline JSON object or "-" to read stdin
        payload: Option<String>,
    },
    /// Run unit, currency, calendar, and missing-value alignment checks
    Align {
        #[arg(long)]
        op: Option<String>,
    },
    /// Evaluate a deterministic calculation with full lineage
    Calc(Box<ComputeCalcCmd>),
    /// Apply incremental updates to the persisted Compute DAG
    Update {
        #[arg(long)]
        op: Option<String>,
        #[arg(long)]
        graph_id: Option<String>,
        #[arg(long)]
        no_verify_full: bool,
    },
    /// Run or inspect strictly isolated Hypothesis/AssumptionOnly scenarios
    Scenario {
        #[arg(long)]
        op: Option<String>,
        #[arg(long)]
        scenario_id: Option<String>,
    },
    /// List, save, inspect, or execute versioned calculation recipes
    #[command(visible_alias = "recipe")]
    Recipes {
        #[command(subcommand)]
        action: Option<ComputeRecipeCommand>,
    },
    /// Run a delegated, budget-constrained calculation or recipe
    Run {
        #[arg(long)]
        op: Option<String>,
        #[arg(long)]
        recipe_id: Option<String>,
        #[arg(long)]
        version: Option<u64>,
        #[arg(long)]
        formula: Option<String>,
        #[arg(long)]
        deadline_ms: Option<u64>,
        #[arg(long)]
        memory_cap_bytes: Option<u64>,
        #[arg(long, allow_hyphen_values = true)]
        decision_threshold: Option<String>,
    },
    /// List recorded calculation artifacts or inspect one by --calc-id
    Runs {
        #[arg(long)]
        calc_id: Option<String>,
    },
    /// Inspect persisted Compute learn states
    Learn {
        #[arg(long)]
        scope_id: Option<String>,
    },
}

#[derive(Args)]
pub(crate) struct ComputeCalcCmd {
    #[arg(long)]
    pub(crate) op: Option<String>,
    #[arg(long, allow_hyphen_values = true)]
    pub(crate) base: Option<String>,
    #[arg(long, allow_hyphen_values = true)]
    pub(crate) curr: Option<String>,
    #[arg(long)]
    pub(crate) base_period: Option<String>,
    #[arg(long)]
    pub(crate) curr_period: Option<String>,
    #[arg(long)]
    pub(crate) source_id: Option<String>,
    #[arg(long)]
    pub(crate) metric: Option<String>,
    #[arg(long)]
    pub(crate) entity: Option<String>,
    #[arg(long)]
    pub(crate) unit: Option<String>,
    #[arg(long = "value", allow_hyphen_values = true)]
    pub(crate) values: Vec<String>,
    #[arg(long = "weight", allow_hyphen_values = true)]
    pub(crate) weights: Vec<String>,
    #[arg(long)]
    pub(crate) calc_id: Option<String>,
    #[arg(long)]
    pub(crate) formula_id: Option<String>,
    #[arg(long)]
    pub(crate) window: Option<usize>,
    #[arg(long)]
    pub(crate) descending: Option<bool>,
    #[arg(long)]
    pub(crate) no_intercept: bool,
    #[arg(long, allow_hyphen_values = true)]
    pub(crate) correlation: Option<String>,
    #[arg(long)]
    pub(crate) skip_align_check: bool,
}

#[derive(Subcommand)]
pub(crate) enum ComputeRecipeCommand {
    /// List saved recipes
    List,
    /// Save a recipe from --file or --input-json
    Save,
    /// Fetch a specific saved recipe by ID and optional version
    Get {
        pos_id: Option<String>,
        #[arg(long, alias = "recipe-id")]
        id: Option<String>,
        #[arg(long)]
        version: Option<u64>,
    },
    /// Execute a saved recipe via the delegated Compute runner
    Run {
        pos_id: Option<String>,
        #[arg(long, alias = "recipe-id")]
        id: Option<String>,
        #[arg(long)]
        version: Option<u64>,
    },
}

pub(crate) fn run(args: ComputeArgs, cfg: pagesift::config::Config) -> Result<ExitCode> {
    let ComputeArgs { common, action } = args;

    let req_map = match action {
        None => {
            if common.file.is_none() && common.input_json.is_none() {
                bail!(
                    "compute requires a subcommand or raw JSON input (--file <path|-> or --input-json <json>)"
                );
            }
            load_request_object(common.file.as_deref(), common.input_json.as_deref(), None)?
        }
        Some(ComputeCommand::Raw { payload }) => load_request_object(
            common.file.as_deref(),
            common.input_json.as_deref(),
            payload.as_deref(),
        )?,
        Some(ComputeCommand::Align { op }) => {
            let mut map = base_map(&common, "align")?;
            if let Some(o) = op {
                map.insert("op".to_owned(), Value::String(o));
            }
            map
        }
        Some(ComputeCommand::Calc(cmd)) => build_calc_request(&common, *cmd)?,
        Some(ComputeCommand::Update {
            op,
            graph_id,
            no_verify_full,
        }) => {
            let mut map = base_map(&common, "update")?;
            if let Some(o) = op {
                map.insert("op".to_owned(), Value::String(o));
            }
            if let Some(gid) = graph_id {
                map.insert("graphId".to_owned(), Value::String(gid));
            }
            if no_verify_full {
                map.insert("verifyAgainstFull".to_owned(), json!(false));
            }
            map
        }
        Some(ComputeCommand::Scenario { op, scenario_id }) => {
            let mut map = base_map(&common, "scenario")?;
            if let Some(o) = op {
                map.insert("op".to_owned(), Value::String(o));
            }
            if let Some(sid) = scenario_id {
                map.insert("scenarioId".to_owned(), Value::String(sid));
            }
            map
        }
        Some(ComputeCommand::Recipes { action }) => build_recipe_request(&common, action)?,
        Some(ComputeCommand::Run {
            op,
            recipe_id,
            version,
            formula,
            deadline_ms,
            memory_cap_bytes,
            decision_threshold,
        }) => {
            let mut map = base_map(&common, "run")?;
            if let Some(o) = op {
                map.insert("op".to_owned(), Value::String(o));
            }
            if let Some(rid) = recipe_id {
                map.insert("recipeId".to_owned(), Value::String(rid));
            }
            if let Some(v) = version {
                map.insert("recipeVersion".to_owned(), json!(v));
            }
            if let Some(f) = formula {
                map.insert("formula".to_owned(), Value::String(f));
            }
            if let Some(dl) = deadline_ms {
                map.insert("deadlineMs".to_owned(), json!(dl));
            }
            if let Some(mc) = memory_cap_bytes {
                map.insert("memoryCapBytes".to_owned(), json!(mc));
            }
            if let Some(dt_raw) = decision_threshold {
                let dt = parse_finite_f64("--decision-threshold", &dt_raw)?;
                map.insert("decisionThreshold".to_owned(), json!(dt));
            }
            map
        }
        Some(ComputeCommand::Runs { calc_id }) => {
            let mut map = base_map(&common, "runs")?;
            if let Some(cid) = calc_id {
                map.insert("calcId".to_owned(), Value::String(cid));
            }
            map
        }
        Some(ComputeCommand::Learn { scope_id }) => {
            let mut map = base_map(&common, "learn")?;
            if let Some(sid) = scope_id {
                map.insert("scopeId".to_owned(), Value::String(sid));
            }
            map
        }
    };

    let out = execute_mcr(&cfg, &common, |scraper, tenant| async move {
        let res = compute_for_tenant(&scraper, tenant.as_deref(), Value::Object(req_map)).await;
        Ok((scraper, res))
    })?;

    print_mcr_json(&out)?;
    Ok(ExitCode::SUCCESS)
}

fn base_map(common: &McrCommonArgs, action: &str) -> Result<Map<String, Value>> {
    let mut map = load_request_object(common.file.as_deref(), common.input_json.as_deref(), None)?;
    map.insert("action".to_owned(), Value::String(action.to_owned()));
    Ok(map)
}

fn build_calc_request(common: &McrCommonArgs, cmd: ComputeCalcCmd) -> Result<Map<String, Value>> {
    let mut map = base_map(common, "calc")?;
    if let Some(op) = cmd.op {
        map.insert("op".to_owned(), Value::String(op));
    }
    if let Some(base_raw) = cmd.base {
        let v = parse_finite_f64("--base", &base_raw)?;
        map.insert("base".to_owned(), json!(v));
    }
    if let Some(curr_raw) = cmd.curr {
        let v = parse_finite_f64("--curr", &curr_raw)?;
        map.insert("curr".to_owned(), json!(v));
    }
    if let Some(bp) = cmd.base_period {
        map.insert("basePeriod".to_owned(), Value::String(bp));
    }
    if let Some(cp) = cmd.curr_period {
        map.insert("currPeriod".to_owned(), Value::String(cp));
    }
    if let Some(sid) = cmd.source_id {
        map.insert("sourceId".to_owned(), Value::String(sid));
    }
    if let Some(m) = cmd.metric {
        map.insert("metric".to_owned(), Value::String(m));
    }
    if let Some(e) = cmd.entity {
        map.insert("entity".to_owned(), Value::String(e));
    }
    if let Some(u) = cmd.unit {
        map.insert("unit".to_owned(), Value::String(u));
    }
    if !cmd.values.is_empty() {
        let mut parsed = Vec::with_capacity(cmd.values.len());
        for raw in &cmd.values {
            parsed.push(parse_finite_f64("--value", raw)?);
        }
        map.insert("values".to_owned(), json!(parsed));
    }
    if !cmd.weights.is_empty() {
        let mut parsed = Vec::with_capacity(cmd.weights.len());
        for raw in &cmd.weights {
            parsed.push(parse_finite_f64("--weight", raw)?);
        }
        map.insert("weights".to_owned(), json!(parsed));
    }
    if let Some(cid) = cmd.calc_id {
        map.insert("calcId".to_owned(), Value::String(cid));
    }
    if let Some(fid) = cmd.formula_id {
        map.insert("formulaId".to_owned(), Value::String(fid));
    }
    if let Some(w) = cmd.window {
        map.insert("window".to_owned(), json!(w));
    }
    if let Some(desc) = cmd.descending {
        map.insert("descending".to_owned(), json!(desc));
    }
    if cmd.no_intercept {
        map.insert("includeIntercept".to_owned(), json!(false));
    }
    if let Some(corr_raw) = cmd.correlation {
        let c = parse_finite_f64("--correlation", &corr_raw)?;
        map.insert("correlation".to_owned(), json!(c));
    }
    if cmd.skip_align_check {
        map.insert("skipAlignCheck".to_owned(), json!(true));
    }
    Ok(map)
}

fn build_recipe_request(
    common: &McrCommonArgs,
    action: Option<ComputeRecipeCommand>,
) -> Result<Map<String, Value>> {
    match action {
        None => base_map(common, "recipes"),
        Some(ComputeRecipeCommand::List) => {
            let mut map = base_map(common, "recipes")?;
            map.insert("op".to_owned(), Value::String("list".to_owned()));
            Ok(map)
        }
        Some(ComputeRecipeCommand::Save) => {
            let mut map = base_map(common, "recipes")?;
            map.insert("op".to_owned(), Value::String("save".to_owned()));
            Ok(map)
        }
        Some(ComputeRecipeCommand::Get {
            pos_id,
            id,
            version,
        }) => {
            let mut map = base_map(common, "recipe_get")?;
            if let Some(rid) = id.or(pos_id) {
                map.insert("recipeId".to_owned(), Value::String(rid));
            }
            if let Some(v) = version {
                map.insert("version".to_owned(), json!(v));
            }
            Ok(map)
        }
        Some(ComputeRecipeCommand::Run {
            pos_id,
            id,
            version,
        }) => {
            let mut map = base_map(common, "run")?;
            if let Some(rid) = id.or(pos_id) {
                map.insert("recipeId".to_owned(), Value::String(rid));
            }
            if let Some(v) = version {
                map.insert("recipeVersion".to_owned(), json!(v));
            }
            Ok(map)
        }
    }
}
