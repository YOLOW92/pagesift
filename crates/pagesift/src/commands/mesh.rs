//! `pagesift mesh` subcommands for 1.8 Mesh federation, alignment, bundles, shared memory,
//! event streams, team research, trust controls, and peer capability scoring.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use pagesift::mcr_ops::{
    load_request_object, mesh_for_tenant, parse_finite_f64, read_file_bounded,
};
use pagesift_store::Store;
use serde_json::{Map, Value, json};

use crate::{parse_cidr, runtime};

/// [策略] 默认知识包上限 16 MiB（对齐 pagesift-mesh DEFAULT_MAX_BUNDLE_BYTES），
/// 连同 JSON/base64 外壳编码硬顶 32 MiB，防超大 `--in` 文件触发 OOM。
const DEFAULT_BUNDLE_MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_BUNDLE_INPUT_HARD_CAP_BYTES: usize = 32 * 1024 * 1024;

/// Shared store, tenant, raw JSON input, output, and CIDR flags across `mesh`, `compute`, and `runtime`.
#[derive(Args, Clone, Debug)]
pub(crate) struct McrCommonArgs {
    /// Store directory path directly (conflicts with --data-dir)
    #[arg(long, global = true, conflicts_with = "data_dir")]
    pub(crate) store: Option<PathBuf>,
    /// Data directory holding the `store/` subdirectory (default: $PAGESIFT_DATA_DIR or platform path)
    #[arg(long, global = true)]
    pub(crate) data_dir: Option<PathBuf>,
    /// Optional tenant namespace identifier
    #[arg(long, global = true)]
    pub(crate) tenant: Option<String>,
    /// Read a raw JSON request object from this file path (use "-" to read from stdin)
    #[arg(long = "file", alias = "input", global = true, value_name = "PATH")]
    pub(crate) file: Option<PathBuf>,
    /// Inline raw JSON request object string
    #[arg(
        long = "input-json",
        alias = "payload",
        global = true,
        value_name = "JSON"
    )]
    pub(crate) input_json: Option<String>,
    /// Print raw JSON output without extra stderr summary notes
    #[arg(long, global = true)]
    pub(crate) json: bool,
    /// Allow private CIDR subnets across all ports (repeatable, e.g. 127.0.0.0/8)
    #[arg(
        long = "allow-cidr",
        value_name = "CIDR",
        value_parser = parse_cidr,
        global = true
    )]
    pub(crate) allow_cidrs: Vec<pagesift_net::IpCidr>,
}

#[derive(Args)]
pub(crate) struct MeshArgs {
    #[command(flatten)]
    pub(crate) common: McrCommonArgs,
    #[command(subcommand)]
    pub(crate) action: Option<MeshCommand>,
}

#[derive(Subcommand)]
pub(crate) enum MeshCommand {
    /// Send a raw JSON Mesh request (via positional JSON/"-", --file, or --input-json)
    #[command(visible_alias = "request", alias = "call")]
    Raw {
        /// Optional inline JSON object or "-" to read stdin
        payload: Option<String>,
    },
    /// Federated peer registration, capability discovery, and selective querying
    Link {
        #[command(subcommand)]
        action: MeshLinkCommand,
    },
    /// Cross-node entity/claim alignment, originRoot deduplication, and unmerging
    Match {
        #[command(subcommand)]
        action: MeshMatchCommand,
    },
    /// Compressed, BLAKE3-verified knowledge bundle export, import, and verification
    Bundle {
        #[command(subcommand)]
        action: MeshBundleCommand,
    },
    /// Budgeted shared memory put, query, stats, and eviction
    Memory {
        #[command(subcommand)]
        action: MeshMemoryCommand,
    },
    /// Ordered Mesh event subscriptions, publishing, polling, and acknowledgements
    Events {
        #[command(subcommand)]
        action: MeshEventsCommand,
    },
    /// Collaborative multi-agent team research plans, task updates, and synthesis
    Team {
        #[command(subcommand)]
        action: MeshTeamCommand,
    },
    /// Trust tokens, immediate revocation barriers, audit trails, and leakage checks
    Trust {
        #[command(subcommand)]
        action: MeshTrustCommand,
    },
    /// Peer capability feedback observation and score inspection
    Learn {
        #[command(subcommand)]
        action: MeshLearnCommand,
    },
}

#[derive(Subcommand)]
pub(crate) enum MeshLinkCommand {
    /// List registered peers or register a peer when --node-id is provided
    Peers {
        #[arg(long)]
        node_id: Option<String>,
        #[arg(long, alias = "endpoint-url")]
        endpoint: Option<String>,
        #[arg(long = "domain")]
        domains: Vec<String>,
        #[arg(long)]
        trust_tier: Option<u8>,
        #[arg(long)]
        freshness_ms: Option<u64>,
    },
    /// Discover local and remote Mesh peer capabilities
    Discover,
    /// Run a federated query across local store and registered peers
    Query {
        /// Query string or topic (optional when supplied in --file or --input-json)
        query: Option<String>,
        #[arg(long)]
        domain: Option<String>,
        #[arg(long = "entity")]
        entities: Vec<String>,
        #[arg(long)]
        max_nodes: Option<usize>,
        #[arg(long)]
        max_hops: Option<u64>,
        #[arg(long)]
        deadline_ms: Option<u64>,
        #[arg(long)]
        require_remote: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum MeshMatchCommand {
    /// Align cross-node entities or claims (pass payload via --file or --input-json)
    Align {
        #[arg(long)]
        as_of: Option<String>,
    },
    /// Unmerge a previously created entity match link
    Unmerge {
        /// Match or mapping identifier to unlink
        id: Option<String>,
        #[arg(long, alias = "mapping-id")]
        match_id: Option<String>,
    },
    /// List persisted entity alignment links and originRoot mappings
    Entities,
}

#[derive(Subcommand)]
pub(crate) enum MeshBundleCommand {
    /// Export a compressed BLAKE3-verified knowledge bundle
    Export {
        #[arg(long = "source", alias = "source-id")]
        source_ids: Vec<String>,
        #[arg(long)]
        bundle_id: Option<String>,
        #[arg(long)]
        source_node: Option<String>,
        #[arg(long)]
        max_bytes: Option<usize>,
        /// Write raw wire bundle bytes to this output file path
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Import a knowledge bundle into the local Mesh store
    Import {
        /// Path to a raw binary bundle file (or JSON containing wireBytesBase64)
        #[arg(long = "in")]
        input_file: Option<PathBuf>,
        #[arg(long)]
        max_bytes: Option<usize>,
    },
    /// Verify bundle format version, decompression cap, BLAKE3 digest, and revocation status
    Verify {
        /// Path to a raw binary bundle file (or JSON containing wireBytesBase64)
        #[arg(long = "in")]
        input_file: Option<PathBuf>,
        #[arg(long)]
        max_bytes: Option<usize>,
    },
}

#[derive(Subcommand)]
pub(crate) enum MeshMemoryCommand {
    /// Store a shared memory entry
    Put {
        #[arg(long)]
        memory_id: Option<String>,
        #[arg(long)]
        origin_node: Option<String>,
        #[arg(long)]
        pinned_evidence: bool,
        #[arg(long = "entity")]
        entity_scope: Vec<String>,
    },
    /// Query shared memory entries
    Query {
        query: Option<String>,
        #[arg(long)]
        entity: Option<String>,
        #[arg(long)]
        memory_id: Option<String>,
    },
    /// Inspect shared memory entry counts and byte usage
    Stats,
    /// Evict unpinned shared memory under a byte budget
    Evict {
        #[arg(long)]
        budget_bytes: Option<usize>,
        #[arg(long)]
        memory_id: Option<String>,
    },
}

#[derive(Subcommand)]
pub(crate) enum MeshEventsCommand {
    /// Register an event stream subscription
    Subscribe {
        #[arg(long)]
        subscriber_id: Option<String>,
        #[arg(long)]
        origin_node_id: Option<String>,
    },
    /// Publish a Mesh event (optionally pushing to registered HTTP peers)
    Publish {
        #[arg(long)]
        origin_node_id: Option<String>,
        #[arg(long)]
        seq: Option<u64>,
        #[arg(long)]
        unit_id: Option<String>,
        #[arg(long)]
        revision_id: Option<String>,
        #[arg(long)]
        push_to_peers: bool,
    },
    /// Poll ordered Mesh events after a sequence checkpoint
    Poll {
        #[arg(long)]
        origin_node_id: Option<String>,
        #[arg(long)]
        subscription: Option<String>,
        #[arg(long, alias = "since-seq")]
        after_seq: Option<u64>,
    },
    /// Acknowledge consumed Mesh events up to a sequence number
    Ack {
        #[arg(long)]
        origin_node_id: Option<String>,
        #[arg(long)]
        seq: Option<u64>,
    },
}

#[derive(Subcommand)]
pub(crate) enum MeshTeamCommand {
    /// Create a collaborative team research plan
    Research {
        #[arg(long)]
        team_id: Option<String>,
        #[arg(long)]
        goal: Option<String>,
    },
    /// List or inspect persisted team research plans
    Tasks {
        #[arg(long)]
        team_id: Option<String>,
    },
    /// Update a work package status or linked conclusion in a team plan
    Update {
        #[arg(long)]
        team_id: Option<String>,
        #[arg(long)]
        package_id: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        conclusion_id: Option<String>,
    },
    /// Synthesize completed work packages for a team plan
    Synthesize {
        #[arg(long)]
        team_id: Option<String>,
    },
}

#[derive(Subcommand)]
pub(crate) enum MeshTrustCommand {
    /// List trust tokens or issue a token when --token-id is given
    Tokens {
        #[arg(long, alias = "token")]
        token_id: Option<String>,
        #[arg(long)]
        actor_id: Option<String>,
        #[arg(long = "scope")]
        scopes: Vec<String>,
    },
    /// Immediately revoke a subject, peer node, or token
    Revoke {
        #[arg(long)]
        subject_id: Option<String>,
        #[arg(long)]
        node_id: Option<String>,
        #[arg(long, alias = "token")]
        token_id: Option<String>,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Inspect persisted trust audit entries
    Audit,
    /// Evaluate authorization and derived-leakage policy on an aggregation request
    Aggregate,
}

#[derive(Subcommand)]
pub(crate) enum MeshLearnCommand {
    /// Record peer query outcome feedback
    Feedback {
        #[arg(long)]
        node_id: Option<String>,
        #[arg(long)]
        success: Option<bool>,
        #[arg(long, allow_hyphen_values = true)]
        rtt_ms: Option<String>,
    },
    /// Inspect learned peer capability scores
    Scores {
        #[arg(long)]
        node_id: Option<String>,
    },
}

pub(crate) fn open_mcr_store(
    cfg: &pagesift::config::Config,
    common: &McrCommonArgs,
) -> Result<Store> {
    let dir = if let Some(store_dir) = &common.store {
        store_dir.clone()
    } else if let Some(data_dir) = &common.data_dir {
        data_dir.join("store")
    } else {
        cfg.data_dir().join("store")
    };
    Store::open(pagesift_store::Config::new(&dir))
        .with_context(|| format!("opening store at {}", dir.display()))
}

pub(crate) fn execute_mcr<F, Fut>(
    cfg: &pagesift::config::Config,
    common: &McrCommonArgs,
    call: F,
) -> Result<Value>
where
    F: FnOnce(pagesift::Scraper, Option<String>) -> Fut,
    Fut: std::future::Future<
            Output = Result<(pagesift::Scraper, Result<Value, pagesift_api::ApiError>)>,
        >,
{
    let store = open_mcr_store(cfg, common)?;
    let mut sc = cfg.scraper(false)?;
    sc.fetcher
        .ssrf
        .allow_cidrs
        .extend(common.allow_cidrs.iter().cloned());
    sc.store = Some(store);
    let tenant = common.tenant.clone();
    runtime()?.block_on(async move {
        let scraper = pagesift::Scraper::new(sc)?;
        let (scraper, res) = call(scraper, tenant).await?;
        scraper.shutdown().await;
        res.map_err(|e| anyhow::anyhow!("{}: {}", e.code.as_str(), e.message))
    })
}

pub(crate) fn print_mcr_json(out: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(out)?);
    Ok(())
}

pub(crate) fn run(args: MeshArgs, cfg: pagesift::config::Config) -> Result<ExitCode> {
    let MeshArgs { common, action } = args;
    let mut export_out_path: Option<PathBuf> = None;

    let req_map = match action {
        None => {
            if common.file.is_none() && common.input_json.is_none() {
                bail!(
                    "mesh requires a subcommand or raw JSON input (--file <path|-> or --input-json <json>)"
                );
            }
            load_request_object(common.file.as_deref(), common.input_json.as_deref(), None)?
        }
        Some(MeshCommand::Raw { payload }) => load_request_object(
            common.file.as_deref(),
            common.input_json.as_deref(),
            payload.as_deref(),
        )?,
        Some(MeshCommand::Link { action }) => build_link_request(&common, action)?,
        Some(MeshCommand::Match { action }) => build_match_request(&common, action)?,
        Some(MeshCommand::Bundle { action }) => {
            let (map, out_path) = build_bundle_request(&common, action)?;
            export_out_path = out_path;
            map
        }
        Some(MeshCommand::Memory { action }) => build_memory_request(&common, action)?,
        Some(MeshCommand::Events { action }) => build_events_request(&common, action)?,
        Some(MeshCommand::Team { action }) => build_team_request(&common, action)?,
        Some(MeshCommand::Trust { action }) => build_trust_request(&common, action)?,
        Some(MeshCommand::Learn { action }) => build_learn_request(&common, action)?,
    };

    let out = execute_mcr(&cfg, &common, |scraper, tenant| async move {
        let res = mesh_for_tenant(&scraper, tenant.as_deref(), Value::Object(req_map)).await;
        Ok((scraper, res))
    })?;

    if let Some(out_path) = export_out_path {
        let Some(b64) = out.get("wireBytesBase64").and_then(Value::as_str) else {
            bail!(
                "bundle export response missing 'wireBytesBase64'; cannot write {}",
                out_path.display()
            );
        };
        let raw = pagesift_base64::STANDARD
            .decode_to_vec(b64.as_bytes())
            .map_err(|e| anyhow::anyhow!("decoding exported bundle bytes: {e}"))?;
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating directory {}", parent.display()))?;
        }
        std::fs::write(&out_path, raw)
            .with_context(|| format!("writing exported bundle to {}", out_path.display()))?;
    }

    print_mcr_json(&out)?;
    Ok(ExitCode::SUCCESS)
}

fn base_map(common: &McrCommonArgs, action: &str) -> Result<Map<String, Value>> {
    let mut map = load_request_object(common.file.as_deref(), common.input_json.as_deref(), None)?;
    map.insert("action".to_owned(), Value::String(action.to_owned()));
    Ok(map)
}

fn build_link_request(
    common: &McrCommonArgs,
    action: MeshLinkCommand,
) -> Result<Map<String, Value>> {
    match action {
        MeshLinkCommand::Peers {
            node_id,
            endpoint,
            domains,
            trust_tier,
            freshness_ms,
        } => {
            let mut map = base_map(common, "link_peers")?;
            if let Some(nid) = node_id {
                map.insert("nodeId".to_owned(), Value::String(nid));
            }
            if let Some(ep) = endpoint {
                map.insert("endpoint".to_owned(), Value::String(ep));
            }
            if !domains.is_empty() {
                map.insert("domains".to_owned(), json!(domains));
            }
            if let Some(tier) = trust_tier {
                map.insert("trustTier".to_owned(), json!(tier));
            }
            if let Some(fm) = freshness_ms {
                map.insert("freshnessMs".to_owned(), json!(fm));
            }
            if !map.contains_key("nodeId") && !map.contains_key("node") {
                map.insert(
                    "action".to_owned(),
                    Value::String("link_peers_list".to_owned()),
                );
            }
            Ok(map)
        }
        MeshLinkCommand::Discover => base_map(common, "link_discover"),
        MeshLinkCommand::Query {
            query,
            domain,
            entities,
            max_nodes,
            max_hops,
            deadline_ms,
            require_remote,
        } => {
            let mut map = base_map(common, "link_query")?;
            if let Some(q) = query {
                map.insert("query".to_owned(), Value::String(q));
            }
            if let Some(d) = domain {
                map.insert("domain".to_owned(), Value::String(d));
            }
            if !entities.is_empty() {
                map.insert("entities".to_owned(), json!(entities));
            }
            if let Some(mn) = max_nodes {
                map.insert("maxNodes".to_owned(), json!(mn));
            }
            if let Some(mh) = max_hops {
                map.insert("maxHops".to_owned(), json!(mh));
            }
            if let Some(dl) = deadline_ms {
                map.insert("deadlineMs".to_owned(), json!(dl));
            }
            if require_remote {
                map.insert("requireRemote".to_owned(), json!(true));
            }
            Ok(map)
        }
    }
}

fn build_match_request(
    common: &McrCommonArgs,
    action: MeshMatchCommand,
) -> Result<Map<String, Value>> {
    match action {
        MeshMatchCommand::Align { as_of } => {
            let mut map = base_map(common, "match_align")?;
            if let Some(a) = as_of {
                map.insert("asOf".to_owned(), Value::String(a));
            }
            Ok(map)
        }
        MeshMatchCommand::Unmerge { id, match_id } => {
            let mut map = base_map(common, "match_unmerge")?;
            if let Some(mid) = match_id.or(id) {
                map.insert("matchId".to_owned(), Value::String(mid));
            }
            Ok(map)
        }
        MeshMatchCommand::Entities => base_map(common, "match_entities"),
    }
}

fn load_bundle_input(
    common: &McrCommonArgs,
    action: &str,
    input_file: Option<PathBuf>,
    max_bytes: Option<usize>,
) -> Result<Map<String, Value>> {
    let mut map = if let Some(path) = input_file {
        if common.file.is_some() || common.input_json.is_some() {
            bail!("--in cannot be combined with --file or --input-json");
        }
        let base_cap = max_bytes
            .unwrap_or(DEFAULT_BUNDLE_MAX_BYTES)
            .min(DEFAULT_BUNDLE_MAX_BYTES);
        let read_cap = base_cap
            .saturating_mul(2)
            .saturating_add(65_536)
            .min(MAX_BUNDLE_INPUT_HARD_CAP_BYTES);
        let bytes = read_file_bounded(&path, read_cap)?;
        if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&bytes)
            && (obj.contains_key("wireBytesBase64")
                || obj.contains_key("bundleBytesBase64")
                || obj.contains_key("wireBytes"))
        {
            obj
        } else {
            let b64 = pagesift_base64::STANDARD
                .encode_to_string(&bytes)
                .map_err(|e| anyhow::anyhow!("encoding bundle bytes to base64: {e}"))?;
            let mut m = Map::new();
            m.insert("wireBytesBase64".to_owned(), Value::String(b64));
            m
        }
    } else {
        load_request_object(common.file.as_deref(), common.input_json.as_deref(), None)?
    };
    map.insert("action".to_owned(), Value::String(action.to_owned()));
    if let Some(mb) = max_bytes {
        map.insert("maxBytes".to_owned(), json!(mb));
    }
    Ok(map)
}

fn build_bundle_request(
    common: &McrCommonArgs,
    action: MeshBundleCommand,
) -> Result<(Map<String, Value>, Option<PathBuf>)> {
    match action {
        MeshBundleCommand::Export {
            source_ids,
            bundle_id,
            source_node,
            max_bytes,
            out,
        } => {
            let mut map = base_map(common, "bundle_export")?;
            if !source_ids.is_empty() {
                map.insert("sourceIds".to_owned(), json!(source_ids));
            }
            if let Some(bid) = bundle_id {
                map.insert("bundleId".to_owned(), Value::String(bid));
            }
            if let Some(sn) = source_node {
                map.insert("sourceNode".to_owned(), Value::String(sn));
            }
            if let Some(mb) = max_bytes {
                map.insert("maxBytes".to_owned(), json!(mb));
            }
            Ok((map, out))
        }
        MeshBundleCommand::Import {
            input_file,
            max_bytes,
        } => Ok((
            load_bundle_input(common, "bundle_import", input_file, max_bytes)?,
            None,
        )),
        MeshBundleCommand::Verify {
            input_file,
            max_bytes,
        } => Ok((
            load_bundle_input(common, "bundle_verify", input_file, max_bytes)?,
            None,
        )),
    }
}

fn build_memory_request(
    common: &McrCommonArgs,
    action: MeshMemoryCommand,
) -> Result<Map<String, Value>> {
    match action {
        MeshMemoryCommand::Put {
            memory_id,
            origin_node,
            pinned_evidence,
            entity_scope,
        } => {
            let mut map = base_map(common, "memory_put")?;
            if let Some(mid) = memory_id {
                map.insert("memoryId".to_owned(), Value::String(mid));
            }
            if let Some(on) = origin_node {
                map.insert("originNode".to_owned(), Value::String(on));
            }
            if pinned_evidence {
                map.insert("pinnedEvidence".to_owned(), json!(true));
            }
            if !entity_scope.is_empty() {
                map.insert("entityScope".to_owned(), json!(entity_scope));
            }
            Ok(map)
        }
        MeshMemoryCommand::Query {
            query,
            entity,
            memory_id,
        } => {
            let mut map = base_map(common, "memory_query")?;
            if let Some(q) = query {
                map.insert("query".to_owned(), Value::String(q));
            }
            if let Some(e) = entity {
                map.insert("entity".to_owned(), Value::String(e));
            }
            if let Some(mid) = memory_id {
                map.insert("memoryId".to_owned(), Value::String(mid));
            }
            Ok(map)
        }
        MeshMemoryCommand::Stats => base_map(common, "memory_stats"),
        MeshMemoryCommand::Evict {
            budget_bytes,
            memory_id,
        } => {
            let mut map = base_map(common, "memory_evict")?;
            if let Some(bb) = budget_bytes {
                map.insert("budgetBytes".to_owned(), json!(bb));
            }
            if let Some(mid) = memory_id {
                map.insert("memoryId".to_owned(), Value::String(mid));
            }
            Ok(map)
        }
    }
}

fn build_events_request(
    common: &McrCommonArgs,
    action: MeshEventsCommand,
) -> Result<Map<String, Value>> {
    match action {
        MeshEventsCommand::Subscribe {
            subscriber_id,
            origin_node_id,
        } => {
            let mut map = base_map(common, "events_subscribe")?;
            if let Some(s) = subscriber_id {
                map.insert("subscriberId".to_owned(), Value::String(s));
            }
            if let Some(o) = origin_node_id {
                map.insert("originNodeId".to_owned(), Value::String(o));
            }
            Ok(map)
        }
        MeshEventsCommand::Publish {
            origin_node_id,
            seq,
            unit_id,
            revision_id,
            push_to_peers,
        } => {
            let mut map = base_map(common, "events_publish")?;
            if let Some(o) = origin_node_id {
                map.insert("originNodeId".to_owned(), Value::String(o));
            }
            if let Some(s) = seq {
                map.insert("seq".to_owned(), json!(s));
            }
            if let Some(u) = unit_id {
                map.insert("unitId".to_owned(), Value::String(u));
            }
            if let Some(r) = revision_id {
                map.insert("revisionId".to_owned(), Value::String(r));
            }
            if push_to_peers {
                map.insert("pushToPeers".to_owned(), json!(true));
            }
            Ok(map)
        }
        MeshEventsCommand::Poll {
            origin_node_id,
            subscription,
            after_seq,
        } => {
            let mut map = base_map(common, "events_poll")?;
            if let Some(o) = origin_node_id {
                map.insert("originNodeId".to_owned(), Value::String(o));
            }
            if let Some(sub) = subscription {
                map.insert("subscriptionId".to_owned(), Value::String(sub));
            }
            if let Some(seq) = after_seq {
                map.insert("afterSeq".to_owned(), json!(seq));
            }
            Ok(map)
        }
        MeshEventsCommand::Ack {
            origin_node_id,
            seq,
        } => {
            let mut map = base_map(common, "events_ack")?;
            if let Some(o) = origin_node_id {
                map.insert("originNodeId".to_owned(), Value::String(o));
            }
            if let Some(s) = seq {
                map.insert("seq".to_owned(), json!(s));
            }
            Ok(map)
        }
    }
}

fn build_team_request(
    common: &McrCommonArgs,
    action: MeshTeamCommand,
) -> Result<Map<String, Value>> {
    match action {
        MeshTeamCommand::Research { team_id, goal } => {
            let mut map = base_map(common, "team_research")?;
            if let Some(tid) = team_id {
                map.insert("teamId".to_owned(), Value::String(tid));
            }
            if let Some(g) = goal {
                map.insert("goal".to_owned(), Value::String(g));
            }
            Ok(map)
        }
        MeshTeamCommand::Tasks { team_id } => {
            let mut map = base_map(common, "team_tasks")?;
            if let Some(tid) = team_id {
                map.insert("teamId".to_owned(), Value::String(tid));
            }
            Ok(map)
        }
        MeshTeamCommand::Update {
            team_id,
            package_id,
            status,
            conclusion_id,
        } => {
            let mut map = base_map(common, "team_update")?;
            if let Some(tid) = team_id {
                map.insert("teamId".to_owned(), Value::String(tid));
            }
            if let Some(pid) = package_id {
                map.insert("packageId".to_owned(), Value::String(pid));
            }
            if let Some(st) = status {
                map.insert("status".to_owned(), Value::String(st));
            }
            if let Some(cid) = conclusion_id {
                map.insert("conclusionId".to_owned(), Value::String(cid));
            }
            Ok(map)
        }
        MeshTeamCommand::Synthesize { team_id } => {
            let mut map = base_map(common, "team_synthesize")?;
            if let Some(tid) = team_id {
                map.insert("teamId".to_owned(), Value::String(tid));
            }
            Ok(map)
        }
    }
}

fn build_trust_request(
    common: &McrCommonArgs,
    action: MeshTrustCommand,
) -> Result<Map<String, Value>> {
    match action {
        MeshTrustCommand::Tokens {
            token_id,
            actor_id,
            scopes,
        } => {
            let mut map = base_map(common, "trust_tokens")?;
            if let Some(tid) = token_id {
                map.insert("tokenId".to_owned(), Value::String(tid));
            }
            if let Some(aid) = actor_id {
                map.insert("actorId".to_owned(), Value::String(aid));
            }
            if !scopes.is_empty() {
                map.insert("scopes".to_owned(), json!(scopes));
            }
            Ok(map)
        }
        MeshTrustCommand::Revoke {
            subject_id,
            node_id,
            token_id,
            reason,
        } => {
            let mut map = base_map(common, "trust_revoke")?;
            if let Some(sid) = subject_id {
                map.insert("subjectId".to_owned(), Value::String(sid));
            }
            if let Some(nid) = node_id {
                map.insert("nodeId".to_owned(), Value::String(nid));
            }
            if let Some(tid) = token_id {
                map.insert("tokenId".to_owned(), Value::String(tid));
            }
            if let Some(r) = reason {
                map.insert("reason".to_owned(), Value::String(r));
            }
            Ok(map)
        }
        MeshTrustCommand::Audit => base_map(common, "trust_audit"),
        MeshTrustCommand::Aggregate => base_map(common, "trust_aggregate"),
    }
}

fn build_learn_request(
    common: &McrCommonArgs,
    action: MeshLearnCommand,
) -> Result<Map<String, Value>> {
    match action {
        MeshLearnCommand::Feedback {
            node_id,
            success,
            rtt_ms,
        } => {
            let mut map = base_map(common, "learn_feedback")?;
            if let Some(nid) = node_id {
                map.insert("nodeId".to_owned(), Value::String(nid));
            }
            if let Some(ok) = success {
                map.insert("success".to_owned(), json!(ok));
            }
            if let Some(rtt_raw) = rtt_ms {
                let rtt = parse_finite_f64("--rtt-ms", &rtt_raw)?;
                if rtt < 0.0 {
                    bail!("--rtt-ms must be non-negative, got {rtt}");
                }
                map.insert("rttMs".to_owned(), json!(rtt));
            }
            Ok(map)
        }
        MeshLearnCommand::Scores { node_id } => {
            let mut map = base_map(common, "learn_scores")?;
            if let Some(nid) = node_id {
                map.insert("nodeId".to_owned(), Value::String(nid));
            }
            Ok(map)
        }
    }
}
