//! TUI 主事件循环与分发器（Wave A：从 `tui.rs` 机械外移）。

use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyModifiers,
};
use crossterm::execute;

use std::sync::atomic::Ordering;

use crate::tui::{
    CTRL_C_EXIT_CONFIRM_NOTICE, CTRL_C_EXIT_CONFIRM_WINDOW_MS, ChatMessage,
    ComposerControlAction, ComposerEnterAction, CtrlCAction, CtrlCExitArm, CtrlCExitVerdict,
    GIT_BRANCH_REFRESH_MS, GoalRoundCancelToken, GoalRoundLoopLeaseRegistry, InputPumpAction,
    InteractionMode,
    MessageRole, ProviderRegistryStore, QUEUE_DISPATCH_LATCH_MS, QueueFeedbackChannel,
    QueueFeedbackKind, QueueImmediateAction, QueuedUserMessage, SHUTDOWN_REQUESTED,
    STOP_SEQUENCE_MS, StopReason, StopSequenceState, SteerTurnCommand, StopTurnCommand, SubSessionShortcut,
    DeferredResumeTurn, TurnLoopInFlightRegistry, TuiState, TuiTerminal, UiEvent,
    apply_archive_plan, apply_queue_feedback, dispatch_approval_resume,
    apply_terminal_reentry, archive_command_arg, mode_command_arg, classify_input_poll, composer_buffer_for_dispatch,
    composer_control_action, composer_enter_action, composer_history_recall,
    composer_vertical_navigation, ctrl_c_action, drain_next_queued, encode_osc52_copy,
    enter_selected_agent_session, exit_cleanup_plan, extract_selection_across_with_meta,
    input_is_alias, is_archive_shortcut, is_ctrl_c_key, is_hide_process_shortcut, is_local_control_command,
    is_bots_layout_shortcut,
    is_modal_mode, is_panel_command, is_session_mutating_command, should_handle_global_permission_shortcut,
    is_suspend_shortcut, is_ui_idle_for_dispatch, key_class_label, kill_selected_job,
    model_items_for_provider, new_goal_round_loop_lease_registry, next_stop_identity, now_epoch_ms,
    now_ms, orphan_dispatch_payload, parse_command_input, persist_tui_preferences, projection,
    queue_dispatch_fields, queue_dispatch_latch_active, queue_feedback,
    queue_immediate_action, queued_dispatch_diverged, request_terminal_refresh, requeue_front,
    resolve_active_provider_id, return_to_main_session, reveal_task_center_selection, rewind,
    scrollbar_mouse_event, selection_drag_point, selection_point_at, shortcuts,
    should_drive_running_clock, should_reinject_auto_submit, spawn_model_discovery, status_bar,
    streaming_enter_pre_action, streaming_key_disposition, sub_session_shortcut, suspend_tui,
    switch_sub_session, sync_pending_control_request, take_next_queued_for_dispatch,
    take_refresh_request, task_center, task_center_tab_is_agents, task_center_tab_is_jobs,
    terminal_reentry_plan, tui_queue_log, ui, unknown_command_notice, unknown_slash_command,
    StreamingEnterPre, StreamingKeyDisposition,
};

mod frame_pacing;
mod host_events;
// 契约 C4（R2 MINOR-3）：续轮处理器（含在飞守卫）供验收测试直接驱动；生产侧仍由
// `handle_host_ui_event` 内部调用，故仅测试构建需要这条再导出（避免 lib 构建未用告警）。
#[cfg(test)]
pub(crate) use host_events::{handle_approval_resume_turn, handle_ask_resume_turn};
mod keys_modal;
pub(crate) mod slash_dispatch;

// `RedrawUrgency` 经 `event_loop` 重导出：验收测试（`crate::tui::tests`）按
// `crate::tui::event_loop::RedrawUrgency` 路径取用（tess 契约 C4 测试）。
pub(crate) use frame_pacing::RedrawUrgency;
use frame_pacing::{
    DrawDecision, MAX_EVENT_DRAIN_PER_TICK, STREAMING_FRAME_INTERVAL,
    classify_ui_event_urgency, decide_draw, should_forward_mouse_event,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyFlow {
    ContinueLoop,
    Fallthrough,
    ExitLoop,
}

pub(super) struct EventLoopCtx<'a> {
    pub(super) terminal: &'a mut TuiTerminal,
    pub(super) state: TuiState,
    pub(super) control_plane: Arc<pony_agent_core::agent::control_plane::HostControlPlane>,
    pub(super) rx: Receiver<UiEvent>,
    pub(super) tx: Sender<UiEvent>,
    pub(super) current_turn_ids: crate::tui::runtime_bridge::CurrentTurnIdRegistry,
    pub(super) inflight_turns: Arc<std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>>,
    pub(super) goal_round_cancel: GoalRoundCancelToken,
    pub(super) goal_round_loop_lease: GoalRoundLoopLeaseRegistry,
    pub(super) turn_loop_in_flight: TurnLoopInFlightRegistry,
    pub(super) dirty: bool,
    pub(super) redraw_urgency: RedrawUrgency,
    pub(super) queue_dispatch_deadline: Option<std::time::Instant>,
    pub(super) queue_dispatch_payload: Option<(String, QueuedUserMessage)>,
    pub(super) rewind_esc_arm: rewind::RewindEscArm,
    pub(super) ctrl_c_exit_arm: CtrlCExitArm,
    pub(super) stop_sequence: StopSequenceState,
    pub(super) stop_sequence_generation: u64,
    pub(super) stop_sequence_turn_id: Option<String>,
}

impl EventLoopCtx<'_> {
    pub(super) fn mark_immediate(&mut self) {
        self.dirty = true;
        self.redraw_urgency = self.redraw_urgency.merge(RedrawUrgency::Immediate);
    }

    pub(super) fn mark_coalesced(&mut self) {
        self.dirty = true;
        self.redraw_urgency = self.redraw_urgency.merge(RedrawUrgency::Coalesced);
    }

    pub(super) fn effective_urgency(&self) -> RedrawUrgency {
        if self.dirty && self.redraw_urgency == RedrawUrgency::None {
            RedrawUrgency::Immediate
        } else {
            self.redraw_urgency
        }
    }

    pub(super) fn clear_dirty(&mut self) {
        self.dirty = false;
        self.redraw_urgency = RedrawUrgency::None;
    }
}

/// 撤防 Ctrl+C 二次退出上膛，并在底栏仍显示该提示时立即清掉并触发重绘。
fn disarm_ctrl_c_exit(ctx: &mut EventLoopCtx<'_>) {
    if ctx.ctrl_c_exit_arm.disarm()
        && ctx
            .state
            .clear_status_notice_if_eq(CTRL_C_EXIT_CONFIRM_NOTICE)
    {
        ctx.mark_immediate();
    }
}

/// 画帧前同步 Ctrl+C 退出上膛态：进入流式态或超过确认窗口时自动撤防并刷新消掉提示。
fn sync_ctrl_c_exit_arm(ctx: &mut EventLoopCtx<'_>) {
    if ctx.state.is_streaming {
        disarm_ctrl_c_exit(ctx);
    } else if ctx
        .ctrl_c_exit_arm
        .clear_if_expired(now_ms(), CTRL_C_EXIT_CONFIRM_WINDOW_MS)
        && ctx
            .state
            .clear_status_notice_if_eq(CTRL_C_EXIT_CONFIRM_NOTICE)
    {
        ctx.mark_immediate();
    }
}

/// 处理 Ctrl+C 顶层按键：流式中单按中断；有草稿清草稿（不顺带退出）；空闲无草稿连按两次退出。
fn handle_ctrl_c_key(ctx: &mut EventLoopCtx<'_>) -> KeyFlow {
    match ctrl_c_action(ctx.state.is_streaming, !ctx.state.input_buffer.is_empty()) {
        CtrlCAction::InterruptTurn => {
            disarm_ctrl_c_exit(ctx);
            if ctx.state.sub_session.is_some()
                && crate::tui::runtime_bridge::get_current_turn_id(
                    &ctx.current_turn_ids,
                    &ctx.state.session_id,
                )
                .is_none()
            {
                crate::tui::runtime_bridge::sub_session_notice(
                    &mut ctx.state,
                    "后台子会话暂不支持在此中断，请按 Ctrl+↑ 返回主会话或等待完成",
                );
                ctx.mark_immediate();
                return KeyFlow::ContinueLoop;
            }
            // wave-60 §C9：Ctrl+C 单按保留「立即中断」语义（不要求双击），
            // 但同样走「请求 → 事件驱动终态」：此处不置 `is_streaming=false`、
            // 不打印任何「已中断」类终态文案（防假终态）。
            // 已受理的停止请求在等终态 ⇒ 不重复派发。
            // wave-63 §T3：此时按键**不得静默吞** —— `note_stopping_key` 会置
            // 「等待安全收口」提示（流式行可见）并返回 false，拦下重复派发。
            if ctx.state.note_stopping_key() {
                ctx.goal_round_cancel.cancel_for(&ctx.state.session_id);
                // NFR `lock_scope_bounded`：先取再放 —— 绝不在持锁期间调用
                // `stop_turn`（其会同步回调 sink.emit，存在锁重入/死锁风险）。
                let stopping_turn = crate::tui::runtime_bridge::take_current_turn_id(
                    &ctx.current_turn_ids,
                    &ctx.state.session_id,
                );
                if let Some(turn_id) = stopping_turn {
                    ctx.control_plane.stop_turn(StopTurnCommand {
                        turn_id: turn_id.clone(),
                        stop_reason: Some(StopReason::User),
                    });
                    ctx.state.apply_stop_requested(&turn_id);
                }
            }
            ctx.mark_immediate();
            KeyFlow::ContinueLoop
        }
        CtrlCAction::ClearDraft => {
            disarm_ctrl_c_exit(ctx);
            ctx.state.clear_input();
            ctx.mark_immediate();
            KeyFlow::ContinueLoop
        }
        CtrlCAction::Exit => match ctx
            .ctrl_c_exit_arm
            .press(now_ms(), CTRL_C_EXIT_CONFIRM_WINDOW_MS)
        {
            CtrlCExitVerdict::Armed => {
                ctx.state.set_status_notice(CTRL_C_EXIT_CONFIRM_NOTICE);
                ctx.mark_immediate();
                KeyFlow::ContinueLoop
            }
            CtrlCExitVerdict::ConfirmExit => KeyFlow::ExitLoop,
        },
    }
}

/// 将待回队消息按来源 `session_id` 放回对应会话队首（若来源会话已切入后台则写回其 `session_live_views`）。
pub(super) fn requeue_for_session(state: &mut TuiState, target_session_id: &str, message: String) {
    if state.session_id == target_session_id {
        requeue_front(state, message);
        return;
    }
    let trimmed = message.trim();
    if trimmed.is_empty() || target_session_id.trim().is_empty() {
        return;
    }
    let view = state
        .session_live_views
        .entry(target_session_id.to_string())
        .or_default();
    view.queued_user_messages.insert(0, trimmed.to_string());
    view.has_live_events = true;
}

/// C21/C26：处理排队自动提交。直接校验来源会话并原地提交（不二次回灌无标签 Enter），消除跨会话竞态窗口。
fn handle_queued_auto_submit(ctx: &mut EventLoopCtx<'_>, session_id: &str) -> KeyFlow {
    if session_id != ctx.state.session_id {
        if let Some((origin_sid, payload)) = ctx.queue_dispatch_payload.take() {
            if !queued_dispatch_diverged(Some(&payload), &ctx.state.input_buffer) {
                ctx.state.clear_input();
            }
            requeue_for_session(&mut ctx.state, &origin_sid, payload);
        }
        ctx.queue_dispatch_deadline = None;
        ctx.mark_immediate();
        return KeyFlow::ContinueLoop;
    }
    if queued_dispatch_diverged(
        ctx.queue_dispatch_payload
            .as_ref()
            .map(|(_, text)| text.as_str()),
        &ctx.state.input_buffer,
    ) {
        if let Some((origin_sid, payload)) = ctx.queue_dispatch_payload.take() {
            requeue_for_session(&mut ctx.state, &origin_sid, payload);
        }
        ctx.queue_dispatch_deadline = None;
        tui_queue_log(
            "warn",
            "composer_queue_dispatch_blocked",
            &ctx.state,
            &[
                ("reason", serde_json::json!("composer_diverged")),
                ("requeued", serde_json::json!(ctx.state.queued_count())),
            ],
        );
        ctx.mark_immediate();
        return KeyFlow::ContinueLoop;
    }
    let mode_is_modal = is_modal_mode(&ctx.state.mode);
    if should_reinject_auto_submit(
        mode_is_modal,
        ctx.state.pending_request.is_some(),
        ctx.state.ask_user_state.is_some(),
        ctx.state.permission_state.is_some(),
    ) {
        tui_queue_log("info", "composer_queue_autosubmit", &ctx.state, &[]);
        let flow = slash_dispatch::handle_normal_enter(ctx);
        ctx.mark_immediate();
        return match flow {
            KeyFlow::ExitLoop => KeyFlow::ExitLoop,
            KeyFlow::ContinueLoop | KeyFlow::Fallthrough => KeyFlow::ContinueLoop,
        };
    }
    if let Some((origin_sid, pending)) = ctx.queue_dispatch_payload.take() {
        requeue_for_session(&mut ctx.state, &origin_sid, pending);
    } else {
        let pending = ctx.state.input_buffer.trim().to_string();
        requeue_front(&mut ctx.state, pending);
    }
    ctx.state.clear_input();
    ctx.queue_dispatch_deadline = None;
    tui_queue_log(
        "warn",
        "composer_queue_autosubmit_blocked",
        &ctx.state,
        &[
            ("mode", serde_json::json!(format!("{:?}", ctx.state.mode))),
            ("requeued", serde_json::json!(ctx.state.queued_count())),
        ],
    );
    ctx.mark_immediate();
    KeyFlow::ContinueLoop
}

/// C27：收割过期孤儿派发载荷，回队到原会话并清理未偏离的残留输入。
fn handle_orphan_dispatch_payload(ctx: &mut EventLoopCtx<'_>) -> bool {
    let dispatch_pending = queue_dispatch_latch_active(ctx.queue_dispatch_deadline);
    let Some(orphan) = orphan_dispatch_payload(
        ctx.queue_dispatch_payload
            .as_ref()
            .map(|(_, text)| text.as_str()),
        dispatch_pending,
    ) else {
        return false;
    };
    let origin_sid = ctx
        .queue_dispatch_payload
        .take()
        .map_or_else(|| ctx.state.session_id.clone(), |(sid, _)| sid);
    if origin_sid == ctx.state.session_id
        || !queued_dispatch_diverged(Some(&orphan), &ctx.state.input_buffer)
    {
        ctx.state.clear_input();
    }
    requeue_for_session(&mut ctx.state, &origin_sid, orphan);
    tui_queue_log(
        "warn",
        "composer_queue_dispatch_blocked",
        &ctx.state,
        &[
            ("reason", serde_json::json!("orphan_payload_requeued")),
            ("requeued", serde_json::json!(ctx.state.queued_count())),
        ],
    );
    ctx.mark_immediate();
    true
}

pub(crate) fn tui_event_loop(
    terminal: &mut TuiTerminal,
    mut state: TuiState,
    control_plane: Arc<pony_agent_core::agent::control_plane::HostControlPlane>,
    rx: Receiver<UiEvent>,
    tx: Sender<UiEvent>,
) -> Result<String, Box<dyn std::error::Error>> {
    let current_turn_ids: crate::tui::runtime_bridge::CurrentTurnIdRegistry =
        Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    // wave-tui-session-resilience C7：在飞 turn 句柄按轮次线程收敛，退出时先取消再等待。
    let inflight_turns: Arc<std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    // 契约 F-G：goal 自动续轮的取消令牌（Esc 置位；新一轮用户消息提交时重置）。
    let goal_round_cancel = GoalRoundCancelToken::new();
    // PA-171 C1-T2：goal 续轮**单循环租约**（与 cancel token 同级持有，跨轮次线程共享）。
    // 每个用户提交各起一个轮次线程（F14），两个线程各自的续轮循环会叠加成「2×8=16 轮」——
    // 租约保证同一时刻只有一个续轮循环真正推进 goal 轮。
    // 注册表的构造也走库侧唯一入口（`agent::goal_lease::new_goal_round_loop_lease_registry`），
    // 避免 bin 与 lib 各写一遍 `Arc::new(Mutex::new(HashSet::new()))`。
    let goal_round_loop_lease: GoalRoundLoopLeaseRegistry =
        new_goal_round_loop_lease_registry();
    // C10 / PA-172 §8 B3：轮次线程在飞注册表（派发闸门第 4 判据）。轮次线程进入时插入本会话
    // id、线程体结束（含 panic 展开）时由 `TurnLoopInFlightGuard::drop` **只**移除本会话；
    // 判据是「**本会话**有没有在飞轮次线程」而非「有没有 armed goal」，避免 armed-but-idle
    // 的会话把排队消息永久卡住；分区后 A 会话的提前 return 不再误清 B 会话的在飞语义。
    let turn_loop_in_flight: TurnLoopInFlightRegistry =
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));

    // 键盘与鼠标事件轮询线程。
    // 契约 F-F：`NO_COLOR` 的进程级环境变量**只在单线程启动期改一次**（run_tui / demo 入口开头）。
    // 多线程环境里 `env::remove_var` 与 libc 读环境变量竞争是 UB（Rust 2024 起直接标 unsafe），
    // 故这里不再触碰进程环境。
    let (_settlement_signal_guard, _subagent_observer_guard) =
        attach_tui_team_listeners(&mut state, &control_plane, &tx);
    let tx_events = tx.clone();
    std::thread::spawn(move || {
        loop {
            // 契约 F-E：`unwrap_or(false)` 会把 poll 错误伪装成「无事件」⇒ 50ms 热旋且零提示。
            let poll_result = event::poll(Duration::from_millis(50));
            let poll_error = poll_result.as_ref().err().map(|error| std::string::ToString::to_string(&error));
            if classify_input_poll(poll_result) == InputPumpAction::Stop {
                let _ = tx_events.send(UiEvent::InputPumpFailed {
                    error: poll_error.unwrap_or_else(|| "input poll failed".to_string()),
                });
                break;
            }
            let read_result = event::read();
            let outbound = match read_result {
                Ok(Event::Key(key)) => {
                    if key.kind == crossterm::event::KeyEventKind::Press {
                        Some(UiEvent::InputKey(key))
                    } else {
                        None
                    }
                }
                Ok(Event::Resize(_, _)) => Some(UiEvent::Resized),
                // 契约 F-C：粘贴文本原样交给主循环（插入缓冲，绝不提交）。
                Ok(Event::Paste(text)) => Some(UiEvent::InputPaste(text)),
                Ok(Event::Mouse(mouse)) => {
                    use crossterm::event::MouseEventKind;
                    if should_forward_mouse_event(mouse.kind) {
                        match mouse.kind {
                            MouseEventKind::ScrollUp => Some(UiEvent::ScrollWheel(true)),
                            MouseEventKind::ScrollDown => Some(UiEvent::ScrollWheel(false)),
                            _ => Some(UiEvent::InputMouse(mouse)),
                        }
                    } else {
                        None
                    }
                }
                // FocusGained/FocusLost 等事件：无 UI 语义，忽略。
                Ok(_) => None,
                Err(error) => {
                    // 读失败与 poll 失败同类：输入源不可用 ⇒ 提示后退出，不再热旋。
                    let _ = tx_events.send(UiEvent::InputPumpFailed {
                        error: error.to_string(),
                    });
                    break;
                }
            };
            // 契约 F-E：通道对端已关闭（事件循环退出）⇒ 立即结束线程，不做无意义热旋。
            if let Some(event) = outbound {
                if tx_events.send(event).is_err() {
                    break;
                }
            }
        }
    });

    // 辅助函数：根据当前会话消息正文提取行纯文本切片
    let extract_current_rendered_lines = |st: &TuiState| -> Vec<String> {
        let mut lines = Vec::new();
        for msg in &st.messages {
            for line in msg.content.lines() {
                lines.push(line.to_string());
            }
        }
        lines
    };

    let mut last_tick_instant = std::time::Instant::now();
    let mut last_poll_instant = std::time::Instant::now();
    let mut last_git_branch_refresh = std::time::Instant::now();
    let mut cap_poll_ms: Option<u64> = None;
    // C24 单飞闩（时间窗）：队首派发后置 `now + QUEUE_DISPATCH_LATCH_MS`，窗口内不再派发。
    // 不再「收到任何 InputKey 就清闩」—— 那会在「派发后、合成 Enter 被消费前」开单飞缺口
    // （用户按 Esc/Ctrl+U 会同时清掉闩与输入框 ⇒ 闸门立刻再派发第二条 ⇒ 并发 turn）。
    // 清除点只有三个：提交成功（is_streaming 置真）、合成提交放弃回灌、显式撤销（Esc/Ctrl+U）。
    let queue_dispatch_deadline: Option<std::time::Instant> = None;
    // C26 权威载荷：派发时刻的正文快照。窗口内的撤销/回队**一律**用它（而不是此刻的
    // `input_buffer`）—— 用户可能在窗口内改过输入框，读字节会把已派发正文静默丢掉。
    let queue_dispatch_payload: Option<(String, QueuedUserMessage)> = None;
    // ADR 0113：非流式「双击 Esc 打开撤回」的上膛状态（会话作用域 + 700ms 窗口）。
    let rewind_esc_arm = rewind::RewindEscArm::default();
    // 信号处理器已在 run_tui 进入 raw mode 之前安装（启动期 SIGHUP 也要能还原终端）。
    // SIGINT/SIGTERM/SIGHUP 只置 SHUTDOWN_REQUESTED 交给主循环。
    // 挂起有两条路径，二者都必须先还原终端再停进程：
    //   1) 外部 `kill -TSTP` / 未进 raw 的窗口 → SIGTSTP 处理器内就地还原（async-signal-safe）；
    //   2) 用户按 Ctrl+Z → raw mode 清掉了 ISIG，**不产生信号**，由按键分支调 suspend_tui。
    // SIGCONT 只置 REFRESH_REQUESTED，由本循环按 terminal_reentry_plan 重建终端。

    // wave-60 §C8：流式中双击 Esc 的判定状态机（窗口 `stop_sequence_ms`=500，与桌面端同判据）。
    // generation 承载「同一 turn_id 的一次出现」：turn_id 变化 ⇒ 身份变化 ⇒ 上膛失效。
    let stop_sequence = StopSequenceState::new(STOP_SEQUENCE_MS);
    let stop_sequence_generation: u64 = 0;
    let stop_sequence_turn_id: Option<String> = None;

    // 事件驱动重绘：无输入、无流式时不做无意义的 60fps 全屏重绘（省 CPU / 省电）。
    let mut last_draw_instant = std::time::Instant::now()
        .checked_sub(STREAMING_FRAME_INTERVAL)
        .unwrap_or_else(std::time::Instant::now);
    let mut ctx = EventLoopCtx {
        terminal,
        state,
        control_plane,
        rx,
        tx,
        current_turn_ids,
        inflight_turns,
        goal_round_cancel,
        goal_round_loop_lease,
        turn_loop_in_flight,
        dirty: true,
        redraw_urgency: RedrawUrgency::Immediate,
        queue_dispatch_deadline,
        queue_dispatch_payload,
        rewind_esc_arm,
        ctrl_c_exit_arm: CtrlCExitArm::default(),
        stop_sequence,
        stop_sequence_generation,
        stop_sequence_turn_id,
    };
    let loop_started_at = std::time::Instant::now();
    'main_loop: loop {
        // T2c：SIGINT/SIGTERM 置位后优雅退出主循环，走统一的终端恢复路径。
        if SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
            break;
        }

        // 契约 C4（R1）：空闲边界评估延迟续轮队列 —— 置于循环顶保证 `continue 'main_loop`
        // 分支同样每轮评估（与排队消息派发闸门同属空闲派发面），忙时只评估不出队。
        drain_deferred_resume_turns(&mut ctx);

        // SIGCONT 唤醒 / Ctrl+Z 后 `fg`：按计划重建 raw mode、备用屏与输入侧协议。
        // 挂起时 SIGTSTP 处理器已把终端交还 shell（含退出备用屏），只 enable_raw_mode
        // 会让后续帧直接画到主屏滚屏区，故必须走完整计划再置 ctx.dirty。
        if take_refresh_request() {
            if let Err(error) =
                apply_terminal_reentry(ctx.terminal, &terminal_reentry_plan(ctx.state.mouse_capture))
            {
                eprintln!("[pony-tui] 终端重入重建失败（继续尝试重绘）：{error}");
            }
            ctx.state.invalidate_render_cache();
            ctx.mark_immediate();
        }
        // 流式态 160ms 驱动动效；运行期静默段 / 问答等待期用 450ms 低频呼吸（不闪、不抢注意力）。
        // 门与状态行渲染门同源（`should_drive_running_clock`）：goal 自动续轮等入口
        // `is_streaming` 未必置位，只认它会让状态行「画出来但秒数/动画定格」。
        let awaiting_answer = matches!(
            ctx.state.mode,
            InteractionMode::AskUserQuestion
                | InteractionMode::AddingProvider
                | InteractionMode::EditingModelWindow
        );
        let tick_ms = running_clock_tick_ms(&ctx.state);
        if should_drive_running_clock(&ctx.state, awaiting_answer)
            && last_tick_instant.elapsed() >= Duration::from_millis(tick_ms)
        {
            ctx.state.spinner_tick = ctx.state.spinner_tick.wrapping_add(1);
            last_tick_instant = std::time::Instant::now();
            ctx.mark_coalesced();
        }

        // 空闲或间隔约 500ms 时，轮询一次待决的宿主请求
        if last_poll_instant.elapsed() >= Duration::from_millis(500) {
            if sync_pending_control_request(&mut ctx.state, &ctx.control_plane) {
                ctx.mark_immediate();
            }
            last_poll_instant = std::time::Instant::now();
        }

        // header 分支标签周期重读（ADR 2027-01-02，间隔 ≤2000ms）：git checkout/switch 后
        // 无需重启即可跟上；值未变时不置 dirty，不引入额外重绘。
        if last_git_branch_refresh.elapsed() >= Duration::from_millis(GIT_BRANCH_REFRESH_MS) {
            if ctx.state.refresh_git_branch() {
                ctx.mark_immediate();
            }
            last_git_branch_refresh = std::time::Instant::now();
        }

        // 存在平滑阻尼过渡（Composer 柔和收拢或平滑滚动追赶）时持续刷新下一帧
        if ctx.state.has_pending_animation() {
            ctx.mark_coalesced();
        }

        // 信号处理器只置位、不就地还原终端：退出前必须在**画帧之前**再查一次，
        // 否则退出信号可能在上面的耗时分支（轮询/动画）期间到达，这一帧就会画到
        // 即将被 Drop 还原的备用屏上（用户看到闪一下再消失）。
        if SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
            break;
        }
        // 状态行有被 min-dwell 压制的候选 ⇒ 到点必须重绘：否则只能等下一次 spinner tick，
        // 切换最多迟 160ms（工具态可见时长的下界会被刷新精度吃掉）。
        if next_tui_dwell_wake_ms(&ctx)
            .is_some_and(|wake| now_ms() >= wake)
        {
            ctx.mark_immediate();
        }
        sync_ctrl_c_exit_arm(&mut ctx);
        let in_flight_now =
            crate::tui::runtime_bridge::is_turn_loop_in_flight(&ctx.turn_loop_in_flight, &ctx.state.session_id);
        if ctx.state.turn_in_flight != in_flight_now {
            ctx.state.turn_in_flight = in_flight_now;
            if !in_flight_now && !ctx.state.is_streaming {
                ctx.state.clear_switch_blocked_notice();
            }
            ctx.mark_immediate();
        }
        // 常驻任务摘要 + 后台作业快照 + 抽屉 live 数据源（plan/todo）以及未落盘子会话详情同步：
        // 必须在 terminal.draw 之前执行，确保列表/滚动更新后当帧立刻重绘并刷新 last_drawer_hit_map，
        // 既不吞点击，也不留 120ms 错位点击窗口。
        let glance_tick_due = ctx.state.last_glance_sync.is_none_or(|last| last.elapsed().as_millis() >= u128::from(status_bar::GLANCE_REFRESH_MS));
        if status_bar::sync_task_glance(&mut ctx.state, &ctx.control_plane) {
            ctx.mark_coalesced();
        }
        if glance_tick_due && !in_flight_now && crate::tui::runtime_bridge::sync_active_sub_session_detail(&mut ctx.state, &ctx.control_plane, &ctx.turn_loop_in_flight) {
            ctx.mark_coalesced();
        }
        if tick_bots_avatar_in_loop(&mut ctx, loop_started_at) { ctx.mark_coalesced(); }
        let mut deferred_draw_wait: Option<Duration> = None;
        match decide_draw(ctx.effective_urgency(), last_draw_instant.elapsed(), STREAMING_FRAME_INTERVAL) {
            DrawDecision::DrawNow => {
                crate::tui::terminal::draw_synchronized(ctx.terminal, |f| ui(f, &mut ctx.state))?;
                last_draw_instant = std::time::Instant::now();
                ctx.clear_dirty();
            }
            DrawDecision::Defer(remaining) => {
                deferred_draw_wait = Some(remaining);
            }
            DrawDecision::Skip => {}
        }

        // 检查鼠标选区防抖与复制
        if let Some(until) = ctx.state.mouse_selection.debounce_until {
            if std::time::Instant::now() >= until {
                ctx.state.mouse_selection.debounce_until = None;
                if let Some(normalized) = ctx.state.mouse_selection.normalized_range() {
                    if ctx.state.mouse_selection.copied_range != Some(normalized) {
                        // 契约（修订11 步骤3）：全量纯文本只在复制/选区路径按需重建；
                        // Bots 模式下已由左栏消息流直接回写 `rendered_lines_text`/`rendered_lines_meta`，
                        // 既不得被消息流缓存覆盖，也不得在空流/目标面板态回退到原始 `state.messages`。
                        let lines = if ctx.state.bots.last_frame_rendered_bots {
                            ctx.state.rendered_lines_text.clone()
                        } else {
                            ctx.state.ensure_full_text();
                            if ctx.state.rendered_lines_text.is_empty() {
                                extract_current_rendered_lines(&ctx.state)
                            } else {
                                ctx.state.rendered_lines_text.clone()
                            }
                        };
                        let selected_text = extract_selection_across_with_meta(
                            &lines,
                            &ctx.state.rendered_lines_meta,
                            &ctx.state.last_input_lines,
                            &ctx.state.last_input_meta,
                            normalized.0,
                            normalized.1,
                        );
                        if !selected_text.is_empty() && selected_text.len() <= 1_000_000 {
                            let osc_seq = encode_osc52_copy(&selected_text);
                            let _ = std::io::Write::write_all(ctx.terminal.backend_mut(), osc_seq.as_bytes());
                            let _ = std::io::Write::flush(ctx.terminal.backend_mut());
                            ctx.state.mouse_selection.copied_range = Some(normalized);
                            ctx.state.set_status_notice("已复制到剪贴板");
                            ctx.mark_immediate();
                        }
                    }
                }
            }
        }

        // 状态行驻留到点唤醒：与 goal 相位共用 `cap_poll_ms`（取最小，互不吞掉）。
        if let Some(wake) = next_tui_dwell_wake_ms(&ctx) {
            let remaining = wake.saturating_sub(now_ms()).saturating_add(1);
            cap_poll_ms = Some(cap_poll_ms.map_or(remaining, |cap| cap.min(remaining)));
        }
        if let Some(wake) = ctx
            .ctrl_c_exit_arm
            .expires_at_ms(CTRL_C_EXIT_CONFIRM_WINDOW_MS)
        {
            let remaining = wake.saturating_sub(now_ms()).saturating_add(1);
            cap_poll_ms = Some(cap_poll_ms.map_or(remaining, |cap| cap.min(remaining)));
        }
        // 后台子智能体/队友结算通知消费：
        // - 运行中不抢占（交由 Core turn_stream 在步边界软注入并上抛时间线系统条目）；
        // - 空闲时直接写入面向用户的时间线系统条目并自动唤醒主会话（不再污染 Alt+S 人类排队队列）。
        if consume_subagent_settlements(&mut ctx) {
            ctx.mark_immediate();
        }

        let mut poll_ms = if ctx.state.is_streaming || ctx.state.has_pending_animation() { 16 } else { 120 };
        if let Some(cap) = cap_poll_ms {
            poll_ms = poll_ms.min(cap.max(30));
            cap_poll_ms = None;
        }
        let mut poll_timeout = Duration::from_millis(poll_ms);
        if let Some(wait) = deferred_draw_wait {
            poll_timeout = poll_timeout.min(wait.max(Duration::from_millis(1)));
        }
        let mut pending_event = match ctx.rx.recv_timeout(poll_timeout) {
            Ok(event) => Some(event),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break 'main_loop,
        };
        let mut drained_count = 0usize;
        while let Some(event) = pending_event.take() {
            drained_count += 1;
            let stop_drain_after = matches!(event, UiEvent::InputKey(_));
            match classify_ui_event_urgency(&event, &ctx.state.session_id) {
                RedrawUrgency::Immediate => ctx.mark_immediate(),
                RedrawUrgency::Coalesced => ctx.mark_coalesced(),
                RedrawUrgency::None => {}
            }
            match event {
                UiEvent::SettlementReady { session_id } => handle_settlement_ready_event(&mut ctx, &session_id),
                UiEvent::Resized => {
                    // 契约（修订11 步骤2）：尺寸变化必须失效布局缓存。
                    ctx.state.invalidate_render_cache();
                    // 尺寸变化后先清空物理终端，避免旧尺寸余晖与新画面叠加成「乱排」。
                    let _ = ctx.terminal.clear();
                    ctx.mark_immediate();
                }
                UiEvent::ScrollWheel(is_up) => {
                    route_scroll_wheel(&mut ctx.state, if is_up { -3 } else { 3 });
                }
                UiEvent::InputMouse(mouse) => {
                    use crossterm::event::{MouseButton, MouseEventKind};
                    if crate::tui::queue::is_modal_mode(&ctx.state.mode) {
                        // 模态覆盖层（Ask / JobDetail / GoalDetail 等）禁止穿透点击抽屉或正文。
                        if ctx.state.scrollbar_drag.take().is_some() {
                            ctx.mark_immediate();
                        }
                        if ctx.state.mouse_selection.active || ctx.state.mouse_selection.anchor.is_some() {
                            ctx.state.mouse_selection.clear();
                            ctx.mark_immediate();
                        }
                    } else {
                        let x = mouse.column;
                        let y = mouse.row;
                        match mouse.kind {
                            MouseEventKind::Down(MouseButton::Left) => {
                                // 任务抽屉命中优先：支持左键切页签、点击选中行、再次点击已选中行进入会话/查看详情。
                                if handle_drawer_mouse_down(&mut ctx, x, y)
                                    || scrollbar_mouse_event(&mut ctx.state, mouse.kind, x, y)
                                {
                                    ctx.mark_immediate();
                                } else if let Some(coord) = selection_point_at(&ctx.state, x, y) {
                                    ctx.state.mouse_selection.active = true;
                                    ctx.state.mouse_selection.anchor = Some(coord);
                                    ctx.state.mouse_selection.head = Some(coord);
                                    ctx.state.mouse_selection.copied_range = None;
                                    ctx.state.mouse_selection.debounce_until = None;
                                    ctx.mark_immediate();
                                } else if ctx.state.mouse_selection.active
                                    || ctx.state.mouse_selection.anchor.is_some()
                                {
                                    ctx.state.mouse_selection.clear();
                                    ctx.mark_immediate();
                                }
                            }
                            MouseEventKind::Drag(MouseButton::Left) => {
                                if scrollbar_mouse_event(&mut ctx.state, mouse.kind, x, y) {
                                    ctx.mark_immediate();
                                } else if ctx.state.mouse_selection.active {
                                    // 拖出正文矩形时吸附到边缘行列：继续拖仍能连续扩选，而不是断在半路。
                                    if let Some(coord) = selection_drag_point(&ctx.state, x, y) {
                                        ctx.state.mouse_selection.head = Some(coord);
                                        if ctx.state.mouse_selection.anchor != ctx.state.mouse_selection.head {
                                            ctx.state.mouse_selection.debounce_until = Some(
                                                std::time::Instant::now() + Duration::from_millis(200),
                                            );
                                        }
                                        ctx.mark_immediate();
                                    }
                                }
                            }
                            MouseEventKind::Up(MouseButton::Left) => {
                                if scrollbar_mouse_event(&mut ctx.state, mouse.kind, x, y) {
                                    ctx.mark_immediate();
                                } else if ctx.state.mouse_selection.active {
                                    ctx.state.mouse_selection.active = false;
                                    if ctx.state.mouse_selection.anchor == ctx.state.mouse_selection.head {
                                        ctx.state.mouse_selection.clear();
                                    } else {
                                        ctx.state.mouse_selection.debounce_until =
                                            Some(std::time::Instant::now() + Duration::from_millis(200));
                                    }
                                    ctx.mark_immediate();
                                }
                            }
                            _ => {}
                        }
                    }
                }
                UiEvent::InputKey(key) => {
                    // 二次 Ctrl+C 退出保护：确认窗口内按任何非 Ctrl+C 键立即撤防并消掉提示。
                    if !is_ctrl_c_key(&key) {
                        disarm_ctrl_c_exit(&mut ctx);
                    }
                    // C24：**不再**在这里清单飞闩 —— 闩按时间窗自然过期，
                    // 由「提交成功 / 放弃回灌 / 显式撤销」三个语义点显式清除。
                    // wave-36b：F2 顶层处理（任意模式可用）：裸键切换鼠标捕获，
                    // 默认关（终端原生拖选/复制可用）；与退出恢复路径统一 DisableMouseCapture 不冲突。
                    if key.code == KeyCode::F(2) {
                        ctx.state.mouse_capture = !ctx.state.mouse_capture;
                        if ctx.state.mouse_capture {
                            let _ = execute!(ctx.terminal.backend_mut(), EnableMouseCapture);
                            ctx.state.status_text = "鼠标捕获已开启".to_string();
                        } else {
                            let _ = execute!(ctx.terminal.backend_mut(), DisableMouseCapture);
                            ctx.state.status_text = "鼠标捕获已关闭 · 可选择文本".to_string();
                        }
                        ctx.mark_immediate();
                        continue 'main_loop;
                    }

                    if handle_bots_top_level_key_in_loop(&mut ctx, &key) {
                        continue 'main_loop;
                    }

                    // F3 快捷键：顶层免冲突快速切换思考强度档位
                    if key.code == KeyCode::F(3) {
                        ctx.state.cycle_reasoning_effort();
                        ctx.state.messages.push(ChatMessage {
                            role: MessageRole::System,
                            content: format!("已设置思考强度为: {}", ctx.state.reasoning_effort_display()),
                            timestamp_ms: now_epoch_ms(),
                        });
                        ctx.mark_immediate();
                        continue 'main_loop;
                    }

                    // 全局快捷键（任意模态可用）：Ctrl+O 切换「隐藏 Agent 过程」。
                    // 必须放在**所有模态分支之前**（设置面板 / 各选择器 / 审批 / 问答等），
                    // 否则面板态「吸收所有按键」会把它吞掉 —— 这正是「面板/选择器打开时也生效」
                    // 的实现点。与 /settings 读写同一 `hide_process` 字段并同点落盘（契约 C12）。
                    if is_hide_process_shortcut(key.code, key.modifiers) {
                        let hidden = ctx.state.toggle_hide_process();
                        persist_tui_preferences(&ctx.state);
                        ctx.state.set_status_notice(if hidden {
                            "已隐藏 Agent 过程（仅显示状态消息）".to_string()
                        } else {
                            "已显示 Agent 过程（思考与工具调用）".to_string()
                        });
                        ctx.mark_immediate();
                        continue 'main_loop;
                    }

                    // 全局快捷键（模型面板除外，面板内 Ctrl+P 用于加入/移出智选）：
                    // Shift+Tab（主）/ Ctrl+P（兼容）轮转切换协作模式。
                    // 任务抽屉打开时 BackTab 归抽屉切页签（抽屉是非模态覆盖层，mode 仍是 Normal），
                    // 故把抽屉状态一并交给判定，否则会抢在下方抽屉分支之前把 BackTab 吞成模式轮转。
                    if should_handle_global_permission_shortcut(
                        &ctx.state.mode,
                        key.code,
                        key.modifiers,
                        ctx.state.task_center.is_some(),
                    ) {
                        ctx.state.rotate_permission_mode();
                        sync_and_announce_collaboration_mode(&mut ctx);
                        ctx.mark_immediate();
                        continue 'main_loop;
                    }

                    // 契约 C6（Lead 裁决）：Ctrl+X = 无参归档当前会话，**只在 Normal 模式生效**
                    // （`SelectingSession` 面板内走 `d`/`u`/`a`；审批/问答等模态不生效）——
                    // 与 `/archive` 无参路径共用同一个 `apply_archive_plan`，不复制逻辑。
                    // 非 Normal 模态吞键：既不触发归档，也不让 `x` 漏进 Composer。
                    if is_archive_shortcut(key.code, key.modifiers) {
                        if ctx.state.mode == InteractionMode::Normal {
                            apply_archive_plan(
                                &mut ctx.state,
                                &ctx.control_plane,
                                &ctx.goal_round_cancel,
                                &ctx.turn_loop_in_flight,
                                None,
                            );
                            ctx.mark_immediate();
                        }
                        continue 'main_loop;
                    }

                    // Ctrl+H / Ctrl+G 覆盖层开关（转换规则唯一真源：`tui/shortcuts.rs`）。
                    if let Some(target) = shortcuts::overlay_target(key.code, key.modifiers) {
                        if let Some(next) = shortcuts::toggled_mode(&ctx.state.mode, target) {
                            ctx.state.mode = next;
                            ctx.mark_immediate();
                        }
                        continue 'main_loop;
                    }

                    // Ctrl+Z 挂起：raw mode 清掉了 ISIG，Ctrl+Z 不会产生 SIGTSTP，
                    // 只能由按键路径主动交还终端再 raise(SIGSTOP)（见 suspend_tui）。
                    if is_suspend_shortcut(key.code, key.modifiers) {
                        let _ = std::io::Write::flush(ctx.terminal.backend_mut());
                        suspend_tui();
                        // `fg` 之后从这里继续：SIGCONT 处理器已置位重建请求；这里再置一次
                        // 兜住「SIGCONT 处理器被外部替换 / 信号被吞」的情形（重建幂等）。
                        request_terminal_refresh();
                        ctx.mark_immediate();
                        continue 'main_loop;
                    }

                    if is_ctrl_c_key(&key) {
                        match handle_ctrl_c_key(&mut ctx) {
                            KeyFlow::ContinueLoop => continue 'main_loop,
                            KeyFlow::ExitLoop => break 'main_loop,
                            KeyFlow::Fallthrough => {}
                        }
                    }

                    // 1. 会话选择弹窗模式下的按键处理
                    match keys_modal::handle_modal_key(&mut ctx, key) {
                        KeyFlow::ContinueLoop => continue 'main_loop,
                        KeyFlow::ExitLoop => break 'main_loop,
                        KeyFlow::Fallthrough => {}
                    }
                    if handle_alt_ask_recall(&mut ctx, key) { continue 'main_loop; }
                    if key.code == KeyCode::Char('s') && key.modifiers.contains(KeyModifiers::ALT) {
                        let turn_in_flight = ctx.turn_loop_in_flight
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .contains(&ctx.state.session_id);
                        match queue_immediate_action(
                            ctx.state.queued_count(),
                            ctx.state.is_streaming,
                            turn_in_flight,
                        ) {
                            QueueImmediateAction::Empty => {
                                ctx.state.status_notice = Some((
                                    "排队为空：无需立即发送".to_string(),
                                    std::time::Instant::now(),
                                ));
                            }
                            QueueImmediateAction::StopThenDispatch => {
                                // 与 Esc 同一停止通道（先置取消令牌，再取 turn id，绝不持锁调 stop_turn）。
                                ctx.goal_round_cancel.cancel_for(&ctx.state.session_id);
                                let stopping_turn =
                                    crate::tui::runtime_bridge::take_current_turn_id(
                                        &ctx.current_turn_ids,
                                        &ctx.state.session_id,
                                    );
                                if let Some(turn_id) = stopping_turn {
                                    ctx.control_plane.stop_turn(StopTurnCommand {
                                        turn_id: turn_id.clone(),
                                        stop_reason: Some(StopReason::User),
                                    });
                                    ctx.state.apply_stop_requested(&turn_id);
                                }
                                // 流式期 `status_notice` 会被抑制，故结论走 status_text。
                                ctx.state.status_text =
                                    "已请求停止：收口后立即发送排队首条".to_string();
                            }
                            QueueImmediateAction::DispatchNow => {
                                if !ctx.state.input_buffer.trim().is_empty() {
                                    // 绝不覆盖用户正在打的草稿（与 C15 派发前哨同口径）。
                                    ctx.state.status_notice = Some((
                                        "输入框有草稿：先发送或清空，再立即发送排队消息"
                                            .to_string(),
                                        std::time::Instant::now(),
                                    ));
                                } else if let Some(next_message) = drain_next_queued(&mut ctx.state) {
                                    let dispatch_sid = ctx.state.session_id.clone();
                                    ctx.queue_dispatch_payload =
                                        Some((dispatch_sid.clone(), next_message.clone()));
                                    // C14：写回经净化缓冲区（尾部空格），与自动派发逐字一致。
                                    ctx.state.set_input(&composer_buffer_for_dispatch(&next_message));
                                    ctx.state.selected_command_index = 0;
                                    // C24：同样置时间窗闩，避免与常规闸门重复派发。
                                    ctx.queue_dispatch_deadline = Some(
                                        std::time::Instant::now()
                                            + std::time::Duration::from_millis(
                                                QUEUE_DISPATCH_LATCH_MS,
                                            ),
                                    );
                                    ctx.state.queue_notice = None;
                                    // C21：不注入 Enter，由带标记事件在空闲态回灌。
                                    let _ = ctx.tx.send(UiEvent::QueuedAutoSubmit {
                                        session_id: dispatch_sid,
                                    });
                                }
                            }
                        }
                        ctx.mark_immediate();
                        continue 'main_loop;
                    }

                    // 1b. 任务抽屉是**非模态**覆盖层：Tab/Shift+Tab 切页签、↑↓/PgUp/PgDn 滚动、Esc 关闭优先归抽屉，
                    //     其余按键照常落进 Composer（用户可在抽屉开着时继续输入）。
                    //     裸 `←/→` 不归抽屉，留给 Composer 移动输入光标，避免与打字冲突；
                    //     `↑↓` 只认**裸方向键**：带 Ctrl 的 `Ctrl+←/→`（切子会话）与 `Ctrl+↑`（返回主会话）
                    //     是子会话导航快捷键（W3b），不得被抽屉吞掉。
                    //
                    //     决策 1A（空输入优先）：当**输入框为空**且当前页签有可选行（Agents / Jobs）时，
                    //     `↑↓` 移动行焦点、`Enter`（Agents）进入会话、`x`/`Delete`（Jobs）终止作业；
                    //     输入框有字符或页签不可选时，`↑↓` 仍滚动抽屉、`Enter`/`x` 正常打字。
                    if ctx.state.task_center.is_some() {
                        let has_selectable = task_center::selectable_count(&ctx.state) > 0;
                        let input_empty = ctx.state.input_buffer.is_empty();
                        let list_focus = has_selectable && input_empty;
                        let arrow_focus = if list_focus {
                            TaskCenterArrowFocus::List
                        } else {
                            TaskCenterArrowFocus::Scroll
                        };
                        if let Some(action) = task_center_key_action(&key, arrow_focus) {
                            match action {
                                TaskCenterKeyAction::Close => ctx.state.close_task_center(),
                                TaskCenterKeyAction::NextTab => {
                                    if let Some(center) = ctx.state.task_center.as_mut() {
                                        center.next_tab();
                                    }
                                }
                                TaskCenterKeyAction::PrevTab => {
                                    if let Some(center) = ctx.state.task_center.as_mut() {
                                        center.prev_tab();
                                    }
                                }
                                TaskCenterKeyAction::SelectPrev => {
                                    task_center::move_selection(&mut ctx.state, -1);
                                    reveal_task_center_selection(&mut ctx.state);
                                }
                                TaskCenterKeyAction::SelectNext => {
                                    task_center::move_selection(&mut ctx.state, 1);
                                    reveal_task_center_selection(&mut ctx.state);
                                }
                                TaskCenterKeyAction::ScrollLineUp => {
                                    task_center::scroll_by(&mut ctx.state, -1);
                                }
                                TaskCenterKeyAction::ScrollLineDown => {
                                    task_center::scroll_by(&mut ctx.state, 1);
                                }
                                TaskCenterKeyAction::ScrollPageUp => {
                                    task_center::scroll_by(&mut ctx.state, -10);
                                }
                                TaskCenterKeyAction::ScrollPageDown => {
                                    task_center::scroll_by(&mut ctx.state, 10);
                                }
                            }
                            if action != TaskCenterKeyAction::Close {
                                ctx.state.last_drawer_hit_map = None;
                            }
                            ctx.mark_immediate();
                            continue 'main_loop;
                        }
                        match key.code {
                            // 决策 1A：Jobs 页签下 `Ctrl+K` 不受输入框内容限制（明确的终止手势）。
                            KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                if task_center_tab_is_jobs(&ctx.state) {
                                    kill_selected_job(&mut ctx.state);
                                    ctx.mark_immediate();
                                    continue 'main_loop;
                                }
                            }
                            KeyCode::Enter if list_focus && task_center_tab_is_agents(&ctx.state) => {
                                enter_selected_agent_session(
                                    &mut ctx.state,
                                    &ctx.control_plane,
                                    &ctx.goal_round_cancel,
                                    &ctx.turn_loop_in_flight,
                                );
                                ctx.mark_immediate();
                                continue 'main_loop;
                            }
                            KeyCode::Enter if list_focus && task_center_tab_is_jobs(&ctx.state) => {
                                crate::tui::jobs_panel::open_selected_job_detail(&mut ctx.state);
                                ctx.mark_immediate();
                                continue 'main_loop;
                            }
                            KeyCode::Char('x') | KeyCode::Delete if list_focus => {
                                if task_center_tab_is_jobs(&ctx.state) {
                                    kill_selected_job(&mut ctx.state);
                                    ctx.mark_immediate();
                                    continue 'main_loop;
                                }
                            }
                            _ => {}
                        }
                    }

                    if handle_bots_key_in_loop(&mut ctx, &key) { continue 'main_loop; }
                    if key.code == KeyCode::Esc {
                        let popup_was_active = ctx.state.mention_popup.is_active();
                        if handle_esc_mention_popup(&mut ctx.state) {
                            ctx.mark_immediate();
                            continue 'main_loop;
                        }
                        if popup_was_active {
                            ctx.mark_immediate();
                        }
                        if ctx.state.is_streaming {
                            let current_turn = crate::tui::runtime_bridge::get_current_turn_id(
                                &ctx.current_turn_ids,
                                &ctx.state.session_id,
                            );
                            if ctx.state.sub_session.is_some() && current_turn.is_none() {
                                crate::tui::runtime_bridge::sub_session_notice(
                                    &mut ctx.state,
                                    "后台子会话暂不支持在此中断，请按 Ctrl+↑ 返回主会话或等待完成",
                                );
                                ctx.mark_immediate();
                                continue 'main_loop;
                            }
                            // 已受理的停止请求在等终态 ⇒ 不重复派发（幂等），也不伪造终态。
                            // wave-63 §T3：此时按键**不得静默吞** —— `note_stopping_key` 置
                            // 「等待安全收口」提示（流式行可见）并返回 false。
                            if ctx.state.note_stopping_key() {
                                // wave-60 §C8/C9：**双击** Esc（窗口 `stop_sequence_ms`=500，同身份）才发
                                // **恰好一次**停止请求；第 1 次仅「上膛」。发出请求后只进「正在停止…」，
                                // 终态一律由 `turn:cancelled` 事件驱动 —— 此处**不得**本地伪造终态。
                                let identity = next_stop_identity(
                                    &mut ctx.stop_sequence_generation,
                                    &mut ctx.stop_sequence_turn_id,
                                    ctx.state.session_id.as_str(),
                                    current_turn.as_deref(),
                                );
                                if ctx.stop_sequence.press(identity, now_epoch_ms()) {
                                    // 契约 F-G③：先置取消令牌 —— goal 续轮循环在**下一轮开始前**看到它即中止；
                                    // 已经在跑的那一轮仍由 stop_turn 打断。
                                    ctx.goal_round_cancel.cancel_for(&ctx.state.session_id);
                                    // NFR `lock_scope_bounded`：先取再放 —— 绝不在持锁期间调用
                                    // `stop_turn`（其会同步回调 sink.emit，存在锁重入/死锁风险）。
                                    let stopping_turn =
                                        crate::tui::runtime_bridge::take_current_turn_id(
                                            &ctx.current_turn_ids,
                                            &ctx.state.session_id,
                                        );
                                    if let Some(turn_id) = stopping_turn {
                                        ctx.control_plane.stop_turn(StopTurnCommand {
                                            turn_id: turn_id.clone(),
                                            stop_reason: Some(StopReason::User),
                                        });
                                        ctx.state.apply_stop_requested(&turn_id);
                                    }
                                }
                            }
                        } else {
                            if ctx.state.splash_recent_selected.take().is_some() { ctx.mark_immediate(); continue 'main_loop; }
                            // C24：闩窗口内 Esc = 显式撤销本次派发 ⇒ 已写回的正文**回队队首**
                            // 再清空输入框，否则「remove(0) 已发生 + 输入框被清」会静默丢正文。
                            // C26⑥：回队**权威 payload**（窗口内输入框可能已被改，读字节会丢正文）。
                            if queue_dispatch_latch_active(ctx.queue_dispatch_deadline) {
                                if let Some((origin_sid, pending)) = ctx.queue_dispatch_payload.take() {
                                    requeue_for_session(&mut ctx.state, &origin_sid, pending);
                                } else {
                                    let pending = ctx.state.input_buffer.trim().to_string();
                                    requeue_front(&mut ctx.state, pending);
                                }
                                ctx.queue_dispatch_deadline = None;
                            }
                            // ADR 0113：非流式「双击 Esc」= 打开撤回菜单（Claude Code 心智）。
                            // 第一次 Esc 仍保持既有语义（撤销本次派发 / 清空草稿）并上膛；
                            // 同会话 700ms 内的第二次才开面板（不跨会话、不跨长时间）。
                            if should_open_rewind_on_esc(&mut ctx) {
                                ctx.state.clear_input();
                                rewind::open(&mut ctx.state, &ctx.control_plane);
                                ctx.mark_immediate();
                                continue 'main_loop;
                            }
                            // 静态时不退出，只清空输入框
                            ctx.state.clear_input();
                        }
                        continue 'main_loop;
                    }

                    // W3b：子会话内 Ctrl+↑ 返回主会话 / Ctrl+←/→ 切换子智能体。
                    // 必须排在文本插入、斜杠菜单与光标移动之前，避免「既移动光标又切会话」；
                    // 不在子会话时**不消费**这些键（主会话里 Ctrl+←/→ 仍是原光标行为）。
                    if ctx.state.sub_session.is_some() {
                        if let Some(shortcut) = sub_session_shortcut(&key) {
                            match shortcut {
                                SubSessionShortcut::ReturnToMain => {
                                    return_to_main_session(
                                    &mut ctx.state,
                                    &ctx.control_plane,
                                    &ctx.goal_round_cancel,
                                    &ctx.turn_loop_in_flight,
                                );
                                }
                                SubSessionShortcut::Switch(step) => {
                                    switch_sub_session(
                                        &mut ctx.state,
                                        &ctx.control_plane,
                                        step,
                                        &ctx.goal_round_cancel,
                                        &ctx.turn_loop_in_flight,
                                    );
                                }
                            }
                            ctx.mark_immediate();
                            continue 'main_loop;
                        }
                    }

                    // ── C1–C4 裁决面：流式期按键不再被吞 ─────────────────────────────
                    // 优先级不变：面板/模态分支、双击 Esc 停止、Ctrl+C 三态、F2/F3 都在**本裁决之前**
                    // 已经生效（上面的分支各自 `continue`），故面板内按键不会被吞。
                    // 旧实现是 `if ctx.state.is_streaming && should_skip_while_streaming(&key) { continue 'main_loop; }`
                    // ⇒ 流式中除 Ctrl+U/J/W/A/E 外全部按键被静默丢弃。
                    if ctx.state.is_streaming {
                        let composer_text = ctx.state.input_buffer.trim().to_string();
                        let mut disposition =
                            streaming_key_disposition(&key, !composer_text.is_empty());
                        // C3/C4：命令串走命令分发，绝不排成聊天消息（C6 同口径）。
                        //  - 会话变更类（/clear /compact /resume）⇒ Reject：清空 + 「本轮结束后可用」
                        //  - 面板/只读类（/agents /tasks /plan /models /thinking /provider /help /update）
                        //    ⇒ Forward：落到原 Enter 分发分支照常执行
                        //  - /quit /exit 等其余已登记命令 ⇒ Forward：走原退出/分发分支
                        if disposition == StreamingKeyDisposition::QueueSubmit {
                            // C20 前置优先级（BLOCKING）：入队判定**之前**先让两条自救路径优先，
                            // 否则「行尾 `\` + Enter」会被排成聊天消息、`/he`+Enter 会把命令前缀排进队列。
                            let pre_action = resolve_streaming_enter_pre(&ctx.state);
                            match pre_action {
                                StreamingEnterPre::Newline | StreamingEnterPre::Complete => {
                                    // 交给下面的原换行分支 / 原补全分支。
                                    disposition = StreamingKeyDisposition::Forward;
                                }
                                StreamingEnterPre::Submit => {
                                    if is_session_mutating_command(&composer_text) {
                                        disposition = StreamingKeyDisposition::Reject;
                                    } else if is_panel_command(&composer_text)
                                        || is_local_control_command(&composer_text)
                                        // B1：`/archive <id>` 带参形态**不是聊天消息** ——
                                        // 交回命令分发，由 `apply_archive_plan` 的阻塞分支给出
                                        // 「本轮结束后可用 /archive」回执（不入队、不发送）。
                                        || archive_command_arg(&composer_text).is_some()
                                        || mode_command_arg(&composer_text).is_some()
                                        || parse_command_input(&composer_text).is_some()
                                        || input_is_alias(&composer_text, "/back")
                                        || input_is_alias(&composer_text, "/exit")
                                        || input_is_alias(&composer_text, "/effort")
                                    {
                                        disposition = StreamingKeyDisposition::Forward;
                                    }
                                }
                            }
                        }
                        match disposition {
                            // 编辑/光标/面板快捷键等：继续走既有按键处理链。
                            StreamingKeyDisposition::Forward => {}
                            StreamingKeyDisposition::QueueSubmit => {
                                // 契约 F-D：拼错的斜杠命令在流式期同样**不入队、不发送**。
                                // 若先入队再被拦，正文会被摘出输入框却永远发不出去（静默丢正文），
                                // 故必须在入队前拦，并保留原文供用户就地改正。
                                let (trimmed_stream_input, shifted_stream_mentions) =
                                    slash_dispatch::trim_input_and_shift_mentions(
                                        &ctx.state.input_buffer,
                                        &ctx.state.mention_spans,
                                    );
                                if !trimmed_stream_input.starts_with('/')
                                    && slash_dispatch::dispatch_teammate_mention_route_for_state(
                                        &mut ctx.state,
                                        &trimmed_stream_input,
                                        &shifted_stream_mentions,
                                    )
                                {
                                    ctx.queue_dispatch_deadline = None;
                                    ctx.queue_dispatch_payload = None;
                                    ctx.mark_immediate();
                                    continue 'main_loop;
                                }
                                if let Some(unknown) = unknown_slash_command(&composer_text) {
                                    let receipt = unknown_command_notice(unknown);
                                    apply_queue_feedback(
                                        &mut ctx.state,
                                        QueueFeedbackChannel::SystemMessage,
                                        receipt,
                                    );
                                    tui_queue_log(
                                        "warn",
                                        "composer_command_rejected",
                                        &ctx.state,
                                        &[(
                                            "reason",
                                            serde_json::json!("unknown_slash_command"),
                                        )],
                                    );
                                    ctx.mark_immediate();
                                    continue 'main_loop;
                                }
                                if crate::tui::runtime_bridge::active_sub_session_is_background_running(&ctx.state) {
                                    crate::tui::runtime_bridge::sub_session_notice(
                                        &mut ctx.state,
                                        "该子智能体正在后台运行中，暂不可发送新消息",
                                    );
                                    ctx.mark_immediate();
                                    continue 'main_loop;
                                }
                                // 轮内插队发送（mid-turn steer）：按当前会话查 turn_id，绝不跨会话 steer 主会话。
                                let active_turn = crate::tui::runtime_bridge::get_current_turn_id(
                                    &ctx.current_turn_ids,
                                    &ctx.state.session_id,
                                );
                                if ctx.state.sub_session.is_some() && active_turn.is_none() {
                                    crate::tui::runtime_bridge::sub_session_notice(
                                        &mut ctx.state,
                                        "该子智能体正在后台运行中，暂不可发送新消息",
                                    );
                                    ctx.mark_immediate();
                                    continue 'main_loop;
                                }
                                let (steer_prompt, steer_bubble) = build_streaming_steer_payload(
                                    &trimmed_stream_input,
                                    &shifted_stream_mentions,
                                    &ctx.state.workspace,
                                );
                                let steer_accepted = active_turn.as_deref().is_some_and(|turn_id| {
                                    ctx.control_plane
                                        .steer_turn(SteerTurnCommand {
                                            turn_id: turn_id.to_string(),
                                            message: steer_prompt,
                                        })
                                        .accepted
                                });
                                if steer_accepted {
                                    let steer_bubble_chars = steer_bubble.chars().count();
                                    ctx.state.clear_input();
                                    ctx.state.selected_command_index = 0;
                                    ctx.state.messages.push(ChatMessage {
                                        role: MessageRole::User,
                                        content: steer_bubble,
                                        timestamp_ms: now_epoch_ms(),
                                    });
                                    ctx.state.reasoning_turn_closed = true;
                                    ctx.state.auto_scroll = true;
                                    tui_queue_log(
                                        "info",
                                        "composer_steer_submit",
                                        &ctx.state,
                                        &[(
                                            "chars",
                                            serde_json::json!(steer_bubble_chars),
                                        )],
                                    );
                                } else if ctx.state.stopping_turn_id.is_some() {
                                    ctx.state.set_status_notice("正在停止本轮，请稍候再发送".to_string());
                                } else {
                                    // 极短竞态窗口（turn 刚收口尚未切回非流式）：保留输入，提示重试或交给下一帧。
                                    ctx.state.set_status_notice("本轮正在收口，请稍候再发送".to_string());
                                }
                                ctx.mark_immediate();
                                continue 'main_loop;
                            }
                            StreamingKeyDisposition::Reject => {
                                // C2/C4：无正文可提交、或会撕裂在飞轮次的会话变更命令 ⇒
                                // 清空输入 + 提示「本轮结束后可用」。空输入不产生噪声提示。
                                if !composer_text.is_empty() {
                                    let session_mutating =
                                        is_session_mutating_command(&composer_text);
                                    // C22：C4 拒绝 ⇒ SystemMessage 通道（文案来自 `queue_feedback`）。
                                    let (channel, base) = if session_mutating {
                                        queue_feedback(QueueFeedbackKind::SessionMutating)
                                    } else {
                                        queue_feedback(QueueFeedbackKind::QueueFull)
                                    };
                                    let receipt = if session_mutating {
                                        format!("「{composer_text}」{base}")
                                    } else {
                                        base
                                    };
                                    ctx.state.clear_input();
                                    ctx.state.selected_command_index = 0;
                                    apply_queue_feedback(&mut ctx.state, channel, receipt);
                                    // C16：结构化日志（按键裁决 = 拒绝）。
                                    tui_queue_log(
                                        "warn",
                                        "composer_key_rejected",
                                        &ctx.state,
                                        &[
                                            // C25：按键的简化分类（绝不记录用户输入的正文字符）。
                                            ("key_class", serde_json::json!(key_class_label(&key))),
                                            (
                                                "reason",
                                                serde_json::json!(if session_mutating {
                                                    "session_mutating_command"
                                                } else {
                                                    "unqueueable_text"
                                                }),
                                            ),
                                        ],
                                    );
                                }
                                ctx.mark_immediate();
                                continue 'main_loop;
                            }
                        }
                    }

                    if let Some(action) = composer_control_action(&key) {
                        // C24：闩窗口内 Ctrl+U（清空输入）同样是「显式撤销派发」——
                        // 必须先把已写回的正文回队队首，再清空；否则正文被静默丢弃。
                        // C26⑥：回队**权威 payload**（窗口内输入框可能已被改，读字节会丢正文）。
                        if action == ComposerControlAction::ClearInput
                            && queue_dispatch_latch_active(ctx.queue_dispatch_deadline)
                        {
                            if let Some((origin_sid, pending)) = ctx.queue_dispatch_payload.take() {
                                requeue_for_session(&mut ctx.state, &origin_sid, pending);
                            } else {
                                let pending = ctx.state.input_buffer.trim().to_string();
                                requeue_front(&mut ctx.state, pending);
                            }
                            ctx.queue_dispatch_deadline = None;
                        }
                        ctx.state.apply_composer_control(action); crate::tui::bots::interaction::sync_mention_picker(&mut ctx.state);
                        continue 'main_loop;
                    }

                    // 面板类快捷键（Ctrl+T 任务看板 / Ctrl+R 模型面板）在流式期同样可用（C3）。
                    if key.modifiers.contains(KeyModifiers::CONTROL) {
                        match key.code {
                            // 波次 44：Ctrl+T 呼出任务抽屉。
                            // 不占用裸 `t`，避免无法输入以 t 开头的消息。
                            KeyCode::Char('t') => {
                                // 抽屉是五类任务信息的统一入口；打开瞬间同步 plan/todo/goal
                                // （旧实现只同步团队看板 ⇒ 抽屉里 Plan/Tasks/Goal 页签永远空）。
                                projection::sync_drawer_sources(&mut ctx.state, &ctx.control_plane);
                                ctx.state.toggle_task_center();
                                continue 'main_loop;
                            }
                            // wave-35b：Ctrl+R 打开模型面板并远程刷新（与 /models 同路径）。
                            // 不占用裸 `r`，避免无法输入以 r 开头的消息。
                            // 别名：Ctrl+M 与 Ctrl+R 同语义。终端层把 Ctrl+M（0x0D）与 Enter
                            // 区分成 `Char('m')`+CONTROL 上报，只在支持 kitty 键盘协议
                            // （DISAMBIGUATE_ESCAPE_CODES）的终端生效；其余终端会把 Ctrl+M
                            // 降级为 Enter（＝提交输入，与按 Enter 等价）——这是接受的回退，
                            // 不会凭空吞键。不占用裸 `m`，避免无法输入以 m 开头的消息。
                            KeyCode::Char('r' | 'm') => {
                                let registry = ProviderRegistryStore::new();
                                let view = registry.load_view();
                                let active_id = resolve_active_provider_id(&ctx.state);
                                let prov = active_id
                                    .as_ref()
                                    .and_then(|id| view.providers.iter().find(|p| &p.id == id));
                                if let Some(p) = prov {
                                    // 窗口徽标与声明来源随行携带（见 `model_items_for_provider`）。
                                    let items = model_items_for_provider(&registry, &p.id);
                                    ctx.state.open_model_selector(items);
                                    ctx.state.status_text = "正在拉取模型列表…".to_string();
                                    spawn_model_discovery(&ctx.state, &ctx.tx, &p.id);
                                }
                                continue 'main_loop;
                            }
                            _ => {}
                        }
                    }

                    // wave-40 R4：Enter 语义统一由 composer_enter_action 裁定（Shift/Alt → 换行）。
                    if composer_enter_action(&key) == ComposerEnterAction::Newline {
                        ctx.state.insert_newline(); crate::tui::bots::interaction::sync_mention_picker(&mut ctx.state);
                        continue 'main_loop;
                    }

                    match key.code {
                        KeyCode::Tab => {
                            if ctx.state.accept_active_mention() { continue 'main_loop; }
                            let match_cmds = ctx.state.matching_commands();
                            if !match_cmds.is_empty() {
                                let idx = ctx.state.selected_command_index.min(match_cmds.len() - 1);
                                let completed = match_cmds[idx].0.to_string();
                                ctx.state.set_input(&completed);
                            }
                        }
                        KeyCode::Enter => {
                            match slash_dispatch::handle_normal_enter(&mut ctx) {
                                KeyFlow::ContinueLoop => continue 'main_loop,
                                KeyFlow::ExitLoop => break 'main_loop,
                                KeyFlow::Fallthrough => {}
                            }
                        }
                        KeyCode::Char(c) => {
                            if c == '\n' {
                                ctx.state.insert_newline();
                            } else if c != '\r' {
                                ctx.state.insert_char(c);
                            }
                        }
                        KeyCode::Backspace => {
                            ctx.state.backspace();
                        }
                        KeyCode::Delete => {
                            ctx.state.delete_forward();
                        }
                        KeyCode::Left => {
                            ctx.state.move_cursor_left();
                        }
                        KeyCode::Right => {
                            ctx.state.move_cursor_right();
                        }
                        KeyCode::Home => {
                            ctx.state.cursor_line_home();
                        }
                        KeyCode::End => {
                            if ctx.state.auto_scroll {
                                ctx.state.cursor_line_end();
                            } else {
                                // 手动上翻时 End 回到最新消息；输入编辑仍可用 Ctrl+E。
                                ctx.state.scroll_to_bottom();
                            }
                        }
                        KeyCode::Up | KeyCode::Down => handle_normal_vertical_key(&mut ctx.state, &key),
                        KeyCode::PageUp => {
                            ctx.state.scroll_up(10);
                        }
                        KeyCode::PageDown => {
                            ctx.state.scroll_down(10, ctx.state.max_scroll_offset);
                        }
                        _ => {}
                    }
                    crate::tui::bots::interaction::sync_mention_picker(&mut ctx.state);
                }
                // C21：合成自动提交（派发闸门的唯一构造点）。
                // 与裸 `InputKey(Enter)` 的区别：这里**重新校验**界面此刻是否仍空闲 ——
                // 派发与消费之间若弹出模态/待作答请求，回灌的 Enter 会被面板吃掉
                //（极端情况甚至误触发「同意审批」）。被挡下时：释放单飞闩、正文留在输入框，
                // 用户可见并可自行按 Enter，不会丢消息、也不会与新 run 交叠。
                UiEvent::QueuedAutoSubmit { session_id } => {
                    match handle_queued_auto_submit(&mut ctx, &session_id) {
                        KeyFlow::ExitLoop => break 'main_loop,
                        KeyFlow::ContinueLoop | KeyFlow::Fallthrough => continue 'main_loop,
                    }
                }
                // 契约 F-C：粘贴只插入输入缓冲，**绝不提交**（提交仍由用户按 Enter 决定）。
                // C9（`tui-streaming-input`）：流式期粘贴与键盘编辑同口径 —— 照样插入缓冲，
                // 不再早退（旧实现 `if ctx.state.is_streaming { continue 'main_loop; }` 让流式中粘贴被静默丢弃）。
                // 路由：Ask 面板的自由输入聚焦时，粘贴必须写进那个字段（与键入同一条路），
                // 否则文本会落进被面板遮住的 Composer，用户看不到、还可能在下次提交时被当消息发出去。
                UiEvent::InputPaste(text) => {
                    disarm_ctrl_c_exit(&mut ctx);
                    ctx.state.insert_paste_routed(&text); crate::tui::bots::interaction::sync_mention_picker(&mut ctx.state);
                    ctx.mark_immediate();
                }
                // 2026-11-14：上游重试进度（唯一真值来源，见 `agent::retry::notify_provider_retry`）。
                // 只落到状态行的一个进度位，不往消息流里追加行 —— 重试是「当前状态」而非
                // 「历史事实」，堆 9 行会让消息流被噪音占满。
                other => {
                    match host_events::handle_host_ui_event(&mut ctx, other) {
                        KeyFlow::ContinueLoop => continue 'main_loop,
                        KeyFlow::ExitLoop => break 'main_loop,
                        KeyFlow::Fallthrough => {}
                    }
                }
            }
            if !stop_drain_after && drained_count < MAX_EVENT_DRAIN_PER_TICK {
                pending_event = ctx.rx.try_recv().ok();
            }
        }

        // ── C5/C10/C15/C17：排队消息自动派发闸门（单点、单飞、事件回灌）─────────────
        // 位置契约：**处理完一个事件之后、下一轮计算 `poll_ms` 之前**只在这里判定一次。
        // 派发不内联复用提交逻辑，而是把正文写回输入框 + 向同一 `ctx.tx` 回灌一条合成 Enter，
        // 让提交继续走唯一那条路径（API key 校验 → begin_turn_usage → add_user_message → spawn）。
        // C15：取件**只能**经 `take_next_queued_for_dispatch`（闸门 + 「输入框为空」前哨 + FIFO
        // 取件收成一个生产符号，A7 直接断言它，而不是测试内自建的复刻品）。
        {
            // C17：`ui_idle` 包含「无待作答/待审批」——挂起期（TurnSuspended 已把
            // `is_streaming` 置 false 但 run 未收口）派发会让新 turn 与挂起 run 交叠。
            let ui_idle = is_ui_idle_for_dispatch(&ctx.state);
            // C10（契约修订 2026-11-06）：判据是「有没有**在飞轮次线程**」，不是「有没有 armed goal」
            // —— goal armed 但续轮没在跑时，只看 goal 存在会让排队消息永不自动派发（用户感知卡住）。
            // PA-172 §8 B3：注册表已按 `session_id` 分区 ⇒ 这里读的是「**当前会话**是否在飞」，
            // 另一会话的在飞线程不再让本会话的排队消息卡住（反之亦然）。
            let turn_in_flight = ctx.turn_loop_in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&ctx.state.session_id);
            let is_streaming = ctx.state.is_streaming;
            // C24：闩活性 = 时间窗未过期（`now < deadline`），不再依赖「收到 InputKey 就清」。
            let dispatch_pending = queue_dispatch_latch_active(ctx.queue_dispatch_deadline);
            // C27：**孤儿载荷收割** —— 闩已过期但 payload 仍非空，说明上一条派发的 QAS 还在飞
            // （或已被 composer 变更吃掉）。此刻若继续取件会在下面覆盖单槽 payload ⇒ 上一条既未
            // 提交也未回队（静默丢正文）。故先回队该 payload、清输入框、清 payload，本轮不再派发。
            if handle_orphan_dispatch_payload(&mut ctx) {
                continue;
            }
            // C25：派发前后队列深度（纯函数 `queue_dispatch_fields` 承载字段名）。
            let queue_depth_before = ctx.state.queued_count();
            if let Some(next_message) = take_next_queued_for_dispatch(
                &mut ctx.state,
                is_streaming,
                ui_idle,
                turn_in_flight,
                dispatch_pending,
            ) {
                let dispatch_sid = ctx.state.session_id.clone();
                // C26②：先留**权威载荷快照**（撤销/回队/分歧比对一律用它，不读输入框字节）。
                ctx.queue_dispatch_payload =
                    Some((dispatch_sid.clone(), next_message.clone()));
                // C14：写回经纯函数净化（正文 + 一个尾部空格）：既不覆盖正文，也不让
                // `ends_with('\\')` 或 `/hel` 前缀劫持这次提交。
                ctx.state.set_input(&composer_buffer_for_dispatch(&next_message));
                ctx.state.selected_command_index = 0;
                // C24：置时间窗闩（窗口内闸门一律不派发）。
                ctx.queue_dispatch_deadline = Some(
                    std::time::Instant::now() + std::time::Duration::from_millis(QUEUE_DISPATCH_LATCH_MS),
                );
                // 派发后队列已消费该条：清掉「已排队…」短时反馈残影，指示行回落到真实计数。
                ctx.state.queue_notice = None;
                // C16/C25：结构化日志（派发）。事件名与字段先绑定再一次性写入 ——
                // 深度字段由纯函数 `queue_dispatch_fields` 承载（避免调用点手写字段名漂移）。
                let dispatch_event = "composer_queue_dispatch";
                let mut dispatch_fields =
                    queue_dispatch_fields(queue_depth_before, ctx.state.queued_count());
                dispatch_fields.push(("chars", serde_json::json!(next_message.chars().count())));
                tui_queue_log("info", dispatch_event, &ctx.state, &dispatch_fields);
                // C21：不直接注入 `InputKey(Enter)`，而是发**带标记的** `QueuedAutoSubmit`；
                // 由事件循环在校验「此刻仍是空闲态」后才回灌真正的 Enter（见该变体分支）。
                let _ = ctx.tx.send(UiEvent::QueuedAutoSubmit {
                    session_id: dispatch_sid,
                });
                ctx.mark_immediate();
            }
        }
    }

    // wave-tui-session-resilience C7/C8：退出先取消所有会话的在飞 turn、有界等待收敛，
    // 再交还终端。NFR external_call_timeout_ms ≤ 3000，绝不留下持有 tty 的活线程。
    let inflight_turn_ids =
        crate::tui::runtime_bridge::take_all_current_turn_ids(&ctx.current_turn_ids);
    let cleanup_plan = exit_cleanup_plan(!inflight_turn_ids.is_empty(), 3000);
    for step in cleanup_plan {
        match step {
            "cancel" => {
                for turn_id in &inflight_turn_ids {
                    ctx.control_plane.stop_turn(StopTurnCommand {
                        turn_id: turn_id.clone(),
                        stop_reason: Some(StopReason::User),
                    });
                }
            }
            "wait" => {
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(3000);
                let handles: Vec<std::thread::JoinHandle<()>> = ctx.inflight_turns
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .drain(..)
                    .collect();
                for handle in handles {
                    if handle.is_finished() {
                        let _ = handle.join();
                        continue;
                    }
                    // 有界等待：预留一个轮询片给取消生效，剩余预算始终 ≤3000ms。
                    let slice = deadline
                        .saturating_duration_since(std::time::Instant::now())
                        .min(std::time::Duration::from_millis(50));
                    if !slice.is_zero() {
                        std::thread::sleep(slice);
                    }
                    if handle.is_finished() {
                        let _ = handle.join();
                    }
                    // 未结束的 JoinHandle 在此 drop（detach）；进程随后经 restore→hint→exit
                    // 真正退出，不留下持有 tty 的活线程。
                    if std::time::Instant::now() >= deadline {
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    // 终端恢复已统一由 run_tui 的 T2c 保证器执行（catch_unwind 外层）。
    // 返回最终 session id：退出提示 `pony resume <id>` 必须指向**这一轮真实会话**。
    Ok(ctx.state.session_id)
}

/// 判定此刻是否允许宿主（TUI）在空闲态消费后台子智能体结算通知。
///
/// 门禁不变量：
/// - 子会话视图禁止消费父会话通知（B012）；
/// - 运行中 / 在飞轮次线程期间不抢占（交由 Core `turn_stream` 在步边界软注入）；
/// - 人类排队消息（`queued_user_messages`）与待回收的 `queue_dispatch_payload` 优先于后台唤醒。
#[derive(Clone, Copy)]
enum IdleSettlementBlocker {
    Clear,
    Blocked,
}


fn next_tui_dwell_wake_ms(ctx: &EventLoopCtx<'_>) -> Option<u64> {
    let stream_wake = ctx.state.status_dwell.next_wake_ms();
    let size = ctx.terminal.size().unwrap_or_default();
    let bots_wake = if crate::tui::bots::interaction::is_bots_active(
        &ctx.state,
        size.width,
        size.height,
    ) {
        ctx.state.bots.next_detail_dwell_wake_ms()
    } else {
        None
    };
    match (stream_wake, bots_wake) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn tick_bots_avatar_in_loop(ctx: &mut EventLoopCtx<'_>, loop_started_at: std::time::Instant) -> bool {
    let size = ctx.terminal.size().unwrap_or_default();
    let elapsed_ms = u64::try_from(loop_started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    crate::tui::bots::interaction::tick_bots_avatar_animation(
        &mut ctx.state,
        elapsed_ms,
        size.width,
        size.height,
    )
}

fn should_open_rewind_on_esc(ctx: &mut EventLoopCtx<'_>) -> bool {
    let size = ctx.terminal.size().unwrap_or_default();
    if crate::tui::bots::interaction::is_bots_active(&ctx.state, size.width, size.height) {
        return false;
    }
    ctx.rewind_esc_arm.press(
        &ctx.state.session_id,
        now_epoch_ms(),
        rewind::REWIND_ESC_WINDOW_MS,
    )
}

/// Bots 模式（Bots Mode）顶层快捷键分发：
/// - Ctrl+L 切换消息流/Bots；
/// - Ctrl+O 切换主理栏「目标与任务（含团队任务）」面板；
/// - Ctrl+↑↓←→ 选卡/滚动详情（避免与输入框裸方向键冲突）；
/// - 屏蔽消息流专属快捷键（F3 / Ctrl+P / Ctrl+X / Ctrl+G / Ctrl+H / Ctrl+T / Ctrl+R / Ctrl+M / Alt+S）。
fn handle_bots_top_level_key_in_loop(
    ctx: &mut EventLoopCtx<'_>,
    key: &crossterm::event::KeyEvent,
) -> bool {
    if is_bots_layout_shortcut(key.code, key.modifiers) {
        handle_bots_layout_toggle(ctx);
        return true;
    }
    let size = ctx.terminal.size().unwrap_or_default();
    if crate::tui::bots::interaction::handle_bots_top_level_shortcut(
        &mut ctx.state,
        &ctx.control_plane,
        key,
        size.width,
        size.height,
    ) {
        ctx.mark_immediate();
        true
    } else {
        false
    }
}

fn handle_bots_key_in_loop(ctx: &mut EventLoopCtx<'_>, key: &crossterm::event::KeyEvent) -> bool {
    let size = ctx.terminal.size().unwrap_or_default();
    if crate::tui::bots::interaction::handle_bots_normal_key(
        &mut ctx.state,
        &ctx.control_plane,
        key,
        size.width,
        size.height,
    ) {
        ctx.mark_immediate();
        true
    } else {
        false
    }
}

fn handle_bots_layout_toggle(ctx: &mut EventLoopCtx<'_>) {
    if ctx.state.mode != InteractionMode::Normal {
        return;
    }
    let next_mode = ctx.state.bots.toggle_mode();
    ctx.state.mouse_selection.clear();
    if next_mode == crate::tui::bots::ViewMode::Bots {
        // Bots 模式与消息流任务抽屉互斥，进入 Bots 时先关闭任务抽屉并同步目标/任务/花名册。
        ctx.state.task_center = None;
        projection::sync_drawer_sources(&mut ctx.state, &ctx.control_plane);
        ctx.state.refresh_agent_roster();
    }
    let cols = ctx.terminal.size().map(|r| r.width).unwrap_or(0);
    ctx.state.set_status_notice(match next_mode {
        crate::tui::bots::ViewMode::Bots
            if cols > 0 && cols < crate::tui::bots::BOTS_MIN_WIDTH =>
        {
            format!(
                "终端宽度不足 {} 列（当前 {} 列），已记忆 Bots 模式，拉宽后自动生效",
                crate::tui::bots::BOTS_MIN_WIDTH,
                cols
            )
        }
        crate::tui::bots::ViewMode::Bots => {
            "已切换至 Bots 模式（Ctrl+L 切回消息流）".to_string()
        }
        crate::tui::bots::ViewMode::Stream => "已切换至消息流模式".to_string(),
    });
    ctx.mark_immediate();
}

fn can_consume_idle_subagent_settlements(
    state: &TuiState,
    loop_blocker: IdleSettlementBlocker,
) -> bool {
    matches!(loop_blocker, IdleSettlementBlocker::Clear)
        && state.sub_session.is_none()
        && !state.is_streaming
        && is_ui_idle_for_dispatch(state)
        && state.queued_user_messages.is_empty()
}

fn attach_tui_team_listeners(
    state: &mut TuiState,
    control_plane: &Arc<pony_agent_core::agent::control_plane::HostControlPlane>,
    tx: &Sender<UiEvent>,
) -> (
    SettlementSignalGuard,
    crate::tui::runtime_bridge::SubagentEventObserverGuard,
) {
    let reg = Arc::clone(control_plane.team_registry());
    state.attach_team_registry(Arc::clone(&reg));
    (
        register_tui_settlement_signal(tx.clone(), Arc::clone(&reg)),
        crate::tui::runtime_bridge::register_tui_subagent_event_observer_in(tx.clone(), reg),
    )
}

struct SettlementSignalGuard {
    listener_id: u64,
    team_registry: Arc<pony_agent_core::agent::orchestration_registry::TeamRegistry>,
}

impl Drop for SettlementSignalGuard {
    fn drop(&mut self) {
        pony_agent_core::agent::orchestration_registry::with_team_registry(
            Arc::clone(&self.team_registry),
            || {
                pony_agent_core::agent::orchestration::unregister_settlement_signal_listener(
                    self.listener_id,
                );
            },
        );
    }
}

fn register_tui_settlement_signal(
    tx: Sender<UiEvent>,
    team_registry: Arc<pony_agent_core::agent::orchestration_registry::TeamRegistry>,
) -> SettlementSignalGuard {
    let listener_id = pony_agent_core::agent::orchestration_registry::with_team_registry(
        Arc::clone(&team_registry),
        || {
            pony_agent_core::agent::orchestration::register_settlement_signal_listener(Arc::new(
                move |session_id| {
                    tx.send(UiEvent::SettlementReady {
                        session_id: session_id.to_string(),
                    })
                    .is_ok()
                },
            ))
        },
    );
    SettlementSignalGuard {
        listener_id,
        team_registry,
    }
}

fn handle_settlement_ready_event(ctx: &mut EventLoopCtx<'_>, session_id: &str) {
    if session_id == ctx.state.session_id && consume_subagent_settlements(ctx) {
        ctx.mark_immediate();
    }
}

/// 消费后台子智能体/队友结算通知（仅在主会话空闲时消费；运行中交由 Core 步边界软注入）。
fn consume_subagent_settlements(ctx: &mut EventLoopCtx<'_>) -> bool {
    let turn_in_flight = ctx
        .turn_loop_in_flight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&ctx.state.session_id);
    let dispatch_pending = queue_dispatch_latch_active(ctx.queue_dispatch_deadline);
    let loop_blocker = if turn_in_flight || dispatch_pending || ctx.queue_dispatch_payload.is_some() {
        IdleSettlementBlocker::Blocked
    } else {
        IdleSettlementBlocker::Clear
    };
    if !can_consume_idle_subagent_settlements(&ctx.state, loop_blocker) {
        return false;
    }
    let notices = ctx.control_plane.with_team_registry(|| {
        pony_agent_core::agent::orchestration::drain_subagent_settlements_for_session(
            &ctx.state.session_id,
        )
    });
    if notices.is_empty() {
        return false;
    }
    let display_label =
        pony_agent_core::agent::orchestration::format_settlement_timeline_label(&notices);
    ctx.state.push_subagent_settled_notice(display_label.clone());
    if pony_agent_core::agent::orchestration::settlement_notices_need_lead_wakeup(&notices)
        && ctx.state.settlement_wakeup == crate::tui::SettlementAutoWakePolicy::Allowed
    {
        let prompt =
            pony_agent_core::agent::orchestration::format_subagent_settlement_message(&notices);
        host_events::dispatch_subagent_settlement_wakeup(ctx, prompt, display_label);
    }
    true
}

pub(crate) fn handle_normal_vertical_key(state: &mut TuiState, key: &crossterm::event::KeyEvent) {
    let match_cmds = state.matching_commands();
    let bare_arrow = !key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
        && !key.modifiers.contains(KeyModifiers::SHIFT);
    let is_up = key.code == KeyCode::Up;
    if bare_arrow && state.mention_popup.is_active() && !state.mention_popup.candidates.is_empty() {
        if is_up { state.mention_popup.move_up(); } else { state.mention_popup.move_down(); }
        return;
    }
    if !match_cmds.is_empty() {
        if is_up {
            if state.selected_command_index > 0 {
                state.selected_command_index -= 1;
            }
        } else if state.selected_command_index + 1 < match_cmds.len() {
            state.selected_command_index += 1;
        }
        return;
    }
    if bare_arrow
        && state.messages.is_empty()
        && state.input_buffer.is_empty()
        && crate::tui::splash::move_splash_recent_selection(state, if is_up { -1 } else { 1 })
    {
        return;
    }
    if is_up && composer_history_recall(key, state.input_buffer.is_empty()) {
        if !state.recall_last_user_message() {
            state.scroll_up(2);
        }
    } else if let Some(direction) =
        composer_vertical_navigation(key).filter(|_| !state.input_buffer.is_empty())
    {
        state.move_cursor_vertical(direction);
    } else if is_up {
        state.scroll_up(2);
    } else {
        state.scroll_down(2, state.max_scroll_offset);
    }
}

fn handle_drawer_mouse_down(ctx: &mut EventLoopCtx<'_>, x: u16, y: u16) -> bool {
    let drawer_hit = match (
        ctx.state.task_center.as_ref(),
        ctx.state.last_drawer_hit_map.as_ref(),
    ) {
        (Some(center), Some(hit_map)) if hit_map.tab == center.tab => {
            task_center::hit_test(hit_map, x, y)
        }
        _ => None,
    };
    let Some(hit) = drawer_hit else {
        return false;
    };
    ctx.state.mouse_selection.clear();
    match hit {
        task_center::TaskCenterClickHit::Tab(tab) => {
            if let Some(center) = ctx.state.task_center.as_mut() {
                if center.tab != tab {
                    center.tab = tab;
                    center.scroll = 0;
                    center.selected_index = 0;
                    ctx.state.last_drawer_hit_map = None;
                }
            }
        }
        task_center::TaskCenterClickHit::Row(pick_idx) => {
            let count = task_center::selectable_count(&ctx.state);
            if pick_idx < count {
                let already_selected = ctx
                    .state
                    .task_center
                    .as_ref()
                    .is_some_and(|c| c.selected_index == pick_idx);
                if let Some(center) = ctx.state.task_center.as_mut() {
                    center.selected_index = pick_idx;
                }
                reveal_task_center_selection(&mut ctx.state);
                ctx.state.last_drawer_hit_map = None;
                if task_center_tab_is_agents(&ctx.state) {
                    // Agents 页签单击即切入目标会话（或返回主会话），消除“首行单击、其余行需点两下”的不一致。
                    enter_selected_agent_session(
                        &mut ctx.state,
                        &ctx.control_plane,
                        &ctx.goal_round_cancel,
                        &ctx.turn_loop_in_flight,
                    );
                } else if already_selected && task_center_tab_is_jobs(&ctx.state) {
                    crate::tui::jobs_panel::open_selected_job_detail(&mut ctx.state);
                }
            }
        }
        task_center::TaskCenterClickHit::InsideDrawer => {}
    }
    true
}

/// 鼠标滚轮路由：`JobDetail` 模态下滚动任务详情，其余模式滚动主消息区。
pub(crate) fn route_scroll_wheel(state: &mut TuiState, delta: isize) {
    if state.mode == InteractionMode::JobDetail {
        crate::tui::jobs_panel::scroll_job_detail(state, delta);
    } else {
        let step = u32::try_from(delta.unsigned_abs()).unwrap_or(u32::MAX);
        if delta < 0 {
            state.scroll_up(step);
        } else {
            state.scroll_down(step, state.max_scroll_offset);
        }
    }
}

/// 抽屉方向键的修饰键守卫：仅放行裸方向键（不带 Ctrl / Alt / Shift），
/// 确保 `Ctrl+↑`（返回主会话）等子会话导航快捷键不被抽屉的 `↑/↓` 滚动吞掉。
pub(crate) fn task_center_is_bare_arrow(key: &crossterm::event::KeyEvent) -> bool {
    !key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
        && !key.modifiers.contains(KeyModifiers::SHIFT)
}

/// 抽屉按键裁决（**唯一真源**）：事件循环与回归测试共用同一函数，
/// 保证「测试锁的路由」就是「生产跑的路由」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskCenterKeyAction {
    Close,
    NextTab,
    PrevTab,
    SelectPrev,
    SelectNext,
    ScrollLineUp,
    ScrollLineDown,
    ScrollPageUp,
    ScrollPageDown,
}

/// 抽屉 `↑/↓` 的落点：页签有可选行且输入框为空时归行焦点（`List`），否则滚动抽屉（`Scroll`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskCenterArrowFocus {
    List,
    Scroll,
}

/// 抽屉内按键 → 动作；`None` 表示不归抽屉、继续落进 Composer。
///
/// - 切页签只认 `Tab`（正向）与 `BackTab` / `Shift+Tab`（反向）；
///   裸 `←/→` **不**归抽屉（留给 Composer 移动输入光标，避免与打字冲突）。
/// - `↑/↓` 只认**裸方向键**（`Ctrl+↑` 返回主会话、`Ctrl+←/→` 切子会话不得被吞）：
///   `focus == List` 时移动行焦点，否则滚动一行。
pub(crate) fn task_center_key_action(
    key: &crossterm::event::KeyEvent,
    focus: TaskCenterArrowFocus,
) -> Option<TaskCenterKeyAction> {
    let bare_arrow = task_center_is_bare_arrow(key);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let list_focus = focus == TaskCenterArrowFocus::List;
    match key.code {
        KeyCode::Esc => Some(TaskCenterKeyAction::Close),
        // Kitty 协议下 `Shift+Tab` 可能上报为 `Tab + SHIFT` 而非 `BackTab`，两种都认。
        KeyCode::BackTab => Some(TaskCenterKeyAction::PrevTab),
        KeyCode::Tab if shift => Some(TaskCenterKeyAction::PrevTab),
        KeyCode::Tab => Some(TaskCenterKeyAction::NextTab),
        KeyCode::Up if bare_arrow && list_focus => Some(TaskCenterKeyAction::SelectPrev),
        KeyCode::Down if bare_arrow && list_focus => Some(TaskCenterKeyAction::SelectNext),
        KeyCode::Up if bare_arrow => Some(TaskCenterKeyAction::ScrollLineUp),
        KeyCode::Down if bare_arrow => Some(TaskCenterKeyAction::ScrollLineDown),
        KeyCode::PageUp => Some(TaskCenterKeyAction::ScrollPageUp),
        KeyCode::PageDown => Some(TaskCenterKeyAction::ScrollPageDown),
        _ => None,
    }
}

fn running_clock_tick_ms(state: &TuiState) -> u64 {
    if state.is_streaming || crate::tui::task_center::has_running_agents_in_drawer(state) {
        160
    } else {
        450
    }
}

pub(crate) fn resolve_streaming_enter_pre(state: &TuiState) -> StreamingEnterPre {
    if state.mention_popup.is_active() && state.mention_popup.selected_candidate().is_some() {
        return StreamingEnterPre::Complete;
    }
    let completion_visible = !state.matching_commands().is_empty();
    match streaming_enter_pre_action(&state.input_buffer, completion_visible) {
        StreamingEnterPre::Newline if !state.ends_with_uncollapsed_backslash() => {
            StreamingEnterPre::Submit
        }
        other => other,
    }
}

fn handle_alt_ask_recall(ctx: &mut EventLoopCtx<'_>, key: crossterm::event::KeyEvent) -> bool {
    if !key.modifiers.contains(KeyModifiers::ALT)
        || key.modifiers.contains(KeyModifiers::CONTROL)
        || !matches!(key.code, KeyCode::Char('a' | 'A'))
    {
        return false;
    }
    crate::tui::recall_pending_ask_overlay(&mut ctx.state, &ctx.control_plane);
    ctx.dirty = true;
    true
}

/// Esc 按键对 `@` 浮层的消费判定：
/// - 流式生成期间绝不吞掉 Esc（保障 500ms 双击 Esc 停止契约不被打断），仅顺带关闭浮层；
/// - 非流式期间若浮层活跃，则消费本次 Esc 仅关闭浮层。
pub(crate) fn handle_esc_mention_popup(state: &mut TuiState) -> bool {
    if state.is_streaming {
        let _ = state.dismiss_mention_popup();
        false
    } else {
        state.dismiss_mention_popup()
    }
}

/// 构造流式期非队友 `steer_turn` 的最终提示词（附 `<referenced_files>`）与用户气泡文案（反转义 `\@`）。
pub(crate) fn build_streaming_steer_payload(
    trimmed_input: &str,
    shifted_mentions: &[crate::tui::mention::MentionSpan],
    workspace: &std::path::Path,
) -> (String, String) {
    let (steer_prompt, _) = crate::tui::mention::apply_file_mentions_to_prompt(
        trimmed_input,
        shifted_mentions,
        workspace,
    );
    let steer_bubble = crate::tui::mention::unescape_at_mentions(trimmed_input);
    (steer_prompt, steer_bubble)
}

#[cfg(test)]
mod subagent_settlement_gate_tests {
    use super::*;

    #[test]
    fn idle_settlement_gate_respects_user_queue_inflight_and_sub_session() {
        let mut state = TuiState::default();
        assert!(can_consume_idle_subagent_settlements(&state, IdleSettlementBlocker::Clear));

        // 1) 运行中或在飞轮次线程期间不抢占（交由 Core 步边界软注入）
        state.is_streaming = true;
        assert!(!can_consume_idle_subagent_settlements(&state, IdleSettlementBlocker::Clear));
        state.is_streaming = false;
        assert!(!can_consume_idle_subagent_settlements(&state, IdleSettlementBlocker::Blocked));

        // 2) 人类排队队列或待回收派发载荷优先于后台唤醒
        state.queued_user_messages.push("用户排队消息".to_string());
        assert!(!can_consume_idle_subagent_settlements(&state, IdleSettlementBlocker::Clear));
        state.queued_user_messages.clear();
        assert!(!can_consume_idle_subagent_settlements(&state, IdleSettlementBlocker::Blocked));

        // 3) 输入框有未发送草稿时仍允许消费（草稿不被触碰）
        state.set_input("我正在写草稿");
        assert!(can_consume_idle_subagent_settlements(&state, IdleSettlementBlocker::Clear));
        assert_eq!(state.input_buffer, "我正在写草稿");
    }
}

/// 把 `TuiState.permission_mode` 对应的协作模式同步到控制面。
///
/// `announce=true` 时播报状态条与系统消息（用户主动切换：Shift+Tab / Ctrl+P / `/permission`）；
/// `announce=false` 时静默同步（偏好/新会话/启动对齐：只把 UI 真源落到控制面，不刷屏）。
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "announce 只在两个调用点区分播报/静默，拆双函数会重复整段同步逻辑"
)]
pub(super) fn sync_collaboration_mode(ctx: &mut EventLoopCtx<'_>, announce: bool) {
    let sync = match crate::tui::sync_collaboration_mode_to_control_plane(
        &mut ctx.state,
        &ctx.control_plane,
    ) {
        Ok(sync) => sync,
        Err(err) => {
            let current = ctx.control_plane.collaboration_mode_get(&ctx.state.session_id);
            if let Some(mode_str) = current.get("mode").and_then(|v| v.as_str()) {
                if let Some(collab) =
                    pony_agent_core::CollaborationMode::from_mode_or_legacy(mode_str)
                {
                    ctx.state.set_permission_mode(collab.permission_profile());
                }
            }
            ctx.state
                .set_status_notice(format!("协作模式同步失败: {err}"));
            return;
        }
    };
    persist_tui_preferences(&ctx.state);
    let settled = sync.settled_ask_runs.len();
    let settled_approvals = sync.settled_approvals.len();
    let collab =
        pony_agent_core::CollaborationMode::from_permission_profile(ctx.state.permission_mode);
    if announce {
        // 契约 C4：括号段只列非零项、用「、」连接；仅 ask 非零时逐字等同于既有文案。
        let mut settled_segments: Vec<String> = Vec::new();
        if settled > 0 {
            settled_segments.push(format!("{settled} 项待答"));
        }
        if settled_approvals > 0 {
            settled_segments.push(format!("{settled_approvals} 项待审批"));
        }
        let notice = if settled_segments.is_empty() {
            format!("协作模式已切换为: {}", ctx.state.permission_mode_label())
        } else {
            format!(
                "协作模式已切换为: {}（已自动放行 {}）",
                ctx.state.permission_mode_label(),
                settled_segments.join("、")
            )
        };
        ctx.state.set_status_notice(notice);
        ctx.state.messages.push(ChatMessage {
            role: MessageRole::System,
            content: format!(
                "当前协作模式已设置为: {} ({})",
                ctx.state.permission_mode_label(),
                collab.as_str()
            ),
            timestamp_ms: now_epoch_ms(),
        });
    }
    // 契约 C4（R1）：切 Auto 且存在已结算 Ask / 审批时，**不**直接派发续轮事件，而是把
    // 续轮意图入队 `deferred_resume_turns`（按 `(kind, run_id)` 去重，保序：Ask 在前、
    // 随后各审批），由 [`drain_deferred_resume_turns`] 在空闲边界逐条弹出 ⇒ 任何时刻同一
    // 会话最多一条续轮在飞（修复 R1 审查 M1「一次同步并发起 N 条续轮线程」）。
    if collab == pony_agent_core::CollaborationMode::Auto {
        if settled > 0 {
            let run_id = sync.settled_ask_runs.last().cloned().unwrap_or_default();
            enqueue_deferred_resume_turn(
                &mut ctx.state.deferred_resume_turns,
                DeferredResumeTurn::Ask { run_id },
            );
        }
        // 文案取 core 的同一常量（TUI 侧 `APPROVAL_APPROVED_CONTINUATION_PROMPT` 只是它的别名，
        // 且那条 re-export 是 `#[cfg(test)]` 门控的）。
        let approved_prompt =
            pony_agent_core::agent::session::APPROVAL_APPROVED_CONTINUATION_PROMPT.to_string();
        for approval in &sync.settled_approvals {
            match approval.run_id.clone() {
                Some(run_id) => enqueue_deferred_resume_turn(
                    &mut ctx.state.deferred_resume_turns,
                    DeferredResumeTurn::Approval {
                        prompt: approved_prompt.clone(),
                        run_id,
                    },
                ),
                // 缺 run 身份：不入队，直接走既有 fail-closed 中文提示（绝不静默新起一轮）。
                None => dispatch_approval_resume(
                    &mut ctx.state,
                    &ctx.tx,
                    Some(approved_prompt.clone()),
                    None,
                ),
            }
        }
        // 契约 C4（R2-1）：**不**在此处立即 drain —— 关键路径（Shift+Tab/Ctrl+P、/permission）
        // 在事件被处理前会 `continue 'main_loop`，循环顶的空闲边界随后还会再 drain 一次，
        // 同一空闲窗口内会多弹一条（≥3 条时 FIFO 次序翻转）。统一只由主循环顶部的
        // `drain_deferred_resume_turns` 在下一个循环迭代弹队。
    }
}

/// 契约 C4（R1）：延迟续轮的去重身份 —— `(kind, run_id)`（Ask 与 Approval 种类不同，
/// 即便 run_id 相同也互不去重；同种类同 run 只保留一条）。
fn deferred_resume_turn_identity(turn: &DeferredResumeTurn) -> (bool, &str) {
    match turn {
        DeferredResumeTurn::Ask { run_id } => (false, run_id.as_str()),
        DeferredResumeTurn::Approval { run_id, .. } => (true, run_id.as_str()),
    }
}

/// 契约 C4（R1）：按 `(kind, run_id)` 去重后追加到延迟续轮队列（FIFO）。
pub(super) fn enqueue_deferred_resume_turn(
    queue: &mut std::collections::VecDeque<DeferredResumeTurn>,
    turn: DeferredResumeTurn,
) {
    let identity = deferred_resume_turn_identity(&turn);
    if queue
        .iter()
        .any(|queued| deferred_resume_turn_identity(queued) == identity)
    {
        return;
    }
    queue.push_back(turn);
}

/// 契约 C4（R1）：空闲边界从延迟续轮队列弹**一条**并通过 `ctx.tx` 派发对应 `UiEvent`。
///
/// 仅当 `!is_streaming` 且 `turn_loop_in_flight` 不含当前会话时才弹；忙时不弹（队列保留，
/// 待下一次空闲边界评估）。弹出一条即返回，保证同一会话任意时刻最多一条续轮在飞。
pub(super) fn drain_deferred_resume_turns(ctx: &mut EventLoopCtx<'_>) {
    if ctx.state.deferred_resume_turns.is_empty() {
        return;
    }
    if ctx.state.is_streaming {
        return;
    }
    let session_in_flight = ctx
        .turn_loop_in_flight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&ctx.state.session_id);
    if session_in_flight {
        return;
    }
    let Some(turn) = ctx.state.deferred_resume_turns.pop_front() else {
        return;
    };
    match turn {
        DeferredResumeTurn::Ask { run_id } => {
            let _ = ctx.tx.send(UiEvent::AskResumeTurn { run_id });
        }
        DeferredResumeTurn::Approval { prompt, run_id } => {
            let _ = ctx.tx.send(UiEvent::ApprovalResumeTurn { prompt, run_id });
        }
    }
}

pub(super) fn sync_and_announce_collaboration_mode(ctx: &mut EventLoopCtx<'_>) {
    sync_collaboration_mode(ctx, true);
}
