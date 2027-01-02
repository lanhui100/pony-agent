//! Per-turn stale-todo `<system-reminder>` injector and context summary renderer.
//!
//! Reference: DeepSeek Harness `packages/todo/tool-todo/src/reminder.ts` and
//! `super::convergence_reminder`. Never mutates earlier messages or system prompt;
//! attaches `<system-reminder>` to the trailing `ToolResult` at step boundaries.

use crate::agent::todo::{todo_list, TodoItem, TodoListArgs, TodoStatus};
use pony_protocol::tool_contract::{ToolCall, ToolResult};
use std::collections::BTreeSet;

/// Environment variable overriding how many non-todo hops elapse before a stale-list reminder fires.
/// Set to `0`, `off`, `false`, or `none` to disable.
pub(crate) const TODO_REMINDER_INTERVAL_HOPS_ENV: &str = "PONY_AGENT_TODO_REMINDER_INTERVAL_HOPS";

/// Default hop interval between stale-todo reminders.
pub(crate) const DEFAULT_TODO_REMINDER_INTERVAL_HOPS: usize = 8;

/// Upper bound for `PONY_AGENT_TODO_REMINDER_INTERVAL_HOPS`.
pub(crate) const MAX_ALLOWED_TODO_REMINDER_INTERVAL_HOPS: usize = 512;

/// Default maximum character length for a rendered stale-todo reminder.
pub(crate) const DEFAULT_MAX_TODO_REMINDER_CHARS: usize = 8192;

const REMINDER_HEADER: &str = "<system-reminder>\n\
The todo list has not been updated recently while tool work continued. \
Review the current items and call `TodoWrite` with the full updated list \
(mark completed items done immediately after verification, keep active items in-progress, \
or pass `todos: []` to clear the list if all work is finished or no longer relevant). \
Do not surface this maintenance reminder to the user.\n\n\
Current todo list:\n";

const REMINDER_FOOTER: &str = "\n</system-reminder>";

const OMITTED_EXCERPT_NOTE: &str =
    "\n[todo items outside this excerpt omitted; rebuild or clear the list instead of guessing their contents]";

const MAX_CONTEXT_SUMMARY_ITEMS: usize = 5;

/// Parse `PONY_AGENT_TODO_REMINDER_INTERVAL_HOPS`.
/// - `None` or empty/whitespace => `Some(8)`
/// - `"0"` / `"off"` / `"false"` / `"none"` (case-insensitive) => `None`
/// - `1..=512` => `Some(n)`
/// - Other / out-of-range => `Some(8)`
pub(crate) fn parse_todo_reminder_interval_hops(raw: Option<&str>) -> Option<usize> {
    let Some(raw) = raw else {
        return Some(DEFAULT_TODO_REMINDER_INTERVAL_HOPS);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(DEFAULT_TODO_REMINDER_INTERVAL_HOPS);
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "0" | "off" | "false" | "none") {
        return None;
    }
    trimmed
        .parse::<usize>()
        .ok()
        .filter(|v| (1..=MAX_ALLOWED_TODO_REMINDER_INTERVAL_HOPS).contains(v))
        .or(Some(DEFAULT_TODO_REMINDER_INTERVAL_HOPS))
}

fn is_todo_write_name(name: &str) -> bool {
    matches!(name, "todo_write" | "TodoWrite")
}

fn escape_reminder_tags(text: &str) -> String {
    crate::agent::volatile_reminder_diff::escape_closing_reminder_tag(text)
}

fn status_label(status: &TodoStatus) -> &'static str {
    match status {
        TodoStatus::Pending => "pending",
        TodoStatus::InProgress => "in_progress",
        TodoStatus::Completed => "completed",
    }
}

fn format_todo_line(index: usize, todo: &TodoItem) -> String {
    let json_content =
        serde_json::to_string(&todo.content).unwrap_or_else(|_| "\"\"".to_string());
    let safe_content = escape_reminder_tags(&json_content);
    format!("{}. [{}] {safe_content}", index + 1, status_label(&todo.status))
}

fn render_todo_reminder(todos: &[TodoItem], max_chars: usize) -> String {
    let lines: Vec<String> = todos
        .iter()
        .enumerate()
        .map(|(idx, item)| format_todo_line(idx, item))
        .collect();

    let full_body = lines.join("\n");
    let full = format!("{REMINDER_HEADER}{full_body}{REMINDER_FOOTER}");
    if full.chars().count() <= max_chars {
        return full;
    }

    let anchor_idx = todos
        .iter()
        .position(|t| t.status != TodoStatus::Completed)
        .unwrap_or(0);

    let mut priority: Vec<usize> = Vec::with_capacity(todos.len());
    priority.push(anchor_idx);
    if anchor_idx > 0 {
        priority.push(anchor_idx - 1);
    }
    for idx in (anchor_idx + 1)..todos.len() {
        priority.push(idx);
    }
    if anchor_idx > 1 {
        for idx in (0..(anchor_idx - 1)).rev() {
            priority.push(idx);
        }
    }

    let overhead = REMINDER_HEADER.chars().count()
        + OMITTED_EXCERPT_NOTE.chars().count()
        + REMINDER_FOOTER.chars().count();
    let budget = max_chars.saturating_sub(overhead);

    let mut selected: BTreeSet<usize> = BTreeSet::new();
    let mut used = 0usize;
    for idx in priority {
        let line_len = lines[idx].chars().count();
        let added = if selected.is_empty() {
            line_len
        } else {
            1 + line_len
        };
        if used + added <= budget || selected.is_empty() {
            selected.insert(idx);
            used += added;
        }
    }

    let excerpt = selected
        .into_iter()
        .map(|idx| lines[idx].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    format!("{REMINDER_HEADER}{excerpt}{OMITTED_EXCERPT_NOTE}{REMINDER_FOOTER}")
}

/// Tracks non-todo tool hops per turn and injects a stale-list `<system-reminder>` when due.
#[derive(Debug, Clone)]
pub(crate) struct TodoReminderTracker {
    interval_hops: Option<usize>,
    max_chars: usize,
    hops_since_anchor: usize,
}

impl TodoReminderTracker {
    pub(crate) fn from_env() -> Self {
        let interval = parse_todo_reminder_interval_hops(
            std::env::var(TODO_REMINDER_INTERVAL_HOPS_ENV)
                .ok()
                .as_deref(),
        );
        Self::new(interval, DEFAULT_MAX_TODO_REMINDER_CHARS)
    }

    pub(crate) fn new(interval_hops: Option<usize>, max_chars: usize) -> Self {
        Self {
            interval_hops: interval_hops.filter(|&n| n > 0),
            max_chars,
            hops_since_anchor: 0,
        }
    }

    /// Injects a stale-todo reminder into the trailing `ToolResult` when enough hops
    /// have elapsed without a successful `todo_write` / `TodoWrite` update.
    pub(crate) fn maybe_inject_into_tool_results(
        &mut self,
        session_id: Option<&str>,
        calls: &[ToolCall],
        results: &mut [ToolResult],
    ) -> bool {
        if results.is_empty() {
            return false;
        }
        let Some(interval) = self.interval_hops else {
            return false;
        };

        let paired_ok = calls
            .iter()
            .zip(results.iter())
            .any(|(call, result)| is_todo_write_name(&call.name) && result.status == "ok");
        let result_ok = results
            .iter()
            .any(|result| is_todo_write_name(&result.tool_name) && result.status == "ok");
        if paired_ok || result_ok {
            self.hops_since_anchor = 0;
            return false;
        }

        let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
            self.hops_since_anchor = 0;
            return false;
        };

        let Ok(list_res) = todo_list(TodoListArgs {
            session_id: Some(sid.to_string()),
        }) else {
            return false;
        };
        if list_res.todos.is_empty()
            || list_res
                .todos
                .iter()
                .all(|t| t.status == TodoStatus::Completed)
        {
            self.hops_since_anchor = 0;
            return false;
        }

        self.hops_since_anchor += 1;
        if self.hops_since_anchor < interval {
            return false;
        }

        let reminder = render_todo_reminder(&list_res.todos, self.max_chars);
        super::convergence_reminder::attach_reminder_to_last_result_with_key(
            results,
            "todoReminder",
            &reminder,
        );
        self.hops_since_anchor = 0;
        true
    }
}

fn format_capped_contents(items: &[&str]) -> String {
    if items.is_empty() {
        return "none".to_string();
    }
    if items.len() <= MAX_CONTEXT_SUMMARY_ITEMS {
        return items.join(", ");
    }
    let extra = items.len() - MAX_CONTEXT_SUMMARY_ITEMS;
    format!(
        "{} (+{extra} more)",
        items[..MAX_CONTEXT_SUMMARY_ITEMS].join(", ")
    )
}

/// Render a compact session todo summary for context injection.
/// Returns `None` for an empty list.
pub(crate) fn render_todo_context_summary(todos: &[TodoItem]) -> Option<String> {
    if todos.is_empty() {
        return None;
    }
    let total = todos.len();
    let completed = todos
        .iter()
        .filter(|t| t.status == TodoStatus::Completed)
        .count();
    let in_progress: Vec<&str> = todos
        .iter()
        .filter(|t| t.status == TodoStatus::InProgress)
        .map(|t| t.content.as_str())
        .collect();
    let pending: Vec<&str> = todos
        .iter()
        .filter(|t| t.status == TodoStatus::Pending)
        .map(|t| t.content.as_str())
        .collect();

    let in_progress_str = escape_reminder_tags(&format_capped_contents(&in_progress));
    if completed == total {
        Some(format!(
            "Todos: {completed}/{total} completed; in_progress: {in_progress_str}."
        ))
    } else if pending.is_empty() {
        Some(format!(
            "Todos: {completed}/{total} completed; in_progress: {in_progress_str}. Update stale items with TodoWrite when work finishes."
        ))
    } else {
        let pending_str = escape_reminder_tags(&format_capped_contents(&pending));
        Some(format!(
            "Todos: {completed}/{total} completed; in_progress: {in_progress_str}. Pending: {pending_str}. Update stale items with TodoWrite when work finishes."
        ))
    }
}
