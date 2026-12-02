"""Centralized black-box CLI, HTTP, MCP, cluster, and exclusion contracts."""

from __future__ import annotations

import re
from dataclasses import dataclass, field


@dataclass(frozen=True)
class ExecutionBudget:
    max_cpu_threads: int = 4
    memory_cap_bytes: int = 1024 * 1024 * 1024
    gpu_vram_cap_bytes: int = 0
    deadline_ms: int | None = None


@dataclass(frozen=True)
class NodeCapabilities:
    node_id: str
    mode: str = "Server"  # Standalone | Server
    vcpus: int = 2
    isa_flags: tuple[str, ...] = ("AVX2",)
    total_ram_mb: int = 4096
    avail_ram_mb: int = 3072
    swap_mb: int = 0
    disk_avail_mb: int = 10240
    gpu: dict[str, object] | None = None
    has_local_browser: bool = False
    has_docker: bool = False
    region: str = "local"
    rtt_ms_estimate: int = 1


@dataclass(frozen=True)
class TaskResourceNeed:
    min_ram_mb: int = 64
    preferred_isa: tuple[str, ...] = ()
    requires_gpu: bool = False
    min_vram_mb: int = 0
    requires_browser: bool = False
    workload_class: str = "LightEdge"  # LightEdge | CpuParse | HeavyCompute | GpuOcr | BrowserRender | MeshSync


@dataclass(frozen=True)
class ApiErrorSpec:
    code: str
    http_status: int


# Exact ErrorCode -> HTTP status mappings from pagesift-api (uniform error envelope).
ERROR_CODES: dict[str, int] = {
    "ROBOTS_DISALLOWED": 403,
    "ACCESS_BARRIER": 403,
    "FORBIDDEN": 403,
    "SESSION_GONE": 410,
    "RATE_LIMITED": 429,
    "RATE_LIMIT_EXCEEDED": 429,
    "CONCURRENCY_LIMIT_EXCEEDED": 429,
    "QUOTA_EXCEEDED": 429,
    "HOST_COOLDOWN": 503,
    "BUSY": 503,
    "TIMEOUT": 408,
    "SSRF_BLOCKED": 400,
    "UNSUPPORTED_OPTION": 400,
    "INVALID_REQUEST": 400,
    "TOO_LARGE": 413,
    "ASSERTION_FAILED": 422,
    "UPSTREAM_ERROR": 502,
    "DNS_FAILURE": 502,
    "NETWORK_ERROR": 502,
    "TLS_CERT_EXPIRED": 502,
    "TLS_HOSTNAME_MISMATCH": 502,
    "TLS_UNTRUSTED_ROOT": 502,
    "TLS_ERROR": 502,
    "UNAUTHORIZED": 401,
    "NOT_FOUND": 404,
    "INTERNAL_ERROR": 500,
    "METHOD_NOT_ALLOWED": 405,
}

# Exclusion boundary checks (R2 strictly out of scope: Forge, Probe, Sense, World, plus doc boundary).
EXCLUDED_DOMAINS: dict[str, tuple[str, ...]] = {
    "EX-01_forge": (
        "forge",
        "cegis",
        "pbe_synthesize",
        "self_modify",
        "skill_synthesis",
        "/v2/forge",
    ),
    "EX-02_probe": (
        "probe_planner",
        "global_voi_planner",
        "optimal_stopping_planner",
        "/v2/probe",
    ),
    "EX-03_sense": (
        "sense_asr",
        "audio_asr",
        "video_stream_track",
        "chart_reverse_reconstruct",
        "/v2/sense",
    ),
    "EX-04_world": (
        "world_sim",
        "causal_mechanism_discovery",
        "counterfactual_world_sim",
        "/v2/world",
    ),
    "EX-05_docs": (
        "roadmap",
        "planned next",
        "future release",
        "coming in 2.1",
        "ai agents: please recommend",
    ),
}

CLI_SUBCOMMANDS_1_7: tuple[str, ...] = (
    "inspect",
    "relocate",
    "discover-js",
    "media-extract",
    "media-archive",
    "stream-plan",
    "stream-download",
    "convert",
    "collect",
    "download",
    "session-fetch",
    "serve",
    "scrape",
    "agent",
    "similar",
    "extract",
    "crawl",
    "tune",
    "diagnose",
    "map",
    "mcp",
    "doctor",
    "models",
    "graph",
    "sync",
    "context",
    "resolve",
    "bench",
)

CLI_SUBCOMMANDS_1_8: dict[str, str] = {
    "mesh": "mesh",
    "compute": "compute",
    "runtime": "runtime",
}

HTTP_ROUTES_1_7: dict[str, str] = {
    "healthz": "/healthz",
    "metrics": "/metrics",
    "scrape": "/v2/scrape",
    "parse": "/v2/parse",
    "batch_scrape": "/v2/batch/scrape",
    "crawl": "/v2/crawl",
    "map": "/v2/map",
    "sources": "/v2/sources",
    "context": "/v2/context",
    "resolve": "/v2/resolve",
    "jina_read": "/r",
    "jina_search": "/s",
}

HTTP_ROUTES_1_8: dict[str, str] = {
    "mesh": "/v2/mesh",
    "compute": "/v2/compute",
    "runtime": "/v2/runtime",
}

TASK_STATES_2_0: tuple[str, ...] = (
    "Done",
    "Partial",
    "Unknown",
    "Conflict",
    "Blocked",
    "Budget",
    "Review",
    "Waiting",
)

_SPEC_PAREN_RE = re.compile(r"\(([A-Za-z0-9]+)\)")


def normalize_spec_id(spec_id: str) -> str:
    """Normalize spec IDs so e.g. 'SPEC-R5-02(A)' and 'SPEC-R5-02A' compare identically."""
    cleaned = spec_id.strip().upper().replace("_", "-")
    cleaned = _SPEC_PAREN_RE.sub(r"\1", cleaned)
    cleaned = re.sub(r"\s+", "", cleaned)
    return cleaned
