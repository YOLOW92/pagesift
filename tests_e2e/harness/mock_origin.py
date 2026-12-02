"""Deterministic loopback HTTP origin server for E2E tests."""

from __future__ import annotations

import json
import threading
import time
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Callable
from urllib.parse import parse_qs, urlparse


@dataclass(frozen=True)
class RecordedRequest:
    method: str
    path: str
    query: dict[str, list[str]]
    headers: dict[str, str]
    body: bytes
    ts_ms: int


@dataclass(frozen=True)
class WebhookDelivery:
    headers: dict[str, str]
    body: bytes
    json_body: Any
    ts_ms: int


@dataclass
class RouteResponse:
    status: int = 200
    body: bytes = b""
    content_type: str = "text/html; charset=utf-8"
    headers: dict[str, str] = field(default_factory=dict)


@dataclass
class _RouteSpec:
    status: int = 200
    body: bytes = b""
    content_type: str = "text/html; charset=utf-8"
    headers: dict[str, str] = field(default_factory=dict)
    etag: str | None = None
    last_modified: str | None = None
    delay_ms: int = 0
    handler: Callable[[RecordedRequest], RouteResponse] | None = None


def _normalize_etag(tag: str) -> str:
    s = tag.strip()
    if s.startswith(("W/", "w/")):
        s = s[2:].strip()
    if len(s) >= 2 and s.startswith('"') and s.endswith('"'):
        s = s[1:-1]
    return s


def _split_inm_tags(header_val: str) -> list[str]:
    tokens: list[str] = []
    buf: list[str] = []
    in_quotes = False
    for ch in header_val:
        if ch == '"':
            in_quotes = not in_quotes
            buf.append(ch)
        elif ch == "," and not in_quotes:
            tok = "".join(buf).strip()
            if tok:
                tokens.append(tok)
            buf.clear()
        else:
            buf.append(ch)
    tail = "".join(buf).strip()
    if tail:
        tokens.append(tail)
    return tokens


def _etag_matches(route_etag: str, if_none_match: str) -> bool:
    target = _normalize_etag(route_etag)
    for raw_tok in _split_inm_tags(if_none_match):
        if raw_tok == "*":
            return True
        if _normalize_etag(raw_tok) == target:
            return True
    return False


class MockOriginServer:
    """Thread-safe loopback HTTP server supporting programmable routes, traps, and latency patterns."""

    def __init__(self, host: str = "127.0.0.1", port: int = 0) -> None:
        self._host = host
        self._requested_port = port
        self._lock = threading.Lock()
        self._routes: dict[str, _RouteSpec] = {}
        self._requests: list[RecordedRequest] = []
        self._webhooks: list[WebhookDelivery] = []
        self._ssrf_hits: int = 0
        self._robots_txt: str = "User-agent: *\nAllow: /\n"
        self._sitemap_xml: str | None = None
        self._flaky_failures: int = 2
        self._flaky_status: int = 503
        self._flaky_retry_after: int | None = None
        self._flaky_ok_body: bytes = b"<html><body><h1>Recovered OK</h1></body></html>"
        self._flaky_count: int = 0
        self._sawtooth_fast_ms: int = 5
        self._sawtooth_slow_ms: int = 250
        self._sawtooth_period: int = 4
        self._sawtooth_count: int = 0
        self._httpd: ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None

    @property
    def port(self) -> int:
        if self._httpd is None:
            raise RuntimeError("MockOriginServer is not started")
        return int(self._httpd.server_address[1])

    @property
    def base_url(self) -> str:
        return f"http://{self._host}:{self.port}"

    def url(self, path: str = "/") -> str:
        if not path.startswith("/"):
            path = "/" + path
        return f"{self.base_url}{path}"

    def start(self) -> MockOriginServer:
        if self._httpd is not None:
            return self
        parent = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                return

            def _handle(self, method: str) -> None:
                length = int(self.headers.get("Content-Length", "0") or "0")
                body = self.rfile.read(length) if length > 0 else b""
                parsed = urlparse(self.path)
                req_headers = {k.lower(): v for k, v in self.headers.items()}
                rec = RecordedRequest(
                    method=method,
                    path=parsed.path,
                    query=parse_qs(parsed.query, keep_blank_values=True),
                    headers=req_headers,
                    body=body,
                    ts_ms=int(time.time() * 1000),
                )
                resp, delay_ms = parent._dispatch(rec)
                if delay_ms > 0:
                    time.sleep(delay_ms / 1000.0)
                try:
                    self.send_response(resp.status)
                    has_ct = any(k.lower() == "content-type" for k in resp.headers)
                    if resp.content_type and not has_ct and resp.status != 304:
                        self.send_header("Content-Type", resp.content_type)
                    for hk, hv in resp.headers.items():
                        self.send_header(hk, hv)
                    body_bytes = b"" if method == "HEAD" or resp.status == 304 else resp.body
                    self.send_header("Content-Length", str(len(body_bytes)))
                    self.send_header("Connection", "close")
                    self.end_headers()
                    if body_bytes:
                        self.wfile.write(body_bytes)
                except (BrokenPipeError, ConnectionResetError):
                    return

            def do_GET(self) -> None:
                self._handle("GET")

            def do_HEAD(self) -> None:
                self._handle("HEAD")

            def do_POST(self) -> None:
                self._handle("POST")

            def do_PUT(self) -> None:
                self._handle("PUT")

            def do_DELETE(self) -> None:
                self._handle("DELETE")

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

    def __enter__(self) -> MockOriginServer:
        return self.start()

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.stop()

    def add_route(
        self,
        path: str,
        *,
        status: int = 200,
        body: bytes | str = b"",
        content_type: str = "text/html; charset=utf-8",
        headers: dict[str, str] | None = None,
        etag: str | None = None,
        last_modified: str | None = None,
        delay_ms: int = 0,
        handler: Callable[[RecordedRequest], RouteResponse] | None = None,
    ) -> None:
        if not path.startswith("/"):
            path = "/" + path
        body_b = body.encode("utf-8") if isinstance(body, str) else body
        with self._lock:
            self._routes[path] = _RouteSpec(
                status=status,
                body=body_b,
                content_type=content_type,
                headers=dict(headers or {}),
                etag=etag,
                last_modified=last_modified,
                delay_ms=delay_ms,
                handler=handler,
            )

    def set_robots(self, txt: str) -> None:
        with self._lock:
            self._robots_txt = txt

    def set_sitemap(self, xml: str) -> None:
        with self._lock:
            self._sitemap_xml = xml

    def configure_flaky(
        self,
        *,
        failures: int = 2,
        status: int = 503,
        retry_after: int | None = None,
        ok_body: bytes | str = b"<html><body><h1>Recovered OK</h1></body></html>",
    ) -> None:
        body_b = ok_body.encode("utf-8") if isinstance(ok_body, str) else ok_body
        with self._lock:
            self._flaky_failures = failures
            self._flaky_status = status
            self._flaky_retry_after = retry_after
            self._flaky_ok_body = body_b
            self._flaky_count = 0

    def configure_sawtooth(
        self,
        *,
        fast_ms: int = 5,
        slow_ms: int = 250,
        period: int = 4,
    ) -> None:
        with self._lock:
            self._sawtooth_fast_ms = fast_ms
            self._sawtooth_slow_ms = slow_ms
            self._sawtooth_period = max(2, period)
            self._sawtooth_count = 0

    def reset(self) -> None:
        with self._lock:
            self._requests.clear()
            self._webhooks.clear()
            self._ssrf_hits = 0
            self._flaky_count = 0
            self._sawtooth_count = 0

    @property
    def requests(self) -> list[RecordedRequest]:
        with self._lock:
            return list(self._requests)

    def requests_for(self, path: str) -> list[RecordedRequest]:
        if not path.startswith("/"):
            path = "/" + path
        with self._lock:
            return [r for r in self._requests if r.path == path]

    def request_count(self, path: str | None = None) -> int:
        with self._lock:
            if path is None:
                return len(self._requests)
            if not path.startswith("/"):
                path = "/" + path
            return sum(1 for r in self._requests if r.path == path)

    @property
    def ssrf_hits(self) -> int:
        with self._lock:
            return self._ssrf_hits

    @property
    def webhooks(self) -> list[WebhookDelivery]:
        with self._lock:
            return list(self._webhooks)

    def _dispatch(self, rec: RecordedRequest) -> tuple[RouteResponse, int]:
        with self._lock:
            self._requests.append(rec)
            route = self._routes.get(rec.path)

        if route is not None:
            if route.handler is not None:
                return route.handler(rec), route.delay_ms
            headers = dict(route.headers)
            if route.etag:
                headers.setdefault("ETag", route.etag)
            if route.last_modified:
                headers.setdefault("Last-Modified", route.last_modified)
            inm = rec.headers.get("if-none-match")
            ims = rec.headers.get("if-modified-since")
            if (route.etag and inm and _etag_matches(route.etag, inm)) or (
                route.last_modified and ims and ims == route.last_modified
            ):
                return RouteResponse(status=304, body=b"", content_type="", headers=headers), route.delay_ms
            return (
                RouteResponse(
                    status=route.status,
                    body=route.body,
                    content_type=route.content_type,
                    headers=headers,
                ),
                route.delay_ms,
            )

        # Built-in endpoints
        if rec.path == "/ssrf-trap" or rec.path.startswith("/ssrf-trap/"):
            with self._lock:
                self._ssrf_hits += 1
            return RouteResponse(status=200, body=b"SSRF TRAP HIT", content_type="text/plain"), 0

        if rec.path == "/webhook" and rec.method == "POST":
            parsed_json: Any = None
            try:
                parsed_json = json.loads(rec.body.decode("utf-8"))
            except Exception:
                pass
            with self._lock:
                self._webhooks.append(
                    WebhookDelivery(
                        headers=dict(rec.headers),
                        body=rec.body,
                        json_body=parsed_json,
                        ts_ms=rec.ts_ms,
                    )
                )
            return RouteResponse(status=200, body=b'{"ok":true}', content_type="application/json"), 0

        if rec.path == "/robots.txt":
            with self._lock:
                txt = self._robots_txt
            return RouteResponse(status=200, body=txt.encode("utf-8"), content_type="text/plain; charset=utf-8"), 0

        if rec.path == "/sitemap.xml":
            with self._lock:
                xml = self._sitemap_xml
            if xml is None:
                xml = (
                    '<?xml version="1.0" encoding="UTF-8"?>\n'
                    '<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n'
                    f"  <url><loc>{self.base_url}/</loc></url>\n"
                    "</urlset>\n"
                )
            return RouteResponse(status=200, body=xml.encode("utf-8"), content_type="application/xml; charset=utf-8"), 0

        if rec.path.startswith("/redirect/"):
            tail = rec.path[len("/redirect/") :].strip("/")
            try:
                n = int(tail)
            except ValueError:
                return RouteResponse(status=400, body=b"invalid redirect hop", content_type="text/plain"), 0
            if n > 0:
                return (
                    RouteResponse(
                        status=302,
                        body=b"",
                        content_type="text/plain",
                        headers={"Location": f"/redirect/{n - 1}"},
                    ),
                    0,
                )
            return (
                RouteResponse(
                    status=200,
                    body=b"<html><body><h1>Redirect Target</h1><p>Final destination reached.</p></body></html>",
                ),
                0,
            )

        if rec.path == "/gone":
            return RouteResponse(status=410, body=b"<html><body><h1>410 Gone</h1></body></html>"), 0

        if rec.path == "/flaky":
            with self._lock:
                self._flaky_count += 1
                idx = self._flaky_count
                failures = self._flaky_failures
                status = self._flaky_status
                retry_after = self._flaky_retry_after
                ok_body = self._flaky_ok_body
            if idx <= failures:
                hdrs = {}
                if retry_after is not None:
                    hdrs["Retry-After"] = str(retry_after)
                return RouteResponse(status=status, body=b"temporary failure", content_type="text/plain", headers=hdrs), 0
            return RouteResponse(status=200, body=ok_body), 0

        if rec.path == "/slow":
            delay_raw = rec.query.get("delay_ms", ["200"])[0]
            try:
                delay_ms = max(0, min(30000, int(delay_raw)))
            except ValueError:
                delay_ms = 200
            return RouteResponse(status=200, body=b"<html><body><h1>Slow Page</h1></body></html>"), delay_ms

        if rec.path == "/sawtooth":
            with self._lock:
                self._sawtooth_count += 1
                idx = self._sawtooth_count - 1
                period = self._sawtooth_period
                fast_ms = self._sawtooth_fast_ms
                slow_ms = self._sawtooth_slow_ms
            half = max(1, period // 2)
            delay_ms = fast_ms if (idx % period) < half else slow_ms
            return (
                RouteResponse(
                    status=200,
                    body=f"<html><body><h1>Sawtooth #{idx + 1}</h1><p>delay={delay_ms}ms</p></body></html>".encode("utf-8"),
                ),
                delay_ms,
            )

        if rec.path == "/feed.xml":
            rss = (
                '<?xml version="1.0" encoding="UTF-8"?>'
                '<rss version="2.0"><channel><title>Mock Feed</title>'
                f"<link>{self.base_url}/</link><description>E2E RSS Feed</description>"
                f"<item><title>Item 1</title><link>{self.base_url}/item-1</link></item>"
                "</channel></rss>"
            )
            return RouteResponse(status=200, body=rss.encode("utf-8"), content_type="application/rss+xml; charset=utf-8"), 0

        if rec.path == "/feed.json":
            feed = {
                "version": "https://jsonfeed.org/version/1.1",
                "title": "Mock JSON Feed",
                "home_page_url": f"{self.base_url}/",
                "items": [{"id": "1", "url": f"{self.base_url}/item-1", "title": "Item 1"}],
            }
            return RouteResponse(status=200, body=json.dumps(feed).encode("utf-8"), content_type="application/json"), 0

        if rec.path == "/":
            return (
                RouteResponse(
                    status=200,
                    body=b"<html><head><title>Mock Origin</title></head><body><h1>Mock Origin Root</h1></body></html>",
                ),
                0,
            )

        return RouteResponse(status=404, body=b"<html><body><h1>404 Not Found</h1></body></html>"), 0
