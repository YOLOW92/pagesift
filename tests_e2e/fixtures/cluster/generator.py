"""Deterministic pure-stdlib fixture generator for PageSift 1.8 cluster & deployment E2E tests."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
from typing import Any

CLUSTER_FIXTURES_DIR = Path(__file__).resolve().parent


def _json_bytes(obj: Any) -> bytes:
    return (json.dumps(obj, indent=2, ensure_ascii=False, sort_keys=False) + "\n").encode("utf-8")


def build_node_profiles() -> dict[str, Any]:
    """Authoritative heterogeneous NodeCapabilities aligned with PROJECT.md, SSH config, and Colab specs."""
    nodes: list[dict[str, Any]] = [
        {
            "node_id": "aiseek-main",
            "mode": "Server",
            "vcpus": 6,
            "isa_flags": ["AVX2"],
            "total_ram_mb": 15360,
            "avail_ram_mb": 13200,
            "swap_mb": 0,
            "disk_avail_mb": 81920,
            "gpu": None,
            "has_local_browser": True,
            "has_docker": True,
            "region": "aiseek-main",
            "rtt_ms_estimate": 25,
            "provider": "aiseek",
            "ipv4_only": False,
            "no_build": False,
            "cost_cu_hr": 0.0,
        },
        {
            "node_id": "aiseek-vps2",
            "mode": "Server",
            "vcpus": 2,
            "isa_flags": ["AVX2"],
            "total_ram_mb": 7884,
            "avail_ram_mb": 6800,
            "swap_mb": 0,
            "disk_avail_mb": 40960,
            "gpu": None,
            "has_local_browser": False,
            "has_docker": True,
            "region": "aiseek-vps2",
            "rtt_ms_estimate": 35,
            "provider": "aiseek",
            "ipv4_only": False,
            "no_build": False,
            "cost_cu_hr": 0.0,
        },
        {
            "node_id": "oracle-tokyo",
            "mode": "Server",
            "vcpus": 2,
            "isa_flags": ["AVX2"],
            "total_ram_mb": 952,
            "avail_ram_mb": 700,
            "swap_mb": 0,
            "disk_avail_mb": 20480,
            "gpu": None,
            "has_local_browser": False,
            "has_docker": True,
            "region": "ap-tokyo",
            "rtt_ms_estimate": 18,
            "provider": "oracle",
            "ipv4_only": False,
            "no_build": True,
            "cost_cu_hr": 0.0,
        },
        {
            "node_id": "aiseek-jp",
            "mode": "Server",
            "vcpus": 2,
            "isa_flags": ["AVX2"],
            "total_ram_mb": 836,
            "avail_ram_mb": 620,
            "swap_mb": 0,
            "disk_avail_mb": 16384,
            "gpu": None,
            "has_local_browser": False,
            "has_docker": False,
            "region": "jp-east",
            "rtt_ms_estimate": 20,
            "provider": "aiseek",
            "ipv4_only": True,
            "no_build": True,
            "cost_cu_hr": 0.0,
        },
        {
            "node_id": "instabox",
            "mode": "Server",
            "vcpus": 2,
            "isa_flags": ["AVX2"],
            "total_ram_mb": 2048,
            "avail_ram_mb": 1536,
            "swap_mb": 0,
            "disk_avail_mb": 10240,
            "gpu": None,
            "has_local_browser": False,
            "has_docker": False,
            "region": "instabox",
            "rtt_ms_estimate": 45,
            "provider": "instabox",
            "ipv4_only": False,
            "no_build": True,
            "template": True,
            "cost_cu_hr": 0.0,
        },
        {
            "node_id": "colab-cpu-std-intel",
            "mode": "Server",
            "vcpus": 2,
            "isa_flags": ["AVX2", "FMA", "AES"],
            "total_ram_mb": 12974,
            "avail_ram_mb": 11500,
            "swap_mb": 0,
            "disk_avail_mb": 231219,
            "gpu": None,
            "has_local_browser": False,
            "has_docker": False,
            "region": "us-central1",
            "rtt_ms_estimate": 120,
            "provider": "colab",
            "ipv4_only": False,
            "no_build": False,
            "cost_cu_hr": 0.08,
        },
        {
            "node_id": "colab-cpu-std-amd",
            "mode": "Server",
            "vcpus": 2,
            "isa_flags": ["AVX2", "FMA", "AES", "SHA_NI"],
            "total_ram_mb": 12974,
            "avail_ram_mb": 11500,
            "swap_mb": 0,
            "disk_avail_mb": 231219,
            "gpu": None,
            "has_local_browser": False,
            "has_docker": False,
            "region": "us-east4",
            "rtt_ms_estimate": 130,
            "provider": "colab",
            "ipv4_only": False,
            "no_build": False,
            "cost_cu_hr": 0.08,
        },
        {
            "node_id": "colab-cpu-hm-amd",
            "mode": "Server",
            "vcpus": 8,
            "isa_flags": ["AVX2", "FMA", "AES", "SHA_NI"],
            "total_ram_mb": 52213,
            "avail_ram_mb": 48000,
            "swap_mb": 0,
            "disk_avail_mb": 231219,
            "gpu": None,
            "has_local_browser": False,
            "has_docker": False,
            "region": "asia-east1",
            "rtt_ms_estimate": 55,
            "provider": "colab",
            "ipv4_only": False,
            "no_build": False,
            "cost_cu_hr": 0.26,
        },
        {
            "node_id": "colab-t4-std",
            "mode": "Server",
            "vcpus": 2,
            "isa_flags": ["AVX2", "AVX512F", "AVX512BW", "AVX512VL", "FMA", "AES"],
            "total_ram_mb": 12974,
            "avail_ram_mb": 11500,
            "swap_mb": 0,
            "disk_avail_mb": 241356,
            "gpu": {"model": "Tesla T4", "vram_mb": 15360, "cc": "7.5"},
            "has_local_browser": False,
            "has_docker": False,
            "region": "asia-southeast1",
            "rtt_ms_estimate": 75,
            "provider": "colab",
            "ipv4_only": False,
            "no_build": False,
            "cost_cu_hr": 1.24,
        },
        {
            "node_id": "colab-l4",
            "mode": "Server",
            "vcpus": 12,
            "isa_flags": ["AVX2", "AVX512F", "AVX512BW", "AVX512VL", "AVX512_VNNI", "FMA", "AES"],
            "total_ram_mb": 54231,
            "avail_ram_mb": 50000,
            "swap_mb": 0,
            "disk_avail_mb": 241356,
            "gpu": {"model": "NVIDIA L4", "vram_mb": 23034, "cc": "8.9"},
            "has_local_browser": False,
            "has_docker": False,
            "region": "asia-southeast1",
            "rtt_ms_estimate": 70,
            "provider": "colab",
            "ipv4_only": False,
            "no_build": False,
            "cost_cu_hr": 2.33,
        },
    ]
    return {
        "schema_version": "1.0",
        "admission_rule": {
            "edge_total_ram_threshold_mb": 1024,
            "max_avail_ram_ratio": 0.7,
            "forbidden_edge_workloads": ["HeavyCompute", "GpuOcr", "BrowserRender"],
        },
        "nodes": nodes,
    }


def _oracle_node_eligible(node: dict[str, Any], need: dict[str, Any], rule: dict[str, Any]) -> bool:
    if int(node["vcpus"]) <= 0 or int(node["total_ram_mb"]) <= 0:
        return False
    if int(node["avail_ram_mb"]) < 0 or int(node["avail_ram_mb"]) > int(node["total_ram_mb"]):
        return False
    is_edge = int(node["total_ram_mb"]) < int(rule["edge_total_ram_threshold_mb"])
    if is_edge and need["workload_class"] in rule["forbidden_edge_workloads"]:
        return False
    if float(need["min_ram_mb"]) > float(node["avail_ram_mb"]) * float(rule["max_avail_ram_ratio"]):
        return False
    if bool(need["requires_browser"]) and not bool(node["has_local_browser"]):
        return False
    if bool(need["requires_gpu"]):
        gpu = node.get("gpu")
        if not isinstance(gpu, dict):
            return False
        if int(gpu.get("vram_mb", 0)) < int(need["min_vram_mb"]):
            return False
    return True


def build_task_needs() -> dict[str, Any]:
    """TaskResourceNeed vectors covering all 6 WorkloadClasses with <1 GiB & 0.7*avail_ram_mb oracles."""
    profile_doc = build_node_profiles()
    nodes = profile_doc["nodes"]
    rule = profile_doc["admission_rule"]

    tasks: list[dict[str, Any]] = [
        {
            "task_id": "light_edge_http",
            "min_ram_mb": 64,
            "preferred_isa": [],
            "requires_gpu": False,
            "min_vram_mb": 0,
            "requires_browser": False,
            "workload_class": "LightEdge",
        },
        {
            "task_id": "cpu_parse_sha_ni",
            "min_ram_mb": 256,
            "preferred_isa": ["SHA_NI"],
            "requires_gpu": False,
            "min_vram_mb": 0,
            "requires_browser": False,
            "workload_class": "CpuParse",
        },
        {
            "task_id": "ram_boundary_450m",
            "min_ram_mb": 450,
            "preferred_isa": ["AVX2"],
            "requires_gpu": False,
            "min_vram_mb": 0,
            "requires_browser": False,
            "workload_class": "CpuParse",
        },
        {
            "task_id": "heavy_compute_2g",
            "min_ram_mb": 2048,
            "preferred_isa": ["AVX512F"],
            "requires_gpu": False,
            "min_vram_mb": 0,
            "requires_browser": False,
            "workload_class": "HeavyCompute",
        },
        {
            "task_id": "heavy_compute_8g",
            "min_ram_mb": 8192,
            "preferred_isa": ["AVX2"],
            "requires_gpu": False,
            "min_vram_mb": 0,
            "requires_browser": False,
            "workload_class": "HeavyCompute",
        },
        {
            "task_id": "gpu_ocr_pdf",
            "min_ram_mb": 4096,
            "preferred_isa": ["AVX512F"],
            "requires_gpu": True,
            "min_vram_mb": 4096,
            "requires_browser": False,
            "workload_class": "GpuOcr",
        },
        {
            "task_id": "browser_render_spa",
            "min_ram_mb": 512,
            "preferred_isa": [],
            "requires_gpu": False,
            "min_vram_mb": 0,
            "requires_browser": True,
            "workload_class": "BrowserRender",
        },
        {
            "task_id": "mesh_sync_delta",
            "min_ram_mb": 512,
            "preferred_isa": ["AVX2"],
            "requires_gpu": False,
            "min_vram_mb": 0,
            "requires_browser": False,
            "workload_class": "MeshSync",
        },
    ]

    for t in tasks:
        allowed = [n["node_id"] for n in nodes if _oracle_node_eligible(n, t, rule)]
        forbidden = [n["node_id"] for n in nodes if not _oracle_node_eligible(n, t, rule)]
        pref = set(t["preferred_isa"])
        preferred_allowed = [
            n["node_id"]
            for n in nodes
            if n["node_id"] in allowed and pref.issubset(set(n["isa_flags"]))
        ]
        t["oracle"] = {
            "allowed_node_ids": allowed,
            "forbidden_node_ids": forbidden,
            "preferred_node_ids": preferred_allowed,
        }

    return {
        "schema_version": "1.0",
        "workload_classes": [
            "LightEdge",
            "CpuParse",
            "HeavyCompute",
            "GpuOcr",
            "BrowserRender",
            "MeshSync",
        ],
        "tasks": tasks,
    }


def build_malformed_profiles() -> dict[str, Any]:
    """Negative NodeCapabilities inputs that cluster registration/scheduler must reject."""
    base = {
        "node_id": "bad-node",
        "mode": "Server",
        "vcpus": 2,
        "isa_flags": ["AVX2"],
        "total_ram_mb": 4096,
        "avail_ram_mb": 2048,
        "swap_mb": 0,
        "disk_avail_mb": 10240,
        "gpu": None,
        "has_local_browser": False,
        "has_docker": False,
        "region": "local",
        "rtt_ms_estimate": 5,
    }
    cases = [
        {"case_id": "zero_vcpus", "reason": "vcpus must be >= 1", "profile": {**base, "node_id": "bad-vcpu", "vcpus": 0}},
        {
            "case_id": "negative_avail_ram",
            "reason": "avail_ram_mb must be >= 0",
            "profile": {**base, "node_id": "bad-neg-ram", "avail_ram_mb": -512},
        },
        {
            "case_id": "avail_exceeds_total",
            "reason": "avail_ram_mb cannot exceed total_ram_mb",
            "profile": {**base, "node_id": "bad-gt-ram", "total_ram_mb": 1024, "avail_ram_mb": 2048},
        },
        {
            "case_id": "zero_total_ram",
            "reason": "total_ram_mb must be > 0",
            "profile": {**base, "node_id": "bad-zero-ram", "total_ram_mb": 0, "avail_ram_mb": 0},
        },
        {
            "case_id": "empty_node_id",
            "reason": "node_id must be non-empty",
            "profile": {**base, "node_id": ""},
        },
        {
            "case_id": "negative_rtt",
            "reason": "rtt_ms_estimate must be >= 0",
            "profile": {**base, "node_id": "bad-rtt", "rtt_ms_estimate": -1},
        },
    ]
    return {"schema_version": "1.0", "cases": cases}


def build_colab_pool_policy() -> dict[str, Any]:
    """Deterministic Colab concurrency, retry, cooldown, isolation, and release policy fixtures."""
    return {
        "schema_version": "1.0",
        "cli_reference": "google-colab-cli v0.8.0",
        "auth_flag": ["--auth", "adc"],
        "concurrency_limits": {
            "T4": 2,
            "L4": 2,
            "combined_gpu_max": 4,
            "cpu_tested_max": 6,
            "t4_high_mem_available": False,
        },
        "env_vars": {
            "COLAB_CLI_ASSIGN_RETRIES": "3",
            "COLAB_CLI_RETRY_BACKOFF": "6",
        },
        "cooldown_policy": {
            "fast_503_max_elapsed_ms": 1500,
            "cold_start_503_min_elapsed_ms": 15000,
            "cpu_cooldown_window_min": 20,
            "cpu_burst_threshold": 10,
            "retry_schedule_sec": [6, 12, 24],
        },
        "isolation_policy": {
            "require_per_node_config": True,
            "config_flag": "--config",
            "session_flag": "-s",
            "forbidden_shared_default": "~/.config/colab-cli/sessions.json",
        },
        "release_contract": {
            "expected_sessions_after_stop": 0,
            "expected_usage_rate_after_stop": "0.00/hr",
        },
        "simulated_responses": {
            "http_412_t4_third": {
                "status": 412,
                "elapsed_ms": 420,
                "accelerator": "T4",
                "active_same_type": 2,
                "expected_action": "stop_same_type_scale_fallback_other_gpu_or_cpu_hm",
            },
            "http_412_l4_third": {
                "status": 412,
                "elapsed_ms": 380,
                "accelerator": "L4",
                "active_same_type": 2,
                "expected_action": "stop_same_type_scale_fallback_other_gpu_or_cpu_hm",
            },
            "http_503_fast_cooldown": {
                "status": 503,
                "elapsed_ms": 700,
                "accelerator": None,
                "expected_action": "enter_cooldown_and_reuse_existing_sessions",
            },
            "http_503_cold_start": {
                "status": 503,
                "elapsed_ms": 30700,
                "accelerator": "L4",
                "expected_action": "retry_same_nbh_up_to_3",
            },
            "sessions_released": {
                "sessions": [],
                "active_assignments": 0,
                "usage_rate": "0.00/hr",
            },
        },
    }


def build_ssh_hosts_manifest() -> dict[str, Any]:
    """Non-secret connection metadata and <1 GiB no-build constraints for 4 AISEEK VPS + Instabox."""
    return {
        "schema_version": "1.0",
        "no_build_ram_threshold_mb": 1024,
        "hosts": [
            {
                "alias": "aiseek-main",
                "hostname": "166.1.2.103",
                "user": "root",
                "port": 22,
                "force_ipv4": False,
                "ssh_flags": [],
                "total_ram_mb": 15360,
                "vcpus": 6,
                "allow_cargo_build": True,
                "allow_heavy_compute": True,
            },
            {
                "alias": "aiseek-vps2",
                "hostname": "87.229.95.171",
                "user": "root",
                "port": 22,
                "force_ipv4": False,
                "ssh_flags": [],
                "total_ram_mb": 7884,
                "vcpus": 2,
                "allow_cargo_build": True,
                "allow_heavy_compute": True,
            },
            {
                "alias": "oracle-tokyo",
                "hostname": "168.110.25.178",
                "user": "ubuntu",
                "port": 22,
                "force_ipv4": False,
                "ssh_flags": [],
                "total_ram_mb": 952,
                "vcpus": 2,
                "allow_cargo_build": False,
                "allow_heavy_compute": False,
            },
            {
                "alias": "aiseek-jp",
                "hostname": "20.222.123.29",
                "user": "aiseek",
                "port": 22,
                "force_ipv4": True,
                "ssh_flags": ["-4"],
                "total_ram_mb": 836,
                "vcpus": 2,
                "allow_cargo_build": False,
                "allow_heavy_compute": False,
            },
            {
                "alias": "instabox",
                "hostname": "ssh.instabox.sh",
                "user": "ibssh_ceskyaw7wlnvp4eh4f5hfmxov4",
                "port": 2222,
                "force_ipv4": False,
                "ssh_flags": ["-p", "2222"],
                "total_ram_mb": None,
                "vcpus": None,
                "allow_cargo_build": False,
                "allow_heavy_compute": False,
            },
        ],
    }


def build_topologies_expected() -> dict[str, Any]:
    """Expected checklist for the 3 required deployment topologies."""
    return {
        "schema_version": "1.0",
        "topologies": [
            {
                "id": "topology_1_multi_server_single_adaptive",
                "mode": "server",
                "roles": ["gateway", "standby", "worker"],
                "requires_heterogeneous_profile": True,
                "requires_cluster_listener": True,
                "description": "Single adaptive cluster program spanning heterogeneous hosts",
            },
            {
                "id": "topology_2_multi_server_independent_single_instances",
                "mode": "standalone",
                "roles": ["standalone"],
                "requires_heterogeneous_profile": False,
                "requires_cluster_listener": False,
                "optional_mesh_federation": True,
                "description": "Independent standalone single instances per server with optional Mesh",
            },
            {
                "id": "topology_3_docker_swarm",
                "mode": "server",
                "stack_file": "docker/docker-stack.yml",
                "required_roles": ["gateway", "worker"],
                "edge_memory_cap_mb": 512,
                "data_volume": "/data",
                "zero_gpu_required": True,
                "description": "Multi-server Docker Swarm stack with placement/memory constraints and /data volume",
            },
        ],
    }


CLUSTER_FIXTURE_BUILDERS: dict[str, Any] = {
    "node_profiles.json": build_node_profiles,
    "task_needs.json": build_task_needs,
    "malformed_profiles.json": build_malformed_profiles,
    "colab_pool_policy.json": build_colab_pool_policy,
    "ssh_hosts_manifest.json": build_ssh_hosts_manifest,
    "topologies_expected.json": build_topologies_expected,
}


def ensure_cluster_fixtures(*, overwrite: bool = True) -> list[Path]:
    """Write deterministic cluster JSON fixtures into tests_e2e/fixtures/cluster/."""
    written: list[Path] = []
    CLUSTER_FIXTURES_DIR.mkdir(parents=True, exist_ok=True)
    for filename, builder in CLUSTER_FIXTURE_BUILDERS.items():
        path = CLUSTER_FIXTURES_DIR / filename
        if overwrite or not path.exists():
            path.write_bytes(_json_bytes(builder()))
            written.append(path)
    return written


def verify_cluster_fixtures() -> None:
    """Assert every cluster JSON fixture exists and matches generator output byte-for-byte."""
    for filename, builder in CLUSTER_FIXTURE_BUILDERS.items():
        path = CLUSTER_FIXTURES_DIR / filename
        if not path.is_file():
            raise AssertionError(f"Missing cluster fixture: {path}")
        actual = path.read_bytes()
        expected = _json_bytes(builder())
        if actual != expected:
            raise AssertionError(
                f"Cluster fixture byte mismatch for {path}: "
                f"len(actual)={len(actual)} != len(expected)={len(expected)}"
            )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Deterministic cluster E2E fixture generator/verifier")
    parser.add_argument("--write", action="store_true", help="Regenerate and overwrite committed JSON fixtures")
    parser.add_argument("--check", action="store_true", help="Verify committed JSON fixtures without writing")
    args = parser.parse_args(argv)

    if args.write:
        written = ensure_cluster_fixtures(overwrite=True)
        verify_cluster_fixtures()
        print(f"Generated and verified {len(written)} deterministic cluster fixtures.")
        return 0

    if not args.check:
        ensure_cluster_fixtures(overwrite=False)
    verify_cluster_fixtures()
    print(f"Verified {len(CLUSTER_FIXTURE_BUILDERS)} deterministic cluster fixtures.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
