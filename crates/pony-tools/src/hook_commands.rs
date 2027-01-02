//! 外部命令 Hooks 执行器（W30a）。
//!
//! 背景：审计（`docs/audit/agent-core-gap-matrix.md` P1-5 / A07）指出钩子体系「点位与注册表
//! 齐备，但执行器只有 `NoopHookExecutor`」——所有钩子点都在空转，用户无法用 shell 脚本在
//! 工具执行前后做校验/拦截/注入，对比基线（claude-code `hooks/` 命令钩子、DSH
//! `hooks-claude-code`）完全缺失可编程扩展面。
//!
//! 本模块提供最小可用的命令钩子执行器：
//! - 配置：`{"hooks": {"<hook 名>": {"command": "sh 命令", "timeoutMs": 5000}}}`；
//! - 执行：`sh -c <command>`（Unix）/ `cmd /C <command>`（Windows），JSON payload 走 stdin；
//! - 决策：stdout 返回 `{"decision":"allow|deny|observe","summary"|"reason":...}`；
//! - 超时：到点 kill 并返回错误（绝不悬挂回合）；
//! - 未配置的 hook 名：退化为 Noop 语义（与既有行为一致）。
//!
//! # v1 沙箱加固（ADR 0067 决策 5，最小破坏）
//!
//! - **双形态**：新增 argv 形态
//!   `{"argv": ["cmd","arg"], "timeoutMs": N, "cwd": "相对或绝对路径"}`——用 `Command::new(argv[0])`
//!   直接 exec，不经 shell（无 `$VAR` / `;` / 管道解释面）。`command` 字符串形态保留为
//!   **legacy**，旧配置零改动继续可用（本批不得拒绝旧配置）。
//! - **环境白名单**：两形态都 `env_clear()` 后按 F8a 白名单透传
//!   （[`crate::plugin_host::capability::ENV_ALLOWLIST`]，与 MCP/插件同一份名单），
//!   不再全量继承宿主环境（provider key / 内部 token 因此不再进入 hook 脚本）。
//! - **cwd 限定**：`cwd` 必须落在会话工作区（`PONY_WORKSPACE_ROOT`，未设则进程 cwd）内，
//!   `..` 逃逸与越界绝对路径一律拒绝；未声明 `cwd` 时沿用"工作区根"语义。
//! - **默认仍关闭**：只有 `PONY_HOOKS_ENABLE=1`（或显式 `PONY_HOOKS_FILE`）才加载工作区配置。
//! - **legacy 审计**：shell 形态每次执行记 `hook_deprecated_shell` 审计事件
//!   （[`hook_audit_events`]），供后续 minor 周期评估弃用；本批**不**拒绝旧配置。
//!
//! 接线：`build_default_hook_executor()` 在 `PONY_HOOKS_FILE` 或 `<cwd>/.pony/hooks.json`
//! 存在时加载配置，否则返回空执行器（Noop 等价）。

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::plugin_host::capability::{apply_child_env, confine_dir};

use pony_protocol::hooks::{
    AgentHookDescriptor, AgentHookExecutor, HookClass,
    HookFailurePolicy, HookRecoveryMode, HookReplayRequirements,
    HookSideEffectPersistenceRequirements, HookTraceRequirements, NoopHookExecutor, TurnHookPoint,
};
use pony_protocol::hooks::{HookDenyDecision, HookExecutionResult, HookResultKind, HookStructuredResult};

/// 默认命令钩子超时（毫秒）。
pub const DEFAULT_HOOK_TIMEOUT_MS: u64 = 5_000;

/// kill 之后等待 drain 读线程收尾的**总**预算上限（超时路径专用）。
///
/// 取值须显著小于 `timeout_kills_child_and_errors` 的时间断言（2s），也要覆盖
/// "进程已死、管道即将 EOF" 的正常情况（毫秒级）。注意 stdout/stderr 两条流共用同一截止
/// 时间，因此总增量不超过本预算（而非每流各算一次）。
const KILLED_READER_DRAIN_BUDGET: Duration = Duration::from_secs(1);

/// 审计事件环形缓冲上限（进程内可观测面；持久化审计总线不在本批范围）。
const HOOK_AUDIT_BUFFER_LIMIT: usize = 256;

/// hook stdout 读取上限（超过即截断并标记 `truncated`，仍持续排空管道避免子进程阻塞）。
const HOOK_STDOUT_LIMIT: usize = 256 * 1024;

/// hook stderr 读取上限（超过即截断并标记 `truncated`，仍持续排空管道避免子进程阻塞）。
const HOOK_STDERR_LIMIT: usize = 64 * 1024;

/// hook 执行审计事件。
///
/// 只承载**元数据**（事件名 / hook 名 / 结构性细节），绝不含 stdin payload 或命令输出内容
/// ——payload 可能带工具入参，输出可能带用户数据。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookAuditEvent {
    /// 事件名。当前：`hook_deprecated_shell`（legacy shell 形态被执行）、
    /// `hook_timeout`（超时被杀）、`hook_cwd_denied`（cwd 越界被拒绝）。
    pub event: String,
    /// hook 名（配置键）。
    pub hook_name: String,
    /// 结构性细节。
    pub detail: String,
}

// 全局审计缓冲是**进程级诊断面**（不是按 hook 隔离的）：并发的用例/轮次共享同一缓冲，
// 因此用例断言必须按 hook 名过滤，否则会互相污染（曾踩坑：argv 用例误判"记了 legacy 事件"）。
static HOOK_AUDIT_BUFFER: Mutex<VecDeque<HookAuditEvent>> = Mutex::new(VecDeque::new());

/// 读取进程内审计事件快照（诊断/验收用）。
pub fn hook_audit_events() -> Vec<HookAuditEvent> {
    HOOK_AUDIT_BUFFER
        .lock()
        .map(|buffer| buffer.iter().cloned().collect())
        .unwrap_or_default()
}

/// 清空进程内审计事件（测试隔离用）。
pub fn clear_hook_audit_events() {
    if let Ok(mut buffer) = HOOK_AUDIT_BUFFER.lock() {
        buffer.clear();
    }
}

fn record_hook_audit(event: &str, hook_name: &str, detail: impl Into<String>) {
    let record = HookAuditEvent {
        event: event.to_string(),
        hook_name: hook_name.to_string(),
        detail: detail.into(),
    };
    if let Ok(mut buffer) = HOOK_AUDIT_BUFFER.lock() {
        buffer.push_back(record.clone());
        while buffer.len() > HOOK_AUDIT_BUFFER_LIMIT {
            buffer.pop_front();
        }
    }
    if let Ok(line) = serde_json::to_string(&json!({
        "event": record.event,
        "hookName": record.hook_name,
        "detail": record.detail,
    })) {
        pony_observability::otel::log::emit_diagnostic_line(&format!("[pony-agent][hooks][audit] {line}"));
    }
}

/// hook 的调用形态（ADR 0067 决策 5 的双形态之一）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookInvocation {
    /// legacy：shell 命令串（Unix `sh -c` / Windows `cmd /C`）。
    Shell { command: String },
    /// v1：argv 直接 exec（不经 shell，无元字符解释面）。
    Argv { argv: Vec<String> },
}

/// 已归一化的 hook 配置（legacy [`CommandHookSpec`] 是它的 shell 特例）。
///
/// 为什么不让 `CommandHookSpec` 直接长出 argv 字段：该结构体是两个字段的**冻结公开契约**
/// （存量验收测试以 struct literal 构造 `CommandHookSpec { command, timeout_ms }`），
/// 加字段会破坏旧配置与旧调用方。因此 v1 形态放在本结构体，legacy 形态经
/// `From<&CommandHookSpec>` 无损转换。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookSpec {
    /// 调用形态。
    pub invocation: HookInvocation,
    /// 超时毫秒（0/缺省 → [`DEFAULT_HOOK_TIMEOUT_MS`]）。
    pub timeout_ms: u64,
    /// 工作目录（相对/绝对；必须落在会话工作区内；缺省 = 工作区根）。
    pub cwd: Option<PathBuf>,
}

impl HookSpec {
    /// legacy shell 形态。
    pub fn shell(command: impl Into<String>) -> Self {
        Self {
            invocation: HookInvocation::Shell {
                command: command.into(),
            },
            timeout_ms: DEFAULT_HOOK_TIMEOUT_MS,
            cwd: None,
        }
    }

    /// v1 argv 形态。
    pub fn argv(argv: Vec<String>) -> Self {
        Self {
            invocation: HookInvocation::Argv { argv },
            timeout_ms: DEFAULT_HOOK_TIMEOUT_MS,
            cwd: None,
        }
    }

    #[must_use]
    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    #[must_use]
    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// 是否为 legacy shell 形态（决定是否记 `hook_deprecated_shell` 审计事件）。
    pub fn is_legacy_shell(&self) -> bool {
        matches!(self.invocation, HookInvocation::Shell { .. })
    }

    fn effective_timeout(&self) -> Duration {
        let ms = normalized_timeout_ms(Some(self.timeout_ms));
        Duration::from_millis(ms)
    }
}

/// 超时归一化：0/缺省 → 默认值；超过 schema 上限（[`DEFAULT_HOOK_TIMEOUT_MS`]）按上限生效。
fn normalized_timeout_ms(raw: Option<u64>) -> u64 {
    match raw.unwrap_or(DEFAULT_HOOK_TIMEOUT_MS) {
        0 => DEFAULT_HOOK_TIMEOUT_MS,
        value => value.min(DEFAULT_HOOK_TIMEOUT_MS),
    }
}

impl From<&CommandHookSpec> for HookSpec {
    fn from(spec: &CommandHookSpec) -> Self {
        Self {
            invocation: HookInvocation::Shell {
                command: spec.command.clone(),
            },
            timeout_ms: spec.timeout_ms,
            cwd: None,
        }
    }
}

/// hooks 配置文件里单个 hook 的原始声明（`command` 与 `argv` 互斥）。
#[derive(Deserialize)]
struct RawHookSpec {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    argv: Option<Vec<String>>,
    #[serde(default, rename = "timeoutMs")]
    timeout_ms: Option<u64>,
    #[serde(default)]
    cwd: Option<String>,
    /// 类别（`guard|observe`；缺省 guard）。
    #[serde(default)]
    class: Option<String>,
    /// 注册用（`build_hooks_from_json_str` 消费）：缺省 = ToolCallStart + ToolCallEnd。
    #[serde(default, rename = "hookPoints")]
    hook_points: Vec<String>,
    /// 注册用：失败策略。
    #[serde(default, rename = "onFailure")]
    on_failure: Option<String>,
}

/// hooks 配置根。
///
/// 不启用 `deny_unknown_fields`：存量配置里的未知键可能是共享配置文件的其它节，直接拒绝
/// 会让旧配置"配了就不生效"（ADR 0067 明确要求不得让旧配置失效）；安全面靠
/// env 白名单 + cwd 限定 + 默认关闭收口，而不是靠 schema 严格性。
#[derive(Deserialize)]
struct RawHooksConfig {
    #[serde(default)]
    hooks: BTreeMap<String, RawHookSpec>,
}

impl RawHookSpec {
    /// 归一化为 [`HookSpec`]（两种形态都校验，失败闭合）。
    fn into_spec(self, name: &str) -> Result<HookSpec, String> {
        let timeout_ms = normalized_timeout_ms(self.timeout_ms);
        let cwd = self.cwd.map(PathBuf::from);
        match (self.command, self.argv) {
            (Some(_), Some(_)) => Err(format!(
                "hook `{name}` 不得同时声明 `command`（legacy shell）与 `argv`（v1 直接 exec）。"
            )),
            (None, None) => Err(format!("hook `{name}` 的 command 不能为空。")),
            (Some(command), None) => {
                if command.trim().is_empty() {
                    return Err(format!("hook `{name}` 的 command 不能为空。"));
                }
                Ok(HookSpec {
                    invocation: HookInvocation::Shell { command },
                    timeout_ms,
                    cwd,
                })
            }
            (None, Some(argv)) => {
                if argv.is_empty() {
                    return Err(format!("hook `{name}` 的 argv 不能是空数组。"));
                }
                if argv.iter().any(std::string::String::is_empty) {
                    return Err(format!(
                        "hook `{name}` 的 argv 不允许空字符串元素（argv[0] 是可执行文件路径）。"
                    ));
                }
                Ok(HookSpec {
                    invocation: HookInvocation::Argv { argv },
                    timeout_ms,
                    cwd,
                })
            }
        }
    }
}

/// 会话工作区根（`PONY_WORKSPACE_ROOT`；未设则进程 cwd）。
fn hook_workspace_root() -> PathBuf {
    std::env::var_os("PONY_WORKSPACE_ROOT")
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 解析 hook 的工作目录：显式 `cwd` 必须落在工作区内；缺省 = 工作区根。
fn resolve_hook_cwd(root: &Path, hook_name: &str, cwd: Option<&Path>) -> Result<PathBuf, String> {
    match cwd {
        Some(cwd) => confine_dir(root, cwd).map_err(|err| {
            record_hook_audit("hook_cwd_denied", hook_name, err.clone());
            format!("hook `{hook_name}` 的工作目录被拒绝：{err}")
        }),
        None => Ok(root.to_path_buf()),
    }
}

/// 单个命令钩子的配置。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandHookSpec {
    /// shell 命令（Unix 用 `sh -c`，Windows 用 `cmd /C`）。
    pub command: String,
    /// 超时毫秒（0/缺省 → [`DEFAULT_HOOK_TIMEOUT_MS`]）。
    pub timeout_ms: u64,
}

impl CommandHookSpec {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            timeout_ms: DEFAULT_HOOK_TIMEOUT_MS,
        }
    }

    #[must_use]
    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }
    // 注：超时归一化统一由 `HookSpec::effective_timeout` 承担（legacy spec 经
    // `From<&CommandHookSpec>` 无损转换），避免第二处 0ms 兜底逻辑漂移。
}

/// 按 hook 名索引的命令钩子执行器。
#[derive(Debug)]
pub struct CommandHookExecutor {
    specs: BTreeMap<String, HookSpec>,
    /// 构造期绑定的会话工作区根（cwd 限定基准，不随执行期 env/cwd 漂移）。
    workspace_root: PathBuf,
    fallback: NoopHookExecutor,
}

impl CommandHookExecutor {
    /// 从 legacy shell spec 表构造（存量调用方零改动）。
    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
    pub fn new(specs: BTreeMap<String, CommandHookSpec>) -> Self {
        Self::from_specs(specs.iter().map(|(name, spec)| (name.clone(), spec.into())).collect())
    }

    /// 从归一化 spec 表构造（支持 argv 形态与 cwd 限定）。
    ///
    /// 工作区根在**构造期**从 `PONY_WORKSPACE_ROOT`（未设则进程 cwd）快照；之后执行期环境变化
    /// 不再影响已构造的 executor。需要显式注入会话根时用 [`Self::with_workspace_root`]。
    pub fn from_specs(specs: BTreeMap<String, HookSpec>) -> Self {
        Self {
            specs,
            workspace_root: hook_workspace_root(),
            fallback: NoopHookExecutor,
        }
    }

    /// 注入会话工作区根作为 hook cwd 基准（覆盖构造期的环境快照）。
    #[must_use]
    pub fn with_workspace_root(mut self, workspace_root: impl Into<PathBuf>) -> Self {
        self.workspace_root = workspace_root.into();
        self
    }

    /// 从 JSON 文本加载：`{"hooks":{"<name>":{"command":"...","timeoutMs":2000}}}`。
    ///
    /// v1 追加可选 argv 形态与 cwd 限定；`command` 与 `argv` 互斥。
    pub fn from_json_str(json_text: &str) -> Result<Self, String> {
        let config: RawHooksConfig = serde_json::from_str(json_text)
            .map_err(|err| format!("hooks 配置不是合法 JSON：{err}"))?;

        let mut specs = BTreeMap::new();
        for (name, raw) in config.hooks {
            if name.trim().is_empty() {
                return Err("hooks 配置中存在空 hook 名。".to_string());
            }
            specs.insert(name.clone(), raw.into_spec(&name)?);
        }
        Ok(Self::from_specs(specs))
    }

    /// 从文件加载配置。
    pub fn from_file(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|err| format!("读取 hooks 配置 {} 失败：{err}", path.display()))?;
        Self::from_json_str(&text)
    }

    pub fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }

    /// 已配置的 hook 名（自查/诊断用）。
    pub fn hook_names(&self) -> Vec<&str> {
        self.specs.keys().map(String::as_str).collect()
    }

    fn run_hook(
        &self,
        descriptor: &AgentHookDescriptor,
        hook_point: TurnHookPoint,
        spec: &HookSpec,
    ) -> Result<HookExecutionResult, String> {
        let started = Instant::now();
        let payload = json!({
            "hookName": descriptor.name,
            "descriptorName": descriptor.name,
            "hookPoint": hook_point_label(&hook_point),
            "hookClass": format!("{:?}", descriptor.class),
        })
        .to_string();

        let mut command = build_hook_command(descriptor, spec);

        // 沙箱 1/2：cwd 限定在会话工作区内（显式 cwd 越界即失败闭合）。
        let hook_cwd =
            resolve_hook_cwd(&self.workspace_root, &descriptor.name, spec.cwd.as_deref())?;
        command.current_dir(hook_cwd);

        // 沙箱 2/2：env_clear + F8a 白名单（不再全量继承宿主环境）。
        apply_child_env(&mut command, &[]);

        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| format!("启动 hook `{}` 命令失败：{err}", descriptor.name))?;
        let child_pid = child.id();

        if let Some(mut stdin) = child.stdin.take() {
            // EPIPE（脚本不读 stdin 就退出）不是致命错误，忽略即可；必须在 drop 前写完。
            let _ = stdin.write_all(payload.as_bytes());
        }

        // 先取走 stdout/stderr 并起后台读线程：绝不能只 try_wait 而不 drain，
        // 否则输出超过管道缓冲（约 64KiB，如 clippy/大文件 cat）时子进程会写满阻塞，
        // 被误判为超时并 kill。
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let mut stdout_reader =
            Some(std::thread::spawn(move || read_all(stdout_pipe, HOOK_STDOUT_LIMIT)));
        let mut stderr_reader =
            Some(std::thread::spawn(move || read_all(stderr_pipe, HOOK_STDERR_LIMIT)));

        let captured = collect_hook_process_output(
            &mut child,
            child_pid,
            &descriptor.name,
            spec.effective_timeout(),
            &mut stdout_reader,
            &mut stderr_reader,
            started,
        )?;
        parse_hook_result(descriptor, hook_point, &captured)
    }
}

/// 构造 hook 子进程命令（legacy shell / argv 双形态 + Unix 独立进程组）。
fn build_hook_command(descriptor: &AgentHookDescriptor, spec: &HookSpec) -> Command {
    let mut command = match &spec.invocation {
        HookInvocation::Shell { command: shell_command } => {
            // legacy 形态：记审计事件，供后续 minor 周期评估弃用（本批不拒绝旧配置）。
            record_hook_audit(
                "hook_deprecated_shell",
                &descriptor.name,
                "legacy `command`（sh -c / cmd /C）形态；建议迁移到 argv 形态",
            );
            #[cfg(windows)]
            {
                let mut cmd = Command::new("cmd");
                cmd.arg("/C").arg(shell_command);
                cmd
            }
            #[cfg(not(windows))]
            {
                let mut cmd = Command::new("sh");
                cmd.arg("-c").arg(shell_command);
                cmd
            }
        }
        HookInvocation::Argv { argv } => {
            // v1 形态：直接 exec，不经 shell。argv[0] 缺失已在校验阶段拒绝。
            let mut cmd = Command::new(&argv[0]);
            cmd.args(&argv[1..]);
            cmd
        }
    };
    // Unix：独立进程组，超时时可连同 shell/子命令派生的孙进程一起回收（对齐 MCP 客户端做法）。
    // 用辅助函数而非 `#[cfg]` 块：Windows 上 `mut` 会变成未使用，`-D warnings` 直接判红。
    apply_process_group(&mut command);
    #[cfg(windows)]
    crate::process::hide_console_window(&mut command);
    command
}

/// Unix：把子进程放进独立进程组（pgid == pid），便于超时后整组回收。
#[cfg(unix)]
fn apply_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

/// 非 Unix：无进程组概念，保持空实现（仍接收 `&mut` 以保持调用点形状一致）。
#[cfg(not(unix))]
fn apply_process_group(_command: &mut Command) {}

/// 子进程已退出并通过退出码/截断校验后的捕获输出。
struct HookProcessOutput {
    stdout: Vec<u8>,
    stderr_truncated: bool,
    elapsed_ms: u64,
}

/// 等待 hook 子进程退出并收集输出：超时/等待失败/管道未关闭均有界返回并对进程组补杀。
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
#[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
fn collect_hook_process_output(
    child: &mut std::process::Child,
    child_pid: u32,
    hook_name: &str,
    timeout: Duration,
    stdout_reader: &mut Option<std::thread::JoinHandle<CapturedOutput>>,
    stderr_reader: &mut Option<std::thread::JoinHandle<CapturedOutput>>,
    started: Instant,
) -> Result<HookProcessOutput, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_process_tree(child, child_pid);
                    // 有界等待：Unix 上进程组已被 SIGKILL、管道立即 EOF；Windows 上孙进程
                    // 可能仍持有管道写端，此时宁可放弃诊断输出也要守住超时上限。
                    // 两条流共用一个截止时间，保证总增量不超过 KILLED_READER_DRAIN_BUDGET。
                    let drain_deadline = Instant::now() + KILLED_READER_DRAIN_BUDGET;
                    let _ = join_reader_until(stdout_reader, drain_deadline);
                    let _ = join_reader_until(stderr_reader, drain_deadline);
                    record_hook_audit(
                        "hook_timeout",
                        hook_name,
                        format!("{}ms 超时，已终止进程组", timeout.as_millis()),
                    );
                    return Err(format!(
                        "hook `{hook_name}` 执行超时（{timeout:?}），已终止子进程（含子进程组）。"
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                kill_process_tree(child, child_pid);
                // 同上：等待失败路径同样不得被残留管道阻塞（共享同一份预算）。
                let drain_deadline = Instant::now() + KILLED_READER_DRAIN_BUDGET;
                let _ = join_reader_until(stdout_reader, drain_deadline);
                let _ = join_reader_until(stderr_reader, drain_deadline);
                return Err(format!("hook `{hook_name}` 等待子进程失败：{err}"));
            }
        }
    }

    // 进程已退出：等读线程收尾，但**有界**——子进程被立即回收而孙进程仍持有管道写端时，
    // 无界 join 会把 timeoutMs 语义整个作废（P0-2/C6）。给读线程**独立**的有界宽限，
    // 不复用等待循环的绝对 deadline（否则进程在截止点附近正常退出时，即使 exit 0 + 合法
    // JSON 也会因 `is_finished()` 尚未置位被误判成管道超时）；超预算后立即对进程组补
    // SIGKILL 并再做一次有界 drain。
    let reader_deadline = Instant::now() + KILLED_READER_DRAIN_BUDGET;
    let stdout_capture = join_reader_until(stdout_reader, reader_deadline);
    let stderr_capture = join_reader_until(stderr_reader, reader_deadline);
    let (Some(stdout_capture), Some(stderr_capture)) = (stdout_capture, stderr_capture) else {
        kill_process_tree(child, child_pid);
        let drain_deadline = Instant::now() + KILLED_READER_DRAIN_BUDGET;
        let _ = join_reader_until(stdout_reader, drain_deadline);
        let _ = join_reader_until(stderr_reader, drain_deadline);
        record_hook_audit(
            "hook_timeout",
            hook_name,
            format!(
                "{}ms 内输出管道未关闭（残留子进程持有管道），已终止进程组",
                timeout.as_millis()
            ),
        );
        return Err(format!(
            "hook `{hook_name}` 子进程已退出但输出管道未在超时预算内结束（残留子进程持有管道），已终止进程组并截断输出。"
        ));
    };
    let status = child
        .wait()
        .map_err(|err| format!("等待 hook `{hook_name}` 进程失败：{err}"))?;
    let stdout_truncated = stdout_capture.truncated;
    let stderr_truncated = stderr_capture.truncated;
    let output = std::process::Output {
        status,
        stdout: stdout_capture.bytes,
        stderr: stderr_capture.bytes,
    };
    let elapsed_ms = started.elapsed().as_millis() as u64;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let truncation_note = if stderr_truncated {
            format!("（stderr 超过 {HOOK_STDERR_LIMIT} 字节上限，已截断/truncated）")
        } else {
            String::new()
        };
        return Err(format!(
            "hook `{hook_name}` 退出码非零（{:?}）：{}{truncation_note}",
            output.status.code(),
            stderr.trim()
        ));
    }
    if stdout_truncated {
        return Err(format!(
            "hook `{hook_name}` stdout 超过 {HOOK_STDOUT_LIMIT} 字节上限，已截断（truncated），输出不完整无法解析。"
        ));
    }
    Ok(HookProcessOutput {
        stdout: output.stdout,
        stderr_truncated,
        elapsed_ms,
    })
}

/// 解码 stdout 决策 JSON 并组装 [`HookExecutionResult`]（截断/协议/类别校验集中在此）。
fn parse_hook_result(
    descriptor: &AgentHookDescriptor,
    hook_point: TurnHookPoint,
    captured: &HookProcessOutput,
) -> Result<HookExecutionResult, String> {
    let elapsed_ms = captured.elapsed_ms;
    let stderr_truncated = captured.stderr_truncated;
    let stdout = String::from_utf8_lossy(&captured.stdout);
    let decision: Value = serde_json::from_str(stdout.trim()).map_err(|err| {
        format!(
            "hook `{}` 输出不是合法 JSON（{err}）：{}",
            descriptor.name,
            stdout.trim()
        )
    })?;

    let kind = decision
        .get("decision")
        .and_then(Value::as_str)
        .map(|raw| raw.trim().to_ascii_lowercase())
        .ok_or_else(|| format!("hook `{}` 输出缺少 decision 字段。", descriptor.name))?;
    let kind = kind.as_str();

    let (result_kind, structured_result, blocked, trace_summary) = match kind {
        "allow" => {
            let summary = decision
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("allow")
                .to_string();
            (
                HookResultKind::Allow,
                HookStructuredResult::Allow {
                    summary: summary.clone(),
                },
                false,
                format!("command hook `{}` allowed: {summary}", descriptor.name),
            )
        }
        "deny" => {
            let reason = decision
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("denied by command hook")
                .to_string();
            (
                HookResultKind::Deny,
                HookStructuredResult::Deny(HookDenyDecision {
                    reason_code: format!("command_hook_{}", descriptor.name),
                    message: reason.clone(),
                }),
                true,
                format!("command hook `{}` denied: {reason}", descriptor.name),
            )
        }
        "observe" => {
            let summary = decision
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("observe")
                .to_string();
            (
                HookResultKind::Observe,
                HookStructuredResult::Observe {
                    summary: summary.clone(),
                },
                false,
                format!("command hook `{}` observed: {summary}", descriptor.name),
            )
        }
        other => {
            return Err(format!(
                "hook `{}` 返回未知 decision `{other}`（支持 allow/deny/observe）。",
                descriptor.name
            ))
        }
    };

    let trace_summary = if stderr_truncated {
        format!("{trace_summary} [stderr truncated at {HOOK_STDERR_LIMIT} bytes]")
    } else {
        trace_summary
    };

    if !descriptor.allowed_result_kinds.contains(&result_kind) {
        return Err(format!(
            "hook `{}` 不允许 result kind `{result_kind:?}`。",
            descriptor.name
        ));
    }

    Ok(HookExecutionResult {
        hook_name: descriptor.name.clone(),
        hook_class: descriptor.class.clone(),
        hook_point,
        hook_order: 0,
        result_kind,
        structured_result,
        blocked,
        elapsed_ms,
        input_summary: Some(format!("command hook stdin payload for `{}`", descriptor.name)),
        persistence_evidence_ref: None,
        trace_summary,
    })
}

impl AgentHookExecutor for CommandHookExecutor {
    fn execute(
        &self,
        descriptor: &AgentHookDescriptor,
        hook_point: TurnHookPoint,
    ) -> Result<HookExecutionResult, String> {
        match self.specs.get(&descriptor.name) {
            Some(spec) => self.run_hook(descriptor, hook_point, spec),
            // 未配置的 hook：保持既有 Noop 语义（含 hook_point / result kind 校验）。
            None => self.fallback.execute(descriptor, hook_point),
        }
    }
}

/// 单条管道的有界捕获结果。
struct CapturedOutput {
    bytes: Vec<u8>,
    truncated: bool,
}

/// 读完一个管道（用于后台 drain 线程）：最多保留 `limit` 字节，超出即截断并置 `truncated`，
/// 但**继续排空**管道直到 EOF，避免子进程因写满管道缓冲而阻塞。
fn read_all(mut pipe: Option<impl Read>, limit: usize) -> CapturedOutput {
    let mut buffer = Vec::new();
    let mut truncated = false;
    if let Some(pipe) = pipe.as_mut() {
        let mut chunk = [0_u8; 8 * 1024];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let remaining = limit.saturating_sub(buffer.len());
                    if read > remaining {
                        buffer.extend_from_slice(&chunk[..remaining]);
                        truncated = true;
                    } else {
                        buffer.extend_from_slice(&chunk[..read]);
                    }
                }
            }
        }
    }
    CapturedOutput {
        bytes: buffer,
        truncated,
    }
}

/// 有界等待一个 drain 读线程结束（到 `deadline` 仍未结束返回 `None`，句柄保留以便后续重试）。
///
/// 为什么必须有界：子进程退出**不等于**管道 EOF——若它派生了孙进程（如 `sh -c 'sleep 6 &'`
/// 或 Windows `cmd /C ping`），孙进程继承了 stdout/stderr 管道写端并继续持有，无界 `join()`
/// 会一直阻塞到孙进程自然退出，把 timeoutMs 语义整个作废（P0-2/C6）。正常退出与超时路径
/// 统一走这里，共用绝对截止时间。
///
/// 已知遗留（本轮不修）：Windows 上孙进程（如残留的 `ping.exe`）可能继续运行至自然结束。
/// 彻底回收需要 Job Object，`agent/process/windows_job.rs` 的可见性已放开到 crate 级（B165），
/// 但本钩子命令路径尚未接线，属后续范围。
fn join_reader_until(
    handle: &mut Option<std::thread::JoinHandle<CapturedOutput>>,
    deadline: Instant,
) -> Option<CapturedOutput> {
    let Some(join_handle) = handle.as_ref() else {
        return Some(CapturedOutput {
            bytes: Vec::new(),
            truncated: false,
        });
    };
    while !join_handle.is_finished() {
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.take().and_then(|join_handle| join_handle.join().ok())
}

/// 终止 hook 子进程树：Unix 对进程组发 SIGKILL（覆盖 shell 派生的孙进程），其它平台 kill 子进程。
///
/// 已知遗留：Windows 分支只杀直接子进程，孙进程可能残留并继续持有 stdout/stderr 管道写端
/// （见 [`join_reader_until`]：超时路径因此使用有界等待，不被残留管道阻塞）。
#[cfg_attr(unix, expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换"))]
#[cfg_attr(unix, expect(clippy::cast_possible_wrap, reason = "SQLite 整数列或 POSIX 进程号边界转换在业务值域内不会回绕"))]
fn kill_process_tree(child: &mut std::process::Child, pid: u32) {
    #[cfg(unix)]
    {
        // pid<=1 时拒绝，避免 `kill(-1, ...)` 波及调用者自身及无关进程
        // （对照 ADR 2026-12-18-plugin-sidecar-terminate-kill-minus-one）。
        if pid > 1 {
            // safety: 子进程以 process_group(0) 启动，pgid == 子进程 pid。
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// hook point 的稳定文本标签（写入 payload 供脚本分支）。
pub fn hook_point_label(hook_point: &TurnHookPoint) -> String {
    serde_json::to_value(hook_point)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{hook_point:?}"))
}

/// 默认 hooks 配置路径：`PONY_HOOKS_FILE` 优先；否则 `<注入 workspace root / PONY_WORKSPACE_ROOT / cwd>/.pony/hooks.json`。
pub fn default_hooks_config_path() -> std::path::PathBuf {
    default_hooks_config_path_for(None)
}

fn default_hooks_config_path_for(workspace_root: Option<&Path>) -> std::path::PathBuf {
    if let Some(explicit) = std::env::var_os("PONY_HOOKS_FILE") {
        return std::path::PathBuf::from(explicit);
    }
    match workspace_root {
        Some(root) => root.join(".pony").join("hooks.json"),
        None => workspace_hooks_path(),
    }
}

fn workspace_hooks_path() -> std::path::PathBuf {
    let root = hook_workspace_root();
    root.join(".pony").join("hooks.json")
}

/// 是否允许加载「工作区内的」hooks 配置。
///
/// 安全边界：仓库内的 `.pony/hooks.json` 是 **可被仓库作者控制的 shell 命令**，默认不启用
/// （否则 clone/打开一个恶意仓库即 RCE）。只有当调用方显式设置 `PONY_HOOKS_ENABLE=1`
/// 或显式指定 `PONY_HOOKS_FILE` 时才加载。
fn workspace_hooks_enabled() -> bool {
    matches!(
        std::env::var("PONY_HOOKS_ENABLE").ok().as_deref(),
        Some("1" | "true" | "TRUE" | "yes")
    )
}

/// 解析 hook point 文本（支持 snake_case 与 PascalCase）。
#[expect(clippy::items_after_statements, reason = "局部常量/辅助项紧邻使用点定义以保持上下文集中")]
fn parse_hook_point(value: &str) -> Result<TurnHookPoint, String> {
    let normalized: String = value
        .chars()
        .filter(|ch| *ch != '_' && *ch != '-')
        .collect::<String>()
        .to_ascii_lowercase();
    const ALL: [TurnHookPoint; 19] = [
        TurnHookPoint::TurnPrepareStart,
        TurnHookPoint::TurnPrepareEnd,
        TurnHookPoint::ContextBuildStart,
        TurnHookPoint::ContextBuildEnd,
        TurnHookPoint::ModelCallStart,
        TurnHookPoint::ModelResponseEnd,
        TurnHookPoint::ToolCallStart,
        TurnHookPoint::ToolCallEnd,
        TurnHookPoint::CheckpointPersistStart,
        TurnHookPoint::CheckpointPersistEnd,
        TurnHookPoint::TurnFinalizeStart,
        TurnHookPoint::TurnFinalizeEnd,
        TurnHookPoint::PlannerTurnPreflight,
        TurnHookPoint::PlannerToolSelection,
        TurnHookPoint::PlannerGraphDecision,
        TurnHookPoint::CapabilityResolve,
        TurnHookPoint::SkillToolActionsResolve,
        TurnHookPoint::CapabilitySourceIngress,
        TurnHookPoint::SkillSourceIngress,
    ];
    ALL.into_iter()
        .find(|point| {
            let label = format!("{point:?}").to_ascii_lowercase();
            label == normalized
        })
        .ok_or_else(|| format!("未知 hook point `{value}`。"))
}

/// 解析配置 `class`（缺省 guard）。命令钩子脚本协议只产出 allow/deny/observe，
/// 因此加载期即拒绝 transform/side_effect（否则每次触发都因 result kind 不允许失败）。
fn parse_hook_class(name: &str, raw: Option<&str>) -> Result<HookClass, String> {
    match raw {
        None | Some("guard") => Ok(HookClass::Guard),
        Some("observe") => Ok(HookClass::Observe),
        Some(other) if other == "transform" || other == "side_effect" => Err(format!(
            "hook `{name}` 的 class=`{other}` 不受支持：命令钩子仅支持 guard|observe。"
        )),
        Some(other) => Err(format!(
            "hook `{name}` 的 class=`{other}` 不受支持（可选 guard|observe）。"
        )),
    }
}

/// 从配置文本构建（注册表 + 执行器）。
///
/// 这是 A07 闭环的关键：执行器必须与**注册表描述符**同时构建，否则钩子点永远不会触发
/// （有执行器无描述符 = 空转）。返回的 registry 已注册配置里的每个 hook。
pub fn build_hooks_from_json_str(
    json_text: &str,
) -> Result<(pony_protocol::hooks::AgentHookRegistry, CommandHookExecutor), String> {
    build_hooks_from_json_str_with_workspace_root(json_text, None)
}

/// 同 [`build_hooks_from_json_str`]，但把 hook cwd 基准显式绑定到给定的会话工作区根。
pub fn build_hooks_from_json_str_with_workspace_root(
    json_text: &str,
    workspace_root: Option<&Path>,
) -> Result<(pony_protocol::hooks::AgentHookRegistry, CommandHookExecutor), String> {
    let config: RawHooksConfig = serde_json::from_str(json_text)
        .map_err(|err| format!("hooks 配置不是合法 JSON：{err}"))?;

    let mut registry = pony_protocol::hooks::AgentHookRegistry::new();
    let mut specs = BTreeMap::new();

    for (name, raw) in config.hooks {
        if name.trim().is_empty() {
            return Err("hooks 配置中存在空 hook 名。".to_string());
        }
        let mut hook_points = Vec::new();
        for label in &raw.hook_points {
            let point = parse_hook_point(label)?;
            if !hook_points.contains(&point) {
                hook_points.push(point);
            }
        }
        if hook_points.is_empty() {
            hook_points = vec![TurnHookPoint::ToolCallStart, TurnHookPoint::ToolCallEnd];
        }

        let failure_policy = match raw.on_failure.as_deref() {
            None | Some("fail_turn" | "failTurn") => HookFailurePolicy::FailTurn,
            Some("ignore") => HookFailurePolicy::Ignore,
            Some("degrade") => HookFailurePolicy::Degrade,
            Some(other) => return Err(format!("hook `{name}` 的 onFailure=`{other}` 不受支持。")),
        };
        let hook_class = parse_hook_class(&name, raw.class.as_deref())?;
        let (allowed_result_kinds, can_block) = match hook_class {
            HookClass::Guard => (vec![HookResultKind::Allow, HookResultKind::Deny], true),
            HookClass::Observe => (vec![HookResultKind::Observe], false),
            HookClass::Transform => (vec![HookResultKind::Patch], false),
            HookClass::SideEffect => (vec![HookResultKind::SideEffectRequest], false),
        };
        let descriptor = AgentHookDescriptor {
            contract_version: "v1".to_string(),
            name: name.clone(),
            class: hook_class,
            priority: 0,
            timeout_ms: normalized_timeout_ms(raw.timeout_ms),
            // 注：`raw` 在下方 `into_spec` 时被消费，因此上面的注册字段必须先取值。
            allowed_hook_points: hook_points,
            allowed_result_kinds,
            can_block,
            default_failure_policy: failure_policy.clone(),
            allowed_failure_policies: vec![failure_policy],
            default_recovery_mode: HookRecoveryMode::ReplayRequired,
            trace_requirements: HookTraceRequirements {
                include_name: true,
                include_hook_point: true,
                include_elapsed_ms: true,
                include_result_summary: true,
            },
            replay_requirements: HookReplayRequirements {
                include_hook_order: true,
                include_input_summary: true,
            },
            side_effect_persistence_requirements: HookSideEffectPersistenceRequirements {
                require_persistence_evidence: false,
                require_effect_summary: false,
            },
        };
        registry
            .register(descriptor)
            .map_err(|err| format!("注册 hook `{name}` 失败：{err}"))?;
        // 形态归一化（`command` 与 `argv` 互斥、空值拒绝）：与 `from_json_str` 共用同一份校验。
        let spec = raw.into_spec(&name)?;
        specs.insert(name, spec);
    }

    let mut executor = CommandHookExecutor::from_specs(specs);
    if let Some(root) = workspace_root {
        executor = executor.with_workspace_root(root);
    }
    Ok((registry, executor))
}

/// 默认（注册表 + 执行器）：配置存在且被允许加载时启用命令钩子，否则空注册表 + Noop。
///
/// 触发条件：`PONY_HOOKS_FILE` 显式指定，或 `PONY_HOOKS_ENABLE=1` 且工作区存在 `.pony/hooks.json`。
pub fn build_default_hooks() -> (
    pony_protocol::hooks::AgentHookRegistry,
    Box<dyn AgentHookExecutor>,
) {
    build_default_hooks_with_workspace_root(None)
}

/// 同 [`build_default_hooks`]，但把 hook cwd 与默认配置路径基准绑定到会话工作区根。
pub fn build_default_hooks_with_workspace_root(
    workspace_root: Option<&Path>,
) -> (
    pony_protocol::hooks::AgentHookRegistry,
    Box<dyn AgentHookExecutor>,
) {
    let explicit = std::env::var_os("PONY_HOOKS_FILE").is_some();
    if !explicit && !workspace_hooks_enabled() {
        return (
            pony_protocol::hooks::AgentHookRegistry::new(),
            Box::new(NoopHookExecutor),
        );
    }

    let candidate = default_hooks_config_path_for(workspace_root);
    let text = match std::fs::read_to_string(&candidate) {
        Ok(text) => text,
        Err(err) => {
            if explicit {
                eprintln!(
                    "[pony-agent][hooks] 无法读取 PONY_HOOKS_FILE={}：{err}，钩子未启用。",
                    candidate.display()
                );
            }
            return (
                pony_protocol::hooks::AgentHookRegistry::new(),
                Box::new(NoopHookExecutor),
            );
        }
    };

    match build_hooks_from_json_str_with_workspace_root(&text, workspace_root) {
        Ok((registry, executor)) if !executor.is_empty() => (registry, Box::new(executor)),
        Ok((registry, _)) => (registry, Box::new(NoopHookExecutor)),
        Err(err) => {
            // 不能再静默降级：配置写错却毫无提示等于"配了也不生效"。
            eprintln!(
                "[pony-agent][hooks] 配置 {} 解析/注册失败：{err}，本次会话钩子未启用。",
                candidate.display()
            );
            (
                pony_protocol::hooks::AgentHookRegistry::new(),
                Box::new(NoopHookExecutor),
            )
        }
    }
}

/// 仅构建执行器（保留旧入口；建议改用 [`build_default_hooks`] 以同时得到注册表）。
pub fn build_default_hook_executor() -> Box<dyn AgentHookExecutor> {
    build_default_hooks().1
}

#[cfg(test)]
mod tests {
    use super::*;
    use pony_protocol::hooks::{
        HookClass, HookFailurePolicy, HookRecoveryMode, HookReplayRequirements,
        HookSideEffectPersistenceRequirements, HookTraceRequirements,
    };

    fn descriptor(name: &str, hook_point: TurnHookPoint) -> AgentHookDescriptor {
        AgentHookDescriptor {
            contract_version: "v1".to_string(),
            name: name.to_string(),
            class: HookClass::Guard,
            priority: 0,
            timeout_ms: 5_000,
            allowed_hook_points: vec![hook_point],
            // Guard 类只允许 Allow/Deny（Observe 属 Observe 类，注册校验会拒绝）。
            allowed_result_kinds: vec![HookResultKind::Allow, HookResultKind::Deny],
            can_block: true,
            default_failure_policy: HookFailurePolicy::FailTurn,
            allowed_failure_policies: vec![HookFailurePolicy::FailTurn],
            default_recovery_mode: HookRecoveryMode::ReplayRequired,
            trace_requirements: HookTraceRequirements {
                include_name: true,
                include_hook_point: true,
                include_elapsed_ms: true,
                include_result_summary: true,
            },
            replay_requirements: HookReplayRequirements {
                include_hook_order: true,
                include_input_summary: true,
            },
            side_effect_persistence_requirements: HookSideEffectPersistenceRequirements {
                require_persistence_evidence: false,
                require_effect_summary: false,
            },
        }
    }

    fn write_hook_script(dir: &Path, name: &str, unix_body: &str, win_body: &str) -> std::path::PathBuf {
        #[cfg(windows)]
        let (script_name, script_body) = {
            let _ = unix_body;
            let cmd_name = format!("{}.cmd", name);
            let cmd_body = format!("@echo off\r\nchcp 65001 >nul 2>&1\r\n{}", win_body);
            (cmd_name, cmd_body)
        };
        #[cfg(not(windows))]
        let (script_name, script_body) = {
            let _ = win_body;
            (format!("{}.sh", name), unix_body.to_string())
        };

        let path = dir.join(script_name);
        std::fs::write(&path, script_body).expect("write script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).expect("meta").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).expect("chmod");
        }
        path
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pony-hook-unit-{}-{}-{}",
            tag,
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("create dir");
        dir
    }

    #[test]
    fn default_hooks_build_registers_descriptors_and_executor() {
        let config = serde_json::json!({
            "hooks": {
                "guard": {
                    "command": "echo '{\"decision\":\"allow\"}'",
                    "hookPoints": ["tool_call_start", "ToolCallEnd"]
                }
            }
        })
        .to_string();
        let (registry, executor) = build_hooks_from_json_str(&config).expect("build hooks");
        assert_eq!(executor.hook_names(), vec!["guard"]);
        let descriptors = registry.list_for_hook_point(&TurnHookPoint::ToolCallStart);
        assert_eq!(
            descriptors.len(),
            1,
            "配置的钩子必须注册进 registry，否则永远不触发"
        );
        assert_eq!(descriptors[0].name, "guard");
        assert_eq!(
            registry.list_for_hook_point(&TurnHookPoint::ToolCallEnd).len(),
            1
        );
    }

    #[test]
    fn parses_config_and_rejects_empty_command() {
        let executor = CommandHookExecutor::from_json_str(
            r#"{"hooks":{"guard":{"command":"echo hi","timeoutMs":1234}}}"#,
        )
        .expect("parse");
        assert_eq!(executor.hook_names(), vec!["guard"]);
        assert!(CommandHookExecutor::from_json_str(r#"{"hooks":{"bad":{"command":"  "}}}"#).is_err());
    }

    #[test]
    fn allow_decision_is_returned() {
        let dir = temp_dir("allow");
        let script = write_hook_script(
            &dir,
            "allow",
            "#!/bin/sh\ncat >/dev/null\necho '{\"decision\":\"allow\",\"summary\":\"ok\"}'\n",
            "echo {\"decision\":\"allow\",\"summary\":\"ok\"}\r\n",
        );
        let mut specs = BTreeMap::new();
        specs.insert(
            "guard".to_string(),
            CommandHookSpec::new(script.to_string_lossy().to_string()),
        );
        let executor = CommandHookExecutor::new(specs);
        let result = executor
            .execute(&descriptor("guard", TurnHookPoint::ToolCallStart), TurnHookPoint::ToolCallStart)
            .expect("execute");
        assert_eq!(result.result_kind, HookResultKind::Allow);
        assert!(!result.blocked);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn deny_decision_blocks() {
        let dir = temp_dir("deny");
        let script = write_hook_script(
            &dir,
            "deny",
            "#!/bin/sh\ncat >/dev/null\necho '{\"decision\":\"deny\",\"reason\":\"blocked by policy\"}'\n",
            "echo {\"decision\":\"deny\",\"reason\":\"blocked by policy\"}\r\n",
        );
        let mut specs = BTreeMap::new();
        specs.insert("guard".to_string(), CommandHookSpec::new(script.to_string_lossy().to_string()));
        let executor = CommandHookExecutor::new(specs);
        let result = executor
            .execute(&descriptor("guard", TurnHookPoint::ToolCallStart), TurnHookPoint::ToolCallStart)
            .expect("execute");
        assert_eq!(result.result_kind, HookResultKind::Deny);
        assert!(result.blocked);
        assert!(matches!(result.structured_result, HookStructuredResult::Deny(_)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn timeout_kills_child_and_errors() {
        let dir = temp_dir("timeout");
        let script = write_hook_script(
            &dir,
            "slow",
            "#!/bin/sh\nsleep 5\n",
            "ping 127.0.0.1 -n 6 >nul\r\n",
        );
        let mut specs = BTreeMap::new();
        specs.insert(
            "guard".to_string(),
            CommandHookSpec::new(script.to_string_lossy().to_string()).with_timeout_ms(200),
        );
        let executor = CommandHookExecutor::new(specs);
        let started = Instant::now();
        let err = executor
            .execute(&descriptor("guard", TurnHookPoint::ToolCallStart), TurnHookPoint::ToolCallStart)
            .expect_err("timeout must error");
        assert!(err.contains("超时"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn invalid_output_errors() {
        let dir = temp_dir("invalid");
        let script = write_hook_script(
            &dir,
            "bad",
            "#!/bin/sh\ncat >/dev/null\necho 'not json'\n",
            "echo not json\r\n",
        );
        let mut specs = BTreeMap::new();
        specs.insert("guard".to_string(), CommandHookSpec::new(script.to_string_lossy().to_string()));
        let executor = CommandHookExecutor::new(specs);
        let err = executor
            .execute(&descriptor("guard", TurnHookPoint::ToolCallStart), TurnHookPoint::ToolCallStart)
            .expect_err("invalid json must error");
        assert!(err.contains("JSON"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unconfigured_hook_falls_back_to_noop_allow() {
        let executor = CommandHookExecutor::new(BTreeMap::new());
        let result = executor
            .execute(
                &descriptor("unknown", TurnHookPoint::ToolCallStart),
                TurnHookPoint::ToolCallStart,
            )
            .expect("noop fallback");
        assert!(!result.blocked);
    }

    #[test]
    fn payload_carries_hook_name_and_point() {
        let dir = temp_dir("payload");
        let capture = dir.join("payload.json");
        let script = write_hook_script(
            &dir,
            "capture",
            &format!("#!/bin/sh\ncat > '{}'\necho '{{\"decision\":\"allow\"}}'\n", capture.display()),
            &format!("more > \"{}\"\r\necho {{\"decision\":\"allow\"}}\r\n", capture.display()),
        );
        let mut specs = BTreeMap::new();
        specs.insert("guard".to_string(), CommandHookSpec::new(script.to_string_lossy().to_string()));
        let executor = CommandHookExecutor::new(specs);
        executor
            .execute(&descriptor("guard", TurnHookPoint::ToolCallStart), TurnHookPoint::ToolCallStart)
            .expect("execute");
        let payload = std::fs::read_to_string(&capture).expect("payload file");
        let value: Value = serde_json::from_str(&payload).expect("payload json");
        assert_eq!(value.get("hookName").and_then(Value::as_str), Some("guard"));
        assert!(value.get("hookPoint").and_then(Value::as_str).is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    // ── v1 沙箱加固（ADR 0067 决策 5）：argv 形态 / cwd 限定 / legacy 审计 ──

    #[test]
    fn argv_form_runs_without_shell_and_keeps_legacy_audit_quiet() {
        #[cfg(unix)]
        {
            // 审计缓冲是**进程全局**的（诊断用途），并行跑测试时其它用例的 legacy 事件会
            // 落进同一缓冲。因此这里用本用例独占的 hook 名，并把断言限定到该名字上
            // （属性不变：argv 形态不得被记成 legacy shell；只是不受其它用例干扰）。
            let hook_name = format!("argv-guard-{}", uuid::Uuid::new_v4());
            // argv 直接 exec：`/bin/echo` + 一个决策 JSON 字面量，完全不经 shell。
            let mut specs = BTreeMap::new();
            specs.insert(
                hook_name.clone(),
                HookSpec::argv(vec![
                    "/bin/echo".to_string(),
                    r#"{"decision":"allow","summary":"argv"}"#.to_string(),
                ])
                .with_timeout_ms(5_000),
            );
            let executor = CommandHookExecutor::from_specs(specs);
            clear_hook_audit_events();
            let result = executor
                .execute(
                    &descriptor(&hook_name, TurnHookPoint::ToolCallStart),
                    TurnHookPoint::ToolCallStart,
                )
                .expect("argv hook must execute");
            assert_eq!(result.result_kind, HookResultKind::Allow);
            let leaked: Vec<HookAuditEvent> = hook_audit_events()
                .into_iter()
                .filter(|event| {
                    event.event == "hook_deprecated_shell" && event.hook_name == hook_name
                })
                .collect();
            assert!(
                leaked.is_empty(),
                "argv 形态不得被记成 legacy shell 弃用事件，实际 {leaked:?}"
            );
        }
    }

    #[test]
    fn legacy_shell_form_records_deprecated_shell_audit_event() {
        let dir = temp_dir("audit-legacy");
        let script = write_hook_script(
            &dir,
            "legacy",
            "#!/bin/sh\ncat >/dev/null\necho '{\"decision\":\"allow\"}'\n",
            "echo {\"decision\":\"allow\"}\r\n",
        );
        // 独占 hook 名：避免并行用例的 legacy 事件让本断言"白捡"通过。
        let hook_name = format!("legacy-guard-{}", uuid::Uuid::new_v4());
        let mut specs = BTreeMap::new();
        specs.insert(
            hook_name.clone(),
            CommandHookSpec::new(script.to_string_lossy().to_string()),
        );
        let executor = CommandHookExecutor::new(specs);
        clear_hook_audit_events();
        executor
            .execute(
                &descriptor(&hook_name, TurnHookPoint::ToolCallStart),
                TurnHookPoint::ToolCallStart,
            )
            .expect("legacy hook must keep working");
        let events = hook_audit_events();
        assert!(
            events.iter().any(|event| event.event == "hook_deprecated_shell"
                && event.hook_name == hook_name),
            "legacy shell 形态必须记 hook_deprecated_shell 审计事件，实际 {events:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn argv_and_cwd_variants_are_parsed_and_conflicting_forms_rejected() {
        let executor = CommandHookExecutor::from_json_str(
            r#"{"hooks":{"guard":{"argv":["/bin/true"],"timeoutMs":120,"cwd":"."}}}"#,
        );
        // `.` 的工作目录在解析期不校验（执行期才限定），这里只验证两形态可解析。
        let executor = executor.expect("argv 形态必须可解析");
        assert_eq!(executor.hook_names(), vec!["guard"]);

        let both = CommandHookExecutor::from_json_str(
            r#"{"hooks":{"guard":{"command":"echo hi","argv":["/bin/true"]}}}"#,
        )
        .expect_err("command 与 argv 同时出现必须拒绝");
        assert!(both.contains("互斥") || both.contains("不得同时"), "{both}");

        let empty_argv = CommandHookExecutor::from_json_str(r#"{"hooks":{"guard":{"argv":[]}}}"#)
            .expect_err("空 argv 必须拒绝");
        assert!(empty_argv.contains("argv"), "{empty_argv}");
    }

    #[test]
    fn execution_rejects_cwd_outside_the_workspace() {
        let dir = temp_dir("cwd-escape");
        let script = write_hook_script(
            &dir,
            "escape",
            "#!/bin/sh\ncat >/dev/null\necho '{\"decision\":\"allow\"}'\n",
            "echo {\"decision\":\"allow\"}\r\n",
        );
        let mut specs = BTreeMap::new();
        specs.insert(
            "guard".to_string(),
            HookSpec::shell(script.to_string_lossy().to_string())
                .with_timeout_ms(5_000)
                .with_cwd("../../../../../../.."),
        );
        let executor = CommandHookExecutor::from_specs(specs);
        let err = executor
            .execute(
                &descriptor("guard", TurnHookPoint::ToolCallStart),
                TurnHookPoint::ToolCallStart,
            )
            .expect_err("cwd 越出工作区必须失败闭合");
        assert!(err.contains("工作目录被拒绝"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
