"""R4 hardware isolation, binary/SDK locators, TOML writer, and temp lifecycle."""

from __future__ import annotations

import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable, Mapping, Sequence

REPO_ROOT = Path(__file__).resolve().parents[2]


@dataclass(frozen=True)
class BinaryPaths:
    pagesift: Path
    node_bin: str | None
    py_venv_python: Path | None
    ffi_lib: Path | None


@dataclass(frozen=True)
class CliResult:
    returncode: int
    stdout: str
    stderr: str
    duration_ms: float


def locate_binary(explicit: str | Path | None = None) -> Path:
    """Locate the pagesift binary: explicit -> PAGESIFT_BIN -> target/{quick,release-fast,release}/pagesift."""
    candidates: list[Path] = []
    if explicit is not None:
        p = Path(explicit)
        if not p.is_absolute():
            p = (REPO_ROOT / p).resolve()
        if p.is_file() and os.access(p, os.X_OK):
            return p
        raise FileNotFoundError(f"Explicit pagesift binary not found or not executable: {explicit}")

    env_bin = os.environ.get("PAGESIFT_BIN", "").strip()
    if env_bin:
        p = Path(env_bin)
        if p.is_file() and os.access(p, os.X_OK):
            return p
        raise FileNotFoundError(f"PAGESIFT_BIN not found or not executable: {env_bin}")

    for profile in ("quick", "release-fast", "release", "debug"):
        candidates.append(REPO_ROOT / "target" / profile / "pagesift")

    for p in candidates:
        if p.is_file() and os.access(p, os.X_OK):
            return p

    tried = ", ".join(str(c) for c in candidates)
    raise FileNotFoundError(f"Could not locate pagesift binary; checked: {tried}")


def locate_ffi_lib() -> Path | None:
    """Locate libpagesift.so: PAGESIFT_FFI_LIB -> target/{quick,release-fast,release,debug}/libpagesift.so."""
    env_lib = os.environ.get("PAGESIFT_FFI_LIB", "").strip()
    if env_lib:
        p = Path(env_lib)
        return p if p.is_file() else None

    for profile in ("quick", "release-fast", "release", "debug"):
        p = REPO_ROOT / "target" / profile / "libpagesift.so"
        if p.is_file():
            return p
    return None


def locate_node_bin() -> str | None:
    """Locate node executable from NODE_BIN or PATH."""
    env_node = os.environ.get("NODE_BIN", "").strip()
    if env_node and Path(env_node).is_file():
        return env_node
    found = shutil.which("node")
    if found:
        return found
    nvm_dir = Path.home() / ".nvm" / "versions" / "node"
    if nvm_dir.is_dir():
        versions = sorted(nvm_dir.iterdir(), reverse=True)
        for v in versions:
            candidate = v / "bin" / "node"
            if candidate.is_file() and os.access(candidate, os.X_OK):
                return str(candidate)
    return None


def locate_py_venv_python() -> Path | None:
    """Locate benchmarks/venv/bin/python if present, else None."""
    p = REPO_ROOT / "benchmarks" / "venv" / "bin" / "python"
    if p.exists() and os.access(p, os.X_OK):
        return p
    return None


def discover_binaries(explicit_bin: str | Path | None = None) -> BinaryPaths:
    return BinaryPaths(
        pagesift=locate_binary(explicit_bin),
        node_bin=locate_node_bin(),
        py_venv_python=locate_py_venv_python(),
        ffi_lib=locate_ffi_lib(),
    )


def r4_env(
    base_env: Mapping[str, str] | None = None,
    *,
    data_dir: Path | str | None = None,
    config_path: Path | str | None = None,
    extra: Mapping[str, str] | None = None,
) -> dict[str, str]:
    """Build subprocess environment enforcing R4 (no local GPU) and config/data isolation."""
    env = dict(os.environ if base_env is None else base_env)

    # Remove host-level overrides unless explicitly passed to this helper.
    if data_dir is None:
        env.pop("PAGESIFT_DATA_DIR", None)
    else:
        env["PAGESIFT_DATA_DIR"] = str(data_dir)

    if extra:
        for k, v in extra.items():
            env[str(k)] = str(v)

    # Unconditional R4 & isolation enforcement (cannot be overridden by base_env/extra).
    env["CUDA_VISIBLE_DEVICES"] = ""
    env["PAGESIFT_GPU"] = "off"
    env["PAGESIFT_CONFIG"] = str(config_path) if config_path else ""
    env["PYTHONNOUSERSITE"] = "1"
    return env


def _toml_key(key: str) -> str:
    if key and all(c.isalnum() or c in "_-" for c in key):
        return key
    escaped = key.replace("\\", "\\\\").replace('"', '\\"')
    return f'"{escaped}"'


def _toml_value(val: Any) -> str:
    if isinstance(val, bool):
        return "true" if val else "false"
    if isinstance(val, int):
        return str(val)
    if isinstance(val, float):
        return repr(val)
    if isinstance(val, Path):
        return _toml_value(str(val))
    if isinstance(val, str):
        escaped = (
            val.replace("\\", "\\\\")
            .replace('"', '\\"')
            .replace("\n", "\\n")
            .replace("\r", "\\r")
            .replace("\t", "\\t")
        )
        return f'"{escaped}"'
    if isinstance(val, (list, tuple)):
        items = ", ".join(_toml_value(v) for v in val)
        return f"[{items}]"
    if isinstance(val, dict):
        pairs = ", ".join(f"{_toml_key(str(k))} = {_toml_value(v)}" for k, v in val.items() if v is not None)
        return f"{{ {pairs} }}"
    raise TypeError(f"Unsupported TOML value type: {type(val)!r}")


def _emit_toml_table(lines: list[str], prefix: list[str], table: Mapping[str, Any]) -> None:
    scalars: list[tuple[str, Any]] = []
    subtables: list[tuple[str, Mapping[str, Any]]] = []
    array_tables: list[tuple[str, list[Mapping[str, Any]]]] = []

    for key, val in table.items():
        if val is None:
            continue
        k = str(key)
        if isinstance(val, Mapping):
            subtables.append((k, val))
        elif isinstance(val, list) and val and all(isinstance(item, Mapping) for item in val):
            array_tables.append((k, val))
        else:
            scalars.append((k, val))

    if prefix and (scalars or (not subtables and not array_tables)):
        header = ".".join(_toml_key(p) for p in prefix)
        lines.append(f"[{header}]")

    for k, v in scalars:
        lines.append(f"{_toml_key(k)} = {_toml_value(v)}")

    if scalars and (subtables or array_tables):
        lines.append("")

    for k, sub in subtables:
        if lines and lines[-1] != "":
            lines.append("")
        _emit_toml_table(lines, [*prefix, k], sub)

    for k, arr in array_tables:
        header = ".".join(_toml_key(p) for p in [*prefix, k])
        for item in arr:
            if lines and lines[-1] != "":
                lines.append("")
            lines.append(f"[[{header}]]")
            _emit_toml_array_item(lines, [*prefix, k], item)


def _emit_toml_array_item(lines: list[str], prefix: list[str], table: Mapping[str, Any]) -> None:
    scalars: list[tuple[str, Any]] = []
    subtables: list[tuple[str, Mapping[str, Any]]] = []
    for key, val in table.items():
        if val is None:
            continue
        k = str(key)
        if isinstance(val, Mapping):
            subtables.append((k, val))
        else:
            scalars.append((k, val))
    for k, v in scalars:
        lines.append(f"{_toml_key(k)} = {_toml_value(v)}")
    for k, sub in subtables:
        if lines and lines[-1] != "":
            lines.append("")
        _emit_toml_table(lines, [*prefix, k], sub)


def write_toml_config(path: str | Path, sections: Mapping[str, Any]) -> Path:
    """Serialize a nested Python dict to a TOML config file using stdlib only."""
    out_path = Path(path)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    lines: list[str] = []
    _emit_toml_table(lines, [], sections)
    content = "\n".join(lines).rstrip() + "\n"
    out_path.write_text(content, encoding="utf-8")
    return out_path


def reserve_tcp_port(host: str = "127.0.0.1") -> int:
    """Reserve an ephemeral TCP port on loopback and release it immediately."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind((host, 0))
        return int(sock.getsockname()[1])


def proc_status(pid: int) -> dict[str, int]:
    """Parse /proc/<pid>/status for Threads, VmRSS, and VmHWM (returns KiB & bytes)."""
    status_path = Path(f"/proc/{pid}/status")
    text = status_path.read_text(encoding="utf-8", errors="replace")
    threads = 0
    vm_rss_kib = 0
    vm_hwm_kib = 0
    for line in text.splitlines():
        if line.startswith("Threads:"):
            threads = int(line.split(":", 1)[1].strip())
        elif line.startswith("VmRSS:"):
            parts = line.split(":", 1)[1].strip().split()
            if parts:
                vm_rss_kib = int(parts[0])
        elif line.startswith("VmHWM:"):
            parts = line.split(":", 1)[1].strip().split()
            if parts:
                vm_hwm_kib = int(parts[0])
    rss_bytes = vm_rss_kib * 1024
    hwm_bytes = vm_hwm_kib * 1024
    return {
        "threads": threads,
        "rss_bytes": rss_bytes,
        "hwm_bytes": hwm_bytes,
        "vm_rss_kib": vm_rss_kib,
        "vm_hwm_kib": vm_hwm_kib,
        "vm_rss_bytes": rss_bytes,
        "vm_hwm_bytes": hwm_bytes,
        "Threads": threads,
        "VmRSS": rss_bytes,
        "VmHWM": hwm_bytes,
    }


def terminate_process(proc: subprocess.Popen[Any], grace_secs: float = 5.0) -> None:
    """Gracefully terminate a subprocess, escalating to SIGKILL if needed."""
    if proc.poll() is not None:
        return
    try:
        proc.terminate()
        proc.wait(timeout=grace_secs)
    except subprocess.TimeoutExpired:
        try:
            proc.kill()
            proc.wait(timeout=3.0)
        except Exception:
            pass
    except Exception:
        pass


class IsolatedEnv:
    """Isolated per-test temp workspace with guaranteed cleanup and R4 GPU guard."""

    def __init__(self, bin_path: str | Path | None = None, prefix: str = "ps_e2e_") -> None:
        self._bin_override = bin_path
        self._prefix = prefix
        self._tmpdir: tempfile.TemporaryDirectory[str] | None = None
        self._procs: list[subprocess.Popen[Any]] = []
        self._cleanups: list[Callable[[], None]] = []
        self.root: Path = Path()
        self.data_dir: Path = Path()
        self.store_dir: Path = Path()
        self.config_path: Path = Path()

    def __enter__(self) -> IsolatedEnv:
        self._tmpdir = tempfile.TemporaryDirectory(prefix=self._prefix)
        self.root = Path(self._tmpdir.name)
        self.data_dir = self.root / "data"
        self.data_dir.mkdir(parents=True, exist_ok=True)
        self.store_dir = self.data_dir / "store"
        self.config_path = self.root / "pagesift.toml"
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        for fn in reversed(self._cleanups):
            try:
                fn()
            except Exception:
                pass
        for proc in reversed(self._procs):
            terminate_process(proc)
        self._procs.clear()
        self._cleanups.clear()
        if self._tmpdir is not None:
            try:
                self._tmpdir.cleanup()
            except Exception:
                pass
            self._tmpdir = None

    def register_process(self, proc: subprocess.Popen[Any]) -> subprocess.Popen[Any]:
        self._procs.append(proc)
        return proc

    def register_cleanup(self, fn: Callable[[], None]) -> None:
        self._cleanups.append(fn)

    def write_config(self, sections: Mapping[str, Any], path: Path | None = None) -> Path:
        target = path if path is not None else self.config_path
        return write_toml_config(target, sections)

    def env(
        self,
        *,
        use_config: bool = False,
        config_path: Path | None = None,
        extra_env: Mapping[str, str] | None = None,
    ) -> dict[str, str]:
        cfg = config_path if config_path is not None else (self.config_path if use_config else None)
        return r4_env(
            data_dir=self.data_dir,
            config_path=cfg,
            extra=extra_env,
        )

    def run_cli(
        self,
        args: Sequence[str],
        *,
        stdin_bytes: bytes | None = None,
        timeout: float = 60.0,
        use_config: bool = False,
        config_path: Path | None = None,
        extra_env: Mapping[str, str] | None = None,
        bin_path: str | Path | None = None,
        cwd: Path | str | None = None,
    ) -> CliResult:
        binary = locate_binary(bin_path or self._bin_override)
        cmd = [str(binary), *[str(a) for a in args]]
        env = self.env(use_config=use_config, config_path=config_path, extra_env=extra_env)
        work_cwd = str(cwd) if cwd is not None else str(REPO_ROOT)

        t0 = time.monotonic()
        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE if stdin_bytes is not None else subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            cwd=work_cwd,
        )
        try:
            out_b, err_b = proc.communicate(input=stdin_bytes, timeout=timeout)
        except subprocess.TimeoutExpired:
            try:
                proc.send_signal(signal.SIGKILL)
            except Exception:
                proc.kill()
            out_b, err_b = proc.communicate()
            duration_ms = (time.monotonic() - t0) * 1000.0
            raise TimeoutError(
                f"CLI command timed out after {timeout}s: {' '.join(cmd)}\n"
                f"stdout={out_b.decode('utf-8', 'replace')[:500]}\n"
                f"stderr={err_b.decode('utf-8', 'replace')[:500]}"
            )
        duration_ms = (time.monotonic() - t0) * 1000.0
        return CliResult(
            returncode=int(proc.returncode),
            stdout=out_b.decode("utf-8", "replace"),
            stderr=err_b.decode("utf-8", "replace"),
            duration_ms=duration_ms,
        )
