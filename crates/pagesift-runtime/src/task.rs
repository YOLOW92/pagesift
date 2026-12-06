//! Declarative task contracts, 8 explicit outcome states, execution phases,
//! coverage tracking, budgets, and strict zero-inherited-auth scoping.

use std::collections::BTreeSet;
use std::fmt;

use pagesift_flow::ExecutionBudget;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

// [策略] 默认单任务墙钟上限 30_000 ms（30 秒），避免未设限任务长期占用运行时资源
const DEFAULT_MAX_WALL_MS: u64 = 30_000;
// [策略] 默认单任务最大抓取页数 64 页
const DEFAULT_MAX_PAGES: usize = 64;
// [策略] 默认单任务最大上下文/模型 Token 配额 32_768
const DEFAULT_MAX_TOKENS: usize = 32_768;
// [策略] 默认单任务成本上限 0.50 USD（万分之一美元单位 = 5_000）
const DEFAULT_MAX_COST_USD_E4: u64 = 5_000;
// [策略] 默认单任务内存上限 256 MiB
const DEFAULT_MEMORY_CAP_BYTES: usize = 256 * 1024 * 1024;
// [策略] 默认最低证据覆盖率阈值 1.0（需满足全部预期对象）
const DEFAULT_MIN_COVERAGE_RATIO: f64 = 1.0;
// [策略] 计划签名摘要截断字节数 16（32 位 hex 字符），兼具低碰撞与紧凑键值
const SIGNATURE_HEX_BYTES: usize = 16;

/// Eight explicit task outcome states (Roadmap §6.2 Task).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TaskOutcomeState {
    Done,
    Partial,
    Unknown,
    Conflict,
    Blocked,
    Budget,
    Review,
    Waiting,
}

impl TaskOutcomeState {
    pub fn is_terminal_success(self) -> bool {
        self == Self::Done
    }

    pub fn requires_attention(self) -> bool {
        matches!(self, Self::Conflict | Self::Blocked | Self::Review)
    }
}

/// Lifecycle execution phase separate from epistemic [`TaskOutcomeState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExecutionPhase {
    Queued,
    Compiling,
    Executing,
    Verifying,
    Paused,
    Suspended,
    Finished,
    Cancelled,
}

impl ExecutionPhase {
    pub fn is_resumable_on_restart(self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Compiling | Self::Executing | Self::Verifying | Self::Suspended
        )
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Finished | Self::Cancelled)
    }
}

/// Native-first routing strategy declared on [`TaskContract`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RouteMode {
    /// Strictly blocks any external or local LLM call; reports explicit gaps if native cannot finish.
    Native,
    /// Native first; may call permitted models within budget for genuine semantic gaps.
    Assisted,
    /// Model-guided semantic planning while Runtime enforces auth, budget, and verification.
    Model,
    /// Minimizes total end-to-end cost (CPU + Net + Model) subject to quality constraints.
    Budget,
}

impl fmt::Display for RouteMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Native => write!(f, "native"),
            Self::Assisted => write!(f, "assisted"),
            Self::Model => write!(f, "model"),
            Self::Budget => write!(f, "budget"),
        }
    }
}

// [策略] 默认 Mesh 访问密级 1（最小权限基线）
fn default_mesh_clearance() -> u8 {
    1
}

/// Explicit per-submission authorization scope.
///
/// Never persisted inside reusable experience templates (`wlrn`): every reused plan MUST
/// re-bind and filter against the newly submitted `TaskContract::auth`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthScope {
    pub tenant_id: String,
    pub caller_id: String,
    pub allowed_hosts: BTreeSet<String>,
    pub allowed_tools: BTreeSet<String>,
    pub allow_remote_mesh: bool,
    pub allow_external_llm: bool,
    pub allow_local_model: bool,
    #[serde(default = "default_mesh_clearance")]
    pub mesh_clearance: u8,
    #[serde(default)]
    pub mesh_scopes: BTreeSet<String>,
    #[serde(default)]
    pub allow_derived_export: bool,
}

impl AuthScope {
    pub fn deterministic_local(tenant_id: impl Into<String>, caller_id: impl Into<String>) -> Self {
        let mut allowed_tools = BTreeSet::new();
        allowed_tools.insert("loop.fetch".to_owned());
        allowed_tools.insert("context.search".to_owned());
        allowed_tools.insert("resolve.check".to_owned());
        allowed_tools.insert("compute.calc".to_owned());
        Self {
            tenant_id: tenant_id.into(),
            caller_id: caller_id.into(),
            allowed_hosts: BTreeSet::new(),
            allowed_tools,
            allow_remote_mesh: false,
            allow_external_llm: false,
            allow_local_model: false,
            mesh_clearance: default_mesh_clearance(),
            mesh_scopes: BTreeSet::new(),
            allow_derived_export: false,
        }
    }

    pub fn permits_host(&self, host: &str) -> bool {
        if host.is_empty() {
            return true;
        }
        let norm = host.trim().to_ascii_lowercase();
        self.allowed_hosts.contains("*") || self.allowed_hosts.contains(&norm)
    }

    pub fn permits_tool(&self, tool: &str) -> bool {
        self.allowed_tools.contains("*") || self.allowed_tools.contains(tool)
    }

    /// Strict privilege intersection (`parent ∩ child`) used by `Compose`.
    pub fn intersect(&self, child: &Self) -> Self {
        let allowed_hosts = if self.allowed_hosts.contains("*") {
            child
                .allowed_hosts
                .iter()
                .map(|h| h.trim().to_ascii_lowercase())
                .collect()
        } else if child.allowed_hosts.contains("*") {
            self.allowed_hosts
                .iter()
                .map(|h| h.trim().to_ascii_lowercase())
                .collect()
        } else {
            let parent_norm: BTreeSet<String> = self
                .allowed_hosts
                .iter()
                .map(|h| h.trim().to_ascii_lowercase())
                .collect();
            child
                .allowed_hosts
                .iter()
                .map(|h| h.trim().to_ascii_lowercase())
                .filter(|h| parent_norm.contains(h))
                .collect()
        };

        let allowed_tools = if self.allowed_tools.contains("*") {
            child.allowed_tools.clone()
        } else if child.allowed_tools.contains("*") {
            self.allowed_tools.clone()
        } else {
            self.allowed_tools
                .intersection(&child.allowed_tools)
                .cloned()
                .collect()
        };

        let mesh_scopes = if self.mesh_scopes.contains("*") {
            child.mesh_scopes.clone()
        } else if child.mesh_scopes.contains("*") {
            self.mesh_scopes.clone()
        } else {
            self.mesh_scopes
                .intersection(&child.mesh_scopes)
                .cloned()
                .collect()
        };

        Self {
            tenant_id: self.tenant_id.clone(),
            caller_id: child.caller_id.clone(),
            allowed_hosts,
            allowed_tools,
            allow_remote_mesh: self.allow_remote_mesh && child.allow_remote_mesh,
            allow_external_llm: self.allow_external_llm && child.allow_external_llm,
            allow_local_model: self.allow_local_model && child.allow_local_model,
            mesh_clearance: self.mesh_clearance.min(child.mesh_clearance),
            mesh_scopes,
            allow_derived_export: self.allow_derived_export && child.allow_derived_export,
        }
    }

    /// Checks whether `child` fits strictly inside `self` without privilege escalation.
    pub fn check_child_within_parent(&self, child: &Self) -> Result<(), String> {
        if !child.tenant_id.is_empty() && child.tenant_id != self.tenant_id {
            return Err(format!(
                "child tenant '{}' differs from parent tenant '{}'",
                child.tenant_id, self.tenant_id
            ));
        }
        if child.allow_remote_mesh && !self.allow_remote_mesh {
            return Err("child requests allow_remote_mesh denied by parent".to_owned());
        }
        if child.allow_external_llm && !self.allow_external_llm {
            return Err("child requests allow_external_llm denied by parent".to_owned());
        }
        if child.allow_local_model && !self.allow_local_model {
            return Err("child requests allow_local_model denied by parent".to_owned());
        }
        if child.mesh_clearance > self.mesh_clearance {
            return Err(format!(
                "child requests mesh_clearance {} > parent {}",
                child.mesh_clearance, self.mesh_clearance
            ));
        }
        if child.allow_derived_export && !self.allow_derived_export {
            return Err("child requests allow_derived_export denied by parent".to_owned());
        }
        for scope in &child.mesh_scopes {
            if scope == "*" && !self.mesh_scopes.contains("*") {
                return Err("child requests wildcard mesh_scope '*' denied by parent".to_owned());
            }
            if !self.mesh_scopes.contains("*") && !self.mesh_scopes.contains(scope) {
                return Err(format!(
                    "child requests mesh_scope '{scope}' not in parent.mesh_scopes"
                ));
            }
        }
        for host in &child.allowed_hosts {
            if host == "*" && !self.allowed_hosts.contains("*") {
                return Err("child requests wildcard host '*' denied by parent".to_owned());
            }
            if !self.permits_host(host) {
                return Err(format!(
                    "child requests host '{host}' not in parent.allowed_hosts"
                ));
            }
        }
        for tool in &child.allowed_tools {
            if tool == "*" && !self.allowed_tools.contains("*") {
                return Err("child requests wildcard tool '*' denied by parent".to_owned());
            }
            if !self.permits_tool(tool) {
                return Err(format!(
                    "child requests tool '{tool}' not in parent.allowed_tools"
                ));
            }
        }
        Ok(())
    }
}

/// Hard resource and cost bounds for a task contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskBudget {
    pub max_wall_ms: u64,
    pub max_pages: usize,
    pub max_tokens: usize,
    pub max_cost_usd_e4: u64,
    pub max_cpu_threads: usize,
    pub memory_cap_bytes: usize,
}

impl Default for TaskBudget {
    fn default() -> Self {
        Self {
            max_wall_ms: DEFAULT_MAX_WALL_MS,
            max_pages: DEFAULT_MAX_PAGES,
            max_tokens: DEFAULT_MAX_TOKENS,
            max_cost_usd_e4: DEFAULT_MAX_COST_USD_E4,
            max_cpu_threads: pagesift_net::resources::default_cpu_threads(),
            memory_cap_bytes: DEFAULT_MEMORY_CAP_BYTES,
        }
    }
}

impl TaskBudget {
    pub fn to_flow_budget(self) -> ExecutionBudget {
        ExecutionBudget::cpu_only(
            self.max_cpu_threads.max(1),
            self.memory_cap_bytes.max(1024),
            Some(self.max_wall_ms.max(1)),
        )
    }

    pub fn clamp_to(&self, parent: &Self) -> Self {
        Self {
            max_wall_ms: self.max_wall_ms.min(parent.max_wall_ms),
            max_pages: self.max_pages.min(parent.max_pages),
            max_tokens: self.max_tokens.min(parent.max_tokens),
            max_cost_usd_e4: self.max_cost_usd_e4.min(parent.max_cost_usd_e4),
            max_cpu_threads: self.max_cpu_threads.min(parent.max_cpu_threads).max(1),
            memory_cap_bytes: self.memory_cap_bytes.min(parent.memory_cap_bytes),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HardConstraint {
    pub constraint_id: String,
    pub description: String,
    #[serde(default)]
    pub min_independent_roots: usize,
    #[serde(default)]
    pub required_tools: Vec<String>,
    #[serde(default)]
    pub required_hosts: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OptimizationPref {
    MinimizeCost,
    MinimizeLatency,
    MaximizeCoverage,
    PreferDeterministic,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcceptanceCriteria {
    pub min_coverage_ratio: f64,
    pub require_no_unresolved_conflict: bool,
    pub require_review_on_partial: bool,
    #[serde(default)]
    pub expected_outputs: BTreeSet<String>,
}

impl Default for AcceptanceCriteria {
    fn default() -> Self {
        Self {
            min_coverage_ratio: DEFAULT_MIN_COVERAGE_RATIO,
            require_no_unresolved_conflict: true,
            require_review_on_partial: false,
            expected_outputs: BTreeSet::new(),
        }
    }
}

/// Separation between execution progress and verified completion coverage.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionCoverage {
    pub completed_parts: BTreeSet<String>,
    pub expected_parts: BTreeSet<String>,
    pub unsatisfied_conditions: Vec<String>,
}

impl CompletionCoverage {
    pub fn coverage_ratio(&self) -> f64 {
        if self.expected_parts.is_empty() {
            if self.unsatisfied_conditions.is_empty() && !self.completed_parts.is_empty() {
                return 1.0;
            }
            return 0.0;
        }
        let hit = self
            .expected_parts
            .intersection(&self.completed_parts)
            .count();
        hit as f64 / self.expected_parts.len() as f64
    }
}

/// Declarative task specification submitted to [`crate::RuntimeEngine`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskContract {
    pub task_id: String,
    pub goal: String,
    pub target_objects: Vec<String>,
    #[serde(default)]
    pub hard_constraints: Vec<HardConstraint>,
    #[serde(default)]
    pub preferences: Vec<OptimizationPref>,
    #[serde(default)]
    pub acceptance: AcceptanceCriteria,
    pub auth: AuthScope,
    #[serde(default)]
    pub budget: TaskBudget,
    pub route_mode: RouteMode,
    #[serde(default)]
    pub continuous: bool,
}

impl TaskContract {
    /// Stable structural goal signature excluding `task_id` and `auth`.
    /// Ensures plan experience lookup never leaks or binds to prior tenant credentials.
    pub fn goal_signature_hash(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.goal.trim().to_ascii_lowercase().as_bytes());
        hasher.update(b"\x1f");
        let mut targets = self.target_objects.clone();
        targets.sort();
        for t in targets {
            hasher.update(t.trim().as_bytes());
            hasher.update(b"\x1f");
        }
        let mut cids: Vec<&str> = self
            .hard_constraints
            .iter()
            .map(|c| c.constraint_id.as_str())
            .collect();
        cids.sort_unstable();
        for cid in cids {
            hasher.update(cid.as_bytes());
            hasher.update(b"\x1f");
        }
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(SIGNATURE_HEX_BYTES * 2);
        for b in &digest[..SIGNATURE_HEX_BYTES] {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{b:02x}");
        }
        hex
    }
}
