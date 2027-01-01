//! 按 `session_id` 分区的实时会话视图缓冲（支持主会话与子智能体/队友并发流式归约与无损视口切换）。

use std::collections::HashMap;
use std::time::Instant;

use pony_agent_core::agent::goal::GoalRoundStopReason;
use pony_agent_core::agent::retry::ProviderPhase;

use super::{
    ChatMessage, ContextSurfaceLedger, MessageRole, MouseSelectionState, RuntimeMode,
    SessionUsageLedger, SettledTurnOutcome, SettlementAutoWakePolicy, SuspendedTurnContext,
    SUB_SESSION_SWITCH_BLOCKED_NOTICE, ToolActivity, TuiState, TurnMetricsSnapshot, UiEvent, UpstreamIdle, UserFacingError,
    clean_tool_name_display, now_epoch_ms, settled_turn_summary, turn_usage_totals_from_snapshot,
};

/// 后台非活跃会话实时视图缓存上限（超出时按最近更新时刻淘汰非流式条目）。
pub const MAX_CACHED_SESSION_LIVE_VIEWS: usize = 64;

/// 工具事件相位（替代布尔参数，满足 clippy::fn_params_excessive_bools 门禁）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolEventPhase {
    Call,
    Result,
}

/// 后台视图的流式生命周期状态（防止终态后迟到事件重新点亮 `is_streaming`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackgroundTurnLifecycle {
    /// 尚未观察到流式轮次，允许首个 delta/reasoning/tool 事件隐式进入流式态（支持中途接入）。
    #[default]
    Idle,
    /// 当前轮次正在流式推进。
    Streaming,
    /// 当前轮次已收口（completed/failed/cancelled/suspended）；仅 `TurnStarted` 可开启下一轮。
    Settled,
}

/// 后台实时视图来源：区分「从完整视口换出」与「仅靠后台流事件增量累积」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LiveViewOrigin {
    /// 仅由后台流事件增量累积（不含此前已落盘的历史轮次）。
    #[default]
    BackgroundOnly,
    /// 由活动视口 `capture_from` 换出（已包含完整历史消息）。
    CapturedFromViewport,
}

/// 单个会话的实时对话与流式视图状态快照。
///
/// 主会话、子智能体会话、队友会话共用同一数据结构：
/// - 处于后台时由 `apply_background_event` 持续消费带 `session_id` 的流式事件；
/// - 切入视口时无损还原到 `TuiState`，切出时完整换回缓存，避免流式中断或串台。
#[derive(Debug, Clone)]
#[expect(clippy::struct_excessive_bools, reason = "镜像 TuiState 会话级视图字段以支持无损视口换入换出")]
pub struct SessionLiveView {
    pub messages: Vec<ChatMessage>,
    pub active_assistant_index: Option<usize>,
    pub reasoning_turn_closed: bool,
    pub is_streaming: bool,
    pub turn_in_flight: bool,
    pub lifecycle: BackgroundTurnLifecycle,
    pub runtime_mode: RuntimeMode,
    pub status_text: String,
    pub turn_started_at: Option<Instant>,
    pub tool_activity: ToolActivity,
    pub upstream_idle: UpstreamIdle,
    pub provider_retry: Option<(u32, u32)>,
    pub provider_phase: Option<ProviderPhase>,
    pub live_metrics: Option<TurnMetricsSnapshot>,
    pub live_metrics_stale: bool,
    pub session_usage: SessionUsageLedger,
    pub turn_usage: Option<(u64, u64, u64, u64)>,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cache_hit_tokens: u64,
    pub turn_cache_hit_tokens: u64,
    pub last_context_tokens: u64,
    pub last_cache_hit_tokens: Option<u64>,
    pub context_surface: ContextSurfaceLedger,
    pub scroll_offset: u32,
    pub auto_scroll: bool,
    pub stopping_turn_id: Option<String>,
    pub streaming_turn_id: Option<String>,
    pub queued_user_messages: Vec<String>,
    pub settlement_wakeup: SettlementAutoWakePolicy,
    pub queue_notice: Option<(String, Instant)>,
    pub pending_user_turn: Option<SuspendedTurnContext>,
    pub suspended_turn_context: Option<SuspendedTurnContext>,
    pub resume_instruction: Option<String>,
    pub goal_rounds_stopped: Option<GoalRoundStopReason>,
    /// 视图来源（用于还原时决定是否前置已落盘历史轮次）。
    pub origin: LiveViewOrigin,
    /// 是否已收到真实实时流事件（区别于仅占位或空初始态）。
    pub has_live_events: bool,
    pub last_updated_at: Instant,
}

impl Default for SessionLiveView {
    fn default() -> Self {
        Self {
            messages: Vec::new(),
            active_assistant_index: None,
            reasoning_turn_closed: false,
            is_streaming: false,
            turn_in_flight: false,
            lifecycle: BackgroundTurnLifecycle::Idle,
            runtime_mode: RuntimeMode::Ready,
            status_text: "Ready".to_string(),
            turn_started_at: None,
            tool_activity: ToolActivity::default(),
            upstream_idle: UpstreamIdle::default(),
            provider_retry: None,
            provider_phase: None,
            live_metrics: None,
            live_metrics_stale: false,
            session_usage: SessionUsageLedger::default(),
            turn_usage: None,
            total_input_tokens: 0,
            total_output_tokens: 0,
            total_cache_hit_tokens: 0,
            turn_cache_hit_tokens: 0,
            last_context_tokens: 0,
            last_cache_hit_tokens: None,
            context_surface: ContextSurfaceLedger::default(),
            scroll_offset: 0,
            auto_scroll: true,
            stopping_turn_id: None,
            streaming_turn_id: None,
            queued_user_messages: Vec::new(),
            settlement_wakeup: SettlementAutoWakePolicy::Allowed,
            queue_notice: None,
            pending_user_turn: None,
            suspended_turn_context: None,
            resume_instruction: None,
            goal_rounds_stopped: None,
            origin: LiveViewOrigin::BackgroundOnly,
            has_live_events: false,
            last_updated_at: Instant::now(),
        }
    }
}

impl SessionLiveView {
    /// 判断一条事件是否属于后台视图关心的流式事件（用于在未命中缓存时避免插入空条目）。
    pub fn is_routable_background_event(event: &UiEvent) -> bool {
        matches!(
            event,
            UiEvent::TurnStarted
                | UiEvent::ModelCallStarted
                | UiEvent::ProviderRetry { .. }
                | UiEvent::ProviderPhase(_)
                | UiEvent::StreamDelta(_)
                | UiEvent::StreamReasoning(_)
                | UiEvent::StreamToolCall(_)
                | UiEvent::StreamToolResult(_)
                | UiEvent::StreamSurfaceAppend(_)
                | UiEvent::StreamMetrics(_)
                | UiEvent::StreamUsage { .. }
                | UiEvent::StreamCompleted
                | UiEvent::StreamFailed(_)
                | UiEvent::StopRequested { .. }
                | UiEvent::StopTerminal { .. }
                | UiEvent::TurnSuspended { .. }
                | UiEvent::SubagentSettled(_)
        )
    }

    /// 从当前活动 `TuiState` 捕获视口与流式状态（换出到后台缓存）。
    pub fn capture_from(state: &TuiState) -> Self {
        let showing_placeholder = state
            .sub_session
            .as_ref()
            .is_some_and(|sub| sub.showing_placeholder);
        Self {
            messages: if showing_placeholder {
                Vec::new()
            } else {
                state.messages.clone()
            },
            active_assistant_index: if showing_placeholder {
                None
            } else {
                state.active_assistant_index
            },
            reasoning_turn_closed: state.reasoning_turn_closed,
            is_streaming: state.is_streaming,
            turn_in_flight: state.turn_in_flight,
            lifecycle: state.turn_lifecycle,
            runtime_mode: state.runtime_mode.clone(),
            status_text: state.status_text.clone(),
            turn_started_at: state.turn_started_at,
            tool_activity: state.tool_activity.clone(),
            upstream_idle: state.upstream_idle,
            provider_retry: state.provider_retry,
            provider_phase: state.provider_phase.clone(),
            live_metrics: state.live_metrics.clone(),
            live_metrics_stale: state.live_metrics_stale,
            session_usage: state.session_usage,
            turn_usage: state.turn_usage,
            total_input_tokens: state.total_input_tokens,
            total_output_tokens: state.total_output_tokens,
            total_cache_hit_tokens: state.total_cache_hit_tokens,
            turn_cache_hit_tokens: state.turn_cache_hit_tokens,
            last_context_tokens: state.last_context_tokens,
            last_cache_hit_tokens: state.last_cache_hit_tokens,
            context_surface: state.context_surface,
            scroll_offset: state.scroll_offset,
            auto_scroll: state.auto_scroll,
            stopping_turn_id: state.stopping_turn_id.clone(),
            streaming_turn_id: state.streaming_turn_id.clone(),
            queued_user_messages: state.queued_user_messages.clone(),
            settlement_wakeup: state.settlement_wakeup,
            queue_notice: state.queue_notice.clone(),
            pending_user_turn: state.pending_user_turn.clone(),
            suspended_turn_context: state.suspended_turn_context.clone(),
            resume_instruction: state.resume_instruction.clone(),
            goal_rounds_stopped: state.goal_rounds_stopped.clone(),
            origin: LiveViewOrigin::CapturedFromViewport,
            has_live_events: (!state.messages.is_empty() && !showing_placeholder)
                || state.is_streaming
                || state.turn_in_flight,
            last_updated_at: Instant::now(),
        }
    }

    /// 将缓存的会话视口状态无损还原到活动 `TuiState`。
    pub fn restore_into(self, state: &mut TuiState) {
        state.messages = self.messages;
        state.active_assistant_index = self.active_assistant_index;
        state.reasoning_turn_closed = self.reasoning_turn_closed;
        state.is_streaming = self.is_streaming;
        state.turn_in_flight = self.turn_in_flight;
        state.turn_lifecycle = self.lifecycle;
        state.runtime_mode = self.runtime_mode;
        state.status_text = self.status_text;
        state.turn_started_at = self.turn_started_at;
        state.tool_activity = self.tool_activity;
        state.upstream_idle = self.upstream_idle;
        state.provider_retry = self.provider_retry;
        state.provider_phase = self.provider_phase;
        state.live_metrics = self.live_metrics;
        state.live_metrics_stale = self.live_metrics_stale;
        state.session_usage = self.session_usage;
        state.turn_usage = self.turn_usage;
        state.total_input_tokens = self.total_input_tokens;
        state.total_output_tokens = self.total_output_tokens;
        state.total_cache_hit_tokens = self.total_cache_hit_tokens;
        state.turn_cache_hit_tokens = self.turn_cache_hit_tokens;
        state.last_context_tokens = self.last_context_tokens;
        state.last_cache_hit_tokens = self.last_cache_hit_tokens;
        state.context_surface = self.context_surface;
        state.scroll_offset = self.scroll_offset;
        state.auto_scroll = self.auto_scroll;
        state.stopping_turn_id = self.stopping_turn_id;
        state.streaming_turn_id = self.streaming_turn_id;
        state.queued_user_messages = self.queued_user_messages;
        state.settlement_wakeup = self.settlement_wakeup;
        state.queue_notice = self.queue_notice;
        state.pending_user_turn = self.pending_user_turn;
        state.suspended_turn_context = self.suspended_turn_context;
        state.resume_instruction = self.resume_instruction;
        state.goal_rounds_stopped = self.goal_rounds_stopped;
        // 清理前一个会话遗留的瞬时交互/布局状态，防止跨视口串台。
        state.status_dwell.reset();
        state.max_scroll_offset = 0;
        state.effective_scroll_offset = 0;
        state.last_scrollbar_rect = None;
        state.scrollbar_drag = None;
        state.mouse_selection = MouseSelectionState::default();
        state.invalidate_render_cache();
    }

    /// 尝试允许流式增量/工具事件推进：已流式时放行；空闲态隐式进入流式；终态后拒绝迟到事件复活。
    fn allow_or_activate_streaming(&mut self) -> bool {
        if self.is_streaming {
            return true;
        }
        if self.lifecycle != BackgroundTurnLifecycle::Idle {
            return false;
        }
        self.is_streaming = true;
        self.lifecycle = BackgroundTurnLifecycle::Streaming;
        if self.turn_started_at.is_none() {
            self.turn_started_at = Some(Instant::now());
        }
        true
    }

    fn append_assistant_chunk(&mut self, chunk: &str) {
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

    fn apply_stream_reasoning(&mut self, chunk: &str) {
        if chunk.trim().is_empty() {
            return;
        }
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
                } else {
                    self.messages.insert(
                        idx,
                        ChatMessage {
                            role: MessageRole::Thinking,
                            content: chunk.to_string(),
                            timestamp_ms: now_epoch_ms(),
                        },
                    );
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
        self.reasoning_turn_closed = false;
        if !matches!(self.runtime_mode, RuntimeMode::ExecutingTool(_)) {
            self.runtime_mode = RuntimeMode::Thinking;
        }
    }

    fn add_or_update_tool_event(&mut self, desc: &str, phase: ToolEventPhase) {
        let is_done = phase == ToolEventPhase::Result;
        self.active_assistant_index = None;
        for msg in self.messages.iter_mut().rev() {
            match msg.role {
                MessageRole::ToolCall => {
                    msg.content = desc.to_string();
                    if is_done {
                        msg.role = MessageRole::ToolResult;
                    }
                    return;
                }
                MessageRole::User if is_done => {}
                _ => break,
            }
        }
        self.messages.push(ChatMessage {
            role: if is_done {
                MessageRole::ToolResult
            } else {
                MessageRole::ToolCall
            },
            content: desc.to_string(),
            timestamp_ms: now_epoch_ms(),
        });
    }

    fn begin_turn(&mut self) {
        self.is_streaming = true;
        self.lifecycle = BackgroundTurnLifecycle::Streaming;
        // 与主视口派发点同源：轮次起点即进入 Connecting，等待模型首字节期才会落到
        // 「连接中 → 等待响应中…」，而不是残留上一轮终态（卡片会在整段等待期无运行摘要）。
        self.runtime_mode = RuntimeMode::Connecting;
        self.provider_retry = None;
        self.provider_phase = None;
        self.upstream_idle.reset();
        self.active_assistant_index = None;
        self.reasoning_turn_closed = true;
        self.turn_usage = None;
        self.turn_cache_hit_tokens = 0;
        self.live_metrics_stale = self.live_metrics.is_some();
        self.session_usage.begin_turn();
        self.tool_activity.reset();
        self.goal_rounds_stopped = None;
        self.turn_started_at = Some(Instant::now());
    }

    fn clear_switch_blocked_notice(&mut self) {
        if matches!(
            self.queue_notice.as_ref(),
            Some((text, _)) if text == SUB_SESSION_SWITCH_BLOCKED_NOTICE
        ) {
            self.queue_notice = None;
        }
    }

    pub(crate) fn finish_turn(&mut self) {
        self.is_streaming = false;
        self.turn_in_flight = false;
        self.lifecycle = BackgroundTurnLifecycle::Settled;
        self.stopping_turn_id = None;
        self.streaming_turn_id = None;
        self.provider_retry = None;
        self.provider_phase = None;
        self.upstream_idle.reset();
        self.active_assistant_index = None;
        self.suspended_turn_context = None;
        self.pending_user_turn = None;
        self.resume_instruction = None;
        self.clear_switch_blocked_notice();
    }

    fn push_settled_summary(&mut self, outcome: SettledTurnOutcome) {
        let Some(started) = self.turn_started_at.take() else {
            return;
        };
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let content =
            settled_turn_summary(outcome, Some(elapsed_ms), self.tool_activity.call_count());
        self.messages.push(ChatMessage {
            role: MessageRole::System,
            content,
            timestamp_ms: now_epoch_ms(),
        });
        self.auto_scroll = true;
    }

    fn apply_usage_event(
        &mut self,
        input_tokens: u64,
        output_tokens: u64,
        cache_hit_input_tokens: u64,
        total_tokens: u64,
    ) {
        let (prev_out, prev_cache) = self
            .turn_usage
            .map_or((0, 0), |(_, out, cache, _)| (out, cache));
        self.total_input_tokens = input_tokens;
        self.last_context_tokens = input_tokens;
        self.last_cache_hit_tokens = Some(cache_hit_input_tokens);
        self.total_output_tokens = self
            .total_output_tokens
            .saturating_sub(prev_out)
            .saturating_add(output_tokens);
        self.total_cache_hit_tokens = self
            .total_cache_hit_tokens
            .saturating_sub(prev_cache)
            .saturating_add(cache_hit_input_tokens);
        self.turn_cache_hit_tokens = cache_hit_input_tokens;
        if self.live_metrics.is_none() {
            self.context_surface.note_sample(input_tokens);
        }
        self.turn_usage = Some((
            input_tokens,
            output_tokens,
            cache_hit_input_tokens,
            total_tokens,
        ));
    }

    fn apply_stop_terminal_event(&mut self, turn_id: &str, stop_reason: Option<&str>) -> bool {
        match self.stopping_turn_id.as_deref() {
            Some(stopping) if stopping != turn_id => return false,
            Some(_) => {}
            None => {
                if let Some(active) = self.streaming_turn_id.as_deref() {
                    if active != turn_id {
                        return false;
                    }
                }
            }
        }
        self.finish_turn();
        self.runtime_mode = RuntimeMode::Ready;
        if stop_reason == Some("user") {
            self.settlement_wakeup = SettlementAutoWakePolicy::SuppressedAfterUserStop;
        }
        self.status_text = match stop_reason {
            Some("user") => "已停止（用户中断）".to_string(),
            _ => "已停止".to_string(),
        };
        self.push_settled_summary(SettledTurnOutcome::Cancelled);
        true
    }

    fn apply_turn_suspended_event(&mut self) {
        if let Some(pending) = self.pending_user_turn.take() {
            if self.streaming_turn_id.as_deref() == Some(pending.turn_id.as_str()) {
                self.suspended_turn_context = Some(pending);
            }
        }
        self.is_streaming = false;
        self.turn_in_flight = false;
        self.stopping_turn_id = None;
        self.lifecycle = BackgroundTurnLifecycle::Settled;
        // 挂起在等用户：与主视口 TurnSuspended 同口径落到终态并清空覆盖位，
        // 避免切回主视口 / 卡片摘要时残留「思考中/运行中」。
        self.runtime_mode = RuntimeMode::WaitingApproval;
        self.provider_retry = None;
        self.provider_phase = None;
        self.upstream_idle.reset();
        self.clear_switch_blocked_notice();
        self.status_text = "等待用户输入确认...".to_string();
    }

    fn apply_streaming_content_event(&mut self, event: &UiEvent) -> Option<bool> {
        match event {
            UiEvent::StreamDelta(delta) => {
                if !self.allow_or_activate_streaming() {
                    return Some(false);
                }
                self.provider_retry = None;
                self.provider_phase = None;
                self.upstream_idle.note_delta();
                self.append_assistant_chunk(delta);
                if !matches!(self.runtime_mode, RuntimeMode::ExecutingTool(_)) {
                    self.runtime_mode = RuntimeMode::Responding;
                }
                Some(true)
            }
            UiEvent::StreamReasoning(delta) => {
                if !self.allow_or_activate_streaming() {
                    return Some(false);
                }
                self.provider_retry = None;
                self.provider_phase = None;
                self.upstream_idle.note_delta();
                self.apply_stream_reasoning(delta);
                Some(true)
            }
            UiEvent::StreamToolCall(call) => {
                if !self.allow_or_activate_streaming() {
                    return Some(false);
                }
                // 工具调用 = 上游已恢复产出（与增量/思考同口径）⇒ 摘除重试与阶段覆盖位。
                self.provider_retry = None;
                self.provider_phase = None;
                let tool_name = clean_tool_name_display(call);
                self.runtime_mode = RuntimeMode::ExecutingTool(tool_name);
                self.add_or_update_tool_event(call, ToolEventPhase::Call);
                self.tool_activity.record_call(call);
                self.upstream_idle.reset();
                Some(true)
            }
            UiEvent::StreamToolResult(res) => {
                if !self.is_streaming && self.lifecycle == BackgroundTurnLifecycle::Settled {
                    return Some(false);
                }
                self.add_or_update_tool_event(res, ToolEventPhase::Result);
                self.tool_activity.complete(res);
                if self.is_streaming {
                    self.runtime_mode = RuntimeMode::Responding;
                }
                Some(true)
            }
            _ => None,
        }
    }

    /// 将后台会话的一条流式事件归约到本视图缓存中。
    ///
    /// 返回 `true` 表示事件有效且状态发生变更（供事件循环决定是否刷新抽屉等 UI）。
    pub fn apply_background_event(&mut self, event: &UiEvent) -> bool {
        let changed = if let Some(handled) = self.apply_streaming_content_event(event) {
            handled
        } else {
            match event {
                UiEvent::TurnStarted => {
                    self.begin_turn();
                    true
                }
                UiEvent::ModelCallStarted => {
                    if self.lifecycle == BackgroundTurnLifecycle::Settled {
                        return false;
                    }
                    // 中途接入（未见 TurnStarted）：进入连接态，运行摘要才能落到等待响应中。
                    if self.lifecycle == BackgroundTurnLifecycle::Idle {
                        self.runtime_mode = RuntimeMode::Connecting;
                    }
                    self.upstream_idle.note_request_sent();
                    true
                }
                UiEvent::ProviderRetry {
                    attempt,
                    max_attempts,
                } => {
                    if !self.is_streaming {
                        return false;
                    }
                    self.provider_retry = Some((*attempt, (*max_attempts).max(1)));
                    self.upstream_idle.reset();
                    if let Some(last) = self.messages.last() {
                        if matches!(last.role, MessageRole::Assistant | MessageRole::Thinking) {
                            self.messages.pop();
                        }
                    }
                    self.active_assistant_index = None;
                    true
                }
                UiEvent::ProviderPhase(phase) => {
                    if !self.is_streaming {
                        return false;
                    }
                    self.provider_phase = Some(phase.clone());
                    self.upstream_idle.reset();
                    true
                }
                UiEvent::StreamSurfaceAppend(tokens) => {
                    self.context_surface.note_surface_append(*tokens);
                    true
                }
                UiEvent::StreamMetrics(metrics) => {
                    self.session_usage
                        .set_turn(turn_usage_totals_from_snapshot(metrics));
                    if let Some(pressure) = metrics.context_input_tokens.or(metrics.input_tokens) {
                        self.context_surface.note_sample(pressure);
                    }
                    self.live_metrics = Some(metrics.clone());
                    self.live_metrics_stale = false;
                    true
                }
                UiEvent::StreamUsage {
                    input_tokens,
                    output_tokens,
                    cache_hit_input_tokens,
                    total_tokens,
                } => {
                    self.apply_usage_event(
                        *input_tokens,
                        *output_tokens,
                        *cache_hit_input_tokens,
                        *total_tokens,
                    );
                    true
                }
                UiEvent::StreamCompleted => {
                    self.finish_turn();
                    self.runtime_mode = RuntimeMode::Completed;
                    self.status_text = "Turn completed".to_string();
                    self.push_settled_summary(SettledTurnOutcome::Completed);
                    true
                }
                UiEvent::StreamFailed(err) => {
                    self.finish_turn();
                    eprintln!("[pony-tui] background turn failed: {err}");
                    let error = UserFacingError::from_error(err);
                    let summary = error.summary().to_string();
                    self.status_text.clone_from(&summary);
                    self.runtime_mode = RuntimeMode::Failed(summary);
                    self.push_settled_summary(SettledTurnOutcome::Failed(error));
                    true
                }
                UiEvent::StopRequested { turn_id } => {
                    self.stopping_turn_id = Some(turn_id.clone());
                    self.streaming_turn_id = Some(turn_id.clone());
                    self.status_text = "正在停止…".to_string();
                    true
                }
                UiEvent::StopTerminal {
                    turn_id,
                    stop_reason,
                } => self.apply_stop_terminal_event(turn_id, stop_reason.as_deref()),
                UiEvent::TurnSuspended { .. } => {
                    self.apply_turn_suspended_event();
                    true
                }
                UiEvent::SubagentSettled(text) => {
                    if text.trim().is_empty() {
                        return false;
                    }
                    self.messages.push(ChatMessage {
                        role: MessageRole::System,
                        content: text.clone(),
                        timestamp_ms: now_epoch_ms(),
                    });
                    self.active_assistant_index = None;
                    self.auto_scroll = true;
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.has_live_events = true;
            self.last_updated_at = Instant::now();
        }
        changed
    }
}

/// 淘汰超限的非活跃会话缓存（仅淘汰 `!is_streaming && !turn_in_flight` 的最旧条目）。
pub fn prune_inactive_live_views<S: std::hash::BuildHasher>(
    views: &mut HashMap<String, SessionLiveView, S>,
    max_entries: usize,
) {
    while views.len() > max_entries {
        let oldest_inactive = views
            .iter()
            .filter(|(_, view)| !view.is_streaming && !view.turn_in_flight)
            .min_by_key(|(_, view)| view.last_updated_at)
            .map(|(sid, _)| sid.clone());
        let Some(sid) = oldest_inactive else {
            break;
        };
        views.remove(&sid);
    }
}

impl crate::tui::UiEvent {
    /// 将流式事件包裹为指定会话的信封；`session_id` 为空时原样返回。
    pub fn for_session(session_id: impl Into<String>, event: Self) -> Self {
        let sid = session_id.into();
        let trimmed = sid.trim();
        if trimmed.is_empty() {
            event
        } else {
            Self::SessionStream {
                session_id: trimmed.to_string(),
                event: Box::new(event),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::SubSessionContext;
    use pony_agent_core::agent::runtime::TurnStreamEvent;
    use pony_agent_core::agent::subagent_runtime::forward_subagent_event_to_observer;
    use pony_agent_core::agent::turn_flow::TurnEventSink;
    use std::sync::{Mutex, mpsc};

    static OBSERVER_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn sample_stream_event(
        session_id: Option<&str>,
        turn_id: &str,
        text: Option<&str>,
    ) -> TurnStreamEvent {
        let mut ev: TurnStreamEvent = serde_json::from_value(serde_json::json!({
            "turnId": turn_id,
            "kind": "delta",
        }))
        .expect("TurnStreamEvent 反序列化失败");
        ev.session_id = session_id.map(str::to_string);
        ev.text = text.map(str::to_string);
        ev
    }

    #[test]
    fn background_view_reduces_thinking_tools_delta_and_completion() {
        let mut view = SessionLiveView::default();
        assert!(view.apply_background_event(&UiEvent::TurnStarted));
        assert!(view.is_streaming);
        assert!(view.apply_background_event(&UiEvent::StreamReasoning("分析代码结构".into())));
        assert!(view.apply_background_event(&UiEvent::StreamToolCall("Read src/lib.rs".into())));
        assert!(matches!(view.runtime_mode, RuntimeMode::ExecutingTool(_)));
        assert!(
            view.apply_background_event(&UiEvent::StreamToolResult("Read src/lib.rs ✓".into()))
        );
        assert!(view.apply_background_event(&UiEvent::StreamDelta("结论：".into())));
        assert!(view.apply_background_event(&UiEvent::StreamDelta("已定位根因".into())));
        assert!(view.apply_background_event(&UiEvent::StreamCompleted));

        assert!(!view.is_streaming);
        assert!(!view.turn_in_flight);
        assert_eq!(view.lifecycle, BackgroundTurnLifecycle::Settled);
        assert_eq!(view.runtime_mode, RuntimeMode::Completed);
        assert!(view.has_live_events);
        assert!(
            view.messages
                .iter()
                .any(|m| m.role == MessageRole::Thinking && m.content.contains("分析代码结构"))
        );
        assert!(
            view.messages
                .iter()
                .any(|m| m.role == MessageRole::ToolResult && m.content.contains("Read src/lib.rs"))
        );
        assert!(
            view.messages
                .iter()
                .any(|m| m.role == MessageRole::Assistant && m.content == "结论：已定位根因")
        );
    }

    #[test]
    fn late_events_after_terminal_do_not_resurrect_streaming() {
        let mut view = SessionLiveView::default();
        assert!(view.apply_background_event(&UiEvent::TurnStarted));
        assert!(view.apply_background_event(&UiEvent::StreamDelta("done".into())));
        assert!(view.apply_background_event(&UiEvent::StreamCompleted));
        assert!(!view.is_streaming);

        // 终态后迟到的增量/工具结果必须被拒绝，不能重新点亮 is_streaming
        assert!(!view.apply_background_event(&UiEvent::StreamDelta("stale".into())));
        assert!(!view.apply_background_event(&UiEvent::StreamReasoning("stale".into())));
        assert!(!view.apply_background_event(&UiEvent::StreamToolCall("stale".into())));
        assert!(!view.apply_background_event(&UiEvent::StreamToolResult("stale".into())));
        assert!(!view.is_streaming);

        // 新一轮 TurnStarted 可以重新进入流式态
        assert!(view.apply_background_event(&UiEvent::TurnStarted));
        assert!(view.is_streaming);
        assert!(view.apply_background_event(&UiEvent::StreamDelta("next".into())));
    }

    #[test]
    fn stop_terminal_checks_turn_id_and_maps_reason_to_ready() {
        let mut view = SessionLiveView::default();
        assert!(view.apply_background_event(&UiEvent::TurnStarted));
        assert!(view.apply_background_event(&UiEvent::StopRequested {
            turn_id: "t-2".into(),
        }));
        assert_eq!(view.status_text, "正在停止…");

        // 旧轮 turn_id 的 StopTerminal 必须忽略
        assert!(!view.apply_background_event(&UiEvent::StopTerminal {
            turn_id: "t-1".into(),
            stop_reason: Some("user".into()),
        }));
        assert!(view.is_streaming);

        // 匹配的 turn_id 正常收口到 RuntimeMode::Ready 与中文文案
        assert!(view.apply_background_event(&UiEvent::StopTerminal {
            turn_id: "t-2".into(),
            stop_reason: Some("user".into()),
        }));
        assert!(!view.is_streaming);
        assert_eq!(view.runtime_mode, RuntimeMode::Ready);
        assert_eq!(view.status_text, "已停止（用户中断）");
        assert_eq!(
            view.settlement_wakeup,
            SettlementAutoWakePolicy::SuppressedAfterUserStop
        );
    }

    #[test]
    fn turn_suspended_clears_streaming_and_captures_pending_turn() {
        let mut view = SessionLiveView {
            is_streaming: true,
            turn_in_flight: true,
            streaming_turn_id: Some("t-9".into()),
            runtime_mode: RuntimeMode::ExecutingTool("运行".into()),
            provider_retry: Some((1, 3)),
            provider_phase: Some(pony_agent_core::agent::retry::ProviderPhase::LocalFallback),
            pending_user_turn: Some(SuspendedTurnContext {
            turn_id: "t-9".into(),
            user_message: "请执行部署".into(),
        }),
            ..Default::default()
        };

        assert!(view.apply_background_event(&UiEvent::TurnSuspended {
            run_id: Some("req-1".into()),
        }));
        assert!(!view.is_streaming);
        assert!(!view.turn_in_flight);
        assert_eq!(view.runtime_mode, RuntimeMode::WaitingApproval);
        assert_eq!(view.provider_retry, None);
        assert_eq!(view.provider_phase, None);
        assert_eq!(view.status_text, "等待用户输入确认...");
        assert_eq!(
            view.suspended_turn_context
                .as_ref()
                .map(|c| c.user_message.as_str()),
            Some("请执行部署")
        );
    }

    #[test]
    fn capture_and_restore_round_trip_preserves_queue_and_resets_ephemeral_ui() {
        let mut src = TuiState {
            session_id: "main-1".into(),
            is_streaming: true,
            turn_in_flight: true,
            scroll_offset: 17,
            auto_scroll: false,
            ..Default::default()
        };
        src.queued_user_messages.push("后续指令".into());
        src.settlement_wakeup = SettlementAutoWakePolicy::SuppressedAfterUserStop;
        src.suspended_turn_context = Some(SuspendedTurnContext {
            turn_id: "t-5".into(),
            user_message: "审批前指令".into(),
        });
        src.append_assistant_chunk("主会话进行中...");
        src.runtime_mode = RuntimeMode::Responding;

        let captured = SessionLiveView::capture_from(&src);
        let mut dst = TuiState {
            max_scroll_offset: 99,
            effective_scroll_offset: 42,
            scrollbar_drag: Some(3),
            ..Default::default()
        };
        captured.restore_into(&mut dst);

        assert!(dst.is_streaming);
        assert!(dst.turn_in_flight);
        assert_eq!(dst.scroll_offset, 17);
        assert!(!dst.auto_scroll);
        assert_eq!(dst.queued_user_messages, vec!["后续指令".to_string()]);
        assert_eq!(
            dst.settlement_wakeup,
            SettlementAutoWakePolicy::SuppressedAfterUserStop
        );
        assert_eq!(
            dst.suspended_turn_context
                .as_ref()
                .map(|c| c.user_message.as_str()),
            Some("审批前指令")
        );
        assert_eq!(dst.max_scroll_offset, 0);
        assert_eq!(dst.effective_scroll_offset, 0);
        assert_eq!(dst.scrollbar_drag, None);
    }

    #[test]
    fn capture_from_excludes_placeholder_from_has_live_events() {
        let mut state = TuiState::default();
        state.messages.push(ChatMessage {
            role: MessageRole::System,
            content: "正在等待输出".into(),
            timestamp_ms: 0,
        });
        state.sub_session = Some(SubSessionContext {
            target: "subagent:a-1".into(),
            name: "researcher".into(),
            role: "subagent".into(),
            position: Some((1, 1)),
            showing_placeholder: true,
        });
        let captured = SessionLiveView::capture_from(&state);
        assert!(!captured.has_live_events);
        assert!(captured.messages.is_empty());
    }

    #[test]
    fn prune_keeps_streaming_sessions_and_evicts_oldest_inactive() {
        let mut views = HashMap::new();
        let active = SessionLiveView {
            is_streaming: true,
            ..Default::default()
        };
        views.insert("active-1".into(), active);

        let now = Instant::now();
        let old_done = SessionLiveView {
            last_updated_at: now
            .checked_sub(std::time::Duration::from_secs(60))
            .unwrap_or(now),
            ..Default::default()
        };
        views.insert("old-done".into(), old_done);

        let new_done = SessionLiveView::default();
        views.insert("new-done".into(), new_done);

        prune_inactive_live_views(&mut views, 2);
        assert!(views.contains_key("active-1"));
        assert!(views.contains_key("new-done"));
        assert!(!views.contains_key("old-done"));
    }

    #[test]
    fn subagent_observer_sink_requires_session_id_and_isolates_sealed_turn_ids() {
        let (tx, rx) = mpsc::channel();
        let sink = crate::tui::runtime_bridge::TuiTurnSink::for_subagent_observer(tx);

        // 无 session_id 的载荷必须 fail-closed 丢弃，防止串台
        sink.emit("turn:delta", sample_stream_event(None, "t-1", Some("orphan")));
        assert!(rx.try_recv().is_err());

        // 会话 A 封口 turn_id="t-shared" 不得阻断会话 B 的同名 turn_id
        sink.emit(
            "turn:completed",
            sample_stream_event(Some("sub-a"), "t-shared", None),
        );
        sink.emit(
            "turn:delta",
            sample_stream_event(Some("sub-a"), "t-shared", Some("late-a")),
        );
        sink.emit(
            "turn:delta",
            sample_stream_event(Some("sub-b"), "t-shared", Some("live-b")),
        );

        let events: Vec<UiEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            UiEvent::SessionStream { session_id, event }
                if session_id == "sub-a" && matches!(event.as_ref(), UiEvent::StreamCompleted)
        ));
        assert!(matches!(
            &events[1],
            UiEvent::SessionStream { session_id, event }
                if session_id == "sub-b" && matches!(event.as_ref(), UiEvent::StreamDelta(s) if s == "live-b")
        ));
    }

    #[test]
    fn subagent_observer_guard_forwards_and_does_not_clobber_newer_observer() {
        let _lock = OBSERVER_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (tx1, rx1) = mpsc::channel();
        let (tx2, rx2) = mpsc::channel();
        let guard1 = crate::tui::runtime_bridge::register_tui_subagent_event_observer(tx1);
        let guard2 = crate::tui::runtime_bridge::register_tui_subagent_event_observer(tx2);

        // 先 drop 旧 guard1，不得把新 guard2 的观察者清空
        drop(guard1);
        forward_subagent_event_to_observer(
            "turn:delta",
            &sample_stream_event(Some("subagent-live-2"), "t-live", Some("仍在接收")),
        );
        assert!(rx1.try_recv().is_err());
        assert!(matches!(
            rx2.try_recv(),
            Ok(UiEvent::SessionStream { session_id, .. }) if session_id == "subagent-live-2"
        ));

        // drop guard2 后观察者被清空
        drop(guard2);
        forward_subagent_event_to_observer(
            "turn:delta",
            &sample_stream_event(Some("subagent-live-2"), "t-after", Some("应静默")),
        );
        assert!(rx2.try_recv().is_err());
    }
}
