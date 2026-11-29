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
use std::sync::{Mutex, MutexGuard, PoisonError};

/// 按 session 分槽的待办表。`None` = 从未写入过（读取侧退化为空列表）。
static TODO_STORE: Mutex<Option<HashMap<String, Vec<TodoItem>>>> = Mutex::new(None);

/// 锁中毒策略单点：待办表是进程内缓存，恢复比 panic 安全。
fn store() -> MutexGuard<'static, Option<HashMap<String, Vec<TodoItem>>>> {
    TODO_STORE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 写入（整表替换）某 session 的待办列表。
pub fn todo_write(args: TodoWriteArgs) -> Result<TodoWriteResult, String> {
    let session = args.session_id.unwrap_or_else(|| "default".to_string());
    let mut lock = store();
    if lock.is_none() {
        *lock = Some(HashMap::new());
    }
    let map = lock.as_mut().ok_or("todo store unavailable")?;

    let mut in_progress = 0;
    let mut completed = 0;
    for item in &args.todos {
        if item.content.trim().is_empty() {
            return Err("Todo item content cannot be empty".to_string());
        }
        match item.status {
            TodoStatus::InProgress => in_progress += 1,
            TodoStatus::Completed => completed += 1,
            TodoStatus::Pending => {}
        }
    }

    let count = args.todos.len();
    map.insert(session, args.todos);

    Ok(TodoWriteResult {
        success: true,
        count,
        in_progress_count: in_progress,
        completed_count: completed,
    })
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
