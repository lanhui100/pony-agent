//! 宿主后台事件与流式回调归约（从 `tui_event_loop` 机械外移）。

use std::sync::Arc;

use crate::tui::{
    ASK_RESUME_CONTINUATION_PROMPT, ChatMessage, DeferredResumeTurn, InteractionMode, MessageRole,
    ProviderRegistryStore, RuntimeMode, SettledTurnOutcome, StartTurnStreamCommand,
    TurnLoopInFlightGuard, TuiTurnSink, TuiTurnSinkGuard, UiEvent, apply_models_discovered,
    build_approval_resume_turn_input, build_turn_input, clean_tool_name_display,
    MAX_CACHED_SESSION_LIVE_VIEWS, compact_outcome_message, format_update_feedback,
    install_tui_phase_observer_for_session, install_tui_retry_observer_for_session,
    model_items_for_provider, model_panel_index_of, prune_inactive_live_views,
    model_panel_item_at, now_epoch_ms, panic_payload_message, projection, require_turn_session_id,
    resolve_active_provider_id, resolve_context_window_tokens, resume_goal_rounds_after_host_answer,
    should_fold_error_detail, sync_pending_control_request, sync_tasks_from_store,
    tui_goal_from_goal, UserFacingError,
};

use super::{EventLoopCtx, KeyFlow, enqueue_deferred_resume_turn};

fn is_stale_non_streaming_event(state: &crate::tui::TuiState, event: &UiEvent) -> bool {
    !state.is_streaming
        && matches!(
            event,
            UiEvent::ProviderRetry { .. }
                | UiEvent::ProviderPhase(_)
                | UiEvent::StreamDelta(_)
                | UiEvent::StreamReasoning(_)
                | UiEvent::StreamToolCall(_)
                | UiEvent::StreamToolResult(_)
        )
}

fn clear_sub_session_placeholder_if_live(state: &mut crate::tui::TuiState, event: &UiEvent) {
    let is_live_content = matches!(
        event,
        UiEvent::TurnStarted
            | UiEvent::StreamDelta(_)
            | UiEvent::StreamReasoning(_)
            | UiEvent::StreamToolCall(_)
            | UiEvent::StreamToolResult(_)
            | UiEvent::StreamCompleted
            | UiEvent::StreamFailed(_)
            | UiEvent::StopTerminal { .. }
    );
    if !is_live_content {
        return;
    }
    if let Some(sub) = state.sub_session.as_mut() {
        if sub.showing_placeholder {
            sub.showing_placeholder = false;
            state.messages.clear();
            state.invalidate_render_cache();
        }
    }
}

fn route_background_session_stream(
    ctx: &mut EventLoopCtx<'_>,
    session_id: String,
    event: &UiEvent,
) -> KeyFlow {
    if !ctx.state.session_live_views.contains_key(&session_id)
        && !crate::tui::SessionLiveView::is_routable_background_event(event)
    {
        return KeyFlow::ContinueLoop;
    }
    let is_terminal_or_suspended = matches!(
        event,
        UiEvent::StreamCompleted
            | UiEvent::StreamFailed(_)
            | UiEvent::StopTerminal { .. }
            | UiEvent::TurnSuspended { .. }
    );
    let changed = if let Some(view) = ctx.state.session_live_views.get_mut(&session_id) {
        view.apply_background_event(event)
    } else {
        let mut view = crate::tui::SessionLiveView::default();
        let changed = view.apply_background_event(event);
        if changed {
            ctx.state.session_live_views.insert(session_id, view);
        }
        changed
    };
    if ctx.state.session_live_views.len() > MAX_CACHED_SESSION_LIVE_VIEWS {
        prune_inactive_live_views(&mut ctx.state.session_live_views, MAX_CACHED_SESSION_LIVE_VIEWS);
    }
    // Bots 模式（网格或详情）卡片摘要来自各会话实时视图，后台事件必须触发重绘；
    // 其他模式仍按原口径（仅抽屉/详情）避免无谓刷新。
    let bots_shows_agents = ctx.state.bots.mode == crate::tui::bots::ViewMode::Bots
        || ctx.state.bots.is_in_detail();
    if changed
        && (is_terminal_or_suspended || ctx.state.task_center.is_some() || bots_shows_agents)
    {
        if is_terminal_or_suspended {
            ctx.mark_immediate();
        } else {
            ctx.mark_coalesced();
        }
    }
    KeyFlow::ContinueLoop
}

fn unwrap_foreground_session_stream(
    ctx: &mut EventLoopCtx<'_>,
    event: UiEvent,
) -> Result<UiEvent, KeyFlow> {
    let UiEvent::SessionStream { session_id, event } = event else {
        return Ok(event);
    };
    if session_id != ctx.state.session_id {
        return Err(route_background_session_stream(ctx, session_id, &event));
    }
    clear_sub_session_placeholder_if_live(&mut ctx.state, &event);
    if !ctx.state.is_streaming
        && ctx.state.sub_session.is_some()
        && ctx.state.turn_lifecycle == crate::tui::BackgroundTurnLifecycle::Idle
        && crate::tui::runtime_bridge::active_sub_session_is_background_running(&ctx.state)
        && matches!(
            event.as_ref(),
            UiEvent::StreamDelta(_)
                | UiEvent::StreamReasoning(_)
                | UiEvent::StreamToolCall(_)
        )
    {
        ctx.state.is_streaming = true;
        ctx.state.turn_lifecycle = crate::tui::BackgroundTurnLifecycle::Streaming;
        if ctx.state.turn_started_at.is_none() {
            ctx.state.turn_started_at = Some(std::time::Instant::now());
        }
    }
    Ok(*event)
}

fn handle_stop_terminal_event(
    ctx: &mut EventLoopCtx<'_>,
    turn_id: &str,
    stop_reason: Option<&str>,
) {
    if ctx.state.stopping_turn_id.is_none() {
        if let Some(active_turn) = crate::tui::runtime_bridge::get_current_turn_id(
            &ctx.current_turn_ids,
            &ctx.state.session_id,
        ) {
            ctx.state.streaming_turn_id = Some(active_turn);
        }
    }
    if ctx.state.apply_stop_terminal(turn_id, stop_reason) {
        ctx.state.clear_provider_retry();
        ctx.state.push_settled_turn_summary(SettledTurnOutcome::Cancelled);
        if ctx.state.sub_session.is_none() {
            ctx.stop_sequence.reset();
        }
    }
}

/// `UiEvent::TurnSuspended` 的纯状态迁移：挂起在等用户（Ask/审批），落终态并清空运行期
/// 覆盖位，避免作答与续轮之间的窗口里卡片/状态行残留陈旧「思考中/工具描述」。
fn reset_state_after_turn_suspended(state: &mut crate::tui::TuiState) {
    state.capture_suspended_turn_context();
    state.is_streaming = false;
    state.stopping_turn_id = None;
    state.turn_lifecycle = crate::tui::BackgroundTurnLifecycle::Settled;
    state.clear_provider_retry();
    state.transition_runtime_mode(RuntimeMode::WaitingApproval);
    state.status_text = "等待用户输入确认...".to_string();
    // B220：挂起期在等**用户**，不是在等上游 ⇒ 静默窗口退出（否则会误报上游告警）。
    state.upstream_idle.reset();
    state.clear_switch_blocked_notice();
}

pub(super) fn handle_host_ui_event(ctx: &mut EventLoopCtx<'_>, event: UiEvent) -> KeyFlow {
    let event = match unwrap_foreground_session_stream(ctx, event) {
        Ok(inner) => inner,
        Err(flow) => return flow,
    };
    if is_stale_non_streaming_event(&ctx.state, &event) { return KeyFlow::ContinueLoop; }
    match event {
UiEvent::ProviderRetry { attempt, max_attempts } => {
    ctx.state.note_provider_retry(attempt, max_attempts);
    ctx.mark_coalesced();
}
// B198：阶段切换只更新状态位（不进消息流）——它是「当前卡在哪」而非历史事实。
UiEvent::ProviderPhase(phase) => {
    ctx.state.note_provider_phase(phase);
    ctx.mark_coalesced();
}
UiEvent::StreamDelta(delta) => {
    // 上游已开始产出 ⇒ 重试真的恢复了，进度位立即摘除（不留假状态）。
    ctx.state.clear_provider_retry();
    // 正文增量 = 上游已开始产出 ⇒ 退出「等待响应中」窗口（首增量即首字节）。
    ctx.state.upstream_idle.note_delta();
    ctx.state.append_assistant_chunk(&delta);
    if !matches!(ctx.state.runtime_mode, RuntimeMode::ExecutingTool(_)) {
        ctx.state.transition_runtime_mode(RuntimeMode::Responding);
    }
    ctx.mark_coalesced();
}
UiEvent::StreamReasoning(delta) => {
    // 契约 C1/C5：思考增量走独立入库面（末条 Thinking 续写 + 运行态推进）。
    // 思考增量同样证明上游已恢复 ⇒ 一并摘除重试进度位。
    ctx.state.clear_provider_retry();
    // 思考增量同样是上游产出（推理模型可能长时间只有 reasoning）⇒ 同退等待窗口。
    ctx.state.upstream_idle.note_delta();
    ctx.state.apply_stream_reasoning(&delta);
    ctx.mark_coalesced();
}
UiEvent::StreamToolCall(call) => {
    let tool_name = clean_tool_name_display(&call);
    // 工具调用是上游已恢复产出的真实信号（与增量/思考同口径）⇒ 重试与阶段覆盖位作废，
    // 否则卡片摘要会被残留的「正在重试 / 阶段」压住，看不到刚启动的工具描述。
    ctx.state.clear_provider_retry();
    ctx.state.transition_runtime_mode(RuntimeMode::ExecutingTool(tool_name));
    ctx.state.add_or_update_tool_event(&call, false);
    // 状态行聚合的唯一写入点①：记录本轮工具调用（折叠态下「刚做了什么」）。
    ctx.state.tool_activity.record_call(&call);
    // 工具执行期不等待上游 ⇒ 退出等待窗口（否则「运行中 · 工具」的状态词
    // 会被残留的等待态覆盖成一条与当前事实无关的等待文案）。
    ctx.state.upstream_idle.reset();
    ctx.mark_coalesced();
}
UiEvent::StreamToolResult(res) => handle_stream_tool_result_event(ctx, &res),
UiEvent::SubagentSettled(text) => {
    ctx.state.push_subagent_settled_notice(text);
    ctx.dirty = true;
}
UiEvent::StreamSurfaceAppend(tokens) => {
    // B116：请求表面追加 ⇒ 下一跳上下文预估前进（采样值不动）。
    ctx.state.context_surface.note_surface_append(tokens);
}
UiEvent::StreamCompleted => {
    ctx.state.finish_streaming_turn();
    // wave-60 §C8：主会话本轮结束 ⇒ 双击 Esc 的上膛失效。
    if ctx.state.sub_session.is_none() {
        ctx.stop_sequence.reset();
    }
    ctx.state.transition_runtime_mode(RuntimeMode::Completed);
    ctx.state.status_text = "Turn completed".to_string();
    // B216：状态行随终态消失 ⇒ 轮末摘要落到消息区（耗时/工具数是可回看的持久信息）。
    ctx.state.push_settled_turn_summary(SettledTurnOutcome::Completed);
    // 轮末统一刷新：团队看板（/tasks 覆盖层）+ 抽屉 live 数据源（plan/todo）+ goal。
    sync_tasks_from_store(&mut ctx.state);
    projection::sync_drawer_sources(&mut ctx.state, &ctx.control_plane);
    // AI 标题：首轮完成后自动生成（仅当标题来源仍为「派生」）。后台线程发起，
    // 结果经事件回主循环；in-flight 旗标防止每轮重复并发（生成成功即置 ai_title，
    // 次轮 `needs_ai_title` 即返回 false）。
    if !ctx.state.auto_title_in_flight && ctx.state.sub_session.is_none() {
        ctx.state.auto_title_in_flight = true;
        let cp = Arc::clone(&ctx.control_plane);
        let auto_title_target = ctx.state.session_id.clone();
        let tx_title = ctx.tx.clone();
        std::thread::spawn(move || {
            let _guard = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
            let outcome = cp.maybe_generate_session_title(Some(auto_title_target.as_str()));
            let _ = tx_title.send(UiEvent::AutoTitleFinished {
                session_id: auto_title_target,
                outcome,
            });
        });
    }
}
// wave-60 §C2/C9：停止请求受理 ⇒ 只进「正在停止…」（流式态保持，终态未到）。
UiEvent::StopRequested { turn_id } => {
    ctx.state.apply_stop_requested(&turn_id);
}
UiEvent::StopTerminal { turn_id, stop_reason } => {
    handle_stop_terminal_event(ctx, &turn_id, stop_reason.as_deref());
}
// P0：轮次起点事件 ⇒ 与派发点**同一复位点** `begin_turn_usage()`
//（legacy `turn_usage` / `turn_cache_hit_tokens` 与快照 `live_metrics` 同点清空）。
// 该闸门覆盖 goal 自动续轮等在轮次线程内直接开轮的入口。
UiEvent::TurnStarted => {
    ctx.state.is_streaming = true;
    // 2026-11-14：新一轮起点 ⇒ 上一轮遗留的重试进度必须摘除（含 goal 续轮
    // 这种绕过派发点开轮的入口，本事件是它们的唯一复位点）。
    ctx.state.clear_provider_retry();
    // 与派发点/后台实时视图同源：轮次起点即进入 Connecting，避免绕过派发点的开轮
    // 入口（如 goal 自动续轮）残留上一轮终态导致运行摘要整段缺席。
    ctx.state.transition_runtime_mode(RuntimeMode::Connecting);
    ctx.state.begin_turn_usage();
    // B218：轮次起点是**所有**开轮入口的公共时间锚。派发点之外的入口
    // （goal 自动续轮 / Ask 续轮）此前不写 `turn_started_at` ⇒ 状态行的已耗时
    // 整段为空（正是「看不到已耗时 = 被读成卡死」的复发面）。
    //
    // B218/A1（L3 复核）：锚点必须**无条件**重置 —— `turn_started_at` 只在
    // `reset_session_scope` 清空，若用 `is_none()` 守卫，goal 自动续轮会继承
    // 上一轮的锚点，elapsed 被显示成「会话累计」而不是本轮耗时。每个真实轮次
    // 起点事件都重置；派发点（提交消息 / 续轮）先写入的值被同一时刻覆盖，
    // 差异仅毫秒级。终态**不清空**锚点：终态行本就不渲染状态行，无需清。
    ctx.state.turn_started_at = Some(std::time::Instant::now());
}
// 模型调用真实发起（`turn:trace` 的 `calling_model`）⇒ 进入「等待响应中」窗口。
// 门只看真实事件，不用渲染帧/本地猜测时间伪造等待态。
UiEvent::ModelCallStarted => {
    ctx.state.upstream_idle.note_request_sent();
}
// P0：本轮指标快照 → 指标行唯一来源（快照存在时不再读 legacy 计量字段）。
UiEvent::StreamMetrics(metrics) => {
    ctx.state.apply_live_metrics(metrics);
}
// wave-39 R8：本轮 token 回执 → 幂等覆盖计入累计指标。
UiEvent::StreamUsage {
    input_tokens,
    output_tokens,
    cache_hit_input_tokens,
    total_tokens,
} => {
    ctx.state.apply_turn_usage(
        input_tokens,
        output_tokens,
        cache_hit_input_tokens,
        total_tokens,
    );
}
UiEvent::StreamFailed(err) => {
    // wave-60 §C7/C9 与 F-12（C9/INV-5）：失败同为终态 ⇒ 共用收口复位。
    ctx.state.finish_streaming_turn();
    if ctx.state.sub_session.is_none() {
        ctx.stop_sequence.reset();
    }
    // wave-tui-session-resilience C3/C4：只显示一句话摘要，原始 400 字符
    // 响应体/堆栈默认折叠，仅留运行日志与 issue 上报通道。
    //
    // 语义澄清：本事件由 `emit_stream_failed` 在 provider 重试预算**终止之后**
    // 发出 ⇒ 此处是终态，不存在任何进行中的重试。历史实现曾在此伪造
    // 「重试中（1/5）」，既误导用户（永不恢复），又是硬编码的假进度。
    // 唯一分类：状态行与消息区失败终态行共用同一 `UserFacingError` 枚举与其文案。
    let error = UserFacingError::from_error(&err);
    let summary = error.summary().to_string();
    let folded = should_fold_error_detail(&err);
    eprintln!("[pony-tui] turn failed detail (folded={folded}): {err}");
    // 状态机状态仍保留受控摘要（其他界面状态消费者可读）。
    ctx.state.status_text.clone_from(&summary);
    ctx.state.transition_runtime_mode(RuntimeMode::Failed(summary));
    // 2026-12-17 用户裁决：消息区失败终态行必须给出具体原因——`错误：XXX`（`✘ ` 由
    // System 消息渲染层按受控前缀补），不再只留无信息量的「本轮失败」；耗时仍不显示。
    ctx.state
        .push_settled_turn_summary(SettledTurnOutcome::Failed(error));
}
UiEvent::ModelsDiscovered { provider_id, ids } => {
    // 契约 F-J：视图变换收敛进 `apply_models_discovered`（幂等、可单测）；
    // 本臂只负责「调用 → 落盘 → 刷新 UI 状态」。
    let registry = ProviderRegistryStore::new();
    let mut view = registry.load_view();
    let applied = apply_models_discovered(&mut view, &provider_id, &ids);
    let saved = match applied {
        Ok(()) => registry.save_view(view),
        Err(error) => Err(error),
    };
    match saved {
        Ok(saved_view) => {
            crate::sync_model_preferences_from_view(&mut ctx.state, &saved_view);
            ctx.state.smart_route_items = crate::smart_route_model_items(&registry);
            // 列表从**磁盘真值**重建（`saved` 的窗口已被预设补缺，
            // 无法区分「声明」与「补缺」；见 `model_items_for_provider`）。
            let items = model_items_for_provider(&registry, &provider_id);
            let n = items.len();
            if ctx.state.mode == InteractionMode::SelectingModel {
                // 面板已开：刷新列表，保留当前命中项选择（统一索引空间），否则回到 0。
                let prev = model_panel_item_at(&ctx.state, ctx.state.selected_model_index)
                    .map(|m| m.id)
                    .or_else(|| Some(ctx.state.model.clone()));
                ctx.state.model_list = items;
                ctx.state.selected_model_index = prev
                    .as_ref()
                    .and_then(|id| model_panel_index_of(&ctx.state, id))
                    .unwrap_or(0);
            }
            // 面板未打开：仅刷新注册表与状态，不强行弹面板。
            ctx.state.status_text = format!("已加载 {n} 个模型");
        }
        Err(e) => {
            ctx.state.set_status_notice(format!("模型目录保存失败: {e}"));
            ctx.state.messages.push(ChatMessage {
                role: MessageRole::System,
                content: format!("模型目录保存失败（{provider_id}）: {e}"),
                timestamp_ms: now_epoch_ms(),
            });
        }
    }
}
UiEvent::ModelsDiscoverFailed { provider_id, error } => {
    // 拉取失败：System 消息呈现摘要，不 panic、不退出；
    // 面板已开则保留缓存列表（cache-first 语义），仅更新状态。
    let summary: String = error.chars().take(200).collect();
    ctx.state.status_text = format!("模型列表拉取失败: {summary}");
    ctx.state.messages.push(ChatMessage {
        role: MessageRole::System,
        content: format!("模型列表拉取失败（{provider_id}）: {summary}"),
        timestamp_ms: now_epoch_ms(),
    });
}
// 契约 F-E：输入泵已退出（poll/read 报错）。stderr 被 dup2 到日志文件，
// 全屏界面是用户唯一可见面 ⇒ 必须在这里显式告知，不能只写日志。
UiEvent::InputPumpFailed { error } => {
    let summary: String = error.chars().take(200).collect();
    ctx.state.status_text = format!("输入通道异常: {summary}");
    ctx.state.messages.push(ChatMessage {
        role: MessageRole::System,
        content: format!(
            "输入通道异常，键盘/鼠标事件已停止（建议退出并重新启动 TUI）: {summary}"
        ),
        timestamp_ms: now_epoch_ms(),
    });
    ctx.dirty = true;
}
// 契约 C-7：成功/失败都追加 System 消息；未压缩时如实说明，不谎报已压缩。
// 文案统一由 core 纯函数 `compact_outcome_message` 产出（审查 F4，避免多处漂移）。
UiEvent::CompactFinished { result } => {
    ctx.state.status_text = match &result {
        Ok(outcome) if outcome.compacted => {
            format!("已压缩 {} 条消息", outcome.compressed_count)
        }
        Ok(_) => "无需压缩".to_string(),
        Err(_) => "压缩失败".to_string(),
    };
    ctx.state.messages.push(ChatMessage {
        role: MessageRole::System,
        content: compact_outcome_message(&result),
        timestamp_ms: now_epoch_ms(),
    });
}
UiEvent::SessionTitleFinished { result } => {
    match &result {
        Ok(outcome) if outcome.generated => {
            ctx.state.status_text = format!("已生成会话标题：{}", outcome.title);
            ctx.state.messages.push(ChatMessage {
                role: MessageRole::System,
                content: format!("已用 AI 生成会话标题：{}", outcome.title),
                timestamp_ms: now_epoch_ms(),
            });
        }
        Ok(_) => {
            ctx.state.status_text = "未生成标题".to_string();
        }
        Err(error) => {
            ctx.state.status_text = "标题生成失败".to_string();
            ctx.state.messages.push(ChatMessage {
                role: MessageRole::System,
                content: format!("标题生成失败：{error}"),
                timestamp_ms: now_epoch_ms(),
            });
        }
    }
}
UiEvent::AutoTitleFinished { session_id, outcome } => {
    ctx.state.auto_title_in_flight = false;
    if session_id == ctx.state.session_id {
        if let Some(outcome) = outcome {
            if outcome.generated && !ctx.state.is_streaming {
                ctx.state.status_text = format!("已生成会话标题：{}", outcome.title);
                ctx.mark_immediate();
            }
        }
    }
}
UiEvent::UpdateCheckFinished { result } => {
    let content = match &result {
        Ok(outcome) => {
            ctx.state.status_text = if outcome.has_update {
                format!("发现新版本 v{}", outcome.latest_version)
            } else {
                "已是最新版本".to_string()
            };
            format_update_feedback(outcome)
        }
        Err(err) => {
            ctx.state.status_text = "检查更新失败".to_string();
            format!("检查更新失败：{err}")
        }
    };
    ctx.state.messages.push(ChatMessage {
        role: MessageRole::System,
        content,
        timestamp_ms: now_epoch_ms(),
    });
}
UiEvent::RequestPermission(request) => {
    ctx.state.start_permission_approval(request);
}
UiEvent::AskUserPrompt { request_id, questions } => {
    ctx.state.start_ask_user(request_id, questions);
}
UiEvent::AskResumeTurn { run_id } => return handle_ask_resume_turn(ctx, &run_id),
UiEvent::ApprovalResumeTurn { prompt, run_id } => return handle_approval_resume_turn(ctx, &prompt, &run_id),
UiEvent::TaskBoardUpdated(tasks) => {
    ctx.state.update_task_board(tasks);
}
UiEvent::GoalUpdated { goal, session_id } => {
    // 跨会话隔离：旧会话轮次线程收口时的横幅更新不得画到当前会话上
    // （判据与 `GoalRoundsStopped` 同源：目标属于哪个会话，就只更新哪个会话）。
    if session_id != ctx.state.session_id {
        return KeyFlow::ContinueLoop;
    }
    ctx.state.set_goal(goal);
    ctx.mark_immediate();
}
// PA-171 C1/C2：续轮停止可见化（旧实现静默 break，横幅仍显示「进行中」）。
UiEvent::GoalRoundsStopped {
    reason,
    status_line,
    session_id,
} => {
    // PA-172 §8 B1（遗留 #13）：跨会话的停止上报**不得**污染当前会话的 UI。
    //
    // 场景：轮次线程收口时用户已切走会话（`/resume`、队友切换、返回主会话），
    // 旧实现照样改写 status_text 并往消息区塞一条 System 消息 ⇒ 新会话里出现
    // 「别的会话为什么停了」。判据：`Some(id)` 且 `id != ctx.state.session_id`。
    //
    // 「只落日志」已由生产侧 [`report_goal_rounds_stopped`] → [`log_goal_rounds_stopped`]
    // 完成（携带该会话 id 的 `goal_rounds_stopped` 事件，字段集冻结）；此处刻意不重复
    // 发射同一事件名，避免同一停止在审计面上出现两条互相干扰的记录。
    if let Some(other_session) = session_id.as_deref() {
        if other_session != ctx.state.session_id {
            return KeyFlow::ContinueLoop;
        }
    }
    // 停止原因**只进状态栏 / Ctrl+G 面板 / 结构化日志**，不再往消息区补一行。
    //
    // 旧实现在这里 push 一条 System 消息，结果是轮末连续两行：
    // `本轮完成 · 用时 35分7秒 · 工具 13 次`（B216 轮末摘要）紧跟
    // `目标已暂停：续轮已停止｜本轮在等你作答/审批｜先回答上面的提问。`——
    // 后者与前者的信息重复（「本轮在等你作答」正是屏幕上方的提问），且
    // 把「目标已暂停」这个状态事实塞进对话流，读者只能读到冗余。
    //
    // 可见性不降级：状态栏 goal 段（`◎` / `◌` 图标）、`/goal` 面板的
    // `visible_line()`、以及 `goal_rounds_stopped` 结构化日志三条通道全保留，
    // `enters_history()` 的历史准入语义仍由 core 与契约测试持有。
    ctx.state.apply_goal_rounds_stopped(reason, status_line);
    // 本轮已收口（续轮循环是轮次线程的最后一段），刷新 goal 投影让横幅显示真实轮数。
    if let Some(goal_data) =
        pony_agent_core::agent::goal::active_goal_for_session(&ctx.state.session_id)
    {
        ctx.state.set_goal(tui_goal_from_goal(&goal_data));
    }
    ctx.mark_immediate();
}
UiEvent::TurnSuspended { .. } => {
    // F-12：挂起在等用户（Ask/审批），状态落到终态并清空运行期覆盖位。
    reset_state_after_turn_suspended(&mut ctx.state);
    let _ = sync_pending_control_request(&mut ctx.state, &ctx.control_plane);
}
UiEvent::GoalAutoStartAborted { session_id } => {
    if session_id == ctx.state.session_id {
        ctx.state.is_streaming = false;
        ctx.state.turn_lifecycle = crate::tui::BackgroundTurnLifecycle::Idle;
        ctx.state.stopping_turn_id = None;
        ctx.state.streaming_turn_id = None;
        ctx.state.status_dwell.reset();
        ctx.state.upstream_idle.reset();
        ctx.state.clear_switch_blocked_notice();
        ctx.stop_sequence.reset();
        ctx.state.transition_runtime_mode(RuntimeMode::Ready);
    } else if let Some(view) = ctx.state.session_live_views.get_mut(&session_id) {
        view.finish_turn();
        view.lifecycle = crate::tui::BackgroundTurnLifecycle::Idle;
        view.runtime_mode = RuntimeMode::Ready;
    }
}
        UiEvent::Resized
        | UiEvent::ScrollWheel(_)
        | UiEvent::InputMouse(_)
        | UiEvent::InputKey(_)
        | UiEvent::QueuedAutoSubmit { .. }
        | UiEvent::InputPaste(_)
        | UiEvent::PermissionDecided { .. }
        | UiEvent::AskUserAnswered { .. }
        | UiEvent::SettlementReady { .. }
        | UiEvent::SessionStream { .. } => {}
    }
    KeyFlow::Fallthrough
}

/// 契约 C4（R1）：续轮在飞守卫 —— 当前会话已有流式轮次或在飞轮次线程时判定为忙。
fn resume_turn_in_flight(ctx: &EventLoopCtx<'_>) -> bool {
    ctx.state.is_streaming
        || ctx
            .turn_loop_in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&ctx.state.session_id)
}

pub(crate) fn handle_ask_resume_turn(ctx: &mut EventLoopCtx<'_>, run_id: &str) -> KeyFlow {
    // 契约 C4（R1）M1 修复：同会话续轮单飞 —— 忙时不 spawn、不改状态，把意图按
    // `(kind, run_id)` 去重回队，返回 `ContinueLoop` 待下一次空闲边界再弹。
    if resume_turn_in_flight(ctx) {
        enqueue_deferred_resume_turn(
            &mut ctx.state.deferred_resume_turns,
            DeferredResumeTurn::Ask {
                run_id: run_id.to_string(),
            },
        );
        return KeyFlow::ContinueLoop;
    }
    let run_id = run_id.to_string();
    // C2（ask-resume）：作答后的续轮由**事件循环**发起（按键分支只投递事件）。
    // 复用既有轮次线程基建：TuiTurnSink + TuiTurnSinkGuard + ctx.current_turn_id +
    // ctx.turn_loop_in_flight + ctx.inflight_turns；界面进入流式态。
    // **不** add_user_message：续轮提示是宿主文案，不得新增用户气泡。
    // F-12（C8）：`TurnSuspended` 为 Ask 与 Approval 共用 ⇒ Ask 挂起时也会写入
    // 捕获；Ask 续轮是 run-bound 续跑（自带上下文），宿主文案不进模型面，但
    // **原用户指令必须留痕**：应答后若又撞审批（链式挂起），后续续轮仍要带回它。
    if let Some(suspended) = ctx.state.suspended_turn_context.take() {
        let text = suspended.user_message.trim().to_string();
        if !text.is_empty() {
            ctx.state.resume_instruction = Some(text);
        }
    }
    ctx.state.pending_user_turn = None;
    ctx.state.begin_turn_usage();
    ctx.state.status_notice = None;
    ctx.state.context_window_tokens = resolve_context_window_tokens(&ctx.state);
    ctx.state.is_streaming = true;
    ctx.state.status_text = "Thinking...".to_string();
    ctx.state.auto_scroll = true;
    ctx.state.transition_runtime_mode(RuntimeMode::Connecting);
    ctx.state.turn_started_at = Some(std::time::Instant::now());

    let resume_provider_id = resolve_active_provider_id(&ctx.state)
        .unwrap_or_else(|| ctx.state.current_provider_id.clone());
    let resume_model_id = ctx.state.model.clone();
    let mut turn_input = build_turn_input(
        &ctx.state,
        ASK_RESUME_CONTINUATION_PROMPT.to_string(),
        resume_provider_id,
        resume_model_id,
    );
    // 固定宿主续轮文案：非空（`prepare_turn` 的 reject_empty）+ 与展示一致。
    turn_input.message = ASK_RESUME_CONTINUATION_PROMPT.to_string();
    turn_input.display_message = Some(ASK_RESUME_CONTINUATION_PROMPT.to_string());

    let turn_id_str = format!("turn-ask-resume-{}", uuid::Uuid::new_v4());
    // F-12（C9）：Ask 续轮自身也可能再次挂起 ⇒ 以本轮 turn_id 登记 pending。
    ctx.state.seed_pending_after_resume(&turn_id_str);
    let turn_id_for_log = turn_id_str.clone();
    let active_sid = ctx.state.session_id.clone();
    let sink = Arc::new(TuiTurnSink::for_session(ctx.tx.clone(), active_sid.clone()));
    let resume_sink_guard =
        TuiTurnSinkGuard::new(&ctx.control_plane, &turn_id_str, Arc::clone(&sink));
    let turn_control_plane = Arc::clone(&ctx.control_plane);
    // 先注册 sink，再向事件循环发布当前 turn id（与 composer 提交同序）。
    let current_turn_guard = crate::tui::runtime_bridge::CurrentTurnIdGuard::new(
        &ctx.current_turn_ids,
        &active_sid,
        turn_id_str.clone(),
    );
    ctx.state.stopping_turn_id = None;
    ctx.state.streaming_turn_id = Some(turn_id_str.clone());

    let inflight_for_turn = Arc::clone(&ctx.inflight_turns);
    let turn_loop_in_flight_for_thread = Arc::clone(&ctx.turn_loop_in_flight);
    let tx_turn = ctx.tx.clone();
    let resume_run_id = run_id.clone();
    let resume_run_for_turn = resume_run_id.clone();
    // O1-B（2026-11-27）：作答后重入 goal 续轮所需的三个句柄（与 composer 提交分支
    // 同一套：取消令牌 / 当前 turn 槽 / 单循环租约），必须在本线程内可写。
    let cancel_for_rounds = ctx.goal_round_cancel.clone();
    let current_turn_for_rounds = Arc::clone(&ctx.current_turn_ids);
    let lease_for_rounds = Arc::clone(&ctx.goal_round_loop_lease);
    let sid_for_thread = active_sid;
    let turn_thread = std::thread::spawn(move || {
        let _retry_observer = install_tui_retry_observer_for_session(
            tx_turn.clone(),
            Some(sid_for_thread.clone()),
        );
        let _phase_observer = install_tui_phase_observer_for_session(
            tx_turn.clone(),
            Some(sid_for_thread.clone()),
        );
        let tx_session_fail = tx_turn.clone();
        let sid_for_fail = sid_for_thread.clone();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard =
                pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
            let _turn_sink_guard = resume_sink_guard;
            let _current_turn_guard = current_turn_guard;
            let session_id = match require_turn_session_id(&turn_input) {
                Ok(session_id) => session_id,
                Err(reason) => {
                    let _ = tx_session_fail.send(UiEvent::for_session(
                        sid_for_fail,
                        UiEvent::StreamFailed(reason),
                    ));
                    return Ok(());
                }
            };
            let _in_flight_guard = TurnLoopInFlightGuard::enter(
                turn_loop_in_flight_for_thread,
                &session_id,
            );
            // O1-B：续跑用的输入需要保留一份给「重入续轮」当基线
            // （`run_goal_rounds` 以它克隆 provider/session/授权事实）。
            let reentry_input = turn_input.clone();
            let cmd = StartTurnStreamCommand {
                turn_id: turn_id_str,
                input: turn_input,
            };
            // F1：续轮**钉死在这个 run 上**——一次性 Ask 注入
            // （`take_pending_ask_injection`）只存在于刚被 `resume_ask_wait` 恢复的
            // 那个 run；重新按「最近可续 run」挑选会落到别的 run，答案被静默丢弃。
            //
            // O1-B（2026-11-27）：改走 **checked** 入口拿本轮终态。作答后必须
            // 把 goal 自动续轮**重新接上**——旧实现只跑这一次单步，作答之后没有
            // 任何驱动者重启循环，目标就永久停在 active+Armed（审核报告 P0-1）。
            match turn_control_plane.continue_ask_resume_turn_stream_checked(
                sink.as_ref(),
                &resume_run_for_turn,
                cmd,
            ) {
                Ok(outcome) => {
                    resume_goal_rounds_after_host_answer(
                        &outcome,
                        &turn_control_plane,
                        &sink,
                        &reentry_input,
                        &session_id,
                        &cancel_for_rounds,
                        &current_turn_for_rounds,
                        &lease_for_rounds,
                    );
                    Ok(())
                }
                Err(error) => Err(error),
            }
        }));
        // F2：无论 panic 还是「无终态事件」的 Err，都必须补发一条终态 ⇒ 否则
        // `is_streaming` 永久为真，输入与排队派发彻底卡死（sink guard 只 unregister）。
        let failure = match outcome {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(format!(
                "续轮未产出终态（run={resume_run_id}）: {error}"
            )),
            Err(payload) => Some(format!(
                "续轮线程 panic（run={resume_run_id}）: {}",
                panic_payload_message(payload.as_ref())
            )),
        };
        if let Some(reason) = failure {
            eprintln!(
                "[pony-tui] ask_resume_turn_failed: run={resume_run_id} reason={reason}"
            );
            let _ = tx_turn.send(UiEvent::for_session(sid_for_thread, UiEvent::StreamFailed(reason)));
        }
    });
    let mut turns = inflight_for_turn.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    turns.push(turn_thread);
    drop(turns);

    eprintln!(
        "[pony-tui] ask_resume_turn_started: run={} turn={} session={}",
        run_id, turn_id_for_log, ctx.state.session_id
    );
    ctx.dirty = true;
    KeyFlow::Fallthrough
}

pub(crate) fn handle_approval_resume_turn(
    ctx: &mut EventLoopCtx<'_>,
    prompt: &str,
    run_id: &str,
) -> KeyFlow {
    // 契约 C4（R1）M1 修复：与 Ask 续轮同纪律的单飞在飞守卫。
    if resume_turn_in_flight(ctx) {
        enqueue_deferred_resume_turn(
            &mut ctx.state.deferred_resume_turns,
            DeferredResumeTurn::Approval {
                prompt: prompt.to_string(),
                run_id: run_id.to_string(),
            },
        );
        return KeyFlow::ContinueLoop;
    }
    let run_id = run_id.to_string();
    // wave-65 C4：审批决策成功后的续轮同样由**事件循环**发起（按键分支只投递
    // 事件）。整套轮次线程基建与 `UiEvent::AskResumeTurn` 逐项对齐：
    // begin_turn_usage / TuiTurnSink / TuiTurnSinkGuard / ctx.current_turn_id /
    // ctx.turn_loop_in_flight / ctx.inflight_turns。
    // run-bound（契约 §2 C4 迁移后）：续轮**钉死在审批挂起时的同一个 graph run**
    // 上（`continue_approval_resume_turn_stream`），不重新挑选 run、不新起一轮；
    // run 不可续时 fail-closed（RunErr ⇒ StreamFailed），绝不回落 `start_ask_aware_turn_stream`。
    // **不** add_user_message：续轮提示不是用户发言，不得新增用户气泡。
    ctx.state.begin_turn_usage();
    ctx.state.status_notice = None;
    ctx.state.context_window_tokens = resolve_context_window_tokens(&ctx.state);
    ctx.state.is_streaming = true;
    ctx.state.status_text = "Thinking...".to_string();
    ctx.state.auto_scroll = true;
    ctx.state.transition_runtime_mode(RuntimeMode::Connecting);
    ctx.state.turn_started_at = Some(std::time::Instant::now());

    let resume_provider_id = resolve_active_provider_id(&ctx.state)
        .unwrap_or_else(|| ctx.state.current_provider_id.clone());
    let resume_model_id = ctx.state.model.clone();
    // F-12（C8/B3）：续轮 `TurnInput` 只经唯一生产接缝组装 —— 组合正文进
    // `message`（模型面 + 落库面），`display_message=None`（见接缝注释）。
    let turn_input = build_approval_resume_turn_input(
        &mut ctx.state,
        prompt,
        resume_provider_id,
        resume_model_id,
    );

    let turn_id_str = format!("turn-approval-resume-{}", uuid::Uuid::new_v4());
    // run-bound：续轮钉死在审批挂起时的 run 上（事件携带的 C3 投影 `runId`）。
    let resume_run_id = run_id.clone();
    let resume_run_for_turn = resume_run_id.clone();
    // F-12（C9）：续轮自身再次挂起（链式：连续两个工作区外路径）时，必须有
    // 本轮 pending 才能认领原指令 ⇒ 以本轮 turn_id 登记。
    ctx.state.seed_pending_after_resume(&turn_id_str);
    let turn_id_for_log = turn_id_str.clone();
    let turn_id_for_failure = turn_id_str.clone();
    let active_sid = ctx.state.session_id.clone();
    let sink = Arc::new(TuiTurnSink::for_session(ctx.tx.clone(), active_sid.clone()));
    let resume_sink_guard =
        TuiTurnSinkGuard::new(&ctx.control_plane, &turn_id_str, Arc::clone(&sink));
    let turn_control_plane = Arc::clone(&ctx.control_plane);
    // 先注册 sink，再向事件循环发布当前 turn id（与 composer 提交同序）。
    let current_turn_guard = crate::tui::runtime_bridge::CurrentTurnIdGuard::new(
        &ctx.current_turn_ids,
        &active_sid,
        turn_id_str.clone(),
    );
    ctx.state.stopping_turn_id = None;
    ctx.state.streaming_turn_id = Some(turn_id_str.clone());

    let inflight_for_turn = Arc::clone(&ctx.inflight_turns);
    let turn_loop_in_flight_for_thread = Arc::clone(&ctx.turn_loop_in_flight);
    let tx_turn = ctx.tx.clone();
    // O1-B（2026-11-27）：与 Ask 续轮同一套句柄，供审批决策后重入 goal 续轮。
    let cancel_for_rounds = ctx.goal_round_cancel.clone();
    let current_turn_for_rounds = Arc::clone(&ctx.current_turn_ids);
    let lease_for_rounds = Arc::clone(&ctx.goal_round_loop_lease);
    let sid_for_thread = active_sid;
    let turn_thread = std::thread::spawn(move || {
        let _retry_observer = install_tui_retry_observer_for_session(
            tx_turn.clone(),
            Some(sid_for_thread.clone()),
        );
        let _phase_observer = install_tui_phase_observer_for_session(
            tx_turn.clone(),
            Some(sid_for_thread.clone()),
        );
        let tx_session_fail = tx_turn.clone();
        let sid_for_fail = sid_for_thread.clone();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard =
                pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
            let _turn_sink_guard = resume_sink_guard;
            let _current_turn_guard = current_turn_guard;
            let session_id = match require_turn_session_id(&turn_input) {
                Ok(session_id) => session_id,
                Err(reason) => {
                    let _ = tx_session_fail.send(UiEvent::for_session(
                        sid_for_fail,
                        UiEvent::StreamFailed(reason),
                    ));
                    return Ok(());
                }
            };
            let _in_flight_guard = TurnLoopInFlightGuard::enter(
                turn_loop_in_flight_for_thread,
                &session_id,
            );
            // O1-B：保留一份输入作重入续轮的基线（同 Ask 分支）。
            let reentry_input = turn_input.clone();
            let cmd = StartTurnStreamCommand {
                turn_id: turn_id_str,
                input: turn_input,
            };
            // run-bound：同 run 续跑；run 不可续 ⇒ Err（fail-closed，不新起轮次）。
            //
            // O1-B（2026-11-27）：与 Ask 续轮同构——改走 **checked** 入口拿本轮
            // 终态，审批决策后同样要把 goal 自动续轮重新接上（否则批准一次就把
            // 目标永久停在 active+Armed，桌面/ TUI 行为不一致）。
            match turn_control_plane.continue_approval_resume_turn_stream_checked(
                sink.as_ref(),
                &resume_run_for_turn,
                &cmd,
            ) {
                Ok(outcome) => {
                    resume_goal_rounds_after_host_answer(
                        &outcome,
                        &turn_control_plane,
                        &sink,
                        &reentry_input,
                        &session_id,
                        &cancel_for_rounds,
                        &current_turn_for_rounds,
                        &lease_for_rounds,
                    );
                    Ok(())
                }
                Err(error) => Err(error),
            }
        }));
        // 与 Ask 续轮同纪律：panic 或「无终态」的 Err 都必须补发终态，否则
        // `is_streaming` 永久为真，输入与排队派发彻底卡死。
        let failure = match outcome {
            Ok(Ok(())) => None,
            Ok(Err(error)) => {
                Some(format!("审批续轮未产出终态（run={resume_run_id}）: {error}"))
            }
            Err(payload) => Some(format!(
                "审批续轮线程 panic（run={resume_run_id}）: {}",
                panic_payload_message(payload.as_ref())
            )),
        };
        if let Some(reason) = failure {
            eprintln!(
                "[pony-tui] approval_resume_turn_failed: turn={turn_id_for_failure} reason={reason}"
            );
            let _ = tx_turn.send(UiEvent::for_session(sid_for_thread, UiEvent::StreamFailed(reason)));
        }
    });
    let mut turns = inflight_for_turn.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    turns.push(turn_thread);
    drop(turns);

    eprintln!(
        "[pony-tui] approval_resume_turn_started: run={} turn={} session={}",
        run_id, turn_id_for_log, ctx.state.session_id
    );
    ctx.dirty = true;
    KeyFlow::Fallthrough
}


/// 主会话空闲时自动唤醒新一轮 turn 消费后台子智能体/队友结算结果。
///
/// 不触碰用户输入框草稿、不进 `queued_user_messages`（不污染 `Alt+S` 排队面板），
/// 也不新增用户气泡；时间线已由调用方写入面向用户的 `MessageRole::System` 条目。
pub(super) fn dispatch_subagent_settlement_wakeup(
    ctx: &mut EventLoopCtx<'_>,
    prompt: String,
    display_label: String,
) {
    let prov_id = resolve_active_provider_id(&ctx.state)
        .unwrap_or_else(|| ctx.state.current_provider_id.clone());
    if prov_id.trim().is_empty() {
        ctx.state
            .set_status_notice("后台任务已完成，当前未选择模型提供商，请手动继续");
        return;
    }
    let has_api_key = {
        let registry = ctx.state.registry_store();
        let key_opt = registry.provider_api_key(Some(&prov_id));
        !key_opt.as_deref().unwrap_or("").trim().is_empty()
    };
    if !has_api_key {
        ctx.state
            .set_status_notice("后台任务已完成，未配置模型 API Key，请手动继续");
        return;
    }

    ctx.state.begin_turn_usage();
    ctx.state.status_notice = None;
    ctx.state.context_window_tokens = resolve_context_window_tokens(&ctx.state);
    // 清理上一轮可能遗留的挂起/续轮上下文，避免汇总轮触发审批挂起时继承旧指令。
    ctx.state.suspended_turn_context = None;
    ctx.state.pending_user_turn = None;
    ctx.state.resume_instruction = None;
    ctx.state.is_streaming = true;
    ctx.state.auto_scroll = true;
    ctx.state.status_text = "Thinking...".to_string();
    ctx.state.transition_runtime_mode(RuntimeMode::Connecting);
    ctx.state.turn_started_at = Some(std::time::Instant::now());

    let turn_id_str = format!("turn-subagent-wakeup-{}", uuid::Uuid::new_v4());
    let turn_id_for_failure = turn_id_str.clone();
    let active_sid = ctx.state.session_id.clone();
    let sink = Arc::new(TuiTurnSink::for_session(ctx.tx.clone(), active_sid.clone()));
    let turn_sink_guard =
        TuiTurnSinkGuard::new(&ctx.control_plane, &turn_id_str, Arc::clone(&sink));
    let turn_control_plane = Arc::clone(&ctx.control_plane);
    let current_turn_guard = crate::tui::runtime_bridge::CurrentTurnIdGuard::new(
        &ctx.current_turn_ids,
        &active_sid,
        turn_id_str.clone(),
    );
    ctx.state.stopping_turn_id = None;
    ctx.state.streaming_turn_id = Some(turn_id_str.clone());

    let mdl_id = ctx.state.model.clone();
    let mut turn_input = build_turn_input(&ctx.state, prompt, prov_id, mdl_id);
    turn_input.display_message = Some(display_label);

    let inflight_for_turn = Arc::clone(&ctx.inflight_turns);
    let turn_loop_in_flight_for_thread = Arc::clone(&ctx.turn_loop_in_flight);
    let tx_turn = ctx.tx.clone();
    let sid_for_thread = active_sid;
    let turn_thread = std::thread::spawn(move || {
        let _retry_observer = install_tui_retry_observer_for_session(
            tx_turn.clone(),
            Some(sid_for_thread.clone()),
        );
        let _phase_observer = install_tui_phase_observer_for_session(
            tx_turn.clone(),
            Some(sid_for_thread.clone()),
        );
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || -> Result<(), String> {
            let _guard = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
            let _turn_sink_guard = turn_sink_guard;
            let _current_turn_guard = current_turn_guard;
            let session_id = require_turn_session_id(&turn_input)?;
            let _in_flight_guard =
                TurnLoopInFlightGuard::enter(turn_loop_in_flight_for_thread, &session_id);
            let cmd = StartTurnStreamCommand {
                turn_id: turn_id_str,
                input: turn_input,
            };
            match turn_control_plane.start_turn_stream_checked(sink.as_ref(), cmd) {
                Ok(pony_agent_core::agent::control_plane::TurnStreamOutcome::Unknown) => {
                    Err("后台任务汇总轮次未产出终态事件".to_string())
                }
                Ok(_) => Ok(()),
                Err(error) => Err(error),
            }
        }));
        let failure = match outcome {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(format!("后台任务汇总轮次失败：{error}")),
            Err(payload) => Some(format!(
                "后台任务汇总轮次异常退出：{}",
                panic_payload_message(payload.as_ref())
            )),
        };
        if let Some(reason) = failure {
            eprintln!(
                "[pony-tui] subagent_wakeup_turn_failed: turn={turn_id_for_failure} reason={reason}"
            );
            let _ = tx_turn.send(UiEvent::for_session(sid_for_thread, UiEvent::StreamFailed(reason)));
        }
    });
    inflight_for_turn
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(turn_thread);
}

fn handle_stream_tool_result_event(ctx: &mut EventLoopCtx<'_>, res: &str) {
    ctx.state.add_or_update_tool_event(res, true);
    ctx.state.tool_activity.complete(res);
    ctx.state.transition_runtime_mode(RuntimeMode::Responding);
    ctx.mark_coalesced();
}
