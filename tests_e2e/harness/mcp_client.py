"""MCP stdio and Streamable HTTP (/mcp) JSON-RPC 2.0 clients for E2E tests."""

from __future__ import annotations

import base64
import http.client
import json
import queue
import subprocess
import threading
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Mapping

from .env import (
    REPO_ROOT,
    locate_binary,
    r4_env,
    reserve_tcp_port,
    terminate_process,
)


@dataclass(frozen=True)
class McpHttpResponse:
    status: int
    headers: dict[str, str]
    raw_bytes: bytes
    json_body: Any
    text: str


class McpStdioClient:
    """Manages a `pagesift mcp stdio` subprocess and speaks newline-delimited JSON-RPC 2.0."""

    def __init__(
        self,
        *,
        bin_path: str | Path | None = None,
        data_dir: Path | str | None = None,
        config_path: Path | str | None = None,
        extra_env: Mapping[str, str] | None = None,
        extra_args: list[str] | None = None,
    ) -> None:
        self._bin_path = bin_path
        self._data_dir = data_dir
        self._config_path = config_path
        self._extra_env = extra_env
        self._extra_args = list(extra_args or [])
        self._proc: subprocess.Popen[bytes] | None = None
        self._out_q: queue.Queue[bytes | None] = queue.Queue()
        self._stderr_lines: list[str] = []
        self._stderr_lock = threading.Lock()
        self._req_id: int = 0
        self._protocol_version: str = "2025-11-25"

    def start(self) -> McpStdioClient:
        if self._proc is not None:
            return self
        binary = locate_binary(self._bin_path)
        cmd = [str(binary), "mcp", "stdio", *self._extra_args]
        env = r4_env(
            data_dir=self._data_dir,
            config_path=self._config_path,
            extra=self._extra_env,
        )
        self._proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            cwd=str(REPO_ROOT),
        )
        threading.Thread(target=self._read_stdout, daemon=True).start()
        threading.Thread(target=self._read_stderr, daemon=True).start()
        return self

    def _read_stdout(self) -> None:
        assert self._proc is not None and self._proc.stdout is not None
        try:
            for line in iter(self._proc.stdout.readline, b""):
                self._out_q.put(line)
        finally:
            self._out_q.put(None)

    def _read_stderr(self) -> None:
        assert self._proc is not None and self._proc.stderr is not None
        for line in iter(self._proc.stderr.readline, b""):
            with self._stderr_lock:
                self._stderr_lines.append(line.decode("utf-8", "replace").rstrip("\r\n"))

    @property
    def pid(self) -> int | None:
        return self._proc.pid if self._proc is not None else None

    @property
    def stderr_text(self) -> str:
        with self._stderr_lock:
            return "\n".join(self._stderr_lines)

    def close(self) -> None:
        if self._proc is not None:
            try:
                if self._proc.stdin:
                    self._proc.stdin.close()
            except Exception:
                pass
            terminate_process(self._proc)
            self._proc = None

    def __enter__(self) -> McpStdioClient:
        return self.start()

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    def _next_id(self) -> int:
        self._req_id += 1
        return self._req_id

    def send_notification(self, method: str, params: dict[str, Any] | None = None) -> None:
        if self._proc is None or self._proc.stdin is None:
            raise RuntimeError("McpStdioClient is not started")
        msg: dict[str, Any] = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        line = (json.dumps(msg, separators=(",", ":"), ensure_ascii=False) + "\n").encode("utf-8")
        self._proc.stdin.write(line)
        self._proc.stdin.flush()

    def request(
        self,
        method: str,
        params: dict[str, Any] | None = None,
        *,
        timeout: float = 20.0,
    ) -> dict[str, Any]:
        if self._proc is None or self._proc.stdin is None:
            self.start()
        assert self._proc is not None and self._proc.stdin is not None
        req_id = self._next_id()
        msg: dict[str, Any] = {"jsonrpc": "2.0", "id": req_id, "method": method}
        if params is not None:
            msg["params"] = params
        line = (json.dumps(msg, separators=(",", ":"), ensure_ascii=False) + "\n").encode("utf-8")
        self._proc.stdin.write(line)
        self._proc.stdin.flush()

        deadline = time.monotonic() + timeout
        while True:
            rem = deadline - time.monotonic()
            if rem <= 0:
                raise TimeoutError(
                    f"Timed out waiting for MCP stdio response to {method!r}; stderr={self.stderr_text}"
                )
            try:
                raw = self._out_q.get(timeout=rem)
            except queue.Empty:
                raise TimeoutError(
                    f"Timed out waiting for MCP stdio response to {method!r}; stderr={self.stderr_text}"
                )
            if raw is None:
                rc = self._proc.poll()
                raise EOFError(
                    f"MCP stdio process exited (rc={rc}) before responding to {method!r}; stderr={self.stderr_text}"
                )
            text = raw.decode("utf-8", "replace").strip()
            if not text:
                continue
            try:
                parsed = json.loads(text)
            except json.JSONDecodeError as exc:
                raise ValueError(f"Non-JSON line from MCP stdio stdout: {text!r} ({exc})") from exc
            if isinstance(parsed, dict) and parsed.get("id") == req_id:
                return parsed

    def initialize(
        self,
        protocol_version: str = "2025-11-25",
        client_name: str = "e2e",
        client_version: str = "1.0",
    ) -> dict[str, Any]:
        self._protocol_version = protocol_version
        resp = self.request(
            "initialize",
            {
                "protocolVersion": protocol_version,
                "capabilities": {},
                "clientInfo": {"name": client_name, "version": client_version},
            },
        )
        self.send_notification("notifications/initialized")
        return resp

    def list_tools(self) -> dict[str, Any]:
        return self.request("tools/list", {})

    def call_tool(self, name: str, arguments: dict[str, Any] | None = None, *, timeout: float = 30.0) -> dict[str, Any]:
        return self.request(
            "tools/call",
            {"name": name, "arguments": arguments or {}},
            timeout=timeout,
        )

    def list_resources(self) -> dict[str, Any]:
        return self.request("resources/list", {})

    def read_resource(self, uri: str) -> dict[str, Any]:
        return self.request("resources/read", {"uri": uri})

    def ping(self) -> dict[str, Any]:
        return self.request("ping", {})


class McpServerProcess:
    """Manages `pagesift mcp http --port <port>` subprocess."""

    def __init__(
        self,
        *,
        port: int = 0,
        bin_path: str | Path | None = None,
        data_dir: Path | str | None = None,
        config_path: Path | str | None = None,
        extra_env: Mapping[str, str] | None = None,
        extra_args: list[str] | None = None,
    ) -> None:
        self.port = port if port > 0 else reserve_tcp_port("127.0.0.1")
        self._bin_path = bin_path
        self._data_dir = data_dir
        self._config_path = config_path
        self._extra_env = extra_env
        self._extra_args = list(extra_args or [])
        self._proc: subprocess.Popen[bytes] | None = None
        self._stderr_lines: list[str] = []
        self._stderr_lock = threading.Lock()

    @property
    def base_url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    @property
    def mcp_url(self) -> str:
        return f"{self.base_url}/mcp"

    @property
    def pid(self) -> int | None:
        return self._proc.pid if self._proc is not None else None

    @property
    def stderr_text(self) -> str:
        with self._stderr_lock:
            return "\n".join(self._stderr_lines)

    def start(self, timeout: float = 15.0) -> McpServerProcess:
        if self._proc is not None:
            return self
        binary = locate_binary(self._bin_path)
        cmd = [str(binary), "mcp", "http", "--port", str(self.port), *self._extra_args]
        env = r4_env(
            data_dir=self._data_dir,
            config_path=self._config_path,
            extra=self._extra_env,
        )
        self._proc = subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            cwd=str(REPO_ROOT),
        )
        threading.Thread(target=self._drain_stderr, daemon=True).start()

        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self._proc.poll() is not None:
                raise RuntimeError(
                    f"MCP HTTP server exited early (rc={self._proc.returncode}): {self.stderr_text}"
                )
            try:
                conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=1.0)
                conn.connect()
                conn.close()
                return self
            except OSError:
                time.sleep(0.05)

        self.stop()
        raise TimeoutError(f"MCP HTTP server did not open port {self.port} in {timeout}s: {self.stderr_text}")

    def _drain_stderr(self) -> None:
        assert self._proc is not None and self._proc.stderr is not None
        for line in iter(self._proc.stderr.readline, b""):
            with self._stderr_lock:
                self._stderr_lines.append(line.decode("utf-8", "replace").rstrip("\r\n"))

    def stop(self) -> None:
        if self._proc is not None:
            terminate_process(self._proc)
            self._proc = None

    def __enter__(self) -> McpServerProcess:
        return self.start()

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.stop()


class McpHttpClient:
    """Streamable HTTP (/mcp) client supporting both Legacy stateful and Modern 2026-07-28 stateless protocols."""

    def __init__(
        self,
        port: int,
        *,
        host: str = "127.0.0.1",
        mode: str = "legacy",
        protocol_version: str | None = None,
        host_header: str | None = None,
        origin_header: str | None = None,
        timeout: float = 20.0,
    ) -> None:
        self.port = port
        self.host = host
        self.mode = mode  # "legacy" | "modern"
        self.protocol_version = protocol_version or ("2026-07-28" if mode == "modern" else "2025-11-25")
        self.host_header = host_header
        self.origin_header = origin_header
        self.timeout = timeout
        self.session_id: str | None = None
        self._req_id: int = 0

    def _next_id(self) -> int:
        self._req_id += 1
        return self._req_id

    def post_raw(
        self,
        payload: dict[str, Any] | str | bytes,
        *,
        headers: dict[str, str] | None = None,
        host_header: str | None = None,
        origin_header: str | None = None,
    ) -> McpHttpResponse:
        if isinstance(payload, bytes):
            raw = payload
        elif isinstance(payload, str):
            raw = payload.encode("utf-8")
        else:
            raw = json.dumps(payload, separators=(",", ":"), ensure_ascii=False).encode("utf-8")

        hdrs: dict[str, str] = {
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
        }
        eff_host = host_header if host_header is not None else self.host_header
        if eff_host is not None:
            hdrs["Host"] = eff_host
        eff_origin = origin_header if origin_header is not None else self.origin_header
        if eff_origin is not None:
            hdrs["Origin"] = eff_origin
        if self.session_id and self.mode == "legacy":
            hdrs["Mcp-Session-Id"] = self.session_id
        if headers:
            hdrs.update(headers)

        conn = http.client.HTTPConnection(self.host, self.port, timeout=self.timeout)
        try:
            conn.request("POST", "/mcp", body=raw, headers=hdrs)
            resp = conn.getresponse()
            resp_bytes = resp.read()
            resp_headers = {k.lower(): v for k, v in resp.getheaders()}
        finally:
            conn.close()

        text = resp_bytes.decode("utf-8", "replace")
        parsed_json: Any = None
        ct = resp_headers.get("content-type", "").lower()
        if "application/json" in ct or text.lstrip().startswith("{"):
            try:
                parsed_json = json.loads(text)
            except Exception:
                pass
        elif "text/event-stream" in ct:
            # Extract last JSON data payload from SSE stream if present.
            for line in text.splitlines():
                if line.startswith("data:"):
                    candidate = line[5:].strip()
                    if candidate.startswith("{"):
                        try:
                            parsed_json = json.loads(candidate)
                        except Exception:
                            pass

        return McpHttpResponse(
            status=int(resp.status),
            headers=resp_headers,
            raw_bytes=resp_bytes,
            json_body=parsed_json,
            text=text,
        )

    def delete_session(
        self,
        *,
        session_id: str | None = None,
        host_header: str | None = None,
        origin_header: str | None = None,
    ) -> McpHttpResponse:
        sid = session_id or self.session_id
        hdrs: dict[str, str] = {}
        if sid:
            hdrs["Mcp-Session-Id"] = sid
        eff_host = host_header if host_header is not None else self.host_header
        if eff_host is not None:
            hdrs["Host"] = eff_host
        eff_origin = origin_header if origin_header is not None else self.origin_header
        if eff_origin is not None:
            hdrs["Origin"] = eff_origin

        conn = http.client.HTTPConnection(self.host, self.port, timeout=self.timeout)
        try:
            conn.request("DELETE", "/mcp", headers=hdrs)
            resp = conn.getresponse()
            resp_bytes = resp.read()
            resp_headers = {k.lower(): v for k, v in resp.getheaders()}
        finally:
            conn.close()
        text = resp_bytes.decode("utf-8", "replace")
        if sid == self.session_id and resp.status in (200, 204):
            self.session_id = None
        return McpHttpResponse(
            status=int(resp.status),
            headers=resp_headers,
            raw_bytes=resp_bytes,
            json_body=None,
            text=text,
        )

    def initialize(
        self,
        *,
        protocol_version: str | None = None,
        client_name: str = "e2e",
        client_version: str = "1.0",
    ) -> McpHttpResponse:
        pv = protocol_version or self.protocol_version
        self.protocol_version = pv
        if self.mode == "modern":
            raise RuntimeError("Modern 2026-07-28 MCP mode is stateless and does not use initialize()")
        resp = self.post_raw(
            {
                "jsonrpc": "2.0",
                "id": self._next_id(),
                "method": "initialize",
                "params": {
                    "protocolVersion": pv,
                    "capabilities": {},
                    "clientInfo": {"name": client_name, "version": client_version},
                },
            }
        )
        sid = resp.headers.get("mcp-session-id")
        if sid:
            self.session_id = sid
        if resp.status == 200:
            self.post_raw(
                {"jsonrpc": "2.0", "method": "notifications/initialized"},
                headers={"MCP-Protocol-Version": pv},
            )
        return resp

    def request(
        self,
        method: str,
        params: dict[str, Any] | None = None,
        *,
        headers: dict[str, str] | None = None,
        use_base64_name: bool = False,
    ) -> McpHttpResponse:
        req_params = dict(params or {})
        extra_hdrs = dict(headers or {})

        if self.mode == "modern":
            meta = dict(req_params.get("_meta") or {})
            meta.setdefault("io.modelcontextprotocol/protocolVersion", self.protocol_version)
            meta.setdefault("io.modelcontextprotocol/clientCapabilities", {})
            req_params["_meta"] = meta
            extra_hdrs.setdefault("MCP-Protocol-Version", self.protocol_version)
            extra_hdrs.setdefault("Mcp-Method", method)
            if method in ("tools/call", "prompts/get", "resources/read"):
                key = "uri" if method == "resources/read" else "name"
                target_name = str(req_params.get(key, ""))
                if use_base64_name:
                    b64 = base64.b64encode(target_name.encode("utf-8")).decode("ascii")
                    extra_hdrs.setdefault("Mcp-Name", f"=?base64?{b64}?=")
                else:
                    extra_hdrs.setdefault("Mcp-Name", target_name)
        else:
            extra_hdrs.setdefault("MCP-Protocol-Version", self.protocol_version)

        payload = {
            "jsonrpc": "2.0",
            "id": self._next_id(),
            "method": method,
            "params": req_params,
        }
        return self.post_raw(payload, headers=extra_hdrs)

    def list_tools(self) -> McpHttpResponse:
        return self.request("tools/list", {})

    def call_tool(
        self,
        name: str,
        arguments: dict[str, Any] | None = None,
        *,
        use_base64_name: bool = False,
    ) -> McpHttpResponse:
        return self.request(
            "tools/call",
            {"name": name, "arguments": arguments or {}},
            use_base64_name=use_base64_name,
        )

    def close(self) -> None:
        if self.mode == "legacy" and self.session_id:
            try:
                self.delete_session()
            except Exception:
                pass
