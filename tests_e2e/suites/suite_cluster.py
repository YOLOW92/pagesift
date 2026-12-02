"""Milestone E5-M1 opaque-box E2E suite: SPEC-R3-01..04 (40 tests + self-test)."""

from __future__ import annotations

import ast
import concurrent.futures
import copy
import json
import os
import re
import shutil
import signal
import struct
import subprocess
import time
import tomllib
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from fixtures import fixture_bytes, fixture_path
from fixtures.cluster import (
    CLUSTER_FIXTURES_DIR,
    cluster_fixture_path,
    load_cluster_json,
    verify_cluster_fixtures,
)
from harness.api_client import HttpResponse, ServeProcess
from harness.assertions import (
    assert_api_ok,
    assert_cli_exit,
    assert_json_has,
    assert_no_gpu_used,
    register_self_test,
    register_test,
)
from harness.cluster_harness import (
    _BLAKE3_IV,
    _CHUNK_END,
    _CHUNK_START,
    _ROOT,
    ClusterNode,
    LocalCluster,
    _compress,
    _words_from_bytes,
    blake3_hex,
    compose_config_valid,
    docker_available,
    docker_swarm_active,
    listening_ports,
)
from harness.contracts import NodeCapabilities, TaskResourceNeed
from harness.env import REPO_ROOT, proc_status, r4_env, reserve_tcp_port, write_toml_config
from harness.mock_cdp import MockCdpServer
from harness.mock_origin import MockOriginServer


# ---------------------------------------------------------------------------
# Local Helpers (Opaque-Box Oracles & Clean Resource Probes)
# ---------------------------------------------------------------------------

def _read_host_cpuinfo() -> tuple[int, set[str]]:
    text = Path("/proc/cpuinfo").read_text(encoding="utf-8", errors="replace")
    processors = 0
    flags: set[str] = set()
    for line in text.splitlines():
        if line.startswith("processor\t:") or line.startswith("processor :"):
            processors += 1
        elif line.startswith("flags\t:") or line.startswith("flags :"):
            for tok in line.split(":", 1)[1].strip().split():
                flags.add(tok.upper())
    return processors, flags


def _read_host_meminfo_bytes() -> tuple[int, int]:
    text = Path("/proc/meminfo").read_text(encoding="utf-8", errors="replace")
    total_kib = 0
    avail_kib = 0
    for line in text.splitlines():
        if line.startswith("MemTotal:"):
            total_kib = int(line.split()[1])
        elif line.startswith("MemAvailable:"):
            avail_kib = int(line.split()[1])
    return total_kib * 1024, avail_kib * 1024


def _parse_prom_metric(metrics_text: str, metric_name: str) -> list[tuple[dict[str, str], float]]:
    out: list[tuple[dict[str, str], float]] = []
    label_re = re.compile(r'([A-Za-z_][A-Za-z0-9_]*)="([^"]*)"')
    for raw_line in metrics_text.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        if not line.startswith(metric_name):
            continue
        rest = line[len(metric_name) :]
        labels: dict[str, str] = {}
        if rest.startswith("{"):
            end_idx = rest.find("}")
            if end_idx == -1:
                continue
            for k, v in label_re.findall(rest[1:end_idx]):
                labels[k] = v
            val_str = rest[end_idx + 1 :].strip().split()[0]
        elif rest[:1].isspace():
            val_str = rest.strip().split()[0]
        else:
            continue
        try:
            out.append((labels, float(val_str)))
        except ValueError:
            continue
    return out


_NON_DEPLOY_SCRIPT_NAMES: frozenset[str] = frozenset(
    {
        "build.sh",
        "build_kernels.sh",
        "check-cc.sh",
        "check_file_length.sh",
        "check_glibc.sh",
        "check_links.sh",
        "check_literals.sh",
        "check_readme.py",
        "check_release.py",
        "check_wall_clock.py",
        "check_workflows.py",
        "ci.sh",
        "docker-smoke.sh",
        "firecrawl_sdk_compat.py",
        "fuzz.sh",
        "jobs.sh",
        "perf_counts.sh",
        "pgo_train.sh",
        "publish_crates.py",
        "release_notes.py",
        "release_visuals.py",
    }
)

_NON_DEPLOY_PREFIXES: tuple[str, ...] = (
    "check_",
    "check-",
    "release_",
    "bench",
    "fuzz",
    "pgo",
)

_DEPLOY_SCRIPT_KEYWORDS: tuple[str, ...] = (
    "cluster",
    "deploy",
    "swarm",
    "colab",
    "vps",
    "aiseek",
    "instabox",
    "topology",
    "adaptive",
    "standalone",
    "infra",
    "pool",
)

_SCRIPT_EXEC_EXTS: frozenset[str] = frozenset({".sh", ".py", ".bash", ""})
_ALLOWED_DEPLOY_EXTS: frozenset[str] = frozenset({".sh", ".py", ".bash", ".yml", ".yaml", ".toml", ".json", ".conf", ".env", ""})


def _strip_hash_comments(text: str) -> str:
    """Drop `# ...` comment lines so comments cannot fake-pass deployment checks."""
    out_lines: list[str] = []
    for raw in text.splitlines():
        s = raw.strip()
        if not s or s.startswith("#"):
            continue
        out_lines.append(raw)
    return "\n".join(out_lines)


def _logical_lines(text: str) -> list[str]:
    """Strip comment lines and join backslash-continued shell lines into logical commands."""
    active = _strip_hash_comments(text)
    merged: list[str] = []
    buf = ""
    for line in active.splitlines():
        stripped_r = line.rstrip()
        if stripped_r.endswith("\\"):
            buf += stripped_r[:-1] + " "
        else:
            joined = (buf + line).strip()
            if joined:
                merged.append(joined)
            buf = ""
    if buf.strip():
        merged.append(buf.strip())
    return merged


def _find_repo_deploy_files(
    *,
    include_dockerfile: bool = False,
    include_docker_smoke: bool = False,
) -> list[Path]:
    """Discover repo-committed deployment configs/scripts across docker/, deploy/, scripts/.

    Explicitly excludes CI, benchmark, fuzzing, and release-helper scripts so
    unrelated tokens (such as `-size -400k` in `scripts/fuzz.sh`) can never
    trigger false-positive matches.
    """
    candidates: list[Path] = []
    for sub in ("docker", "deploy", "scripts"):
        d = REPO_ROOT / sub
        if not d.is_dir():
            continue
        for p in sorted(d.rglob("*")):
            if not p.is_file():
                continue
            if "__pycache__" in p.parts or p.suffix in (".pyc", ".pyo"):
                continue
            if not include_dockerfile and p == REPO_ROOT / "docker" / "Dockerfile":
                continue
            if p.suffix not in _ALLOWED_DEPLOY_EXTS and p.name != "Dockerfile":
                continue
            if sub == "scripts":
                if p.name == "docker-smoke.sh":
                    if not include_docker_smoke:
                        continue
                else:
                    name_low = p.name.lower()
                    if p.name in _NON_DEPLOY_SCRIPT_NAMES or name_low.startswith(_NON_DEPLOY_PREFIXES):
                        continue
                    if not any(kw in name_low for kw in _DEPLOY_SCRIPT_KEYWORDS):
                        continue
            candidates.append(p)
    return candidates


def _read_deploy_file_map(
    *,
    include_dockerfile: bool = False,
    include_docker_smoke: bool = False,
) -> dict[Path, str]:
    out: dict[Path, str] = {}
    for p in _find_repo_deploy_files(
        include_dockerfile=include_dockerfile,
        include_docker_smoke=include_docker_smoke,
    ):
        try:
            out[p] = p.read_text(encoding="utf-8", errors="replace")
        except OSError:
            pass
    return out


def _find_colab_deploy_files() -> dict[Path, str]:
    """Return repo deployment script(s) dedicated to Google Colab pool management."""
    all_files = _read_deploy_file_map(include_dockerfile=False, include_docker_smoke=False)
    matched: dict[Path, str] = {}
    for p, txt in all_files.items():
        if p.suffix not in _SCRIPT_EXEC_EXTS:
            continue
        name_low = p.name.lower()
        active_low = _strip_hash_comments(txt).lower()
        if "colab" in name_low or (
            "colab" in active_low and ("--config" in active_low or "colab_cli" in active_low)
        ):
            matched[p] = txt
    return matched


def _discover_vps_deploy_files() -> dict[Path, str]:
    """Return repo deployment files/configs targeting VPS/AISEEK/Instabox hosts."""
    all_files = _read_deploy_file_map(include_dockerfile=False, include_docker_smoke=False)
    vps_keywords = ("vps", "aiseek", "instabox", "deploy", "cluster", "infra", "topology")
    matched: dict[Path, str] = {}
    for p, txt in all_files.items():
        rel_top = p.relative_to(REPO_ROOT).parts[0]
        if rel_top in ("deploy", "docker") or any(kw in p.name.lower() for kw in vps_keywords):
            matched[p] = txt
    return matched


def _discover_topology_files(kind: str) -> dict[Path, str]:
    """Return repo deployment files for topology `adaptive` (T1) or `standalone` (T2)."""
    all_files = _read_deploy_file_map(include_dockerfile=False, include_docker_smoke=False)
    if kind == "adaptive":
        keys = ("adaptive", "cluster", "topology", "deploy", "server")
    elif kind == "standalone":
        keys = ("standalone", "single", "topology", "deploy")
    else:
        raise ValueError(f"Unsupported topology kind: {kind!r}")
    return {p: txt for p, txt in all_files.items() if any(k in p.name.lower() for k in keys)}


def _validate_script_syntax(path: Path) -> None:
    """Syntax-check shell (.sh/.bash) or Python (.py) deployment scripts without execution."""
    if path.suffix in (".sh", ".bash"):
        res = subprocess.run(
            ["bash", "-n", str(path)],
            capture_output=True,
            text=True,
            timeout=10.0,
            env=r4_env(),
        )
        assert res.returncode == 0, f"Shell syntax error in {path.relative_to(REPO_ROOT)}: {res.stderr}"
    elif path.suffix == ".py":
        ast.parse(path.read_text(encoding="utf-8"), filename=str(path))


def _make_mock_colab_shim(
    root: Path,
    *,
    mode: str = "normal",
    initial_active: list[dict[str, Any]] | None = None,
) -> tuple[dict[str, str], Path, Path, Path, Path, Path]:
    """Build an isolated PATH shim for `colab` plus fail-safe `ssh`/`scp`/`rsync` network traps."""
    shim_bin = root / "shim_bin"
    fake_home = root / "fake_home"
    pool_dir = root / "colab-pool"
    shim_bin.mkdir(parents=True, exist_ok=True)
    fake_home.mkdir(parents=True, exist_ok=True)
    pool_dir.mkdir(parents=True, exist_ok=True)

    log_path = root / "mock_colab_calls.jsonl"
    state_path = root / "mock_colab_state.json"
    net_trap_path = root / "mock_network_trap.jsonl"
    log_path.write_text("", encoding="utf-8")
    net_trap_path.write_text("", encoding="utf-8")
    state_path.write_text(
        json.dumps(
            {
                "active": list(initial_active or []),
                "config_sessions": {},
                "used_shared_default": False,
                "config_collision": False,
            }
        ),
        encoding="utf-8",
    )

    colab_shim = shim_bin / "colab"
    colab_shim.write_text(
        '''#!/usr/bin/env python3
import fcntl
import json
import os
import sys
import time
from pathlib import Path

log_path = Path(os.environ["MOCK_COLAB_LOG"])
state_path = Path(os.environ["MOCK_COLAB_STATE"])
lock_path = Path(str(state_path) + ".lock")
mode = os.environ.get("MOCK_COLAB_MODE", "normal")

argv = sys.argv[1:]
cfg = None
session = None
gpu = None
auth = None
high_mem = False
subcmd = None

i = 0
while i < len(argv):
    tok = argv[i]
    if tok == "--config" and i + 1 < len(argv):
        cfg = argv[i + 1]
        i += 2
    elif tok.startswith("--config="):
        cfg = tok.split("=", 1)[1]
        i += 1
    elif tok in ("-s", "--session") and i + 1 < len(argv):
        session = argv[i + 1]
        i += 2
    elif tok.startswith("--session="):
        session = tok.split("=", 1)[1]
        i += 1
    elif tok == "--gpu" and i + 1 < len(argv):
        gpu = argv[i + 1]
        i += 2
    elif tok.startswith("--gpu="):
        gpu = tok.split("=", 1)[1]
        i += 1
    elif tok == "--auth" and i + 1 < len(argv):
        auth = argv[i + 1]
        i += 2
    elif tok.startswith("--auth="):
        auth = tok.split("=", 1)[1]
        i += 1
    elif tok in ("--high-mem", "--highmem"):
        high_mem = True
        i += 1
    elif tok in ("new", "stop", "sessions", "usage", "exec", "ssh", "rm"):
        subcmd = tok
        i += 1
    else:
        i += 1

entry = {
    "argv": argv,
    "subcmd": subcmd,
    "config": cfg,
    "session": session,
    "gpu": gpu,
    "auth": auth,
    "high_mem": high_mem,
    "env": {
        "COLAB_CLI_ASSIGN_RETRIES": os.environ.get("COLAB_CLI_ASSIGN_RETRIES"),
        "COLAB_CLI_RETRY_BACKOFF": os.environ.get("COLAB_CLI_RETRY_BACKOFF"),
        "CUDA_VISIBLE_DEVICES": os.environ.get("CUDA_VISIBLE_DEVICES"),
        "PAGESIFT_GPU": os.environ.get("PAGESIFT_GPU"),
    },
}

with lock_path.open("a+", encoding="utf-8") as lf:
    fcntl.flock(lf, fcntl.LOCK_EX)
    with log_path.open("a", encoding="utf-8") as logf:
        logf.write(json.dumps(entry) + "\\n")
    state = json.loads(state_path.read_text(encoding="utf-8"))

    if subcmd == "new":
        if not cfg:
            state["used_shared_default"] = True
            default_cfg = Path(os.environ["HOME"]) / ".config" / "colab-cli" / "sessions.json"
            default_cfg.parent.mkdir(parents=True, exist_ok=True)
            default_cfg.write_text(json.dumps({"session": session}), encoding="utf-8")
        else:
            prev_s = state["config_sessions"].get(cfg)
            if prev_s is not None and session is not None and prev_s != session:
                state["config_collision"] = True
            elif session is not None:
                state["config_sessions"][cfg] = session

        if mode == "fast_503":
            time.sleep(0.02)
            state_path.write_text(json.dumps(state), encoding="utf-8")
            print("HTTP 503 Service Unavailable", file=sys.stderr)
            sys.exit(1)
        if mode == "force_412_t4" and (gpu or "").upper() == "T4":
            state_path.write_text(json.dumps(state), encoding="utf-8")
            print("HTTP 412 Precondition Failed: T4 limit reached", file=sys.stderr)
            sys.exit(1)
        if mode == "force_412_both_gpu" and (gpu or "").upper() in ("T4", "L4"):
            state_path.write_text(json.dumps(state), encoding="utf-8")
            print("HTTP 412 Precondition Failed: GPU limit reached", file=sys.stderr)
            sys.exit(1)
        if (gpu or "").upper() in ("T4", "L4"):
            cnt = sum(1 for a in state["active"] if (a.get("gpu") or "").upper() == gpu.upper())
            if cnt >= 2:
                state_path.write_text(json.dumps(state), encoding="utf-8")
                print(f"HTTP 412 Precondition Failed: {gpu} >= 2", file=sys.stderr)
                sys.exit(1)

        rec = {"session": session or "anon", "gpu": gpu, "high_mem": high_mem, "config": cfg, "auth": auth}
        state["active"].append(rec)
        if cfg:
            cfg_p = Path(cfg)
            cfg_p.parent.mkdir(parents=True, exist_ok=True)
            tmp_p = cfg_p.with_name(f".{cfg_p.name}.{os.getpid()}.tmp")
            tmp_p.write_text(json.dumps(rec), encoding="utf-8")
            tmp_p.replace(cfg_p)
        state_path.write_text(json.dumps(state), encoding="utf-8")
        print(f"Created session {rec['session']}")
        sys.exit(0)

    if subcmd == "sessions":
        print(f"Active assignments: {len(state['active'])}")
        for a in state["active"]:
            print(f"{a.get('session')} gpu={a.get('gpu') or 'cpu'}")
        sys.exit(0)

    if subcmd == "usage":
        print("Usage rate: 0.00/hr")
        sys.exit(0)

    if subcmd in ("stop", "rm"):
        if session:
            state["active"] = [a for a in state["active"] if a.get("session") != session]
        elif cfg:
            state["active"] = [a for a in state["active"] if a.get("config") != cfg]
        state_path.write_text(json.dumps(state), encoding="utf-8")
        sys.exit(0)

sys.exit(0)
''',
        encoding="utf-8",
    )
    os.chmod(colab_shim, 0o755)

    for net_tool in ("ssh", "scp", "rsync"):
        trap = shim_bin / net_tool
        trap.write_text(
            f'''#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
with Path(os.environ["MOCK_NET_TRAP_LOG"]).open("a", encoding="utf-8") as f:
    f.write(json.dumps({{"tool": {net_tool!r}, "argv": sys.argv[1:]}}) + "\\n")
print("Offline sandbox blocked {net_tool} network invocation", file=sys.stderr)
sys.exit(125)
''',
            encoding="utf-8",
        )
        os.chmod(trap, 0o755)

    env = r4_env(
        extra={
            "PATH": f"{shim_bin}:{os.environ.get('PATH', '')}",
            "HOME": str(fake_home),
            "POOL_DIR": str(pool_dir),
            "COLAB_POOL_DIR": str(pool_dir),
            "MOCK_COLAB_LOG": str(log_path),
            "MOCK_COLAB_STATE": str(state_path),
            "MOCK_COLAB_MODE": mode,
            "MOCK_NET_TRAP_LOG": str(net_trap_path),
        }
    )
    return env, fake_home, pool_dir, log_path, state_path, net_trap_path


def _colab_script_dry_flag(path: Path, env: dict[str, str]) -> str | None:
    """Return '--mock' or '--dry-run' if supported in the script's `--help` output."""
    cmd = ["python3", str(path), "--help"] if path.suffix == ".py" else ["bash", str(path), "--help"]
    try:
        res = subprocess.run(cmd, capture_output=True, text=True, timeout=5.0, env=env)
    except (OSError, subprocess.TimeoutExpired):
        return None
    help_text = res.stdout + "\n" + res.stderr
    if "--mock" in help_text:
        return "--mock"
    if "--dry-run" in help_text:
        return "--dry-run"
    return None


def _invoke_colab_script_sandboxed(
    path: Path,
    flag: str,
    env: dict[str, str],
    *,
    timeout: float = 15.0,
) -> subprocess.CompletedProcess[str]:
    """Run a repo Colab pool script with `--mock`/`--dry-run` under sandboxed shim env."""
    txt = path.read_text(encoding="utf-8", errors="replace")
    subcmds = [s for s in ("start", "up", "launch", "apply") if re.search(rf"\b{s}\b", txt)]
    base = ["python3", str(path)] if path.suffix == ".py" else ["bash", str(path)]
    if subcmds:
        # Check whether `--help` advertises the subcommand before passing it.
        help_res = subprocess.run([*base, "--help"], capture_output=True, text=True, timeout=5.0, env=env)
        help_low = (help_res.stdout + "\n" + help_res.stderr).lower()
        chosen = next((s for s in subcmds if re.search(rf"\b{s}\b", help_low)), None)
        if chosen:
            return subprocess.run([*base, chosen, flag], capture_output=True, text=True, timeout=timeout, env=env)
    return subprocess.run([*base, flag], capture_output=True, text=True, timeout=timeout, env=env)


_SHELL_PREFIX_WORDS: frozenset[str] = frozenset(
    {"if", "elif", "then", "else", "do", "while", "until", "!", "time", "{"}
)
_ENV_ASSIGN_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")
_REDIR_TOKEN_RE = re.compile(r"^[0-9]*[<>]")
_COLAB_ALL_SUBCMDS: frozenset[str] = frozenset({"new", "sessions", "usage", "stop", "exec", "ssh", "rm"})
_COLAB_OTHER_VALUE_FLAGS: frozenset[str] = frozenset({"--auth", "--gpu", "-c", "-n", "--timeout", "--account"})
_PY_EXEC_FUNCS: frozenset[str] = frozenset(
    {
        "run",
        "Popen",
        "call",
        "check_call",
        "check_output",
        "getoutput",
        "getstatusoutput",
        "system",
        "popen",
        "execvp",
        "execlp",
        "execv",
        "spawnvp",
        "create_subprocess_exec",
        "create_subprocess_shell",
    }
)


def _rel_display(path: Path) -> str:
    try:
        return str(path.relative_to(REPO_ROOT))
    except ValueError:
        return str(path)


def _split_shell_commands(src: str, idx: int = 0, stop_char: str | None = None) -> tuple[list[list[str]], int]:
    """Parse shell source into command token lists, recursing into $(), (), and backticks."""
    commands: list[list[str]] = []
    cur_cmd: list[str] = []
    cur_tok: list[str] = []
    n = len(src)

    def flush_tok() -> None:
        if cur_tok:
            cur_cmd.append("".join(cur_tok))
            cur_tok.clear()

    def flush_cmd() -> None:
        flush_tok()
        if cur_cmd:
            commands.append(list(cur_cmd))
            cur_cmd.clear()

    while idx < n:
        ch = src[idx]
        if stop_char is not None and ch == stop_char:
            flush_cmd()
            return commands, idx + 1

        if ch == "\\":
            if idx + 1 < n and src[idx + 1] == "\n":
                idx += 2
                continue
            if idx + 1 < n:
                cur_tok.append(src[idx : idx + 2])
                idx += 2
                continue
            idx += 1
            continue

        if ch == "#":
            if not cur_tok:
                while idx < n and src[idx] != "\n":
                    idx += 1
                flush_cmd()
                continue
            cur_tok.append(ch)
            idx += 1
            continue

        if ch == "'":
            start = idx
            idx += 1
            while idx < n and src[idx] != "'":
                idx += 1
            if idx < n:
                idx += 1
            cur_tok.append(src[start:idx])
            continue

        if ch == '"':
            start = idx
            idx += 1
            while idx < n:
                qch = src[idx]
                if qch == "\\":
                    idx += 2 if idx + 1 < n else 1
                elif qch == "$" and idx + 1 < n and src[idx + 1] == "(":
                    inner_cmds, next_idx = _split_shell_commands(src, idx + 2, stop_char=")")
                    commands.extend(inner_cmds)
                    idx = next_idx
                elif qch == "`":
                    inner_cmds, next_idx = _split_shell_commands(src, idx + 1, stop_char="`")
                    commands.extend(inner_cmds)
                    idx = next_idx
                elif qch == '"':
                    idx += 1
                    break
                else:
                    idx += 1
            cur_tok.append(src[start:idx])
            continue

        if ch == "$" and idx + 1 < n and src[idx + 1] == "(":
            start = idx
            inner_cmds, next_idx = _split_shell_commands(src, idx + 2, stop_char=")")
            commands.extend(inner_cmds)
            cur_tok.append(src[start:next_idx])
            idx = next_idx
            continue

        if ch == "(":
            if not cur_tok or cur_tok[-1].endswith("="):
                inner_cmds, next_idx = _split_shell_commands(src, idx + 1, stop_char=")")
                commands.extend(inner_cmds)
                cur_tok.append(src[idx:next_idx])
                idx = next_idx
                continue
            flush_cmd()
            inner_cmds, next_idx = _split_shell_commands(src, idx + 1, stop_char=")")
            commands.extend(inner_cmds)
            idx = next_idx
            continue

        if ch == "`":
            start = idx
            inner_cmds, next_idx = _split_shell_commands(src, idx + 1, stop_char="`")
            commands.extend(inner_cmds)
            cur_tok.append(src[start:next_idx])
            idx = next_idx
            continue

        if ch in (";", "\n"):
            flush_cmd()
            idx += 1
            continue

        if ch in ("&", "|"):
            if idx + 1 < n and src[idx + 1] == ch:
                flush_cmd()
                idx += 2
                continue
            if ch == "|" and idx + 1 < n and src[idx + 1] == "&":
                flush_cmd()
                idx += 2
                continue
            # Keep `2>&1` or `>&2` intact when part of a redirection token.
            if ch == "&" and cur_tok and ">" in "".join(cur_tok):
                cur_tok.append(ch)
                idx += 1
                continue
            flush_cmd()
            idx += 1
            continue

        if ch in ("<", ">"):
            tok_so_far = "".join(cur_tok)
            if tok_so_far and not tok_so_far.isdigit():
                flush_tok()
            cur_tok.append(ch)
            idx += 1
            continue

        if ch.isspace():
            flush_tok()
            idx += 1
            continue

        cur_tok.append(ch)
        idx += 1

    flush_cmd()
    return commands, idx


def _strip_shell_prefixes(tokens: list[str]) -> list[str] | None:
    """Strip shell control keywords, env assignments, and wrappers; skip metadata checks."""
    toks = list(tokens)
    while toks:
        t0 = toks[0]
        if t0 in _SHELL_PREFIX_WORDS:
            toks = toks[1:]
            continue
        if _ENV_ASSIGN_RE.match(t0):
            toks = toks[1:]
            continue
        if t0 in ("command", "exec", "nohup", "builtin"):
            if t0 == "command" and any(flag in ("-v", "-V") for flag in toks[1:3]):
                return None
            toks = toks[1:]
            continue
        if t0 == "env":
            j = 1
            while j < len(toks):
                if toks[j] in ("-i", "--ignore-environment", "-0", "--null"):
                    j += 1
                elif toks[j] in ("-u", "--unset", "-C", "--chdir") and j + 1 < len(toks):
                    j += 2
                elif toks[j].startswith("-") or _ENV_ASSIGN_RE.match(toks[j]):
                    j += 1
                else:
                    break
            toks = toks[j:]
            continue
        if t0 == "timeout":
            j = 1
            while j < len(toks):
                tj = _shell_unquote_value(toks[j])
                if tj == "--":
                    j += 1
                    break
                if tj in ("-k", "--kill-after", "-s", "--signal"):
                    j += 2 if j + 1 < len(toks) else 1
                    continue
                if tj.startswith(("--kill-after=", "--signal=", "-k", "-s")) and len(tj) > 2:
                    j += 1
                    continue
                if tj in ("-v", "--verbose", "--preserve-status", "--foreground"):
                    j += 1
                    continue
                if tj.startswith("-"):
                    j += 1
                    continue
                break
            # Skip the DURATION positional argument before the wrapped command.
            if j < len(toks):
                j += 1
            toks = toks[j:]
            continue
        break
    if not toks:
        return None
    cmd_name = Path(toks[0].strip("\"'")).name
    if cmd_name != "colab":
        return None
    return toks


def _extract_shell_colab_invocations(text: str) -> list[list[str]]:
    """Extract all real `colab` command token lists from a shell script."""
    joined = "\n".join(_logical_lines(text))
    raw_cmds, _ = _split_shell_commands(joined)
    out: list[list[str]] = []
    for cmd in raw_cmds:
        stripped = _strip_shell_prefixes(cmd)
        if stripped is not None:
            out.append(stripped)
    return out


def _shell_unquote_value(tok: str) -> str:
    """Strip shell quote delimiters from a token while preserving literal text."""
    out: list[str] = []
    in_sq = False
    in_dq = False
    i = 0
    n = len(tok)
    while i < n:
        ch = tok[i]
        if not in_dq and ch == "'":
            in_sq = not in_sq
            i += 1
            continue
        if not in_sq and ch == '"':
            in_dq = not in_dq
            i += 1
            continue
        if not in_sq and ch == "\\" and i + 1 < n:
            out.append(tok[i + 1])
            i += 2
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def _shell_token_has_dynamic_expansion(
    tok: str, *, start_in_sq: bool = False, start_in_dq: bool = False
) -> bool:
    """Return True iff `tok` has an unescaped `$` or backtick outside `'...'` single quotes."""
    in_sq = start_in_sq
    in_dq = start_in_dq
    i = 0
    n = len(tok)
    while i < n:
        ch = tok[i]
        if in_sq:
            if ch == "'":
                in_sq = False
            i += 1
            continue
        if not in_dq and ch == "'":
            in_sq = True
            i += 1
            continue
        if ch == '"':
            in_dq = not in_dq
            i += 1
            continue
        if ch == "\\":
            i += 2 if i + 1 < n else 1
            continue
        if ch in ("$", "`"):
            return True
        i += 1
    return False


def _shell_eq_rhs_is_dynamic(raw_tok: str) -> bool:
    """For `--flag=VALUE` raw shell token, check whether VALUE contains expanded `$` or backtick."""
    in_sq = False
    in_dq = False
    i = 0
    n = len(raw_tok)
    while i < n:
        ch = raw_tok[i]
        if in_sq:
            if ch == "'":
                in_sq = False
            i += 1
            continue
        if not in_dq and ch == "'":
            in_sq = True
            i += 1
            continue
        if ch == '"':
            in_dq = not in_dq
            i += 1
            continue
        if ch == "\\":
            i += 2 if i + 1 < n else 1
            continue
        if ch == "=":
            return _shell_token_has_dynamic_expansion(
                raw_tok[i + 1 :], start_in_sq=in_sq, start_in_dq=in_dq
            )
        i += 1
    return False


def _validate_shell_colab_tokens(tokens: list[str], path: Path) -> bool:
    """Validate one extracted shell `colab` invocation. Returns True if valid `colab ... new`."""
    args = [t for t in tokens[1:] if not _REDIR_TOKEN_RE.match(t)]
    unquoted_args = [_shell_unquote_value(t) for t in args]
    if any(u in ("--help", "-h", "--version") for u in unquoted_args):
        return False

    cfg_vals: list[tuple[str, bool]] = []
    sess_vals: list[str] = []
    subcmds: list[str] = []
    i = 0
    while i < len(args):
        raw = args[i]
        val = _shell_unquote_value(raw)
        if val == "--config":
            if i + 1 < len(args):
                raw_next = args[i + 1]
                nval = _shell_unquote_value(raw_next)
                if nval and not nval.startswith("-"):
                    cfg_vals.append((nval, _shell_token_has_dynamic_expansion(raw_next)))
                    i += 2
                    continue
            i += 1
            continue
        if val.startswith("--config="):
            v_unq = val.split("=", 1)[1]
            if v_unq:
                cfg_vals.append((v_unq, _shell_eq_rhs_is_dynamic(raw)))
            i += 1
            continue
        if val in ("-s", "--session"):
            if i + 1 < len(args):
                nval = _shell_unquote_value(args[i + 1])
                if nval and not nval.startswith("-"):
                    sess_vals.append(nval)
                    i += 2
                    continue
            i += 1
            continue
        if val.startswith("--session=") or val.startswith("-s="):
            v_unq = val.split("=", 1)[1]
            if v_unq:
                sess_vals.append(v_unq)
            i += 1
            continue
        if val in _COLAB_OTHER_VALUE_FLAGS:
            i += 2
            continue
        if not val.startswith("-") and val.lower() in _COLAB_ALL_SUBCMDS:
            subcmds.append(val.lower())
        i += 1

    cmd_disp = " ".join(tokens)
    for cfg_val, _ in cfg_vals:
        cfg_low = cfg_val.lower()
        assert "sessions.json" not in cfg_low and ".config/colab-cli/" not in cfg_low, (
            f"{_rel_display(path)} must never pass shared sessions.json via '--config': {cmd_disp}"
        )

    if any(sub in _COLAB_ALL_SUBCMDS for sub in subcmds):
        assert cfg_vals, (
            f"Colab command in {_rel_display(path)} missing explicit '--config': {cmd_disp}"
        )

    if "new" in subcmds:
        assert cfg_vals and sess_vals, (
            f"'colab new' in {_rel_display(path)} must pass both '--config' and '-s': {cmd_disp}"
        )
        assert all(is_dyn for _, is_dyn in cfg_vals), (
            f"'colab new' '--config' in {_rel_display(path)} must interpolate a per-node path, not static: {cmd_disp}"
        )
        return True
    return False


def _py_expr_contains_forbidden(node: ast.AST) -> bool:
    for sub in ast.walk(node):
        if isinstance(sub, ast.Constant) and isinstance(sub.value, str):
            low = sub.value.lower()
            if "sessions.json" in low or ".config/colab-cli/" in low:
                return True
    return False


def _py_expr_is_dynamic(node: ast.expr, const_vars: Mapping[str, str] | None = None) -> tuple[bool, str | None]:
    """Return (is_dynamic, static_str_if_constant) for a Python AST expression."""
    if isinstance(node, ast.Constant):
        return False, str(node.value)
    if isinstance(node, ast.Name):
        if const_vars and node.id in const_vars:
            return False, const_vars[node.id]
        return True, None
    if isinstance(node, ast.JoinedStr):
        parts: list[str] = []
        for val in node.values:
            if isinstance(val, ast.Constant):
                parts.append(str(val.value))
            elif isinstance(val, ast.FormattedValue):
                sub_dyn, sub_const = _py_expr_is_dynamic(val.value, const_vars)
                if sub_dyn or sub_const is None:
                    return True, None
                parts.append(sub_const)
            else:
                return True, None
        return False, "".join(parts)
    if isinstance(node, ast.BinOp) and isinstance(node.op, (ast.Add, ast.Div, ast.Mod)):
        l_dyn, l_val = _py_expr_is_dynamic(node.left, const_vars)
        r_dyn, r_val = _py_expr_is_dynamic(node.right, const_vars)
        if not l_dyn and not r_dyn and l_val is not None and r_val is not None:
            if isinstance(node.op, ast.Add):
                return False, l_val + r_val
            if isinstance(node.op, ast.Div):
                return False, f"{l_val}/{r_val}"
        return True, None
    if isinstance(node, ast.Call):
        func_name = ""
        if isinstance(node.func, ast.Name):
            func_name = node.func.id
        elif isinstance(node.func, ast.Attribute):
            func_name = node.func.attr
        if func_name in ("str", "Path", "PurePath", "PurePosixPath", "fspath") and len(node.args) == 1 and not node.keywords:
            return _py_expr_is_dynamic(node.args[0], const_vars)
        return True, None
    return True, None


def _py_expr_to_shell_str(
    node: ast.expr,
    const_vars: Mapping[str, str] | None = None,
    str_env: Mapping[str, ast.expr] | None = None,
    _seen: frozenset[str] = frozenset(),
) -> str | None:
    """Convert a constant, f-string, or string-concat Python expression into a shell command string."""
    if isinstance(node, ast.Name):
        if const_vars and node.id in const_vars:
            return const_vars[node.id]
        if str_env and node.id in str_env and node.id not in _seen:
            return _py_expr_to_shell_str(str_env[node.id], const_vars, str_env, _seen | {node.id})
        return None
    is_dyn, static_val = _py_expr_is_dynamic(node, const_vars)
    if not is_dyn and static_val is not None:
        return static_val
    if isinstance(node, ast.JoinedStr):
        parts: list[str] = []
        for val in node.values:
            if isinstance(val, ast.Constant):
                parts.append(str(val.value))
            elif isinstance(val, ast.FormattedValue):
                sub_str = _py_expr_to_shell_str(val.value, const_vars, str_env, _seen)
                parts.append(sub_str if sub_str is not None else "${_PY_EXPR_}")
        return "".join(parts)
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Add):
        l_str = _py_expr_to_shell_str(node.left, const_vars, str_env, _seen)
        r_str = _py_expr_to_shell_str(node.right, const_vars, str_env, _seen)
        if l_str is not None or r_str is not None:
            return (l_str if l_str is not None else "${_PY_EXPR_}") + (r_str if r_str is not None else "${_PY_EXPR_}")
    return None


def _flatten_py_list_expr(
    expr: ast.expr,
    list_env: Mapping[str, list[ast.expr]] | None = None,
) -> tuple[list[ast.expr], set[int]] | None:
    """Flatten literal list/tuple, tracked list var, or `+` concatenation of lists."""
    if isinstance(expr, (ast.List, ast.Tuple)):
        return list(expr.elts), {id(expr)}
    if isinstance(expr, ast.Name) and list_env and expr.id in list_env:
        return list(list_env[expr.id]), set()
    if isinstance(expr, ast.BinOp) and isinstance(expr.op, ast.Add):
        left = _flatten_py_list_expr(expr.left, list_env)
        right = _flatten_py_list_expr(expr.right, list_env)
        if left is not None and right is not None:
            return left[0] + right[0], left[1] | right[1]
        if left is not None and isinstance(expr.left, (ast.List, ast.Tuple, ast.Name, ast.BinOp)):
            return left[0] + [expr.right], left[1]
    return None


def _validate_py_colab_elts(
    elts: list[ast.expr],
    path: Path,
    const_vars: Mapping[str, str],
) -> bool:
    """Validate a Python command list/tuple starting with `colab`. Returns True if valid `colab ... new`."""
    if not elts:
        return False
    first_dyn, first_val = _py_expr_is_dynamic(elts[0], const_vars)
    if first_dyn or first_val is None or Path(first_val).name != "colab":
        return False

    args = elts[1:]
    for a in args:
        if _py_expr_contains_forbidden(a):
            raise AssertionError(
                f"{_rel_display(path)} must never reference shared sessions.json in colab invocation"
            )
        d, v = _py_expr_is_dynamic(a, const_vars)
        if not d and v in ("--help", "-h", "--version"):
            return False

    cfg_specs: list[tuple[bool, str | None]] = []
    sess_specs: list[tuple[bool, str | None]] = []
    subcmds: list[str] = []
    i = 0
    while i < len(args):
        cur = args[i]
        is_dyn, static_v = _py_expr_is_dynamic(cur, const_vars)
        if not is_dyn and static_v is not None:
            if static_v == "--config":
                if i + 1 < len(args):
                    ndyn, nval = _py_expr_is_dynamic(args[i + 1], const_vars)
                    if ndyn or (nval and not nval.startswith("-")):
                        cfg_specs.append((ndyn, nval))
                        i += 2
                        continue
                i += 1
                continue
            if static_v.startswith("--config="):
                v = static_v.split("=", 1)[1]
                if v:
                    cfg_specs.append((False, v))
                i += 1
                continue
            if static_v in ("-s", "--session"):
                if i + 1 < len(args):
                    ndyn, nval = _py_expr_is_dynamic(args[i + 1], const_vars)
                    if ndyn or (nval and not nval.startswith("-")):
                        sess_specs.append((ndyn, nval))
                        i += 2
                        continue
                i += 1
                continue
            if static_v.startswith("--session=") or static_v.startswith("-s="):
                v = static_v.split("=", 1)[1]
                if v:
                    sess_specs.append((False, v))
                i += 1
                continue
            if static_v in _COLAB_OTHER_VALUE_FLAGS:
                i += 2
                continue
            if not static_v.startswith("-") and static_v.lower() in _COLAB_ALL_SUBCMDS:
                subcmds.append(static_v.lower())
        elif isinstance(cur, ast.JoinedStr) and cur.values and isinstance(cur.values[0], ast.Constant):
            head = str(cur.values[0].value)
            if head.startswith("--config="):
                tail_dyn = any(
                    isinstance(v, ast.FormattedValue) and _py_expr_is_dynamic(v.value, const_vars)[0]
                    for v in cur.values
                )
                cfg_specs.append((tail_dyn, None if tail_dyn else _py_expr_to_shell_str(cur, const_vars)))
            elif head.startswith("--session=") or head.startswith("-s="):
                sess_specs.append((True, None))
        i += 1

    for _, cval in cfg_specs:
        if cval is not None:
            low = cval.lower()
            assert "sessions.json" not in low and ".config/colab-cli/" not in low, (
                f"{_rel_display(path)} must never pass shared sessions.json via '--config'"
            )

    if any(sub in _COLAB_ALL_SUBCMDS for sub in subcmds):
        assert cfg_specs, (
            f"Python colab invocation in {_rel_display(path)} missing explicit '--config'"
        )

    if "new" in subcmds:
        assert cfg_specs and sess_specs, (
            f"Python 'colab new' in {_rel_display(path)} must pass both '--config' and '-s'"
        )
        assert all(is_dyn for is_dyn, _ in cfg_specs), (
            f"Python 'colab new' '--config' in {_rel_display(path)} must use a dynamic per-node expression, not a constant path"
        )
        return True
    return False


def _check_py_colab_invocations(path: Path, txt: str) -> bool:
    """Inspect Python AST calls and command lists for compliant `colab` invocations."""
    tree = ast.parse(txt, filename=str(path))
    for node in ast.walk(tree):
        if isinstance(node, ast.Constant) and isinstance(node.value, str):
            low = node.value.lower()
            assert ".config/colab-cli/sessions.json" not in low and "colab-cli/sessions.json" not in low, (
                f"{_rel_display(path)} must never reference shared sessions.json"
            )
        elif isinstance(node, ast.JoinedStr):
            joined_const = "".join(str(v.value) for v in node.values if isinstance(v, ast.Constant)).lower()
            assert ".config/colab-cli/sessions.json" not in joined_const and "colab-cli/sessions.json" not in joined_const, (
                f"{_rel_display(path)} must never reference shared sessions.json"
            )

    # Track simple non-reassigned string constants and colab command list builders per scope.
    const_counts: dict[str, int] = {}
    const_vals: dict[str, str] = {}
    for node in ast.walk(tree):
        if isinstance(node, ast.Assign) and len(node.targets) == 1 and isinstance(node.targets[0], ast.Name):
            name = node.targets[0].id
            const_counts[name] = const_counts.get(name, 0) + 1
            if isinstance(node.value, ast.Constant) and isinstance(node.value.value, str):
                const_vals[name] = node.value.value
    const_vars = {k: v for k, v in const_vals.items() if const_counts.get(k) == 1}

    all_list_bindings: list[list[ast.expr]] = []
    tracked_list_ids: set[int] = set()
    called_list_ids: set[int] = set()
    concat_consumed_ids: set[int] = set()
    found_paired_new = False

    def _is_colab_elts(elts: list[ast.expr]) -> bool:
        if not elts:
            return False
        fd, fv = _py_expr_is_dynamic(elts[0], const_vars)
        return (not fd) and fv is not None and Path(fv).name == "colab"

    def _mark_concat_sources(expr: ast.expr, list_env: Mapping[str, list[list[ast.expr]]]) -> None:
        if isinstance(expr, ast.BinOp) and isinstance(expr.op, ast.Add):
            for side in (expr.left, expr.right):
                if isinstance(side, ast.Name) and side.id in list_env:
                    for b in list_env[side.id]:
                        concat_consumed_ids.add(id(b))
                else:
                    _mark_concat_sources(side, list_env)

    def _latest_list_map(any_list_env: Mapping[str, list[list[ast.expr]]]) -> dict[str, list[ast.expr]]:
        return {k: v[-1] for k, v in any_list_env.items() if v}

    def _inspect_calls_in_expr(
        expr: ast.AST,
        list_env: dict[str, list[list[ast.expr]]],
        any_list_env: dict[str, list[list[ast.expr]]],
        str_env: dict[str, list[ast.expr]],
    ) -> None:
        nonlocal found_paired_new
        flat_any = _latest_list_map(any_list_env)
        flat_str = {k: v[-1] for k, v in str_env.items() if v}
        for sub in ast.walk(expr):
            if not isinstance(sub, ast.Call):
                continue
            func_name = ""
            if isinstance(sub.func, ast.Name):
                func_name = sub.func.id
            elif isinstance(sub.func, ast.Attribute):
                func_name = sub.func.attr

            cand: ast.expr | None = sub.args[0] if sub.args else None
            if cand is None:
                for kw in sub.keywords:
                    if kw.arg == "args":
                        cand = kw.value
                        break
            if cand is None:
                continue

            if isinstance(cand, ast.Name) and cand.id in list_env:
                for elts in list_env[cand.id]:
                    called_list_ids.add(id(elts))
                    if _validate_py_colab_elts(elts, path, const_vars):
                        found_paired_new = True
                continue

            flat = _flatten_py_list_expr(cand, flat_any)
            if flat is not None:
                elts, inner_ids = flat
                tracked_list_ids.update(inner_ids)
                if _is_colab_elts(elts):
                    if isinstance(cand, ast.BinOp):
                        _mark_concat_sources(cand, list_env)
                    if _validate_py_colab_elts(elts, path, const_vars):
                        found_paired_new = True
                continue

            if func_name in _PY_EXEC_FUNCS:
                cands_to_check: list[ast.expr] = []
                if isinstance(cand, ast.Name) and cand.id in str_env:
                    cands_to_check.extend(str_env[cand.id])
                elif isinstance(cand, (ast.Constant, ast.JoinedStr, ast.BinOp)):
                    cands_to_check.append(cand)
                for c_expr in cands_to_check:
                    shell_str = _py_expr_to_shell_str(c_expr, const_vars, flat_str)
                    if shell_str:
                        for cmd_toks in _extract_shell_colab_invocations(shell_str):
                            if _validate_shell_colab_tokens(cmd_toks, path):
                                found_paired_new = True

    def _is_str_expr(expr: ast.expr, str_env: Mapping[str, list[ast.expr]]) -> bool:
        if isinstance(expr, ast.Constant) and isinstance(expr.value, str):
            return True
        if isinstance(expr, ast.JoinedStr):
            return True
        if isinstance(expr, ast.Name) and expr.id in str_env:
            return True
        if isinstance(expr, ast.BinOp) and isinstance(expr.op, ast.Add):
            flat_str = {k: v[-1] for k, v in str_env.items() if v}
            return _py_expr_to_shell_str(expr, const_vars, flat_str) is not None
        return False

    def _bind_name(
        vname: str,
        rhs: ast.expr,
        list_env: dict[str, list[list[ast.expr]]],
        any_list_env: dict[str, list[list[ast.expr]]],
        str_env: dict[str, list[ast.expr]],
    ) -> None:
        flat_any = _latest_list_map(any_list_env)
        flat = _flatten_py_list_expr(rhs, flat_any)
        if flat is not None:
            elts, inner_ids = flat
            tracked_list_ids.update(inner_ids)
            if isinstance(rhs, ast.BinOp):
                _mark_concat_sources(rhs, list_env)
            any_list_env[vname] = [elts]
            if _is_colab_elts(elts):
                list_env[vname] = [elts]
                all_list_bindings.append(elts)
            else:
                list_env.pop(vname, None)
            str_env.pop(vname, None)
            return

        list_env.pop(vname, None)
        any_list_env.pop(vname, None)
        if _is_str_expr(rhs, str_env):
            if isinstance(rhs, ast.Name) and rhs.id in str_env:
                str_env[vname] = list(str_env[rhs.id])
            else:
                str_env[vname] = [rhs]
        else:
            str_env.pop(vname, None)

    def _merge_branch_envs(
        dst_list: dict[str, list[list[ast.expr]]],
        dst_any: dict[str, list[list[ast.expr]]],
        dst_str: dict[str, list[ast.expr]],
        b1_list: dict[str, list[list[ast.expr]]],
        b1_any: dict[str, list[list[ast.expr]]],
        b1_str: dict[str, list[ast.expr]],
        b2_list: dict[str, list[list[ast.expr]]],
        b2_any: dict[str, list[list[ast.expr]]],
        b2_str: dict[str, list[ast.expr]],
    ) -> None:
        for k in set(b1_list) | set(b2_list):
            merged_l: list[list[ast.expr]] = []
            seen_l: set[int] = set()
            for item in b1_list.get(k, []) + b2_list.get(k, []):
                if id(item) not in seen_l:
                    seen_l.add(id(item))
                    merged_l.append(item)
            if merged_l:
                dst_list[k] = merged_l
        for k in set(b1_any) | set(b2_any):
            merged_a: list[list[ast.expr]] = []
            seen_a: set[int] = set()
            for item in b1_any.get(k, []) + b2_any.get(k, []):
                if id(item) not in seen_a:
                    seen_a.add(id(item))
                    merged_a.append(item)
            if merged_a:
                dst_any[k] = merged_a
        for k in set(b1_str) | set(b2_str):
            merged_s: list[ast.expr] = []
            seen_s: set[int] = set()
            for item in b1_str.get(k, []) + b2_str.get(k, []):
                if id(item) not in seen_s:
                    seen_s.add(id(item))
                    merged_s.append(item)
            if merged_s:
                dst_str[k] = merged_s

    def _visit_stmts(
        stmts: list[ast.stmt],
        list_env: dict[str, list[list[ast.expr]]],
        any_list_env: dict[str, list[list[ast.expr]]],
        str_env: dict[str, list[ast.expr]],
    ) -> None:
        for stmt in stmts:
            if isinstance(stmt, ast.Assign):
                _inspect_calls_in_expr(stmt.value, list_env, any_list_env, str_env)
                if len(stmt.targets) == 1 and isinstance(stmt.targets[0], ast.Name):
                    _bind_name(stmt.targets[0].id, stmt.value, list_env, any_list_env, str_env)
            elif isinstance(stmt, ast.AnnAssign):
                if stmt.value is not None:
                    _inspect_calls_in_expr(stmt.value, list_env, any_list_env, str_env)
                    if isinstance(stmt.target, ast.Name):
                        _bind_name(stmt.target.id, stmt.value, list_env, any_list_env, str_env)
            elif isinstance(stmt, ast.AugAssign) and isinstance(stmt.op, ast.Add):
                _inspect_calls_in_expr(stmt.value, list_env, any_list_env, str_env)
                if isinstance(stmt.target, ast.Name):
                    vname = stmt.target.id
                    if isinstance(stmt.value, (ast.List, ast.Tuple)):
                        if vname in list_env:
                            for elts in list_env[vname]:
                                elts.extend(stmt.value.elts)
                            tracked_list_ids.add(id(stmt.value))
                        elif vname in any_list_env:
                            for elts in any_list_env[vname]:
                                elts.extend(stmt.value.elts)
                            tracked_list_ids.add(id(stmt.value))
                    elif vname in str_env:
                        str_env[vname] = [
                            ast.BinOp(left=prev, op=ast.Add(), right=stmt.value)
                            for prev in str_env[vname]
                        ]
            elif isinstance(stmt, ast.Expr):
                _inspect_calls_in_expr(stmt.value, list_env, any_list_env, str_env)
                val = stmt.value
                if (
                    isinstance(val, ast.Call)
                    and isinstance(val.func, ast.Attribute)
                    and isinstance(val.func.value, ast.Name)
                ):
                    vname = val.func.value.id
                    targets = list_env.get(vname) or any_list_env.get(vname)
                    if targets:
                        if val.func.attr == "append" and len(val.args) == 1:
                            for elts in targets:
                                elts.append(val.args[0])
                        elif (
                            val.func.attr == "extend"
                            and len(val.args) == 1
                            and isinstance(val.args[0], (ast.List, ast.Tuple))
                        ):
                            for elts in targets:
                                elts.extend(val.args[0].elts)
                            tracked_list_ids.add(id(val.args[0]))
            elif isinstance(stmt, (ast.FunctionDef, ast.AsyncFunctionDef)):
                for dec in stmt.decorator_list:
                    _inspect_calls_in_expr(dec, list_env, any_list_env, str_env)
                fn_list = {k: list(v) for k, v in list_env.items()}
                fn_any = {k: list(v) for k, v in any_list_env.items()}
                fn_str = {k: list(v) for k, v in str_env.items()}
                param_names = {
                    a.arg
                    for a in (
                        list(stmt.args.posonlyargs)
                        + list(stmt.args.args)
                        + list(stmt.args.kwonlyargs)
                    )
                }
                if stmt.args.vararg:
                    param_names.add(stmt.args.vararg.arg)
                if stmt.args.kwarg:
                    param_names.add(stmt.args.kwarg.arg)
                for pname in param_names:
                    fn_list.pop(pname, None)
                    fn_any.pop(pname, None)
                    fn_str.pop(pname, None)
                _visit_stmts(stmt.body, fn_list, fn_any, fn_str)
            elif isinstance(stmt, ast.ClassDef):
                for expr_node in list(stmt.bases) + list(stmt.decorator_list):
                    _inspect_calls_in_expr(expr_node, list_env, any_list_env, str_env)
                _visit_stmts(
                    stmt.body,
                    {k: list(v) for k, v in list_env.items()},
                    {k: list(v) for k, v in any_list_env.items()},
                    {k: list(v) for k, v in str_env.items()},
                )
            elif isinstance(stmt, ast.If):
                _inspect_calls_in_expr(stmt.test, list_env, any_list_env, str_env)
                b_list = {k: list(v) for k, v in list_env.items()}
                b_any = {k: list(v) for k, v in any_list_env.items()}
                b_str = {k: list(v) for k, v in str_env.items()}
                _visit_stmts(stmt.body, b_list, b_any, b_str)
                e_list = {k: list(v) for k, v in list_env.items()}
                e_any = {k: list(v) for k, v in any_list_env.items()}
                e_str = {k: list(v) for k, v in str_env.items()}
                if stmt.orelse:
                    _visit_stmts(stmt.orelse, e_list, e_any, e_str)
                _merge_branch_envs(list_env, any_list_env, str_env, b_list, b_any, b_str, e_list, e_any, e_str)
            elif isinstance(stmt, (ast.For, ast.AsyncFor)):
                _inspect_calls_in_expr(stmt.iter, list_env, any_list_env, str_env)
                _visit_stmts(stmt.body, list_env, any_list_env, str_env)
                if stmt.orelse:
                    _visit_stmts(stmt.orelse, list_env, any_list_env, str_env)
            elif isinstance(stmt, ast.While):
                _inspect_calls_in_expr(stmt.test, list_env, any_list_env, str_env)
                _visit_stmts(stmt.body, list_env, any_list_env, str_env)
                if stmt.orelse:
                    _visit_stmts(stmt.orelse, list_env, any_list_env, str_env)
            elif isinstance(stmt, (ast.With, ast.AsyncWith)):
                for item in stmt.items:
                    _inspect_calls_in_expr(item.context_expr, list_env, any_list_env, str_env)
                _visit_stmts(stmt.body, list_env, any_list_env, str_env)
            elif isinstance(stmt, ast.Try):
                _visit_stmts(stmt.body, list_env, any_list_env, str_env)
                for handler in stmt.handlers:
                    _visit_stmts(handler.body, list_env, any_list_env, str_env)
                if stmt.orelse:
                    _visit_stmts(stmt.orelse, list_env, any_list_env, str_env)
                if stmt.finalbody:
                    _visit_stmts(stmt.finalbody, list_env, any_list_env, str_env)
            elif hasattr(ast, "TryStar") and isinstance(stmt, ast.TryStar):
                _visit_stmts(stmt.body, list_env, any_list_env, str_env)
                for handler in stmt.handlers:
                    _visit_stmts(handler.body, list_env, any_list_env, str_env)
                if stmt.orelse:
                    _visit_stmts(stmt.orelse, list_env, any_list_env, str_env)
                if stmt.finalbody:
                    _visit_stmts(stmt.finalbody, list_env, any_list_env, str_env)
            elif hasattr(ast, "Match") and isinstance(stmt, ast.Match):
                _inspect_calls_in_expr(stmt.subject, list_env, any_list_env, str_env)
                for case in stmt.cases:
                    if case.guard:
                        _inspect_calls_in_expr(case.guard, list_env, any_list_env, str_env)
                    _visit_stmts(case.body, list_env, any_list_env, str_env)
            else:
                _inspect_calls_in_expr(stmt, list_env, any_list_env, str_env)

    _visit_stmts(tree.body, {}, {}, {})

    for elts in all_list_bindings:
        if id(elts) not in called_list_ids and id(elts) not in concat_consumed_ids:
            if _validate_py_colab_elts(elts, path, const_vars):
                found_paired_new = True

    for node in ast.walk(tree):
        if isinstance(node, (ast.List, ast.Tuple)) and id(node) not in tracked_list_ids and node.elts:
            fd, fv = _py_expr_is_dynamic(node.elts[0], const_vars)
            if not fd and fv is not None and Path(fv).name == "colab":
                if _validate_py_colab_elts(list(node.elts), path, const_vars):
                    found_paired_new = True

    return found_paired_new


def _check_colab_command_isolation(colab_files: dict[Path, str]) -> None:
    """Verify every repo colab scheduling/session/stop command enforces per-node `--config` + `-s`."""
    forbidden_shared = (".config/colab-cli/sessions.json", "colab-cli/sessions.json")
    found_paired_new = False

    for p, txt in colab_files.items():
        active = _strip_hash_comments(txt)
        active_low = active.lower()
        for bad in forbidden_shared:
            assert bad not in active_low, (
                f"{_rel_display(p)} must never reference shared {bad!r}"
            )

        if p.suffix == ".py":
            if _check_py_colab_invocations(p, txt):
                found_paired_new = True
            continue

        for cmd_tokens in _extract_shell_colab_invocations(txt):
            if _validate_shell_colab_tokens(cmd_tokens, p):
                found_paired_new = True

    assert found_paired_new, (
        "Repo Colab script(s) must contain a non-commented 'colab ... new' invocation with per-node '--config' and '-s'"
    )


def _node_is_eligible(node: dict[str, Any], need: dict[str, Any], rule: dict[str, Any]) -> bool:
    if int(node.get("vcpus", 0)) <= 0 or int(node.get("total_ram_mb", 0)) <= 0:
        return False
    avail = int(node.get("avail_ram_mb", -1))
    total = int(node.get("total_ram_mb", 0))
    if avail < 0 or avail > total:
        return False
    if int(node.get("rtt_ms_estimate", -1)) < 0 or not str(node.get("node_id", "")).strip():
        return False
    is_edge = total < int(rule["edge_total_ram_threshold_mb"])
    if is_edge and need["workload_class"] in rule["forbidden_edge_workloads"]:
        return False
    if float(need["min_ram_mb"]) > float(avail) * float(rule["max_avail_ram_ratio"]):
        return False
    if bool(need["requires_browser"]) and not bool(node.get("has_local_browser")):
        return False
    if bool(need["requires_gpu"]):
        gpu = node.get("gpu")
        if not isinstance(gpu, dict) or int(gpu.get("vram_mb", 0)) < int(need["min_vram_mb"]):
            return False
    return True


def _query_cluster_nodes(cli: Any) -> list[dict[str, Any]]:
    """Query Gateway cluster node inventory endpoint (/v2/cluster/nodes)."""
    resp = cli.request("GET", "/v2/cluster/nodes")
    body = assert_api_ok(resp, expected_status=200)
    nodes = body.get("nodes") if isinstance(body.get("nodes"), list) else body.get("data")
    if not isinstance(nodes, list):
        raise AssertionError(f"Expected list of cluster nodes in /v2/cluster/nodes response, got: {body}")
    return nodes


def _is_node_online(entry: Mapping[str, Any]) -> bool:
    if entry.get("online") is False or entry.get("connected") is False or entry.get("healthy") is False:
        return False
    status_str = str(entry.get("status", "")).lower()
    if status_str in ("offline", "disconnected", "expired", "evicted", "dead"):
        return False
    return True


def _wait_workers_registered(
    cl: LocalCluster,
    cli: Any,
    worker_ids: list[str] | tuple[str, ...] | set[str],
    *,
    timeout: float = 15.0,
) -> dict[str, dict[str, Any]]:
    """Poll /v2/cluster/nodes until all expected worker_ids are registered and online."""
    expected = set(worker_ids)
    deadline = time.monotonic() + timeout
    last_nodes: list[dict[str, Any]] = []
    last_err = ""
    while time.monotonic() < deadline:
        for wid in expected:
            node = cl.nodes.get(wid)
            if node is not None and node.proc is not None and node.proc.poll() is not None:
                raise RuntimeError(
                    f"Worker {wid!r} exited early (rc={node.proc.returncode}): {node.stderr_text}"
                )
        try:
            resp = cli.request("GET", "/v2/cluster/nodes")
        except OSError as exc:
            last_err = str(exc)
            time.sleep(0.1)
            continue

        if resp.status in (404, 405, 501):
            raise AssertionError(f"/v2/cluster/nodes not implemented (HTTP {resp.status}): {resp.text[:300]}")
        if resp.status == 200 and isinstance(resp.json_body, dict):
            body = resp.json_body
            nodes = body.get("nodes") if isinstance(body.get("nodes"), list) else body.get("data")
            if isinstance(nodes, list):
                last_nodes = nodes
                online_by_id = {
                    str(n.get("node_id")): n
                    for n in nodes
                    if isinstance(n, dict) and n.get("node_id") and _is_node_online(n)
                }
                if expected.issubset(online_by_id.keys()):
                    return online_by_id
        else:
            last_err = f"status={resp.status} body={resp.text[:200]}"
        time.sleep(0.1)

    raise AssertionError(
        f"Workers {sorted(expected)} did not register in /v2/cluster/nodes within {timeout}s "
        f"(last_nodes={last_nodes}, last_err={last_err})"
    )


def _wait_workers_in_metrics(
    cl: LocalCluster,
    cli: Any,
    worker_ids: list[str] | tuple[str, ...] | set[str],
    *,
    timeout: float = 15.0,
) -> set[str]:
    """Poll Gateway /metrics until all worker_ids report capacity > 0."""
    expected = set(worker_ids)
    deadline = time.monotonic() + timeout
    seen: set[str] = set()
    while time.monotonic() < deadline:
        for wid in expected:
            node = cl.nodes.get(wid)
            if node is not None and node.proc is not None and node.proc.poll() is not None:
                raise RuntimeError(
                    f"Worker {wid!r} exited early (rc={node.proc.returncode}): {node.stderr_text}"
                )
        try:
            mt = cli.metrics()
            if mt.status == 200:
                samples = _parse_prom_metric(mt.text, "pagesift_cluster_worker_capacity")
                seen = {lbl["worker"] for lbl, val in samples if "worker" in lbl and val > 0}
                if expected.issubset(seen):
                    return seen
        except OSError:
            pass
        time.sleep(0.1)
    raise AssertionError(
        f"Expected workers {sorted(expected)} in Gateway /metrics within {timeout}s, got {sorted(seen)}"
    )


def _wait_worker_offline(cli: Any, worker_id: str, *, timeout: float = 15.0) -> None:
    """Poll /v2/cluster/nodes until worker_id is absent or marked offline/expired."""
    deadline = time.monotonic() + timeout
    last_nodes: list[dict[str, Any]] = []
    while time.monotonic() < deadline:
        nodes = _query_cluster_nodes(cli)
        last_nodes = nodes
        match = next((n for n in nodes if n.get("node_id") == worker_id), None)
        if match is None or not _is_node_online(match):
            return
        time.sleep(0.1)
    raise AssertionError(
        f"Worker {worker_id!r} still active in /v2/cluster/nodes {timeout}s after SIGKILL: {last_nodes}"
    )


def _add_profiled_worker(
    cl: LocalCluster,
    node_id: str,
    *,
    gateways: list[str],
    profile: Mapping[str, Any],
    extra_sections: Mapping[str, Any] | None = None,
    extra_args: list[str] | None = None,
    extra_env: Mapping[str, str] | None = None,
) -> ClusterNode:
    """Register a LocalCluster worker and deep-merge [cluster.profile] into pagesift.toml.

    Preserves base [cluster] fields (role, id, token, gateways, h2c) alongside sibling
    sections such as [browser], avoiding LocalCluster.add_worker's shallow overwrite.
    """
    extra_other: dict[str, Any] = {}
    extra_cluster: dict[str, Any] = {}
    if extra_sections:
        for k, v in extra_sections.items():
            if k == "cluster":
                if not isinstance(v, Mapping):
                    raise TypeError("extra_sections['cluster'] must be a mapping")
                extra_cluster = dict(v)
            else:
                extra_other[k] = copy.deepcopy(v)

    node = cl.add_worker(
        node_id,
        gateways=gateways,
        extra_sections=extra_other or None,
        extra_args=extra_args,
        extra_env=extra_env,
    )
    parsed = tomllib.loads(node.config_path.read_text(encoding="utf-8"))
    cluster_sec = dict(parsed.get("cluster") or {})
    for k, v in extra_cluster.items():
        if k == "profile" and isinstance(v, Mapping):
            merged_prof = dict(cluster_sec.get("profile") or {})
            merged_prof.update(copy.deepcopy(dict(v)))
            cluster_sec["profile"] = merged_prof
        else:
            cluster_sec[k] = copy.deepcopy(v)

    merged_prof = dict(cluster_sec.get("profile") or {})
    merged_prof.update(copy.deepcopy(dict(profile)))
    cluster_sec["profile"] = merged_prof
    parsed["cluster"] = cluster_sec
    write_toml_config(node.config_path, parsed)
    return node


def _assert_not_clap_unknown_mode(stderr: str) -> None:
    low = stderr.lower()
    if "unexpected argument '--mode'" in low or "unrecognized option '--mode'" in low:
        raise AssertionError(f"CLI does not recognize '--mode' flag yet: {stderr.strip()}")


def _blake3_derive_key_hex(context: str, material: bytes) -> str:
    """Compute BLAKE3 derive_key 256-bit hex digest using stdlib + cluster_harness primitives."""
    derive_ctx = 1 << 5
    derive_mat = 1 << 6
    ctx_b = context.encode("utf-8")
    if len(ctx_b) > 64 or len(material) > 64:
        raise ValueError("context and key material must each be <= 64 bytes")
    ctx_cv = _compress(
        list(_BLAKE3_IV),
        _words_from_bytes(ctx_b),
        0,
        len(ctx_b),
        _CHUNK_START | _CHUNK_END | _ROOT | derive_ctx,
    )[:8]
    out_words = _compress(
        ctx_cv,
        _words_from_bytes(material),
        0,
        len(material),
        _CHUNK_START | _CHUNK_END | _ROOT | derive_mat,
    )[:8]
    return struct.pack("<8I", *out_words).hex()


def _patch_cluster_worker_hashes(cl: LocalCluster) -> None:
    """Patch LocalCluster gateway/standby TOMLs with BLAKE3 derive_key worker token hashes."""
    ctx_str = "pagesift-cluster 2026-11 worker token v1"
    for node in cl.nodes.values():
        if node.role in ("gateway", "standby") and node.config_path.is_file():
            txt = node.config_path.read_text(encoding="utf-8")
            for tok in cl._worker_tokens.values():
                raw_h = blake3_hex(tok.encode("utf-8"))
                derived_h = _blake3_derive_key_hex(ctx_str, tok.encode("utf-8"))
                txt = txt.replace(raw_h, derived_h)
            node.config_path.write_text(txt, encoding="utf-8")


# ---------------------------------------------------------------------------
# Suite Self-Test (--self-test)
# ---------------------------------------------------------------------------

@register_self_test("cluster_fixtures_integrity", "Verify deterministic cluster JSON fixtures & schema invariants")
def _selftest_cluster_fixtures(ctx: Any) -> None:
    verify_cluster_fixtures()

    profiles = load_cluster_json("node_profiles.json")
    nodes = profiles["nodes"]
    assert len(nodes) == 10, f"Expected 10 node profiles, got {len(nodes)}"
    by_id = {n["node_id"]: n for n in nodes}
    assert by_id["oracle-tokyo"]["total_ram_mb"] == 952
    assert by_id["aiseek-jp"]["total_ram_mb"] == 836 and by_id["aiseek-jp"]["ipv4_only"] is True
    assert by_id["colab-t4-std"]["gpu"]["vram_mb"] == 15360
    assert by_id["colab-l4"]["vcpus"] == 12 and by_id["colab-l4"]["gpu"]["vram_mb"] == 23034
    assert "SHA_NI" in by_id["colab-cpu-hm-amd"]["isa_flags"]

    # Validate structural alignment with contracts.NodeCapabilities
    for n in nodes:
        nc = NodeCapabilities(
            node_id=n["node_id"],
            mode=n["mode"],
            vcpus=n["vcpus"],
            isa_flags=tuple(n["isa_flags"]),
            total_ram_mb=n["total_ram_mb"],
            avail_ram_mb=n["avail_ram_mb"],
            swap_mb=n["swap_mb"],
            disk_avail_mb=n["disk_avail_mb"],
            gpu=n["gpu"],
            has_local_browser=n["has_local_browser"],
            has_docker=n["has_docker"],
            region=n["region"],
            rtt_ms_estimate=n["rtt_ms_estimate"],
        )
        assert nc.node_id == n["node_id"]

    needs = load_cluster_json("task_needs.json")
    assert set(needs["workload_classes"]) == {
        "LightEdge",
        "CpuParse",
        "HeavyCompute",
        "GpuOcr",
        "BrowserRender",
        "MeshSync",
    }
    for t in needs["tasks"]:
        tn = TaskResourceNeed(
            min_ram_mb=t["min_ram_mb"],
            preferred_isa=tuple(t["preferred_isa"]),
            requires_gpu=t["requires_gpu"],
            min_vram_mb=t["min_vram_mb"],
            requires_browser=t["requires_browser"],
            workload_class=t["workload_class"],
        )
        assert tn.workload_class in needs["workload_classes"]
        if t["workload_class"] in ("HeavyCompute", "GpuOcr", "BrowserRender"):
            assert "oracle-tokyo" in t["oracle"]["forbidden_node_ids"]
            assert "aiseek-jp" in t["oracle"]["forbidden_node_ids"]

    malformed = load_cluster_json("malformed_profiles.json")
    assert len(malformed["cases"]) >= 6
    policy = load_cluster_json("colab_pool_policy.json")
    assert policy["concurrency_limits"]["T4"] == 2 and policy["concurrency_limits"]["L4"] == 2
    assert policy["env_vars"]["COLAB_CLI_ASSIGN_RETRIES"] == "3"
    assert policy["env_vars"]["COLAB_CLI_RETRY_BACKOFF"] == "6"

    ssh_m = load_cluster_json("ssh_hosts_manifest.json")
    assert len(ssh_m["hosts"]) == 5
    topo = load_cluster_json("topologies_expected.json")
    assert len(topo["topologies"]) == 3
    assert cluster_fixture_path("node_profiles").parent == CLUSTER_FIXTURES_DIR


@register_self_test(
    "cluster_profile_toml_merge",
    "Verify _add_profiled_worker preserves [cluster] auth/gateway fields, [browser], and [cluster.profile] via tomllib",
)
def _selftest_profile_toml_merge(ctx: Any) -> None:
    profiles = {n["node_id"]: n for n in load_cluster_json("node_profiles.json")["nodes"]}
    with LocalCluster(bin_path=ctx.bin_path, root_dir=ctx.env.root / "selftest_toml") as cl:
        gw = cl.add_gateway("gw1", worker_ids=["oracle-tokyo", "w_browser", "colab-l4"])
        assert gw.cluster_addr is not None

        n_edge = _add_profiled_worker(
            cl,
            "oracle-tokyo",
            gateways=[gw.cluster_addr],
            profile=profiles["oracle-tokyo"],
            extra_args=["--mode", "server"],
        )
        n_browser = _add_profiled_worker(
            cl,
            "w_browser",
            gateways=[gw.cluster_addr],
            profile={**profiles["aiseek-main"], "node_id": "w_browser", "has_local_browser": True},
            extra_sections={"browser": {"remote": "http://127.0.0.1:19222"}},
            extra_args=["--mode", "server"],
        )
        n_gpu = _add_profiled_worker(
            cl,
            "colab-l4",
            gateways=[gw.cluster_addr],
            profile=profiles["colab-l4"],
            extra_args=["--mode", "server"],
        )

        for nid, node, expected_ram in (
            ("oracle-tokyo", n_edge, 952),
            ("w_browser", n_browser, 15360),
            ("colab-l4", n_gpu, 54231),
        ):
            doc = tomllib.loads(node.config_path.read_text(encoding="utf-8"))
            c = doc["cluster"]
            assert c["role"] == "worker", f"{nid}: missing/wrong role in {c}"
            assert c["id"] == nid, f"{nid}: missing/wrong id in {c}"
            assert isinstance(c["token"], str) and c["token"] == node.token, f"{nid}: token mismatch"
            assert c["gateways"] == [gw.cluster_addr], f"{nid}: gateways mismatch {c.get('gateways')}"
            assert c["h2c"] is True, f"{nid}: h2c missing"
            assert c["profile"]["node_id"] == nid
            assert c["profile"]["total_ram_mb"] == expected_ram

        b_doc = tomllib.loads(n_browser.config_path.read_text(encoding="utf-8"))
        assert b_doc["browser"]["remote"] == "http://127.0.0.1:19222"
        assert b_doc["cluster"]["profile"]["has_local_browser"] is True

        g_doc = tomllib.loads(n_gpu.config_path.read_text(encoding="utf-8"))
        assert g_doc["cluster"]["profile"]["gpu"]["vram_mb"] == 23034


@register_self_test(
    "cluster_deploy_discovery_isolation",
    "Verify deploy discovery selectors exclude fuzz.sh, publish_crates.py, build.sh, ci.sh, release_visuals.py",
)
def _selftest_deploy_discovery_isolation(ctx: Any) -> None:
    excluded = {"fuzz.sh", "publish_crates.py", "build.sh", "ci.sh", "release_visuals.py", "pgo_train.sh", "docker-smoke.sh"}
    for fn_name, paths in (
        ("_find_repo_deploy_files", _find_repo_deploy_files()),
        ("_find_colab_deploy_files", list(_find_colab_deploy_files().keys())),
        ("_discover_vps_deploy_files", list(_discover_vps_deploy_files().keys())),
        ("_discover_topology_files(adaptive)", list(_discover_topology_files("adaptive").keys())),
        ("_discover_topology_files(standalone)", list(_discover_topology_files("standalone").keys())),
    ):
        names = {p.name for p in paths}
        leaked = excluded & names
        assert not leaked, f"{fn_name} leaked non-deploy scripts: {sorted(leaked)}"
    stripped = _strip_hash_comments("# colab --config foo -4 412 503\nreal_line\n")
    assert stripped == "real_line"


@register_self_test(
    "cluster_colab_isolation_checker",
    "Verify _check_colab_command_isolation accepts subshells/env-prefixes/Python AST and rejects mixed/static/shared cases",
)
def _selftest_colab_isolation_checker(ctx: Any) -> None:
    base = ctx.env.root / "colab_checker"
    base.mkdir(parents=True, exist_ok=True)

    accept_cases: list[tuple[str, Path, str]] = [
        (
            "cmd_subst_capture",
            base / "ok_subst.sh",
            '#!/usr/bin/env bash\nout=$(colab --auth adc --config "$POOL_DIR/${node}.json" -s "$node" new --gpu T4 2>&1)\n',
        ),
        (
            "env_prefix",
            base / "ok_env.sh",
            '#!/usr/bin/env bash\nCOLAB_CLI_ASSIGN_RETRIES=3 colab --config "$POOL_DIR/${n}.json" -s "$n" new\n',
        ),
        (
            "if_control_keyword",
            base / "ok_if.sh",
            '#!/usr/bin/env bash\nif colab --config "$POOL_DIR/${n}.json" -s "$n" new; then echo ok; fi\n',
        ),
        (
            "python_subprocess_list",
            base / "ok_py.py",
            'import subprocess\ndef launch(cfg, node):\n    return subprocess.run(["colab", "--auth", "adc", "--config", str(cfg), "-s", node, "new"])\n',
        ),
        (
            "timeout_wrapper_valid",
            base / "ok_timeout.sh",
            '#!/usr/bin/env bash\ntimeout 60 colab --config "$POOL_DIR/${n}.json" -s "$n" new\ntimeout -k 5 30s colab --config "$POOL_DIR/${n}.json" -s "$n" new\n',
        ),
        (
            "python_shell_fstring_var",
            base / "ok_py_shell_var.py",
            'import subprocess\ndef launch(pool_dir, node):\n    cmd = f\'colab --auth adc --config "{pool_dir}/{node}.json" -s "{node}" new\'\n    return subprocess.run(cmd, shell=True)\n',
        ),
        (
            "python_list_concat",
            base / "ok_py_concat.py",
            'import subprocess\ndef launch(cfg, node):\n    cmd = ["colab"] + ["--auth", "adc", "--config", str(cfg), "-s", node, "new"]\n    return subprocess.run(cmd)\n',
        ),
    ]
    for label, p, content in accept_cases:
        try:
            _check_colab_command_isolation({p: content})
        except AssertionError as exc:
            raise AssertionError(f"Expected ACCEPT for {label}, got AssertionError: {exc}") from exc

    reject_cases: list[tuple[str, Path, str]] = [
        (
            "mixed_valid_and_env_missing_config",
            base / "bad_mixed.sh",
            '#!/usr/bin/env bash\ncolab --config "$POOL_DIR/${n}.json" -s "$n" new\nCOLAB_CLI_ASSIGN_RETRIES=3 colab new -s bad\n',
        ),
        (
            "static_config_with_dynamic_session",
            base / "bad_static_cfg.sh",
            '#!/usr/bin/env bash\ncolab new --config /tmp/fixed.json -s "$NODE"\n',
        ),
        (
            "python_argparse_decoy_missing_config",
            base / "bad_py_decoy.py",
            'import argparse, subprocess\nparser = argparse.ArgumentParser()\nparser.add_argument("--config")\nsubprocess.run(["colab", "new", "-s", "bad"])\n',
        ),
        (
            "shared_default_sessions_json",
            base / "bad_shared.sh",
            '#!/usr/bin/env bash\ncolab --config ~/.config/colab-cli/sessions.json -s "$n" new\n',
        ),
        (
            "comment_only_script",
            base / "bad_comment.sh",
            '#!/usr/bin/env bash\n# colab --config "$POOL_DIR/${n}.json" -s "$n" new\n',
        ),
        (
            "neg_py_two_funcs_same_var_cmd",
            base / "bad_py_two_funcs.py",
            'import subprocess\ndef bad():\n    cmd = ["colab", "new", "-s", "bad"]\n    subprocess.run(cmd)\ndef good(cfg, node):\n    cmd = ["colab", "--config", str(cfg), "-s", node, "new"]\n    subprocess.run(cmd)\n',
        ),
        (
            "neg_py_same_func_cmd_reuse",
            base / "bad_py_reuse.py",
            'import subprocess\ndef launch(cfg, node):\n    cmd = ["colab", "new", "-s", "bad"]\n    subprocess.run(cmd)\n    cmd = ["colab", "--config", str(cfg), "-s", node, "new"]\n    subprocess.run(cmd)\n',
        ),
        (
            "neg_py_shell_var_bad",
            base / "bad_py_shell_var.py",
            'import subprocess\ndef launch(pool_dir, node):\n    good = f\'colab --auth adc --config "{pool_dir}/{node}.json" -s "{node}" new\'\n    subprocess.run(good, shell=True)\n    cmd = f"colab new -s {node}"\n    subprocess.run(cmd, shell=True)\n',
        ),
        (
            "neg_partial_sq_cfg",
            base / "bad_partial_sq.sh",
            '#!/usr/bin/env bash\ncolab new --config \'${POOL_DIR}\'/node.json -s "$NODE"\n',
        ),
        (
            "neg_sh_mixed_plus_timeout_bad",
            base / "bad_timeout_mixed.sh",
            '#!/usr/bin/env bash\ncolab --config "$POOL_DIR/${n}.json" -s "$n" new\ntimeout 30 colab new -s bad\n',
        ),
    ]
    for label, p, content in reject_cases:
        rejected = False
        try:
            _check_colab_command_isolation({p: content})
        except AssertionError:
            rejected = True
        assert rejected, f"Expected REJECT (AssertionError) for {label}, but it passed!"


# ---------------------------------------------------------------------------
# SPEC-R3-01 — Standalone vs Server Mode Split (10 tests: 5 T1, 5 T2)
# ---------------------------------------------------------------------------

@register_test("R3-01-T1-01", "SPEC-R3-01", 1, "cluster", "--mode standalone serves local HTTP scrape with single port and zero cluster listeners")
def _test_r3_01_t1_01(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/standalone", body="<html><head><title>Standalone</title></head><body><h1>OK</h1></body></html>")
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            bin_path=ctx.bin_path,
            allow_cidrs=["127.0.0.0/8"],
            extra_args=["--mode", "standalone"],
        ) as srv:
            assert srv.pid is not None
            ports = listening_ports(srv.pid)
            assert ports == [srv.port], f"Standalone mode must open only HTTP port {srv.port}, got {ports}"
            cli = srv.client(timeout=min(ctx.timeout, 15.0))
            mt = cli.metrics()
            assert mt.status == 200
            assert "pagesift_cluster_worker_" not in mt.text, "Standalone mode exposed cluster worker metrics"
            sc = cli.scrape(origin.url("/standalone"), formats=["markdown"])
            body = assert_api_ok(sc)
            assert "OK" in body["data"]["markdown"]


@register_test("R3-01-T1-02", "SPEC-R3-01", 1, "cluster", "One-shot standalone CLI command exits cleanly with zero daemon or cluster lock residue")
def _test_r3_01_t1_02(ctx: Any) -> None:
    rich_html = fixture_path("html/rich_dom.html")
    res = ctx.env.run_cli(["convert", str(rich_html)], timeout=min(ctx.timeout, 15.0))
    assert_cli_exit(res, 0)
    assert_no_gpu_used(res.stdout + "\n" + res.stderr)
    assert "Quarterly Revenue" in res.stdout
    leftovers = [p.name for p in ctx.env.data_dir.rglob("*") if "lock" in p.name.lower() or "cluster" in p.name.lower()]
    assert not leftovers, f"Unexpected cluster/lock residue after one-shot CLI: {leftovers}"


@register_test("R3-01-T1-03", "SPEC-R3-01", 1, "cluster", "--mode server Gateway + 2 Workers registers both workers and exposes capability metrics")
def _test_r3_01_t1_03(ctx: Any) -> None:
    with LocalCluster(bin_path=ctx.bin_path, root_dir=ctx.env.root / "cluster") as cl:
        gw = cl.add_gateway("gw1", worker_ids=["w1", "w2"], extra_args=["--mode", "server"])
        assert gw.cluster_addr is not None
        cl.add_worker("w1", gateways=[gw.cluster_addr], extra_args=["--mode", "server"])
        cl.add_worker("w2", gateways=[gw.cluster_addr], extra_args=["--mode", "server"])
        _patch_cluster_worker_hashes(cl)
        cl.start_all(wait=True, timeout=min(ctx.timeout, 15.0))

        cli = gw.client(timeout=min(ctx.timeout, 15.0))
        _wait_workers_in_metrics(cl, cli, ["w1", "w2"], timeout=min(ctx.timeout, 15.0))
        nodes = _query_cluster_nodes(cli)
        node_ids = {n.get("node_id") for n in nodes}
        assert {"w1", "w2"}.issubset(node_ids), f"Expected w1,w2 in /v2/cluster/nodes, got {nodes}"


@register_test("R3-01-T1-04", "SPEC-R3-01", 1, "cluster", "--mode server --role all runs single-node adaptive server mode")
def _test_r3_01_t1_04(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/all", body="<html><body><h1>AllMode</h1></body></html>")
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            bin_path=ctx.bin_path,
            role="all",
            allow_cidrs=["127.0.0.0/8"],
            extra_args=["--mode", "server"],
        ) as srv:
            cli = srv.client(timeout=min(ctx.timeout, 15.0))
            hz = cli.healthz()
            assert hz.status == 200 and hz.text.strip() == "ok"
            sc = cli.scrape(origin.url("/all"), formats=["markdown"])
            body = assert_api_ok(sc)
            assert "AllMode" in body["data"]["markdown"]


@register_test("R3-01-T1-05", "SPEC-R3-01", 1, "cluster", "diagnose --json and mode status expose explicit Standalone vs Server mode and role")
def _test_r3_01_t1_05(ctx: Any) -> None:
    r_diag = ctx.env.run_cli(["diagnose", "--json"], timeout=min(ctx.timeout, 15.0))
    assert_cli_exit(r_diag, 0)
    assert_no_gpu_used(r_diag.stdout + "\n" + r_diag.stderr)
    diag = json.loads(r_diag.stdout)
    assert_json_has(diag, "mode")
    assert str(diag["mode"]).lower() in ("standalone", "server"), f"Unexpected mode in diagnose: {diag['mode']!r}"

    with ServeProcess(
        data_dir=ctx.env.data_dir / "srv",
        bin_path=ctx.bin_path,
        extra_args=["--mode", "server", "--role", "all"],
    ) as srv:
        cli = srv.client(timeout=min(ctx.timeout, 15.0))
        st = cli.request("GET", "/healthz", headers={"Accept": "application/json"})
        assert st.status == 200
        if isinstance(st.json_body, dict):
            assert str(st.json_body.get("mode", "")).lower() == "server"
        else:
            st2 = cli.request("GET", "/v2/cluster/nodes")
            assert_api_ok(st2)


@register_test("R3-01-T2-01", "SPEC-R3-01", 2, "cluster", "--mode standalone rejects contradictory --role worker cluster flags cleanly")
def _test_r3_01_t2_01(ctx: Any) -> None:
    cfg = ctx.env.write_config(
        {
            "cluster": {
                "role": "worker",
                "id": "bad-w",
                "token": "tok-123",
                "gateways": [f"127.0.0.1:{reserve_tcp_port()}"],
            }
        }
    )
    res = ctx.env.run_cli(
        ["serve", "--mode", "standalone", "--role", "worker", "--data-dir", str(ctx.env.data_dir)],
        use_config=True,
        config_path=cfg,
        timeout=min(ctx.timeout, 10.0),
    )
    assert res.returncode != 0, "Contradictory '--mode standalone --role worker' must exit non-zero"
    _assert_not_clap_unknown_mode(res.stderr)
    err_low = (res.stdout + "\n" + res.stderr).lower()
    assert any(tok in err_low for tok in ("standalone", "conflict", "invalid_request", "cannot", "incompatible")), (
        f"Expected explicit standalone/worker conflict error, got: {res.stderr[:400]}"
    )


@register_test("R3-01-T2-02", "SPEC-R3-01", 2, "cluster", "Worker with unreachable Gateway stays alive in backoff and exits within 5s on SIGTERM")
def _test_r3_01_t2_02(ctx: Any) -> None:
    dead_port = reserve_tcp_port("127.0.0.1")
    with LocalCluster(bin_path=ctx.bin_path, root_dir=ctx.env.root / "unreach") as cl:
        w = cl.add_worker("w_orphan", gateways=[f"127.0.0.1:{dead_port}"])
        cl.start_node("w_orphan")
        time.sleep(0.8)
        assert w.proc is not None and w.proc.poll() is None, (
            f"Worker exited prematurely instead of retrying gateway: rc={w.proc.returncode if w.proc else None} "
            f"stderr={w.stderr_text}"
        )
        t0 = time.monotonic()
        w.proc.terminate()
        rc = w.proc.wait(timeout=5.0)
        elapsed = time.monotonic() - t0
        w.proc = None
        assert elapsed <= 5.0, f"SIGTERM graceful shutdown exceeded 5s: {elapsed:.2f}s"
        assert rc is not None


@register_test("R3-01-T2-03", "SPEC-R3-01", 2, "cluster", "Concurrent second server on same --data-dir is rejected without corrupting primary Store")
def _test_r3_01_t2_03(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/mutex", body="<html><body><h1>MutexOK</h1></body></html>")
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            bin_path=ctx.bin_path,
            allow_cidrs=["127.0.0.0/8"],
        ) as srv1:
            cli1 = srv1.client(timeout=min(ctx.timeout, 15.0))
            assert_api_ok(cli1.scrape(origin.url("/mutex")))

            port2 = reserve_tcp_port("127.0.0.1")
            res2 = ctx.env.run_cli(
                ["serve", "--host", "127.0.0.1", "--port", str(port2), "--data-dir", str(ctx.env.data_dir)],
                timeout=min(ctx.timeout, 10.0),
            )
            assert res2.returncode != 0, "Second server on locked --data-dir unexpectedly exited 0"
            assert cli1.healthz().status == 200
            sc2 = cli1.scrape(origin.url("/mutex"))
            assert "MutexOK" in assert_api_ok(sc2)["data"]["markdown"]


@register_test("R3-01-T2-04", "SPEC-R3-01", 2, "cluster", "Gateway crash triggers Standby takeover with fencing and preserves scrape availability")
def _test_r3_01_t2_04(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/failover", body="<html><body><h1>FailoverOK</h1></body></html>")
        with LocalCluster(bin_path=ctx.bin_path, root_dir=ctx.env.root / "failover") as cl:
            gw = cl.add_gateway("gw1", standby_id="sb1", fencing=True, journal=True, worker_ids=["w1"])
            assert gw.cluster_addr is not None
            sb = cl.add_standby("sb1", primary_addr=gw.cluster_addr, takeover="auto", worker_ids=["w1"])
            assert sb.cluster_addr is not None
            cl.add_worker("w1", gateways=[gw.cluster_addr, sb.cluster_addr])
            _patch_cluster_worker_hashes(cl)
            cl.start_all(wait=True, timeout=min(ctx.timeout, 15.0))

            # Poll briefly until standby acks journal lease and worker registers.
            gw_cli = gw.client(timeout=min(ctx.timeout, 15.0))
            r1 = None
            lease_deadline = time.monotonic() + 8.0
            while time.monotonic() < lease_deadline:
                r1 = gw_cli.scrape(origin.url("/failover"))
                if r1.status == 200:
                    break
                time.sleep(0.25)
            assert r1 is not None and "FailoverOK" in assert_api_ok(r1)["data"]["markdown"]

            cl.kill_node("gw1", signal.SIGKILL)
            sb_cli = sb.client(timeout=min(ctx.timeout, 15.0))
            deadline = time.monotonic() + 15.0
            promoted = False
            while time.monotonic() < deadline:
                try:
                    hz = sb_cli.healthz()
                    if hz.status == 200 and hz.text.strip() == "ok":
                        promoted = True
                        break
                except OSError:
                    pass
                time.sleep(0.15)
            assert promoted, f"Standby did not promote within 15s: {sb.stderr_text}"
            r2 = sb_cli.scrape(origin.url("/failover"))
            assert "FailoverOK" in assert_api_ok(r2)["data"]["markdown"]


@register_test("R3-01-T2-05", "SPEC-R3-01", 2, "cluster", "Isolated --mode standalone and --mode server instances run concurrently without port/Store collision")
def _test_r3_01_t2_05(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/iso", body="<html><body><h1>IsolatedModes</h1></body></html>")
        with (
            ServeProcess(
                data_dir=ctx.env.root / "standalone_data",
                bin_path=ctx.bin_path,
                allow_cidrs=["127.0.0.0/8"],
                extra_args=["--mode", "standalone"],
            ) as solo,
            LocalCluster(bin_path=ctx.bin_path, root_dir=ctx.env.root / "server_cluster") as cl,
        ):
            gw = cl.add_gateway("gw1", worker_ids=["w1"], extra_args=["--mode", "server"])
            assert gw.cluster_addr is not None
            cl.add_worker("w1", gateways=[gw.cluster_addr], extra_args=["--mode", "server"])
            _patch_cluster_worker_hashes(cl)
            cl.start_all(wait=True, timeout=min(ctx.timeout, 15.0))

            assert solo.pid is not None
            solo_ports = set(listening_ports(solo.pid))
            gw_ports = set(cl.node_listening_ports("gw1"))
            assert solo_ports.isdisjoint(gw_ports), f"Port overlap between standalone {solo_ports} and server {gw_ports}"
            gw_cli = gw.client(timeout=10.0)
            _wait_workers_in_metrics(cl, gw_cli, ["w1"], timeout=min(ctx.timeout, 15.0))
            assert_api_ok(solo.client(timeout=10.0).scrape(origin.url("/iso")))
            assert_api_ok(gw_cli.scrape(origin.url("/iso")))


# ---------------------------------------------------------------------------
# SPEC-R3-02 — Heterogeneous Hardware-Aware Scheduler (10 tests: 5 T1, 5 T2)
# ---------------------------------------------------------------------------

@register_test("R3-02-T1-01", "SPEC-R3-02", 1, "cluster", "diagnose --json hardware probe matches /proc/cpuinfo, /proc/meminfo, and R4 GPU off")
def _test_r3_02_t1_01(ctx: Any) -> None:
    res = ctx.env.run_cli(["diagnose", "--json"], timeout=min(ctx.timeout, 15.0))
    assert_cli_exit(res, 0)
    assert_no_gpu_used(res.stdout + "\n" + res.stderr)
    diag = json.loads(res.stdout)

    host_cpus, host_flags = _read_host_cpuinfo()
    total_mem, _avail_mem = _read_host_meminfo_bytes()

    assert_json_has(diag, "cpu.logical", "memory.total_bytes", "isa_flags", "gpu", "has_local_browser", "has_docker")
    assert diag["cpu"]["logical"] == host_cpus
    assert abs(int(diag["memory"]["total_bytes"]) - total_mem) <= 64 * 1024 * 1024
    assert diag["gpu"] is None, f"R4 policy requires gpu=None when CUDA_VISIBLE_DEVICES='', got {diag['gpu']!r}"
    if "AVX2" in host_flags:
        reported_isa = {str(f).upper() for f in diag["isa_flags"]}
        assert "AVX2" in reported_isa, f"Expected AVX2 in diagnose isa_flags, got {diag['isa_flags']}"


@register_test("R3-02-T1-02", "SPEC-R3-02", 1, "cluster", "<1 GiB edge node protection blocks HeavyCompute (min_ram_mb=2048) on 952 MiB node")
def _test_r3_02_t1_02(ctx: Any) -> None:
    profiles = {n["node_id"]: n for n in load_cluster_json("node_profiles.json")["nodes"]}
    tasks = {t["task_id"]: t for t in load_cluster_json("task_needs.json")["tasks"]}
    heavy = tasks["heavy_compute_2g"]
    assert "oracle-tokyo" in heavy["oracle"]["forbidden_node_ids"]

    with LocalCluster(bin_path=ctx.bin_path, root_dir=ctx.env.root / "edge_guard") as cl:
        gw = cl.add_gateway("gw1", worker_ids=["oracle-tokyo", "aiseek-main"], extra_args=["--mode", "server"])
        assert gw.cluster_addr is not None
        _add_profiled_worker(
            cl,
            "oracle-tokyo",
            gateways=[gw.cluster_addr],
            profile=profiles["oracle-tokyo"],
            extra_args=["--mode", "server"],
        )
        _add_profiled_worker(
            cl,
            "aiseek-main",
            gateways=[gw.cluster_addr],
            profile=profiles["aiseek-main"],
            extra_args=["--mode", "server"],
        )
        _patch_cluster_worker_hashes(cl)
        cl.start_all(wait=True, timeout=min(ctx.timeout, 15.0))

        cli = gw.client(timeout=min(ctx.timeout, 15.0))
        by_id = _wait_workers_registered(cl, cli, ["oracle-tokyo", "aiseek-main"], timeout=min(ctx.timeout, 15.0))
        assert int(by_id["oracle-tokyo"]["total_ram_mb"]) == 952
        resp = cli.request(
            "POST",
            "/v2/cluster/schedule",
            json_body={"task_need": heavy, "dry_run": True},
        )
        body = assert_api_ok(resp)
        assert body.get("selected_node_id") == "aiseek-main", f"HeavyCompute must route to aiseek-main, got {body}"


@register_test("R3-02-T1-03", "SPEC-R3-02", 1, "cluster", "BrowserRender (requires_browser=true) routes exclusively to worker with has_local_browser=true")
def _test_r3_02_t1_03(ctx: Any) -> None:
    profiles = {n["node_id"]: n for n in load_cluster_json("node_profiles.json")["nodes"]}
    tasks = {t["task_id"]: t for t in load_cluster_json("task_needs.json")["tasks"]}
    browser_task = tasks["browser_render_spa"]

    with MockOriginServer() as origin, MockCdpServer() as cdp:
        origin.add_route(
            "/spa",
            body="<html><body><div id='app'>Loading</div><script>document.getElementById('app').innerHTML='<h1>BrowserClusterOK</h1>';</script></body></html>",
        )
        cdp.link_origin(origin)
        with LocalCluster(bin_path=ctx.bin_path, root_dir=ctx.env.root / "browser_route") as cl:
            gw = cl.add_gateway("gw1", worker_ids=["w_browser", "w_nobrowser"], extra_args=["--mode", "server"])
            assert gw.cluster_addr is not None
            _add_profiled_worker(
                cl,
                "w_browser",
                gateways=[gw.cluster_addr],
                profile={**profiles["aiseek-main"], "node_id": "w_browser", "has_local_browser": True},
                extra_sections={"browser": {"remote": cdp.http_url}},
                extra_args=["--mode", "server"],
            )
            _add_profiled_worker(
                cl,
                "w_nobrowser",
                gateways=[gw.cluster_addr],
                profile={**profiles["aiseek-vps2"], "node_id": "w_nobrowser", "has_local_browser": False},
                extra_args=["--mode", "server"],
            )
            _patch_cluster_worker_hashes(cl)
            cl.start_all(wait=True, timeout=min(ctx.timeout, 15.0))

            cli = gw.client(timeout=min(ctx.timeout, 15.0))
            _wait_workers_registered(cl, cli, ["w_browser", "w_nobrowser"], timeout=min(ctx.timeout, 15.0))
            sched = assert_api_ok(cli.request("POST", "/v2/cluster/schedule", json_body={"task_need": browser_task, "dry_run": True}))
            assert sched.get("selected_node_id") == "w_browser"
            sc = cli.scrape(origin.url("/spa"), engine="browser", formats=["markdown"])
            assert "BrowserClusterOK" in assert_api_ok(sc)["data"]["markdown"]


@register_test("R3-02-T1-04", "SPEC-R3-02", 1, "cluster", "ISA preference (SHA_NI / AVX512F) weights selection toward ISA-capable worker")
def _test_r3_02_t1_04(ctx: Any) -> None:
    profiles = {n["node_id"]: n for n in load_cluster_json("node_profiles.json")["nodes"]}
    tasks = {t["task_id"]: t for t in load_cluster_json("task_needs.json")["tasks"]}
    sha_task = tasks["cpu_parse_sha_ni"]
    assert "colab-cpu-hm-amd" in sha_task["oracle"]["preferred_node_ids"]

    with LocalCluster(bin_path=ctx.bin_path, root_dir=ctx.env.root / "isa_pref") as cl:
        gw = cl.add_gateway("gw1", worker_ids=["w_plain", "w_sha"], extra_args=["--mode", "server"])
        assert gw.cluster_addr is not None
        _add_profiled_worker(
            cl,
            "w_plain",
            gateways=[gw.cluster_addr],
            profile={**profiles["colab-cpu-std-intel"], "node_id": "w_plain"},
            extra_args=["--mode", "server"],
        )
        _add_profiled_worker(
            cl,
            "w_sha",
            gateways=[gw.cluster_addr],
            profile={**profiles["colab-cpu-std-amd"], "node_id": "w_sha"},
            extra_args=["--mode", "server"],
        )
        _patch_cluster_worker_hashes(cl)
        cl.start_all(wait=True, timeout=min(ctx.timeout, 15.0))
        cli = gw.client(timeout=min(ctx.timeout, 15.0))
        _wait_workers_registered(cl, cli, ["w_plain", "w_sha"], timeout=min(ctx.timeout, 15.0))
        sched = assert_api_ok(cli.request("POST", "/v2/cluster/schedule", json_body={"task_need": sha_task, "dry_run": True}))
        assert sched.get("selected_node_id") == "w_sha", f"Expected SHA_NI worker w_sha, got {sched}"


@register_test("R3-02-T1-05", "SPEC-R3-02", 1, "cluster", "LightEdge workload is admitted to <1 GiB low-RTT edge node and completes cleanly")
def _test_r3_02_t1_05(ctx: Any) -> None:
    profiles = {n["node_id"]: n for n in load_cluster_json("node_profiles.json")["nodes"]}
    tasks = {t["task_id"]: t for t in load_cluster_json("task_needs.json")["tasks"]}
    light = tasks["light_edge_http"]
    assert "oracle-tokyo" in light["oracle"]["allowed_node_ids"]

    with MockOriginServer() as origin:
        origin.add_route("/edge", body="<html><body><h1>EdgeOK</h1></body></html>")
        with LocalCluster(bin_path=ctx.bin_path, root_dir=ctx.env.root / "light_edge") as cl:
            gw = cl.add_gateway("gw1", worker_ids=["oracle-tokyo"], extra_args=["--mode", "server"])
            assert gw.cluster_addr is not None
            _add_profiled_worker(
                cl,
                "oracle-tokyo",
                gateways=[gw.cluster_addr],
                profile=profiles["oracle-tokyo"],
                extra_args=["--mode", "server"],
            )
            _patch_cluster_worker_hashes(cl)
            cl.start_all(wait=True, timeout=min(ctx.timeout, 15.0))
            cli = gw.client(timeout=min(ctx.timeout, 15.0))
            _wait_workers_registered(cl, cli, ["oracle-tokyo"], timeout=min(ctx.timeout, 15.0))
            sched = assert_api_ok(cli.request("POST", "/v2/cluster/schedule", json_body={"task_need": light, "dry_run": True}))
            assert sched.get("selected_node_id") == "oracle-tokyo"
            sc = cli.scrape(origin.url("/edge"), formats=["markdown"])
            assert "EdgeOK" in assert_api_ok(sc)["data"]["markdown"]


@register_test("R3-02-T2-01", "SPEC-R3-02", 2, "cluster", "Fail-safe rejection when cluster has only <1 GiB edge nodes for GpuOcr / 4 GiB HeavyCompute")
def _test_r3_02_t2_01(ctx: Any) -> None:
    profiles = {n["node_id"]: n for n in load_cluster_json("node_profiles.json")["nodes"]}
    tasks = {t["task_id"]: t for t in load_cluster_json("task_needs.json")["tasks"]}
    gpu_task = tasks["gpu_ocr_pdf"]

    with LocalCluster(bin_path=ctx.bin_path, root_dir=ctx.env.root / "no_match") as cl:
        gw = cl.add_gateway("gw1", worker_ids=["aiseek-jp"], extra_args=["--mode", "server"])
        assert gw.cluster_addr is not None
        _add_profiled_worker(
            cl,
            "aiseek-jp",
            gateways=[gw.cluster_addr],
            profile=profiles["aiseek-jp"],
            extra_args=["--mode", "server"],
        )
        _patch_cluster_worker_hashes(cl)
        cl.start_all(wait=True, timeout=min(ctx.timeout, 15.0))
        cli = gw.client(timeout=min(ctx.timeout, 15.0))
        _wait_workers_registered(cl, cli, ["aiseek-jp"], timeout=min(ctx.timeout, 15.0))
        resp = cli.request("POST", "/v2/cluster/schedule", json_body={"task_need": gpu_task, "dry_run": True})
        assert resp.status in (422, 503), f"Expected 422/503 fail-safe rejection for unsatisfied GpuOcr, got {resp.status}: {resp.text[:300]}"
        assert cli.healthz().status == 200


@register_test("R3-02-T2-02", "SPEC-R3-02", 2, "cluster", "Dynamic avoidance stops routing HeavyCompute when node avail_ram_mb drops below min_ram_mb / 0.7")
def _test_r3_02_t2_02(ctx: Any) -> None:
    profiles = {n["node_id"]: n for n in load_cluster_json("node_profiles.json")["nodes"]}
    tasks = {t["task_id"]: t for t in load_cluster_json("task_needs.json")["tasks"]}
    heavy = tasks["heavy_compute_2g"]  # min_ram_mb=2048 -> needs avail_ram_mb >= 2926

    starved_profile = {**profiles["aiseek-vps2"], "node_id": "w_starved", "avail_ram_mb": 1200}
    healthy_profile = {**profiles["aiseek-main"], "node_id": "w_healthy", "avail_ram_mb": 12000}

    with LocalCluster(bin_path=ctx.bin_path, root_dir=ctx.env.root / "ram_drop") as cl:
        gw = cl.add_gateway("gw1", worker_ids=["w_starved", "w_healthy"], extra_args=["--mode", "server"])
        assert gw.cluster_addr is not None
        _add_profiled_worker(cl, "w_starved", gateways=[gw.cluster_addr], profile=starved_profile, extra_args=["--mode", "server"])
        _add_profiled_worker(cl, "w_healthy", gateways=[gw.cluster_addr], profile=healthy_profile, extra_args=["--mode", "server"])
        _patch_cluster_worker_hashes(cl)
        cl.start_all(wait=True, timeout=min(ctx.timeout, 15.0))

        cli = gw.client(timeout=min(ctx.timeout, 15.0))
        _wait_workers_registered(cl, cli, ["w_starved", "w_healthy"], timeout=min(ctx.timeout, 15.0))
        sched = assert_api_ok(cli.request("POST", "/v2/cluster/schedule", json_body={"task_need": heavy, "dry_run": True}))
        assert sched.get("selected_node_id") == "w_healthy", f"Must avoid starved node (avail=1200), got {sched}"


@register_test("R3-02-T2-03", "SPEC-R3-02", 2, "cluster", "Malformed/forged NodeCapabilities profiles are rejected and never scheduled")
def _test_r3_02_t2_03(ctx: Any) -> None:
    malformed = load_cluster_json("malformed_profiles.json")["cases"]
    rule = load_cluster_json("node_profiles.json")["admission_rule"]
    light = load_cluster_json("task_needs.json")["tasks"][0]
    for case in malformed:
        assert not _node_is_eligible(case["profile"], light, rule), f"Oracle failed to reject malformed case {case['case_id']}"

    with LocalCluster(bin_path=ctx.bin_path, root_dir=ctx.env.root / "malformed_reg") as cl:
        gw = cl.add_gateway("gw1", extra_args=["--mode", "server"])
        cl.start_all(wait=True, timeout=min(ctx.timeout, 15.0))
        cli = gw.client(timeout=min(ctx.timeout, 15.0))
        for case in malformed:
            resp = cli.request("POST", "/v2/cluster/nodes/validate", json_body=case["profile"])
            assert resp.status in (400, 422), (
                f"Malformed profile {case['case_id']} must be rejected with 400/422, got {resp.status}: {resp.text[:300]}"
            )


@register_test("R3-02-T2-04", "SPEC-R3-02", 2, "cluster", "Node failure reschedules HeavyCompute only to capable peer, never degrading to <1 GiB node")
def _test_r3_02_t2_04(ctx: Any) -> None:
    profiles = {n["node_id"]: n for n in load_cluster_json("node_profiles.json")["nodes"]}
    tasks = {t["task_id"]: t for t in load_cluster_json("task_needs.json")["tasks"]}
    heavy = tasks["heavy_compute_2g"]

    with LocalCluster(bin_path=ctx.bin_path, root_dir=ctx.env.root / "resched") as cl:
        gw = cl.add_gateway("gw1", worker_ids=["w_edge", "w_big1", "w_big2"], extra_args=["--mode", "server"])
        assert gw.cluster_addr is not None
        _add_profiled_worker(cl, "w_edge", gateways=[gw.cluster_addr], profile={**profiles["aiseek-jp"], "node_id": "w_edge"}, extra_args=["--mode", "server"])
        _add_profiled_worker(cl, "w_big1", gateways=[gw.cluster_addr], profile={**profiles["aiseek-main"], "node_id": "w_big1"}, extra_args=["--mode", "server"])
        _add_profiled_worker(cl, "w_big2", gateways=[gw.cluster_addr], profile={**profiles["aiseek-vps2"], "node_id": "w_big2"}, extra_args=["--mode", "server"])
        _patch_cluster_worker_hashes(cl)
        cl.start_all(wait=True, timeout=min(ctx.timeout, 15.0))

        cli = gw.client(timeout=min(ctx.timeout, 15.0))
        _wait_workers_registered(cl, cli, ["w_edge", "w_big1", "w_big2"], timeout=min(ctx.timeout, 15.0))
        pre = assert_api_ok(cli.request("POST", "/v2/cluster/schedule", json_body={"task_need": heavy, "dry_run": True}))
        assert pre.get("selected_node_id") in ("w_big1", "w_big2"), (
            f"Pre-kill HeavyCompute must select w_big1 or w_big2 (never w_edge), got {pre}"
        )
        killed_id = str(pre["selected_node_id"])
        expected_peer = "w_big2" if killed_id == "w_big1" else "w_big1"

        cl.kill_node(killed_id, signal.SIGKILL)
        _wait_worker_offline(cli, killed_id, timeout=min(ctx.timeout, 15.0))
        sched = assert_api_ok(cli.request("POST", "/v2/cluster/schedule", json_body={"task_need": heavy, "dry_run": True}))
        assert sched.get("selected_node_id") == expected_peer, (
            f"Expected reschedule to {expected_peer} (never w_edge or dead {killed_id}), got {sched}"
        )


@register_test("R3-02-T2-05", "SPEC-R3-02", 2, "cluster", "60 concurrent mixed WorkloadClass schedules preserve <1 GiB protection and bounded RSS")
def _test_r3_02_t2_05(ctx: Any) -> None:
    profiles = {n["node_id"]: n for n in load_cluster_json("node_profiles.json")["nodes"]}
    tasks = load_cluster_json("task_needs.json")["tasks"]
    # Pick 5 workload classes executable on CPU/Browser/Edge nodes (excluding GpuOcr when GPU=off under R4)
    cpu_mix = [t for t in tasks if not t["requires_gpu"]]

    with LocalCluster(bin_path=ctx.bin_path, root_dir=ctx.env.root / "mix_load") as cl:
        gw = cl.add_gateway("gw1", worker_ids=["oracle-tokyo", "aiseek-main"], extra_args=["--mode", "server"])
        assert gw.cluster_addr is not None
        _add_profiled_worker(cl, "oracle-tokyo", gateways=[gw.cluster_addr], profile=profiles["oracle-tokyo"], extra_args=["--mode", "server"])
        _add_profiled_worker(cl, "aiseek-main", gateways=[gw.cluster_addr], profile=profiles["aiseek-main"], extra_args=["--mode", "server"])
        _patch_cluster_worker_hashes(cl)
        cl.start_all(wait=True, timeout=min(ctx.timeout, 15.0))

        cli = gw.client(timeout=min(ctx.timeout, 15.0))
        _wait_workers_registered(cl, cli, ["oracle-tokyo", "aiseek-main"], timeout=min(ctx.timeout, 15.0))
        batch = [cpu_mix[i % len(cpu_mix)] for i in range(60)]

        def one(task_need: dict[str, Any]) -> tuple[dict[str, Any], str]:
            r = cli.request("POST", "/v2/cluster/schedule", json_body={"task_need": task_need, "dry_run": True})
            b = assert_api_ok(r)
            return task_need, str(b.get("selected_node_id", ""))

        with concurrent.futures.ThreadPoolExecutor(max_workers=12) as pool:
            assigned = list(pool.map(one, batch))

        for task_need, nid in assigned:
            wc = task_need["workload_class"]
            forbidden = set(task_need["oracle"].get("forbidden_node_ids", []))
            if wc in ("HeavyCompute", "BrowserRender") or "oracle-tokyo" in forbidden:
                assert nid != "oracle-tokyo", (
                    f"<1 GiB edge node received forbidden {task_need['task_id']} ({wc})"
                )
        assert gw.pid is not None
        st = proc_status(gw.pid)
        assert st["rss_bytes"] < 512 * 1024 * 1024


# ---------------------------------------------------------------------------
# SPEC-R3-03 — Docker Swarm & 3 Deployment Topologies (10 tests: 5 T1, 5 T2)
# ---------------------------------------------------------------------------

@register_test("R3-03-T1-01", "SPEC-R3-03", 1, "cluster", "docker/Dockerfile and scripts/docker-smoke.sh enforce non-root UID 10001, tini, lightpanda sha256, and /data")
def _test_r3_03_t1_01(ctx: Any) -> None:
    dockerfile = REPO_ROOT / "docker" / "Dockerfile"
    smoke = REPO_ROOT / "scripts" / "docker-smoke.sh"
    assert dockerfile.is_file(), f"Missing {dockerfile}"
    assert smoke.is_file(), f"Missing {smoke}"

    df_text = dockerfile.read_text(encoding="utf-8")
    for token in ("--uid 10001", "USER pagesift", "/usr/bin/tini", "PAGESIFT_DATA_DIR=/data", "VOLUME /data", "EXPOSE 3002", "--checksum=sha256:"):
        assert token in df_text, f"Missing expected Dockerfile directive {token!r}"

    smoke_text = smoke.read_text(encoding="utf-8")
    for token in ("id -u", "10001", "/healthz", "lightpanda", "SSRF_BLOCKED", "resuming job", "docker stop"):
        assert token in smoke_text, f"Missing expected docker-smoke.sh check {token!r}"

    if ctx.infra_live and docker_available():
        imgs = subprocess.run(
            ["docker", "images", "-q", "pagesift:dev"],
            capture_output=True,
            text=True,
            timeout=10.0,
            env=r4_env(),
        )
        if imgs.returncode == 0 and imgs.stdout.strip():
            uid_out = subprocess.run(
                ["docker", "run", "--rm", "--entrypoint", "id", "pagesift:dev", "-u"],
                capture_output=True,
                text=True,
                timeout=15.0,
                env=r4_env(),
            )
            assert uid_out.returncode == 0 and uid_out.stdout.strip() == "10001"


@register_test("R3-03-T1-02", "SPEC-R3-03", 1, "cluster", "Topology 1 (multi-server single adaptive program) config/scripts exist and LocalCluster routes scrape")
def _test_r3_03_t1_02(ctx: Any) -> None:
    topo1 = next(t for t in load_cluster_json("topologies_expected.json")["topologies"] if t["id"] == "topology_1_multi_server_single_adaptive")
    assert topo1["requires_heterogeneous_profile"] is True
    topo_files = _discover_topology_files("adaptive")
    assert topo_files, (
        "Missing Topology 1 multi-server single adaptive deployment script/config under deploy/, docker/, or scripts/"
    )
    matched_topo1 = False
    for p, txt in topo_files.items():
        _validate_script_syntax(p)
        active_low = _strip_hash_comments(txt).lower()
        has_server_mode = (
            "--mode server" in active_low
            or 'mode = "server"' in active_low
            or "pagesift_mode=server" in active_low
        )
        if has_server_mode and "gateway" in active_low and "worker" in active_low:
            matched_topo1 = True
            break
    assert matched_topo1, (
        "Topology 1 deploy file must define '--mode server' alongside 'gateway' and 'worker' in the same file"
    )

    with MockOriginServer() as origin:
        origin.add_route("/topo1", body="<html><body><h1>Topo1OK</h1></body></html>")
        with LocalCluster(bin_path=ctx.bin_path, root_dir=ctx.env.root / "topo1") as cl:
            gw = cl.add_gateway("gw1", worker_ids=["w1", "w2"])
            assert gw.cluster_addr is not None
            cl.add_worker("w1", gateways=[gw.cluster_addr])
            cl.add_worker("w2", gateways=[gw.cluster_addr])
            _patch_cluster_worker_hashes(cl)
            cl.start_all(wait=True, timeout=min(ctx.timeout, 15.0))
            cli = gw.client(timeout=min(ctx.timeout, 15.0))
            _wait_workers_in_metrics(cl, cli, ["w1", "w2"], timeout=min(ctx.timeout, 15.0))
            r = cli.scrape(origin.url("/topo1"))
            assert "Topo1OK" in assert_api_ok(r)["data"]["markdown"]


@register_test("R3-03-T1-03", "SPEC-R3-03", 1, "cluster", "Topology 2 (multi-server independent single instances) config/scripts exist and standalone pairs run isolated")
def _test_r3_03_t1_03(ctx: Any) -> None:
    topo_files = _discover_topology_files("standalone")
    assert topo_files, "Missing Topology 2 multi-server independent single-instance deployment script/config"
    matched_topo2 = False
    for p, txt in topo_files.items():
        _validate_script_syntax(p)
        active_low = _strip_hash_comments(txt).lower()
        if (
            "--mode standalone" in active_low
            or 'mode = "standalone"' in active_low
            or "pagesift_mode=standalone" in active_low
        ):
            matched_topo2 = True
            break
    assert matched_topo2, "Topology 2 deploy file must configure '--mode standalone'"

    with MockOriginServer() as origin:
        origin.add_route("/topo2", body="<html><body><h1>Topo2OK</h1></body></html>")
        with (
            ServeProcess(data_dir=ctx.env.root / "node_a", bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"], extra_args=["--mode", "standalone"]) as s1,
            ServeProcess(data_dir=ctx.env.root / "node_b", bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"], extra_args=["--mode", "standalone"]) as s2,
        ):
            assert "Topo2OK" in assert_api_ok(s1.client(timeout=10.0).scrape(origin.url("/topo2")))["data"]["markdown"]
            assert "Topo2OK" in assert_api_ok(s2.client(timeout=10.0).scrape(origin.url("/topo2")))["data"]["markdown"]


@register_test("R3-03-T1-04", "SPEC-R3-03", 1, "cluster", "Topology 3 (Docker Swarm docker/docker-stack.yml) passes compose_config_valid and defines constraints/volumes")
def _test_r3_03_t1_04(ctx: Any) -> None:
    stack_path = REPO_ROOT / "docker" / "docker-stack.yml"
    assert stack_path.is_file(), f"Missing Docker Swarm stack file: {stack_path}"
    ok, msg = compose_config_valid(stack_path)
    assert ok, f"docker/docker-stack.yml failed compose validation: {msg}"

    txt = stack_path.read_text(encoding="utf-8")
    low = txt.lower()
    for token in ("gateway", "worker", "/data", "overlay", "constraints", "memory"):
        assert token in low, f"docker/docker-stack.yml missing expected Swarm spec token {token!r}"


@register_test("R3-03-T1-05", "SPEC-R3-03", 1, "cluster", "Swarm volume persistence preserves in-flight crawl across restart and stack supports scaling")
def _test_r3_03_t1_05(ctx: Any) -> None:
    stack_path = REPO_ROOT / "docker" / "docker-stack.yml"
    assert stack_path.is_file(), f"Missing {stack_path}"
    stack_txt = stack_path.read_text(encoding="utf-8")
    assert "volumes:" in stack_txt and "/data" in stack_txt

    cfg = ctx.env.write_config({"server": {"host": "127.0.0.1", "persist_jobs": True}})
    with MockOriginServer() as origin:
        links = "".join(f'<a href="/p{i}">Page {i}</a>' for i in range(1, 5))
        origin.add_route("/root", body=f"<html><body><h1>Root</h1>{links}</body></html>")
        for i in range(1, 5):
            origin.add_route(f"/p{i}", body=f"<html><body><h1>P{i}</h1></body></html>", delay_ms=250)

        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            allow_cidrs=["127.0.0.0/8"],
        ) as srv:
            cli = srv.client(timeout=min(ctx.timeout, 15.0))
            start_r = assert_api_ok(cli.crawl(origin.url("/root"), limit=4, sitemap="skip", scrapeOptions={"engine": "http"}))
            job_id = start_r["id"]
            pre_deadline = time.monotonic() + 3.0
            while time.monotonic() < pre_deadline:
                st_pre = assert_api_ok(cli.job_status(job_id, kind="crawl"))
                if int(st_pre.get("completed", 0)) >= 1 or str(st_pre.get("status", "")).lower() == "completed":
                    break
                time.sleep(0.05)
            srv.restart(timeout=15.0)

            deadline = time.monotonic() + 15.0
            final_st: dict[str, Any] = {}
            while time.monotonic() < deadline:
                st_r = assert_api_ok(cli.job_status(job_id, kind="crawl"))
                final_st = st_r
                if str(st_r.get("status", "")).lower() == "completed":
                    break
                time.sleep(0.1)
            assert final_st.get("status") == "completed", f"Crawl did not resume & complete after restart: {final_st}"

    if ctx.infra_live and docker_swarm_active():
        sc_res = subprocess.run(
            ["docker", "stack", "services", "pagesift"],
            capture_output=True,
            text=True,
            timeout=10.0,
            env=r4_env(),
        )
        assert sc_res.returncode == 0


@register_test("R3-03-T2-01", "SPEC-R3-03", 2, "cluster", "Low-memory (512 MiB) edge constraint in docker-stack.yml + tight memory parse burst returns 200/429/503 without OOM")
def _test_r3_03_t2_01(ctx: Any) -> None:
    stack_path = REPO_ROOT / "docker" / "docker-stack.yml"
    assert stack_path.is_file(), f"Missing {stack_path}"
    stack_txt = stack_path.read_text(encoding="utf-8")
    assert re.search(r"(512m|512M|536870912)", stack_txt), "Expected 512M edge memory limit in docker/docker-stack.yml"

    pdf_b = fixture_bytes("docs/valid_2page.pdf")
    cfg = ctx.env.write_config({"fetch": {"max_body_mb": 2}})
    with ServeProcess(data_dir=ctx.env.data_dir, config_path=cfg, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=min(ctx.timeout, 15.0))
        with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
            resps = list(pool.map(lambda i: cli.parse_multipart(pdf_b, f"d{i}.pdf", content_type="application/pdf"), range(16)))
        for r in resps:
            assert r.status in (200, 429, 503), f"Unexpected status under memory burst: {r.status}"
        assert cli.healthz().status == 200


@register_test("R3-03-T2-02", "SPEC-R3-03", 2, "cluster", "Worker with missing token or invalid gateway config fails fast cleanly without corrupting data_dir")
def _test_r3_03_t2_02(ctx: Any) -> None:
    cfg = ctx.env.write_config(
        {
            "cluster": {
                "role": "worker",
                "id": "w-missing-tok",
                "gateways": [f"127.0.0.1:{reserve_tcp_port()}"],
            }
        }
    )
    res = ctx.env.run_cli(
        ["serve", "--role", "worker", "--data-dir", str(ctx.env.data_dir)],
        use_config=True,
        config_path=cfg,
        timeout=min(ctx.timeout, 10.0),
    )
    assert res.returncode != 0, "Worker missing token must exit non-zero"
    assert res.stderr.strip(), "Expected diagnostic error on stderr for missing worker token"


@register_test("R3-03-T2-03", "SPEC-R3-03", 2, "cluster", "Read-only /data directory (0o555) causes immediate startup failure rather than silent data loss")
def _test_r3_03_t2_03(ctx: Any) -> None:
    if os.geteuid() == 0:
        raise AssertionError("Cannot verify POSIX 0o555 read-only directory rejection as uid=0")
    ro_dir = ctx.env.root / "ro_data"
    ro_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(ro_dir, 0o555)
    try:
        port = reserve_tcp_port("127.0.0.1")
        res = ctx.env.run_cli(
            ["serve", "--host", "127.0.0.1", "--port", str(port), "--data-dir", str(ro_dir)],
            extra_env={"PAGESIFT_DATA_DIR": str(ro_dir)},
            timeout=min(ctx.timeout, 5.0),
        )
        assert res.returncode != 0, "Server must refuse to start with read-only data directory"
        err_low = res.stderr.lower()
        assert any(
            tok in err_low
            for tok in ("permission denied", "read-only", "readonly", "os error 13", "eacces", "erofs", "eperm")
        ), f"Expected permission/read-only error diagnostic, got: {res.stderr[:300]}"
    finally:
        os.chmod(ro_dir, 0o755)


@register_test("R3-03-T2-04", "SPEC-R3-03", 2, "cluster", "Worker disconnect/reconnect under fencing keeps Gateway healthy without duplicate corruption")
def _test_r3_03_t2_04(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/fence", body="<html><body><h1>FencedWorkerOK</h1></body></html>")
        with LocalCluster(bin_path=ctx.bin_path, root_dir=ctx.env.root / "worker_fence") as cl:
            gw = cl.add_gateway("gw1", fencing=True, worker_ids=["w1", "w2"])
            assert gw.cluster_addr is not None
            cl.add_worker("w1", gateways=[gw.cluster_addr])
            cl.add_worker("w2", gateways=[gw.cluster_addr])
            _patch_cluster_worker_hashes(cl)
            cl.start_all(wait=True, timeout=min(ctx.timeout, 15.0))

            cli = gw.client(timeout=min(ctx.timeout, 15.0))
            _wait_workers_in_metrics(cl, cli, ["w1", "w2"], timeout=min(ctx.timeout, 15.0))
            cl.kill_node("w1", signal.SIGKILL)
            r1 = None
            deadline = time.monotonic() + 10.0
            while time.monotonic() < deadline:
                r1 = cli.scrape(origin.url("/fence"), maxAge=0, timeout=3000)
                if r1.status == 200:
                    break
                time.sleep(0.2)
            assert r1 is not None and "FencedWorkerOK" in assert_api_ok(r1)["data"]["markdown"]

            cl.start_node("w1")
            _wait_workers_in_metrics(cl, cli, ["w1", "w2"], timeout=min(ctx.timeout, 15.0))
            r2 = cli.scrape(origin.url("/fence"), maxAge=0, timeout=5000)
            assert "FencedWorkerOK" in assert_api_ok(r2)["data"]["markdown"]
            assert cli.healthz().status == 200


@register_test("R3-03-T2-05", "SPEC-R3-03", 2, "cluster", "Zero-GPU container stack (no --gpus) and R4 CPU-only diagnose/parse succeed")
def _test_r3_03_t2_05(ctx: Any) -> None:
    stack_path = REPO_ROOT / "docker" / "docker-stack.yml"
    assert stack_path.is_file(), f"Missing {stack_path}"
    stack_txt = stack_path.read_text(encoding="utf-8")
    assert "--gpus" not in stack_txt and "nvidia" not in stack_txt.lower(), (
        "docker/docker-stack.yml must not require local NVIDIA/GPU runtime"
    )

    r_diag = ctx.env.run_cli(["diagnose", "--json"], timeout=min(ctx.timeout, 10.0))
    assert_cli_exit(r_diag, 0)
    assert_no_gpu_used(r_diag.stdout + "\n" + r_diag.stderr)

    pdf_b = fixture_bytes("docs/valid_2page.pdf")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        r_pdf = srv.client(timeout=min(ctx.timeout, 15.0)).parse_multipart(pdf_b, "cpu.pdf", content_type="application/pdf")
        body = assert_api_ok(r_pdf)
        assert body["data"]["metadata"]["numPages"] == 2


# ---------------------------------------------------------------------------
# SPEC-R3-04 — AISEEK 4 VPS + Instabox + Colab Validation (10 tests: 5 T1, 5 T2)
# ---------------------------------------------------------------------------

def _has_forbidden_low_ram_cargo(active_text: str) -> str | None:
    """Detect forbidden cargo build/test commands targeting <1 GiB hosts across lines or SSH blocks."""
    low_hosts = ("oracle-tokyo", "aiseek-jp")
    for line in _logical_lines(active_text):
        low = line.lower()
        if ("cargo build" in low or "cargo test" in low) and any(h in low for h in low_hosts):
            return line

    # Check multi-line SSH heredocs targeting <1 GiB hosts: ssh ... <host> <<EOF ... EOF
    heredoc_re = re.compile(
        r"\bssh\b[^\n]*\b(?:oracle-tokyo|aiseek-jp)\b[^\n]*<<-?\s*['\"]?([A-Za-z0-9_]+)['\"]?(.*?)^\s*\1\s*$",
        re.DOTALL | re.MULTILINE,
    )
    for m in heredoc_re.finditer(active_text):
        block = m.group(2).lower()
        if "cargo build" in block or "cargo test" in block:
            return m.group(0).splitlines()[0]

    # Check quoted multi-line SSH commands: ssh ... <host> "... cargo build ..."
    quoted_ssh_re = re.compile(
        r"\bssh\b[^\n]*\b(?:oracle-tokyo|aiseek-jp)\b[^\n]*([\"'])(.*?)\1",
        re.DOTALL,
    )
    for m in quoted_ssh_re.finditer(active_text):
        block = m.group(2).lower()
        if "cargo build" in block or "cargo test" in block:
            return m.group(0).splitlines()[0]

    return None


@register_test("R3-04-T1-01", "SPEC-R3-04", 1, "cluster", "AISEEK 4 VPS manifest & repo deploy scripts exclude <1 GiB builds (live SSH probes if --infra-live)")
def _test_r3_04_t1_01(ctx: Any) -> None:
    manifest = load_cluster_json("ssh_hosts_manifest.json")
    aiseek_hosts = [h for h in manifest["hosts"] if h["alias"] != "instabox"]
    assert {h["alias"] for h in aiseek_hosts} == {"aiseek-main", "aiseek-vps2", "oracle-tokyo", "aiseek-jp"}

    vps_files = _discover_vps_deploy_files()
    assert vps_files, "Missing dedicated VPS/AISEEK deploy scripts/configs under deploy/, docker/, or scripts/"

    covers_all_4 = False
    distributes_prebuilt = False
    for p, txt in vps_files.items():
        _validate_script_syntax(p)
        active = _strip_hash_comments(txt)
        active_low = active.lower()
        bad = _has_forbidden_low_ram_cargo(active)
        assert bad is None, f"Forbidden cargo build/test on <1 GiB node in {p.relative_to(REPO_ROOT)}: {bad}"
        if all(alias in active for alias in ("aiseek-main", "aiseek-vps2", "oracle-tokyo", "aiseek-jp")):
            covers_all_4 = True
        if any(tok in active_low for tok in ("scp", "rsync", "sftp", "docker save", "docker load")) and (
            "oracle-tokyo" in active or "aiseek-jp" in active
        ):
            distributes_prebuilt = True

    assert covers_all_4, (
        "Repo VPS deploy script/config must cover all 4 AISEEK hosts (aiseek-main, aiseek-vps2, oracle-tokyo, aiseek-jp) in a single artifact"
    )
    assert distributes_prebuilt, (
        "Repo VPS deploy script/config must distribute prebuilt binaries/images (scp/rsync/docker) to <1 GiB hosts"
    )

    if ctx.infra_live:
        for h in aiseek_hosts:
            cmd = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=8"]
            if h["force_ipv4"]:
                cmd.append("-4")
            cmd.extend([h["alias"], "nproc && awk '/MemTotal/ {print $2}' /proc/meminfo"])
            p = subprocess.run(cmd, capture_output=True, text=True, timeout=15.0, env=r4_env())
            assert p.returncode == 0, f"SSH probe failed for {h['alias']}: {p.stderr}"
            lines = [ln.strip() for ln in p.stdout.splitlines() if ln.strip()]
            assert len(lines) >= 2 and int(lines[0]) >= 1 and int(lines[1]) > 0


@register_test("R3-04-T1-02", "SPEC-R3-04", 1, "cluster", "Instabox SSH -p 2222 deploy/probe contract verified (live read-only probe if --infra-live)")
def _test_r3_04_t1_02(ctx: Any) -> None:
    manifest = load_cluster_json("ssh_hosts_manifest.json")
    ib = next(h for h in manifest["hosts"] if h["alias"] == "instabox")
    assert ib["port"] == 2222 and "ssh.instabox.sh" in ib["hostname"]

    vps_files = _discover_vps_deploy_files()
    assert vps_files, "Missing dedicated VPS/Instabox deploy scripts/configs under deploy/, docker/, or scripts/"

    matched_ib = False
    for p, txt in vps_files.items():
        _validate_script_syntax(p)
        active = _strip_hash_comments(txt)
        for line in _logical_lines(txt):
            if ("instabox" in line.lower() or "ssh.instabox.sh" in line.lower()) and re.search(
                r"(?:-p\s*2222|--port[=\s]+2222|\b2222\b)", line
            ):
                matched_ib = True
                break
        if matched_ib:
            break
        lines = active.splitlines()
        for idx, raw_line in enumerate(lines):
            if "instabox" in raw_line.lower() or "ssh.instabox.sh" in raw_line.lower():
                window = "\n".join(lines[max(0, idx - 3) : min(len(lines), idx + 8)])
                if re.search(r"(?:-p\s*2222|port\s*[:=\s]\s*2222|\b2222\b)", window, re.IGNORECASE):
                    matched_ib = True
                    break
        if matched_ib:
            break
    assert matched_ib, (
        "Repo VPS deploy scripts/configs must bind instabox / ssh.instabox.sh with port 2222 in the same file"
    )

    if ctx.infra_live:
        target = f"{ib['user']}@{ib['hostname']}"
        p = subprocess.run(
            ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=8", "-p", "2222", target, "uname -sm && nproc"],
            capture_output=True,
            text=True,
            timeout=15.0,
            env=r4_env(),
        )
        assert p.returncode == 0, f"Instabox SSH probe failed: {p.stderr}"


@register_test("R3-04-T1-03", "SPEC-R3-04", 1, "cluster", "Colab pool launcher enforces T4<=2, L4<=2, RETRIES=3, BACKOFF=6, and --config/-s isolation")
def _test_r3_04_t1_03(ctx: Any) -> None:
    policy = load_cluster_json("colab_pool_policy.json")
    assert policy["concurrency_limits"]["T4"] == 2 and policy["concurrency_limits"]["L4"] == 2

    colab_files = _find_colab_deploy_files()
    assert colab_files, "Missing dedicated Google Colab pool script(s) under deploy/ or scripts/"

    matched_policy = False
    for p, txt in colab_files.items():
        _validate_script_syntax(p)
        active = _strip_hash_comments(txt)
        if (
            "COLAB_CLI_ASSIGN_RETRIES" in active
            and "3" in active
            and "COLAB_CLI_RETRY_BACKOFF" in active
            and "6" in active
            and "--config" in active
            and re.search(r"""(?:^|[\s"',\[])(?:-s|--session)(?:$|[\s=,"'])""", active)
            and "T4" in active
            and "L4" in active
            and re.search(r"\b2\b", active)
        ):
            matched_policy = True

        env, fake_home, _pool_dir, log_path, state_path, net_trap_path = _make_mock_colab_shim(
            ctx.env.root / f"t1_03_{p.stem}",
            mode="normal",
        )
        dry_flag = _colab_script_dry_flag(p, env)
        if dry_flag is not None:
            res = _invoke_colab_script_sandboxed(p, dry_flag, env, timeout=min(ctx.timeout, 15.0))
            assert res.returncode == 0, f"{p.name} {dry_flag} failed: {res.stderr}"
            assert not net_trap_path.read_text(encoding="utf-8").strip(), "Network trap triggered during Colab sandbox run"
            assert not (fake_home / ".config" / "colab-cli" / "sessions.json").exists()
            calls = [json.loads(ln) for ln in log_path.read_text(encoding="utf-8").splitlines() if ln.strip()]
            if calls:
                new_calls = [c for c in calls if c.get("subcmd") == "new"]
                assert new_calls, f"Expected 'colab new' calls from {p.name} {dry_flag}"
                for c in calls:
                    assert c["env"]["COLAB_CLI_ASSIGN_RETRIES"] == "3"
                    assert c["env"]["COLAB_CLI_RETRY_BACKOFF"] == "6"
                    assert c["env"]["CUDA_VISIBLE_DEVICES"] == ""
                    assert c["env"]["PAGESIFT_GPU"] == "off"
                for c in new_calls:
                    assert c.get("config") and c.get("session"), f"colab new missing --config/-s: {c}"
                state = json.loads(state_path.read_text(encoding="utf-8"))
                t4_cnt = sum(1 for a in state["active"] if (a.get("gpu") or "").upper() == "T4")
                l4_cnt = sum(1 for a in state["active"] if (a.get("gpu") or "").upper() == "L4")
                assert t4_cnt <= 2 and l4_cnt <= 2, f"Colab GPU cap exceeded: T4={t4_cnt}, L4={l4_cnt}"

    assert matched_policy, (
        "Repo Colab pool script missing active RETRIES=3, BACKOFF=6, T4/L4 cap=2, --config, or -s contract"
    )

    if ctx.infra_live and shutil.which("colab"):
        for sub in ("sessions", "usage"):
            p = subprocess.run(
                ["colab", "--auth", "adc", sub],
                capture_output=True,
                text=True,
                timeout=15.0,
                env=r4_env(),
            )
            assert p.returncode == 0, f"colab {sub} failed: {p.stderr}"


@register_test("R3-04-T1-04", "SPEC-R3-04", 1, "cluster", "Multi-region heterogeneous simulation (Tokyo <1 GiB + Main + Colab L4) routes Compute/GPU away from Tokyo")
def _test_r3_04_t1_04(ctx: Any) -> None:
    profiles = {n["node_id"]: n for n in load_cluster_json("node_profiles.json")["nodes"]}
    tasks = {t["task_id"]: t for t in load_cluster_json("task_needs.json")["tasks"]}

    with MockOriginServer() as origin:
        origin.add_route("/global", body="<html><body><h1>GlobalCluster</h1></body></html>")
        with LocalCluster(bin_path=ctx.bin_path, root_dir=ctx.env.root / "multi_region") as cl:
            gw = cl.add_gateway("gw1", worker_ids=["oracle-tokyo", "aiseek-main", "colab-l4"], extra_args=["--mode", "server"])
            assert gw.cluster_addr is not None
            for nid in ("oracle-tokyo", "aiseek-main", "colab-l4"):
                _add_profiled_worker(cl, nid, gateways=[gw.cluster_addr], profile=profiles[nid], extra_args=["--mode", "server"])
            _patch_cluster_worker_hashes(cl)
            cl.start_all(wait=True, timeout=min(ctx.timeout, 15.0))

            cli = gw.client(timeout=min(ctx.timeout, 15.0))
            _wait_workers_registered(cl, cli, ["oracle-tokyo", "aiseek-main", "colab-l4"], timeout=min(ctx.timeout, 15.0))
            r_gpu = assert_api_ok(cli.request("POST", "/v2/cluster/schedule", json_body={"task_need": tasks["gpu_ocr_pdf"], "dry_run": True}))
            assert r_gpu.get("selected_node_id") == "colab-l4"
            r_heavy = assert_api_ok(cli.request("POST", "/v2/cluster/schedule", json_body={"task_need": tasks["heavy_compute_8g"], "dry_run": True}))
            assert r_heavy.get("selected_node_id") in ("aiseek-main", "colab-l4")
            r_edge = assert_api_ok(cli.request("POST", "/v2/cluster/schedule", json_body={"task_need": tasks["light_edge_http"], "dry_run": True}))
            assert r_edge.get("selected_node_id") in ("oracle-tokyo", "aiseek-main", "colab-l4")
            sc = cli.scrape(origin.url("/global"), formats=["markdown"])
            assert "GlobalCluster" in assert_api_ok(sc)["data"]["markdown"]


@register_test("R3-04-T1-05", "SPEC-R3-04", 1, "cluster", "Repo deployment artifacts cover all 3 topologies and distribute prebuilt binaries to <1 GiB hosts")
def _test_r3_04_t1_05(ctx: Any) -> None:
    expected_topos = load_cluster_json("topologies_expected.json")["topologies"]
    assert len(expected_topos) == 3
    stack_path = REPO_ROOT / "docker" / "docker-stack.yml"
    assert stack_path.is_file(), f"Missing {stack_path} for Topology 3"
    ok, msg = compose_config_valid(stack_path)
    assert ok, f"docker/docker-stack.yml invalid: {msg}"

    topo1_files = _discover_topology_files("adaptive")
    topo2_files = _discover_topology_files("standalone")
    vps_files = _discover_vps_deploy_files()
    assert topo1_files, "Missing Topology 1 (--mode server) deployment file"
    assert topo2_files, "Missing Topology 2 (--mode standalone) deployment file"
    assert vps_files, "Missing VPS deployment file for prebuilt distribution"

    has_topo1 = any(
        "--mode server" in _strip_hash_comments(t).lower()
        or 'mode = "server"' in _strip_hash_comments(t).lower()
        or "pagesift_mode=server" in _strip_hash_comments(t).lower()
        for t in topo1_files.values()
    )
    has_topo2 = any(
        "--mode standalone" in _strip_hash_comments(t).lower()
        or 'mode = "standalone"' in _strip_hash_comments(t).lower()
        or "pagesift_mode=standalone" in _strip_hash_comments(t).lower()
        for t in topo2_files.values()
    )
    has_prebuilt = any(
        any(tok in _strip_hash_comments(t).lower() for tok in ("scp", "rsync", "sftp", "docker"))
        and ("oracle-tokyo" in _strip_hash_comments(t) or "aiseek-jp" in _strip_hash_comments(t))
        for t in vps_files.values()
    )
    assert has_topo1, "Topology 1 file missing '--mode server'"
    assert has_topo2, "Topology 2 file missing '--mode standalone'"
    assert has_prebuilt, "VPS deploy artifacts must distribute prebuilt binaries/images to <1 GiB hosts"


@register_test("R3-04-T2-01", "SPEC-R3-04", 2, "cluster", "aiseek-jp (20.222.123.29) enforces IPv4-only AddressFamily inet / -4 in local SSH config and repo scripts")
def _test_r3_04_t2_01(ctx: Any) -> None:
    if shutil.which("ssh") is None:
        raise AssertionError("ssh binary not found on host")
    ssh_g = subprocess.run(
        ["ssh", "-G", "aiseek-jp"],
        capture_output=True,
        text=True,
        timeout=5.0,
        env=r4_env(),
    )
    assert ssh_g.returncode == 0, f"ssh -G aiseek-jp failed: {ssh_g.stderr}"
    kv = {}
    for line in ssh_g.stdout.splitlines():
        parts = line.strip().split(None, 1)
        if len(parts) == 2:
            kv[parts[0].lower()] = parts[1].strip()
    assert kv.get("hostname") == "20.222.123.29", f"Unexpected aiseek-jp hostname: {kv.get('hostname')}"
    assert kv.get("addressfamily") == "inet", f"aiseek-jp must enforce AddressFamily inet, got {kv.get('addressfamily')}"

    vps_files = _discover_vps_deploy_files()
    assert vps_files, "Missing dedicated VPS deploy scripts/configs under deploy/, docker/, or scripts/"

    ipv4_flag_re = re.compile(r'(?:(?<=^)|(?<=[\s"\'=,(\[]))-4(?=$|[\s"\',;\)\]])')
    addr_family_re = re.compile(
        r"(?:addressfamily\s*[=\s]\s*inet\b|force_ipv4\s*[:=]\s*true|ipv4_only\s*[:=]\s*true)",
        re.IGNORECASE,
    )
    jp_matched = False
    for p, txt in vps_files.items():
        _validate_script_syntax(p)
        for line in _logical_lines(txt):
            if ("aiseek-jp" in line or "20.222.123.29" in line) and (
                ipv4_flag_re.search(line) or addr_family_re.search(line)
            ):
                jp_matched = True
                break
        if jp_matched:
            break
        active_lines = _strip_hash_comments(txt).splitlines()
        for idx, raw_line in enumerate(active_lines):
            if "aiseek-jp" in raw_line or "20.222.123.29" in raw_line:
                block = "\n".join(active_lines[max(0, idx - 3) : min(len(active_lines), idx + 8)])
                if ipv4_flag_re.search(block) or addr_family_re.search(block):
                    jp_matched = True
                    break
        if jp_matched:
            break

    assert jp_matched, (
        "Repo VPS deploy scripts/configs must bind aiseek-jp (20.222.123.29) with '-4' or AddressFamily inet in the same command/block"
    )

    if ctx.infra_live:
        p = subprocess.run(
            ["ssh", "-4", "-o", "BatchMode=yes", "-o", "ConnectTimeout=8", "aiseek-jp", "true"],
            capture_output=True,
            text=True,
            timeout=12.0,
            env=r4_env(),
        )
        assert p.returncode == 0, f"ssh -4 aiseek-jp failed: {p.stderr}"


@register_test("R3-04-T2-02", "SPEC-R3-04", 2, "cluster", "oracle-tokyo (952M) and aiseek-jp (836M) 100% block HeavyCompute/GpuOcr/BrowserRender & >0.7*avail RAM")
def _test_r3_04_t2_02(ctx: Any) -> None:
    profiles = {n["node_id"]: n for n in load_cluster_json("node_profiles.json")["nodes"]}
    rule = load_cluster_json("node_profiles.json")["admission_rule"]
    tasks = load_cluster_json("task_needs.json")["tasks"]

    for edge_id in ("oracle-tokyo", "aiseek-jp"):
        node = profiles[edge_id]
        for t in tasks:
            eligible = _node_is_eligible(node, t, rule)
            if t["workload_class"] in ("HeavyCompute", "GpuOcr", "BrowserRender"):
                assert not eligible, f"Oracle allowed {t['workload_class']} on {edge_id}"
            if t["min_ram_mb"] > node["avail_ram_mb"] * rule["max_avail_ram_ratio"]:
                assert not eligible, f"Oracle allowed over-RAM task {t['task_id']} on {edge_id}"

    # Verify live cluster scheduler enforces the same hard guardrail against oracle-tokyo & aiseek-jp
    with LocalCluster(bin_path=ctx.bin_path, root_dir=ctx.env.root / "vps_guard") as cl:
        gw = cl.add_gateway("gw1", worker_ids=["oracle-tokyo", "aiseek-jp"], extra_args=["--mode", "server"])
        assert gw.cluster_addr is not None
        for edge_id in ("oracle-tokyo", "aiseek-jp"):
            _add_profiled_worker(cl, edge_id, gateways=[gw.cluster_addr], profile=profiles[edge_id], extra_args=["--mode", "server"])
        _patch_cluster_worker_hashes(cl)
        cl.start_all(wait=True, timeout=min(ctx.timeout, 15.0))

        cli = gw.client(timeout=min(ctx.timeout, 15.0))
        _wait_workers_registered(cl, cli, ["oracle-tokyo", "aiseek-jp"], timeout=min(ctx.timeout, 15.0))
        for t in tasks:
            if t["workload_class"] in ("HeavyCompute", "GpuOcr", "BrowserRender"):
                r = cli.request("POST", "/v2/cluster/schedule", json_body={"task_need": t, "dry_run": True})
                assert r.status in (422, 503), f"<1 GiB only cluster must reject {t['task_id']}, got {r.status}: {r.text[:250]}"


@register_test("R3-04-T2-03", "SPEC-R3-04", 2, "cluster", "Colab HTTP 412 enforces T4<=2 / L4<=2 cap and falls back across GPU/CPU-HM pools")
def _test_r3_04_t2_03(ctx: Any) -> None:
    policy = load_cluster_json("colab_pool_policy.json")
    limits = policy["concurrency_limits"]
    assert limits["T4"] == 2 and limits["L4"] == 2
    assert policy["simulated_responses"]["http_412_t4_third"]["status"] == 412

    colab_files = _find_colab_deploy_files()
    assert colab_files, "Missing dedicated Google Colab pool script(s) under deploy/ or scripts/"

    matched_412 = False
    for p, txt in colab_files.items():
        _validate_script_syntax(p)
        active = _strip_hash_comments(txt)
        active_low = active.lower()
        has_412 = "412" in active
        has_caps = "T4" in active and "L4" in active and re.search(r"\b2\b", active) is not None
        has_fallback = any(tok in active_low for tok in ("high-mem", "high_mem", "cpu-hm", "cpu_hm", "fallback"))
        if has_412 and has_caps and has_fallback:
            matched_412 = True

        env_a, _, _, log_a, state_a, trap_a = _make_mock_colab_shim(
            ctx.env.root / f"t2_03_a_{p.stem}",
            mode="force_412_t4",
            initial_active=[
                {"session": "t4-1", "gpu": "T4", "high_mem": False, "config": "t4-1.json"},
                {"session": "t4-2", "gpu": "T4", "high_mem": False, "config": "t4-2.json"},
            ],
        )
        dry_flag = _colab_script_dry_flag(p, env_a)
        if dry_flag is not None:
            _invoke_colab_script_sandboxed(p, dry_flag, env_a, timeout=min(ctx.timeout, 15.0))
            assert not trap_a.read_text(encoding="utf-8").strip(), "Network trap triggered during 412 test"
            calls_a = [json.loads(ln) for ln in log_a.read_text(encoding="utf-8").splitlines() if ln.strip()]
            if calls_a:
                t4_news = [c for c in calls_a if c.get("subcmd") == "new" and (c.get("gpu") or "").upper() == "T4"]
                assert len(t4_news) <= 2, f"{p.name} retried T4 excessively after 412: {len(t4_news)}"
                state = json.loads(state_a.read_text(encoding="utf-8"))
                t4_cnt = sum(1 for a in state["active"] if (a.get("gpu") or "").upper() == "T4")
                l4_cnt = sum(1 for a in state["active"] if (a.get("gpu") or "").upper() == "L4")
                assert t4_cnt <= 2 and l4_cnt <= 2

            env_b, _, _, log_b, state_b, trap_b = _make_mock_colab_shim(
                ctx.env.root / f"t2_03_b_{p.stem}",
                mode="force_412_both_gpu",
                initial_active=[
                    {"session": "t4-1", "gpu": "T4", "high_mem": False, "config": "t4-1.json"},
                    {"session": "t4-2", "gpu": "T4", "high_mem": False, "config": "t4-2.json"},
                    {"session": "l4-1", "gpu": "L4", "high_mem": False, "config": "l4-1.json"},
                    {"session": "l4-2", "gpu": "L4", "high_mem": False, "config": "l4-2.json"},
                ],
            )
            _invoke_colab_script_sandboxed(p, dry_flag, env_b, timeout=min(ctx.timeout, 15.0))
            assert not trap_b.read_text(encoding="utf-8").strip()
            state_both = json.loads(state_b.read_text(encoding="utf-8"))
            assert sum(1 for a in state_both["active"] if (a.get("gpu") or "").upper() == "T4") <= 2
            assert sum(1 for a in state_both["active"] if (a.get("gpu") or "").upper() == "L4") <= 2

    assert matched_412, (
        "Repo Colab pool script(s) must handle HTTP 412 with T4<=2 / L4<=2 caps and cross-pool fallback"
    )


@register_test("R3-04-T2-04", "SPEC-R3-04", 2, "cluster", "Colab fast ~0.7s 503 enters cooldown & reuses sessions while ~30.7s 503 retries up to 3 times")
def _test_r3_04_t2_04(ctx: Any) -> None:
    policy = load_cluster_json("colab_pool_policy.json")
    cp = policy["cooldown_policy"]
    assert cp["fast_503_max_elapsed_ms"] <= 1500
    assert policy["env_vars"]["COLAB_CLI_ASSIGN_RETRIES"] == "3"
    assert policy["env_vars"]["COLAB_CLI_RETRY_BACKOFF"] == "6"

    colab_files = _find_colab_deploy_files()
    assert colab_files, "Missing dedicated Google Colab pool script(s) under deploy/ or scripts/"

    matched_503 = False
    for p, txt in colab_files.items():
        _validate_script_syntax(p)
        active = _strip_hash_comments(txt)
        active_low = active.lower()
        if (
            "503" in active
            and "cooldown" in active_low
            and "COLAB_CLI_ASSIGN_RETRIES" in active
            and "COLAB_CLI_RETRY_BACKOFF" in active
            and any(tok in active_low for tok in ("1.5", "1500", "0.7", "2.0", "elapsed", "duration", "reuse"))
        ):
            matched_503 = True

        env, _, _, log_path, state_path, trap_path = _make_mock_colab_shim(
            ctx.env.root / f"t2_04_{p.stem}",
            mode="fast_503",
            initial_active=[
                {"session": "t4-1", "gpu": "T4", "high_mem": False, "config": "t4-1.json"},
                {"session": "l4-1", "gpu": "L4", "high_mem": False, "config": "l4-1.json"},
            ],
        )
        dry_flag = _colab_script_dry_flag(p, env)
        if dry_flag is not None:
            t0 = time.monotonic()
            _invoke_colab_script_sandboxed(p, dry_flag, env, timeout=min(ctx.timeout, 15.0))
            elapsed = time.monotonic() - t0
            assert elapsed < 15.0, f"{p.name} stalled on fast 503 instead of entering cooldown ({elapsed:.2f}s)"
            assert not trap_path.read_text(encoding="utf-8").strip()
            calls = [json.loads(ln) for ln in log_path.read_text(encoding="utf-8").splitlines() if ln.strip()]
            if calls:
                stop_calls = [c for c in calls if c.get("subcmd") in ("stop", "rm")]
                assert not stop_calls, f"Fast 503 cooldown must reuse active sessions, not stop them: {stop_calls}"
                state = json.loads(state_path.read_text(encoding="utf-8"))
                assert len(state["active"]) == 2

    assert matched_503, (
        "Repo Colab pool script(s) must handle 503 fast cooldown (reuse sessions) and cold-start COLAB_CLI_ASSIGN_RETRIES=3"
    )


@register_test("R3-04-T2-05", "SPEC-R3-04", 2, "cluster", "Concurrent per-node --config <tmp>/<node>.json + -s <node> state isolation has zero JSON corruption")
def _test_r3_04_t2_05(ctx: Any) -> None:
    policy = load_cluster_json("colab_pool_policy.json")
    assert policy["isolation_policy"]["require_per_node_config"] is True

    colab_files = _find_colab_deploy_files()
    assert colab_files, "Missing dedicated Google Colab pool script(s) under deploy/ or scripts/"
    for p in colab_files:
        _validate_script_syntax(p)
    _check_colab_command_isolation(colab_files)

    for p in colab_files:
        env, fake_home, pool_dir, log_path, state_path, trap_path = _make_mock_colab_shim(
            ctx.env.root / f"t2_05_{p.stem}",
            mode="normal",
        )
        dry_flag = _colab_script_dry_flag(p, env)
        if dry_flag is not None:
            res = _invoke_colab_script_sandboxed(p, dry_flag, env, timeout=min(ctx.timeout, 15.0))
            assert res.returncode == 0, f"{p.name} {dry_flag} failed: {res.stderr}"
            assert not trap_path.read_text(encoding="utf-8").strip(), "Network trap triggered during isolation test"
            shared_default = fake_home / ".config" / "colab-cli" / "sessions.json"
            assert not shared_default.exists(), f"Script wrote shared default sessions.json: {shared_default}"

            state = json.loads(state_path.read_text(encoding="utf-8"))
            assert state["used_shared_default"] is False, "Script invoked colab new without --config"
            assert state["config_collision"] is False, "Script reused a single --config across distinct sessions"

            calls = [json.loads(ln) for ln in log_path.read_text(encoding="utf-8").splitlines() if ln.strip()]
            new_calls = [c for c in calls if c.get("subcmd") == "new"]
            if new_calls:
                cfg_by_session: dict[str, str] = {}
                for c in new_calls:
                    cfg = c.get("config")
                    sess = c.get("session")
                    assert cfg and sess, f"colab new call missing --config or -s: {c}"
                    assert Path(cfg).resolve().is_relative_to(ctx.env.root.resolve()), (
                        f"--config escaped sandbox root: {cfg}"
                    )
                    if sess in cfg_by_session:
                        assert cfg_by_session[sess] == cfg
                    cfg_by_session[sess] = cfg
                assert len(set(cfg_by_session.values())) == len(cfg_by_session), (
                    f"Per-node --config collision detected: {cfg_by_session}"
                )
            for json_file in sorted(pool_dir.glob("*.json")):
                parsed = json.loads(json_file.read_text(encoding="utf-8"))
                assert isinstance(parsed, dict) and parsed.get("session")

    if ctx.infra_live and shutil.which("colab"):
        live_pool_dir = ctx.env.root / "colab-live-ro"
        live_pool_dir.mkdir(parents=True, exist_ok=True)
        node_names = ["l4-1", "l4-2", "t4-1", "t4-2"]

        def run_ro_colab(name: str) -> int:
            p = subprocess.run(
                ["colab", "--auth", "adc", "--config", str(live_pool_dir / f"{name}.json"), "sessions"],
                capture_output=True,
                text=True,
                timeout=15.0,
                env=r4_env(),
            )
            return p.returncode

        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            rcs = list(pool.map(run_ro_colab, node_names))
        assert all(rc == 0 for rc in rcs), f"Concurrent isolated colab sessions returned non-zero: {rcs}"
