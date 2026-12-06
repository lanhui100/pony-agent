//! 后台作业详情覆盖层（Jobs 页签 `Enter` 打开）。
//!
//! 采用三段式固定布局（固定 Header / 可滚动日志正文 + 右侧细滚动条 / 固定 Footer）：
//! - Header 固定展示标题、状态/时长/退出码与命令（默认 2 行折叠，按 `e` 展开），滚动日志时不滚丢；
//! - 正文对原始输出做 ANSI / `\r` 进度条 / `\t` 清洗，保留左右留白并支持 `w` 切换折行；
//! - Footer 独立展示快捷键提示、当前行范围/总行数以及自动跟随状态。

use super::super::{
    InteractionMode, TuiState, blank, ellipsize_width, str_width, theme, wrap_line,
};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use super::{JobStatus, compact_command, format_elapsed, sync_jobs_from_registry};
use pony_agent_core::agent::jobs::{
    JOB_BUFFER_CAP, JobKillArgs, JobOutputArgs, job_kill_scoped, job_output_scoped,
};
use ratatui::widgets::{Block, BorderType, Borders};
use std::fmt::Write as _;

/// 详情页顶部操作提示（保留导出常量名兼容外部引用，实际渲染在底部 Footer）。
pub(crate) const JOB_DETAIL_OVERLAY_HINT: &str =
    "↑↓/滚轮 滚动 · w 折行 · c 复制 · x 终止 · r 刷新 · Esc 关闭";

/// 非运行态底部 Footer 提示（无需显示终止键）。
const JOB_DETAIL_IDLE_HINT: &str = "↑↓/滚轮 滚动 · w 折行 · c 复制 · r 刷新 · Esc 关闭";

/// 正文折行模式（使用枚举而非 bool 字段，语义清晰且避免触发 `struct_excessive_bools`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JobWrapMode {
    #[default]
    Wrap,
    NoWrap,
}

impl JobWrapMode {
    #[must_use]
    pub fn toggle(self) -> Self {
        match self {
            Self::Wrap => Self::NoWrap,
            Self::NoWrap => Self::Wrap,
        }
    }

    #[must_use]
    pub fn is_wrap(self) -> bool {
        matches!(self, Self::Wrap)
    }
}

/// 后台作业详情覆盖层的内存视图态（增量游标拉取，输出上限对齐 `JOB_BUFFER_CAP`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobDetailState {
    pub job_id: String,
    pub command: String,
    pub description: Option<String>,
    pub status: JobStatus,
    pub started_at: u64,
    pub exit_code: Option<i32>,
    pub output: String,
    pub cursor: usize,
    pub stdout_truncated: Option<bool>,
    pub stderr_truncated: Option<bool>,
    pub scroll: usize,
    pub follow_tail: bool,
    pub wrap_mode: JobWrapMode,
    pub command_expanded: bool,
    pub error: Option<String>,
}

impl JobDetailState {
    /// 详情标题：优先中文描述，否则精简命令。
    pub fn title(&self) -> String {
        match self.description.as_deref().map(str::trim) {
            Some(text) if !text.is_empty() => text.to_string(),
            _ => compact_command(&self.command),
        }
    }

    /// 将增量输出追加到缓冲区，超出 `JOB_BUFFER_CAP` 时按 UTF-8 字符边界丢弃头部旧文本。
    pub(crate) fn append_output(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        self.output.push_str(chunk);
        if self.output.len() > JOB_BUFFER_CAP {
            let mut cut = self.output.len() - JOB_BUFFER_CAP;
            while cut < self.output.len() && !self.output.is_char_boundary(cut) {
                cut += 1;
            }
            self.output.drain(..cut);
        }
    }
}

fn status_zh(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Running => "运行中",
        JobStatus::Completed => "已完成",
        JobStatus::Failed => "失败",
        JobStatus::Killed => "已终止",
    }
}

fn status_style(status: JobStatus) -> Style {
    match status {
        JobStatus::Running => Style::default().fg(theme::ACCENT),
        JobStatus::Completed => Style::default().fg(theme::SUCCESS),
        JobStatus::Failed => Style::default().fg(theme::DANGER),
        JobStatus::Killed => Style::default().fg(theme::MUTED),
    }
}

/// 清洗单行原始终端文本：剥离 ANSI CSI/OSC/ESC 转义序列、展开 `\t` 为 4 空格、去除其余 C0 控制符。
fn strip_ansi_and_controls(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    let mut chars = segment.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                // CSI: ESC [ ... final_byte (0x40..=0x7E)
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] ... (BEL or ST = ESC \)
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // 2-byte ESC sequence (e.g. ESC ( B, ESC M)
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if ch == '\t' {
            out.push_str("    ");
            continue;
        }
        if ch.is_control() {
            continue;
        }
        out.push(ch);
    }
    out
}

/// 将原始后台作业输出清洗为可读行列表：
/// 1. 统一 `\r\n` 为 `\n`；
/// 2. 同一行内含裸 `\r`（进度条/spinner 覆写）时保留最后一段非空覆写结果；
/// 3. 剥离 ANSI 控制序列、展开 `\t`、去除不可见控制字符。
pub(crate) fn sanitize_job_output_lines(raw: &str) -> Vec<String> {
    if raw.is_empty() {
        return Vec::new();
    }
    let normalized = raw.replace("\r\n", "\n");
    let mut result = Vec::new();
    for line in normalized.split('\n') {
        let effective = if line.contains('\r') {
            line.split('\r')
                .rev()
                .find(|part| !part.is_empty())
                .unwrap_or("")
        } else {
            line
        };
        result.push(strip_ansi_and_controls(effective));
    }
    // 保留尾部单换行以外的空行，去掉 split('\n') 末尾由 trailing `\n` 产生的多余空串。
    if normalized.ends_with('\n') && result.last().is_some_and(String::is_empty) {
        result.pop();
    }
    result
}

/// 打开当前选中后台作业的详情覆盖层（`Jobs` 页签 `Enter`）。
///
/// 严格通过 `job_output_scoped(..., Some(state.session_id))` 拉取（契约 B012），
/// 失败时写状态提示并留在抽屉，不打开空弹窗。
pub(crate) fn open_selected_job_detail(state: &mut TuiState) -> bool {
    let Some(center) = state.task_center.as_ref() else {
        return false;
    };
    let selected = center.selected_index;
    let Some(job) = state
        .jobs_state
        .as_ref()
        .and_then(|view| view.jobs.get(selected))
        .cloned()
    else {
        return false;
    };
    let args = JobOutputArgs {
        job_id: job.id.clone(),
        wait: Some(false),
        timeout_ms: None,
        offset: Some(0),
    };
    match job_output_scoped(args, Some(state.session_id.as_str())) {
        Ok(res) => {
            let mut detail = JobDetailState {
                job_id: job.id,
                command: job.command,
                description: job.description,
                status: JobStatus::from_wire(&res.status),
                started_at: job.started_at,
                exit_code: res.exit_code,
                output: String::new(),
                cursor: res.cursor,
                stdout_truncated: res.stdout_truncated,
                stderr_truncated: res.stderr_truncated,
                scroll: 0,
                follow_tail: true,
                wrap_mode: JobWrapMode::Wrap,
                command_expanded: false,
                error: None,
            };
            detail.append_output(&res.output);
            state.job_detail = Some(detail);
            state.mode = InteractionMode::JobDetail;
            true
        }
        Err(error) => {
            let msg = format!("无法读取后台任务详情: {error}");
            state.status_text.clone_from(&msg);
            state.status_notice = Some((msg, std::time::Instant::now()));
            false
        }
    }
}

/// 增量刷新当前打开的后台作业详情（利用 `cursor` 避免重复全量拷贝）。
///
/// 返回 `true` 表示详情有可见变更（新输出、状态/退出码/错误变化，或运行中需刷新时长），
/// 调用方据此置 `ctx.dirty = true` 以避免空闲态界面冻结。
pub(crate) fn refresh_job_detail(state: &mut TuiState) -> bool {
    if state.mode != InteractionMode::JobDetail {
        return false;
    }
    let Some((job_id, cursor)) = state
        .job_detail
        .as_ref()
        .map(|detail| (detail.job_id.clone(), detail.cursor))
    else {
        return false;
    };
    let args = JobOutputArgs {
        job_id,
        wait: Some(false),
        timeout_ms: None,
        offset: Some(cursor),
    };
    match job_output_scoped(args, Some(state.session_id.as_str())) {
        Ok(res) => {
            if let Some(detail) = state.job_detail.as_mut() {
                let next_status = JobStatus::from_wire(&res.status);
                let changed = detail.status != next_status
                    || detail.exit_code != res.exit_code
                    || detail.cursor != res.cursor
                    || !res.output.is_empty()
                    || detail.stdout_truncated != res.stdout_truncated
                    || detail.stderr_truncated != res.stderr_truncated
                    || detail.error.is_some()
                    || next_status.is_running();
                detail.status = next_status;
                detail.exit_code = res.exit_code;
                detail.cursor = res.cursor;
                detail.stdout_truncated = res.stdout_truncated;
                detail.stderr_truncated = res.stderr_truncated;
                detail.error = None;
                detail.append_output(&res.output);
                return changed;
            }
            false
        }
        Err(error) => {
            if let Some(detail) = state.job_detail.as_mut() {
                let changed = detail.error.as_deref() != Some(error.as_str());
                detail.error = Some(error);
                return changed;
            }
            false
        }
    }
}

/// 在详情覆盖层内终止当前查看的运行中作业（`x` / `Delete` / `Ctrl+K`）。
pub(crate) fn kill_detail_job(state: &mut TuiState) {
    let Some((job_id, label, is_running)) = state
        .job_detail
        .as_ref()
        .map(|d| (d.job_id.clone(), d.title(), d.status.is_running()))
    else {
        return;
    };
    if !is_running {
        let msg = "该后台任务已结束，无需终止".to_string();
        state.status_text.clone_from(&msg);
        state.status_notice = Some((msg, std::time::Instant::now()));
        return;
    }
    let args = JobKillArgs {
        job_id,
        reason: Some("用户从 TUI 任务详情终止".to_string()),
    };
    let notice = match job_kill_scoped(args, Some(state.session_id.as_str())) {
        Ok(res) if res.killed => format!("已终止后台任务：{label}"),
        Ok(_) => format!("后台任务已结束，无需终止：{label}"),
        Err(error) => format!("终止后台任务失败: {error}"),
    };
    state.status_text.clone_from(&notice);
    state.status_notice = Some((notice, std::time::Instant::now()));
    refresh_job_detail(state);
    sync_jobs_from_registry(state);
}

/// 滚动详情覆盖层输出区（向上滚自动关闭 `follow_tail`）。
pub(crate) fn scroll_job_detail(state: &mut TuiState, delta: isize) {
    let Some(detail) = state.job_detail.as_mut() else {
        return;
    };
    if delta < 0 {
        detail.follow_tail = false;
        detail.scroll = detail.scroll.saturating_sub(delta.unsigned_abs());
    } else if delta > 0 {
        detail.scroll = detail.scroll.saturating_add(delta.unsigned_abs());
    }
}

/// 跳转到详情覆盖层顶部。
pub(crate) fn scroll_job_detail_top(state: &mut TuiState) {
    if let Some(detail) = state.job_detail.as_mut() {
        detail.follow_tail = false;
        detail.scroll = 0;
    }
}

/// 跳转到详情覆盖层底部并开启自动跟随最新输出。
pub(crate) fn scroll_job_detail_bottom(state: &mut TuiState) {
    if let Some(detail) = state.job_detail.as_mut() {
        detail.follow_tail = true;
    }
}

/// 切换自动折行 / 单行截断模式（`w`）。
pub(crate) fn toggle_job_detail_wrap(state: &mut TuiState) {
    if let Some(detail) = state.job_detail.as_mut() {
        detail.wrap_mode = detail.wrap_mode.toggle();
    }
}

/// 切换顶部命令行的折叠 / 展开（`e`）。
pub(crate) fn toggle_job_detail_command_expand(state: &mut TuiState) {
    if let Some(detail) = state.job_detail.as_mut() {
        detail.command_expanded = !detail.command_expanded;
    }
}

/// 构造待复制到剪贴板的清洗后输出（若无输出则回退复制完整命令）。
pub(crate) fn detail_copy_payload(state: &TuiState) -> Option<(String, &'static str)> {
    let detail = state.job_detail.as_ref()?;
    let sanitized = sanitize_job_output_lines(&detail.output);
    if !sanitized.is_empty() {
        Some((sanitized.join("\n"), "已复制后台任务输出到剪贴板"))
    } else if !detail.command.trim().is_empty() {
        Some((detail.command.clone(), "暂无输出，已复制命令到剪贴板"))
    } else {
        None
    }
}

/// 详情覆盖层的纯文本行（无 `Frame` 依赖，供单测与诊断读取）。
#[cfg(test)]
pub(crate) fn detail_render_lines(state: &TuiState) -> Vec<String> {
    let Some(detail) = state.job_detail.as_ref() else {
        return vec!["暂无后台任务详情".to_string()];
    };
    let mut lines = Vec::new();
    let mut meta = format!("状态 {} {}", detail.status.glyph(), status_zh(detail.status));
    if detail.status.is_running() {
        let elapsed = format_elapsed(detail.started_at);
        if !elapsed.is_empty() {
            let _ = write!(meta, " · 已运行 {elapsed}");
        }
    }
    if let Some(code) = detail.exit_code {
        let _ = write!(meta, " · 退出码 {code}");
    }
    lines.push(meta);
    lines.push(format!("命令 {}", detail.command));
    if detail.stdout_truncated == Some(true) || detail.stderr_truncated == Some(true) {
        lines.push("提示 输出超过缓冲上限，已保留最新部分".to_string());
    }
    if let Some(err) = detail.error.as_deref() {
        lines.push(format!("刷新失败 {err}"));
    }
    lines.push(String::new());
    let sanitized = sanitize_job_output_lines(&detail.output);
    if sanitized.is_empty() {
        lines.push("（暂无输出）".to_string());
    } else {
        lines.extend(sanitized);
    }
    lines
}

/// 构造顶栏右侧的状态徽标文案（例：`● 运行中 · 12s` / `✔ 已完成 · exit 0`）。
fn build_status_badge(detail: &JobDetailState) -> String {
    let mut badge = format!("{} {}", detail.status.glyph(), status_zh(detail.status));
    if detail.status.is_running() {
        let elapsed = format_elapsed(detail.started_at);
        if !elapsed.is_empty() {
            let _ = write!(badge, " · {elapsed}");
        }
    }
    if let Some(code) = detail.exit_code {
        let _ = write!(badge, " · exit {code}");
    }
    badge
}

/// 构造固定 Header 元数据行（命令 + 截断/刷新错误提示）。
fn build_meta_header_lines(detail: &JobDetailState, inner_w: usize) -> Vec<Line<'static>> {
    let mut rows: Vec<Line<'static>> = Vec::new();
    let content_w = inner_w.saturating_sub(4).max(8);
    let cmd_clean = detail
        .command
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let prefix = "命令  ";
    let full_cmd_line = Line::from(vec![
        Span::styled(prefix, Style::default().fg(theme::MUTED)),
        Span::styled(cmd_clean, Style::default().fg(theme::INK_SOFT)),
    ]);
    let wrapped_cmd = wrap_line(&full_cmd_line, content_w);
    let max_cmd_rows = if detail.command_expanded { 6 } else { 2 };
    let cmd_overflowed = wrapped_cmd.len() > max_cmd_rows;
    for (idx, line) in wrapped_cmd.into_iter().take(max_cmd_rows).enumerate() {
        let mut spans = vec![Span::raw("  ")];
        if cmd_overflowed && idx + 1 == max_cmd_rows {
            let hint_tag = " … (e 展开)";
            let plain: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            let avail = content_w.saturating_sub(str_width(hint_tag)).max(4);
            spans.push(Span::styled(
                ellipsize_width(&plain, avail),
                Style::default().fg(theme::INK_SOFT),
            ));
            spans.push(Span::styled(hint_tag, Style::default().fg(theme::GHOST)));
        } else {
            spans.extend(line.spans);
        }
        rows.push(Line::from(spans));
    }

    if detail.stdout_truncated == Some(true) || detail.stderr_truncated == Some(true) {
        let warn_text = ellipsize_width(
            "输出超过缓冲上限，已保留最新部分",
            content_w.saturating_sub(6).max(4),
        );
        rows.push(Line::from(vec![
            Span::raw("  "),
            Span::styled("提示  ", Style::default().fg(theme::WARN)),
            Span::styled(warn_text, Style::default().fg(theme::WARN)),
        ]));
    }
    if let Some(err) = detail.error.as_deref() {
        let err_text = ellipsize_width(err, content_w.saturating_sub(10).max(4));
        rows.push(Line::from(vec![
            Span::raw("  "),
            Span::styled("刷新失败  ", Style::default().fg(theme::DANGER)),
            Span::styled(err_text, Style::default().fg(theme::DANGER)),
        ]));
    }
    rows
}

/// 构造可滚动日志正文的渲染行（已做 ANSI/`\r`/`\t` 清洗 + 折行或单行截断 + 左侧 2 列留白）。
fn build_log_body_lines(detail: &JobDetailState, content_w: usize) -> Vec<Line<'static>> {
    let sanitized = sanitize_job_output_lines(&detail.output);
    if sanitized.is_empty() {
        return vec![Line::from(vec![
            Span::raw("  "),
            Span::styled("（暂无输出）", Style::default().fg(theme::GHOST)),
        ])];
    }

    let mut out: Vec<Line<'static>> = Vec::with_capacity(sanitized.len());
    let text_style = Style::default().fg(theme::INK);
    for raw_line in sanitized {
        if raw_line.is_empty() {
            out.push(blank());
            continue;
        }
        if detail.wrap_mode.is_wrap() {
            for wrapped in wrap_line(&Line::from(Span::styled(raw_line, text_style)), content_w) {
                let mut spans = Vec::with_capacity(wrapped.spans.len() + 1);
                spans.push(Span::raw("  "));
                spans.extend(wrapped.spans);
                out.push(Line::from(spans));
            }
        } else {
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(ellipsize_width(&raw_line, content_w), text_style),
            ]));
        }
    }
    out
}

/// 计算并渲染右侧 1 列细滚动条（仅在内容超出可视区时绘制）。
fn render_thin_scrollbar(
    f: &mut Frame<'_>,
    bar_area: Rect,
    total_lines: usize,
    visible_lines: usize,
    scroll: usize,
) {
    if bar_area.width == 0 || bar_area.height == 0 || total_lines <= visible_lines {
        return;
    }
    let track_h = usize::from(bar_area.height);
    let thumb_h = ((visible_lines * track_h) / total_lines).clamp(1, track_h);
    let max_scroll = total_lines.saturating_sub(visible_lines).max(1);
    let max_top = track_h.saturating_sub(thumb_h);
    let thumb_top = (scroll.min(max_scroll) * max_top) / max_scroll;
    let thumb_end = thumb_top + thumb_h;

    let lines: Vec<Line<'static>> = (0..track_h)
        .map(|row| {
            if row >= thumb_top && row < thumb_end {
                Line::from(Span::styled("┃", Style::default().fg(theme::ACCENT)))
            } else {
                Line::from(Span::styled("│", Style::default().fg(theme::HAIRLINE)))
            }
        })
        .collect();
    f.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme::SURFACE)),
        bar_area,
    );
}

/// 计算居中弹窗矩形（88% 屏宽上限 144 列 × 86% 屏高）并清底绘制圆角边框，返回内部区域。
fn draw_detail_frame(f: &mut Frame<'_>, area: Rect) -> Rect {
    let max_w = area.width.saturating_sub(4).max(24).min(area.width);
    let desired_w = u16::try_from((u32::from(area.width) * 88) / 100).unwrap_or(max_w);
    let pw = desired_w.min(144).min(max_w).max(24u16.min(max_w));

    let max_h = area.height.saturating_sub(2).max(10).min(area.height);
    let desired_h = u16::try_from((u32::from(area.height) * 86) / 100).unwrap_or(max_h);
    let ph = desired_h.min(max_h).max(10u16.min(max_h));

    let rect = Rect {
        x: area.x + (area.width.saturating_sub(pw)) / 2,
        y: area.y + (area.height.saturating_sub(ph)) / 2,
        width: pw,
        height: ph,
    };

    // 水平外扩 1 列清底，防止底图半个 CJK 宽字符反覆盖圆角边框。
    let screen = f.area();
    let clear_left = rect.x.saturating_sub(1).max(screen.x);
    let clear_right = rect
        .x
        .saturating_add(rect.width)
        .saturating_add(1)
        .min(screen.x.saturating_add(screen.width));
    let clear_area = Rect {
        x: clear_left,
        y: rect.y,
        width: clear_right.saturating_sub(clear_left),
        height: rect.height,
    };
    f.render_widget(ratatui::widgets::Clear, clear_area);
    f.render_widget(
        Block::default().style(Style::default().bg(theme::CANVAS)),
        clear_area,
    );

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::HAIRLINE))
        .style(Style::default().bg(theme::SURFACE));
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    inner
}

/// 底部 Footer 所需的滚动视口指标。
#[derive(Clone, Copy)]
struct DetailFooterMetrics {
    scroll: usize,
    visible: usize,
    total_lines: usize,
    is_following: bool,
}

/// 渲染底部 2 行固定 Footer（分隔线 + 左侧操作提示 + 右侧行范围/折行/跟随状态）。
fn render_detail_footer(
    f: &mut Frame<'_>,
    footer_area: Rect,
    detail: &JobDetailState,
    divider_line: Line<'static>,
    metrics: DetailFooterMetrics,
) {
    let inner_w = usize::from(footer_area.width);
    let start_row = if metrics.total_lines == 0 {
        0
    } else {
        metrics.scroll.saturating_add(1).min(metrics.total_lines)
    };
    let end_row = metrics
        .scroll
        .saturating_add(metrics.visible)
        .min(metrics.total_lines);
    let wrap_tag = if detail.wrap_mode.is_wrap() {
        ""
    } else {
        "不折行 · "
    };
    let (follow_text, follow_color) = if metrics.is_following {
        ("● 跟随", theme::ACCENT)
    } else {
        ("‖ 暂停(G回底)", theme::WARN)
    };
    let pos_text = format!("{wrap_tag}{start_row}-{end_row}/{} · ", metrics.total_lines);
    let right_w = str_width(&pos_text) + str_width(follow_text);
    let raw_hint = if detail.status.is_running() {
        JOB_DETAIL_OVERLAY_HINT
    } else {
        JOB_DETAIL_IDLE_HINT
    };
    let hint_budget = inner_w.saturating_sub(right_w + 5);
    let left_hint = if hint_budget >= 8 {
        ellipsize_width(raw_hint, hint_budget)
    } else {
        String::new()
    };
    let footer_gap = inner_w
        .saturating_sub(str_width(&left_hint) + right_w + 4)
        .max(1);
    let footer_line = Line::from(vec![
        Span::raw("  "),
        Span::styled(left_hint, Style::default().fg(theme::GHOST)),
        Span::raw(" ".repeat(footer_gap)),
        Span::styled(pos_text, Style::default().fg(theme::MUTED)),
        Span::styled(follow_text, Style::default().fg(follow_color)),
        Span::raw("  "),
    ]);
    f.render_widget(
        Paragraph::new(vec![divider_line, footer_line]).style(Style::default().bg(theme::SURFACE)),
        footer_area,
    );
}

/// 渲染后台作业详情居中覆盖层（三段式固定布局：88% 屏宽上限 144 列 × 86% 屏高）。
pub(crate) fn render_detail(f: &mut Frame<'_>, area: Rect, state: &mut TuiState) {
    let Some(detail_snapshot) = state.job_detail.clone() else {
        return;
    };
    let inner = draw_detail_frame(f, area);
    if inner.height < 4 || inner.width < 10 {
        return;
    }

    let inner_w = usize::from(inner.width);
    let divider_line = Line::from(Span::styled(
        "─".repeat(inner_w),
        Style::default().fg(theme::HAIRLINE).bg(theme::SURFACE),
    ));

    // 1. 固定顶栏：左标题（按可用宽度截断，永不撞边）+ 右状态徽标。
    let badge_text = build_status_badge(&detail_snapshot);
    let badge_w = str_width(&badge_text);
    let title_budget = inner_w.saturating_sub(badge_w + 6).max(6);
    let title_clipped = ellipsize_width(&format!("后台任务 · {}", detail_snapshot.title()), title_budget);
    let title_gap = inner_w
        .saturating_sub(str_width(&title_clipped) + badge_w + 4)
        .max(1);
    let top_bar = Line::from(vec![
        Span::raw("  "),
        Span::styled(
            title_clipped,
            Style::default().fg(theme::INK).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" ".repeat(title_gap)),
        Span::styled(
            badge_text,
            status_style(detail_snapshot.status).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
    ]);
    f.render_widget(
        Paragraph::new(vec![top_bar, divider_line.clone()])
            .style(Style::default().bg(theme::SURFACE)),
        Rect { x: inner.x, y: inner.y, width: inner.width, height: 2 },
    );

    // 2. 固定元数据区（命令 + 截断/错误提示 + 分隔线）；在极矮终端下自动收缩保证正文至少 2 行。
    let footer_h: u16 = 2;
    let max_meta_rows = usize::from(inner.height.saturating_sub(2 + footer_h).saturating_sub(3));
    let mut rendered_meta: Vec<Line<'static>> = build_meta_header_lines(&detail_snapshot, inner_w)
        .into_iter()
        .take(max_meta_rows)
        .collect();
    let meta_h: u16 = if rendered_meta.is_empty() {
        0
    } else {
        rendered_meta.push(divider_line.clone());
        u16::try_from(rendered_meta.len()).unwrap_or(0)
    };
    if meta_h > 0 {
        f.render_widget(
            Paragraph::new(rendered_meta).style(Style::default().bg(theme::SURFACE)),
            Rect { x: inner.x, y: inner.y.saturating_add(2), width: inner.width, height: meta_h },
        );
    }

    // 3. 中部可滚动日志正文 + 右侧细滚动条。
    let body_y = inner.y.saturating_add(2).saturating_add(meta_h);
    let body_h = inner.height.saturating_sub(2).saturating_sub(meta_h).saturating_sub(footer_h);
    let visible = usize::from(body_h);
    let content_w = inner_w.saturating_sub(4).max(8);
    let body_lines = build_log_body_lines(&detail_snapshot, content_w);
    let total_lines = body_lines.len();
    let max_scroll = total_lines.saturating_sub(visible);
    let (scroll, is_following) = if let Some(detail) = state.job_detail.as_mut() {
        if detail.follow_tail {
            detail.scroll = max_scroll;
        } else if detail.scroll >= max_scroll {
            detail.scroll = max_scroll;
            detail.follow_tail = true;
        }
        (detail.scroll, detail.follow_tail)
    } else {
        (0, true)
    };
    if body_h > 0 {
        let slice: Vec<Line<'static>> = body_lines.into_iter().skip(scroll).take(visible).collect();
        f.render_widget(
            Paragraph::new(slice).style(Style::default().bg(theme::SURFACE)),
            Rect { x: inner.x, y: body_y, width: inner.width.saturating_sub(1), height: body_h },
        );
        render_thin_scrollbar(
            f,
            Rect { x: inner.x.saturating_add(inner.width.saturating_sub(1)), y: body_y, width: 1, height: body_h },
            total_lines,
            visible,
            scroll,
        );
    }

    // 4. 固定底部 Footer。
    render_detail_footer(
        f,
        Rect { x: inner.x, y: inner.y.saturating_add(inner.height.saturating_sub(footer_h)), width: inner.width, height: footer_h },
        &detail_snapshot,
        divider_line,
        DetailFooterMetrics { scroll, visible, total_lines, is_following },
    );
}
