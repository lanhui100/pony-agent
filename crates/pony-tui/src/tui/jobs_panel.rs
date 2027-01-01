//! 后台作业（`job_start` / Run 到期 promote）的 TUI 可见面。
//!
//! 为什么需要这一层：`crates/pony-agent-core/src/agent/jobs.rs` 的注册表此前在 `src/bin/`
//! 下**引用数为 0** —— 作业只在聊天流里留一行工具回执，还在跑 / 跑完 / 失败都没有家，
//! 状态条也无法回答「现在有什么在跑」（见 ADR `2026-11-17-tui-task-visibility-bottom-drawer`）。
//!
//! 分层：本模块只做「注册表 → 视图态」投影（[`JobsViewState`]，可无 TTY 单测）与行渲染；
//! 刷新是**拉取式**（与 `team-panel-live-polling` 同构），不新增事件通道、不改作业生命周期。

use super::{GLYPH_CHECK, GLYPH_CROSS, TuiState, Span, Style, theme, Modifier};
use super::task_center::RowSelection;
use pony_agent_core::agent::jobs::{JobListArgs, JobListItem, job_list_scoped};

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

    /// 行首状态符号：与任务看板（`✓ ● ○ ✘`）同一套视觉语法；完成态走
    /// [`GLYPH_CHECK`]（含 VS15），避免终端回落成彩色 emoji。
    ///
    /// 失败与被杀**共用同一个叉号** [`GLYPH_CROSS`]：两者对用户都是「这个作业没成」，
    /// 区别由行尾状态词（`failed` / `killed`）承担，不靠字形再加一层分叉。
    pub fn glyph(self) -> &'static str {
        match self {
            Self::Running => "●",
            Self::Completed => GLYPH_CHECK,
            // 失败与被杀对用户都是「这个作业没成」：共用同一叉号，区别只由行尾状态词承担。
            Self::Failed | Self::Killed => GLYPH_CROSS,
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
    /// 结束时刻（Unix 秒；运行中为 `None`，终态后冻结用于展示最终耗时）。
    pub ended_at: Option<u64>,
}

impl JobViewRow {
    fn from_item(item: JobListItem) -> Self {
        Self {
            id: item.job_id,
            command: item.command,
            description: item.description,
            status: JobStatus::from_wire(&item.status),
            started_at: item.started_at,
            ended_at: item.ended_at,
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
pub(crate) fn compact_command(command: &str) -> String {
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

/// 两个 Unix 秒时刻之间的运行时长（用于已结束任务保留最终耗时）。
pub(crate) fn format_elapsed_between(started_at: u64, ended_at: u64) -> String {
    if started_at == 0 || ended_at <= started_at {
        return String::new();
    }
    format_elapsed_secs(ended_at.saturating_sub(started_at))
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

/// 两个 Unix 毫秒时刻之间的运行时长（用于已结束子代理冻结最终耗时）。
pub(crate) fn format_elapsed_ms_between(started_at_ms: u64, ended_at_ms: u64) -> String {
    if started_at_ms == 0 || ended_at_ms <= started_at_ms {
        return String::new();
    }
    format_elapsed_secs(ended_at_ms.saturating_sub(started_at_ms) / 1000)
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
pub(super) fn sync_jobs_from_registry(state: &mut TuiState) {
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

/// 顶部紧凑统计行：`后台任务 {total} · 运行中 {running}`（有已结束/失败项时分别补充）。
fn summary_text(total: usize, running: usize, attention: usize) -> String {
    use std::fmt::Write;
    let finished = total.saturating_sub(running).saturating_sub(attention);
    let mut text = format!("后台任务 {total} · 运行中 {running}");
    if finished > 0 {
        let _ = write!(text, " · 已结束 {finished}");
    }
    if attention > 0 {
        let _ = write!(text, " · 失败 {attention}");
    }
    text
}

/// 作业行运行时长：运行中实时递增；终态且有 `ended_at` 时冻结为最终耗时。
fn job_elapsed(job: &JobViewRow) -> String {
    if job.status.is_running() {
        format_elapsed(job.started_at)
    } else if let Some(ended_at) = job.ended_at {
        format_elapsed_between(job.started_at, ended_at)
    } else {
        String::new()
    }
}

/// 单条作业行：`{图标} {主文案}{ · 时长}`（无 pid / 无 owned|promoted / 无英文状态词）。
fn job_line(job: &JobViewRow) -> String {
    let elapsed = job_elapsed(job);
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
    if let Some(view) = state
        .jobs_state
        .as_ref()
        .filter(|view| !view.jobs.is_empty())
    {
        return live_jobs_lines(view, selected);
    }
    // 历史兜底：live 作业表为空（`None` 或空表）时才回落到本会话历史快照。
    // 为什么不与 live 并列：历史作业恒 `Completed`，与「正在跑」的 live 行并列会让
    // 「现在有什么在跑」这个唯一问题失去答案；且历史行不可打开详情，混排会误导用户点击。
    if let Some(jobs) = state
        .history_snapshot
        .as_ref()
        .map(|snapshot| snapshot.jobs.as_slice())
        .filter(|jobs| !jobs.is_empty())
    {
        return history_jobs_lines(jobs);
    }
    if state.jobs_state.is_none() {
        return vec![vec![Span::styled(
            "尚未同步后台任务",
            Style::default().fg(theme::GHOST),
        )]];
    }
    vec![vec![Span::styled(
        "当前没有后台任务",
        Style::default().fg(theme::GHOST),
    )]]
}

/// 历史作业不可打开详情的原因（逐字冻结，供渲染与验收测试共用）。
pub(crate) const JOB_HISTORY_HINT: &str = "历史作业不可打开详情（进程已结束）";

/// live 作业表的结构化行：统计行 → 作业行 → 空行 → 底部提示行。
fn live_jobs_lines(view: &JobsViewState, selected: Option<usize>) -> Vec<Vec<Span<'static>>> {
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

/// 历史作业的结构化行：与 live 同构（统计行 → 作业行 → 空行 → 提示行），
/// 但**行一律不可选中**、提示行换成 [`JOB_HISTORY_HINT`]。
///
/// 为什么不可选中：进程已结束，作业详情（日志 / 退出码）已无处可取；把行算进可选范围
/// 只会让 `↑↓` 停在一个按 Enter 没反应的位置。
fn history_jobs_lines(jobs: &[JobViewRow]) -> Vec<Vec<Span<'static>>> {
    let attention = jobs
        .iter()
        .filter(|job| job.status.needs_attention())
        .count();
    let mut rows: Vec<Vec<Span<'static>>> = vec![vec![Span::styled(
        summary_text(jobs.len(), 0, attention),
        Style::default().fg(theme::MUTED),
    )]];
    rows.extend(
        jobs.iter()
            .map(|job| job_spans(job, RowSelection::Unselected)),
    );
    rows.push(Vec::new());
    rows.push(vec![Span::styled(
        JOB_HISTORY_HINT,
        Style::default().fg(theme::GHOST),
    )]);
    rows
}

/// 单条作业的带样式片段：语义色图标 + 主文案 + 弱化时长；选中行由渲染层整行铺 `SURFACE_SEL` + 主文案加粗（无前方竖线，零抖动）。
///
/// 完成态 `GLYPH_CHECK`（含 VS15）走 `theme::CHECK`（恒灰）：勾选不参与语义色，避免整屏暖灰里出现彩色噪点。
fn job_spans(job: &JobViewRow, selection: RowSelection) -> Vec<Span<'static>> {
    let glyph_style = match job.status {
        JobStatus::Running => Style::default().fg(theme::ACCENT),
        JobStatus::Completed => Style::default().fg(theme::CHECK),
        JobStatus::Failed => Style::default().fg(theme::DANGER),
        JobStatus::Killed => Style::default().fg(theme::MUTED),
    };
    let mut spans: Vec<Span<'static>> = Vec::new();
    spans.push(Span::styled(job.status.glyph(), glyph_style));
    spans.push(Span::raw(" "));
    let text_style = if selection.is_selected() {
        Style::default()
            .fg(theme::INK)
            .bg(theme::SURFACE_SEL)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme::INK)
    };
    spans.push(Span::styled(job.primary_text(), text_style));
    let elapsed = job_elapsed(job);
    if !elapsed.is_empty() {
        spans.push(Span::styled(
            format!(" · {elapsed}"),
            Style::default().fg(theme::GHOST),
        ));
    }
    spans
}

// -----------------------------------------------------------------------------
// 后台作业详情覆盖层（实现拆分至同级模块 `job_detail.rs`）
// -----------------------------------------------------------------------------

#[path = "job_output_sanitizer.rs"]
pub(crate) mod job_output_sanitizer;

#[path = "job_detail.rs"]
mod job_detail;

pub use self::job_detail::{JobDetailState, JobWrapMode};
pub(crate) use self::job_detail::{
    clear_job_detail_search, confirm_job_detail_search, detail_copy_payload, kill_detail_job,
    open_selected_job_detail, pan_job_detail_horizontal, pop_job_detail_search_char,
    push_job_detail_search_char, refresh_job_detail, render_detail, scroll_job_detail,
    scroll_job_detail_bottom, scroll_job_detail_top, set_job_detail_notice,
    JobSearchDirection, start_job_detail_search, step_job_detail_search_match, toggle_job_detail_command_expand,
    toggle_job_detail_line_numbers, toggle_job_detail_wrap,
};
#[cfg(test)]
pub(crate) use self::job_detail::{JOB_DETAIL_COPY_MAX_BYTES, detail_render_lines};
#[cfg(test)]
pub(crate) use self::job_output_sanitizer::{
    sanitize_job_output_lines, sanitize_job_output_styled_lines, strip_ansi_and_controls,
};
