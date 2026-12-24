//! 活跃运行时状态渲染（`volatile_context_notes` 与 `compaction_ops` 共用单源）。

const MAX_RUNTIME_STATE_JOBS: usize = 10;
const MAX_RUNTIME_STATE_TODOS: usize = 10;
const MAX_RUNTIME_STATE_CMD_CHARS: usize = 120;

fn sanitize_runtime_state_inline(text: &str, max_chars: usize) -> String {
    let collapsed: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = collapsed.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let prefix: String = trimmed.chars().take(max_chars).collect();
        format!("{prefix}...")
    }
}

/// 渲染活跃后台作业的权威状态段（`volatile_context_notes` 与 `compaction_ops` 共用单源）。
/// - `include_elapsed_at = None`：用于每轮 volatile `<system-reminder>`，省略秒级 `elapsed` 以保持
///   KV-Cache 段落内容稳定（仅在 job_id/status 变更时触发增量刷新）。
/// - `include_elapsed_at = Some(now_epoch_secs)`：用于 compaction checkpoint 一次性快照，携带已运行时长。
pub(crate) fn render_active_background_jobs_section(
    session_id: &str,
    include_elapsed_at: Option<u64>,
) -> Option<String> {
    let jobs = pony_tools::jobs::list_active_jobs_for_session(session_id);
    if jobs.is_empty() {
        return None;
    }
    let total = jobs.len();
    let mut lines = vec![
        format!(
            "Active background jobs: ({total} active; authoritative runtime snapshot — do NOT busy-poll with `Run` e.g. `docker ps`/`ps`/`sleep`; before finishing your turn, poll with `JobOutput(jobId=...)` or stop unused jobs with `JobKill(jobId=...)`)"
        ),
    ];
    for job in jobs.into_iter().take(MAX_RUNTIME_STATE_JOBS) {
        let cmd_preview = sanitize_runtime_state_inline(&job.command, MAX_RUNTIME_STATE_CMD_CHARS);
        let desc = job
            .description
            .as_deref()
            .map(|d| sanitize_runtime_state_inline(d, 80))
            .filter(|d| !d.is_empty())
            .map(|d| format!(" — {d}"))
            .unwrap_or_default();
        if let Some(now_secs) = include_elapsed_at {
            let elapsed_secs = now_secs.saturating_sub(job.started_at);
            lines.push(format!(
                "- job_id={} status={} kind={} pid={} elapsed={}s cmd=`{}`{}",
                job.job_id, job.status, job.kind, job.pid, elapsed_secs, cmd_preview, desc
            ));
        } else {
            lines.push(format!(
                "- job_id={} status={} kind={} pid={} cmd=`{}`{}",
                job.job_id, job.status, job.kind, job.pid, cmd_preview, desc
            ));
        }
    }
    if total > MAX_RUNTIME_STATE_JOBS {
        lines.push(format!(
            "- ...and {} more active jobs (call `JobList` to inspect all).",
            total - MAX_RUNTIME_STATE_JOBS
        ));
    }
    Some(lines.join("\n"))
}

/// 为 Compaction Checkpoint 确定性采集活跃运行时状态（不依赖 LLM 自由摘要）。
/// 若当前会话无任何活跃后台作业、活跃目标或未完成待办，返回 `None`（保持零额外噪音）。
pub(crate) fn render_active_runtime_state_for_compaction(session_id: &str) -> Option<String> {
    let sid = session_id.trim();
    if sid.is_empty() {
        return None;
    }
    let now_epoch_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut sections: Vec<String> = Vec::new();

    if let Some(jobs_block) = render_active_background_jobs_section(sid, Some(now_epoch_secs)) {
        sections.push(jobs_block);
    }

    if let Some(active_goal) = crate::agent::goal::active_goal_for_session(sid) {
        let obj = sanitize_runtime_state_inline(&active_goal.objective, 160);
        sections.push(format!(
            "Active goal: {} (phase={}, round={}/{}).",
            obj, active_goal.phase, active_goal.rounds_started, active_goal.max_goal_rounds
        ));
    }

    if let Ok(res) = crate::agent::todo::todo_list(crate::agent::todo::TodoListArgs {
        session_id: Some(sid.to_string()),
    }) {
        let unfinished: Vec<String> = res
            .todos
            .iter()
            .filter(|t| {
                matches!(
                    t.status,
                    crate::agent::todo::TodoStatus::InProgress
                        | crate::agent::todo::TodoStatus::Pending
                )
            })
            .take(MAX_RUNTIME_STATE_TODOS)
            .map(|t| {
                let tag = match t.status {
                    crate::agent::todo::TodoStatus::InProgress => "in_progress",
                    _ => "pending",
                };
                format!("- [{}] {}", tag, sanitize_runtime_state_inline(&t.content, 120))
            })
            .collect();
        if !unfinished.is_empty() {
            sections.push(format!("Unfinished todos:\n{}", unfinished.join("\n")));
        }
    }

    if sections.is_empty() {
        None
    } else {
        // 大小写无关且容忍 `>` 前空白地防御不可信命令/待办文本提前闭合 XML 包装标签
        let body = sections.join("\n\n");
        Some(crate::agent::volatile_reminder_diff::escape_closing_tag(
            &body,
            "</active_runtime_state",
        ))
    }
}
