//! 模型目录发现与宿主控制请求（Ask / Approval）提交、生命周期对账。

use std::sync::mpsc::Sender;

use pony_agent_core::agent::ask_persistence::AskLifecycleState;

use crate::tui::{
    APPROVAL_STALE_NOTICE, ASK_LIFECYCLE_READ_FAILED_NOTICE, ASK_STALE_NOTICE, AskUserState,
    ChatMessage, InteractionMode, MessageRole, PendingUiRequest, PermissionChoice,
    ProviderCapabilityPreset, ProviderModelConfig, ProviderRegistryStore, ProviderRegistryView,
    TuiState, TurnInput, UiEvent, ask_question_from_pending, ask_settled_notice,
    is_stale_control_request_error, now_epoch_ms, pending_panel_should_close,
    pending_ui_request_from_value, permission_request_from_pending, stale_pending_notice,
};

use super::turn_sink::build_turn_input;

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
                    // 窗口、能力等级与简短备注均为逐模型用户声明：新条目不得继承模板值。
                    model.capabilities.context_window_tokens = None;
                    model.tier = None;
                    model.note = None;
                    model.alias = None;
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
                    tier: None,
                    note: None,
                    alias: None,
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

#[cfg(test)]
pub(crate) const ASK_TIMED_DEGRADED_NOTICE: &str =
    "提问已超时转入后台待答 · 按 Alt+A 随时唤回作答";
pub(crate) const ASK_MINIMIZED_NOTICE: &str =
    "提问已暂存后台待答 · 按 Alt+A 随时唤回";
pub(crate) const ASK_NO_PENDING_NOTICE: &str = "当前没有待回答的提问";

/// 关闭当前控制请求覆盖层（仅当确实处于该覆盖层：`end_overlay()` 会从栈里回弹）。
pub(crate) fn close_pending_request_overlay(state: &mut TuiState) {
    match state.mode {
        InteractionMode::PermissionApproval => state.cancel_permission_approval(),
        InteractionMode::AskUserQuestion => state.cancel_ask_user(),
        _ => {
            if state
                .ask_user_state
                .as_ref()
                .is_some_and(crate::tui::AskUserState::is_minimized)
            {
                state.ask_user_state = None;
            }
        }
    }
}

/// 判断 `StreamToolResult` 的展示标签是否对应 `ask_user` 工具结果。
#[cfg(test)]
pub(crate) fn is_ask_user_tool_result_label(label: &str) -> bool {
    let trimmed = label.trim();
    if trimmed == "提问" || trimmed.starts_with("提问 ·") {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower == "ask_user"
        || lower.starts_with("ask_user ·")
        || lower == "builtin:ask_user"
        || lower.starts_with("builtin:ask_user ·")
}

/// Layer 3：将当前阻塞式 `AskUserQuestion` 模态框优雅降级为非阻塞后台待答条。
///
/// 释放 Composer 输入框（`end_overlay()` 退回 `Normal`），但保留 `pending_request` 与
/// `ask_user_state`（置 `minimized = true`），以便用户随时通过 `Alt+A` 唤回作答。
pub(crate) fn degrade_active_ask_to_pending_banner(
    state: &mut TuiState,
    reason_notice: &str,
) -> bool {
    if state.mode != InteractionMode::AskUserQuestion {
        return false;
    }
    let has_ask_handle = state
        .pending_request
        .as_ref()
        .is_some_and(|handle| !handle.is_approval);
    if !has_ask_handle {
        return false;
    }
    let Some(ask) = state.ask_user_state.as_mut() else {
        return false;
    };
    ask.minimize();
    state.end_overlay();
    state.set_status_notice(reason_notice.to_string());
    true
}

/// 一条在切 Auto 时被控制面自动结算的 pending `Approval`（契约 C4，`settledApprovals` 元素）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettledApprovalResume {
    pub request_id: String,
    pub run_id: Option<String>,
}

/// 协作模式同步到控制面后的结算投影（契约 C4）：`settledAsks` 的 run 身份 + 已结算审批。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CollaborationModeSync {
    pub settled_ask_runs: Vec<String>,
    pub settled_approvals: Vec<SettledApprovalResume>,
}

/// 将当前 `TuiState.permission_mode` 对应的三态协作模式（审批 / 自动 / 规划）同步到控制面：
/// - `Plan`（规划）：激活 `PlanMode` + 关闭 `Autonomous`；
/// - `Standard`（审批）：退出 `PlanMode` + 关闭 `Autonomous`；
/// - `Auto`（自动）：退出 `PlanMode` + 开启 `Autonomous` + 自动结算本会话未决 `Pending` Ask 与
///   未决 `Approval`；若有未决提问被自动放行则关闭 Ask 覆盖层，若有未决审批被结算则收起
///   审批覆盖层并清掉 `pending_request` 句柄与 `permission_state`（见 [`CollaborationModeSync`]）。
pub(crate) fn sync_collaboration_mode_to_control_plane(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
) -> Result<CollaborationModeSync, String> {
    let collab = pony_agent_core::CollaborationMode::from_permission_profile(state.permission_mode);
    let payload = control_plane.collaboration_mode_set(&state.session_id, collab)?;
    let settled_runs: Vec<String> = payload
        .get("settledAsks")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    item.get("runId")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string()
                })
                .collect()
        })
        .unwrap_or_default();
    // 契约 C4：投影字段 `settledApprovals: [{ requestId, runId, callId, version }]`，
    // TUI 只消费续轮所需的 `requestId` / `runId`（缺 `requestId` 的元素丢弃）。
    let settled_approvals: Vec<SettledApprovalResume> = payload
        .get("settledApprovals")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let request_id =
                        item.get("requestId").and_then(|v| v.as_str())?.to_string();
                    Some(SettledApprovalResume {
                        request_id,
                        run_id: item
                            .get("runId")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let plan_projection = control_plane.plan_mode_get(&state.session_id);
    state.update_plan_from_projection(&plan_projection);
    if collab == pony_agent_core::CollaborationMode::Auto && !settled_runs.is_empty() {
        close_pending_request_overlay(state);
        if state
            .pending_request
            .as_ref()
            .is_some_and(|handle| !handle.is_approval)
        {
            state.pending_request = None;
        }
    }
    if collab == pony_agent_core::CollaborationMode::Auto && !settled_approvals.is_empty() {
        // 契约 C4（R1/m1）：`PermissionApproval` 下 `close_pending_request_overlay` 内部已调
        // `cancel_permission_approval()`（含 `end_overlay()`），不得再调第二次（会多弹一层覆盖层栈）。
        // 仅当仍有残留 `permission_state` 时补收，最后清掉 `is_approval` 句柄。
        close_pending_request_overlay(state);
        if state.permission_state.is_some() {
            state.cancel_permission_approval();
        }
        state.pending_request = None;
    }
    Ok(CollaborationModeSync {
        settled_ask_runs: settled_runs,
        settled_approvals,
    })
}

/// Layer 3：通过 `Alt+A` 唤回已降级的待答提问面板；若本地无暂存则从宿主同步一次。
pub(crate) fn recall_pending_ask_overlay(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
) -> bool {
    if crate::tui::is_modal_mode(&state.mode) {
        return false;
    }
    if let Some(handle) = state
        .pending_request
        .clone()
        .filter(|handle| !handle.is_approval)
    {
        if state.ask_user_state.is_some() {
            return match control_plane
                .get_ask_lifecycle_state(&state.session_id, &handle.request_id)
            {
                Ok(Some(AskLifecycleState::Pending)) | Err(_) => {
                    if let Some(ask) = state.ask_user_state.as_mut() {
                        ask.restore();
                    }
                    state.begin_overlay(InteractionMode::AskUserQuestion);
                    true
                }
                Ok(_) => settle_ask_panel_by_lifecycle(state, control_plane, &handle),
            };
        }
    }
    if sync_pending_control_request(state, control_plane)
        && state.mode == InteractionMode::AskUserQuestion
    {
        return true;
    }
    state.set_status_notice(ASK_NO_PENDING_NOTICE.to_string());
    false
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
        let approval_waiting = approvals.as_array().is_some_and(|arr| !arr.is_empty());
        let minimized_ask = state
            .pending_request
            .as_ref()
            .is_some_and(|handle| !handle.is_approval)
            && state
                .ask_user_state
                .as_ref()
                .is_some_and(crate::tui::AskUserState::is_minimized);
        if approval_waiting && minimized_ask {
            state.pending_request = None;
            state.ask_user_state = None;
        } else {
            return false;
        }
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
///   由调用方经 `dispatch_approval_resume` 投递 `UiEvent::ApprovalResumeTurn { prompt, run_id }`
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
            timestamp_ms: now_epoch_ms(),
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
/// C2 返回值语义：`Some(run_id)` = `graph_resume_ask` **真的把 graph run 恢复成可续**
/// （`resumed == true`），由调用方把续轮派发到事件循环（见 `UiEvent::AskResumeTurn`）；
/// `None` = 不需要/不能续轮（作答失败、无 run 身份，或 `resumed == false`——答案已由会话级
/// 一次性注入落点、原轮仍在跑并会自己消费，此时再新起一轮会撞
/// `Graph run ... already has an active turn`）。按键分支**绝不**同步跑 turn。
pub(crate) fn submit_ask_answers(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    tx: &Sender<UiEvent>,
    answers: Vec<(String, Vec<String>)>,
) -> Option<String> {
    let answer_json = ask_answer_json(&answers);
    submit_ask_answer_json(state, control_plane, tx, answer_json, answers)
}

/// 构造方案审阅的结构化回答载荷：
/// - 批准：`{"answer": approve_label}`；
/// - 要求修改：`{"answer": keep_planning_label, "approved": false, "feedback": ...}`，
///   确保用户输入任何文本（哪怕是「批准执行」/「approve」）也绝不会误触发批准解锁。
#[derive(Clone, Copy, Debug)]
pub(crate) enum PlanReviewAction {
    Approve,
    KeepPlanning,
}

pub(crate) fn plan_review_answer_json(
    action: PlanReviewAction,
    approve_label: &str,
    keep_planning_label: &str,
    feedback: Option<&str>,
) -> serde_json::Value {
    if matches!(action, PlanReviewAction::Approve) {
        serde_json::json!({ "answer": approve_label })
    } else {
        let trimmed = feedback.map(str::trim).filter(|s| !s.is_empty());
        match trimmed {
            Some(fb) => serde_json::json!({
                "answer": keep_planning_label,
                "approved": false,
                "feedback": fb,
            }),
            None => serde_json::json!({
                "answer": keep_planning_label,
                "approved": false,
            }),
        }
    }
}

/// Layer 2：处理 `session_injection` / `queue` 落点的 Idle vs. Running 分流与即时状态回显。
///
/// 抽成独立函数以保持 `submit_ask_answer_json` 嵌套深度 <= 8，同时复用在 `run_id = Some/None` 两条路径。
fn resolve_session_injection_resume(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    request_id: &str,
    run_id: Option<&str>,
    landed: &str,
) -> Option<String> {
    let turn_active =
        state.is_streaming || control_plane.is_session_turn_active(&state.session_id, run_id);
    if turn_active {
        state.set_status_notice("已收到你的回答，将在当前步骤完成后生效".to_string());
        eprintln!(
            "[pony-tui] ask_resume_skipped: request={request_id} run={} landed={landed}              reason=answer_landed_by_session_injection_while_running",
            run_id.unwrap_or("none")
        );
        None
    } else {
        state.set_status_notice("已收到你的回答，正在继续执行…".to_string());
        eprintln!(
            "[pony-tui] ask_session_injection_idle_resume: request={request_id} run={} landed={landed}",
            run_id.unwrap_or("none")
        );
        // `run_id` 缺失时传空串给 `UiEvent::AskResumeTurn`：`continue_ask_resume_turn_stream_checked`
        // 会按 `NotContinuable` 回落到 `start_ask_aware_turn_stream_with_kind(..., TurnKind::AskResume)`，
        // 从而消费会话级注入队列。
        Some(run_id.unwrap_or_default().to_string())
    }
}

pub(crate) fn submit_ask_answer_json(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    tx: &Sender<UiEvent>,
    answer_json: serde_json::Value,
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
        Ok(answer_val) => {
            let answer_landed_via_injection = matches!(
                answer_val.get("landed").and_then(serde_json::Value::as_str),
                Some("queue" | "session_injection")
            );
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
                        // Layer 2（Idle vs. Running 区分）：
                        // - `resumed == true`：传统 HardWait 绑定恢复，立即续轮；
                        // - `session_injection` 落点：
                        //   - 活跃态（`is_streaming` 或会话/run 仍有活跃 turn）：保留队列由当前轮步界消费，
                        //     绝不并发起新轮，立即在状态栏回显「将在当前步骤完成后生效」；
                        //   - Idle 态（原轮已结束）：自动触发新轮消费会话注入，立即回显「正在继续执行…」。
                        Ok(value) => {
                            let resumed = value
                                .get("resumed")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false);
                            let landed = value
                                .get("landed")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("unknown");
                            if resumed {
                                resume_target = Some(run_id);
                            } else if answer_landed_via_injection || landed == "session_injection" {
                                resume_target = resolve_session_injection_resume(
                                    state,
                                    control_plane,
                                    &request_id,
                                    Some(&run_id),
                                    landed,
                                );
                            } else {
                                let reason = match landed {
                                    "already_landed" => "answer_already_landed",
                                    _ => "resume_not_performed",
                                };
                                eprintln!(
                                    "[pony-tui] ask_resume_skipped: request={request_id} \
                                     run={run_id} landed={landed} reason={reason}"
                                );
                            }
                        }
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
            } else if answer_landed_via_injection {
                    resume_target = resolve_session_injection_resume(
                        state,
                        control_plane,
                        &request_id,
                        None,
                        "queue",
                    );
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
