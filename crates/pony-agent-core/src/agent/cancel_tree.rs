//! 结构化级联取消树（P0-2）。
//!
//! 解决父任务取消时子代理与后台工具进程成为孤儿继续消耗资源的问题：
//! - 支持父子多层级的 [`CancelToken`]，父节点取消先级联全部后代、再通知异步等待者、
//!   最后用 `catch_unwind` 隔离执行取消回调（杜绝父回调等待子退出导致的死锁与 panic 中断级联）；
//! - 子节点采用 `Weak` 引用并在派生时自动剪枝，消除长运行父会话的子节点内存泄漏；
//! - 异步等待通过 `tokio::pin! + enable()` 在检查标志位前完成注册，彻底消除 `Notify` 唤醒丢失。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::Notify;

type CancelCallback = Box<dyn FnOnce() + Send + 'static>;

struct CancelNode {
    session_id: Option<String>,
    cancelled: AtomicBool,
    notify: Notify,
    children: Mutex<Vec<Weak<CancelNode>>>,
    callbacks: Mutex<Vec<CancelCallback>>,
}

impl CancelNode {
    fn new_active(session_id: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            session_id,
            cancelled: AtomicBool::new(false),
            notify: Notify::new(),
            children: Mutex::new(Vec::new()),
            callbacks: Mutex::new(Vec::new()),
        })
    }

    fn new_cancelled(session_id: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            session_id,
            cancelled: AtomicBool::new(true),
            notify: Notify::new(),
            children: Mutex::new(Vec::new()),
            callbacks: Mutex::new(Vec::new()),
        })
    }

    /// 递归取消当前节点及所有活跃后代，返回本次新触发取消的 `(节点数, 关联 session_id 列表)`。
    ///
    /// 顺序不变量：
    /// 1. 原子置位 `cancelled = true`（幂等）；
    /// 2. 先 `std::mem::take` 并级联取消所有 `children`，确保父回调或父等待者醒来时子节点已处于取消态；
    /// 3. `notify_waiters()` 唤醒本节点异步等待者；
    /// 4. 用 `catch_unwind` 隔离执行本节点所有回调，单个回调 panic 绝不阻断其余回调或子树。
    fn cancel_recursive(self: &Arc<Self>, cancelled_sessions: &mut Vec<String>) -> usize {
        if self.cancelled.swap(true, Ordering::SeqCst) {
            return 0;
        }
        if let Some(sid) = self.session_id.as_ref() {
            cancelled_sessions.push(sid.clone());
        }

        // 先级联所有子节点，再唤醒/回调父节点，防止父回调 join 子任务时发生死锁。
        let children = {
            let mut guard = self
                .children
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        let mut count = 1;
        for weak_child in children {
            if let Some(child) = weak_child.upgrade() {
                count += child.cancel_recursive(cancelled_sessions);
            }
        }

        self.notify.notify_waiters();

        let callbacks = {
            let mut guard = self
                .callbacks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        for cb in callbacks {
            if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(cb)) {
                tracing::warn!(
                    target: "cancel_tree",
                    session_id = ?self.session_id,
                    panic = ?payload,
                    "[pony-agent] cancel callback panicked; isolated to preserve cascade"
                );
            }
        }
        count
    }
}

/// 可廉价克隆的取消令牌；父令牌取消时所有派生的子令牌立即级联取消。
#[derive(Clone)]
pub struct CancelToken {
    node: Arc<CancelNode>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelToken")
            .field("session_id", &self.node.session_id)
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        Self::for_session(None)
    }

    fn for_session(session_id: Option<String>) -> Self {
        Self {
            node: CancelNode::new_active(session_id),
        }
    }

    /// 当前令牌是否已取消。
    pub fn is_cancelled(&self) -> bool {
        self.node.cancelled.load(Ordering::SeqCst)
    }

    /// 触发取消并立即级联至所有后代令牌，返回本次新触发取消的节点数。
    pub fn cancel(&self) -> usize {
        let mut ignored = Vec::new();
        self.node.cancel_recursive(&mut ignored)
    }

    /// 触发取消并返回 `(本次新取消节点数, 本次新取消的关联 session_id 列表)`。
    pub fn cancel_collecting_sessions(&self) -> (usize, Vec<String>) {
        let mut sessions = Vec::new();
        let count = self.node.cancel_recursive(&mut sessions);
        (count, sessions)
    }

    /// 派生一个受当前令牌管辖的子令牌；若父令牌已取消，子令牌创建即处于已取消态。
    #[must_use]
    pub fn child(&self) -> Self {
        self.child_for_session(None)
    }

    fn child_for_session(&self, session_id: Option<String>) -> Self {
        let mut children = self
            .node
            .children
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // 顺带剪枝已 Drop 的历史弱引用，防止长运行父会话内存泄漏。
        children.retain(|weak| weak.strong_count() > 0);
        if self.is_cancelled() {
            return Self {
                node: CancelNode::new_cancelled(session_id),
            };
        }
        let child = CancelNode::new_active(session_id);
        children.push(Arc::downgrade(&child));
        Self { node: child }
    }

    /// 注册取消回调（例如中止 `JoinHandle` 或终止子进程组）。
    /// 若注册时令牌已经取消，回调将在当前调用内以 `catch_unwind` 隔离执行，杜绝竞态遗漏。
    pub fn on_cancel<F>(&self, callback: F)
    where
        F: FnOnce() + Send + 'static,
    {
        let mut callbacks = self
            .node
            .callbacks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.is_cancelled() {
            drop(callbacks);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback));
            return;
        }
        callbacks.push(Box::new(callback));
    }

    /// 异步等待直至本令牌（或任意祖先令牌）被取消。
    ///
    /// 先 `pin! + enable()` 将 waiter 注册到队列，再检查 `is_cancelled()`，
    /// 彻底杜绝 `Notify::notify_waiters()` 并发唤醒丢失。
    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        loop {
            let notified = self.node.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
            if self.is_cancelled() {
                return;
            }
        }
    }
}

/// 控制面持有的会话级联取消树（按 `HostControlPlane` 实例隔离，非全局单例）。
#[derive(Default, Debug)]
pub struct CancellationTree {
    sessions: Mutex<HashMap<String, CancelToken>>,
}

impl CancellationTree {
    pub fn new() -> Self {
        Self::default()
    }

    /// 为根会话创建或复用一个活跃取消令牌。
    pub fn ensure_session_token(&self, session_id: &str) -> CancelToken {
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = guard.get(session_id) {
            if !existing.is_cancelled() {
                return existing.clone();
            }
        }
        let token = CancelToken::for_session(Some(session_id.to_string()));
        guard.insert(session_id.to_string(), token.clone());
        token
    }

    /// 将子会话挂载到父会话令牌之下：父会话取消时，子会话（及其子孙）立即级联取消。
    ///
    /// - 若 `parent_session_id == child_session_id`，退化为 `ensure_session_token`（杜绝自环）；
    /// - 释放 `sessions` 锁后再派生子令牌，消除嵌套锁序；
    /// - 若目标 `child_session_id` 已有未取消旧令牌，先在锁外取消旧令牌避免孤儿子树脱管。
    pub fn attach_child_session(
        &self,
        parent_session_id: &str,
        child_session_id: &str,
    ) -> CancelToken {
        if parent_session_id == child_session_id {
            return self.ensure_session_token(parent_session_id);
        }
        let parent = {
            let mut guard = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .entry(parent_session_id.to_string())
                .or_insert_with(|| CancelToken::for_session(Some(parent_session_id.to_string())))
                .clone()
        };
        let child = parent.child_for_session(Some(child_session_id.to_string()));
        let replaced = {
            let mut guard = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.insert(child_session_id.to_string(), child.clone())
        };
        if let Some(old) = replaced {
            if !old.is_cancelled() {
                old.cancel();
            }
        }
        child
    }

    /// 取消指定会话及其全部后代会话，返回本次新触发取消的节点总数。
    pub fn cancel_session_tree(&self, session_id: &str) -> usize {
        self.cancel_session_tree_collecting(session_id).0
    }

    /// 取消指定会话及其全部后代会话，返回 `(新取消节点数, 全部被级联取消的 session_id 列表)`。
    pub fn cancel_session_tree_collecting(&self, session_id: &str) -> (usize, Vec<String>) {
        let token = {
            let guard = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.get(session_id).cloned()
        };
        token.map_or_else(|| (0, Vec::new()), |t| t.cancel_collecting_sessions())
    }

    /// 查询会话是否已被取消。
    pub fn is_session_cancelled(&self, session_id: &str) -> bool {
        let guard = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .get(session_id)
            .is_some_and(CancelToken::is_cancelled)
    }

    /// 判断 `token` 是否仍为该会话当前注册的取消令牌（用于区分已被新回合替换的滞后守卫）。
    pub fn is_current_session_token(&self, session_id: &str, token: &CancelToken) -> bool {
        let guard = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .get(session_id)
            .is_some_and(|existing| Arc::ptr_eq(&existing.node, &token.node))
    }

    /// 清理已完结会话的取消令牌（避免长生命周期控制面内存无限增长）。
    pub fn remove_session(&self, session_id: &str) {
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(session_id);
    }

    /// 仅当当前登记令牌仍与 `token` 相同才移除，避免滞后守卫误删新回合的令牌。
    pub fn remove_session_if_token(&self, session_id: &str, token: &CancelToken) {
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard
            .get(session_id)
            .is_some_and(|existing| Arc::ptr_eq(&existing.node, &token.node))
        {
            guard.remove(session_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn parent_cancel_cascades_children_before_parent_callbacks_and_isolates_panic() {
        let tree = CancellationTree::new();
        let root = tree.ensure_session_token("root-session");
        let child = tree.attach_child_session("root-session", "subagent-1");
        let grandchild = tree.attach_child_session("subagent-1", "subagent-1-1");

        let child_seen_cancelled_in_parent_cb = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&child_seen_cancelled_in_parent_cb);
        let child_clone = child.clone();
        root.on_cancel(move || {
            flag.store(child_clone.is_cancelled(), Ordering::SeqCst);
            panic!("simulated parent callback panic");
        });

        let fired = Arc::new(AtomicUsize::new(0));
        for tok in [&root, &child, &grandchild] {
            let counter = Arc::clone(&fired);
            tok.on_cancel(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            });
        }

        let (count, sessions) = tree.cancel_session_tree_collecting("root-session");
        assert_eq!(count, 3);
        assert_eq!(sessions.len(), 3);
        assert!(sessions.contains(&"root-session".to_string()));
        assert!(sessions.contains(&"subagent-1".to_string()));
        assert!(sessions.contains(&"subagent-1-1".to_string()));
        assert!(child_seen_cancelled_in_parent_cb.load(Ordering::SeqCst));
        assert_eq!(fired.load(Ordering::SeqCst), 3);

        // 幂等重复取消返回 0
        assert_eq!(tree.cancel_session_tree("root-session"), 0);
    }

    #[test]
    fn dropped_children_are_pruned_without_leaking_strong_refs() {
        let parent = CancelToken::new();
        {
            let _ephemeral = parent.child();
        }
        // 派生新子节点触发弱引用剪枝
        let _active = parent.child();
        let len = parent
            .node
            .children
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        assert_eq!(len, 1);
    }

    #[test]
    fn async_waiter_never_loses_wakeup_under_concurrent_cancel() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async {
            for _ in 0..64 {
                let tree = Arc::new(CancellationTree::new());
                let _root = tree.ensure_session_token("parent");
                let child = tree.attach_child_session("parent", "child");
                let tree_cancel = Arc::clone(&tree);

                let waiter = tokio::spawn(async move {
                    child.cancelled().await;
                });
                let canceller = tokio::spawn(async move {
                    tree_cancel.cancel_session_tree("parent");
                });

                tokio::time::timeout(std::time::Duration::from_millis(500), waiter)
                    .await
                    .expect("waiter must never hang on lost wakeup")
                    .expect("waiter join ok");
                canceller.await.expect("canceller join ok");
            }
        });
    }
}
