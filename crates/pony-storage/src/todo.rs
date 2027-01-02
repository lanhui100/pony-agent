//! Todo 的**进程内存储与读写实现**（B1795831358054 子批 1）。
//!
//! 归属理由：`pony-protocol` 是 L0 纯契约层，不该持有进程级可变状态；todo 表是
//! 「进程内、按 session 分槽」的运行时状态，与 `pony-storage` 其余会话状态同层。
//! 契约类型仍由 [`pony_protocol::todo`] 定义并在此重导出——**类型的家不变，状态的家下移**。
//!
//! 语义保持不变（逐条对齐迁移前实现）：
//! - session 缺省槽位为 `"default"`；
//! - 内容为空 ⇒ 返回 `Err`（不写入、不半更新）；
//! - `todo_write` 为整表替换（不是增量合并）。

pub use pony_protocol::todo::{
    TodoItem, TodoListArgs, TodoListResult, TodoStatus, TodoWriteArgs, TodoWriteResult,
};

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Todo 状态变更事件（供 Tauri 宿主与测试观察）。
#[derive(Debug, Clone)]
pub enum TodoEvent {
    Changed {
        session_id: String,
        todos: Vec<TodoItem>,
    },
}

/// Todo 事件观察者回调类型。
pub type TodoEventObserver = dyn Fn(&TodoEvent) + Send + Sync;

/// 按 session 分槽的待办表。`None` = 从未写入过（读取侧退化为空列表）。
static TODO_STORE: Mutex<Option<HashMap<String, Vec<TodoItem>>>> = Mutex::new(None);

/// 多观察者注册表（使用 `Vec` 而非 `OnceLock`，确保多个测试与宿主均可接收事件）。
static TODO_EVENT_OBSERVERS: Mutex<Vec<Arc<TodoEventObserver>>> = Mutex::new(Vec::new());

/// 每次写/清操作分配的单调序号（防释放锁后乱序派发旧快照覆盖新状态）。
static TODO_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
static TODO_LAST_EMITTED_SEQ: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

/// 锁中毒策略单点：待办表是进程内缓存，恢复比 panic 安全。
fn store() -> MutexGuard<'static, Option<HashMap<String, Vec<TodoItem>>>> {
    TODO_STORE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 注册 Todo 事件观察者。
pub fn install_todo_event_observer(observer: Arc<TodoEventObserver>) {
    TODO_EVENT_OBSERVERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(observer);
}

/// 在不持有 `TODO_STORE` 锁的前提下向已注册观察者快照广播事件（按单调序号丢弃乱序旧快照，防止覆盖新状态与回调死锁）。
fn emit_todo_event(session_id: String, todos: Vec<TodoItem>, seq: u64) {
    {
        let mut emitted = TODO_LAST_EMITTED_SEQ
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let map = emitted.get_or_insert_with(HashMap::new);
        if let Some(&prev) = map.get(&session_id) {
            if seq < prev {
                return;
            }
        }
        map.insert(session_id.clone(), seq);
    }
    let observers: Vec<Arc<TodoEventObserver>> = TODO_EVENT_OBSERVERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if observers.is_empty() {
        return;
    }
    let event = TodoEvent::Changed { session_id, todos };
    for observer in observers {
        observer(&event);
    }
}

/// 写入（整表替换）某 session 的待办列表。
pub fn todo_write(args: TodoWriteArgs) -> Result<TodoWriteResult, String> {
    let session = args.session_id.unwrap_or_else(|| "default".to_string());
    let mut pending = 0;
    let mut in_progress = 0;
    let mut completed = 0;
    for item in &args.todos {
        if item.content.trim().is_empty() {
            return Err("Todo item content cannot be empty".to_string());
        }
        match item.status {
            TodoStatus::Pending => pending += 1,
            TodoStatus::InProgress => in_progress += 1,
            TodoStatus::Completed => completed += 1,
        }
    }

    let count = args.todos.len();
    let snapshot = args.todos.clone();
    let seq = {
        let mut lock = store();
        if lock.is_none() {
            *lock = Some(HashMap::new());
        }
        let map = lock.as_mut().ok_or("todo store unavailable")?;
        map.insert(session.clone(), args.todos);
        TODO_WRITE_SEQ.fetch_add(1, Ordering::AcqRel) + 1
    };
    emit_todo_event(session, snapshot, seq);

    Ok(TodoWriteResult {
        success: true,
        count,
        pending_count: pending,
        in_progress_count: in_progress,
        completed_count: completed,
    })
}

/// 清空某 session 的待办列表；若原槽位存在且非空则移除、释放锁后发射空列表事件并返回 `true`。
pub fn todo_clear(session_id: &str) -> bool {
    let removed_seq = {
        let mut lock = store();
        if let Some(ref mut map) = *lock {
            if map
                .remove(session_id)
                .is_some_and(|existing| !existing.is_empty())
            {
                Some(TODO_WRITE_SEQ.fetch_add(1, Ordering::AcqRel) + 1)
            } else {
                None
            }
        } else {
            None
        }
    };
    if let Some(seq) = removed_seq {
        emit_todo_event(session_id.to_string(), Vec::new(), seq);
        true
    } else {
        false
    }
}

/// 读取某 session 的待办列表；未写入过 ⇒ 空列表（不报错）。
pub fn todo_list(args: TodoListArgs) -> Result<TodoListResult, String> {
    let session = args.session_id.unwrap_or_else(|| "default".to_string());
    let lock = store();
    let todos = if let Some(ref map) = *lock {
        map.get(&session).cloned().unwrap_or_default()
    } else {
        Vec::new()
    };
    Ok(TodoListResult { todos })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 缺省 session ⇒ 写入与读取命中同一槽位（迁移前语义）。
    #[test]
    fn default_session_round_trip() {
        let write = todo_write(TodoWriteArgs {
            todos: vec![TodoItem::new("a", TodoStatus::InProgress)],
            session_id: None,
        })
        .expect("write should succeed");
        assert_eq!(write.count, 1);
        assert_eq!(write.in_progress_count, 1);
        assert_eq!(write.completed_count, 0);

        let list = todo_list(TodoListArgs { session_id: None }).expect("list should succeed");
        assert_eq!(list.todos.len(), 1);
        assert_eq!(list.todos[0].content, "a");
    }

    /// 空内容一律拒绝，且不写入任何槽位（避免半更新）。
    #[test]
    fn empty_content_is_rejected() {
        let err = todo_write(TodoWriteArgs {
            todos: vec![TodoItem::new("   ", TodoStatus::Pending)],
            session_id: Some("empty-content".to_string()),
        });
        assert!(err.is_err(), "empty content must fail");
    }

    /// 写入是**整表替换**，不是增量合并。
    #[test]
    fn write_replaces_whole_list() {
        let session = Some("replace".to_string());
        todo_write(TodoWriteArgs {
            todos: vec![
                TodoItem::new("a", TodoStatus::Pending),
                TodoItem::new("b", TodoStatus::Pending),
            ],
            session_id: session.clone(),
        })
        .expect("first write");
        todo_write(TodoWriteArgs {
            todos: vec![TodoItem::new("c", TodoStatus::Completed)],
            session_id: session.clone(),
        })
        .expect("second write");

        let list = todo_list(TodoListArgs { session_id: session }).expect("list");
        assert_eq!(list.todos.len(), 1);
        assert_eq!(list.todos[0].content, "c");
    }
}
