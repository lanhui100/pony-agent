//! TUI 运行时桥接、流式回调、控制请求（Ask/Approval）与目标续轮（Wave C：从 `tui.rs` 外移）。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use crossterm::event::{EnableBracketedPaste, EnableMouseCapture, PushKeyboardEnhancementFlags};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, enable_raw_mode};
use pony_agent_core::agent::ask_persistence::AskLifecycleState;
use pony_agent_core::agent::control_plane::HostControlPlane;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::tui::{
    APPROVAL_STALE_NOTICE, ASK_LIFECYCLE_READ_FAILED_NOTICE, ASK_STALE_NOTICE, AgentPick,
    AgentRuntimeBuilder, AskUserQuestion, AskUserState, ChatMessage, GoalRoundCancelToken,
    GoalRoundLoopLease, GoalRoundLoopLeaseRegistry, HostControlPlaneBuilder, InteractionMode,
    IsTerminal, MessageRole, ModelPreferencesStore, PendingUiRequest,
    PermissionChoice, ProviderCapabilityPreset, ProviderModelConfig, ProviderRegistryStore,
    ProviderRegistryView, ProviderSelectionResolver, QuestionOption, QueueFeedbackChannel,
    ResolvedProviderSelection, ResumeTarget, SessionItem, SessionStore, StartTurnStreamCommand,
    SubSessionCandidate, SubSessionContext, SubSessionStep, TaskCenterState, TaskCenterTab,
    TerminalGuard, TuiPreferencesStore, TuiState, TurnEventSink, TurnInput, TurnStreamEvent,
    UiEvent, UpstreamPolicy, agent_roster_state_for_session,
    ask_question_from_pending, ask_settled_notice, capture_terminal_state, detect_home_dir,
    effective_host_session_id, estimate_tool_roundtrip_surface_tokens, event_loop,
    format_session_row_time, format_tool_display, goal_rounds_must_yield_to_pending_requests,
    history_tool_detail, init_splash_image, install_panic_restore_hook,
    install_shutdown_signal_handlers, interrupted_record_status_line, io, is_main_session_id,
    is_stale_control_request_error, jobs_panel, keyboard_enhancement_push_flags,
    last_context_input_tokens, match_command_token, new_session_id, now_epoch_ms,
    pending_panel_should_close, pending_ui_request_from_value, permission_request_from_pending,
    persistence_status, pick_active_provider_id, plain_text_detail, projection,
    resolve_context_window_tokens, restore_terminal_modes, resume_from_checkpoint,
    resume_interrupted_status_line, resume_list, sanitize_model_protocol_text, session_usage_totals,
    stale_pending_notice, step_sub_session_target, sub_session_candidates,
    subagent_runs_from_runtime, task_center, teammate_session_id, truncate_chars,
    tui_goal_from_goal, ui,
};

pub struct DynamicProviderResolver {
    pub gateway_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub registry: ProviderRegistryStore,
}

impl std::fmt::Debug for DynamicProviderResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynamicProviderResolver")
            .field("gateway_url", &self.gateway_url)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl ProviderSelectionResolver for DynamicProviderResolver {
    fn resolve_provider_selection(
        &self,
        provider_id: Option<&str>,
        model_id: Option<&str>,
    ) -> ResolvedProviderSelection {
        // wave-36b（修订）：注册表优先——只要 provider_id 能在注册表命中（含 "ponyllm"），
        // 一律走 registry.resolve_selection（base_url/api_key_value 全部来自注册表配置）；
        // 仅当注册表无该 provider 时才回落 gateway_url + 环境变量 key 的兜底分支。
        // 旧实现 pid=="ponyllm" 时强制硬编码分支，忽略注册表 key/base_url → 必然 401。
        if let Some(pid) = provider_id {
            let view = self.registry.load_view();
            if view.providers.iter().any(|p| p.id == pid) {
                return self.registry.resolve_selection(Some(pid), model_id);
            }
        } else if self.registry.load_view().selected_provider_id.is_some() {
            return self.registry.resolve_selection(None, model_id);
        }

        // 兜底形状单源在 `pony_agent_core::agent::config::gateway_fallback_selection`
        // （与 CLI 共用）；本处只决定「是否走到兜底」这一策略。
        pony_agent_core::agent::config::gateway_fallback_selection(
            &self.gateway_url,
            self.api_key.clone(),
            model_id.unwrap_or(&self.model),
        )
    }

    /// PA-172 §3.5 W1（生产注入闭环）：上游时限/重试策略**必须**由注册表真实提供。
    ///
    /// 不覆写 ⇒ trait 默认实现恒返回 [`UpstreamPolicy::default`]，生产装配出的
    /// `ProviderManager` 永远拿默认值、用户配置静默失效。这里逐字转发内部
    /// `ProviderRegistryStore`（配置面真值源），不在此处做任何二次解释/兜底。
    fn upstream_policy(&self) -> UpstreamPolicy {
        self.registry.upstream_policy()
    }

    /// PA-172 §3.5 W1：故障转移候选链同样必须转发注册表 —— 不覆写 ⇒ 链恒空 ⇒
    /// 换手在生产**永久不触发**（矩阵 F5/W1 审查 A/BLOCKING-7）。
    fn resolve_failover_chain(
        &self,
        primary: &ResolvedProviderSelection,
    ) -> Vec<ResolvedProviderSelection> {
        self.registry.resolve_failover_chain(primary)
    }
}

pub(crate) struct TuiTurnSink {
    pub(crate) tx: Sender<UiEvent>,
    /// B116：已计入「请求表面」估算的工具活动 id。
    ///
    /// 同一工具的完成态可能经多条事件名（`turn:tool` 完成相位 / 旧 `turn:tool_result`）
    /// 抵达；按活动 id 去重，保证**每次真实工具往返只计一次**追加。
    pub(crate) surface_counted: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl TuiTurnSink {
    pub(crate) fn new(tx: Sender<UiEvent>) -> Self {
        Self {
            tx,
            surface_counted: std::sync::Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// B116：把「本次工具往返新追加的请求表面」投递给 UI 投影账本。
    ///
    /// 只认**完成态**（`running` / `planned` 尚无结果，下一跳还没成型）；估算口径统一由
    /// `agent::session::estimate_tool_roundtrip_surface_tokens` 出具，本函数不另算公式。
    pub(crate) fn note_tool_surface(&self, id: &str, status: &str, arguments: Option<&str>, result: Option<&str>) {
        if status == "running" || status == "planned" {
            return;
        }
        let tokens = estimate_tool_roundtrip_surface_tokens(arguments, result);
        if tokens == 0 {
            return;
        }
        let mut counted = self
            .surface_counted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !counted.insert(id.to_string()) {
            return;
        }
        drop(counted);
        let _ = self.tx.send(UiEvent::StreamSurfaceAppend(tokens));
    }
}

/// 2026-11-14：「上游重试进度 → 状态行」的**唯一装配点**。
///
/// 为什么不是第二条事件通道：provider 重试循环在库层深处，只经
/// `agent::retry::install_retry_observer` 的线程局部观察者回报进度（一次 provider 调用
/// 与其内部重试同步在同一线程执行）。本函数把通知转成 `UiEvent::ProviderRetry`，
/// 走既有 UI 事件通道 —— 不新增线程、不新增通道、不伪造进度。
///
/// **必须**在轮次线程内调用（观察者是 thread_local），返回值守卫的生命周期 = 该轮次。
pub(crate) fn install_tui_retry_observer(
    tx: Sender<UiEvent>,
) -> pony_agent_core::agent::retry::RetryObserverGuard {
    pony_agent_core::agent::retry::install_retry_observer(Box::new(
        move |notice: &pony_agent_core::agent::retry::RetryNotice| {
            let _ = tx.send(UiEvent::ProviderRetry {
                attempt: notice.attempt,
                max_attempts: notice.max_attempts,
            });
        },
    ))
}

/// B198：「followup 阶段 → 状态行」的**唯一装配点**（与重试观察者同构、同线程）。
///
/// 为什么必须成对安装：阶段通道覆盖「断流→首次同步→本地兜底」这些**没有重试计数**的
/// 静默窗口；重试通道覆盖「已失败且即将重试」。缺任一条，followup 长静默就会出现盲区
/// （B198 现场：约 190s 无任何阶段文案，用户读成「会话无故停止」）。
pub(crate) fn install_tui_phase_observer(
    tx: Sender<UiEvent>,
) -> pony_agent_core::agent::retry::PhaseObserverGuard {
    pony_agent_core::agent::retry::install_phase_observer(Box::new(
        move |phase: &pony_agent_core::agent::retry::ProviderPhase| {
            let _ = tx.send(UiEvent::ProviderPhase(phase.clone()));
        },
    ))
}

/// 每轮 sink/emitter 的成对生命周期；注册发生在 turn id 对事件循环发布之前。
pub(crate) struct TuiTurnSinkGuard {
    pub(crate) control_plane: Arc<HostControlPlane>,
    pub(crate) turn_id: String,
}

impl TuiTurnSinkGuard {
    pub(crate) fn new(
        control_plane: &Arc<HostControlPlane>,
        turn_id: &str,
        sink: Arc<TuiTurnSink>,
    ) -> Self {
        control_plane.register_turn_event_sink(turn_id, sink);
        Self {
            control_plane: Arc::clone(control_plane),
            turn_id: turn_id.to_string(),
        }
    }
}

impl Drop for TuiTurnSinkGuard {
    fn drop(&mut self) {
        self.control_plane.unregister_turn_event_sink(&self.turn_id);
    }
}

/// C11：从 `catch_unwind` 的负载里取出可读原因（`&str` / `String` / 未知名）。
///
/// panic 是终态的一种：文案只给一句摘要，原始 panic 栈仍走 stderr → 运行日志。
pub(crate) fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "未知 panic 负载".to_string()
    }
}

/// C10 / PA-172 §8 B3（遗留 #8）：**按会话分区**的轮次线程在飞注册表（派发闸门第 4 判据的真值）。
///
/// 元素 = 当前有轮次线程活着的 `session_id`。单 bool 的旧实现有跨会话误清风险：A 会话的
/// 轮次线程提前 `return` 会把**全局**标志置 false，于是 B 会话明明在飞却被判「空闲」，
/// 排队消息被误派发（两个会话的轮交错）。
pub type TurnLoopInFlightRegistry = Arc<std::sync::Mutex<std::collections::HashSet<String>>>;

/// C10：轮次线程存活标志的 RAII 守卫（派发闸门的第 4 判据的真值）。
///
/// 契约修订（2026-11-06 Lead）：判据是「**本会话是否真有一个轮次线程活着**」，
/// 不是「有没有 armed goal」——goal armed 但续轮没在跑时，只看 goal 存在会让排队消息
/// 永不自动派发（用户感知为卡住）。
///
/// PA-172 §8 B3：按 `session_id` 分区（`HashSet`）替代单 bool —— `Drop` **只释放本会话**，
/// 跨会话互不影响；读取点语义为「当前会话是否在飞」。
///
/// 不变量：`Drop` 在**正常返回与 panic 展开**两条路径上都会执行 ⇒ 本会话条目绝不会永驻
/// （与 C11 的轮次线程 panic 兜底同一条不变量）。
pub(crate) struct TurnLoopInFlightGuard {
    pub(crate) registry: TurnLoopInFlightRegistry,
    pub(crate) session_id: String,
}

impl TurnLoopInFlightGuard {
    /// 进入轮次线程即刻置位（插入本会话 id）；返回的 guard 生命周期 = 线程体
    /// （含 goal 续轮循环）生命周期。锚点：**必须先算出 `session_id` 再 enter**
    /// （旧实现把 enter 放在 session_id 计算之前）。
    pub(crate) fn enter(registry: TurnLoopInFlightRegistry, session_id: &str) -> Self {
        registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(session_id.to_string());
        Self {
            registry,
            session_id: session_id.to_string(),
        }
    }

    /// 本守卫所属会话 id（日志/断言用；不参与派发判据）。
    #[expect(dead_code, reason = "保留供测试与运行时统计读取")]
    pub(crate) fn session_id(&self) -> &str {
        &self.session_id
    }
}

impl Drop for TurnLoopInFlightGuard {
    fn drop(&mut self) {
        // 只释放**本会话**：绝不清另一会话的在飞语义。
        self.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.session_id);
    }
}

impl TurnEventSink for TuiTurnSink {
    fn emit(&self, name: &str, payload: TurnStreamEvent) {
        // P0（单一附着点消费）：凡载荷携带快照的事件（hop_complete / output_end / completed /
        // phase_changed …）都先投递快照，驱动指标行实时更新；`metrics` 为 `None` 时不投递，
        // 旧事件路径（I7）行为逐字不变。此处必须在 `match name` **之前**，否则会漏掉非 usage 事件。
        if let Some(metrics) = payload.metrics.as_ref() {
            let _ = self.tx.send(UiEvent::StreamMetrics(metrics.clone()));
        }
        match name {
            // `turn:trace` 此前被 `_ => {}` 丢弃。这里**只**取「模型调用开始」这一真实时刻
            // （`turn_flow` 的 `phase=calling_model`），点亮等待响应窗口；
            // 其余 trace 相位（executing_tool / response_ready …）与正文无关，一律不消费。
            "turn:trace" => {
                if payload.phase.as_deref() == Some("calling_model") {
                    let _ = self.tx.send(UiEvent::ModelCallStarted);
                }
            }
            // P0：轮次起点 ⇒ 事件驱动的复位（详见 `UiEvent::TurnStarted`）。
            // 必须在轮内任何 `metrics` 事件之前投递：`turn:started` 是该轮首个事件。
            "turn:started" => {
                let _ = self.tx.send(UiEvent::TurnStarted);
            }
            "turn:delta" => {
                // 契约 C1（`.dev-team/contract-matrix-thinking-bottom-gap.md`）：取载口径唯一化到
                // `stream_delta_ui_payload`，正文与思考两条通道都不许丢（thinking 先于正文投递）。
                let ui = stream_delta_ui_payload(&payload);
                if let Some(reasoning) = ui.reasoning {
                    let _ = self.tx.send(UiEvent::StreamReasoning(reasoning));
                }
                if let Some(text) = ui.text {
                    let _ = self.tx.send(UiEvent::StreamDelta(text));
                }
            }
            "turn:tool" => {
                if let Some(activities) = &payload.tool_activities {
                    if let Some(act) = activities.last() {
                        let is_running = act.status == "running" || act.status == "planned";
                        // B116：完成态工具往返把参数/结果追加进下一跳请求表面（按 id 去重）。
                        self.note_tool_surface(
                            &act.id,
                            &act.status,
                            act.arguments_text.as_deref(),
                            act.result_text.as_deref(),
                        );
                        let desc_text = if act.description.trim().is_empty() {
                            plain_text_detail(
                                act.arguments_text.as_deref(),
                                act.result_text.as_deref(),
                            )
                        } else {
                            Some(act.description.trim().to_string())
                        };
                        let short_desc = desc_text.and_then(|d| {
                            let t = d.trim();
                            if t.is_empty() {
                                None
                            } else {
                                Some(truncate_chars(t, 60))
                            }
                        });
                        let formatted = format_tool_display(
                            &act.name,
                            act.display_name_zh.as_deref(),
                            short_desc.as_deref(),
                            Some(&act.status),
                        );
                        if is_running {
                            let _ = self.tx.send(UiEvent::StreamToolCall(formatted));
                        } else {
                            let _ = self.tx.send(UiEvent::StreamToolResult(formatted));
                        }
                        return;
                    }
                }
                if let Some(text) = payload.text {
                    let formatted = format_tool_display("Tool", None, Some(&text), None);
                    let _ = self.tx.send(UiEvent::StreamToolCall(formatted));
                }
            }
            "turn:tool_call" => {
                if let Some(activities) = &payload.tool_activities {
                    if let Some(act) = activities.last() {
                        let formatted = format_tool_display(
                            &act.name,
                            act.display_name_zh.as_deref(),
                            Some(&act.description),
                            Some(&act.status),
                        );
                        let _ = self.tx.send(UiEvent::StreamToolCall(formatted));
                        return;
                    }
                }
                if let Some(text) = payload.text {
                    let formatted = format_tool_display("Tool", None, Some(&text), None);
                    let _ = self.tx.send(UiEvent::StreamToolCall(formatted));
                }
            }
            "turn:tool_result" => {
                if let Some(act) = payload
                    .tool_activities
                    .as_ref()
                    .and_then(|activities| activities.last())
                {
                    // B116：旧结果事件路径同样计入请求表面（helper 按 id 去重，双通道不重复计）。
                    self.note_tool_surface(
                        &act.id,
                        &act.status,
                        act.arguments_text.as_deref(),
                        act.result_text.as_deref(),
                    );
                }
                let (name, display_zh, status, detail) = payload
                    .tool_activities
                    .as_ref()
                    .and_then(|a| a.last())
                    .map_or_else(
                        || ("Tool".to_string(), None, "ok".to_string(), String::new()),
                        |act| {
                            let desc = if act.description.trim().is_empty() {
                                plain_text_detail(
                                    act.arguments_text.as_deref(),
                                    act.result_text.as_deref(),
                                )
                                .unwrap_or_default()
                            } else {
                                act.description.clone()
                            };
                            (
                                act.name.clone(),
                                act.display_name_zh.clone(),
                                act.status.clone(),
                                desc,
                            )
                        },
                    );
                let short_detail = truncate_chars(&detail, 60);
                let formatted = format_tool_display(&name, display_zh.as_deref(), Some(&short_detail), Some(&status));
                let _ = self.tx.send(UiEvent::StreamToolResult(formatted));
            }
            "turn:suspended" => {
                // wave-43：Ask/审批把轮次挂起——主循环据此拉取真实待决请求并打开对话框。
                // run_id 以控制面快照为准（此处不猜），因此这里只发信号。
                let _ = self.tx.send(UiEvent::TurnSuspended { run_id: None });
            }
            "turn:stop_requested" => {
                // wave-60 §C2/C9：请求受理事件 ≠ 终态；只驱动「正在停止…」（不置 is_streaming=false）。
                let _ = self.tx.send(UiEvent::StopRequested {
                    turn_id: payload.turn_id,
                });
            }
            "turn:cancelled" => {
                // wave-60 §C9：终态由该事件驱动（此前被 `_ => {}` 静默丢弃 → 只能靠本地伪造终态）。
                let _ = self.tx.send(UiEvent::StopTerminal {
                    turn_id: payload.turn_id,
                    stop_reason: payload.stop_reason,
                });
            }
            "turn:completed" | "turn:output_end" => {
                // wave-39 R8'（契约 v2）：usage 只由 turn:output_end 发射；turn:completed
                // 仅收尾，避免同一 persisted token 值在新旧轮交叠时被二次 apply 而永久多算。
                if let Some(event) = stream_usage_event(name, &payload) {
                    let _ = self.tx.send(event);
                }
                let _ = self.tx.send(UiEvent::StreamCompleted);
            }
            "turn:failed" => {
                let err = payload.error.unwrap_or_else(|| "Unknown error".to_string());
                let _ = self.tx.send(UiEvent::StreamFailed(err));
            }
            _ => {}
        }
    }
}

/// 契约 C1/C2/C3（`.dev-team/contract-matrix-thinking-bottom-gap.md`）：`turn:delta` 载荷的
/// 「正文 / 思考」双通道取载结果。两条通道各自独立，任一为空即为 `None`。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeltaUiPayload {
    pub text: Option<String>,
    pub reasoning: Option<String>,
}

/// 契约 C1：`turn:delta` 取载唯一面（`TuiTurnSink` 只允许经它取载）。
///
/// 规则（契约 C2/C3）：
/// - `text` 沿用 DSML 净化 `sanitize_model_protocol_text`，净化后为空 ⇒ `None`；
/// - `reasoning` 原样透传（不是工具协议通道，不做 DSML 净化），`trim()` 为空 ⇒ `None`。
pub fn stream_delta_ui_payload(payload: &TurnStreamEvent) -> DeltaUiPayload {
    // C3（L3-A F6 修订）：正文通道沿用 DSML 净化；判空口径与 HEAD 一致 = **净化后空串**才丢。
    // 不得加 `trim()`：纯空白正文增量（"\n\n"）是合法的段落/换行，吞掉会丢排版。
    // DSML 分片净化结果仍是空串，故 "净化后为空 ⇒ None" 的语义不变。
    let text = payload.text.as_deref().and_then(|raw| {
        let (cleaned, _incomplete) = sanitize_model_protocol_text(raw);
        (!cleaned.is_empty()).then_some(cleaned)
    });
    // C3：思考通道原样透传（不是工具协议通道，不做 DSML 净化），仅纯空白丢弃。
    let reasoning = payload
        .reasoning_content
        .as_deref()
        .filter(|raw| !raw.trim().is_empty())
        .map(str::to_string);
    DeltaUiPayload { text, reasoning }
}

/// wave-39 R8' / wave-41 S1：仅 `turn:output_end` 是 usage 权威事件；
/// 输入 token 遵循 ADR 0035 S1 规范：多跳时从 provider_call_records 末条提取单次上下文输入，
/// 严禁跨跳跨轮求和；无 records 时回退 payload.input_tokens。
pub fn stream_usage_event(event_name: &str, payload: &TurnStreamEvent) -> Option<UiEvent> {
    if event_name != "turn:output_end" {
        return None;
    }
    if payload.input_tokens.is_none()
        && payload.output_tokens.is_none()
        && payload.cache_hit_input_tokens.is_none()
        && payload.total_tokens.is_none()
        && payload.provider_call_records.is_none()
    {
        return None;
    }

    // ADR 0035 S1：优先从末次 provider call record 提取真实单次上下文输入
    let context_input = payload
        .provider_call_records
        .as_ref()
        .and_then(|records| records.last())
        .and_then(|rec| rec.input_tokens)
        .or(payload.input_tokens)
        .unwrap_or(0);

    Some(UiEvent::StreamUsage {
        input_tokens: context_input,
        output_tokens: payload.output_tokens.unwrap_or(0),
        cache_hit_input_tokens: payload.cache_hit_input_tokens.unwrap_or(0),
        total_tokens: payload.total_tokens.unwrap_or(0),
    })
}

/// wave-35c / 契约 P-1：解析当前活跃 provider id。
///
/// 口径改为 [`pick_active_provider_id`]：**state.current_provider_id 优先**（用户刚在 /provider
/// 里选的必须立刻生效），其后注册表选中项，最后首个 provider。注册表句柄取自 state
/// （路径可注入），不再在热路径上硬编码用户目录。
pub fn resolve_active_provider_id(state: &TuiState) -> Option<String> {
    let view = state.registry_store().load_view();
    let provider_ids: Vec<&str> = view.providers.iter().map(|p| p.id.as_str()).collect();
    pick_active_provider_id(
        Some(state.current_provider_id.as_str()),
        view.selected_provider_id.as_deref(),
        &provider_ids,
    )
}

/// wave-35c：启动同步——把 TuiState 的 current_provider_id / model 对齐注册表
/// 选中项与 selected_model_id，使 header/状态一致，并保证后续 discovery 能命中。
// 已于 wave-slash-1 批6 接线（`run_tui` 启动时调用）：注册表里持久化的选中 provider / model
// 必须真正生效，否则 header 显示与发送口径分叉（此前只有 /models、/provider 面板读注册表）。
pub(crate) fn sync_state_with_registry(state: &mut TuiState) {
    if let Some(id) = resolve_active_provider_id(state) {
        state.current_provider_id = id;
    }
    let registry = state.registry_store();
    let view = registry.load_view();
    if let Some(p) = view.providers.iter().find(|p| p.id == state.current_provider_id) {
        if let Some(sel) = p.selected_model_id.as_ref() {
            if p.models.iter().any(|m| &m.id == sel) {
                state.model = sel.clone();
            }
        }
    }
}

/// `/approve`：批准当前会话**已提交待审**的 Plan 方案（宿主盖章面，ADR 2026-11-27）。
///
/// Plan 模式下写/执行工具被硬拦截，唯一解锁路径是「用户批准 ExitPlanMode 提交的方案」
/// 或 `/plan off`。本函数就是那句"宿主盖章"：只有用户显式执行它才会发生，
/// 模型工具参数永远无法伪造。
///
/// 返回写入状态行的一次性提示文案（失败也不 panic：面板照常可用）。
pub fn approve_pending_plan(control_plane: &HostControlPlane, session_id: &str) -> String {
    let state = control_plane.plan_mode_get(session_id);
    let active = state.get("active").and_then(serde_json::Value::as_bool) == Some(true);
    let has_plan = state
        .get("plan")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|plan| !plan.trim().is_empty());
    if !active {
        return "当前会话不在 Plan 模式（/plan 进入）".to_string();
    }
    if !has_plan {
        return "当前会话还没有提交待审方案（模型调用 ExitPlanMode 后即可批准）".to_string();
    }
    match control_plane.plan_mode_review(
        session_id,
        pony_agent_core::agent::plan_mode::PlanReviewDecision::Approve,
    ) {
        Ok(_) => "已批准方案：Plan 模式已退出，写文件/跑命令已解锁".to_string(),
        Err(error) => format!("批准方案失败：{error}"),
    }
}

/// `/approve` 的落地实现：先批准方案，再把最新模式状态推给面板（失败也不 panic）。
pub(crate) fn handle_approve_command(control_plane: &HostControlPlane, state: &mut TuiState) {
    let notice = approve_pending_plan(control_plane, &state.session_id);
    state.set_status_notice(notice);
    let projection = control_plane.plan_mode_get(&state.session_id);
    state.update_plan_from_projection(&projection);
}

/// wave-38 R1.4 可测接缝：由 `TuiState` 组装发送给 `start_turn_stream` 的唯一 `TurnInput`。
///
/// 契约口径（逐字对齐现发送点，勿增删字段语义）：
/// - `workspace_id` 取 `state.active_workspace_id.clone()`（本期修复的唯一目的字段）；
/// - 其余字段与现发送点一致：`message` 透传、`display_message: None`、
///   `provider_id: Some(provider_id)`、`model_id: Some(model_id)`、
///   `reasoning_effort: state.reasoning_effort`、`workspace_mode: None`、
///   `session_id: Some(state.session_id.clone())`、`node_id: None`、
///   `history`/`images` 为空 Vec、`plan_execution_approval: None`。
pub fn build_turn_input(
    state: &TuiState,
    message: String,
    provider_id: String,
    model_id: String,
) -> TurnInput {
    TurnInput {
        message,
        display_message: None,
        provider_id: Some(provider_id),
        model_id: Some(model_id),
        reasoning_effort: state.reasoning_effort,
        workspace_mode: None,
        session_id: Some(state.session_id.clone()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: state.active_workspace_id.clone(),
        plan_execution_approval: None,
        tool_authorization_mode: Some(state.permission_mode.tool_authorization_mode().to_string()),
    }
}

/// 跨会话隔离（fail-closed）：轮次线程必须知道自己属于**哪个会话**。
///
/// 旧实现回落字面量 `"default"`：无会话事实的轮次会被注册进 `default` 分区，并让
/// `run_goal_rounds` 去读 `default` 桶里**别的会话**的目标继续跑。缺会话事实 ⇒ 直接失败
/// （调用方补发可见终态），绝不替用户挑一个会话。
pub(crate) fn require_turn_session_id(turn_input: &TurnInput) -> Result<String, String> {
    turn_input
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            "本轮流式缺少 session_id：已中止（目标与续轮都不得跨会话借用）".to_string()
        })
}

/// wave-38 D1 纯函数：恢复历史会话时的 workspace 绑定解析。
///
/// 契约口径（§5.D1，逐条对齐 E8–E12）：
/// - `session_workspace_id` 为 **已注册** id（命中 `registered_workspace_ids`）→
///   返回 `(Some(id), env cwd 对应的 PathBuf)`；`session_env_cwd` 缺失/空白 → PathBuf 回退
///   `startup_workspace_path`；
/// - `session_workspace_id` 为 `None` / 空串 / 死 id（未注册）→ 回退启动目录绑定
///   `(startup_workspace_id.map(str::to_string), startup_workspace_path.to_path_buf())`；
/// - 不产生任何写入/迁移：会话已有归属原样保留（跨表面静默迁移仍被禁止）。
pub fn resolve_resumed_workspace_binding(
    session_workspace_id: Option<&str>,
    session_env_cwd: Option<&str>,
    registered_workspace_ids: &[String],
    startup_workspace_id: Option<&str>,
    startup_workspace_path: &std::path::Path,
) -> (Option<String>, PathBuf) {
    let registered_id = session_workspace_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .filter(|id| registered_workspace_ids.iter().any(|registered| registered == id));
    match registered_id {
        Some(id) => {
            // 已注册归属：header root 取会话 env cwd；缺失/空白才回退启动目录。
            let path = session_env_cwd
                .map(str::trim)
                .filter(|cwd| !cwd.is_empty())
                .map_or_else(|| startup_workspace_path.to_path_buf(), PathBuf::from);
            (Some(id.to_string()), path)
        }
        // 无归属 / 空 id / 死 id：复用启动目录绑定（死 id 不得沿用会话残留 env cwd）。
        None => (
            startup_workspace_id.map(str::to_string),
            startup_workspace_path.to_path_buf(),
        ),
    }
}

pub(crate) fn build_control_plane(workspace: &std::path::Path, gateway_url: &str, model: &str) -> HostControlPlane {
    // 彻底复用桌面端体系：直接使用与桌面端相同的生产环境默认 SessionStore（默认加载与写入 ~/.pony-agent/sessions.sqlite 或 sessions.json）
    // 使得 TUI 创建和更新的会话在桌面端无缝可见与互通。
    // 网关 key 解析链（env > env 别名 > 遗留 ponyllm.toml）单源在 pony-provider：
    // 与 `ponycli` 共用同一条链，避免两个 bin 同机同配置拿到不同的 key。
    let api_key = pony_agent_core::agent::config::gateway_api_key_from_env_or_legacy_config();

    let resolver = DynamicProviderResolver {
        gateway_url: gateway_url.to_string(),
        api_key,
        model: model.to_string(),
        registry: ProviderRegistryStore::new(),
    };

    let runtime_builder = AgentRuntimeBuilder::desktop()
        // wave-65 C1：TUI 是**唯一**打开「审批挂起可恢复」的宿主 —— 桌面（src-tauri）与 CLI
        // 仍是默认 `false`（fail-fast `approval_resume_unavailable`，INV-2 零回归）。
        .host_approval_resume(true)
        // B148：稀疏装载——启动只读轻量元数据索引，会话内容在 hydrate 时定向装载。
        .session_store(SessionStore::open_lazy())
        .provider_resolver(Box::new(resolver))
        .workspace_root(workspace.to_path_buf());

    HostControlPlaneBuilder::desktop()
        .runtime_builder(runtime_builder)
        .build()
}

/// 启动期「首帧先画 + 控制面后台装载」。
///
/// `build_control_plane` 内部 `SessionStore::new()` 是启动路径上唯一的同步重活：真实库
/// （1.2GB / 150+ 会话 / 88k 事件）实测 3.5–5.5s 全花在 SQLite 装载与会话日志 fold 上。
/// 旧实现把它排在首帧之前 ⇒ 用户在备用屏上只看到空白，把「装载慢」感知成「初始化页慢」。
///
/// 语义与直接调用 `build_control_plane` **一致**：装载失败即启动失败（不降级成空控制面、
/// 不吞错、不重试）；装载线程 panic 经通道断开上报。
const REPAINT_INTERVAL: Duration = Duration::from_millis(80);
const LOADING_NOTICE: &str = "正在装载会话库…";

pub(crate) fn build_control_plane_after_first_frame(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    state: &mut TuiState,
) -> Result<HostControlPlane, Box<dyn std::error::Error>> {
    let workspace = state.workspace.clone();
    let gateway_url = state.gateway_url.clone();
    let model = state.model.clone();
    let (tx, rx) = channel();
    std::thread::Builder::new()
        .name("pony-tui-control-plane".to_string())
        .spawn(move || {
            let _ = tx.send(build_control_plane(&workspace, &gateway_url, &model));
        })
        .map_err(|error| format!("控制面装载线程启动失败：{error}"))?;

    // 首帧：不等装载，先把初始化页画出来。
    terminal.draw(|f| ui(f, state))?;
    // 装载期重绘节拍：既要及时响应终端 resize，也不能把静止的 splash 打成忙等。
    loop {
        match rx.recv_timeout(REPAINT_INTERVAL) {
            Ok(control_plane) => {
                // 装载期提示必须在进入主循环前清掉，否则会盖住真实的启动提示。
                state.status_notice = None;
                return Ok(control_plane);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // 每帧重设（TTL 按帧续期）：装载超过 `STATUS_NOTICE_TTL_MS` 时提示仍在，
                // 用户不会把初始化页当成卡死。
                state.set_status_notice(LOADING_NOTICE);
                terminal.draw(|f| ui(f, state))?;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err("控制面装载线程异常退出（panic），启动中止".into());
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Design tokens —— 极简克制的高级感：
//   · 单色为骨：一块近乎无色的暖黑画布 + 暖白文字，拒绝高饱和撞色；
//   · 单一强调色（骨色/bone）只用于「光标、选中、进行中」三处语义；
//   · 层级靠留白与字重，而非描边、胶囊、色块；
//   · 分隔只用 1px 发丝线（hairline），永不画整块边框卡片。
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(debug_assertions)]
pub fn audit_ask_bootstrap_enabled() -> bool {
    cfg!(debug_assertions) && std::env::var("PONY_AUDIT_ASK_BOOTSTRAP").is_ok()
}

/// 契约（修订13）：解析 `PONY_AUDIT_ASK_BOOTSTRAP` 的 JSON（`{"prompt":…,"options":[…]}`）。
///
/// 解析失败一律 `None` —— 调用方按「未启用」处理（fail-closed），不猜、不兜底造问题。
#[cfg(debug_assertions)]
pub(crate) fn audit_ask_bootstrap_arguments() -> Option<serde_json::Value> {
    let raw = std::env::var("PONY_AUDIT_ASK_BOOTSTRAP").ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let prompt = parsed.get("prompt")?.as_str()?.trim().to_string();
    if prompt.is_empty() {
        return None;
    }
    // 工具 schema 统一要求 `description`（`with_description` 注入的必填字段，模型每次调用都会带），
    // 引导也必须给出，否则在参数校验阶段就被拒（invalid_arguments），永远到不了 WaitingHost。
    let description = parsed
        .get("description")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("审计引导：拉起一次 Ask 闭环");
    let mut arguments = serde_json::json!({
        "question": prompt,
        "description": description,
    });
    if let Some(options) = parsed.get("options").and_then(|value| value.as_array()) {
        // 生产 schema 里 `ask_user.options` 是 **string 数组**（见 tools.rs 的 input_schema）。
        // 审计 env 允许写 {"label":…,"description":…} 便于人读，这里统一降维成 label 字符串；
        // 无法识别的条目 ⇒ 整体 fail-closed（返回 None），不猜。
        let mut labels: Vec<String> = Vec::with_capacity(options.len());
        for option in options {
            match option {
                serde_json::Value::String(label) => labels.push(label.clone()),
                serde_json::Value::Object(map) => {
                    labels.push(map.get("label")?.as_str()?.to_string());
                }
                _ => return None,
            }
        }
        if !labels.is_empty() {
            arguments["options"] =
                serde_json::Value::Array(labels.into_iter().map(serde_json::Value::String).collect());
        }
    }
    Some(arguments)
}

/// 契约（修订13）：用**生产 API** 造一条真实 pending Ask，之后什么都不做。
///
/// `dispatch_governed("builtin:ask_user")` 经既有治理管道判定 `WaitingHost` →
/// `persist_pending_request` 写入 kind=`Interaction` 的 PendingControlRequest；
/// 随后的面板拉起完全依赖既有 500ms `list_pending_asks` 轮询，
/// 提交走既有 `submit_ask_answers` → `answer_ask` 的真实 CAS。
/// **不往任何队列塞东西、不合成 request id、不绕过 CAS**。
#[cfg(debug_assertions)]
pub(crate) fn audit_ask_bootstrap(control_plane: &HostControlPlane, session_id: &str) {
    let Some(arguments) = audit_ask_bootstrap_arguments() else {
        eprintln!(
            "[pony-tui][audit] PONY_AUDIT_ASK_BOOTSTRAP 解析失败，按未启用处理（fail-closed）"
        );
        return;
    };
    let context = pony_agent_core::agent::dispatcher::DispatchContext {
        session_id: Some(session_id.to_string()),
        host_control_available: true,
        ..Default::default()
    };
    let outcome = control_plane.ask_dispatcher.dispatch_governed(
        pony_agent_core::agent::tool_runtime::ToolDispatchRequest {
            origin: pony_agent_core::agent::tool_runtime::InvocationOrigin::Model,
            descriptor_id: "builtin:ask_user".to_string(),
            call_id: format!("call-audit-ask-{}", uuid::Uuid::new_v4()),
            arguments,
        },
        &context,
    );
    match outcome.control_outcome {
        Some(control) if control.kind == pony_agent_core::agent::tools::ToolControlKind::WaitingHost => {
            eprintln!(
                "[pony-tui][audit] ask 引导已写入真实 pending request: {}（等待既有轮询拉起面板）",
                control.request_id
            );
        }
        other => eprintln!(
            "[pony-tui][audit] ask 引导未产生 WaitingHost（control_outcome={other:?}，\
             status={:?}，result={:?}），面板不会出现",
            outcome.execution_status,
            outcome
                .result
                .as_ref()
                .map(|result| (result.status.clone(), result.output.chars().take(200).collect::<String>()))
        ),
    }
}

/// TUI 运行日志（stderr 被 dup2 到这里）的落盘路径。
///
/// 优先级：`PONY_TUI_RUNTIME_LOG`（审计/测试注入——每个 scenario 独占一个文件，避免把历史
/// panic 算进本次结论）> `<home>/.pony-agent/tui-logs/tui-runtime.log`。
#[expect(clippy::unnecessary_wraps, reason = "保留 Option 返回以兼容调用方")]
pub(crate) fn tui_runtime_log_path() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("PONY_TUI_RUNTIME_LOG") {
        let path = PathBuf::from(explicit);
        if !path.as_os_str().is_empty() {
            return Some(path);
        }
    }
    Some(
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".pony-agent")
            .join("tui-logs")
            .join("tui-runtime.log"),
    )
}

/// 运行日志单文件上限：超过就滚动一次（`tui-runtime.log` → `tui-runtime.log.1`）。
///
/// 长期运行的 TUI 会话把 stderr 全量落入该文件，实测单个文件曾涨到 552MB 且无上限。
/// 只保留一个历史文件；多进程同时写入时，已持有旧 inode 的进程会继续写归档文件，
/// 属已知取舍（避免为此引入跨进程日志框架）。
pub(crate) const TUI_RUNTIME_LOG_MAX_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) fn rotate_runtime_log_if_oversized(path: &std::path::Path) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    if metadata.len() <= TUI_RUNTIME_LOG_MAX_BYTES {
        return;
    }
    let mut backup = path.as_os_str().to_os_string();
    backup.push(".1");
    let backup = std::path::PathBuf::from(backup);
    let _ = std::fs::remove_file(&backup);
    let _ = std::fs::rename(path, &backup);
}

#[expect(clippy::needless_pass_by_value, clippy::field_reassign_with_default, reason = "保持既有入口签名与状态初始化")]
pub(crate) fn run_tui(resume_session: Option<ResumeTarget>) -> Result<(), Box<dyn std::error::Error>> {
    // SAFETY: 仅在单线程 TUI 启动/演示初始化期修改环境变量，无并发读。
    unsafe {
        std::env::remove_var("NO_COLOR");
    }
    if std::env::var("COLORTERM").is_err() {
        // SAFETY: 仅在单线程 TUI 启动/演示初始化期修改环境变量，无并发读。
        unsafe {
            std::env::set_var("COLORTERM", "truecolor");
        }
    }
    // wave-14：非 TTY 环境（stdin 已关闭 / tmux 非交互管道）下 enable_raw_mode 会报
    // "No such device or address (os error 6)" 且诊断信息会被后续 dup2 吞进日志文件，用户侧零输出。
    // 必须在 dup2 重定向之前提前优雅退出并直接向真实 stderr 打印诊断信息。
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        eprintln!(
            "pony TUI: stdin/stdout 不是交互式终端，TUI 无法启动。\n请在真实终端中运行 `pony`，或使用 `ponycli`（非交互 CLI 入口）。"
        );
        std::process::exit(1);
    }

    // 将底层 Rust 内核对 stderr/stdout 的日志直接重定向到文件或忽略，
    // 避免 [pony-runtime]、[pony-provider] 等原生 println/eprintln 打印污染 crossterm 屏幕，
    // 防止全屏 TUI 界面被破坏退化为终端滚屏输出。
    // 日志绑定只在 unix 分支使用（dup2 重定向）；非 unix 目标（Windows CI）不进入该分支。
    let runtime_log_path = tui_runtime_log_path();
    // 轮转必须早于 witness 记录起点：轮转后本次从新文件的 0 偏移起算，
    // 上次运行残留在旧文件里的失败痕迹不会被误算进本次结论。
    if let Some(path) = runtime_log_path.as_ref() {
        rotate_runtime_log_if_oversized(path);
    }
    // 退出提示要如实说明「本次运行有没有保存失败」：记录日志起点，退出时只看新增段。
    let save_failure_witness =
        persistence_status::SaveFailureWitness::capture(runtime_log_path.as_deref());
    if let Some(path) = runtime_log_path.as_ref() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    // 只在 unix 分支被赋值；Windows 下保持不可变，否则发版构建的 `-D warnings` 会报 `unused_mut`。
    #[cfg(unix)]
    let mut stderr_redirected = false;
    #[cfg(not(unix))]
    let stderr_redirected = false;
    #[cfg(unix)]
    if let Some(path) = runtime_log_path.as_ref() {
        if let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            use std::os::unix::io::AsRawFd;
            let fd = file.as_raw_fd();
            // SAFETY: 仅在单线程 TUI 启动/演示初始化期修改环境变量，无并发读。
    unsafe {
                libc::dup2(fd, libc::STDERR_FILENO);
            }
            stderr_redirected = true;
        }
    }
    // 结构化 JSON 日志缺省写 stdout；全屏 TUI 下会把内部协议日志直接盖到消息区。
    // 仅在 stderr 已成功重定向到运行日志后才改道，避免无落点时把日志赶向可见终端。
    if stderr_redirected {
        pony_agent_core::agent::otel::log::set_stderr_output(true);
    }

    // 契约 F-D 加固：还原通道（termios 快照 + /dev/tty 写句柄）必须在 raw mode 生效前就绪；
    // 信号接管也要提前——启动期（加载 SQLite / 构建控制面，数百毫秒级）收到 SIGHUP 时，
    // 旧实现尚未安装处理器，进程被默认终止，终端就留在 raw + 备用屏 + kitty 键盘协议态。
    capture_terminal_state();
    install_shutdown_signal_handlers();
    enable_raw_mode()?;
    // 契约 F-D：raw mode 生效后**立刻**建立 RAII 守卫（早于 Terminal::new / build_control_plane）。
    // 之后任何 `?` 提前返回或 panic 都会经 Drop 恢复终端，不会把用户终端留在 raw + 备用屏。
    // 还原闭包无条件写全还原串（含键盘增强弹栈），不再依赖"push 是否成功"的共享标志。
    install_panic_restore_hook();
    let mut terminal_guard = TerminalGuard::new(restore_terminal_modes);
    let mut stdout = io::stdout();
    // 契约 F-C：启用 bracketed paste —— 大段粘贴作为单个 `Event::Paste` 送达，
    // 而不是被拆成成百上千个按键（后者会触发自动补全/回车提交等误动作）。
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    // **顺序不变量（B277）**：键盘增强 push 必须晚于 `EnterAlternateScreen`。
    // pty 代理层（herdr 0.7.5）在 pane 进入备用屏的那一刻会清掉它逐 pane 记录的 kitty
    // 标志：push 早于备用屏 ⇒ 代理退回 xterm modifyOtherKeys 编码（Shift+Enter 变成
    // `CSI 27;2;13~`），而 crossterm 0.28.1 不解析该序列 ⇒ 按键被静默丢弃（现场症状：
    // Shift+Enter / Ctrl+Enter 既不换行也不发送）。实测：push 在备用屏之后 ⇒ 代理改为
    // 发 `CSI 13;2u`（回归守卫见 `tools/tui-audit/check_shift_enter.py` 的 a2.7）。
    if let Some(flags) = keyboard_enhancement_push_flags() {
        if let Err(error) = execute!(stdout, PushKeyboardEnhancementFlags(flags)) {
            eprintln!("[pony-tui] 键盘增强协议 push 失败（降级为传统键码）：{error}");
        }
    }
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut state = TuiState::default();
    // ADR 0078：header 折叠判据在启动时冻结一次。
    state.home_dir = detect_home_dir();
    // 初始化页品牌标：终端支持 sixel / kitty / iTerm2 时用真实位图，否则回退字符画。
    // 必须在进入 alternate screen 之后、读取键盘事件之前调用（picker 会瞬时读写 stdio）。
    state.splash_image = init_splash_image();
    // 启动即与注册表对齐：`selected_provider_id` / `selected_model_id` 必须真正生效，
    // 否则 header 显示的模型与实际发送口径分叉（wave-35c 遗留：sync 函数此前无调用点）。
    sync_state_with_registry(&mut state);
    // Ctrl+D 的默认模型优先于注册表默认：偏好文件缺失时保持注册表口径不变。
    state.model_preferences = ModelPreferencesStore::new().load();
    // 本轮 C11：显示偏好（产品默认「隐藏 + 折叠」）在启动时应用；缺失/损坏回落默认值。
    state.apply_tui_preferences(&TuiPreferencesStore::new().load());
    if let Some(default_model) = state.model_preferences.default_model.clone() {
        state.model = default_model;
    }
    // 启动性能：先出首帧（初始化页），控制面在后台线程装载 —— 装载期间界面持续重绘，
    // 用户不再面对空白的备用屏。见 `build_control_plane_after_first_frame`。
    let control_plane = Arc::new(build_control_plane_after_first_frame(
        &mut terminal,
        &mut state,
    )?);

    // 契约（修订13）：审计专用 Ask 引导（仅 debug 构建 + 显式 env，fail-closed）。
    // 只负责「经生产 API 造一条真实 pending Ask」，面板/提交/CAS 全走既有链路。
    #[cfg(debug_assertions)]
    if audit_ask_bootstrap_enabled() {
        audit_ask_bootstrap(&control_plane, &state.session_id);
    }

    // wave-38 D1：启动时将当前 workspace 登记到控制面，并记住 id。
    state.active_workspace_id = control_plane
        .ensure_workspace_for_root(&state.workspace.display().to_string())
        .map(|record| record.id)
        .map_err(|error| eprintln!("[pony-tui] 启动目录登记为 workspace 失败：{error}"))
        .ok();
    // wave-38 D1：记住启动目录绑定，作为恢复「无归属/死归属」会话时的回退基准。
    state.startup_workspace_id.clone_from(&state.active_workspace_id);

    // `pony resume <id>`：workspace 归属登记完成后再装载快照（hydrate 依赖 startup_workspace_id）。
    if let Some(resume) = resume_session.as_ref() {
        state.session_id.clone_from(&resume.session_id);
        state.reset_session_scope();
        // ADR 0094：`existed` 只反映 legacy `sessions` blob 行。整包写盘曾把「别的实例
        // 建的会话」整行删掉（旧实现对齐内存快照），而规范化表里的轮次/消息仍在——
        // 于是提示里的 id 反而恢复不了。这里先按 id 从规范化表重建，再决定走向。
        let recovered = !resume.existed
            && control_plane.recover_session_from_normalized(&resume.session_id);
        if resume.existed || recovered {
            hydrate_state_from_session(&mut state, &control_plane, &resume.session_id);
            // 跨会话隔离：启动续接会话时立刻把**该会话**的 goal 装载进横幅，
            // 而不是等下一轮 `StreamCompleted` 才回读（那会表现为「目标凭空出现并自动续跑」）。
            hydrate_goal_state(&mut state, &resume.session_id);
            if recovered {
                // 索引行丢失属于「数据自愈」，必须让用户看见，否则会怀疑历史被篡改。
                state.status_text = format!("已恢复会话（索引行曾丢失，已重建）{}", resume.session_id);
                state.messages.push(ChatMessage {
                    role: MessageRole::System,
                    content: format!(
                        "会话 {} 的索引行曾丢失，已按事件表重建历史并回写。",
                        resume.session_id
                    ),
                    timestamp_ms: now_epoch_ms(),
                });
            }
        } else {
            // 显式 id 尚无落库记录：沿用该 id 开新会话，并在界面上如实说明。
            state.status_text = format!("新会话（沿用 id）{}", resume.session_id);
            state.messages.push(ChatMessage {
                role: MessageRole::System,
                content: format!(
                    "会话 {} 尚无历史记录，已沿用该 id 开始新会话。",
                    resume.session_id
                ),
                timestamp_ms: now_epoch_ms(),
            });
        }
    }

    // ADR 0074 / 契约 §6.2「恢复即重建」：启动（含 `pony resume <id>`）后立刻按持久化记录
    // 重建未决 Ask 面板，不等 500ms 轮询 —— 否则重启后用户会先看到一屏空对话，以为提问丢了。
    let _ = sync_pending_control_request(&mut state, &control_plane);

    let (tx, rx): (Sender<UiEvent>, Receiver<UiEvent>) = channel();

    // T2c：无论主循环以何种方式退出（Ctrl-C、/quit、错误 `?` 传播、panic），
    // 都必须恢复终端（disable raw mode + LeaveAlternateScreen + DisableMouseCapture + 光标可见）。
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tui_event_loop(&mut terminal, state, control_plane, rx, tx)
    }));

    eprintln!("[pony-tui] running terminal restore (T2c)");
    // wave-40 R3 + 契约 F-D：撤销键盘增强 / bracketed paste / raw mode / 备用屏 / 鼠标捕获的
    // 整串恢复已收敛进 TerminalGuard 的闭包；这里只调用一次（幂等），Drop 兜底异常路径。
    terminal_guard.restore();

    match result {
        Ok(inner) => {
            // 还原之后再把续接提示交给真实终端：此时备用屏已退出，提示才留在用户屏幕上。
            // P0：这条提示**必须与事实一致**（逻辑与顺序敏感性都在 `persistence_status` 里）。
            if let Ok(session_id) = &inner {
                persistence_status::emit_exit_hint(
                    session_id,
                    &save_failure_witness,
                    runtime_log_path.as_deref(),
                );
            }
            // wave-tui-session-resilience C8：还原与提示之后进程真正退出，
            // 杜绝「主循环已返回、在飞 provider 线程仍持有 /dev/tty」的残留进程。
            if inner.is_ok() {
                pony_agent_core::agent::otel::flush_on_exit("tui-main-loop");
                pony_agent_core::agent::otel::shutdown();
                std::process::exit(0);
            }
            inner.map(|_| ())
        }
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

#[expect(clippy::field_reassign_with_default, reason = "保持既有演示入口状态初始化")]
pub(crate) fn run_tui_demo_ask() -> Result<(), Box<dyn std::error::Error>> {
    // SAFETY: 仅在单线程 TUI 启动/演示初始化期修改环境变量，无并发读。
    unsafe {
        std::env::remove_var("NO_COLOR");
    }
    if std::env::var("COLORTERM").is_err() {
        // SAFETY: 仅在单线程 TUI 启动/演示初始化期修改环境变量，无并发读。
        unsafe {
            std::env::set_var("COLORTERM", "truecolor");
        }
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        eprintln!(
            "pony TUI: stdin/stdout 不是交互式终端，TUI 无法启动。"
        );
        std::process::exit(1);
    }

    let runtime_log_path = tui_runtime_log_path();
    if let Some(path) = runtime_log_path.as_ref() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    // 只在 unix 分支被赋值；Windows 下保持不可变，否则发版构建的 `-D warnings` 会报 `unused_mut`。
    #[cfg(unix)]
    let mut stderr_redirected = false;
    #[cfg(not(unix))]
    let stderr_redirected = false;
    #[cfg(unix)]
    if let Some(path) = runtime_log_path.as_ref() {
        if let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            use std::os::unix::io::AsRawFd;
            let fd = file.as_raw_fd();
            // SAFETY: 仅在单线程 TUI 启动/演示初始化期修改环境变量，无并发读。
    unsafe {
                libc::dup2(fd, libc::STDERR_FILENO);
            }
            stderr_redirected = true;
        }
    }
    // 与 run_tui 同一收口：仅在 stderr 已落盘时改道 JSON 日志，严禁污染备用屏。
    if stderr_redirected {
        pony_agent_core::agent::otel::log::set_stderr_output(true);
    }

    // 契约 F-D 加固（与 run_tui 同一闭合）：还原通道先于 raw mode 就绪 + panic 也还原。
    // 演示入口不接管信号（其循环不查 SHUTDOWN_REQUESTED，接管会把 Ctrl-C 吞掉）。
    capture_terminal_state();
    enable_raw_mode()?;
    install_panic_restore_hook();
    let mut terminal_guard = TerminalGuard::new(restore_terminal_modes);
    let mut stdout = io::stdout();
    // 契约 F-C：启用 bracketed paste —— 大段粘贴作为单个 `Event::Paste` 送达，
    // 而不是被拆成成百上千个按键（后者会触发自动补全/回车提交等误动作）。
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    // 顺序不变量见 `run_tui` 同名注释（B277）：push 必须晚于备用屏。
    if let Some(flags) = keyboard_enhancement_push_flags() {
        if let Err(error) = execute!(stdout, PushKeyboardEnhancementFlags(flags)) {
            eprintln!("[pony-tui] 键盘增强协议 push 失败（降级为传统键码）：{error}");
        }
    }
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut state = TuiState::default();
    // ADR 0078：与 `run_tui` 同口径，header 折叠判据启动即冻结。
    state.home_dir = detect_home_dir();
    let control_plane = Arc::new(build_control_plane(&state.workspace, &state.gateway_url, &state.model));

    // 预注入 Ask 问题供打磨验证与截图
    let q = AskUserQuestion {
        id: "target_arch".to_string(),
        header: Some("架构与模块选择".to_string()),
        question: "请选择本次交付的执行架构与部署策略：".to_string(),
        multi_select: false,
        options: vec![
            QuestionOption {
                label: "单体轻量架构 (Standalone)".to_string(),
                description: Some("快速轻量启动，无需外部服务依赖".to_string()),
            },
            QuestionOption {
                label: "微服务分布式架构 (Microservices)".to_string(),
                description: Some("高可用集群部署，支持横向弹性扩展".to_string()),
            },
            QuestionOption {
                label: "边缘节点就近调度 (Edge Worker)".to_string(),
                description: Some("超低时延接入，贴近用户地域就近计算".to_string()),
            },
        ],
    };
    state.start_ask_user("demo-ask-101".to_string(), vec![q]);

    let (tx, rx): (Sender<UiEvent>, Receiver<UiEvent>) = channel();

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tui_event_loop(&mut terminal, state, control_plane, rx, tx)
    }));

    // 契约 F-D：恢复统一走守卫（幂等；Drop 兜底 panic / `?` 路径，避免二次恢复）。
    terminal_guard.restore();

    match result {
        Ok(inner) => inner.map(|_| ()),
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

/// 契约 F-J：把远程发现的模型 id 写入 `view` 中指定 provider 的 `models`。
///
/// **职责边界**：只做**内存视图变换** —— 不读注册表、不落盘、不碰 UI 状态。
/// 持久化由调用方执行（`ProviderRegistryStore::save_view(view)`），面板/状态刷新同样由调用方负责。
///
/// 语义：
/// - 发现结果只决定「有哪些模型、按什么顺序」：**已登记条目整条原样保留**（能力声明 /
///   上下文窗口 / 温度 / 预设都是逐模型的个体事实）。旧实现用首个模型当模板重建全部条目，
///   于是用户在 `/models` 面板 `w` 里声明的窗口会在下一次模型发现（打开面板即触发）时被
///   静默改回模板值——「改完退出面板又回到默认值」的真因；
/// - 新出现的 id 仍以既有首个条目为模板克隆（保留协议 / 能力族语义），但**不继承模板的窗口
///   声明**：从未被编辑过的新模型应继续跟随自身能力预设，而不是被写成别人的数字；
///   无模板时按 OpenAiCompletions 兜底构造合法条目；
/// - **幂等**：同一 `(provider_id, models)` 重复调用结果一致（不追加、不改变顺序）；
/// - `provider_id` 不在 `view` 中 ⇒ `Err`，且 `view` **保持原样**（半写入会让注册表状态不可预期）。
pub fn apply_models_discovered(
    view: &mut ProviderRegistryView,
    provider_id: &str,
    models: &[String],
) -> Result<(), String> {
    let Some(provider) = view.providers.iter_mut().find(|p| p.id == provider_id) else {
        return Err(format!(
            "provider {provider_id} 不在注册表中；模型发现结果未写入"
        ));
    };
    let existing = std::mem::take(&mut provider.models);
    let template = existing.first().cloned();
    let protocol = provider.protocol.clone();
    let mut reused = vec![false; existing.len()];
    provider.models = models
        .iter()
        .map(|id| {
            // 已登记条目优先：id 命中在前（稳定主键），线上模型名兜底（id 可能被归一化重写）。
            let matched = existing.iter().enumerate().position(|(index, model)| {
                !reused[index] && (model.id == *id || model.model == *id)
            });
            if let Some(index) = matched {
                reused[index] = true;
                return existing[index].clone();
            }
            match &template {
                Some(t) => {
                    let mut model = t.clone();
                    model.id.clone_from(id);
                    model.name.clone_from(id);
                    model.model.clone_from(id);
                    // 窗口是逐模型声明：新条目不得顶替模板的数字，交回能力预设决定。
                    model.capabilities.context_window_tokens = None;
                    model
                }
                None => ProviderModelConfig {
                    id: id.clone(),
                    name: id.clone(),
                    model: id.clone(),
                    temperature: 0.2,
                    max_output_tokens: 8192,
                    capability_preset: ProviderCapabilityPreset::Auto,
                    reasoning_effort: None,
                    reasoning_budget_tokens: None,
                    protocol: Some(protocol.clone()),
                    base_url: None,
                    capabilities: pony_agent_core::agent::config::ProviderModelCapabilities::default(),
                },
            }
        })
        .collect();
    Ok(())
}

/// wave-35：后台线程远程拉取 provider 模型目录（15s 超时、自带错误语义）。
/// 复用 fetch_model_ids；成功/失败均经 UiEvent 回主循环，UI 线程不阻塞。
pub(crate) fn spawn_model_discovery(_state: &TuiState, tx: &Sender<UiEvent>, provider_id: &str) {
    let registry = ProviderRegistryStore::new();
    let (protocol, base_url, auth_type) = {
        let view = registry.load_view();
        if let Some(p) = view.providers.iter().find(|p| p.id == provider_id) {
            (p.protocol.clone(), p.base_url.clone(), p.auth_type.clone())
        } else {
            let _ = tx.send(UiEvent::ModelsDiscoverFailed {
                provider_id: provider_id.to_string(),
                error: "provider 不在注册表中".to_string(),
            });
            return;
        }
    };
    let api_key = registry.provider_api_key(Some(provider_id)).unwrap_or_default();
    let provider_id = provider_id.to_string();
    let tx = tx.clone();
    std::thread::spawn(move || {
        let _guard = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
        match pony_agent_core::agent::provider::fetch_model_ids(&protocol, &base_url, &auth_type, &api_key) {
            Ok(ids) => {
                let _ = tx.send(UiEvent::ModelsDiscovered { provider_id, ids });
            }
            Err(error) => {
                let _ = tx.send(UiEvent::ModelsDiscoverFailed { provider_id, error });
            }
        }
    });
}

/// 契约 F-M：当前问题已选中的选项索引。
///
/// 未选中 / 选中「自定义输入」槽位 / 无选项 ⇒ `None`（让 `ask_submit_verdict` 拒绝空白提交）。
pub(crate) fn ask_selected_index(ask: &AskUserState) -> Option<usize> {
    let question = ask.current_question()?;
    if question.options.is_empty() || ask.is_custom_input_active {
        return None;
    }
    if question.multi_select {
        // 多选：有任何勾选就以勾选为准；一个都没勾时把**焦点项**当作本次选择 ——
        // 否则「Enter 提交」在未勾选的多选问题上只会报错，与提示语义相悖。
        ask.multi_selected_indices
            .iter()
            .copied()
            .min()
            .or_else(|| {
                (ask.selected_option_index < question.options.len()).then_some(ask.selected_option_index)
            })
    } else if ask.selected_option_index < question.options.len() {
        Some(ask.selected_option_index)
    } else {
        None
    }
}

/// 契约 F-M：当前问题的答案取值（自由输入优先，其次多选 / 单选标签）。
///
/// 多选按**选项在面板里的顺序**输出（不是勾选顺序）：模型读到的多选答案必须与它给出的
/// options 顺序一致，否则「先勾 B 再勾 A」会让答案序列随机化。
pub(crate) fn ask_answer_values(ask: &AskUserState) -> Vec<String> {
    let typed = ask.custom_input.trim();
    if ask.is_custom_input_active && !typed.is_empty() {
        return vec![typed.to_string()];
    }
    let Some(question) = ask.current_question() else {
        return Vec::new();
    };
    if question.multi_select {
        let mut indices = ask.multi_selected_indices.clone();
        indices.sort_unstable();
        indices.dedup();
        if indices.is_empty() {
            // 与 `ask_selected_index` 同口径：未勾选任何项时提交焦点项，避免空答案蒙混提交。
            indices.push(ask.selected_option_index);
        }
        indices
            .iter()
            .filter_map(|&index| question.options.get(index).map(|option| option.label.clone()))
            .collect()
    } else {
        question
            .options
            .get(ask.selected_option_index)
            .map(|option| vec![option.label.clone()])
            .unwrap_or_default()
    }
}

/// 契约 F-M：多问答案 → 提交载荷。
///
/// 单问保持既有 `{"answer": "<首个取值>"}` 形状（向后兼容控制面/图运行的消费口径）；
/// 多问在其上追加 `answers: [{questionId, values}]`（附加键，不改旧键语义）。
pub(crate) fn ask_answer_json(answers: &[(String, Vec<String>)]) -> serde_json::Value {
    let first_value = answers
        .first()
        .and_then(|(_, values)| values.first().cloned())
        .unwrap_or_default();
    if answers.len() <= 1 {
        // 多选（单问多值）必须把**全部**选中项一起交回：只留首个取值等于把用户的其余勾选
        // 静默丢掉，模型只能看到半个答案。单值维持既有 `{"answer": …}` 形状不变。
        let selected = answers
            .first()
            .map(|(_, values)| values.clone())
            .unwrap_or_default();
        if selected.len() <= 1 {
            return serde_json::json!({ "answer": first_value });
        }
        return serde_json::json!({ "answer": first_value, "values": selected });
    }
    serde_json::json!({
        "answer": first_value,
        "answers": answers
            .iter()
            .map(|(question_id, values)| serde_json::json!({
                "questionId": question_id,
                "values": values,
            }))
            .collect::<Vec<_>>(),
    })
}

/// 把已失效的待决控制请求收口：清句柄 + 上屏**中文**失效文案。
///
/// ADR 0074：客户端不再对宿主做「过期对账」（`expire_asks` 已退化为 GC，不是作答裁决），
/// 面板消失只由宿主生命周期驱动 —— 请求不在 `Pending` 列表里即已收口，客户端只需呈现结论。
///
/// **不收面板**：收口统一由调用点做一次，避免 `end_overlay()` 被重复调用把覆盖层栈多弹一层
/// （会静默丢掉进入面板前的模式，例如 Plan）。
pub(crate) fn close_stale_pending_request(state: &mut TuiState) {
    // R3（F3）：文案按句柄种类选（审批说「本轮不会自动继续」，提问说「已同步最新待处理请求」）。
    let notice = stale_pending_notice(state.pending_request.as_ref());
    state.pending_request = None;
    state.set_status_notice(notice.to_string());
    state.messages.push(ChatMessage {
        role: MessageRole::System,
        content: notice.to_string(),
        timestamp_ms: now_epoch_ms(),
    });
}

/// 关闭当前控制请求覆盖层（仅当确实处于该覆盖层：`end_overlay()` 会从栈里回弹）。
pub(crate) fn close_pending_request_overlay(state: &mut TuiState) {
    match state.mode {
        InteractionMode::PermissionApproval => state.cancel_permission_approval(),
        InteractionMode::AskUserQuestion => state.cancel_ask_user(),
        _ => {}
    }
}

/// 同步当前会话的待决宿主控制请求（Ask / Approval）→ 面板：**生命周期驱动，无墙钟判定**。
///
/// 这是「恢复即重建」（ADR 0074 / 契约 §6.2）的**唯一**入口 —— 启动、`pony resume <id>`、
/// `/resume`、队友会话切换、返回主会话、`turn:suspended` 事件与 500ms 轮询都调它。判定全部
/// 来自宿主快照（只列 `Pending`）：
///
/// * 句柄对应请求仍在快照里 ⇒ 保持不动（同一 `request_id` 只允许一个面板，绝不重复 `start_*`，
///   否则覆盖层栈会被多压一层、Esc 一次退不干净）；
/// * 句柄对应请求已不在快照里 ⇒ 生命周期已收口（Answered / Cancelled / Superseded / Orphaned）
///   ⇒ 收面板 + 中文提示。客户端**不再**自行 `expire_asks` 判死；
/// * 无句柄且不在面板态 ⇒ 用快照首项重建面板（重启后未决 Ask 就是靠这条路径重新出现）。
///
/// 返回 `true` 表示界面状态发生变化（调用方据此置脏重绘）。
pub(crate) fn sync_pending_control_request(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
) -> bool {
    let snapshot = control_plane.list_pending_asks(Some(state.session_id.as_str()));
    // wave-65 C4 + R2（F4）：把审批（`Approval`）项并入同一份待决快照，**审批优先、Ask 在后**
    // （契约 C4 原文；审批是用户刚触发的一次阻塞决策，Ask 可以等）。
    // 为什么必须合并：`pending_panel_should_close` 只按 `request_id` 判定「是否仍在待决」，
    // 审批项若不在快照里，刚开出来的审批面板会在下一次同步时被判成「已收口」而误关。
    let approvals = control_plane.list_pending_approvals(state.session_id.as_str());
    let mut merged: Vec<serde_json::Value> = Vec::new();
    merged.extend(approvals.as_array().cloned().unwrap_or_default());
    merged.extend(snapshot.as_array().cloned().unwrap_or_default());
    let items: &[serde_json::Value] = merged.as_slice();

    // 1) 已有面板：请求仍在待决集合里 ⇒ 保持；已被宿主收口 ⇒ 依据真实生命周期精准收口。
    if pending_panel_should_close(items, state.pending_request.as_ref()) {
        let Some(handle) = state.pending_request.clone() else {
            // `pending_panel_should_close(None)` 恒 false：这里只是防御，绝不臆造收口。
            return false;
        };
        if handle.is_approval {
            // 审批有墙钟 TTL 语义（Wave 65 R3）：到期/收口走审批专属文案。
            close_stale_pending_request(state);
            close_pending_request_overlay(state);
            return true;
        }
        return settle_ask_panel_by_lifecycle(state, control_plane, &handle);
    }
    if state.pending_request.is_some() {
        return false;
    }
    // 2) 覆盖层已被其它模态占用（审批弹窗、`--demo-ask-user` 演示面板、无句柄的问答面板）：
    //    不抢、不重复建 —— 演示面板本就没有宿主句柄，抢开会让它闪断。
    if state.mode == InteractionMode::PermissionApproval
        || state.mode == InteractionMode::AskUserQuestion
    {
        return false;
    }
    // 3) 从宿主快照重建面板。
    let Some(first) = items.first() else {
        return false;
    };
    let Some(handle) = pending_ui_request_from_value(first) else {
        return false;
    };
    state.pending_request = Some(handle.clone());
    if handle.is_approval {
        let request = permission_request_from_pending(first, &state.session_id);
        state.start_permission_approval(request);
    } else {
        let question = ask_question_from_pending(first);
        state.start_ask_user(handle.request_id, vec![question]);
    }
    true
}

/// Ask 面板收口：只认持久化层的**真实生命周期**，不拿「不在快照里」当失效证据。
///
/// - `Ok(Some(Pending))`：快照缺失只是读偏/竞争 ⇒ 保持面板，绝不误关；
/// - `Ok(终态 / None)`：按终态选**中性**文案后收口（不注入 System 消息，不刷屏）；
/// - `Err(_)`：生命周期读不到 ⇒ 同样**不关**面板，只在状态行提示并留结构化日志
///   （同一失败只提示一次，避免 500ms 轮询把日志刷爆）。
pub(crate) fn settle_ask_panel_by_lifecycle(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    handle: &PendingUiRequest,
) -> bool {
    match control_plane.get_ask_lifecycle_state(&state.session_id, &handle.request_id) {
        Ok(Some(AskLifecycleState::Pending)) => false,
        Ok(lifecycle) => {
            eprintln!(
                "[pony-tui] ask_settled: request={} state={:?} reason=absent_from_pending_snapshot",
                handle.request_id, lifecycle
            );
            state.pending_request = None;
            close_pending_request_overlay(state);
            state.set_status_notice(ask_settled_notice(lifecycle).to_string());
            true
        }
        Err(error) => {
            // 读失败 ≠ 已收口：绝不静默关掉用户的提问（状态行提示一次即可）。
            if state
                .status_notice
                .as_ref()
                .map(|(text, _)| text.as_str())
                != Some(ASK_LIFECYCLE_READ_FAILED_NOTICE)
            {
                eprintln!(
                    "[pony-tui] ask_lifecycle_read_failed: request={} reason={error}",
                    handle.request_id
                );
                state.set_status_notice(ASK_LIFECYCLE_READ_FAILED_NOTICE.to_string());
                return true;
            }
            false
        }
    }
}

/// 把控制面错误转成用户可见文案：一律中文，宿主英文内部串只进运行时日志
/// （stderr → `tui-runtime.log`）供排障，**绝不上屏**（契约 §6.5）。
///
/// 与 [`close_stale_pending_request`] 一样**不收面板**：调用点各自收口一次。
///
/// `handle` 由调用方**在清句柄之前**取快照传进来：作答成功路径会先清 `state.pending_request`
/// 再 resume，若此处回读 state 就会丢掉 `request_id`/`is_approval`，只能退回「原因不明」的兜底文案。
#[expect(clippy::needless_pass_by_value, reason = "保持控制请求错误上报签名")]
pub(crate) fn report_control_request_error(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    action: &str,
    error: &str,
    handle: Option<PendingUiRequest>,
) {
    eprintln!("[pony-tui] {action}: {error}");
    // CAS 家族（已被处理/忽略/取代、版本或 nonce 不符）⇒ 按**真实生命周期**选文案；
    // 其余（序列化/IO 等）也只给中文结论，原始串仅进运行时日志。
    let content = if is_stale_control_request_error(error) {
        let notice = match handle {
            Some(ref handle) if handle.is_approval => APPROVAL_STALE_NOTICE.to_string(),
            Some(ref handle) => {
                match control_plane.get_ask_lifecycle_state(&state.session_id, &handle.request_id) {
                    Ok(lifecycle) => {
                        eprintln!(
                            "[pony-tui] ask_settled: request={} state={:?} reason=control_request_error",
                            handle.request_id, lifecycle
                        );
                        ask_settled_notice(lifecycle).to_string()
                    }
                    Err(read_error) => {
                        eprintln!(
                            "[pony-tui] ask_lifecycle_read_failed: request={} reason={read_error}",
                            handle.request_id
                        );
                        ASK_STALE_NOTICE.to_string()
                    }
                }
            }
            // 句柄未知（兼容旧宿主/演示面板）：只给中性结论，不再断言「失效」。
            None => ASK_STALE_NOTICE.to_string(),
        };
        state.pending_request = None;
        notice
    } else {
        format!("{action}，请重试（详情见 tui-runtime.log）")
    };
    state.set_status_notice(content.clone());
    state.messages.push(ChatMessage {
        role: MessageRole::System,
        content,
        timestamp_ms: now_epoch_ms(),
    });
}

/// C2（ask-resume）：作答成功后的**宿主续轮提示**——固定非空文案。
///
/// 为什么必须非空：`runtime.prepare_turn` 的 `reject_empty` 会直接拒绝空 message。
/// 为什么是常量而不是用户输入：续轮不是新的用户发言，**不得** `add_user_message` 到界面
/// （否则会在消息区凭空多出一个用户气泡）。
/// 续轮文案的**唯一真值源在会话库**（`is_host_continuation_prompt` 据此判定标题/轮次
/// 污染），此处直接引用库常量，避免两处文案漂移。
pub(crate) const ASK_RESUME_CONTINUATION_PROMPT: &str =
    pony_agent_core::agent::session::ASK_RESUME_CONTINUATION_PROMPT;

/// C2：挂起请求**没有 run 身份**时的可读提示（C3 已在运行时侧 fail-closed，这里只是兜底上屏，
/// 绝不允许出现「作答了但界面上什么都不发生」的静默态）。
pub(crate) const ASK_RESUME_UNAVAILABLE_NOTICE: &str =
    "该提问缺少可恢复的执行上下文，本轮无法自动继续；请重新发起该操作（详情见 tui-runtime.log）。";

/// wave-65 C4（run-bound）：审批决策已收口但**缺少 run 身份**时的可读提示。
///
/// fail-closed：没有 run 就没有可续跑的上下文；绝不静默回落「新起一轮」（那会让批准与挂起回合
/// 脱钩，退化成再审批循环），也不静默停住。审批请求已由决策面收口 ⇒ 工具不会被放行（INV-1）。
pub(crate) const APPROVAL_RESUME_UNAVAILABLE_NOTICE: &str =
    "该审批缺少可恢复的执行上下文（run 身份缺失），本轮无法自动继续；工具未被放行，请重新发起该操作（详情见 tui-runtime.log）。";

/// wave-65 C4：审批**批准**后的固定宿主续轮文案（常量，非用户输入）。
///
/// 为什么必须非空：`runtime.prepare_turn` 的 `reject_empty` 会拒绝空 message。
/// 为什么是常量：续轮不是新的用户发言，**不得** `add_user_message`（否则凭空多一个用户气泡）。
pub(crate) const APPROVAL_APPROVED_CONTINUATION_PROMPT: &str =
    pony_agent_core::agent::session::APPROVAL_APPROVED_CONTINUATION_PROMPT;

/// wave-65 C4：审批**拒绝**后的固定宿主续轮文案（让模型换条路，而不是静默停住）。
pub(crate) const APPROVAL_DENIED_CONTINUATION_PROMPT: &str =
    pony_agent_core::agent::session::APPROVAL_DENIED_CONTINUATION_PROMPT;

/// wave-65 C4：`PermissionChoice` → 续轮文案（纯函数，可单测：两文案非空且互不相同）。
pub fn approval_continuation_prompt(choice: PermissionChoice) -> &'static str {
    match choice {
        PermissionChoice::AllowOnce | PermissionChoice::AllowSession => {
            APPROVAL_APPROVED_CONTINUATION_PROMPT
        }
        PermissionChoice::Deny => APPROVAL_DENIED_CONTINUATION_PROMPT,
    }
}

/// wave-65 R2（F3）：一次审批决策的**结构化计划**（纯数据，生产与单测共用同一口径）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalPlan {
    /// `Some(path)` = `AllowOnce` 且为路径授权审批时写入单路径 `read` 作用域授权；
    /// `AllowSession` / 无路径 / `Deny` 均为 `None`。
    pub authorize: Option<String>,
    /// `AllowSession` 且为路径授权审批时为 `true`：授予本会话工作区外读取权限（仅内存，不持久化）。
    pub session_external_read: bool,
    /// `AllowSession` 且为非路径审批时为 `Some(descriptor_id)`：授予本会话该工具免审批（仅内存，不持久化）。
    pub session_tool_descriptor: Option<String>,
    /// 决策成功后的固定宿主续轮文案。
    pub prompt: &'static str,
}

/// F-12：被挂起回合的续轮上下文（审批续轮用它把原用户指令带回模型面）。
///
/// 为什么需要：被挂起的回合**从不 commit**（无 assistant 消息 / 无 `turn_end` / 无 history
/// node），审批续轮的消息只从已提交历史重建 ⇒ 该回合的用户原始指令在续轮请求里完全缺席
/// （现场反例 `pa_01a1e905` 的 `turn-45f905c5`），模型退回上一轮任务。这里在挂起瞬间
/// 捕获「本回合 turn_id + 最近一条非空用户指令」，由续轮一次性消费。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuspendedTurnContext {
    pub turn_id: String,
    pub user_message: String,
}

/// 把"被挂起回合的原用户指令"与"宿主续轮文案"拼成模型面正文（提示词上下文），
/// 让批准/拒绝续轮不丢原任务意图。context 缺失或指令为空白 ⇒ 原样返回 prompt（fail-open，保持旧行为）。
///
/// 输出格式（契约 C6，逐字）：
/// ```text
/// 【挂起前用户指令（宿主补录）】
/// <user_message.trim()>
///
/// 【宿主续轮】
/// <prompt>
/// ```
pub fn compose_approval_resume_message(context: Option<&SuspendedTurnContext>, prompt: &str) -> String {
    let Some(context) = context else {
        return prompt.to_string();
    };
    let instruction = context.user_message.trim();
    // fail-open：空白指令不得产出「只有段标的空壳」（旧行为逐字保留）。
    if instruction.is_empty() {
        return prompt.to_string();
    }
    // 版式与段标真值源在会话库（`session::host_resume`），此处只消费不复制文案。
    pony_agent_core::agent::session::host_resume::compose_host_continuation(instruction, prompt)
}

/// wave-65 R2（F3）：从**待决快照项**推导审批计划（唯一决策口径，纯函数、可单测）。
///
/// - `AllowOnce`：若存在 `options.path` 则写单路径 `read` 作用域授权（不回退 `callId`）；
/// - `AllowSession`：
///   - 若存在 `options.path` ⇒ 授予本会话工作区外读取权限（`session_external_read = true`，不写全局单路径表）；
///   - 否则 ⇒ 提取 `descriptorId`，授予本会话该工具免审批（`session_tool_descriptor`）；
/// - `Deny`：所有授权字段均为 `None` / `false`。
pub fn approval_plan(snapshot: &serde_json::Value, choice: PermissionChoice) -> ApprovalPlan {
    let prompt = approval_continuation_prompt(choice);
    let path = snapshot
        .get("options")
        .and_then(|options| options.get("path"))
        .and_then(|path| path.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let descriptor_id = snapshot
        .get("descriptorId")
        .and_then(|id| id.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    match choice {
        PermissionChoice::AllowOnce => ApprovalPlan {
            authorize: path,
            session_external_read: false,
            session_tool_descriptor: None,
            prompt,
        },
        PermissionChoice::AllowSession => {
            if path.is_some() {
                ApprovalPlan {
                    authorize: None,
                    session_external_read: true,
                    session_tool_descriptor: None,
                    prompt,
                }
            } else {
                ApprovalPlan {
                    authorize: None,
                    session_external_read: false,
                    session_tool_descriptor: descriptor_id,
                    prompt,
                }
            }
        }
        PermissionChoice::Deny => ApprovalPlan {
            authorize: None,
            session_external_read: false,
            session_tool_descriptor: None,
            prompt,
        },
    }
}

/// 把已解析出的结构化授权路径（`PermissionRequest::approval_path`）与工具描述符重新投影成快照形状，
/// 让 [`approval_plan`] 成为**唯一**决策口径（生产与单测走同一条路径，避免两套语义）。
pub(crate) fn approval_snapshot_hint(state: &TuiState) -> serde_json::Value {
    let descriptor_id = state
        .permission_state
        .as_ref()
        .and_then(|perm| perm.request.descriptor_id.clone());
    let path = state
        .permission_state
        .as_ref()
        .and_then(|perm| perm.request.approval_path.clone());
    match (path, descriptor_id) {
        (Some(path), Some(desc)) => serde_json::json!({
            "descriptorId": desc,
            "options": { "path": path }
        }),
        (Some(path), None) => serde_json::json!({
            "options": { "path": path }
        }),
        (None, Some(desc)) => serde_json::json!({
            "descriptorId": desc,
            "options": {}
        }),
        (None, None) => serde_json::json!({ "options": {} }),
    }
}

/// wave-65 C4：**审批决策纯接缝**（按键分支与单测共用这一条路径）。
///
/// 契约 `.dev-team/contract-matrix-approval-resume.md` §2 C4（含 R2 修正）：决策逻辑抽成可测纯函数
/// （真实 control plane 驱动），返回**续轮文案**。
/// - `Some(prompt)` = 需要续轮（批准：`AllowOnce` 写单路径 `authorize_path(path,"read")`，
///   `AllowSession` 写仅内存会话级授权，再 `approve_control_request`；拒绝：`cancel_approval_request`），
///   由调用方经 [`dispatch_approval_resume`] 投递 `UiEvent::ApprovalResumeTurn { prompt, run_id }`
///   （`run_id` 缺失 ⇒ fail-closed，不投递）；
/// - `None` = 不需要/不能续轮（无审批句柄，或失败已上屏中文提示，绝不静默）。
///
/// INV-1：批准**只**授予读/会话级免审批权限，绝不扩大外部写权限；
/// INV-4：拒绝与批准共用同一 CAS 闸门，先到者终结请求。
pub fn apply_approval_decision(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    choice: PermissionChoice,
) -> Option<String> {
    let (request_id, version) = state
        .pending_request
        .as_ref()
        .filter(|handle| handle.is_approval)
        .map(|handle| (handle.request_id.clone(), handle.version))?;
    // 失败上报要在清句柄之前拿到句柄快照：审批与 Ask 的文案不得互相顶替。
    let report_handle = state.pending_request.clone();
    let plan = approval_plan(&approval_snapshot_hint(state), choice);
    let session_id = state
        .permission_state
        .as_ref()
        .map(|perm| perm.request.session_id.trim())
        .filter(|id| !id.is_empty())
        .unwrap_or(state.session_id.trim())
        .to_string();
    // 先写授权，再消费审批请求：顺序反了会让「已批准但工具仍被拒绝」。
    if let Some(path) = plan.authorize.as_deref() {
        if let Err(error) = control_plane.authorize_path(path, "read") {
            report_control_request_error(
                state,
                control_plane,
                "审批授权失败",
                &error,
                report_handle,
            );
            return None;
        }
    }
    if plan.session_external_read {
        if let Err(error) = control_plane.authorize_session_external_read(&session_id) {
            report_control_request_error(
                state,
                control_plane,
                "会话授权失败",
                &error,
                report_handle,
            );
            return None;
        }
    }
    if let Some(descriptor_id) = plan.session_tool_descriptor.as_deref() {
        if let Err(error) = control_plane.authorize_session_tool(&session_id, descriptor_id) {
            report_control_request_error(
                state,
                control_plane,
                "会话工具授权失败",
                &error,
                report_handle,
            );
            return None;
        }
    }
    match choice {
        PermissionChoice::AllowOnce | PermissionChoice::AllowSession => {
            if let Err(error) = control_plane.approve_control_request(&request_id, version) {
                report_control_request_error(
                    state,
                    control_plane,
                    "审批同意失败",
                    &error,
                    report_handle,
                );
                return None;
            }
        }
        PermissionChoice::Deny => {
            if let Err(error) = control_plane.cancel_approval_request(&request_id, version) {
                report_control_request_error(
                    state,
                    control_plane,
                    "审批拒绝失败",
                    &error,
                    report_handle,
                );
                return None;
            }
        }
    }
    Some(plan.prompt.to_string())
}

/// wave-65 C4（run-bound）：把**已成功**的审批决策派发成续轮事件（按键分支的唯一出口）。
///
/// - `Some(run_id)` ⇒ 投递 [`UiEvent::ApprovalResumeTurn`]，续轮由事件循环钉死在该 run 上
///   （[`HostControlPlane::continue_approval_resume_turn_stream`]）；
/// - `None`（C3 投影缺 `runId`）⇒ **fail-closed**：不投递续轮事件（绝不静默回落新起一轮），
///   上屏中文提示 + 结构化日志。决策面已收口 ⇒ 工具不会被放行执行（INV-1）。
pub(crate) fn dispatch_approval_resume(
    state: &mut TuiState,
    tx: &Sender<UiEvent>,
    prompt: Option<String>,
    run_id: Option<String>,
) {
    let Some(prompt) = prompt else {
        return;
    };
    if let Some(run_id) = run_id {
        let _ = tx.send(UiEvent::ApprovalResumeTurn { prompt, run_id });
    } else {
        eprintln!(
            "[pony-tui] approval_resume_unavailable: reason=no_run_identity (fail-closed, no new turn)"
        );
        state.set_status_notice(APPROVAL_RESUME_UNAVAILABLE_NOTICE.to_string());
        state.messages.push(ChatMessage {
            role: MessageRole::System,
            content: APPROVAL_RESUME_UNAVAILABLE_NOTICE.to_string(),
            timestamp_ms: u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0),
        });
    }
}

/// F-12（C8/B3）：审批续轮的 `TurnInput` 组装（唯一生产口径，事件循环与单测共用同一符号）。
///
/// 两条不可替换的语义：
/// - `message` 必须是「原用户指令 + 宿主续轮文案」的组合正文（模型面），由
///   [`TuiState::take_approval_resume_message`] 一次性消费捕获；
/// - `display_message` **必须为 `None`**：运行时落库 user 行取 `display_message`
///   （`runtime/turn_prep.rs` 的回落 + `runtime/turn_persist.rs` 的 append），置 `Some` 会让
///   历史里只留宿主文案，下一轮又从历史重建 ⇒ F-12 只修一轮。
pub(crate) fn build_approval_resume_turn_input(
    state: &mut TuiState,
    prompt: &str,
    provider_id: String,
    model_id: String,
) -> TurnInput {
    let model_message = state.take_approval_resume_message(prompt);
    let mut input = build_turn_input(state, model_message, provider_id, model_id);
    // B1：落库取 display_message ⇒ 置 None 才会把组合正文写进历史（也借此让界面无用户气泡）。
    input.display_message = None;
    input
}

/// 契约 F-M：**全部问题答完后**一次性提交答案并恢复任务流。
///
/// 中途推进（`NextQuestion::Advance`）不得走到这里 —— 否则控制面会拿着半份答案继续执行。
///
/// C2 返回值语义：`Some(run_id)` = `answer_ask` 与 `graph_resume_ask` 均成功，**需要续轮**，
/// 由调用方把续轮派发到事件循环（见 `UiEvent::AskResumeTurn`）；`None` = 不需要/不能续轮
/// （作答失败或无 run 身份，两种情形都已上屏可读提示）。按键分支**绝不**同步跑 turn。
pub(crate) fn submit_ask_answers(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    tx: &Sender<UiEvent>,
    answers: Vec<(String, Vec<String>)>,
) -> Option<String> {
    let (request_id, version, run_id) = state
        .pending_request
        .as_ref()
        .filter(|handle| !handle.is_approval)
        .map(|handle| {
            (
                handle.request_id.clone(),
                handle.version,
                handle.run_id.clone(),
            )
        })?;
    // ADR 0074：无本地墙钟守卫。可否作答只由宿主生命周期决定（仍为 `Pending` 就能提交）。
    // 契约 §4：CAS 是**作用域**四元组，作用域由 `answer_ask_in_session(state.session_id, ..)`
    // 直接透传 —— 客户端不再自行预判（那会与宿主真值双份维护并可能误拒合法作答）；
    // 冲突/越权一律由宿主以稳定错误码拒绝，再由 `report_control_request_error` 转成中文文案。
    let answer_json = ask_answer_json(&answers);
    let mut resume_target: Option<String> = None;
    // F2（复审）：作答成功后本端会**立刻**清句柄（消除 500ms 轮询抢跑），因此必须在清之前
    // 把句柄快照留给失败上报 —— 否则 resume 失败时回读 state 只能得到「原因不明」的兜底文案。
    let submitted_handle = state.pending_request.clone();
    match control_plane.answer_ask_in_session(
        &state.session_id,
        &request_id,
        version,
        answer_json.clone(),
    ) {
        Ok(_) => {
            state.pending_request = None;
            state.cancel_ask_user();
            if let Some(run_id) = run_id {
                    // 查找该 ask wait 当前绑定的期望版本；缺失时回退到提交时的版本。
                    let waits_val = control_plane.graph_list_ask_waits(&run_id);
                    let resume_version = waits_val
                        .as_array()
                        .and_then(|waits| {
                            waits.iter().find(|wait| {
                                wait.get("requestId").and_then(|value| value.as_str())
                                    == Some(request_id.as_str())
                            })
                        })
                        .and_then(|wait| {
                            wait.get("expectedVersion")
                                .and_then(serde_json::Value::as_u64)
                        })
                        .unwrap_or(version);
                    match control_plane.graph_resume_ask(
                        &run_id,
                        &request_id,
                        resume_version,
                        answer_json,
                    ) {
                        // 作答成功 ≠ 本轮已继续：这里只登记「需要续轮」，由事件循环发起。
                        Ok(_) => resume_target = Some(run_id),
                        Err(error) => {
                            report_control_request_error(
                                state,
                                control_plane,
                                "恢复任务流失败",
                                &error,
                                submitted_handle,
                            );
                        }
                    }
            } else {
                    // 挂起请求没有 run 身份 ⇒ 没有 ask-wait 可恢复（C3 的不可恢复形态）：
                    // 必须上屏可读提示 + 结构化日志，绝不静默。
                    // F4：错误码单一定义点 —— 引用 runtime 的常量拼文案，禁止在 TUI 再写一份字面量
                    // （`docs/observability.yaml` 的 error_classifier 收口点靠这条纪律成立）。
                    eprintln!(
                        "[pony-tui] {}: request={request_id} reason=no_run_identity",
                        pony_agent_core::agent::runtime::ASK_RESUME_UNAVAILABLE_CODE
                    );
                    state.set_status_notice(ASK_RESUME_UNAVAILABLE_NOTICE.to_string());
                    state.messages.push(ChatMessage {
                        role: MessageRole::System,
                        content: ASK_RESUME_UNAVAILABLE_NOTICE.to_string(),
                        timestamp_ms: now_epoch_ms(),
                    });
            }
        }
        Err(error) => {
            report_control_request_error(
                state,
                control_plane,
                "提交回答失败",
                &error,
                submitted_handle,
            );
        }
    }
    let _ = tx.send(UiEvent::AskUserAnswered {
        request_id,
        answers,
    });
    resume_target
}

/// W3：目标会话能否从 SessionStore 加载（`/agents` Enter 的硬前置）。
///
/// 只有出现在 `list_sessions()` 里的会话才可 hydrate：teammate 引擎运行在**独立建栈**里，
/// 其会话不保证落到宿主的 SessionStore；不先判定就 hydrate 会得到一个空会话，
/// 用户会误以为是「队友没有产出」。
pub(crate) fn session_is_loadable(
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    session_id: &str,
) -> bool {
    control_plane
        .list_sessions()
        .iter()
        .any(|session| session.conversation_id == session_id)
}

/// W3b：真实运行时 → 可切换子会话候选（teammate 名册 + 本会话的 subagent 运行）。
///
/// 两类都可进入：teammate 子会话与 `subagent-*` 会话的真实历史都写在宿主 `SessionStore`
/// （`HostTurnEngine` 注入了 `shared_sessions`），因此「可加载 ⇒ 能进入」判据对两者同一口径。
pub(crate) fn sub_session_candidates_from_runtime(
    state: &TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
) -> Vec<SubSessionCandidate> {
    let host = effective_host_session_id(state).to_string();
    let roster = agent_roster_state_for_session(&host);
    let mut candidates = sub_session_candidates(&roster.entries, |session_id| {
        session_is_loadable(control_plane, session_id)
    });
    // Subagent：`target` 用会话 id（全局唯一）、`name` 用中文描述、`role` 用 `subagent`。
    for run in subagent_runs_from_runtime(&host) {
        if !session_is_loadable(control_plane, &run.session_id) {
            continue;
        }
        let name = if run.description.trim().is_empty() {
            "子智能体".to_string()
        } else {
            run.description.trim().to_string()
        };
        candidates.push(SubSessionCandidate {
            target: run.session_id.clone(),
            name,
            role: "subagent".to_string(),
            session_id: run.session_id,
        });
    }
    candidates
}

/// PA-172 §8 B3 + 跨会话隔离：某会话是否有**在飞轮次线程**。
///
/// 比 `is_streaming` 更可靠：两轮之间存在「`StreamCompleted` 已到、下一轮 `turn:started`
/// 未到」的假阴性窗口，`is_streaming` 在此期间为 false，而轮次线程其实还活着
/// （正在做 goal 续轮）。会话切换必须用本判据，否则旧会话的续轮会在新会话里继续跑。
pub(crate) fn is_turn_loop_in_flight(
    registry: &TurnLoopInFlightRegistry,
    session_id: &str,
) -> bool {
    registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(session_id)
}

/// 契约 C1/C6：把**目标会话**的 goal 快照装载进横幅。
///
/// 旧实现在切会话后不读 goal，且 `reset_session_scope` 会清空横幅 —— 于是目标只在
/// 「下一轮 `StreamCompleted`」的回读里**突兀地冒出来并自动续跑**，用户来不及确认它
/// 属于哪个会话。切会话即 hydrate，是消除这种「凭空出现」的唯一收口点。
pub(crate) fn hydrate_goal_state(state: &mut TuiState, session_id: &str) {
    let target = session_id.trim();
    if target.is_empty() {
        state.clear_goal_banner();
        return;
    }
    match pony_agent_core::agent::goal::get_goal(pony_agent_core::agent::goal::GetGoalArgs {
        session_id: Some(target.to_string()),
    }) {
        Ok(result) => match result.goal {
            Some(goal) => state.set_goal(tui_goal_from_goal(&goal)),
            None => state.clear_goal_banner(),
        },
        Err(error) => {
            // fail-closed：读不出目标就**不画**横幅，绝不猜。
            state.clear_goal_banner();
            eprintln!("[pony-tui] goal_hydrate_failed: session={target} error={error}");
        }
    }
}

/// `/resume` 列表刷新后的选中索引策略。
///
/// 用枚举代替 `bool`：`clippy::fn_params_excessive_bools` 阈值 0，bool 入参一律算命中。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectionReset {
    /// `/resume` 首次打开：回到首行。
    Reset,
    /// `a`（显示归档）/ `d` / `u` 刷新：尽量保持原选中位置（clamp 到界内）。
    Keep,
}

/// 归档方向（`/archive <id>` 与面板 `d`/`u` 共用；同上，避免 bool 入参）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArchiveToggle {
    Archive,
    Unarchive,
}

impl ArchiveToggle {
    /// 动作名（结构化日志的 `action` 字段 + 回执文案共用同一取值）。
    pub(crate) fn action(self) -> &'static str {
        match self {
            Self::Archive => "archive",
            Self::Unarchive => "unarchive",
        }
    }
}

/// 工作区 display name（契约 C1 跨区前缀）：注册表里有且非空白就用它，取不到回落 id。
///
/// 只读注册表快照，不造 `ws-` 前缀、不做路径猜测——「显示的标签」与「真实的登记名」必须同源。
pub(crate) fn workspace_display_label(
    workspaces: &[pony_agent_core::agent::workspace::WorkspaceRecord],
    workspace_id: &str,
) -> String {
    workspaces
        .iter()
        .find(|workspace| workspace.id == workspace_id)
        .map(|workspace| workspace.name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| workspace_id.to_string())
}

/// 契约 C2/C3：`/resume` 列表的**唯一取数收口**（`/resume` 打开、面板内 `a` 切换显示归档、
/// `d`/`u` 归档后刷新共用；不得在调用点各拼一份取数逻辑）。
///
/// - 数据面：`list_sessions()` 原始行 → 三条计数（全部 / 当前工作区 / 被隐藏的归档行）；
/// - 可见面：`resume_list::session_visible(.., show_archived_sessions)` **按输入序**过滤
///   （只减行不改序：不排序 / 不分组 / 不去重）；
/// - `reset_selection`：`/resume` 打开时回到首行；刷新（`a`/`d`/`u`）时尽量保持原选中位置。
pub(crate) fn refresh_session_selector(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    reset: SelectionReset,
) {
    let raw = control_plane.list_sessions();
    let workspaces = control_plane.list_workspaces();

    // 数据面计数（C3）：与可见面分开算，绝不用「过滤后的行数」冒充数据面。
    let total = raw.len();
    let current_workspace = raw
        .iter()
        .filter(|s| s.workspace_id.as_deref() == state.active_workspace_id.as_deref())
        .count();
    // 只有「确实因为归档而没显示」的行才计入 h（`a` 打开后 h 归零，文案随之消失）。
    let hidden_archived = if state.show_archived_sessions {
        0
    } else {
        raw.iter()
            .filter(|s| {
                s.archived && is_main_session_id(&s.conversation_id) && !s.continuation_only
            })
            .count()
    };

    let show_archived = state.show_archived_sessions;
    let items: Vec<SessionItem> = raw
        .into_iter()
        .filter(|s| {
            resume_list::session_visible(
                &s.conversation_id,
                s.archived,
                s.continuation_only,
                show_archived,
            )
        })
        .map(|s| SessionItem {
            workspace_label: s
                .workspace_id
                .as_deref()
                .map(|id| workspace_display_label(&workspaces, id)),
            workspace_id: s.workspace_id,
            id: s.conversation_id,
            title: s.title,
            updated_at: format_session_row_time(s.updated_at_ms),
            turn_count: s.turn_count,
            archived: s.archived,
        })
        .collect();

    let previous = state.selected_session_index;
    state.session_list = items;
    state.session_data_total = total;
    state.session_data_current_workspace = current_workspace;
    state.session_hidden_archived = hidden_archived;
    state.selected_session_index = match reset {
        SelectionReset::Reset => 0,
        SelectionReset::Keep => previous.min(state.session_list.len().saturating_sub(1)),
    };
}

/// `/plan` 的参数提取：返回 `Some("")`（进入模式）或 `Some("off")`（退出模式）。
///
/// `/plan` 允许带参数（`/plan off`），故与 `/goal`、`/archive` 一样必须在**整串匹配**的
/// `known_command` 分发之前判定。未知参数按「进入模式」处理并原样回传，由
/// [`apply_plan_mode_switch`] 明确提示（不静默吞掉用户的意图）。
pub(crate) fn plan_command_arg(input: &str) -> Option<String> {
    if match_command_token(input) != Some("/plan") {
        return None;
    }
    Some(
        input
            .trim()
            .split_once(char::is_whitespace)
            .map(|(_, rest)| rest.trim().to_string())
            .unwrap_or_default(),
    )
}

/// `/plan` 的落地实现：切模式 + 同步投影 + 铺开/收起覆盖层 + 状态行回执。
///
/// Plan 模式是**会话级协作模式**（写/执行硬拦截），覆盖层只是视图：进入时铺开，
/// 退出时收起，两者刻意解耦（Esc 关掉覆盖层不等于退出 Plan 模式）。
pub(crate) fn apply_plan_mode_switch(
    state: &mut TuiState,
    control_plane: &HostControlPlane,
    arg: &str,
) {
    let turn_off = arg.trim().eq_ignore_ascii_case("off");
    match control_plane.plan_mode_set(
        &state.session_id,
        if turn_off {
            pony_agent_core::agent::plan_mode::ModeToggle::Exit
        } else {
            pony_agent_core::agent::plan_mode::ModeToggle::Enter
        },
    ) {
        Ok(projection) => {
            state.update_plan_from_projection(&projection);
            let entering = state.mode != InteractionMode::PlanMode && !turn_off;
            let leaving = state.mode == InteractionMode::PlanMode && turn_off;
            if entering || leaving {
                state.toggle_plan_mode();
            }
            state.set_status_notice(if turn_off {
                "已退出 Plan 模式：写/执行工具已解锁".to_string()
            } else if arg.trim().is_empty() {
                "已进入 Plan 模式：写/执行工具锁定，出方案后 /approve 批准".to_string()
            } else {
                format!(
                    "已进入 Plan 模式（忽略未知参数 `{}`）：出方案后 /approve 批准",
                    arg.trim()
                )
            });
        }
        Err(error) => state.set_status_notice(format!("Plan 模式切换失败：{error}")),
    }
}

/// C6：`/archive` 的参数提取（`match_command_token` 与命令表同源；`/archivex` 不是命令）。
///
/// `/archive` 允许带参数（`/archive <id>`），故与 `/goal` 一样必须在**整串匹配**的
/// `known_command` 分发之前判定；返回 `Some("")` = 无参（归档当前会话）。
pub(crate) fn archive_command_arg(input: &str) -> Option<String> {
    if match_command_token(input) != Some("/archive") {
        return None;
    }
    Some(
        input
            .trim()
            .split_once(char::is_whitespace)
            .map(|(_, rest)| rest.trim().to_string())
            .unwrap_or_default(),
    )
}

/// 归档 / 取消归档**单个会话**并给出可见回执（`/archive <id>`、面板 `d`/`u` 共用；
/// 不得在调用点各写一份 —— 否则一处带回执、一处 `let _ =` 静默，语义立刻漂移）。
///
/// 失败必须把错误串进状态行（裁决 R10：纯占位 `let _ =` 视为未完成）。
pub(crate) fn archive_one_session(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    session_id: &str,
    toggle: ArchiveToggle,
) {
    let action = toggle.action();
    let outcome = match toggle {
        ArchiveToggle::Archive => control_plane.archive_session(session_id),
        ArchiveToggle::Unarchive => control_plane.unarchive_session(session_id),
    };
    match outcome {
        Ok(()) => {
            tui_queue_log(
                "info",
                "session_archive",
                state,
                &[
                    ("target_session_id", serde_json::json!(session_id)),
                    ("action", serde_json::json!(action)),
                ],
            );
            state.set_status_notice(match toggle {
                ArchiveToggle::Archive => format!("已归档 {session_id}"),
                ArchiveToggle::Unarchive => format!("已取消归档 {session_id}"),
            });
        }
        Err(error) => {
            tui_queue_log(
                "warn",
                "session_archive",
                state,
                &[
                    ("target_session_id", serde_json::json!(session_id)),
                    ("action", serde_json::json!(action)),
                    ("error", serde_json::json!(error.as_str())),
                ],
            );
            state.set_status_notice(match toggle {
                ArchiveToggle::Archive => format!("归档 {session_id} 失败：{error}"),
                ArchiveToggle::Unarchive => format!("取消归档 {session_id} 失败：{error}"),
            });
        }
    }
}

/// 面板高亮行的会话 id（渲染、`Enter`、`d`/`u` 共用）：先把陈旧索引 clamp 到界内再取 id。
///
/// 裁决 R4：索引空间只有一个（`state.session_list` = C2 **过滤后**的视图）；
/// 三处入口共用本函数，杜绝「渲染按一个索引、Enter 按另一个」的错位。
pub(crate) fn highlighted_session_id(state: &mut TuiState) -> Option<String> {
    if state.session_list.is_empty() {
        state.selected_session_index = 0;
        return None;
    }
    let index = state
        .selected_session_index
        .min(state.session_list.len() - 1);
    state.selected_session_index = index;
    state.session_list.get(index).map(|item| item.id.clone())
}

/// 面板 `d` / `u`：归档 / 取消归档高亮行（裁决 R6：**只对非当前会话行生效**）。
///
/// 高亮到当前会话时拒绝并提示改用 `/archive` 或 Ctrl+X；操作后刷新列表（clamp 选中索引）。
pub(crate) fn toggle_archived_session(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    toggle: ArchiveToggle,
) {
    let Some(target) = highlighted_session_id(state) else {
        return;
    };
    if target == state.session_id {
        state.set_status_notice("当前会话请用 /archive 或 Ctrl+X");
        return;
    }
    // A2：记下操作前的行 id 与索引；刷新后**按 id 重锚**，连按两次不会归档到邻行。
    let previous_index = state.selected_session_index;
    archive_one_session(state, control_plane, &target, toggle);
    refresh_session_selector(state, control_plane, SelectionReset::Keep);
    state.selected_session_index = match state
        .session_list
        .iter()
        .position(|item| item.id == target)
    {
        Some(index) => index,
        None => previous_index.min(state.session_list.len().saturating_sub(1)),
    };
}

/// C5/C6：`/archive` 命令与 Ctrl+X 共用的**唯一**归档执行路径（两条入口不得各写一份）。
///
/// 三态裁决来自 `resume_list::archive_plan`（阻塞优先 → 指定 id → 归档当前并轮换）：
/// - 阻塞：可见回执（走 `queue_notice` 通道，流式期同样渲染），**不改任何会话状态**；
/// - 指定 id：只归档目标，不换当前 `session_id`、不复位作用域；
/// - 无参：归档当前会话后换新 `session_id`（见 [`archive_current_session`]）。
pub(crate) fn apply_archive_plan(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    goal_round_cancel: &GoalRoundCancelToken,
    turn_loop_in_flight: &TurnLoopInFlightRegistry,
    arg: Option<&str>,
) {
    // 「本轮在飞」与其它会话切换守卫同源读取（不在调用点各自算一份 bool）。
    let turn_in_flight = is_turn_loop_in_flight(turn_loop_in_flight, &state.session_id);
    match resume_list::archive_plan(state.is_streaming, turn_in_flight, arg) {
        resume_list::ArchivePlan::BlockedDuringStreaming => {
            // 契约 C5：阻塞态必须给用户可见回执。`status_notice` 在流式期被 P-5 抑制，
            // 故走 `queue_notice`（每帧渲染）通道，避免「按了没反应」的静默吞键。
            apply_queue_feedback(
                state,
                QueueFeedbackChannel::SystemMessage,
                "本轮结束后可用 /archive".to_string(),
            );
        }
        resume_list::ArchivePlan::ArchiveOther(session_id) => {
            // B2：目标就是**当前活会话**时不得原地归档（否则活会话被标记归档、却仍在用）——
            // 语义指引到无参路径（它归档后换新 session_id）。
            if session_id == state.session_id {
                state.set_status_notice("当前会话请用 /archive 或 Ctrl+X（无参）");
                return;
            }
            // B2/R7：队友 / 子智能体会话不属于用户的历史会话，不得归档。
            if !is_main_session_id(&session_id) {
                state.set_status_notice(format!("{session_id} 是子智能体/队友会话，不能归档"));
                return;
            }
            // C5 第 2 条：只归档指定 id，**不**换当前 session_id、**不**复位作用域。
            archive_one_session(state, control_plane, &session_id, ArchiveToggle::Archive);
        }
        resume_list::ArchivePlan::ArchiveCurrentThenRotate => {
            archive_current_session(state, control_plane, goal_round_cancel);
        }
    }
}

/// C5：无参归档 —— 归档当前会话后**换新 `session_id`**（归档 ≠ 清空：消息与历史留在旧会话里，
/// 只是换 id 开新会话），回执给出找回方式（`pony resume <id>`）。
///
/// 收口步骤与 `/clear` **完全同序**（裁决 R5，不得只抄三步）：
/// ① 待决请求收口 → ② 停旧会话续轮 → ③ 换新 id + 复位会话作用域 → ④ 重建待决请求面板。
///
/// 归档失败时**不轮换**并如实报错：既不谎报成功，也不白丢当前上下文。
pub(crate) fn archive_current_session(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    goal_round_cancel: &GoalRoundCancelToken,
) {
    // 裁决 R7：队友 / 子智能体会话（`subagent-*` / `teammate-*`）不得被归档 ——
    // 它们不属于用户的「历史会话」，归档会破坏队友会话的可恢复性。
    if state.return_session_id.is_some() || state.sub_session.is_some() {
        state.set_status_notice("当前在队友会话：先返回主会话（Ctrl+↑）再归档");
        return;
    }
    let archived_id = state.session_id.clone();
    if let Err(error) = control_plane.archive_session(&archived_id) {
        tui_queue_log(
            "warn",
            "session_archive",
            state,
            &[
                ("target_session_id", serde_json::json!(archived_id.as_str())),
                ("action", serde_json::json!("archive")),
                ("error", serde_json::json!(error.as_str())),
            ],
        );
        state.set_status_notice(format!("归档当前会话失败：{error}"));
        return;
    }
    tui_queue_log(
        "info",
        "session_archive",
        state,
        &[
            ("target_session_id", serde_json::json!(archived_id.as_str())),
            ("action", serde_json::json!("archive")),
        ],
    );
    // ① ADR 0074：旧会话的 Ask/审批面板不得跟到新会话（先收口再复位，与 `/clear` 同序）。
    state.pending_request = None;
    close_pending_request_overlay(state);
    // ② 跨会话隔离：旧会话的 goal 续轮必须停，否则它会在新会话里继续推进旧目标。
    goal_round_cancel.cancel_for(&archived_id);
    // ③ 换新 session_id + 复位会话作用域（新会话无目标，无续轮可武装；不 hydrate）。
    let fresh_session_id = new_session_id();
    goal_round_cancel.reset_for(&fresh_session_id);
    state.session_id = fresh_session_id;
    state.reset_session_scope();
    // ④ 新会话的未决宿主请求面板重建（与 `/clear` 同一收口点）。
    let _ = sync_pending_control_request(state, control_plane);
    state.set_status_notice(format!(
        "已归档 {archived_id}，可用 pony resume {archived_id} 找回"
    ));
}

/// 跨会话隔离 + 契约 P-2/C6：**会话切换的唯一收口**（`/resume` 选择器、队友会话进入/左右切换、
/// Ctrl+↑ 返回主会话共用）。
///
/// 三件事必须同时发生，缺一件就是串话：
/// 1. 停掉**旧会话**的 goal 续轮（旧循环不得在新会话里继续开轮）；
/// 2. 复位会话作用域（横幅/用量/计划/排队消息等瞬时态）；
/// 3. 装载目标会话快照，**含 goal**（否则目标会在下一轮凭空出现并自动续跑）。
///
/// `/clear` 不走本函数：它换的是**全新**会话 id（无快照可 hydrate），且必须保留当前
/// workspace 绑定，故只做「停旧续轮 + 换 id + 复位作用域」。
pub(crate) fn switch_session_scope(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    target_session_id: &str,
    goal_cancel: &GoalRoundCancelToken,
) {
    let previous = state.session_id.clone();
    if previous != target_session_id {
        goal_cancel.cancel_for(&previous);
        goal_cancel.reset_for(target_session_id);
    }
    state.session_id = target_session_id.to_string();
    state.reset_session_scope();
    hydrate_state_from_session(state, control_plane, target_session_id);
    hydrate_goal_state(state, target_session_id);
}

/// W3b：子会话导航的统一提示出口（`status_text` + 一次性 notice 同写，两处可见性一致）。
pub(crate) fn sub_session_notice(state: &mut TuiState, message: &str) {
    state.status_text = message.to_string();
    state.status_notice = Some((message.to_string(), std::time::Instant::now()));
}

/// W3b：会话切换守卫 —— 本轮（含 goal 续轮）在飞时不切会话（不动 `session_id`、不 hydrate）。
///
/// 判据是「**在飞轮次线程**」而不是 `is_streaming`：两轮之间存在 `is_streaming` 的
/// 假阴性窗口（`StreamCompleted` 已到、下一轮 `turn:started` 未到），此时切会话会让
/// 旧会话的续轮把内容继续吐进新会话。
///
/// 返回 `true` 表示已拦下并给出提示，调用方直接返回。
pub(crate) fn sub_session_switch_blocked(
    state: &mut TuiState,
    turn_loop_in_flight: &TurnLoopInFlightRegistry,
) -> bool {
    if !state.is_streaming && !is_turn_loop_in_flight(turn_loop_in_flight, &state.session_id) {
        return false;
    }
    sub_session_notice(state, "本轮进行中：先停止或等待结束后再切换会话");
    true
}

/// W3b：按候选进入子会话（Enter 与 Ctrl+←/→ 共用的**唯一**进入路径）。
///
/// `return_session_id` **只在为 None 时写入**：从主会话第一次进入才记录主会话 id；
/// 子会话之间切换必须保留最初的主会话 id，否则 Ctrl+↑ 会退回到上一个队友会话。
pub(crate) fn enter_sub_session_at(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    candidates: &[SubSessionCandidate],
    index: usize,
    goal_cancel: &GoalRoundCancelToken,
) {
    let Some(candidate) = candidates.get(index) else {
        return;
    };
    let session_id = candidate.session_id.clone();
    let main_session_id = state
        .return_session_id
        .clone()
        .unwrap_or_else(|| state.session_id.clone());
    let context = SubSessionContext {
        target: candidate.target.clone(),
        name: candidate.name.clone(),
        role: candidate.role.clone(),
        position: Some((index + 1, candidates.len())),
    };

    state.mode = InteractionMode::Normal;
    state.agent_roster_state = None;
    // 统一收口：停旧会话续轮 → 复位作用域 → hydrate（含 goal）。
    switch_session_scope(state, control_plane, &session_id, goal_cancel);
    // 作用域复位会清空这两个字段，故在其后写回（保留最初的主会话 id）。
    state.return_session_id = Some(main_session_id);
    state.sub_session = Some(context);
    // 契约 §6.2：换会话即重建面板 —— 旧会话的面板必须收掉，新会话的未决 Ask 必须立刻出现。
    let _ = sync_pending_control_request(state, control_plane);
    let target = candidate.target.clone();
    let notice = format!("已进入队友 {target} 的会话（Ctrl+↑ 返回主会话）");
    state.status_text = format!("队友 {target} · {session_id}");
    state.status_notice = Some((notice, std::time::Instant::now()));
}

/// W3b：`/agents` Enter —— 进入选中 teammate 的子会话。
///
/// 流程（契约）：候选定位 → 保存返回目标（仅首次）→ 切 `session_id` → 作用域复位 → hydrate
/// → `mode=Normal` + 写 `sub_session` 身份。无会话 / 会话不可加载时给出可读提示并**留在花名册**
/// （不静默失败、不进入空会话）。
pub(crate) fn enter_teammate_session(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    target: &str,
    goal_cancel: &GoalRoundCancelToken,
    turn_loop_in_flight: &TurnLoopInFlightRegistry,
) {
    if sub_session_switch_blocked(state, turn_loop_in_flight) {
        return;
    }
    let candidates = sub_session_candidates_from_runtime(state, control_plane);
    let Some(index) = candidates
        .iter()
        .position(|candidate| candidate.target == target)
    else {
        // 候选已剔除不可进入的条目：这里按既有口径还原「为什么进不去」的可读提示。
        let message = match teammate_session_id(target) {
            None => "该 teammate 尚无独立会话（未成功运行）".to_string(),
            // 说明：队友引擎跑在**独立建栈**里（独立 SessionStore 实例），其会话不会自动出现在
            // 宿主 control plane 的内存会话表里 —— 这里如实提示"宿主暂不可加载"，绝不 hydrate 空会话。
            Some(session_id) => {
                format!("该 teammate 会话暂不可由宿主会话存储加载（{session_id}），无法进入")
            }
        };
        sub_session_notice(state, &message);
        return;
    };
    enter_sub_session_at(state, control_plane, &candidates, index, goal_cancel);
}

/// W3b：进入选中的**子智能体**子会话（抽屉 Agents 页签的 `Enter`）。
///
/// 与 teammate 进入路径同构（候选定位 → 保存返回目标 → 切会话 → 作用域复位 → hydrate），
/// 只是候选来源换成 `subagent-*` 会话；不可加载时给出可读提示并**留在抽屉**。
pub(crate) fn enter_subagent_session(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    session_id: &str,
    goal_cancel: &GoalRoundCancelToken,
    turn_loop_in_flight: &TurnLoopInFlightRegistry,
) {
    if sub_session_switch_blocked(state, turn_loop_in_flight) {
        return;
    }
    let candidates = sub_session_candidates_from_runtime(state, control_plane);
    let Some(index) = candidates
        .iter()
        .position(|candidate| candidate.session_id == session_id)
    else {
        sub_session_notice(
            state,
            &format!("该子智能体会话暂不可由宿主会话存储加载（{session_id}），无法进入"),
        );
        return;
    };
    enter_sub_session_at(state, control_plane, &candidates, index, goal_cancel);
}

/// 抽屉 `Jobs` 页签：终止选中的运行中作业（决策 1A 的 `x` / `Delete` / `Ctrl+K`）。
///
/// 只对**运行中**的作业生效（已完成/失败/被杀的作业 kill 只会得到「已结束」的噪声）。
/// 终止后立即重刷快照并写一次性提示，避免用户看不到结果。
pub(crate) fn kill_selected_job(state: &mut TuiState) {
    let Some(center) = state.task_center.as_ref() else {
        return;
    };
    let selected = center.selected_index;
    let Some(view) = state.jobs_state.as_ref() else {
        return;
    };
    let Some(job) = view.jobs.get(selected) else {
        return;
    };
    if !job.status.is_running() {
        sub_session_notice(state, "选中的后台任务已结束，无需终止");
        return;
    }
    let job_id = job.id.clone();
    let label = job.primary_text();
    let args = pony_agent_core::agent::jobs::JobKillArgs {
        job_id,
        reason: Some("用户从 TUI 抽屉终止".to_string()),
    };
    // 契约 B012：kill 与 list 同一归属口径（当前会话），不跨会话终止他人作业。
    match pony_agent_core::agent::jobs::job_kill_scoped(args, Some(state.session_id.as_str())) {
        Ok(result) if result.killed => {
            sub_session_notice(state, &format!("已终止后台任务：{label}"));
        }
        Ok(_) => sub_session_notice(state, &format!("后台任务已结束，无需终止：{label}")),
        Err(error) => sub_session_notice(state, &format!("终止后台任务失败: {error}")),
    }
    jobs_panel::sync_jobs_from_registry(state);
}

/// 决策 2A：`/tasks` 与 `/agents` 的单一入口 —— 抽屉已开且就在目标页签则关闭，否则同步数据源后打开该页签。
///
/// 同步顺序是契约（`slash_commands_acceptance.rs` 的 `/panel` 用例用 `include_str!` 断言
/// `projection::sync_drawer_sources` 早于抽屉开关）：先刷全量数据源，再决定开/关。
pub(crate) fn open_or_toggle_task_center_tab(
    state: &mut TuiState,
    control_plane: &HostControlPlane,
    tab: TaskCenterTab,
) {
    let already_on_tab = state
        .task_center
        .as_ref()
        .is_some_and(|center| center.tab == tab);
    if already_on_tab {
        state.close_task_center();
        return;
    }
    projection::sync_drawer_sources(state, control_plane);
    state.refresh_agent_roster();
    state.task_center = Some(TaskCenterState::open_tab(tab));
}

/// 抽屉当前是否在 `Jobs` 页签。
pub(crate) fn task_center_tab_is_jobs(state: &TuiState) -> bool {    state
        .task_center
        .as_ref()
        .is_some_and(|center| center.tab == TaskCenterTab::Jobs)
}

/// 抽屉当前是否在 `Agents` 页签。
pub(crate) fn task_center_tab_is_agents(state: &TuiState) -> bool {
    state
        .task_center
        .as_ref()
        .is_some_and(|center| center.tab == TaskCenterTab::Agents)
}

/// 抽屉行焦点移动后，把选中行滚进可见区（否则 `↓` 越过可视底部后用户看不到焦点在哪）。
pub(crate) fn reveal_task_center_selection(state: &mut TuiState) {
    let width = state.last_chat_rect.map_or(
        task_center::DEFAULT_CONTENT_WIDTH,
        |rect| usize::from(rect.width),
    );
    let Some(offset) = task_center::selection_line_offset(state, width) else {
        return;
    };
    // 可见内容行数 = 最近一帧抽屉高度 - 固定开销（发丝线 + 页签 + 呼吸行）。
    let visible = state
        .last_drawer_height
        .map_or(0, usize::from)
        .saturating_sub(3)
        .max(1);
    let Some(center) = state.task_center.as_mut() else {
        return;
    };
    if offset < center.scroll {
        center.scroll = offset;
    } else if offset + 1 > center.scroll + visible {
        center.scroll = offset + 1 - visible;
    }
}

/// 决策 1A：`Enter` 进入 Agents 页签选中的会话（Teammate 或 Subagent）。
pub(crate) fn enter_selected_agent_session(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    goal_cancel: &GoalRoundCancelToken,
    turn_loop_in_flight: &TurnLoopInFlightRegistry,
) {
    let selected = state
        .task_center
        .as_ref()
        .map_or(0, |center| center.selected_index);
    let Some(pick) = task_center::agent_picks(state).get(selected).cloned() else {
        return;
    };
    // 切换被拦（本轮在飞）时保持抽屉打开并给出提示；成功则先关抽屉，避免挡住新会话正文。
    if sub_session_switch_blocked(state, turn_loop_in_flight) {
        return;
    }
    state.close_task_center();
    match pick {
        AgentPick::Teammate { target, .. } => {
            enter_teammate_session(state, control_plane, &target, goal_cancel, turn_loop_in_flight);
        }
        AgentPick::Subagent { session_id } => {
            enter_subagent_session(state, control_plane, &session_id, goal_cancel, turn_loop_in_flight);
        }
    }
}

/// W3b：Ctrl+←/→ —— 在当前子智能体之间循环切换（保留最初的主会话返回目标）。
///
/// 无候选 / 只有一个候选时给出可读提示而不动会话（避免"按了没反应"）。
pub(crate) fn switch_sub_session(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    step: SubSessionStep,
    goal_cancel: &GoalRoundCancelToken,
    turn_loop_in_flight: &TurnLoopInFlightRegistry,
) {
    if sub_session_switch_blocked(state, turn_loop_in_flight) {
        return;
    }
    let candidates = sub_session_candidates_from_runtime(state, control_plane);
    if candidates.is_empty() {
        sub_session_notice(state, "没有可切换的子智能体会话");
        return;
    }
    let current = state
        .sub_session
        .as_ref()
        .map(|context| context.target.clone());
    let Some(next) = step_sub_session_target(&candidates, current.as_deref(), step) else {
        sub_session_notice(state, "没有可切换的子智能体会话");
        return;
    };
    if Some(next.target.as_str()) == current.as_deref() {
        sub_session_notice(state, "只有一个子智能体会话，无法切换");
        return;
    }
    let target = next.target.clone();
    let Some(index) = candidates
        .iter()
        .position(|candidate| candidate.target == target)
    else {
        return;
    };
    enter_sub_session_at(state, control_plane, &candidates, index, goal_cancel);
}

/// W3b：Ctrl+↑（花名册内 `r` 同义）—— 返回进入队友会话前保存的主会话。
///
/// 无保存目标 / 主会话不可加载时给可读提示；成功则清空返回目标与子会话身份
/// （避免二次返回回到自身、也避免主会话残留队友徽标）。
pub(crate) fn return_to_main_session(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    goal_cancel: &GoalRoundCancelToken,
    turn_loop_in_flight: &TurnLoopInFlightRegistry,
) {
    if sub_session_switch_blocked(state, turn_loop_in_flight) {
        return;
    }
    let Some(main_session_id) = state.return_session_id.clone() else {
        sub_session_notice(state, "没有可返回的主会话（当前不在队友会话）");
        return;
    };
    if !session_is_loadable(control_plane, &main_session_id) {
        sub_session_notice(state, &format!("主会话 {main_session_id} 已不可加载"));
        return;
    }

    state.mode = InteractionMode::Normal;
    state.agent_roster_state = None;
    // 统一收口：停旧会话（子会话）续轮 → 复位作用域 → hydrate（含 goal）。
    switch_session_scope(state, control_plane, &main_session_id, goal_cancel);
    // 契约：成功则清空返回目标（`reset_session_scope` 已清，这里显式重申唯一真值，
    // 避免后续改动把两处语义拆散）；子会话身份同属会话作用域一并归 None。
    state.return_session_id = None;
    state.sub_session = None;
    // 契约 §6.2：回到主会话同样重建面板（主会话可能仍有未决 Ask）。
    let _ = sync_pending_control_request(state, control_plane);
    state.status_text = format!("已返回主会话 {main_session_id}");
    state.status_notice = Some(("已返回主会话".to_string(), std::time::Instant::now()));
}

/// 把目标会话的权威快照装载进 UI 状态（`/resume` 弹窗与启动期 `pony resume <id>` 共用）。
///
/// **不改 `session_id`**：目标 id 由调用方在调用前写入 `state.session_id`。
/// 职责：还原 workspace 归属 → 回放 history（工具结果先于 assistant 行）→ 空 history 时
/// 回退 `message_state` → 贴底滚动态。会话作用域复位仍由调用方执行（`reset_session_scope`）。
pub(crate) fn hydrate_state_from_session(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    session_id: &str,
) {
    // B148：稀疏会话库下先做**单会话定向装载**（全量模式为幂等空操作）。
    // 未装载就取快照会把「没装载」读成「空会话」——这正是本函数要挡住的顺序错误。
    let _ = control_plane.hydrate_session(session_id);
    // 彻底重构历史会话恢复：优先使用权威会话快照 session.history 与 turn_trace_history，确保 1:1 准确恢复
    let runtime_view = control_plane.load_session_runtime_view(pony_agent_core::agent::control_plane::SessionRuntimeViewQuery {
        session_id: Some(session_id.to_string()),
        turn_id: None,
        node_id: None,
        run_id: None,
    });
    let session_snapshot = runtime_view.session;
    // wave-38 D1：恢复会话的 workspace 绑定——
    // 已注册归属保持该归属（header = 会话 env cwd），否则回退启动目录绑定。
    // 只读决议，不触发任何 owner 改写/静默迁移。
    let registered_ids = control_plane
        .list_workspaces()
        .iter()
        .map(|workspace| workspace.id.clone())
        .collect::<Vec<_>>();
    let (resumed_id, resumed_path) = resolve_resumed_workspace_binding(
        session_snapshot.workspace_id.as_deref(),
        session_snapshot
            .env_info
            .as_ref()
            .map(|env| env.cwd.as_str()),
        &registered_ids,
        state.startup_workspace_id.as_deref(),
        &state.startup_workspace_path,
    );
    state.active_workspace_id = resumed_id;
    state.workspace = resumed_path;
    let mut trace_map: std::collections::HashMap<String, &pony_agent_core::agent::session::TurnTraceRecord> = std::collections::HashMap::new();
    for trace in &session_snapshot.turn_trace_history {
        trace_map.insert(trace.turn_id.clone(), trace);
    }

    for hist in &session_snapshot.history {
        match hist.role.as_str() {
            "user" => {
                // wave-tui-session-resilience C2：历史回放与流式共用同一纯函数清洗，
                // 阻断已持久化的 DSML 原文再次进入 provider 上下文。
                let (content, _) = sanitize_model_protocol_text(&hist.content);
                state.messages.push(ChatMessage {
                    role: MessageRole::User,
                    content,
                    timestamp_ms: now_epoch_ms(),
                });
            }
            "assistant" => {
                // 如果该轮包含工具调用，先将该轮的工具执行结果反显在 Assistant 之前
                if let Some(turn_id) = &hist.turn_id {
                    if let Some(trace) = trace_map.get(turn_id) {
                        for tool in &trace.tool_activities {
                            if tool.status != "planned" {
                                let detail_preview = history_tool_detail(
                                    &tool.name,
                                    tool.display_name_zh.as_deref(),
                                    tool.canonical_tool_name.as_deref(),
                                    &tool.description,
                                    tool.arguments_text.as_deref(),
                                    tool.result_text.as_deref(),
                                );
                                let formatted = format_tool_display(
                                    &tool.name,
                                    tool.display_name_zh.as_deref(),
                                    detail_preview.as_deref(),
                                    Some(&tool.status),
                                );
                                state.messages.push(ChatMessage {
                                    role: MessageRole::ToolResult,
                                    content: formatted,
                                    timestamp_ms: now_epoch_ms(),
                                });
                            }
                        }
                    }
                }

                // wave-tui-session-resilience C2：assistant 历史同样经 S1 清洗。
                //
                // L2（dsh 对齐）：合成中断记录（取消/失败轮）的落库文本是**模型上下文载体**
                // （已渲染正文 + 过程清单），不是给人看的正文——跳过它，只由末尾的单行状态
                // 承载展示；步骤明细已由上方 trace 工具行逐条渲染。
                if interrupted_record_status_line(&hist.content, hist.kind).is_some() {
                    continue;
                }
                let (content, _) = sanitize_model_protocol_text(&hist.content);
                state.messages.push(ChatMessage {
                    role: MessageRole::Assistant,
                    content,
                    timestamp_ms: now_epoch_ms(),
                });
            }
            _ => {}
        }
    }

    // L2（dsh 对齐）：中断轮只留**一行状态**（"上一轮已停止/中断"），不再把检查点原文
    // 当正文回放。判定顺序：结构化 `kind` 优先，旧会话回退标记嗅探
    // （`interrupted_record_status_line`）。
    //
    // 判据收在 `resume_interrupted_status_line`：只看**历史末条**。旧实现用
    // `rev().find_map(..)` 反向逐条匹配，正常完成的末条没有信号 ⇒ 扫描越过它继续往前翻，
    // 把若干轮之前的旧失败重新贴到末尾（「上一轮明明成功了」却报「因错误终止」）。
    let last_interrupted_line = resume_interrupted_status_line(&session_snapshot.history);
    if let Some(line) = last_interrupted_line {
        // `resume_from_checkpoint` 的幂等判据（已完成文本里已含该行则不重复）在这里就是
        // 「同一条状态不得出现两次」的守卫。
        let completed = state
            .messages
            .iter()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let continued = resume_from_checkpoint(&completed, Some(line));
        if continued.len() > completed.len() {
            state.messages.push(ChatMessage {
                role: MessageRole::System,
                content: line.to_string(),
                timestamp_ms: now_epoch_ms(),
            });
        }
    }

    // 若 history 为空，再尝试 fallback 到 message_state
    if state.messages.is_empty() {
        for entry in runtime_view.message_state.messages {
            match entry.role.as_str() {
                "user" => {
                    // wave-3 L3-B：message_state fallback 与 session.history 回放同口径清洗。
                    let (content, _) =
                        sanitize_model_protocol_text(&entry.content);
                    state.messages.push(ChatMessage {
                        role: MessageRole::User,
                        content,
                        timestamp_ms: now_epoch_ms(),
                    });
                }
                "assistant" => {
                    let (content, _) =
                        sanitize_model_protocol_text(&entry.content);
                    state.messages.push(ChatMessage {
                        role: MessageRole::Assistant,
                        content,
                        timestamp_ms: now_epoch_ms(),
                    });
                }
                "tool" | "tool_call" | "tool_result" => {
                    let display = format_tool_display(
                        entry.tool_name.as_deref().unwrap_or("tool"),
                        entry.display_name_zh.as_deref(),
                        entry.detail.as_deref(),
                        entry.status.as_deref(),
                    );
                    state.messages.push(ChatMessage {
                        role: MessageRole::ToolResult,
                        content: display,
                        timestamp_ms: now_epoch_ms(),
                    });
                }
                _ => {}
            }
        }
    }

    // P1：用量与上下文恢复 —— 历史会话必须与实时会话同口径，否则 `/resume` 后指标整行空白。
    // 会话累计取权威快照的**per-call Σ**（`session_usage_totals`，不是末次调用）；
    // 当前上下文占用取末次已结算调用（ADR 0035 S1）；窗口取注册表真实能力（P2 回退同源）。
    let restored = session_usage_totals(&session_snapshot);
    state.session_usage.restore(restored);
    state.total_output_tokens = restored.output_tokens;
    state.total_cache_hit_tokens = restored.cache_hit_input_tokens;
    state.turn_cache_hit_tokens = 0;
    let restored_context = last_context_input_tokens(&session_snapshot).unwrap_or(0);
    state.total_input_tokens = restored_context;
    state.last_context_tokens = restored_context;
    // B116：恢复会话时用末次已结算采样做锚点（后续工具结果/压缩增量仍会推动投影）。
    state.context_surface.reset();
    state.context_surface.note_sample(restored_context);
    state.context_window_tokens = resolve_context_window_tokens(state);
    // 历史会话没有「本轮快照」；指标行改由台账 + 恢复的上下文值渲染。
    state.live_metrics = None;
    state.live_metrics_stale = false;

    state.scroll_offset = u32::MAX;
    state.auto_scroll = true; // 确保加载完毕后消息贴底显示
    state.mode = InteractionMode::Normal;
    state.status_text = format!("Resumed {session_id}");
}

/// C16：队列/派发路径的结构化运行日志（复用 `otel::log` 既有 JSON 通道，不另造轮子）。
///
/// 通道语义（照抄既有实现，勿在调用点重写）：单行 JSON → stdout + 注入的落盘文件
/// （512KiB 轮转 / 写入失败降级 / 输出前统一脱敏）；`trace_id` 传 `None` 时由
/// `otel::log` 回落到当前活跃 turn 的真实 trace_id。
/// 结构化字段：`event`（事件名）、`session_id`、`turn_id`，外加调用方给定的 `extras`。
/// C22+C23：把一条队列反馈落到其主通道，并统一写一份 `queue_notice`。
///
/// - `SystemMessage`（C4/C6）：**流式期不 push System 消息** —— 那会打断流式 assistant 气泡的
///   `messages.last()` 不变量（把正文拆行）；改由 `queue_notice` 经常驻指标行渲染。非流式期
///   额外 push 一条 System 消息保留历史留痕。
/// - `StatusText`（C2）：写 `status_text`（stopping 期间不覆盖「正在安全收口」提示）。
pub(crate) fn apply_queue_feedback(state: &mut TuiState, channel: QueueFeedbackChannel, receipt: String) {
    state.queue_notice = Some((receipt.clone(), std::time::Instant::now()));
    match channel {
        QueueFeedbackChannel::SystemMessage => {
            if !state.is_streaming {
                state.messages.push(ChatMessage {
                    role: MessageRole::System,
                    content: receipt.clone(),
                    timestamp_ms: now_epoch_ms(),
                });
            }
        }
        QueueFeedbackChannel::StatusText => {
            if state.stopping_turn_id.is_none() {
                state.status_text.clone_from(&receipt);
            }
        }
    }
    state.set_status_notice(receipt);
}

pub(crate) fn tui_queue_log(
    level: &str,
    event: &str,
    state: &TuiState,
    extras: &[(&str, serde_json::Value)],
) {
    let turn_id = state
        .streaming_turn_id
        .clone()
        .or_else(|| state.stopping_turn_id.clone());
    let mut fields: Vec<(&str, serde_json::Value)> = vec![
        ("event", serde_json::json!(event)),
        ("session_id", serde_json::json!(state.session_id.as_str())),
        ("turn_id", serde_json::json!(turn_id)),
        ("streaming", serde_json::json!(state.is_streaming)),
    ];
    fields.extend(extras.iter().cloned());
    let mut sink: Vec<u8> = Vec::new();
    pony_agent_core::agent::otel::log::log_json_with_extras(
        level,
        event,
        None,
        &fields,
        &mut sink,
    );
}

/// 契约 F-G3（ADR 0092）：会话内是否仍有**待作答**的 Ask / 审批请求。
///
/// 有未作答宿主请求时，goal 自动续轮必须让位：续轮会立刻开新 turn，而新 turn 入口会把仍
/// 等待作答的提问判为过期（面板上屏「该提问已失效」），模型只能重复提问。
pub fn session_has_pending_host_requests(
    control_plane: &HostControlPlane,
    session_id: &str,
) -> bool {
    let asks = control_plane.list_pending_asks(Some(session_id));
    let approvals = control_plane.list_pending_approvals(session_id);
    goal_rounds_must_yield_to_pending_requests(
        asks.as_array().map_or(0, Vec::len),
        approvals.as_array().map_or(0, Vec::len),
    )
}

/// PA-172 §8 B5：待作答宿主请求的**分量计数** `(asks, approvals)`。
///
/// 让位判定仍是 [`goal_rounds_must_yield_to_pending_requests`]（真值不变）；本函数只为
/// `goal_rounds_yield_pending_requests` 日志提供 `pending_requests` 字段（原先让位是静默 break）。
pub fn session_pending_host_request_count(
    control_plane: &HostControlPlane,
    session_id: &str,
) -> (usize, usize) {
    let asks = control_plane.list_pending_asks(Some(session_id));
    let approvals = control_plane.list_pending_approvals(session_id);
    (
        asks.as_array().map_or(0, Vec::len),
        approvals.as_array().map_or(0, Vec::len),
    )
}

/// O1-B（2026-11-27）：宿主作答（Ask / 审批）之后**重入** goal 自动续轮。
///
/// 为什么必须有它：本仓把「人类输入」建模成 turn 终态（`WaitingHost` ⇒ `suspended` ⇒ 循环退出），
/// 于是 Ask/审批与 goal 续轮在同一维度上互斥。作答后的那次 run-bound 单步跑完若没人把循环重新
/// 拉起来，目标就永久停在 `active + Armed`，而 UI 仍显示「进行中」（审核报告 P0-1）。
///
/// 判定口径（单一 gate，与循环内同源）：
/// - `Completed` ⇒ 继续推进（先确认该会话仍有 Armed 目标、且**没有**新的待作答请求）；
/// - `Suspended` ⇒ 链式挂起（作答后又撞审批/提问）：**Pause**，可见原因 `TurnSuspended`，
///   等人继续作答（下一轮作答会再次走到本函数）；
/// - 其余 ⇒ 按 gate 的停止原因可见上报（绝不静默）。
///
/// 注意：这里**不**重置取消令牌（用户按过 Esc 就该停），由 `goal_round_gate` 的 `cancelled` 判据兜住。
#[expect(clippy::too_many_arguments, reason = "目标续轮桥接参数历史签名")]
pub(crate) fn resume_goal_rounds_after_host_answer(
    outcome: &pony_agent_core::agent::control_plane::TurnStreamOutcome,
    turn_control_plane: &Arc<HostControlPlane>,
    sink: &Arc<TuiTurnSink>,
    turn_input: &TurnInput,
    session_id: &str,
    cancel: &GoalRoundCancelToken,
    current_turn: &std::sync::Mutex<Option<String>>,
    loop_lease: &GoalRoundLoopLeaseRegistry,
) {
    use pony_agent_core::agent::control_plane::TurnStreamOutcome;
    use pony_agent_core::agent::goal::{
        active_goal_for_session, goal_round_outcome_gate, GoalRoundGateDecision,
        GoalRoundStepOutcome, GoalRoundStopReason,
    };

    let step = match outcome {
        TurnStreamOutcome::Completed => GoalRoundStepOutcome::Completed,
        TurnStreamOutcome::Failed { .. } => GoalRoundStepOutcome::Failed,
        TurnStreamOutcome::Suspended => GoalRoundStepOutcome::Suspended,
        TurnStreamOutcome::Cancelled => GoalRoundStepOutcome::Cancelled,
        TurnStreamOutcome::Unknown => GoalRoundStepOutcome::Unclassified,
    };

    // 无 Armed 目标 ⇒ 作答只服务了这一轮，没有可续的目标（不冒充「续轮已停止」）。
    let Some(goal) = active_goal_for_session(session_id) else {
        return;
    };

    match goal_round_outcome_gate(step) {
        GoalRoundGateDecision::Continue => {
            let _ = run_goal_rounds(
                turn_control_plane,
                sink,
                turn_input,
                session_id,
                cancel,
                current_turn,
                loop_lease,
            );
        }
        GoalRoundGateDecision::Pause => {
            // 链式挂起：目标仍 Armed，下一轮作答会再次重入；此处只把「暂停」讲清楚。
            report_goal_rounds_stopped(
                sink,
                session_id,
                GoalRoundStopReason::TurnSuspended,
                0,
                goal.rounds_started,
                goal.max_goal_rounds,
            );
        }
        GoalRoundGateDecision::Stop(reason) => {
            report_goal_rounds_stopped(
                sink,
                session_id,
                reason,
                0,
                goal.rounds_started,
                goal.max_goal_rounds,
            );
        }
    }
}

/// 契约 F-G①/F-G3（ADR 0092）+ PA-171 C1/C2：goal 自动续轮主循环。
///
/// 停止判据（判定顺序冻结于 `.dev-team/contract-matrix-pa171.md` §2.3 C1-T3）：
/// - **C1**：同一循环内连续 [`pony_agent_core::agent::goal::MAX_CONSECUTIVE_GOAL_ROUND_FAILURES`]
///   轮以 `failed` 终态结束（一次上游 429 不再被重放成 16 轮）；
/// - **C2**：`rounds_started` 用满 `max_goal_rounds`（且**失败轮不推进预算**）；
/// - 既有 F-G 判据：Esc 取消 / 每线程 8 轮上限（⇒ `AutoContinueBudget`）/ 仍有待作答宿主请求。
///
/// 停止必须**可见**（`UiEvent::GoalRoundsStopped` → 状态行 + 消息区），绝不静默 `break`。
/// 独立成函数，避免继续把 `tui_event_loop` 撑大（规模门禁是只许降不许升的棘轮）。
/// 返回 `needs_streaming_reset`：`true` 表示未产生任何终态事件就退出（调用方若预先置了
/// `is_streaming = true`，须发 `GoalAutoStartAborted` 复位）。
pub(crate) fn run_goal_rounds(
    turn_control_plane: &Arc<HostControlPlane>,
    sink: &Arc<TuiTurnSink>,
    turn_input: &TurnInput,
    session_id: &str,
    cancel: &GoalRoundCancelToken,
    current_turn: &std::sync::Mutex<Option<String>>,
    loop_lease: &GoalRoundLoopLeaseRegistry,
) -> bool {
    use pony_agent_core::agent::goal::{
        advance_goal_round_for_outcome, build_goal_round_message,
        GoalRoundOutcome, GoalRoundStopReason,
    };

    // C1-T2：单循环所有权。抢不到租约 ⇒ 另一个轮次线程正在推进 goal 轮，本线程直接返回
    // （幂等让位，不新增轮次），这正是「16 = 2×8」多循环叠加的正面消除点。
    let Some(_lease) = GoalRoundLoopLease::try_acquire(loop_lease, session_id) else {
        // 不得静默 return（矩阵 G7）：同一会话的另一循环已在推进本轮，本线程让位并**可见上报**。
        let (rounds_started, max_rounds) =
            pony_agent_core::agent::goal::active_goal_for_session(session_id)
                .map_or((0, 0), |goal| (goal.rounds_started, goal.max_goal_rounds));
        report_goal_rounds_stopped(
            sink,
            session_id,
            GoalRoundStopReason::LoopAlreadyOwned,
            0,
            rounds_started,
            max_rounds,
        );
        return true;
    };

    let mut consecutive: u32 = 0;
    // C1：连续失败计数（本循环局部，随循环消亡；旧实现只数「开了几轮」）。
    let mut failures: u32 = 0;
    let mut awaiting_terminal = true;
    loop {
        let Some(active_goal) = pony_agent_core::agent::goal::active_goal_for_session(session_id)
        else {
            // PA-172 §8 B5（遗留 #23）：旧实现是**裸 break** —— 用户只看到横幅停在原轮数，
            // 不知道「为什么不再续轮」。无进行中的目标是一个可见停止原因
            // （additive `NoActiveGoal`，不由 `goal_round_stop_reason` 三值真值表产出）。
            report_goal_rounds_stopped(
                sink,
                session_id,
                GoalRoundStopReason::NoActiveGoal,
                failures,
                0,
                0,
            );
            break;
        };
        // O2（2026-11-27）：轮次边界判定走**唯一** gate（与 core 循环同一函数，不再各写一套）。
        //
        // 顺序与语义（真源 `pony_storage::goal::goal_round_gate`）：有待作答 Ask/审批 ⇒ **Pause**
        // （让位，且不计失败、不烧预算；作答后宿主会重入续轮）→ 连续失败熔断 → 目标预算 →
        // 每线程自动续轮预算。旧实现在这里先手工判让位、再拼两个判据，正是判据漂移的入口。
        let (pending_asks, pending_approvals) =
            session_pending_host_request_count(turn_control_plane, session_id);
        let decision = pony_agent_core::agent::goal::goal_round_gate(
            pony_agent_core::agent::goal::GoalRoundGateInput {
                has_active_goal: true,
                cancelled: cancel.is_cancelled_for(session_id),
                pending_asks,
                pending_approvals,
                consecutive_failures: failures,
                rounds_started: active_goal.rounds_started,
                max_rounds: active_goal.max_goal_rounds,
                consecutive_auto_continues: consecutive,
                max_auto_continues:
                    u32::try_from(pony_agent_core::agent::planner::MAX_CONSECUTIVE_AUTO_CONTINUES).unwrap_or(u32::MAX),
            },
        );
        if decision.is_pause() {
            // PA-172 §8 B5：让位可见原因由 Ask/审批面板承担，但**必须**留结构化日志
            // （矩阵 G5：不得静默跳过）。暂停语义：目标仍 Armed，作答后重入续轮。
            log_goal_rounds_yield_pending_requests(
                session_id,
                pending_asks.saturating_add(pending_approvals),
            );
        }
        if let Some(reason) = decision.stop_reason() {
            report_goal_rounds_stopped(
                sink,
                session_id,
                reason,
                failures,
                active_goal.rounds_started,
                active_goal.max_goal_rounds,
            );
            break;
        }
        // C2-S2：轮次号 = 只读快照派生（`rounds_started + 1`）；预算只在**本轮成功后**推进。
        let round = active_goal.rounds_started.saturating_add(1);
        let msg =
            build_goal_round_message(&active_goal.objective, round, active_goal.max_goal_rounds);
        let next_turn_id = format!("turn-goal-{round}-{}", uuid::Uuid::new_v4());
        // 契约 F-G②：先注册 sink，再回写本轮 turn_id；续轮与首轮同一停止生命周期。
        let _next_turn_sink_guard =
            TuiTurnSinkGuard::new(turn_control_plane, &next_turn_id, Arc::clone(sink));
        *current_turn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(next_turn_id.clone());
        let mut next_input = turn_input.clone();
        next_input.message = msg;
        next_input.display_message = Some(format!(
            "[goal round {round}] 推进目标：{}",
            active_goal.objective
        ));
        let next_cmd = StartTurnStreamCommand {
            turn_id: next_turn_id,
            input: next_input,
        };
        consecutive += 1;
        awaiting_terminal = true;
        // C1 真值：只拿 `Result` 不够 —— 429 轮是「执行成功 + failed 终态」，
        // 故走检查版入口拿终态归约；`Err` = 该轮已执行过但收口失败（不重跑，按失败轮计）。
        match turn_control_plane.start_turn_stream_checked(sink.as_ref(), next_cmd) {
            Ok(pony_agent_core::agent::control_plane::TurnStreamOutcome::Completed) => {
                awaiting_terminal = false;
                failures = 0;
                // C2：只有成功轮推进 `rounds_started`。
                match advance_goal_round_for_outcome(&active_goal.id, GoalRoundOutcome::Succeeded) {
                    Ok(updated) => {
                        // 投影同步：本轮预算变化立即反映到横幅（终态事件的刷新早于本行）。
                        let _ = sink.tx.send(UiEvent::GoalUpdated {
                            goal: tui_goal_from_goal(&updated),
                            session_id: session_id.to_string(),
                        });
                    }
                    Err(error) => {
                        // 预算推进失败 ⇒ 停（不得让"轮次已跑完但预算没记"静默演变成无限续轮）。
                        pony_agent_core::agent::otel::log::log_json_with_fields(
                            "error",
                            "goal_round_advance_failed",
                            None,
                            &[
                                // PA-172 §8 B6：`stage` 值域封闭（`after_turn` / `planner`）；
                                // 本处属「本轮成功后推进预算」⇒ `after_turn`。
                                ("stage", serde_json::json!("after_turn")),
                                ("session_id", serde_json::json!(session_id)),
                                ("goal_id", serde_json::json!(&active_goal.id)),
                                ("error", serde_json::json!(error)),
                            ],
                        );
                        report_goal_rounds_stopped(
                            sink,
                            session_id,
                            // PA-172 §8 B4（遗留 #9）：落盘失败**不是**「预算用尽」（预算其实没用完），
                            // 旧实现复用 `BudgetExhausted` 文案 ⇒ 用户看到错误的停止原因。
                            GoalRoundStopReason::BudgetPersistFailed,
                            failures,
                            active_goal.rounds_started,
                            active_goal.max_goal_rounds,
                        );
                        break;
                    }
                }
            }
            // C2：失败轮**不推进预算**，只累计连续失败。
            Ok(pony_agent_core::agent::control_plane::TurnStreamOutcome::Failed { .. }) => {
                awaiting_terminal = false;
                failures = failures.saturating_add(1);
            }
            // 取消 / 挂起 / 无可采终态：本轮不成功 ⇒ 停止续轮（不烧预算、不计失败），
            // 并把自己作为**同一个停止上报路径**（状态行 + 消息区 + 结构化日志），不留静默 break。
            Ok(outcome) => {
                if !matches!(
                    outcome,
                    pony_agent_core::agent::control_plane::TurnStreamOutcome::Unknown
                ) {
                    awaiting_terminal = false;
                }
                report_goal_rounds_stopped(
                    sink,
                    session_id,
                    goal_round_stop_reason_for_outcome(&outcome),
                    failures,
                    active_goal.rounds_started,
                    active_goal.max_goal_rounds,
                );
                break;
            }
            // 该轮已执行过但收口失败（无可用终态）：对齐契约矩阵 §2.3 C1-T3 的 `Err(_) => break`
            // ——立即停止新增 goal 轮，**不计连续失败**（无终态依据不冒充失败轮）、不烧预算。
            Err(error) => {
                pony_agent_core::agent::otel::log::log_json_with_fields(
                    "warn",
                    "goal_round_turn_failed",
                    None,
                    &[
                        ("session_id", serde_json::json!(session_id)),
                        ("goal_id", serde_json::json!(&active_goal.id)),
                        ("error", serde_json::json!(error)),
                    ],
                );
                report_goal_rounds_stopped(
                    sink,
                    session_id,
                    GoalRoundStopReason::TurnUnclassified,
                    failures,
                    active_goal.rounds_started,
                    active_goal.max_goal_rounds,
                );
                break;
            }
        }
    }
    awaiting_terminal
}

// PA-172 §7.1（遗留 #7/#12）：`GoalRoundLoopLease` / `GoalRoundLoopLeaseRegistry` 与
// `new_goal_round_loop_lease_registry` 已抽入库模块 `agent::goal_lease`（文件顶部 `use`），
// 本处不再保留本地定义（旧 doc 首句「`Arc<AtomicBool>` 的 compare-exchange」为陈旧注释）。

/// PA-171 C1/C2：把续轮停止原因回写 TUI（状态行 + 消息区），**不得静默 break**。
///
/// 所有停止原因都回写（含 Esc 取消）：`visible_line()` 的「用户取消」措辞比既有
/// 「已停止」更具体，且 `TuiState::goal_rounds_stopped` 需要结构化留痕（C1-T4）。
pub(crate) fn report_goal_rounds_stopped(
    sink: &TuiTurnSink,
    session_id: &str,
    reason: pony_agent_core::agent::goal::GoalRoundStopReason,
    consecutive_failures: u32,
    rounds_started: u32,
    max_rounds: u32,
) {
    log_goal_rounds_stopped(
        session_id,
        reason.code(),
        consecutive_failures,
        rounds_started,
        max_rounds,
    );
    let status_line = reason.visible_line();
    let _ = sink.tx.send(UiEvent::GoalRoundsStopped {
        reason,
        status_line,
        // B1：带上本循环所属会话 ⇒ 事件循环可判别跨会话上报（只记日志，不污染当前会话 UI）。
        session_id: Some(session_id.to_string()),
    });
}

/// PA-171 C1：把「本轮不成功但无停止原因枚举」的终态归约为可见停止原因。
///
/// `Cancelled` ⇒ 既有 `Cancelled` 文案；`Suspended` ⇒ 挂起（等待用户）；其余（`Unknown`，
/// 以及调用方已单独处理的 `Completed`/`Failed`）⇒ `TurnUnclassified`（不知道成没成）。
pub(crate) fn goal_round_stop_reason_for_outcome(
    outcome: &pony_agent_core::agent::control_plane::TurnStreamOutcome,
) -> pony_agent_core::agent::goal::GoalRoundStopReason {
    // O2（2026-11-27）：终态 → 停止原因的映射**不再**是本文件自造的第六份真值表，统一走
    // `goal::goal_round_outcome_gate`（与 core 循环、首轮门同一函数）。
    //
    // 语义差别只有一处：旧实现把 `Completed` 映射成 `TurnUnclassified`（因为该分支只会在
    // 「已确认不是成功收口」时被调用）；新映射对 `Completed` 返回 `Continue`（无停止原因），
    // 故这里显式保留 `TurnUnclassified` 兜底——调用方只在**非成功**路径上使用本函数。
    use pony_agent_core::agent::goal::{
        goal_round_outcome_gate, GoalRoundGateDecision, GoalRoundStepOutcome, GoalRoundStopReason,
    };
    let step = match outcome {
        pony_agent_core::agent::control_plane::TurnStreamOutcome::Cancelled => {
            GoalRoundStepOutcome::Cancelled
        }
        pony_agent_core::agent::control_plane::TurnStreamOutcome::Suspended => {
            GoalRoundStepOutcome::Suspended
        }
        pony_agent_core::agent::control_plane::TurnStreamOutcome::Failed { .. }
        | pony_agent_core::agent::control_plane::TurnStreamOutcome::Unknown
        | pony_agent_core::agent::control_plane::TurnStreamOutcome::Completed => {
            GoalRoundStepOutcome::Unclassified
        }
    };
    match goal_round_outcome_gate(step) {
        GoalRoundGateDecision::Stop(reason) => reason,
        // `Pause`（Suspended）在本调用方的契约里读作「续轮让位」的可见原因 ⇒ `TurnSuspended`。
        GoalRoundGateDecision::Pause => GoalRoundStopReason::TurnSuspended,
        GoalRoundGateDecision::Continue => GoalRoundStopReason::TurnUnclassified,
    }
}

// PA-171 C1/C2 的 `goal_round_stop_reason_tag` 已删除：日志 `reason` 字段的唯一来源
// 收敛到 `GoalRoundStopReason::code()`（core 层枚举），本文件不再保留第二份字符串表
// ——两份表并存正是「日志 tag 与枚举漂移」的根因（一处改文案、一处忘改，审计面静默错配）。

/// PA-171（NFR wave68_logging_events）：续轮停止的**唯一结构化出口**。
///
/// 字段逐字按 `.dev-team/nfr-baseline-wave68.json` → `wave68_logging_events[goal_rounds_stopped]`：
/// `trace_id`（由 `log_json_with_fields` 自动补齐并保证键存在）/ `session_id` / `reason` /
/// `consecutive_failures` / `rounds_started` / `max_rounds`。禁止退回裸 `eprintln`。
pub(crate) fn log_goal_rounds_stopped(
    session_id: &str,
    reason: &str,
    consecutive_failures: u32,
    rounds_started: u32,
    max_rounds: u32,
) {
    pony_agent_core::agent::otel::log::log_json_with_fields(
        "info",
        "goal_rounds_stopped",
        None,
        &[
            ("session_id", serde_json::json!(session_id)),
            ("reason", serde_json::json!(reason)),
            ("consecutive_failures", serde_json::json!(consecutive_failures)),
            ("rounds_started", serde_json::json!(rounds_started)),
            ("max_rounds", serde_json::json!(max_rounds)),
        ],
    );
}

/// PA-172 §8 B5（遗留 #23）：续轮为待作答宿主请求**让位**的结构化日志。
///
/// 让位语义本身不变（不新增停止变体；用户可见原因由既有 Ask/审批面板承担），但原先该
/// `break` 是静默的 ⇒ 补一条可审计留痕。字段：`session_id` / `pending_requests`（Ask + 审批总数）。
pub(crate) fn log_goal_rounds_yield_pending_requests(session_id: &str, pending_requests: usize) {
    pony_agent_core::agent::otel::log::log_json_with_fields(
        "info",
        "goal_rounds_yield_pending_requests",
        None,
        &[
            ("session_id", serde_json::json!(session_id)),
            ("pending_requests", serde_json::json!(pending_requests)),
        ],
    );
}

pub(crate) fn tui_event_loop(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    state: TuiState,
    control_plane: Arc<pony_agent_core::agent::control_plane::HostControlPlane>,
    rx: Receiver<UiEvent>,
    tx: Sender<UiEvent>,
) -> Result<String, Box<dyn std::error::Error>> {
    event_loop::tui_event_loop(terminal, state, control_plane, rx, tx)
}
