//! Normal 模式下 Enter 提交与斜杠命令分发（从 `tui_event_loop` 机械外移）。

use std::fmt::Write as _;
use std::sync::Arc;

use crate::tui::{
    AVAILABLE_COMMANDS, ChatMessage, InteractionMode, MessageRole, ProviderItem,
    ProviderRegistryStore, QueueFeedbackChannel, RuntimeMode, SelectionReset,
    StartTurnStreamCommand, SuspendedTurnContext, TaskCenterTab, TurnLoopInFlightGuard,
    TuiTurnSink, TuiTurnSinkGuard, UiEvent, apply_archive_plan, apply_harness_mode_switch, apply_plan_mode_switch,
    apply_queue_feedback, archive_command_arg, build_turn_input, close_pending_request_overlay,
    first_round_stop_reason, gateway_display, goal_command, handle_approve_command, input_is_alias,
    install_tui_phase_observer_for_session, install_tui_retry_observer_for_session,
    is_agent_roster_command,
    match_command_token, model_items_for_provider, new_session_id, now_epoch_ms,
    open_or_toggle_task_center_tab, return_to_main_session, panic_payload_message, parse_command_input,
    mode_command_arg, perform_update_check, plan_command_arg, projection, protocol_label,
    push_queued_message, refresh_session_selector, report_goal_rounds_stopped,
    require_turn_session_id, resolve_active_provider_id, resolve_context_window_tokens, rewind,
    run_goal_rounds, spawn_model_discovery, sub_session_switch_blocked,
    sync_pending_control_request, tui_queue_log, unknown_command_notice, unknown_slash_command,
};

use super::{EventLoopCtx, KeyFlow};

pub(super) fn handle_normal_enter(ctx: &mut EventLoopCtx<'_>) -> KeyFlow {
// 行尾反斜杠 + Enter：换行（不给网关发送半句话）
if ctx.state.ends_with_uncollapsed_backslash() {
    ctx.state.backspace();
    ctx.state.insert_newline();
    return KeyFlow::ContinueLoop;
}
if ctx.state.accept_active_mention() { return KeyFlow::ContinueLoop; }
let match_cmds = ctx.state.matching_commands();
let selected_cmd = match_cmds
    .get(ctx.state.selected_command_index.min(match_cmds.len().saturating_sub(1)))
    .map(|(cmd, _)| *cmd);
// 已命中（首 token 口径）选中命令时不补全，直接进入分发判定。
if let Some(selected_cmd) = selected_cmd {
    if ctx.state.input_buffer.starts_with('/')
        && !ctx.state.input_buffer.ends_with(' ')
        && match_command_token(&ctx.state.input_buffer) != Some(selected_cmd)
    {
        ctx.state.set_input(selected_cmd);
        return KeyFlow::ContinueLoop;
    }
}
let (input, submitted_mentions) =
    trim_input_and_shift_mentions(&ctx.state.input_buffer, &ctx.state.mention_spans);
if input.is_empty() && try_load_selected_splash_session(ctx) { return KeyFlow::ContinueLoop; }
if !input.is_empty() {
    ctx.state.clear_input();
    ctx.state.selected_command_index = 0;
    // 契约 F-B：分发口径 = **整串**匹配（大小写不敏感）。
    // `/clear 这个需求怎么拆` 这类「命令 + 正文」不再被当成命令吞掉，
    // 而是整串作为普通消息发送给模型。
    if !input.trim().starts_with('/') && try_dispatch_teammate_mention_route(ctx, &input, &submitted_mentions) { return KeyFlow::ContinueLoop; }
    let known_command = parse_command_input(&input);

    // 契约 F-D：拼错的斜杠命令（`/cleer`、`/thikning`…）**不得**作为
    // 聊天消息发给模型。拦在命令分发最前，且把原文写回输入框，
    // 用户可就地改正后重发（提示走 SystemMessage 通道 + 状态行）。
    if let Some(unknown) = unknown_slash_command(&input) {
        restore_input_with_mentions(&mut ctx.state, &input, submitted_mentions);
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
        ctx.dirty = true;
        return KeyFlow::ContinueLoop;
    }

    // `/plan` 与 `/plan off`：真正的 Plan 模式开关（写/执行硬拦截）。
    // 与 `/goal`、`/archive` 同因允许带参数，故在**整串匹配**的
    // `known_command` 分发之前判定。
    if let Some(arg) = plan_command_arg(&input) {
        apply_plan_mode_switch(&mut ctx.state, &ctx.control_plane, &arg);
        let collab_projection = ctx.control_plane.collaboration_mode_get(&ctx.state.session_id);
        if let Some(mode_str) = collab_projection.get("mode").and_then(|v| v.as_str()) {
            if let Some(collab) = pony_agent_core::CollaborationMode::from_mode_or_legacy(mode_str)
            {
                ctx.state.set_permission_mode(collab.permission_profile());
            }
        }
        ctx.dirty = true;
        return KeyFlow::ContinueLoop;
    }

    if let Some(arg) = mode_command_arg(&input) {
        apply_harness_mode_switch(&mut ctx.state, &arg);
        ctx.dirty = true;
        return KeyFlow::ContinueLoop;
    }

    // C-6：`/goal` 允许带参数且在流式期可执行；解析/状态机在 core，
    // 宿主驱动（`create`/`resume` 自动起轮，`pause`/`clear`/`complete` 中止在飞轮次）
    // 由 `tui::goal_command::handle_goal_command_with_driver` 承担。
    if goal_command::handle_goal_command_with_driver(
        &mut ctx.state,
        &input,
        &ctx.control_plane,
        &ctx.tx,
        &ctx.goal_round_cancel,
        &ctx.current_turn_ids,
        &ctx.goal_round_loop_lease,
        &ctx.inflight_turns,
        &ctx.turn_loop_in_flight,
    ) {
        ctx.dirty = true;
        return KeyFlow::ContinueLoop;
    }

    // 契约 C5/C6：`/archive` 与 `/goal` 同因允许带参数（`/archive <id>`），
    // 故必须在**整串匹配**的 `known_command` 分发之前判定；执行路径与
    // Ctrl+X 共用 `apply_archive_plan`（同一裁决、同一回执，不复制逻辑）。
    if let Some(arg) = archive_command_arg(&input) {
        apply_archive_plan(
            &mut ctx.state,
            &ctx.control_plane,
            &ctx.goal_round_cancel,
            &ctx.turn_loop_in_flight,
            Some(arg.as_str()),
        );
        ctx.dirty = true;
        return KeyFlow::ContinueLoop;
    }

    if known_command == Some("/resume") {
        // A1：面板默认视图 = 隐藏归档 + 只看本区；每次打开都复位，避免跨会话粘滞。
        ctx.state.reset_session_selector_view();
        // 契约 C2/C3：取数收口 = `refresh_session_selector`
        // （工作区归属/归档标记/数据面计数 + 可见性过滤 + 输入序）。
        refresh_session_selector(
            &mut ctx.state,
            &ctx.control_plane,
            SelectionReset::Reset,
        );
        ctx.state.mode = InteractionMode::SelectingSession;
        return KeyFlow::ContinueLoop;
    }

    if known_command == Some("/provider") {
        let registry = ProviderRegistryStore::new();
        let view = registry.load_view();
        let items: Vec<ProviderItem> = view
            .providers
            .into_iter()
            .map(|p| ProviderItem {
                id: p.id,
                name: p.name,
                protocol: protocol_label(&p.protocol).to_string(),
                base_url: p.base_url,
            })
            .collect();
        ctx.state.open_provider_selector(items);
        return KeyFlow::ContinueLoop;
    }

    if known_command == Some("/models") {
        // wave-35b：cache-first + 始终后台刷新。
        // load_view 对空 models 会注入 default（config.rs:873-889），
        // 因此不能以「本地非空」判定免拉取：先开缓存面板，再无条件远程刷新。
        // wave-35c：统一用 resolve_active_provider_id 取 provider。
        let registry = ProviderRegistryStore::new();
        let view = registry.load_view();
        let current_prov = resolve_active_provider_id(&ctx.state)
            .and_then(|id| view.providers.iter().find(|p| p.id == id).cloned());

        match current_prov {
            Some(p) => {
                // 窗口徽标与声明来源随行携带（见 `model_items_for_provider`）。
                let items = model_items_for_provider(&registry, &p.id);
                ctx.state.open_model_selector(items);
                ctx.state.status_text = "正在拉取模型列表…".to_string();
                spawn_model_discovery(&ctx.state, &ctx.tx, &p.id);
            }
            None => {
                ctx.state.open_model_selector(Vec::new());
            }
        }
        return KeyFlow::ContinueLoop;
    }

    // 严格遵从 /quit 或 /exit 退出规范
    if known_command == Some("/quit") || input_is_alias(&input, "/exit") {
        return KeyFlow::ExitLoop;
    }
    // ADR 0113：`/rewind` 与「双击 Esc」共用同一入口（可发现路径）。
    if known_command == Some("/rewind") {
        rewind::open(&mut ctx.state, &ctx.control_plane);
        return KeyFlow::ContinueLoop;
    }
    // 本轮：`/settings` 显示偏好面板（面板类命令，流式期也允许打开）。
    if known_command == Some("/settings") {
        ctx.state.open_settings();
        return KeyFlow::ContinueLoop;
    }
    // 本轮：`/permission` 查看或修改工具权限级别。
    if known_command == Some("/permission")
        || input.trim().eq_ignore_ascii_case("/permission")
        || input.trim().to_ascii_lowercase().starts_with("/permission ")
    {
        return handle_permission_slash_command(ctx, &input);
    }
    // `/effort` 是 `/thinking` 的历史别名（不在命令表内，同样整串匹配）。
    if known_command == Some("/thinking")
        || input_is_alias(&input, "/effort")
    {
        ctx.state.open_reasoning_effort_selector();
        return KeyFlow::ContinueLoop;
    }
    // Layer 3：`/ask` 唤回暂存/超时降级的待答提问面板（同 Alt+A）。
    if known_command == Some("/ask") {
        crate::tui::recall_pending_ask_overlay(&mut ctx.state, &ctx.control_plane);
        ctx.dirty = true;
        return KeyFlow::ContinueLoop;
    }
    // `/approve`：宿主盖章入口（PA-141），无 Draft 时如实汇报。
    if known_command == Some("/approve") {
        handle_approve_command(&ctx.control_plane, &mut ctx.state);
        return KeyFlow::ContinueLoop;
    }
    if handle_drawer_or_main_slash_command(ctx, known_command, &input) {
        return KeyFlow::ContinueLoop;
    }
    if known_command == Some("/clear") {
        // 会话切换守卫：本轮（含 goal 续轮）在飞时不得清会话 ——
        // 否则旧轮会继续把正文与目标写进新会话（跨会话污染）。
        if sub_session_switch_blocked(&mut ctx.state, &ctx.turn_loop_in_flight) {
            ctx.dirty = true;
            return KeyFlow::ContinueLoop;
        }
        // 契约 P-2：/clear = 复位会话作用域 + 换新 session_id。
        // ADR 0074：旧会话的 Ask 面板不得跟到新会话（先收口再复位）。
        ctx.state.pending_request = None;
        close_pending_request_overlay(&mut ctx.state);
        // 跨会话隔离：旧会话的 goal 续轮必须停 —— 否则它会在这个
        // 全新的空会话里继续推进旧目标；新会话没有目标，无续轮可武装。
        // （刻意不 hydrate：`/clear` 保留当前 workspace 绑定，只换会话 id。）
        ctx.goal_round_cancel.cancel_for(&ctx.state.session_id);
        let fresh_session_id = new_session_id();
        ctx.goal_round_cancel.reset_for(&fresh_session_id);
        ctx.state.session_id = fresh_session_id;
        ctx.state.reset_session_scope();
        // PA-172 §5 R2（遗留 #4）：**仅此处**（显式 /clear）复位进程级
        // provider 冷却表 —— 清空 + `provider_cooldown_reset` 日志。
        //
        // 位置是契约（审查 A/BLOCKING-9）：**不得**挂进
        // `reset_session_scope` 函数体 —— 该函数另有 5 个会话切换调用点
        //（启动 resume / 队友切换 / 返回主会话 / 选择器 resume），那会把
        // 别会话正在冷却的 provider 重新点燃。
        let _cleared_cooldowns =
            pony_agent_core::agent::provider::reset_global_cooldowns();
        let _ = sync_pending_control_request(&mut ctx.state, &ctx.control_plane);
        // `/clear` 换新 session_id：协作模式按会话存储，不同步会让新会话退回默认「审批」，
        // 与状态条仍显示的当前模式分叉。这里静默落盘，不覆盖「上下文已清空」提示。
        super::sync_collaboration_mode(ctx, false);
        ctx.state.set_status_notice("上下文已清空");
        return KeyFlow::ContinueLoop;
    }
    if known_command == Some("/help") {
        let mut help = String::from("命令列表");
        for (cmd, desc) in AVAILABLE_COMMANDS {
            let _ = write!(help, "\n{cmd:<11}{desc}");
        }
        help.push_str(
            "\n/skill:<name> 显式调用本地技能（包含仅供人工调用的技能）",
        );
        // C18②：流式期可用性说明（旧文案让人以为生成中键盘全失效）。
        // 本轮：补 Ctrl+O（过程显示/隐藏），与 /settings 同字段。
        help.push_str(
            "\n流式期仍可输入 · Enter 排队（本轮结束后自动发送） · Ctrl+T/Ctrl+R 可用（Ctrl+M 同 Ctrl+R，需 kitty 协议终端） · Ctrl+O 过程显示/隐藏 · Shift+Tab / Ctrl+P 切换协作模式",
        );
        // W3b：子会话语境下的唯一逃逸/切换路径（徽标同文案）。
        help.push_str(
            "\n子智能体会话内：Ctrl+↑ 返回主会话 · Ctrl+←/→ 切换子智能体",
        );
        // Ctrl+H / Ctrl+G 覆盖层入口（同时是它们的可发现路径）。
        help.push_str(
            "\n输入框：Enter 发送 · Shift+Enter 换行（Alt+Enter / Ctrl+J 亦可） · ↑/↓ 跨行移动",
        );
        help.push_str("\nCtrl+H 快捷键帮助 · Ctrl+G 目标面板");
        // 契约 F-L：/cost 移除后网关需要可见入口；只展示剥离凭据后的
        // scheme://host[:port]/path（userinfo/query/fragment 全丢弃）。
        let gateway = gateway_display(&ctx.state.gateway_url);
        if !gateway.is_empty() {
            let _ = write!(help, "\n网关        {gateway}");
        }
        ctx.state.messages.push(ChatMessage {
            role: MessageRole::System,
            content: help,
            timestamp_ms: now_epoch_ms(),
        });
        return KeyFlow::ContinueLoop;
    }
    if known_command == Some("/compact") {
        // 契约 C-7：真实压缩（LLM 摘要）必须在后台线程执行，
        // 事件循环内不得同步阻塞；成功/失败均经 UiEvent 回主循环。
        ctx.state.status_text = "正在压缩上下文…".to_string();
        let cp = Arc::clone(&ctx.control_plane);
        let compact_target = ctx.state.session_id.clone();
        let tx_compact = ctx.tx.clone();
        std::thread::spawn(move || {
            let _guard = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
            let result = cp.compact_session(Some(compact_target.as_str()), true);
            let _ = tx_compact.send(UiEvent::CompactFinished { result });
        });
        return KeyFlow::ContinueLoop;
    }
    if known_command == Some("/title") {
        // 手动重新生成当前会话的 AI 标题：真实 LLM 调用在后台线程
        // 执行，事件循环不阻塞；成功/失败均经 UiEvent 回执。
        if ctx.state.is_streaming {
            ctx.state.set_status_notice("本轮结束后可用 /title");
            return KeyFlow::ContinueLoop;
        }
        ctx.state.status_text = "正在生成标题…".to_string();
        let cp = Arc::clone(&ctx.control_plane);
        let title_target = ctx.state.session_id.clone();
        let tx_title = ctx.tx.clone();
        std::thread::spawn(move || {
            let _guard = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
            let result = cp.generate_session_title(Some(title_target.as_str()));
            let _ = tx_title.send(UiEvent::SessionTitleFinished { result });
        });
        return KeyFlow::ContinueLoop;
    }
    if known_command == Some("/update") {
        ctx.state.status_text = "正在检查新版本…".to_string();
        let tx_update = ctx.tx.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let result = match rt {
                Ok(runtime) => runtime.block_on(perform_update_check()),
                Err(e) => Err(format!("异步运行时启动失败: {e}")),
            };
            let _ = tx_update.send(UiEvent::UpdateCheckFinished { result });
        });
        return KeyFlow::ContinueLoop;
    }

    // C2 最后一道闸：流式期**绝不**并发 spawn 第二个 turn。
    // 正常路径已在上面的裁决面把流式期 Enter 分流（Forward 只可能是
    // 面板/只读命令，它们在下方分支各自 continue），这里兜住任何漏网路径：
    // 退回「排队」而不是撕裂会话历史。
    if enqueue_if_streaming(ctx, &input) {
        return KeyFlow::ContinueLoop;
    }

    if block_enter_in_running_sub_session(ctx, &input) {
        return KeyFlow::ContinueLoop;
    }


    // 预先检查当前 provider 是否有 API key
    let prov_id = resolve_active_provider_id(&ctx.state)
        .unwrap_or_else(|| ctx.state.current_provider_id.clone());
    {
        let registry = ctx.state.registry_store();
        let key_opt = registry.provider_api_key(Some(&prov_id));
        if key_opt.as_deref().unwrap_or("").trim().is_empty() {
            let view = registry.load_view();
            let prov_cfg = view.providers.iter().find(|p| p.id == prov_id);
            let env_name = prov_cfg.map_or("API_KEY", |p| p.api_key_env_var.as_str());
            let prov_name = prov_cfg.map_or(prov_id.as_str(), |p| p.name.as_str());
            let err_msg = format!(
                "当前提供商 [{prov_name}] 未配置 API Key，请在 /provider 中配置或设置环境变量 [{env_name}]"
            );
            ctx.state.add_user_message(&input);
            // F-12（INV-5/A5）：提交失败（未进入流式态）⇒ 挂起上下文与
            // 未消费的提交登记一并作废，避免污染下一轮。
            ctx.state.suspended_turn_context = None;
            ctx.state.pending_user_turn = None;
            ctx.state.resume_instruction = None;
            ctx.state.messages.push(ChatMessage {
                role: MessageRole::System,
                content: err_msg,
                timestamp_ms: now_epoch_ms(),
            });
            // C24⑤：提交失败但非模态（未进入流式态）⇒ 必须清闩，
            // 否则时间窗内排队消息会被闩挡住、窗口过期前无人推进队列。
            ctx.queue_dispatch_deadline = None;
            // C26⑦：正文已被 add_user_message 消费/已落消息区，载荷清零，
            // 避免遗留快照在下一个派发周期被误判为「在飞」。
            ctx.queue_dispatch_payload = None;
            return KeyFlow::ContinueLoop;
        }
    }

    // /skill:<name> [extra prompt] 人类面调用手势（PLAN-20261111-02 Step 3）
    let (actual_prompt, turn_display) = if input.trim().starts_with("/skill:") {
        let trimmed = input.trim();
        let token = trimmed.split_whitespace().next().unwrap_or(trimmed);
        let skill_name = token.strip_prefix("/skill:").unwrap_or("").trim();
        let extra_prompt = trimmed.strip_prefix(token).unwrap_or("").trim();

        if skill_name.is_empty() {
            restore_input_with_mentions(&mut ctx.state, &input, submitted_mentions);
            apply_queue_feedback(
                &mut ctx.state,
                QueueFeedbackChannel::SystemMessage,
                "命令格式错误：请使用 /skill:<技能名> [额外需求说明]".to_string(),
            );
            ctx.queue_dispatch_deadline = None;
            ctx.queue_dispatch_payload = None;
            ctx.dirty = true;
            return KeyFlow::ContinueLoop;
        }

        let skill_opt = pony_agent_core::agent::skill_body::resolve_skill_by_name(&ctx.state.workspace, skill_name);
        let Some(skill) = skill_opt else {
            restore_input_with_mentions(&mut ctx.state, &input, submitted_mentions);
            apply_queue_feedback(
                &mut ctx.state,
                QueueFeedbackChannel::SystemMessage,
                format!("未找到技能「{skill_name}」· 请确认 SKILL.md 存在"),
            );
            ctx.queue_dispatch_deadline = None;
            ctx.queue_dispatch_payload = None;
            ctx.dirty = true;
            return KeyFlow::ContinueLoop;
        };

        if !skill.user_invocable {
            restore_input_with_mentions(&mut ctx.state, &input, submitted_mentions);
            apply_queue_feedback(
                &mut ctx.state,
                QueueFeedbackChannel::SystemMessage,
                format!("技能「{skill_name}」已配置为禁止人类直接调用（user-invocable: false）"),
            );
            ctx.queue_dispatch_deadline = None;
            ctx.queue_dispatch_payload = None;
            ctx.dirty = true;
            return KeyFlow::ContinueLoop;
        }

        let body = match pony_agent_core::agent::skill_body::load_skill_body_for_workspace(
            &skill,
            pony_agent_core::agent::skill_body::MAX_SKILL_BODY_BYTES,
            Some(&ctx.state.workspace),
        ) {
            Ok(b) => b,
            Err(e) => {
                restore_input_with_mentions(&mut ctx.state, &input, submitted_mentions);
                apply_queue_feedback(
                    &mut ctx.state,
                    QueueFeedbackChannel::SystemMessage,
                    format!("加载技能「{skill_name}」正文失败：{}", e.message()),
                );
                ctx.queue_dispatch_deadline = None;
                ctx.queue_dispatch_payload = None;
                ctx.dirty = true;
                return KeyFlow::ContinueLoop;
            }
        };

        // D5：正文块统一由 `render_skill_content` 渲染（与 runtime 手势、skill_load 同一形状）。
        // 外层 `[User invoked skill: …]` 前缀与提示语属本入口自持，不进统一面（避免破坏既有文案契约）。
        let canonical_body = pony_agent_core::agent::skill_body::render_skill_content(
            &skill.name,
            &body.content,
        );
        format_skill_injected_prompt(
            &skill.name,
            &canonical_body,
            &input,
            extra_prompt,
            &submitted_mentions,
            &ctx.state.workspace,
        )
    } else {
        crate::tui::mention::apply_file_mentions_to_prompt(&input, &submitted_mentions, &ctx.state.workspace)
    };

    // wave-39 R8：新一轮开始前清空本轮回执，并按当前
    // provider/model 解析上下文窗口（解析不到则回退默认值）。
    ctx.state.begin_turn_usage();
    // 契约 P-5：提交新消息即清空一次性提示（不再与新一轮进度抢状态区）。
    ctx.state.status_notice = None;
    ctx.state.context_window_tokens = resolve_context_window_tokens(&ctx.state);
    let bubble_text = crate::tui::mention::unescape_at_mentions(&input);
    ctx.state.add_user_message(&bubble_text);
    // F-12（INV-5）：用户新提交消息 ⇒ 旧挂起上下文作废，
    // 避免陈旧的「上一被挂起回合指令」污染下一轮续轮。
    ctx.state.suspended_turn_context = None;
    // C9：新一轮用户提交是新的意图真源，续轮留痕一并作废。
    ctx.state.resume_instruction = None;
    ctx.state.is_streaming = true;
    // C24②：提交成功 ⇒ 立即清单飞闩（此后由 is_streaming 兜住并发）。
    ctx.queue_dispatch_deadline = None;
    // C26⑦：正文已进入本轮，权威载荷使命结束。
    ctx.queue_dispatch_payload = None;
    ctx.state.auto_scroll = true; // 发送新消息时立即恢复自动贴底滚动
    ctx.state.status_text = "Thinking...".to_string();
    ctx.state.transition_runtime_mode(RuntimeMode::Connecting);
    ctx.state.turn_started_at = Some(std::time::Instant::now());

    let turn_id_str = format!("turn-{}", uuid::Uuid::new_v4());
    // F-12（B2）：登记本回合用户指令 + 轮次身份，供挂起时一次性认领
    //（**不**从 UI 气泡反查：goal 轮 / Ask 续轮 / 审批续轮都不产生
    // 用户气泡，反查会把更早某轮的旧指令贴成「挂起前指令」）。
    ctx.state.pending_user_turn = Some(SuspendedTurnContext {
        turn_id: turn_id_str.clone(),
        user_message: input.clone(),
    });
    let active_sid = ctx.state.session_id.clone();
    let sink = Arc::new(TuiTurnSink::for_session(ctx.tx.clone(), active_sid.clone()));
    let turn_sink_guard =
        TuiTurnSinkGuard::new(&ctx.control_plane, &turn_id_str, Arc::clone(&sink));
    let turn_control_plane = Arc::clone(&ctx.control_plane);
    // 先注册 sink，再向事件循环发布当前 turn id，闭合停止请求的时序窗口。
    let current_turn_guard = crate::tui::runtime_bridge::CurrentTurnIdGuard::new(
        &ctx.current_turn_ids,
        &active_sid,
        turn_id_str.clone(),
    );
    // wave-60 §C9：新一轮开始必须**清掉上一轮遗留的 stopping 态**，
    // 否则新轮会误显「正在停止…」并拦掉 Esc/Ctrl+C（旧轮终态早已收口）。
    ctx.state.stopping_turn_id = None;
    ctx.state.streaming_turn_id = Some(turn_id_str.clone());
    // 契约 F-G④：新一轮用户消息 = 新的取消周期，重置 Esc 令牌。
    ctx.goal_round_cancel.reset_for(&ctx.state.session_id);
    // PA-171 C1-T4：上一轮的「续轮停止」留痕已由上方
    // `begin_turn_usage()`（唯一复位点）清空，此处不再重复赋值。

    let mdl_id = ctx.state.model.clone();
    // wave-38 R1.4：唯一发送点改用 build_turn_input（携带
    // workspace_id / reasoning_effort / session_id）。
    // 在 spawn 前组装，避免把整个 TuiState move 进线程。
    let mut turn_input = build_turn_input(&ctx.state, actual_prompt, prov_id, mdl_id);
    turn_input.display_message = turn_display;
    // 契约 F-G：把取消令牌与 ctx.current_turn_id 句柄带进轮次线程，
    // 使 Esc 能取消「下一轮」并把 stop_turn 打到**当前**轮。
    let cancel_for_rounds = ctx.goal_round_cancel.clone();
    let current_turn_for_rounds = Arc::clone(&ctx.current_turn_ids);
    // PA-171 C1-T2：单循环所有权租约（同一时刻只允许一个续轮循环）。
    let lease_for_rounds = Arc::clone(&ctx.goal_round_loop_lease);

    let inflight_for_rounds = Arc::clone(&ctx.inflight_turns);
    // C10 / PA-172 §8 B3：把「轮次线程在飞注册表」带进线程，进入即插入
    // 本会话、线程体（首轮 + goal 续轮循环）结束时移除；panic 展开同样
    // 会移除（RAII）。
    let turn_loop_in_flight_for_thread = Arc::clone(&ctx.turn_loop_in_flight);
    // C11：轮次线程 panic 兜底 —— 轮次体（首轮 + goal 续轮循环）整体在
    // `catch_unwind` 内执行，panic 时补发 `StreamFailed` 终态，
    // 杜绝 `is_streaming` 永真导致输入/排队派发永久失效。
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
      // 会话缺失的可见上报需要 sender；克隆一份，避免内层 move 闭包
      // 抢走 outer 的 `tx_turn`（panic 兜底还要用它）。
      let tx_session_fail = tx_turn.clone();
      let sid_for_session_fail = sid_for_thread.clone();
      let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _guard = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
        // 首轮 guard 在主事件分支创建并 move 到这里；本轮调用返回即回收，
        // 不得跨 goal 续轮驻留。
        let initial_turn_sink_guard = turn_sink_guard;
        let _initial_current_turn_guard = current_turn_guard;
        // PA-172 §8 B3：**先**解析本线程所属会话，再 enter 在飞守卫
        //（旧实现 enter 在 session_id 计算之前 ⇒ 守卫不知道自己在哪个会话）。
        let session_id = match require_turn_session_id(&turn_input) {
            Ok(session_id) => session_id,
            Err(reason) => {
                let _ = tx_session_fail
                    .send(UiEvent::for_session(sid_for_session_fail, UiEvent::StreamFailed(reason)));
                return;
            }
        };
        let _in_flight_guard = TurnLoopInFlightGuard::enter(
            turn_loop_in_flight_for_thread,
            &session_id,
        );
        let cmd = StartTurnStreamCommand {
            turn_id: turn_id_str,
            input: turn_input.clone(),
        };
        // P0 状态边界：本入口（及下方 goal 自动续轮）都在**轮次线程内**直接
        // 开新 turn，绕过主循环派发点的 `begin_turn_usage()`。轮次状态复位
        // 因此由事件流承担——新 turn 的首个事件 `turn:started`（见
        // `TuiTurnSink::emit` → `UiEvent::TurnStarted`）在主循环复位
        // `live_metrics` 与 legacy `turn_usage`/`turn_cache_hit_tokens`，
        // 故上一轮快照不会泄漏到本轮，无需在此手工复位。
        //
        // PA-171 C1-T1「首轮门」：首轮也走检查版入口，**只有本轮真正
        // 成功收口**才进入自动续轮——一次上游 429 因此收敛为一次可见失败，
        // 而不是被续轮循环重放。
        let first_outcome = turn_control_plane
            .start_turn_stream_checked(sink.as_ref(), cmd);
        drop(initial_turn_sink_guard);

        // B193：首轮门未通过时**必须**给出可见停止原因。旧实现是裸
        // `return`：用户只看到「这一轮结束了」，不知道自动续轮从未启动，
        // 于是误判会话终止、手动发「继续」才发现还能推进。
        // `Err` = 该轮已执行但收口失败（无可用终态），与 `Unknown` 同口径。
        let first_stop = match &first_outcome {
            Ok(outcome) => first_round_stop_reason(outcome),
            Err(_) => {
                Some(pony_agent_core::agent::goal::GoalRoundStopReason::TurnUnclassified)
            }
        };
        if let Some(reason) = first_stop {
            // 失败轮不推进预算（C2）；这里只回读快照供日志字段，不写盘。
            // 连续失败计数保持 0：首轮从未进入续轮循环，不得冒充「连跑 N 轮」。
            let (rounds_started, max_rounds) =
                pony_agent_core::agent::goal::active_goal_for_session(
                    &session_id,
                )
                .map_or((0, 0), |goal| (goal.rounds_started, goal.max_goal_rounds));
            report_goal_rounds_stopped(
                sink.as_ref(),
                &session_id,
                reason,
                0,
                rounds_started,
                max_rounds,
            );
            return;
        }

        // 契约 F-G①/F-G3（ADR 0092）+ PA-171 C1/C2：Esc / 连续失败 /
        // 轮次预算 / 待作答宿主请求，任一即停止续轮（并回写可见原因）。
        let _ = run_goal_rounds(
            &turn_control_plane,
            &sink,
            &turn_input,
            &session_id,
            &cancel_for_rounds,
            &current_turn_for_rounds,
            &lease_for_rounds,
        );

      }));
      if let Err(payload) = outcome {
          // panic 也是「终态」：必须让事件循环退出流式态（C11）。
          let _ = tx_turn.send(UiEvent::for_session(
              sid_for_thread,
              UiEvent::StreamFailed(format!(
                  "轮次线程 panic: {}",
                  panic_payload_message(payload.as_ref())
              )),
          ));
      }
    });
    // MutexGuard 必须在 turn_thread 移入前释放：临时量绑定后显式 drop。
    let turns = inflight_for_rounds
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut turns = turns;
    turns.push(turn_thread);
    drop(turns);
}
    KeyFlow::Fallthrough
}

fn try_load_selected_splash_session(ctx: &mut EventLoopCtx<'_>) -> bool {
    let Some(chosen_id) = crate::tui::splash::selected_splash_recent_session_id(&ctx.state) else {
        return false;
    };
    if sub_session_switch_blocked(&mut ctx.state, &ctx.turn_loop_in_flight) {
        return true;
    }
    let previous_workspace_id = ctx.state.active_workspace_id.clone();
    ctx.state.splash_recent_selected = None;
    crate::tui::switch_session_scope(
        &mut ctx.state,
        &ctx.control_plane,
        &chosen_id,
        &ctx.goal_round_cancel,
    );
    ctx.state.mode = InteractionMode::Normal;
    let _ = sync_pending_control_request(&mut ctx.state, &ctx.control_plane);
    if previous_workspace_id != ctx.state.active_workspace_id {
        let new_workspace_id = ctx.state.active_workspace_id.clone();
        let label = new_workspace_id.as_deref().map(|id| {
            crate::tui::workspace_display_label(&ctx.control_plane.list_workspaces(), id)
        });
        let root_path = ctx.state.workspace.display().to_string();
        if let Some(notice) = crate::tui::resume_list::workspace_switch_notice(
            previous_workspace_id.as_deref(),
            new_workspace_id.as_deref(),
            label.as_deref(),
            &root_path,
        ) {
            ctx.state.set_status_notice(notice);
        }
    }
    ctx.dirty = true;
    true
}

fn handle_drawer_or_main_slash_command(
    ctx: &mut EventLoopCtx<'_>,
    known_command: Option<&str>,
    input: &str,
) -> bool {
    if known_command == Some("/panel") {
        projection::sync_drawer_sources(&mut ctx.state, &ctx.control_plane);
        ctx.state.toggle_task_center();
        return true;
    }
    if known_command == Some("/tasks") {
        open_or_toggle_task_center_tab(&mut ctx.state, &ctx.control_plane, TaskCenterTab::Tasks);
        return true;
    }
    if matches!(known_command, Some(cmd) if is_agent_roster_command(cmd)) {
        open_or_toggle_task_center_tab(&mut ctx.state, &ctx.control_plane, TaskCenterTab::Agents);
        return true;
    }
    if known_command == Some("/main") || input_is_alias(input, "/back") {
        if return_to_main_session(
            &mut ctx.state,
            &ctx.control_plane,
            &ctx.goal_round_cancel,
            &ctx.turn_loop_in_flight,
        ) {
            ctx.state.close_task_center();
        }
        ctx.dirty = true;
        return true;
    }
    false
}

/// 后台运行/待审批子智能体视口下拦截普通提交；若存在跨会话排队载荷则回队到来源会话。
fn block_enter_in_running_sub_session(ctx: &mut EventLoopCtx<'_>, input: &str) -> bool {
    if !crate::tui::runtime_bridge::active_sub_session_is_background_running(&ctx.state) {
        return false;
    }
    if let Some((origin_sid, payload)) = ctx.queue_dispatch_payload.take() {
        if origin_sid == ctx.state.session_id {
            ctx.state.set_input(input);
        } else {
            super::requeue_for_session(&mut ctx.state, &origin_sid, payload);
        }
    } else {
        ctx.state.set_input(input);
    }
    ctx.state
        .set_status_notice("该子智能体正在后台运行中，暂不可发送新消息");
    ctx.queue_dispatch_deadline = None;
    ctx.dirty = true;
    true
}

/// C2 兜底闸：流式期将漏网普通提交转入排队，不并发 spawn 第二个 turn。
fn enqueue_if_streaming(ctx: &mut EventLoopCtx<'_>, input: &str) -> bool {
    if !ctx.state.is_streaming {
        return false;
    }
    if push_queued_message(&mut ctx.state.queued_user_messages, input) {
        ctx.state.set_status_notice(format!(
            "已排队 {} 条 · 本轮结束后自动发送",
            ctx.state.queued_count()
        ));
    } else {
        ctx.state
            .set_status_notice("本轮仍在进行中 · 该消息未排队，请稍后重试");
    }
    ctx.queue_dispatch_payload = None;
    ctx.queue_dispatch_deadline = None;
    ctx.dirty = true;
    true
}

fn try_dispatch_teammate_mention_route(
    ctx: &mut EventLoopCtx<'_>,
    input: &str,
    submitted_mentions: &[crate::tui::mention::MentionSpan],
) -> bool {
    if !dispatch_teammate_mention_route_for_state(&mut ctx.state, input, submitted_mentions) {
        return false;
    }
    ctx.queue_dispatch_deadline = None;
    ctx.queue_dispatch_payload = None;
    ctx.dirty = true;
    true
}

/// 统一的 `@队友`（支持多目标与 `<referenced_files>` 附带）提交路由核心，
/// 替代旧 `bots::interaction::try_dispatch_teammate_mention` 的抢先消费。
pub(crate) fn dispatch_teammate_mention_route_for_state(
    state: &mut crate::tui::state::TuiState,
    input: &str,
    submitted_mentions: &[crate::tui::mention::MentionSpan],
) -> bool {
    dispatch_teammate_mention_route_with_sender(
        state,
        input,
        submitted_mentions,
        |st, args, host_sid| {
            st.with_team_registry(|| {
                pony_agent_core::agent::orchestration::send_message_in_workspace_for_host(
                    args,
                    Some(&st.workspace),
                    Some(host_sid),
                )
            })
            .map(|_| ())
        },
    )
}

pub(crate) fn dispatch_teammate_mention_route_with_sender<F>(
    state: &mut crate::tui::state::TuiState,
    input: &str,
    submitted_mentions: &[crate::tui::mention::MentionSpan],
    mut send_fn: F,
) -> bool
where
    F: FnMut(
        &crate::tui::state::TuiState,
        pony_agent_core::agent::orchestration::SendMessageArgs,
        &str,
    ) -> Result<(), String>,
{
    if let Some(target) = crate::tui::bots::interaction::parse_bare_teammate_mention(input, state) {
        state.set_input(&format!("@{target} "));
        state.bots.mention_picker = None;
        state.mention_popup.clear();
        state.set_status_notice(format!("请在 @{target} 后输入要发送的内容"));
        return true;
    }
    let active_targets: Vec<String> = state
        .active_mention_teammates()
        .into_iter()
        .map(|t| t.target)
        .collect();
    if active_targets.is_empty() {
        return false;
    }
    let resolved = crate::tui::mention::resolve_submission_mentions(
        input,
        submitted_mentions,
        &active_targets,
        &state.workspace,
    );
    if resolved.route_targets.is_empty() {
        return false;
    }
    let routed_body = crate::tui::mention::format_teammate_routed_body(&resolved);
    if routed_body.trim().is_empty() && resolved.file_refs.is_empty() {
        if let Some(target) = resolved.route_targets.first() {
            state.set_input(&format!("@{target} "));
            state.bots.mention_picker = None;
            state.mention_popup.clear();
            state.set_status_notice(format!("请在 @{target} 后输入要发送的内容"));
            return true;
        }
    }

    let host_sid = crate::tui::projection::effective_host_session_id(state).to_string();
    if host_sid.trim().is_empty() {
        return false;
    }
    state.clear_input();
    state.selected_command_index = 0;
    state.bots.mention_picker = None;
    state.mention_popup.clear();
    state.status_notice = None;
    state.add_user_message(&resolved.bubble_text);
    state.suspended_turn_context = None;
    state.pending_user_turn = None;
    state.resume_instruction = None;
    state.auto_scroll = true;

    let mut delivered = Vec::new();
    let mut errors = Vec::new();
    for target in &resolved.route_targets {
        let args = pony_agent_core::agent::orchestration::SendMessageArgs {
            target: target.clone(),
            message: routed_body.clone(),
            mode: Some(pony_agent_core::agent::orchestration::MessageDeliveryMode::Steer),
        };
        match send_fn(state, args, &host_sid) {
            Ok(()) => delivered.push(format!("@{target}")),
            Err(err) => errors.push(format!("@{target}: {err}")),
        }
    }
    if !delivered.is_empty() {
        state.refresh_agent_roster();
    }

    let mut parts = Vec::new();
    if !delivered.is_empty() {
        let file_note = if resolved.file_refs.is_empty() {
            String::new()
        } else {
            format!("（附 {} 个文件引用）", resolved.file_refs.len())
        };
        parts.push(format!("已路由给 {}{}", delivered.join("、"), file_note));
    }
    if !errors.is_empty() {
        parts.push(format!("投递失败：{}", errors.join("；")));
    }
    state.messages.push(ChatMessage {
        role: MessageRole::System,
        content: parts.join(" · "),
        timestamp_ms: now_epoch_ms(),
    });
    true
}

fn apply_skill_extra_mentions(
    full_input: &str,
    extra_prompt: &str,
    submitted_mentions: &[crate::tui::mention::MentionSpan],
    workspace_root: &std::path::Path,
) -> (String, Option<String>) {
    let offset_chars = if extra_prompt.is_empty() {
        full_input.chars().count()
    } else {
        let trimmed = full_input.trim();
        let leading_ws_chars = full_input.chars().count().saturating_sub(full_input.trim_start().chars().count());
        let extra_bytes_offset = trimmed
            .len()
            .saturating_sub(extra_prompt.len());
        leading_ws_chars + trimmed[..extra_bytes_offset].chars().count()
    };
    let shifted: Vec<crate::tui::mention::MentionSpan> = submitted_mentions
        .iter()
        .filter(|s| s.start_char >= offset_chars)
        .cloned()
        .map(|mut s| {
            s.start_char -= offset_chars;
            s.end_char -= offset_chars;
            s
        })
        .collect();
    crate::tui::mention::apply_file_mentions_to_prompt(extra_prompt, &shifted, workspace_root)
}

fn restore_input_with_mentions(
    state: &mut crate::tui::state::TuiState,
    input: &str,
    mentions: Vec<crate::tui::mention::MentionSpan>,
) {
    state.set_input(input);
    state.mention_spans = mentions;
}

fn format_skill_injected_prompt(
    skill_name: &str,
    canonical_body: &str,
    input: &str,
    extra_prompt: &str,
    submitted_mentions: &[crate::tui::mention::MentionSpan],
    workspace_root: &std::path::Path,
) -> (String, Option<String>) {
    let (extra_with_refs, _) = apply_skill_extra_mentions(input, extra_prompt, submitted_mentions, workspace_root);
    let injected = if extra_with_refs.is_empty() {
        format!("[User invoked skill: {skill_name}]\n{canonical_body}\n\n请严格遵循上述技能规范执行。")
    } else {
        format!("[User invoked skill: {skill_name}]\n{canonical_body}\n\n{extra_with_refs}")
    };
    (injected, Some(crate::tui::mention::unescape_at_mentions(input)))
}

/// 在裁剪首尾空白的同时，同步平移并裁剪 `MentionSpan` 字符偏移，
/// 保证裁剪后的输入文本与 `submitted_mentions` 共享同一 0-based 字符坐标系。
pub(crate) fn trim_input_and_shift_mentions(
    raw_input: &str,
    mentions: &[crate::tui::mention::MentionSpan],
) -> (String, Vec<crate::tui::mention::MentionSpan>) {
    let leading_ws_chars = raw_input
        .chars()
        .count()
        .saturating_sub(raw_input.trim_start().chars().count());
    let trimmed = raw_input.trim().to_string();
    let trimmed_chars = trimmed.chars().count();
    let max_raw_end = leading_ws_chars.saturating_add(trimmed_chars);
    let shifted = mentions
        .iter()
        .filter(|span| span.start_char >= leading_ws_chars && span.end_char <= max_raw_end)
        .cloned()
        .map(|mut span| {
            span.start_char -= leading_ws_chars;
            span.end_char -= leading_ws_chars;
            span
        })
        .collect();
    (trimmed, shifted)
}

fn handle_permission_slash_command(ctx: &mut EventLoopCtx<'_>, input: &str) -> KeyFlow {
    let trimmed = input.trim();
    let arg = trimmed
        .get("/permission".len()..)
        .map_or("", str::trim);
    if arg.is_empty() {
        ctx.state.rotate_permission_mode();
    } else if let Some(collab) = pony_agent_core::CollaborationMode::from_mode_or_legacy(arg) {
        ctx.state.set_permission_mode(collab.permission_profile());
    } else {
        ctx.state.set_status_notice("无效的模式参数（可选：standard 审批 | auto 自动 | plan 规划）");
        ctx.dirty = true;
        return KeyFlow::ContinueLoop;
    }
    super::sync_and_announce_collaboration_mode(ctx);
    ctx.dirty = true;
    KeyFlow::ContinueLoop
}
