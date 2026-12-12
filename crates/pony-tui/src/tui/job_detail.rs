//! 后台作业详情覆盖层（Jobs 页签 `Enter` 打开）。
//!
//! 采用三段式固定布局（固定 Header / 可滚动日志正文 + 右侧细滚动条 / 固定 Footer）：
//! - Header 固定展示清洗后的标题、状态/时长/退出码与命令（默认 2 行折叠，按 `e` 展开/收起）；
//! - 正文对原始输出做 ANSI / DCS / C1 / Bidi / `\r` / `\t` 清洗并按 `(width, wrap_mode, rev)` 缓存折行；
//! - Footer 独立展示快捷键提示（含弹窗内瞬态复制/终止反馈）、行范围/总行数以及自动跟随状态。

use super::super::{
    InteractionMode, TuiState, blank, ellipsize_width, str_width, theme, wrap_line,
};
use super::job_output_sanitizer::{
    SGR_BOLD, SGR_DIM, SGR_ITALIC, SGR_UNDERLINE, SgrColor, SgrStyle, StyledSegment,
    sanitize_job_output_lines, sanitize_job_output_styled_lines, strip_ansi_and_controls,
};
use super::{
    JobStatus, compact_command, format_elapsed, format_elapsed_between, sync_jobs_from_registry,
};
use pony_agent_core::agent::jobs::{
    JOB_BUFFER_CAP, JobKillArgs, JobListArgs, JobOutputArgs, job_kill_scoped, job_list_scoped,
    job_output_scoped,
};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

/// 运行态底部 Footer 提示。
const JOB_DETAIL_OVERLAY_HINT: &str =
    "↑↓ 滚动 · / 搜索 · w 折行 · # 行号 · c 复制 · x 终止 · Esc 关闭";

/// 非运行态底部 Footer 提示（无需显示终止键）。
const JOB_DETAIL_IDLE_HINT: &str =
    "↑↓ 滚动 · / 搜索 · w 折行 · # 行号 · c 复制 · r 刷新 · Esc 关闭";

/// OSC 52 剪贴板复制上限（与正文选区复制 1MB 上限对齐，防止超大输出阻塞终端 PTY）。
pub(crate) const JOB_DETAIL_COPY_MAX_BYTES: usize = 1_000_000;

/// 弹窗内本地反馈提示驻留时长。
const LOCAL_NOTICE_TTL: Duration = Duration::from_millis(2_500);

/// 正文折行模式（枚举表达，语义清晰且避免 `struct_excessive_bools`）。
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

/// 行号列显示模式（枚举表达，避免 `struct_excessive_bools`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JobLineNumberMode {
    #[default]
    Hidden,
    Visible,
}

impl JobLineNumberMode {
    #[must_use]
    pub fn toggle(self) -> Self {
        match self {
            Self::Hidden => Self::Visible,
            Self::Visible => Self::Hidden,
        }
    }

    #[must_use]
    pub fn is_visible(self) -> bool {
        matches!(self, Self::Visible)
    }
}

/// 日志搜索栏输入态（枚举表达，避免 `struct_excessive_bools`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JobSearchMode {
    #[default]
    Inactive,
    Editing,
}

impl JobSearchMode {
    #[must_use]
    pub fn is_editing(self) -> bool {
        matches!(self, Self::Editing)
    }
}

/// 日志正文渲染行缓存：仅在输出版本、可视宽度或折行模式变化时重算，避免每帧全量清洗/折行。
#[derive(Debug, Clone, PartialEq, Eq)]
struct JobDetailRenderCache {
    output_rev: u64,
    content_w: usize,
    wrap_mode: JobWrapMode,
    line_numbers: JobLineNumberMode,
    h_scroll: usize,
    search_query: String,
    is_running: bool,
    /// `true` 表示输出为空（正文含 1 行占位提示，但 Footer 行计数应显示 `0-0/0`）。
    is_empty_output: bool,
    match_lines: Vec<usize>,
    lines: Vec<Line<'static>>,
}

/// 后台作业详情覆盖层的内存视图态（增量游标拉取，输出上限对齐 `JOB_BUFFER_CAP`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobDetailState {
    pub job_id: String,
    pub command: String,
    pub description: Option<String>,
    pub status: JobStatus,
    pub pid: u32,
    pub kind: Option<String>,
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub exit_code: Option<i32>,
    pub output: String,
    pub cursor: usize,
    pub stdout_truncated: Option<bool>,
    pub stderr_truncated: Option<bool>,
    pub scroll: usize,
    pub h_scroll: usize,
    pub follow_tail: bool,
    pub wrap_mode: JobWrapMode,
    pub line_numbers: JobLineNumberMode,
    pub search_mode: JobSearchMode,
    pub search_query: String,
    pub search_cursor: usize,
    pub command_expanded: bool,
    pub error: Option<String>,
    /// 输出变更版本号（供渲染缓存失效判定；直接修改 `output` 的测试路径由长度/末尾指纹兜底）。
    output_rev: u64,
    last_max_scroll: usize,
    last_content_w: usize,
    local_notice: Option<(String, Instant)>,
    render_cache: Option<JobDetailRenderCache>,
}

impl JobDetailState {
    /// 构造带干净默认渲染缓存与交互态的详情状态。
    #[must_use]
    pub fn new(
        job_id: String,
        command: String,
        description: Option<String>,
        status: JobStatus,
        started_at: u64,
        exit_code: Option<i32>,
        cursor: usize,
    ) -> Self {
        Self {
            job_id,
            command,
            description,
            status,
            pid: 0,
            kind: None,
            started_at,
            finished_at: None,
            exit_code,
            output: String::new(),
            cursor,
            stdout_truncated: None,
            stderr_truncated: None,
            scroll: 0,
            h_scroll: 0,
            follow_tail: true,
            wrap_mode: JobWrapMode::Wrap,
            line_numbers: JobLineNumberMode::Hidden,
            search_mode: JobSearchMode::Inactive,
            search_query: String::new(),
            search_cursor: 0,
            command_expanded: false,
            error: None,
            output_rev: 0,
            last_max_scroll: 0,
            last_content_w: 80,
            local_notice: None,
            render_cache: None,
        }
    }

    /// 附加进程元信息（`pid` 与来源类型 `kind`），供 Shell 风格顶栏展示。
    #[must_use]
    pub fn with_process_meta(mut self, pid: u32, kind: Option<String>) -> Self {
        self.pid = pid;
        self.kind = kind.filter(|k| !k.trim().is_empty());
        self
    }

    /// 详情标题：优先清洗后的中文描述，否则精简清洗后的命令。
    #[must_use]
    pub fn title(&self) -> String {
        match self.description.as_deref().map(str::trim) {
            Some(text) if !text.is_empty() => strip_ansi_and_controls(text),
            _ => compact_command(&strip_ansi_and_controls(&self.command)),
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
        self.output_rev = self.output_rev.wrapping_add(1);
        self.render_cache = None;
    }

    /// 设置弹窗内本地瞬态反馈（不受 `state.is_streaming` 抑制，在 Footer 直接可见）。
    pub(crate) fn set_local_notice(&mut self, notice: impl Into<String>) {
        self.local_notice = Some((notice.into(), Instant::now()));
    }

    /// 读取仍在有效期内的弹窗内瞬态反馈。
    fn active_local_notice(&self) -> Option<&str> {
        let (msg, at) = self.local_notice.as_ref()?;
        if at.elapsed() < LOCAL_NOTICE_TTL {
            Some(msg.as_str())
        } else {
            None
        }
    }

    /// 确保日志正文渲染缓存与当前 `(content_w, wrap_mode, output_rev)` 同步。
    fn ensure_render_cache(&mut self, content_w: usize) {
        self.last_content_w = content_w.max(8);
        let is_running = self.status.is_running();
        let hit = self.render_cache.as_ref().is_some_and(|c| {
            c.output_rev == self.output_rev
                && c.content_w == content_w
                && c.wrap_mode == self.wrap_mode
                && c.line_numbers == self.line_numbers
                && c.h_scroll == self.h_scroll
                && c.search_query == self.search_query
                && c.is_running == is_running
        });
        if hit {
            return;
        }
        let styled_lines = sanitize_job_output_styled_lines(&self.output);
        let is_empty_output = styled_lines.is_empty();
        let (lines, match_lines) = build_log_body_lines_from_styled(
            styled_lines,
            LogBodyRenderOpts {
                wrap_mode: self.wrap_mode,
                line_numbers: self.line_numbers,
                content_w,
                h_scroll: self.h_scroll,
                is_running,
            },
            &self.search_query,
        );
        if self.search_cursor >= match_lines.len() {
            self.search_cursor = 0;
        }
        self.render_cache = Some(JobDetailRenderCache {
            output_rev: self.output_rev,
            content_w,
            wrap_mode: self.wrap_mode,
            line_numbers: self.line_numbers,
            h_scroll: self.h_scroll,
            search_query: self.search_query.clone(),
            is_running,
            is_empty_output,
            match_lines,
            lines,
        });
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

/// 顶栏徽标图标色：完成态 `GLYPH_CHECK`（含 VS15）恒灰（`theme::CHECK`），运行/失败/被杀保留语义色。
///
/// 只有勾选标记走灰；`●`/`✘` 若也灰化，会把「还在跑」「已失败」降级成静默信息。
fn badge_glyph_style(status: JobStatus) -> Style {
    if status == JobStatus::Completed {
        Style::default().fg(theme::CHECK)
    } else {
        status_style(status)
    }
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
    let (job_pid, job_kind) = job_list_scoped(JobListArgs {}, Some(state.session_id.as_str()))
        .ok()
        .and_then(|list| list.jobs.into_iter().find(|item| item.job_id == job.id))
        .map_or((0, None), |item| (item.pid, Some(item.kind)));
    match job_output_scoped(args, Some(state.session_id.as_str())) {
        Ok(res) => {
            let mut detail = JobDetailState::new(
                job.id,
                job.command,
                job.description,
                JobStatus::from_wire(&res.status),
                job.started_at,
                res.exit_code,
                res.cursor,
            )
            .with_process_meta(job_pid, job_kind);
            detail.stdout_truncated = res.stdout_truncated;
            detail.stderr_truncated = res.stderr_truncated;
            detail.append_output(&res.output);
            state.job_detail = Some(detail);
            state.mode = InteractionMode::JobDetail;
            true
        }
        Err(error) => {
            let msg = format!("无法读取后台任务详情: {error}");
            state.status_text.clone_from(&msg);
            state.status_notice = Some((msg, Instant::now()));
            false
        }
    }
}

/// 增量刷新当前打开的后台作业详情（利用 `cursor` 避免重复全量拷贝）。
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
                let notice_expired = detail
                    .local_notice
                    .as_ref()
                    .is_some_and(|(_, at)| at.elapsed() >= LOCAL_NOTICE_TTL);
                if notice_expired {
                    detail.local_notice = None;
                }
                let next_status = JobStatus::from_wire(&res.status);
                if next_status.is_running() {
                    detail.finished_at = None;
                } else if detail.status.is_running() && detail.finished_at.is_none() {
                    let now_secs = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    if now_secs > 0 {
                        detail.finished_at = Some(now_secs);
                    }
                }
                let changed = detail.status != next_status
                    || detail.exit_code != res.exit_code
                    || detail.cursor != res.cursor
                    || !res.output.is_empty()
                    || detail.stdout_truncated != res.stdout_truncated
                    || detail.stderr_truncated != res.stderr_truncated
                    || detail.error.is_some()
                    || next_status.is_running()
                    || notice_expired;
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
        state.status_notice = Some((msg.clone(), Instant::now()));
        if let Some(detail) = state.job_detail.as_mut() {
            detail.set_local_notice(msg);
        }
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
    state.status_notice = Some((notice.clone(), Instant::now()));
    if let Some(detail) = state.job_detail.as_mut() {
        detail.set_local_notice(notice);
    }
    refresh_job_detail(state);
    sync_jobs_from_registry(state);
}

/// 滚动详情覆盖层输出区（向上滚暂停 `follow_tail`；主动向下滚触底时才恢复 `follow_tail`）。
pub(crate) fn scroll_job_detail(state: &mut TuiState, delta: isize) {
    let Some(detail) = state.job_detail.as_mut() else {
        return;
    };
    if delta < 0 {
        detail.follow_tail = false;
        detail.scroll = detail.scroll.saturating_sub(delta.unsigned_abs());
    } else if delta > 0 {
        let next = detail.scroll.saturating_add(delta.unsigned_abs());
        if next >= detail.last_max_scroll {
            detail.scroll = detail.last_max_scroll;
            detail.follow_tail = true;
        } else {
            detail.scroll = next;
        }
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

/// 切换自动折行 / 不折行横向平移模式（`w`），保持 `follow_tail` 不被意外重开。
pub(crate) fn toggle_job_detail_wrap(state: &mut TuiState) {
    if let Some(detail) = state.job_detail.as_mut() {
        detail.wrap_mode = detail.wrap_mode.toggle();
        if detail.wrap_mode.is_wrap() {
            detail.h_scroll = 0;
        }
    }
}

/// 在不折行模式下横向平移日志视口（`←`/`→` 或 `h`/`l`）。
pub(crate) fn pan_job_detail_horizontal(state: &mut TuiState, delta: isize) {
    let Some(detail) = state.job_detail.as_mut() else {
        return;
    };
    if detail.wrap_mode.is_wrap() {
        return;
    }
    if delta < 0 {
        detail.h_scroll = detail.h_scroll.saturating_sub(delta.unsigned_abs());
    } else if delta > 0 {
        detail.h_scroll = detail.h_scroll.saturating_add(delta.unsigned_abs()).min(4096);
    }
}

/// 切换日志行号列显示（`#`）。
pub(crate) fn toggle_job_detail_line_numbers(state: &mut TuiState) {
    if let Some(detail) = state.job_detail.as_mut() {
        detail.line_numbers = detail.line_numbers.toggle();
    }
}

/// 进入日志搜索输入态（`/`）。
pub(crate) fn start_job_detail_search(state: &mut TuiState) {
    if let Some(detail) = state.job_detail.as_mut() {
        detail.search_mode = JobSearchMode::Editing;
    }
}

/// 向日志搜索词追加字符。
pub(crate) fn push_job_detail_search_char(state: &mut TuiState, ch: char) {
    if let Some(detail) = state.job_detail.as_mut() {
        if detail.search_query.chars().count() < 128 {
            detail.search_query.push(ch);
            detail.search_cursor = 0;
        }
    }
}

/// 删除日志搜索词末尾字符。
pub(crate) fn pop_job_detail_search_char(state: &mut TuiState) {
    if let Some(detail) = state.job_detail.as_mut() {
        detail.search_query.pop();
        detail.search_cursor = 0;
    }
}

/// 确认搜索并跳转到首个匹配行（退出编辑态，保留高亮与 `n`/`N` 跳转）。
pub(crate) fn confirm_job_detail_search(state: &mut TuiState) {
    if let Some(detail) = state.job_detail.as_mut() {
        detail.search_mode = JobSearchMode::Inactive;
        detail.search_cursor = 0;
        jump_to_current_search_match(detail);
    }
}

/// 清除当前搜索词并退出搜索态。
pub(crate) fn clear_job_detail_search(state: &mut TuiState) {
    if let Some(detail) = state.job_detail.as_mut() {
        detail.search_mode = JobSearchMode::Inactive;
        detail.search_query.clear();
        detail.search_cursor = 0;
    }
}

/// 日志搜索匹配行跳转方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JobSearchDirection {
    Next,
    Prev,
}

/// 在搜索匹配行之间跳转（`Next` 为 `n`，`Prev` 为 `N`）。
pub(crate) fn step_job_detail_search_match(state: &mut TuiState, direction: JobSearchDirection) {
    let Some(detail) = state.job_detail.as_mut() else {
        return;
    };
    if detail.search_query.is_empty() {
        return;
    }
    let width = detail.last_content_w.max(8);
    detail.ensure_render_cache(width);
    let total = detail
        .render_cache
        .as_ref()
        .map_or(0, |c| c.match_lines.len());
    if total == 0 {
        detail.set_local_notice("未找到匹配日志行");
        return;
    }
    detail.search_cursor = match direction {
        JobSearchDirection::Next => (detail.search_cursor + 1) % total,
        JobSearchDirection::Prev if detail.search_cursor == 0 => total - 1,
        JobSearchDirection::Prev => detail.search_cursor - 1,
    };
    jump_to_current_search_match(detail);
}

fn jump_to_current_search_match(detail: &mut JobDetailState) {
    if detail.search_query.is_empty() {
        return;
    }
    let width = detail.last_content_w.max(8);
    detail.ensure_render_cache(width);
    let target = detail
        .render_cache
        .as_ref()
        .and_then(|c| c.match_lines.get(detail.search_cursor).copied());
    if let Some(line_idx) = target {
        detail.follow_tail = false;
        detail.scroll = line_idx;
    }
}

/// 切换顶部命令行的折叠 / 展开（`e`）。
pub(crate) fn toggle_job_detail_command_expand(state: &mut TuiState) {
    if let Some(detail) = state.job_detail.as_mut() {
        detail.command_expanded = !detail.command_expanded;
    }
}

/// 写入弹窗内瞬态反馈（同步写入全局 `status_notice` 并在弹窗 Footer 立即展示）。
pub(crate) fn set_job_detail_notice(state: &mut TuiState, notice: &str) {
    state.set_status_notice(notice);
    if let Some(detail) = state.job_detail.as_mut() {
        detail.set_local_notice(notice);
    }
}

/// 构造待复制到剪贴板的清洗后输出（带 1MB 安全上限，超限时按 UTF-8 字符边界截取末尾最新部分）。
pub(crate) fn detail_copy_payload(state: &TuiState) -> Option<(String, &'static str)> {
    let detail = state.job_detail.as_ref()?;
    let sanitized = sanitize_job_output_lines(&detail.output);
    if !sanitized.is_empty() {
        let joined = sanitized.join("\n");
        if joined.len() > JOB_DETAIL_COPY_MAX_BYTES {
            let mut cut = joined.len() - JOB_DETAIL_COPY_MAX_BYTES;
            while cut < joined.len() && !joined.is_char_boundary(cut) {
                cut += 1;
            }
            return Some((
                joined[cut..].to_string(),
                "输出较长，已复制最新 1MB 到剪贴板",
            ));
        }
        Some((joined, "已复制后台任务输出到剪贴板"))
    } else if !detail.command.trim().is_empty() {
        let clean_cmd = strip_ansi_and_controls(&detail.command);
        Some((clean_cmd, "暂无输出，已复制命令到剪贴板"))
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
    lines.push(format!("命令 {}", strip_ansi_and_controls(&detail.command)));
    if detail.stdout_truncated == Some(true) || detail.stderr_truncated == Some(true) {
        lines.push("提示 输出超过缓冲上限，已保留最新部分".to_string());
    }
    if let Some(err) = detail.error.as_deref() {
        lines.push(format!("刷新失败 {}", strip_ansi_and_controls(err)));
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

/// 构造顶栏右侧的状态徽标文案（**不含行首图标**：`运行中 · 12s` / `已完成 · exit 0`）。
///
/// 图标与文案在渲染处拆成两个 span：`GLYPH_CHECK` 恒灰（`theme::CHECK`），文案保留语义色。
fn detail_elapsed_text(detail: &JobDetailState) -> String {
    if detail.status.is_running() {
        format_elapsed(detail.started_at)
    } else if let Some(ended_at) = detail.finished_at {
        format_elapsed_between(detail.started_at, ended_at)
    } else {
        String::new()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PidBadgeMode {
    Include,
    Omit,
}

fn build_status_badge(detail: &JobDetailState, pid_mode: PidBadgeMode) -> String {
    let mut badge = status_zh(detail.status).to_string();
    if pid_mode == PidBadgeMode::Include && detail.pid > 0 {
        let _ = write!(badge, " · pid {}", detail.pid);
    }
    let elapsed = detail_elapsed_text(detail);
    if !elapsed.is_empty() {
        let _ = write!(badge, " · {elapsed}");
    }
    if let Some(code) = detail.exit_code {
        let _ = write!(badge, " · exit {code}");
    }
    badge
}

/// 构造固定 Header 元数据行（清洗后的命令 + 截断/刷新错误提示）。
fn build_meta_header_lines(detail: &JobDetailState, inner_w: usize) -> Vec<Line<'static>> {
    let mut rows: Vec<Line<'static>> = Vec::new();
    let content_w = inner_w.saturating_sub(4).max(8);
    let prompt_prefix = "$ ";
    let prompt_style = Style::default()
        .fg(theme::ACCENT)
        .add_modifier(Modifier::BOLD);

    // 先算折叠态行数以判定是否为「可折叠长命令」。
    let single_cmd = strip_ansi_and_controls(&detail.command)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let collapsed_wrapped = wrap_line(
        &Line::from(vec![
            Span::styled(prompt_prefix, prompt_style),
            Span::styled(single_cmd, Style::default().fg(theme::INK)),
        ]),
        content_w,
    );
    let is_long_cmd = collapsed_wrapped.len() > 2 || detail.command.contains('\n');

    // 展开态保留原命令换行语义；折叠态单行化并最多显示 2 行。
    let wrapped_cmd: Vec<Line<'static>> = if detail.command_expanded {
        let mut expanded_rows = Vec::new();
        for (line_idx, raw_part) in detail.command.split('\n').enumerate() {
            let clean_part = strip_ansi_and_controls(raw_part);
            let line = if line_idx == 0 {
                Line::from(vec![
                    Span::styled(prompt_prefix, prompt_style),
                    Span::styled(clean_part, Style::default().fg(theme::INK)),
                ])
            } else {
                Line::from(Span::styled(
                    format!("  {clean_part}"),
                    Style::default().fg(theme::INK_SOFT),
                ))
            };
            expanded_rows.extend(wrap_line(&line, content_w));
        }
        expanded_rows
    } else {
        collapsed_wrapped
    };

    let max_cmd_rows = if detail.command_expanded { 6 } else { 2 };
    let cmd_overflowed = wrapped_cmd.len() > max_cmd_rows;
    let display_count = wrapped_cmd.len().min(max_cmd_rows);
    for (idx, line) in wrapped_cmd.into_iter().take(display_count).enumerate() {
        let mut spans = vec![Span::raw("  ")];
        let is_last = idx + 1 == display_count;
        if is_last && !detail.command_expanded && (cmd_overflowed || is_long_cmd) {
            let hint_tag = " … (e 展开)";
            let plain: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            let avail = content_w.saturating_sub(str_width(hint_tag)).max(4);
            if idx == 0 && plain.starts_with(prompt_prefix) {
                spans.push(Span::styled(prompt_prefix, prompt_style));
                let rest = &plain[prompt_prefix.len()..];
                spans.push(Span::styled(
                    ellipsize_width(rest, avail.saturating_sub(str_width(prompt_prefix)).max(2)),
                    Style::default().fg(theme::INK),
                ));
            } else {
                spans.push(Span::styled(
                    ellipsize_width(&plain, avail),
                    Style::default().fg(theme::INK_SOFT),
                ));
            }
            spans.push(Span::styled(hint_tag, Style::default().fg(theme::GHOST)));
        } else if is_last && detail.command_expanded && is_long_cmd {
            let hint_tag = if cmd_overflowed {
                " … (e 收起)"
            } else {
                " (e 收起)"
            };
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
        let clean_err = strip_ansi_and_controls(err);
        let err_text = ellipsize_width(&clean_err, content_w.saturating_sub(10).max(4));
        rows.push(Line::from(vec![
            Span::raw("  "),
            Span::styled("刷新失败  ", Style::default().fg(theme::DANGER)),
            Span::styled(err_text, Style::default().fg(theme::DANGER)),
        ]));
    }
    rows
}

/// 日志正文渲染参数（收拢字段，避免超参警告）。
#[derive(Clone, Copy)]
struct LogBodyRenderOpts {
    wrap_mode: JobWrapMode,
    line_numbers: JobLineNumberMode,
    content_w: usize,
    h_scroll: usize,
    is_running: bool,
}

fn sgr_color_to_ratatui(color: SgrColor) -> Color {
    match color {
        SgrColor::Black | SgrColor::BrightBlack => Color::DarkGray,
        SgrColor::Red => Color::Red,
        SgrColor::Green => Color::Green,
        SgrColor::Yellow => Color::Yellow,
        SgrColor::Blue => Color::Blue,
        SgrColor::Magenta => Color::Magenta,
        SgrColor::Cyan => Color::Cyan,
        SgrColor::White => Color::Gray,
        SgrColor::BrightRed => Color::LightRed,
        SgrColor::BrightGreen => Color::LightGreen,
        SgrColor::BrightYellow => Color::LightYellow,
        SgrColor::BrightBlue => Color::LightBlue,
        SgrColor::BrightMagenta => Color::LightMagenta,
        SgrColor::BrightCyan => Color::LightCyan,
        SgrColor::BrightWhite => Color::White,
    }
}

fn sgr_to_ratatui_style(sgr: SgrStyle) -> Style {
    let mut style = Style::default().fg(sgr.fg.map_or(theme::INK, sgr_color_to_ratatui));
    if let Some(bg) = sgr.bg {
        style = style.bg(sgr_color_to_ratatui(bg));
    }
    if sgr.modifiers & SGR_BOLD != 0 {
        style = style.add_modifier(Modifier::BOLD);
    }
    if sgr.modifiers & SGR_DIM != 0 {
        style = style.add_modifier(Modifier::DIM);
    }
    if sgr.modifiers & SGR_ITALIC != 0 {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if sgr.modifiers & SGR_UNDERLINE != 0 {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    style
}

/// 计算整行纯文本中大小写不敏感的搜索命中字节区间（逐字符校验 UTF-8 长度不变，防多字节切片 panic）。
fn find_line_match_ranges(full_text: &str, query_lower: &str) -> (Vec<(usize, usize)>, bool) {
    if query_lower.is_empty() {
        return (Vec::new(), false);
    }
    let preserves_utf8_len = full_text
        .chars()
        .all(|c| c.len_utf8() == c.to_lowercase().map(char::len_utf8).sum::<usize>());
    let lower = full_text.to_lowercase();
    if !preserves_utf8_len || lower.len() != full_text.len() {
        let matched = lower.contains(query_lower);
        let ranges = if matched {
            vec![(0, full_text.len())]
        } else {
            Vec::new()
        };
        return (ranges, matched);
    }
    let mut ranges = Vec::new();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find(query_lower) {
        let hit_start = pos + rel;
        let hit_end = hit_start + query_lower.len();
        if full_text.is_char_boundary(hit_start) && full_text.is_char_boundary(hit_end) {
            ranges.push((hit_start, hit_end));
        }
        pos = hit_end;
    }
    let matched = !ranges.is_empty();
    (ranges, matched)
}

/// 将行级匹配区间投影到各 SGR 片段，生成支持跨色彩边界高亮的 `Span` 列表。
fn build_highlighted_line_spans(
    segs: Vec<StyledSegment>,
    query_lower: &str,
) -> (Vec<Span<'static>>, bool) {
    if query_lower.is_empty() {
        let spans = segs
            .into_iter()
            .map(|seg| Span::styled(seg.text, sgr_to_ratatui_style(seg.style)))
            .collect();
        return (spans, false);
    }
    let mut full_text = String::new();
    for seg in &segs {
        full_text.push_str(&seg.text);
    }
    let (ranges, matched) = find_line_match_ranges(&full_text, query_lower);
    if !matched {
        let spans = segs
            .into_iter()
            .map(|seg| Span::styled(seg.text, sgr_to_ratatui_style(seg.style)))
            .collect();
        return (spans, false);
    }

    let hl_style = Style::default()
        .bg(theme::WARN)
        .fg(Color::Black)
        .add_modifier(Modifier::BOLD);
    let mut out = Vec::with_capacity(segs.len() + ranges.len());
    let mut seg_offset = 0usize;
    for seg in segs {
        let seg_len = seg.text.len();
        let seg_end = seg_offset + seg_len;
        let base_style = sgr_to_ratatui_style(seg.style);
        let mut cursor = 0usize;
        for &(r_start, r_end) in &ranges {
            if r_end <= seg_offset {
                continue;
            }
            if r_start >= seg_end {
                break;
            }
            let local_start = r_start.saturating_sub(seg_offset);
            let local_end = r_end.min(seg_end).saturating_sub(seg_offset);
            if local_start > cursor
                && seg.text.is_char_boundary(cursor)
                && seg.text.is_char_boundary(local_start)
            {
                out.push(Span::styled(seg.text[cursor..local_start].to_string(), base_style));
            }
            if local_end > local_start
                && seg.text.is_char_boundary(local_start)
                && seg.text.is_char_boundary(local_end)
            {
                out.push(Span::styled(seg.text[local_start..local_end].to_string(), hl_style));
            }
            cursor = cursor.max(local_end);
        }
        if cursor < seg_len && seg.text.is_char_boundary(cursor) {
            out.push(Span::styled(seg.text[cursor..].to_string(), base_style));
        }
        seg_offset = seg_end;
    }
    (out, true)
}

/// 按显示列窗口 `[h_scroll, h_scroll + max_w)` 裁切单行 Span（供不折行模式横向平移）。
fn slice_spans_horizontal(
    spans: &[Span<'static>],
    h_scroll: usize,
    max_w: usize,
) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut col = 0usize;
    let mut taken = 0usize;
    'outer: for span in spans {
        let mut buf = String::new();
        for ch in span.content.chars() {
            let mut enc = [0u8; 4];
            let cw = str_width(ch.encode_utf8(&mut enc));
            if col + cw <= h_scroll {
                col += cw;
                continue;
            }
            if col < h_scroll {
                // 宽字符跨过左边界，用单空格占位对齐
                col += cw;
                if taken < max_w {
                    buf.push(' ');
                    taken += 1;
                }
                continue;
            }
            if taken + cw > max_w {
                if !buf.is_empty() {
                    out.push(Span::styled(buf, span.style));
                }
                break 'outer;
            }
            buf.push(ch);
            col += cw;
            taken += cw;
        }
        if !buf.is_empty() {
            out.push(Span::styled(buf, span.style));
        }
        if taken >= max_w {
            break;
        }
    }
    out
}

/// 从带安全 SGR 样式的行列表构造可滚动日志正文（支持折行/横向平移、可选行号与搜索高亮）。
fn build_log_body_lines_from_styled(
    styled_lines: Vec<Vec<StyledSegment>>,
    opts: LogBodyRenderOpts,
    search_query: &str,
) -> (Vec<Line<'static>>, Vec<usize>) {
    if styled_lines.is_empty() {
        let empty_hint = if opts.is_running {
            "（等待进程输出…）"
        } else {
            "（暂无输出）"
        };
        return (
            vec![Line::from(vec![
                Span::raw("  "),
                Span::styled(empty_hint, Style::default().fg(theme::GHOST)),
            ])],
            Vec::new(),
        );
    }

    let total_logical = styled_lines.len();
    let num_digits = total_logical.to_string().len().max(2);
    let gutter_w = if opts.line_numbers.is_visible() {
        num_digits + 3
    } else {
        0
    };
    let text_w = opts.content_w.saturating_sub(gutter_w).max(8);
    let query_lower = search_query.to_lowercase();
    let mut out: Vec<Line<'static>> = Vec::with_capacity(total_logical);
    let mut match_lines: Vec<usize> = Vec::new();
    let gutter_style = Style::default().fg(theme::GHOST);

    for (logical_idx, segs) in styled_lines.into_iter().enumerate() {
        let gutter_first = if opts.line_numbers.is_visible() {
            Some(Span::styled(
                format!("{:>width$} │ ", logical_idx + 1, width = num_digits),
                gutter_style,
            ))
        } else {
            None
        };
        let gutter_cont = if opts.line_numbers.is_visible() {
            Some(Span::styled(
                format!("{:>width$} │ ", "", width = num_digits),
                gutter_style,
            ))
        } else {
            None
        };

        if segs.is_empty() {
            if let Some(g) = gutter_first {
                out.push(Line::from(vec![Span::raw("  "), g]));
            } else {
                out.push(blank());
            }
            continue;
        }

        let (line_spans, line_matched) = build_highlighted_line_spans(segs, &query_lower);
        let styled_line = Line::from(line_spans);
        if opts.wrap_mode.is_wrap() {
            for (wrap_idx, wrapped) in wrap_line(&styled_line, text_w).into_iter().enumerate() {
                let row_index = out.len();
                if wrap_idx == 0 && line_matched {
                    match_lines.push(row_index);
                }
                let mut spans = Vec::with_capacity(wrapped.spans.len() + 2);
                spans.push(Span::raw("  "));
                if let Some(g) = if wrap_idx == 0 {
                    gutter_first.clone()
                } else {
                    gutter_cont.clone()
                } {
                    spans.push(g);
                }
                spans.extend(wrapped.spans);
                out.push(Line::from(spans));
            }
        } else {
            let row_index = out.len();
            if line_matched {
                match_lines.push(row_index);
            }
            let sliced = slice_spans_horizontal(&styled_line.spans, opts.h_scroll, text_w);
            let mut spans = Vec::with_capacity(sliced.len() + 2);
            spans.push(Span::raw("  "));
            if let Some(g) = gutter_first {
                spans.push(g);
            }
            spans.extend(sliced);
            out.push(Line::from(spans));
        }
    }
    (out, match_lines)
}

/// 计算并渲染右侧 1 列细滚动条（使用 `u128` 防止 32 位目标乘法溢出）。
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
    let to_u128 = |v: usize| u128::try_from(v).unwrap_or(u128::MAX);
    let thumb_h = usize::try_from(
        to_u128(visible_lines).saturating_mul(to_u128(track_h)) / to_u128(total_lines).max(1),
    )
    .unwrap_or(1)
    .clamp(1, track_h);
    let max_scroll = total_lines.saturating_sub(visible_lines).max(1);
    let max_top = track_h.saturating_sub(thumb_h);
    let thumb_top = usize::try_from(
        to_u128(scroll.min(max_scroll)).saturating_mul(to_u128(max_top)) / to_u128(max_scroll),
    )
    .unwrap_or(0);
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

/// 渲染底部 2 行固定 Footer（分隔线 + 左侧瞬态反馈或快捷键提示 + 右侧行范围/折行/跟随状态）。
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
    let end_row = if metrics.total_lines == 0 {
        0
    } else {
        metrics
            .scroll
            .saturating_add(metrics.visible)
            .min(metrics.total_lines)
    };
    let wrap_tag = if detail.wrap_mode.is_wrap() {
        String::new()
    } else if detail.h_scroll > 0 {
        format!("不折行(+{}) · ", detail.h_scroll)
    } else {
        "不折行 · ".to_string()
    };
    let search_tag = if !detail.search_query.is_empty() && !detail.search_mode.is_editing() {
        let total = detail
            .render_cache
            .as_ref()
            .map_or(0, |c| c.match_lines.len());
        if total == 0 {
            "无匹配 · ".to_string()
        } else {
            format!("匹配 {}/{total} · ", detail.search_cursor + 1)
        }
    } else {
        String::new()
    };
    let (follow_text, follow_color) = if metrics.is_following {
        ("● 跟随", theme::ACCENT)
    } else {
        ("‖ 暂停(G回底)", theme::WARN)
    };
    let pos_text = format!(
        "{search_tag}{wrap_tag}{start_row}-{end_row}/{} · ",
        metrics.total_lines
    );
    let right_w = str_width(&pos_text) + str_width(follow_text);
    let search_prompt = if detail.search_mode.is_editing() {
        Some(format!("/{}█  (Enter 确认 · Esc 取消)", detail.search_query))
    } else {
        None
    };
    let (raw_left, left_color) = if let Some(prompt) = search_prompt.as_deref() {
        (prompt, theme::ACCENT)
    } else if let Some(notice) = detail.active_local_notice() {
        (notice, theme::ACCENT)
    } else if detail.status.is_running() {
        (JOB_DETAIL_OVERLAY_HINT, theme::GHOST)
    } else {
        (JOB_DETAIL_IDLE_HINT, theme::GHOST)
    };
    let left_budget = inner_w.saturating_sub(right_w + 5);
    let left_text = if left_budget >= 8 {
        ellipsize_width(raw_left, left_budget)
    } else {
        String::new()
    };
    let footer_gap = inner_w
        .saturating_sub(str_width(&left_text) + right_w + 4)
        .max(1);
    let footer_line = Line::from(vec![
        Span::raw("  "),
        Span::styled(left_text, Style::default().fg(left_color)),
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

/// 渲染后台作业详情居中覆盖层（三段式固定布局 + 折行缓存，无每帧大字符串克隆）。
pub(crate) fn render_detail(f: &mut Frame<'_>, area: Rect, state: &mut TuiState) {
    let Some(detail) = state.job_detail.as_mut() else {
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

    // 1. 固定顶栏：左标题（清洗并按可用宽度截断）+ 右状态徽标（图标恒灰 + 语义色文案）。
    let badge_glyph = detail.status.glyph();
    let full_badge = build_status_badge(detail, PidBadgeMode::Include);
    let badge_text = if str_width(&full_badge) + str_width(badge_glyph) + 16 > inner_w {
        build_status_badge(detail, PidBadgeMode::Omit)
    } else {
        full_badge
    };
    let badge_w = str_width(&badge_text) + str_width(badge_glyph) + 1;
    let title_budget = inner_w.saturating_sub(badge_w + 8).max(6);
    let title_clipped = ellipsize_width(&detail.title(), title_budget);
    let title_gap = inner_w
        .saturating_sub(str_width(&title_clipped) + badge_w + 6)
        .max(1);
    let top_bar = Line::from(vec![
        Span::raw("  "),
        Span::styled("❯ ", Style::default().fg(theme::ACCENT).add_modifier(Modifier::BOLD)),
        Span::styled(
            title_clipped,
            Style::default().fg(theme::INK).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" ".repeat(title_gap)),
        Span::styled(
            badge_glyph,
            badge_glyph_style(detail.status).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            badge_text,
            status_style(detail.status).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
    ]);
    f.render_widget(
        Paragraph::new(vec![top_bar, divider_line.clone()])
            .style(Style::default().bg(theme::SURFACE)),
        Rect { x: inner.x, y: inner.y, width: inner.width, height: 2 },
    );

    // 2. 固定元数据区（命令 + 截断/错误提示 + 分隔线）。
    let footer_h: u16 = 2;
    let max_meta_rows = usize::from(inner.height.saturating_sub(2 + footer_h).saturating_sub(3));
    let mut rendered_meta: Vec<Line<'static>> = build_meta_header_lines(detail, inner_w)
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

    // 3. 中部可滚动日志正文（命中折行缓存）+ 右侧细滚动条。
    let body_y = inner.y.saturating_add(2).saturating_add(meta_h);
    let body_h = inner.height.saturating_sub(2).saturating_sub(meta_h).saturating_sub(footer_h);
    let visible = usize::from(body_h);
    let content_w = inner_w.saturating_sub(4).max(8);
    detail.ensure_render_cache(content_w);

    let (rendered_count, is_empty_output) = detail
        .render_cache
        .as_ref()
        .map_or((0, true), |c| (c.lines.len(), c.is_empty_output));
    let max_scroll = rendered_count.saturating_sub(visible);
    detail.last_max_scroll = max_scroll;
    if detail.follow_tail {
        detail.scroll = max_scroll;
    } else {
        // 仅钳位，绝不因折行切换或 resize 缩小 `max_scroll` 而意外重开 `follow_tail`。
        detail.scroll = detail.scroll.min(max_scroll);
    }
    let scroll = detail.scroll;
    let is_following = detail.follow_tail;

    if body_h > 0 {
        let slice: Vec<Line<'static>> = detail
            .render_cache
            .as_ref()
            .map(|c| c.lines.iter().skip(scroll).take(visible).cloned().collect())
            .unwrap_or_default();
        f.render_widget(
            Paragraph::new(slice).style(Style::default().bg(theme::SURFACE)),
            Rect { x: inner.x, y: body_y, width: inner.width.saturating_sub(1), height: body_h },
        );
        render_thin_scrollbar(
            f,
            Rect { x: inner.x.saturating_add(inner.width.saturating_sub(1)), y: body_y, width: 1, height: body_h },
            rendered_count,
            visible,
            scroll,
        );
    }

    // 4. 固定底部 Footer（空输出按 0-0/0 计数）。
    let footer_total = if is_empty_output { 0 } else { rendered_count };
    render_detail_footer(
        f,
        Rect { x: inner.x, y: inner.y.saturating_add(inner.height.saturating_sub(footer_h)), width: inner.width, height: footer_h },
        detail,
        divider_line,
        DetailFooterMetrics { scroll, visible, total_lines: footer_total, is_following },
    );
}
