"""Multi-node local cluster orchestrator, /proc observers, and Docker/Swarm helpers."""

from __future__ import annotations

import copy
import http.client
import os
import shutil
import signal
import struct
import subprocess
import tempfile
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Mapping

from .api_client import ApiClient
from .env import (
    REPO_ROOT,
    locate_binary,
    proc_status,
    r4_env,
    reserve_tcp_port,
    terminate_process,
    write_toml_config,
)

# --- Pure Python stdlib BLAKE3 (for [[cluster.workers]] token_hash) ---

_BLAKE3_IV = (
    0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A,
    0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19,
)
_MSG_PERM = (2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8)
_CHUNK_START = 1 << 0
_CHUNK_END = 1 << 1
_PARENT = 1 << 2
_ROOT = 1 << 3
_DERIVE_KEY_CONTEXT = 1 << 5
_DERIVE_KEY_MATERIAL = 1 << 6
_MASK32 = 0xFFFFFFFF
CLUSTER_TOKEN_CONTEXT = "pagesift-cluster 2026-11 worker token v1"


def _rotr32(x: int, n: int) -> int:
    return ((x >> n) | (x << (32 - n))) & _MASK32


def _g(state: list[int], a: int, b: int, c: int, d: int, mx: int, my: int) -> None:
    state[a] = (state[a] + state[b] + mx) & _MASK32
    state[d] = _rotr32(state[d] ^ state[a], 16)
    state[c] = (state[c] + state[d]) & _MASK32
    state[b] = _rotr32(state[b] ^ state[c], 12)
    state[a] = (state[a] + state[b] + my) & _MASK32
    state[d] = _rotr32(state[d] ^ state[a], 8)
    state[c] = (state[c] + state[d]) & _MASK32
    state[b] = _rotr32(state[b] ^ state[c], 7)


def _compress(
    chaining_value: list[int],
    block_words: list[int],
    counter: int,
    block_len: int,
    flags: int,
) -> list[int]:
    state = [
        chaining_value[0], chaining_value[1], chaining_value[2], chaining_value[3],
        chaining_value[4], chaining_value[5], chaining_value[6], chaining_value[7],
        _BLAKE3_IV[0], _BLAKE3_IV[1], _BLAKE3_IV[2], _BLAKE3_IV[3],
        counter & _MASK32, (counter >> 32) & _MASK32, block_len, flags,
    ]
    m = list(block_words)
    for rnd in range(7):
        _g(state, 0, 4, 8, 12, m[0], m[1])
        _g(state, 1, 5, 9, 13, m[2], m[3])
        _g(state, 2, 6, 10, 14, m[4], m[5])
        _g(state, 3, 7, 11, 15, m[6], m[7])
        _g(state, 0, 5, 10, 15, m[8], m[9])
        _g(state, 1, 6, 11, 12, m[10], m[11])
        _g(state, 2, 7, 8, 13, m[12], m[13])
        _g(state, 3, 4, 9, 14, m[14], m[15])
        if rnd < 6:
            m = [m[p] for p in _MSG_PERM]
    for i in range(8):
        state[i] ^= state[i + 8]
        state[i + 8] ^= chaining_value[i]
    return state


def _words_from_bytes(block: bytes) -> list[int]:
    padded = block.ljust(64, b"\x00")
    return list(struct.unpack("<16I", padded))


def _blake3_raw(
    data: bytes,
    *,
    iv: tuple[int, ...] = _BLAKE3_IV,
    mode_flags: int = 0,
) -> bytes:
    """Compute raw 256-bit BLAKE3 digest using Python stdlib only."""
    chunk_size = 1024
    cv_stack: list[list[int]] = []

    def compress_chunk(chunk: bytes, chunk_counter: int) -> tuple[list[int], list[int], int, int]:
        cv = list(iv)
        blocks = [chunk[i : i + 64] for i in range(0, len(chunk), 64)] or [b""]
        last_words: list[int] = []
        last_len = 0
        last_flags = 0
        for idx, blk in enumerate(blocks):
            flags = mode_flags
            if idx == 0:
                flags |= _CHUNK_START
            if idx == len(blocks) - 1:
                flags |= _CHUNK_END
            words = _words_from_bytes(blk)
            if idx == len(blocks) - 1:
                last_words = words
                last_len = len(blk)
                last_flags = flags
                break
            cv = _compress(cv, words, chunk_counter, len(blk), flags)[:8]
        return cv, last_words, last_len, last_flags

    total_chunks = max(1, (len(data) + chunk_size - 1) // chunk_size)
    for c_idx in range(total_chunks):
        chunk = data[c_idx * chunk_size : (c_idx + 1) * chunk_size]
        cv, last_words, last_len, last_flags = compress_chunk(chunk, c_idx)
        is_last = c_idx == total_chunks - 1
        if is_last and not cv_stack:
            out_words = _compress(cv, last_words, c_idx, last_len, last_flags | _ROOT)[:8]
            return struct.pack("<8I", *out_words)

        node_cv = _compress(cv, last_words, c_idx, last_len, last_flags)[:8]
        total = c_idx + 1
        while (total & 1) == 0:
            left_cv = cv_stack.pop()
            parent_words = left_cv + node_cv
            if is_last and not cv_stack:
                out_words = _compress(list(iv), parent_words, 0, 64, _PARENT | _ROOT | mode_flags)[:8]
                return struct.pack("<8I", *out_words)
            node_cv = _compress(list(iv), parent_words, 0, 64, _PARENT | mode_flags)[:8]
            total >>= 1
        cv_stack.append(node_cv)

    while len(cv_stack) > 1:
        right = cv_stack.pop()
        left = cv_stack.pop()
        parent_words = left + right
        if not cv_stack:
            out_words = _compress(list(iv), parent_words, 0, 64, _PARENT | _ROOT | mode_flags)[:8]
            return struct.pack("<8I", *out_words)
        cv_stack.append(_compress(list(iv), parent_words, 0, 64, _PARENT | mode_flags)[:8])

    raise AssertionError("unreachable")


def blake3_hex(data: bytes) -> str:
    """Compute standard 256-bit BLAKE3 hex digest using Python stdlib only."""
    return _blake3_raw(data).hex()


def blake3_derive_key_hex(context: str, material: bytes) -> str:
    """Compute BLAKE3 derive_key(context, material) 256-bit hex digest using Python stdlib only."""
    ctx_digest = _blake3_raw(
        context.encode("utf-8"),
        iv=_BLAKE3_IV,
        mode_flags=_DERIVE_KEY_CONTEXT,
    )
    ctx_words = struct.unpack("<8I", ctx_digest)
    return _blake3_raw(material, iv=ctx_words, mode_flags=_DERIVE_KEY_MATERIAL).hex()


def listening_ports(pid: int) -> list[int]:
    """Return TCP listening ports owned by `pid` via /proc/<pid>/fd + /proc/net/tcp{,6}."""
    fd_dir = Path(f"/proc/{pid}/fd")
    if not fd_dir.is_dir():
        return []
    socket_inodes: set[str] = set()
    try:
        for entry in fd_dir.iterdir():
            try:
                target = os.readlink(entry)
            except OSError:
                continue
            if target.startswith("socket:[") and target.endswith("]"):
                socket_inodes.add(target[8:-1])
    except OSError:
        return []

    if not socket_inodes:
        return []

    ports: set[int] = set()
    for proc_net in (Path(f"/proc/{pid}/net/tcp"), Path(f"/proc/{pid}/net/tcp6")):
        if not proc_net.is_file():
            continue
        try:
            lines = proc_net.read_text(encoding="utf-8", errors="replace").splitlines()[1:]
        except OSError:
            continue
        for line in lines:
            cols = line.split()
            if len(cols) < 10:
                continue
            local_addr = cols[1]
            state = cols[3]
            inode = cols[9]
            if state == "0A" and inode in socket_inodes and ":" in local_addr:
                port_hex = local_addr.rsplit(":", 1)[1]
                try:
                    ports.add(int(port_hex, 16))
                except ValueError:
                    pass
    return sorted(ports)


@dataclass
class ClusterNode:
    node_id: str
    role: str  # gateway | standby | worker | standalone
    http_port: int | None
    cluster_port: int | None
    data_dir: Path
    config_path: Path
    token: str | None = None
    allow_cidrs: list[str] = field(default_factory=list)
    extra_args: list[str] = field(default_factory=list)
    extra_env: dict[str, str] = field(default_factory=dict)
    proc: subprocess.Popen[bytes] | None = None
    stderr_lines: list[str] = field(default_factory=list)
    _lock: threading.Lock = field(default_factory=threading.Lock, repr=False)

    @property
    def base_url(self) -> str | None:
        if self.http_port is None:
            return None
        return f"http://127.0.0.1:{self.http_port}"

    @property
    def cluster_addr(self) -> str | None:
        if self.cluster_port is None:
            return None
        return f"127.0.0.1:{self.cluster_port}"

    @property
    def pid(self) -> int | None:
        return self.proc.pid if self.proc is not None else None

    @property
    def stderr_text(self) -> str:
        with self._lock:
            return "\n".join(self.stderr_lines)

    def client(self, *, api_key: str | None = None, timeout: float = 30.0) -> ApiClient:
        if self.base_url is None:
            raise RuntimeError(f"Node {self.node_id!r} ({self.role}) has no HTTP port")
        return ApiClient(self.base_url, api_key=api_key, timeout=timeout)


def _deep_merge_dict(dst: dict[str, Any], src: Mapping[str, Any]) -> dict[str, Any]:
    for k, v in src.items():
        existing = dst.get(k)
        if isinstance(v, Mapping) and isinstance(existing, Mapping):
            merged_child = dict(existing)
            _deep_merge_dict(merged_child, v)
            dst[k] = merged_child
        else:
            dst[k] = copy.deepcopy(v)
    return dst


class LocalCluster:
    """Multi-port local process orchestrator for gateway/standby/worker topologies on 127.0.0.1."""

    def __init__(
        self,
        *,
        bin_path: str | Path | None = None,
        root_dir: Path | None = None,
        allow_cidrs: list[str] | None = None,
    ) -> None:
        self._bin_path = bin_path
        self._allow_cidrs = list(allow_cidrs or ["127.0.0.0/8"])
        self._tmpdir: tempfile.TemporaryDirectory[str] | None = None
        if root_dir is None:
            self._tmpdir = tempfile.TemporaryDirectory(prefix="ps_cluster_")
            self.root = Path(self._tmpdir.name)
        else:
            self.root = Path(root_dir)
            self.root.mkdir(parents=True, exist_ok=True)
        self.nodes: dict[str, ClusterNode] = {}
        self._worker_tokens: dict[str, str] = {}

    def __enter__(self) -> LocalCluster:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.stop_all()
        if self._tmpdir is not None:
            try:
                self._tmpdir.cleanup()
            except Exception:
                pass
            self._tmpdir = None

    def register_token(self, node_id: str, token: str | None = None) -> str:
        tok = token or f"tok-{node_id}-{os.urandom(8).hex()}"
        self._worker_tokens[node_id] = tok
        return tok

    def add_gateway(
        self,
        node_id: str = "gw1",
        *,
        http_port: int = 0,
        cluster_port: int = 0,
        standby_id: str | None = None,
        fencing: bool = True,
        journal: bool = True,
        worker_ids: list[str] | None = None,
        extra_sections: Mapping[str, Any] | None = None,
        extra_args: list[str] | None = None,
        extra_env: Mapping[str, str] | None = None,
    ) -> ClusterNode:
        hp = http_port if http_port > 0 else reserve_tcp_port("127.0.0.1")
        cp = cluster_port if cluster_port > 0 else reserve_tcp_port("127.0.0.1")
        node_dir = self.root / node_id
        data_dir = node_dir / "data"
        data_dir.mkdir(parents=True, exist_ok=True)
        cfg_path = node_dir / "pagesift.toml"

        reg_ids = list(worker_ids or [])
        if standby_id and standby_id not in reg_ids:
            reg_ids.append(standby_id)
        workers_cfg = []
        for wid in reg_ids:
            tok = self.register_token(wid, self._worker_tokens.get(wid))
            workers_cfg.append({"id": wid, "token_hash": blake3_derive_key_hex(CLUSTER_TOKEN_CONTEXT, tok.encode("utf-8"))})

        cluster_sec: dict[str, Any] = {
            "role": "gateway",
            "listen": f"127.0.0.1:{cp}",
            "h2c": True,
            "journal": journal,
            "fencing": fencing,
        }
        if standby_id:
            cluster_sec["standby"] = standby_id
        if workers_cfg:
            cluster_sec["workers"] = workers_cfg

        sections: dict[str, Any] = {
            "server": {"host": "127.0.0.1", "port": hp},
            "cluster": cluster_sec,
        }
        if extra_sections:
            _deep_merge_dict(sections, extra_sections)
        write_toml_config(cfg_path, sections)

        node = ClusterNode(
            node_id=node_id,
            role="gateway",
            http_port=hp,
            cluster_port=cp,
            data_dir=data_dir,
            config_path=cfg_path,
            allow_cidrs=list(self._allow_cidrs),
            extra_args=list(extra_args or []),
            extra_env=dict(extra_env or {}),
        )
        self.nodes[node_id] = node
        return node

    def add_standby(
        self,
        node_id: str = "standby1",
        *,
        primary_addr: str,
        http_port: int = 0,
        cluster_port: int = 0,
        takeover: str = "auto",
        worker_ids: list[str] | None = None,
        extra_sections: Mapping[str, Any] | None = None,
        extra_args: list[str] | None = None,
        extra_env: Mapping[str, str] | None = None,
    ) -> ClusterNode:
        hp = http_port if http_port > 0 else reserve_tcp_port("127.0.0.1")
        cp = cluster_port if cluster_port > 0 else reserve_tcp_port("127.0.0.1")
        node_dir = self.root / node_id
        data_dir = node_dir / "data"
        data_dir.mkdir(parents=True, exist_ok=True)
        cfg_path = node_dir / "pagesift.toml"

        tok = self.register_token(node_id, self._worker_tokens.get(node_id))
        workers_cfg = []
        for wid in list(worker_ids or []):
            wtok = self.register_token(wid, self._worker_tokens.get(wid))
            workers_cfg.append({"id": wid, "token_hash": blake3_derive_key_hex(CLUSTER_TOKEN_CONTEXT, wtok.encode("utf-8"))})

        cluster_sec: dict[str, Any] = {
            "role": "standby",
            "id": node_id,
            "token": tok,
            "primary": primary_addr,
            "listen": f"127.0.0.1:{cp}",
            "takeover": takeover,
            "h2c": True,
        }
        if workers_cfg:
            cluster_sec["workers"] = workers_cfg

        sections: dict[str, Any] = {
            "server": {"host": "127.0.0.1", "port": hp},
            "cluster": cluster_sec,
        }
        if extra_sections:
            _deep_merge_dict(sections, extra_sections)
        write_toml_config(cfg_path, sections)

        node = ClusterNode(
            node_id=node_id,
            role="standby",
            http_port=hp,
            cluster_port=cp,
            data_dir=data_dir,
            config_path=cfg_path,
            token=tok,
            allow_cidrs=list(self._allow_cidrs),
            extra_args=list(extra_args or []),
            extra_env=dict(extra_env or {}),
        )
        self.nodes[node_id] = node
        return node

    def add_worker(
        self,
        node_id: str,
        *,
        gateways: list[str],
        extra_sections: Mapping[str, Any] | None = None,
        extra_args: list[str] | None = None,
        extra_env: Mapping[str, str] | None = None,
    ) -> ClusterNode:
        node_dir = self.root / node_id
        data_dir = node_dir / "data"
        data_dir.mkdir(parents=True, exist_ok=True)
        cfg_path = node_dir / "pagesift.toml"

        tok = self.register_token(node_id, self._worker_tokens.get(node_id))
        sections: dict[str, Any] = {
            "cluster": {
                "role": "worker",
                "id": node_id,
                "token": tok,
                "gateways": list(gateways),
                "h2c": True,
            }
        }
        if extra_sections:
            _deep_merge_dict(sections, extra_sections)
        write_toml_config(cfg_path, sections)

        node = ClusterNode(
            node_id=node_id,
            role="worker",
            http_port=None,
            cluster_port=None,
            data_dir=data_dir,
            config_path=cfg_path,
            token=tok,
            allow_cidrs=list(self._allow_cidrs),
            extra_args=list(extra_args or []),
            extra_env=dict(extra_env or {}),
        )
        self.nodes[node_id] = node
        return node

    def start_node(self, node_id: str) -> ClusterNode:
        node = self.nodes[node_id]
        if node.proc is not None and node.proc.poll() is None:
            return node
        binary = locate_binary(self._bin_path)
        cmd = [str(binary), "serve", "--data-dir", str(node.data_dir), "--role", node.role]
        if node.http_port is not None:
            cmd.extend(["--host", "127.0.0.1", "--port", str(node.http_port)])
        for cidr in node.allow_cidrs:
            cmd.extend(["--allow-cidr", cidr])
        cmd.extend(node.extra_args)

        env = r4_env(
            data_dir=node.data_dir,
            config_path=node.config_path,
            extra=node.extra_env,
        )
        with node._lock:
            node.stderr_lines.clear()
        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            cwd=str(REPO_ROOT),
        )
        node.proc = proc

        def drain(stream: Any) -> None:
            if stream is None:
                return
            for line in iter(stream.readline, b""):
                with node._lock:
                    node.stderr_lines.append(line.decode("utf-8", "replace").rstrip("\r\n"))

        threading.Thread(target=drain, args=(proc.stderr,), daemon=True).start()
        threading.Thread(target=drain, args=(proc.stdout,), daemon=True).start()
        return node

    def start_all(self, *, wait: bool = True, timeout: float = 20.0) -> None:
        # Start gateways first, then standbys, then workers.
        order = {"gateway": 0, "standalone": 1, "standby": 2, "worker": 3}
        for node in sorted(self.nodes.values(), key=lambda n: order.get(n.role, 9)):
            self.start_node(node.node_id)
        if wait:
            self.wait_ready(timeout=timeout)

    def wait_ready(self, timeout: float = 20.0) -> None:
        deadline = time.monotonic() + timeout
        for node in self.nodes.values():
            if node.role not in ("gateway", "standalone"):
                continue
            assert node.http_port is not None
            while time.monotonic() < deadline:
                if node.proc is not None and node.proc.poll() is not None:
                    raise RuntimeError(
                        f"Cluster node {node.node_id!r} exited early ({node.proc.returncode}): {node.stderr_text}"
                    )
                try:
                    conn = http.client.HTTPConnection("127.0.0.1", node.http_port, timeout=1.0)
                    conn.request("GET", "/healthz")
                    resp = conn.getresponse()
                    body = resp.read().decode("utf-8", "replace").strip()
                    conn.close()
                    if resp.status == 200 and body == "ok":
                        break
                except OSError:
                    pass
                time.sleep(0.05)
            else:
                raise TimeoutError(
                    f"Cluster node {node.node_id!r} did not become healthy in {timeout}s: {node.stderr_text}"
                )

    def kill_node(self, node_id: str, sig: int = signal.SIGTERM) -> None:
        node = self.nodes[node_id]
        if node.proc is None or node.proc.poll() is not None:
            return
        if sig == signal.SIGTERM:
            terminate_process(node.proc)
        else:
            node.proc.send_signal(sig)
            try:
                node.proc.wait(timeout=5.0)
            except subprocess.TimeoutExpired:
                node.proc.kill()
                node.proc.wait(timeout=3.0)
        node.proc = None

    def restart_node(self, node_id: str, *, wait: bool = True, timeout: float = 20.0) -> ClusterNode:
        self.kill_node(node_id)
        node = self.start_node(node_id)
        if wait and node.role in ("gateway", "standalone"):
            self.wait_ready(timeout=timeout)
        return node

    def stop_all(self) -> None:
        for nid in list(self.nodes.keys()):
            try:
                self.kill_node(nid)
            except Exception:
                pass

    def sample_proc(self, node_id: str) -> dict[str, int]:
        node = self.nodes[node_id]
        if node.proc is None or node.proc.poll() is not None:
            raise RuntimeError(f"Node {node_id!r} is not running")
        return proc_status(node.proc.pid)

    def node_listening_ports(self, node_id: str) -> list[int]:
        node = self.nodes[node_id]
        if node.proc is None or node.proc.poll() is not None:
            raise RuntimeError(f"Node {node_id!r} is not running")
        return listening_ports(node.proc.pid)


def docker_available() -> bool:
    """Return True iff `docker` CLI is present and daemon is reachable."""
    if not shutil.which("docker"):
        return False
    try:
        res = subprocess.run(
            ["docker", "info", "--format", "{{.ServerVersion}}"],
            capture_output=True,
            text=True,
            timeout=5.0,
            env=r4_env(),
        )
        return res.returncode == 0
    except Exception:
        return False


def docker_swarm_active() -> bool:
    """Return True iff local Docker Swarm state is active."""
    if not shutil.which("docker"):
        return False
    try:
        res = subprocess.run(
            ["docker", "info", "--format", "{{.Swarm.LocalNodeState}}"],
            capture_output=True,
            text=True,
            timeout=5.0,
            env=r4_env(),
        )
        return res.returncode == 0 and res.stdout.strip().lower() == "active"
    except Exception:
        return False


def compose_config_valid(path: str | Path) -> tuple[bool, str]:
    """Validate a Docker Compose / Stack YAML file using `docker compose -f <path> config`."""
    p = Path(path)
    if not p.is_file():
        return False, f"Compose file does not exist: {p}"
    if not shutil.which("docker"):
        return False, "docker CLI not installed"
    try:
        res = subprocess.run(
            ["docker", "compose", "-f", str(p), "config", "--quiet"],
            capture_output=True,
            text=True,
            timeout=15.0,
            env=r4_env(),
            cwd=str(REPO_ROOT),
        )
        if res.returncode == 0:
            return True, "ok"
        return False, (res.stderr or res.stdout).strip()
    except Exception as exc:
        return False, str(exc)
