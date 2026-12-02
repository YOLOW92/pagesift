"""Server process manager (`pagesift serve`) and black-box HTTP API client."""

from __future__ import annotations

import http.client
import json
import subprocess
import threading
import time
import uuid
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Mapping
from urllib.parse import quote, urlencode, urlparse

from .contracts import HTTP_ROUTES_1_7, HTTP_ROUTES_1_8
from .env import (
    REPO_ROOT,
    locate_binary,
    r4_env,
    reserve_tcp_port,
    terminate_process,
)


@dataclass(frozen=True)
class HttpResponse:
    status: int
    headers: dict[str, str]
    raw_bytes: bytes
    json_body: Any
    text: str


class ServeProcess:
    """Manages `pagesift serve` subprocess with R4 isolation and restart support."""

    def __init__(
        self,
        *,
        host: str = "127.0.0.1",
        port: int = 0,
        data_dir: Path | str,
        config_path: Path | str | None = None,
        bin_path: str | Path | None = None,
        role: str | None = None,
        api_keys: list[str] | None = None,
        allow_cidrs: list[str] | None = None,
        no_cache: bool = False,
        extra_args: list[str] | None = None,
        extra_env: Mapping[str, str] | None = None,
    ) -> None:
        self.host = host
        self.port = port if port > 0 else reserve_tcp_port(host)
        self.data_dir = Path(data_dir)
        self.config_path = Path(config_path) if config_path is not None else None
        self._bin_path = bin_path
        self.role = role
        self.api_keys = list(api_keys or [])
        self.allow_cidrs = list(allow_cidrs or [])
        self.no_cache = no_cache
        self.extra_args = list(extra_args or [])
        self.extra_env = dict(extra_env or {})
        self._proc: subprocess.Popen[bytes] | None = None
        self._stderr_lines: list[str] = []
        self._stderr_lock = threading.Lock()

    @property
    def base_url(self) -> str:
        return f"http://{self.host}:{self.port}"

    @property
    def pid(self) -> int | None:
        return self._proc.pid if self._proc is not None else None

    @property
    def stderr_text(self) -> str:
        with self._stderr_lock:
            return "\n".join(self._stderr_lines)

    def start(self, timeout: float = 20.0) -> ServeProcess:
        if self._proc is not None:
            return self
        self.data_dir.mkdir(parents=True, exist_ok=True)
        binary = locate_binary(self._bin_path)
        cmd = [
            str(binary),
            "serve",
            "--host",
            self.host,
            "--port",
            str(self.port),
            "--data-dir",
            str(self.data_dir),
        ]
        if self.role:
            cmd.extend(["--role", self.role])
        for key in self.api_keys:
            cmd.extend(["--api-key", key])
        for cidr in self.allow_cidrs:
            cmd.extend(["--allow-cidr", cidr])
        if self.no_cache:
            cmd.append("--no-cache")
        cmd.extend(self.extra_args)

        env = r4_env(
            data_dir=self.data_dir,
            config_path=self.config_path,
            extra=self.extra_env,
        )
        with self._stderr_lock:
            self._stderr_lines.clear()

        self._proc = subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            cwd=str(REPO_ROOT),
        )
        threading.Thread(target=self._drain_stream, args=(self._proc.stderr,), daemon=True).start()
        threading.Thread(target=self._drain_stream, args=(self._proc.stdout,), daemon=True).start()

        self.wait_ready(timeout=timeout)
        return self

    def _drain_stream(self, stream: Any) -> None:
        if stream is None:
            return
        for line in iter(stream.readline, b""):
            with self._stderr_lock:
                self._stderr_lines.append(line.decode("utf-8", "replace").rstrip("\r\n"))

    def wait_ready(self, timeout: float = 20.0) -> None:
        deadline = time.monotonic() + timeout
        last_err: str = ""
        while time.monotonic() < deadline:
            if self._proc is None:
                raise RuntimeError("ServeProcess not started")
            rc = self._proc.poll()
            if rc is not None:
                raise RuntimeError(
                    f"`pagesift serve` exited early (rc={rc}) on {self.base_url}:\n{self.stderr_text}"
                )
            try:
                conn = http.client.HTTPConnection(self.host, self.port, timeout=1.0)
                conn.request("GET", "/healthz")
                resp = conn.getresponse()
                body = resp.read().decode("utf-8", "replace").strip()
                conn.close()
                if resp.status == 200 and body == "ok":
                    return
                last_err = f"status={resp.status} body={body!r}"
            except OSError as exc:
                last_err = str(exc)
            time.sleep(0.05)

        self.stop()
        raise TimeoutError(
            f"`pagesift serve` did not become healthy on {self.base_url} within {timeout}s "
            f"(last={last_err}):\n{self.stderr_text}"
        )

    def stop(self) -> None:
        if self._proc is not None:
            terminate_process(self._proc)
            self._proc = None

    def restart(self, *, timeout: float = 20.0) -> ServeProcess:
        self.stop()
        return self.start(timeout=timeout)

    def client(self, *, api_key: str | None = None, timeout: float = 30.0) -> ApiClient:
        return ApiClient(self.base_url, api_key=api_key, timeout=timeout)

    def __enter__(self) -> ServeProcess:
        return self.start()

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.stop()


class ApiClient:
    """HTTP client for PageSift API; returns HttpResponse without throwing on 4xx/5xx."""

    def __init__(
        self,
        base_url: str,
        *,
        api_key: str | None = None,
        timeout: float = 30.0,
    ) -> None:
        self.base_url = base_url.rstrip("/")
        parsed = urlparse(self.base_url)
        self._host = parsed.hostname or "127.0.0.1"
        self._port = parsed.port or (443 if parsed.scheme == "https" else 80)
        self._scheme = parsed.scheme or "http"
        self.api_key = api_key
        self.timeout = timeout

    def request(
        self,
        method: str,
        path: str,
        *,
        json_body: Any = None,
        raw_body: bytes | None = None,
        headers: dict[str, str] | None = None,
        params: Mapping[str, Any] | None = None,
        timeout: float | None = None,
    ) -> HttpResponse:
        if not path.startswith("/"):
            path = "/" + path
        if params:
            q_items = [(k, str(v)) for k, v in params.items() if v is not None]
            if q_items:
                sep = "&" if "?" in path else "?"
                path = f"{path}{sep}{urlencode(q_items)}"

        hdrs: dict[str, str] = {}
        if self.api_key:
            hdrs["Authorization"] = f"Bearer {self.api_key}"

        body_bytes: bytes | None = raw_body
        if json_body is not None:
            body_bytes = json.dumps(json_body, ensure_ascii=False).encode("utf-8")
            hdrs.setdefault("Content-Type", "application/json")

        if headers:
            hdrs.update(headers)

        eff_timeout = timeout if timeout is not None else self.timeout
        conn = (
            http.client.HTTPSConnection(self._host, self._port, timeout=eff_timeout)
            if self._scheme == "https"
            else http.client.HTTPConnection(self._host, self._port, timeout=eff_timeout)
        )
        try:
            conn.request(method.upper(), path, body=body_bytes, headers=hdrs)
            resp = conn.getresponse()
            raw = resp.read()
            resp_headers = {k.lower(): v for k, v in resp.getheaders()}
        finally:
            conn.close()

        text = raw.decode("utf-8", "replace")
        parsed_json: Any = None
        ct = resp_headers.get("content-type", "").lower()
        if "json" in ct or text.lstrip().startswith(("{", "[")):
            try:
                parsed_json = json.loads(text)
            except Exception:
                pass
        return HttpResponse(
            status=int(resp.status),
            headers=resp_headers,
            raw_bytes=raw,
            json_body=parsed_json,
            text=text,
        )

    def healthz(self) -> HttpResponse:
        return self.request("GET", HTTP_ROUTES_1_7["healthz"])

    def metrics(self) -> HttpResponse:
        return self.request("GET", HTTP_ROUTES_1_7["metrics"])

    def scrape(self, url: str, **options: Any) -> HttpResponse:
        payload = {"url": url, **options}
        return self.request("POST", HTTP_ROUTES_1_7["scrape"], json_body=payload)

    def parse_multipart(
        self,
        file_bytes: bytes,
        filename: str = "doc.bin",
        *,
        options: dict[str, Any] | None = None,
        url: str | None = None,
        content_type: str = "application/octet-stream",
        extra_fields: dict[str, str] | None = None,
    ) -> HttpResponse:
        boundary = f"----psE2EBoundary{uuid.uuid4().hex}"
        parts: list[bytes] = []

        def add_field(name: str, val: str) -> None:
            parts.append(
                (
                    f"--{boundary}\r\n"
                    f'Content-Disposition: form-data; name="{name}"\r\n\r\n'
                    f"{val}\r\n"
                ).encode("utf-8")
            )

        if options is not None:
            add_field("options", json.dumps(options, ensure_ascii=False))
        if url is not None:
            add_field("url", url)
        if extra_fields:
            for fk, fv in extra_fields.items():
                add_field(fk, fv)

        parts.append(
            (
                f"--{boundary}\r\n"
                f'Content-Disposition: form-data; name="file"; filename="{filename}"\r\n'
                f"Content-Type: {content_type}\r\n\r\n"
            ).encode("utf-8")
            + file_bytes
            + b"\r\n"
        )
        parts.append(f"--{boundary}--\r\n".encode("utf-8"))
        body = b"".join(parts)
        return self.request(
            "POST",
            HTTP_ROUTES_1_7["parse"],
            raw_body=body,
            headers={"Content-Type": f"multipart/form-data; boundary={boundary}"},
        )

    def batch_scrape(self, urls: list[str], **options: Any) -> HttpResponse:
        payload = {"urls": urls, **options}
        return self.request("POST", HTTP_ROUTES_1_7["batch_scrape"], json_body=payload)

    def crawl(self, url: str, **options: Any) -> HttpResponse:
        payload = {"url": url, **options}
        return self.request("POST", HTTP_ROUTES_1_7["crawl"], json_body=payload)

    def map(self, url: str, **options: Any) -> HttpResponse:
        payload = {"url": url, **options}
        return self.request("POST", HTTP_ROUTES_1_7["map"], json_body=payload)

    def job_status(self, path_or_id: str, *, kind: str = "crawl") -> HttpResponse:
        path = path_or_id if path_or_id.startswith("/") else f"/v2/{kind}/{path_or_id}"
        return self.request("GET", path)

    def job_cancel(self, path_or_id: str, *, kind: str = "crawl") -> HttpResponse:
        path = path_or_id if path_or_id.startswith("/") else f"/v2/{kind}/{path_or_id}"
        return self.request("DELETE", path)

    def sources_create(self, payload: dict[str, Any]) -> HttpResponse:
        return self.request("POST", HTTP_ROUTES_1_7["sources"], json_body=payload)

    def sources_list(self) -> HttpResponse:
        return self.request("GET", HTTP_ROUTES_1_7["sources"])

    def sources_get(self, source_id: str) -> HttpResponse:
        return self.request("GET", f"{HTTP_ROUTES_1_7['sources']}/{quote(source_id, safe='')}")

    def sources_delete(self, source_id: str) -> HttpResponse:
        return self.request("DELETE", f"{HTTP_ROUTES_1_7['sources']}/{quote(source_id, safe='')}")

    def sources_sync(self, source_id: str, payload: dict[str, Any] | None = None) -> HttpResponse:
        return self.request(
            "POST",
            f"{HTTP_ROUTES_1_7['sources']}/{quote(source_id, safe='')}/sync",
            json_body=payload or {},
        )

    def sources_state(self, source_id: str, *, as_of: str | None = None) -> HttpResponse:
        return self.request(
            "GET",
            f"{HTTP_ROUTES_1_7['sources']}/{quote(source_id, safe='')}/state",
            params={"asOf": as_of} if as_of else None,
        )

    def sources_deltas(self, source_id: str, *, limit: int | None = None) -> HttpResponse:
        return self.request(
            "GET",
            f"{HTTP_ROUTES_1_7['sources']}/{quote(source_id, safe='')}/deltas",
            params={"limit": limit} if limit is not None else None,
        )

    def context(
        self,
        subpath: str = "",
        *,
        method: str = "POST",
        payload: dict[str, Any] | None = None,
        params: Mapping[str, Any] | None = None,
    ) -> HttpResponse:
        base = HTTP_ROUTES_1_7["context"]
        path = f"{base}/{subpath.lstrip('/')}" if subpath else base
        return self.request(method, path, json_body=payload, params=params)

    def resolve(
        self,
        subpath: str = "",
        *,
        method: str = "POST",
        payload: dict[str, Any] | None = None,
        params: Mapping[str, Any] | None = None,
    ) -> HttpResponse:
        base = HTTP_ROUTES_1_7["resolve"]
        path = f"{base}/{subpath.lstrip('/')}" if subpath else base
        return self.request(method, path, json_body=payload, params=params)

    def jina_get(
        self,
        target_url: str,
        *,
        accept: str = "application/json",
        headers: dict[str, str] | None = None,
    ) -> HttpResponse:
        hdrs = {"Accept": accept}
        if headers:
            hdrs.update(headers)
        encoded = quote(target_url, safe=":/?&=%")
        return self.request("GET", f"{HTTP_ROUTES_1_7['jina_read']}/{encoded}", headers=hdrs)

    def jina_search(
        self,
        query: str,
        *,
        accept: str = "application/json",
        headers: dict[str, str] | None = None,
    ) -> HttpResponse:
        hdrs = {"Accept": accept}
        if headers:
            hdrs.update(headers)
        return self.request("GET", f"{HTTP_ROUTES_1_7['jina_search']}/{quote(query, safe='')}", headers=hdrs)

    def mesh(
        self,
        subpath: str = "",
        *,
        method: str = "POST",
        payload: dict[str, Any] | None = None,
        params: Mapping[str, Any] | None = None,
    ) -> HttpResponse:
        base = HTTP_ROUTES_1_8["mesh"]
        path = f"{base}/{subpath.lstrip('/')}" if subpath else base
        return self.request(method, path, json_body=payload, params=params)

    def compute(
        self,
        subpath: str = "",
        *,
        method: str = "POST",
        payload: dict[str, Any] | None = None,
        params: Mapping[str, Any] | None = None,
    ) -> HttpResponse:
        base = HTTP_ROUTES_1_8["compute"]
        path = f"{base}/{subpath.lstrip('/')}" if subpath else base
        return self.request(method, path, json_body=payload, params=params)

    def runtime(
        self,
        subpath: str = "",
        *,
        method: str = "POST",
        payload: dict[str, Any] | None = None,
        params: Mapping[str, Any] | None = None,
    ) -> HttpResponse:
        base = HTTP_ROUTES_1_8["runtime"]
        path = f"{base}/{subpath.lstrip('/')}" if subpath else base
        return self.request(method, path, json_body=payload, params=params)
