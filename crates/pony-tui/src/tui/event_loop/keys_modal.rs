//! 模态面板与覆盖层按键状态机（从 `tui_event_loop` 机械外移）。

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::tui::{
    AddingProviderStep, ArchiveToggle, AskSubmitVerdict, ChatMessage, InteractionMode, MessageRole,
    NextQuestion, PermissionChoice, ProviderRegistryStore, SelectionReset,
    UiEvent, apply_approval_decision, apply_model_panel_shortcut, apply_model_panel_tier_cycle, ask_answer_values,
    ask_selected_index, ask_submit_verdict, dispatch_approval_resume, enter_teammate_session,
    highlighted_session_id, model_items_for_provider, now_epoch_ms, persist_tui_preferences,
    plan_mode_consumes_key, refresh_session_selector, report_control_request_error,
    resolve_active_provider_id, resume_list, return_to_main_session, rewind,
    snapshot_contains_request, spawn_model_discovery, sub_session_switch_blocked,
    PlanReviewAction, plan_review_answer_json, submit_ask_answer_json, submit_ask_answers, switch_session_scope, sync_pending_control_request, toggle_archived_session,
    workspace_display_label,
};

use super::{EventLoopCtx, KeyFlow};

pub(super) fn handle_modal_key(ctx: &mut EventLoopCtx<'_>, key: KeyEvent) -> KeyFlow {
if ctx.state.mode == InteractionMode::SelectingSession {
    match key.code {
        KeyCode::Esc => {
            ctx.state.cancel_session_selector();
        }
        KeyCode::Up => {
            ctx.state.prev_session();
        }
        KeyCode::Down => {
            ctx.state.next_session();
        }
        // 契约 C6：面板内 `a` 切换「显示归档」，切换后**重新拉取**列表
        // （可见面由 C2 重新计算；选中索引在 `refresh_session_selector` 里 clamp）。
        KeyCode::Char('a' | 'A') => {
            ctx.state.show_archived_sessions = !ctx.state.show_archived_sessions;
            refresh_session_selector(
                &mut ctx.state,
                &ctx.control_plane,
                SelectionReset::Keep,
            );
            ctx.state.set_status_notice(if ctx.state.show_archived_sessions {
                "已显示归档会话"
            } else {
                "已隐藏归档会话"
            });
        }
        // 契约 C6/C7：面板内 `w` 切换「全部工作区 / 仅本区」，切换后**重新取数**并复位选中
        // （作用域变了，旧索引指向的行可能已不存在）。
        KeyCode::Char('w' | 'W') if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
            ctx.state.show_all_workspace_sessions = !ctx.state.show_all_workspace_sessions;
            refresh_session_selector(
                &mut ctx.state,
                &ctx.control_plane,
                SelectionReset::Reset,
            );
            ctx.state.set_status_notice(if ctx.state.show_all_workspace_sessions {
                "已显示全部工作区的会话"
            } else {
                "仅显示当前工作区的会话"
            });
        }
        // 契约 C6 + 裁决 R6：面板内 `d` 归档高亮行 / `u` 取消归档高亮行；
        // 只对**非当前会话行**生效（当前会话走 `/archive` 或 Ctrl+X），
        // 失败如实报错，成功后刷新列表并 clamp 选中索引。
        KeyCode::Char('d' | 'D') => {
            toggle_archived_session(
                &mut ctx.state,
                &ctx.control_plane,
                ArchiveToggle::Archive,
            );
        }
        KeyCode::Char('u' | 'U') => {
            toggle_archived_session(
                &mut ctx.state,
                &ctx.control_plane,
                ArchiveToggle::Unarchive,
            );
        }
        KeyCode::Enter => {
            // 裁决 R4：索引空间只有一个（`session_list` = C2 过滤后的视图），
            // Enter 前再 clamp 一次，防 `a`/`d`/`u` 刷新后留下的陈旧索引越界。
            if let Some(chosen_id) = highlighted_session_id(&mut ctx.state) {
                // 会话切换守卫：旧会话本轮（含 goal 续轮）在飞时切走，会让旧轮
                // 继续把正文吐进新会话 ⇒ 先拦下，等人停。
                if sub_session_switch_blocked(&mut ctx.state, &ctx.turn_loop_in_flight) {
                    return KeyFlow::ContinueLoop;
                }
                // 契约 C4：跨区提示必须**事实驱动** —— 记下切换前归属，
                // 切换 + hydrate 之后再比较；绝不在 hydrate 前预测目标工作区。
                let previous_workspace_id = ctx.state.active_workspace_id.clone();
                // 契约 P-2：/resume 先复位会话作用域，再装载目标会话快照
                // （否则上一个会话的用量/计划/目标/待决请求会串到新会话）。
                // 统一收口同时负责：停旧会话续轮 + 装载目标会话的 goal 横幅
                //（旧实现要等下一轮 `StreamCompleted` 才回读 ⇒ 目标凭空出现并续跑）。
                switch_session_scope(
                    &mut ctx.state,
                    &ctx.control_plane,
                    &chosen_id,
                    &ctx.goal_round_cancel,
                );
                ctx.state.mode = InteractionMode::Normal;
                // 契约 §6.2：`/resume` 切到目标会话后立刻重建未决 Ask 面板
                // （旧会话的面板在此一并收口，同一 request_id 只留一个面板）。
                let _ = sync_pending_control_request(&mut ctx.state, &ctx.control_plane);
                if previous_workspace_id != ctx.state.active_workspace_id {
                    let new_workspace_id = ctx.state.active_workspace_id.clone();
                    let label = new_workspace_id.as_deref().map(|id| {
                        workspace_display_label(
                            &ctx.control_plane.list_workspaces(),
                            id,
                        )
                    });
                    let root_path = ctx.state.workspace.display().to_string();
                    if let Some(notice) = resume_list::workspace_switch_notice(
                        previous_workspace_id.as_deref(),
                        new_workspace_id.as_deref(),
                        label.as_deref(),
                        &root_path,
                    ) {
                        ctx.state.set_status_notice(notice);
                    }
                }
            } else {
                ctx.state.cancel_session_selector();
            }
        }
        _ => {}
    }
    return KeyFlow::ContinueLoop;
}

// 1b. Provider 选择弹窗模式下的按键处理
if ctx.state.mode == InteractionMode::SelectingProvider {
    match key.code {
        KeyCode::Esc => {
            ctx.state.cancel_provider_selector();
        }
        KeyCode::Char('a' | 'A' | '+') => {
            ctx.state.start_add_provider();
        }
        KeyCode::Char('d' | 'D') | KeyCode::Delete => {
            match ctx.state.delete_current_provider() {
                Ok(msg) => {
                    ctx.state.set_status_notice(msg.clone());
                    ctx.state.messages.push(ChatMessage {
                        role: MessageRole::System,
                        content: msg,
                        timestamp_ms: now_epoch_ms(),
                    });
                }
                Err(err) => {
                    ctx.state.set_status_notice(err);
                }
            }
        }
        KeyCode::Up => {
            ctx.state.prev_provider();
        }
        KeyCode::Down => {
            ctx.state.next_provider();
        }
        KeyCode::Enter => {
            if let Some(selected) = ctx.state.select_current_provider() {
                ctx.state.messages.push(ChatMessage {
                    role: MessageRole::System,
                    content: format!("已切换提供商为: {}", selected.name),
                    timestamp_ms: now_epoch_ms(),
                });
                // 二级联动：自动打开该 provider 的 model 选择菜单
                let registry = ctx.state.registry_store();
                let view = registry.load_view();
                let current_prov = view.providers.iter().find(|p| p.id == selected.id).cloned();
                if let Some(p) = current_prov {
                    // 窗口徽标与声明来源随行携带（列表构建时一次读盘，
                    // 渲染期不再访问文件系统）：见 `model_items_for_provider`。
                    let items = model_items_for_provider(&registry, &p.id);
                    ctx.state.open_model_selector(items);
                    ctx.state.status_text = "正在拉取模型列表…".to_string();
                    spawn_model_discovery(&ctx.state, &ctx.tx, &p.id);
                } else {
                    ctx.state.open_model_selector(Vec::new());
                }
            } else {
                ctx.state.mode = InteractionMode::Normal;
            }
        }
        _ => {}
    }
    return KeyFlow::ContinueLoop;
}

// 1c. Model 选择弹窗模式下的按键处理
// 1c0. 上下文窗口编辑器（`/models` 面板内 `e` 打开）：
// 模态吸收全部按键，绝不漏进 Composer（否则数字会被当成用户消息发出去）。
if ctx.state.mode == InteractionMode::EditingModelWindow {
    if ctx.state.handle_model_window_editor_key(&key) {
        ctx.dirty = true;
    }
    return KeyFlow::ContinueLoop;
}

if ctx.state.mode == InteractionMode::SelectingModel {
    // Ctrl+D（设默认）/ Ctrl+F（切换优选）是「写盘」动作，走独立可测函数。
    let registry_store = ctx.state.registry_store();
    if apply_model_panel_shortcut(
        &mut ctx.state,
        &key,
        &registry_store,
    ) {
        ctx.dirty = true;
        return KeyFlow::ContinueLoop;
    }
    match key.code {
        KeyCode::Esc => {
            ctx.state.cancel_model_selector();
        }
        KeyCode::Tab => {
            ctx.state.cycle_model_panel_filter();
            ctx.dirty = true;
        }
        KeyCode::Char('t' | 'T')
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            apply_model_panel_tier_cycle(&mut ctx.state, &registry_store);
            ctx.dirty = true;
        }
        KeyCode::Up => {
            ctx.state.prev_model();
        }
        KeyCode::Down => {
            ctx.state.next_model();
        }
        KeyCode::Enter => {
            if ctx.state.select_current_model().is_some() {
                let display_model = ctx.state.resolve_model_display_label(&ctx.state.model);
                ctx.state.messages.push(ChatMessage {
                    role: MessageRole::System,
                    content: format!("已切换模型为: {display_model}"),
                    timestamp_ms: now_epoch_ms(),
                });
            }
        }
        // wave-35b：面板内 `r`/`R` 对当前 provider 无条件重新远程拉取
        //（线程化，面板保持；不受 is_streaming 影响——分支先于流式守卫）。
        // 完成后由 ModelsDiscovered 处理器刷新 model_list 与选中项。
        KeyCode::Char('r' | 'R') if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
            let prov_id = resolve_active_provider_id(&ctx.state)
                .unwrap_or_else(|| ctx.state.current_provider_id.clone());
            ctx.state.status_text = "正在拉取模型列表…".to_string();
            spawn_model_discovery(&ctx.state, &ctx.tx, &prov_id);
        }
        // 逐模型编辑（别名/上下文窗口/多模态/最大输出/等级/备注）：面板内唯一能写 providers.json 的入口。
        // 保存走 `agent::model_window` 的**定点写入**（只改改动字段，
        // 未声明的模型保持未声明），不走 `save_view` 整份重写。
        KeyCode::Char('e' | 'E')
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            if let Err(error) = ctx.state.open_model_window_editor() {
                ctx.state.set_status_notice(error);
            }
        }
        _ => {}
    }
    return KeyFlow::ContinueLoop;
}

// 1c2. ReasoningEffort 选择弹窗模式下的按键处理
if ctx.state.mode == InteractionMode::SelectingReasoningEffort {
    handle_reasoning_effort_key(ctx, key);
    return KeyFlow::ContinueLoop;
}

// 1c3. Settings 显示偏好面板（本轮）：↑↓ 选择 · Space/Enter 切换 · Esc 关闭。
// 按键分支统一收敛到 `handle_settings_key`（唯一入口，面板态吸收所有按键 ⇒
// 字符键不会漏进 Composer）；返回 `Some` 才落盘，状态机层保持纯内存（契约 C8）。
if ctx.state.mode == InteractionMode::Settings {
    if let Some((key_name, _)) = ctx.state.handle_settings_key(key.code) {
        persist_tui_preferences(&ctx.state);
        // 「默认权限模式」是协作模式的真源：切换后必须同点同步控制面，否则内核自治轴/规划态
        // 与 UI 分叉（此前只有 Ctrl+P / `/permission` 两条路径同步过）。
        if key_name == "default_permission_mode" {
            super::sync_collaboration_mode(ctx, false);
        }
    }
    return KeyFlow::ContinueLoop;
}

// 1c4. Ctrl+G / Ctrl+H 覆盖层：Esc 或再按同键关闭，其余键一律吞掉
// （不得漏进 Composer：否则覆盖层态输入会污染草稿）。
if matches!(
    ctx.state.mode,
    InteractionMode::GoalDetail | InteractionMode::ShortcutsHelp
) {
    if key.code == KeyCode::Esc {
        ctx.state.mode = InteractionMode::Normal;
        ctx.dirty = true;
    }
    return KeyFlow::ContinueLoop;
}

if ctx.state.mode == InteractionMode::JobDetail {
    handle_job_detail_key(ctx, key);
    return KeyFlow::ContinueLoop;
}

// 1d. AddingProvider 模式下的按键处理
if ctx.state.mode == InteractionMode::AddingProvider {
    match key.code {
        KeyCode::Esc => {
            ctx.state.cancel_add_provider();
        }
        KeyCode::Backspace => {
            ctx.state.backspace();
        }
        KeyCode::Char(c) => {
            ctx.state.insert_char(c);
        }
        KeyCode::Enter => {
            let input_val = ctx.state.input_buffer.trim().to_string();
            ctx.state.add_provider_input(&input_val);
            ctx.state.clear_input();

            match ctx.state.advance_add_provider_step() {
                Ok(()) => {
                    ctx.state.status_text.clear();
                    if ctx.state.add_provider_step == AddingProviderStep::Commit {
                        if let Some(payload) = ctx.state.finalize_add_provider() {
                            // 持久化落地保存至 ProviderRegistryStore
                            let registry = ProviderRegistryStore::new();
                            let mut view = registry.load_view();
                            let new_id = payload.id.clone();
                            let new_name = payload.name.clone();

                            let config_view = pony_agent_core::agent::config::ProviderConfigView {
                                id: new_id.clone(),
                                name: new_name.clone(),
                                protocol: pony_agent_core::agent::provider::ProviderProtocol::OpenAiCompletions,
                                base_url: payload.base_url.clone(),
                                auth_type: pony_agent_core::agent::provider::ProviderAuthType::Auto,
                                api_key_env_var: format!("{}_API_KEY", new_id.to_uppercase().replace('-', "_")),
                                api_key_value: payload.api_key.clone().unwrap_or_default(),
                                api_key_present: payload.api_key.is_some(),
                                supported_protocols: vec![pony_agent_core::agent::provider::ProviderProtocol::OpenAiCompletions],
                                endpoints: vec![],
                                models: vec![],
                                selected_model_id: None,
                            };
                            view.providers.push(config_view);
                            view.selected_provider_id = Some(new_id.clone());

                            match registry.save_view(view) {
                                Ok(_) => {
                                    ctx.state.current_provider_id.clone_from(&new_id);
                                    ctx.state.messages.push(ChatMessage {
                                        role: MessageRole::System,
                                        content: format!("成功添加并切换至新提供商: {new_name} ({new_id})"),
                                        timestamp_ms: now_epoch_ms(),
                                    });
                                    ctx.state.status_text = format!("Added provider {new_name}");
                                }
                                Err(e) => {
                                    ctx.state.messages.push(ChatMessage {
                                        role: MessageRole::System,
                                        content: format!("保存提供商失败: {e}"),
                                        timestamp_ms: now_epoch_ms(),
                                    });
                                }
                            }
                        }
                    }
                }
                Err(err) => {
                    ctx.state.status_text = err.to_string();
                }
            }
        }
        _ => {}
    }
    return KeyFlow::ContinueLoop;
}

// 1e. PermissionApproval 权限审批弹窗按键处理
//
// 契约 C1（K2）：模态内选项轮转只认裸 `Tab` / `Down` / `Up`；`BackTab` 与 kitty 上报的
// `Tab+SHIFT` 交由全局协作模式轮转分支消费（`should_handle_global_permission_shortcut`），
// 所以这里的 Tab 分支必须排除 SHIFT，模态分支也不再处理 BackTab。
if ctx.state.mode == InteractionMode::PermissionApproval {
    match key.code {
        KeyCode::Esc | KeyCode::Char('n' | 'N') => {
            // wave-65 C4：拒绝统一走 `apply_approval_decision`
            // （`cancel_approval_request` → `Cancelled`）；成功后投递续轮事件 ——
            // 拒绝也是一次「继续」，让模型换条路而不是静默停住。
            let approval_prompt = apply_approval_decision(
                &mut ctx.state,
                &ctx.control_plane,
                PermissionChoice::Deny,
            );
            if let Some(ref perm) = ctx.state.permission_state {
                let req_id = perm.request.request_id.clone();
                let _ = ctx.tx.send(UiEvent::PermissionDecided {
                    request_id: req_id,
                    choice: PermissionChoice::Deny,
                });
            }
            let approval_run_id = ctx.state
                .pending_request
                .as_ref()
                .filter(|handle| handle.is_approval)
                .and_then(|handle| handle.run_id.clone());
            ctx.state.pending_request = None;
            ctx.state.cancel_permission_approval();
            dispatch_approval_resume(
                &mut ctx.state,
                &ctx.tx,
                approval_prompt,
                approval_run_id,
            );
        }
        KeyCode::Tab if !key.modifiers.contains(KeyModifiers::SHIFT) => {
            if let Some(ref mut perm) = ctx.state.permission_state {
                perm.next_choice();
            }
        }
        KeyCode::Down => {
            if let Some(ref mut perm) = ctx.state.permission_state {
                perm.next_choice();
            }
        }
        KeyCode::Up => {
            if let Some(ref mut perm) = ctx.state.permission_state {
                perm.prev_choice();
            }
        }
        KeyCode::Char('y' | 'Y') => {
            // wave-65 C4：批准统一走 `apply_approval_decision`
            // （`authorize_path(path,"read")` → `approve_control_request`）。
            let approval_prompt = apply_approval_decision(
                &mut ctx.state,
                &ctx.control_plane,
                PermissionChoice::AllowOnce,
            );
            if let Some(ref perm) = ctx.state.permission_state {
                let req_id = perm.request.request_id.clone();
                let _ = ctx.tx.send(UiEvent::PermissionDecided {
                    request_id: req_id,
                    choice: PermissionChoice::AllowOnce,
                });
            }
            let approval_run_id = ctx.state
                .pending_request
                .as_ref()
                .filter(|handle| handle.is_approval)
                .and_then(|handle| handle.run_id.clone());
            ctx.state.pending_request = None;
            ctx.state.cancel_permission_approval();
            dispatch_approval_resume(
                &mut ctx.state,
                &ctx.tx,
                approval_prompt,
                approval_run_id,
            );
        }
        KeyCode::Enter => {
            let choice = ctx.state.permission_state.as_ref().map_or(PermissionChoice::Deny, super::super::protocol::PermissionState::selected_choice);
            // wave-65 C4：批准/拒绝共用同一条纯接缝（`authorize_path` + CAS 的
            // 契约只在 `apply_approval_decision` 里维护一份，绝不在此复制）。
            let approval_prompt =
                apply_approval_decision(&mut ctx.state, &ctx.control_plane, choice);
            if let Some(ref perm) = ctx.state.permission_state {
                let req_id = perm.request.request_id.clone();
                let _ = ctx.tx.send(UiEvent::PermissionDecided {
                    request_id: req_id,
                    choice,
                });
            }
            let approval_run_id = ctx.state
                .pending_request
                .as_ref()
                .filter(|handle| handle.is_approval)
                .and_then(|handle| handle.run_id.clone());
            ctx.state.pending_request = None;
            ctx.state.cancel_permission_approval();
            dispatch_approval_resume(
                &mut ctx.state,
                &ctx.tx,
                approval_prompt,
                approval_run_id,
            );
        }
        _ => {}
    }
    return KeyFlow::ContinueLoop;
}

// 1f. AskUserQuestion 问答弹窗按键处理
if ctx.state.mode == InteractionMode::AskUserQuestion {
    if key.modifiers.contains(KeyModifiers::ALT)
        && !key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char('a' | 'A'))
    {
        if crate::tui::degrade_active_ask_to_pending_banner(
            &mut ctx.state,
            crate::tui::ASK_MINIMIZED_NOTICE,
        ) {
            ctx.dirty = true;
        }
        return KeyFlow::ContinueLoop;
    }
    if let Some(flow) = handle_plan_review_key(ctx, key) {
        return flow;
    }
    match key.code {
        KeyCode::Esc => {
            return handle_ask_user_escape(ctx);
        }
        KeyCode::Down => {
            if let Some(ref mut ask) = ctx.state.ask_user_state {
                ask.next_option();
            }
        }
        KeyCode::Up => {
            if let Some(ref mut ask) = ctx.state.ask_user_state {
                ask.prev_option();
            }
        }
        KeyCode::Char(' ') => {
            if let Some(ref mut ask) = ctx.state.ask_user_state {
                if ask.is_custom_input_active {
                    ask.custom_input.push(' ');
                } else {
                    ask.toggle_current_option();
                }
            }
        }
        KeyCode::Backspace => {
            if let Some(ref mut ask) = ctx.state.ask_user_state {
                if ask.is_custom_input_active {
                    ask.custom_input.pop();
                }
            }
        }
        KeyCode::Char(c) => {
            if let Some(ref mut ask) = ctx.state.ask_user_state {
                if ask.is_custom_input_active {
                    ask.custom_input.push(c);
                }
            }
        }
        KeyCode::Enter => {
            // 契约 F-M：先按纯函数裁定「这次 Enter 是不是一个有效提交」。
            // 空白回答一律拒绝并保持面板打开（不得靠伪造选项蒙混）。
            let mut finish_with: Option<Vec<(String, Vec<String>)>> = None;
            if let Some(ask) = ctx.state.ask_user_state.as_ref() {
                let has_options = ask
                    .current_question()
                    .is_some_and(|question| !question.options.is_empty());
                let typed = if ask.is_custom_input_active {
                    ask.custom_input.clone()
                } else {
                    String::new()
                };
                match ask_submit_verdict(has_options, ask_selected_index(ask), &typed) {
                    AskSubmitVerdict::Reject(reason) => {
                        ctx.state.set_status_notice(reason);
                        ctx.dirty = true;
                        return KeyFlow::ContinueLoop;
                    }
                    AskSubmitVerdict::Submit => {
                        let values = ask_answer_values(ask);
                        if let Some(ask_mut) = ctx.state.ask_user_state.as_mut() {
                            match ask_mut.record_and_advance(values) {
                                // 契约 F-M②：还有后续问题 ⇒ 只推进，**不提交**。
                                NextQuestion::Advance(next) => {
                                    let total = ask_mut.questions.len();
                                    ctx.state.set_status_notice(format!(
                                        "已记录第 {} 问，请回答第 {}/{} 问",
                                        next,
                                        next + 1,
                                        total
                                    ));
                                }
                                NextQuestion::Finish => {
                                    finish_with = Some(
                                        ask_mut
                                            .answers
                                            .iter()
                                            .map(|answer| {
                                                (answer.question_id.clone(), answer.values.clone())
                                            })
                                            .collect(),
                                    );
                                }
                            }
                        }
                    }
                }
            }
            if let Some(answers) = finish_with {
                // 全部问题答完 ⇒ 一次性提交（answer_ask + graph_resume_ask）。
                let resume_run_id =
                    submit_ask_answers(&mut ctx.state, &ctx.control_plane, &ctx.tx, answers);
                ctx.state.pending_request = None;
                ctx.state.cancel_ask_user();
                let projection = ctx.control_plane.plan_mode_get(&ctx.state.session_id);
                ctx.state.update_plan_from_projection(&projection);
                // C2（ask-resume）：作答成功后**必须**继续本轮。续轮经事件循环派发
                // （绝不在此按键分支里同步跑 turn，否则会卡住整个输入循环）。
                if let Some(run_id) = resume_run_id {
                    let _ = ctx.tx.send(UiEvent::AskResumeTurn { run_id });
                }
            }
            ctx.dirty = true;
            return KeyFlow::ContinueLoop;
        }
        _ => {}
    }
    return KeyFlow::ContinueLoop;
}

// 1g. PlanMode 计划模式按键处理
// C19（BLOCKING 修复）：计划面板只吞 Esc 与滚动导航键（`plan_mode_consumes_key`），
// **其余按键必须继续落到通用处理链**（流式裁决 / 普通输入 / Enter 提交）。
// 旧实现 `_ => {}` 之后无脑 `continue` ⇒ 计划面板打开时输入框整段失效。
if ctx.state.mode == InteractionMode::PlanMode && plan_mode_consumes_key(&key) {
    return handle_plan_mode_panel_key(ctx, key);
}

// 1h. W3：AgentRoster 花名册按键处理
//   ↑↓ 选择 · Enter 进入该 teammate 子会话 · r 返回保存的主会话 · Esc 关闭。
if ctx.state.mode == InteractionMode::AgentRoster {
    match key.code {
        KeyCode::Esc => {
            ctx.state.close_agent_roster();
        }
        // W3b：Ctrl+↑ 与主会话内同一语义（返回主会话）；裸 ↑ 仍是花名册上移。
        KeyCode::Up if key.modifiers.contains(KeyModifiers::CONTROL) => {
            return_to_main_session(
                &mut ctx.state,
                &ctx.control_plane,
                &ctx.goal_round_cancel,
                &ctx.turn_loop_in_flight,
            );
        }
        KeyCode::Up => {
            if let Some(ref mut roster) = ctx.state.agent_roster_state {
                roster.prev();
            }
        }
        KeyCode::Down => {
            if let Some(ref mut roster) = ctx.state.agent_roster_state {
                roster.next();
            }
        }
        KeyCode::Enter => {
            if let Some(target) = ctx.state.selected_agent_target() {
                if target == "lead" {
                    ctx.state.status_notice = Some((
                        "Lead 即宿主主会话，无需进入".to_string(),
                        std::time::Instant::now(),
                    ));
                } else {
                    enter_teammate_session(
                        &mut ctx.state,
                        &ctx.control_plane,
                        &target,
                        &ctx.goal_round_cancel,
                        &ctx.turn_loop_in_flight,
                    );
                }
            }
        }
        KeyCode::Char('r')
            if !key.modifiers.contains(KeyModifiers::CONTROL) =>
        {
            return_to_main_session(
                &mut ctx.state,
                &ctx.control_plane,
                &ctx.goal_round_cancel,
                &ctx.turn_loop_in_flight,
            );
        }
        _ => {}
    }
    ctx.dirty = true;
    return KeyFlow::ContinueLoop;
}

// 1i. TaskBoard 任务看板按键处理
if ctx.state.mode == InteractionMode::TaskBoard {
    match key.code {
        KeyCode::Esc => {
            ctx.state.toggle_task_board();
        }
        // 面板内再按 Ctrl+T 直接收起（与命令式 toggle 语义一致）。
        KeyCode::Char('t')
            if key.modifiers.contains(KeyModifiers::CONTROL) =>
        {
            ctx.state.toggle_task_board();
        }
        KeyCode::Tab => {
            if let Some(ref mut board) = ctx.state.task_board_state {
                board.toggle_collapse();
            }
        }
        KeyCode::Down => {
            if let Some(ref mut board) = ctx.state.task_board_state {
                board.next_task();
            }
        }
        KeyCode::Up => {
            if let Some(ref mut board) = ctx.state.task_board_state {
                board.prev_task();
            }
        }
        _ => {}
    }
    return KeyFlow::ContinueLoop;
}

// 1j. 「撤回」覆盖层（ADR 0113）：两段式裁决，执行在第二段 ↵ 处发生。
if ctx.state.mode == InteractionMode::Rewind {
    match rewind::handle_key(&mut ctx.state, &key) {
        rewind::RewindAction::Cancel => {
            ctx.state.rewind_state = None;
            ctx.state.mode = InteractionMode::Normal;
        }
        rewind::RewindAction::Confirm => {
            ctx.rewind_esc_arm.reset();
            rewind::execute(&mut ctx.state, &ctx.control_plane);
        }
        rewind::RewindAction::Consumed => {}
    }
    ctx.dirty = true;
    return KeyFlow::ContinueLoop;
}

// B194：Alt+S = **立即发送队首**（对齐桌面端 Queue/Steer 的插队心智）。
// 裁决是纯函数 `queue_immediate_action`；三条分支都不静默吞键。
    KeyFlow::Fallthrough
}

/// P1：专用方案审阅决策面板按键分流（批准 / 要求修改带反馈 / 滚动 / 自由对话）。
fn handle_plan_review_key(ctx: &mut EventLoopCtx<'_>, key: KeyEvent) -> Option<KeyFlow> {
    let review = ctx
        .state
        .ask_user_state
        .as_ref()
        .and_then(|ask| ask.plan_review().cloned())?;
    let input_active = ctx
        .state
        .ask_user_state
        .as_ref()
        .is_some_and(|ask| ask.is_custom_input_active);
    match key.code {
        KeyCode::PageUp => {
            if let Some(ref mut ask) = ctx.state.ask_user_state {
                ask.scroll_plan_up(6);
            }
            ctx.dirty = true;
            Some(KeyFlow::ContinueLoop)
        }
        KeyCode::PageDown => {
            if let Some(ref mut ask) = ctx.state.ask_user_state {
                ask.scroll_plan_down(6);
            }
            ctx.dirty = true;
            Some(KeyFlow::ContinueLoop)
        }
        KeyCode::Up | KeyCode::Char('k') if !input_active => {
            if let Some(ref mut ask) = ctx.state.ask_user_state {
                ask.scroll_plan_up(1);
            }
            ctx.dirty = true;
            Some(KeyFlow::ContinueLoop)
        }
        KeyCode::Down | KeyCode::Char('j') if !input_active => {
            if let Some(ref mut ask) = ctx.state.ask_user_state {
                ask.scroll_plan_down(1);
            }
            ctx.dirty = true;
            Some(KeyFlow::ContinueLoop)
        }
        KeyCode::Char('a' | 'A') if !input_active => {
            let payload = plan_review_answer_json(
                PlanReviewAction::Approve,
                &review.approve_label,
                &review.keep_planning_label,
                None,
            );
            let display_answers = vec![(
                "plan_review".to_string(),
                vec![payload["answer"].as_str().unwrap_or_default().to_string()],
            )];
            let resume_run_id = submit_ask_answer_json(
                &mut ctx.state,
                &ctx.control_plane,
                &ctx.tx,
                payload,
                display_answers,
            );
            // 收口由 submit_ask_answer_json 内部按宿主结果决定：成功才关闭，失败保留面板重试。
            let projection = ctx.control_plane.plan_mode_get(&ctx.state.session_id);
            ctx.state.update_plan_from_projection(&projection);
            if let Some(run_id) = resume_run_id {
                let _ = ctx.tx.send(UiEvent::AskResumeTurn { run_id });
            }
            ctx.dirty = true;
            Some(KeyFlow::ContinueLoop)
        }
        KeyCode::Char('r' | 'R') if !input_active => {
            if let Some(ref mut ask) = ctx.state.ask_user_state {
                ask.is_custom_input_active = true;
            }
            ctx.dirty = true;
            Some(KeyFlow::ContinueLoop)
        }
        KeyCode::Esc if input_active => {
            if let Some(ref mut ask) = ctx.state.ask_user_state {
                ask.is_custom_input_active = false;
            }
            ctx.dirty = true;
            Some(KeyFlow::ContinueLoop)
        }
        KeyCode::Backspace if input_active => {
            if let Some(ref mut ask) = ctx.state.ask_user_state {
                ask.custom_input.pop();
            }
            ctx.dirty = true;
            Some(KeyFlow::ContinueLoop)
        }
        KeyCode::Char(c) if input_active => {
            if let Some(ref mut ask) = ctx.state.ask_user_state {
                ask.custom_input.push(c);
            }
            ctx.dirty = true;
            Some(KeyFlow::ContinueLoop)
        }
        KeyCode::Enter if input_active => {
            let typed = ctx
                .state
                .ask_user_state
                .as_ref()
                .map(|ask| ask.custom_input.trim().to_string())
                .unwrap_or_default();
            let payload = plan_review_answer_json(
                PlanReviewAction::KeepPlanning,
                &review.approve_label,
                &review.keep_planning_label,
                (!typed.is_empty()).then_some(typed.as_str()),
            );
            let display_answers = vec![(
                "plan_review".to_string(),
                vec![payload["answer"].as_str().unwrap_or_default().to_string()],
            )];
            let resume_run_id = submit_ask_answer_json(
                &mut ctx.state,
                &ctx.control_plane,
                &ctx.tx,
                payload,
                display_answers,
            );
            let projection = ctx.control_plane.plan_mode_get(&ctx.state.session_id);
            ctx.state.update_plan_from_projection(&projection);
            if let Some(run_id) = resume_run_id {
                let _ = ctx.tx.send(UiEvent::AskResumeTurn { run_id });
            }
            ctx.dirty = true;
            Some(KeyFlow::ContinueLoop)
        }
        KeyCode::Esc => {
            // 落入下方通用 Esc 取消分支（关闭审阅、保持 Plan 模式、交还输入框，不自动续轮）
            None
        }
        _ => Some(KeyFlow::ContinueLoop),
    }
}

fn handle_plan_mode_panel_key(ctx: &mut EventLoopCtx<'_>, key: KeyEvent) -> KeyFlow {
    match key.code {
        KeyCode::Esc => ctx.state.toggle_plan_mode(),
        KeyCode::Up => ctx.state.scroll_plan_panel_up(1),
        KeyCode::Down => ctx.state.scroll_plan_panel_down(1),
        KeyCode::PageUp => ctx.state.scroll_plan_panel_up(8),
        KeyCode::PageDown => ctx.state.scroll_plan_panel_down(8),
        KeyCode::Home => ctx.state.scroll_plan_panel_top(),
        KeyCode::End => ctx.state.scroll_plan_panel_bottom(),
        _ => {}
    }
    ctx.dirty = true;
    KeyFlow::ContinueLoop
}

fn handle_ask_user_escape(ctx: &mut EventLoopCtx<'_>) -> KeyFlow {
    // 契约 §6.3：Esc = **显式忽略此提问** ⇒ 宿主 `Cancelled`
    // （与「新消息取代 → Superseded」是两种不同终态，不可混同）。
    // 无本地墙钟判定：能否 cancel 由宿主 CAS 决定，冲突文案已中文化。
    let Some(handle) = ctx
        .state
        .pending_request
        .clone()
        .filter(|handle| !handle.is_approval)
    else {
        // 无宿主句柄（如 `--demo-ask-user` 演示面板）⇒ 直接关，不臆造 CAS。
        ctx.state.cancel_ask_user();
        return KeyFlow::ContinueLoop;
    };
    match ctx.control_plane.cancel_ask_in_session(
        &ctx.state.session_id,
        &handle.request_id,
        handle.version,
    ) {
        Ok(_) => {
            ctx.state.pending_request = None;
            ctx.state.cancel_ask_user();
            let projection = ctx.control_plane.plan_mode_get(&ctx.state.session_id);
            ctx.state.update_plan_from_projection(&projection);
        }
        Err(e) => {
            // 忽略失败**不得**关闭面板后让它再自己弹回来（"复活"）：
            // 立刻按宿主真值重拉一次，宿主仍 Pending 就如实保留面板
            // （用户可重试忽略或改为作答），已收口才真正关掉。
            report_control_request_error(
                &mut ctx.state,
                &ctx.control_plane,
                "忽略提问失败",
                &e,
                Some(handle.clone()),
            );
            let snapshot = ctx
                .control_plane
                .list_pending_asks(Some(ctx.state.session_id.as_str()));
            let items: &[serde_json::Value] = snapshot.as_array().map_or(&[], Vec::as_slice);
            if snapshot_contains_request(items, &handle.request_id) {
                ctx.state.pending_request = Some(handle);
            } else {
                ctx.state.pending_request = None;
                ctx.state.cancel_ask_user();
            }
        }
    }
    KeyFlow::ContinueLoop
}

fn handle_job_detail_key(ctx: &mut EventLoopCtx<'_>, key: KeyEvent) {
    let is_searching = ctx
        .state
        .job_detail
        .as_ref()
        .is_some_and(|d| d.search_mode.is_editing());
    if is_searching {
        match key.code {
            KeyCode::Esc => crate::tui::jobs_panel::clear_job_detail_search(&mut ctx.state),
            KeyCode::Enter => crate::tui::jobs_panel::confirm_job_detail_search(&mut ctx.state),
            KeyCode::Backspace => crate::tui::jobs_panel::pop_job_detail_search_char(&mut ctx.state),
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                crate::tui::jobs_panel::push_job_detail_search_char(&mut ctx.state, c);
            }
            _ => {}
        }
        ctx.dirty = true;
        return;
    }

    match key.code {
        KeyCode::Esc => {
            let has_query = ctx
                .state
                .job_detail
                .as_ref()
                .is_some_and(|d| !d.search_query.is_empty());
            if has_query {
                crate::tui::jobs_panel::clear_job_detail_search(&mut ctx.state);
            } else {
                ctx.state.mode = InteractionMode::Normal;
                ctx.state.job_detail = None;
            }
        }
        KeyCode::Up | KeyCode::Char('k') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            crate::tui::jobs_panel::scroll_job_detail(&mut ctx.state, -1);
        }
        KeyCode::Down | KeyCode::Char('j') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            crate::tui::jobs_panel::scroll_job_detail(&mut ctx.state, 1);
        }
        KeyCode::Left | KeyCode::Char('h') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            crate::tui::jobs_panel::pan_job_detail_horizontal(&mut ctx.state, -8);
        }
        KeyCode::Right | KeyCode::Char('l') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            crate::tui::jobs_panel::pan_job_detail_horizontal(&mut ctx.state, 8);
        }
        KeyCode::PageUp => {
            crate::tui::jobs_panel::scroll_job_detail(&mut ctx.state, -10);
        }
        KeyCode::PageDown => {
            crate::tui::jobs_panel::scroll_job_detail(&mut ctx.state, 10);
        }
        KeyCode::Home | KeyCode::Char('g') => {
            crate::tui::jobs_panel::scroll_job_detail_top(&mut ctx.state);
        }
        KeyCode::End | KeyCode::Char('G') => {
            crate::tui::jobs_panel::scroll_job_detail_bottom(&mut ctx.state);
        }
        KeyCode::Char('/') => {
            crate::tui::jobs_panel::start_job_detail_search(&mut ctx.state);
        }
        KeyCode::Char('n') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            crate::tui::jobs_panel::step_job_detail_search_match(&mut ctx.state, crate::tui::jobs_panel::JobSearchDirection::Next);
        }
        KeyCode::Char('N') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            crate::tui::jobs_panel::step_job_detail_search_match(&mut ctx.state, crate::tui::jobs_panel::JobSearchDirection::Prev);
        }
        KeyCode::Char('#') => {
            crate::tui::jobs_panel::toggle_job_detail_line_numbers(&mut ctx.state);
        }
        KeyCode::Char('r' | 'R') => {
            crate::tui::jobs_panel::refresh_job_detail(&mut ctx.state);
        }
        KeyCode::Char('w' | 'W') => {
            crate::tui::jobs_panel::toggle_job_detail_wrap(&mut ctx.state);
        }
        KeyCode::Char('e' | 'E') => {
            crate::tui::jobs_panel::toggle_job_detail_command_expand(&mut ctx.state);
        }
        KeyCode::Char('c' | 'C') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            if let Some((payload, notice)) = crate::tui::jobs_panel::detail_copy_payload(&ctx.state) {
                let osc_seq = crate::tui::encode_osc52_copy(&payload);
                let _ = std::io::Write::write_all(ctx.terminal.backend_mut(), osc_seq.as_bytes());
                let _ = std::io::Write::flush(ctx.terminal.backend_mut());
                crate::tui::jobs_panel::set_job_detail_notice(&mut ctx.state, notice);
            }
        }
        KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            crate::tui::jobs_panel::kill_detail_job(&mut ctx.state);
        }
        KeyCode::Char('x' | 'X') | KeyCode::Delete => {
            crate::tui::jobs_panel::kill_detail_job(&mut ctx.state);
        }
        _ => {}
    }
    ctx.dirty = true;
}

fn handle_reasoning_effort_key(ctx: &mut EventLoopCtx<'_>, key: KeyEvent) {
    match key.code {
        KeyCode::Esc => {
            ctx.state.cancel_reasoning_effort_selector();
        }
        KeyCode::Up => {
            ctx.state.prev_reasoning_effort();
        }
        KeyCode::Down => {
            ctx.state.next_reasoning_effort();
        }
        KeyCode::Enter => {
            ctx.state.select_current_reasoning_effort();
            ctx.state.messages.push(ChatMessage {
                role: MessageRole::System,
                content: format!("已设置思考强度为: {}", ctx.state.reasoning_effort_display()),
                timestamp_ms: now_epoch_ms(),
            });
        }
        _ => {}
    }
}
