//! 会话选择器、归档、子会话导航、TaskCenter 动作与会话恢复（Hydrate）。

use pony_agent_core::agent::control_plane::HostControlPlane;

use crate::tui::{
    AgentPick, ChatMessage, GoalRoundCancelToken, InteractionMode, MessageRole, QueueFeedbackChannel, SessionItem,
    SubSessionCandidate, SubSessionContext, SubSessionStep, TaskCenterState, TaskCenterTab,
    TuiState, agent_roster_state_for_session, effective_host_session_id, format_session_row_time, format_tool_display,
    history_tool_detail, interrupted_record_status_line, is_main_session_id, jobs_panel,
    last_cache_hit_input_tokens, last_context_input_tokens, match_command_token, new_session_id,
    now_epoch_ms, projection,
    resolve_context_window_tokens, resume_from_checkpoint, resume_interrupted_status_line,
    resume_list, sanitize_model_protocol_text, session_history, session_usage_totals,
    step_sub_session_target, sub_session_candidates,
    subagent_runs_from_runtime, task_center, teammate_session_id, tui_goal_from_goal,
};

use super::control_requests::{close_pending_request_overlay, sync_pending_control_request};
use super::goal_runner::{apply_queue_feedback, tui_queue_log};
use super::turn_sink::{TurnLoopInFlightRegistry, resolve_resumed_workspace_binding};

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
    let roster = control_plane.with_team_registry(|| agent_roster_state_for_session(&host));
    let has_live_view = |session_id: &str| {
        state
            .session_live_views
            .get(session_id)
            .is_some_and(|view| view.has_live_events)
    };
    let mut candidates = sub_session_candidates(&roster.entries, |session_id| {
        session_is_loadable(control_plane, session_id) || has_live_view(session_id)
    });
    // Subagent：`target` 用会话 id（全局唯一）、`name` 用中文描述、`role` 用 `subagent`。
    // 同时合并运行时快照与当前 `state.subagent_runs`，并按 `session_id` 去重。
    let mut seen_subagent_sids: std::collections::HashSet<String> = candidates
        .iter()
        .map(|candidate| candidate.session_id.clone())
        .collect();
    for run in control_plane
        .with_team_registry(|| subagent_runs_from_runtime(&host))
        .into_iter()
        .chain(state.subagent_runs.iter().cloned())
    {
        if !seen_subagent_sids.insert(run.session_id.clone()) {
            continue;
        }
        let is_running = matches!(
            run.status,
            pony_agent_core::agent::orchestration::SubagentRunStatus::Running
                | pony_agent_core::agent::orchestration::SubagentRunStatus::WaitingApproval
        );
        if !is_running
            && !session_is_loadable(control_plane, &run.session_id)
            && !has_live_view(&run.session_id)
        {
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

/// 契约 C2/C3/C7：`/resume` 列表的**唯一取数收口**（`/resume` 打开、面板内 `a` 切换显示归档、
/// `w` 切换工作区作用域、`d`/`u` 归档后刷新共用；不得在调用点各拼一份取数逻辑）。
///
/// - 数据面：`list_sessions()` 原始行 → 三条计数（全部 / 当前工作区 / 当前作用域内被隐藏的归档行）；
/// - 可见面：`resume_list::session_visible(.., show_archived_sessions, in_scope)` **按输入序**过滤
///   （只减行不改序：不排序 / 不分组 / 不去重）；`in_scope` 由 [`resume_list::workspace_scope_matches`]
///   统一归一化后给出（`None` ≡ `default`）；
/// - `reset_selection`：`/resume` 打开时回到首行；刷新（`a`/`w`）复位，`d`/`u` 尽量保持原选中位置。
pub(crate) fn refresh_session_selector(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    reset: SelectionReset,
) {
    let raw = control_plane.list_sessions();
    let workspaces = control_plane.list_workspaces();

    // 契约 C7：作用域判定只有一份口径（归一化比较，`None` ≡ `default`）。
    // `current_workspace_id` 先克隆成局部量，避免闭包不可变借用与后面的 `state` 可变赋值冲突。
    let current_workspace_id = state.active_workspace_id.clone();
    let show_all_workspaces = state.show_all_workspace_sessions;
    let registered_ids: Vec<&str> = workspaces.iter().map(|workspace| workspace.id.as_str()).collect();
    let in_current_workspace = |session_workspace_id: Option<&str>| {
        resume_list::workspace_scope_matches(
            session_workspace_id,
            current_workspace_id.as_deref(),
            &registered_ids,
            false,
        )
    };
    let in_scope =
        |session_workspace_id: Option<&str>| show_all_workspaces || in_current_workspace(session_workspace_id);

    // 数据面计数（C3）：与可见面分开算，绝不用「过滤后的行数」冒充数据面。
    let total = raw.len();
    // `cur` 恒为「归属当前工作区」的行数，**不**随 `w` 切换漂移（C3 文案口径）。
    let current_workspace = raw
        .iter()
        .filter(|s| in_current_workspace(s.workspace_id.as_deref()))
        .count();
    // 只有「确实因为归档而没显示」的行才计入 h（`a` 打开后 h 归零，文案随之消失）；
    // 且必须限定在**当前作用域**内——本区视图下不得把别的区的归档行算进来。
    let hidden_archived = if state.show_archived_sessions {
        0
    } else {
        raw.iter()
            .filter(|s| {
                s.archived
                    && in_scope(s.workspace_id.as_deref())
                    && is_main_session_id(&s.conversation_id)
                    && !s.continuation_only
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
                in_scope(s.workspace_id.as_deref()),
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
    if !turn_off && state.effective_harness_mode().is_minimal() {
        state.set_status_notice(
            "极简模式不支持 Plan 模式，请先执行 /mode standard 切回标准模式".to_string(),
        );
        return;
    }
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

/// `/mode` 的参数提取：返回 `Some("")`（查询当前模式）或 `Some("minimal" | "standard" | ...)`。
pub(crate) fn mode_command_arg(input: &str) -> Option<String> {
    if match_command_token(input) != Some("/mode") {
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

/// `/mode` 的落地实现：查询或切换当前会话的 Harness 模式（`Standard` | `Minimal`）。
pub(crate) fn apply_harness_mode_switch(state: &mut TuiState, arg: &str) {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        let active = state.effective_harness_mode();
        let label = if active.is_minimal() {
            "minimal（极简）"
        } else {
            "standard（标准）"
        };
        let msg = format!("当前 Harness 模式：{label}（用法：/mode minimal | /mode standard）");
        sub_session_notice(state, &msg);
        return;
    }
    if let Some(mode) = pony_agent_core::agent::harness_mode::HarnessMode::parse_str(trimmed) {
        let mut exited_plan = false;
        if mode.is_minimal()
            && (pony_agent_core::agent::plan_mode::is_active(&state.session_id)
                || state.plan_state.as_ref().is_some_and(|p| p.active)
                || state.mode == InteractionMode::PlanMode)
        {
            pony_agent_core::agent::plan_mode::set_active(
                &state.session_id,
                pony_agent_core::agent::plan_mode::ModeToggle::Exit,
            );
            if let Some(plan) = state.plan_state.as_mut() {
                plan.active = false;
            }
            if state.mode == InteractionMode::PlanMode {
                state.toggle_plan_mode();
            }
            exited_plan = true;
        }
        pony_agent_core::agent::harness_mode::set_session_harness_mode(&state.session_id, mode);
        state.harness_mode = Some(mode);
        let notice = if mode.is_minimal() && exited_plan {
            "已退出 Plan 模式并切换为极简模式（Minimal）：仅保留核心 4 工具与精简提示词"
        } else if mode.is_minimal() {
            "已切换为极简模式（Minimal）：仅保留核心 4 工具与精简提示词"
        } else {
            "已切换为标准模式（Standard）：恢复完整工具面与上下文"
        };
        sub_session_notice(state, notice);
    } else {
        let msg = format!("无效的 Harness 模式 `{trimmed}`（可选：minimal | standard）");
        sub_session_notice(state, &msg);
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
    // 裁决 R7：队友 / 子智能体会话（`subagent-*` / `team-*` / `teammate-*`）不得被归档 ——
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
    // ⑤ 新会话沿用当前协作模式（与 `/clear` 同口径）：协作模式按会话存储，不同步会让
    //    新会话退回默认「审批」，而状态条仍显示当前模式 ⇒ UI 与内核自治轴分叉。
    if let Err(err) = crate::tui::sync_collaboration_mode_to_control_plane(state, control_plane) {
        eprintln!("[pony-tui] 归档换新会话后同步协作模式失败：{err}");
    }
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
    close_pending_request_overlay(state);
    state.session_id = target_session_id.to_string();
    state.reset_session_scope();
    hydrate_state_from_session(state, control_plane, target_session_id);
    hydrate_goal_state(state, target_session_id);
}

/// 无损视口切换（主会话 ↔ 子智能体/队友会话专用）：
/// 1. 将离开的活跃会话状态换出到 `state.session_live_views`（**不取消** `goal_cancel`，不打断在飞流）；
/// 2. 复位活跃视口壳层并切换 `state.session_id`；
/// 3. hydrate 目标会话元数据与持久化记录，若目标已有实时缓冲则无损还原。
pub(crate) fn switch_viewport_session_non_destructive(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    target_session_id: &str,
) {
    let previous = state.session_id.clone();
    if previous == target_session_id {
        return;
    }
    if !previous.trim().is_empty() {
        let snapshot = crate::tui::SessionLiveView::capture_from(state);
        if snapshot.has_live_events || state.session_live_views.contains_key(&previous) {
            state.session_live_views.insert(previous, snapshot);
            if state.session_live_views.len() > crate::tui::MAX_CACHED_SESSION_LIVE_VIEWS {
                crate::tui::prune_inactive_live_views(
                    &mut state.session_live_views,
                    crate::tui::MAX_CACHED_SESSION_LIVE_VIEWS,
                );
            }
        }
    }
    let cached = state.session_live_views.remove(target_session_id);
    close_pending_request_overlay(state);
    state.session_id = target_session_id.to_string();
    state.reset_session_scope();
    hydrate_state_from_session(state, control_plane, target_session_id);
    if let Some(view) = cached {
        if view.has_live_events {
            match view.origin {
                crate::tui::LiveViewOrigin::CapturedFromViewport => {
                    let persisted_messages = if view.messages.is_empty() {
                        Some(std::mem::take(&mut state.messages))
                    } else {
                        None
                    };
                    view.restore_into(state);
                    if let Some(msgs) = persisted_messages {
                        if !msgs.is_empty() {
                            state.messages = msgs;
                            state.invalidate_render_cache();
                        }
                    }
                }
                crate::tui::LiveViewOrigin::BackgroundOnly => {
                    let persisted_messages = std::mem::take(&mut state.messages);
                    let is_settled =
                        view.lifecycle == crate::tui::BackgroundTurnLifecycle::Settled
                            && !view.is_streaming
                            && !view.turn_in_flight;
                    view.restore_into(state);
                    if is_settled && !persisted_messages.is_empty() {
                        // 已收口的后台轮次已落盘：以持久化全量历史为准，避免重复拼接。
                        state.messages = persisted_messages;
                        state.active_assistant_index = None;
                        state.invalidate_render_cache();
                    } else if !persisted_messages.is_empty() {
                        // 在飞的后台轮次：将持久化历史前置在实时增量消息之前，并偏移 active_assistant_index。
                        let prefix_len = persisted_messages.len();
                        let live_messages = std::mem::take(&mut state.messages);
                        let mut merged = persisted_messages;
                        merged.extend(live_messages);
                        state.messages = merged;
                        if let Some(idx) = state.active_assistant_index {
                            state.active_assistant_index = Some(idx.saturating_add(prefix_len));
                        }
                        state.invalidate_render_cache();
                    }
                }
            }
        }
    }
    hydrate_goal_state(state, target_session_id);
}

/// W3b：子会话导航的统一提示出口（`status_text` + 一次性 notice 同写，两处可见性一致）。
///
/// 流式期 `status_notice` 会被 `should_render_status_notice` 抑制（P-5 契约），
/// 若只写 `status_notice`，流式期按 Enter / `Ctrl+←/→` / `Ctrl+↑` / 终止作业等提示会被静默吞掉；
/// 若双写两条 TTL 不同的通道（4s / 5s）则会在 `status_notice` 过期后「复活」1 秒。
/// 因此严格按单通道分流：流式期只写 `queue_notice`，非流式期只写 `status_notice`。
pub(crate) fn sub_session_notice(state: &mut TuiState, message: &str) {
    let now = std::time::Instant::now();
    state.status_text = message.to_string();
    if state.is_streaming || state.turn_in_flight {
        state.status_notice = None;
        state.queue_notice = Some((message.to_string(), now));
    } else {
        state.queue_notice = None;
        state.status_notice = Some((message.to_string(), now));
    }
}

/// W3b：会话切换守卫 —— 本轮（含 goal 续轮）在飞时不切会话（不动 `session_id`、不 hydrate）。
///
/// 判据是「**在飞轮次线程**」而不是 `is_streaming`：两轮之间存在 `is_streaming` 的
/// 假阴性窗口（`StreamCompleted` 已到、下一轮 `turn:started` 未到），此时切会话会让
/// 旧会话的续轮把内容继续吐进新会话。
///
/// 提示固定走 `queue_notice`（并清空可能遮挡它的旧 `status_notice`），确保在
/// `!is_streaming && in_flight` 跨轮间隙以及下一轮 `TurnStarted` 把 `is_streaming` 翻为 `true`
/// 时都能持续可见，且在轮次终态由 `clear_switch_blocked_notice` 精准清理。
///
/// 返回 `true` 表示已拦下并给出提示，调用方直接返回。
pub(crate) fn sub_session_switch_blocked(
    state: &mut TuiState,
    turn_loop_in_flight: &TurnLoopInFlightRegistry,
) -> bool {
    if !state.is_streaming && !is_turn_loop_in_flight(turn_loop_in_flight, &state.session_id) {
        return false;
    }
    let now = std::time::Instant::now();
    let msg = crate::tui::state::SUB_SESSION_SWITCH_BLOCKED_NOTICE;
    state.status_text = msg.to_string();
    state.status_notice = None;
    state.queue_notice = Some((msg.to_string(), now));
    true
}

/// W3b：按候选进入子会话（Enter 与 Ctrl+←/→ 共用的**唯一**进入路径）。
///
/// `return_session_id` **只在为 None 时写入**：从主会话第一次进入才记录主会话 id；
/// 子会话之间切换必须保留最初的主会话 id，否则 Ctrl+↑ 会退回到上一个队友会话。
/// 当进入的子会话尚无已落盘消息且尚未收到实时流事件时，注入可读占位摘要并置 `showing_placeholder = true`，
/// 使 `sync_active_sub_session_detail` 能自动追踪落盘/状态跃迁（`enter_*` 与 `Ctrl+←/→` 共用）。
fn apply_empty_sub_session_placeholder_if_needed(
    state: &mut TuiState,
    candidate: &SubSessionCandidate,
) {
    if !state.messages.is_empty() || state.is_streaming {
        return;
    }
    let fallback = if candidate.role == "subagent" {
        find_subagent_view_row(state, &candidate.session_id).map(|run| {
            let label = if run.description.trim().is_empty() {
                "子智能体"
            } else {
                run.description.trim()
            };
            format_subagent_detail_fallback(label, &run)
        })
    } else {
        let host_sid = effective_host_session_id(state);
        state
            .with_team_registry(|| agent_roster_state_for_session(host_sid))
            .entries
            .into_iter()
            .find(|entry| entry.target == candidate.target)
            .map(|entry| format_teammate_detail_fallback(&entry))
    };
    if let Some(detail) = fallback {
        state.messages.push(ChatMessage {
            role: MessageRole::System,
            content: detail,
            timestamp_ms: now_epoch_ms(),
        });
        if let Some(sub) = state.sub_session.as_mut() {
            sub.showing_placeholder = true;
        }
        state.invalidate_render_cache();
    }
}

pub(crate) fn enter_sub_session_at(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    candidates: &[SubSessionCandidate],
    index: usize,
    goal_cancel: &GoalRoundCancelToken,
    turn_loop_in_flight: &TurnLoopInFlightRegistry,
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
        showing_placeholder: false,
    };

    let _ = goal_cancel;
    let preserved_subagent_runs = state.subagent_runs.clone();
    state.mode = InteractionMode::Normal;
    state.agent_roster_state = None;
    // 无损视口切换：换出主会话实时态到后台缓冲（不中断主会话流与 goal），还原或 hydrate 子会话。
    switch_viewport_session_non_destructive(state, control_plane, &session_id);
    // 作用域复位会清空这些归属主会话的视图字段，故在其后写回（保留最初的主会话 id 与子智能体运行表）。
    state.return_session_id = Some(main_session_id);
    state.sub_session = Some(context);
    if state.subagent_runs.is_empty() && !preserved_subagent_runs.is_empty() {
        state.subagent_runs = preserved_subagent_runs;
    }
    state.turn_in_flight = is_turn_loop_in_flight(turn_loop_in_flight, &state.session_id);
    apply_empty_sub_session_placeholder_if_needed(state, candidate);
    // 契约 §6.2：换会话即重建面板 —— 旧会话的面板必须收掉，新会话的未决 Ask 必须立刻出现。
    let _ = sync_pending_control_request(state, control_plane);
    let is_subagent = candidate.role == "subagent";
    let (notice, status_text) = if is_subagent {
        let label = candidate.name.as_str();
        (
            format!("已进入子智能体「{label}」的会话（Ctrl+↑ 或 /main 返回主会话）"),
            format!("子智能体 {label} · {session_id}"),
        )
    } else {
        let target = candidate.target.as_str();
        (
            format!("已进入队友 {target} 的会话（Ctrl+↑ 或 /main 返回主会话）"),
            format!("队友 {target} · {session_id}"),
        )
    };
    if state.is_streaming || state.turn_in_flight {
        sub_session_notice(state, &notice);
    } else {
        state.queue_notice = None;
        state.status_text = status_text;
        state.status_notice = Some((notice, std::time::Instant::now()));
    }
}

/// W3b：`/agents` Enter —— 进入选中 teammate 的子会话。
///
/// 流程（契约）：候选定位 → 保存返回目标（仅首次）→ 切 `session_id` → 作用域复位 → hydrate
/// → `mode=Normal` + 写 `sub_session` 身份。无会话 / 会话不可加载时给出可读提示并**留在花名册**
/// （不静默失败、不进入空会话）。
fn format_subagent_detail_fallback(label: &str, run: &crate::SubagentViewRow) -> String {
    use pony_agent_core::agent::orchestration::SubagentRunStatus;
    match run.status {
        SubagentRunStatus::Running => format!(
            "子智能体「{label}」正在运行中（尚无已落盘对话轮次），完成后将自动同步完整记录。"
        ),
        SubagentRunStatus::WaitingApproval => format!(
            "子智能体「{label}」正在等待审批（尚无已落盘对话轮次）。"
        ),
        SubagentRunStatus::Failed => match run
            .error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => format!(
                "子智能体「{label}」执行失败 · {}",
                crate::tui::format_user_facing_error_line(raw)
            ),
            None => format!("子智能体「{label}」执行失败：未提供错误详情"),
        },
        SubagentRunStatus::Completed => format!(
            "子智能体「{label}」已完成（暂无已落盘对话记录）。"
        ),
    }
}

fn find_subagent_view_row(state: &TuiState, session_id: &str) -> Option<crate::SubagentViewRow> {
    if let Some(run) = state
        .subagent_runs
        .iter()
        .find(|run| run.session_id == session_id)
    {
        return Some(run.clone());
    }
    let host = effective_host_session_id(state).to_string();
    state
        .with_team_registry(|| subagent_runs_from_runtime(&host))
        .into_iter()
        .find(|run| run.session_id == session_id)
}

fn enter_unpersisted_sub_session(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    candidate: SubSessionCandidate,
    fallback_detail: String,
    goal_cancel: &GoalRoundCancelToken,
    turn_loop_in_flight: &TurnLoopInFlightRegistry,
) {
    let candidates = [candidate];
    enter_sub_session_at(
        state,
        control_plane,
        &candidates,
        0,
        goal_cancel,
        turn_loop_in_flight,
    );
    // P2-1：未落盘入口不显示误导性的 `1/1` 序号徽标。
    if let Some(sub) = state.sub_session.as_mut() {
        sub.position = None;
    }
    if state.messages.is_empty() && !state.is_streaming {
        state.messages.push(ChatMessage {
            role: MessageRole::System,
            content: fallback_detail,
            timestamp_ms: now_epoch_ms(),
        });
        if let Some(sub) = state.sub_session.as_mut() {
            sub.showing_placeholder = true;
        }
        state.invalidate_render_cache();
    }
}

/// P1-3：当前是否停留在正在后台运行/待审批的子智能体会话详情页（禁止普通文本提交，防并发写同一会话）。
pub(crate) fn active_sub_session_is_background_running(state: &TuiState) -> bool {
    if state.sub_session.is_none() {
        return false;
    }
    find_subagent_view_row(state, &state.session_id).is_some_and(|row| {
        matches!(
            row.status,
            pony_agent_core::agent::tools::SubagentRunStatus::Running
                | pony_agent_core::agent::tools::SubagentRunStatus::WaitingApproval
        )
    })
}

/// P1-2：当用户停留在未落盘/占位态的子会话详情页时，自动检测落盘或状态跃迁并原地刷新，避免永久卡在占位文案。
pub(crate) fn sync_active_sub_session_detail(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    turn_loop_in_flight: &TurnLoopInFlightRegistry,
) -> bool {
    let showing_placeholder = state
        .sub_session
        .as_ref()
        .is_some_and(|sub| sub.showing_placeholder);
    if !showing_placeholder
        || state.is_streaming
        || is_turn_loop_in_flight(turn_loop_in_flight, &state.session_id)
    {
        return false;
    }
    let sid = state.session_id.clone();
    let _ = control_plane.hydrate_session(&sid);
    let runtime_view = control_plane.load_session_runtime_view(
        pony_agent_core::agent::control_plane::SessionRuntimeViewQuery {
            session_id: Some(sid.clone()),
            turn_id: None,
            node_id: None,
            run_id: None,
        },
    );
    if !runtime_view.session.history.is_empty() || !runtime_view.message_state.messages.is_empty() {
        let prev_mode = state.mode.clone();
        let prev_status_text = state.status_text.clone();
        let prev_messages = std::mem::take(&mut state.messages);
        state.invalidate_render_cache();
        hydrate_state_from_session(state, control_plane, &sid);
        state.mode = prev_mode;
        state.status_text = prev_status_text;
        if state.messages.is_empty() {
            state.messages = prev_messages;
            state.invalidate_render_cache();
            return false;
        }
        if let Some(sub) = state.sub_session.as_mut() {
            sub.showing_placeholder = false;
        }
        state.invalidate_render_cache();
        return true;
    }
    if let Some(row) = find_subagent_view_row(state, &sid) {
        let label = state
            .sub_session
            .as_ref()
            .map(|s| s.name.clone())
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| row.description.clone());
        let latest = format_subagent_detail_fallback(&label, &row);
        if state.messages.is_empty() {
            state.messages.push(ChatMessage {
                role: MessageRole::System,
                content: latest,
                timestamp_ms: now_epoch_ms(),
            });
            state.invalidate_render_cache();
            return true;
        }
        if state.messages[0].content != latest {
            state.messages[0].content = latest;
            state.invalidate_render_cache();
            return true;
        }
    }
    false
}

fn format_teammate_detail_fallback(entry: &crate::AgentRosterEntry) -> String {
    if entry.status.eq_ignore_ascii_case("failed") {
        if let Some(raw) = entry
            .last_error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return format!(
                "队友 {}（{}）执行失败 · {}",
                entry.target,
                entry.role,
                crate::tui::format_user_facing_error_line(raw)
            );
        }
    }
    let status_label = entry.status.trim();
    if status_label.is_empty() {
        format!("队友 {}（{}）当前暂无已落盘对话记录。", entry.target, entry.role)
    } else {
        format!(
            "队友 {}（{}）当前状态：{}（暂无已落盘对话记录）。",
            entry.target, entry.role, status_label
        )
    }
}

pub(crate) fn enter_teammate_session(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    target: &str,
    goal_cancel: &GoalRoundCancelToken,
    turn_loop_in_flight: &TurnLoopInFlightRegistry,
) -> bool {
    let host_sid = effective_host_session_id(state);
    let roster_entry = state
        .agent_roster_state
        .as_ref()
        .and_then(|roster| roster.entries.iter().find(|e| e.target == target))
        .cloned()
        .or_else(|| {
            control_plane
                .with_team_registry(|| agent_roster_state_for_session(host_sid))
                .entries
                .into_iter()
                .find(|e| e.target == target)
        });
    let known_session_id = roster_entry
        .as_ref()
        .and_then(|e| e.session_id.clone())
        .or_else(|| control_plane.with_team_registry(|| teammate_session_id(target)));
    if let Some(sid) = known_session_id.as_deref() {
        let _ = control_plane.hydrate_session(sid);
    }
    let candidates = sub_session_candidates_from_runtime(state, control_plane);
    if let Some(index) = candidates
        .iter()
        .position(|candidate| candidate.target == target)
    {
        enter_sub_session_at(
            state,
            control_plane,
            &candidates,
            index,
            goal_cancel,
            turn_loop_in_flight,
        );
        if state.messages.is_empty() && !state.is_streaming {
            if let Some(entry) = roster_entry {
                let detail = format_teammate_detail_fallback(&entry);
                state.messages.push(ChatMessage {
                    role: MessageRole::System,
                    content: detail,
                    timestamp_ms: now_epoch_ms(),
                });
                if let Some(sub) = state.sub_session.as_mut() {
                    sub.showing_placeholder = true;
                }
                state.invalidate_render_cache();
            }
        }
        return true;
    }
    if let (Some(entry), Some(session_id)) = (roster_entry, known_session_id.clone()) {
        let detail = format_teammate_detail_fallback(&entry);
        let candidate = SubSessionCandidate {
            target: entry.target,
            name: entry.name,
            role: entry.role,
            session_id,
        };
        enter_unpersisted_sub_session(
            state,
            control_plane,
            candidate,
            detail,
            goal_cancel,
            turn_loop_in_flight,
        );
        return true;
    }
    let message = match known_session_id {
        None => "该 teammate 尚无独立会话（未成功运行）".to_string(),
        Some(session_id) => {
            format!("该 teammate 会话暂不可由宿主会话存储加载（{session_id}），无法进入")
        }
    };
    sub_session_notice(state, &message);
    false
}

/// W3b / B1797133267606：进入选中的**子智能体**子会话（抽屉 Agents 页签的单击或 `Enter`）。
///
/// 覆盖 running / waiting_approval / error(failed) / done(completed) 全状态：
/// 1. 优先尝试 hydrate 并从宿主会话存储加载完整历史；
/// 2. 若子智能体尚在运行中、首轮前即报错失败或尚未落盘，只要在当前运行表中存在该条目，
///    同样切入与主会话一致的子会话详情视图并展示状态/错误摘要，不静默拒绝跳转。
pub(crate) fn enter_subagent_session(
    state: &mut TuiState,
    control_plane: &pony_agent_core::agent::control_plane::HostControlPlane,
    session_id: &str,
    goal_cancel: &GoalRoundCancelToken,
    turn_loop_in_flight: &TurnLoopInFlightRegistry,
) -> bool {
    let _ = control_plane.hydrate_session(session_id);
    let view_row = find_subagent_view_row(state, session_id);
    let candidates = sub_session_candidates_from_runtime(state, control_plane);
    if let Some(index) = candidates
        .iter()
        .position(|candidate| candidate.session_id == session_id)
    {
        enter_sub_session_at(
            state,
            control_plane,
            &candidates,
            index,
            goal_cancel,
            turn_loop_in_flight,
        );
        return true;
    }
    if let Some(run) = view_row {
        let label = if run.description.trim().is_empty() {
            "子智能体".to_string()
        } else {
            run.description.trim().to_string()
        };
        let fallback_detail = format_subagent_detail_fallback(&label, &run);
        let candidate = SubSessionCandidate {
            target: session_id.to_string(),
            name: label,
            role: "subagent".to_string(),
            session_id: session_id.to_string(),
        };
        enter_unpersisted_sub_session(
            state,
            control_plane,
            candidate,
            fallback_detail,
            goal_cancel,
            turn_loop_in_flight,
        );
        return true;
    }
    sub_session_notice(
        state,
        &format!("该子智能体会话暂不可由宿主会话存储加载（{session_id}），无法进入"),
    );
    false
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
    state.last_drawer_hit_map = None;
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
    // 若点选的正是当前所在会话（[当前] 行），直接关闭抽屉并给出轻量提示，
    // 避免走 `switch_session_scope` 触发破坏性的 `reset_session_scope()`（清队列/丢滚动位置）。
    match &pick {
        AgentPick::Teammate { session_id, .. } | AgentPick::Subagent { session_id }
            if session_id == &state.session_id =>
        {
            state.close_task_center();
            sub_session_notice(state, "已在当前会话");
            return;
        }
        _ => {}
    }
    // 与 `Ctrl+←/→` 同一口径：进入子智能体/队友 = **无损切换会话视口**，落到与主会话一致的实时界面；
    // 主会话在飞流式事件由 `session_live_views` 按 `session_id` 后台归约，切回主会话后无损恢复。
    // 仅在会话切换真正成功时才关闭抽屉；目标暂不可加载时保持抽屉打开并提示原因。
    let switched = match pick {
        AgentPick::ReturnToMain => {
            return_to_main_session(state, control_plane, goal_cancel, turn_loop_in_flight)
        }
        AgentPick::Teammate { target, .. } => {
            enter_teammate_session(state, control_plane, &target, goal_cancel, turn_loop_in_flight)
        }
        AgentPick::Subagent { session_id } => {
            enter_subagent_session(state, control_plane, &session_id, goal_cancel, turn_loop_in_flight)
        }
    };
    if switched {
        state.close_task_center();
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
    enter_sub_session_at(
        state,
        control_plane,
        &candidates,
        index,
        goal_cancel,
        turn_loop_in_flight,
    );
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
) -> bool {
    let _ = goal_cancel;
    let Some(main_session_id) = state.return_session_id.clone() else {
        sub_session_notice(state, "没有可返回的主会话（当前已在主会话）");
        return false;
    };
    if main_session_id.trim().is_empty() {
        sub_session_notice(state, "没有可返回的主会话（主会话标识为空）");
        return false;
    }
    // P1-4：先 hydrate 主会话；即使主会话尚未落盘（例如首轮异常中止），也允许回到空主会话，避免锁死在子会话。
    let _ = control_plane.hydrate_session(&main_session_id);

    let preserved_subagent_runs = state.subagent_runs.clone();
    state.mode = InteractionMode::Normal;
    state.agent_roster_state = None;
    // 无损视口切换：换出当前子会话实时态到后台缓冲，并无损还原主会话（保留主会话在飞流式状态与排队消息）。
    switch_viewport_session_non_destructive(state, control_plane, &main_session_id);
    if state.subagent_runs.is_empty() && !preserved_subagent_runs.is_empty() {
        state.subagent_runs = preserved_subagent_runs;
    }
    state.turn_in_flight = is_turn_loop_in_flight(turn_loop_in_flight, &main_session_id);
    // 契约：成功则清空返回目标；子会话身份同属会话作用域一并归 None。
    state.return_session_id = None;
    state.sub_session = None;
    // 契约 §6.2：回到主会话同样重建面板（主会话可能仍有未决 Ask）。
    let _ = sync_pending_control_request(state, control_plane);
    if state.is_streaming || state.turn_in_flight {
        sub_session_notice(state, "已返回主会话");
    } else {
        state.queue_notice = None;
        state.status_text = format!("已返回主会话 {main_session_id}");
        state.status_notice = Some(("已返回主会话".to_string(), std::time::Instant::now()));
    }
    true
}

/// 把目标会话的权威快照装载进 UI 状态（`/resume` 弹窗与启动期 `pony resume <id>` 共用）。
///
/// **不改 `session_id`**：目标 id 由调用方在调用前写入 `state.session_id`。
/// 职责：还原 workspace 归属 → 回放 history（工具结果先于 assistant 行）→ 空 history 时
/// 回退 `message_state` → 贴底滚动态。会话作用域复位仍由调用方执行（`reset_session_scope`）。
fn push_trace_tool_messages(
    state: &mut TuiState,
    trace: &pony_agent_core::agent::session::TurnTraceRecord,
) {
    for tool in &trace.tool_activities {
        if tool.status == "planned" {
            continue;
        }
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

/// 历史会话单条 `ui_timeline` 行 → `TuiState.messages`（C3/C7：结算展示行只以 System
/// 摘要/占位通告呈现；旧日志 user 行不静默丢弃且绝不当气泡，详情零泄漏）。
fn push_history_timeline_row(
    state: &mut TuiState,
    hist: &pony_agent_core::agent::session::TurnHistoryMessage,
    trace_map: &std::collections::HashMap<
        String,
        &pony_agent_core::agent::session::TurnTraceRecord,
    >,
) {
        if hist.is_compaction_checkpoint() {
            state.messages.push(ChatMessage {
                role: MessageRole::System,
                content: "── 会话已压缩（以上历史已折叠为摘要供模型继续） ──".to_string(),
                timestamp_ms: now_epoch_ms(),
            });
            return;
        }
        match hist.role.as_str() {
            "user" => {
                // C7 fail-soft：旧日志把结算详情存成 user 行（可能带 mailbox 前缀）时，历史回放
                // 不得把它当气泡呈现；与存储/桌面同口径渲染 system 占位通告（常量单一真源）。
                if pony_agent_core::agent::orchestration::is_settlement_notification_text(
                    &hist.content,
                ) {
                    state.messages.push(ChatMessage {
                        role: MessageRole::System,
                        content:
                            pony_agent_core::agent::orchestration::LEGACY_SETTLEMENT_NOTICE_TEXT
                                .to_string(),
                        timestamp_ms: now_epoch_ms(),
                    });
                    return;
                }
                // wave-tui-session-resilience C2：历史回放与流式共用同一纯函数清洗，
                // 阻断已持久化的 DSML 原文再次进入 provider 上下文。
                let (content, _) = sanitize_model_protocol_text(&hist.content);
                state.messages.push(ChatMessage {
                    role: MessageRole::User,
                    content,
                    timestamp_ms: now_epoch_ms(),
                });
            }
            "system" => {
                // C3/C5：结算唤醒轮（展示摘要 system 行）还原为 System 消息，视觉与实时一致。
                let (content, _) = sanitize_model_protocol_text(&hist.content);
                if content.trim().is_empty() {
                    return;
                }
                state.messages.push(ChatMessage {
                    role: MessageRole::System,
                    content,
                    timestamp_ms: now_epoch_ms(),
                });
            }
            "assistant" => {
                // 如果该轮包含工具调用，先将该轮的工具执行结果反显在 Assistant 之前
                if let Some(trace) = hist.turn_id.as_ref().and_then(|id| trace_map.get(id)) {
                    push_trace_tool_messages(state, trace);
                }

                // wave-tui-session-resilience C2：assistant 历史同样经 S1 清洗。
                //
                // L2（dsh 对齐）：合成中断记录（取消/失败轮）的落库文本是**模型上下文载体**
                // （已渲染正文 + 过程清单），不是给人看的正文——跳过它，只由末尾的单行状态
                // 承载展示；步骤明细已由上方 trace 工具行逐条渲染。
                if interrupted_record_status_line(&hist.content, hist.kind).is_some() {
                    return;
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
    // ADR 2027-01-02：workspace 改写后立即重读分支，header 不残留旧仓库分支。
    state.refresh_git_branch();
    let collab_projection = control_plane.collaboration_mode_get(session_id);
    if let Some(collab) = collab_projection
        .get("mode")
        .and_then(|v| v.as_str())
        .and_then(pony_agent_core::CollaborationMode::from_mode_or_legacy)
    {
        state.set_permission_mode(collab.permission_profile());
    }
    let plan_projection = control_plane.plan_mode_get(session_id);
    state.update_plan_from_projection(&plan_projection);
    state.workspace_file_index.reset_root(state.workspace.clone());
    state.mention_spans.clear();
    state.mention_popup.clear();
    let mut trace_map: std::collections::HashMap<String, &pony_agent_core::agent::session::TurnTraceRecord> = std::collections::HashMap::new();
    for trace in &session_snapshot.turn_trace_history {
        trace_map.insert(trace.turn_id.clone(), trace);
    }

    for hist in session_snapshot.ui_timeline() {
        push_history_timeline_row(state, hist, &trace_map);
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
                    if pony_agent_core::agent::orchestration::is_settlement_notification_text(
                        &entry.content,
                    ) {
                        state.messages.push(ChatMessage {
                            role: MessageRole::System,
                            content:
                                pony_agent_core::agent::orchestration::LEGACY_SETTLEMENT_NOTICE_TEXT
                                    .to_string(),
                            timestamp_ms: now_epoch_ms(),
                        });
                        continue;
                    }
                    // wave-3 L3-B：message_state fallback 与 session.history 回放同口径清洗。
                    let (content, _) =
                        sanitize_model_protocol_text(&entry.content);
                    state.messages.push(ChatMessage {
                        role: MessageRole::User,
                        content,
                        timestamp_ms: now_epoch_ms(),
                    });
                }
                "system" => {
                    let (content, _) =
                        sanitize_model_protocol_text(&entry.content);
                    if content.trim().is_empty() {
                        continue;
                    }
                    state.messages.push(ChatMessage {
                        role: MessageRole::System,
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
    // 2027-01-01：header 缓存段改为末次 hop 口径 ⇒ 回填末次调用的缓存命中（与上下文输入同一条记录）。
    state.last_cache_hit_tokens = last_cache_hit_input_tokens(&session_snapshot);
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
    state.harness_mode = pony_agent_core::agent::harness_mode::session_harness_mode(session_id);
    state.status_text = format!("Resumed {session_id}");

    // 契约（抽屉历史回填 2.2）：名册 / 子代理运行表 / ACP 注册表 / todo / 作业注册表全是
    // **进程内内存表**，`/resume`、队友与子会话切换、`pony resume` 启动三条路径在此刻必然为空
    // （这正是三个页签「历史会话一片空白」的根因）。唯一可用的权威事实是已落库的
    // `turn_trace_history`，故在这里一次性重建只读快照。
    //
    // 只写这一处：500ms 常驻刷新（`status_bar::sync_task_glance` /
    // `projection::sync_drawer_live_sources`）不得触碰本字段，否则会被 live 空值刷回空。
    state.history_snapshot = Some(session_history::from_traces(
        &session_snapshot.turn_trace_history,
    ));
}

#[cfg(test)]
mod harness_mode_command_tests {
    use super::*;
    use pony_agent_core::agent::harness_mode::{
        clear_session_harness_mode, session_harness_mode, HarnessMode,
    };

    #[test]
    fn mode_command_arg_extracts_optional_argument() {
        assert_eq!(mode_command_arg("/mode"), Some(String::new()));
        assert_eq!(mode_command_arg("/mode minimal"), Some("minimal".to_string()));
        assert_eq!(mode_command_arg("/mode   standard"), Some("standard".to_string()));
        assert_eq!(mode_command_arg("/models"), None);
        assert_eq!(mode_command_arg("hello"), None);
    }

    #[test]
    fn apply_harness_mode_switch_updates_state_and_session_store() {
        let mut state = TuiState {
            session_id: "sess-tui-mode-test".to_string(),
            ..TuiState::default()
        };
        clear_session_harness_mode(&state.session_id);
        assert_eq!(state.harness_mode, None);
        assert_eq!(state.effective_harness_mode(), HarnessMode::Standard);

        apply_harness_mode_switch(&mut state, "minimal");
        assert_eq!(state.harness_mode, Some(HarnessMode::Minimal));
        assert_eq!(session_harness_mode(&state.session_id), Some(HarnessMode::Minimal));
        assert_eq!(state.effective_harness_mode(), HarnessMode::Minimal);

        apply_harness_mode_switch(&mut state, "standard");
        assert_eq!(state.harness_mode, Some(HarnessMode::Standard));
        assert_eq!(session_harness_mode(&state.session_id), Some(HarnessMode::Standard));

        apply_harness_mode_switch(&mut state, "bogus");
        assert_eq!(state.harness_mode, Some(HarnessMode::Standard));
        assert!(state.status_notice.as_ref().map(|(msg, _)| msg.as_str()).unwrap_or_default().contains("无效"));

        state.reset_session_scope();
        assert_eq!(state.harness_mode, None);

        state.set_input("/mode");
        let matched = state.matching_commands();
        assert_eq!(matched.first().map(|(cmd, _)| *cmd), Some("/mode"));

        // 处于 Plan 模式时切换至 minimal，必须显式退出 Plan 模式并提示用户。
        pony_agent_core::agent::plan_mode::set_active(
            &state.session_id,
            pony_agent_core::agent::plan_mode::ModeToggle::Enter,
        );
        assert!(pony_agent_core::agent::plan_mode::is_active(&state.session_id));
        apply_harness_mode_switch(&mut state, "minimal");
        assert!(!pony_agent_core::agent::plan_mode::is_active(&state.session_id));
        assert!(state
            .status_notice
            .as_ref()
            .map(|(msg, _)| msg.as_str())
            .unwrap_or_default()
            .contains("已退出 Plan 模式"));

        clear_session_harness_mode(&state.session_id);
    }
}
