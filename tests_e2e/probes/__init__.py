"""Uniform subprocess helpers for invoking Python, Node.js, and C FFI probes."""

from __future__ import annotations

import json
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Mapping

from harness.env import REPO_ROOT, locate_node_bin, locate_py_venv_python, r4_env

PROBES_DIR = Path(__file__).resolve().parent


@dataclass(frozen=True)
class ProbeResponse:
    returncode: int
    ok: bool
    binding: str
    version: str | None
    result: Any
    error_type: str | None
    error_code: str | None
    error_message: str | None
    raw_stdout: str
    raw_stderr: str
    payload: dict[str, Any]


def _invoke_probe(
    cmd: list[str],
    request: dict[str, Any],
    *,
    timeout: float = 60.0,
    extra_env: Mapping[str, str] | None = None,
) -> ProbeResponse:
    env = r4_env(extra=extra_env)
    stdin_bytes = json.dumps(request, ensure_ascii=False).encode("utf-8")
    proc = subprocess.run(
        cmd,
        input=stdin_bytes,
        capture_output=True,
        env=env,
        cwd=str(REPO_ROOT),
        timeout=timeout,
    )
    stdout = proc.stdout.decode("utf-8", "replace").strip()
    stderr = proc.stderr.decode("utf-8", "replace").strip()
    if not stdout:
        raise AssertionError(
            f"Probe {cmd} produced empty stdout (rc={proc.returncode}, stderr={stderr[:500]})"
        )
    last_line = stdout.splitlines()[-1]
    try:
        payload = json.loads(last_line)
    except Exception as exc:
        raise AssertionError(
            f"Probe {cmd} emitted invalid JSON (rc={proc.returncode}): {last_line[:400]!r} ({exc})"
        ) from exc

    return ProbeResponse(
        returncode=int(proc.returncode),
        ok=bool(payload.get("ok")),
        binding=str(payload.get("binding", "")),
        version=payload.get("version"),
        result=payload.get("result"),
        error_type=payload.get("error_type"),
        error_code=payload.get("error_code"),
        error_message=payload.get("error_message"),
        raw_stdout=stdout,
        raw_stderr=stderr,
        payload=payload,
    )


def run_py_probe(
    op: str,
    *,
    config: dict[str, Any] | None = None,
    args: dict[str, Any] | None = None,
    timeout: float = 60.0,
    extra_env: Mapping[str, str] | None = None,
) -> ProbeResponse:
    py_bin = locate_py_venv_python()
    if py_bin is None:
        raise AssertionError("Python SDK venv not found at benchmarks/venv/bin/python")
    return _invoke_probe(
        [str(py_bin), str(PROBES_DIR / "py_sdk_probe.py")],
        {"op": op, "config": config or {}, "args": args or {}},
        timeout=timeout,
        extra_env=extra_env,
    )


def run_node_probe(
    op: str,
    *,
    config: dict[str, Any] | None = None,
    args: dict[str, Any] | None = None,
    timeout: float = 60.0,
    extra_env: Mapping[str, str] | None = None,
) -> ProbeResponse:
    node_bin = locate_node_bin()
    if node_bin is None:
        raise AssertionError("Node.js binary not found on PATH or nvm")
    return _invoke_probe(
        [node_bin, str(PROBES_DIR / "node_sdk_probe.mjs")],
        {"op": op, "config": config, "args": args or {}},
        timeout=timeout,
        extra_env=extra_env,
    )


def run_ffi_probe(
    op: str,
    *,
    config: dict[str, Any] | None = None,
    args: dict[str, Any] | None = None,
    timeout: float = 60.0,
    extra_env: Mapping[str, str] | None = None,
) -> ProbeResponse:
    return _invoke_probe(
        [sys.executable, "-I", str(PROBES_DIR / "ffi_probe.py")],
        {"op": op, "config": config, "args": args or {}},
        timeout=timeout,
        extra_env=extra_env,
    )
