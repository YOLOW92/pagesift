//! Windows 浏览器发现、启动与 Job Object 进程树托管，以及远程端点解析。

use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use crate::error::{Error, Result};
pub(crate) use crate::launch_common::{LaunchSpec, PORT, check_args};
use crate::launch_common::{
    PROFILE_PREFIX, WindowsEnv, WsWaitOutcome, build_launch_args, forward_lines, free_port,
    playwright_browsers_with, wait_for_ws_url, windows_browser_install_paths,
    windows_candidate_names, windows_command_dirs, windows_playwright_cache,
};

const PATH_NAMES: &[&str] = &[
    "chrome.exe",
    "chromium.exe",
    "msedge.exe",
    "chrome",
    "chromium",
    "msedge",
];

const PLAYWRIGHT_EXECUTABLES: &[&str] = &[
    "chrome-headless-shell.exe",
    "headless_shell.exe",
    "chrome.exe",
];

fn is_executable(p: &Path) -> bool {
    p.metadata().map(|m| m.is_file()).unwrap_or(false)
}

pub(crate) fn executable_exists(path: &Path) -> bool {
    let s = path.as_os_str().to_string_lossy();
    let has_sep = path.components().count() > 1 || s.contains('\\') || s.contains('/');
    if has_sep {
        is_executable(path)
    } else {
        is_executable(path)
            || path
                .to_str()
                .is_some_and(|name| !name.is_empty() && find_command(&[name]).is_some())
    }
}

/// 在 Windows `PATH` 与常见用户/WinGet 目录中按顺序查找可执行文件（自动补全 `.exe` 后缀）。
pub(crate) fn find_command(names: &[&str]) -> Option<PathBuf> {
    let env = WindowsEnv::from_env();
    let dirs = windows_command_dirs(&env);
    let candidates = windows_candidate_names(names);
    dirs.into_iter()
        .flat_map(|dir| candidates.iter().map(move |n| dir.join(n)))
        .find(|p| is_executable(p))
}

/// 在 `PATH`、Windows 常见安装目录（Chrome / Chromium / Edge）和 Playwright 缓存里探测浏览器。
pub fn detect_browser() -> Option<PathBuf> {
    if let Some(p) = find_command(PATH_NAMES) {
        return Some(p);
    }
    let env = WindowsEnv::from_env();
    windows_browser_install_paths(&env)
        .into_iter()
        .find(|p| is_executable(p))
        .or_else(|| {
            windows_playwright_cache(&env).and_then(|c| {
                playwright_browsers_with(&c, PLAYWRIGHT_EXECUTABLES, is_executable)
                    .into_iter()
                    .next()
            })
        })
}

pub(crate) fn ensure_not_root() -> Result<()> {
    Ok(())
}

/// Windows 无 Unix `euid == 0` 沙箱限制，始终返回 `false`。
pub fn running_as_root() -> bool {
    false
}

/// 私有 Win32 Job Object 安全封装模块（唯一包含 `unsafe` FFI 的区域）。
mod win_job {
    #![deny(unsafe_op_in_unsafe_fn)]

    use core::ffi::c_void;
    use core::ptr::{NonNull, null, null_mut};
    use std::io;

    // [协议] Win32 进程创建标志 CREATE_NO_WINDOW (winbase.h)
    pub(super) const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // [协议] Win32 作业限制标志 JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE (winnt.h)
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    // [协议] Win32 JOBOBJECTINFOCLASS::JobObjectExtendedLimitInformation (winnt.h)
    const JOB_OBJECT_EXTENDED_LIMIT_INFO_CLASS: i32 = 9;

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *const c_void, lp_name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            h_job: *mut c_void,
            job_object_information_class: i32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: *mut c_void, h_process: *mut c_void) -> i32;
        fn TerminateJobObject(h_job: *mut c_void, u_exit_code: u32) -> i32;
        fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    /// 拥有独占所有权的 Win32 Job Object 内核句柄；随 `Drop` 自动关闭句柄。
    pub(super) struct JobObject(NonNull<c_void>);

    // SAFETY: Win32 Job Object 内核句柄与创建线程无关，且本类型独占该句柄所有权，
    // 跨线程传递或共享引用仅通过线程安全的内核 API 操作句柄。
    unsafe impl Send for JobObject {}
    // SAFETY: 同上；所有方法均不修改内部指针，内核句柄本身在 Win32 中线程安全。
    unsafe impl Sync for JobObject {}

    impl JobObject {
        pub(super) fn new_kill_on_close() -> io::Result<Self> {
            // SAFETY: 传入空安全属性与空名称创建匿名作业对象，并立即检查返回句柄非空。
            let raw = unsafe { CreateJobObjectW(null(), null()) };
            let Some(handle) = NonNull::new(raw) else {
                return Err(io::Error::last_os_error());
            };
            let job = Self(handle);
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let size = core::mem::size_of::<JobObjectExtendedLimitInformation>() as u32;
            // SAFETY: `job.0` 是刚创建且有效的 Job Object 句柄，`info` 按 `#[repr(C)]`
            // 布局匹配 `JobObjectExtendedLimitInformation` 且长度 `size` 准确。
            let ok = unsafe {
                SetInformationJobObject(
                    job.0.as_ptr(),
                    JOB_OBJECT_EXTENDED_LIMIT_INFO_CLASS,
                    (&raw const info).cast::<c_void>(),
                    size,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }

        pub(super) fn assign_process(&self, process_handle: *mut c_void) -> io::Result<()> {
            if process_handle.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "null process handle",
                ));
            }
            // SAFETY: `self.0` 为有效 Job 句柄，`process_handle` 由调用方取自存活的 `Child::raw_handle()` 且非空。
            let ok = unsafe { AssignProcessToJobObject(self.0.as_ptr(), process_handle) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub(super) fn terminate(&self, exit_code: u32) {
            // SAFETY: `self.0` 在 `Drop` 前始终保持为有效的 Job Object 句柄。
            unsafe {
                let _ = TerminateJobObject(self.0.as_ptr(), exit_code);
            }
        }
    }

    impl Drop for JobObject {
        fn drop(&mut self) {
            // SAFETY: `self.0` 由 `CreateJobObjectW` 独占创建，且仅在 `Drop` 中关闭一次。
            unsafe {
                let _ = CloseHandle(self.0.as_ptr());
            }
        }
    }

    pub(super) fn wait_handle(process_handle: *mut c_void, timeout_ms: u32) {
        if process_handle == null_mut() {
            return;
        }
        // SAFETY: `process_handle` 非空且源自尚未释放的 `Child::raw_handle()`，等待期间子进程句柄仍有效。
        unsafe {
            let _ = WaitForSingleObject(process_handle, timeout_ms);
        }
    }
}

/// 一个 Windows 浏览器子进程：绑定在 `KILL_ON_JOB_CLOSE` 的 Job Object 中，清理时整树终止。
/// 注意字段顺序：`job` 与 `child` 必须声明在 `_profile` 之前，确保先终止并等待进程树退出再删除临时目录。
pub(crate) struct BrowserProcess {
    job: Option<win_job::JobObject>,
    child: Child,
    pid: u32,
    ws_url: String,
    killed: bool,
    _profile: tempfile::TempDir,
}

impl BrowserProcess {
    pub async fn launch(spec: &LaunchSpec) -> Result<BrowserProcess> {
        let profile = tempfile::Builder::new().prefix(PROFILE_PREFIX).tempdir()?;
        let dir = profile.path().to_string_lossy().into_owned();
        let needs_port = spec
            .args_override
            .iter()
            .flatten()
            .chain(spec.extra_args.iter())
            .any(|a| a.contains(PORT));
        let port = if needs_port { Some(free_port()?) } else { None };
        let args = build_launch_args(spec, &dir, port)?;

        // Windows 上 Chrome 等依赖 TEMP/TMP 存放临时文件；指到配置目录内随进程一并清理。
        let tmp = profile.path().join("tmp");
        std::fs::create_dir(&tmp)?;
        let mut cmd = Command::new(&spec.executable);
        cmd.env("TEMP", &tmp).env("TMP", &tmp).args(&args);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .creation_flags(win_job::CREATE_NO_WINDOW);
        let mut child = cmd
            .spawn()
            .map_err(|e| Error::Launch(format!("{}: {e}", spec.executable.display())))?;
        let Some(pid) = child.id() else {
            return Err(Error::Launch("process exited immediately".into()));
        };
        let job = match win_job::JobObject::new_kill_on_close() {
            Ok(job) => match child.raw_handle() {
                Some(handle) => match job.assign_process(handle) {
                    Ok(()) => Some(job),
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "AssignProcessToJobObject failed; falling back to child kill"
                        );
                        None
                    }
                },
                None => None,
            },
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "CreateJobObjectW failed; falling back to child kill"
                );
                None
            }
        };
        let (tx, mut lines) = mpsc::unbounded_channel();
        if let Some(out) = child.stdout.take() {
            forward_lines(out, tx.clone());
        }
        if let Some(err) = child.stderr.take() {
            forward_lines(err, tx);
        }
        let mut process = BrowserProcess {
            job,
            child,
            pid,
            ws_url: String::new(),
            killed: false,
            _profile: profile,
        };

        match wait_for_ws_url(spec.timeout, port, &mut lines).await {
            WsWaitOutcome::Found(url) => process.ws_url = url,
            WsWaitOutcome::Exited { tail, sandbox_line } => {
                process.shutdown().await;
                if let Some(line) = sandbox_line {
                    return Err(Error::Launch(format!(
                        "the browser sandbox is unavailable ({}); pagesift never runs browsers with --no-sandbox",
                        line.trim()
                    )));
                }
                return Err(Error::Launch(format!(
                    "browser exited: {}",
                    tail.join(" | ")
                )));
            }
            WsWaitOutcome::TimedOut => {
                process.shutdown().await;
                return Err(Error::Launch(
                    "timed out waiting for the DevTools endpoint".into(),
                ));
            }
        }
        tokio::spawn(async move {
            while let Some(line) = lines.recv().await {
                tracing::trace!(target: "pagesift_cdp::browser", "{line}");
            }
        });
        Ok(process)
    }

    pub fn ws_url(&self) -> &str {
        &self.ws_url
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn kill_tree(&mut self) {
        if !self.killed {
            self.killed = true;
            if let Some(job) = self.job.take() {
                job.terminate(1);
                drop(job);
            }
            let _ = self.child.start_kill();
        }
    }

    /// 终止整个 Job Object 进程树并异步等待主进程退出，再释放临时目录。
    pub async fn shutdown(mut self) {
        self.kill_tree();
        let _ = self.child.wait().await;
    }
}

impl Drop for BrowserProcess {
    fn drop(&mut self) {
        self.kill_tree();
        if matches!(self.child.try_wait(), Ok(None))
            && let Some(handle) = self.child.raw_handle()
        {
            // [策略] Drop 同步清理时等待进程退出的有界超时毫秒数，避免 TempDir 删除遇到文件共享冲突
            win_job::wait_handle(handle, 200);
        }
    }
}
