// crates/pony-agent-core/src/agent/runtime/tests/todo_reminder_contract.rs
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pony_protocol::todo::{TodoItem, TodoListArgs, TodoStatus, TodoWriteArgs, TodoWriteResult};
use pony_protocol::tool_contract::{ToolCall, ToolResult};
use serde_json::json;

use crate::agent::runtime::todo_reminder::{
    parse_todo_reminder_interval_hops, render_todo_context_summary, TodoReminderTracker,
};
use crate::agent::todo::{
    install_todo_event_observer, todo_clear, todo_list, todo_write, TodoEvent,
};

static NEXT_SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

/// Generates a globally unique session_id per test and cleans up TODO_STORE on drop.
struct IsolatedSession {
    id: String,
}

impl IsolatedSession {
    fn new(prefix: &str) -> Self {
        let seq = NEXT_SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!(
            "todo-reminder-contract-{prefix}-{}-{seq}",
            std::process::id()
        );
        let _ = todo_clear(&id);
        Self { id }
    }

    fn id(&self) -> &str {
        &self.id
    }
}

impl Drop for IsolatedSession {
    fn drop(&mut self) {
        let _ = todo_clear(&self.id);
    }
}

fn make_todo(content: &str, status: TodoStatus) -> TodoItem {
    TodoItem::new(content, status)
}

fn write_todos(session_id: &str, todos: Vec<TodoItem>) -> TodoWriteResult {
    todo_write(TodoWriteArgs {
        todos,
        session_id: Some(session_id.to_string()),
    })
    .expect("todo_write should succeed")
}

fn list_todos(session_id: &str) -> Vec<TodoItem> {
    todo_list(TodoListArgs {
        session_id: Some(session_id.to_string()),
    })
    .expect("todo_list should succeed")
    .todos
}

fn make_call(tool_name: &str) -> ToolCall {
    ToolCall {
        name: tool_name.to_string(),
        arguments: json!({}),
        call_id: None,
        plan: None,
    }
}

fn make_result(tool_name: &str, status: &str, output: &str) -> ToolResult {
    ToolResult {
        tool_name: tool_name.to_string(),
        status: status.to_string(),
        output: output.to_string(),
        duration_ms: 1,
    }
}

/// Extracts the injected reminder text whether the implementation injected a
/// JSON `"todoReminder"` field or appended plain text to `output`.
fn extract_reminder(output: &str) -> Option<String> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(output) {
        if let Some(reminder) = value.get("todoReminder").and_then(|v| v.as_str()) {
            return Some(reminder.to_string());
        }
    }
    let start = output.find("<system-reminder>")?;
    let end = output[start..].find("</system-reminder>")?;
    Some(output[start..start + end + "</system-reminder>".len()].to_string())
}

#[test]
fn todo_write_counts_pending_and_clear_semantics_and_observer_fires() {
    let session = IsolatedSession::new("counts-clear");
    let observed: Arc<Mutex<Vec<(String, usize)>>> = Arc::new(Mutex::new(Vec::new()));
    let observed_for_cb = Arc::clone(&observed);
    let target_session = session.id().to_string();

    install_todo_event_observer(Arc::new(move |event| {
        let TodoEvent::Changed { session_id, todos } = event;
        if session_id == &target_session {
            observed_for_cb
                .lock()
                .expect("observer lock poisoned")
                .push((session_id.clone(), todos.len()));
        }
    }));

    let items = vec![
        make_todo("done task", TodoStatus::Completed),
        make_todo("active task", TodoStatus::InProgress),
        make_todo("queued task 1", TodoStatus::Pending),
        make_todo("queued task 2", TodoStatus::Pending),
    ];

    let result: TodoWriteResult = write_todos(session.id(), items);
    assert!(result.success);
    assert_eq!(result.count, 4);
    assert_eq!(result.completed_count, 1);
    assert_eq!(result.in_progress_count, 1);
    assert_eq!(result.pending_count, 2);

    let stored = list_todos(session.id());
    assert_eq!(stored.len(), 4);
    {
        let events = observed.lock().expect("observer lock poisoned");
        assert!(
            events.iter().any(|(sid, len)| sid == session.id() && *len == 4),
            "expected TodoEvent::Changed for session {} with 4 items, got {:?}",
            session.id(),
            *events
        );
    }

    assert!(todo_clear(session.id()));
    assert!(list_todos(session.id()).is_empty());
    assert!(!todo_clear(session.id()));
}

#[test]
fn parse_todo_reminder_interval_hops_covers_all_boundaries() {
    assert_eq!(parse_todo_reminder_interval_hops(None), Some(8));
    assert_eq!(parse_todo_reminder_interval_hops(Some("")), Some(8));

    assert_eq!(parse_todo_reminder_interval_hops(Some("0")), None);
    assert_eq!(parse_todo_reminder_interval_hops(Some("off")), None);
    assert_eq!(parse_todo_reminder_interval_hops(Some("false")), None);
    assert_eq!(parse_todo_reminder_interval_hops(Some("none")), None);

    assert_eq!(parse_todo_reminder_interval_hops(Some("1")), Some(1));
    assert_eq!(parse_todo_reminder_interval_hops(Some("8")), Some(8));
    assert_eq!(parse_todo_reminder_interval_hops(Some("512")), Some(512));

    assert_eq!(parse_todo_reminder_interval_hops(Some("513")), Some(8));
    assert_eq!(parse_todo_reminder_interval_hops(Some("9999")), Some(8));
    assert_eq!(parse_todo_reminder_interval_hops(Some("-1")), Some(8));
    assert_eq!(parse_todo_reminder_interval_hops(Some("abc")), Some(8));
}

#[test]
fn tracker_injects_at_threshold_and_resets_after_firing() {
    let session = IsolatedSession::new("threshold-reset");
    write_todos(
        session.id(),
        vec![
            make_todo("already done", TodoStatus::Completed),
            make_todo("finish parser", TodoStatus::InProgress),
            make_todo("add unit tests", TodoStatus::Pending),
        ],
    );

    let mut tracker = TodoReminderTracker::new(Some(3), 4000);
    let calls = vec![make_call("read_file")];

    let mut r1 = vec![make_result("read_file", "ok", r#"{"ok":true}"#)];
    assert!(!tracker.maybe_inject_into_tool_results(Some(session.id()), &calls, &mut r1));
    assert!(extract_reminder(&r1[0].output).is_none());

    let mut r2 = vec![make_result("read_file", "ok", r#"{"ok":true}"#)];
    assert!(!tracker.maybe_inject_into_tool_results(Some(session.id()), &calls, &mut r2));
    assert!(extract_reminder(&r2[0].output).is_none());

    let mut r3 = vec![
        make_result("read_file", "ok", r#"{"ok":true,"idx":0}"#),
        make_result("read_file", "ok", r#"{"ok":true,"idx":1}"#),
    ];
    assert!(tracker.maybe_inject_into_tool_results(Some(session.id()), &calls, &mut r3));
    assert!(
        extract_reminder(&r3[0].output).is_none(),
        "reminder should only be injected on the last ToolResult"
    );
    let reminder = extract_reminder(&r3[1].output)
        .expect("expected reminder on last ToolResult at threshold hop");
    assert!(reminder.starts_with("<system-reminder>"));
    assert!(reminder.ends_with("</system-reminder>"));
    assert!(reminder.contains("finish parser"));
    assert!(reminder.contains("add unit tests"));

    let mut r4 = vec![make_result("read_file", "ok", r#"{"ok":true}"#)];
    assert!(!tracker.maybe_inject_into_tool_results(Some(session.id()), &calls, &mut r4));
    assert!(extract_reminder(&r4[0].output).is_none());

    let mut r5 = vec![make_result("read_file", "ok", r#"{"ok":true}"#)];
    assert!(!tracker.maybe_inject_into_tool_results(Some(session.id()), &calls, &mut r5));

    let mut r6 = vec![make_result("read_file", "ok", r#"{"ok":true}"#)];
    assert!(tracker.maybe_inject_into_tool_results(Some(session.id()), &calls, &mut r6));
    assert!(extract_reminder(&r6[0].output).is_some());
}

#[test]
fn tracker_resets_on_successful_todo_write_and_disarms_when_completed_or_cleared() {
    let session = IsolatedSession::new("reset-disarm");
    write_todos(
        session.id(),
        vec![make_todo("ship feature", TodoStatus::InProgress)],
    );

    let mut tracker = TodoReminderTracker::new(Some(3), 4000);
    let read_calls = vec![make_call("read_file")];

    for _ in 0..2 {
        let mut results = vec![make_result("read_file", "ok", "ok")];
        assert!(!tracker.maybe_inject_into_tool_results(
            Some(session.id()),
            &read_calls,
            &mut results
        ));
    }

    let write_calls = vec![make_call("todo_write")];
    let mut write_results = vec![make_result("todo_write", "ok", r#"{"success":true}"#)];
    assert!(!tracker.maybe_inject_into_tool_results(
        Some(session.id()),
        &write_calls,
        &mut write_results
    ));
    assert!(extract_reminder(&write_results[0].output).is_none());

    let pascal_calls = vec![make_call("TodoWrite")];
    let mut pascal_results = vec![make_result("TodoWrite", "ok", r#"{"success":true}"#)];
    assert!(!tracker.maybe_inject_into_tool_results(
        Some(session.id()),
        &pascal_calls,
        &mut pascal_results
    ));
    assert!(extract_reminder(&pascal_results[0].output).is_none());

    for _ in 0..2 {
        let mut results = vec![make_result("read_file", "ok", "ok")];
        assert!(!tracker.maybe_inject_into_tool_results(
            Some(session.id()),
            &read_calls,
            &mut results
        ));
    }

    write_todos(
        session.id(),
        vec![make_todo("ship feature", TodoStatus::Completed)],
    );
    let mut completed_results = vec![make_result("read_file", "ok", "ok")];
    assert!(!tracker.maybe_inject_into_tool_results(
        Some(session.id()),
        &read_calls,
        &mut completed_results
    ));
    assert!(extract_reminder(&completed_results[0].output).is_none());

    assert!(todo_clear(session.id()));
    for _ in 0..4 {
        let mut results = vec![make_result("read_file", "ok", "ok")];
        assert!(!tracker.maybe_inject_into_tool_results(
            Some(session.id()),
            &read_calls,
            &mut results
        ));
        assert!(extract_reminder(&results[0].output).is_none());
    }
}

#[test]
fn tracker_truncates_long_list_anchored_at_first_incomplete_item() {
    let session = IsolatedSession::new("truncate-anchor");
    let mut items = Vec::new();
    for i in 0..10 {
        items.push(make_todo(
            &format!("completed-item-{i:02} {}", "c".repeat(40)),
            TodoStatus::Completed,
        ));
    }
    items.push(make_todo(
        "ANCHOR_FIRST_INCOMPLETE important task",
        TodoStatus::InProgress,
    ));
    for i in 0..20 {
        items.push(make_todo(
            &format!("pending-item-{i:02} {}", "p".repeat(60)),
            TodoStatus::Pending,
        ));
    }
    write_todos(session.id(), items);

    let max_chars = 750;
    let mut tracker = TodoReminderTracker::new(Some(1), max_chars);
    let calls = vec![make_call("grep")];
    let mut results = vec![make_result("grep", "ok", r#"{"matches":[]}"#)];

    assert!(tracker.maybe_inject_into_tool_results(Some(session.id()), &calls, &mut results));
    let reminder = extract_reminder(&results[0].output)
        .expect("expected truncated reminder to be injected");

    assert!(reminder.starts_with("<system-reminder>"));
    assert!(reminder.ends_with("</system-reminder>"));
    assert!(
        reminder.contains("ANCHOR_FIRST_INCOMPLETE"),
        "truncated reminder must anchor on the first incomplete item, got: {reminder}"
    );
    assert!(
        reminder.contains("[todo items outside this excerpt omitted"),
        "truncated reminder must include omission marker, got: {reminder}"
    );
}

#[test]
fn render_todo_context_summary_handles_empty_and_pending_with_reconcile_hint() {
    assert_eq!(render_todo_context_summary(&[]), None);

    let todos = vec![
        make_todo("setup workspace", TodoStatus::Completed),
        make_todo("implement reminder", TodoStatus::InProgress),
        make_todo("write contract tests", TodoStatus::Pending),
        make_todo("run cargo test", TodoStatus::Pending),
    ];

    let summary = render_todo_context_summary(&todos)
        .expect("non-empty todo list must render a context summary");

    assert!(summary.contains("1/4 completed"));
    assert!(summary.contains("in_progress"));
    assert!(summary.contains("pending:"));
    assert!(summary.contains("write contract tests"));
    assert!(summary.contains("run cargo test"));
    assert!(summary.contains("TodoWrite"));
}
