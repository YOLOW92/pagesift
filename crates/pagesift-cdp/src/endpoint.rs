//! Resolve and SSRF-validate a remote CDP endpoint independently of local process support.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::error::{Error, Result};
use crate::guard::{
    Cidr, PrivateNetworkGuard, RequestGuard, SubRequest, Verdict, is_hard_blocked_remote_ip,
    is_loopback_remote_ip, is_public_ip,
};

/// 远程 CDP 端点的静态 SSRF 校验（用于配置构造期/预检）：
/// 允许环回地址（`127.0.0.0/8`、`::1`、`::ffff:127.0.0.0/8`、`localhost`、`*.localhost`）；
/// 拦截混淆 IPv4、云元数据域名、链路本地/未指定/组播地址（除非显式命中 `allow_cidrs`），
/// 以及未在 `allow_private_network` / `allow_cidrs` 放行内的内网地址与内部域名。
pub fn check_remote_url_static(
    endpoint: &str,
    allow_private_network: bool,
    allow_cidrs: &[Cidr],
) -> Result<()> {
    let trimmed = endpoint.trim();
    let url = url::Url::parse(trimmed).map_err(|e| Error::Connect(format!("{trimmed}: {e}")))?;
    match url.scheme() {
        "ws" | "http" => {}
        s => {
            return Err(Error::Connect(format!(
                "unsupported CDP endpoint scheme `{s}` (use ws:// or http://)"
            )));
        }
    }
    let Some(parsed_host) = url.host() else {
        return Err(Error::Connect("endpoint has no host".into()));
    };
    if let Some(raw) = raw_host(trimmed)
        && let url::Host::Ipv4(ip) = parsed_host
    {
        let raw_lower = raw.to_ascii_lowercase();
        if raw_lower != ip.to_string() {
            return Err(Error::Blocked {
                url: trimmed.to_owned(),
                reason: format!("non-canonical IP literal `{raw_lower}`"),
            });
        }
    }
    let check_ip = |ip: IpAddr| -> Result<()> {
        if is_hard_blocked_remote_ip(ip) {
            if allow_cidrs.iter().any(|c| c.contains(ip)) {
                return Ok(());
            }
            return Err(Error::Blocked {
                url: trimmed.to_owned(),
                reason: format!("remote CDP address {ip} is blocked"),
            });
        }
        if is_loopback_remote_ip(ip) {
            return Ok(());
        }
        if !is_public_ip(ip)
            && !allow_private_network
            && !allow_cidrs.iter().any(|c| c.contains(ip))
        {
            return Err(Error::Blocked {
                url: trimmed.to_owned(),
                reason: format!("non-public remote CDP address {ip}"),
            });
        }
        Ok(())
    };
    match parsed_host {
        url::Host::Ipv4(ip) => check_ip(IpAddr::V4(ip)),
        url::Host::Ipv6(ip) => check_ip(IpAddr::V6(ip)),
        url::Host::Domain(domain) => {
            let norm = domain.trim_end_matches('.').to_ascii_lowercase();
            if is_metadata_hostname(&norm) {
                return Err(Error::Blocked {
                    url: trimmed.to_owned(),
                    reason: format!("cloud metadata hostname `{norm}` blocked"),
                });
            }
            if is_internal_domain(&norm) && !allow_private_network {
                return Err(Error::Blocked {
                    url: trimmed.to_owned(),
                    reason: format!("internal remote CDP hostname `{norm}` blocked"),
                });
            }
            Ok(())
        }
    }
}

#[allow(dead_code)]
pub(crate) async fn resolve_endpoint(endpoint: &str) -> Result<String> {
    // [策略] 默认远程端点解析超时上限（秒）
    const DEFAULT_RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);
    let (ws, _) =
        resolve_and_check_remote(endpoint, &PrivateNetworkGuard, DEFAULT_RESOLVE_TIMEOUT).await?;
    Ok(ws)
}

/// 校验并解析远程 CDP 端点（`ws://` 或 `http://`）：
/// 1. 拒绝非 `ws`/`http` 协议与混淆 IPv4 字面量；
/// 2. 在 `timeout` 内解析域名并固定全部 IP（消除 DNS 重绑定窗口）；
/// 3. 对每个 IP 执行 SSRF 校验（硬性拦截链路本地云元数据/未指定/组播，放行标准环回，其余交由 `guard`）；
/// 4. `http://` 端点通过已校验的 `SocketAddr` 探测 `/json/version` 并校验返回的 `webSocketDebuggerUrl`。
pub(crate) async fn resolve_and_check_remote(
    endpoint: &str,
    guard: &dyn RequestGuard,
    timeout: Duration,
) -> Result<(String, Vec<SocketAddr>)> {
    let trimmed = endpoint.trim();
    let url = url::Url::parse(trimmed).map_err(|e| Error::Connect(format!("{trimmed}: {e}")))?;
    match url.scheme() {
        "ws" | "http" => {}
        s => {
            return Err(Error::Connect(format!(
                "unsupported CDP endpoint scheme `{s}` (use ws:// or http://)"
            )));
        }
    }
    let Some(parsed_host) = url.host() else {
        return Err(Error::Connect("endpoint has no host".into()));
    };
    let Some(host) = url.host_str() else {
        return Err(Error::Connect("endpoint has no host".into()));
    };
    if let Some(raw) = raw_host(trimmed)
        && let url::Host::Ipv4(ip) = parsed_host
    {
        let raw_lower = raw.to_ascii_lowercase();
        if raw_lower != ip.to_string() {
            return Err(Error::Blocked {
                url: trimmed.to_owned(),
                reason: format!("non-canonical IP literal `{raw_lower}`"),
            });
        }
    }
    // [协议] HTTP / WebSocket 默认端口 80（RFC 9110 / RFC 6455）
    let port = url.port().unwrap_or(80);
    let deadline = tokio::time::Instant::now() + timeout;

    let addrs: Vec<SocketAddr> = match parsed_host {
        url::Host::Ipv4(ip) => vec![SocketAddr::from((ip, port))],
        url::Host::Ipv6(ip) => vec![SocketAddr::from((ip, port))],
        url::Host::Domain(domain) => {
            let norm = domain.trim_end_matches('.').to_ascii_lowercase();
            if is_metadata_hostname(&norm) {
                return Err(Error::Blocked {
                    url: trimmed.to_owned(),
                    reason: format!("cloud metadata hostname `{norm}` blocked"),
                });
            }
            if is_internal_domain(&norm)
                && let Verdict::Block(reason) = guard
                    .check(&probe_req(&format!("http://{norm}:{port}/")))
                    .await
            {
                return Err(Error::Blocked {
                    url: trimmed.to_owned(),
                    reason,
                });
            }
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                return Err(Error::Connect("timed out resolving remote CDP host".into()));
            }
            let resolved = tokio::time::timeout(rem, tokio::net::lookup_host((domain, port)))
                .await
                .map_err(|_| Error::Connect("timed out resolving remote CDP host".into()))?
                .map_err(|e| {
                    Error::Connect(format!("failed to resolve remote CDP host `{domain}`: {e}"))
                })?;
            let list: Vec<SocketAddr> = resolved.collect();
            if list.is_empty() {
                return Err(Error::Connect(format!(
                    "no addresses resolved for remote CDP host `{domain}`"
                )));
            }
            list
        }
    };

    for addr in &addrs {
        check_remote_ip(trimmed, addr.ip(), port, guard).await?;
    }

    if url.scheme() == "ws" {
        return Ok((url.as_str().to_owned(), addrs));
    }

    let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
    if rem.is_zero() {
        return Err(Error::Connect("timed out reading /json/version".into()));
    }
    let fetch = async {
        let mut stream = connect_tcp_addrs(&addrs, rem).await?;
        let req = format!(
            "GET /json/version HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| Error::Connect(e.to_string()))?;
        // DevTools 的 HTTP 服务不一定按 Connection: close 断开，按 Content-Length 读。
        let mut buf = Vec::new();
        // [策略] 读取 /json/version 响应的单次缓冲区大小（8 KiB）
        let mut chunk = [0u8; 8192];
        loop {
            let n = stream
                .read(&mut chunk)
                .await
                .map_err(|e| Error::Connect(e.to_string()))?;
            buf.extend_from_slice(&chunk[..n]);
            // [策略] /json/version 响应大小上限 1 MiB
            if n == 0 || buf.len() > 1 << 20 || http_body_complete(&buf) {
                break;
            }
        }
        Ok::<_, Error>(buf)
    };
    let buf = tokio::time::timeout(rem, fetch)
        .await
        .map_err(|_| Error::Connect("timed out reading /json/version".into()))??;
    let text = String::from_utf8_lossy(&buf);
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b)
        .unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(body.trim())
        .map_err(|e| Error::Connect(format!("bad /json/version: {e}")))?;
    let ws = v
        .get("webSocketDebuggerUrl")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::Connect("no webSocketDebuggerUrl in /json/version".into()))?;
    let mut ws = url::Url::parse(ws).map_err(|e| Error::Connect(e.to_string()))?;
    if ws.scheme() != "ws" {
        return Err(Error::Connect(format!(
            "unexpected webSocketDebuggerUrl scheme `{}`",
            ws.scheme()
        )));
    }
    // 浏览器可能报出 localhost 之类的地址，换成调用方已校验过的主机和端口。
    ws.set_host(Some(host))
        .map_err(|_| Error::Connect("invalid host when rewriting webSocketDebuggerUrl".into()))?;
    ws.set_port(Some(port))
        .map_err(|_| Error::Connect("invalid port when rewriting webSocketDebuggerUrl".into()))?;
    if ws.host_str() != Some(host) {
        return Err(Error::Connect("webSocketDebuggerUrl host mismatch".into()));
    }
    Ok((ws.to_string(), addrs))
}

pub(crate) async fn connect_tcp_addrs(
    addrs: &[SocketAddr],
    timeout: Duration,
) -> Result<TcpStream> {
    if addrs.is_empty() {
        return Err(Error::Connect(
            "no resolved addresses for remote CDP endpoint".into(),
        ));
    }
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last_err = None;
    for (idx, addr) in addrs.iter().enumerate() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(Error::Connect(
                "timed out connecting to remote CDP endpoint".into(),
            ));
        }
        let left = addrs.len() - idx;
        let budget = if left > 1 {
            // [策略] 多解析地址时均匀分配剩余超时，单地址至少保留 200ms（不超过剩余预算）
            (remaining / left as u32).max(Duration::from_millis(200).min(remaining))
        } else {
            remaining
        };
        match tokio::time::timeout(budget, TcpStream::connect(*addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(e)) => last_err = Some(e.to_string()),
            Err(_) => last_err = Some("timed out connecting to remote CDP endpoint".into()),
        }
    }
    Err(Error::Connect(last_err.unwrap_or_else(|| {
        "failed to connect to remote CDP endpoint".into()
    })))
}

async fn check_remote_ip(
    endpoint: &str,
    ip: IpAddr,
    port: u16,
    guard: &dyn RequestGuard,
) -> Result<()> {
    if is_hard_blocked_remote_ip(ip) {
        if guard_allows_explicit_ip(guard, ip).await {
            return Ok(());
        }
        return Err(Error::Blocked {
            url: endpoint.to_owned(),
            reason: format!("remote CDP address {ip} is blocked"),
        });
    }
    if is_loopback_remote_ip(ip) {
        return Ok(());
    }
    let probe_url = match ip {
        IpAddr::V4(v4) => format!("http://{v4}:{port}/"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{port}/"),
    };
    if let Verdict::Block(reason) = guard.check(&probe_req(&probe_url)).await {
        return Err(Error::Blocked {
            url: endpoint.to_owned(),
            reason,
        });
    }
    Ok(())
}

async fn guard_allows_explicit_ip(guard: &dyn RequestGuard, ip: IpAddr) -> bool {
    if !matches!(
        guard.check(&probe_req("http://0.0.0.0/")).await,
        Verdict::Block(_)
    ) {
        return false;
    }
    let url = match ip {
        IpAddr::V4(v4) => format!("http://{v4}/"),
        IpAddr::V6(v6) => format!("http://[{v6}]/"),
    };
    matches!(guard.check(&probe_req(&url)).await, Verdict::Allow)
}

fn probe_req(url: &str) -> SubRequest {
    SubRequest {
        url: url.to_owned(),
        method: "GET".into(),
        resource_type: "Other".into(),
        is_main_document: false,
    }
}

fn raw_host(url: &str) -> Option<&str> {
    // [协议] URL scheme 与 authority 之间 "://" 分隔符长度为 3 字节（RFC 3986）
    let rest = &url[url.find("://")? + 3..];
    let end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if host.starts_with('[') {
        return None;
    }
    Some(host.rsplit_once(':').map_or(host, |(h, _)| h))
}

fn is_metadata_hostname(name: &str) -> bool {
    name == "metadata.google.internal"
        || name.ends_with(".metadata.google.internal")
        || name == "metadata.goog"
        || name.ends_with(".metadata.goog")
}

fn is_internal_domain(name: &str) -> bool {
    const SUFFIXES: &[&str] = &["local", "internal", "home.arpa"];
    SUFFIXES
        .iter()
        .any(|s| name == *s || name.ends_with(&format!(".{s}")))
}

fn http_body_complete(buf: &[u8]) -> bool {
    // [协议] HTTP/1.1 头部结束分隔符 "\r\n\r\n" 长度（RFC 9112）
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
    let len = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok());
    // [协议] 跳过 "\r\n\r\n" 4 字节头部结束分隔符（RFC 9112）
    len.is_some_and(|len| buf.len() >= end + 4 + len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guard::{AllowListGuard, BoxFuture, NetworkAllowList};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct AllowAllGuard;
    impl RequestGuard for AllowAllGuard {
        fn check<'a>(&'a self, _req: &'a SubRequest) -> BoxFuture<'a, Verdict> {
            Box::pin(async { Verdict::Allow })
        }
    }

    #[tokio::test]
    async fn resolve_endpoint_trims_ws_whitespace() {
        let resolved = resolve_endpoint("  ws://127.0.0.1:9222/devtools/browser/abc \n")
            .await
            .unwrap();
        assert_eq!(resolved, "ws://127.0.0.1:9222/devtools/browser/abc");
    }

    #[tokio::test]
    async fn resolve_endpoint_ipv6_http_rewrites_ws_host_and_port() {
        let listener = match TcpListener::bind("[::1]:0").await {
            Ok(l) => l,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::AddrNotAvailable | std::io::ErrorKind::Unsupported
                ) =>
            {
                return;
            }
            Err(e) => panic!("failed to bind [::1]:0: {e}"),
        };
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            assert!(
                req.contains(&format!("host: [::1]:{port}")),
                "unexpected request headers: {req}"
            );
            let body =
                r#"{"webSocketDebuggerUrl":"ws://localhost:9222/devtools/browser/ipv6-mock"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let resolved = resolve_endpoint(&format!("  http://[::1]:{port}  "))
            .await
            .unwrap();
        server.await.unwrap();
        assert_eq!(
            resolved,
            format!("ws://[::1]:{port}/devtools/browser/ipv6-mock")
        );
    }

    #[tokio::test]
    async fn resolve_and_check_remote_blocks_ssrf_and_allows_loopback() {
        for blocked in [
            "http://169.254.169.254:9222",
            "ws://169.254.169.254:9222/devtools/browser/1",
            "http://[fe80::1]:9222",
            "http://[::ffff:169.254.169.254]:9222",
            "http://[::a9fe:a9fe]:9222",
            "ws://[::169.254.169.254]:9222/devtools/browser/1",
            "http://0.0.0.0:9222",
            "ws://224.0.0.1:9222",
            "http://2130706433:9222",
            "ws://0177.0.0.1:9222",
            "http://10.0.0.1:9222",
            "ws://192.168.1.10:9222",
            "ws://metadata.google.internal:9222",
            "ws://cdp.internal:9222",
        ] {
            let err =
                resolve_and_check_remote(blocked, &PrivateNetworkGuard, Duration::from_secs(2))
                    .await
                    .unwrap_err();
            assert!(
                matches!(err, Error::Blocked { .. }),
                "expected Error::Blocked for {blocked}, got {err:?}"
            );
        }

        // 即使 guard 为放行全部的 SchemeGuard，链路本地/云元数据/未指定/组播仍强制拦截
        for hard_blocked in [
            "http://169.254.169.254:9222",
            "http://[::a9fe:a9fe]:9222",
            "ws://[::169.254.169.254]:9222/devtools/browser/1",
            "ws://[fe80::1]:9222",
            "http://0.0.0.0:9222",
            "ws://metadata.google.internal:9222",
        ] {
            let err =
                resolve_and_check_remote(hard_blocked, &AllowAllGuard, Duration::from_secs(2))
                    .await
                    .unwrap_err();
            assert!(
                matches!(err, Error::Blocked { .. }),
                "expected hard block for {hard_blocked}, got {err:?}"
            );
            let static_err = check_remote_url_static(hard_blocked, true, &[]).unwrap_err();
            assert!(
                matches!(static_err, Error::Blocked { .. }),
                "expected static hard block for {hard_blocked}, got {static_err:?}"
            );
        }
        check_remote_url_static("ws://[::1]:9222/devtools/browser/loopback", false, &[]).unwrap();

        // AllowListGuard 显式放行内网 CIDR 时可放行 10.0.0.0/8（仅测 ws:// 不建连）
        let mut allow = NetworkAllowList::default();
        allow.allow_cidr("10.0.0.0/8").unwrap();
        let allow_guard = AllowListGuard::new(allow);
        let ok = resolve_and_check_remote(
            "ws://10.0.0.5:9222/devtools/browser/ok",
            &allow_guard,
            Duration::from_secs(2),
        )
        .await;
        assert!(ok.is_ok(), "allow-listed CIDR should succeed: {ok:?}");

        // 环回地址在默认 PrivateNetworkGuard 下放行
        let (ws, addrs) = resolve_and_check_remote(
            "ws://127.0.0.1:9222/devtools/browser/loopback",
            &PrivateNetworkGuard,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(ws, "ws://127.0.0.1:9222/devtools/browser/loopback");
        assert_eq!(addrs, vec!["127.0.0.1:9222".parse().unwrap()]);
    }

    #[tokio::test]
    async fn resolve_and_check_remote_stalling_http_times_out_within_budget() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let _accept = tokio::spawn(async move {
            let (_sock, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        // wall-clock: 150ms endpoint timeout must fire well under 2s (legacy hardcoded timeout was 10s)
        let started = std::time::Instant::now();
        let res = resolve_and_check_remote(
            &format!("http://127.0.0.1:{port}"),
            &PrivateNetworkGuard,
            Duration::from_millis(150),
        )
        .await;
        assert!(
            matches!(res, Err(Error::Connect(_))),
            "expected Error::Connect, got {res:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stalling /json/version took {:?}",
            started.elapsed()
        );
    }
}
