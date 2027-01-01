//! ACP stdio 传输层（newline-delimited JSON-RPC 2.0）。
//!
//! 分工（真源 §3/§3.2）：本层只做报文收发与配对，不做会话语义：
//! - 出站：`request`（id 关联 + deadline）/ `notify`（无 id）；
//! - 入站：reader 线程按「`id`+`method` = 请求 / `method` 无 `id` = 通知 / `id` 无 `method` = 响应」
//!   三路分流，请求交给 [`AcpInboundRequestHandler`] 应答（无 handler ⇒ fail-closed 回错误，
//!   绝不默认放行权限请求），通知交给 [`AcpNotificationHandler`]（未注入 ⇒ 丢弃 + stderr 诊断）；
//! - 进程：env 白名单 + Unix 独立进程组 + Windows Job Object 子进程树纳管（B165）+
//!   stderr 环形缓冲（尾部 32 行，崩溃诊断用），模式对齐 `agent/plugin_host/transport.rs`。
//!
//! 失败语义（禁吞异常）：所有外部进程异常都映射到 [`AcpTransportError`] 的 8 个 `acp_*` 错误码
//! （§3.2.9），不 panic、不重试、不静默丢弃；连续非法 JSON 行达
//! [`MALFORMED_LINE_STREAK_LIMIT`] 即 fail-closed（`acp_protocol_error`）。

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::AcpAgentSpec;
use crate::process_tree::ProcessTree;
use crate::protocol::method as acp_method;
use crate::protocol::{RequestPermissionOutcome, RequestPermissionResponse};
use pony_tools::plugin_host::capability::{
    apply_child_env, is_denied_env_key, resolve_workspace_dir,
};

/// 单次出站请求预算（NFR：`acp.request_timeout_ms` = 5000）。
///
/// 覆盖 `session/prompt` 等普通请求；超时即 fail-closed（`acp_timeout`）。
/// 注意：`initialize` / `session/new` 属于**握手**阶段，用 [`ACP_HANDSHAKE_TIMEOUT`]
///（真机 `agy acp` 冷启动 + 会话初始化可 >5s，5s 会误杀）。
pub const ACP_REQUEST_TIMEOUT: Duration = Duration::from_millis(5000);

/// 握手阶段（`initialize` / `session/new`）的请求预算（NFR：`acp.handshake_timeout_ms` = 30000）。
///
/// 与 [`ACP_REQUEST_TIMEOUT`] 分开的理由（B178 真机）：`agy acp` / `opencode acp` 冷启动
/// （首次拉起运行时、读凭据、建立内部会话）实测可超过 5s；若仍用 5s 单请求预算，真机会在
/// 握手处被误判成 `acp_timeout` 而 fail-closed。握手只发生一次，放宽到 30s 不放大稳态开销。
pub const ACP_HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(30_000);

/// 入站请求分发的 worker 数（B177 ADVISORY ③）。
///
/// 旧实现是**单线程串行** `for request in receiver`：一个 `terminal/wait_for_exit`
/// （整轮预算最长 120s）会把后续所有入站请求压在队列里（复审实测 `terminal/output`
/// 被压后 5.008s vs 对照 0.002s）。handler 约束是 `Send + Sync`、应答写 stdin 经
/// `Mutex` 串行化，因此可以安全地并发处理——帧不会交错，应答按 `id` 匹配。
pub const ACP_INBOUND_WORKERS: usize = 4;

/// ACP 子进程**专属**扩展 env 白名单（B178 真机挂起根因）。
///
/// 背景：`spawn` 复用 plugin_host 的 `apply_child_env`（MCP/插件共享白名单，F8a 单一真值），
/// 其中不含 `XDG_*` / `TERM` / `LANG`，导致外部 agent 找不到自己的凭据/缓存目录、或在
/// 交互式 CLI 的 TTY 探测分支上挂起。这里在 `apply_child_env` **之后**补这些键（宿主存在才补）。
///
/// 边界：**这是 ACP 专属扩展，不改 MCP/插件共享名单**；每一项仍必须过
/// `plugin_host::capability::is_denied_env_key`（PATH / LD_* / DYLD_* / AWS_* 等照旧拒绝）。
pub const ACP_CHILD_ENV_EXTRA_ALLOWLIST: &[&str] = &[
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "XDG_RUNTIME_DIR",
    "TERM",
    "LANG",
    "LC_ALL",
    "NO_COLOR",
];

/// stdout 连续非法 JSON 行阈值（NFR：`acp.malformed_line_streak_limit` = 3）。
///
/// 未达阈值：记 stderr 诊断并跳过该行（绝不 panic）；达到阈值即 fail-closed（`acp_protocol_error`）。
pub const MALFORMED_LINE_STREAK_LIMIT: u32 = 3;

/// 子进程回收宽限（NFR：`acp.spawn_reap_grace_ms` = 500）。
///
/// `close()`：先关 stdin 等自然退出，超过宽限再对 Unix 进程组 SIGKILL，并同步 `wait()` 回收。
pub const SPAWN_REAP_GRACE: Duration = Duration::from_millis(500);

/// stderr 环形缓冲保留行数（对齐 `plugin_host::transport`）。
pub const STDERR_TAIL_LINES: usize = 32;

/// S-P2-4：stdout JSON-RPC 单行字节上限（4 MiB），防止恶意/失控子进程无换行流式写导致 OOM。
pub const MAX_ACP_STDOUT_LINE_BYTES: usize = 4 * 1024 * 1024;

/// S-P2-4：stderr 诊断单行字节上限（64 KiB），超长行截断并丢弃同行余量。
pub const MAX_ACP_STDERR_LINE_BYTES: usize = 64 * 1024;

/// 迟到响应的有界暂存上限（与 `plugin_host::transport` 的 `pending` 同口径：32 条）。
const LATE_RESPONSE_CAPACITY: usize = 32;

/// JSON-RPC 的「方法不存在」错误码（无 handler 时的通用 fail-closed 应答）。
const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;

/// JSON-RPC 的「内部错误」错误码（本层自身无法构造应答时使用）。
const JSONRPC_INTERNAL_ERROR: i64 = -32603;

/// JSON-RPC 的「需要认证」错误码（ACP v1 的 `auth_required`）。
const JSONRPC_AUTH_REQUIRED: i64 = -32000;

/// reader 线程上行的入站帧（内部类型，不上 wire）。
#[derive(Debug, Clone)]
pub enum AcpInbound {
    /// 响应：`id` 匹配挂起请求。
    Response {
        id: u64,
        result: Result<Value, AcpTransportError>,
    },
    /// 通知：有 `method` 无 `id`（如 `session/update`）。
    Notification { method: String, params: Value },
    /// 请求：有 `id` 且有 `method`（如 `session/request_permission`），必须应答。
    Request {
        id: Value,
        method: String,
        params: Value,
    },
}

/// 入站请求（agent→client）的已解析形态。
#[derive(Debug, Clone)]
pub struct AcpInboundRequest {
    pub id: Value,
    pub method: String,
    pub params: Value,
}

/// 入站请求的应答形态；`Error` 的 `code` 用 JSON-RPC 数字码。
#[derive(Debug, Clone)]
pub enum AcpInboundResponse {
    Result(Value),
    Error {
        code: i64,
        message: String,
        data: Option<Value>,
    },
}

/// 入站请求分发器：由 P1 的 `acp::session` 注入（权限走 `ask_control`、`fs/*` 走治理链、
/// `terminal/*` 走 `ProcessManager`）。
///
/// **fail-closed 硬约束**：未注入 handler 时，`session/request_permission` 必须回
/// `cancelled`（或 JSON-RPC 错误），任何情况下不得默认 `allow`。
pub trait AcpInboundRequestHandler: Send + Sync {
    fn handle(&self, request: AcpInboundRequest) -> AcpInboundResponse;
}

/// 入站**通知**分发器（agent→client 的 `method` 无 `id` 报文，如 `session/update`）。
///
/// 与 [`AcpInboundRequestHandler`] 分开：通知**不产生应答**，只做观测/事件上行
/// （P1 的 `acp::session` 在此把 update 映射为 `turn:delta` / `turn:tool`）。
///
/// 硬约束：未注入 handler 时通知**丢弃并记 stderr 诊断**（不 panic、不阻断读线程）；
/// 通知处理不得影响请求 id 配对（响应按 `id` 匹配，通知永不消耗挂起请求）。
pub trait AcpNotificationHandler: Send + Sync {
    fn handle_notification(&self, method: &str, params: serde_json::Value);
}

/// stdio 传输层错误；`code()` 是 `acp_*` 错误码唯一真源（§3.2.9）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpTransportError {
    /// 子进程启动失败（命令不存在 / 权限不足 / cwd 不合法）。
    Spawn(String),
    /// `initialize` 握手失败（含 `protocolVersion != 1`）。
    Initialize(String),
    /// 协议层错误（非法 JSON、id 无法归属、缺 result）。
    Protocol(String),
    /// agent 明确返回 JSON-RPC error。
    Agent(String),
    /// agent 以 `stopReason: refusal` 结束（P1 归约用）。
    Refused(String),
    /// agent 要求认证（JSON-RPC `-32000`）。
    AuthRequired(String),
    /// agent 不支持该方法（JSON-RPC `-32601 Method not found`）。
    ///
    /// B179：`session/delete` / `session/fork` 在 agy 上回 `-32601`；这是「不支持」而非会话
    /// 故障，调用方据此降级（跳过/隐藏能力），不得当通用 `acp_agent_error` 报错。
    Unsupported(String),
    /// agent 触发限流（如 429 / `-32029` / rate limit）。
    RateLimited {
        message: String,
        retry_after_ms: Option<u64>,
    },
    /// agent 配额或额度耗尽（quota / credit / billing）。
    QuotaExceeded {
        message: String,
        retry_after_ms: Option<u64>,
    },
    /// 单次请求超过 deadline。
    Timeout(String),
    /// 会话不可用（stdin 已关 / 进程已退出）。
    Unavailable(String),
}

impl std::fmt::Display for AcpTransportError {
    #[expect(clippy::match_same_arms, reason = "显式分列不同语义分支以保持模式匹配可读性与穷尽性")]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (code, message) = match self {
            Self::Spawn(message) => (self.code(), message),
            Self::Initialize(message) => (self.code(), message),
            Self::Protocol(message) => (self.code(), message),
            Self::Agent(message) => (self.code(), message),
            Self::Refused(message) => (self.code(), message),
            Self::AuthRequired(message) => (self.code(), message),
            Self::Unsupported(message) => (self.code(), message),
            Self::RateLimited { message, .. } => (self.code(), message),
            Self::QuotaExceeded { message, .. } => (self.code(), message),
            Self::Timeout(message) => (self.code(), message),
            Self::Unavailable(message) => (self.code(), message),
        };
        write!(formatter, "{code}: {message}")
    }
}

impl std::error::Error for AcpTransportError {}

impl AcpTransportError {
    /// 稳定的机器可读错误码：
    /// `acp_spawn_failed` / `acp_initialize_failed` / `acp_protocol_error` / `acp_agent_error`
    /// / `acp_agent_refused` / `acp_auth_required` / `acp_method_not_supported`
    /// / `acp_rate_limited` / `acp_quota_exceeded` / `acp_timeout` / `acp_unavailable`。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Spawn(_) => "acp_spawn_failed",
            Self::Initialize(_) => "acp_initialize_failed",
            Self::Protocol(_) => "acp_protocol_error",
            Self::Agent(_) => "acp_agent_error",
            Self::Refused(_) => "acp_agent_refused",
            Self::AuthRequired(_) => "acp_auth_required",
            Self::Unsupported(_) => "acp_method_not_supported",
            Self::RateLimited { .. } => "acp_rate_limited",
            Self::QuotaExceeded { .. } => "acp_quota_exceeded",
            Self::Timeout(_) => "acp_timeout",
            Self::Unavailable(_) => "acp_unavailable",
        }
    }

    /// 当错误为限流或配额耗尽且响应携带建议冷却时长时，返回建议重试毫秒数。
    #[must_use]
    pub fn retry_after_ms(&self) -> Option<u64> {
        match self {
            Self::RateLimited { retry_after_ms, .. }
            | Self::QuotaExceeded { retry_after_ms, .. } => *retry_after_ms,
            _ => None,
        }
    }
}

/// 一个已 spawn 的 ACP agent 子进程 + stdio JSON-RPC 通道。
pub struct AcpTransport {
    child: Child,
    /// B165：子进程树纳管（Windows = Job Object；其他平台为占位，语义由 `process_group(0)`
    /// + 进程组 SIGKILL 承担）。`close()`/`Drop` 先终止整棵树，再回收直接子进程。
    tree: ProcessTree,
    /// `Option` 便于 `close()` 时 take 并关闭（EOF 让 agent 自行退出）。
    ///
    /// `Arc` 是为了让 reader 线程也能写应答（入站请求必须回写 result/error）：进程是唯一的
    /// writer，两条写路径共用同一把锁，保证每次写出的是一整行（不交错、不撕裂）。
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    /// reader 线程上行的入站帧。
    inbound: Mutex<Receiver<AcpInbound>>,
    /// 入站请求分发器（未注入 = fail-closed）。
    handler: Arc<Mutex<Option<Arc<dyn AcpInboundRequestHandler>>>>,
    /// 入站通知分发器（未注入 = 丢弃 + stderr 诊断）。
    notification_handler: Arc<Mutex<Option<Arc<dyn AcpNotificationHandler>>>>,
    /// stderr 尾部环形缓冲（诊断证据）。
    stderr_tail: Arc<Mutex<Vec<String>>>,
    /// 出站请求 id 分配器。
    next_id: AtomicU64,
    /// stdout 连续非法 JSON 行计数（达 [`MALFORMED_LINE_STREAK_LIMIT`] fail-closed）。
    ///
    /// 计数读写都在 reader 线程（持同一 `Arc`）；结构体侧保留该字段是 P0 冻结契约的一部分，
    /// 供 P1 会话层/诊断读取，故此处允许「结构体侧未读」。
    #[expect(dead_code, reason = "保留供跨平台、测试或后续特性接入使用的内部定义")]
    malformed_streak: Arc<AtomicU32>,
    /// 已发出终止信号（幂等标记）。
    terminated: Mutex<bool>,
    /// 迟到/乱序响应有界暂存（按 id）：超时后到达的响应绝不静默丢弃。
    late_responses: Mutex<HashMap<u64, Result<Value, AcpTransportError>>>,
    /// 出站请求串行闸：同一 transport 上的请求必须排队（stdout 不可重放，收包方会互相抢响应）。
    request_lock: Mutex<()>,
    /// reader 线程记录的 fail-closed 原因（协议错乱 / agent 退出），让挂起的 `request`
    /// 立即返回真源错误码而不是塌缩成 `acp_unavailable`。
    fatal: Arc<Mutex<Option<AcpTransportError>>>,
    /// stdout 读线程句柄（B177 ADVISORY ②）。
    ///
    /// 旧实现 `spawn` 后直接丢弃句柄，`close()` 只终止子进程不 join——于是分发线程可能
    /// 活到 handler 返回之后（进程已死、线程仍在跑 handler），既拿不到「关闭完成」的确定性，
    /// 也让资源回收时机不可测。现在三组线程句柄都随结构体持有，`close()` 统一 join。
    reader: Option<JoinHandle<()>>,
    /// stderr 排空线程句柄（同上）。
    stderr_reader: Option<JoinHandle<()>>,
    /// 入站请求分发 worker 句柄（同上）。
    inbound_workers: Vec<JoinHandle<()>>,
}

impl std::fmt::Debug for AcpTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpTransport").finish_non_exhaustive()
    }
}

impl AcpTransport {
    /// 启动外部 ACP agent。
    ///
    /// 隔离面在此收口：`env_clear()` + 白名单（复用
    /// `agent::plugin_host::capability::apply_child_env`）、`current_dir = cwd`（必须是
    /// canonicalize 过的绝对路径）、Unix `process_group(0)`。
    ///
    /// # env 合并顺序（B183 冻结契约，后者覆盖前者）
    /// 1. **宿主白名单**：`apply_child_env` 的 `ENV_ALLOWLIST` 基础项（`env_clear()` 后的唯一
    ///    基础来源；未列入白名单的宿主变量一律不继承）；
    /// 2. **代理文件**：`spec.inherit_proxy_env == true` 时注入
    ///    [`crate::config::resolve_proxy_env`] 的结果（`<HOME>/.pony/proxy.env` 的
    ///    `*_proxy`，已过 `is_denied_env_key`）；`false` ⇒ 跳过（该 agent 直连/自定义代理）；
    /// 3. **`spec.env`**：清单里显式声明的键值（覆盖同名代理键）；
    /// 4. **`extra_env`**：调用方本次 spawn 的显式覆盖（最高优先）。
    ///
    /// 上述所有来源最终仍经 `apply_child_env` 的白名单/拒绝键二次收口：任何来源都不得把
    /// provider key / `SSH_AUTH_SOCK` / `LD_*` 带进子进程。**task-26 接线前**，代码只做
    /// 步骤 1/3/4（步骤 2 待实现），不得据此认为代理注入已生效。
    pub fn spawn(
        spec: &AcpAgentSpec,
        cwd: &Path,
        extra_env: &[(String, String)],
    ) -> Result<Self, AcpTransportError> {
        // §3.2.2：cwd 必须绝对（`session/new` 也要求绝对路径）；`resolve_workspace_dir` 是
        // 插件/命令钩子同一把校验尺（存在性 + 是目录 + canonicalize，符号链接按真实落点）。
        if !cwd.is_absolute() {
            return Err(AcpTransportError::Spawn(format!(
                "session cwd 必须是绝对路径（§3.2.2），实际 `{}`。",
                cwd.display()
            )));
        }
        let workspace = resolve_workspace_dir(cwd).map_err(AcpTransportError::Spawn)?;

        let mut process = prepare_child_command(spec, &workspace, extra_env);

        let mut child = process.spawn().map_err(|error| {
            AcpTransportError::Spawn(format!("启动 ACP agent `{}` 失败：{error}。", spec.command))
        })?;
        // B165：spawn 后**立刻**纳管整棵树（Windows = Job Object 绑定 + 成员校验），
        // 失败即 fail-closed（回滚已 spawn 的子进程），绝不降级为"只杀直接子进程"。
        let tree = match ProcessTree::contain(&child) {
            Ok(tree) => tree,
            Err(error) => {
                reap_child(child);
                return Err(AcpTransportError::Spawn(format!(
                    "纳管 ACP agent 子进程树失败（{error}）；已回滚子进程。"
                )));
            }
        };

        let Some(stdin) = child.stdin.take() else {
            reap_child_and_tree(child, tree);
            return Err(AcpTransportError::Spawn("无法获取 agent stdin。".into()));
        };
        let Some(stdout) = child.stdout.take() else {
            reap_child_and_tree(child, tree);
            return Err(AcpTransportError::Spawn("无法获取 agent stdout。".into()));
        };
        let Some(stderr) = child.stderr.take() else {
            reap_child_and_tree(child, tree);
            return Err(AcpTransportError::Spawn("无法获取 agent stderr。".into()));
        };

        let stdin = Arc::new(Mutex::new(Some(stdin)));
        let stderr_tail = Arc::new(Mutex::new(Vec::<String>::new()));
        let handler = Arc::new(Mutex::new(None));
        let notification_handler = Arc::new(Mutex::new(None));
        let malformed_streak = Arc::new(AtomicU32::new(0));
        let fatal = Arc::new(Mutex::new(None));
        let (sender, receiver) = mpsc::channel::<AcpInbound>();
        // 入站**请求**专用分发线程（B4）：handler 应答可能长时间阻塞（例如
        // `terminal/wait_for_exit` 的整轮预算可达 120s），绝不能内联在读线程上——否则会拖住
        // 后续所有入站帧的读取与响应匹配（长命令会连带把其它请求饿死）。
        let (request_sender, request_receiver) = mpsc::channel::<AcpInboundRequest>();
        // B177 ADVISORY ③：从「单线程串行」改为**有界 worker 池**（见 `ACP_INBOUND_WORKERS`）。
        // 取任务时短暂持锁（`recv` 立即返回），处理在锁外 ⇒ 一个慢 handler 不再挡住其它 worker 取活。
        let request_receiver = Arc::new(Mutex::new(request_receiver));
        let mut spawn_error = None;
        let mut inbound_workers: Vec<JoinHandle<()>> = Vec::with_capacity(ACP_INBOUND_WORKERS);
        for worker in 0..ACP_INBOUND_WORKERS {
            let stdin = Arc::clone(&stdin);
            let handler = Arc::clone(&handler);
            let stderr_tail = Arc::clone(&stderr_tail);
            let fatal = Arc::clone(&fatal);
            let receiver = Arc::clone(&request_receiver);
            let spawned = std::thread::Builder::new()
                .name(format!("acp-inbound-{worker}"))
                .spawn(move || loop {
                    let request = {
                        let guard = match receiver.lock() {
                            Ok(guard) => guard,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        match guard.recv() {
                            Ok(request) => request,
                            // 读线程已退出（sender 全 drop）：正常收尾。
                            Err(_) => break,
                        }
                    };
                    let outcome = respond_to_inbound_request(
                        &stdin,
                        &handler,
                        request.id.clone(),
                        &request.method,
                        request.params.clone(),
                    );
                    if let Err(error) = outcome {
                        // 应答写不出去 = agent 已不可写：记录真源错误码后停止该 worker（不重试）。
                        push_bounded(
                            &stderr_tail,
                            format!("[acp] 入站请求应答写入失败：{error}"),
                        );
                        record_fatal(&fatal, error);
                        break;
                    }
                });
            if let Err(error) = spawned {
                spawn_error = Some(error);
                break;
            }
            if let Ok(handle) = spawned {
                inbound_workers.push(handle);
            }
        }
        if let Some(error) = spawn_error {
            reap_child_and_tree(child, tree);
            // 先关发送端再 join：worker 的循环只在 `recv()` 返回 Err 时退出，而 Err 来自
            // 「sender 全 drop」。此时 reader 线程尚未启动（`request_sender` 仍在本作用域），
            // 直接 join 会永久阻塞——所以必须显式 drop 后再 join（B177 ADVISORY ② 的同口径）。
            drop(request_sender);
            drop(request_receiver);
            for handle in inbound_workers {
                let _ = handle.join();
            }
            return Err(AcpTransportError::Spawn(format!(
                "启动入站请求分发线程失败：{error}。"
            )));
        }

        // stdout 读线程：按行解析 + 三路分流（请求转交分发线程，通知内联，响应上送）。
        let reader = std::thread::Builder::new()
            .name("acp-stdout".to_string())
            .spawn({
                let notification_handler = Arc::clone(&notification_handler);
                let malformed_streak = Arc::clone(&malformed_streak);
                let stderr_tail = Arc::clone(&stderr_tail);
                let fatal = Arc::clone(&fatal);
                move || {
                    read_loop(
                        stdout,
                        sender,
                        request_sender,
                        notification_handler,
                        stderr_tail,
                        malformed_streak,
                        fatal,
                    );
                }
            });
        let reader = match reader {
            Ok(handle) => handle,
            Err(error) => {
                reap_child_and_tree(child, tree);
                return Err(AcpTransportError::Spawn(format!(
                    "启动 stdout 读线程失败：{error}。"
                )));
            }
        };

        // stderr 排空线程：只保留尾部 [`STDERR_TAIL_LINES`] 行作为崩溃诊断证据。
        let stderr_reader = std::thread::Builder::new()
            .name("acp-stderr".to_string())
            .spawn({
                let tail = Arc::clone(&stderr_tail);
                move || drain_stderr_bounded(stderr, &tail)
            });
        let stderr_reader = match stderr_reader {
            Ok(handle) => handle,
            Err(error) => {
                // 读线程已就绪但诊断通道起不来：按启动失败处理，同步回收子进程（不泄漏）。
                reap_child_and_tree(child, tree);
                let _ = reader.join();
                drop(request_receiver);
                for handle in inbound_workers {
                    let _ = handle.join();
                }
                return Err(AcpTransportError::Spawn(format!(
                    "启动 stderr 读线程失败：{error}。"
                )));
            }
        };

        Ok(Self {
            child,
            tree,
            stdin,
            inbound: Mutex::new(receiver),
            handler,
            notification_handler,
            stderr_tail,
            next_id: AtomicU64::new(1),
            malformed_streak,
            terminated: Mutex::new(false),
            late_responses: Mutex::new(HashMap::new()),
            request_lock: Mutex::new(()),
            fatal,
            reader: Some(reader),
            stderr_reader: Some(stderr_reader),
            inbound_workers,
        })
    }

    /// 子进程 pid。
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// stderr 尾部若干行（诊断用）。
    pub fn stderr_tail(&self) -> Vec<String> {
        self.stderr_tail
            .lock()
            .map(|tail| tail.clone())
            .unwrap_or_default()
    }

    /// 注入 / 替换入站请求分发器。
    pub fn set_handler(&mut self, handler: Arc<dyn AcpInboundRequestHandler>) {
        if let Ok(mut slot) = self.handler.lock() {
            *slot = Some(handler);
        }
    }

    /// 注入 / 替换入站通知分发器（`&self`：reader 线程运行期可热替换）。
    ///
    /// 未注入时 reader 线程对 `session/update` 等通知只记 stderr 诊断并丢弃，不得 panic。
    pub fn set_notification_handler(&self, handler: Arc<dyn AcpNotificationHandler>) {
        if let Ok(mut slot) = self.notification_handler.lock() {
            *slot = Some(handler);
        }
    }

    /// 发送通知（无 id、不等待响应），如 `session/cancel`。
    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
    pub fn notify(&self, method: &str, params: Value) -> Result<(), AcpTransportError> {
        if let Some(error) = self.fatal_error() {
            return Err(error);
        }
        write_line(
            &self.stdin,
            &json!({ "jsonrpc": "2.0", "method": method, "params": params }),
        )
    }

    /// 发送请求并按 `deadline` 等待同 id 响应，返回 `result`。
    ///
    /// 同一 transport 上的请求串行化；迟到响应有界暂存；入站请求由专用分发线程应答（读线程不再阻塞）。
    #[expect(clippy::needless_continue, reason = "显式 continue 标注循环跳过分支以增强控制流可读性")]
    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
    pub fn request(
        &self,
        method: &str,
        params: Value,
        deadline: Duration,
    ) -> Result<Value, AcpTransportError> {
        // 串行闸：收包通道是单流的，两个请求同时等会把对方的响应吞掉。
        let _serial = self
            .request_lock
            .lock()
            .map_err(|_| AcpTransportError::Unavailable("request 串行锁已中毒。".into()))?;
        // 已 fail-closed 的会话不得再发新请求（不重试、不放行）。
        if let Some(error) = self.fatal_error() {
            return Err(error);
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        write_line(
            &self.stdin,
            &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
        )?;

        let started = Instant::now();
        let end = started
            .checked_add(deadline)
            .unwrap_or(started + Duration::from_secs(3600));

        loop {
            if let Some(buffered) = self.take_late_response(id) {
                return buffered;
            }
            if let Some(error) = self.fatal_error() {
                return Err(error);
            }

            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // B178-3：deadline 到点时通道里可能**已经**有本请求的响应/error 帧（刚入队但
                // 尚未被 recv 消费）。已收到的帧优先于 deadline 归因——绝不允许「agent 已明确
                // 报错」被上报成 acp_timeout。
                if let Some(outcome) = self.drain_ready_responses(id) {
                    return outcome;
                }
                return Err(AcpTransportError::Timeout(format!(
                    "`{method}` 请求超过 {deadline:?} 未响应。stderr: {:?}",
                    self.stderr_tail()
                )));
            }

            let received = {
                let receiver = self
                    .inbound
                    .lock()
                    .map_err(|_| AcpTransportError::Unavailable("收包锁已中毒。".into()))?;
                receiver.recv_timeout(remaining)
            };

            match received {
                Ok(AcpInbound::Response {
                    id: response_id,
                    result,
                }) if response_id == id => return result,
                Ok(AcpInbound::Response {
                    id: response_id,
                    result,
                }) => {
                    // 迟到/乱序响应：有界暂存，绝不静默丢弃。
                    self.buffer_late_response(response_id, result);
                }
                // reader 线程已内联消费请求/通知，本通道只上送响应；防御性跳过。
                Ok(_) => continue,
                Err(RecvTimeoutError::Timeout) => {
                    // reader 线程可能刚记录 fail-closed（通道尚未断开）：优先返回真源错误码。
                    if let Some(error) = self.fatal_error() {
                        return Err(error);
                    }
                    return Err(AcpTransportError::Timeout(format!(
                        "`{method}` 请求超过 {deadline:?} 未响应。stderr: {:?}",
                        self.stderr_tail()
                    )));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    if let Some(error) = self.fatal_error() {
                        return Err(error);
                    }
                    return Err(AcpTransportError::Unavailable(format!(
                        "agent 管道已关闭（`{method}` 期间崩溃或自行退出）。stderr: {:?}",
                        self.stderr_tail()
                    )));
                }
            }
        }
    }

    /// 关闭并回收子进程（幂等）。
    ///
    /// 顺序：关 stdin → 宽限 [`SPAWN_REAP_GRACE`] → **整棵进程树终止**（Unix 进程组 SIGKILL /
    /// Windows Job Object `TerminateJobObject`）→ `kill()` + `wait()` → 释放纳管句柄 →
    /// **join 三组工作线程**（B177 ADVISORY ②）。
    pub fn close(&mut self) {
        {
            // 中毒不 panic 也不早退：中毒只说明此前有线程在持锁时 panic，
            // “已终止”位本身仍可读——跳过终止会把子进程与孙进程留成孤儿。
            let mut terminated = self
                .terminated
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *terminated {
                return;
            }
            *terminated = true;
        }

        if let Ok(mut guard) = self.stdin.lock() {
            if let Some(mut stdin) = guard.take() {
                let _ = stdin.flush();
                drop(stdin);
            }
        }

        let grace_deadline = Instant::now() + SPAWN_REAP_GRACE;
        let exited_on_its_own = loop {
            if Instant::now() >= grace_deadline {
                break false;
            }
            match self.child.try_wait() {
                // 直接子进程已退出（`try_wait` 已回收），但 agent 可能留下孙进程：
                // 仍必须终止整棵树并释放纳管句柄，不能只 return（否则 Windows 上残留孙进程
                // 要等到 `Drop` 才被 kill-on-close 兜住，Unix 上则完全不回收）。
                Ok(Some(_)) => break true,
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                // 观察失败不折叠为「已退出」：继续走 SIGKILL 兜底（禁止静默放行）。
                Err(_) => break false,
            }
        };

        self.terminate_tree();
        if !exited_on_its_own {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        self.join_worker_threads();
    }

    /// join 子进程的读线程与入站分发 worker（B177 ADVISORY ②）。
    ///
    /// 为什么必须做：旧实现把 `JoinHandle` 直接丢掉，`close()` 只终止子进程。于是
    /// 「关闭完成」并不等于「没有线程还在跑 handler」——分发线程可能活到 handler 返回之后，
    /// 期间的日志/错误都记在已死的 transport 上，资源回收时机也不可测。
    ///
    /// join 顺序是**语义必需**，不是风格：
    /// 1. 先 join stdout 读线程——它持有 `request_sender` 的克隆；进程死后 stdout EOF，
    ///    读线程退出并 drop 该 sender；
    /// 2. 再 join 入站 worker——它们的循环只在 `recv()` 返回 `Err` 时退出，而 `Err` 要求
    ///    **所有** sender 都已 drop（含本结构体侧的 `request_sender`：它在 spawn 时被 move 进
    ///    读线程，故只需等第 1 步）；
    /// 3. 最后 join stderr 排空线程（同样靠 EOF 自然退出）。
    ///
    /// 任一线程 panic 不传播：关闭路径的职责是回收，不是重新抛出别人的 panic。
    fn join_worker_threads(&mut self) {
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
        for handle in self.inbound_workers.drain(..) {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_reader.take() {
            let _ = handle.join();
        }
    }

    /// 终止整棵进程树并释放纳管句柄（幂等）。
    ///
    /// 顺序：Unix 先对进程组 SIGKILL（覆盖孙进程）→ Windows 终止 Job → 释放 Job 句柄
    /// （kill-on-close 兜底）。直接子进程可能已先退出，本方法仍须执行。
    fn terminate_tree(&mut self) {
        #[cfg(unix)]
        kill_process_group(self.child.id());
        self.tree.terminate();
        self.tree.close();
    }

    /// 已记录的 fail-closed 原因（只读快照，不清空：会话级失败不可恢复）。
    fn fatal_error(&self) -> Option<AcpTransportError> {
        self.fatal.lock().ok().and_then(|slot| slot.clone())
    }

    /// 非阻塞消费所有已入队帧：命中目标 id 的主响应即返回；其余响应进迟到缓冲。
    ///
    /// 语义：只要响应帧**已经到达本进程**，就绝不因 deadline 到期而改报超时。
    #[expect(clippy::needless_continue, reason = "显式 continue 标注循环跳过分支以增强控制流可读性")]
    fn drain_ready_responses(&self, id: u64) -> Option<Result<Value, AcpTransportError>> {
        loop {
            let frame = {
                let receiver = self.inbound.lock().ok()?;
                receiver.try_recv()
            };
            match frame {
                Ok(AcpInbound::Response {
                    id: response_id,
                    result,
                }) => {
                    if response_id == id {
                        return Some(result);
                    }
                    self.buffer_late_response(response_id, result);
                }
                Ok(_) => continue,
                // 空 / 断开：没有已到达的目标帧（断开由主循环 Disconnected 分支归因）。
                Err(_) => return None,
            }
        }
    }

    /// 迟到/乱序响应有界暂存（绝不静默丢弃）。
    fn buffer_late_response(&self, id: u64, result: Result<Value, AcpTransportError>) {
        if let Ok(mut late) = self.late_responses.lock() {
            late.insert(id, result);
            while late.len() > LATE_RESPONSE_CAPACITY {
                let Some(oldest) = late.keys().copied().min() else {
                    break;
                };
                late.remove(&oldest);
            }
        }
    }

    fn take_late_response(&self, id: u64) -> Option<Result<Value, AcpTransportError>> {
        self.late_responses
            .lock()
            .ok()
            .and_then(|mut late| late.remove(&id))
    }
}

/// 构造 ACP 子进程的 [`Command`]（**隔离面唯一入口**：env 白名单 + ACP 扩展键都在这里收口）。
///
/// 从 `spawn` 抽出是为了守住 `spawn` 的体量上限（`size:check`）；行为与抽出前逐字一致。
fn prepare_child_command(
    spec: &AcpAgentSpec,
    workspace: &Path,
    extra_env: &[(String, String)],
) -> Command {
    let mut process = Command::new(&spec.command);
    process
        .args(&spec.args)
        .current_dir(workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Unix：独立进程组，`close()`/`Drop` 时对整组 SIGKILL（覆盖 agent 派生的孙进程）。
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        process.process_group(0);
    }
    // Windows（B165）：以 CREATE_SUSPENDED 创建，纳管（Job 绑定 + 成员校验）成功后再恢复，
    // 收敛 `spawn → 纳管` 的逃逸窗口；同时带 CREATE_NO_WINDOW（控制台子进程不弹窗，
    // 与 `agent::process` 同口径——`creation_flags` 是覆盖语义，两个 flag 必须一起给）。
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        process.creation_flags(
            windows_sys::Win32::System::Threading::CREATE_NO_WINDOW
                | windows_sys::Win32::System::Threading::CREATE_SUSPENDED,
        );
    }
    // 隔离面唯一入口（F8a）：所有 env 来源最终经 `apply_child_env` 的白名单/拒绝键收口，
    // provider key、`SSH_AUTH_SOCK`、`LD_*` 等一律不外泄。
    //
    // B183 合并顺序（后者覆盖前者，单次注入避免多次 `Command::env` 的顺序歧义）：
    // 1. 宿主白名单（`apply_child_env` 内部先 `env_clear()` 再透传 `ENV_ALLOWLIST`）；
    // 2. `proxy.env`（仅 `spec.inherit_proxy_env == true`；已按 `*_proxy` + deny 表过滤）；
    // 3. `spec.env`（清单显式声明，覆盖同名代理键）；
    // 4. `extra_env`（调用方本次 spawn 的显式覆盖，最高优先）。
    // 无 `<HOME>/.pony/proxy.env` 时 `resolve_proxy_env()` 返回空 ⇒ 行为与 B183 前逐字一致。
    let mut merged_env: Vec<(String, String)> = Vec::new();
    if spec.inherit_proxy_env {
        merged_env.extend(crate::config::resolve_proxy_env());
    }
    merged_env.extend(
        spec.env
            .iter()
            .map(|item| (item.name.clone(), item.value.clone())),
    );
    merged_env.extend(extra_env.iter().cloned());
    apply_child_env(&mut process, &merged_env);
    // B178：ACP 专属扩展（见 [`ACP_CHILD_ENV_EXTRA_ALLOWLIST`]），仍逐键过 deny 表。
    apply_acp_child_env_extras(&mut process);
    process
}

impl Drop for AcpTransport {
    fn drop(&mut self) {
        self.close();
    }
}

/// 补 ACP 专属扩展 env（`ACP_CHILD_ENV_EXTRA_ALLOWLIST`）：宿主存在才写入，命中 deny 表跳过。
fn apply_acp_child_env_extras(command: &mut Command) {
    for key in ACP_CHILD_ENV_EXTRA_ALLOWLIST {
        if is_denied_env_key(key) {
            // 与显式声明同口径：只打键名，绝不打值。
            pony_observability::otel::log::log_json_with_fields(
                "warn",
                "acp 扩展 env 命中 deny 表，已跳过（fail-closed；只记键名）",
                None,
                &[("key", json!(key))],
            );
            continue;
        }
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
}

/// 启动失败时同步回收已 spawn 的子进程（不泄漏、不产生僵尸）。
fn reap_child(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// 启动失败时回收**已纳管**的子进程树：先终止整棵树并释放纳管句柄，再回收直接子进程。
///
/// 顺序理由（B165 评审阻断项②）：`TerminateJobObject` 若失败，kill-on-close 兜底只在句柄
/// 关闭后生效——先 `wait()` 会让兜底推迟到孙进程自然结束，故必须先 terminate + close。
pub(crate) fn reap_child_and_tree(mut child: Child, mut tree: ProcessTree) {
    #[cfg(unix)]
    kill_process_group(child.id());
    tree.terminate();
    tree.close();
    let _ = child.kill();
    let _ = child.wait();
}

/// 对进程组发 SIGKILL（`pgid == pid`，由 `spawn` 的 `process_group(0)` 建立）。
///
/// pid 域在 Linux/macOS 上远小于 `i32::MAX`（Linux `pid_max` 上限 4194304）；
/// 越界在物理上不可达，此时**宁可不发信号**也不用 `as` 静默截断——截断后的 `-pid`
/// 可能指向别的进程组（杀错进程比少杀一个严格更糟）。
#[cfg(unix)]
pub(crate) fn kill_process_group(pid: u32) {
    let Ok(pid) = i32::try_from(pid) else {
        return;
    };
    // safety: 进程组由本模块以 process_group(0) 创建，pgid == 子进程 pid。
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
}

/// 写一行 JSON-RPC 报文（整行一次写出，两条写路径共用同一把 stdin 锁）。
fn write_line(
    stdin: &Arc<Mutex<Option<ChildStdin>>>,
    payload: &Value,
) -> Result<(), AcpTransportError> {
    let mut line = serde_json::to_string(payload).map_err(|error| {
        AcpTransportError::Protocol(format!("序列化 JSON-RPC 报文失败：{error}。"))
    })?;
    line.push('\n');
    let mut guard = stdin
        .lock()
        .map_err(|_| AcpTransportError::Unavailable("stdin 锁已中毒。".into()))?;
    let stdin = guard.as_mut().ok_or_else(|| {
        AcpTransportError::Unavailable("agent stdin 已关闭（进程已退出）。".into())
    })?;
    stdin
        .write_all(line.as_bytes())
        .and_then(|()| stdin.flush())
        .map_err(|error| {
            AcpTransportError::Unavailable(format!(
                "写入 agent stdin 失败（进程可能已退出）：{error}。"
            ))
        })
}

/// stdout 读线程主循环：三路分流 + fail-closed 计数 + stderr 诊断。
#[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
fn read_loop(
    stdout: ChildStdout,
    sender: Sender<AcpInbound>,
    request_sender: Sender<AcpInboundRequest>,
    notification_handler: Arc<Mutex<Option<Arc<dyn AcpNotificationHandler>>>>,
    stderr_tail: Arc<Mutex<Vec<String>>>,
    malformed_streak: Arc<AtomicU32>,
    fatal: Arc<Mutex<Option<AcpTransportError>>>,
) {
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        match read_bounded_line(
            &mut reader,
            MAX_ACP_STDOUT_LINE_BYTES,
            OversizePolicy::FailClosed,
            &mut line,
        ) {
            // EOF：agent 自行退出/崩溃（挂起的请求由 `request` 以管道断开报错）。
            Ok(BoundedLineStatus::Eof) | Err(_) => break,
            Ok(BoundedLineStatus::Line) => {}
            Ok(BoundedLineStatus::ExceededLimit) => {
                let err = AcpTransportError::Protocol(format!(
                    "stdout 单行超过上限 {MAX_ACP_STDOUT_LINE_BYTES} 字节，传输层 fail-closed。"
                ));
                push_bounded(&stderr_tail, err.to_string());
                record_fatal(&fatal, err);
                break;
            }
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let value: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(error) => {
                let streak = malformed_streak.fetch_add(1, Ordering::SeqCst) + 1;
                push_bounded(
                    &stderr_tail,
                    format!("[acp] 非法 JSON 行（连续第 {streak} 行）：{error}；原文={trimmed}"),
                );
                if streak >= MALFORMED_LINE_STREAK_LIMIT {
                    record_fatal(
                        &fatal,
                        AcpTransportError::Protocol(format!(
                            "stdout 连续 {streak} 行非法 JSON（上限 {MALFORMED_LINE_STREAK_LIMIT}），传输层 fail-closed。"
                        )),
                    );
                    break;
                }
                continue;
            }
        };
        // 任何一条合法报文都会打断「连续」计数（A8 语义：连续 N 行才算违约）。
        malformed_streak.store(0, Ordering::SeqCst);

        if let Some(method) = value.get("method").and_then(Value::as_str) {
            let params = value.get("params").cloned().unwrap_or(Value::Null);
            let id = value.get("id").filter(|id| !id.is_null()).cloned();
            let outcome = if let Some(id) = id { request_sender
            .send(AcpInboundRequest {
                id,
                method: method.to_string(),
                params,
            })
            .map_err(|_| {
                AcpTransportError::Unavailable(
                    "入站请求分发线程已退出（应答侧不可用）。".to_string(),
                )
            }) } else {
                dispatch_notification(&notification_handler, &stderr_tail, method, params);
                Ok(())
            };
            if let Err(error) = outcome {
                // 应答写不出去 = agent 已不可写：记录真源错误码后停止读线程（不重试）。
                record_fatal(&fatal, error);
                break;
            }
            continue;
        }

        // 无 `method`：只可能是响应。缺可解析 id 的报文永远无法归属 → fail-closed。
        let Some(response_id) = response_id(&value) else {
            record_fatal(
                &fatal,
                AcpTransportError::Protocol(format!("响应帧缺可解析 id，无法归属：{trimmed}")),
            );
            break;
        };
        let result = extract_result(&value);
        if sender
            .send(AcpInbound::Response {
                id: response_id,
                result,
            })
            .is_err()
        {
            // 接收端已销毁（transport 已 drop）：读线程安静退出，调用方已不在。
            break;
        }
    }
}

/// 分发一条入站**请求**：有 handler 用 handler 的应答，无 handler 走 fail-closed。
#[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
fn respond_to_inbound_request(
    stdin: &Arc<Mutex<Option<ChildStdin>>>,
    handler: &Arc<Mutex<Option<Arc<dyn AcpInboundRequestHandler>>>>,
    id: Value,
    method: &str,
    params: Value,
) -> Result<(), AcpTransportError> {
    let handler = handler.lock().ok().and_then(|slot| slot.clone());
    let response = match handler {
        Some(handler) => handler.handle(AcpInboundRequest {
            id: id.clone(),
            method: method.to_string(),
            params,
        }),
        None => fail_closed_inbound_response(method),
    };
    write_line(stdin, &inbound_response_payload(&id, response))
}

/// 无 handler 时的 fail-closed 应答（§6 风险 1）：权限请求一律 `cancelled`，其他方法回
/// JSON-RPC `-32601`。任何情况下不得默认 `allow`。
fn fail_closed_inbound_response(method: &str) -> AcpInboundResponse {
    if method == acp_method::SESSION_REQUEST_PERMISSION {
        // 用协议类型构造应答，保证 wire 形状与 A5 冻结契约同源。
        match serde_json::to_value(RequestPermissionResponse {
            outcome: RequestPermissionOutcome::Cancelled,
        }) {
            Ok(value) => AcpInboundResponse::Result(value),
            Err(error) => AcpInboundResponse::Error {
                code: JSONRPC_INTERNAL_ERROR,
                message: format!("构造权限取消应答失败：{error}。"),
                data: None,
            },
        }
    } else {
        AcpInboundResponse::Error {
            code: JSONRPC_METHOD_NOT_FOUND,
            message: format!(
                "acp client 未注入入站请求 handler，方法 `{method}` 不可用（fail-closed）。"
            ),
            data: None,
        }
    }
}

/// 把入站应答编码成 JSON-RPC 响应帧。
fn inbound_response_payload(id: &Value, response: AcpInboundResponse) -> Value {
    match response {
        AcpInboundResponse::Result(result) => {
            json!({ "jsonrpc": "2.0", "id": id, "result": result })
        }
        AcpInboundResponse::Error {
            code,
            message,
            data,
        } => {
            let mut error = serde_json::Map::new();
            error.insert("code".to_string(), json!(code));
            error.insert("message".to_string(), json!(message));
            if let Some(data) = data {
                error.insert("data".to_string(), data);
            }
            json!({ "jsonrpc": "2.0", "id": id, "error": Value::Object(error) })
        }
    }
}

/// 分发一条入站**通知**：不产生应答；未注入 handler 时丢弃并记 stderr 诊断（不 panic）。
fn dispatch_notification(
    notification_handler: &Arc<Mutex<Option<Arc<dyn AcpNotificationHandler>>>>,
    stderr_tail: &Arc<Mutex<Vec<String>>>,
    method: &str,
    params: Value,
) {
    let handler = notification_handler
        .lock()
        .ok()
        .and_then(|slot| slot.clone());
    match handler {
        Some(handler) => handler.handle_notification(method, params),
        None => push_bounded(
            stderr_tail,
            format!("[acp] 未注入通知 handler，丢弃通知 `{method}`。"),
        ),
    }
}

/// 从响应帧解析 id（数字或数字字符串，与 `plugin_host::transport` 同口径）。
fn response_id(value: &Value) -> Option<u64> {
    match value.get("id") {
        Some(Value::Number(number)) => number.as_u64(),
        Some(Value::String(text)) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

/// 把 JSON-RPC error 归类为稳定的 [`AcpTransportError`]（供传输层与契约测试共用）。
pub fn classify_jsonrpc_error(
    code: Option<i64>,
    message: &str,
    data: Option<&Value>,
) -> AcpTransportError {
    let code_label = code.map_or_else(|| "unknown".to_string(), |code| code.to_string());
    // B179：`-32601` 是「方法不存在/不支持」的协议语义（agy 对 session/delete|fork 即如此），
    // 先于认证归类，降级为 `Unsupported`（`acp_method_not_supported`），调用方可跳过该能力。
    if code == Some(JSONRPC_METHOD_NOT_FOUND) {
        return AcpTransportError::Unsupported(format!(
            "agent 不支持该方法（code=-32601）：{message}。"
        ));
    }

    let lowered = message.to_ascii_lowercase();
    let auth_marker = [
        "auth",
        "authenticate",
        "unauthorized",
        "unauthenticated",
        "login",
        "credential",
        "登录",
    ]
    .iter()
    .any(|marker| lowered.contains(marker));
    // i3 复审：归因不得过宽。
    // - `-32000`：ACP 规范即 auth required ⇒ AuthRequired；
    // - `-32603`：**仅当**文案命中认证关键词才 AuthRequired，否则继续往下分类。
    let auth_required = code == Some(JSONRPC_AUTH_REQUIRED)
        || (code == Some(JSONRPC_INTERNAL_ERROR) && auth_marker);
    if auth_required {
        return AcpTransportError::AuthRequired(format!(
            "agent 要求先认证（code={code_label}）：{message}。"
        ));
    }

    let retry_after_ms = extract_retry_after_ms(data);

    // 限流（含 HTTP 429 / JSON-RPC -32029）必须优先于配额判定：
    // 真实 429 文案常含 "Rate limit reached ..."，不可被误归为配额耗尽。
    let is_rate_limited = code == Some(-32029)
        || code == Some(429)
        || [
            "rate limit",
            "rate_limit",
            "too many requests",
            "http 429",
            "status 429",
            "error 429",
            "throttl",
            "限流",
        ]
        .iter()
        .any(|marker| lowered.contains(marker));
    if is_rate_limited {
        return AcpTransportError::RateLimited {
            message: format!("agent 触发限流（code={code_label}）：{message}。"),
            retry_after_ms,
        };
    }

    let is_quota = [
        "quota",
        "insufficient_quota",
        "credit",
        "billing",
        "usage limit",
        "额度",
    ]
    .iter()
    .any(|marker| lowered.contains(marker));
    if is_quota {
        return AcpTransportError::QuotaExceeded {
            message: format!("agent 配额耗尽（code={code_label}）：{message}。"),
            retry_after_ms,
        };
    }

    AcpTransportError::Agent(format!(
        "agent 返回 JSON-RPC error（{code_label}）：{message}。"
    ))
}

fn extract_retry_after_ms(data: Option<&Value>) -> Option<u64> {
    let obj = data?.as_object()?;
    if let Some(ms) = obj
        .get("retryAfterMs")
        .or_else(|| obj.get("retry_after_ms"))
        .and_then(Value::as_u64)
    {
        return Some(ms);
    }
    obj.get("retryAfterSeconds")
        .or_else(|| obj.get("retry_after_seconds"))
        .and_then(Value::as_u64)
        .map(|seconds| seconds.saturating_mul(1000))
}

/// 把响应帧归约为 `result` 或真源错误（`error` 分支按 JSON-RPC 码分源）。
fn extract_result(value: &Value) -> Result<Value, AcpTransportError> {
    if let Some(error) = value.get("error") {
        let code = error.get("code").and_then(Value::as_i64);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .map_or_else(|| error.to_string(), str::to_string);
        return Err(classify_jsonrpc_error(code, &message, error.get("data")));
    }
    value.get("result").cloned().ok_or_else(|| {
        AcpTransportError::Protocol(format!("响应帧既缺 result 也缺 error：{value}"))
    })
}

/// 记录 fail-closed 原因（首个原因优先：后续错误多半是它的级联）。
fn record_fatal(fatal: &Arc<Mutex<Option<AcpTransportError>>>, error: AcpTransportError) {
    if let Ok(mut slot) = fatal.lock() {
        if slot.is_none() {
            *slot = Some(error);
        }
    }
}

/// 有界诊断缓冲：严格保留尾部 [`STDERR_TAIL_LINES`] 行（超限丢最旧）。
fn push_bounded(tail: &Arc<Mutex<Vec<String>>>, line: String) {
    if let Ok(mut tail) = tail.lock() {
        tail.push(line);
        while tail.len() > STDERR_TAIL_LINES {
            tail.remove(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AcpCapabilitiesHint;

    /// 本模块用例都数「进程级线程数」，彼此并行会互相污染基线 ⇒ 用一把进程内锁串行。
    fn thread_count_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 统计本进程内名字以 `prefix` 开头的线程数（Linux：`/proc/self/task/<tid>/comm`）。
    ///
    /// 只读 `/proc`，不引入额外依赖；非 Linux 返回 `None` 让调用方跳过。
    fn count_threads_with_prefix(prefix: &str) -> Option<usize> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let mut count = 0usize;
        for entry in std::fs::read_dir("/proc/self/task").ok()? {
            let Ok(entry) = entry else { continue };
            let comm = entry.path().join("comm");
            let Ok(name) = std::fs::read_to_string(&comm) else {
                continue;
            };
            if name.trim_end().starts_with(prefix) {
                count += 1;
            }
        }
        Some(count)
    }

    /// 轮询等到线程数满足 `done`，最多 5s 后返回实测值。
    ///
    /// 为什么不能断言瞬时值：线程名由**新线程自身**在启动后写入 `comm`，`spawn()` 返回时
    /// 它可能还叫父线程的名字 ⇒ 刚 spawn 完立刻数会少（CI 上实测 3/4）。退出侧同理，
    /// 内核回收 tid 与 `join()` 返回之间有可见性延迟。
    /// 这里等的是**必然发生的正向事件**，不是「赌它还没发生」；超时仍不满足才判红。
    fn wait_for_thread_count(prefix: &str, done: impl Fn(usize) -> bool) -> usize {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let count = count_threads_with_prefix(prefix).unwrap_or(0);
            if done(count) || std::time::Instant::now() >= deadline {
                return count;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn sleeper_spec() -> AcpAgentSpec {
        AcpAgentSpec {
            id: "sleeper".to_string(),
            label: "sleeper".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), "sleep 30".to_string()],
            env: Vec::new(),
            default_cwd: None,
            capabilities_hint: AcpCapabilitiesHint::default(),
            inherit_proxy_env: false,
            mcp_servers: Some(Vec::new()),
            protocol: None,
        }
    }

    /// B177 ADVISORY ②：`close()` 必须 join 入站分发 worker。
    ///
    /// 旧实现把 `JoinHandle` 直接丢弃，于是「子进程已死」不等于「线程已退出」——
    /// 分发线程可能活到 handler 返回之后。判据取**进程级线程数**而不是时间窗口：
    /// 线程名是我们自己起的（`acp-inbound-<n>`），数量变化是确定性事实。
    /// 「达到 N 个」用轮询等（线程名由新线程自身写入，spawn 返回瞬间可能还没写），
    /// 「回落到基线」也轮询等（join 已同步，等的是内核回收 tid 的可见性）。
    #[test]
    fn close_joins_inbound_worker_threads() {
        let _serial = thread_count_lock();
        let Some(baseline) = count_threads_with_prefix("acp-inbound-") else {
            eprintln!("[skip] 非 Linux：本用例依赖 /proc 线程名统计");
            return;
        };
        let cwd = std::env::temp_dir();
        let mut transport = AcpTransport::spawn(&sleeper_spec(), &cwd, &[])
            .expect("spawn 一个 sleep 子进程不应失败");
        let during = wait_for_thread_count("acp-inbound-", |n| {
            n >= baseline + ACP_INBOUND_WORKERS
        });
        assert_eq!(
            during,
            baseline + ACP_INBOUND_WORKERS,
            "spawn 后必须存在 {ACP_INBOUND_WORKERS} 个 acp-inbound worker（实测 {during}，基线 {baseline}）"
        );

        transport.close();

        let after = wait_for_thread_count("acp-inbound-", |n| n <= baseline);
        assert_eq!(
            after, baseline,
            "close() 之后 worker 必须全部退出（实测 {after}，基线 {baseline}）——句柄被丢弃即为违约"
        );
    }

    /// `close()` 幂等：重复调用不得 panic、不得把线程计数越界。
    #[test]
    fn close_is_idempotent_after_join() {
        let _serial = thread_count_lock();
        let cwd = std::env::temp_dir();
        let mut transport = AcpTransport::spawn(&sleeper_spec(), &cwd, &[])
            .expect("spawn 一个 sleep 子进程不应失败");
        transport.close();
        transport.close();
        // Drop 会再调一次 close()：走到这里不 panic 即满足幂等契约。
        drop(transport);
    }
}

/// 有界排空 stderr 诊断流，只保留尾部 [`STDERR_TAIL_LINES`] 行。
fn drain_stderr_bounded(stderr: std::process::ChildStderr, tail: &Arc<Mutex<Vec<String>>>) {
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    loop {
        match read_bounded_line(
            &mut reader,
            MAX_ACP_STDERR_LINE_BYTES,
            OversizePolicy::DrainAndTruncate,
            &mut line,
        ) {
            Ok(BoundedLineStatus::Eof) | Err(_) => break,
            Ok(BoundedLineStatus::Line) => push_bounded(tail, line.clone()),
            Ok(BoundedLineStatus::ExceededLimit) => {
                line.push_str("…[truncated]");
                push_bounded(tail, line.clone());
            }
        }
    }
}

/// S-P2-4：有界单行读取状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundedLineStatus {
    Eof,
    Line,
    ExceededLimit,
}

/// S-P2-4：单行超限处理策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OversizePolicy {
    /// stdout 协议通道：不丢弃同行余量，由调用方立即 fail-closed。
    FailClosed,
    /// stderr 诊断通道：截断并丢弃同行余量直至换行或 EOF。
    DrainAndTruncate,
}

/// 以 `max_bytes` 为硬上限读取一行（含 `\n` 截断与丢弃同行余量），避免无换行超长输入导致 OOM。
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
    oversize_policy: OversizePolicy,
    out: &mut String,
) -> std::io::Result<BoundedLineStatus> {
    out.clear();
    let mut raw = Vec::new();
    let cap = u64::try_from(max_bytes.saturating_add(1)).unwrap_or(u64::MAX);
    let n = std::io::Read::take(&mut *reader, cap).read_until(b'\n', &mut raw)?;
    if n == 0 {
        return Ok(BoundedLineStatus::Eof);
    }
    if raw.len() > max_bytes && !raw.ends_with(b"\n") {
        if oversize_policy == OversizePolicy::DrainAndTruncate {
            // 仅在 stderr 诊断路径丢弃同行余量直至换行或 EOF；stdout 传 FailClosed 立即 fail-closed。
            loop {
                let buf = match reader.fill_buf() {
                    Ok(buf) => buf,
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                if buf.is_empty() {
                    break;
                }
                if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    reader.consume(pos + 1);
                    break;
                }
                let len = buf.len();
                reader.consume(len);
            }
        }
        raw.truncate(max_bytes);
        *out = String::from_utf8_lossy(&raw)
            .trim_end_matches(&['\r', '\n'][..])
            .to_string();
        return Ok(BoundedLineStatus::ExceededLimit);
    }
    *out = String::from_utf8_lossy(&raw)
        .trim_end_matches(&['\r', '\n'][..])
        .to_string();
    Ok(BoundedLineStatus::Line)
}

#[cfg(test)]
mod wave3_bounded_line_tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn read_bounded_line_reads_normal_lines_and_eof() {
        let mut reader = BufReader::new(Cursor::new(b"hello\nworld".as_slice()));
        let mut line = String::new();
        assert_eq!(
            read_bounded_line(
                &mut reader,
                16,
                OversizePolicy::DrainAndTruncate,
                &mut line,
            )
            .unwrap(),
            BoundedLineStatus::Line
        );
        assert_eq!(line, "hello");
        assert_eq!(
            read_bounded_line(
                &mut reader,
                16,
                OversizePolicy::DrainAndTruncate,
                &mut line,
            )
            .unwrap(),
            BoundedLineStatus::Line
        );
        assert_eq!(line, "world");
        assert_eq!(
            read_bounded_line(
                &mut reader,
                16,
                OversizePolicy::DrainAndTruncate,
                &mut line,
            )
            .unwrap(),
            BoundedLineStatus::Eof
        );
    }

    #[test]
    fn read_bounded_line_caps_oversized_line_and_drains_to_next_newline() {
        let mut payload = vec![b'a'; 100];
        payload.push(b'\n');
        payload.extend_from_slice(b"next\n");
        let mut reader = BufReader::new(Cursor::new(payload));
        let mut line = String::new();
        assert_eq!(
            read_bounded_line(
                &mut reader,
                16,
                OversizePolicy::DrainAndTruncate,
                &mut line,
            )
            .unwrap(),
            BoundedLineStatus::ExceededLimit
        );
        assert_eq!(line.len(), 16);
        assert_eq!(
            read_bounded_line(
                &mut reader,
                16,
                OversizePolicy::DrainAndTruncate,
                &mut line,
            )
            .unwrap(),
            BoundedLineStatus::Line
        );
        assert_eq!(line, "next");
    }

    #[test]
    fn read_bounded_line_accepts_exact_limit_with_trailing_newline() {
        let mut payload = vec![b'b'; 16];
        payload.push(b'\n');
        payload.extend_from_slice(b"after\n");
        let mut reader = BufReader::new(Cursor::new(payload));
        let mut line = String::new();
        assert_eq!(
            read_bounded_line(&mut reader, 16, OversizePolicy::FailClosed, &mut line).unwrap(),
            BoundedLineStatus::Line
        );
        assert_eq!(line.len(), 16);
        assert_eq!(
            read_bounded_line(&mut reader, 16, OversizePolicy::FailClosed, &mut line).unwrap(),
            BoundedLineStatus::Line
        );
        assert_eq!(line, "after");
    }
}
