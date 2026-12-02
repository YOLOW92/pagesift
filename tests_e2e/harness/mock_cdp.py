"""Minimal RFC6455 WebSocket + Chrome DevTools Protocol mock server (stdlib only)."""

from __future__ import annotations

import base64
import hashlib
import html as html_lib
import json
import re
import socket
import socketserver
import struct
import threading
import urllib.request
from dataclasses import dataclass, field
from typing import Any, Callable
from urllib.parse import urlparse

_WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
_TAG_RE = re.compile(r"<[^>]+>")
_SCRIPT_STYLE_RE = re.compile(r"<(script|style)\b[^>]*>.*?</\1>", re.IGNORECASE | re.DOTALL)
_DOM_INNER_HTML_RE = re.compile(
    r"document\.getElementById\(\s*['\"]([^'\"]+)['\"]\s*\)\.innerHTML\s*=\s*(['\"])(.*?)\2\s*;",
    re.DOTALL,
)
_DOM_TEXT_RE = re.compile(
    r"document\.getElementById\(\s*['\"]([^'\"]+)['\"]\s*\)\.textContent\s*=\s*(['\"])(.*?)\2\s*;",
    re.DOTALL,
)


def _recv_exact(sock: socket.socket, n: int) -> bytes:
    chunks: list[bytes] = []
    remaining = n
    while remaining > 0:
        chunk = sock.recv(remaining)
        if not chunk:
            raise EOFError("unexpected EOF on WebSocket stream")
        chunks.append(chunk)
        remaining -= len(chunk)
    return b"".join(chunks)


def _read_ws_frame(sock: socket.socket) -> tuple[bool, int, bytes]:
    header = _recv_exact(sock, 2)
    b1, b2 = header[0], header[1]
    fin = bool(b1 & 0x80)
    opcode = b1 & 0x0F
    masked = bool(b2 & 0x80)
    length = b2 & 0x7F
    if length == 126:
        length = struct.unpack("!H", _recv_exact(sock, 2))[0]
    elif length == 127:
        length = struct.unpack("!Q", _recv_exact(sock, 8))[0]
    mask_key = _recv_exact(sock, 4) if masked else b""
    payload = _recv_exact(sock, length) if length > 0 else b""
    if masked and payload:
        payload = bytes(b ^ mask_key[i % 4] for i, b in enumerate(payload))
    return fin, opcode, payload


def _read_ws_message(sock: socket.socket) -> tuple[int, bytes]:
    """Read a complete (possibly fragmented) WebSocket message, handling control frames."""
    fragments: list[bytes] = []
    msg_opcode: int | None = None
    while True:
        fin, opcode, payload = _read_ws_frame(sock)
        if opcode in (0x8, 0x9, 0xA):
            return opcode, payload
        if opcode != 0x0:
            msg_opcode = opcode
        fragments.append(payload)
        if fin:
            return (msg_opcode if msg_opcode is not None else 0x1), b"".join(fragments)


def _encode_ws_frame(opcode: int, payload: bytes) -> bytes:
    b1 = 0x80 | (opcode & 0x0F)
    n = len(payload)
    if n < 126:
        head = bytes([b1, n])
    elif n <= 0xFFFF:
        head = bytes([b1, 126]) + struct.pack("!H", n)
    else:
        head = bytes([b1, 127]) + struct.pack("!Q", n)
    return head + payload


def _extract_visible_text(doc_html: str) -> str:
    stripped = _SCRIPT_STYLE_RE.sub(" ", doc_html)
    stripped = _TAG_RE.sub(" ", stripped)
    stripped = html_lib.unescape(stripped)
    return " ".join(stripped.split())


def _apply_simple_dom_scripts(doc_html: str) -> str:
    """Apply deterministic inline script DOM innerHTML/textContent mutations for mock SPA pages."""
    out = doc_html
    for elem_id, _q, snippet in _DOM_INNER_HTML_RE.findall(doc_html):
        pat = re.compile(
            rf'(<([a-zA-Z0-9]+)\b[^>]*\bid=["\']{re.escape(elem_id)}["\'][^>]*>)(.*?)(</\2>)',
            re.DOTALL | re.IGNORECASE,
        )
        out = pat.sub(lambda m: m.group(1) + snippet + m.group(4), out, count=1)
    for elem_id, _q, txt in _DOM_TEXT_RE.findall(doc_html):
        safe = html_lib.escape(txt)
        pat = re.compile(
            rf'(<([a-zA-Z0-9]+)\b[^>]*\bid=["\']{re.escape(elem_id)}["\'][^>]*>)(.*?)(</\2>)',
            re.DOTALL | re.IGNORECASE,
        )
        out = pat.sub(lambda m: m.group(1) + safe + m.group(4), out, count=1)
    return out


@dataclass
class _MockPageSpec:
    html: str
    status: int = 200
    challenge: int = 0


@dataclass
class _SessionState:
    session_id: str
    target_id: str
    frame_id: str = "frame-1"
    current_url: str = "about:blank"
    current_html: str = "<html><head><title>Blank</title></head><body></body></html>"
    current_status: int = 200
    current_challenge: int = 0
    fetch_enabled: bool = False
    pending_navs: dict[str, dict[str, Any]] = field(default_factory=dict)


class MockCdpServer:
    """Single-port HTTP (/json/version) + RFC6455 WebSocket CDP mock server."""

    def __init__(self, host: str = "127.0.0.1", port: int = 0) -> None:
        self._host = host
        self._requested_port = port
        self._lock = threading.Lock()
        self._pages: dict[str, _MockPageSpec] = {}
        self._commands: list[dict[str, Any]] = []
        self._navigated_urls: list[str] = []
        self._blocked_urls: list[str] = []
        self._eval_hook: Callable[[str, str, str], Any] | None = None
        self._linked_origin: Any = None
        self._apply_scripts: bool = True
        self._seq: int = 0
        self._server: socketserver.ThreadingTCPServer | None = None
        self._thread: threading.Thread | None = None

    @property
    def port(self) -> int:
        if self._server is None:
            raise RuntimeError("MockCdpServer is not started")
        return int(self._server.server_address[1])

    @property
    def http_url(self) -> str:
        return f"http://{self._host}:{self.port}"

    @property
    def ws_url(self) -> str:
        return f"ws://{self._host}:{self.port}/devtools/browser/mock"

    def start(self) -> MockCdpServer:
        if self._server is not None:
            return self
        parent = self

        class TcpHandler(socketserver.BaseRequestHandler):
            def handle(self) -> None:
                sock: socket.socket = self.request
                sock.settimeout(30.0)
                try:
                    raw_head = b""
                    while b"\r\n\r\n" not in raw_head:
                        chunk = sock.recv(4096)
                        if not chunk:
                            return
                        raw_head += chunk
                        if len(raw_head) > 65536:
                            return
                    head_part, leftover = raw_head.split(b"\r\n\r\n", 1)
                    lines = head_part.decode("utf-8", "replace").split("\r\n")
                    if not lines:
                        return
                    req_line = lines[0].split()
                    if len(req_line) < 2:
                        return
                    method, target = req_line[0].upper(), req_line[1]
                    headers: dict[str, str] = {}
                    for line in lines[1:]:
                        if ":" in line:
                            k, v = line.split(":", 1)
                            headers[k.strip().lower()] = v.strip()

                    if headers.get("upgrade", "").lower() == "websocket":
                        parent._handle_websocket(sock, headers, leftover)
                        return

                    parsed = urlparse(target)
                    if method == "GET" and parsed.path in ("/json/version", "/json/version/"):
                        payload = json.dumps(
                            {
                                "Browser": "MockChrome/130.0.0.0",
                                "Protocol-Version": "1.3",
                                "User-Agent": (
                                    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 "
                                    "(KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36"
                                ),
                                "V8-Version": "13.0.0.0",
                                "WebKit-Version": "537.36",
                                "webSocketDebuggerUrl": parent.ws_url,
                            }
                        ).encode("utf-8")
                        resp = (
                            b"HTTP/1.1 200 OK\r\n"
                            b"Content-Type: application/json\r\n"
                            + f"Content-Length: {len(payload)}\r\n".encode("ascii")
                            + b"Connection: close\r\n\r\n"
                            + payload
                        )
                        sock.sendall(resp)
                        return

                    if method == "GET" and parsed.path in ("/json", "/json/list"):
                        payload = json.dumps([]).encode("utf-8")
                        resp = (
                            b"HTTP/1.1 200 OK\r\n"
                            b"Content-Type: application/json\r\n"
                            + f"Content-Length: {len(payload)}\r\n".encode("ascii")
                            + b"Connection: close\r\n\r\n"
                            + payload
                        )
                        sock.sendall(resp)
                        return

                    not_found = b'{"error":"not found"}'
                    sock.sendall(
                        b"HTTP/1.1 404 Not Found\r\n"
                        b"Content-Type: application/json\r\n"
                        + f"Content-Length: {len(not_found)}\r\n".encode("ascii")
                        + b"Connection: close\r\n\r\n"
                        + not_found
                    )
                except Exception:
                    return

        class ReusableTcpServer(socketserver.ThreadingTCPServer):
            allow_reuse_address = True
            daemon_threads = True

        self._server = ReusableTcpServer((self._host, self._requested_port), TcpHandler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()
        return self

    def stop(self) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
            self._server = None
        if self._thread is not None:
            self._thread.join(timeout=3.0)
            self._thread = None

    def __enter__(self) -> MockCdpServer:
        return self.start()

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.stop()

    def set_page(self, url: str, html: str, *, status: int = 200, challenge: int = 0) -> None:
        with self._lock:
            self._pages[url] = _MockPageSpec(html=html, status=status, challenge=challenge)

    def link_origin(self, origin_server: Any, *, apply_scripts: bool = True) -> None:
        with self._lock:
            self._linked_origin = origin_server
            self._apply_scripts = apply_scripts

    def set_eval_hook(self, fn: Callable[[str, str, str], Any] | None) -> None:
        with self._lock:
            self._eval_hook = fn

    def reset(self) -> None:
        with self._lock:
            self._commands.clear()
            self._navigated_urls.clear()
            self._blocked_urls.clear()

    @property
    def commands(self) -> list[dict[str, Any]]:
        with self._lock:
            return list(self._commands)

    @property
    def navigated_urls(self) -> list[str]:
        with self._lock:
            return list(self._navigated_urls)

    @property
    def blocked_urls(self) -> list[str]:
        with self._lock:
            return list(self._blocked_urls)

    def _next_id(self) -> int:
        with self._lock:
            self._seq += 1
            return self._seq

    def _resolve_page(self, url: str) -> _MockPageSpec:
        with self._lock:
            spec = self._pages.get(url)
            origin = self._linked_origin
            apply_scripts = self._apply_scripts
        if spec is not None:
            html_out = _apply_simple_dom_scripts(spec.html) if apply_scripts else spec.html
            return _MockPageSpec(html=html_out, status=spec.status, challenge=spec.challenge)

        if origin is not None and url.startswith(origin.base_url):
            try:
                req = urllib.request.Request(url, method="GET")
                with urllib.request.urlopen(req, timeout=5.0) as resp:
                    raw = resp.read().decode("utf-8", "replace")
                    html_out = _apply_simple_dom_scripts(raw) if apply_scripts else raw
                    return _MockPageSpec(html=html_out, status=int(resp.status), challenge=0)
            except urllib.error.HTTPError as err:
                raw = err.read().decode("utf-8", "replace")
                return _MockPageSpec(html=raw, status=int(err.code), challenge=0)
            except Exception:
                pass

        default_html = (
            "<html><head><title>Mock Rendered Page</title></head>"
            f"<body><main><h1>Mock CDP Rendered</h1><p data-url=\"{html_lib.escape(url)}\">"
            "Dynamic content rendered via MockCdpServer.</p></main></body></html>"
        )
        return _MockPageSpec(html=default_html, status=200, challenge=0)

    def _handle_websocket(self, sock: socket.socket, headers: dict[str, str], leftover: bytes) -> None:
        ws_key = headers.get("sec-websocket-key", "")
        accept = base64.b64encode(hashlib.sha1((ws_key + _WS_GUID).encode("ascii")).digest()).decode("ascii")
        handshake = (
            "HTTP/1.1 101 Switching Protocols\r\n"
            "Upgrade: websocket\r\n"
            "Connection: Upgrade\r\n"
            f"Sec-WebSocket-Accept: {accept}\r\n\r\n"
        ).encode("ascii")
        sock.sendall(handshake)

        send_lock = threading.Lock()
        sessions: dict[str, _SessionState] = {}
        targets: dict[str, str] = {}

        def send_json(obj: dict[str, Any]) -> None:
            data = json.dumps(obj, ensure_ascii=False).encode("utf-8")
            frame = _encode_ws_frame(0x1, data)
            with send_lock:
                sock.sendall(frame)

        def send_reply(cmd_id: int, result: dict[str, Any], session_id: str | None = None) -> None:
            msg: dict[str, Any] = {"id": cmd_id, "result": result}
            if session_id:
                msg["sessionId"] = session_id
            send_json(msg)

        def send_event(method: str, params: dict[str, Any], session_id: str | None = None) -> None:
            msg: dict[str, Any] = {"method": method, "params": params}
            if session_id:
                msg["sessionId"] = session_id
            send_json(msg)

        def emit_navigation_success(sess: _SessionState, nav: dict[str, Any]) -> None:
            req_id = nav["req_id"]
            url = nav["url"]
            frame_id = sess.frame_id
            loader_id = nav["loader_id"]
            send_event(
                "Network.requestWillBeSent",
                {
                    "requestId": req_id,
                    "loaderId": loader_id,
                    "documentURL": url,
                    "request": {"url": url, "method": "GET"},
                    "type": "Document",
                    "frameId": frame_id,
                },
                sess.session_id,
            )
            send_event(
                "Network.responseReceived",
                {
                    "requestId": req_id,
                    "loaderId": loader_id,
                    "type": "Document",
                    "frameId": frame_id,
                    "response": {
                        "url": url,
                        "status": sess.current_status,
                        "statusText": "OK",
                        "mimeType": "text/html",
                        "headers": {"content-type": "text/html; charset=utf-8"},
                    },
                },
                sess.session_id,
            )
            send_event(
                "Network.loadingFinished",
                {"requestId": req_id, "encodedDataLength": len(sess.current_html.encode("utf-8"))},
                sess.session_id,
            )
            for name in ("init", "DOMContentLoaded", "load"):
                send_event(
                    "Page.lifecycleEvent",
                    {"frameId": frame_id, "loaderId": loader_id, "name": name},
                    sess.session_id,
                )

        # If client already sent WebSocket bytes in the same packet as HTTP upgrade, wrap socket recv buffer.
        buf_sock = _BufferedSocket(sock, leftover)

        while True:
            try:
                opcode, payload = _read_ws_message(buf_sock)  # type: ignore[arg-type]
            except (EOFError, OSError, TimeoutError):
                break
            if opcode == 0x8:
                with send_lock:
                    try:
                        sock.sendall(_encode_ws_frame(0x8, payload[:2]))
                    except OSError:
                        pass
                break
            if opcode == 0x9:
                with send_lock:
                    sock.sendall(_encode_ws_frame(0xA, payload))
                continue
            if opcode == 0xA:
                continue

            try:
                msg = json.loads(payload.decode("utf-8"))
            except Exception:
                continue

            cmd_id = int(msg.get("id", 0))
            method = str(msg.get("method", ""))
            params = msg.get("params") or {}
            sid = msg.get("sessionId")

            with self._lock:
                self._commands.append({"id": cmd_id, "method": method, "params": params, "sessionId": sid})

            sess = sessions.get(sid) if sid else None

            if method == "Browser.getVersion":
                send_reply(
                    cmd_id,
                    {
                        "protocolVersion": "1.3",
                        "product": "MockChrome/130.0.0.0",
                        "revision": "mock",
                        "userAgent": (
                            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 "
                            "(KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36"
                        ),
                        "jsVersion": "13.0",
                    },
                )
            elif method == "Target.createBrowserContext":
                ctx_id = f"ctx-{self._next_id()}"
                send_reply(cmd_id, {"browserContextId": ctx_id})
            elif method == "Target.disposeBrowserContext":
                send_reply(cmd_id, {})
            elif method == "Target.createTarget":
                tgt_id = f"tgt-{self._next_id()}"
                targets[tgt_id] = str(params.get("url", "about:blank"))
                send_reply(cmd_id, {"targetId": tgt_id})
            elif method == "Target.closeTarget":
                tgt_id = str(params.get("targetId", ""))
                targets.pop(tgt_id, None)
                send_reply(cmd_id, {"success": True})
            elif method == "Target.attachToTarget":
                tgt_id = str(params.get("targetId", "tgt-1"))
                new_sid = f"sess-{self._next_id()}"
                sessions[new_sid] = _SessionState(session_id=new_sid, target_id=tgt_id)
                send_reply(cmd_id, {"sessionId": new_sid})
            elif method == "Fetch.enable":
                if sess is not None:
                    sess.fetch_enabled = True
                send_reply(cmd_id, {}, sid)
            elif method == "Fetch.disable":
                if sess is not None:
                    sess.fetch_enabled = False
                send_reply(cmd_id, {}, sid)
            elif method == "Network.setBlockedURLs":
                urls = [str(u) for u in params.get("urls", [])]
                with self._lock:
                    self._blocked_urls.extend(urls)
                send_reply(cmd_id, {}, sid)
            elif method == "Page.getFrameTree":
                cur_url = sess.current_url if sess else "about:blank"
                frame_id = sess.frame_id if sess else "frame-1"
                send_reply(
                    cmd_id,
                    {
                        "frameTree": {
                            "frame": {
                                "id": frame_id,
                                "loaderId": "loader-0",
                                "url": cur_url,
                                "securityOrigin": cur_url,
                                "mimeType": "text/html",
                            }
                        }
                    },
                    sid,
                )
            elif method == "Page.addScriptToEvaluateOnNewDocument":
                send_reply(cmd_id, {"identifier": f"script-{self._next_id()}"}, sid)
            elif method == "Page.createIsolatedWorld":
                send_reply(cmd_id, {"executionContextId": 2}, sid)
            elif method == "Page.navigate":
                target_url = str(params.get("url", "about:blank"))
                with self._lock:
                    self._navigated_urls.append(target_url)
                if sess is None:
                    sess = _SessionState(session_id=sid or "sess-default", target_id="tgt-default")
                    sessions[sess.session_id] = sess
                loader_id = f"loader-{self._next_id()}"
                req_id = f"req-{self._next_id()}"
                spec = self._resolve_page(target_url)
                sess.current_url = target_url
                sess.current_html = spec.html
                sess.current_status = spec.status
                sess.current_challenge = spec.challenge
                nav_state = {
                    "cmd_id": cmd_id,
                    "url": target_url,
                    "loader_id": loader_id,
                    "req_id": req_id,
                }
                if sess.fetch_enabled:
                    sess.pending_navs[req_id] = nav_state
                    send_event(
                        "Fetch.requestPaused",
                        {
                            "requestId": req_id,
                            "frameId": sess.frame_id,
                            "resourceType": "Document",
                            "request": {"url": target_url, "method": "GET", "headers": {}},
                        },
                        sess.session_id,
                    )
                else:
                    send_reply(cmd_id, {"frameId": sess.frame_id, "loaderId": loader_id}, sess.session_id)
                    emit_navigation_success(sess, nav_state)
            elif method == "Fetch.continueRequest":
                req_id = str(params.get("requestId", ""))
                send_reply(cmd_id, {}, sid)
                if sess is not None and req_id in sess.pending_navs:
                    nav = sess.pending_navs.pop(req_id)
                    send_reply(nav["cmd_id"], {"frameId": sess.frame_id, "loaderId": nav["loader_id"]}, sess.session_id)
                    emit_navigation_success(sess, nav)
            elif method == "Fetch.failRequest":
                req_id = str(params.get("requestId", ""))
                send_reply(cmd_id, {}, sid)
                if sess is not None and req_id in sess.pending_navs:
                    nav = sess.pending_navs.pop(req_id)
                    send_event(
                        "Network.loadingFailed",
                        {
                            "requestId": req_id,
                            "type": "Document",
                            "errorText": "net::ERR_BLOCKED_BY_CLIENT",
                        },
                        sess.session_id,
                    )
                    send_reply(
                        nav["cmd_id"],
                        {
                            "frameId": sess.frame_id,
                            "loaderId": nav["loader_id"],
                            "errorText": "net::ERR_BLOCKED_BY_CLIENT",
                        },
                        sess.session_id,
                    )
            elif method == "Runtime.evaluate":
                expr = str(params.get("expression", ""))
                cur_url = sess.current_url if sess else "about:blank"
                cur_html = sess.current_html if sess else ""
                cur_challenge = sess.current_challenge if sess else 0
                with self._lock:
                    hook = self._eval_hook
                if hook is not None:
                    custom = hook(expr, cur_url, cur_html)
                    if custom is not None:
                        send_reply(cmd_id, {"result": {"type": _js_type(custom), "value": custom}}, sid)
                        continue
                if expr.strip() == "0":
                    val: Any = 0
                elif "cf-turnstile" in expr or "just a moment" in expr:
                    val = cur_challenge
                elif "innerText" in expr or "textContent" in expr:
                    val = len(_extract_visible_text(cur_html))
                elif expr.strip() == "document.title":
                    m = re.search(r"<title[^>]*>(.*?)</title>", cur_html, re.IGNORECASE | re.DOTALL)
                    val = html_lib.unescape(m.group(1)).strip() if m else ""
                else:
                    val = ""
                send_reply(cmd_id, {"result": {"type": _js_type(val), "value": val}}, sid)
            elif method == "Runtime.callFunctionOn":
                fn_decl = str(params.get("functionDeclaration", ""))
                cur_url = sess.current_url if sess else "about:blank"
                cur_html = sess.current_html if sess else ""
                if "__pagesift" in fn_decl and "return frames" in fn_decl:
                    send_reply(
                        cmd_id,
                        {
                            "result": {
                                "type": "object",
                                "subtype": "array",
                                "description": "Array(0)",
                                "objectId": f"arr-{self._next_id()}",
                            }
                        },
                        sid,
                    )
                elif "SERIALIZE" in fn_decl or "bodyOnly" in fn_decl or "outerHTML" in fn_decl:
                    send_reply(
                        cmd_id,
                        {
                            "result": {
                                "type": "object",
                                "value": {
                                    "html": cur_html,
                                    "frames": {},
                                    "url": cur_url,
                                },
                            }
                        },
                        sid,
                    )
                else:
                    send_reply(cmd_id, {"result": {"type": "undefined"}}, sid)
            elif method == "Runtime.getProperties":
                send_reply(cmd_id, {"result": []}, sid)
            elif method in (
                "Target.setAutoAttach",
                "Page.enable",
                "Page.setLifecycleEventsEnabled",
                "Network.enable",
                "Network.setBypassServiceWorker",
                "Network.setCookies",
                "Network.setExtraHTTPHeaders",
                "Emulation.setDeviceMetricsOverride",
                "Emulation.setTouchEmulationEnabled",
                "Emulation.setUserAgentOverride",
                "Runtime.releaseObjectGroup",
            ) or method.startswith("Emulation."):
                send_reply(cmd_id, {}, sid)
            else:
                send_reply(cmd_id, {}, sid)


def _js_type(val: Any) -> str:
    if isinstance(val, bool):
        return "boolean"
    if isinstance(val, (int, float)):
        return "number"
    if isinstance(val, str):
        return "string"
    if val is None:
        return "undefined"
    return "object"


class _BufferedSocket:
    """Socket wrapper preserving bytes already read during HTTP upgrade."""

    def __init__(self, sock: socket.socket, prefix: bytes) -> None:
        self._sock = sock
        self._buf = bytearray(prefix)

    def recv(self, n: int) -> bytes:
        if self._buf:
            take = bytes(self._buf[:n])
            del self._buf[:n]
            return take
        return self._sock.recv(n)
