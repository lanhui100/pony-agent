//! 后台作业（`job_start` / Run 到期 promote）的 TUI 可见面。
//!
//! 为什么需要这一层：`crates/pony-agent-core/src/agent/jobs.rs` 的注册表此前在 `src/bin/`
//! 下**引用数为 0** —— 作业只在聊天流里留一行工具回执，还在跑 / 跑完 / 失败都没有家，
//! 状态条也无法回答「现在有什么在跑」（见 ADR `2026-11-17-tui-task-visibility-bottom-drawer`）。
//!
//! 分层：本模块只做「注册表 → 视图态」投影（[`JobsViewState`]，可无 TTY 单测）与行渲染；
//! 刷新是**拉取式**（与 `team-panel-live-polling` 同构），不新增事件通道、不改作业生命周期。

use super::*;
use std::fmt::Write as _;
use super::task_center::RowSelection;
use pony_agent_core::agent::jobs::{
    JOB_BUFFER_CAP, JobKillArgs, JobListArgs, JobListItem, JobOutputArgs, job_kill_scoped,
    job_list_scoped, job_output_scoped,
};

/// 作业状态（wire 口径：`running` / `completed` / `failed` / `killed`）。
///
/// 未知值一律降级 [`JobStatus::Running`]？不 —— 降级成 Running 会把已结束的作业长期算作
/// 「还在跑」，与看板纪律（「绝不把状态吞成成功」）同源地反过来：**未知值降级为 Failed**，
/// 让用户去看一眼，而不是假装它活着。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Completed,
    Failed,
    Killed,
}

impl JobStatus {
    pub fn from_wire(status: &str) -> Self {
        match status.trim().to_ascii_lowercase().as_str() {
            "running" => Self::Running,
            "completed" | "complete" | "done" | "exited" => Self::Completed,
            "killed" | "canceled" | "cancelled" | "stopped" => Self::Killed,
            _ => Self::Failed,
        }
    }

    /// 行首状态符号：与任务看板（`✔ ● ○ ✕`）同一套视觉语法。
    pub fn glyph(self) -> &'static str {
        match self {
            Self::Running => "●",
            Self::Completed => "✔",
            Self::Failed => "✘",
            Self::Killed => "✕",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Killed => "killed",
        }
    }

    pub fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }

    /// 「需要人看一眼」：失败算，被杀不算（用户自己叫停的是预期结果）。
    pub fn needs_attention(self) -> bool {
        matches!(self, Self::Failed)
    }
}

/// 一条作业的视图行（只留面向用户的字段：主文案、状态、起始时刻）。
///
/// 刻意**不含** `pid` / `kind`（`owned`/`promoted`）：它们是内部实现细节，用户看
/// 「这个后台任务在干什么、跑了多久、还在不在跑」即可（ADR
/// `2026-11-25-tui-drawer-ux-and-subagent-visibility`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobViewRow {
    pub id: String,
    pub command: String,
    /// 面向用户的中文描述（优先作为主文案）；`None` ⇒ 回退精简命令。
    pub description: Option<String>,
    pub status: JobStatus,
    /// 起始时刻（Unix 秒，与 `JobListItem.started_at` 同口径），用于展示运行时长。
    pub started_at: u64,
}

impl JobViewRow {
    fn from_item(item: JobListItem) -> Self {
        Self {
            id: item.job_id,
            command: item.command,
            description: item.description,
            status: JobStatus::from_wire(&item.status),
            started_at: item.started_at,
        }
    }

    /// 行主文案：优先中文描述，无描述时回退精简后的命令。
    pub fn primary_text(&self) -> String {
        match self.description.as_deref().map(str::trim) {
            Some(text) if !text.is_empty() => text.to_string(),
            _ => compact_command(&self.command),
        }
    }
}

/// 命令精简：单行化 + 长度截断（TUI 一行放不下完整 shell 命令，截断后由折行兜底）。
fn compact_command(command: &str) -> String {
    const MAX_CHARS: usize = 80;
    let single_line = command.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.chars().count() <= MAX_CHARS {
        return single_line;
    }
    let mut out: String = single_line.chars().take(MAX_CHARS).collect();
    out.push('…');
    out
}

/// 运行时长（`started_at` 为 Unix 秒；`0` 或未来时刻 ⇒ 空串，不编造时长）。
///
/// 口径：`<60s` 显示 `Ns`；`<60m` 显示 `Nm Ss`；其余 `Nh Nm`。
pub(crate) fn format_elapsed(started_at: u64) -> String {
    if started_at == 0 {
        return String::new();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    format_elapsed_secs(now.saturating_sub(started_at))
}

/// 运行时长（`started_at_ms` 为 Unix 毫秒口径，供子代理运行记录使用）。
pub(crate) fn format_elapsed_ms(started_at_ms: u64) -> String {
    if started_at_ms == 0 {
        return String::new();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    format_elapsed_secs(now.saturating_sub(started_at_ms) / 1000)
}

/// 秒差 → 人读时长（`0` ⇒ 空串：刚开始的任务不显示「0s」噪声）。
fn format_elapsed_secs(secs: u64) -> String {
    if secs == 0 {
        return String::new();
    }
    if secs < 60 {
        return format!("{secs}s");
    }
    let minutes = secs / 60;
    if minutes < 60 {
        return format!("{minutes}m{}s", secs % 60);
    }
    format!("{}h{}m", minutes / 60, minutes % 60)
}

/// 作业视图态：`None`（从未同步）与「同步了但为空」是两件事 —— 前者摘要段不出现，
/// 后者摘要段也不出现，但抽屉能给出「当前没有后台作业」的可引导空态。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JobsViewState {
    pub jobs: Vec<JobViewRow>,
}

impl JobsViewState {
    pub fn from_items(items: Vec<JobListItem>) -> Self {
        Self {
            jobs: items.into_iter().map(JobViewRow::from_item).collect(),
        }
    }

    /// `(running, needs_attention)` 计数，供状态条摘要与页签徽标共用。
    pub fn counts(&self) -> (usize, usize) {
        let running = self.jobs.iter().filter(|job| job.status.is_running()).count();
        let attention = self
            .jobs
            .iter()
            .filter(|job| job.status.needs_attention())
            .count();
        (running, attention)
    }
}

/// 读作业注册表 → `TuiState::jobs_state`（唯一同步点）。
///
/// **只装当前会话归属**的作业（契约 B012）：注册表是进程级的，`job_start` / Run 到期 promote
/// 的作业带 `owner = 发起会话`；不分会话过滤会把别的会话（含 teammate 子会话）的后台任务
/// 混进本条会话的状态栏与抽屉。过滤在注册表层完成（`job_list_scoped`），非 owner 的作业
/// **连存在性都不暴露**。
///
/// 与 `sync_tasks_from_store` 同一形态：失败只写状态文案，不清空既有快照
/// （清空会让「正在跑」在界面上瞬间消失，比显示旧数据更误导）。
pub fn sync_jobs_from_registry(state: &mut TuiState) {
    match job_list_scoped(JobListArgs {}, Some(state.session_id.as_str())) {
        Ok(result) => {
            state.jobs_state = Some(JobsViewState::from_items(result.jobs));
        }
        Err(error) => {
            state.status_text = format!("后台任务同步失败: {error}");
        }
    }
}

/// 抽屉 Jobs 页签的纯文本行（无 `Frame` 依赖，供测试与诊断读取）。
///
/// 空态**一行**：抽屉空间有限，解释性长句留给 `/panel` 之外的可发现性通道；
/// 同一页签同一时刻只给一句可行动结论。
///
/// 渲染走 [`styled_lines`]（带样式与选中态），本函数是它的纯文本投影 —— 两者共用
/// [`summary_text`] / [`job_line`]，不会出现「测试看到 A、屏幕上画 B」。
#[expect(dead_code, reason = "纯文本投影保留给诊断/测试读取，当前仅带样式路径上屏")]
pub(crate) fn render_lines(state: &TuiState) -> Vec<String> {
    let Some(view) = state.jobs_state.as_ref() else {
        return vec!["尚未同步后台任务".to_string()];
    };
    if view.jobs.is_empty() {
        return vec!["当前没有后台任务".to_string()];
    }
    let (running, attention) = view.counts();
    let mut lines = vec![summary_text(view.jobs.len(), running, attention)];
    for job in &view.jobs {
        lines.push(job_line(job));
    }
    lines.push(String::new());
    if running > 0 {
        lines.push(JOB_KILL_HINT.to_string());
    } else {
        lines.push(JOB_DETAIL_HINT.to_string());
    }
    lines
}

/// 可终止作业的底部提示（保留「x / Ctrl+K 终止后台任务」子串以兼容既有契约测试）。
pub(crate) const JOB_KILL_HINT: &str = "↑↓ 选择 · Enter 查看详情 · x / Ctrl+K 终止后台任务";
/// 无运行中作业时的底部提示（已完成/失败作业仍可按 Enter 查看日志与退出码）。
pub(crate) const JOB_DETAIL_HINT: &str = "↑↓ 选择 · Enter 查看详情";

/// 顶部紧凑统计行：`后台任务 {total} · 运行中 {running}`（有失败时补 `· 失败 N`）。
fn summary_text(total: usize, running: usize, attention: usize) -> String {
    if attention > 0 {
        format!("后台任务 {total} · 运行中 {running} · 失败 {attention}")
    } else {
        format!("后台任务 {total} · 运行中 {running}")
    }
}

/// 单条作业行：`{图标} {主文案}{ · 时长}`（无 pid / 无 owned|promoted / 无英文状态词）。
fn job_line(job: &JobViewRow) -> String {
    let elapsed = if job.status.is_running() {
        format_elapsed(job.started_at)
    } else {
        String::new()
    };
    let suffix = if elapsed.is_empty() {
        String::new()
    } else {
        format!(" · {elapsed}")
    };
    format!("{} {}{suffix}", job.status.glyph(), job.primary_text())
}

/// 抽屉 Jobs 页签的结构化行（多 `Span` + 精确样式；渲染层按宽度折行）。
///
/// 与 [`render_lines`] 同源（同一 `primary_text` / 统计口径），只是多了样式与选中态。
pub(crate) fn styled_lines(state: &TuiState, selected: Option<usize>) -> Vec<Vec<Span<'static>>> {
    let Some(view) = state.jobs_state.as_ref() else {
        return vec![vec![Span::styled(
            "尚未同步后台任务",
            Style::default().fg(theme::GHOST),
        )]];
    };
    if view.jobs.is_empty() {
        return vec![vec![Span::styled(
            "当前没有后台任务",
            Style::default().fg(theme::GHOST),
        )]];
    }
    let (running, attention) = view.counts();
    let mut rows: Vec<Vec<Span<'static>>> = vec![vec![Span::styled(
        summary_text(view.jobs.len(), running, attention),
        Style::default().fg(theme::MUTED),
    )]];
    for (index, job) in view.jobs.iter().enumerate() {
        rows.push(job_spans(job, RowSelection::from_match(selected, index)));
    }
    rows.push(Vec::new());
    rows.push(vec![Span::styled(
        if running > 0 {
            JOB_KILL_HINT
        } else {
            JOB_DETAIL_HINT
        },
        Style::default().fg(theme::GHOST),
    )]);
    rows
}

/// 单条作业的带样式片段：语义色图标 + 主文案 + 弱化时长；选中行铺 `SURFACE_SEL` + `▏` 选中条。
fn job_spans(job: &JobViewRow, selection: RowSelection) -> Vec<Span<'static>> {
    let glyph_style = match job.status {
        JobStatus::Running => Style::default().fg(theme::ACCENT),
        JobStatus::Completed => Style::default().fg(theme::SUCCESS),
        JobStatus::Failed => Style::default().fg(theme::DANGER),
        JobStatus::Killed => Style::default().fg(theme::MUTED),
    };
    let mut spans: Vec<Span<'static>> = Vec::new();
    if selection.is_selected() {
        spans.push(Span::styled("▏", Style::default().fg(theme::ACCENT)));
    }
    spans.push(Span::styled(job.status.glyph(), glyph_style));
    spans.push(Span::raw(" "));
    let text_style = if selection.is_selected() {
        Style::default()
            .fg(theme::INK)
            .bg(theme::SURFACE_SEL)
    } else {
        Style::default().fg(theme::INK)
    };
    spans.push(Span::styled(job.primary_text(), text_style));
    let elapsed = if job.status.is_running() {
        format_elapsed(job.started_at)
    } else {
        String::new()
    };
    if !elapsed.is_empty() {
        spans.push(Span::styled(
            format!(" · {elapsed}"),
            Style::default().fg(theme::GHOST),
        ));
    }
    spans
}

// -----------------------------------------------------------------------------
// 后台作业详情覆盖层（Jobs 页签 Enter 打开；复刻 GoalDetail 覆盖层语法）
// -----------------------------------------------------------------------------

/// 详情页顶部固定操作提示。
pub(crate) const JOB_DETAIL_OVERLAY_HINT: &str = "↑↓/PgUp/PgDn 滚动 · x/Ctrl+K 终止 · r 刷新 · Esc 关闭";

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
    fn append_output(&mut self, chunk: &str) {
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

/// 详情覆盖层的纯文本行（无 `Frame` 依赖，供单测与渲染共用）。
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
    if detail.output.is_empty() {
        lines.push("（暂无输出）".to_string());
    } else {
        for raw_line in detail.output.lines() {
            lines.push(raw_line.to_string());
        }
    }
    lines
}

/// 渲染后台作业详情居中覆盖层（宽最多 96 列，高最多占屏 `area.height - 4`）。
pub(crate) fn render_detail(f: &mut Frame<'_>, area: Rect, state: &mut TuiState) {
    let Some(detail_title) = state.job_detail.as_ref().map(JobDetailState::title) else {
        return;
    };
    let pw = 96u16
        .min(area.width.saturating_sub(4))
        .max(24)
        .min(area.width);
    let inner_w = usize::from(pw).saturating_sub(2).max(8);

    // 将头部元信息与正文输出按首个空行分隔，避免作业 stdout 恰好以「状态 /命令 」开头被误着色。
    let mut wrapped: Vec<Line<'static>> = Vec::new();
    let mut in_body = false;
    for text in detail_render_lines(state) {
        if text.is_empty() {
            in_body = true;
            wrapped.push(blank());
            continue;
        }
        let style = if !in_body {
            if text.starts_with("状态 ") {
                Style::default().fg(theme::ACCENT)
            } else if text.starts_with("命令 ") {
                Style::default().fg(theme::INK_SOFT)
            } else if text.starts_with("提示 ") {
                Style::default().fg(theme::WARN)
            } else if text.starts_with("刷新失败 ") {
                Style::default().fg(theme::DANGER)
            } else {
                Style::default().fg(theme::INK_SOFT)
            }
        } else if text == "（暂无输出）" {
            Style::default().fg(theme::GHOST)
        } else {
            Style::default().fg(theme::INK)
        };
        wrapped.extend(wrap_line(&Line::from(Span::styled(text, style)), inner_w));
    }

    let ph = u16::try_from(wrapped.len())
        .unwrap_or(u16::MAX)
        .saturating_add(4)
        .min(area.height.saturating_sub(4).max(10))
        .max(10)
        .min(area.height);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(pw)) / 2,
        y: area.y + (area.height.saturating_sub(ph)) / 2,
        width: pw,
        height: ph,
    };
    let panel_title = format!("后台任务 · {detail_title}");
    let body = draw_panel(f, rect, &panel_title, JOB_DETAIL_OVERLAY_HINT);
    let visible = usize::from(body.height);
    let max_scroll = wrapped.len().saturating_sub(visible);
    let scroll = if let Some(detail) = state.job_detail.as_mut() {
        if detail.follow_tail {
            detail.scroll = max_scroll;
        } else if detail.scroll >= max_scroll {
            detail.scroll = max_scroll;
            detail.follow_tail = true;
        }
        detail.scroll
    } else {
        0
    };
    let slice: Vec<Line<'static>> = wrapped.into_iter().skip(scroll).take(visible).collect();
    f.render_widget(
        Paragraph::new(slice).style(Style::default().bg(theme::SURFACE)),
        body,
    );
}
