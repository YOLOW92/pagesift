//! `pagesift runtime` subcommands for 2.0 Runtime task compilation, step routing, durable
//! execution, inspection, lifecycle controls, composition, events, history, and templates.

use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use pagesift::mcr_ops::{load_request_object, runtime_for_tenant};
use serde_json::{Map, Value, json};

use crate::commands::mesh::{McrCommonArgs, execute_mcr, print_mcr_json};

#[derive(Args)]
pub(crate) struct RuntimeArgs {
    #[command(flatten)]
    pub(crate) common: McrCommonArgs,
    #[command(subcommand)]
    pub(crate) action: Option<RuntimeCommand>,
}

#[derive(Subcommand)]
pub(crate) enum RuntimeCommand {
    /// Send a raw JSON Runtime request (via positional JSON/"-", --file, or --input-json)
    #[command(visible_alias = "request", alias = "call")]
    Raw {
        /// Optional inline JSON object or "-" to read stdin
        payload: Option<String>,
    },
    /// Compile a task contract into a deterministic execution plan without running it
    Compile {
        #[arg(long)]
        goal: Option<String>,
        #[arg(long = "url")]
        target_urls: Vec<String>,
        #[arg(long)]
        task_id: Option<String>,
        #[arg(long, value_parser = ["Native", "Assisted", "Model", "Budget", "native", "assisted", "model", "budget"])]
        route_mode: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        explain: bool,
    },
    /// Evaluate deterministic routing policy for a step within a task contract
    Route {
        #[arg(long)]
        goal: Option<String>,
        #[arg(long, value_parser = ["Native", "Assisted", "Model", "Budget", "native", "assisted", "model", "budget"])]
        route_mode: Option<String>,
    },
    /// Submit and execute a runtime task contract
    #[command(visible_alias = "run", alias = "create")]
    Submit(Box<RuntimeSubmitCmd>),
    /// List persisted runtime tasks for the current tenant
    #[command(visible_alias = "list")]
    Tasks,
    /// Inspect live state and plan bundle for a persisted task
    #[command(visible_alias = "inspect")]
    Get {
        task_id: Option<String>,
        #[arg(long = "task-id")]
        task_id_flag: Option<String>,
    },
    /// Pause an active runtime task
    Pause {
        task_id: Option<String>,
        #[arg(long = "task-id")]
        task_id_flag: Option<String>,
    },
    /// Cancel a runtime task and fence future writes
    #[command(visible_alias = "delete")]
    Cancel {
        task_id: Option<String>,
        #[arg(long = "task-id")]
        task_id_flag: Option<String>,
    },
    /// Partially recompile a task after a step failure while preserving completed snapshots
    Recompile {
        task_id: Option<String>,
        #[arg(long = "task-id")]
        task_id_flag: Option<String>,
        #[arg(long)]
        failed_step_id: Option<String>,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Resume paused or interrupted tasks for the current tenant (or one specific task)
    Resume {
        task_id: Option<String>,
        #[arg(long = "task-id")]
        task_id_flag: Option<String>,
    },
    /// Retry an existing task contract as a new execution
    Retry {
        task_id: Option<String>,
        #[arg(long = "task-id")]
        task_id_flag: Option<String>,
    },
    /// Compose a multi-task dependency DAG (pass CompositeTaskSpec via --file or --input-json)
    Compose,
    /// Inspect lifecycle and ControlPlaneFence audit events for a task
    Events {
        task_id: Option<String>,
        #[arg(long = "task-id")]
        task_id_flag: Option<String>,
        #[arg(long)]
        after_seq: Option<u64>,
        #[arg(long)]
        limit: Option<u64>,
    },
    /// Inspect persisted plan version and completed step snapshots for a task
    History {
        task_id: Option<String>,
        #[arg(long = "task-id")]
        task_id_flag: Option<String>,
    },
    /// Inspect learned plan experience templates for the current tenant
    Learn,
    /// List matured and candidate plan experience templates
    Templates,
}

#[derive(Args)]
pub(crate) struct RuntimeSubmitCmd {
    #[arg(long)]
    pub(crate) goal: Option<String>,
    #[arg(long = "url")]
    pub(crate) target_urls: Vec<String>,
    #[arg(long)]
    pub(crate) task_id: Option<String>,
    #[arg(long = "allowed-host")]
    pub(crate) allowed_hosts: Vec<String>,
    #[arg(long, value_parser = ["Native", "Assisted", "Model", "Budget", "native", "assisted", "model", "budget"])]
    pub(crate) route_mode: Option<String>,
    #[arg(long)]
    pub(crate) continuous: bool,
    #[arg(long)]
    pub(crate) max_pages: Option<u64>,
    #[arg(long)]
    pub(crate) max_wall_ms: Option<u64>,
    #[arg(long)]
    pub(crate) allow_remote_mesh: bool,
    #[arg(long)]
    pub(crate) allow_external_llm: bool,
    #[arg(long)]
    pub(crate) allow_local_model: bool,
}

pub(crate) fn run(args: RuntimeArgs, cfg: pagesift::config::Config) -> Result<ExitCode> {
    let RuntimeArgs { common, action } = args;

    let req_map = match action {
        None => {
            if common.file.is_none() && common.input_json.is_none() {
                bail!(
                    "runtime requires a subcommand or raw JSON input (--file <path|-> or --input-json <json>)"
                );
            }
            load_request_object(common.file.as_deref(), common.input_json.as_deref(), None)?
        }
        Some(RuntimeCommand::Raw { payload }) => load_request_object(
            common.file.as_deref(),
            common.input_json.as_deref(),
            payload.as_deref(),
        )?,
        Some(RuntimeCommand::Compile {
            goal,
            target_urls,
            task_id,
            route_mode,
            dry_run,
            explain,
        }) => {
            let mut map = base_map(&common, "compile")?;
            if let Some(g) = goal {
                map.insert("goal".to_owned(), Value::String(g));
            }
            if !target_urls.is_empty() {
                map.insert("targetUrls".to_owned(), json!(target_urls));
            }
            if let Some(tid) = task_id {
                map.insert("taskId".to_owned(), Value::String(tid));
            }
            if let Some(rm) = route_mode {
                map.insert("routeMode".to_owned(), Value::String(rm));
            }
            if dry_run {
                map.insert("dryRun".to_owned(), json!(true));
            }
            if explain {
                map.insert("explain".to_owned(), json!(true));
            }
            map
        }
        Some(RuntimeCommand::Route { goal, route_mode }) => {
            let mut map = base_map(&common, "route")?;
            if let Some(g) = goal {
                map.insert("goal".to_owned(), Value::String(g));
            }
            if let Some(rm) = route_mode {
                map.insert("routeMode".to_owned(), Value::String(rm));
            }
            map
        }
        Some(RuntimeCommand::Submit(cmd)) => build_submit_request(&common, *cmd)?,
        Some(RuntimeCommand::Tasks) => base_map(&common, "tasks")?,
        Some(RuntimeCommand::Get {
            task_id,
            task_id_flag,
        }) => with_task_id(base_map(&common, "get")?, task_id_flag.or(task_id)),
        Some(RuntimeCommand::Pause {
            task_id,
            task_id_flag,
        }) => with_task_id(base_map(&common, "pause")?, task_id_flag.or(task_id)),
        Some(RuntimeCommand::Cancel {
            task_id,
            task_id_flag,
        }) => with_task_id(base_map(&common, "cancel")?, task_id_flag.or(task_id)),
        Some(RuntimeCommand::Recompile {
            task_id,
            task_id_flag,
            failed_step_id,
            reason,
        }) => {
            let mut map = with_task_id(base_map(&common, "recompile")?, task_id_flag.or(task_id));
            if let Some(fsid) = failed_step_id {
                map.insert("failedStepId".to_owned(), Value::String(fsid));
            }
            if let Some(r) = reason {
                map.insert("failureReason".to_owned(), Value::String(r));
            }
            map
        }
        Some(RuntimeCommand::Resume {
            task_id,
            task_id_flag,
        }) => with_task_id(base_map(&common, "resume")?, task_id_flag.or(task_id)),
        Some(RuntimeCommand::Retry {
            task_id,
            task_id_flag,
        }) => with_task_id(base_map(&common, "retry")?, task_id_flag.or(task_id)),
        Some(RuntimeCommand::Compose) => base_map(&common, "compose")?,
        Some(RuntimeCommand::Events {
            task_id,
            task_id_flag,
            after_seq,
            limit,
        }) => {
            let mut map = with_task_id(base_map(&common, "events")?, task_id_flag.or(task_id));
            if let Some(seq) = after_seq {
                map.insert("afterSeq".to_owned(), json!(seq));
            }
            if let Some(lim) = limit {
                map.insert("limit".to_owned(), json!(lim));
            }
            map
        }
        Some(RuntimeCommand::History {
            task_id,
            task_id_flag,
        }) => with_task_id(base_map(&common, "history")?, task_id_flag.or(task_id)),
        Some(RuntimeCommand::Learn) => base_map(&common, "learn")?,
        Some(RuntimeCommand::Templates) => base_map(&common, "templates")?,
    };

    let out = execute_mcr(&cfg, &common, |scraper, tenant| async move {
        let res = runtime_for_tenant(&scraper, tenant.as_deref(), Value::Object(req_map)).await;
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

fn with_task_id(mut map: Map<String, Value>, tid: Option<String>) -> Map<String, Value> {
    if let Some(id) = tid {
        map.insert("taskId".to_owned(), Value::String(id));
    }
    map
}

fn build_submit_request(
    common: &McrCommonArgs,
    cmd: RuntimeSubmitCmd,
) -> Result<Map<String, Value>> {
    let mut map = base_map(common, "submit")?;
    if let Some(g) = cmd.goal {
        map.insert("goal".to_owned(), Value::String(g));
    }
    if !cmd.target_urls.is_empty() {
        map.insert("targetUrls".to_owned(), json!(cmd.target_urls));
    }
    if let Some(tid) = cmd.task_id {
        map.insert("taskId".to_owned(), Value::String(tid));
    }
    if !cmd.allowed_hosts.is_empty() {
        map.insert("allowedHosts".to_owned(), json!(cmd.allowed_hosts));
    }
    if let Some(rm) = cmd.route_mode {
        map.insert("routeMode".to_owned(), Value::String(rm));
    }
    if cmd.continuous {
        map.insert("continuous".to_owned(), json!(true));
    }
    if let Some(mp) = cmd.max_pages {
        map.insert("maxPages".to_owned(), json!(mp));
    }
    if let Some(mw) = cmd.max_wall_ms {
        map.insert("maxWallMs".to_owned(), json!(mw));
    }
    if cmd.allow_remote_mesh {
        map.insert("allowRemoteMesh".to_owned(), json!(true));
    }
    if cmd.allow_external_llm {
        map.insert("allowExternalLlm".to_owned(), json!(true));
    }
    if cmd.allow_local_model {
        map.insert("allowLocalModel".to_owned(), json!(true));
    }
    Ok(map)
}
