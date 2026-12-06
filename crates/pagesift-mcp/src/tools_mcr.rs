//! MCP tool definitions for 1.8 Mesh (`pagesift_mesh`), 1.9 Compute (`pagesift_compute`),
//! and 2.0 Runtime (`pagesift_runtime`).

use serde_json::{Map, Value, json};

use crate::tool::{ToolAnnotations, ToolDef};

pub const MESH: &str = "pagesift_mesh";
pub const COMPUTE: &str = "pagesift_compute";
pub const RUNTIME: &str = "pagesift_runtime";

fn extend_props(props: &mut Map<String, Value>, extra: Value) {
    if let Value::Object(map) = extra {
        props.extend(map);
    }
}

fn mesh_output_schema() -> Value {
    json!({
        "type": "object",
        "required": ["success"],
        "properties": {
            "success": { "type": "boolean", "description": "Whether the Mesh operation succeeded." },
            "status": { "type": "string", "description": "Execution status such as ok or partial." },
            "partial": { "type": "boolean", "description": "True when one or more remote peers were unavailable during a federated query." },
            "absent": { "type": "boolean", "description": "Always false when a peer outage occurred, preserving unavailable != absent semantics." },
            "nodes": { "type": "array", "items": { "type": "object", "description": "Discovered Mesh node capability summary." }, "description": "Discovered Mesh nodes." },
            "peers": { "type": "array", "items": { "type": "object", "description": "Registered Mesh peer descriptor." }, "description": "Registered peer descriptors." },
            "peer": { "type": "object", "description": "Single registered peer descriptor." },
            "queriedNodes": { "type": "array", "items": { "type": "string", "description": "Node identifier." }, "description": "Nodes queried during federated search." },
            "queriedRemoteNodes": { "type": "integer", "description": "Count of remote peers queried." },
            "unavailableNodes": { "type": "array", "items": { "type": "string", "description": "Unavailable peer node identifier." }, "description": "Peers that timed out, failed, or were unreachable." },
            "results": { "type": "array", "items": { "type": "object", "description": "Matched knowledge hit or memory result." }, "description": "Matched hits or query results." },
            "links": { "type": "array", "items": { "type": "object", "description": "Entity or claim alignment link." }, "description": "Entity alignment links." },
            "independentSourceCount": { "type": "integer", "description": "Count of distinct origin roots after mirror collapse." },
            "bundleId": { "type": "string", "description": "Identifier of the exported, imported, or verified bundle." },
            "payloadBlake3": { "type": "string", "description": "BLAKE3 hex digest of the uncompressed bundle payload." },
            "integrityVerified": { "type": "boolean", "description": "Whether bundle cryptographic integrity passed." },
            "contentTrusted": { "type": "boolean", "description": "Whether imported content is trusted by default (always false until locally verified)." },
            "wireBytesBase64": { "type": "string", "description": "Base64-encoded compressed bundle frame." },
            "entries": { "type": "array", "items": { "type": "object", "description": "Shared memory read entry." }, "description": "Returned memory entries." },
            "events": { "type": "array", "items": { "type": "object", "description": "Mesh event record." }, "description": "Polled Mesh events." },
            "plan": { "type": "object", "description": "Collaborative team research plan." },
            "plans": { "type": "array", "items": { "type": "object", "description": "Team research plan entry." }, "description": "Persisted team plans." },
            "synthesis": { "type": "object", "description": "Team synthesis output." },
            "tokens": { "type": "array", "items": { "type": "object", "description": "Issued trust token record." }, "description": "Trust tokens." },
            "audits": { "type": "array", "items": { "type": "object", "description": "Trust audit log entry." }, "description": "Trust audit records." },
            "score": { "type": "object", "description": "Single peer capability score." },
            "scores": { "type": "array", "items": { "type": "object", "description": "Peer capability score entry." }, "description": "Peer capability scores." },
            "report": { "type": "object", "description": "Detailed operation report." },
            "outcome": { "type": "object", "description": "Detailed authorization or aggregation outcome." }
        }
    })
}

fn compute_output_schema() -> Value {
    json!({
        "type": "object",
        "required": ["success"],
        "properties": {
            "success": { "type": "boolean", "description": "Whether the Compute operation succeeded." },
            "aligned": { "type": "boolean", "description": "Whether alignment checks passed." },
            "status": { "type": "string", "description": "Alignment or refusal status." },
            "blockingIssues": { "type": "array", "items": { "type": "object", "description": "Blocking alignment issue." }, "description": "Issues that prevented calculation." },
            "calcId": { "type": "string", "description": "Identifier of the persisted calculation artifact." },
            "version": { "type": "integer", "description": "Artifact version number." },
            "value": { "type": ["number", "null"], "description": "Primary scalar calculation output, when applicable." },
            "values": { "type": "array", "items": { "type": "number", "description": "Calculated numeric value." }, "description": "Output numeric vector." },
            "lineage": { "type": "object", "description": "Calculation provenance and formula lineage." },
            "artifact": { "type": "object", "description": "Full persisted CalcArtifact record." },
            "outcome": { "type": "object", "description": "Incremental DAG update outcome." },
            "epistemic": { "type": "string", "description": "Epistemic classification (strictly Hypothesis for scenarios)." },
            "isolation": { "type": "string", "description": "Scenario isolation boundary (strictly AssumptionOnly)." },
            "scenario": { "type": "object", "description": "Scenario calculation result." },
            "recipe": { "type": "object", "description": "Persisted calculation recipe." },
            "recipes": { "type": "array", "items": { "type": "object", "description": "Persisted recipe entry." }, "description": "Registered calculation recipes." },
            "recipeRef": { "type": "object", "description": "Saved recipe version reference." },
            "runs": { "type": "array", "items": { "type": "object", "description": "Persisted calculation artifact." }, "description": "Recorded calculation runs." },
            "learn": { "type": "object", "description": "Compute online learn state." },
            "states": { "type": "array", "items": { "type": "object", "description": "Compute learn state entry." }, "description": "Compute learn states." }
        }
    })
}

fn runtime_output_schema() -> Value {
    json!({
        "type": "object",
        "required": ["success"],
        "properties": {
            "success": { "type": "boolean", "description": "Whether the Runtime operation succeeded." },
            "taskId": { "type": "string", "description": "Runtime task identifier." },
            "tenantId": { "type": "string", "description": "Tenant identifier owning the task." },
            "status": { "type": "string", "description": "Task outcome state (Done, Partial, Unknown, Conflict, Budget, Blocked, Review, Waiting, or Cancelled)." },
            "phase": { "type": "string", "description": "Current execution phase." },
            "state": { "type": "object", "description": "Live runtime task state record." },
            "plan": { "type": "object", "description": "Compiled execution plan DAG." },
            "planBundle": { "type": "object", "description": "Persisted plan and completed step snapshots." },
            "tasks": { "type": "array", "items": { "type": "object", "description": "Runtime task index entry." }, "description": "Persisted runtime tasks." },
            "satisfiedConditions": { "type": "array", "items": { "type": "string", "description": "Completed target or condition." }, "description": "Conditions satisfied during execution." },
            "unsatisfiedConditions": { "type": "array", "items": { "type": "string", "description": "Unmet target or condition." }, "description": "Conditions remaining unsatisfied." },
            "executedStepIds": { "type": "array", "items": { "type": "string", "description": "Executed plan step identifier." }, "description": "Steps executed in this run." },
            "skippedCompletedStepIds": { "type": "array", "items": { "type": "string", "description": "Reused step identifier." }, "description": "Previously completed steps reused without replay." },
            "stepOutputs": { "type": "array", "items": { "type": "object", "description": "Step execution output record." }, "description": "Outputs captured from executed steps." },
            "compositePlan": { "type": "object", "description": "Composed multi-task dependency plan." },
            "report": { "type": "object", "description": "Task resume report." },
            "events": { "type": "array", "items": { "type": "object", "description": "Runtime audit or lifecycle event." }, "description": "Task lifecycle events." },
            "completedSnapshots": { "type": "array", "items": { "type": "object", "description": "Completed step snapshot." }, "description": "Persisted step completion snapshots." },
            "templates": { "type": "array", "items": { "type": "object", "description": "Learned plan experience template." }, "description": "Runtime plan experience templates." }
        }
    })
}

/// Tool schema for `pagesift_mesh` (1.8 Mesh).
pub fn mesh_def() -> ToolDef {
    let mut props = Map::new();
    extend_props(
        &mut props,
        json!({
            "action": {
                "type": "string",
                "enum": [
                    "link_peers", "link_peers_list", "link_discover", "link_query",
                    "match_align", "match_unmerge", "match_entities",
                    "bundle_export", "bundle_import", "bundle_verify",
                    "memory_put", "memory_query", "memory_stats", "memory_evict",
                    "events_subscribe", "events_publish", "events_poll", "events_ack",
                    "team_research", "team_tasks", "team_update", "team_synthesize",
                    "trust_tokens", "trust_revoke", "trust_audit", "trust_aggregate",
                    "learn_feedback", "learn_scores"
                ],
                "description": "Mesh operation to perform across Link, Match, Bundle, Memory, Events, Team, Trust, and Learn."
            },
            "op": { "type": "string", "description": "Optional alias for 'action' (supports slash, dot, or hyphen separators)." },
            "tenantId": { "type": "string", "description": "Optional tenant namespace identifier." },
            "actorId": { "type": "string", "description": "Actor or agent identifier for ACL and audit trails." },
            "agentId": { "type": "string", "description": "Alias for 'actorId' in multi-agent memory or team operations." },
            "clearance": { "type": "integer", "minimum": 0, "maximum": 255, "description": "Caller ACL clearance level (0-255)." },
            "scopes": {
                "type": "array",
                "items": { "type": "string", "description": "Scope string." },
                "description": "Authorized access scopes for the caller."
            },
            "allowDerivedExport": { "type": "boolean", "description": "Whether derived aggregation outputs may be exported." },
            "auth": { "type": "object", "description": "Explicit TenantContext authentication object." }
        }),
    );

    extend_props(
        &mut props,
        json!({
            "nodeId": { "type": "string", "description": "Peer or target node identifier for Link, Trust, or Learn actions." },
            "node": { "type": "object", "description": "Full NodeDescriptor object when registering a peer with link_peers." },
            "endpoint": { "type": "string", "description": "HTTP(S) base URL of a Mesh peer node." },
            "endpointUrl": { "type": "string", "description": "Alias for 'endpoint'." },
            "domain": { "type": "string", "description": "Single domain filter for selective federated routing." },
            "domains": {
                "type": "array",
                "items": { "type": "string", "description": "Domain name." },
                "description": "Domain tags served by a peer or targeted by a federated query."
            },
            "aclTenants": {
                "type": "array",
                "items": { "type": "string", "description": "Tenant identifier." },
                "description": "Tenants permitted to query a registered peer."
            },
            "freshnessMs": { "type": "integer", "minimum": 1, "description": "Node freshness interval in milliseconds." },
            "maxBundleBytes": { "type": "integer", "minimum": 1024, "description": "Maximum bundle transfer size in bytes." },
            "trustTier": { "type": "integer", "minimum": 0, "maximum": 255, "description": "Peer trust tier (0-255)." },
            "query": { "type": "string", "description": "Query string for link_query or memory_query." },
            "topic": { "type": "string", "description": "Alias for 'query' in link_query." },
            "entities": {
                "type": "array",
                "items": { "description": "Entity name string or candidate entity object." },
                "description": "Entity filters for link_query or entity objects for match_align."
            },
            "maxNodes": { "type": "integer", "minimum": 1, "maximum": 64, "description": "Maximum peers to query in link_query." },
            "maxHops": { "type": "integer", "minimum": 0, "maximum": 4, "description": "Maximum hop depth for cyclic loop prevention." },
            "deadlineMs": { "type": "integer", "minimum": 1, "description": "Deadline budget in milliseconds for federated queries." },
            "requireRemote": { "type": "boolean", "description": "Mark query partial if all remote peers are unavailable." },
            "isAggregate": { "type": "boolean", "description": "Whether the federated query requests aggregated summaries." },
            "externalAdapters": {
                "type": "array",
                "items": { "type": "object", "description": "External index adapter descriptor." },
                "description": "Optional external read-only index adapters."
            }
        }),
    );

    extend_props(
        &mut props,
        json!({
            "candidates": {
                "type": "array",
                "items": { "type": "object", "description": "MatchCandidate record." },
                "description": "Structured entity or claim candidates for match_align."
            },
            "claims": {
                "type": "array",
                "items": { "type": "object", "description": "Claim candidate with provenance and originRoot." },
                "description": "Claims to align and deduplicate by originRoot in match_align."
            },
            "matchId": { "type": "string", "description": "Alignment link identifier to unmerge in match_unmerge." },
            "mappingId": { "type": "string", "description": "Alias for 'matchId'." },
            "bundleId": { "type": "string", "description": "Knowledge bundle identifier for bundle_export." },
            "sourceNode": { "type": "string", "description": "Originating node identifier for bundle_export." },
            "sourceIds": {
                "type": "array",
                "items": { "type": "string", "description": "Context source identifier." },
                "description": "Context source identifiers to package in bundle_export."
            },
            "bundle": { "type": "object", "description": "Inline KnowledgeBundle payload for bundle_export." },
            "wireBytesBase64": { "type": "string", "description": "Base64-encoded compressed bundle wire frame for bundle_import or bundle_verify." },
            "bundleBytesBase64": { "type": "string", "description": "Alias for 'wireBytesBase64'." },
            "maxBytes": { "type": "integer", "minimum": 1024, "description": "Decompression and memory cap in bytes for bundle operations." }
        }),
    );

    extend_props(
        &mut props,
        json!({
            "entry": { "type": "object", "description": "Full MemoryEntry object for memory_put." },
            "memoryId": { "type": "string", "description": "Shared memory identifier for memory_put or memory_query." },
            "originNode": { "type": "string", "description": "Origin node identifier for memory_put." },
            "payload": { "description": "Arbitrary JSON payload stored in shared memory." },
            "pinnedEvidence": { "type": "boolean", "description": "Pin evidentiary memory against budget eviction." },
            "entityScope": {
                "type": "array",
                "items": { "type": "string", "description": "Entity identifier." },
                "description": "Entities scoped to a memory entry."
            },
            "entity": { "type": "string", "description": "Entity filter for memory_query." },
            "budgetBytes": { "type": "integer", "minimum": 1, "description": "Target memory budget in bytes for memory_evict." },
            "subscriberId": { "type": "string", "description": "Event subscriber identifier for events_subscribe." },
            "originNodeId": { "type": "string", "description": "Event origin node identifier for events_* operations." },
            "event": { "type": "object", "description": "Single MeshEvent object for events_publish." },
            "events": {
                "type": "array",
                "items": { "type": "object", "description": "MeshEvent item." },
                "description": "Batch of incoming MeshEvents for events_publish."
            },
            "seq": { "type": "integer", "minimum": 0, "description": "Event sequence number for events_publish or events_ack." },
            "sinceSeq": { "type": "integer", "minimum": 0, "description": "Return events strictly after this sequence number." },
            "afterSeq": { "type": "integer", "minimum": 0, "description": "Alias for 'sinceSeq'." },
            "pushToPeers": { "type": "boolean", "description": "Push published events to registered HTTP peers." },
            "teamId": { "type": "string", "description": "Team research plan identifier." },
            "goal": { "type": "string", "description": "Research objective for team_research." },
            "packages": {
                "type": "array",
                "items": { "type": "object", "description": "WorkPackage descriptor." },
                "description": "Work packages for team_research."
            },
            "packageId": { "type": "string", "description": "Work package identifier for team_update." },
            "status": { "description": "Updated work package status for team_update." },
            "conclusionId": { "type": "string", "description": "Linked Resolve conclusion identifier for team_update." },
            "tokenId": { "type": "string", "description": "Trust token identifier for trust_tokens or trust_revoke." },
            "subjectId": { "type": "string", "description": "Subject identifier to revoke in trust_revoke." },
            "reason": { "type": "string", "description": "Audit reason for revocation." },
            "success": { "type": "boolean", "description": "Peer observation outcome for learn_feedback." },
            "rttMs": { "type": "number", "minimum": 0.0, "description": "Observed peer round-trip latency in milliseconds for learn_feedback." }
        }),
    );

    let schema = json!({
        "type": "object",
        "properties": Value::Object(props),
        "additionalProperties": true
    });

    ToolDef::new(MESH, schema)
        .title("Knowledge Mesh Federation")
        .description(
            "Coordinate multi-node PageSift Mesh operations: federated peer discovery and querying \
             (link_*), cross-node entity/claim alignment and originRoot collapse (match_*), \
             integrity-verified knowledge bundle export/import/verify (bundle_*), budgeted shared \
             memory (memory_*), ordered event streaming (events_*), team research plans (team_*), \
             trust tokens, revocations, and leakage guards (trust_*), and peer capability scoring (learn_*).",
        )
        .output_schema(mesh_output_schema())
        .annotations(ToolAnnotations {
            title: Some("pagesift mesh".into()),
            read_only_hint: Some(false),
            destructive_hint: Some(false),
            idempotent_hint: Some(false),
            open_world_hint: Some(true),
        })
}

/// Tool schema for `pagesift_compute` (1.9 Compute).
pub fn compute_def() -> ToolDef {
    let mut props = Map::new();
    extend_props(
        &mut props,
        json!({
            "action": {
                "type": "string",
                "enum": [
                    "align", "calc", "update", "scenario",
                    "recipes", "recipe", "recipe_get",
                    "run", "runs", "learn", "learn_status"
                ],
                "description": "Compute operation: align, calc (default), update, scenario, recipes/recipe, recipe_get, run, runs, learn, or learn_status."
            },
            "op": { "description": "Operator or sub-operation (e.g. growth_rate, cagr, add, sub, mul, div, weighted_mean, rank, zscore, ols, matmul, dot, moving_window, create, get, list, save, snapshot, or a CalcOp object)." },
            "calcOp": { "description": "Alias for 'op' specifying a CalcOp." },
            "calcRequest": { "type": "object", "description": "Full typed CalcRequest object for calc or run." },
            "calcId": { "type": "string", "description": "Calculation artifact identifier." },
            "formulaId": { "type": "string", "description": "Formula lineage identifier." },
            "sourceId": { "type": "string", "description": "Context source identifier used to enrich provenance URLs." },
            "entity": { "type": "string", "description": "Entity label for shorthand calc requests." },
            "entityId": { "type": "string", "description": "Alias for 'entity'." },
            "metric": { "type": "string", "description": "Metric key for shorthand calc requests." },
            "metricKey": { "type": "string", "description": "Alias for 'metric'." },
            "unit": { "description": "Unit specification (e.g. 'ratio', 'percent', 'dimensionless', or typed ComputeUnit object)." },
            "base": { "type": "number", "description": "Base scalar value for two-point shorthand calculations such as growth_rate." },
            "curr": { "type": "number", "description": "Current scalar value for two-point shorthand calculations." },
            "basePeriod": { "type": "string", "description": "Period label for 'base' value." },
            "currPeriod": { "type": "string", "description": "Period label for 'curr' value." },
            "values": {
                "type": "array",
                "items": { "type": "number", "description": "Numeric series point." },
                "description": "Numeric values array for shorthand vector calculations."
            },
            "weights": {
                "type": "array",
                "items": { "type": "number", "description": "Numeric weight." },
                "description": "Weights vector for weighted_mean calculations."
            },
            "inputs": {
                "type": "array",
                "items": { "type": "object", "description": "AlignedInputSeries record." },
                "description": "Structured AlignedInputSeries inputs for align, calc, or update."
            },
            "descending": { "type": "boolean", "description": "Sort direction for rank operator." },
            "includeIntercept": { "type": "boolean", "description": "Include intercept term in OLS regression." },
            "window": { "type": "integer", "minimum": 1, "description": "Window size for moving_window operator." },
            "correlation": { "type": "number", "minimum": -1.0, "maximum": 1.0, "description": "Input error correlation coefficient for uncertainty propagation." },
            "skipAlignCheck": { "type": "boolean", "description": "Skip alignment pre-check when inputs are already validated." }
        }),
    );

    extend_props(
        &mut props,
        json!({
            "nodes": {
                "type": "array",
                "items": { "type": "object", "description": "Compute DAG node." },
                "description": "DAG nodes to register during incremental update."
            },
            "delta": { "type": "object", "description": "ComputeInputDelta payload for incremental DAG update." },
            "verifyAgainstFull": { "type": "boolean", "description": "Cross-check incremental DAG output against full recomputation." },
            "scenarioId": { "type": "string", "description": "Scenario identifier for scenario lookup or execution." },
            "scenario": { "type": "object", "description": "Typed ScenarioRequest object (strictly Hypothesis/AssumptionOnly)." },
            "recipe": { "type": "object", "description": "Typed CalcRecipe object to save via action='recipes'." },
            "recipeId": { "type": "string", "description": "Saved recipe identifier for recipe_get or run." },
            "version": { "type": "integer", "minimum": 1, "description": "Recipe version number." },
            "recipeVersion": { "type": "integer", "minimum": 1, "description": "Alias for 'version' when running a recipe." },
            "recipeBindings": { "type": "object", "description": "Named AlignedInputSeries bindings for recipe execution." },
            "remoteSeriesKeys": {
                "type": "array",
                "items": { "type": "string", "description": "Mesh shared memory series key." },
                "description": "Series keys resolved through the decoupled Mesh facts bridge."
            },
            "runRequest": { "type": "object", "description": "Full typed RunComputeRequest payload." },
            "requestId": { "type": "string", "description": "Identifier for a delegated compute run." },
            "deadlineMs": { "type": "integer", "minimum": 1, "description": "Execution deadline in milliseconds for delegated runs." },
            "memoryCapBytes": { "type": "integer", "minimum": 1024, "description": "Memory cap in bytes for delegated runs." },
            "precision": { "type": "object", "description": "PrecisionSpec controlling numeric tolerances." },
            "decisionThreshold": { "type": "number", "description": "Optional decision threshold for sensitivity evaluation." },
            "scopeId": { "type": "string", "description": "Scope identifier when querying Compute learn state." }
        }),
    );

    let schema = json!({
        "type": "object",
        "properties": Value::Object(props),
        "additionalProperties": true
    });

    ToolDef::new(COMPUTE, schema)
        .title("Evidence-Grounded Quantitative Compute")
        .description(
            "Run deterministic, provenance-preserving quantitative calculations over evidence: \
             unit/currency/calendar alignment checks (align), typed scalar/vector/matrix operators \
             with full lineage (calc), incremental DAG updates (update), strictly isolated \
             Hypothesis/AssumptionOnly scenarios (scenario), versioned recipes (recipes, recipe_get), \
             budget-constrained delegated runs (run, runs), and compute calibration state (learn).",
        )
        .output_schema(compute_output_schema())
        .annotations(ToolAnnotations {
            title: Some("pagesift compute".into()),
            read_only_hint: Some(false),
            destructive_hint: Some(false),
            idempotent_hint: Some(false),
            open_world_hint: Some(false),
        })
}

/// Tool schema for `pagesift_runtime` (2.0 Runtime).
pub fn runtime_def() -> ToolDef {
    let mut props = Map::new();
    extend_props(
        &mut props,
        json!({
            "action": {
                "type": "string",
                "enum": [
                    "compile", "route", "submit", "create", "run",
                    "tasks", "list", "get", "pause", "cancel", "delete",
                    "recompile", "resume", "retry", "compose",
                    "learn", "learn_status", "templates", "events", "history"
                ],
                "description": "Runtime operation: compile, route, submit (default when goal/contract is supplied), tasks, get, pause, cancel, recompile, resume, retry, compose, learn/learn_status, templates, events, or history."
            },
            "op": { "type": "string", "description": "Alias for 'action'." },
            "tenantId": { "type": "string", "description": "Optional tenant identifier." },
            "taskId": { "type": "string", "description": "Target runtime task identifier." },
            "id": { "type": "string", "description": "Alias for 'taskId'." },
            "contract": { "type": "object", "description": "Full typed TaskContract object." },
            "goal": { "type": "string", "description": "Natural-language or structured task objective." },
            "targetObjects": {
                "type": "array",
                "items": { "type": "string", "description": "Target URL or logical resource key." },
                "description": "Target objects for the task contract."
            },
            "targetUrls": {
                "type": "array",
                "items": { "type": "string", "description": "Target HTTP(S) URL." },
                "description": "Alias for 'targetObjects' accepting target URLs."
            },
            "urls": {
                "type": "array",
                "items": { "type": "string", "description": "Target HTTP(S) URL." },
                "description": "Alias for 'targetObjects'."
            },
            "routeMode": {
                "type": "string",
                "enum": ["Native", "Assisted", "Model", "Budget", "native", "assisted", "model", "budget"],
                "description": "Execution routing policy (default: Native deterministic execution)."
            },
            "routingMode": {
                "type": "string",
                "enum": ["Native", "Assisted", "Model", "Budget", "native", "assisted", "model", "budget"],
                "description": "Alias for 'routeMode'."
            },
            "mode": { "type": "string", "description": "Task execution mode such as one_shot, continuous, or watch." },
            "continuous": { "type": "boolean", "description": "Keep task alive in Waiting state for continuous monitoring." },
            "callerId": { "type": "string", "description": "Caller identity recorded in AuthScope." },
            "allowedHosts": {
                "type": "array",
                "items": { "type": "string", "description": "Allowed hostname." },
                "description": "Strict AuthScope host allowlist enforced across fetches and redirects."
            },
            "allowedTools": {
                "type": "array",
                "items": { "type": "string", "description": "Allowed runtime tool name." },
                "description": "Explicit AuthScope tool allowlist."
            },
            "allowRemoteMesh": { "type": "boolean", "description": "Permit remote Mesh queries within AuthScope." },
            "allowExternalLlm": { "type": "boolean", "description": "Permit external LLM assistance when routing allows." },
            "allowLocalModel": { "type": "boolean", "description": "Permit local model assistance when routing allows." }
        }),
    );

    extend_props(
        &mut props,
        json!({
            "budget": { "type": "object", "description": "TaskBudget object specifying max_wall_ms, max_pages, max_tokens, and cost caps." },
            "maxWallMs": { "type": "integer", "minimum": 1, "description": "Wall-clock time cap in milliseconds." },
            "deadlineMs": { "type": "integer", "minimum": 1, "description": "Alias for 'maxWallMs'." },
            "maxPages": { "type": "integer", "minimum": 1, "description": "Maximum number of pages or network fetches allowed." },
            "maxRequests": { "type": "integer", "minimum": 1, "description": "Alias for 'maxPages'." },
            "maxTokens": { "type": "integer", "minimum": 1, "description": "Maximum token budget." },
            "maxCostUsdE4": { "type": "integer", "minimum": 0, "description": "Cost cap in ten-thousandths of a US dollar." },
            "hardConstraints": {
                "type": "array",
                "items": { "type": "object", "description": "HardConstraint rule." },
                "description": "Hard constraints enforced during plan compilation and execution."
            },
            "preferences": {
                "type": "array",
                "items": { "type": "object", "description": "OptimizationPref weight." },
                "description": "Optimization preferences for plan compilation."
            },
            "acceptance": { "type": "object", "description": "AcceptanceCriteria specifying required conditions and proof standards." },
            "routeRequest": { "type": "object", "description": "RouteRequest object for action='route'." },
            "calcRequest": { "type": "object", "description": "Optional CalcRequest attached to Compute steps in a runtime task." },
            "failedStepId": { "type": "string", "description": "Failed step identifier for action='recompile'." },
            "stepId": { "type": "string", "description": "Alias for 'failedStepId'." },
            "failureReason": { "type": "string", "description": "Failure reason recorded during partial recompilation." },
            "reason": { "type": "string", "description": "Alias for 'failureReason'." },
            "newBudget": { "type": "object", "description": "Optional updated TaskBudget for action='recompile'." },
            "spec": { "type": "object", "description": "CompositeTaskSpec object for action='compose'." },
            "afterSeq": { "type": "integer", "minimum": 0, "description": "Return task events strictly after this sequence number." },
            "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "description": "Maximum task events to return." }
        }),
    );

    let schema = json!({
        "type": "object",
        "properties": Value::Object(props),
        "additionalProperties": true
    });

    ToolDef::new(RUNTIME, schema)
        .title("Deterministic Task Runtime")
        .description(
            "Compile, route, execute, compose, and manage durable PageSift Runtime tasks with \
             explicit AuthScope isolation, ControlPlaneFence injection guards, 8-state outcomes \
             (Done, Partial, Unknown, Conflict, Budget, Blocked, Review, Waiting), partial \
             recompilation, crash-safe resume, and plan experience templates.",
        )
        .output_schema(runtime_output_schema())
        .annotations(ToolAnnotations {
            title: Some("pagesift runtime".into()),
            read_only_hint: Some(false),
            destructive_hint: Some(false),
            idempotent_hint: Some(false),
            open_world_hint: Some(true),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::validate;

    #[test]
    fn mcr_definitions_are_well_formed_and_described() {
        fn walk(schema: &Value, path: &str) {
            if let Some(props) = schema.get("properties").and_then(Value::as_object) {
                for (k, v) in props {
                    let here = format!("{path}.{k}");
                    let described = v
                        .get("description")
                        .and_then(Value::as_str)
                        .is_some_and(|d| !d.trim().is_empty());
                    assert!(described, "{here} has no description");
                    walk(v, &here);
                }
            }
            if let Some(items) = schema.get("items") {
                walk(items, &format!("{path}[]"));
            }
        }

        let defs = [mesh_def(), compute_def(), runtime_def()];
        let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, [MESH, COMPUTE, RUNTIME]);

        for def in &defs {
            assert_eq!(def.input_schema["type"], "object", "{}", def.name);
            assert!(
                def.description.is_some(),
                "{} missing description",
                def.name
            );
            let out = def.output_schema.as_ref().expect("outputSchema");
            assert_eq!(out["type"], "object", "{} outputSchema", def.name);
            walk(&def.input_schema, &def.name);
            walk(out, &format!("{}.output", def.name));

            let dumped = serde_json::to_string(&def.to_json())
                .unwrap()
                .replace("openWorldHint", "");
            for forbidden in ["Forge", "Probe", "Sense", "World"] {
                assert!(
                    !dumped.contains(forbidden),
                    "{} schema leaked excluded term {forbidden}",
                    def.name
                );
            }
        }
    }

    #[test]
    fn mcr_schemas_validate_valid_and_reject_invalid_actions() {
        let mesh = mesh_def();
        validate(
            &mesh.input_schema,
            &json!({"action": "link_query", "query": "AAPL revenue", "maxHops": 2}),
        )
        .unwrap();
        validate(
            &mesh.input_schema,
            &json!({"action": "memory_put", "memoryId": "m1", "payload": {"v": 1}}),
        )
        .unwrap();
        assert!(validate(&mesh.input_schema, &json!({"action": "bogus_op"})).is_err());

        let compute = compute_def();
        validate(
            &compute.input_schema,
            &json!({"action": "calc", "op": "growth_rate", "base": 100.0, "curr": 135.0}),
        )
        .unwrap();
        validate(
            &compute.input_schema,
            &json!({"action": "recipe", "op": "list"}),
        )
        .unwrap();
        assert!(validate(&compute.input_schema, &json!({"action": "invalid_action"})).is_err());

        let runtime = runtime_def();
        validate(
            &runtime.input_schema,
            &json!({"action": "compile", "goal": "Verify Q3 figures", "routeMode": "Native"}),
        )
        .unwrap();
        validate(&runtime.input_schema, &json!({"action": "tasks"})).unwrap();
        assert!(validate(&runtime.input_schema, &json!({"action": "unknown_rt"})).is_err());
    }
}
