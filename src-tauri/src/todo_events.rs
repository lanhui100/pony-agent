//! todo 领域事件 → Tauri 宿主事件的唯一映射层（参考 `goal_events.rs`）。
//!
//! 领域事实由 `pony_agent_core::agent::todo` 在每次写盘/写槽成功后广播（`TodoEvent`），
//! 本文件只负责把事实映射成线缆载荷；core 不依赖 Tauri。

use pony_agent_core::agent::todo::{install_todo_event_observer, TodoEvent, TodoItem};
use serde::Serialize;
use std::sync::Arc;
use tauri::{AppHandle, Emitter};

/// 冻结字面量：前端 `TODO_CHANGED_EVENT` 与本常量必须同源。
pub(crate) const TODO_CHANGED_EVENT: &str = "todo://changed";

/// `todo://changed` 载荷（camelCase）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TodoChangedPayload {
    pub session_id: String,
    pub todos: Vec<TodoItem>,
}

/// 安装进程级观察者（`setup_desktop_app` 内调用一次）。
pub(crate) fn install(app: AppHandle) {
    install_todo_event_observer(Arc::new(move |event: &TodoEvent| match event {
        TodoEvent::Changed { session_id, todos } => {
            emit(
                &app,
                TODO_CHANGED_EVENT,
                TodoChangedPayload {
                    session_id: session_id.clone(),
                    todos: todos.clone(),
                },
            );
        }
    }));
}

/// 发射失败只记结构化诊断，绝不回滚已写入的待办状态。
fn emit<T: Serialize + Clone>(app: &AppHandle, name: &str, payload: T) {
    if let Err(error) = app.emit(name, payload) {
        pony_agent_core::agent::otel::log::log_json_with_fields(
            "warn",
            "todo_event_emit_failed",
            None,
            &[
                ("event", serde_json::json!(name)),
                ("error", serde_json::json!(error.to_string())),
            ],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pony_agent_core::agent::todo::TodoStatus;
    use serde_json::Value;

    /// 事件名是前端 `safeListen` 的唯一锚点：改名 = 前端静默收不到刷新。
    #[test]
    fn todo_event_name_matches_frontend_contract() {
        assert_eq!(TODO_CHANGED_EVENT, "todo://changed");
        assert!(TODO_CHANGED_EVENT.starts_with("todo://"));
    }

    /// 载荷形状锁定：camelCase 键（`sessionId`、`todos`）。
    #[test]
    fn changed_payload_serializes_to_camel_case_shape() {
        let payload = TodoChangedPayload {
            session_id: "session-1".to_string(),
            todos: vec![TodoItem::new("完成事件桥接", TodoStatus::InProgress)],
        };
        let wire = serde_json::to_value(payload).expect("payload must serialize");
        let object = wire.as_object().expect("payload must be a JSON object");
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["sessionId", "todos"]);
        assert_eq!(object["sessionId"], Value::String("session-1".to_string()));
        assert_eq!(object["todos"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            object["todos"][0]["status"],
            Value::String("in_progress".to_string())
        );
    }
}
