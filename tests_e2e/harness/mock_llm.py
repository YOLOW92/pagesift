"""OpenAI-compatible loopback mock LLM server for E2E tests."""

from __future__ import annotations

import json
import threading
import time
from dataclasses import dataclass
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Callable
from urllib.parse import urlparse


@dataclass(frozen=True)
class RecordedLlmCall:
    headers: dict[str, str]
    body: dict[str, Any]
    messages: list[Any]
    response_format: Any
    ts_ms: int


@dataclass
class LlmReply:
    content: str = '{"ok": true}'
    status: int = 200
    headers: dict[str, str] | None = None
    raw_json: dict[str, Any] | None = None
    retry_after: int | None = None


ResponderFn = Callable[[dict[str, Any], dict[str, str]], "LlmReply | str | dict[str, Any] | tuple[int, dict[str, str], dict[str, Any]]"]


class MockLlmServer:
    """Thread-safe loopback OpenAI-compatible /v1 server."""

    def __init__(self, host: str = "127.0.0.1", port: int = 0) -> None:
        self._host = host
        self._requested_port = port
        self._lock = threading.Lock()
        self._calls: list[RecordedLlmCall] = []
        self._default_content: str = '{"ok": true}'
        self._rate_limit_tokens: int = 100_000
        self._responder: ResponderFn | None = None
        self._queued: list[LlmReply | str | dict[str, Any] | tuple[int, dict[str, str], dict[str, Any]]] = []
        self._httpd: ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None

    @property
    def port(self) -> int:
        if self._httpd is None:
            raise RuntimeError("MockLlmServer is not started")
        return int(self._httpd.server_address[1])

    @property
    def base_url(self) -> str:
        return f"http://{self._host}:{self.port}/v1"

    @property
    def chat_url(self) -> str:
        return f"{self.base_url}/chat/completions"

    def start(self) -> MockLlmServer:
        if self._httpd is not None:
            return self
        parent = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                return

            def _send_json(self, status: int, payload: Any, headers: dict[str, str] | None = None) -> None:
                raw = json.dumps(payload, ensure_ascii=False).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("x-ratelimit-limit-tokens", str(parent._rate_limit_tokens))
                if headers:
                    for hk, hv in headers.items():
                        self.send_header(hk, hv)
                self.send_header("Content-Length", str(len(raw)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self) -> None:
                parsed = urlparse(self.path)
                if parsed.path == "/v1/models":
                    self._send_json(
                        200,
                        {
                            "object": "list",
                            "data": [{"id": "mock-gpt", "object": "model", "context_window": 128000}],
                        },
                    )
                    return
                if parsed.path.startswith("/v1/models/"):
                    model = parsed.path[len("/v1/models/") :]
                    self._send_json(
                        200,
                        {
                            "id": model or "mock-gpt",
                            "object": "model",
                            "context_window": 128000,
                            "max_completion_tokens": 4096,
                        },
                    )
                    return
                self._send_json(404, {"error": {"message": "not found", "type": "invalid_request_error"}})

            def do_POST(self) -> None:
                parsed = urlparse(self.path)
                if parsed.path != "/v1/chat/completions":
                    self._send_json(404, {"error": {"message": "unknown endpoint"}})
                    return
                length = int(self.headers.get("Content-Length", "0") or "0")
                raw = self.rfile.read(length) if length > 0 else b"{}"
                try:
                    body = json.loads(raw.decode("utf-8"))
                except Exception as exc:
                    self._send_json(400, {"error": {"message": f"invalid json: {exc}"}})
                    return
                if not isinstance(body, dict):
                    self._send_json(400, {"error": {"message": "body must be JSON object"}})
                    return
                req_headers = {k.lower(): v for k, v in self.headers.items()}
                call = RecordedLlmCall(
                    headers=req_headers,
                    body=body,
                    messages=list(body.get("messages") or []),
                    response_format=body.get("response_format"),
                    ts_ms=int(time.time() * 1000),
                )
                status, hdrs, payload = parent._produce_reply(call)
                self._send_json(status, payload, hdrs)

        class ReusableServer(ThreadingHTTPServer):
            allow_reuse_address = True
            daemon_threads = True

        self._httpd = ReusableServer((self._host, self._requested_port), Handler)
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)
        self._thread.start()
        return self

    def stop(self) -> None:
        if self._httpd is not None:
            self._httpd.shutdown()
            self._httpd.server_close()
            self._httpd = None
        if self._thread is not None:
            self._thread.join(timeout=3.0)
            self._thread = None

    def __enter__(self) -> MockLlmServer:
        return self.start()

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.stop()

    def set_default_content(self, content: str) -> None:
        with self._lock:
            self._default_content = content

    def set_rate_limit_tokens(self, tokens: int) -> None:
        with self._lock:
            self._rate_limit_tokens = int(tokens)

    def set_responder(self, fn: ResponderFn | None) -> None:
        with self._lock:
            self._responder = fn

    def queue_responses(self, *items: LlmReply | str | dict[str, Any] | tuple[int, dict[str, str], dict[str, Any]]) -> None:
        with self._lock:
            self._queued.extend(items)

    def reset(self) -> None:
        with self._lock:
            self._calls.clear()
            self._queued.clear()

    @property
    def calls(self) -> list[RecordedLlmCall]:
        with self._lock:
            return list(self._calls)

    @property
    def call_count(self) -> int:
        with self._lock:
            return len(self._calls)

    def _produce_reply(self, call: RecordedLlmCall) -> tuple[int, dict[str, str], dict[str, Any]]:
        with self._lock:
            self._calls.append(call)
            idx = len(self._calls)
            queued = self._queued.pop(0) if self._queued else None
            responder = self._responder
            default_content = self._default_content

        result: Any = queued
        if result is None and responder is not None:
            result = responder(call.body, call.headers)
        if result is None:
            result = default_content

        model = str(call.body.get("model") or "mock-gpt")

        if isinstance(result, tuple) and len(result) == 3:
            status, hdrs, body = result
            return int(status), dict(hdrs or {}), dict(body)

        if isinstance(result, LlmReply):
            hdrs = dict(result.headers or {})
            if result.retry_after is not None:
                hdrs["Retry-After"] = str(result.retry_after)
            if result.raw_json is not None:
                return result.status, hdrs, result.raw_json
            if result.status >= 400:
                return result.status, hdrs, {"error": {"message": result.content or f"mock error {result.status}"}}
            return result.status, hdrs, self._wrap_completion(idx, model, result.content)

        if isinstance(result, dict):
            if "status_override" in result:
                st = int(result["status_override"])
                hdrs = dict(result.get("headers") or {})
                if "retry_after" in result and result["retry_after"] is not None:
                    hdrs["Retry-After"] = str(result["retry_after"])
                if "body" in result and isinstance(result["body"], dict):
                    return st, hdrs, result["body"]
                content = str(result.get("content", default_content))
                if st >= 400:
                    return st, hdrs, {"error": {"message": content}}
                return st, hdrs, self._wrap_completion(idx, model, content)
            if "choices" in result:
                return 200, {}, result
            return 200, {}, self._wrap_completion(idx, model, json.dumps(result, ensure_ascii=False))

        return 200, {}, self._wrap_completion(idx, model, str(result))

    @staticmethod
    def _wrap_completion(idx: int, model: str, content: str) -> dict[str, Any]:
        return {
            "id": f"chatcmpl-mock-{idx}",
            "object": "chat.completion",
            "created": int(time.time()),
            "model": model,
            "choices": [
                {
                    "index": 0,
                    "message": {"role": "assistant", "content": content},
                    "finish_reason": "stop",
                }
            ],
            "usage": {
                "prompt_tokens": 12,
                "completion_tokens": max(1, len(content) // 4),
                "total_tokens": 12 + max(1, len(content) // 4),
            },
        }
