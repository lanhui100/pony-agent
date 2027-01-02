//! TUI 核心状态模型（`TuiState`）与渲染缓存/会话状态方法（Wave C：从 `tui.rs` 外移并合并 `impl TuiState`）。

use std::path::PathBuf;
use std::sync::Arc;

use ratatui::text::Line;

use crate::tui::{
    AVAILABLE_COMMANDS, AcpDelegateRow, AddProviderForm, AddProviderPayload, AddingProviderStep,
    AgentRosterState, AskUserQuestion, AskUserState, ComposerVerticalDirection,
    ContextSurfaceLedger, JobDetailState, JobsViewState, KeyCode, LineBreakKind, LineCopyMeta, ManualCompactionOutcome,
    MessageRenderCtx, ModelItem, ModelPanelFilter, ModelWindowEditState,
    trailing_blank_lines,
    MouseSelectionState, PermissionChoice, PermissionMode, PermissionRequest, PermissionState,
    PlanModeState, ProviderItem, ProviderProtocol, ProviderReasoningEffort, ProviderRegistryStore,
    REASONING_EFFORT_OPTIONS, Rect,
    STOPPING_KEY_HINT, SessionHistorySnapshot, SessionItem, SessionTitleOutcome, SessionUsageLedger,
    SettledTurnOutcome,
    StatusDwell, SubSessionContext, SubagentViewRow, SuspendedTurnContext, TaskBoardState,
    TaskCenterState, TaskGlance, TextCoord, ToolActivity, TuiGoal, TuiPreferences,
    TuiPreferencesStore, TuiTask, TurnMetricsSnapshot, UpstreamIdle,
    compose_approval_resume_message, composer_input_height, message_lines_and_meta_with_ctx,
    new_session_id, normalize_paste,
    now_epoch_ms, resolve_active_provider_id, rewind, settled_turn_summary, str_width,
    task_center, turn_usage_totals_from_snapshot,
    vertical_cursor_target,
};

/// 流式/在飞轮次期间拦截会话切换的统一提示文案（供 `session_ops` 写入与终态精准清理共用）。
pub(crate) const SUB_SESSION_SWITCH_BLOCKED_NOTICE: &str =
    "本轮进行中：先停止或等待结束后再切换会话";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageRole {
    User,
    Assistant,
    ToolCall,
    ToolResult,
    System,
    /// 模型思考（reasoning）增量块：与正文分列，视觉从属于正文。
    Thinking,
}

#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub role: MessageRole,
    pub content: String,
    pub timestamp_ms: u64,
}

#[derive(Debug)]
#[expect(clippy::large_enum_variant, reason = "UI 事件枚举保持直传")]
pub enum UiEvent {
    InputKey(crossterm::event::KeyEvent),
    /// C21：**合成自动提交**（派发闸门唯一构造点）。
    ///
    /// 不用裸 `InputKey(Enter)`：本变体在事件循环里会重新校验「界面此刻是否仍是空闲态」，
    /// 只有空闲才回灌真正的 Enter；否则放弃本次回灌并保留输入框正文（用户可见、可再按 Enter），
    /// 杜绝合成 Enter 被中途弹出的模态吃掉（甚至误触发审批同意）。
    QueuedAutoSubmit { session_id: String },
    InputMouse(crossterm::event::MouseEvent),
    /// 终端尺寸变化（SSH 初次上报晚到 / 用户拉伸窗口）：必须立即整屏重绘，否则保留旧尺寸画面。
    Resized,
    /// 契约 F-C：bracketed paste 文本（由输入线程从 `Event::Paste` 转来）。
    /// 只允许插入输入缓冲，**绝不**直接提交（粘贴后仍由用户按 Enter 决定）。
    InputPaste(String),
    /// 契约 F-E：输入泵退出（poll/read 出错）。stderr 已被 dup2 到日志文件，终端上看不到，
    /// 故必须经事件通道把原因送到界面上，不能只 eprintln。
    InputPumpFailed { error: String },
    ScrollWheel(bool), // true = ScrollUp, false = ScrollDown
    StreamDelta(String),
    /// 思考（reasoning）增量：`turn:delta` 的 `reasoningContent` 通道，进入消息列表的
    /// `MessageRole::Thinking` 块（与正文分列渲染）。
    StreamReasoning(String),
    StreamToolCall(String),
    StreamToolResult(String),
    /// 后台子智能体/队友在步边界完成结算：向主会话时间线写入一条面向用户的系统条目。
    SubagentSettled(String),
    /// 后台子智能体/队友/作业结算入队推送信号（立即唤醒 TUI 事件循环消费，替代 120ms 轮询等待）。
    SettlementReady { session_id: String },
    /// B116：工具往返把新内容追加进**下一跳请求表面**（估算 token 数）。
    ///
    /// 唯一生产点：`TuiTurnSink` 在工具结果事件上按 `agent::session` 的估算纯函数算出；
    /// 消费点只把它记入 `TuiState::context_surface`，驱动「下一跳上下文%」前进。
    StreamSurfaceAppend(u64),
    StreamCompleted,
    StreamFailed(String),
    /// 2026-11-14：上游重试进度（provider 重试循环**即将重试**时投递）。
    ///
    /// 唯一真值来源：`agent::retry::notify_provider_retry`（经
    /// `install_retry_observer` 装到轮次线程上）——分子 = 已失败次数、分母 = 本跳允许的
    /// 尝试总数。历史实现曾在 `StreamFailed` 里伪造「重试中（1/5）」（假进度、且那已是终态），
    /// 本变体替代该伪造路径：只有**真实发生**的重试才有事件。
    ProviderRetry { attempt: u32, max_attempts: u32 },
    /// 会话作用域流式事件信封：携带明确 `session_id`，用于主会话与后台子智能体/队友并发流式路由。
    SessionStream {
        session_id: String,
        event: Box<UiEvent>,
    },
    /// B198：followup 阶段切换（流式失败 → 即将转同步兜底 / 同步请求已发出 / 落本地兜底）。
    ///
    /// 唯一真值来源：`agent::retry::notify_provider_phase`（经
    /// `install_phase_observer` 装到轮次线程上）。与 `ProviderRetry` **正交**：后者只覆盖
    /// 「已失败且即将重试」的瞬间，覆盖不到**首次**同步尝试（那时还没有重试计数），
    /// 而一次 followup 交互的真实静默窗口约 190s（断流 75s + 首次同步 31s + 4×21s）。
    ProviderPhase(pony_agent_core::agent::retry::ProviderPhase),
    /// wave-39 R1（契约冻结空桩）：本轮 token 用量回执，源自 `turn:output_end` /
    /// `turn:completed` 载荷。变体与穷尽匹配已冻结；发送侧（R8）由 Executor 接线。
    StreamUsage {
        input_tokens: u64,
        output_tokens: u64,
        cache_hit_input_tokens: u64,
        total_tokens: u64,
    },
    /// P0：per-call 指标结算快照（单一真值）。凡事件载荷携带 `metrics` 即投递本变体，
    /// 主循环写入 `TuiState::live_metrics`，指标行以快照为唯一来源（I6）。
    /// 旧事件（无 `metrics`）不产生本变体 ⇒ 走既有 legacy 路径（I7）。
    StreamMetrics(TurnMetricsSnapshot),
    /// P0：轮次起点（`turn:started`）—— 事件驱动的轮次复位信号。
    ///
    /// 存在的理由：并非所有开轮入口都经过主循环派发点（那里才调 `begin_turn_usage()`）。
    /// goal 自动续轮在**轮次线程内**直接 `start_turn_stream(...)` 开新 turn，绕过派发点；
    /// 若不复位，上一轮快照会整轮泄漏到下一轮。由事件流承担复位 ⇒ 所有入口自动覆盖
    /// （goal 续轮、stop→resume 等），不依赖调用点自觉。
    TurnStarted,
    /// 后端真实「模型调用开始」事件（`turn:trace` 且 `phase == "calling_model"`）
    /// ⇒ 进入「等待响应中」窗口（用户可见的等待态起点）。
    ///
    /// 为什么必须是真事件：等待态只能由**真实发生**的请求发出时刻点亮，不得用渲染帧
    /// 或本地猜测的时间戳伪造；`turn:trace` 此前被 sink 的 `_ => {}` 静默丢弃。
    ModelCallStarted,
    /// /models 触发的远程模型目录拉取成功：ids 已由后台线程取得，由主循环持久化并打开面板。
    ModelsDiscovered { provider_id: String, ids: Vec<String> },
    /// /models 远程拉取失败：仅上报错误，由主循环以 System 消息呈现，不 panic、不退出。
    ModelsDiscoverFailed { provider_id: String, error: String },
    /// 触发权限请求审批对话框
    RequestPermission(PermissionRequest),
    /// 权限审批完成并回传用户决议
    PermissionDecided { request_id: String, choice: PermissionChoice },
    /// 触发 AskUser 提问交互
    AskUserPrompt { request_id: String, questions: Vec<AskUserQuestion> },
    /// 用户提交 AskUser 回答
    AskUserAnswered { request_id: String, answers: Vec<(String, Vec<String>)> },
    /// C2（ask-resume）：Ask 作答成功 ⇒ **需要续轮**。
    ///
    /// `run_id` = 刚被 `graph_resume_ask` 恢复为可续的 graph run。续轮只能由**事件循环**
    /// 用既有轮次线程基建发起；按键分支只负责投递本事件（绝不在按键分支里同步跑 turn）。
    AskResumeTurn { run_id: String },
    /// wave-65 C4：审批（`Approval`）决策成功 ⇒ **需要续轮**。
    ///
    /// `prompt` = 宿主固定续轮文案（批准/拒绝两种常量，见 `approval_continuation_prompt`）。
    /// `run_id` = 审批挂起时绑定的 graph run（C3 宿主投影的 `runId`）。续轮**钉死在这个 run 上**
    /// （`continue_approval_resume_turn_stream`），不再重新挑选 run、也不再新起一轮；
    /// `run_id` 缺失时**不投递本事件**（决策侧 fail-closed，绝不静默回落新轮）。
    /// 同样**不得** `add_user_message`：这不是用户发言，不能产生用户气泡。
    ApprovalResumeTurn { prompt: String, run_id: String },
    /// 任务看板更新通知
    TaskBoardUpdated(Vec<TuiTask>),
    /// Goal 状态更新通知
    ///
    /// 必须携带 `session_id`（跨会话隔离）：轮次线程收口时用户可能已切走会话，
    /// 无会话标签的横幅更新会把**别的会话**的目标画到当前会话头上。
    GoalUpdated {
        goal: TuiGoal,
        session_id: String,
    },
    /// PA-171 C1/C2：goal 自动续轮**停止**（取消 / 连续失败止损 / 预算用尽 / 自动续轮次数用尽）。
    ///
    /// 为什么必须是事件而不是静默 `break`：旧实现在预算用尽时直接 `break`，界面继续显示
    /// 「进行中 [20/20]」，用户看不到「为什么停了」。`status_line` 即
    /// `goal::GoalRoundStopReason::visible_line()`（含「已停止」+ 具体原因，契约矩阵 §2.3 C1-T4）。
    ///
    /// PA-172 §8 B1（遗留 #13）：携带 `session_id`（additive）。轮次线程只知道自己那一轮的会话，
    /// 而收口时当前会话可能已被切换 ⇒ 事件循环必须能判别「这条停止属于**哪个**会话」：
    /// `Some(id)` 且 `id != state.session_id` ⇒ **只落日志**（不改状态行、不进消息区）；
    /// `None` ⇒ 按旧行为（视为当前会话）处理。
    GoalRoundsStopped {
        reason: pony_agent_core::agent::goal::GoalRoundStopReason,
        status_line: String,
        session_id: Option<String>,
    },
    /// 波次 43：本轮被宿主控制请求挂起（ask_user / approval），主循环据此拉取待决请求。
    TurnSuspended { run_id: Option<String> },
    /// wave-60 §C2/C9：停止请求已受理（**不是**终态）⇒ 进入「正在停止…」。
    /// 由 `TuiTurnSink` 的 `turn:stop_requested` 分支投递。
    StopRequested { turn_id: String },
    /// wave-60 §C9：`turn:cancelled` 终态 ⇒ 由事件驱动「已停止」并退出流式态
    /// （此前该事件被 sink 的 `_ => {}` 丢弃）。`stop_reason` = 结构化停止原因（wire `stopReason`）。
    StopTerminal {
        turn_id: String,
        stop_reason: Option<String>,
    },
    /// 契约 C-7：`/compact` 后台线程回执（真实压缩在后台线程执行，事件循环不阻塞 LLM）。
    CompactFinished {
        result: Result<ManualCompactionOutcome, String>,
    },
    /// `/title` 手动生成标题的后台回执（真实 LLM 调用在后台线程执行）。
    SessionTitleFinished {
        result: Result<SessionTitleOutcome, String>,
    },
    /// 首轮后自动生成标题的后台回执（`None` = 无需生成 / 静默跳过 / 失败已取证）。
    AutoTitleFinished {
        session_id: String,
        outcome: Option<SessionTitleOutcome>,
    },
    /// `/update` 检查更新后台回执
    UpdateCheckFinished {
        result: Result<UpdateCheckOutcome, String>,
    },
    /// `/goal` 自动启动续轮线程未进入真实 turn 就提前退出（防 `is_streaming` 永真）。
    GoalAutoStartAborted { session_id: String },
}



/// Composer 编辑类快捷键的语义（Ctrl+U / Ctrl+J / Ctrl+W / Ctrl+A / Ctrl+E）。
///
/// 这些按键改的是**输入框内容**，不是会话控制，因此在流式期间也必须生效。
/// 旧实现把整段编辑快捷键放在 `if state.is_streaming { continue; }` 之后，
/// 于是流式中 Ctrl+U（清空输入框）被静默吞掉。真值源落在这里，主循环与测试共用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerControlAction {
    /// Ctrl+U：清空整个输入框（无论光标在哪、是否流式中）。
    ClearInput,
    /// Ctrl+J：插入换行（与 Shift+Enter 同语义）。
    InsertNewline,
    /// Ctrl+W：删除光标前一个词。
    DeleteWordBackward,
    /// Ctrl+A：跳到行首。
    LineHome,
    /// Ctrl+E：跳到行尾。
    LineEnd,
}



// ── 契约区：流式期输入与排队派发（签名由协议冻结；本区只提供真值实现）──
//
// 真值源：`.dev-team/contract-matrix-tui-streaming-input.md` §1 C1–C10 / §2 权威符号表。
// 口径：`streaming_key_disposition` 是 C1–C4 的唯一按键裁决面；命令串的分类
// （`is_panel_command` / `is_session_mutating_command`）在主循环里叠加在裁决之上 ——
// 因为裁决面只拿得到「输入框是否有正文」，拿不到正文本身（冻结签名约束）。

/// C6：排队容量上限（满则拒绝入队并提示，绝不静默丢弃）。
pub const MAX_QUEUED_MESSAGES: usize = 20;

/// 流式期单键处置裁决（三态互斥）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamingKeyDisposition {
    /// 照旧走既有按键处理链（输入框编辑、Esc、面板快捷键等）。
    Forward,
    /// 不在本轮内派发：把输入正文快照入队，等本轮终态事件后按 FIFO 派发。
    QueueSubmit,
    /// 拒绝该键并保持输入框原样（不吞字、不排队）。
    Reject,
}

/// 排队消息载荷口径（冻结）：**直接复用 `String`**，不另立结构体 ——
/// 内容即提交时刻的输入正文快照，与 `TuiState::queued_user_messages` 同源。
pub type QueuedUserMessage = String;

/// 契约 C4（K4-TUI R1）：切 Auto 时被结算的 Ask / 审批延迟续轮意图（单飞队列元素）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeferredResumeTurn {
    Ask { run_id: String },
    Approval { prompt: String, run_id: String },
}

// ── C19–C23：第三/四轮契约新增纯函数面（全部不依赖运行态，便于机械断言）──

/// C20：流式期 Enter 的**前置动作**（在入队裁决之前判定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamingEnterPre {
    /// 行尾 `\` ⇒ 换行（用户显式要换行，不是提交）。
    Newline,
    /// 只是命令前缀（如 `/he`）且补全可见 ⇒ 接受补全，不是提交。
    Complete,
    /// 其余 ⇒ 交给入队/分发判定。
    Submit,
}

/// C22：队列反馈的语义分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueFeedbackKind {
    /// C4：会话变更类命令流式期被拒绝。
    SessionMutating,
    /// C6：队列已满，本条未排队。
    QueueFull,
    /// C2：入队成功。
    Enqueued,
}

/// C22：反馈主通道。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueFeedbackChannel {
    /// 消息区（历史留痕）：静态期经 `messages.push(System)`；流式期改由 `queue_notice` 常驻渲染。
    SystemMessage,
    /// 状态行（`status_text`）。
    StatusText,
}




/// C24：单飞闩时间窗（毫秒）——「派发 → 合成 Enter 被消费」的最大允许时延。
///
/// 用时间窗而不是「任意 InputKey 清闩」：后者会给「已派发但 Enter 尚未被消费」开单飞缺口
/// （用户此刻按 Esc/Ctrl+U 会清掉闩与输入框 ⇒ 闸门再派发第二条 ⇒ 两条消息同时进提交路径）。
pub const QUEUE_DISPATCH_LATCH_MS: u64 = 2_000;












pub const TERMINAL_MULTIPLEXER_ENV_KEYS: &[&str] = &[
    "HERDR",
    "HERDR_ENV",
    "HERDR_PANE_ID",
    "HERDR_SOCKET_PATH",
    "HERDR_TAB_ID",
    "HERDR_WORKSPACE_ID",
    "TMUX",
    "ZELLIJ",
    "STY",
    "ABDUCO",
];





#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeMode {
    Ready,
    Connecting,
    Thinking,
    Responding,
    ExecutingTool(String),
    WaitingApproval,
    Completed,
    Failed(String),
}




/// 一条待决宿主控制请求的 TUI 句柄：提交/拒绝时按 CAS `version` 回写控制面。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingUiRequest {
    pub request_id: String,
    pub version: u64,
    /// 审批/问答请求绑定的图运行 id；`None` 表示不经过图运行、只能消费不能 resume。
    pub run_id: Option<String>,
    /// 宿主快照里的 `expiresAtMs`（Unix 毫秒），**仅留痕，不参与任何判定**。
    ///
    /// ADR 0074 / 契约 §6.1：墙钟 TTL 已退出产品语义，能否作答只由宿主生命周期
    /// （列表里仍为 `Pending`）决定。字段保留是为了不破坏既有构造方与排障打印。
    pub expires_at_ms: Option<u64>,
    /// `true` = 审批类（approval_required），`false` = 问答类（interaction）。
    pub is_approval: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InteractionMode {
    Normal,
    SelectingSession,
    SelectingProvider,
    SelectingModel,
    SelectingReasoningEffort,
    AddingProvider,
    PermissionApproval,
    AskUserQuestion,
    PlanMode,
    TaskBoard,
    /// W3：`/agents`（别名 `/teams`）Team 角色与状态花名册
    /// （↑↓ 选择 · Enter 进入队友子会话 · Ctrl+↑/r 返回主会话 · Esc 关闭）。
    AgentRoster,
    /// 本轮：`/settings` 显示偏好面板（↑↓ 选择 · Space/Enter 切换 · Esc 关闭）。
    Settings,
    /// Ctrl+H：快捷键帮助覆盖层（清单唯一真源 `tui/shortcuts.rs`；Esc 或再按关闭）。
    ShortcutsHelp,
    /// Ctrl+G：当前会话目标详情覆盖层（只读；Esc 或再按关闭）。
    GoalDetail,
    /// Jobs 页签 Enter：后台作业详情覆盖层（完整命令、状态、退出码、增量输出；Esc 关闭）。
    JobDetail,
    /// ADR 0113「撤回」：双击 Esc / `/rewind` 打开的两段式覆盖层
    /// （① 选轮次 ② 选范围：恢复代码与会话 / 仅恢复会话）。
    Rewind,
    /// `/models` 面板内 `w`：编辑当前高亮模型的上下文窗口与输入模态
    /// （↵ 保存 · Esc 取消 · tab 切字段 · 留空 / `-` 恢复跟随预设）。真值落点 `agent::model_window`。
    EditingModelWindow,
}





/// `/update` 检测结果数据
pub use pony_agent_core::agent::updater::ReleaseCheckOutcome as UpdateCheckOutcome;

impl MouseSelectionState {
    pub fn clear(&mut self) {
        self.active = false;
        self.anchor = None;
        self.head = None;
        self.debounce_until = None;
        self.copied_range = None;
    }

    pub fn normalized_range(&self) -> Option<(TextCoord, TextCoord)> {
        match (self.anchor, self.head) {
            (Some(a), Some(h)) => {
                if a <= h {
                    Some((a, h))
                } else {
                    Some((h, a))
                }
            }
            _ => None,
        }
    }
}








/// 契约（修订11 步骤2）：布局缓存的逐帧统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RenderCacheStats {
    /// 本帧重新布局的消息条数（全量重建时 = 消息数；复用帧 = 1）。
    pub rebuilt_messages: usize,
    /// 本帧直接复用缓存的消息条数。
    pub reused_messages: usize,
    /// 本帧实际布局出的行数（重建块的行和 / 复用帧仅末条的行数）。
    pub laid_out_lines: usize,
    /// 缓存里当前的总行数。
    pub total_lines: usize,
}

/// 契约（修订11 步骤2）：按消息粒度的布局缓存。
///
/// 失效条件：终端宽度变化、消息条数变化、显式 `invalidate_render_cache()`
/// （`/clear`、`/resume`、`reset_session_scope`、`Event::Resize`）。
/// 本轮新增：`hide_process` / `thinking_collapsed` 也参与失效判据 —— 开关翻转必须
/// 让**所有**消息块按新口径重排（只重算末条会让历史仍停在旧可见性上）。
/// 其余每帧只重算**最后一条** —— 流式追加、工具动效帧、「最后一条 = 执行中」都只影响它。
#[derive(Debug, Clone)]
pub struct RenderCache {
    pub(crate) cache_width: u16,
    pub(crate) cache_msg_count: usize,
    pub(crate) cache_lines: Vec<Vec<Line<'static>>>,
    pub(crate) cache_copy_meta: Vec<Vec<LineCopyMeta>>,
    pub(crate) cache_hide_process: bool,
    pub(crate) cache_thinking_collapsed: bool,
    pub(crate) cache_relaxed_spacing: bool,
    /// B1797654294417：增量脏起算下标（`Some(idx)` 表示 `idx..` 需重排，`0..idx` 可直接复用）。
    pub(crate) dirty_from: Option<usize>,
    pub(crate) stats: RenderCacheStats,
}

impl Default for RenderCache {
    fn default() -> Self {
        Self {
            cache_width: 0,
            cache_msg_count: usize::MAX,
            cache_lines: Vec::new(),
            cache_copy_meta: Vec::new(),
            cache_hide_process: false,
            cache_thinking_collapsed: false,
            cache_relaxed_spacing: false,
            dirty_from: None,
            stats: RenderCacheStats::default(),
        }
    }
}

/// 空闲态子智能体结算自动唤醒策略（用枚举避免 struct_excessive_bools）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettlementAutoWakePolicy {
    /// 允许在主会话空闲时自动唤醒新一轮汇总。
    Allowed,
    /// 用户刚主动停止本轮（Esc），仅在时间线记账，不自动拉起新一轮，直至用户再次发消息。
    SuppressedAfterUserStop,
}

#[derive(Debug, Clone)]
#[expect(clippy::struct_excessive_bools, reason = "TUI 核心状态结构体承载既有开关位")]
pub struct TuiState {
    pub messages: Vec<ChatMessage>,
    pub input_buffer: String,
    /// 长文本粘贴的折叠展示区间（纯展示元数据，不修改 `input_buffer` 原文）。
    pub collapsed_pastes: Vec<CollapsedPasteSpan>,
    /// `@` 结构化引用区间（Phase 1 文件引用 / Phase 2 队友引用）。
    pub mention_spans: Vec<super::mention::MentionSpan>,
    /// `@` 补全浮层状态。
    pub mention_popup: super::mention::MentionPopupState,
    /// 工作区文件异步索引（供 `@` 补全模糊搜索）。
    pub workspace_file_index: super::mention::WorkspaceFileIndex,
    /// 输入光标（按 char 计数的插入点），与 input_buffer 严格同步。
    pub input_cursor: usize,
    /// Up/Down 垂直移动时保留的目标显示列；任何水平移动或编辑都会清空。
    /// 只用于「连续上下移动不横向漂移」，不参与渲染。
    pub input_desired_col: Option<usize>,
    pub is_streaming: bool,
    /// 当前会话是否存在在飞轮次线程（含 goal 跨轮间隙 `!is_streaming && in_flight`），
    /// 由事件循环绘制前从 `TurnLoopInFlightRegistry` 同步，供抽屉提示与拦截守卫保持一致。
    pub turn_in_flight: bool,
    /// AI 标题自动生成是否已在飞（防每轮 StreamCompleted 重复并发发起）。
    pub auto_title_in_flight: bool,
    pub spinner_tick: usize,
    pub session_id: String,
    pub model: String,
    pub current_provider_id: String,
    pub gateway_url: String,
    pub workspace: PathBuf,
    /// 家目录快照（ADR 0078）：header 的 `~/<文件夹名称>` 折叠判据。
    ///
    /// 必须**在 `TuiState` 构造时冻结**，不得每帧重读环境变量——否则同进程内
    /// 任何 `set_var("HOME")`（测试隔离、嵌入运行）都会让 header 在帧间抖动。
    pub home_dir: Option<String>,
    /// 当前工作区的 git 分支名（header 的 `:<branch>` 后缀，ADR `2027-01-02-tui-header-git-branch`）。
    ///
    /// `None` = 非 git 目录 / 读取失败（header 不追加 `:`，输出与改动前逐字节一致）。
    /// 启动、会话恢复改写 `workspace` 后、以及事件循环周期（≤2000ms）重读。
    pub git_branch: Option<String>,
    /// wave-38 R1.4：启动目录登记后的活跃 workspace id；`None` = 沿用注册表默认工作区。
    /// `main` 在 `control_plane` 构造后用 `ensure_workspace_for_root` 填充，并作为
    /// `TurnInput.workspace_id` 的唯一来源。
    pub active_workspace_id: Option<String>,
    /// wave-38 D1：启动目录对应的 workspace 绑定（`/resume` 回退基准）。
    /// `startup_workspace_path` 与 `workspace` 同源（canonical cwd）；
    /// `startup_workspace_id` 由 `main` 在 `ensure_workspace_for_root` 成功后写入。
    pub startup_workspace_path: PathBuf,
    pub startup_workspace_id: Option<String>,
    /// wave-39 R2 / wave-41 S1：当前上下文输入 token（最近一次模型调用的 input_tokens，禁止跨调用累加，对齐 ADR 0035 S1）。
    pub total_input_tokens: u64,
    /// wave-39 R2：累计已提交轮次的输出 token。
    pub total_output_tokens: u64,
    /// wave-39 R2（契约冻结）：累计缓存命中输入 token。
    pub total_cache_hit_tokens: u64,
    /// 单轮缓存命中输入 token（仅对应当前轮单次调用，用于单轮缓存命中率计算，避免跨轮累计除以单轮输入导致>100%）。
    pub turn_cache_hit_tokens: u64,
    /// P0：本轮最新指标结算快照（`TurnStreamEvent.metrics` 的 TUI 侧唯一副本）。
    /// `Some` ⇒ 指标行完全以快照字段渲染（I6，不再读 legacy 计量字段）；
    /// `None` ⇒ 旧事件 / 历史回放路径，回退既有渲染（I7）。新轮开始与会话复位时清空。
    pub live_metrics: Option<TurnMetricsSnapshot>,
    /// P1：`live_metrics` 是否为**上一轮**末值（轮首保留、新快照未到）。
    ///
    /// 轮次起点只把旧快照标 stale，不清空 —— 清空会让整行指标在轮首瞬间消失（抖动）。
    /// 渲染期据此追加「（上轮）」标注，避免把旧数字当成当前轮读数。
    pub live_metrics_stale: bool,
    /// P0：**会话**用量台账（`↓out` 与会话缓存命中率的唯一来源）。
    ///
    /// per-call 快照只描述末次调用，不得直接冒充会话累计；台账把「已结算轮次 Σ + 本轮 Σ」
    /// 合成为会话累计，`/resume` 时用历史真值 `restore`（与桌面端会话累计同口径）。
    pub session_usage: SessionUsageLedger,
    /// wave-39 R2 / wave-41 S1：最近一次调用的上下文占用 token，用于上下文百分比分子（对齐 ADR 0035 S1）。
    pub last_context_tokens: u64,
    /// 2027-01-01：最近一次模型调用的**缓存命中输入 token**（per-call，官方字段；`None` = 未上报）。
    ///
    /// header 缓存段在**快照缺席**（旧事件 / `/resume` 恢复）时用它做单次计算兜底，
    /// 与 `last_context_tokens` 同一条调用同源（同一 hop 的命中 / 输入才能相除）。
    pub last_cache_hit_tokens: Option<u64>,
    /// B116：上下文占用**下一跳预估**账本（`projectedTokens` 口径）。
    ///
    /// 分子优先级：投影（有采样时）→ 快照采样 → `last_context_tokens` → `total_input_tokens`。
    /// 账本只由已结算采样 + 请求表面增量（工具结果追加 / compaction 负增量）驱动，
    /// 不写回持久化 usage 真值。
    pub context_surface: ContextSurfaceLedger,
    /// wave-39 R2：当前模型上下文窗口；`0` = 未知（指标行渲染 `—`）。
    pub context_window_tokens: u32,
    /// wave-39 R2：本轮去重回执 `(input, output, cache_hit, total)`；`None` = 本轮尚无回执。
    pub(crate) turn_usage: Option<(u64, u64, u64, u64)>,
    /// 契约 C4a（`.dev-team/contract-matrix-thinking-bottom-gap.md`）：本轮思考块是否已封口。
    /// `begin_turn_usage`（`turn:started` 的公共复位点）置 `true` ⇒ 其后的思考增量**新起**一块，
    /// 不再续写上一轮的思考块（宿主续轮不得把两轮思考糊成一条）；`apply_stream_reasoning`
    /// 消费一次后复位为 `false`。
    pub(crate) reasoning_turn_closed: bool,
    /// 当前跳正在流式输出的正文 `Assistant` 消息下标（`Some(idx)` 且等于末尾下标时，
    /// 说明仍处于同一回复的流式正文中，中途到达的思考分片不得切分该消息）。
    pub(crate) active_assistant_index: Option<usize>,
    /// 本轮（`/settings` + Ctrl+O 唯一真值）：`true` ⇒ 轮次间的思考与工具调用全部隐藏，
    /// 消息区只留状态消息；`false` ⇒ 按 `thinking_collapsed` 正常渲染过程。
    /// 默认值语义见契约 C11：`Default` 保持旧行为（可见），产品默认「隐藏」由
    /// `TuiPreferences::default()` 在启动时 apply 体现。
    pub hide_process: bool,
    /// 思考块隐藏：`true` ⇒ `MessageRole::Thinking` 完全不渲染（零行；原文仍保留在会话历史）。
    pub thinking_collapsed: bool,
    /// 宽松行距（`/settings` 可切换）：`true` ⇒ 正文相邻行之间插 1 行呼吸。
    /// 终端没有行高概念，插空行是唯一的「行距」手段；代码块 / 表格 / 连续列表项
    /// 保持紧凑，避免整块内容被拆散。默认关闭，与 `TuiPreferences::default()` 一致。
    pub relaxed_spacing: bool,
    /// 会话权限模式（只读 / 工作区写入 / 完全访问），对齐内核 PermissionMode 契约。
    pub permission_mode: PermissionMode,
    /// 会话级 Harness 模式显式覆盖（`/mode minimal|standard`）；`None` 时沿用全局设置或默认 Standard。
    pub harness_mode: Option<pony_agent_core::agent::harness_mode::HarnessMode>,
    /// 启动时从 `AppSettings` 读入的全局默认 Harness 模式（`Default` 为 `Standard`，零 IO）。
    pub default_harness_mode: pony_agent_core::agent::harness_mode::HarnessMode,
    /// `/settings` 面板当前选中项下标（0 起，越界由渲染钳制）。
    pub settings_selected_index: usize,
    /// ADR 0113「撤回」：双击 Esc / `/rewind` 打开的覆盖层状态（`None` = 未打开）。
    pub rewind_state: Option<rewind::RewindState>,
    pub status_text: String,
    /// 2026-11-14：上游重试进度 `(已失败次数, 本跳尝试总数)`（`None` = 当前没有重试在跑）。
    ///
    /// 唯一写入点是 `UiEvent::ProviderRetry`（真值来自 provider 重试循环的
    /// `notify_provider_retry`）；清空点是「重试真的恢复了」（首个正文/思考增量）、全部
    /// 终态事件（完成/失败/停止）与新轮起点（`TurnStarted`，覆盖 goal 续轮）—— 不做 TTL
    /// 猜测，避免已恢复却还显示「正在重试」。
    pub provider_retry: Option<(u32, u32)>,
    /// B198：followup 的**当前阶段**（`None` = 当前不在 followup 兜底链路上）。
    ///
    /// 唯一写入点：`UiEvent::ProviderPhase`（真值来自 provider 调用点）；清空点与
    /// `provider_retry` 完全一致（首个增量 / 全部终态 / 新轮起点）——两处生命周期同源，
    /// 避免「重试位清了、阶段位还在」的陈旧状态残留。
    pub provider_phase: Option<pony_agent_core::agent::retry::ProviderPhase>,
    /// wave-36b：鼠标捕获开关（默认开，F2 切换）。
    pub mouse_capture: bool,
    pub bots: super::bots::BotsState,
    pub mouse_selection: MouseSelectionState,
    pub scroll_offset: u32,
    /// 最近一次渲染可滚动到的最大偏移；事件循环据此判断「是否已回到底部」，
    /// 避免滚轮/方向键下翻时永远无法恢复自动贴底。
    pub max_scroll_offset: u32,
    pub auto_scroll: bool,
    pub mode: InteractionMode,
    pub session_list: Vec<SessionItem>,
    pub selected_session_index: usize,
    /// 空态初始页「最近会话」选中索引（`None` = 未选中；↑↓ 进入选择，输入/Esc/切会话清空）。
    pub splash_recent_selected: Option<usize>,
    /// 最近一次空态渲染实际展示的「最近会话」条数（用于约束 ↑↓ 选区不越出可见行）。
    pub splash_recent_visible_count: usize,
    /// 契约 C6：`/resume` 面板是否显示归档会话（默认 `false`；面板内 `a` 切换后重新拉取）。
    pub show_archived_sessions: bool,
    /// 契约 C7：`/resume` 面板是否跨工作区显示（默认 `false` = 只看当前工作区；面板内 `w` 切换）。
    pub show_all_workspace_sessions: bool,
    /// 契约 C3 数据面计数：`list_sessions()` 原始行数（含归档 / 续轮碎片 / 队友会话）。
    pub session_data_total: usize,
    /// 契约 C3 数据面计数：其中归属当前工作区的行数（同一数据面口径）。
    pub session_data_current_workspace: usize,
    /// 契约 C3：被「归档隐藏」过滤掉的行数（`show_archived_sessions == false` 时才可能非零）。
    pub session_hidden_archived: usize,
    pub provider_list: Vec<ProviderItem>,
    pub selected_provider_index: usize,
    pub model_list: Vec<ModelItem>,
    pub selected_model_index: usize,
    /// Ctrl+D 默认模型 / Ctrl+F 优选列表（磁盘持久化，独立于 providers.json 契约）。
    pub default_provider_id: Option<String>,
    pub default_model_id: Option<String>,
    pub preferred_model_ids: Vec<String>,
    pub delegation_pool: Vec<String>,
    /// 模型面板当前视图筛选（全部 / 优选 / 智选跨提供商总览）。
    pub model_panel_filter: ModelPanelFilter,
    /// 跨提供商智选模型快照（打开面板或修改智选/等级时更新，渲染期零读盘）。
    pub smart_route_items: Vec<ModelItem>,
    /// 跨提供商模型展示名缓存（`sync_model_preferences_from_view` 同步，渲染期零读盘；
    /// 按 `alias -> 非内部 ID 的 name -> 非内部 ID 的 model -> id` 解析，按提供商键隔离避免跨提供商串味；
    /// 保留 `Option<String>` 值类型以兼容既有调用方与单测签名，当前同步写入恒为 `Some(...)`）。
    pub model_aliases: std::collections::HashMap<String, Option<String>>,
    /// `/models` 面板 `w` 打开的上下文窗口编辑器状态（`None` = 编辑器未打开）。
    /// 缓冲与错误都放在这里（不借用 Composer），避免编辑窗口时吞掉用户草稿。
    pub model_window_edit: Option<ModelWindowEditState>,
    pub reasoning_effort: Option<ProviderReasoningEffort>,
    pub selected_reasoning_effort_index: usize,
    pub selected_command_index: usize,
    pub add_provider_step: AddingProviderStep,
    pub add_provider_form: AddProviderForm,
    pub runtime_mode: RuntimeMode,
    pub turn_started_at: Option<std::time::Instant>,
    /// 状态行可见性状态机（min-dwell）：`ui()` 是唯一刷新点，写入点只喂候选。
    pub status_dwell: StatusDwell,
    /// 轮内工具活动聚合（调用计数 + 当前/最近工具）：折叠态下状态行的信息补充。
    pub tool_activity: ToolActivity,
    /// 上游等待窗口：只由真实事件推进（`calling_model` / 增量 / 工具执行 / 轮次收口）。
    /// 窗口内状态行显示用户可读的「等待响应中…」——不追加「上游 / 首字节 / 已静默」这类
    /// 工程细节（那些属于运行日志与 trace，不是给用户看的状态）。
    pub upstream_idle: UpstreamIdle,
    /// Composer 高度平滑收拢过渡（每帧衰减 1 行直至 target_input_h）
    pub anim_composer_h: Option<u16>,
    /// 最近一次计算的正文渲染区域 chat_rect
    pub last_chat_rect: Option<Rect>,
    /// 最近一帧**已绘制**滚动条的列矩形（`None` ⇒ 本帧没有滚动条：不溢出 / 空态 / 面板态）。
    ///
    /// 鼠标命中只认这里回写的真实几何：正文矩形恒为滚动条列让位（右缘 ≤ `width-2`），
    /// 「指针在最右列」永远落不进 `chat_rect`，故滚动条不能借用正文矩形做命中判定。
    pub last_scrollbar_rect: Option<Rect>,
    /// 滚动条拖拽会话：`Some(grab)` ⇒ 正按住滑块，`grab` = 抓取点相对滑块顶部的行偏移。
    /// 保留抓取偏移是为了「拖起来跟手」——指针下的那段滑块不会瞬间跳到指针位置。
    pub scrollbar_drag: Option<u16>,
    /// 输入框文本区矩形（不含提示符与右侧留白）；鼠标选区据此判断是否落在 Composer 上。
    pub last_input_rect: Option<Rect>,
    /// 输入框本帧可视窗口的逻辑起始行（超过可视高度时窗口跟随光标）。
    pub last_input_view_start: usize,
    /// 输入框本帧可见行的纯文本快照（行 0 对应 `last_input_view_start`），供选区复制。
    pub last_input_lines: Vec<String>,
    /// 输入框各逻辑/折行视觉行的复制元数据（与 `last_input_lines` 1:1 对齐）。
    pub last_input_meta: Vec<LineCopyMeta>,
    /// 最近一次实际生效的滚动 offset（用于鼠标点击映射）
    pub effective_scroll_offset: u32,
    /// 最近一次实际渲染的纯文本行列表（与渲染视觉行严格 1:1 对齐）
    pub rendered_lines_text: Vec<String>,
    /// 最近一次实际渲染的复制元数据列表（与 `rendered_lines_text` 1:1 对齐）
    pub rendered_lines_meta: Vec<LineCopyMeta>,
    // 进阶交互状态
    pub permission_state: Option<PermissionState>,
    pub ask_user_state: Option<AskUserState>,
    /// 会话级 Plan 模式投影（模式开关 + 方案正文；步骤进度在 `todos_state`）。
    pub plan_state: Option<PlanModeState>,
    /// Plan 覆盖层阅读滚动偏移（行）。
    pub plan_panel_scroll: usize,
    /// 最近一帧渲染计算出的 Plan 覆盖层最大可滚动偏移（用于上下滚钳位）。
    pub plan_panel_max_scroll: std::cell::Cell<usize>,
    pub task_board_state: Option<TaskBoardState>,
    /// 当前会话的 **todo 快照**（`todo_write` 工具写入；抽屉 Tasks 页签的唯一数据源）。
    ///
    /// 与 [`Self::task_board_state`] 分属两种语义：后者是 `/tasks` 覆盖层的**进程全局团队看板**，
    /// 单会话 TUI 下几乎恒空；抽屉要回答的是「本会话的待办做到哪了」。
    pub todos_state: Option<Vec<TuiTask>>,
    pub goal_state: Option<TuiGoal>,
    /// 常驻任务摘要计数（状态条左槽的数据源；与面板生命周期无关）。
    pub task_glance: TaskGlance,
    /// 摘要刷新的单调时间戳（节流，见 `status_bar::GLANCE_REFRESH_MS`）：
    /// `job_list()` 会 `try_wait`/`poll` 子进程，不能按帧率刷新。
    pub last_glance_sync: Option<std::time::Instant>,
    /// 后台作业快照（状态条右槽计数与抽屉 Jobs 页签共用；`None` = 从未同步）。
    pub jobs_state: Option<JobsViewState>,
    /// Jobs 页签 Enter 打开的后台作业详情覆盖层状态（`None` = 未打开）。
    pub job_detail: Option<JobDetailState>,
    /// 底部任务抽屉（`None` = 关闭）。非模态：不改 `mode`，正文与输入框照常工作。
    pub task_center: Option<TaskCenterState>,
    /// 最近一帧抽屉的实际高度（行焦点滚动可见性判定用；`None` = 本帧未渲染抽屉）。
    pub last_drawer_height: Option<u16>,
    /// 最近一帧抽屉的鼠标点击命中表（开启鼠标捕获时供左键切页签与选行/进入）。
    pub last_drawer_hit_map: Option<super::task_center::TaskCenterHitMap>,
    /// PA-171 C1-T4：本会话最近一次「goal 续轮停止」的结构化原因（`None` = 未停止）。
    ///
    /// 与 `status_text`（瞬时文案）互补：状态行会被下一轮进度短语覆盖，本字段是
    /// 「为什么不再自动续轮」的权威留痕。复位点**只有** `begin_turn_usage()`（轮次起点公共锚，
    /// 覆盖用户提交 / Ask 作答 / 审批恢复 / goal 自动续轮）与 `reset_session_scope()`（换会话）。
    pub goal_rounds_stopped: Option<pony_agent_core::agent::goal::GoalRoundStopReason>,
    /// 波次 43：当前处于待决状态的宿主控制请求（真实 `list_pending_asks` 快照）。
    /// `None` = 没有待决请求；`Some` 时对话框提交/拒绝会回写控制面。
    pub pending_request: Option<PendingUiRequest>,
    /// 契约 P-3：覆盖层（审批 / 问答等模态弹窗）的 mode 栈；退出时按栈回退，空栈 ⇒ Normal。
    pub mode_stack: Vec<InteractionMode>,
    /// 契约 P-5：一次性状态提示（文案 + 产生时刻）。非流式期按 TTL 渲染，提交新消息时清空。
    pub status_notice: Option<(String, std::time::Instant)>,
    /// 契约 P-1：provider 注册表落盘路径覆盖（`None` ⇒ 默认路径）；抽出为字段以便测试注入临时目录。
    pub provider_registry_path: Option<PathBuf>,
    /// 会话级模型选择注册表句柄（`None` ⇒ 未接线：写入点静默跳过，读路径恒传显式值）。
    /// `Option` 而非必填：句柄属宿主控制面（首帧后才装载），且测试需构造未接线态锁 A2/A3。
    /// 唯一生产注入点：`run_tui` 拿到控制面后 `attach_model_selection_registry`。
    pub model_selection_registry:
        Option<Arc<pony_agent_core::agent::model_selection::SessionModelSelectionRegistry>>,
    /// wave-60 §C9：停止请求进行中的轮次（`Some(turn_id)` = 「正在停止…」，**不是**终态）。
    /// 终态由 `turn:cancelled` 事件清空；流式期经 `status_word` 呈现，不走 notice 通道。
    pub stopping_turn_id: Option<String>,
    /// wave-60 §C9：当前流式轮的 turn_id（新一轮开始时覆盖）。
    /// 用于 `apply_stop_terminal` 在**无在飞停止请求**时拒绝旧轮迟到的终态。
    pub streaming_turn_id: Option<String>,
    /// F-12：被挂起回合的续轮上下文（`TurnSuspended` 时捕获，审批续轮一次性消费）。
    /// `None` = 无可用上下文（fail-open：续轮正文退回宿主固定文案）。
    pub suspended_turn_context: Option<SuspendedTurnContext>,
    /// F-12（B2）：composer 提交时登记的「本回合用户指令 + turn_id」，供挂起时一次性认领。
    ///
    /// 为什么不能从 `messages` 反查：goal 轮 / Ask 续轮 / 审批续轮都**不** `add_user_message`，
    /// 反查会命中更早某轮的用户气泡，把旧指令贴成「挂起前指令」（张冠李戴）。
    pub pending_user_turn: Option<SuspendedTurnContext>,
    /// F-12（C9）：本轮续轮所携带的「原始用户指令」（`take_approval_resume_message` 记下）。
    ///
    /// 为什么需要：续轮自身也可能再次挂起（连续读两个工作区外文件 / Ask 应答后又撞审批）。
    /// 若不在续轮开跑前把它登记为自身 `pending_user_turn`，链式第二次挂起就会认领失败，
    /// 第二次续轮再次丢原指令（同一个病只修一轮）。
    pub resume_instruction: Option<String>,
    /// 契约（抽屉历史回填 2.2）：**已落库 turn trace** 重建的只读历史快照。
    ///
    /// 为什么需要：名册 / 子代理运行表 / ACP 注册表 / todo / 作业注册表全是进程内内存表，
    /// `pony resume` 或进程重启后必然全空，抽屉三个页签对历史会话永远是空态。
    /// 本字段只在 `hydrate_state_from_session` 末尾写入一次（权威落库快照），
    /// **500ms 常驻刷新绝不触碰**（`status_bar::sync_task_glance` /
    /// `projection::sync_drawer_live_sources`），这是「回填后不会被刷回空」的唯一保证。
    pub history_snapshot: Option<SessionHistorySnapshot>,
    /// 实例级团队编排注册表（默认回落全局默认槽；`run_tui` / `tui_event_loop` 挂载控制面句柄）。
    pub team_registry: std::sync::Arc<pony_agent_core::agent::orchestration_registry::TeamRegistry>,
    /// W3：Team 角色花名册面板（`None` = 未打开/已关闭）。
    pub agent_roster_state: Option<AgentRosterState>,
    /// 活跃 **ACP 委派**快照（Tasks 抽屉 Agents 页签的「ACP 委派」分区；空 = 无委派在跑）。
    ///
    /// 与会话绑定：只装当前宿主会话发起的委派（注册表见 `pony_agent_core::acp::registry`）。
    pub acp_delegates: Vec<AcpDelegateRow>,
    /// **子智能体运行**快照（Agents 页签的「子智能体」分区；空 = 本会话没有子代理运行）。
    ///
    /// 与会话绑定：只装本宿主会话发起的运行（注册表见
    /// `crate::agent::orchestration::list_subagent_runs_for_session`）。
    pub subagent_runs: Vec<SubagentViewRow>,
    /// W3：进入 teammate 子会话前保存的主会话 id（`r` 返回用；`None` = 当前不在队友会话）。
    pub return_session_id: Option<String>,
    /// W3b：当前所处的子智能体会话身份（`None` = **主会话**；`Some` = 输入框下方显示身份徽标）。
    /// 与 `return_session_id` 同属会话作用域，`reset_session_scope` 一并清空。
    pub sub_session: Option<SubSessionContext>,
    /// 按 `session_id` 分区的实时会话视口缓冲（主会话与后台子智能体/队友各自持续归约，
    /// 支持流式期无损切换视口而不串台）。
    pub turn_lifecycle: super::BackgroundTurnLifecycle,
    pub session_live_views: std::collections::HashMap<String, super::SessionLiveView>,
    /// 契约（流式期输入）：流式期间提交的消息排队快照（FIFO）；`Vec::new()` = 空队列。
    /// 元素为提交时刻的输入正文，调度口径见 `drain_next_queued`。
    pub queued_user_messages: Vec<String>,
    /// 契约 C4（R1）：切 Auto 时被结算的 Ask / 审批续轮意图队列（单飞延迟派发）。
    /// 与 `queued_user_messages` 同属会话作用域：`reset_session_scope` / `clear_messages` 一并清空。
    pub deferred_resume_turns: std::collections::VecDeque<DeferredResumeTurn>,
    /// 空闲态子智能体结算是否允许自动唤醒主会话。
    pub settlement_wakeup: SettlementAutoWakePolicy,
    /// C23：队列反馈的**短时常驻**文案（C2 已入队 / C4 被拒 / C6 队列满）。
    ///
    /// 与 `status_notice` 的区别：后者在流式期按契约 P-5 被抑制；本字段由
    /// `queue_indicator_line` 在**每帧都渲染**的指标行输出，故流式期 / 工具执行期同样可见。
    /// `reset_session_scope` 与 `clear_messages` 必须清空（跨会话不得残留）。
    pub queue_notice: Option<(String, std::time::Instant)>,
    /// 契约（修订11 步骤2）：按消息粒度的布局缓存（宽度/条数变化或显式失效时重建）。
    pub(crate) render_cache: RenderCache,
}

impl Default for TuiState {
    fn default() -> Self {
        let env_gateway = std::env::var("PONYLLM_GATEWAY_URL")
            .unwrap_or_else(|_| "http://10.42.0.67:8080".to_string());
        let current_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let canonical_workspace = std::fs::canonicalize(&current_dir).unwrap_or(current_dir);

        Self {
            messages: Vec::new(),
            input_buffer: String::new(),
            collapsed_pastes: Vec::new(),
            mention_spans: Vec::new(),
            mention_popup: super::mention::MentionPopupState::default(),
            workspace_file_index: super::mention::WorkspaceFileIndex::new(canonical_workspace.clone()),
            input_cursor: 0,
            input_desired_col: None,
            is_streaming: false,
            turn_in_flight: false,
            auto_title_in_flight: false,
            spinner_tick: 0,
            session_id: new_session_id(),
            model: "gemini-3.8-flash".to_string(),
            current_provider_id: "ponyllm".to_string(),
            gateway_url: env_gateway,
            workspace: canonical_workspace.clone(),
            // ADR 0078：`Default` 保持既有渲染基线、不额外读环境变量（与 `hide_process`
            // 同口径）。真实家目录由 `run_tui` 启动时注入，避免同进程内 HOME 变化
            // 让两帧 header 折叠结果不一致。
            home_dir: None,
            git_branch: None,
            active_workspace_id: None,
            startup_workspace_path: canonical_workspace,
            startup_workspace_id: None,
            total_input_tokens: 0,
            total_output_tokens: 0,
            // wave-39 R2：指标字段默认归零 / 未知。
            total_cache_hit_tokens: 0,
            turn_cache_hit_tokens: 0,
            live_metrics: None,
            live_metrics_stale: false,
            session_usage: SessionUsageLedger::default(),
            last_context_tokens: 0,
            last_cache_hit_tokens: None,
            context_surface: ContextSurfaceLedger::default(),
            context_window_tokens: 0,
            turn_usage: None,
            reasoning_turn_closed: false,
            active_assistant_index: None,
            // 契约 C11：Default 不做 IO、保持既有渲染基线（过程可见 + 思考展开）；
            // 产品默认（隐藏 + 折叠）由 `TuiPreferences::default()` 在 run_tui 启动时覆盖。
            hide_process: false,
            thinking_collapsed: false,
            relaxed_spacing: false,
            permission_mode: PermissionMode::WorkspaceWrite,
            harness_mode: None,
            default_harness_mode: pony_agent_core::agent::harness_mode::HarnessMode::Standard,
            settings_selected_index: 0,
            rewind_state: None,
            status_text: "Ready".to_string(),
            provider_retry: None,
            provider_phase: None,
            mouse_capture: true,
            bots: super::bots::BotsState::default(),
            mouse_selection: MouseSelectionState::default(),
            scroll_offset: 0,
            max_scroll_offset: 0,
            auto_scroll: true,
            mode: InteractionMode::Normal,
            session_list: Vec::new(),
            selected_session_index: 0,
            splash_recent_selected: None,
            splash_recent_visible_count: 0,
            show_archived_sessions: false,
            show_all_workspace_sessions: false,
            session_data_total: 0,
            session_data_current_workspace: 0,
            session_hidden_archived: 0,
            provider_list: Vec::new(),
            selected_provider_index: 0,
            model_list: Vec::new(),
            selected_model_index: 0,
            // 磁盘偏好由 run_tui 启动时加载并覆盖（Default 不做 IO，保证测试与快照可复现）。
            default_provider_id: None,
            default_model_id: None,
            preferred_model_ids: Vec::new(),
            delegation_pool: Vec::new(),
            model_panel_filter: ModelPanelFilter::All,
            smart_route_items: Vec::new(),
            model_aliases: std::collections::HashMap::new(),
            model_window_edit: None,
            reasoning_effort: None,
            selected_reasoning_effort_index: 0,
            selected_command_index: 0,
            add_provider_step: AddingProviderStep::Name,
            add_provider_form: AddProviderForm::default(),
            runtime_mode: RuntimeMode::Ready,
            turn_started_at: None,
            status_dwell: StatusDwell::new(),
            tool_activity: ToolActivity::default(),
            upstream_idle: UpstreamIdle::default(),
            anim_composer_h: None,
            last_chat_rect: None,
            last_scrollbar_rect: None,
            scrollbar_drag: None,
            last_input_rect: None,
            last_input_view_start: 0,
            last_input_lines: Vec::new(),
            last_input_meta: Vec::new(),
            effective_scroll_offset: 0,
            rendered_lines_text: Vec::new(),
            rendered_lines_meta: Vec::new(),
            permission_state: None,
            ask_user_state: None,
            plan_state: None,
            plan_panel_scroll: 0,
            plan_panel_max_scroll: std::cell::Cell::new(0),
            task_board_state: None,
            todos_state: None,
            goal_state: None,
            task_glance: TaskGlance::default(),
            last_glance_sync: None,
            jobs_state: None,
            job_detail: None,
            task_center: None,
            last_drawer_height: None,
            last_drawer_hit_map: None,
            goal_rounds_stopped: None,
            pending_request: None,
            mode_stack: Vec::new(),
            status_notice: None,
            provider_registry_path: None,
            // 未接线即 `None`：控制面在首帧之后才装载，注入点见 `run_tui`。
            model_selection_registry: None,
            stopping_turn_id: None,
            streaming_turn_id: None,
            suspended_turn_context: None,
            pending_user_turn: None,
            resume_instruction: None,
            team_registry: std::sync::Arc::clone(
                pony_agent_core::agent::orchestration_registry::default_team_registry(),
            ),
            agent_roster_state: None,
            history_snapshot: None,
            acp_delegates: Vec::new(),
            subagent_runs: Vec::new(),
            return_session_id: None,
            sub_session: None,
            turn_lifecycle: super::BackgroundTurnLifecycle::Idle,
            session_live_views: std::collections::HashMap::new(),
            queued_user_messages: Vec::new(),
            deferred_resume_turns: std::collections::VecDeque::new(),
            settlement_wakeup: SettlementAutoWakePolicy::Allowed,
            queue_notice: None,
            render_cache: RenderCache::default(),
        }
    }
}


impl TuiState {
    /// 只读访问器：当前排队消息条数（状态行渲染与测试断言共用）。
    pub fn queued_count(&self) -> usize {
        self.queued_user_messages.len()
    }
}






/// ADR 0075：已知复用器 / pty 代理层的环境变量名（任一非空即视为复用器）。
/// `herdr` 是本缺陷的实际现场（其不解析 kitty 协议，只把字节转发给外层真实终端）。
///
/// ADR 0094：清单必须覆盖 herdr 的**真实**变量名。herdr 0.7.5 拉起的 shell 里只有
/// `HERDR_ENV=1` / `HERDR_PANE_ID` / `HERDR_SOCKET_PATH` / `HERDR_TAB_ID` /
/// `HERDR_WORKSPACE_ID`，**没有**名为 `HERDR` 的变量（2026-11-08 在 `herdr server`
/// 拉起的 shell 中实测 `/proc/<pid>/environ`）。旧清单只认 `HERDR` ⇒ herdr 被误判成
impl TuiState {
    /// 是否存在未完成的 UI 动画（输入框收拢过渡，或平滑滚动追赶）
    pub fn has_pending_animation(&self) -> bool {
        self.anim_composer_h.is_some()
            || (self.auto_scroll && self.scroll_offset < self.max_scroll_offset)
    }

    /// 重新探测 `workspace` 当前 git 分支；返回相对上次是否发生变化（供事件循环按需重绘）。
    ///
    /// 纯文件读（`super::detect_git_branch`），失败 / 非 git 目录 ⇒ `None`，不 panic。
    pub(crate) fn refresh_git_branch(&mut self) -> bool {
        let branch = super::detect_git_branch(&self.workspace);
        let changed = branch != self.git_branch;
        self.git_branch = branch;
        changed
    }

    pub fn transition_runtime_mode(&mut self, next: RuntimeMode) {
        self.runtime_mode = next;
    }

    /// 契约 P-1：取本次状态使用的注册表句柄（路径可注入，测试用临时目录）。
    pub(crate) fn registry_store(&self) -> ProviderRegistryStore {
        match self.provider_registry_path.as_deref() {
            Some(path) => ProviderRegistryStore::with_path(path),
            None => ProviderRegistryStore::new(),
        }
    }

    /// 返回当前 TUI 会话生效的 Harness 模式（显式覆盖 > 会话存储 > 默认 Standard，不做文件 IO）。
    pub fn effective_harness_mode(&self) -> pony_agent_core::agent::harness_mode::HarnessMode {
        self.harness_mode
            .or_else(|| pony_agent_core::agent::harness_mode::session_harness_mode(&self.session_id))
            .unwrap_or(self.default_harness_mode)
    }

    /// 契约 P-5：写入一次性状态提示（非流式期按 TTL 渲染）。
    pub fn set_status_notice(&mut self, notice: impl Into<String>) {
        self.status_notice = Some((notice.into(), std::time::Instant::now()));
    }

    /// 2026-11-14：记录一次**真实发生**的上游重试（`attempt` = 已失败次数，`max` = 尝试总数）。
    ///
    /// 幂等覆盖：同一跳内的连续重试只保留最新进度（状态行本来就是「当前进度」位，
    /// 不需要也不应该堆历史）。
    pub fn note_provider_retry(&mut self, attempt: u32, max_attempts: u32) {
        self.provider_retry = Some((attempt, max_attempts.max(1)));
        // 重试意味着上一跳的等待窗口已作废（下一次真实 `calling_model` 会重新点亮）；
        // 不复位会让「正在重试（1/5）」被上一跳的等待词覆盖。
        self.upstream_idle.reset();
        // 重试期上一 attempt 流式输出的半截未闭合增量失效，回滚清空，确保新 attempt
        // 产出时从干净起点开始，不与旧残片重叠拼接。
        self.rollback_streaming_message();
    }

    /// 回滚当前正在流式生成的未闭合消息（`Assistant` 或 `Thinking`）。
    pub fn rollback_streaming_message(&mut self) {
        if let Some(last) = self.messages.last() {
            if matches!(last.role, MessageRole::Assistant | MessageRole::Thinking) {
                self.messages.pop();
            }
        }
        self.active_assistant_index = None;
    }

    /// B198：记录一次**真实发生**的 followup 阶段切换（幂等覆盖，只保留当前阶段）。
    pub fn note_provider_phase(&mut self, phase: pony_agent_core::agent::retry::ProviderPhase) {
        self.provider_phase = Some(phase);
        // 阶段切换意味着上一跳的等待窗口作废（下一次真实 `calling_model` 重新点亮）。
        self.upstream_idle.reset();
    }

    /// 2026-11-14：清空重试进度与 followup 阶段（重试恢复 / 任一终态 / 新轮起点）。
    ///
    /// B198：阶段位与重试位**生命周期同源**，故同一入口一并清空。方法名沿用历史
    /// （6 处调用点语义完全一致），不做无收益的改名漂移。
    pub fn clear_provider_retry(&mut self) {
        self.provider_retry = None;
        self.provider_phase = None;
    }

    /// B216：把轮末过程摘要写进消息区一行（**持久信息**，与进行中的状态行分离）。
    ///
    /// 只在本轮确有起点锚（真实开轮）时写入：会话装载 / 历史重放没有锚点，不得凭空冒出
    /// 「本轮完成」。写入后 `take()` 锚点，同一轮的多条终态事件（`stop` → `completed`
    /// 竞态、重复终态回执）只留一行，不重复记账。
    pub fn push_settled_turn_summary(&mut self, outcome: SettledTurnOutcome) {
        let Some(started) = self.turn_started_at.take() else {
            return;
        };
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let line = settled_turn_summary(outcome, Some(elapsed_ms), self.tool_activity.call_count());
        self.messages.push(ChatMessage {
            role: MessageRole::System,
            content: line,
            timestamp_ms: now_epoch_ms(),
        });
        self.auto_scroll = true;
    }

    /// 向主会话时间线插入一条面向用户的后台任务系统条目（不进入人类排队队列）。
    /// 同时清空 `active_assistant_index`，确保下一跳助手正文落在该系统条目之后而非倒插前文。
    pub fn push_subagent_settled_notice(&mut self, text: impl Into<String>) {
        let content = text.into();
        if content.trim().is_empty() {
            return;
        }
        self.active_assistant_index = None;
        self.messages.push(ChatMessage {
            role: MessageRole::System,
            content,
            timestamp_ms: now_epoch_ms(),
        });
        self.auto_scroll = true;
    }

    /// PA-171 C1/C2：续轮停止的**纯状态迁移** —— 只写状态行与结构化原因，**不写消息区**。
    ///
    /// 为什么不再往 `messages` 补一行：轮末已由 [`Self::push_settled_turn_summary`] 给出
    /// 一行终态摘要（`本轮完成 · 用时 … · 工具 N 次` / `本轮失败 · 工具 N 次`），停止原因
    /// 紧跟其后就成了第二行——信息与摘要重复（「本轮在等你作答」正是屏幕上方的提问），
    /// 且把「目标已暂停」这个状态事实塞进对话流。可见性由三条既有通道承担：状态栏 goal 段
    /// （`◎` 续轮在跑 / `◌` 续轮未在跑）、`/goal` 面板的 `visible_line()`、`goal_rounds_stopped`
    /// 结构化日志。
    pub fn apply_goal_rounds_stopped(
        &mut self,
        reason: pony_agent_core::agent::goal::GoalRoundStopReason,
        status_line: String,
    ) {
        self.clear_switch_blocked_notice();
        if self.goal_state.as_ref().is_some_and(|goal| {
            matches!(
                goal.phase,
                crate::GoalPhase::Completed | crate::GoalPhase::Paused
            )
        }) {
            return;
        }
        self.status_text = status_line;
        self.goal_rounds_stopped = Some(reason);
    }

    /// wave-60 §C9：`turn:stop_requested` 驱动的**纯状态迁移** —— 只进入「正在停止…」。
    ///
    /// 不变量：
    /// - `is_streaming` **保持 `true`**：终态只能由 `turn:cancelled|completed|failed` 事件驱动；
    /// - 不写 `messages`：禁止在按键/请求路径本地伪造「已中断」类终态文案。
    pub fn apply_stop_requested(&mut self, turn_id: &str) {
        self.stopping_turn_id = Some(turn_id.to_string());
        // 请求目标即当前流式轮（goal 续轮会换 turn_id，以请求为准同步）。
        self.streaming_turn_id = Some(turn_id.to_string());
        self.status_text = "正在停止…".to_string();
    }

    /// wave-63 §T3：stopping 期间的按键反馈（**不静默吞**、也**不重复派发**停止请求）。
    ///
    /// 返回语义（调用约定）：
    /// - `true` ⇒ 当前**不在** stopping，调用方按原逻辑处理按键，且本调用**不改**任何文案；
    /// - `false` ⇒ 已在 stopping：只把状态提示换成「已请求停止，等待安全收口…」，调用方
    ///   **不得**再发 `stop_turn`、不得改写 `stopping_turn_id`、不得本地伪造终态
    ///   （终态只能由 `turn:cancelled` 事件驱动）。
    pub fn note_stopping_key(&mut self) -> bool {
        if self.stopping_turn_id.is_none() {
            return true;
        }
        self.status_text = STOPPING_KEY_HINT.to_string();
        false
    }

    /// wave-60 §C9：`turn:cancelled` 驱动的**纯状态迁移** —— 收口终态「已停止」。
    ///
    /// 语义：
    /// - 与在飞停止请求的 `turn_id` 不一致（陈旧事件）⇒ 忽略；
    /// - 无在飞停止请求时，只接受**当前流式轮**的终态：`turn_id` 与当前流式轮不等（旧轮终态
    ///   迟到）⇒ 忽略，绝不允许旧轮终态拆掉现行轮；
    /// - `stop_reason == Some("user")` ⇒ 「已停止（用户中断）」；其余（watchdog/parent/hook/legacy/None）
    ///   一律中性「已停止」，不得冒充用户主动停止；
    /// - **不**吞掉已流式正文、**不**追加本地伪造的终态消息。
    pub fn apply_stop_terminal(&mut self, turn_id: &str, stop_reason: Option<&str>) -> bool {
        match self.stopping_turn_id.as_deref() {
            // 在飞停止请求：只认同一轮。
            Some(stopping) if stopping != turn_id => return false,
            Some(_) => {}
            // 无在飞停止请求：只认当前流式轮（old-turn 终态不得拆新轮）。
            None => {
                if let Some(active) = self.streaming_turn_id.as_deref() {
                    if active != turn_id {
                        return false;
                    }
                }
            }
        }
        self.stopping_turn_id = None;
        self.streaming_turn_id = None;
        self.active_assistant_index = None;
        self.is_streaming = false;
        self.turn_lifecycle = super::BackgroundTurnLifecycle::Settled;
        // 终态不再渲染流式状态行：驻留态一律清空，避免下一轮首帧闪出旧工具文案。
        self.status_dwell.reset(); self.bots.card_detail_dwells.clear();
        // 等待窗口同属本轮瞬时态，终态必须退出（不得跨轮残留等待词）。
        self.upstream_idle.reset();
        self.clear_switch_blocked_notice();
        self.transition_runtime_mode(RuntimeMode::Ready);
        if stop_reason == Some("user") {
            self.settlement_wakeup = SettlementAutoWakePolicy::SuppressedAfterUserStop;
        }
        self.status_text = match stop_reason {
            Some("user") => "已停止（用户中断）".to_string(),
            _ => "已停止".to_string(),
        };
        // 非流式期的可见性走既有一致性通道（P-5 一次性提示，受 `should_render_status_notice` 门禁）。
        let notice = self.status_text.clone();
        self.set_status_notice(notice);
        true
    }

    /// F-12（C6 v2）：挂起时捕获本回合用户指令（一次性；无提交登记或轮次身份不符则保持 `None`）。
    ///
    /// 判据：
    /// - 只认 composer 提交时登记的 `pending_user_turn`（**不**从 `messages` 反查：goal 轮 /
    ///   Ask 续轮 / 审批续轮都不产生用户气泡，反查会把旧轮指令贴成「挂起前指令」）；
    /// - 且登记的 `turn_id` 必须与当前 `streaming_turn_id` 一致（迟到旧 sink 事件 / 轮次已切换
    ///   ⇒ 丢弃，绝不串轮）。
    pub fn capture_suspended_turn_context(&mut self) {
        let Some(pending) = self.pending_user_turn.take() else {
            return;
        };
        if self.streaming_turn_id.as_deref() != Some(pending.turn_id.as_str()) {
            return;
        }
        self.suspended_turn_context = Some(pending);
    }

    /// F-12（C6/C7）：审批续轮取用 —— 组合模型面正文并清空捕获（一次性消费）。
    ///
    /// 一次性是契约：不清空会让后续无关续轮重复注入旧指令（模型误以为用户说了两遍）。
    pub fn take_approval_resume_message(&mut self, prompt: &str) -> String {
        let context = self.suspended_turn_context.take();
        // C9：把本轮所携带的原始指令留痕 —— 续轮自身再次挂起时据此 re-seed（链式不丢）。
        if let Some(captured) = context.as_ref() {
            let instruction = captured.user_message.trim();
            if !instruction.is_empty() {
                self.resume_instruction = Some(instruction.to_string());
            }
        }
        // 诊断（该文件既有风格：`eprintln!` 落 tui-runtime.log）；绝不吞异常、绝不 panic。
        match context.as_ref() {
            Some(captured) => eprintln!(
                "[pony-tui] approval_resume_context: injected=true turn={} user_chars={}",
                captured.turn_id,
                captured.user_message.trim().chars().count()
            ),
            None => eprintln!(
                "[pony-tui] approval_resume_context: injected=false turn=- user_chars=0"
            ),
        }
        compose_approval_resume_message(context.as_ref(), prompt)
    }

    /// C9：续轮开跑前把「本轮所携带的原始用户指令」登记为自身 pending，供再次挂起时认领（链式挂起不丢）。
    pub fn seed_pending_after_resume(&mut self, turn_id: &str) {
        let Some(text) = self.resume_instruction.clone() else {
            return;
        };
        if text.trim().is_empty() {
            return;
        }
        self.pending_user_turn = Some(SuspendedTurnContext {
            turn_id: turn_id.to_string(),
            user_message: text,
        });
    }

    /// 契约 P-2：复位「会话作用域」状态（`/clear` 与 `/resume` 共用）。
    ///
    /// **不改 `session_id`**：切换会话由调用方负责（`/clear` 换新 id，`/resume` 用目标 id）。
    /// 复位面覆盖本轮/本会话的一切瞬时态：正文、流式标志、用量与上下文计量、计划/任务板/目标、
    /// 待决请求、滚动与补全索引、各选择器索引、一次性提示。
    pub fn reset_session_scope(&mut self) {
        self.turn_lifecycle = super::BackgroundTurnLifecycle::Idle;
        self.messages.clear();
        self.invalidate_render_cache();
        self.active_assistant_index = None;
        self.status_text = "Ready".to_string();
        self.is_streaming = false;
        self.turn_in_flight = false;
        self.turn_started_at = None;
        self.runtime_mode = RuntimeMode::Ready;
        self.turn_usage = None;
        self.harness_mode = None;
        self.total_input_tokens = 0;
        self.total_output_tokens = 0;
        self.total_cache_hit_tokens = 0;
        self.turn_cache_hit_tokens = 0;
        // P0：会话作用域复位 ⇒ 指标快照与会话台账同属会话瞬时态，必须清空
        //（否则跨会话残留旧轮/旧会话数字）。
        self.live_metrics = None;
        self.live_metrics_stale = false;
        self.session_usage.reset();
        self.last_context_tokens = 0;
        self.last_cache_hit_tokens = None;
        // B116：投影账本同属会话瞬时态（跨会话残留会把旧会话的表面增量叠到新会话上）。
        self.context_surface.reset();
        self.context_window_tokens = 0;
        self.plan_state = None;
        self.plan_panel_scroll = 0;
        self.plan_panel_max_scroll.set(0);
        self.task_board_state = None;
        // todo 快照同属会话作用域：`todo_write` 按 session_id 分区存储，切会话后必须重同步。
        self.todos_state = None;
        self.goal_state = None;
        // 后台作业快照、摘要计数与节流时间戳同属会话作用域：切会话后立即清零，
        // 防止 500ms 节流窗口内状态条与 Jobs 页签继续渲染上一会话的作业。
        self.jobs_state = None;
        self.job_detail = None;
        if self.mode == InteractionMode::JobDetail {
            self.mode = InteractionMode::Normal;
        }
        self.task_glance = TaskGlance::default();
        self.last_glance_sync = None;
        // 抽屉是会话作用域的瞬时视图：切走后旧会话的任务视图不得挂在头上。
        self.task_center = None;
        self.last_drawer_hit_map = None;
        // PA-172 §8 B2（遗留 #10）：续轮停止原因同属会话作用域 —— 不清会让新会话的横幅
        // 继续显示「已停止（…）」，把一个已经切走的会话的结论挂到新会话头上。
        self.goal_rounds_stopped = None;
        self.pending_request = None;
        self.scroll_offset = 0;
        self.max_scroll_offset = 0;
        self.effective_scroll_offset = 0;
        self.auto_scroll = true;
        // 滚动条交互态同属会话瞬时态：切走后旧轨道矩形与抓取偏移一律作废，
        // 否则新会话首帧前的鼠标拖动会按上一个会话的几何折算。
        self.last_scrollbar_rect = None;
        self.scrollbar_drag = None;
        self.selected_command_index = 0;
        self.spinner_tick = 0;
        self.selected_session_index = 0;
        self.splash_recent_selected = None;
        self.selected_provider_index = 0;
        self.selected_model_index = 0;
        self.selected_reasoning_effort_index = 0;
        self.status_notice = None;
        // C13：会话作用域复位 ⇒ 旧会话的排队消息必须一并清空。
        // 否则 `/clear` / `/resume` / 队友会话切换（均经本方法 + hydrate）后，上一条会话排的队
        // 会被自动派发进新会话（跨会话正文污染 + 与新会话 turn 交叠）。
        self.queued_user_messages.clear();
        // 契约 C4（R1）：延迟续轮队列同属会话作用域（不得把 A 会话续轮带进 B 会话）。
        self.deferred_resume_turns.clear();
        self.settlement_wakeup = SettlementAutoWakePolicy::Allowed;
        // C23：队列反馈文案同属会话作用域，复位时一并清空（否则「排队已满」会跨会话残留）。
        self.queue_notice = None;
        // wave-60 §C8/C9：会话作用域复位 ⇒ 停止请求态、当前流式轮与双击上膛一并失效。
        self.stopping_turn_id = None;
        self.streaming_turn_id = None;
        // F-12（INV-5）：挂起上下文是会话作用域的瞬时态 —— 不清会让上一会话/上一轮的
        // 原用户指令被下一次审批续轮张冠李戴地注入（跨会话错误归因）。
        self.suspended_turn_context = None;
        self.pending_user_turn = None;
        self.resume_instruction = None;
        // 状态行：工具活动与驻留文本同属会话作用域（跨会话不得残留旧工具文案）。
        self.tool_activity.reset();
        self.status_dwell.reset(); self.bots.card_detail_dwells.clear();
        // 等待窗口同属会话作用域（旧会话的等待窗口不得带进新会话）。
        self.upstream_idle.reset();
        // W3：花名册面板与"返回主会话"目标都绑定会话作用域，复位时一并清空
        //（调用方若需要保留 return_session_id，必须在 reset 之后再写入）。
        self.agent_roster_state = None;
        // 契约（抽屉历史回填 2.2）：历史快照是**上一个会话的落库 trace**，属会话作用域；
        // 切会话后不清会让新会话的抽屉继续展示旧会话的任务/子代理/作业（跨会话错挂）。
        // 复位后由 hydrate 用新会话的权威快照重新回填。
        self.history_snapshot = None;
        // ACP 委派快照同属会话作用域：切走后旧会话的在跑委派不得挂到新会话页签上。
        self.acp_delegates = Vec::new();
        // 子智能体运行快照同属会话作用域（同上）。
        self.subagent_runs = Vec::new();
        self.return_session_id = None;
        self.sub_session = None;
        // 会话作用域复位 ⇒ 布局缓存必须失效（/clear 与 /resume 共用本方法）。
        self.invalidate_render_cache();
    }

    /// 契约（修订11 步骤2）：显式失效布局缓存。
    ///
    /// 调用点：`/clear`、`/resume`（二者经 `reset_session_scope`）、`reset_session_scope` 本身、
    /// `UiEvent::Resized`（宽度变化会重建，但这里提前清空可避免「宽度相同但布局语义变了」的边角）。
    pub fn invalidate_render_cache(&mut self) {
        self.render_cache.cache_lines.clear();
        self.render_cache.cache_msg_count = usize::MAX;
        self.render_cache.cache_width = 0;
        self.render_cache.dirty_from = None;
        self.render_cache.stats = RenderCacheStats::default();
        self.render_cache.cache_copy_meta.clear();
        // 全量文本与缓存同源，必须一起失效（否则复制路径会拿到旧文本）。
        self.rendered_lines_text.clear();
        self.rendered_lines_meta.clear();
        self.last_drawer_hit_map = None;
        self.last_drawer_height = None;
    }

    /// 契约（修订11 步骤2）：当前帧的布局缓存统计（供测试/诊断）。
    pub fn render_cache_stats(&self) -> RenderCacheStats {
        self.render_cache.stats
    }

    /// 契约（修订11 步骤3）：按需重建「全量纯文本行」。
    ///
    /// 旧实现每帧把全部渲染行拼成纯文本（O(总行数) 字符串分配）；虚拟化后只在鼠标选区 /
    /// OSC52 复制这类**真实需要全量文本**的路径调用，渲染热路径不再付出这份成本。
    pub fn ensure_full_text(&mut self) {
        let width = self
            .last_chat_rect
            .map_or_else(|| usize::from(self.render_cache.cache_width), |rect| usize::from(rect.width));
        self.ensure_render_cache(width, self.spinner_tick);
        let mut text: Vec<String> = Vec::with_capacity(self.render_cache.stats.total_lines);
        let mut metas: Vec<LineCopyMeta> = Vec::with_capacity(self.render_cache.stats.total_lines);
        for (block_idx, block) in self.render_cache.cache_lines.iter().enumerate() {
            let block_metas = self.render_cache.cache_copy_meta.get(block_idx);
            for (line_idx, line) in block.iter().enumerate() {
                let raw = line
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<Vec<_>>()
                    .concat();
                let meta = block_metas
                    .and_then(|bm| bm.get(line_idx).copied())
                    .unwrap_or_else(|| {
                        LineCopyMeta::content(0, str_width(&raw), LineBreakKind::HardBreak)
                    });
                text.push(raw);
                metas.push(meta);
            }
        }
        self.rendered_lines_text = text;
        self.rendered_lines_meta = metas;
    }

    /// 标记从 `idx` 起的渲染缓存脏（`0..idx` 保持复用），用于非末尾消息原位更新或插入。
    pub(crate) fn mark_render_cache_dirty_from(&mut self, idx: usize) {
        self.render_cache.dirty_from = Some(
            self.render_cache
                .dirty_from
                .map_or(idx, |prev| prev.min(idx)),
        );
    }

    /// 契约（修订11 步骤2 + B1797654294417）：增量维护消息布局缓存（宽度/开关变化全量重建，追加/局部脏仅重排受影响后缀）。
    pub(crate) fn ensure_render_cache(&mut self, width: usize, spinner_tick: usize) {
        let message_count = self.messages.len();
        let width_u16 = u16::try_from(width).unwrap_or(u16::MAX);
        let old_count = self.render_cache.cache_lines.len();
        let must_full_rebuild = self.render_cache.cache_width != width_u16
            || self.render_cache.cache_msg_count != old_count
            || self.render_cache.cache_hide_process != self.hide_process
            || self.render_cache.cache_thinking_collapsed != self.thinking_collapsed
            || self.render_cache.cache_relaxed_spacing != self.relaxed_spacing
            || message_count < old_count
            || self.render_cache.cache_copy_meta.len() != old_count;

        let start_idx = if must_full_rebuild || message_count == 0 {
            self.render_cache.cache_width = width_u16;
            self.render_cache.cache_hide_process = self.hide_process;
            self.render_cache.cache_thinking_collapsed = self.thinking_collapsed;
            self.render_cache.cache_relaxed_spacing = self.relaxed_spacing;
            self.render_cache.cache_lines.clear();
            self.render_cache.cache_copy_meta.clear();
            0
        } else {
            let tail_start = if message_count > old_count {
                old_count.saturating_sub(1)
            } else {
                message_count - 1
            };
            let start = self
                .render_cache
                .dirty_from
                .map_or(tail_start, |df| df.min(tail_start))
                .min(message_count - 1);
            self.render_cache.cache_lines.truncate(start);
            self.render_cache.cache_copy_meta.truncate(start);
            start
        };
        self.render_cache.cache_msg_count = message_count;
        self.render_cache.dirty_from = None;

        if message_count == 0 {
            self.render_cache.stats = RenderCacheStats::default();
            return;
        }
        let prev_visible = self.render_cache.cache_lines[..start_idx]
            .iter()
            .enumerate()
            .rev()
            .find(|(_, block)| !block.is_empty());
        let mut has_preceding_lines = prev_visible.is_some();
        let (mut prev_role, mut prev_trailing_blanks) =
            prev_visible.map_or((None, 0), |(i, block)| {
                (Some(self.messages[i].role.clone()), trailing_blank_lines(block))
            });
        let mut rebuilt_lines = 0usize;
        for idx in start_idx..message_count {
            let message = &self.messages[idx];
            let rendered = message_lines_and_meta_with_ctx(
                message,
                width,
                &MessageRenderCtx {
                    prev_role: prev_role.clone(),
                    prev_trailing_blanks,
                    is_last: idx + 1 == message_count,
                    has_preceding_lines,
                    spinner_tick,
                    hide_process: self.hide_process,
                    thinking_collapsed: self.thinking_collapsed,
                    relaxed_spacing: self.relaxed_spacing,
                },
            );
            if !rendered.lines.is_empty() {
                has_preceding_lines = true;
                prev_role = Some(message.role.clone());
                prev_trailing_blanks = trailing_blank_lines(&rendered.lines);
            }
            rebuilt_lines += rendered.lines.len();
            self.render_cache.cache_lines.push(rendered.lines);
            self.render_cache.cache_copy_meta.push(rendered.metas);
        }
        self.render_cache.stats.rebuilt_messages = message_count - start_idx;
        self.render_cache.stats.reused_messages = start_idx;
        self.render_cache.stats.laid_out_lines = rebuilt_lines;
        self.render_cache.stats.total_lines = self
            .render_cache
            .cache_lines
            .iter()
            .map(Vec::len)
            .sum();
    }

    /// 契约 P-3：进入覆盖层（审批 / 问答等模态弹窗），把当前 mode 压栈。
    ///
    /// 重复进入同一层时不重复压栈（幂等）：否则同一弹窗被二次触发后，一次退出只会回到
    /// 被覆盖的同名层，UI 会卡在弹窗态出不来。
    pub fn begin_overlay(&mut self, overlay: InteractionMode) {
        if self.mode == overlay {
            return;
        }
        self.mode_stack.push(self.mode.clone());
        self.mode = overlay;
    }

    /// 契约 P-3：退出覆盖层，按栈回退（空栈 ⇒ `Normal`）。
    pub fn end_overlay(&mut self) {
        self.mode = self.mode_stack.pop().unwrap_or(InteractionMode::Normal);
        if self.mode == InteractionMode::AddingProvider {
            // 回退到「新增提供商」表单时必须清空 composer：否则用户此前输入/粘贴的 api_key
            // 会残留在输入缓冲，被当作普通消息发给模型（密钥外泄）。
            self.clear_input();
        }
    }

    pub fn runtime_status_display(&self) -> String {
        match &self.runtime_mode {
            RuntimeMode::Ready => "Ready".to_string(),
            RuntimeMode::Connecting => "准备就绪中...".to_string(),
            RuntimeMode::Thinking => "思考中...".to_string(),
            RuntimeMode::Responding => "生成中...".to_string(),
            RuntimeMode::ExecutingTool(name) => format!("执行: {name}..."),
            RuntimeMode::WaitingApproval => "等待确认中...".to_string(),
            RuntimeMode::Completed => "完成".to_string(),
            RuntimeMode::Failed(reason) => format!("失败: {reason}"),
        }
    }

    /// wave-39 R3：发送新消息前清空本轮 usage 回执（跨轮由累计字段承载）。
    ///
    /// 2026-11-28：本方法同时是**续轮停止原因的唯复位点**（见方法体末段）。任一轮次起点
    /// （用户提交 / Ask 作答 / 审批恢复 / goal 自动续轮）都经此，故「上一轮那句停止原因」
    /// 在这里一次性作废，不需要每个开轮入口各自复制一行。
    pub fn begin_turn_usage(&mut self) {
        self.turn_usage = None;
        self.turn_cache_hit_tokens = 0;
        // P0/P1：新轮开始**不清空**快照，只标 stale —— 轮首整行指标消失会造成视觉抖动，
        // 且上一轮末值是有信息量的参考；会话台账在此结算上一轮（`↓out` 继续累计）。
        // 新快照到达（`apply_live_metrics`）即复位 stale。
        self.turn_lifecycle = super::BackgroundTurnLifecycle::Streaming;
        self.session_usage.begin_turn();
        self.live_metrics_stale = true;
        // 契约 C4a：`turn:started` 是本轮起点（用户提交 / Ask 回填 / 审批恢复 / goal 续轮都经此），
        // 上一轮的思考块在此封口，本轮思考增量必须新起一块，不得续写进去。
        self.reasoning_turn_closed = true;
        self.active_assistant_index = None;
        // 状态行：轮内工具活动与可见文本同属轮次作用域（跨轮不得残留计数 / 旧工具文案）。
        self.tool_activity.reset();
        self.status_dwell.reset(); self.bots.card_detail_dwells.remove("lead");
        // 本轮开始的唯一复位点（含 goal 自动续轮等绕过派发点的入口）⇒
        // 上一轮的等待窗口立即失效，本轮要等到真实的 `calling_model` 事件才重新点亮。
        self.upstream_idle.reset();
        // PA-171 C1-T4（2026-11-28 修正）：续轮停止原因同属**轮次**作用域 —— 任一轮次起点都
        // 意味着「上一轮那句停止原因」不再成立（新一轮已经开跑）。
        //
        // 为什么必须收在这里：旧实现只在「用户提交消息」与「goal 自动起轮」两处置空，
        // 而 Ask 作答与审批恢复走的是 `UiEvent::AskResumeTurn` / `ApprovalResumeTurn` 分支，
        // 两者都不经那两处 ⇒ 作答后面板仍挂着「暂停中，等你作答」，与「已经重新开跑」
        // 的事实互相打脸（底栏图标也还停在 `◌` 续轮未在跑）。
        self.goal_rounds_stopped = None;
    }

    /// 轮次终态（完成 / 失败）共用的流式与瞬时槽位收口复位。
    pub(crate) fn finish_streaming_turn(&mut self) {
        self.is_streaming = false;
        self.turn_lifecycle = super::BackgroundTurnLifecycle::Settled;
        self.stopping_turn_id = None;
        self.streaming_turn_id = None;
        self.active_assistant_index = None;
        self.suspended_turn_context = None;
        self.pending_user_turn = None;
        self.resume_instruction = None;
        self.clear_provider_retry();
        self.status_dwell.reset(); self.bots.card_detail_dwells.remove("lead");
        self.upstream_idle.reset();
        self.clear_switch_blocked_notice();
    }

    /// 轮次结束或停止后精准清理「本轮进行中不可切换会话」提示，避免过时提示残留到终态，
    /// 同时保留其它无关的队列提示（如「已加入队列」）。
    pub(crate) fn clear_switch_blocked_notice(&mut self) {
        if matches!(
            self.queue_notice.as_ref(),
            Some((text, _)) if text == SUB_SESSION_SWITCH_BLOCKED_NOTICE
        ) {
            self.queue_notice = None;
        }
        if matches!(
            self.status_notice.as_ref(),
            Some((text, _)) if text == SUB_SESSION_SWITCH_BLOCKED_NOTICE
        ) {
            self.status_notice = None;
        }
    }

    /// P0：应用一条指标结算快照（`TurnStreamEvent.metrics` → `UiEvent::StreamMetrics`）。
    ///
    /// 快照是唯一来源：本方法**不**做任何二次换算（I6），只保存；渲染期按字段直出。
    pub fn apply_live_metrics(&mut self, metrics: TurnMetricsSnapshot) {
        // P0：会话台账吸收本轮的**轮级 Σ**（幂等覆盖，多跳不重复累加）。
        self.session_usage
            .set_turn(turn_usage_totals_from_snapshot(&metrics));
        // B116：上下文投影的采样锚点 = 本次结算的 prompt 侧压力（协议归一优先）。
        // 采样必须与快照同一帧：采样值来自这次请求，锚点取此刻的请求表面累计。
        if let Some(pressure) = metrics.context_input_tokens.or(metrics.input_tokens) {
            self.context_surface.note_sample(pressure);
        }
        self.live_metrics = Some(metrics);
        self.live_metrics_stale = false;
    }

    /// wave-39 R3 / wave-41 S1：输入 token 与上下文按单次调用口径（ADR 0035 S1），
    /// `total_input_tokens` 表达当前上下文占用（不跨轮跨跳累加）；
    /// 输出 token 与累计缓存命中维持跨轮会话累计（幂等覆盖本轮增量）；
    /// `turn_cache_hit_tokens` 记录单轮缓存命中，用于单轮缓存率。
    pub fn apply_turn_usage(&mut self, input: u64, output: u64, cache_hit: u64, total: u64) {
        if let Some((_prev_input, prev_output, prev_cache, _prev_total)) = self.turn_usage {
            self.total_output_tokens = self.total_output_tokens.saturating_sub(prev_output);
            self.total_cache_hit_tokens = self.total_cache_hit_tokens.saturating_sub(prev_cache);
        }
        self.total_input_tokens = input;
        self.total_output_tokens = self.total_output_tokens.saturating_add(output);
        self.total_cache_hit_tokens = self.total_cache_hit_tokens.saturating_add(cache_hit);
        self.turn_cache_hit_tokens = cache_hit;
        self.last_context_tokens = input;
        self.last_cache_hit_tokens = Some(cache_hit);
        // B116：legacy 事件路径（无 metrics 快照，I7）时由 usage 回执承担采样；
        // 有快照时采样已在 `apply_live_metrics` 完成（协议归一值优先），此处不得覆盖
        // ——否则会把归一前的裸 `input_tokens` 盖回去，读数在两种量纲间抖动。
        if self.live_metrics.is_none() {
            self.context_surface.note_sample(input);
        }
        self.turn_usage = Some((input, output, cache_hit, total));
    }
    pub fn start_add_provider(&mut self) {
        self.mode = InteractionMode::AddingProvider;
        self.add_provider_step = AddingProviderStep::Name;
        self.add_provider_form = AddProviderForm::default();
        self.input_buffer.clear();
        self.collapsed_pastes.clear();
        self.mention_spans.clear();
        self.mention_popup.clear();
        self.input_cursor = 0;
        self.input_desired_col = None;
    }

    pub fn cancel_add_provider(&mut self) {
        self.mode = InteractionMode::Normal;
        self.add_provider_step = AddingProviderStep::Name;
        self.add_provider_form = AddProviderForm::default();
        self.input_buffer.clear();
        self.collapsed_pastes.clear();
        self.mention_spans.clear();
        self.mention_popup.clear();
        self.input_cursor = 0;
        self.input_desired_col = None;
    }

    pub fn add_provider_input(&mut self, text: &str) {
        match self.add_provider_step {
            AddingProviderStep::Name => {
                self.add_provider_form.name = text.to_string();
            }
            AddingProviderStep::BaseUrl => {
                self.add_provider_form.base_url = text.to_string();
            }
            AddingProviderStep::ApiKey => {
                let trimmed = text.trim();
                self.add_provider_form.api_key = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
            }
            AddingProviderStep::Commit => {}
        }
    }

    pub fn advance_add_provider_step(&mut self) -> Result<(), &'static str> {
        match self.add_provider_step {
            AddingProviderStep::Name => {
                if self.add_provider_form.name.trim().is_empty() {
                    return Err("Provider 名称不能为空");
                }
                self.add_provider_step = AddingProviderStep::BaseUrl;
                Ok(())
            }
            AddingProviderStep::BaseUrl => {
                let url = self.add_provider_form.base_url.trim();
                if url.is_empty() {
                    return Err("Base URL 不能为空");
                }
                if !url.starts_with("http://") && !url.starts_with("https://") {
                    return Err("Base URL 必须是以 http:// 或 https:// 开头的合法地址");
                }
                self.add_provider_step = AddingProviderStep::ApiKey;
                Ok(())
            }
            AddingProviderStep::ApiKey => {
                self.add_provider_step = AddingProviderStep::Commit;
                Ok(())
            }
            AddingProviderStep::Commit => Ok(()),
        }
    }

    pub fn finalize_add_provider(&mut self) -> Option<AddProviderPayload> {
        let name = self.add_provider_form.name.trim().to_string();
        let base_url = self.add_provider_form.base_url.trim().to_string();
        if name.is_empty() || base_url.is_empty() {
            return None;
        }
        let id = name
            .to_lowercase()
            .replace(|c: char| !c.is_alphanumeric(), "-")
            .trim_matches('-')
            .to_string();
        let final_id = if id.is_empty() {
            format!("provider-{}", &uuid::Uuid::new_v4().to_string()[..6])
        } else {
            id
        };

        let payload = AddProviderPayload {
            id: final_id,
            name,
            protocol: "openai".to_string(),
            base_url,
            api_key: self.add_provider_form.api_key.clone(),
        };

        self.mode = InteractionMode::Normal;
        self.add_provider_step = AddingProviderStep::Name;
        self.add_provider_form = AddProviderForm::default();
        Some(payload)
    }

    pub fn open_provider_selector(&mut self, list: Vec<ProviderItem>) {
        self.provider_list = list;
        self.selected_provider_index = 0;
        self.mode = InteractionMode::SelectingProvider;
    }

    pub fn cancel_provider_selector(&mut self) {
        self.mode = InteractionMode::Normal;
        self.provider_list.clear();
    }

    pub fn next_provider(&mut self) {
        if !self.provider_list.is_empty() && self.selected_provider_index + 1 < self.provider_list.len() {
            self.selected_provider_index += 1;
        }
    }

    pub fn prev_provider(&mut self) {
        if self.selected_provider_index > 0 {
            self.selected_provider_index -= 1;
        }
    }

    pub fn delete_current_provider(&mut self) -> Result<String, &'static str> {
        if self.provider_list.is_empty() {
            return Err("当前列表无提供商");
        }
        if self.selected_provider_index >= self.provider_list.len() {
            return Err("选择项无效");
        }
        let target = self.provider_list[self.selected_provider_index].clone();
        if target.id == "ponyllm" {
            return Err("内置提供商 [ponyllm] 不可删除");
        }

        let registry = self.registry_store();
        let mut view = registry.load_view();
        view.providers.retain(|p| p.id != target.id);

        if self.current_provider_id == target.id {
            let next_id = view
                .providers
                .first()
                .map_or_else(|| "ponyllm".to_string(), |p| p.id.clone());
            self.current_provider_id.clone_from(&next_id);
            view.selected_provider_id = Some(next_id);
        }

        if let Err(_e) = registry.save_view(view.clone()) {
            return Err("保存注册表失败");
        }

        self.provider_list.remove(self.selected_provider_index);
        if self.selected_provider_index >= self.provider_list.len() && !self.provider_list.is_empty() {
            self.selected_provider_index = self.provider_list.len() - 1;
        }

        Ok(format!("已删除提供商 · {}", target.name))
    }

    pub fn select_current_provider(&mut self) -> Option<ProviderItem> {
        if !self.provider_list.is_empty() && self.selected_provider_index < self.provider_list.len() {
            let selected = self.provider_list[self.selected_provider_index].clone();
            self.current_provider_id.clone_from(&selected.id);
            let registry = self.registry_store();
            let mut view = registry.load_view();
            view.selected_provider_id = Some(selected.id.clone());
            match registry.save_view(view) {
                Ok(_) => self.set_status_notice(format!("已切换提供商 · {}", selected.name)),
                Err(error) => {
                    self.set_status_notice(format!("提供商切换保存失败: {error}"));
                }
            }
            // 选择完成后收起选择器（与 cancel_provider_selector 同语义）。
            // 回归来源：22241e9 重构丢失该复位 ⇒ 选中 provider 后菜单不关闭，
            // tui_acceptance::test_provider_selector_state_logic 因此变红。
            self.provider_list.clear();
            self.mode = InteractionMode::Normal;
            Some(selected)
        } else {
            None
        }
    }

    /// 底面行右槽的思考档位标签：直接输出 provider 契约里的英文档位（`low`/`medium`/`high`/`max`），
    /// 不再包一层「思考:<中文>」——底面行是常驻窄行，短标签优先（ADR 0078 决策 6 修订）。
    pub fn reasoning_effort_label(&self) -> &'static str {
        match self.reasoning_effort {
            None => "default",
            Some(ProviderReasoningEffort::Low) => "low",
            Some(ProviderReasoningEffort::Medium) => "medium",
            Some(ProviderReasoningEffort::High) => "high",
            Some(ProviderReasoningEffort::Max) => "max",
        }
    }

    pub fn reasoning_effort_display(&self) -> String {
        match self.reasoning_effort {
            None => "默认 (Default)".to_string(),
            Some(ProviderReasoningEffort::Low) => "低 · low".to_string(),
            Some(ProviderReasoningEffort::Medium) => "中 · medium".to_string(),
            Some(ProviderReasoningEffort::High) => "高 · high".to_string(),
            Some(ProviderReasoningEffort::Max) => "极高 · max".to_string(),
        }
    }

    pub fn cycle_reasoning_effort(&mut self) -> Option<ProviderReasoningEffort> {
        let current_pos = REASONING_EFFORT_OPTIONS
            .iter()
            .position(|(eff, _, _)| *eff == self.reasoning_effort)
            .unwrap_or(0);
        let next_pos = (current_pos + 1) % REASONING_EFFORT_OPTIONS.len();
        let (next_effort, name, _) = &REASONING_EFFORT_OPTIONS[next_pos];
        self.reasoning_effort = *next_effort;
        self.selected_reasoning_effort_index = next_pos;
        self.set_status_notice(format!("已切换思考强度: {name}"));
        self.reasoning_effort
    }

    pub fn open_reasoning_effort_selector(&mut self) {
        let pos = REASONING_EFFORT_OPTIONS
            .iter()
            .position(|(eff, _, _)| *eff == self.reasoning_effort)
            .unwrap_or(0);
        self.selected_reasoning_effort_index = pos;
        self.mode = InteractionMode::SelectingReasoningEffort;
    }

    /// 契约 C11/C12：显示与权限偏好加载点（`run_tui` 启动时调用；让渲染缓存整体失效）。
    pub fn apply_tui_preferences(&mut self, prefs: &TuiPreferences) {
        self.hide_process = prefs.hide_process;
        self.thinking_collapsed = prefs.thinking_collapsed;
        self.relaxed_spacing = prefs.relaxed_spacing;
        self.permission_mode = prefs.default_permission_mode;
        self.invalidate_render_cache();
    }

    /// 轮转切换权限级别：WorkspaceWrite → FullAccess → ReadOnly → WorkspaceWrite。
    pub fn rotate_permission_mode(&mut self) -> PermissionMode {
        let next = match self.permission_mode {
            PermissionMode::WorkspaceWrite => PermissionMode::FullAccess,
            PermissionMode::FullAccess => PermissionMode::ReadOnly,
            PermissionMode::ReadOnly => PermissionMode::WorkspaceWrite,
        };
        self.permission_mode = next;
        next
    }

    /// 显式设置权限级别。
    pub fn set_permission_mode(&mut self, mode: PermissionMode) {
        self.permission_mode = mode;
    }

    /// 权限模式的中文显示标签。
    pub fn permission_mode_label(&self) -> &'static str {
        match self.permission_mode {
            PermissionMode::ReadOnly => "规划",
            PermissionMode::WorkspaceWrite => "审批",
            PermissionMode::FullAccess => "自动",
        }
    }

    /// 契约 C8：只改内存（写盘由事件循环负责），并让历史按新口径整体重排。
    #[expect(clippy::fn_params_excessive_bools, reason = "保持既有状态切换接口")]
    pub fn set_hide_process(&mut self, value: bool) {
        if self.hide_process != value {
            self.hide_process = value;
            self.invalidate_render_cache();
            // 历史整体重排 ⇒ 非增量变化，禁止阻尼跟随逐帧追赶（否则表现为「从头滚到底」）。
            self.snap_to_bottom_if_following();
        }
    }

    /// 契约 C8：隐藏思考开关（同上，只改内存）。
    #[expect(clippy::fn_params_excessive_bools, reason = "保持既有状态切换接口")]
    pub fn set_thinking_collapsed(&mut self, value: bool) {
        if self.thinking_collapsed != value {
            self.thinking_collapsed = value;
            self.invalidate_render_cache();
            // 隐藏/显示同样整体重排行数 ⇒ 同口径瞬时贴底。
            self.snap_to_bottom_if_following();
        }
    }

    /// 宽松行距开关（`/settings` 唯一入口，同上：只改内存，写盘由事件循环负责），
    /// 返回切换后的值。
    ///
    /// 只提供 `toggle` 不提供 `set_*(bool)`：bool 形参在调用点不可读，且本仓 clippy
    /// 口径 `fn_params_excessive_bools` 阈值为 0（新增即判红，见 `.meta/lints/clippy.toml`）。
    /// 启动时的偏好应用走 [`Self::apply_tui_preferences`]，无需 setter。
    pub fn toggle_relaxed_spacing(&mut self) -> bool {
        self.relaxed_spacing = !self.relaxed_spacing;
        self.invalidate_render_cache();
        // 行距变化整体重排行数 ⇒ 同口径瞬时贴底。
        self.snap_to_bottom_if_following();
        self.relaxed_spacing
    }

    /// 契约 C12：`Ctrl+O` 快捷开关，返回切换后的值。
    pub fn toggle_hide_process(&mut self) -> bool {
        self.set_hide_process(!self.hide_process);
        self.hide_process
    }

    /// 契约 C6：打开 `/settings` 面板（只读快照，流式期同样允许）。
    pub fn open_settings(&mut self) {
        self.mode = InteractionMode::Settings;
        let last = self.settings_rows().len().saturating_sub(1);
        self.settings_selected_index = self.settings_selected_index.min(last);
    }

    /// 契约 C7：关闭面板回到普通输入态。
    pub fn close_settings(&mut self) {
        self.mode = InteractionMode::Normal;
    }

    /// 契约 C7：面板行（固定顺序，`(key, label, enabled, desc)`）。
    ///
    /// 单一行表即「设置项清单」真值：渲染、选中下标钳制、切换动作都从它派生，
    /// 新增设置项时只需在这里加一行并补 `toggle_selected_setting` 的分支。
    pub fn settings_rows(&self) -> Vec<(&'static str, &'static str, bool, &'static str)> {
        vec![
            (
                "hide_process",
                "隐藏 Agent 过程",
                self.hide_process,
                "轮次间只保留状态消息（思考与工具调用全部隐藏）",
            ),
            (
                "thinking_collapsed",
                "隐藏思考",
                self.thinking_collapsed,
                "思考块不显示（原文仍保留在会话历史）",
            ),
            (
                "relaxed_spacing",
                "宽松行距",
                self.relaxed_spacing,
                "段落与标题前后留白加厚 1 行（正文行内保持紧凑）",
            ),
            (
                "default_permission_mode",
                "默认权限模式",
                self.permission_mode != PermissionMode::ReadOnly,
                "设置启动时的默认协作模式（审批/自动/规划）",
            ),
        ]
    }

    /// 契约 C7：↑↓ 移动选中项（首尾不环绕）。
    pub fn move_settings_selection(&mut self, delta: i32) {
        let last = i64::try_from(self.settings_rows().len().saturating_sub(1)).unwrap_or(i64::MAX);
        let cur = i64::try_from(self.settings_selected_index).unwrap_or(i64::MAX);
        let next = cur.saturating_add(i64::from(delta));
        self.settings_selected_index = usize::try_from(next.clamp(0, last)).unwrap_or(0);
    }

    /// 契约 C8：切换选中项，返回 `(key, 新值)`。面板与快捷键共写同一字段。
    pub fn toggle_selected_setting(&mut self) -> Option<(&'static str, bool)> {
        let key = self
            .settings_rows()
            .get(self.settings_selected_index)
            .map(|row| row.0)?;
        match key {
            "hide_process" => {
                self.set_hide_process(!self.hide_process);
                Some(("hide_process", self.hide_process))
            }
            "thinking_collapsed" => {
                self.set_thinking_collapsed(!self.thinking_collapsed);
                Some(("thinking_collapsed", self.thinking_collapsed))
            }
            "relaxed_spacing" => {
                self.toggle_relaxed_spacing();
                Some(("relaxed_spacing", self.relaxed_spacing))
            }
            "default_permission_mode" => {
                let next = self.rotate_permission_mode();
                Some(("default_permission_mode", next != PermissionMode::ReadOnly))
            }
            _ => None,
        }
    }

    /// 契约 C7：`/settings` 面板的**唯一按键入口**（纯状态机：不读终端、不写盘）。
    ///
    /// 返回值：切换类按键（`Space`/`Enter`）⇒ `Some((key, 新值))`，由事件循环负责落盘；
    /// 其余一律 `None`。面板态下所有按键都视为被面板吸收 —— 事件循环据此 `continue`，
    /// 因此 `j`/`k` 与任意字符键都不会漏进 Composer（这是「面板打开时打字不污染输入框」的
    /// 可测接缝：把分支从事件循环搬到这里，测试无需真实终端即可断言）。
    pub fn handle_settings_key(&mut self, code: KeyCode) -> Option<(&'static str, bool)> {
        match code {
            KeyCode::Esc | KeyCode::Char('q') => self.close_settings(),
            KeyCode::Up | KeyCode::Char('k') => self.move_settings_selection(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_settings_selection(1),
            KeyCode::Enter | KeyCode::Char(' ') => {
                if let Some((key_name, enabled)) = self.toggle_selected_setting() {
                    let notice = match key_name {
                        "hide_process" => format!(
                            "隐藏 Agent 过程：{}",
                            if enabled { "已开启" } else { "已关闭" }
                        ),
                        "thinking_collapsed" => format!(
                            "隐藏思考：{}",
                            if enabled { "已开启" } else { "已关闭" }
                        ),
                        "relaxed_spacing" => format!(
                            "宽松行距：{}",
                            if enabled { "已开启" } else { "已关闭" }
                        ),
                        "default_permission_mode" => format!(
                            "默认权限模式已切换为: {}",
                            self.permission_mode_label()
                        ),
                        _ => String::new(),
                    };
                    self.set_status_notice(notice);
                    return Some((key_name, enabled));
                }
            }
            _ => {}
        }
        None
    }

    pub fn cancel_reasoning_effort_selector(&mut self) {
        self.mode = InteractionMode::Normal;
    }

    pub fn next_reasoning_effort(&mut self) {
        if self.selected_reasoning_effort_index + 1 < REASONING_EFFORT_OPTIONS.len() {
            self.selected_reasoning_effort_index += 1;
        }
    }

    pub fn prev_reasoning_effort(&mut self) {
        if self.selected_reasoning_effort_index > 0 {
            self.selected_reasoning_effort_index -= 1;
        }
    }

    pub fn select_current_reasoning_effort(&mut self) {
        if self.selected_reasoning_effort_index < REASONING_EFFORT_OPTIONS.len() {
            let (eff, name, _) = &REASONING_EFFORT_OPTIONS[self.selected_reasoning_effort_index];
            self.reasoning_effort = *eff;
            self.set_status_notice(format!("已切换思考强度: {name}"));
        }
        self.mode = InteractionMode::Normal;
    }

    pub fn open_session_selector(&mut self, list: Vec<SessionItem>) {
        self.session_list = list;
        self.selected_session_index = 0;
        self.mode = InteractionMode::SelectingSession;
    }

    pub fn cancel_session_selector(&mut self) {
        self.mode = InteractionMode::Normal;
        self.session_list.clear();
        // A1：关闭面板即回到「默认隐藏归档 / 只看本区」，下次 `/resume` 不会沿用上一次的显示态。
        self.reset_session_selector_view();
    }

    /// 契约 C6/C7：把 `/resume` 面板的视图位复位为默认（隐藏归档 + 只看当前工作区）。
    ///
    /// 单一收口：`/resume` 打开与面板关闭共用，避免两处各写一遍而漂移。
    pub fn reset_session_selector_view(&mut self) {
        self.show_archived_sessions = false;
        self.show_all_workspace_sessions = false;
    }

    // ── 进阶交互模式切换与状态桩函数 ──

    pub fn start_permission_approval(&mut self, request: PermissionRequest) {
        self.permission_state = Some(PermissionState::new(request));
        // 契约 P-3：审批弹窗是覆盖层，退出时按栈回退（不强行清成 Normal）。
        self.begin_overlay(InteractionMode::PermissionApproval);
    }

    pub fn cancel_permission_approval(&mut self) {
        self.permission_state = None;
        self.end_overlay();
    }

    pub fn start_ask_user(&mut self, request_id: String, questions: Vec<AskUserQuestion>) {
        self.ask_user_state = Some(AskUserState::new(request_id, questions));
        // 契约 P-3：问答弹窗同为覆盖层。
        self.begin_overlay(InteractionMode::AskUserQuestion);
    }

    pub fn cancel_ask_user(&mut self) {
        self.ask_user_state = None;
        self.end_overlay();
    }

    /// 切换 **Plan 模式覆盖层**（`InteractionMode::PlanMode`，纯视图层）。
    ///
    /// 注意：真正的 Plan 模式开关在控制面（`/plan` / `/plan off` → `plan_mode_set`），
    /// 这里只决定是否把方案正文以覆盖层铺开——两者刻意解耦，避免「关掉覆盖层」
    /// 被误读成「退出 Plan 模式」。
    pub fn toggle_plan_mode(&mut self) {
        self.mode = if self.mode == InteractionMode::PlanMode {
            InteractionMode::Normal
        } else {
            self.plan_panel_scroll = 0;
            InteractionMode::PlanMode
        };
    }

    pub fn scroll_plan_panel_up(&mut self, lines: usize) {
        let max_scroll = self.plan_panel_max_scroll.get();
        self.plan_panel_scroll = self.plan_panel_scroll.min(max_scroll).saturating_sub(lines);
    }

    pub fn scroll_plan_panel_down(&mut self, lines: usize) {
        let max_scroll = self.plan_panel_max_scroll.get();
        self.plan_panel_scroll = self.plan_panel_scroll.saturating_add(lines).min(max_scroll);
    }

    pub fn scroll_plan_panel_top(&mut self) {
        self.plan_panel_scroll = 0;
    }

    pub fn scroll_plan_panel_bottom(&mut self) {
        self.plan_panel_scroll = self.plan_panel_max_scroll.get();
    }

    /// Ctrl+T：任务抽屉开关（非模态覆盖层，不改 `mode`）。
    ///
    /// 打开时顺带刷一次花名册：抽屉的 Agents 页签与状态条摘要都读这份进程内快照。
    pub fn toggle_task_center(&mut self) {
        if self.task_center.is_some() {
            self.close_task_center();
        } else {
            self.last_drawer_hit_map = None;
            self.refresh_agent_roster();
            self.task_center = Some(task_center::TaskCenterState::new());
        }
    }

    pub fn close_task_center(&mut self) {
        self.task_center = None;
        self.last_drawer_hit_map = None;
    }

    pub fn toggle_task_board(&mut self) {
        // 面板是**覆盖层**，不是模式替换：走 `begin_overlay`/`end_overlay` 记录并恢复进入前的模式。
        // 旧实现直接写 `mode = TaskBoard|Normal` ⇒ 从 PlanMode 打开看板再关闭会静默丢失 PlanMode
        //（plan_state 残留、界面回 Normal）。
        if self.mode == InteractionMode::TaskBoard {
            self.end_overlay();
        } else {
            self.begin_overlay(InteractionMode::TaskBoard);
        }
    }

    /// W3：`/agents` 切换（面板内再按 `/agents` 等价于关闭）。
    pub fn toggle_agent_roster(&mut self) {
        if self.mode == InteractionMode::AgentRoster {
            self.close_agent_roster();
        } else {
            self.refresh_agent_roster();
            self.mode = InteractionMode::AgentRoster;
        }
    }

    /// W3：关闭花名册（Esc / 再次切换）；**不清** `return_session_id`（返回目标与会话绑定）。
    pub fn close_agent_roster(&mut self) {
        self.agent_roster_state = None;
        if self.mode == InteractionMode::AgentRoster {
            self.mode = InteractionMode::Normal;
        }
    }

    /// W3：当前花名册选中项的 target（无面板/空表 ⇒ `None`）。
    pub fn selected_agent_target(&self) -> Option<String> {
        self.agent_roster_state
            .as_ref()
            .and_then(|roster| roster.selected_entry())
            .map(|entry| entry.target.clone())
    }

    fn set_plan_state_resetting_scroll(&mut self, plan: Option<PlanModeState>) {
        let changed = match (&self.plan_state, &plan) {
            (Some(old), Some(new)) => old.revision != new.revision || old.plan != new.plan,
            (None, None) => false,
            _ => true,
        };
        self.plan_state = plan;
        if changed {
            self.plan_panel_scroll = 0;
            self.plan_panel_max_scroll.set(0);
        }
    }

    pub fn update_plan(&mut self, plan: PlanModeState) {
        self.set_plan_state_resetting_scroll(Some(plan));
    }

    /// 用控制面投影刷新 Plan 模式状态；无状态（未激活且无方案）时清空。
    pub fn update_plan_from_projection(&mut self, value: &serde_json::Value) {
        self.set_plan_state_resetting_scroll(PlanModeState::from_projection(value));
    }

    pub fn update_task_board(&mut self, tasks: Vec<TuiTask>) {
        if let Some(ref mut board) = self.task_board_state {
            board.tasks = tasks;
        } else {
            self.task_board_state = Some(TaskBoardState::new(tasks));
        }
    }

    pub fn set_goal(&mut self, goal: TuiGoal) {
        let prev_id_changed = self
            .goal_state
            .as_ref()
            .is_some_and(|prev| prev.id != goal.id);
        let resumed_to_active = goal.phase == crate::GoalPhase::Active
            && self
                .goal_state
                .as_ref()
                .is_some_and(|prev| prev.phase != crate::GoalPhase::Active);
        if matches!(
            goal.phase,
            crate::GoalPhase::Completed | crate::GoalPhase::Paused
        ) || prev_id_changed
            || resumed_to_active
        {
            self.goal_rounds_stopped = None;
        }
        self.goal_state = Some(goal);
    }

    /// C-6：清除 goal 横幅（`/goal clear` 之后必须立刻消失）。
    ///
    /// 与 `active_goal_for_session` 同源：core 已删记录，UI 不得残留「已清除的目标」。
    pub fn clear_goal_banner(&mut self) {
        self.goal_state = None;
        self.goal_rounds_stopped = None;
    }

    pub fn next_session(&mut self) {
        if !self.session_list.is_empty() && self.selected_session_index + 1 < self.session_list.len() {
            self.selected_session_index += 1;
        }
    }

    pub fn prev_session(&mut self) {
        if self.selected_session_index > 0 {
            self.selected_session_index -= 1;
        }
    }

    pub fn matching_commands(&self) -> Vec<(&'static str, &'static str)> {
        if self.input_buffer.starts_with('/') {
            let filter = self.input_buffer.to_lowercase();
            // 契约 C-6：必须返回全部匹配命令，行数上限由渲染侧按窗口可用行数裁定。
            // 精确匹配优先置顶（例如输入 `/mode` 时 `/mode` 排在 `/models` 之前，避免回车被前缀补全劫持）。
            let mut matched: Vec<(&'static str, &'static str)> = AVAILABLE_COMMANDS
                .iter()
                .copied()
                .filter(|(cmd, _)| cmd.to_lowercase().starts_with(&filter))
                .collect();
            matched.sort_by_key(|(cmd, _)| usize::from(!cmd.eq_ignore_ascii_case(&filter)));
            matched
        } else {
            Vec::new()
        }
    }
    pub fn scroll_up(&mut self, delta: u32) {
        if self.auto_scroll {
            // 如果之前处于自动贴底，第一次上翻时从当前最大偏移量开始扣减
            self.auto_scroll = false;
        }
        self.scroll_offset = self.scroll_offset.saturating_sub(delta);
    }

    pub fn scroll_down(&mut self, delta: u32, max_offset: u32) {
        let next = self.scroll_offset.saturating_add(delta);
        if next >= max_offset {
            self.scroll_offset = max_offset;
            self.auto_scroll = true; // 滚到底部时恢复自动贴底跟踪
        } else {
            self.scroll_offset = next;
        }
    }

    /// End：直接回到最新消息并恢复自动贴底。
    pub fn scroll_to_bottom(&mut self) {
        self.scroll_offset = self.max_scroll_offset;
        self.auto_scroll = true;
    }

    /// 内容**整体重排**后的贴底吸附：仍在自动贴底跟踪时，本帧即落到底部。
    ///
    /// 阻尼跟随（`ui()` 每帧最多推进 3 行）只服务于**增量**追加（流式新行 / 状态行下移）；
    /// 可见性翻转（`Ctrl+O`、`/settings` 的 `hide_process` / `thinking_collapsed`）会让历史
    /// 整体重排、`max_scroll_offset` 一次性跃增，复用阻尼就表现为「从顶部逐帧滚到底」的动画
    /// （用户报告的缺陷）。这里写「末尾哨兵」`u32::MAX`：本帧渲染会把它钳制到当帧真实的
    /// `max_scroll_offset`（与 `/resume` 恢复同一写法），因此**非增量**场景当帧贴底。
    ///
    /// 用户手动上翻（`auto_scroll == false`）时不动偏移：开关不得把阅读位置强行拉回底部。
    pub fn snap_to_bottom_if_following(&mut self) {
        if self.auto_scroll {
            self.scroll_offset = u32::MAX;
        }
    }
}

/// 长文本粘贴在输入框中的折叠展示区间（纯展示元数据，不修改 `input_buffer` 原文）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollapsedPasteSpan {
    /// 在 `input_buffer` 中的起始 char 索引（含）。
    pub start_char: usize,
    /// 在 `input_buffer` 中的结束 char 索引（不含）。
    pub end_char: usize,
    /// 预览与截断展示文案（如 `[前28列预览… · 共 42 行]`）。
    pub display_label: String,
}

impl TuiState {
    // ── 输入编辑（光标感知，按 char 索引，保证 CJK 安全）──────────────────
    pub fn input_char_len(&self) -> usize {
        self.input_buffer.chars().count()
    }

    /// 输入框是否以「用户未折叠的尾随 `\`」结尾（供 Enter 续行判定，避免把以 `\` 结尾的折叠粘贴误删）。
    pub fn ends_with_uncollapsed_backslash(&self) -> bool {
        let len = self.input_char_len();
        self.input_buffer.ends_with('\\')
            && !self
                .collapsed_pastes
                .iter()
                .any(|span| span.end_char == len)
    }

    pub(crate) fn input_byte_index(&self, char_idx: usize) -> usize {
        self.input_buffer
            .char_indices()
            .nth(char_idx)
            .map_or(self.input_buffer.len(), |(byte, _)| byte)
    }

    fn shift_collapsed_pastes_on_insert(&mut self, at_char: usize, delta: usize) {
        self.collapsed_pastes
            .retain(|span| !(span.start_char < at_char && at_char < span.end_char));
        for span in &mut self.collapsed_pastes {
            if span.start_char >= at_char {
                span.start_char += delta;
                span.end_char += delta;
            }
        }
    }

    pub(crate) fn remove_collapsed_paste_at(&mut self, span_index: usize) {
        let span = self.collapsed_pastes.remove(span_index);
        let removed_chars = span.end_char.saturating_sub(span.start_char);
        let start_byte = self.input_byte_index(span.start_char);
        let end_byte = self.input_byte_index(span.end_char);
        self.input_buffer.replace_range(start_byte..end_byte, "");
        for rest in &mut self.collapsed_pastes {
            if rest.start_char >= span.end_char {
                rest.start_char -= removed_chars;
                rest.end_char -= removed_chars;
            }
        }
        super::mention::shift_spans_on_delete(&mut self.mention_spans, span.start_char, span.end_char);
        self.input_cursor = span.start_char;
        self.input_desired_col = None;
        self.refresh_mention_popup();
    }

    /// 整体替换输入内容，并把光标移到末尾（命令补全/回填专用）。
    pub fn set_input(&mut self, text: &str) {
        self.input_buffer = text.to_string();
        self.collapsed_pastes.clear();
        self.mention_spans.clear();
        self.mention_popup.clear();
        self.input_cursor = self.input_buffer.chars().count();
        self.input_desired_col = None;
        self.splash_recent_selected = None;
    }

    pub fn insert_char(&mut self, c: char) {
        let cursor = self.input_cursor.min(self.input_char_len());
        let byte = self.input_byte_index(cursor);
        self.input_buffer.insert(byte, c);
        self.shift_collapsed_pastes_on_insert(cursor, 1);
        super::mention::shift_spans_on_insert(&mut self.mention_spans, cursor, 1);
        self.input_cursor = cursor + 1;
        self.input_desired_col = None;
        self.splash_recent_selected = None;
        self.refresh_mention_popup();
    }

    pub fn insert_newline(&mut self) {
        self.insert_char('\n');
    }

    /// 契约 F-C：把粘贴文本整段插入输入缓冲（CRLF/CR → LF），**不提交、不触发发送**。
    ///
    /// 与逐字符 `insert_char` 等价但一次性 `insert_str`：大段粘贴不会退化成 O(n²)，
    /// 光标按字符数（非字节数）前移，CJK 安全。超长粘贴在 Normal 模式下记录折叠展示元数据
    /// （开头预览 + 截断摘要），**绝不修改 `input_buffer` 原文**。
    pub fn insert_paste(&mut self, text: &str) {
        let normalized = normalize_paste(text);
        if normalized.is_empty() {
            return;
        }
        let cursor = self.input_cursor.min(self.input_char_len());
        let byte = self.input_byte_index(cursor);
        let inserted_chars = normalized.chars().count();
        self.input_buffer.insert_str(byte, &normalized);
        self.shift_collapsed_pastes_on_insert(cursor, inserted_chars);
        super::mention::shift_spans_on_insert(&mut self.mention_spans, cursor, inserted_chars);
        if self.mode == InteractionMode::Normal {
            if let Some(display_label) =
                super::render::composer::format_collapsed_paste_label(&normalized)
            {
                let insert_pos = self
                    .collapsed_pastes
                    .partition_point(|span| span.start_char < cursor);
                self.collapsed_pastes.insert(
                    insert_pos,
                    CollapsedPasteSpan {
                        start_char: cursor,
                        end_char: cursor + inserted_chars,
                        display_label,
                    },
                );
            }
        }
        self.input_cursor = cursor + inserted_chars;
        self.input_desired_col = None;
        self.splash_recent_selected = None;
        self.refresh_mention_popup();
    }

    pub fn backspace(&mut self) {
        let cursor = self.input_cursor.min(self.input_char_len());
        if cursor == 0 {
            self.input_cursor = 0;
            return;
        }
        if let Some(span_idx) = self
            .collapsed_pastes
            .iter()
            .position(|span| cursor > span.start_char && cursor <= span.end_char)
        {
            self.remove_collapsed_paste_at(span_idx);
            return;
        }
        let del_char = cursor - 1;
        let byte = self.input_byte_index(del_char);
        self.input_buffer.remove(byte);
        for span in &mut self.collapsed_pastes {
            if span.start_char > del_char {
                span.start_char -= 1;
                span.end_char -= 1;
            }
        }
        super::mention::shift_spans_on_delete(&mut self.mention_spans, del_char, del_char + 1);
        self.input_cursor = del_char;
        self.input_desired_col = None;
        self.refresh_mention_popup();
    }

    pub fn delete_forward(&mut self) {
        let cursor = self.input_cursor.min(self.input_char_len());
        if cursor >= self.input_char_len() {
            return;
        }
        if let Some(span_idx) = self
            .collapsed_pastes
            .iter()
            .position(|span| cursor >= span.start_char && cursor < span.end_char)
        {
            self.remove_collapsed_paste_at(span_idx);
            return;
        }
        let byte = self.input_byte_index(cursor);
        self.input_buffer.remove(byte);
        for span in &mut self.collapsed_pastes {
            if span.start_char > cursor {
                span.start_char -= 1;
                span.end_char -= 1;
            }
        }
        super::mention::shift_spans_on_delete(&mut self.mention_spans, cursor, cursor + 1);
        self.input_desired_col = None;
        self.refresh_mention_popup();
    }

    pub fn move_cursor_left(&mut self) {
        let cursor = self.input_cursor.min(self.input_char_len());
        if let Some(span) = self
            .collapsed_pastes
            .iter()
            .find(|span| cursor > span.start_char && cursor <= span.end_char)
        {
            self.input_cursor = span.start_char;
        } else if cursor > 0 {
            self.input_cursor = cursor - 1;
        }
        self.input_desired_col = None;
        self.refresh_mention_popup();
    }

    pub fn move_cursor_right(&mut self) {
        let len = self.input_char_len();
        let cursor = self.input_cursor.min(len);
        if let Some(span) = self
            .collapsed_pastes
            .iter()
            .find(|span| cursor >= span.start_char && cursor < span.end_char)
        {
            self.input_cursor = span.end_char;
        } else if cursor < len {
            self.input_cursor = cursor + 1;
        }
        self.input_desired_col = None;
        self.refresh_mention_popup();
    }

    /// ↑/↓：输入框内跨可视行移动光标（列对齐见 [`vertical_cursor_target`]）。
    ///
    /// 首行再 ↑ ⇒ 文字头部；尾行再 ↓ ⇒ 文字末尾——即「到顶/到底」时仍停在输入框内，
    /// 不把按键让给消息区滚动（滚动走 PgUp/PgDn 与滚轮，口径见快捷键帮助）。
    /// 宽度取上一帧渲染的文本区宽度（提示符 2 列 + 右侧 1 列留白之外），保证列映射与所见一致。
    pub fn move_cursor_vertical(&mut self, direction: ComposerVerticalDirection) {
        let width = self
            .last_input_rect
            .map_or(1, |rect| usize::from(rect.width.max(1)));
        let proj = super::render::composer::project_composer_display(
            &self.input_buffer,
            self.input_cursor,
            &self.collapsed_pastes,
        );
        let (disp_cursor, desired_col) = vertical_cursor_target(
            &proj.display_text,
            proj.display_cursor,
            width,
            direction,
            self.input_desired_col,
        );
        self.input_cursor = proj.display_to_buffer_cursor_with_bias(disp_cursor, Some(direction));
        self.input_desired_col = desired_col;
        self.refresh_mention_popup();
    }

    pub fn cursor_line_home(&mut self) {
        let proj = super::render::composer::project_composer_display(
            &self.input_buffer,
            self.input_cursor,
            &self.collapsed_pastes,
        );
        let chars: Vec<char> = proj.display_text.chars().collect();
        let mut idx = proj.display_cursor.min(chars.len());
        while idx > 0 && chars[idx - 1] != '\n' {
            idx -= 1;
        }
        self.input_cursor = proj.display_to_buffer_cursor(idx);
        self.input_desired_col = None;
        self.refresh_mention_popup();
    }

    pub fn cursor_line_end(&mut self) {
        let proj = super::render::composer::project_composer_display(
            &self.input_buffer,
            self.input_cursor,
            &self.collapsed_pastes,
        );
        let chars: Vec<char> = proj.display_text.chars().collect();
        let mut idx = proj.display_cursor.min(chars.len());
        while idx < chars.len() && chars[idx] != '\n' {
            idx += 1;
        }
        self.input_cursor = proj.display_to_buffer_cursor(idx);
        self.input_desired_col = None;
        self.refresh_mention_popup();
    }

    pub fn clear_input(&mut self) {
        self.input_desired_col = None;
        let display_text = super::render::composer::composer_display_text(self);
        let lines_count = composer_input_height(display_text.lines().count() + 1);
        if lines_count > 2 {
            self.anim_composer_h = Some(lines_count);
        }
        self.input_buffer.clear();
        self.collapsed_pastes.clear();
        self.mention_spans.clear();
        self.mention_popup.clear();
        self.input_cursor = 0;
    }

    /// 应用 Composer 编辑类快捷键（真值源：`composer_control_action`）。
    ///
    /// 主循环在**流式守卫之前**调用它，所以这些编辑动作在生成过程中同样生效。
    pub fn apply_composer_control(&mut self, action: ComposerControlAction) {
        match action {
            ComposerControlAction::ClearInput => self.clear_input(),
            ComposerControlAction::InsertNewline => self.insert_newline(),
            ComposerControlAction::DeleteWordBackward => self.delete_word_backward(),
            ComposerControlAction::LineHome => self.cursor_line_home(),
            ComposerControlAction::LineEnd => self.cursor_line_end(),
        }
    }

    pub fn add_user_message(&mut self, text: &str) {
        self.settlement_wakeup = SettlementAutoWakePolicy::Allowed;
        self.active_assistant_index = None;
        self.messages.push(ChatMessage {
            role: MessageRole::User,
            content: text.to_string(),
            timestamp_ms: now_epoch_ms(),
        });
    }

    /// 壳层历史回填：把最近一条非空 `User` 消息正文回填到输入框，光标移到末尾。
    ///
    /// 只读 `messages`，**不**改动消息列表、**不**写入新气泡；无可用用户消息时返回 `false`
    /// （调用方据此回退到原生 Up 行为，例如上翻消息）。仅供「输入框为空 + 裸 Up」调用，
    /// 判据见 `composer_history_recall`。
    pub fn recall_last_user_message(&mut self) -> bool {
        let last = self
            .messages
            .iter()
            .rev()
            .find(|message| message.role == MessageRole::User && !message.content.trim().is_empty());
        match last {
            Some(message) => {
                let text = message.content.clone();
                self.set_input(&text);
                true
            }
            None => false,
        }
    }

    pub fn append_assistant_chunk(&mut self, chunk: &str) {
        if let Some(last) = self.messages.last_mut() {
            if last.role == MessageRole::Assistant {
                last.content.push_str(chunk);
                self.active_assistant_index = Some(self.messages.len() - 1);
                return;
            }
        }
        self.messages.push(ChatMessage {
            role: MessageRole::Assistant,
            content: chunk.to_string(),
            timestamp_ms: now_epoch_ms(),
        });
        self.active_assistant_index = Some(self.messages.len() - 1);
    }

    /// 契约 C4/C5（`.dev-team/contract-matrix-thinking-bottom-gap.md`）：思考增量入库。
    ///
    /// - 末条消息 role == `Thinking` ⇒ 原地续写；
    /// - 当前跳正在流式输出 `Assistant` 时中途夹入思考碎片 ⇒ 归并或前置到该 `Assistant` 之前，
    ///   绝不在正文中间插出一块 `✻ ...` 把同一句话劈成两段；
    /// - 其余情况**新开**一条 `Thinking` 消息；
    /// - `chunk.trim()` 为空 ⇒ 不改动 `messages`；
    /// - 运行态：非 `RuntimeMode::ExecutingTool(_)` 且尚未进入正在流式的正文 ⇒
    ///   `runtime_mode = Thinking`（工具执行中不抢状态）；`is_streaming` / `scroll_offset` / `auto_scroll` 不改写。
    pub fn apply_stream_reasoning(&mut self, chunk: &str) {
        // C4：空白 chunk 不改变 messages，也不推进运行态（无内容就不该有状态副作用）。
        if chunk.trim().is_empty() {
            return;
        }
        // 契约 C4a：上一轮已在 `begin_turn_usage` 封口 ⇒ 本轮思考必须新起一块。
        // 先读进局部变量，避免与随后的 `messages.last_mut()` 借用冲突。
        let turn_closed = self.reasoning_turn_closed;
        let continued = match self.messages.last_mut() {
            Some(last) if last.role == MessageRole::Thinking && !turn_closed => {
                last.content.push_str(chunk);
                true
            }
            _ => false,
        };
        if !continued {
            if let Some(idx) = self.active_assistant_index.filter(|&idx| {
                idx + 1 == self.messages.len()
                    && self
                        .messages
                        .get(idx)
                        .is_some_and(|last| last.role == MessageRole::Assistant)
            }) {
                if idx > 0 && self.messages[idx - 1].role == MessageRole::Thinking && !turn_closed {
                    self.messages[idx - 1].content.push_str(chunk);
                    // 改写了非末尾消息，仅标记从该条起增量重排。
                    self.mark_render_cache_dirty_from(idx - 1);
                } else {
                    self.messages.insert(
                        idx,
                        ChatMessage {
                            role: MessageRole::Thinking,
                            content: chunk.to_string(),
                            timestamp_ms: now_epoch_ms(),
                        },
                    );
                    self.mark_render_cache_dirty_from(idx.saturating_sub(1));
                    self.active_assistant_index = Some(idx + 1);
                }
                self.reasoning_turn_closed = false;
                return;
            }
            self.messages.push(ChatMessage {
                role: MessageRole::Thinking,
                content: chunk.to_string(),
                timestamp_ms: now_epoch_ms(),
            });
        }
        // C4a：封口标志是一次性的，消费后复位，同一轮内的后续增量继续续写同一块。
        self.reasoning_turn_closed = false;
        // C5：工具执行中不抢状态；is_streaming / scroll_offset / auto_scroll 一律不动。
        if !matches!(self.runtime_mode, RuntimeMode::ExecutingTool(_)) {
            self.transition_runtime_mode(RuntimeMode::Thinking);
        }
    }

    #[expect(clippy::fn_params_excessive_bools, reason = "保持既有状态切换接口")]
    pub fn add_or_update_tool_event(&mut self, desc: &str, is_done: bool) {
        self.active_assistant_index = None;
        // 如果末尾就是当前工具条目，直接原位更新状态与文本，彻底解决上下产生两条重复消息的困扰
        let mut updated_idx = None;
        for (idx, msg) in self.messages.iter_mut().enumerate().rev() {
            match msg.role {
                MessageRole::ToolCall => {
                    msg.content = desc.to_string();
                    if is_done {
                        msg.role = MessageRole::ToolResult;
                    }
                    updated_idx = Some(idx);
                    break;
                }
                MessageRole::User if is_done => {}
                _ => break,
            }
        }
        if let Some(idx) = updated_idx {
            self.mark_render_cache_dirty_from(idx);
            return;
        }
        self.messages.push(ChatMessage {
            role: if is_done { MessageRole::ToolResult } else { MessageRole::ToolCall },
            content: desc.to_string(),
            timestamp_ms: now_epoch_ms(),
        });
    }

    #[expect(clippy::fn_params_excessive_bools, reason = "保持既有状态切换接口")]
    pub fn add_tool_event(&mut self, is_call: bool, desc: &str) {
        self.add_or_update_tool_event(desc, !is_call);
    }

    pub fn clear_messages(&mut self) {
        self.turn_lifecycle = super::BackgroundTurnLifecycle::Idle;
        self.messages.clear();
        self.active_assistant_index = None;
        self.session_id = new_session_id();
        self.harness_mode = None;
        self.status_text = "Context cleared".to_string();
        // C13/C23（换 session 的另一个入口）：排队消息与队列反馈同属会话作用域，必须一并清空。
        // 否则旧会话排的队会被派发进新 session（正文污染 + 与新会话 turn 交叠）。
        self.queued_user_messages.clear();
        // 契约 C4（R1）：换 session 的另一个入口，延迟续轮队列同样必须一并清空。
        self.deferred_resume_turns.clear();
        self.settlement_wakeup = SettlementAutoWakePolicy::Allowed;
        self.queue_notice = None;
        self.turn_in_flight = false;
        // 状态行聚合文本同属会话作用域（旧会话的工具计数不得带进新会话）。
        self.tool_activity.reset();
        self.status_dwell.reset(); self.bots.card_detail_dwells.clear();
        self.upstream_idle.reset();
        self.jobs_state = None;
        self.job_detail = None;
        if self.mode == InteractionMode::JobDetail {
            self.mode = InteractionMode::Normal;
        }
        self.close_task_center();
        self.last_drawer_height = None;
        self.task_glance = TaskGlance::default();
        self.last_glance_sync = None;
        self.invalidate_render_cache();
    }
}

pub fn resolve_context_window_tokens(state: &TuiState) -> u32 {
    // 真值只有一处：`config::DEFAULT_CONTEXT_WINDOW_TOKENS`（1M）。TUI 侧曾复制
    // 一份 `1_000_000` 字面量，于是界面占用率与压缩预算各按一套窗口算。
    const DEFAULT_CONTEXT_WINDOW_TOKENS: u32 =
        pony_agent_core::agent::config::DEFAULT_CONTEXT_WINDOW_TOKENS;

    let view = ProviderRegistryStore::new().load_view();
    let provider = resolve_active_provider_id(state)
        .and_then(|id| view.providers.iter().find(|p| p.id == id));
    if let Some(provider) = provider {
        if let Some(model) = provider
            .models
            .iter()
            .find(|m| m.id == state.model || m.model == state.model)
        {
            if let Some(window) = model.capabilities.context_window_tokens {
                return window;
            }
        }
    }
    DEFAULT_CONTEXT_WINDOW_TOKENS
}



pub(crate) fn protocol_label(protocol: &ProviderProtocol) -> &'static str {
    match protocol {
        ProviderProtocol::OpenAiCompletions => "openai",
        ProviderProtocol::OpenAiResponses => "openai-responses",
        ProviderProtocol::AnthropicMessages => "anthropic",
    }
}

pub fn format_tool_display(
    name: &str,
    display_zh: Option<&str>,
    summary_or_args: Option<&str>,
    _status: Option<&str>,
) -> String {
    let title = display_zh
        .map(str::trim)
        .filter(|zh| !zh.is_empty())
        .unwrap_or(name);

    if let Some(detail) = summary_or_args {
        let trimmed = detail.trim();
        if !trimmed.is_empty() {
            return format!("{title} · {trimmed}");
        }
    }
    title.to_string()
}

/// 工具详情兜底：只接受人类可读纯文本；结构化 JSON（对象/数组）一律不回显。
pub(crate) fn plain_text_detail(arguments_text: Option<&str>, result_text: Option<&str>) -> Option<String> {
    let detail = arguments_text.or(result_text)?.trim();
    if detail.is_empty() {
        return None;
    }
    match serde_json::from_str::<serde_json::Value>(detail) {
        Ok(serde_json::Value::Object(_) | serde_json::Value::Array(_)) => None,
        Ok(serde_json::Value::String(text)) => Some(text),
        _ => Some(detail.to_string()),
    }
}

/// 历史恢复时的工具摘要选择：优先面向用户的 `description`，并识别「描述只是工具名」
/// 的占位形态；交互 Ask 的结构化参数/结果不得作为摘要反显。
fn is_interactive_ask_tool(name: &str, canonical_name: Option<&str>) -> bool {
    let key = canonical_name
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(name)
        .to_ascii_lowercase();
    matches!(
        key.as_str(),
        "ask_user" | "ask" | "builtin:ask" | "builtin:ask_user"
    )
}

pub fn history_tool_detail(
    name: &str,
    display_zh: Option<&str>,
    canonical_name: Option<&str>,
    description: &str,
    arguments_text: Option<&str>,
    result_text: Option<&str>,
) -> Option<String> {
    let description = description.trim();
    let description_is_placeholder = description.is_empty()
        || description.eq_ignore_ascii_case(name)
        || display_zh
            .is_some_and(|display| description.eq_ignore_ascii_case(display.trim()))
        || crate::tui::is_placeholder_tool_description(description);
    if !description_is_placeholder {
        return Some(description.to_string());
    }
    if is_interactive_ask_tool(name, canonical_name) {
        return None;
    }
    // 结构化参数内置的人类摘要字段；只提取该字段，绝不把整段 JSON 反显。
    if let Some(summary) = arguments_text
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .and_then(|value| {
            value
                .get("description")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|summary| !summary.is_empty())
                .map(str::to_string)
        })
    {
        return Some(summary);
    }
    if !description.is_empty() {
        // 占位描述只是工具名：宁可不重复展示，也不把结构化参数反显为摘要。
        return None;
    }
    plain_text_detail(arguments_text, result_text)
}


pub(crate) fn persist_tui_preferences(state: &TuiState) {
    let store = TuiPreferencesStore::new();
    let prefs = TuiPreferences {
        hide_process: state.hide_process,
        thinking_collapsed: state.thinking_collapsed,
        relaxed_spacing: state.relaxed_spacing,
        default_permission_mode: state.permission_mode,
    };
    if let Err(error) = store.save(&prefs) {
        eprintln!("[pony-tui] 显示与权限偏好落盘失败：{error}");
    }
}
