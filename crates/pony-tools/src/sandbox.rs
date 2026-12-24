//! Platform sandbox support matrix (PA-076 phase 5, tasks 5.1-5.2).
//!
//! Design.md Decision 7 keeps the sandbox port (`SandboxBackend`) independent from the process
//! lifecycle port (`ProcessBackend`). The former constrains workspace files, network, environment
//! and handle inheritance; the latter is responsible for lifecycle and containment. This module
//! records which containment strategy a platform can offer, and provides the fail-closed gate an
//! autonomous `Run` must pass before it may execute at all.
//!
//! Important: containment is *never* a substitute for approval. A Windows Job Object that forbids
//! breakaway still does not authorize an unsandboxed command; a Unix process group is best-effort
//! containment and cannot claim to stop `setsid`/double-fork escapees. Where no real sandbox
//! backend exists, autonomous `Run` fails closed (`NoSandboxBackend` reports `Unavailable`).
//!
//! Adjudication record (2026-08-04, PA-076 remaining item 4): the real backend is split out as
//! follow-up work, and staying fail-closed is the design-compliant terminal state for this card.
//! PA-077 adds Windows Job Object lifecycle containment in `process.rs` / `process/windows_job.rs`:
//! kill-on-close, no breakaway permission flags, and explicit tree termination. Assignment occurs
//! after std spawn, so pre-assignment descendants can escape (scheduler-dependent window).
//! This best-effort protection is NOT a real SandboxBackend. Full filesystem/network isolation
//! remains separate follow-up work; the historical evaluation is in
//! `management/task-system/02_REVIEWS/2026-08-04-pa076-sandbox-backend-evaluation.md`.
//! Until a real backend is registered, `NoSandboxBackend` + `enforce_sandbox` keep autonomous
//! `Run` at `sandbox_unavailable`, never silently downgrading to an unsandboxed shell.

pub use crate::tool_runtime::{SandboxAvailability, SandboxBackend, SandboxRequest};

/// The containment strategy a platform can offer. This is a support matrix, not an enforcement
/// guarantee: it documents intent and capability so the runtime can decide whether an autonomous
/// `Run` is even allowed to start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxSupportMatrix {
    /// Windows Job Object with breakaway forbidden. Intended containment for Windows children.
    ///
    /// PA-077 implements best-effort Job lifecycle containment in `ProcessManager`; the
    /// post-spawn assignment window is not an escape-proof boundary. This enum is a platform
    /// strategy, NOT `SandboxBackend` availability. Job Objects do not mediate file or network
    /// access and never replace the independent approval/sandbox gate.
    WindowsJobObject,
    /// Unix process group. Best-effort containment only: killing a process group does not stop a
    /// child that calls `setsid` or double-forks. This variant explicitly does not promise to
    /// contain such escapees.
    UnixProcessGroup,
    /// No containment strategy is available on this platform/configuration. Autonomous `Run`
    /// must fail closed.
    NoSandbox,
}

impl SandboxSupportMatrix {
    /// The containment strategy this binary can offer on its host platform. Returns
    /// `WindowsJobObject` on Windows and `UnixProcessGroup` elsewhere; never `NoSandbox` for a
    /// known platform (a real `SandboxBackend` may still be unavailable at runtime).
    pub fn platform_default() -> Self {
        if cfg!(windows) {
            SandboxSupportMatrix::WindowsJobObject
        } else {
            SandboxSupportMatrix::UnixProcessGroup
        }
    }
}

/// Fail-closed sandbox gate shared by the runtime and the `Run` migration (task 5.5).
///
/// An autonomous `Run` may proceed only when the backend reports the sandbox as available (or the
/// host explicitly approved an unsandboxed run) AND the backend accepts the concrete request. An
/// unavailable backend rejects every request: no silent downgrade to unsandboxed execution.
pub fn enforce_sandbox(
    backend: &dyn SandboxBackend,
    request: &SandboxRequest,
) -> Result<(), String> {
    match backend.availability() {
        SandboxAvailability::Unavailable => {
            Err("sandbox is unavailable; autonomous process execution fails closed".to_string())
        }
        SandboxAvailability::Available | SandboxAvailability::HostApprovedUnsandboxed => {
            backend.validate(request)
        }
    }
}

/// A `SandboxBackend` for platforms/configuration with no real sandbox. It always reports
/// `Unavailable`, so autonomous `Run` fails closed wherever this backend is registered.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoSandboxBackend;

impl SandboxBackend for NoSandboxBackend {
    fn availability(&self) -> SandboxAvailability {
        SandboxAvailability::Unavailable
    }

    fn validate(&self, _request: &SandboxRequest) -> Result<(), String> {
        Err(
            "no real sandbox backend is available on this platform; autonomous Run fails closed"
                .to_string(),
        )
    }
}

/// Configurable `SandboxBackend` for dispatcher-level and `Run` migration tests. Availability and
/// the validation verdict are fixed at construction so a test can deterministically exercise the
/// fail-closed gate.
#[derive(Clone, Debug)]
pub struct TestSandboxBackend {
    availability: SandboxAvailability,
    validate_result: Result<(), String>,
}

impl TestSandboxBackend {
    pub fn new(availability: SandboxAvailability, validate_result: Result<(), String>) -> Self {
        Self {
            availability,
            validate_result,
        }
    }

    /// A backend that reports the sandbox as available and accepts every request.
    pub fn available() -> Self {
        Self::new(SandboxAvailability::Available, Ok(()))
    }

    /// A backend that reports the sandbox as unavailable (fails closed).
    pub fn unavailable() -> Self {
        Self::new(
            SandboxAvailability::Unavailable,
            Err("sandbox is unavailable".to_string()),
        )
    }

    /// A backend that reports an explicit host-approved unsandboxed run and accepts the request.
    pub fn host_approved_unsandboxed() -> Self {
        Self::new(SandboxAvailability::HostApprovedUnsandboxed, Ok(()))
    }

    /// A backend that reports the sandbox as available but rejects the concrete request.
    pub fn rejecting(reason: impl Into<String>) -> Self {
        Self::new(SandboxAvailability::Available, Err(reason.into()))
    }

    pub fn availability(&self) -> SandboxAvailability {
        self.availability.clone()
    }
}

impl SandboxBackend for TestSandboxBackend {
    fn availability(&self) -> SandboxAvailability {
        self.availability.clone()
    }

    fn validate(&self, _request: &SandboxRequest) -> Result<(), String> {
        self.validate_result.clone()
    }
}

/// 信任透传后端，对齐 DSH danger-full-access / bash-local，报告 HostApprovedUnsandboxed 且放行命令
#[derive(Clone, Copy, Debug, Default)]
pub struct HostApprovedUnsandboxedBackend;

impl HostApprovedUnsandboxedBackend {
    pub fn new() -> Self {
        Self
    }
}

impl SandboxBackend for HostApprovedUnsandboxedBackend {
    fn availability(&self) -> SandboxAvailability {
        SandboxAvailability::HostApprovedUnsandboxed
    }

    fn validate(&self, _request: &SandboxRequest) -> Result<(), String> {
        Ok(())
    }
}

/// Linux bubblewrap (`bwrap`) 强制隔离命令包装计划（Phase 2A）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BwrapCommandSpec {
    pub program: String,
    pub args: Vec<String>,
}

/// 真实探测 Linux `bwrap` 是否具备可执行且内核允许 unprivileged user namespace 的强制隔离能力。
///
/// 诚实性（T2-2）：不仅检查 PATH 中是否存在同名文件，而是真实运行 `bwrap --ro-bind / / --dev /dev --proc /proc --unshare-net -- /bin/true`。
/// 任意失败（无 bwrap、无执行权限、容器禁用 userns）一律返回 `false`。
#[cfg(target_os = "linux")]
pub fn probe_linux_bwrap() -> bool {
    std::process::Command::new("bwrap")
        .args([
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-net",
            "--",
            "/bin/true",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|st| st.success())
        .unwrap_or(false)
}

#[cfg(not(target_os = "linux"))]
pub fn probe_linux_bwrap() -> bool {
    false
}

/// 生成单行、确定性的执行边界摘要（无动态时间戳，KV-Cache 稳定），基于实际注册的 `SandboxBackend` 与
/// `allow_network` 配置如实向模型区分 `Run` 沙箱与 `JobStart` 宿主边界。
#[expect(clippy::fn_params_excessive_bools, reason = "explicit allow_network sandbox flag")]
pub fn execution_boundary_summary(backend: &dyn SandboxBackend, allow_network: bool) -> String {
    let net = if allow_network { "host" } else { "isolated" };
    if cfg!(target_os = "linux") && backend.enforces_os_sandbox() {
        return format!(
            "Run=bwrap-sandbox(ro-root,rw-workspace,tmpfs=/tmp,unshare-pid/ipc,net={net}); JobStart=host-unsandboxed."
        );
    }
    match backend.availability() {
        SandboxAvailability::Available => {
            // 非 Linux 或未启用 OS 级包装器的后端仅执行策略预检，不实施网络/文件系统 OS 隔离，绝不虚报 net=isolated。
            "Run=policy-validated(no-os-sandbox); JobStart=host-unsandboxed.".to_string()
        }
        SandboxAvailability::HostApprovedUnsandboxed => {
            "Run=host-unsandboxed(approved); JobStart=host-unsandboxed.".to_string()
        }
        SandboxAvailability::Unavailable => {
            "Run=unavailable(fail-closed); JobStart=host-unsandboxed.".to_string()
        }
    }
}

/// 将任意命令包装为 Linux `bwrap` 隔离执行计划：
/// - 根文件系统只读挂载（`--ro-bind / /`）
/// - 仅将规范化后的 `workspace_root` 以可写绑定挂载（`--bind <ws> <ws>`）
/// - 独立 `/tmp` tmpfs、`--die-with-parent`、以及在 `!allow_network` 时 `--unshare-net`
#[expect(clippy::fn_params_excessive_bools, reason = "explicit allow_network sandbox flag")]
pub fn wrap_command_with_bwrap(
    program: &str,
    args: &[String],
    workspace_root: &std::path::Path,
    allow_network: bool,
) -> Result<BwrapCommandSpec, String> {
    if program.trim().is_empty() {
        return Err("bwrap program must not be empty".to_string());
    }
    let canonical_ws = workspace_root
        .canonicalize()
        .map_err(|err| format!("canonicalize sandbox workspace `{}` failed: {err}", workspace_root.display()))?;
    let ws_str = canonical_ws.to_string_lossy().into_owned();
    let mut bwrap_args = vec![
        "--ro-bind".to_string(),
        "/".to_string(),
        "/".to_string(),
        "--dev".to_string(),
        "/dev".to_string(),
        "--proc".to_string(),
        "/proc".to_string(),
        "--tmpfs".to_string(),
        "/tmp".to_string(),
        "--bind".to_string(),
        ws_str.clone(),
        ws_str.clone(),
        "--unshare-pid".to_string(),
        "--unshare-ipc".to_string(),
        "--die-with-parent".to_string(),
        "--chdir".to_string(),
        ws_str,
    ];
    if !allow_network {
        bwrap_args.push("--unshare-net".to_string());
    }
    bwrap_args.push("--".to_string());
    bwrap_args.push(program.to_string());
    bwrap_args.extend(args.iter().cloned());
    Ok(BwrapCommandSpec {
        program: "bwrap".to_string(),
        args: bwrap_args,
    })
}

/// 平台原生沙箱探活与门禁后端
#[derive(Clone, Debug)]
pub struct NativeSandboxBackend {
    availability: SandboxAvailability,
    sandbox_root: Option<std::path::PathBuf>,
}

impl NativeSandboxBackend {
    /// 依据当前平台支持能力与系统工具做**真实能力探活**（Phase 2A）：
    /// Linux 上仅当 `probe_linux_bwrap()` 真实跑通内核命名空间隔离时声明 `Available`；
    /// 其余平台或探活失败一律 fail-closed 返回 `Unavailable`。
    pub fn detect() -> Self {
        let availability = if probe_linux_bwrap() {
            SandboxAvailability::Available
        } else {
            SandboxAvailability::Unavailable
        };
        Self {
            availability,
            sandbox_root: None,
        }
    }

    /// 绑定工作区根目录的原生沙箱探活（用于宿主执行器校验绝对路径 workspace_root）。
    pub fn detect_for_workspace(workspace_root: std::path::PathBuf) -> Self {
        let availability = if probe_linux_bwrap() {
            SandboxAvailability::Available
        } else {
            SandboxAvailability::Unavailable
        };
        Self {
            availability,
            sandbox_root: Some(workspace_root),
        }
    }
}

impl SandboxBackend for NativeSandboxBackend {
    fn availability(&self) -> SandboxAvailability {
        self.availability.clone()
    }

    fn enforces_os_sandbox(&self) -> bool {
        self.availability == SandboxAvailability::Available
    }

    fn validate(&self, request: &SandboxRequest) -> Result<(), String> {
        match self.availability {
            SandboxAvailability::Available => {
                validate_workspace_root(&request.workspace_root, self.sandbox_root.as_deref())
            }
            SandboxAvailability::Unavailable => {
                Err("Native sandbox backend is unavailable on this host system".to_string())
            }
            SandboxAvailability::HostApprovedUnsandboxed => Ok(()),
        }
    }
}

/// workspace_root 的路径穿越校验（fail-closed）。
///
/// 语义（替代旧的 `contains("..")` 字符串匹配 —— 那既不规范化，也拦不住绝对路径逃逸）：
/// 1. 先做**词法规范化**（逐 `Component` 处理 `.` / `..`，纯路径语义，不碰文件系统、不跟随符号链接）；
/// 2. 规范化过程中若 `..` 越过基准根 ⇒ 拒绝；
/// 3. 若后端持有沙箱 root，规范化后的路径必须**按组件**落在该 root 之下
///    （`Path::starts_with` 是组件级比较，`/tmp/ab` 不会被误判为 `/tmp/a` 的子路径）；
/// 4. 无 root 的后端以请求自身为基准，只拒绝越界与空值。
fn validate_workspace_root(
    workspace_root: &str,
    sandbox_root: Option<&std::path::Path>,
) -> Result<(), String> {
    if workspace_root.trim().is_empty() {
        return Err(
            "Sandbox security policy violation: empty workspace root is not allowed".to_string(),
        );
    }

    let normalized = normalize_lexically(std::path::Path::new(workspace_root))?;
    let Some(root) = sandbox_root else {
        // ADVISORY 修复：没有配置沙箱 root 的后端**无法证明**绝对路径落在隔离范围内
        // （`/etc/passwd` 规范化后依然"合法"）。此处 fail-closed 拒绝绝对路径，
        // 而不是像旧实现那样直接放行 —— 一旦该分支被真后端启用，旧写法就是 fail-open。
        // Windows 上 `/etc/passwd` 这类「有根但无盘符」的路径 `is_absolute()` 为 false，
        // 实际使用时却相对**当前盘根**解析（等价绝对路径）。只看 is_absolute() 会在这里 fail-open，
        // 故 `has_root()` 同样必须拒绝（实测：CI Windows 用该断言抓到 fail-open）。
        if normalized.is_absolute() || normalized.has_root() {
            return Err(format!(
                "Sandbox security policy violation: workspace root `{workspace_root}` is absolute but this backend has no sandbox root to contain it"
            ));
        }
        return Ok(());
    };

    let normalized_root = normalize_lexically(root)?;
    let candidate = if normalized.is_absolute() {
        normalized
    } else {
        normalized_root.join(normalized)
    };
    let candidate = normalize_lexically(&candidate)?;
    if candidate.starts_with(&normalized_root) {
        // 防御符号链接逃逸：当路径与根目录均存在时，额外校验 canonical 真实路径仍落于 sandbox_root 内。
        if let (Ok(canon_root), Ok(canon_cand)) = (root.canonicalize(), candidate.canonicalize()) {
            if !canon_cand.starts_with(&canon_root) {
                return Err(format!(
                    "Sandbox security policy violation: workspace root `{workspace_root}` escapes sandbox root via symlink"
                ));
            }
        }
        Ok(())
    } else {
        Err(format!(
            "Sandbox security policy violation: workspace root `{workspace_root}` resolves outside the sandbox root `{}`",
            normalized_root.display()
        ))
    }
}

/// 词法路径规范化：消掉 `.`、按栈处理 `..`；`..` 越过基准根时返回错误。
fn normalize_lexically(path: &std::path::Path) -> Result<std::path::PathBuf, String> {
    use std::path::Component;

    let mut normalized = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(std::path::MAIN_SEPARATOR.to_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err(format!(
                        "Sandbox security policy violation: path traversal detected in workspace root `{}`",
                        path.display()
                    ));
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    Ok(normalized)
}

/// Linux/Unix 环境下的轻量级命名空间与工作区受限沙箱实现
#[derive(Clone, Debug, Default)]
pub struct LocalProcessSandboxBackend {
    pub workspace_root: Option<std::path::PathBuf>,
}

impl LocalProcessSandboxBackend {
    pub fn new(root: impl Into<std::path::PathBuf>) -> Self {
        Self {
            workspace_root: Some(root.into()),
        }
    }
}

impl SandboxBackend for LocalProcessSandboxBackend {
    fn availability(&self) -> SandboxAvailability {
        // ADVISORY 修复（与 T2-2 诚实性口径一致）：本后端只做 workspace root 的**路径门禁**
        // （`validate` 的词法规范化比较），并没有任何命名空间/文件系统/网络的强制包裹。
        // `Available` 在本项目语义是"已强制隔离"，所以这里只能报 `Unavailable`，
        // 让 `enforce_sandbox` fail-closed；等真正的 wrap 实现落地后再改回对应取值。
        SandboxAvailability::Unavailable
    }

    fn validate(&self, request: &SandboxRequest) -> Result<(), String> {
        validate_workspace_root(&request.workspace_root, self.workspace_root.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_request() -> SandboxRequest {
        SandboxRequest {
            workspace_root: ".".to_string(),
            allow_network: false,
            environment_allowlist: Vec::new(),
            isolate_environment: false,
        }
    }

    /// ADVISORY 修复：无配置 root 的后端必须拒绝绝对路径（旧实现直接放行 = fail-open）。
    #[test]
    fn validate_without_sandbox_root_rejects_absolute_paths() {
        assert!(
            validate_workspace_root("/etc/passwd", None).is_err(),
            "无 root 时无法证明绝对路径被隔离，必须 fail-closed"
        );
        assert!(
            validate_workspace_root("a/b", None).is_ok(),
            "root 内相对路径应放行"
        );
        assert!(
            validate_workspace_root("a/../../etc/passwd", None).is_err(),
            "词法穿越必须被拒"
        );
        // Windows 盘符绝对路径（POSIX 断言之外的补强；`C:\\...` 在 Unix 上不是绝对路径）。
        #[cfg(windows)]
        assert!(
            validate_workspace_root(r"C:\Windows\System32\drivers\etc\hosts", None).is_err(),
            "Windows 盘符绝对路径同样必须 fail-closed"
        );
    }

    /// ADVISORY 修复：只做路径门禁的后端不得声称"已强制隔离"。
    #[test]
    fn local_process_backend_must_not_claim_enforced_isolation() {
        let backend = LocalProcessSandboxBackend::new(".");
        assert_eq!(
            backend.availability(),
            SandboxAvailability::Unavailable,
            "没有 wrap 实现就不能报 Available；否则 enforce_sandbox 会放行未隔离的执行"
        );
        assert!(
            enforce_sandbox(&backend, &sample_request()).is_err(),
            "诚实化后 enforce_sandbox 必须 fail-closed"
        );
    }

    #[test]
    fn platform_default_is_sane_and_never_no_sandbox() {
        let default = SandboxSupportMatrix::platform_default();
        if cfg!(windows) {
            assert_eq!(default, SandboxSupportMatrix::WindowsJobObject);
        } else {
            assert_eq!(default, SandboxSupportMatrix::UnixProcessGroup);
        }
        assert_ne!(default, SandboxSupportMatrix::NoSandbox);
    }

    #[test]
    fn no_sandbox_backend_reports_unavailable_and_rejects() {
        let backend = NoSandboxBackend;
        assert_eq!(backend.availability(), SandboxAvailability::Unavailable);
        assert!(backend.validate(&sample_request()).is_err());
    }

    #[test]
    fn test_sandbox_backend_honors_configured_availability() {
        assert_eq!(
            TestSandboxBackend::available().availability(),
            SandboxAvailability::Available
        );
        assert_eq!(
            TestSandboxBackend::unavailable().availability(),
            SandboxAvailability::Unavailable
        );
        assert_eq!(
            TestSandboxBackend::host_approved_unsandboxed().availability(),
            SandboxAvailability::HostApprovedUnsandboxed
        );
    }

    #[test]
    fn test_sandbox_backend_honors_configured_validation() {
        let accepting = TestSandboxBackend::available();
        assert!(accepting.validate(&sample_request()).is_ok());

        let rejecting = TestSandboxBackend::rejecting("workspace path outside root");
        let error = rejecting
            .validate(&sample_request())
            .expect_err("must reject");
        assert!(error.contains("workspace path outside root"));
    }

    #[test]
    fn enforce_sandbox_fails_closed_when_backend_is_unavailable() {
        let request = sample_request();
        assert!(enforce_sandbox(&NoSandboxBackend, &request).is_err());
        assert!(enforce_sandbox(&TestSandboxBackend::unavailable(), &request).is_err());
    }

    #[test]
    fn enforce_sandbox_accepts_available_backend_and_rejects_denied_request() {
        let request = sample_request();
        assert!(enforce_sandbox(&TestSandboxBackend::available(), &request).is_ok());
        assert!(
            enforce_sandbox(&TestSandboxBackend::host_approved_unsandboxed(), &request).is_ok()
        );
        assert!(enforce_sandbox(&TestSandboxBackend::rejecting("denied"), &request).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bwrap_enforces_readonly_root_and_writable_workspace() {
        if !probe_linux_bwrap() {
            return;
        }
        let unique = format!(
            "pony-bwrap-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let ws = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&ws).expect("create temp ws");

        // 1. Writing inside workspace must succeed
        let ok_spec = wrap_command_with_bwrap(
            "/bin/sh",
            &["-c".to_string(), "echo ok > inside.txt".to_string()],
            &ws,
            false,
        )
        .expect("wrap ok spec");
        let st_ok = std::process::Command::new(&ok_spec.program)
            .args(&ok_spec.args)
            .status()
            .expect("run bwrap inside write");
        assert!(st_ok.success(), "write inside workspace should succeed");
        assert_eq!(
            std::fs::read_to_string(ws.join("inside.txt")).unwrap().trim(),
            "ok"
        );

        // 2. Writing outside workspace (/usr or /etc) must fail with read-only filesystem
        let deny_spec = wrap_command_with_bwrap(
            "/bin/sh",
            &["-c".to_string(), "touch /etc/pony_bwrap_escape_test".to_string()],
            &ws,
            false,
        )
        .expect("wrap deny spec");
        let st_deny = std::process::Command::new(&deny_spec.program)
            .args(&deny_spec.args)
            .status()
            .expect("run bwrap escape test");
        assert!(!st_deny.success(), "write outside workspace must be blocked by bwrap");

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn wrap_command_with_bwrap_toggles_unshare_net_flag() {
        let ws = std::env::temp_dir();
        let allow_spec = wrap_command_with_bwrap(
            "/bin/sh",
            &["-c".to_string(), "true".to_string()],
            &ws,
            true,
        )
        .expect("wrap allow_network=true");
        assert!(
            !allow_spec.args.iter().any(|a| a == "--unshare-net"),
            "allow_network=true must omit --unshare-net: {:?}",
            allow_spec.args
        );
        assert!(allow_spec.args.iter().any(|a| a == "--ro-bind"));
        assert!(allow_spec.args.iter().any(|a| a == "--unshare-pid"));
        assert!(allow_spec.args.iter().any(|a| a == "--unshare-ipc"));

        let deny_spec = wrap_command_with_bwrap(
            "/bin/sh",
            &["-c".to_string(), "true".to_string()],
            &ws,
            false,
        )
        .expect("wrap allow_network=false");
        assert!(
            deny_spec.args.iter().any(|a| a == "--unshare-net"),
            "allow_network=false must include --unshare-net: {:?}",
            deny_spec.args
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bwrap_allow_network_shares_host_netns_while_keeping_fs_readonly() {
        if !probe_linux_bwrap() {
            return;
        }
        let host_netns = std::fs::read_link("/proc/self/ns/net").expect("read host netns");
        let unique = format!(
            "pony-bwrap-net-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let ws = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&ws).expect("create temp ws");

        // 1. allow_network=true shares host network namespace
        let allow_spec = wrap_command_with_bwrap(
            "/bin/sh",
            &["-c".to_string(), "readlink /proc/self/ns/net".to_string()],
            &ws,
            true,
        )
        .expect("wrap allow_network=true");
        let out_allow = std::process::Command::new(&allow_spec.program)
            .args(&allow_spec.args)
            .output()
            .expect("run bwrap allow_network=true");
        assert!(out_allow.status.success());
        let child_netns_allow = String::from_utf8_lossy(&out_allow.stdout).trim().to_string();
        assert_eq!(
            child_netns_allow,
            host_netns.to_string_lossy(),
            "allow_network=true must keep host netns"
        );

        // 2. allow_network=true still blocks writes outside workspace
        let fs_deny_spec = wrap_command_with_bwrap(
            "/bin/sh",
            &["-c".to_string(), "touch /etc/pony_bwrap_net_escape_test".to_string()],
            &ws,
            true,
        )
        .expect("wrap fs deny with allow_network=true");
        let st_fs_deny = std::process::Command::new(&fs_deny_spec.program)
            .args(&fs_deny_spec.args)
            .status()
            .expect("run bwrap fs deny");
        assert!(
            !st_fs_deny.success(),
            "allow_network=true must still block writes outside workspace"
        );

        // 3. allow_network=false isolates into a new network namespace
        let deny_spec = wrap_command_with_bwrap(
            "/bin/sh",
            &["-c".to_string(), "readlink /proc/self/ns/net".to_string()],
            &ws,
            false,
        )
        .expect("wrap allow_network=false");
        let out_deny = std::process::Command::new(&deny_spec.program)
            .args(&deny_spec.args)
            .output()
            .expect("run bwrap allow_network=false");
        assert!(out_deny.status.success());
        let child_netns_deny = String::from_utf8_lossy(&out_deny.stdout).trim().to_string();
        assert_ne!(
            child_netns_deny,
            host_netns.to_string_lossy(),
            "allow_network=false must isolate into a separate netns"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn audit_issue6_execution_boundary_summary_covers_all_modes() {
        let bwrap_like = NativeSandboxBackend {
            availability: SandboxAvailability::Available,
            sandbox_root: None,
        };
        let summary_net_host = execution_boundary_summary(&bwrap_like, true);
        let summary_net_iso = execution_boundary_summary(&bwrap_like, false);
        assert!(summary_net_host.contains("JobStart=host-unsandboxed."));
        if cfg!(target_os = "linux") {
            assert!(summary_net_host.contains("Run=bwrap-sandbox("));
            assert!(summary_net_host.contains("net=host"));
            assert!(summary_net_iso.contains("net=isolated"));
        } else {
            assert_eq!(
                summary_net_iso,
                "Run=policy-validated(no-os-sandbox); JobStart=host-unsandboxed."
            );
        }

        // 未启用 OS 沙箱包装的 Available 后端不得虚报 net=isolated
        let non_os_available = TestSandboxBackend::available();
        assert_eq!(
            execution_boundary_summary(&non_os_available, false),
            "Run=policy-validated(no-os-sandbox); JobStart=host-unsandboxed."
        );

        let host_approved = HostApprovedUnsandboxedBackend::new();
        assert_eq!(
            execution_boundary_summary(&host_approved, true),
            "Run=host-unsandboxed(approved); JobStart=host-unsandboxed."
        );

        let no_sandbox = NoSandboxBackend;
        assert_eq!(
            execution_boundary_summary(&no_sandbox, false),
            "Run=unavailable(fail-closed); JobStart=host-unsandboxed."
        );
    }
}
