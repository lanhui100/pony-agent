//! Bots 模式（Bots Mode）独立快捷键与交互逻辑：
//! - 屏蔽消息流专属快捷键（F3 / Ctrl+P / Ctrl+X / Ctrl+G / Ctrl+H / Ctrl+T / Ctrl+R / Ctrl+M / Alt+S）；
//! - `Ctrl+O` 切换左栏「目标与任务（含团队任务）」视图；
//! - `Ctrl+↑↓←→` 专用于右栏选卡与详情滚动，裸方向键完全留给输入框编辑；
//! - `@搭档` 插队补全与派发、500ms 头像节拍与零重绘门控。

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pony_agent_core::agent::control_plane::{HostControlPlane, SessionRuntimeViewQuery};
use pony_agent_core::agent::orchestration::{
    MessageDeliveryMode, SendMessageArgs, is_settlement_notification_text,
    send_message_in_workspace_for_host,
};

use crate::tui::projection;
use crate::tui::bots::model::{
    has_any_animating_agent, matching_mention_targets, project_lead_card, project_right_cards,
};
use crate::tui::bots::state::{MentionPickerState, BotsFocus, ViewMode};
use crate::tui::{
    ChatMessage, InteractionMode, MAX_CACHED_SESSION_LIVE_VIEWS, MessageRole, TuiState,
    effective_host_session_id, now_epoch_ms, prune_inactive_live_views,
    sanitize_model_protocol_text, truncate_width,
};

/// 当前是否处于实际生效的 Bots 双栏视图（Normal 模式、无抽屉、终端宽高达标）。
#[must_use]
pub fn is_bots_active(state: &TuiState, term_w: u16, term_h: u16) -> bool {
    state.bots.is_active_for_size(term_w, term_h)
        && state.mode == InteractionMode::Normal
        && state.task_center.is_none()
}

/// 判定是否为消息流模式专属快捷键（Bots 模式激活时必须屏蔽，避免串态或弹出消息流面板）。
#[must_use]
pub fn is_blocked_stream_shortcut_in_bots(key: &KeyEvent) -> bool {
    if key.code == KeyCode::F(3) {
        return true;
    }
    if key.modifiers.contains(KeyModifiers::ALT) && key.code == KeyCode::Char('s') {
        return true;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char('t' | 'r' | 'm'))
    {
        return true;
    }
    if key.modifiers == KeyModifiers::CONTROL {
        return matches!(key.code, KeyCode::Char('p' | 'x' | 'g' | 'h'));
    }
    false
}

/// 处理 Bots 模式顶层快捷键（在消息流全局快捷键之前拦截）：
/// 1. `Ctrl+O`：切换左栏目标与任务视图（含团队任务与会话待办），不再触发消息流的隐藏过程开关；
/// 2. `Ctrl+↑↓←→`：右栏选卡 / 详情滚动（与输入框裸方向键彻底分离，有草稿也可直接选卡）；
/// 3. 屏蔽消息流专属快捷键（`F3`/`Ctrl+P`/`Ctrl+X`/`Ctrl+G`/`Ctrl+H`/`Ctrl+T`/`Ctrl+R`/`Ctrl+M`/`Alt+S`）。
pub fn handle_bots_top_level_shortcut(
    state: &mut TuiState,
    control_plane: &HostControlPlane,
    key: &KeyEvent,
    term_w: u16,
    term_h: u16,
) -> bool {
    if !is_bots_active(state, term_w, term_h) {
        return false;
    }

    // Ctrl+O：Bots 专属 —— 切换左栏「目标与任务（含团队任务）」视图
    if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('o') {
        let opened = state.bots.toggle_goal_tasks();
        state.mouse_selection.clear();
        if opened {
            projection::sync_drawer_sources(state, control_plane);
            state.set_status_notice("左栏已切换至目标与任务（Ctrl+O 返回对话）");
        } else {
            state.set_status_notice("左栏已返回主管对话");
        }
        return true;
    }

    // Ctrl+方向键：专用于右栏选卡（网格态）与详情滚动（详情态），不与输入框裸方向键冲突；
    // 若当前处于子会话视图，放行 Ctrl+↑/←/→ 给子会话返回/切换快捷键。
    if key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(
            key.code,
            KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right
        )
    {
        if state.sub_session.is_some()
            && matches!(key.code, KeyCode::Up | KeyCode::Left | KeyCode::Right)
        {
            return false;
        }
        match &mut state.bots.focus {
            BotsFocus::Detail {
                scroll_offset,
                stick_to_bottom,
                ..
            } => match key.code {
                KeyCode::Up => {
                    *stick_to_bottom = false;
                    *scroll_offset = scroll_offset.saturating_sub(2);
                }
                KeyCode::Down => {
                    *stick_to_bottom = false;
                    *scroll_offset = scroll_offset.saturating_add(2);
                }
                _ => {}
            },
            BotsFocus::Grid => {
                let cards = project_right_cards(state, now_epoch_ms());
                if !cards.is_empty() {
                    let cols = state.bots.effective_grid_cols();
                    match key.code {
                        KeyCode::Left => state.bots.move_selection(-1, 0, cards.len(), cols),
                        KeyCode::Right => state.bots.move_selection(1, 0, cards.len(), cols),
                        KeyCode::Up => state.bots.move_selection(0, -1, cards.len(), cols),
                        KeyCode::Down => state.bots.move_selection(0, 1, cards.len(), cols),
                        _ => {}
                    }
                }
            }
        }
        return true;
    }

    // 屏蔽其余消息流专属快捷键
    is_blocked_stream_shortcut_in_bots(key)
}

/// 将 `TuiState::input_cursor`（按 char 计数的字符下标）换算为合法 UTF-8 字节偏移。
#[must_use]
pub fn char_index_to_byte(input: &str, char_idx: usize) -> usize {
    input
        .char_indices()
        .nth(char_idx)
        .map_or(input.len(), |(byte_idx, _)| byte_idx)
}

/// 查找光标处正在输入的 `@query` 片段（`cursor_char` 为字符下标；`@` 须在行首或空白之后）。
/// 返回 `(at_byte_pos, cursor_byte_pos, query)`。
#[must_use]
pub fn extract_active_mention_query(
    input: &str,
    cursor_char: usize,
) -> Option<(usize, usize, String)> {
    let cursor_byte = char_index_to_byte(input, cursor_char);
    let before_cursor = &input[..cursor_byte];
    let at_pos = before_cursor.rfind('@')?;
    let prefix = &before_cursor[..at_pos];
    if !prefix.is_empty() && !prefix.ends_with(char::is_whitespace) {
        return None;
    }
    let query = &before_cursor[at_pos + 1..];
    if query.chars().any(char::is_whitespace) {
        return None;
    }
    Some((at_pos, cursor_byte, query.to_string()))
}

/// 按当前输入缓冲与光标同步 `@搭档` 补全浮层状态（非 Bots 模式或无匹配时自动收起）。
pub fn sync_mention_picker(state: &mut TuiState) {
    if state.bots.mode != ViewMode::Bots || state.mode != InteractionMode::Normal {
        state.bots.mention_picker = None;
        return;
    }
    let Some((_, _, query)) =
        extract_active_mention_query(&state.input_buffer, state.input_cursor)
    else {
        state.bots.mention_picker = None;
        return;
    };
    let candidates = matching_mention_targets(state, &query);
    if candidates.is_empty() {
        state.bots.mention_picker = None;
        return;
    }
    let prev_selected = state
        .bots
        .mention_picker
        .as_ref()
        .map_or(0, |picker| picker.selected);
    state.bots.mention_picker = Some(MentionPickerState {
        query,
        selected: prev_selected.min(candidates.len().saturating_sub(1)),
    });
    state.mention_popup.clear();
}

/// 将光标处的 `@query` 替换为 `@{target} `，并按字符下标精确回写 `state.input_cursor`。
fn apply_mention_completion(state: &mut TuiState, target: &str) -> bool {
    let Some((at_byte, cursor_byte, _)) =
        extract_active_mention_query(&state.input_buffer, state.input_cursor)
    else {
        state.bots.mention_picker = None;
        state.mention_popup.clear();
        return false;
    };
    let at_char = state.input_buffer[..at_byte].chars().count();
    let old_end_char = state.input_buffer[..cursor_byte].chars().count();
    let literal = format!("@{target}");
    let replacement = format!("{literal} ");
    let replacement_chars = replacement.chars().count();
    state
        .input_buffer
        .replace_range(at_byte..cursor_byte, &replacement);
    let new_cursor_byte = at_byte + replacement.len();
    state.input_cursor = state.input_buffer[..new_cursor_byte].chars().count();
    let removed_chars = old_end_char.saturating_sub(at_char);
    state
        .collapsed_pastes
        .retain(|p| p.end_char <= at_char || p.start_char >= old_end_char);
    for paste in &mut state.collapsed_pastes {
        if paste.start_char >= old_end_char {
            paste.start_char = paste.start_char - removed_chars + replacement_chars;
            paste.end_char = paste.end_char - removed_chars + replacement_chars;
        }
    }
    crate::tui::mention::shift_spans_on_delete(&mut state.mention_spans, at_char, old_end_char);
    crate::tui::mention::shift_spans_on_insert(&mut state.mention_spans, at_char, replacement_chars);
    let literal_chars = literal.chars().count();
    state.mention_spans.push(crate::tui::mention::MentionSpan {
        start_char: at_char,
        end_char: at_char + literal_chars,
        kind: crate::tui::mention::MentionKind::Teammate(target.to_string()),
        literal,
    });
    state.mention_spans.sort_by_key(|span| span.start_char);
    state.bots.mention_picker = None;
    state.mention_popup.clear();
    true
}

/// 匹配名册中非 `lead` 的常驻搭档 target（支持 target 或展示名大小写不敏感匹配）。
fn resolve_teammate_target(raw_target: &str, state: &TuiState) -> Option<String> {
    if raw_target.is_empty() {
        return None;
    }
    let roster = state.agent_roster_state.as_ref()?;
    roster
        .entries
        .iter()
        .find(|e| {
            !e.target.eq_ignore_ascii_case("lead")
                && (e.target.eq_ignore_ascii_case(raw_target)
                    || e.name.eq_ignore_ascii_case(raw_target)
                    || crate::tui::bots::model::localized_teammate_display_name(e)
                        .eq_ignore_ascii_case(raw_target))
        })
        .map(|e| e.target.clone())
}

/// 解析 `@<搭档target> <正文>` 插队指令；仅命中名册中非 `lead` 的常驻搭档且正文非空时返回。
#[must_use]
pub fn parse_teammate_mention_command(input: &str, state: &TuiState) -> Option<(String, String)> {
    let trimmed = input.trim();
    let rest = trimmed.strip_prefix('@')?;
    let split_idx = rest.find(char::is_whitespace)?;
    let raw_target = &rest[..split_idx];
    let body = rest[split_idx..].trim();
    if body.is_empty() {
        return None;
    }
    let canonical = resolve_teammate_target(raw_target, state)?;
    Some((canonical, body.to_string()))
}

/// 检测仅输入了 `@<搭档target>`（无正文）的裸提及其规范 target。
#[must_use]
pub(crate) fn parse_bare_teammate_mention(input: &str, state: &TuiState) -> Option<String> {
    let trimmed = input.trim();
    let rest = trimmed.strip_prefix('@')?;
    if rest.chars().any(char::is_whitespace) {
        return None;
    }
    resolve_teammate_target(rest, state)
}

/// 尝试将 `@搭档 <消息>` 以插队模式直接投递给目标搭档（不打断主理主会话）。
/// 返回 `true` 表示已拦截处理（含空正文提醒与投递失败，均不再误发给主理）。
pub fn try_dispatch_teammate_mention(state: &mut TuiState, raw_input: &str) -> bool {
    if let Some(target) = parse_bare_teammate_mention(raw_input, state) {
        state.set_input(&format!("@{target} "));
        state.bots.mention_picker = None;
        state.set_status_notice(format!("请在 @{target} 后输入要发送的内容"));
        return true;
    }
    let Some((target, body)) = parse_teammate_mention_command(raw_input, state) else {
        return false;
    };
    let (formatted_body, _) =
        crate::tui::mention::apply_file_mentions_to_prompt(&body, &[], &state.workspace);
    let host_sid = effective_host_session_id(state).to_string();
    let args = SendMessageArgs {
        target: target.clone(),
        message: formatted_body,
        mode: Some(MessageDeliveryMode::Steer),
    };
    match state.with_team_registry(|| {
        send_message_in_workspace_for_host(
            args,
            Some(state.workspace.as_path()),
            Some(host_sid.as_str()),
        )
    }) {
        Ok(_) => {
            state.clear_input();
            state.selected_command_index = 0;
            state.bots.mention_picker = None;
            state.refresh_agent_roster();
            state.set_status_notice(format!(
                "已插队通知 @{target}：{}",
                truncate_width(&body, 36)
            ));
        }
        Err(err) => {
            state.set_input(raw_input);
            state.bots.mention_picker = None;
            state.set_status_notice(format!("插队通知 @{target} 失败：{err}"));
        }
    }
    true
}

/// 若右栏详情目标会话尚未有 live 缓存，则从 `HostControlPlane` 补载纯轮次历史消息并遵守缓存上限。
pub fn hydrate_bots_detail_if_needed(
    state: &mut TuiState,
    control_plane: &HostControlPlane,
    session_id: &str,
) {
    let already_has_messages = state
        .session_live_views
        .get(session_id)
        .is_some_and(|view| !view.messages.is_empty());
    if already_has_messages {
        return;
    }
    let _ = control_plane.hydrate_session(session_id);
    let runtime_view = control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
        session_id: Some(session_id.to_string()),
        turn_id: None,
        node_id: None,
        run_id: None,
    });
    let mut messages = Vec::new();
    for hist in runtime_view.session.ui_timeline() {
        if hist.is_compaction_checkpoint() {
            continue;
        }
        match hist.role.as_str() {
            "user" => {
                if is_settlement_notification_text(&hist.content) {
                    continue;
                }
                let (content, _) = sanitize_model_protocol_text(&hist.content);
                if !content.trim().is_empty() {
                    messages.push(ChatMessage {
                        role: MessageRole::User,
                        content,
                        timestamp_ms: now_epoch_ms(),
                    });
                }
            }
            "assistant" => {
                let (content, _) = sanitize_model_protocol_text(&hist.content);
                if !content.trim().is_empty() {
                    messages.push(ChatMessage {
                        role: MessageRole::Assistant,
                        content,
                        timestamp_ms: now_epoch_ms(),
                    });
                }
            }
            _ => {}
        }
    }
    if messages.is_empty() {
        for entry in runtime_view.message_state.messages {
            match entry.role.as_str() {
                "user" => {
                    if is_settlement_notification_text(&entry.content) {
                        continue;
                    }
                    let (content, _) = sanitize_model_protocol_text(&entry.content);
                    if !content.trim().is_empty() {
                        messages.push(ChatMessage {
                            role: MessageRole::User,
                            content,
                            timestamp_ms: now_epoch_ms(),
                        });
                    }
                }
                "assistant" => {
                    let (content, _) = sanitize_model_protocol_text(&entry.content);
                    if !content.trim().is_empty() {
                        messages.push(ChatMessage {
                            role: MessageRole::Assistant,
                            content,
                            timestamp_ms: now_epoch_ms(),
                        });
                    }
                }
                _ => {}
            }
        }
    }
    if !messages.is_empty() {
        let entry = state
            .session_live_views
            .entry(session_id.to_string())
            .or_default();
        if entry.messages.is_empty() {
            entry.messages = messages;
        }
        if state.session_live_views.len() > MAX_CACHED_SESSION_LIVE_VIEWS {
            prune_inactive_live_views(
                &mut state.session_live_views,
                MAX_CACHED_SESSION_LIVE_VIEWS,
            );
        }
    }
}

fn handle_mention_picker_key(state: &mut TuiState, key: &KeyEvent) -> bool {
    let Some(picker) = state.bots.mention_picker.clone() else {
        return false;
    };
    let candidates = matching_mention_targets(state, &picker.query);
    if candidates.is_empty() {
        state.bots.mention_picker = None;
        return false;
    }
    let no_mod = !key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
        && !key.modifiers.contains(KeyModifiers::SHIFT);
    match key.code {
        KeyCode::Esc => {
            state.bots.mention_picker = None;
            true
        }
        KeyCode::Up if no_mod => {
            if let Some(p) = state.bots.mention_picker.as_mut() {
                p.selected = p.selected.saturating_sub(1);
            }
            true
        }
        KeyCode::Down if no_mod => {
            if let Some(p) = state.bots.mention_picker.as_mut() {
                p.selected = (p.selected + 1).min(candidates.len().saturating_sub(1));
            }
            true
        }
        KeyCode::Tab | KeyCode::Enter if no_mod => {
            let idx = picker.selected.min(candidates.len().saturating_sub(1));
            apply_mention_completion(state, &candidates[idx])
        }
        _ => false,
    }
}

/// 处理 Bots 模式 Normal 态专属按键（裸方向键完全留给输入框，不再与选卡冲突）：
/// 1. `@搭档` 补全浮层导航/确认/关闭；
/// 2. `Esc` 优先退出右栏详情，其次关闭左栏目标任务视图（均不中断主理流式输出）；
/// 3. 左栏目标任务视图开启时，`PageUp`/`PageDown` 滚动目标任务面板；
/// 4. 输入框为空且在网格态时，`Enter` 原地展开选中智能体轮次详情。
pub fn handle_bots_normal_key(
    state: &mut TuiState,
    control_plane: &HostControlPlane,
    key: &KeyEvent,
    term_w: u16,
    term_h: u16,
) -> bool {
    if !is_bots_active(state, term_w, term_h) {
        return false;
    }

    if handle_mention_picker_key(state, key) {
        return true;
    }

    if key.code == KeyCode::Esc {
        if state.bots.exit_detail() {
            return true;
        }
        if state.bots.close_goal_tasks() {
            return true;
        }
    }

    if state.bots.show_goal_tasks {
        match key.code {
            KeyCode::PageUp => {
                state.bots.goal_tasks_scroll = state.bots.goal_tasks_scroll.saturating_sub(6);
                return true;
            }
            KeyCode::PageDown => {
                state.bots.goal_tasks_scroll = state.bots.goal_tasks_scroll.saturating_add(6);
                return true;
            }
            _ => {}
        }
    }

    if !state.input_buffer.is_empty()
        || key.modifiers.contains(KeyModifiers::CONTROL)
        || key.modifiers.contains(KeyModifiers::ALT)
        || key.modifiers.contains(KeyModifiers::SHIFT)
    {
        return false;
    }

    if key.code == KeyCode::Enter && matches!(state.bots.focus, BotsFocus::Grid) {
        let cards = project_right_cards(state, now_epoch_ms());
        if cards.is_empty() {
            return false;
        }
        state.bots.clamp_selection(cards.len());
        if let Some(card) = cards.get(state.bots.selected_index) {
            if let Some(sid) = card.session_id.as_deref() {
                hydrate_bots_detail_if_needed(state, control_plane, sid);
            }
            state.bots.enter_detail(card.key.clone());
            return true;
        }
    }

    false
}

/// Bots 模式下是否存在活跃动画/运行中智能体（供主循环时钟驱动门控使用，全员空闲时 0 唤醒）。
#[must_use]
pub fn has_active_bots_animation(state: &TuiState) -> bool {
    if state.bots.mode != ViewMode::Bots
        || state.mode != InteractionMode::Normal
        || state.task_center.is_some()
    {
        return false;
    }
    let lead = project_lead_card(state);
    let right = project_right_cards(state, now_epoch_ms());
    has_any_animating_agent(&lead, &right)
}

/// 按 500ms 节拍推进 Bots 像素头像动效；全员空闲/异常或非 Bots 模式时严格返回 `false`（零重绘）。
pub fn tick_bots_avatar_animation(
    state: &mut TuiState,
    elapsed_ms: u64,
    term_w: u16,
    term_h: u16,
) -> bool {
    if !is_bots_active(state, term_w, term_h) {
        return false;
    }
    let lead = project_lead_card(state);
    let right = project_right_cards(state, now_epoch_ms());
    let animating = has_any_animating_agent(&lead, &right);
    state
        .bots
        .advance_avatar_frame_if_due(elapsed_ms, animating)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::protocol::{AgentRosterEntry, AgentRosterState};

    fn state_with_teammates() -> TuiState {
        let mut state = TuiState::default();
        state.bots.mode = ViewMode::Bots;
        state.bots.last_grid_cols = 2;
        state.agent_roster_state = Some(AgentRosterState::new(vec![
            AgentRosterEntry {
                target: "lead".into(),
                name: "Lead".into(),
                role: "lead".into(),
                status: "idle".into(),
                pending_inbox: 0,
                driving: false,
                session_id: Some("sess-lead".into()),
                model: None,
                started_at_ms: None,
                finished_at_ms: None,
                last_error: None,
            },
            AgentRosterEntry {
                target: "frontend".into(),
                name: "Frontend".into(),
                role: "ui".into(),
                status: "idle".into(),
                pending_inbox: 0,
                driving: false,
                session_id: Some("sess-fe".into()),
                model: None,
                started_at_ms: None,
                finished_at_ms: None,
                last_error: None,
            },
            AgentRosterEntry {
                target: "backend".into(),
                name: "Backend".into(),
                role: "api".into(),
                status: "idle".into(),
                pending_inbox: 0,
                driving: false,
                session_id: Some("sess-be".into()),
                model: None,
                started_at_ms: None,
                finished_at_ms: None,
                last_error: None,
            },
            AgentRosterEntry {
                target: "qa".into(),
                name: "qa".into(),
                role: "test".into(),
                status: "idle".into(),
                pending_inbox: 0,
                driving: false,
                session_id: Some("sess-qa".into()),
                model: None,
                started_at_ms: None,
                finished_at_ms: None,
                last_error: None,
            },
        ]));
        state
    }

    #[test]
    fn extract_active_mention_query_respects_cjk_char_cursor_and_boundaries() {
        assert_eq!(
            extract_active_mention_query("@fr", 3),
            Some((0, 3, "fr".into()))
        );
        let cjk = "先看 @ba";
        assert_eq!(
            extract_active_mention_query(cjk, cjk.chars().count()),
            Some(("先看 ".len(), cjk.len(), "ba".into()))
        );
        assert_eq!(extract_active_mention_query("user@host.com", 9), None);
        assert_eq!(
            extract_active_mention_query("@frontend 已完成", "@frontend 已完成".chars().count()),
            None
        );
    }

    #[test]
    fn mention_picker_cjk_prefix_completion_keeps_char_cursor_invariant() {
        let mut state = state_with_teammates();
        state.set_input("先看 @ba");
        sync_mention_picker(&mut state);
        assert_eq!(
            state.bots.mention_picker,
            Some(MentionPickerState {
                query: "ba".into(),
                selected: 0,
            })
        );
        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        assert!(handle_mention_picker_key(&mut state, &tab));
        assert_eq!(state.input_buffer, "先看 @backend ");
        assert_eq!(state.input_cursor, "先看 @backend ".chars().count());
        assert!(state.bots.mention_picker.is_none());
    }

    #[test]
    fn mention_picker_sync_navigate_complete_and_esc_dismiss() {
        let mut state = state_with_teammates();
        state.set_input("@");
        sync_mention_picker(&mut state);
        assert_eq!(
            state.bots.mention_picker,
            Some(MentionPickerState {
                query: String::new(),
                selected: 0,
            })
        );

        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        assert!(handle_mention_picker_key(&mut state, &down));
        assert_eq!(state.bots.mention_picker.as_ref().unwrap().selected, 1);

        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        assert!(handle_mention_picker_key(&mut state, &tab));
        assert_eq!(state.input_buffer, "@backend ");
        assert_eq!(state.input_cursor, "@backend ".chars().count());
        assert!(state.bots.mention_picker.is_none());

        state.set_input("@q");
        sync_mention_picker(&mut state);
        assert!(state.bots.mention_picker.is_some());
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        assert!(handle_mention_picker_key(&mut state, &esc));
        assert!(state.bots.mention_picker.is_none());
        assert_eq!(state.input_buffer, "@q");
    }

    #[test]
    fn bare_teammate_mention_is_intercepted_without_sending_to_lead() {
        let mut state = state_with_teammates();
        assert!(try_dispatch_teammate_mention(&mut state, "@frontend"));
        assert_eq!(state.input_buffer, "@frontend ");
        assert!(
            state
                .status_notice
                .as_ref()
                .is_some_and(|(msg, _)| msg.contains("@frontend"))
        );
    }

    #[test]
    fn localized_chinese_teammate_name_matches_mention_picker_and_dispatch() {
        let state = TuiState {
            agent_roster_state: Some(AgentRosterState::new(vec![AgentRosterEntry {
            target: "frontend".into(),
            name: "frontend".into(),
            role: "ui".into(),
            status: "idle".into(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("sess-fe".into()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        }])),
            ..Default::default()
        };
        assert_eq!(matching_mention_targets(&state, "前"), vec!["frontend"]);
        assert_eq!(
            parse_teammate_mention_command("@前端 修一下配色", &state),
            Some(("frontend".to_string(), "修一下配色".to_string()))
        );
    }

    #[test]
    fn parse_teammate_mention_command_validates_target_and_body() {
        let state = state_with_teammates();
        assert_eq!(
            parse_teammate_mention_command("@FRONTEND 修一下配色", &state),
            Some(("frontend".into(), "修一下配色".into()))
        );
        assert_eq!(parse_teammate_mention_command("@lead 你好", &state), None);
        assert_eq!(
            parse_teammate_mention_command("@unknown 你好", &state),
            None
        );
        assert_eq!(
            parse_teammate_mention_command("@frontend   ", &state),
            None
        );
    }

    #[test]
    fn ctrl_arrows_navigate_cards_even_with_draft_and_bare_arrows_stay_in_composer() {
        let mut state = state_with_teammates();
        state.set_input("正在编辑草稿");
        let cp = HostControlPlane::default();

        // 裸方向键绝不被 Bots 选卡拦截（留给输入框光标移动）
        assert!(!handle_bots_top_level_shortcut(
            &mut state,
            &cp,
            &KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            120,
            32
        ));
        assert!(!handle_bots_normal_key(
            &mut state,
            &cp,
            &KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            120,
            32
        ));
        assert_eq!(state.bots.selected_index, 0);

        // Ctrl+方向键即使输入框有草稿也能选卡
        assert!(handle_bots_top_level_shortcut(
            &mut state,
            &cp,
            &KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL),
            120,
            32
        ));
        assert_eq!(state.bots.selected_index, 1);

        assert!(handle_bots_top_level_shortcut(
            &mut state,
            &cp,
            &KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL),
            120,
            32
        ));
        assert_eq!(state.bots.selected_index, 2);

        // 清空草稿后 Enter 进入详情，Ctrl+↑/↓ 滚动详情，Esc 返回网格
        state.clear_input();
        assert!(handle_bots_normal_key(
            &mut state,
            &cp,
            &KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            120,
            32
        ));
        assert!(state.bots.is_in_detail());

        assert!(handle_bots_top_level_shortcut(
            &mut state,
            &cp,
            &KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL),
            120,
            32
        ));
        assert!(matches!(
            state.bots.focus,
            BotsFocus::Detail {
                scroll_offset: 2,
                stick_to_bottom: false,
                ..
            }
        ));

        assert!(handle_bots_normal_key(
            &mut state,
            &cp,
            &KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            120,
            32
        ));
        assert_eq!(state.bots.focus, BotsFocus::Grid);
    }

    #[test]
    fn bots_blocks_stream_shortcuts_and_routes_ctrl_o_to_goal_tasks() {
        let mut state = state_with_teammates();
        let cp = HostControlPlane::default();

        // Ctrl+O 切换左栏目标任务，不改 hide_process
        assert!(!state.hide_process);
        assert!(handle_bots_top_level_shortcut(
            &mut state,
            &cp,
            &KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            120,
            32
        ));
        assert!(state.bots.show_goal_tasks);
        assert!(!state.hide_process);

        // Esc 可关闭目标任务面板
        assert!(handle_bots_normal_key(
            &mut state,
            &cp,
            &KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            120,
            32
        ));
        assert!(!state.bots.show_goal_tasks);

        // 消息流专属快捷键在 Bots 模式下被屏蔽
        for blocked in [
            KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('m'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT),
        ] {
            assert!(
                handle_bots_top_level_shortcut(&mut state, &cp, &blocked, 120, 32),
                "Bots 模式应屏蔽消息流快捷键: {blocked:?}"
            );
        }

        // Ctrl+L / Ctrl+C / 输入框编辑 Ctrl+U 不应被屏蔽
        for allowed in [
            KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL),
        ] {
            assert!(
                !handle_bots_top_level_shortcut(&mut state, &cp, &allowed, 120, 32),
                "Bots 模式不应屏蔽通用/编辑快捷键: {allowed:?}"
            );
        }
    }

    #[test]
    fn avatar_tick_zero_redraw_when_all_idle_and_ticks_when_busy() {
        let mut state = state_with_teammates();
        assert!(!tick_bots_avatar_animation(&mut state, 600, 120, 32));
        assert_eq!(state.bots.avatar_frame, 0);

        state.is_streaming = true;
        assert!(tick_bots_avatar_animation(&mut state, 600, 120, 32));
        assert_eq!(state.bots.avatar_frame, 1);
        assert!(!tick_bots_avatar_animation(&mut state, 800, 120, 32));
        assert!(tick_bots_avatar_animation(&mut state, 900, 120, 32));
        assert_eq!(state.bots.avatar_frame, 2);

        assert!(!tick_bots_avatar_animation(&mut state, 2000, 80, 32));
        assert_eq!(state.bots.avatar_frame, 2);
    }

    #[test]
    fn bots_blocks_extra_modifier_stream_shortcuts_and_yields_ctrl_arrows_in_sub_session() {
        assert!(is_blocked_stream_shortcut_in_bots(&KeyEvent::new(
            KeyCode::Char('s'),
            KeyModifiers::ALT | KeyModifiers::CONTROL
        )));
        assert!(is_blocked_stream_shortcut_in_bots(&KeyEvent::new(
            KeyCode::Char('t'),
            KeyModifiers::ALT | KeyModifiers::CONTROL
        )));
        assert!(is_blocked_stream_shortcut_in_bots(&KeyEvent::new(
            KeyCode::Char('r'),
            KeyModifiers::ALT | KeyModifiers::CONTROL
        )));

        let mut state = TuiState::default();
        state.bots.mode = ViewMode::Bots;
        state.sub_session = Some(crate::tui::SubSessionContext {
            target: "sub-1".into(),
            name: "frontend".into(),
            role: "teammate".into(),
            position: Some((1, 1)),
            showing_placeholder: false,
        });
        let cp = HostControlPlane::new();
        assert!(!handle_bots_top_level_shortcut(
            &mut state,
            &cp,
            &KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL),
            140,
            40,
        ));
        assert!(!handle_bots_top_level_shortcut(
            &mut state,
            &cp,
            &KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL),
            140,
            40,
        ));
    }
}
