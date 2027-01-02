//! wave-37 C3 子代理真实执行引擎。
//!
//! 契约见 `.dev-team/contracts/wave-37-tool-surface-subagent.md`（C3 节）：
//! - `SubagentTurnEngine` trait / `SubagentRunOutcome` / OnceLock 全局槽；
//! - `HostTurnEngine` 真实现：独立 `AgentRuntimeBuilder` 建栈（独立
//!   `SessionStore::new` / `ProviderRegistryStore::new`，与宿主完全隔离），
//!   把 prompt 包为 `TurnInput` 运行一个 turn，从 `TurnResult` 提取
//!   final 文本与 session_id；
//! - 错误契约：`subagent_busy`（并发 >2）、`prompt_too_large`（>200000 字节）、
//!   `subagent_timeout`（>timeout_ms，检测粒度 ≤1s，超时会话标注为孤儿）。

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::agent::config::{ProviderSelectionResolver, ResolvedProviderSelection};
use crate::agent::runtime::{AgentRuntimeBuilder, TurnInput};

/// W2：把**已解析**的 provider 选择原样喂给本次子代理栈的解析器。
///
/// 子代理不再走 `ProviderRegistryStore` 的默认解析链（那会丢掉宿主的 model/密钥/推理档位），
/// 而是固定返回宿主继承（或显式覆盖）后的快照 —— `resolve_provider_selection` 的
/// `provider_id`/`model_id` 入参因此被忽略（快照即最终选择，`TurnInput` 也不再传覆盖）。
struct FixedSelectionResolver {
    selection: ResolvedProviderSelection,
}

impl FixedSelectionResolver {
    fn new(selection: ResolvedProviderSelection) -> Self {
        Self { selection }
    }
}

impl ProviderSelectionResolver for FixedSelectionResolver {
    fn resolve_provider_selection(
        &self,
        _provider_id: Option<&str>,
        _model_id: Option<&str>,
    ) -> ResolvedProviderSelection {
        self.selection.clone()
    }
}

/// 单个字代理 turn 的执行结果。
#[derive(Debug)]
pub struct SubagentRunOutcome {
    /// 子代理 turn 的最终文本输出。
    pub final_text: String,
    /// 子代理会话 id（与编排层 `SubagentResult.subagent_id` 同一个值）。
    pub session_id: String,
}

/// 子代理 turn 的完整派发请求（会话归属 / id 对齐 / 上下文继承的唯一载体）。
///
/// 新增字段全部可选，既有调用方经 [`SubagentRunRequest::new`] 构造后行为与旧
/// `run_turn_with_selection_and_parent` 逐字一致。
#[expect(clippy::struct_excessive_bools, reason = "subagent dispatch request carries orthogonal boolean mode flags")]
#[derive(Debug)]
pub struct SubagentRunRequest<'a> {
    pub prompt: &'a str,
    pub timeout_ms: u64,
    pub workspace_root: Option<&'a Path>,
    pub provider_selection: Option<&'a ResolvedProviderSelection>,
    pub parent_traceparent: Option<&'a str>,
    /// 编排层预分配的子会话 id；`Some` ⇒ 引擎必须复用，保证工具返回值可检索。
    pub session_id: Option<&'a str>,
    /// 父会话 id：用于继承 workspace 绑定与（可选）fork 历史。
    pub parent_session_id: Option<&'a str>,
    /// 父会话 workspace id；`None` ⇒ 引擎从父会话快照 / workspace root 反查。
    pub workspace_id: Option<&'a str>,
    /// 是否把父会话已完成历史带进子 turn 作为 seed（兼容别名）。
    pub fork_context: bool,
    /// 可选分叉源会话 ID（`"parent"` 解析后的父会话 ID 或既有 `<subagent_id>`）。
    pub fork_from_session_id: Option<&'a str>,
    pub resume_existing: bool,
    /// P1-A：有界优先级队列调度优先级（默认 `Normal`）。
    pub priority: crate::agent::priority_queue::SubagentPriority,
    /// P1-A：队列等待超时覆写；`None` 时采用所属 `SubagentRuntimeScope` 的默认配置。
    pub queue_wait: Option<Duration>,
    /// 子智能体/队友工作区写域白名单（`None` = 继承父工作区全写权限；`Some([])` = 严格只读）。
    pub write_scopes: Option<&'a [String]>,
    /// 可选工具白名单（支持规范名或模型可见名）。
    pub allowed_tools: Option<&'a [String]>,
    /// 禁止工具列表（优先级高于 `allowed_tools`）。
    pub denied_tools: Option<&'a [String]>,
    /// 阶段 ②：单 turn 最大工具 follow-up 步数预算上限（`None` = 沿用全局默认）。
    pub max_tool_followups: Option<usize>,
    /// 阶段 ②：单 turn 最大累计 Token 预算上限（`None` = 不限）。
    pub max_tokens: Option<u64>,
    /// 阶段 ②：父会话级取消令牌（超时或父取消时同步中止子智能体与子进程）。
    pub cancellation: Option<&'a Arc<pony_protocol::budget::CancellationToken>>,
    /// 阶段 ③：是否为写型子智能体创建独立 Git Worktree 隔离目录。
    pub use_worktree: bool,
    /// 跨轮续写：worktree 路径已存在时**复用**而非新建（队友的 `session_id` 跨轮固定，
    /// 每轮新建会撞 `fatal: already exists`）。`false` = 保持既有「每轮新建」语义（子智能体）。
    pub worktree_reuse: bool,
    /// P1-1：可选会话级角色权限预设（合并工具白/黑名单与默认步数/Token预算上限）。
    pub role_preset: Option<pony_tools::governed_executor::SessionRolePreset>,
    /// 共享工作区并发场景下，同期其他队友的合法写域（仅用于后置 git 快照去噪，不放宽本代理工具级写域拦截）。
    pub peer_write_scopes: Option<&'a [String]>,
    /// Wave 2：父会话执行策略（子会话无条件执行 `parent.narrow(&child)`，只可收紧绝不可放宽）。
    pub parent_execution_policy: Option<&'a pony_protocol::execution_policy::ExecutionPolicy>,
    /// 是否由 `spawn_teammate` 驱动的队友回合（为 true 时挂载 `TeammateCollaborationModule`）。
    pub is_teammate: bool,
    /// 可选预设子智能体规格（提供角色提示词与技能白/黑名单边界）。
    pub preset: Option<&'a pony_protocol::subagent_preset::SubagentPresetSpec>,
}

impl<'a> SubagentRunRequest<'a> {
    /// 最小请求：仅 prompt + 预算，其余字段缺省（= 旧 `run_turn` 语义）。
    pub fn new(prompt: &'a str, timeout_ms: u64) -> Self {
        Self {
            prompt,
            timeout_ms,
            workspace_root: None,
            provider_selection: None,
            parent_traceparent: None,
            session_id: None,
            parent_session_id: None,
            workspace_id: None,
            fork_context: false,
            fork_from_session_id: None,
            resume_existing: false,
            priority: crate::agent::priority_queue::SubagentPriority::Normal,
            queue_wait: None,
            write_scopes: None,
            allowed_tools: None,
            denied_tools: None,
            max_tool_followups: None,
            max_tokens: None,
            cancellation: None,
            use_worktree: false,
            worktree_reuse: false,
            role_preset: None,
            peer_write_scopes: None,
            parent_execution_policy: None,
            is_teammate: false,
            preset: None,
        }
    }
}


/// 子智能体默认最大嵌套深度（1 = 仅允许宿主直接派生一层子智能体，禁止子智能体再嵌套派生）。
pub const SUBAGENT_RECURSION_DEPTH_LIMIT: u32 = 1;

/// 子智能体/队友默认禁用的高风险编排工具（防止嵌套派生死锁与越权控制）。
pub const DEFAULT_SUBAGENT_DENIED_TOOLS: &[&str] = &[
    "subagent",
    "workflow",
    "spawn_teammate",
    "interrupt_agent",
    "update_teammate_scope",
    "acp_delegate",
];

thread_local! {
    static ACTIVE_SUBAGENT_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

pub fn current_subagent_depth() -> u32 {
    ACTIVE_SUBAGENT_DEPTH.with(std::cell::Cell::get)
}

#[derive(Debug)]
pub struct SubagentDepthGuard {
    prev: u32,
}

impl Drop for SubagentDepthGuard {
    fn drop(&mut self) {
        ACTIVE_SUBAGENT_DEPTH.with(|depth| depth.set(self.prev));
    }
}

pub fn enter_subagent_depth(depth: u32) -> SubagentDepthGuard {
    let prev = ACTIVE_SUBAGENT_DEPTH.with(|slot| {
        let old = slot.get();
        slot.set(depth);
        old
    });
    SubagentDepthGuard { prev }
}

/// 子代理 turn 执行引擎契约（真实实现，禁止返回伪字符串）。
pub trait SubagentTurnEngine: Send + Sync {
    /// 以给定 prompt 运行一个完整子代理 turn。
    fn run_turn(&self, prompt: &str, timeout_ms: u64) -> Result<SubagentRunOutcome, String>;

    /// 引擎是否在 `run_turn` 内部**自行**获取并发/体积许可（许可唯一真源）。
    ///
    /// 默认 `false`：注入式引擎（测试 Stub、宿主自定义引擎）不自持，由
    /// [`crate::agent::orchestration::subagent`] 入口门兜住 —— wave-37 C3.2 契约要求
    /// 「Stub 引擎注入场景下 busy/oversize 契约同样生效」。
    ///
    /// [`HostTurnEngine`] 返回 `true`：它在 `run_turn` 内调用 [`subagent_gate_enter`]，
    /// 因此入口门必须**跳过**，否则一次调用会扣两个许可（有效并发被压成 1）。
    fn gates_concurrency_internally(&self) -> bool {
        false
    }

    /// 以**显式工作区根**运行一个子代理 turn（Wave-61 C8，additive）。
    ///
    /// 默认实现原样委托 [`SubagentTurnEngine::run_turn`]，因此既有 Stub/宿主引擎零改动，
    /// 也不会因新增方法而破坏 `impl SubagentTurnEngine for X`（默认方法不要求覆写）。
    /// [`HostTurnEngine`] 覆写它：`Some(root)` 用该 root 建栈，`None` 回落既有解析链。
    fn run_turn_in(
        &self,
        prompt: &str,
        timeout_ms: u64,
        workspace_root: Option<&std::path::Path>,
    ) -> Result<SubagentRunOutcome, String> {
        let _ = workspace_root;
        self.run_turn(prompt, timeout_ms)
    }

    /// 以**显式 provider 选择**运行一个子代理 turn（W2，additive 接口桩）。
    ///
    /// 默认实现忽略 `selection` 并原样委托 [`SubagentTurnEngine::run_turn_in`]：
    /// 既有 Stub/宿主引擎零改动、既有 `run_turn`/`run_turn_in` 语义不变；
    /// 覆写（真实 provider 继承/自定义）由 W2 GREEN 补齐。
    fn run_turn_with_selection(
        &self,
        prompt: &str,
        timeout_ms: u64,
        workspace_root: Option<&std::path::Path>,
        selection: Option<&crate::agent::config::ResolvedProviderSelection>,
    ) -> Result<SubagentRunOutcome, String> {
        let _ = selection;
        self.run_turn_in(prompt, timeout_ms, workspace_root)
    }

    /// W3 trace：在显式 provider 选择之外，再继承**宿主 turn 的 traceparent**。
    ///
    /// 默认实现忽略 `parent_traceparent` 并原样委托
    /// [`SubagentTurnEngine::run_turn_with_selection`]（既有 Stub/宿主引擎零改动）；
    /// [`HostTurnEngine`] 覆写它：建栈后把父 traceparent 注入 runtime，使本队友 turn 的
    /// `agent.turn` span 挂在宿主 turn span 之下（同一 trace id，而非另起 root trace）。
    fn run_turn_with_selection_and_parent(
        &self,
        prompt: &str,
        timeout_ms: u64,
        workspace_root: Option<&std::path::Path>,
        selection: Option<&crate::agent::config::ResolvedProviderSelection>,
        parent_traceparent: Option<&str>,
    ) -> Result<SubagentRunOutcome, String> {
        let _ = parent_traceparent;
        self.run_turn_with_selection(prompt, timeout_ms, workspace_root, selection)
    }

    /// 以完整派发请求运行一个子代理 turn（additive）。
    ///
    /// 默认实现忽略新增的会话归属字段，原样委托
    /// [`SubagentTurnEngine::run_turn_with_selection_and_parent`]：既有 Stub / 宿主引擎
    /// 零改动；[`HostTurnEngine`] 覆写它，落实 workspace 继承、id 对齐与 `fork_context`。
    fn run_turn_request(
        &self,
        request: &SubagentRunRequest<'_>,
    ) -> Result<SubagentRunOutcome, String> {
        self.run_turn_with_selection_and_parent(
            request.prompt,
            request.timeout_ms,
            request.workspace_root,
            request.provider_selection,
            request.parent_traceparent,
        )
    }

    /// 请求按子会话 id 取消正在运行的子智能体 turn；命中活跃或级联取消目标时返回 `true`。
    fn cancel_session(&self, _session_id: &str) -> bool { false }
    fn bound_preset_id(&self, _session_id: &str) -> Option<String> { None }
}

static SUBAGENT_ENGINE: OnceLock<Arc<dyn SubagentTurnEngine>> = OnceLock::new();

/// 注册全局子代理引擎；重复注册返回 Err。
pub fn set_subagent_engine(eng: Arc<dyn SubagentTurnEngine>) -> Result<(), String> {
    SUBAGENT_ENGINE.set(eng).map_err(|_| {
        "subagent engine already set".to_string()
    })
}

/// 读取全局子代理引擎槽。
pub fn subagent_engine() -> Option<Arc<dyn SubagentTurnEngine>> {
    SUBAGENT_ENGINE.get().cloned()
}

/// 进程级子代理事件观察者槽（契约 C2）。
///
/// 为什么需要它：`SubagentStreamCollectorSink` 此前只把增量攒在自己肚子里等整轮结束，
/// 没有任何外发出口 —— 于是「点开正在运行的子智能体/队友会话」在主视图里看不到任何
/// 实时增量（只有等整轮落盘后重新拉历史才有内容）。桌面端因此无法像主会话那样实时渲染。
///
/// 语义：
/// - **唯一槽**（后注册者替换先注册者），与 `SUBAGENT_ENGINE` 同属进程级单点；
/// - 观察者缺失时转发路径零开销（只读一次锁后立刻返回）；
/// - 转发在**锁外**执行（先 clone Arc 再释放锁），避免持锁回调引发死锁。
///
/// 观察者句柄类型别名：`TurnEventSink` 本身不带 `Send + Sync` 约束，
/// 但静态槽要求 `Sync`，故在此收窄为 `Arc<dyn TurnEventSink + Send + Sync>`。
pub type SubagentEventObserver = Arc<dyn crate::agent::turn_flow::TurnEventSink + Send + Sync>;

/// 注册子代理事件观察者（按当前 `TeamRegistry` 实例隔离；重复调用替换旧观察者）。
pub fn set_subagent_event_observer(observer: SubagentEventObserver) {
    *crate::agent::orchestration_registry::active_team_registry().subagent_event_observer() =
        Some(observer);
}

/// 清空子代理事件观察者（幂等；测试与宿主退出路径使用）。
pub fn clear_subagent_event_observer() {
    *crate::agent::orchestration_registry::active_team_registry().subagent_event_observer() = None;
}

/// 仅当当前槽内观察者与 `observer` 指向同一对象时才清空（防止旧守卫 drop 误清后注册的观察者）。
pub fn clear_subagent_event_observer_if_same(observer: &SubagentEventObserver) -> bool {
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let mut guard = team_reg.subagent_event_observer();
    if guard
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, observer))
    {
        *guard = None;
        true
    } else {
        false
    }
}

/// 把一条子代理事件原样转发给当前观察者（契约 C2 的唯一出口）。
///
/// 未注册观察者 ⇒ 静默返回（不得 panic、不得伪造事件）；转发在锁外执行。
pub fn forward_subagent_event_to_observer(
    name: &str,
    payload: &crate::agent::runtime::TurnStreamEvent,
) {
    let observer = {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let guard = team_reg.subagent_event_observer();
        guard.clone()
    };
    if let Some(observer) = observer {
        observer.emit(name, payload.clone());
    }
}

// ==========================================
// C3 错误契约常量（NFR 基线对齐）
// ==========================================

/// prompt 字节上限（NFR: subagent_max_prompt_bytes=200000）。
pub const SUBAGENT_MAX_PROMPT_BYTES: usize = 200_000;

/// 默认并发子代理上限（设置项 `subagentMaxConcurrent` 未配置时生效）。
///
/// 评估依据（2026-11-13）：单个 subagent turn 的峰值占用 ≈{完整会话上下文 + 工具输出 +
/// 图片解码}，多并发实测单进程 RSS 可达 7.7GB（4 个子代理会话 + 主会话）。取 4 作为默认：
/// 16GB 机器上 4 路峰值约 6–8GB，仍为主会话与系统留出余量；3 在「主会话 + 2 队友」场景
/// 已无并行余量（B125 反馈「3 太少」）。更大机器可由设置页上调，上限见硬顶。
pub const DEFAULT_SUBAGENT_MAX_CONCURRENT: usize = 4;

/// 并发上限硬顶：设置值再大也不得突破（32GB 级机器的可用上限），防止误填导致 OOM。
pub const SUBAGENT_MAX_CONCURRENT_CEILING: usize = 8;

/// 当前生效的并发上限；**唯一写入口**是 [`set_subagent_max_concurrent`]。
static SUBAGENT_CONCURRENT_LIMIT: AtomicUsize = AtomicUsize::new(DEFAULT_SUBAGENT_MAX_CONCURRENT);

static SUBAGENT_INFLIGHT: AtomicUsize = AtomicUsize::new(0);

/// 当前生效的并发上限（恒在 `1..=SUBAGENT_MAX_CONCURRENT_CEILING` 内）。
pub fn subagent_max_concurrent() -> usize {
    SUBAGENT_CONCURRENT_LIMIT
        .load(Ordering::SeqCst)
        .clamp(1, SUBAGENT_MAX_CONCURRENT_CEILING)
}

/// 把配置值规范化为落盘/生效口径：`None` 保持未配置（引擎回落默认值），
/// `Some` 一律 clamp 到 `1..=SUBAGENT_MAX_CONCURRENT_CEILING`。
///
/// 单一真源：设置层（`app_settings`）落盘前与运行时门都走本函数，杜绝两处各自 clamp。
pub fn normalize_subagent_max_concurrent(configured: Option<usize>) -> Option<usize> {
    configured.map(|value| value.clamp(1, SUBAGENT_MAX_CONCURRENT_CEILING))
}

/// 注入并发上限（`None` ⇒ 回到默认值），返回最终生效值。
///
/// 生效时机：**下一次** `acquire` 起读新上限；已在途的 turn 不受影响（引擎无回合内
/// stop API，下调上限只阻止新许可，不会取消正在跑的 turn）。
pub fn set_subagent_max_concurrent(configured: Option<usize>) -> usize {
    let effective =
        normalize_subagent_max_concurrent(configured).unwrap_or(DEFAULT_SUBAGENT_MAX_CONCURRENT);
    SUBAGENT_CONCURRENT_LIMIT.store(effective, Ordering::SeqCst);
    effective
}

/// scope guard：持有期间占一个并发许可，Drop 时无论成败（含 panic 展开）
/// 必然归还，杜绝许可泄漏。
struct InflightGuard;

impl InflightGuard {
    fn acquire() -> Result<Self, String> {
        loop {
            // 每次重试都重读上限：设置变更对后续 acquire 立即生效，无需重启。
            let limit = subagent_max_concurrent();
            let current = SUBAGENT_INFLIGHT.load(Ordering::SeqCst);
            if current >= limit {
                return Err("subagent_busy".to_string());
            }
            if SUBAGENT_INFLIGHT
                .compare_exchange(current, current + 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Ok(InflightGuard);
            }
        }
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        SUBAGENT_INFLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}


pub use crate::agent::subagent_worker_reaper::active_orphan_subagent_worker_count;
use crate::agent::subagent_worker_reaper::reap_or_track_worker;

#[cfg(test)]
static SUBAGENT_TEST_READERS: (std::sync::Mutex<(bool, usize)>, std::sync::Condvar) =
    (std::sync::Mutex::new((false, 0)), std::sync::Condvar::new());

#[cfg(test)]
struct SubagentTestReader;

#[cfg(test)]
impl Drop for SubagentTestReader {
    fn drop(&mut self) {
        let (lock, cvar) = &SUBAGENT_TEST_READERS;
        let mut state = lock.lock().unwrap_or_else(|p| p.into_inner());
        state.1 = state.1.saturating_sub(1);
        cvar.notify_all();
    }
}

#[cfg(test)]
thread_local! {
    static IN_SUBAGENT_LIMIT_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 并发许可 guard（对外导出：orchestration::subagent 入口在引擎调用前
/// 统一过门，保证 Stub 引擎注入场景下 busy/oversize 契约同样生效）。
pub struct SubagentInflightGuard {
    _inflight: InflightGuard,
    #[cfg(test)]
    _test_read: Option<SubagentTestReader>,
}

impl std::fmt::Debug for SubagentInflightGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubagentInflightGuard").finish_non_exhaustive()
    }
}

/// 子代理入口统一门：prompt 字节 >200000 → `prompt_too_large`；
/// 并发运行数已达生效上限（[`subagent_max_concurrent`]）→ `subagent_busy`。
/// 返回的 guard Drop 时必然归还许可。
pub fn subagent_gate_enter(prompt: &str) -> Result<SubagentInflightGuard, String> {
    if prompt.len() > SUBAGENT_MAX_PROMPT_BYTES {
        return Err("prompt_too_large".to_string());
    }
    #[cfg(test)]
    let _test_read = if IN_SUBAGENT_LIMIT_TEST.with(std::cell::Cell::get) {
        None
    } else {
        let (lock, cvar) = &SUBAGENT_TEST_READERS;
        let mut state = lock.lock().unwrap_or_else(|p| p.into_inner());
        while state.0 {
            state = cvar.wait(state).unwrap_or_else(|p| p.into_inner());
        }
        state.1 += 1;
        Some(SubagentTestReader)
    };
    Ok(SubagentInflightGuard {
        _inflight: InflightGuard::acquire()?,
        #[cfg(test)]
        _test_read,
    })
}



// ==========================================
// P0-1：实例作用域子代理运行时（消除进程级全局单例耦合）
// ==========================================

/// 按 `HostControlPlane` 实例独立持有的子代理并发域与引擎槽。
///
/// 同一进程内可装配多个彼此隔离的 `SubagentRuntimeScope`，各自拥有独立的
/// `SubagentTurnEngine`、并发上限与在途计数，互不串扰。
#[derive(Clone, Default)]
enum ScopedEngineState {
    #[default]
    InheritGlobal,
    Bound(Arc<dyn SubagentTurnEngine>),
    Unwired,
}

pub struct SubagentRuntimeScope {
    engine: std::sync::RwLock<ScopedEngineState>,
    permit_queue: crate::agent::priority_queue::SubagentPermitQueue,
}

impl Default for SubagentRuntimeScope {
    fn default() -> Self {
        Self::new(None)
    }
}

impl std::fmt::Debug for SubagentRuntimeScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubagentRuntimeScope")
            .field("max_concurrent", &self.max_concurrent())
            .field("inflight", &self.inflight())
            .field("queued", &self.queue_len())
            .finish()
    }
}

/// 归属于某个 [`SubagentRuntimeScope`] 的并发许可守卫；Drop 时必然归还许可并唤醒队首等待者。
#[derive(Debug)]
pub struct ScopedSubagentInflightGuard {
    _permit: crate::agent::priority_queue::QueuedSubagentPermit,
}

impl SubagentRuntimeScope {
    pub fn new(configured_max: Option<usize>) -> Self {
        Self {
            engine: std::sync::RwLock::new(ScopedEngineState::InheritGlobal),
            permit_queue: crate::agent::priority_queue::SubagentPermitQueue::new(
                configured_max,
                crate::agent::priority_queue::SubagentQueueConfig::default(),
            ),
        }
    }

    /// 绑定或替换本作用域的子代理引擎。
    pub fn set_engine(&self, eng: Arc<dyn SubagentTurnEngine>) {
        let mut guard = self
            .engine
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = ScopedEngineState::Bound(eng);
    }

    /// 显式将本作用域标记为“未接线”，阻断回落到进程级 `SUBAGENT_ENGINE` 全局槽。
    ///
    /// 主要用于隔离需要验证未接线 fail-closed / 无引擎回落路径的测试与受控场景。
    pub fn set_unwired(&self) {
        let mut guard = self
            .engine
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = ScopedEngineState::Unwired;
    }

    /// 读取本作用域显式绑定的子代理引擎；未绑定或显式未接线时返回 `None`。
    pub fn engine(&self) -> Option<Arc<dyn SubagentTurnEngine>> {
        match self.engine_state() {
            ScopedEngineState::Bound(eng) => Some(eng),
            ScopedEngineState::InheritGlobal | ScopedEngineState::Unwired => None,
        }
    }

    fn engine_state(&self) -> ScopedEngineState {
        self.engine
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn max_concurrent(&self) -> usize {
        self.permit_queue.max_concurrent()
    }

    pub fn set_max_concurrent(&self, configured: Option<usize>) -> usize {
        self.permit_queue.set_max_concurrent(configured)
    }

    pub fn set_queue_config(&self, config: crate::agent::priority_queue::SubagentQueueConfig) {
        self.permit_queue.set_queue_config(config);
    }

    pub fn inflight(&self) -> usize {
        self.permit_queue.inflight()
    }

    pub fn queue_len(&self) -> usize {
        self.permit_queue.queue_len()
    }

    /// P1-1：返回当前作用域有界优先级队列的实时背压指标快照。
    pub fn queue_metrics(&self) -> crate::agent::priority_queue::SubagentQueueMetrics {
        self.permit_queue.metrics()
    }

    /// 实例作用域瞬时准入门：与既有 `prompt_too_large` / `subagent_busy` 契约完全一致。
    pub fn gate_enter(&self, prompt: &str) -> Result<ScopedSubagentInflightGuard, String> {
        self.gate_enter_queued(
            prompt,
            crate::agent::priority_queue::SubagentPriority::Normal,
            Some(Duration::ZERO),
            None,
        )
    }

    /// P1-A：有界优先级队列准入门（支持优先级插队、背压 `subagent_queue_full` 与取消令牌唤醒）。
    pub fn gate_enter_queued(
        &self,
        prompt: &str,
        priority: crate::agent::priority_queue::SubagentPriority,
        wait_timeout: Option<Duration>,
        cancel_token: Option<&crate::agent::cancel_tree::CancelToken>,
    ) -> Result<ScopedSubagentInflightGuard, String> {
        let permit = self
            .permit_queue
            .acquire(prompt, priority, wait_timeout, cancel_token)
            .map_err(|err| err.as_contract_str().to_string())?;
        Ok(ScopedSubagentInflightGuard { _permit: permit })
    }
}

thread_local! {
    static ACTIVE_SUBAGENT_SCOPES: std::cell::RefCell<Vec<Arc<SubagentRuntimeScope>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// P1-A：当前线程活跃控制面子代理作用域的 RAII 栈守卫（支持嵌套回合，Drop 自动弹出）。
#[derive(Debug)]
pub struct ScopedSubagentContextGuard {
    _private: (),
}

impl Drop for ScopedSubagentContextGuard {
    fn drop(&mut self) {
        ACTIVE_SUBAGENT_SCOPES.with(|stack| {
            let _ = stack.borrow_mut().pop();
        });
    }
}

/// 将指定控制面的 [`SubagentRuntimeScope`] 压入当前线程作用域栈。
pub fn enter_active_subagent_scope(
    scope: Arc<SubagentRuntimeScope>,
) -> ScopedSubagentContextGuard {
    ACTIVE_SUBAGENT_SCOPES.with(|stack| {
        stack.borrow_mut().push(scope);
    });
    ScopedSubagentContextGuard { _private: () }
}

/// 读取当前线程栈顶的 [`SubagentRuntimeScope`]（若未处于控制面回合内则返回 `None`）。
pub fn active_subagent_scope() -> Option<Arc<SubagentRuntimeScope>> {
    ACTIVE_SUBAGENT_SCOPES.with(|stack| stack.borrow().last().cloned())
}

/// P1-A：解析当前生效的子代理引擎——优先取当前控制面实例作用域绑定的引擎，
/// 仅在未绑定或不在控制面作用域内时回落进程级 `SUBAGENT_ENGINE` 槽。
pub fn active_subagent_engine() -> Option<Arc<dyn SubagentTurnEngine>> {
    let resolved = ACTIVE_SUBAGENT_SCOPES.with(|stack| {
        for scope in stack.borrow().iter().rev() {
            match scope.engine_state() {
                ScopedEngineState::Bound(engine) => return Some(Some(engine)),
                ScopedEngineState::Unwired => return Some(None),
                ScopedEngineState::InheritGlobal => {},
            }
        }
        None
    });
    match resolved {
        Some(engine_opt) => engine_opt,
        None => subagent_engine(),
    }
}

/// 宿主默认引擎：独立 `AgentRuntimeBuilder` 建栈运行子代理 turn。
#[derive(Debug)]
pub struct HostTurnEngine {
    /// 父会话工作区根（wave-58 契约 F1-5）。
    ///
    /// 子代理必须以**父会话工作区根**构建 runtime（继承项目指令与项目技能），
    /// 不得再固定 `compute_default_workspace_root()`；`None` 时才回落默认根。
    pub workspace_root: Option<PathBuf>,
    /// W3b：宿主共享的会话存储（与宿主 control plane 同一 `Arc`）。
    ///
    /// `Some` ⇒ 子代理建栈时 `.shared_session_store(...)`，于是队友 turn 的会话直接落进宿主
    /// `SessionStore`（`/agents` 的 Enter 才可 `hydrate`）；`None` ⇒ 维持旧行为（独立 store）。
    pub shared_sessions: Option<Arc<std::sync::RwLock<crate::agent::session::SessionStore>>>,
    /// P0-1：可选实例作用域并发域；`Some` 时绕过进程级全局计数，实现多控制面隔离。
    pub scope: Option<Arc<SubagentRuntimeScope>>,
    /// P0-C：可选级联取消树；`Some` 时自动将子会话挂载到父会话并响应级联取消。
    pub cancel_tree: Option<Arc<crate::agent::cancel_tree::CancellationTree>>,
    /// P0-C：可选权威状态追踪器；`Some` 时自动追踪子会话生命周期。
    pub state_tracker: Option<Arc<crate::agent::agent_state_tracker::AgentStateTracker>>,
    /// P0-C：可选实例级冷却注册表；`Some` 时透传给子代理独立建栈的 runtime。
    pub cooldown_registry: Option<Arc<crate::agent::provider::ProviderCooldownRegistry>>,
    /// 进程内活跃子会话取消令牌表：供 `interrupt_agent` 等控制面按 `session_id` 精确取消。
    active_cancellations: Arc<
        std::sync::Mutex<
            std::collections::HashMap<String, Arc<pony_protocol::budget::CancellationToken>>,
        >,
    >,
}

struct ActiveCancellationGuard {
    registry: Arc<
        std::sync::Mutex<
            std::collections::HashMap<String, Arc<pony_protocol::budget::CancellationToken>>,
        >,
    >,
    session_id: String,
}

impl Drop for ActiveCancellationGuard {
    fn drop(&mut self) {
        let mut map = self
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.remove(&self.session_id);
    }
}

impl Default for HostTurnEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl HostTurnEngine {
    /// 把本次 turn 的取消令牌登记进活跃表，返回的 guard 在 drop 时自动摘除。
    ///
    /// 抽成方法而非内联：`run_turn_with_request` 已逼近单函数 200 行门禁，
    /// 登记+guard 构造内联会让它越界；登记逻辑与 `cancel_session` 的读取侧
    /// 同源（同一 `active_cancellations` 表），放在一起便于对照。
    fn register_active_cancellation(
        &self,
        session_id: String,
        turn_cancel: &Arc<pony_protocol::budget::CancellationToken>,
    ) -> ActiveCancellationGuard {
        self.active_cancellations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(session_id.clone(), Arc::clone(turn_cancel));
        ActiveCancellationGuard {
            registry: Arc::clone(&self.active_cancellations),
            session_id,
        }
    }

    /// 无父上下文的引擎：`workspace_root = None`，`run_turn` 回落默认工作区根。
    pub fn new() -> Self {
        Self {
            workspace_root: None,
            shared_sessions: None,
            scope: None,
            cancel_tree: None,
            state_tracker: None,
            cooldown_registry: None,
            active_cancellations: Arc::new(std::sync::Mutex::new(
                std::collections::HashMap::new(),
            )),
        }
    }

    /// 绑定实例级 [`SubagentRuntimeScope`]（P0-1 多控制面隔离入口）。
    #[must_use]
    pub fn with_scope(mut self, scope: Arc<SubagentRuntimeScope>) -> Self {
        self.scope = Some(scope);
        self
    }

    /// P0-C：绑定级联取消树。
    #[must_use]
    pub fn with_cancel_tree(
        mut self,
        cancel_tree: Arc<crate::agent::cancel_tree::CancellationTree>,
    ) -> Self {
        self.cancel_tree = Some(cancel_tree);
        self
    }

    /// P0-C：绑定权威状态追踪器。
    #[must_use]
    pub fn with_state_tracker(
        mut self,
        state_tracker: Arc<crate::agent::agent_state_tracker::AgentStateTracker>,
    ) -> Self {
        self.state_tracker = Some(state_tracker);
        self
    }

    /// P0-C：绑定实例级冷却注册表。
    #[must_use]
    pub fn with_cooldown_registry(
        mut self,
        cooldown_registry: Arc<crate::agent::provider::ProviderCooldownRegistry>,
    ) -> Self {
        self.cooldown_registry = Some(cooldown_registry);
        self
    }

    /// 注入父会话工作区根，返回自身（契约 F1-5）。
    #[must_use]
    pub fn with_workspace_root(mut self, root: Option<PathBuf>) -> Self {
        self.workspace_root = root;
        self
    }

    /// W3b：注入宿主共享的会话存储（`None` = 保持独立 store 旧行为）。
    #[must_use]
    pub fn with_shared_sessions(
        mut self,
        shared_sessions: Option<Arc<std::sync::RwLock<crate::agent::session::SessionStore>>>,
    ) -> Self {
        self.shared_sessions = shared_sessions;
        self
    }

    /// 子代理实际建栈根（Wave-58 F1-5）。
    ///
    /// 父会话工作区根优先（子代理由此继承父会话的项目指令与项目技能）；
    /// 父根缺失或非绝对路径时回落 `compute_default_workspace_root()`；
    /// 两者都不可得才用进程 cwd 兜底，任何情况都不 panic。
    fn resolved_workspace_root(&self) -> PathBuf {
        if let Some(root) = self
            .workspace_root
            .as_ref()
            .filter(|root| root.is_absolute())
        {
            return root.clone();
        }
        crate::agent::workspace::compute_default_workspace_root()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }
}

impl HostTurnEngine {
    /// 从共享会话存储读取父会话的 workspace 绑定与（可选）已完成历史。
    ///
    /// 只读快照：不创建父会话、不落盘、不占写锁。共享 store 缺失或父会话不存在时
    /// 返回 `(None, [])` —— 绝不伪造归属或上下文。
    /// 子会话 workspace 归属解析：显式 id → 父会话快照 → 按 root 反查已注册 workspace。
    ///
    /// 最后一步覆盖「父会话尚未盖章 workspace id，但调用方给了真实 root」的场景；
    /// 三步都失败时返回 `None`（保持可诊断的缺失，不静默落默认 workspace 之外的值）。
    fn resolve_child_workspace_id(
        &self,
        explicit: Option<&str>,
        inherited: Option<String>,
        workspace_root: &Path,
    ) -> Option<String> {
        if let Some(explicit) = explicit.map(str::trim).filter(|value| !value.is_empty()) {
            return Some(explicit.to_string());
        }
        if inherited.is_some() {
            return inherited;
        }
        let shared = self.shared_sessions.as_ref()?;
        let sessions = shared.read().unwrap_or_else(|poisoned| {
            tracing::warn!(target: "control_plane", error = %poisoned, "[pony-agent] sessions rwlock poisoned");
            poisoned.into_inner()
        });
        sessions
            .list_workspaces()
            .into_iter()
            .find(|workspace| workspace_root_matches(&workspace.root_path, workspace_root))
            .map(|workspace| workspace.id)
    }


    fn maybe_renew_subagent_heartbeat(&self, session_id: &str, last_heartbeat: &mut Instant) {
        if last_heartbeat.elapsed() < Duration::from_secs(5) {
            return;
        }
        *last_heartbeat = Instant::now();
        if let Some(tracker) = self.state_tracker.as_ref() {
            let _ = tracker.heartbeat(
                session_id,
                Some("subagent_turn".to_string()),
                now_unix_ms_subagent(),
                None,
            );
        }
    }

    fn finish_subagent_tracking(
        &self,
        session_id: &str,
        outcome: SubagentTrackingOutcome<'_>,
    ) {
        if let Some(tracker) = self.state_tracker.as_ref() {
            let now = now_unix_ms_subagent();
            match outcome {
                SubagentTrackingOutcome::Cancelled => {
                    tracker.mark_interrupted(
                        session_id,
                        Some("parent_cancelled".to_string()),
                        now,
                    );
                }
                SubagentTrackingOutcome::WaitingApproval(reason) => {
                    tracker.mark_waiting_approval(session_id, None, Some(reason.to_string()), now);
                }
                SubagentTrackingOutcome::Failed(reason) => {
                    tracker.mark_failed(session_id, Some(reason.to_string()), now);
                }
                SubagentTrackingOutcome::Completed => {
                    tracker.mark_idle(session_id, now);
                }
            }
        }
        match outcome {
            SubagentTrackingOutcome::WaitingApproval(_) => {
                crate::agent::orchestration::set_subagent_run_status(
                    session_id,
                    crate::agent::orchestration::SubagentRunStatus::WaitingApproval,
                    None,
                );
            }
            SubagentTrackingOutcome::Failed(reason) => {
                crate::agent::orchestration::set_subagent_run_status(
                    session_id,
                    crate::agent::orchestration::SubagentRunStatus::Failed,
                    Some(reason),
                );
            }
            SubagentTrackingOutcome::Cancelled => {
                crate::agent::orchestration::set_subagent_run_status(
                    session_id,
                    crate::agent::orchestration::SubagentRunStatus::Failed,
                    Some("subagent_cancelled"),
                );
            }
            SubagentTrackingOutcome::Completed => {}
        }
        if let Some(tree) = self.cancel_tree.as_ref() {
            tree.remove_session(session_id);
        }
    }

    fn acquire_turn_permit(
        &self,
        request: &SubagentRunRequest<'_>,
        session_id: &str,
        child_token: Option<&crate::agent::cancel_tree::CancelToken>,
    ) -> Result<(Option<ScopedSubagentInflightGuard>, Option<SubagentInflightGuard>), String> {
        if let Some(scope) = self.scope.as_ref() {
            match scope.gate_enter_queued(
                request.prompt,
                request.priority,
                request.queue_wait,
                child_token,
            ) {
                Ok(guard) => Ok((Some(guard), None)),
                Err(err) => {
                    let outcome = if err == "subagent_cancelled" {
                        SubagentTrackingOutcome::Cancelled
                    } else {
                        SubagentTrackingOutcome::Failed(err.as_str())
                    };
                    self.finish_subagent_tracking(session_id, outcome);
                    Err(err)
                }
            }
        } else {
            match subagent_gate_enter(request.prompt) {
                Ok(guard) => Ok((None, Some(guard))),
                Err(err) => {
                    self.finish_subagent_tracking(session_id, SubagentTrackingOutcome::Failed(err.as_str()));
                    Err(err)
                }
            }
        }
    }

    /// 完整派发请求的建栈实现（workspace / id / fork_context 的唯一落点）。
    fn finalize_subagent_ok(&self, ctx: FinalizeSubagentCtx<'_>) -> Result<SubagentRunOutcome, String> {
        if ctx.cancelled {
            self.finish_subagent_tracking(ctx.session_id, SubagentTrackingOutcome::Cancelled);
            return Err("subagent_cancelled".to_string());
        }
        // 写域后置校验的归因可信度分流（决策见 ADR `2026-12-09-write-scope-attribution-tiering`）：
        // - **隔离 worktree**（`use_worktree`）：`post_check_root` 是本子智能体独占的 worktree，
        //   diff 只可能来自它 ⇒ 归因确定，维持**硬失败**（fail-closed）。
        // - **共享工作区**：宿主会话与并发队友的改动会混进同一个 `git status` 差集，无法区分
        //   「谁写的」。此处历史上直接判 `write_scope_violation` 硬失败，把宿主/无关并发改动算到
        //   子智能体头上 ⇒ 误杀（实证：两个 teammate 因宿主的 `package.json` 改动被判越界）。
        //   现降级为**告警**，真正的硬边界由工具级实时拦截（`enforce_allowed_write_scopes`，
        //   路径确定、归因确定）承担。
        let mut scope_warning: Option<String> = None;
        if let (Some(scopes), Some(before_snapshot)) = (ctx.post_check_scopes, ctx.pre_turn_git_snapshot) {
            let isolated = ctx.worktree_lease.is_some();
            let mut merged_peer_scopes: Vec<String> = ctx
                .peer_write_scopes
                .map(<[String]>::to_vec)
                .unwrap_or_default();
            if !isolated {
                for scope in crate::agent::orchestration::peer_write_scopes_for_session(
                    ctx.session_id,
                    ctx.turn_started_at_ms,
                ) {
                    if !merged_peer_scopes.contains(&scope) {
                        merged_peer_scopes.push(scope);
                    }
                }
            }
            let violations = detect_git_write_scope_violations_excluding_peers(
                ctx.post_check_root,
                before_snapshot,
                scopes,
                &merged_peer_scopes,
            );
            if !violations.is_empty() {
                match classify_write_scope_violation(if isolated {
                    WorkspaceIsolation::IsolatedWorktree
                } else {
                    WorkspaceIsolation::SharedWorkspace
                }) {
                    WriteScopeViolationDisposition::HardFailure => {
                        self.finish_subagent_tracking(ctx.session_id, SubagentTrackingOutcome::Failed("write_scope_violation"));
                        return Err(format!("write_scope_violation: subagent modified files outside allowed write_scopes {scopes:?}: {violations:?}"));
                    }
                    WriteScopeViolationDisposition::Warning => {
                        scope_warning = Some(format_shared_workspace_scope_warning(scopes, &violations));
                    }
                }
            }
        }
        let is_failed = ctx.turn_result.phase == "failed";
        let outcome = if ctx.turn_result.phase == crate::agent::runtime::SUSPENDED_TURN_PHASE { SubagentTrackingOutcome::WaitingApproval("subagent_waiting_approval") } else if is_failed { SubagentTrackingOutcome::Failed("subagent_turn_failed") } else { SubagentTrackingOutcome::Completed };
        self.finish_subagent_tracking(ctx.session_id, outcome);
        let mut final_text = if ctx.turn_result.assistant_message.trim().is_empty() { ctx.turn_result.session_summary } else { ctx.turn_result.assistant_message };
        if is_failed {
            let reason = if final_text.trim().is_empty() {
                "subagent_turn_failed".to_string()
            } else {
                final_text
            };
            return Err(reason);
        }
        if let Some(warning) = scope_warning {
            final_text.push_str(&warning);
        }
        if let Some(mut lease) = ctx.worktree_lease {
            let changed = lease.changed_files();
            if !changed.is_empty() {
                lease.keep();
                let _ = std::fmt::Write::write_fmt(&mut final_text, format_args!("\n\n[worktree: {} | changed: {}]", lease.worktree_path().display(), changed.join(", ")));
            }
        }
        Ok(SubagentRunOutcome { final_text, session_id: ctx.session_id.to_string() })
    }

    fn run_turn_with_request(
        &self,
        request: &SubagentRunRequest<'_>,
        workspace_root: PathBuf,
    ) -> Result<SubagentRunOutcome, String> {
        // 0) 禁止嵌套派生：当前线程已在子智能体深度上限内时直接 fail-closed。
        let parent_depth = current_subagent_depth();
        if parent_depth >= SUBAGENT_RECURSION_DEPTH_LIMIT {
            return Err(format!(
                "subagent_recursion_denied: nested subagent depth {} exceeds max depth {}",
                parent_depth + 1,
                SUBAGENT_RECURSION_DEPTH_LIMIT
            ));
        }
        let child_depth = parent_depth + 1;
        // 1) 会话 id 与级联取消令牌先就绪，使排队等待期间也能被父会话取消即刻唤醒。
        let session_id = request
            .session_id
            .map(str::trim)
            .filter(|value| !value.is_empty()).map_or_else(|| format!("subagent-{}", Uuid::new_v4()), str::to_string);
        let (inherited_workspace_id, history, forked_native_transcript) =
            crate::agent::subagent_fork::load_validated_fork_context(
                self.shared_sessions.as_deref(),
                request.parent_session_id,
                request.fork_from_session_id,
                request.fork_context,
                request.workspace_id,
                request.provider_selection,
                seed_completed_history,
            )?;
        if request.resume_existing {
            crate::agent::subagent_fork::validate_resume_target_in_store(
                self.shared_sessions.as_deref(), &session_id, request.workspace_id.or(inherited_workspace_id.as_deref()),
            )?;
        }
        let child_token = self.cancel_tree.as_ref().map(|tree| {
            if let Some(parent_id) = request
                .parent_session_id
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                tree.attach_child_session(parent_id, &session_id)
            } else {
                tree.ensure_session_token(&session_id)
            }
        });
        if child_token.as_ref().is_some_and(crate::agent::cancel_tree::CancelToken::is_cancelled) {
            self.finish_subagent_tracking(&session_id, SubagentTrackingOutcome::Cancelled);
            return Err("subagent_cancelled".to_string());
        }
        // 2) prompt 体积门 + 有界优先级并发门：引擎是许可的唯一真源（Guard Drop 归还许可）。
        let inflight = self.acquire_turn_permit(request, &session_id, child_token.as_ref())?;
        let mut worktree_lease = if request.use_worktree {
            Some(if request.worktree_reuse {
                GitWorktreeLease::acquire_or_create(&workspace_root, &session_id)?
            } else {
                GitWorktreeLease::create(&workspace_root, &session_id)?
            })
        } else {
            None
        };
        if let Some(tracker) = self.state_tracker.as_ref() {
            tracker.mark_working(
                &session_id,
                Some("subagent_turn".to_string()),
                now_unix_ms_subagent(),
                None,
            );
        }
        let thread_session_id = session_id.clone();
        let worker_cooldown = self.cooldown_registry.clone();
        let worker_cancel_token = child_token.clone();
        let worker_scope = self.scope.clone().or_else(active_subagent_scope);
        let prompt_owned = request.prompt.to_string();
        let selection = request.provider_selection.cloned();
        let parent_traceparent = request
            .parent_traceparent
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);

        let workspace_id =
            self.resolve_child_workspace_id(request.workspace_id, inherited_workspace_id, &workspace_root);
        // W3b：共享会话存储句柄在父线程克隆后 move 进 worker（`self` 不跨线程）。
        let shared_sessions = self.shared_sessions.clone();
        let effective_write_scopes = request.write_scopes.map(<[String]>::to_vec);
        let preset_policy = request.role_preset.map(pony_tools::governed_executor::SessionToolPolicy::from_preset);
        let max_tool_followups = request.max_tool_followups.or_else(|| preset_policy.as_ref().and_then(|p| p.max_tool_followups));
        let max_tokens = request.max_tokens.or_else(|| preset_policy.as_ref().and_then(|p| p.max_tokens));
        let parent_turn_cancel = request.cancellation.cloned();
        let turn_cancel = Arc::new(pony_protocol::budget::CancellationToken::new());
        if let Some(tok) = child_token.as_ref() { let tc = Arc::clone(&turn_cancel); tok.on_cancel(move || tc.cancel()); }
        if parent_turn_cancel
            .as_deref()
            .is_some_and(pony_protocol::budget::CancellationToken::is_cancelled)
        {
            turn_cancel.cancel();
            self.finish_subagent_tracking(&session_id, SubagentTrackingOutcome::Cancelled);
            return Err("subagent_cancelled".to_string());
        }
        let worker_turn_cancel = Arc::clone(&turn_cancel);
        let _active_cancel_guard = self.register_active_cancellation(session_id.clone(), &turn_cancel);
        let effective_workspace_root = worktree_lease
            .as_ref()
            .map(|lease| lease.worktree_path().to_path_buf())
            .unwrap_or(workspace_root);
        let turn_started_at_ms = now_unix_ms_subagent();
        let pre_turn_git_snapshot = if effective_write_scopes.is_some() {
            capture_git_dirty_snapshot(&effective_workspace_root)
        } else {
            None
        };
        let post_check_scopes = effective_write_scopes.clone();
        let post_check_root = effective_workspace_root.clone();
        let post_check_peer_scopes = if worktree_lease.is_none() {
            request.peer_write_scopes
        } else {
            None
        };

        // AgentRuntime 的 Send+Sync 不作为对外契约假设：runtime 在工作线程
        // 内部构建并持有，跨线程只传 outcome（TurnResult: Clone + Send 数据）。
        let turn_id = format!("subagent:{session_id}:{}", Uuid::new_v4());
        let control = pony_tools::execution_control::ExecutionControlRegistry::new();
        control.register_turn_with_cancellation(
            &turn_id,
            Some(&session_id),
            None,
            Arc::clone(&turn_cancel),
        );
        let child_execution_policy = derive_child_execution_policy(
            request, effective_write_scopes.as_deref(), max_tool_followups, max_tokens,
        );
        let effective_timeout_ms = match child_execution_policy.budget.remaining_ms_at(turn_started_at_ms) {
            Some(rem_ms) => {
                let bounded = rem_ms.max(1);
                if request.timeout_ms > 0 { request.timeout_ms.min(bounded) } else { bounded }
            }
            None => request.timeout_ms,
        };
        let subagent_recipe = if request.is_teammate {
            crate::agent::recipes::Recipe::for_teammate(request.role_preset, &child_execution_policy)
        } else {
            crate::agent::recipes::Recipe::for_subagent(request.role_preset, &child_execution_policy)
        };
        if let (Some(p), Some(s)) = (request.preset, shared_sessions.as_ref()) {
            if let Ok(st) = s.read() { st.record_subagent_preset_bound(&session_id, &turn_id, &p.id); }
        }
        let inherited_isolation = crate::agent::runtime_isolation::active_isolation_scope();
        let inherited_team = crate::agent::orchestration_registry::active_team_registry();
        let worker_spec = SubagentWorkerSpec {
            workspace_root: effective_workspace_root, effective_write_scopes, recipe: subagent_recipe, turn_cancel: Arc::clone(&worker_turn_cancel), control: control.clone(), turn_id: turn_id.clone(),
            max_tool_followups, max_tokens, cooldown: worker_cooldown, shared_sessions, selection, parent_traceparent, prompt: prompt_owned, session_id: thread_session_id, history, forked_native_transcript, workspace_id,
            execution_policy: child_execution_policy, preset_persona: request.preset.and_then(crate::agent::subagent_preset::format_preset_persona_prompt),
            workspace_mode: crate::agent::session_prefix_freeze::inherited_workspace_mode_for_child(request.parent_session_id, request.is_teammate.then_some(request.session_id).flatten()),
            isolation_scope: inherited_isolation.clone(),
            team_registry: Arc::clone(&inherited_team),
        };
        let (worker, rx) = crate::agent::subagent_fork::spawn_scoped_worker_thread(
            child_depth, worker_scope, worker_cancel_token, worker_turn_cancel,
            inflight, inherited_isolation, inherited_team, move || run_subagent_worker_turn(worker_spec),
        );

        let outcome_res = self.await_subagent_worker_outcome(AwaitWorkerCtx {
            session_id: &session_id,
            turn_id: &turn_id,
            timeout_ms: effective_timeout_ms,
            control: &control,
            turn_cancel: &turn_cancel,
            child_token: child_token.as_ref(),
            parent_turn_cancel: parent_turn_cancel.as_deref(),
            rx: &rx,
            worker,
        })?;
        let was_cancelled = child_token
            .as_ref()
            .is_some_and(crate::agent::cancel_tree::CancelToken::is_cancelled)
            || parent_turn_cancel
                .as_deref()
                .is_some_and(pony_protocol::budget::CancellationToken::is_cancelled)
            || turn_cancel.is_cancelled();
        self.finalize_subagent_ok(FinalizeSubagentCtx {
            session_id: &session_id,
            turn_result: outcome_res,
            cancelled: was_cancelled,
            post_check_scopes: post_check_scopes.as_deref(),
            peer_write_scopes: post_check_peer_scopes,
            turn_started_at_ms,
            pre_turn_git_snapshot: pre_turn_git_snapshot.as_ref(),
            post_check_root: &post_check_root,
            worktree_lease: worktree_lease.take(),
        })
    }

    #[expect(clippy::needless_continue, reason = "显式 continue 标注循环跳过分支以增强控制流可读性")]
    fn await_subagent_worker_outcome(
        &self,
        ctx: AwaitWorkerCtx<'_>,
    ) -> Result<crate::agent::runtime::TurnResult, String> {
        let deadline = (ctx.timeout_ms > 0).then(|| Duration::from_millis(ctx.timeout_ms));
        let (started, mut last_heartbeat) = (Instant::now(), Instant::now());
        let is_cancelled = || {
            ctx.child_token
                .is_some_and(crate::agent::cancel_tree::CancelToken::is_cancelled)
                || ctx
                    .parent_turn_cancel
                    .is_some_and(pony_protocol::budget::CancellationToken::is_cancelled)
                || ctx.turn_cancel.is_cancelled()
        };
        loop {
            self.maybe_renew_subagent_heartbeat(ctx.session_id, &mut last_heartbeat);
            if is_cancelled() {
                let _ = ctx.control.request_stop(
                    ctx.turn_id,
                    pony_tools::stop_escalation::StopReason::Parent,
                );
                ctx.turn_cancel.cancel();
                let _ = ctx.rx.recv_timeout(Duration::from_millis(500));
                reap_or_track_worker(ctx.worker, ctx.session_id, "cancelled");
                self.finish_subagent_tracking(ctx.session_id, SubagentTrackingOutcome::Cancelled);
                return Err("subagent_cancelled".to_string());
            }
            if let Some(deadline) = deadline {
                if started.elapsed() >= deadline {
                    let _ = ctx.control.request_stop(
                        ctx.turn_id,
                        pony_tools::stop_escalation::StopReason::Watchdog,
                    );
                    ctx.turn_cancel.cancel();
                    let _ = ctx.rx.recv_timeout(Duration::from_millis(500));
                    reap_or_track_worker(ctx.worker, ctx.session_id, "timeout");
                    self.finish_subagent_tracking(
                        ctx.session_id,
                        SubagentTrackingOutcome::Failed("subagent_timeout"),
                    );
                    return Err(format!(
                        "subagent_timeout: session_id={} cancelled after {}ms",
                        ctx.session_id, ctx.timeout_ms
                    ));
                }
            }
            let wait = deadline.map_or(Duration::from_millis(100), |d| {
                d.checked_sub(started.elapsed())
                    .unwrap_or(Duration::ZERO)
                    .min(Duration::from_millis(100))
            });
            match ctx.rx.recv_timeout(wait) {
                Ok(Ok(turn_result)) => {
                    let _ = ctx.worker.join();
                    return Ok(turn_result);
                }
                Ok(Err(panic_msg)) => {
                    let _ = ctx.worker.join();
                    let outcome = if is_cancelled() {
                        SubagentTrackingOutcome::Cancelled
                    } else {
                        SubagentTrackingOutcome::Failed(&panic_msg)
                    };
                    self.finish_subagent_tracking(ctx.session_id, outcome);
                    return Err(panic_msg);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.finish_subagent_tracking(
                        ctx.session_id,
                        SubagentTrackingOutcome::Failed("subagent_engine_worker_disconnected"),
                    );
                    return Err("subagent_engine_worker_disconnected".to_string());
                }
            }
        }
    }
}

struct AwaitWorkerCtx<'a> {
    session_id: &'a str,
    turn_id: &'a str,
    timeout_ms: u64,
    control: &'a pony_tools::execution_control::ExecutionControlRegistry,
    turn_cancel: &'a pony_protocol::budget::CancellationToken,
    child_token: Option<&'a crate::agent::cancel_tree::CancelToken>,
    parent_turn_cancel: Option<&'a pony_protocol::budget::CancellationToken>,
    rx: &'a mpsc::Receiver<Result<crate::agent::runtime::TurnResult, String>>,
    worker: std::thread::JoinHandle<()>,
}

struct FinalizeSubagentCtx<'a> {
    session_id: &'a str,
    turn_result: crate::agent::runtime::TurnResult,
    cancelled: bool,
    post_check_scopes: Option<&'a [String]>,
    peer_write_scopes: Option<&'a [String]>,
    turn_started_at_ms: u64,
    pre_turn_git_snapshot: Option<&'a GitDirtySnapshot>,
    post_check_root: &'a Path,
    worktree_lease: Option<GitWorktreeLease>,
}

#[expect(dead_code, reason = "internal worker spec fields are read selectively across spawn paths")]
struct SubagentWorkerSpec {
    workspace_root: PathBuf,
    effective_write_scopes: Option<Vec<String>>,
    recipe: crate::agent::recipes::Recipe,
    turn_cancel: Arc<pony_protocol::budget::CancellationToken>,
    control: pony_tools::execution_control::ExecutionControlRegistry,
    turn_id: String,
    max_tool_followups: Option<usize>,
    max_tokens: Option<u64>,
    cooldown: Option<Arc<crate::agent::provider::ProviderCooldownRegistry>>,
    shared_sessions: Option<Arc<std::sync::RwLock<crate::agent::session::SessionStore>>>,
    selection: Option<ResolvedProviderSelection>,
    parent_traceparent: Option<String>,
    prompt: String,
    session_id: String,
    history: Vec<crate::agent::session::TurnHistoryMessage>,
    forked_native_transcript: Vec<serde_json::Value>,
    workspace_id: Option<String>,
    workspace_mode: Option<String>,
    execution_policy: pony_protocol::execution_policy::ExecutionPolicy,
    preset_persona: Option<String>,
    isolation_scope: Option<Arc<crate::agent::runtime_isolation::RuntimeIsolationScope>>,
    team_registry: Arc<crate::agent::orchestration_registry::TeamRegistry>,
}

#[derive(Default)]
struct SubagentStreamState {
    phase: String,
    saw_terminal: bool,
    assistant_message: String,
    session_summary: String,
    delta_text: String,
}

struct SubagentStreamCollectorSink {
    state: std::sync::Mutex<SubagentStreamState>,
}

impl SubagentStreamCollectorSink {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(SubagentStreamState {
                phase: "failed".to_string(),
                saw_terminal: false,
                ..Default::default()
            }),
        }
    }

    fn into_turn_result(self, user_message: String) -> crate::agent::runtime::TurnResult {
        let mut state = self
            .state
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.saw_terminal {
            state.phase = "failed".to_string();
            if state.assistant_message.trim().is_empty() && state.delta_text.trim().is_empty() {
                state.assistant_message = "subagent_stream_missing_terminal_event".to_string();
            }
        }
        if state.assistant_message.trim().is_empty() && !state.delta_text.trim().is_empty() {
            state.assistant_message = std::mem::take(&mut state.delta_text);
        }
        if state.session_summary.trim().is_empty() {
            state.session_summary.clone_from(&state.assistant_message);
        }
        let mut result = crate::agent::turn_flow::build_failed_turn_result_with_hooks(
            None,
            user_message,
            state.assistant_message,
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        result.phase = state.phase;
        result.session_summary = state.session_summary;
        result
    }
}

impl crate::agent::turn_flow::TurnEventSink for SubagentStreamCollectorSink {
    fn emit(&self, name: &str, payload: crate::agent::runtime::TurnStreamEvent) {
        // 契约 C2：先**原样**镜像给宿主观察者（桌面端据此实时渲染子会话），再做本地收集。
        // 顺序不能反：收集分支会 `unwrap_or_default` / `mem::take` 消费 payload 里的文本，
        // 放在后面转发就只能送出被掏空的事件。转发本身不改任何收集状态。
        crate::agent::subagent_runtime::forward_subagent_event_to_observer(name, &payload);
        let live_session_id = payload
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        let is_suspended = payload.phase.as_deref()
            == Some(crate::agent::runtime::SUSPENDED_TURN_PHASE)
            || name == "turn:suspended";
        let live_last_completed_message = payload.tool_activities.as_ref().and_then(|activities| {
            activities
                .iter()
                .rev()
                .find(|act| {
                    matches!(
                        act.status.as_str(),
                        "completed" | "failed" | "done" | "error" | "ok"
                    )
                })
                .map(|act| {
                    let tool_name = act.name.trim();
                    let desc = act.description.trim();
                    if desc.is_empty() {
                        tool_name.to_string()
                    } else {
                        format!("{tool_name}: {desc}")
                    }
                })
        });
        let live_status_text: Option<Option<String>> = if is_suspended {
            Some(Some("等待确认授权...".to_string()))
        } else {
            match name {
                "turn:completed" | "turn:failed" | "turn:cancelled" => Some(None),
                _ => {
                    let running_tool = payload.tool_activities.as_ref().and_then(|activities| {
                        activities
                            .iter()
                            .rev()
                            .find(|act| act.status == "running")
                            .map(|act| format!("执行工具: {}...", act.name.trim()))
                    });
                    let planned_tool = payload.tool_activities.as_ref().and_then(|activities| {
                        activities
                            .iter()
                            .rev()
                            .find(|act| act.status == "planned")
                            .map(|act| format!("准备调用工具: {}...", act.name.trim()))
                    });
                    if let Some(status) = running_tool {
                        Some(Some(status))
                    } else if let Some(status) = planned_tool {
                        Some(Some(status))
                    } else if name == "turn:delta"
                        && payload
                            .text
                            .as_deref()
                            .is_some_and(|t| !t.trim().is_empty())
                    {
                        Some(Some("正在回复...".to_string()))
                    } else if name == "turn:delta"
                        && payload
                            .reasoning_content
                            .as_deref()
                            .is_some_and(|t| !t.trim().is_empty())
                    {
                        Some(Some("思考中...".to_string()))
                    } else if name == "turn:started" {
                        Some(Some("正在处理...".to_string()))
                    } else {
                        None
                    }
                }
            }
        };
        let mut live_output_preview: Option<Option<String>> = None;
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if is_suspended {
                state.saw_terminal = true;
                state.phase = crate::agent::runtime::SUSPENDED_TURN_PHASE.to_string();
                let text = payload.text.unwrap_or_default();
                state.assistant_message.clone_from(&text);
                state.session_summary = payload.session_summary.unwrap_or(text);
            } else {
                match name {
                    "turn:delta" => {
                        if let Some(text) = payload.text {
                            state.delta_text.push_str(&text);
                        }
                    }
                    "turn:completed" => {
                        state.saw_terminal = true;
                        state.phase = "completed".to_string();
                        let text = payload
                            .text
                            .filter(|t| !t.trim().is_empty())
                            .unwrap_or_else(|| std::mem::take(&mut state.delta_text));
                        if !text.trim().is_empty() {
                            live_output_preview = Some(Some(text.clone()));
                        }
                        state.assistant_message.clone_from(&text);
                        state.session_summary = payload.session_summary.unwrap_or(text);
                    }
                    "turn:failed" => {
                        state.saw_terminal = true;
                        state.phase = "failed".to_string();
                        let err = payload.error.unwrap_or_default();
                        let text = payload.text.unwrap_or_default();
                        let combined = if !err.trim().is_empty() {
                            if !text.trim().is_empty() && text.trim() != "This turn failed." {
                                format!("{text}\n{err}")
                            } else {
                                err
                            }
                        } else if !text.trim().is_empty() && text.trim() != "This turn failed." {
                            text
                        } else {
                            std::mem::take(&mut state.delta_text)
                        };
                        state.assistant_message.clone_from(&combined);
                        state.session_summary = payload.session_summary.unwrap_or(combined);
                    }
                    "turn:cancelled" => {
                        state.saw_terminal = true;
                        state.phase = "cancelled".to_string();
                        let text = payload
                            .text
                            .filter(|t| !t.trim().is_empty())
                            .unwrap_or_else(|| std::mem::take(&mut state.delta_text));
                        state.assistant_message.clone_from(&text);
                        state.session_summary = payload.session_summary.unwrap_or(text);
                    }
                    _ => {}
                }
            }
        }
        if let Some(sid) = live_session_id.as_deref() {
            let last_msg_opt = live_last_completed_message.as_deref().map(Some);
            let status_opt = live_status_text.as_ref().map(|o| o.as_deref());
            let preview_opt = live_output_preview.as_ref().map(|o| o.as_deref());
            if last_msg_opt.is_some() || status_opt.is_some() || preview_opt.is_some() {
                crate::agent::orchestration::update_agent_live_activity(
                    sid,
                    last_msg_opt,
                    status_opt,
                    preview_opt,
                );
            }
        }
    }
}

/// 测试探针：**走真实 `SubagentStreamCollectorSink::emit`** 跑一串事件，返回
/// (是否见到终态, 收集到的增量正文, 收集到的助手正文)。
///
/// 为什么需要它：`subagent_event_observer.rs` 早期直接调 `forward_subagent_event_to_observer`，
/// 那条路径绕过了 `emit` 里的「先转发、后收集」顺序 —— 若有人把转发挪到收集之后
/// （payload.text 已被 `mem::take` 掏空），测试照样绿。这个探针复用生产 sink 与生产 emit，
/// 顺序一旦被改就会立刻被 `payload.text` 断言抓到。
///
/// `#[doc(hidden)]`：仅测试与诊断使用，不是对外 API。
#[doc(hidden)]
pub fn subagent_collector_sink_probe(
    events: &[(&str, crate::agent::runtime::TurnStreamEvent)],
) -> (bool, String, String) {
    use crate::agent::turn_flow::TurnEventSink;
    let sink = SubagentStreamCollectorSink::new();
    for (name, payload) in events {
        sink.emit(name, payload.clone());
    }
    let state = sink
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (
        state.saw_terminal,
        state.delta_text.clone(),
        state.assistant_message.clone(),
    )
}

fn run_subagent_worker_turn(spec: SubagentWorkerSpec) -> Result<crate::agent::runtime::TurnResult, String> {
    match catch_unwind(AssertUnwindSafe(move || {
        let prompt_copy = spec.prompt.clone();
        let control = spec.control;
        let turn_id = spec.turn_id;
        let sink = SubagentStreamCollectorSink::new();
        let mut builder = AgentRuntimeBuilder::new()
            .workspace_root(spec.workspace_root)
            .allowed_write_scopes(spec.effective_write_scopes)
            .turn_cancellation(Some(spec.turn_cancel))
            .max_tool_followups(spec.execution_policy.budget.max_tool_followups)
            .max_tokens(spec.execution_policy.budget.max_tokens)
            .enable_env_sanitization()
            .preset_persona_prompt(spec.preset_persona)
            .recipe_with_policy(spec.recipe, spec.execution_policy.clone())
            .map_err(|err| format!("subagent_recipe_assembly_failed: {err}"))?;
        builder = builder.team_registry(spec.team_registry);
        if let Some(iso) = spec.isolation_scope { builder = builder.isolation_scope(iso); }
        if let Some(cooldown) = spec.cooldown { builder = builder.cooldown_registry(cooldown); }
        if let Some(shared_sessions) = spec.shared_sessions { builder = builder.shared_session_store(shared_sessions); }
        let selection_effort = spec.selection.as_ref().and_then(|s| s.reasoning_effort);
        if let Some(selection) = spec.selection { builder = builder.provider_resolver(Box::new(FixedSelectionResolver::new(selection))); }
        let mut runtime = builder.build();
        let turn_history = if spec.forked_native_transcript.is_empty() {
            spec.history
        } else {
            runtime.seed_forked_session_prefix(&spec.session_id, spec.workspace_id.as_deref(), spec.history, spec.forked_native_transcript);
            Vec::new()
        };
        if let Some(parent_traceparent) = spec.parent_traceparent { runtime.set_parent_traceparent(Some(parent_traceparent)); }
        runtime.start_turn_stream_with_control(
            &sink,
            &control,
            turn_id,
            TurnInput {
                message: spec.prompt,
                display_message: None,
                provider_id: None,
                model_id: None,
                reasoning_effort: selection_effort,
                workspace_mode: spec.workspace_mode,
                session_id: Some(spec.session_id),
                node_id: None,
                history: turn_history,
                images: Vec::new(),
                workspace_id: spec.workspace_id,
                tool_authorization_mode: Some(
                    spec.execution_policy
                        .profile
                        .tool_authorization_mode()
                        .to_string(),
                ),
                // Wave 5：子代理能力面由 `Recipe::for_subagent`（`background_worker` / `readonly_auditor`）
                // 与单调收紧后的 `ExecutionPolicy` 统一决定，不再叠加冗余 `ToolSurfacePolicy`。
                harness_mode: Some(pony_protocol::harness_mode::HarnessMode::Standard),
            },
        );
        Ok(sink.into_turn_result(prompt_copy))
    })) {
        Ok(result) => result,
        Err(_) => Err("subagent_engine_panicked".to_string()),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitPathFingerprint {
    status: String,
    len: Option<u64>,
    modified_ns: Option<u128>,
}

/// 回合前/后 git 工作区快照（含 `HEAD` OID、仓库根前缀与 NUL 分隔的脏/未跟踪路径指纹）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitDirtySnapshot {
    pub head_oid: Option<String>,
    pub files: std::collections::HashMap<String, GitPathFingerprint>,
}

fn run_git_command(root: &Path, args: &[&str], extra: Option<&Path>, tail: Option<&str>, label: &str) -> std::io::Result<std::process::Output> {
    let mut cmd = std::process::Command::new("git");
    cmd.args(args).current_dir(root);
    if let Some(p) = extra { cmd.arg(p); }
    if let Some(t) = tail { cmd.arg(t); }
    #[cfg(windows)]
    pony_tools::process::hide_console_window(&mut cmd);
    let started = Instant::now();
    let result = cmd.output();
    pony_observability::flight_recorder::record_git_spawn(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX), true, label);
    result
}

fn git_head_oid(workspace_root: &Path) -> Option<String> {
    let out = run_git_command(workspace_root, &["rev-parse", "HEAD"], None, None, "git_rev_parse_head").ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn git_repo_prefix(workspace_root: &Path) -> Option<PathBuf> {
    let out = run_git_command(workspace_root, &["rev-parse", "--show-toplevel"], None, None, "git_rev_parse_toplevel").ok()?;
    if !out.status.success() {
        return None;
    }
    let toplevel = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    let canon_top = std::fs::canonicalize(&toplevel).unwrap_or(toplevel);
    let canon_ws = std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    canon_ws.strip_prefix(&canon_top).ok().map(Path::to_path_buf)
}

fn normalize_repo_rel_to_workspace(raw_repo_rel: &str, repo_prefix: Option<&Path>) -> Option<String> {
    let clean = raw_repo_rel.replace('\\', "/");
    if clean.is_empty() {
        return None;
    }
    if let Some(prefix) = repo_prefix {
        if !prefix.as_os_str().is_empty() {
            if let Ok(stripped) = Path::new(&clean).strip_prefix(prefix) {
                return Some(stripped.to_string_lossy().replace('\\', "/"));
            }
            // 修改发生在工作区子目录之外的仓库路径：原样返回，必被写域判定为越界
            return Some(format!("../{clean}"));
        }
    }
    Some(clean)
}

/// 捕获当前 git 工作区脏文件/未跟踪文件与 HEAD 快照（使用 `-z` 规避非 ASCII/空格 C-转义，
/// 同时记录重命名源路径与目标路径）。
pub fn capture_git_dirty_snapshot(workspace_root: &Path) -> Option<GitDirtySnapshot> {
    let output = run_git_command(workspace_root, &["status", "--porcelain=v1", "-z", "-uall"], None, None, "git_status_uall").ok()?;
    if !output.status.success() {
        return None;
    }
    let head_oid = git_head_oid(workspace_root);
    let repo_prefix = git_repo_prefix(workspace_root);
    let mut files = std::collections::HashMap::new();
    let mut iter = output.stdout.split(|b| *b == 0);
    while let Some(entry) = iter.next() {
        if entry.len() < 4 {
            continue;
        }
        let status = String::from_utf8_lossy(&entry[..2]).into_owned();
        let path1 = String::from_utf8_lossy(&entry[3..]).into_owned();
        let mut paths = vec![path1];
        // 在 `-z` 模式下，R/C 条目紧跟第二个 NUL 分隔字段表示源路径（orig_path）
        if status.starts_with('R')
            || status.starts_with('C')
            || status.ends_with('R')
            || status.ends_with('C')
        {
            if let Some(orig) = iter.next() {
                if !orig.is_empty() {
                    paths.push(String::from_utf8_lossy(orig).into_owned());
                }
            }
        }
        for raw_p in paths {
            let Some(rel_path) = normalize_repo_rel_to_workspace(&raw_p, repo_prefix.as_deref()) else {
                continue;
            };
            let meta = std::fs::metadata(workspace_root.join(&rel_path)).ok();
            let len = meta.as_ref().map(std::fs::Metadata::len);
            let modified_ns = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos());
            files.insert(
                rel_path,
                GitPathFingerprint {
                    status: status.clone(),
                    len,
                    modified_ns,
                },
            );
        }
    }
    Some(GitDirtySnapshot { head_oid, files })
}

/// 对比回合前后 git 工作区快照，返回所有**新增、改动、删除、重命名或新提交**且超出 `allowed_scopes` 的路径。
pub fn detect_git_write_scope_violations(
    workspace_root: &Path,
    before: &GitDirtySnapshot,
    allowed_scopes: &[String],
) -> Vec<String> {
    detect_git_write_scope_violations_excluding_peers(workspace_root, before, allowed_scopes, &[])
}

/// 在共享工作区并发下对比回合前后 git 快照，排除同期其他队友合法写域 `peer_scopes` 后返回越界路径。
pub fn detect_git_write_scope_violations_excluding_peers(
    workspace_root: &Path,
    before: &GitDirtySnapshot,
    allowed_scopes: &[String],
    peer_scopes: &[String],
) -> Vec<String> {
    let Some(after) = capture_git_dirty_snapshot(workspace_root) else {
        return Vec::new();
    };
    let is_permitted = |rel_path: &str| {
        rel_path_matches_write_scopes(rel_path, allowed_scopes)
            || rel_path_matches_write_scopes(rel_path, peer_scopes)
    };
    let mut violations = std::collections::BTreeSet::new();

    // 1) 检查 after 中新增或指纹变化的路径
    for (rel_path, after_fp) in &after.files {
        let changed = match before.files.get(rel_path) {
            None => true,
            Some(before_fp) => before_fp != after_fp,
        };
        if changed && !is_permitted(rel_path) {
            violations.insert(rel_path.clone());
        }
    }

    // 2) 对称差集：before 中存在但从 after 消失的路径（如删除域外未跟踪文件或 git checkout 回滚域外脏文件）
    for rel_path in before.files.keys() {
        if !after.files.contains_key(rel_path) && !is_permitted(rel_path) {
            violations.insert(rel_path.clone());
        }
    }

    // 3) HEAD 变化检测：防止子智能体通过 `git add . && git commit` 隐藏越界修改
    if let (Some(before_head), Some(after_head)) = (&before.head_oid, &after.head_oid) {
        if before_head != after_head {
            let repo_prefix = git_repo_prefix(workspace_root);
            if let Ok(diff_out) = run_git_command(workspace_root, &["diff", "--no-renames", "--name-only", "-z", before_head, after_head], None, None, "git_diff_heads")
            {
                if diff_out.status.success() {
                    for raw in diff_out.stdout.split(|b| *b == 0) {
                        if raw.is_empty() {
                            continue;
                        }
                        let raw_s = String::from_utf8_lossy(raw);
                        if let Some(rel) = normalize_repo_rel_to_workspace(&raw_s, repo_prefix.as_deref()) {
                            if !is_permitted(&rel) {
                                violations.insert(rel);
                            }
                        }
                    }
                }
            }
        }
    }

    violations.into_iter().collect()
}

/// 回合后置写域违例的**处置分级**（决策见 ADR `2026-12-09-write-scope-attribution-tiering`）。
///
/// 判据是**归因可信度**，不是违例严重度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteScopeViolationDisposition {
    /// 隔离 worktree：diff 只可能来自本子智能体 ⇒ 归因确定 ⇒ 中止 turn（fail-closed）。
    HardFailure,
    /// 共享工作区：宿主与并发队友的改动混进同一差集 ⇒ 归因不可证 ⇒ 只告警、不中止。
    Warning,
}

/// 后置写域检查的工作区隔离形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceIsolation {
    IsolatedWorktree,
    SharedWorkspace,
}

/// 按归因可信度给后置写域违例分级（纯函数，供 `finalize_subagent_ok` 与测试共用）。
///
/// 抽出为纯函数的原因：`FinalizeSubagentCtx` 是私有结构，处置策略此前只能靠端到端复现
/// 验证；分级一旦被改回「一律硬失败」，必须有单测直接判红。
pub fn classify_write_scope_violation(
    isolation: WorkspaceIsolation,
) -> WriteScopeViolationDisposition {
    match isolation {
        WorkspaceIsolation::IsolatedWorktree => WriteScopeViolationDisposition::HardFailure,
        WorkspaceIsolation::SharedWorkspace => WriteScopeViolationDisposition::Warning,
    }
}

/// 共享工作区降级告警的文本（与硬失败错误文本区分，供人与 Lead 判读）。
pub fn format_shared_workspace_scope_warning(scopes: &[String], violations: &[String]) -> String {
    format!(
        "\n\n[write-scope warning | shared workspace, attribution unverified: {scopes:?} -> {}]",
        violations.join(", ")
    )
}

/// 回合后置写域匹配：**薄转接**，语义真源在 `pony_tools::write_scope_match`。
///
/// 历史上这里与 `pony-tools/src/tools/paths.rs` 各有一份同构实现，两边都只做字面前缀
/// 匹配，导致模型按惯例写的 `.dev-team/x/**` 里的 `**` 被当字面路径段、永远匹配不上，
/// 子智能体连自己写域内的文件都被判越界。现收口为单源（支持结尾 `/**`）。
fn rel_path_matches_write_scopes(rel_path: &str, allowed_scopes: &[String]) -> bool {
    pony_tools::write_scope_match::rel_path_matches_write_scopes(rel_path, allowed_scopes)
}

/// 阶段 ③：子智能体可选 Git Worktree 隔离租约（带 Drop 兜底自动清理，避免超时/取消/异常泄漏）。
#[derive(Debug)]
pub struct GitWorktreeLease {
    repo_root: PathBuf,
    worktree_path: PathBuf,
    keep: bool,
}

impl GitWorktreeLease {
    pub fn create(workspace_root: &Path, lease_id: &str) -> Result<Self, String> {
        let toplevel = run_git_command(workspace_root, &["rev-parse", "--show-toplevel"], None, None, "worktree_rev_parse_toplevel")
        .map_err(|err| format!("worktree_git_failed: failed to run git rev-parse: {err}"))?;
        if !toplevel.status.success() {
            return Err(format!(
                "worktree_not_git_repo: `{}` is not a git repository",
                workspace_root.display()
            ));
        }
        let repo_root = PathBuf::from(String::from_utf8_lossy(&toplevel.stdout).trim());
        let safe_id: String = lease_id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        let wt_parent = repo_root.join(".tmp").join("worktrees");
        std::fs::create_dir_all(&wt_parent)
            .map_err(|err| format!("worktree_create_dir_failed: {err}"))?;
        let worktree_path = wt_parent.join(if safe_id.is_empty() {
            format!("wt-{}", Uuid::new_v4())
        } else {
            safe_id
        });
        let output = run_git_command(&repo_root, &["worktree", "add", "--detach"], Some(&worktree_path), Some("HEAD"), "worktree_add")
        .map_err(|err| format!("worktree_add_failed: {err}"))?;
        if !output.status.success() {
            return Err(format!(
                "worktree_add_failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(Self {
            repo_root,
            worktree_path,
            keep: false,
        })
    }

    /// 取得或复用 worktree 租约（队友跨轮续写用）。
    ///
    /// 与 [`Self::create`] 的差异：`create` 对已存在路径直接失败（`git worktree add` 报
    /// `fatal: '<path>' already exists`）。**队友的 session_id 跨轮固定**，若每轮都 `create`，
    /// 第二轮起必然失败——这正是把 `use_worktree` 接到队友侧前必须先解决的问题。
    ///
    /// 复用条件（全部满足才复用，否则按 `create` 走并如实报错）：
    /// 1. 目标路径已存在且是目录；
    /// 2. `git worktree list` 确认它就是**本仓库**登记的 worktree（防止把无关目录当工作区）。
    ///
    /// 复用的租约**不会**在 Drop 时被清理（`keep = true`）：队友的改动要留给后续轮次与 Lead 审查，
    /// 清理责任在显式的成员移除流程（当前尚无该 API，见审计 P1-5）。
    pub fn acquire_or_create(workspace_root: &Path, lease_id: &str) -> Result<Self, String> {
        let toplevel = run_git_command(workspace_root, &["rev-parse", "--show-toplevel"], None, None, "worktree_acquire_toplevel")
        .map_err(|err| format!("worktree_git_failed: failed to run git rev-parse: {err}"))?;
        if !toplevel.status.success() {
            return Err(format!(
                "worktree_not_git_repo: `{}` is not a git repository",
                workspace_root.display()
            ));
        }
        let repo_root = PathBuf::from(String::from_utf8_lossy(&toplevel.stdout).trim());
        let safe_id: String = lease_id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        if safe_id.is_empty() {
            // 空 id 落到随机路径，本就无法跨轮复用，直接走 create 语义。
            return Self::create(workspace_root, lease_id);
        }
        let worktree_path = repo_root.join(".tmp").join("worktrees").join(&safe_id);
        if worktree_path.is_dir() && Self::is_registered_worktree(&repo_root, &worktree_path) {
            return Ok(Self {
                repo_root,
                worktree_path,
                // 复用即保留：跨轮改动必须留存，不能被本轮 Drop 清掉。
                keep: true,
            });
        }
        Self::create(workspace_root, lease_id)
    }

    /// 确认 `path` 是本仓库 `git worktree list` 里登记的工作区（避免把任意目录当 worktree 复用）。
    fn is_registered_worktree(repo_root: &Path, path: &Path) -> bool {
        let Ok(output) = run_git_command(repo_root, &["worktree", "list", "--porcelain"], None, None, "worktree_list")
        else {
            return false;
        };
        if !output.status.success() {
            return false;
        }
        let listing = String::from_utf8_lossy(&output.stdout);
        listing
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .any(|entry| worktree_paths_match(entry, path))
    }

    pub fn worktree_path(&self) -> &Path {
        &self.worktree_path
    }

    /// 显式保留 worktree（用于正常完成且存在合法改动待 Lead 审查的场景），关闭 Drop 自动清理。
    pub fn keep(&mut self) {
        self.keep = true;
    }

    pub fn changed_files(&self) -> Vec<String> {
        let mut files: Vec<String> = capture_git_dirty_snapshot(&self.worktree_path)
            .map(|snap| snap.files.into_keys().collect())
            .unwrap_or_default();
        files.sort();
        files
    }

    pub fn diff_patch(&self) -> Result<String, String> {
        let output = run_git_command(&self.worktree_path, &["diff", "HEAD"], None, None, "worktree_diff_patch")
        .map_err(|err| format!("worktree_diff_failed: {err}"))?;
        if !output.status.success() {
            return Err(format!(
                "worktree_diff_failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn remove_inner(&self) -> Result<(), String> {
        let output = run_git_command(&self.repo_root, &["worktree", "remove", "--force"], Some(&self.worktree_path), None, "worktree_remove")
        .map_err(|err| format!("worktree_remove_failed: {err}"))?;
        if self.worktree_path.exists() {
            let _ = std::fs::remove_dir_all(&self.worktree_path);
        }
        if !output.status.success() {
            return Err(format!(
                "worktree_remove_failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(())
    }

    pub fn cleanup(mut self) -> Result<(), String> {
        self.keep = true; // 防止 Drop 二次移除
        self.remove_inner()
    }
}

impl Drop for GitWorktreeLease {
    fn drop(&mut self) {
        if !self.keep {
            let _ = self.remove_inner();
        }
    }
}

/// 跨平台 worktree 路径比对（修复 Windows `/` vs `\` 与 macOS 符号链接导致 `is_registered_worktree` 误判）。
fn worktree_paths_match(entry: &str, wanted: &Path) -> bool {
    let entry_trimmed = entry.trim();
    if entry_trimmed.is_empty() {
        return false;
    }
    if let (Ok(canon_entry), Ok(canon_wanted)) = (
        std::fs::canonicalize(Path::new(entry_trimmed)),
        std::fs::canonicalize(wanted),
    ) {
        return canon_entry == canon_wanted;
    }
    let normalize = |raw: &str| -> String {
        let unified = raw.trim().replace('\\', "/");
        let without_verbatim = unified.strip_prefix("//?/").unwrap_or(&unified);
        without_verbatim.trim_end_matches('/').to_string()
    };
    let lhs = normalize(entry_trimmed);
    let rhs = normalize(&wanted.to_string_lossy());
    if lhs.is_empty() || rhs.is_empty() {
        return false;
    }
    if cfg!(windows) {
        lhs.eq_ignore_ascii_case(&rhs)
    } else {
        lhs == rhs
    }
}

#[derive(Clone, Copy)]
enum SubagentTrackingOutcome<'a> {
    Completed,
    Cancelled,
    WaitingApproval(&'a str),
    Failed(&'a str),
}

fn now_unix_ms_subagent() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// `fork_context` 的 seed 边界：只保留最后一个 assistant 消息（含）之前的历史，
/// 截断尚未完成的父 turn（其 user 消息已落库但 assistant 回复未产出），避免把半轮
/// 上下文带进子代理。
fn seed_completed_history(
    history: Vec<crate::agent::session::TurnHistoryMessage>,
) -> Vec<crate::agent::session::TurnHistoryMessage> {
    let Some(last_assistant) = history.iter().rposition(|message| message.role == "assistant")
    else {
        return Vec::new();
    };
    history.into_iter().take(last_assistant + 1).collect()
}

/// workspace root 比较（忽略尾部路径分隔符；不引入 canonicalize 的 IO 与 symlink 语义）。
///
/// B230：Windows 上 `std::fs::canonicalize` 会带 `\\?\` verbatim 前缀，而 workspace 注册
/// 走 `normalize_workspace_root` 已剥前缀 ⇒ 两侧形态不一致会让 root 反查恒 miss（子代理
/// 落默认 workspace）。比较前统一去 verbatim 前缀；平台大小写语义复用 `roots_match`。
fn workspace_root_matches(registered: &str, root: &Path) -> bool {
    let registered = crate::agent::workspace::normalize_win_prefix(
        registered.trim_end_matches(['/', '\\']),
    );
    if registered.is_empty() {
        return false;
    }
    let target = root.display().to_string();
    let target = crate::agent::workspace::normalize_win_prefix(
        target.trim_end_matches(['/', '\\']),
    );
    crate::agent::workspace::roots_match(&registered, &target)
}

impl SubagentTurnEngine for HostTurnEngine {
    /// 本引擎在 `run_turn` 内持门（见 `subagent_gate_enter`），故 orchestration 入口门必须跳过，
    /// 避免一次调用扣两个许可（Wave-61 C.1 双重扣减修正）。
    fn gates_concurrency_internally(&self) -> bool {
        true
    }

    fn run_turn(&self, prompt: &str, timeout_ms: u64) -> Result<SubagentRunOutcome, String> {
        self.run_turn_request(&SubagentRunRequest::new(prompt, timeout_ms))
    }

    /// Wave-61 C8：显式工作区根优先（桌面宿主的真实工作区在 `ToolRouter.workspace_root`，
    /// 不等同于 `compute_default_workspace_root()`）；`None` 时回落既有解析链。
    fn run_turn_in(
        &self,
        prompt: &str,
        timeout_ms: u64,
        workspace_root: Option<&std::path::Path>,
    ) -> Result<SubagentRunOutcome, String> {
        let mut request = SubagentRunRequest::new(prompt, timeout_ms);
        request.workspace_root = workspace_root;
        self.run_turn_request(&request)
    }

    /// W2：显式 provider 选择优先（经完整请求转发，语义与旧实现逐字一致）。
    fn run_turn_with_selection(
        &self,
        prompt: &str,
        timeout_ms: u64,
        workspace_root: Option<&std::path::Path>,
        selection: Option<&ResolvedProviderSelection>,
    ) -> Result<SubagentRunOutcome, String> {
        let mut request = SubagentRunRequest::new(prompt, timeout_ms);
        request.workspace_root = workspace_root;
        request.provider_selection = selection;
        self.run_turn_request(&request)
    }

    /// W3 trace：继承宿主 turn 的 traceparent（经完整请求转发）。
    fn run_turn_with_selection_and_parent(
        &self,
        prompt: &str,
        timeout_ms: u64,
        workspace_root: Option<&std::path::Path>,
        selection: Option<&ResolvedProviderSelection>,
        parent_traceparent: Option<&str>,
    ) -> Result<SubagentRunOutcome, String> {
        let mut request = SubagentRunRequest::new(prompt, timeout_ms);
        request.workspace_root = workspace_root;
        request.provider_selection = selection;
        request.parent_traceparent = parent_traceparent;
        self.run_turn_request(&request)
    }

    /// 完整请求入口：解析建栈根后复用同一实现（workspace 绑定 / id 对齐 / fork_context）。
    fn run_turn_request(
        &self,
        request: &SubagentRunRequest<'_>,
    ) -> Result<SubagentRunOutcome, String> {
        let root = request
            .workspace_root.map_or_else(|| self.resolved_workspace_root(), std::path::Path::to_path_buf);
        self.run_turn_with_request(request, root)
    }

    fn bound_preset_id(&self, session_id: &str) -> Option<String> {
        self.shared_sessions.as_ref().and_then(|s| s.read().ok().and_then(|st| st.bound_subagent_preset_id(session_id)))
    }
    fn cancel_session(&self, session_id: &str) -> bool {
        let trimmed = session_id.trim();
        if trimmed.is_empty() {
            return false;
        }
        let mut hit = false;
        let active_token = {
            let map = self
                .active_cancellations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.get(trimmed).cloned()
        };
        if let Some(token) = active_token {
            token.cancel();
            hit = true;
        }
        if let Some(tree) = self.cancel_tree.as_ref() {
            if tree.cancel_session_tree(trimmed) > 0 {
                hit = true;
            }
        }
        hit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 并发上限是进程级静态：本模块用例串行执行并等待并行 in-flight 许可清空，退出时恢复默认值。
    static LIMIT_TEST_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct LimitTestGuard {
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl Drop for LimitTestGuard {
        fn drop(&mut self) {
            set_subagent_max_concurrent(None);
            IN_SUBAGENT_LIMIT_TEST.with(|flag| flag.set(false));
            let (lock, cvar) = &SUBAGENT_TEST_READERS;
            let mut state = lock.lock().unwrap_or_else(|p| p.into_inner());
            state.0 = false;
            cvar.notify_all();
        }
    }

    fn limit_test_guard() -> LimitTestGuard {
        let guard = LIMIT_TEST_GUARD
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (lock, cvar) = &SUBAGENT_TEST_READERS;
        let mut state = lock.lock().unwrap_or_else(|p| p.into_inner());
        state.0 = true;
        while state.1 > 0 {
            state = cvar.wait(state).unwrap_or_else(|p| p.into_inner());
        }
        IN_SUBAGENT_LIMIT_TEST.with(|flag| flag.set(true));
        LimitTestGuard { _guard: guard }
    }

    #[test]
    fn normalize_subagent_max_concurrent_clamps_to_range() {
        assert_eq!(normalize_subagent_max_concurrent(None), None);
        assert_eq!(normalize_subagent_max_concurrent(Some(0)), Some(1));
        assert_eq!(normalize_subagent_max_concurrent(Some(3)), Some(3));
        assert_eq!(
            normalize_subagent_max_concurrent(Some(usize::MAX)),
            Some(SUBAGENT_MAX_CONCURRENT_CEILING)
        );
    }

    #[test]
    fn set_subagent_max_concurrent_applies_default_and_clamps() {
        let _guard = limit_test_guard();

        assert_eq!(
            set_subagent_max_concurrent(None),
            DEFAULT_SUBAGENT_MAX_CONCURRENT
        );
        assert_eq!(subagent_max_concurrent(), DEFAULT_SUBAGENT_MAX_CONCURRENT);

        assert_eq!(set_subagent_max_concurrent(Some(6)), 6);
        assert_eq!(subagent_max_concurrent(), 6);

        assert_eq!(set_subagent_max_concurrent(Some(0)), 1);
        assert_eq!(subagent_max_concurrent(), 1);

        assert_eq!(
            set_subagent_max_concurrent(Some(usize::MAX)),
            SUBAGENT_MAX_CONCURRENT_CEILING
        );
        assert_eq!(
            subagent_max_concurrent(),
            SUBAGENT_MAX_CONCURRENT_CEILING
        );
    }

    #[test]
    fn subagent_gate_enforces_effective_limit_and_releases_on_drop() {
        let _guard = limit_test_guard();
        set_subagent_max_concurrent(Some(3));

        let permit_a = subagent_gate_enter("a").expect("第 1 个许可可用");
        let permit_b = subagent_gate_enter("b").expect("第 2 个许可可用");
        let permit_c = subagent_gate_enter("c").expect("第 3 个许可可用");

        let busy = match subagent_gate_enter("d") {
            Ok(_) => panic!("第 4 个必须 busy"),
            Err(error) => error,
        };
        assert_eq!(busy, "subagent_busy");

        drop(permit_a);
        let permit_d = subagent_gate_enter("d").expect("释放后必须可重新获取");
        drop((permit_b, permit_c, permit_d));
    }

    #[test]
    fn subagent_gate_rejects_prompt_over_byte_limit_before_taking_permit() {
        let _guard = limit_test_guard();
        set_subagent_max_concurrent(Some(1));

        // 超长 prompt 必须先命中 oversized，而不是先占许可/返回 busy。
        let oversized = "x".repeat(SUBAGENT_MAX_PROMPT_BYTES + 1);
        let error = match subagent_gate_enter(&oversized) {
            Ok(_) => panic!("超长 prompt 必须拒绝"),
            Err(error) => error,
        };
        assert_eq!(error, "prompt_too_large");

        // 许可未被占用的证明：正常调用仍可进入。
        let _permit = subagent_gate_enter("ok").expect("许可未被超长 prompt 占用");
    }

    /// P4：`fork_context` 的 seed 边界——只保留到最后一个 assistant 消息（含）。
    ///
    /// 反例必须被截掉：父 turn 的 user 消息已落库、assistant 回复尚未产出（半轮上下文
    /// 带进子代理会让子代理误以为父轮已完成并复述未发生的事实）。
    #[test]
    fn fork_seed_keeps_history_up_to_last_assistant_message() {
        let message = |role: &str, content: &str| crate::agent::session::TurnHistoryMessage {
            role: role.to_string(),
            content: content.to_string(),
            ..Default::default()
        };

        // ① 正常的已闭合轮次：user/assistant/user/assistant ⇒ 全保留。
        let closed = vec![
            message("user", "q1"),
            message("assistant", "a1"),
            message("user", "q2"),
            message("assistant", "a2"),
        ];
        assert_eq!(seed_completed_history(closed.clone()), closed);

        // ② 末尾是未闭合的 user 消息 ⇒ 截断到最后一个 assistant。
        let half = vec![
            message("user", "q1"),
            message("assistant", "a1"),
            message("user", "q2-unanswered"),
        ];
        let seeded = seed_completed_history(half);
        assert_eq!(seeded.len(), 2, "未闭合的父轮必须被截断");
        assert_eq!(seeded[1].content, "a1");

        // ③ 从未产出 assistant（例如父轮首个调用就失败）⇒ 不带任何上下文（禁止伪造）。
        let empty = seed_completed_history(vec![message("user", "only-user")]);
        assert!(empty.is_empty(), "无已完成回合时 seed 必须为空");
    }

    /// B230：Windows canonicalize 的 `\\?\` verbatim 前缀必须在 root 反查比较前归一，
    /// 否则注册表里的可读路径与调用方传入的 canonical 形态不一致 ⇒ 恒 miss。
    #[test]
    fn workspace_root_match_normalizes_windows_verbatim_prefix() {
        assert!(workspace_root_matches(
            r"\\?\C:\ws\project",
            Path::new(r"C:\ws\project")
        ));
        assert!(workspace_root_matches(
            r"C:\ws\project",
            Path::new(r"\\?\C:\ws\project")
        ));
        // UNC：`\\?\UNC\server\share` 归一为 `\\server\share`。
        assert!(workspace_root_matches(
            r"\\?\UNC\server\share",
            Path::new(r"\\server\share")
        ));
        // 归一后仍必须完全相等（不做前缀/子目录匹配）。
        assert!(!workspace_root_matches(
            r"\\?\C:\ws",
            Path::new(r"C:\ws\sub")
        ));
    }

    /// P1：workspace root 比较忽略尾部路径分隔符，但不做前缀/子目录匹配。
    #[test]
    fn workspace_root_match_is_exact_after_trailing_separator_trim() {
        let root = Path::new("/home/dm/pony-agent");
        assert!(workspace_root_matches("/home/dm/pony-agent", root));
        assert!(workspace_root_matches("/home/dm/pony-agent/", root));
        // 子目录必须**不**命中（否则会给子代理盖错 workspace）。
        assert!(!workspace_root_matches("/home/dm/pony-agent/sub", root));
        // 下划线变体（本次事故的 `pony_agent`）必须不命中。
        assert!(!workspace_root_matches("/home/dm/pony_agent", root));
        assert!(!workspace_root_matches("   ", root));
    }

    /// P1：子会话 workspace 归属解析优先级 显式 > 父会话继承 > 按 root 反查注册表。
    #[test]
    fn child_workspace_id_prefers_explicit_then_inherited_then_root_lookup() {
        // workspace 注册要求 root 真实存在（内部会 canonicalize）⇒ 用进程内唯一临时目录。
        let root_dir = std::env::temp_dir().join(format!("pony-agent-subagent-ws-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root_dir).expect("临时工作区目录必须可创建");
        let root_dir = std::fs::canonicalize(&root_dir).expect("临时工作区目录必须可规范化");
        let root = root_dir.as_path();

        // ① 显式 id 优先（即使父会话已继承到别的值）。
        let bare = HostTurnEngine::new();
        assert_eq!(
            bare.resolve_child_workspace_id(Some("ws-explicit"), Some("ws-parent".into()), root),
            Some("ws-explicit".to_string())
        );
        // 空白显式值不得冒充归属。
        assert_eq!(
            bare.resolve_child_workspace_id(Some("   "), Some("ws-parent".into()), root),
            Some("ws-parent".to_string())
        );

        // ② 无显式值 ⇒ 继承父会话快照。
        assert_eq!(
            bare.resolve_child_workspace_id(None, Some("ws-parent".into()), root),
            Some("ws-parent".to_string())
        );

        // ③ 两级都缺失 ⇒ 按 root 在已注册 workspace 中反查；共享 store 缺失时保持 None。
        assert_eq!(bare.resolve_child_workspace_id(None, None, root), None);

        let mut store = crate::agent::session::SessionStore::memory_only();
        let workspace = store
            .create_workspace("subagent-test", root.to_str().expect("utf-8 root"))
            .expect("workspace 注册必须成功");
        let engine = HostTurnEngine::new().with_shared_sessions(Some(Arc::new(
            std::sync::RwLock::new(store),
        )));
        assert_eq!(
            engine.resolve_child_workspace_id(None, None, root),
            Some(workspace.id),
            "root 反查必须命中已注册 workspace（否则子代理会落默认 workspace）"
        );
        assert_eq!(
            engine.resolve_child_workspace_id(None, None, Path::new("/tmp/not-registered")),
            None,
            "未注册 root 必须返回 None，不得回退默认 workspace"
        );
        let _ = std::fs::remove_dir(&root_dir);
    }

    #[test]
    fn host_turn_engine_cancel_session_cancels_registered_token_and_ignores_unknown() {
        let engine = HostTurnEngine::new();
        assert!(
            !engine.cancel_session("   "),
            "空白 session_id 不得命中取消"
        );
        assert!(
            !engine.cancel_session("subagent-nonexistent"),
            "未注册的 session_id 必须返回 false"
        );

        let token = Arc::new(pony_protocol::budget::CancellationToken::new());
        {
            let mut map = engine
                .active_cancellations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.insert("subagent-live-1".to_string(), Arc::clone(&token));
        }

        assert!(!token.is_cancelled());
        assert!(
            engine.cancel_session("subagent-live-1"),
            "已注册的活跃子会话必须返回 true"
        );
        assert!(
            token.is_cancelled(),
            "cancel_session 必须真正触发 CancellationToken::cancel()"
        );
    }

    #[test]
    fn subagent_role_presets_assemble_via_standard_recipes_and_narrow_monotonically() {
        use pony_protocol::execution_policy::{ExecutionPolicy, PermissionProfile};

        // 1. BackgroundWorker -> Recipe::background_worker
        let mut req = SubagentRunRequest::new("work", 5_000);
        req.role_preset = Some(pony_tools::governed_executor::SessionRolePreset::BackgroundWorker);
        let worker_policy = derive_child_execution_policy(&req, Some(&["src/".to_string()]), None, None);
        let worker_recipe = crate::agent::recipes::Recipe::for_subagent(req.role_preset, &worker_policy);
        assert_eq!(worker_recipe.id, "background_worker");
        assert!(worker_policy.disallowed_tools.iter().any(|p| p.matches("job_start", "job_start", "builtin.job_start")));
        let worker_rt = AgentRuntimeBuilder::new()
            .recipe_with_policy(worker_recipe, worker_policy)
            .expect("assemble background_worker")
            .build();
        let worker_caps = worker_rt.assembled_capabilities().expect("worker capabilities");
        for excluded in ["ask_user", "echo_input", "plan_control", "subagent", "spawn_teammate", "acp_delegate"] {
            assert!(!worker_caps.active_primitives.contains(excluded), "background_worker must exclude {excluded}");
        }
        assert!(worker_caps.active_primitives.contains("workspace_read_file"));
        assert!(worker_caps.active_primitives.contains("workspace_write_file"));

        // 2. ReadOnlyAuditor -> Recipe::readonly_auditor
        req.role_preset = Some(pony_tools::governed_executor::SessionRolePreset::ReadOnlyAuditor);
        let ro_policy = derive_child_execution_policy(&req, None, None, None);
        let ro_recipe = crate::agent::recipes::Recipe::for_subagent(req.role_preset, &ro_policy);
        assert_eq!(ro_recipe.id, "readonly_auditor");
        let ro_rt = AgentRuntimeBuilder::new()
            .recipe_with_policy(ro_recipe, ro_policy)
            .expect("assemble readonly_auditor")
            .build();
        let ro_caps = ro_rt.assembled_capabilities().expect("ro capabilities");
        for excluded in ["workspace_write_file", "workspace_edit_file", "workspace_run_command", "job_start", "ask_user", "subagent"] {
            assert!(!ro_caps.active_primitives.contains(excluded), "readonly_auditor must exclude {excluded}");
        }
        assert!(ro_caps.active_primitives.contains("workspace_read_file"));

        // 3. BackgroundWorker under ReadOnly parent narrows to readonly_auditor
        let ro_parent = ExecutionPolicy::non_interactive(PermissionProfile::ReadOnly);
        let mut escalated = SubagentRunRequest::new("escalate", 5_000);
        escalated.role_preset = Some(pony_tools::governed_executor::SessionRolePreset::BackgroundWorker);
        escalated.parent_execution_policy = Some(&ro_parent);
        let narrowed_policy = derive_child_execution_policy(&escalated, None, None, None);
        assert_eq!(narrowed_policy.profile, PermissionProfile::ReadOnly);
        let narrowed_recipe = crate::agent::recipes::Recipe::for_subagent(escalated.role_preset, &narrowed_policy);
        assert_eq!(narrowed_recipe.id, "readonly_auditor");
    }

    #[test]
    fn teammate_recipes_expose_team_collaboration_tools_without_nesting_escalation() {
        use pony_protocol::execution_policy::{ExecutionPolicy, PermissionProfile};

        for (profile, expected_id) in [
            (PermissionProfile::WorkspaceWrite, "teammate_worker"),
            (PermissionProfile::ReadOnly, "teammate_readonly_auditor"),
        ] {
            let policy = ExecutionPolicy::non_interactive(profile);
            let recipe = crate::agent::recipes::Recipe::for_teammate(None, &policy);
            assert_eq!(recipe.id, expected_id);
            let caps = recipe.assemble_with_policy(&policy).expect("assemble teammate recipe");
            for required in ["list_agents", "send_message", "drain_inbox", "team_task_list", "team_task_get", "team_task_update"] {
                assert!(caps.active_primitives.contains(required), "{expected_id} 必须暴露队友协作工具 {required}");
            }
            for forbidden in ["spawn_teammate", "subagent", "workflow", "interrupt_agent", "acp_delegate"] {
                assert!(!caps.active_primitives.contains(forbidden), "{expected_id} 禁止暴露高风险派生工具 {forbidden}");
            }
        }
    }

    #[test]
    fn finalize_subagent_ok_maps_suspended_phase_to_waiting_approval() {
        let tracker = Arc::new(crate::agent::agent_state_tracker::AgentStateTracker::new(30_000));
        let engine = HostTurnEngine::new().with_state_tracker(Arc::clone(&tracker));
        let root = std::env::temp_dir();

        let make_turn_result = |phase: &str| crate::agent::runtime::TurnResult {
            event_id: None,
            event_type: None,
            event_version: None,
            sequence: None,
            emitted_at_ms: None,
            phase: phase.to_string(),
            provider_requested_name: String::new(),
            provider_name: String::new(),
            provider_protocol: String::new(),
            provider_model: String::new(),
            provider_source: String::new(),
            provider_mode: String::new(),
            fallback_reason: None,
            build_context_observation: None,
            input_tokens: None,
            cache_hit_input_tokens: None,
            reasoning_tokens: None,
            output_tokens: None,
            total_tokens: None,
            first_token_latency_ms: None,
            turn_duration_ms: None,
            user_message: String::new(),
            assistant_message: "ok".to_string(),
            trace_steps: Vec::new(),
            trace_timeline: Vec::new(),
            tool_activities: Vec::new(),
            provider_call_records: Vec::new(),
            hook_trace_records: Vec::new(),
            session_summary: String::new(),
        };

        let host_id = format!("host-sr-{}", uuid::Uuid::new_v4());
        let wait_id = format!("sub-waiting-{}", uuid::Uuid::new_v4());
        let fail_id = format!("sub-failed-{}", uuid::Uuid::new_v4());
        let cancel_id = format!("sub-cancel-{}", uuid::Uuid::new_v4());
        let done_id = format!("sub-done-{}", uuid::Uuid::new_v4());
        crate::agent::orchestration::register_subagent_run(&wait_id, "等待审批", Some(&host_id));
        crate::agent::orchestration::register_subagent_run(&fail_id, "执行失败", Some(&host_id));
        crate::agent::orchestration::register_subagent_run(&cancel_id, "已取消", Some(&host_id));
        crate::agent::orchestration::register_subagent_run(&done_id, "已完成", Some(&host_id));

        let _ = engine
            .finalize_subagent_ok(FinalizeSubagentCtx {
                session_id: &wait_id,
                turn_result: make_turn_result(crate::agent::runtime::SUSPENDED_TURN_PHASE),
                cancelled: false,
                post_check_scopes: None,
                peer_write_scopes: None,
                turn_started_at_ms: 0,
                pre_turn_git_snapshot: None,
                post_check_root: &root,
                worktree_lease: None,
            })
            .expect("suspended subagent turn returns Ok");
        let waiting_snap = tracker
            .snapshot_at(&wait_id, now_unix_ms_subagent())
            .expect("waiting snapshot present");
        assert_eq!(
            waiting_snap.state,
            pony_protocol::agent_state::AgentRuntimeStateKind::WaitingApproval
        );
        assert_eq!(
            waiting_snap.blocking_reason.as_deref(),
            Some("subagent_waiting_approval")
        );
        assert_eq!(
            crate::agent::orchestration::subagent_run_status(&wait_id),
            Some(crate::agent::orchestration::SubagentRunStatus::WaitingApproval)
        );

        let _ = engine
            .finalize_subagent_ok(FinalizeSubagentCtx {
                session_id: &fail_id,
                turn_result: make_turn_result("failed"),
                cancelled: false,
                post_check_scopes: None,
                peer_write_scopes: None,
                turn_started_at_ms: 0,
                pre_turn_git_snapshot: None,
                post_check_root: &root,
                worktree_lease: None,
            })
            .expect_err("failed phase returns Err so orchestration marks teammate Failed instead of Inactive");
        assert_eq!(
            tracker
                .snapshot_at(&fail_id, now_unix_ms_subagent())
                .unwrap()
                .state,
            pony_protocol::agent_state::AgentRuntimeStateKind::Failed
        );
        assert_eq!(
            crate::agent::orchestration::subagent_run_status(&fail_id),
            Some(crate::agent::orchestration::SubagentRunStatus::Failed)
        );

        let cancel_res = engine.finalize_subagent_ok(FinalizeSubagentCtx {
            session_id: &cancel_id,
            turn_result: make_turn_result("completed"),
            cancelled: true,
            post_check_scopes: None,
            peer_write_scopes: None,
            turn_started_at_ms: 0,
            pre_turn_git_snapshot: None,
            post_check_root: &root,
            worktree_lease: None,
        });
        assert!(cancel_res.is_err());
        assert_eq!(
            crate::agent::orchestration::subagent_run_status(&cancel_id),
            Some(crate::agent::orchestration::SubagentRunStatus::Failed)
        );

        let _ = engine
            .finalize_subagent_ok(FinalizeSubagentCtx {
                session_id: &done_id,
                turn_result: make_turn_result("completed"),
                cancelled: false,
                post_check_scopes: None,
                peer_write_scopes: None,
                turn_started_at_ms: 0,
                pre_turn_git_snapshot: None,
                post_check_root: &root,
                worktree_lease: None,
            })
            .expect("completed phase returns Ok outcome");
        assert_eq!(
            tracker
                .snapshot_at(&done_id, now_unix_ms_subagent())
                .unwrap()
                .state,
            pony_protocol::agent_state::AgentRuntimeStateKind::Idle
        );
        assert_eq!(
            crate::agent::orchestration::subagent_run_status(&done_id),
            Some(crate::agent::orchestration::SubagentRunStatus::Running),
            "Completed 由 orchestration 结算层统一写入，不在 tracking 层提前覆写"
        );
    }

    #[test]
    fn maybe_renew_subagent_heartbeat_throttles_and_extends_lease() {
        let tracker = Arc::new(crate::agent::agent_state_tracker::AgentStateTracker::new(30_000));
        let engine = HostTurnEngine::new().with_state_tracker(Arc::clone(&tracker));
        let now = now_unix_ms_subagent();
        tracker.mark_working("sub-hb", Some("init".to_string()), now.saturating_sub(1_000), Some(30_000));
        let initial_exp = tracker.snapshot_at("sub-hb", now).unwrap().lease_expires_at_ms.unwrap();

        let mut recent = Instant::now();
        engine.maybe_renew_subagent_heartbeat("sub-hb", &mut recent);
        assert_eq!(
            tracker.snapshot_at("sub-hb", now).unwrap().lease_expires_at_ms.unwrap(),
            initial_exp,
            "5s 内应节流，不刷新租约"
        );

        let mut stale = Instant::now() - Duration::from_secs(6);
        engine.maybe_renew_subagent_heartbeat("sub-hb", &mut stale);
        let renewed_exp = tracker.snapshot_at("sub-hb", now).unwrap().lease_expires_at_ms.unwrap();
        assert!(
            renewed_exp > initial_exp,
            "超过 5s 后应自动续租心跳 ({renewed_exp} > {initial_exp})"
        );
    }

    #[test]
    fn nested_inherit_global_scope_respects_outer_unwired_and_bound() {
        struct DummyEngine(&'static str);
        impl SubagentTurnEngine for DummyEngine {
            fn run_turn(&self, _prompt: &str, _timeout_ms: u64) -> Result<SubagentRunOutcome, String> {
                Ok(SubagentRunOutcome {
                    final_text: self.0.to_string(),
                    session_id: "dummy".to_string(),
                })
            }
        }

        // 外层 Unwired + 内层 InheritGlobal：内层不得击穿外层 Unwired 屏障回落全局槽
        let outer_unwired = Arc::new(SubagentRuntimeScope::new(None));
        outer_unwired.set_unwired();
        let _g_outer = enter_active_subagent_scope(outer_unwired);
        let inner_inherit = Arc::new(SubagentRuntimeScope::new(None));
        let _g_inner = enter_active_subagent_scope(inner_inherit);
        assert!(active_subagent_engine().is_none());
        drop(_g_inner);
        drop(_g_outer);

        // 外层 Bound + 内层 InheritGlobal：内层应沿栈回溯到外层 Bound 引擎
        let outer_bound = Arc::new(SubagentRuntimeScope::new(None));
        outer_bound.set_engine(Arc::new(DummyEngine("outer-bound")));
        let _g_outer2 = enter_active_subagent_scope(outer_bound);
        let inner_inherit2 = Arc::new(SubagentRuntimeScope::new(None));
        let _g_inner2 = enter_active_subagent_scope(inner_inherit2);
        let resolved = active_subagent_engine().expect("inner InheritGlobal must resolve outer Bound");
        let out = resolved.run_turn("probe", 1000).expect("dummy ok");
        assert_eq!(out.final_text, "outer-bound");
    }

    /// P2-5：队友的 `session_id` 跨轮固定，`GitWorktreeLease::create` 对已存在路径会报
    /// `fatal: already exists` —— 第二轮起队友会全灭。`acquire_or_create` 必须复用同一目录。
    #[test]
    fn worktree_lease_reuses_existing_path_across_turns() {
        let repo = std::env::temp_dir().join(format!(
            "pony-wt-reuse-{}",
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .expect("run git")
        };
        assert!(git(&["init", "-q", "."]).status.success(), "git init");
        assert!(
            git(&["commit", "-q", "--allow-empty", "-m", "init"])
                .status
                .success(),
            "git commit"
        );

        let lease_id = format!("teammate-{}", Uuid::new_v4().simple());

        // 第一轮：新建。
        let first = GitWorktreeLease::acquire_or_create(&repo, &lease_id)
            .expect("first turn must create the worktree");
        let first_path = first.worktree_path().to_path_buf();
        assert!(first_path.is_dir(), "worktree dir must exist");
        // 保留（队友改动要留给后续轮次与 Lead 审查），Drop 不得清理。
        let mut first = first;
        first.keep();
        drop(first);
        assert!(
            first_path.is_dir(),
            "keep() 后 Drop 不得删除 worktree（跨轮要复用）"
        );

        // 第二轮：同 lease_id 必须复用同一路径，而不是报 already exists。
        let second = GitWorktreeLease::acquire_or_create(&repo, &lease_id)
            .expect("second turn must reuse, not fail with `already exists`");
        assert_eq!(
            second.worktree_path(),
            first_path.as_path(),
            "跨轮必须复用同一 worktree 路径"
        );
        // 复用的租约自带 keep，Drop 后目录仍在。
        drop(second);
        assert!(first_path.is_dir(), "复用租约 Drop 后目录必须保留");

        // 对照：旧入口对同一路径必然失败（证明复用逻辑确有必要）。
        assert!(
            GitWorktreeLease::create(&repo, &lease_id).is_err(),
            "create 对已存在路径必须失败——这正是队友每轮新建会全灭的原因"
        );

        // 收尾：显式移除，避免污染临时目录。
        let _ = std::process::Command::new("git")
            .args(["worktree", "remove", "--force"])
            .arg(&first_path)
            .current_dir(&repo)
            .output();
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// 非 git 仓库必须 fail-closed（不得静默降级为共享工作区）。
    #[test]
    fn worktree_lease_rejects_non_git_workspace() {
        let dir = std::env::temp_dir().join(format!(
            "pony-wt-nogit-{}",
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let err = GitWorktreeLease::acquire_or_create(&dir, "some-id")
            .expect_err("non-git workspace must be rejected");
        assert!(
            err.contains("worktree_not_git_repo"),
            "必须如实报 not_git_repo，实际：{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worktree_paths_match_normalizes_separators_and_trailing_slashes() {
        assert!(worktree_paths_match(
            "C:/repo/.tmp/worktrees/teammate-a/",
            Path::new("C:\\repo\\.tmp\\worktrees\\teammate-a")
        ));
        assert!(!worktree_paths_match(
            "/repo/.tmp/worktrees/teammate-a",
            Path::new("/repo/.tmp/worktrees/teammate-b")
        ));
    }

    #[test]
    fn worktree_lease_rejects_unregistered_leftover_directory() {
        let repo = std::env::temp_dir().join(format!(
            "pony-wt-leftover-{}",
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .expect("run git")
        };
        assert!(git(&["init", "-q", "."]).status.success(), "git init");
        assert!(
            git(&["commit", "-q", "--allow-empty", "-m", "init"])
                .status
                .success(),
            "git commit"
        );

        let lease_id = format!("orphan-{}", Uuid::new_v4().simple());
        let leftover = repo.join(".tmp").join("worktrees").join(&lease_id);
        std::fs::create_dir_all(&leftover).expect("seed non-worktree leftover dir");
        std::fs::write(leftover.join("junk.txt"), "not a worktree").unwrap();

        let err = GitWorktreeLease::acquire_or_create(&repo, &lease_id)
            .expect_err("普通残留目录未经 git worktree list 登记，严禁当作 worktree 复用");
        assert!(
            err.contains("worktree_add_failed") && err.contains("already exists"),
            "回落 create 必须如实报 add 失败，实际：{err}"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }
}


thread_local! {
    static ACTIVE_PARENT_EXECUTION_POLICY: std::cell::RefCell<Option<pony_protocol::execution_policy::ExecutionPolicy>> =
        const { std::cell::RefCell::new(None) };
}

/// RAII 作用域守卫：在编排工具调用期间传递父会话 `ExecutionPolicy`，退出时恢复原值。
#[derive(Debug)]
pub struct ParentExecutionPolicyGuard {
    previous: Option<pony_protocol::execution_policy::ExecutionPolicy>,
}

impl Drop for ParentExecutionPolicyGuard {
    fn drop(&mut self) {
        let prev = self.previous.take();
        ACTIVE_PARENT_EXECUTION_POLICY.with(|cell| {
            *cell.borrow_mut() = prev;
        });
    }
}

/// 在当前线程作用域内绑定父会话 `ExecutionPolicy`。
#[must_use]
pub fn enter_parent_execution_policy(
    policy: Option<pony_protocol::execution_policy::ExecutionPolicy>,
) -> ParentExecutionPolicyGuard {
    let previous = ACTIVE_PARENT_EXECUTION_POLICY.with(|cell| {
        std::mem::replace(&mut *cell.borrow_mut(), policy)
    });
    ParentExecutionPolicyGuard { previous }
}

/// 读取当前线程作用域内的父会话 `ExecutionPolicy`。
#[must_use]
pub fn current_parent_execution_policy() -> Option<pony_protocol::execution_policy::ExecutionPolicy> {
    ACTIVE_PARENT_EXECUTION_POLICY.with(|cell| cell.borrow().clone())
}

/// Wave 2：派生子智能体/队友执行策略，并无条件对父策略执行单调收紧 `parent.narrow(&child)`。
#[must_use]
pub fn derive_child_execution_policy(
    request: &SubagentRunRequest<'_>,
    effective_write_scopes: Option<&[String]>,
    max_tool_followups: Option<usize>,
    max_tokens: Option<u64>,
) -> pony_protocol::execution_policy::ExecutionPolicy {
    use pony_protocol::execution_policy::{
        ExecutionBudget, ExecutionPolicy, HostInteraction, PermissionProfile, ToolSpecPattern,
    };

    let is_readonly_child = matches!(
        request.role_preset,
        Some(pony_tools::governed_executor::SessionRolePreset::ReadOnlyAuditor)
    ) || effective_write_scopes.is_some_and(<[String]>::is_empty);

    let profile = if is_readonly_child {
        PermissionProfile::ReadOnly
    } else {
        PermissionProfile::WorkspaceWrite
    };

    let mut disallowed_tools: Vec<ToolSpecPattern> = request
        .denied_tools
        .map(|items| items.iter().map(ToolSpecPattern::tool_name).collect())
        .unwrap_or_default();
    // 写作用域受限时禁止通过后台作业（`job_start`）绕过写入范围约束。
    if effective_write_scopes.is_some()
        && !disallowed_tools
            .iter()
            .any(|p| p.matches("job_start", "job_start", "builtin.job_start"))
    {
        disallowed_tools.push(ToolSpecPattern::tool_name("job_start"));
    }

    let allowed_tools = request
        .allowed_tools
        .map(|items| items.iter().map(ToolSpecPattern::tool_name).collect());

    let now_ms = now_unix_ms_subagent();
    let (child_timeout_secs, child_deadline_unix_ms) = if request.timeout_ms > 0 {
        (
            Some(request.timeout_ms.div_ceil(1_000)),
            Some(now_ms.saturating_add(request.timeout_ms)),
        )
    } else {
        (None, None)
    };
    let child = ExecutionPolicy {
        interaction: HostInteraction::NonInteractive,
        profile,
        allowed_tools,
        disallowed_tools,
        allowed_skills: request.preset.and_then(|p| p.allowed_skills.clone()),
        disallowed_skills: request.preset.map(|p| p.disallowed_skills.clone()).unwrap_or_default(),
        allow_global_skill_symlink_escape: false,
        budget: ExecutionBudget {
            timeout_secs: child_timeout_secs,
            deadline_unix_ms: child_deadline_unix_ms,
            max_tool_hops: None,
            max_tool_followups,
            max_tokens,
        },
    };

    let parent_owned;
    let parent_ref = if let Some(p) = request.parent_execution_policy {
        Some(p)
    } else {
        parent_owned = current_parent_execution_policy();
        parent_owned.as_ref()
    };

    let mut narrowed = match parent_ref {
        Some(parent) => parent.narrow(&child),
        None => child,
    };
    narrowed.budget = narrowed
        .budget
        .with_anchored_deadline(now_ms)
        .clamp_timeout_to_deadline(now_ms);
    narrowed
}
