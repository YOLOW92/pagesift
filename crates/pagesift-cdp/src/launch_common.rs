//! 跨平台浏览器启动辅助逻辑：参数校验与构造、端口探测、CDP 端点等待与 Playwright/Windows 路径发现。

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::error::{Error, Result};

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const PROFILE_PREFIX: &str = "pagesift-cdp-";
pub(crate) const USER_DATA_DIR: &str = "{user_data_dir}";
/// 参数里的 `{port}` 会换成启动前挑好的空闲端口。命令行和 Chrome 不同的浏览器（Lightpanda、
/// obscura、moli）用它指定 CDP 端口，启动后从标准的 `/json/version` 读调试地址。
pub(crate) const PORT: &str = "{port}";

/// 关闭沙箱、关闭同源策略、伪装 UA、把调试端口暴露到外网的参数一律拒绝。
pub(crate) const FORBIDDEN_ARGS: &[&str] = &[
    "no-sandbox",
    "disable-setuid-sandbox",
    "disable-gpu-sandbox",
    "disable-seccomp-filter-sandbox",
    "disable-namespace-sandbox",
    "no-zygote-sandbox",
    "disable-web-security",
    "user-agent",
    "remote-debugging-address",
];

pub(crate) fn check_args(args: &[String]) -> Result<()> {
    for arg in args {
        let key = arg
            .trim_start_matches('-')
            .split('=')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if FORBIDDEN_ARGS.contains(&key.as_str()) {
            return Err(Error::ForbiddenArgument(arg.clone()));
        }
    }
    Ok(())
}

pub(crate) fn default_args() -> Vec<String> {
    [
        "--headless=new",
        "--remote-debugging-port=0",
        "--user-data-dir={user_data_dir}",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-background-networking",
        "--disable-component-update",
        "--disable-sync",
        "--disable-extensions",
        "--disable-default-apps",
        "--disable-breakpad",
        "--disable-crash-reporter",
        "--disable-background-timer-throttling",
        "--disable-renderer-backgrounding",
        "--disable-backgrounding-occluded-windows",
        "--disable-features=Translate,MediaRouter,OptimizationHints",
        "--password-store=basic",
        "--use-mock-keychain",
        "--mute-audio",
        "--hide-scrollbars",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

#[derive(Debug, Clone)]
pub(crate) struct LaunchSpec {
    pub executable: PathBuf,
    /// 替换默认参数（给 obscura、moli 这类命令行不同的浏览器用）。
    pub args_override: Option<Vec<String>>,
    pub extra_args: Vec<String>,
    pub timeout: Duration,
}

/// 校验并展开启动参数（`{user_data_dir}` / `{port}`）；默认 Chrome 参数末尾附加 `about:blank`。
pub(crate) fn build_launch_args(
    spec: &LaunchSpec,
    dir: &str,
    port: Option<u16>,
) -> Result<Vec<String>> {
    let mut args = spec.args_override.clone().unwrap_or_else(default_args);
    args.extend(spec.extra_args.iter().cloned());
    check_args(&args)?;
    let mut expanded: Vec<String> = args
        .iter()
        .map(|a| {
            let a = a.replace(USER_DATA_DIR, dir);
            match port {
                Some(p) => a.replace(PORT, &p.to_string()),
                None => a,
            }
        })
        .collect();
    // Chrome 需要一个初始页；自定义参数的浏览器（Lightpanda 等）不认这个参数
    if spec.args_override.is_none() {
        expanded.push("about:blank".into());
    }
    Ok(expanded)
}

/// 挑一个本机空闲端口（绑定 0 端口再放开）。
pub(crate) fn free_port() -> Result<u16> {
    let l = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(l.local_addr()?.port())
}

/// 从 CDP 标准的 `/json/version` 读浏览器级 WebSocket 地址；服务还没起来时返回 `None`。
pub(crate) async fn json_version_ws_url(port: u16) -> Option<String> {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .ok()?;
    let req = format!(
        "GET /json/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    s.write_all(req.as_bytes()).await.ok()?;
    // 有的实现回完不关连接：读到完整的头和 Content-Length 那么长的正文就停
    let mut buf = Vec::new();
    let body = tokio::time::timeout(Duration::from_secs(2), async {
        // [策略] CDP /json/version HTTP 响应读取缓冲区大小（4 KiB）
        let mut chunk = [0u8; 4096];
        loop {
            let n = s.read(&mut chunk).await.ok()?;
            buf.extend_from_slice(&chunk[..n]);
            // [协议] HTTP/1.1 头部结束分隔符 "\r\n\r\n" 长度（RFC 9112）
            if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                let len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok());
                // [协议] 跳过 "\r\n\r\n" 4 字节头部结束分隔符（RFC 9112）
                let body = &buf[end + 4..];
                if n == 0 || len.is_some_and(|l| body.len() >= l) {
                    return Some(body.to_vec());
                }
            } else if n == 0 {
                return None;
            }
        }
    })
    .await
    .ok()??;
    let v: serde_json::Value = serde_json::from_slice(&body).ok()?;
    let url = v.get("webSocketDebuggerUrl")?.as_str()?;
    // 有的实现写 localhost；统一连回 127.0.0.1，免得解析成 ::1 连不上
    Some(url.replacen("ws://localhost:", "ws://127.0.0.1:", 1))
}

pub(crate) fn find_ws_url(line: &str) -> Option<String> {
    let start = line.find("ws://")?;
    let url = line[start..].split_whitespace().next()?;
    Some(url.to_owned())
}

pub(crate) fn forward_lines<R: AsyncRead + Unpin + Send + 'static>(
    r: R,
    tx: mpsc::UnboundedSender<String>,
) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
}

pub(crate) enum WsWaitOutcome {
    Found(String),
    Exited {
        tail: Vec<String>,
        sandbox_line: Option<String>,
    },
    TimedOut,
}

/// 在超时前同时监听 stdout/stderr 输出的 `ws://` 与端口 `/json/version` 轮询。
pub(crate) async fn wait_for_ws_url(
    timeout: Duration,
    port: Option<u16>,
    lines: &mut mpsc::UnboundedReceiver<String>,
) -> WsWaitOutcome {
    let mut tail: Vec<String> = Vec::new();
    let mut sandbox_line: Option<String> = None;
    let found = tokio::time::timeout(timeout, async {
        // 指定了端口的浏览器：轮询 /json/version，和读输出同时进行，哪个先拿到地址用哪个
        let probe = async {
            let Some(port) = port else {
                return std::future::pending::<Option<String>>().await;
            };
            loop {
                if let Some(url) = json_version_ws_url(port).await {
                    return Some(url);
                }
                // [策略] 启动阶段轮询 /json/version 的间隔毫秒数
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        };
        tokio::pin!(probe);
        loop {
            let line = tokio::select! {
                url = &mut probe => return url,
                line = lines.recv() => line,
            };
            let Some(line) = line else { break };
            if let Some(url) = find_ws_url(&line) {
                return Some(url);
            }
            if sandbox_line.is_none() && line.to_ascii_lowercase().contains("sandbox") {
                sandbox_line = Some(line.clone());
            }
            // [策略] 启动失败时保留最后 8 行输出作为诊断上下文
            if tail.len() == 8 {
                tail.remove(0);
            }
            tail.push(line);
        }
        None
    })
    .await;
    // 读完输出（进程退出）也可能是因为浏览器把日志写进了文件；端口模式再给探测一次机会
    let found = match (found, port) {
        (Ok(None), Some(p)) => Ok(json_version_ws_url(p).await),
        (f, _) => f,
    };
    match found {
        Ok(Some(url)) => WsWaitOutcome::Found(url),
        Ok(None) => WsWaitOutcome::Exited { tail, sandbox_line },
        Err(_) => WsWaitOutcome::TimedOut,
    }
}

/// Playwright 下载的浏览器目录按版本号降序匹配指定的可执行文件名列表。
pub(crate) fn playwright_browsers_with<F>(
    cache: &Path,
    executables: &[&str],
    is_exec: F,
) -> Vec<PathBuf>
where
    F: Fn(&Path) -> bool,
{
    // 版本目录名形如 chromium-1243、chromium_headless_shell-1243
    let version = |name: &str| {
        name.rsplit('-')
            .next()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0)
    };
    let mut versions: Vec<(u32, PathBuf)> = std::fs::read_dir(cache)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            name.starts_with("chromium")
                .then(|| (version(&name), e.path()))
        })
        .collect();
    versions.sort_by_key(|v| std::cmp::Reverse(v.0));
    versions
        .into_iter()
        .flat_map(|(_, dir)| {
            let mut subdirs: Vec<PathBuf> = std::fs::read_dir(&dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .collect();
            subdirs.sort();
            subdirs
        })
        .flat_map(|sub| executables.iter().map(move |n| sub.join(n)))
        .filter(|p| is_exec(p))
        .collect()
}

/// Windows 路径与环境变量快照，便于在非 Windows 宿主上对发现规则做纯函数单元测试。
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Default, Clone)]
pub(crate) struct WindowsEnv {
    pub path: Option<OsString>,
    pub program_files: Option<PathBuf>,
    pub program_files_x86: Option<PathBuf>,
    pub local_app_data: Option<PathBuf>,
    pub user_profile: Option<PathBuf>,
    pub playwright_browsers_path: Option<PathBuf>,
}

impl WindowsEnv {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn from_env() -> Self {
        let non_empty = |name: &str| env_var_ci(name).filter(|v| !v.is_empty());
        let path_var = |name: &str| non_empty(name).map(PathBuf::from);
        let program_files = path_var("ProgramFiles")
            .or_else(|| cfg!(windows).then(|| PathBuf::from(r"C:\Program Files")));
        let program_files_x86 = path_var("ProgramFiles(x86)")
            .or_else(|| cfg!(windows).then(|| PathBuf::from(r"C:\Program Files (x86)")));
        Self {
            path: non_empty("PATH"),
            program_files,
            program_files_x86,
            local_app_data: path_var("LocalAppData"),
            user_profile: path_var("USERPROFILE"),
            playwright_browsers_path: path_var("PLAYWRIGHT_BROWSERS_PATH"),
        }
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn env_var_ci(name: &str) -> Option<OsString> {
    std::env::var_os(name).or_else(|| {
        std::env::vars_os()
            .find(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
    })
}

/// Windows 命令搜索目录：`PATH` + `%LocalAppData%\Microsoft\WinGet\Links` +
/// `%LocalAppData%\Programs` + `%USERPROFILE%\.local\bin` + `%USERPROFILE%\bin`（去重保序）。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_command_dirs(env: &WindowsEnv) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = env
        .path
        .as_ref()
        .map(|p| std::env::split_paths(p).collect())
        .unwrap_or_default();
    if let Some(local) = &env.local_app_data {
        dirs.push(local.join("Microsoft").join("WinGet").join("Links"));
        dirs.push(local.join("Programs"));
    }
    if let Some(profile) = &env.user_profile {
        dirs.push(profile.join(".local").join("bin"));
        dirs.push(profile.join("bin"));
    }
    let mut seen = HashSet::new();
    dirs.retain(|d| !d.as_os_str().is_empty() && seen.insert(d.clone()));
    dirs
}

/// 展开 Windows 候选可执行文件名：不以 `.exe` 结尾的名字优先尝试 `<name>.exe`，再尝试原名。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_candidate_names(names: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |s: String| {
        if seen.insert(s.to_ascii_lowercase()) {
            out.push(s);
        }
    };
    for &name in names {
        if name.is_empty() {
            continue;
        }
        if name.to_ascii_lowercase().ends_with(".exe") {
            push(name.to_string());
        } else {
            push(format!("{name}.exe"));
            push(name.to_string());
        }
    }
    out
}

/// Windows 常见浏览器固定安装位置，按 Chrome → Chromium → Edge 优先级排列。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_browser_install_paths(env: &WindowsEnv) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let push_if = |out: &mut Vec<PathBuf>, base: Option<&PathBuf>, parts: &[&str]| {
        if let Some(base) = base {
            let mut p = base.clone();
            for part in parts {
                p = p.join(part);
            }
            out.push(p);
        }
    };
    push_if(
        &mut out,
        env.program_files.as_ref(),
        &["Google", "Chrome", "Application", "chrome.exe"],
    );
    push_if(
        &mut out,
        env.program_files_x86.as_ref(),
        &["Google", "Chrome", "Application", "chrome.exe"],
    );
    push_if(
        &mut out,
        env.local_app_data.as_ref(),
        &["Google", "Chrome", "Application", "chrome.exe"],
    );
    push_if(
        &mut out,
        env.program_files.as_ref(),
        &["Chromium", "Application", "chrome.exe"],
    );
    push_if(
        &mut out,
        env.local_app_data.as_ref(),
        &["Chromium", "Application", "chrome.exe"],
    );
    push_if(
        &mut out,
        env.program_files.as_ref(),
        &["Microsoft", "Edge", "Application", "msedge.exe"],
    );
    push_if(
        &mut out,
        env.program_files_x86.as_ref(),
        &["Microsoft", "Edge", "Application", "msedge.exe"],
    );
    push_if(
        &mut out,
        env.local_app_data.as_ref(),
        &["Microsoft", "Edge", "Application", "msedge.exe"],
    );
    out
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_playwright_cache(env: &WindowsEnv) -> Option<PathBuf> {
    if let Some(p) = &env.playwright_browsers_path
        && !p.as_os_str().is_empty()
    {
        return Some(p.clone());
    }
    env.local_app_data.as_ref().map(|d| d.join("ms-playwright"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::EngineKind;

    #[test]
    fn engine_kind_parse_accepts_edge_and_rejects_unknown() {
        assert_eq!(EngineKind::parse("edge"), Some(EngineKind::Chrome));
        assert_eq!(EngineKind::parse("Edge"), Some(EngineKind::Chrome));
        assert_eq!(EngineKind::parse("chrome"), Some(EngineKind::Chrome));
        assert_eq!(EngineKind::parse("chromium"), Some(EngineKind::Chrome));
        assert_eq!(
            EngineKind::parse("lightpanda"),
            Some(EngineKind::Lightpanda)
        );
        assert_eq!(EngineKind::parse("moli"), Some(EngineKind::Moli));
        assert_eq!(EngineKind::parse(""), None);
        assert_eq!(EngineKind::parse("firefox"), None);
    }

    #[test]
    fn engine_kind_from_path_handles_windows_executables() {
        assert_eq!(
            EngineKind::from_path(Path::new(
                "C:/Program Files/Microsoft/Edge/Application/msedge.exe"
            )),
            EngineKind::Chrome
        );
        assert_eq!(
            EngineKind::from_path(Path::new("C:/Tools/lightpanda.exe")),
            EngineKind::Lightpanda
        );
        assert_eq!(
            EngineKind::from_path(Path::new("lightpanda-x86_64-windows.exe")),
            EngineKind::Lightpanda
        );
        assert_eq!(
            EngineKind::from_path(Path::new("moli.exe")),
            EngineKind::Moli
        );
    }

    #[test]
    fn windows_command_dirs_orders_and_deduplicates() {
        let local = PathBuf::from("AppDataLocal");
        let winget = local.join("Microsoft").join("WinGet").join("Links");
        let joined_path = std::env::join_paths([
            PathBuf::from("FirstBin"),
            winget.clone(),
            PathBuf::from(""),
            PathBuf::from("FirstBin"),
        ])
        .unwrap();
        let env = WindowsEnv {
            path: Some(joined_path),
            local_app_data: Some(local.clone()),
            user_profile: Some(PathBuf::from("UserHome")),
            ..Default::default()
        };
        assert_eq!(
            windows_command_dirs(&env),
            vec![
                PathBuf::from("FirstBin"),
                winget,
                local.join("Programs"),
                PathBuf::from("UserHome").join(".local").join("bin"),
                PathBuf::from("UserHome").join("bin"),
            ]
        );
    }

    #[test]
    fn windows_candidate_names_expands_exe_without_duplicates() {
        assert_eq!(
            windows_candidate_names(&["", "lightpanda", "chrome.exe", "lightpanda.exe", "MOLI"]),
            vec![
                "lightpanda.exe",
                "lightpanda",
                "chrome.exe",
                "MOLI.exe",
                "MOLI",
            ]
        );
    }

    #[test]
    fn windows_browser_install_paths_follows_chrome_chromium_edge_priority() {
        let env = WindowsEnv {
            program_files: Some(PathBuf::from("PF")),
            program_files_x86: Some(PathBuf::from("PF86")),
            local_app_data: Some(PathBuf::from("LAD")),
            ..Default::default()
        };
        let paths = windows_browser_install_paths(&env);
        assert_eq!(
            paths,
            vec![
                PathBuf::from("PF/Google/Chrome/Application/chrome.exe"),
                PathBuf::from("PF86/Google/Chrome/Application/chrome.exe"),
                PathBuf::from("LAD/Google/Chrome/Application/chrome.exe"),
                PathBuf::from("PF/Chromium/Application/chrome.exe"),
                PathBuf::from("LAD/Chromium/Application/chrome.exe"),
                PathBuf::from("PF/Microsoft/Edge/Application/msedge.exe"),
                PathBuf::from("PF86/Microsoft/Edge/Application/msedge.exe"),
                PathBuf::from("LAD/Microsoft/Edge/Application/msedge.exe"),
            ]
        );
        assert!(windows_browser_install_paths(&WindowsEnv::default()).is_empty());
    }

    #[test]
    fn windows_playwright_cache_prefers_explicit_env_and_picks_newest() {
        let tmp = tempfile::tempdir().unwrap();
        let explicit = tmp.path().join("custom-pw");
        let local = tmp.path().join("local");
        let env_explicit = WindowsEnv {
            local_app_data: Some(local.clone()),
            playwright_browsers_path: Some(explicit.clone()),
            ..Default::default()
        };
        assert_eq!(windows_playwright_cache(&env_explicit), Some(explicit));

        let env_default = WindowsEnv {
            local_app_data: Some(local.clone()),
            ..Default::default()
        };
        let cache = windows_playwright_cache(&env_default).unwrap();
        assert_eq!(cache, local.join("ms-playwright"));

        let old_dir = cache.join("chromium-1100").join("chrome-win");
        let new_dir = cache
            .join("chromium_headless_shell-1245")
            .join("chrome-win");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&new_dir).unwrap();
        std::fs::write(old_dir.join("chrome.exe"), b"").unwrap();
        std::fs::write(new_dir.join("chrome-headless-shell.exe"), b"").unwrap();

        let found =
            playwright_browsers_with(&cache, &["chrome-headless-shell.exe", "chrome.exe"], |p| {
                p.is_file()
            });
        assert_eq!(
            found,
            vec![
                new_dir.join("chrome-headless-shell.exe"),
                old_dir.join("chrome.exe"),
            ]
        );
    }

    #[test]
    fn build_launch_args_replaces_placeholders_and_rejects_forbidden_flags() {
        let default_spec = LaunchSpec {
            executable: PathBuf::from("chrome.exe"),
            args_override: None,
            extra_args: vec!["--window-size=1280,720".into()],
            timeout: Duration::from_secs(5),
        };
        let args = build_launch_args(&default_spec, "/tmp/prof", None).unwrap();
        assert!(args.contains(&"--user-data-dir=/tmp/prof".to_string()));
        assert!(args.contains(&"--window-size=1280,720".to_string()));
        assert_eq!(args.last().map(String::as_str), Some("about:blank"));

        let override_spec = LaunchSpec {
            executable: PathBuf::from("lightpanda.exe"),
            args_override: Some(vec!["serve".into(), "--port".into(), "{port}".into()]),
            extra_args: vec![],
            timeout: Duration::from_secs(5),
        };
        let oargs = build_launch_args(&override_spec, "/tmp/prof", Some(9222)).unwrap();
        assert_eq!(oargs, vec!["serve", "--port", "9222"]);

        let bad_spec = LaunchSpec {
            executable: PathBuf::from("chrome.exe"),
            args_override: None,
            extra_args: vec!["--no-sandbox".into()],
            timeout: Duration::from_secs(5),
        };
        assert!(matches!(
            build_launch_args(&bad_spec, "/tmp/prof", None),
            Err(Error::ForbiddenArgument(_))
        ));
    }

    #[test]
    fn find_ws_url_extracts_devtools_endpoint() {
        assert_eq!(
            find_ws_url("DevTools listening on ws://127.0.0.1:9222/devtools/browser/abc\r\n"),
            Some("ws://127.0.0.1:9222/devtools/browser/abc".into())
        );
        assert_eq!(find_ws_url("normal log line"), None);
    }
}
