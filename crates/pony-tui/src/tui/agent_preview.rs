//! 流式期子智能体/队友会话**只读预览**模态面板（P2）。
//!
//! 为什么需要：主会话处于流式输出或轮次在飞态时，直接切换 `state.session_id` 会撕裂在飞轮次，
//! 因此被 `sub_session_switch_blocked` 拦截。但用户最需要查看子智能体进展的时机恰恰是主会话等待
//! 子智能体返回的流式期。本模块在不修改 `state.session_id`、`state.messages` 或打断流式轮次的前提下，
//! 以只读覆盖层渲染目标子会话的最新状态、工具调用与消息快照，并随 500ms 心跳自动刷新。

use pony_agent_core::agent::control_plane::{HostControlPlane, SessionRuntimeViewQuery};
use pony_agent_core::agent::orchestration::SubagentRunStatus;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;

use super::{
    format_tool_display, history_tool_detail, interrupted_record_status_line,
    sanitize_model_protocol_text, theme, wrap_line, AgentPick, InteractionMode, TuiState,
};

/// 只读预览中的单条消息/工具记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPreviewEntry {
    pub role_label: &'static str,
    pub body: String,
}

/// 子智能体/队友只读预览状态（仅在 `InteractionMode::AgentPreview` 下激活）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPreviewState {
    pub session_id: String,
    pub title: String,
    pub status_label: String,
    pub entries: Vec<AgentPreviewEntry>,
    pub scroll: usize,
    pub follow_tail: bool,
    pub last_viewport_rows: usize,
    pub last_total_lines: usize,
}

impl AgentPreviewState {
    pub fn new(session_id: String, title: String, status_label: String) -> Self {
        Self {
            session_id,
            title,
            status_label,
            entries: Vec::new(),
            scroll: 0,
            follow_tail: true,
            last_viewport_rows: 1,
            last_total_lines: 0,
        }
    }
}

fn subagent_status_label(status: SubagentRunStatus) -> &'static str {
    match status {
        SubagentRunStatus::Running => "运行中",
        SubagentRunStatus::WaitingApproval => "等待审批",
        SubagentRunStatus::Completed => "已完成",
        SubagentRunStatus::Failed => "已失败",
    }
}

fn teammate_status_text(status: &str, driving: bool) -> &'static str {
    if status.eq_ignore_ascii_case("failed") {
        "已失败"
    } else if status.eq_ignore_ascii_case("interrupted") {
        "已中断"
    } else if driving || status.eq_ignore_ascii_case("running") {
        "运行中"
    } else if status.eq_ignore_ascii_case("provisioning") {
        "启动中"
    } else if status.eq_ignore_ascii_case("inactive") {
        "已停用"
    } else {
        "待命中"
    }
}

fn resolve_live_status(state: &TuiState, session_id: &str) -> Option<String> {
    if let Some(run) = state
        .subagent_runs
        .iter()
        .find(|run| run.session_id == session_id)
    {
        return Some(subagent_status_label(run.status).to_string());
    }
    if let Some(roster) = state.agent_roster_state.as_ref() {
        if let Some(entry) = roster
            .entries
            .iter()
            .find(|entry| entry.session_id.as_deref() == Some(session_id))
        {
            return Some(teammate_status_text(&entry.status, entry.driving).to_string());
        }
    }
    None
}

fn sanitize_title_fragment(raw: &str) -> String {
    let single_line = raw.replace(['\r', '\n'], " ");
    super::jobs_panel::job_output_sanitizer::strip_ansi_and_controls(&single_line)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn sanitize_preview_text(raw: &str) -> String {
    let (cleaned, _) = sanitize_model_protocol_text(raw);
    cleaned
        .lines()
        .map(super::jobs_panel::job_output_sanitizer::strip_ansi_and_controls)
        .collect::<Vec<_>>()
        .join("\n")
}

fn snapshot_entries_for_session(
    state: &TuiState,
    control_plane: &HostControlPlane,
    session_id: &str,
) -> Vec<AgentPreviewEntry> {
    let _ = control_plane.hydrate_session(session_id);
    let runtime_view = control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
        session_id: Some(session_id.to_string()),
        turn_id: None,
        node_id: None,
        run_id: None,
    });
    let session = runtime_view.session;
    let mut trace_map = std::collections::HashMap::new();
    for trace in &session.turn_trace_history {
        trace_map.insert(trace.turn_id.as_str(), trace);
    }

    let mut entries = Vec::new();
    for hist in &session.history {
        match hist.role.as_str() {
            "user" => {
                let body = sanitize_preview_text(&hist.content);
                if !body.trim().is_empty() {
                    entries.push(AgentPreviewEntry {
                        role_label: "任务",
                        body,
                    });
                }
            }
            "assistant" => {
                if let Some(trace) = hist.turn_id.as_deref().and_then(|id| trace_map.get(id)) {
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
                        entries.push(AgentPreviewEntry {
                            role_label: "工具",
                            body: super::jobs_panel::job_output_sanitizer::strip_ansi_and_controls(&formatted),
                        });
                    }
                }
                if interrupted_record_status_line(&hist.content, hist.kind).is_some() {
                    continue;
                }
                let body = sanitize_preview_text(&hist.content);
                if !body.trim().is_empty() {
                    entries.push(AgentPreviewEntry {
                        role_label: "助手",
                        body,
                    });
                }
            }
            _ => {}
        }
    }

    if entries.is_empty() {
        for msg in runtime_view.message_state.messages {
            let role_label = match msg.role.as_str() {
                "user" => "任务",
                "assistant" => "助手",
                "tool" | "tool_call" | "tool_result" => "工具",
                _ => continue,
            };
            let body = if role_label == "工具" {
                let formatted = format_tool_display(
                    msg.tool_name.as_deref().unwrap_or("tool"),
                    msg.display_name_zh.as_deref(),
                    msg.detail.as_deref(),
                    msg.status.as_deref(),
                );
                super::jobs_panel::job_output_sanitizer::strip_ansi_and_controls(&formatted)
            } else {
                sanitize_preview_text(&msg.content)
            };
            if !body.trim().is_empty() {
                entries.push(AgentPreviewEntry { role_label, body });
            }
        }
    }

    if let Some(run) = state
        .subagent_runs
        .iter()
        .find(|run| run.session_id == session_id)
    {
        if let Some(err) = run
            .error
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            entries.push(AgentPreviewEntry {
                role_label: "错误",
                body: super::jobs_panel::job_output_sanitizer::strip_ansi_and_controls(err),
            });
        }
    }

    entries
}

/// 打开选中 Agent 的只读预览覆盖层（不改 `state.session_id`、不打断主会话流式轮次）。
pub(crate) fn open_agent_preview(
    state: &mut TuiState,
    control_plane: &HostControlPlane,
    pick: &AgentPick,
) -> bool {
    let (session_id, title, status_label) = match pick {
        AgentPick::ReturnToMain => return false,
        AgentPick::Subagent { session_id } => {
            let run = state
                .subagent_runs
                .iter()
                .find(|r| r.session_id == *session_id);
            let desc = run
                .map(|r| sanitize_title_fragment(&r.description))
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| "子智能体".to_string());
            let status = run
                .map(|r| subagent_status_label(r.status))
                .unwrap_or("只读");
            (
                session_id.clone(),
                format!("子智能体 · {desc}"),
                status.to_string(),
            )
        }
        AgentPick::Teammate { target, session_id } => {
            let entry = state.agent_roster_state.as_ref().and_then(|roster| {
                roster
                    .entries
                    .iter()
                    .find(|entry| entry.target == *target)
            });
            let name = entry
                .map(|e| {
                    format!(
                        "{}（{}）",
                        sanitize_title_fragment(&e.name),
                        sanitize_title_fragment(&e.role)
                    )
                })
                .unwrap_or_else(|| sanitize_title_fragment(target));
            let status = entry
                .map(|e| teammate_status_text(&e.status, e.driving))
                .unwrap_or("只读");
            (
                session_id.clone(),
                format!("队友 · {name}"),
                status.to_string(),
            )
        }
    };

    let entries = snapshot_entries_for_session(state, control_plane, &session_id);
    let mut preview = AgentPreviewState::new(session_id, title, status_label);
    preview.entries = entries;
    state.agent_preview = Some(preview);
    state.begin_overlay(InteractionMode::AgentPreview);
    true
}

/// 500ms 周期刷新只读预览内容（仅在 `InteractionMode::AgentPreview` 下执行）。
pub(crate) fn refresh_agent_preview(
    state: &mut TuiState,
    control_plane: &HostControlPlane,
) -> bool {
    if state.mode != InteractionMode::AgentPreview {
        return false;
    }
    let Some(session_id) = state
        .agent_preview
        .as_ref()
        .map(|preview| preview.session_id.clone())
    else {
        return false;
    };
    let next_status = resolve_live_status(state, &session_id);
    let next_entries = snapshot_entries_for_session(state, control_plane, &session_id);
    let Some(preview) = state.agent_preview.as_mut() else {
        return false;
    };
    let mut dirty = false;
    if let Some(status) = next_status {
        if preview.status_label != status {
            preview.status_label = status;
            dirty = true;
        }
    }
    if preview.entries != next_entries {
        preview.entries = next_entries;
        dirty = true;
    }
    dirty
}

pub(crate) fn close_agent_preview(state: &mut TuiState) {
    state.agent_preview = None;
    if state.mode == InteractionMode::AgentPreview {
        state.end_overlay();
    }
}

pub(crate) fn scroll_agent_preview(state: &mut TuiState, delta: isize) {
    let Some(preview) = state.agent_preview.as_mut() else {
        return;
    };
    let max_scroll = preview
        .last_total_lines
        .saturating_sub(preview.last_viewport_rows.max(1));
    if delta < 0 {
        preview.follow_tail = false;
        preview.scroll = preview.scroll.saturating_sub(delta.unsigned_abs());
    } else if delta > 0 {
        let next = preview
            .scroll
            .saturating_add(delta.unsigned_abs())
            .min(max_scroll);
        preview.scroll = next;
        if next >= max_scroll {
            preview.follow_tail = true;
        }
    }
}

pub(crate) fn scroll_agent_preview_top(state: &mut TuiState) {
    if let Some(preview) = state.agent_preview.as_mut() {
        preview.follow_tail = false;
        preview.scroll = 0;
    }
}

pub(crate) fn scroll_agent_preview_bottom(state: &mut TuiState) {
    if let Some(preview) = state.agent_preview.as_mut() {
        preview.follow_tail = true;
        preview.scroll = preview
            .last_total_lines
            .saturating_sub(preview.last_viewport_rows.max(1));
    }
}

fn build_preview_lines(preview: &AgentPreviewState, width: usize) -> Vec<Line<'static>> {
    let body_w = width.max(1);
    if preview.entries.is_empty() {
        let placeholder = Line::from(Span::styled(
            "子会话已启动，暂无持久化消息输出（每 500ms 自动刷新）…",
            Style::default().fg(theme::MUTED),
        ));
        return wrap_line(&placeholder, body_w);
    }
    let mut out = Vec::new();
    for (idx, entry) in preview.entries.iter().enumerate() {
        if idx > 0 {
            out.push(Line::default());
        }
        let role_style = match entry.role_label {
            "任务" => Style::default().fg(theme::ACCENT).add_modifier(Modifier::BOLD),
            "工具" => Style::default().fg(theme::MUTED),
            "错误" => Style::default().fg(theme::DANGER).add_modifier(Modifier::BOLD),
            _ => Style::default().fg(theme::SUCCESS).add_modifier(Modifier::BOLD),
        };
        let header = Line::from(vec![Span::styled(
            format!("[{}]", entry.role_label),
            role_style,
        )]);
        out.push(header);
        for raw_line in entry.body.lines() {
            let line = Line::from(Span::styled(
                raw_line.to_string(),
                Style::default().fg(theme::INK),
            ));
            out.extend(wrap_line(&line, body_w));
        }
    }
    out
}

pub(crate) fn render_agent_preview(f: &mut Frame<'_>, area: Rect, state: &mut TuiState) {
    let Some(preview) = state.agent_preview.as_mut() else {
        return;
    };
    let modal_w = u16::try_from((u32::from(area.width) * 88) / 100)
        .unwrap_or(area.width)
        .max(40)
        .min(area.width);
    let modal_h = u16::try_from((u32::from(area.height) * 82) / 100)
        .unwrap_or(area.height)
        .max(10)
        .min(area.height);
    let x = area.x + area.width.saturating_sub(modal_w) / 2;
    let y = area.y + area.height.saturating_sub(modal_h) / 2;
    let modal = Rect::new(x, y, modal_w, modal_h);

    f.render_widget(Clear, modal);
    let title = format!(" {} · {}（只读预览） ", preview.title, preview.status_label);
    let block = Block::default()
        .title(Span::styled(
            title,
            Style::default()
                .fg(theme::ACCENT)
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme::ACCENT_DIM))
        .style(Style::default().bg(theme::CANVAS));
    let inner = block.inner(modal);
    f.render_widget(block, modal);
    if inner.height < 3 || inner.width < 10 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

    let subheader = Line::from(vec![
        Span::styled("主会话流式进行中 · 只读查看进展（本轮结束后可切入完整会话）", Style::default().fg(theme::MUTED)),
    ]);
    f.render_widget(Paragraph::new(subheader), chunks[0]);

    let body_width = usize::from(chunks[1].width);
    let viewport_rows = usize::from(chunks[1].height).max(1);
    let lines = build_preview_lines(preview, body_width);
    let total = lines.len();
    preview.last_viewport_rows = viewport_rows;
    preview.last_total_lines = total;
    let max_scroll = total.saturating_sub(viewport_rows);
    if preview.follow_tail {
        preview.scroll = max_scroll;
    } else {
        preview.scroll = preview.scroll.min(max_scroll);
    }

    let start = preview.scroll;
    let visible: Vec<Line<'static>> = lines.into_iter().skip(start).take(viewport_rows).collect();
    let end = (start + visible.len()).min(total);
    f.render_widget(Paragraph::new(visible), chunks[1]);

    let range_text = if total == 0 {
        "0-0/0".to_string()
    } else {
        format!("{}-{}/{}", start + 1, end, total)
    };
    let footer = Line::from(vec![
        Span::styled(
            "↑↓/滚轮 滚动 · g/G 顶底 · Esc/q 关闭",
            Style::default().fg(theme::GHOST),
        ),
        Span::styled(format!("  [{range_text}]"), Style::default().fg(theme::MUTED)),
    ]);
    f.render_widget(Paragraph::new(footer), chunks[2]);
}
