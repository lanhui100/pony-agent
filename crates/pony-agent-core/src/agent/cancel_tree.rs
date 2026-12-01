//! 结构化级联取消树（P0-2）。
//!
//! 解决父任务取消时子代理与后台工具进程成为孤儿继续消耗资源的问题：
//! - 支持父子多层级的 [`CancelToken`]，父节点取消立即原子级联至所有后代；
//! - 支持同步轮询（`is_cancelled`）、异步等待（`cancelled().await`）与取消回调钩子（`on_cancel`）；
//! - 零新增外部依赖，基于 `std::sync` + `tokio::sync::Notify` 实现。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

type CancelCallback = Box<dyn FnOnce() + Send + 'static>;

struct CancelNode {
    cancelled: AtomicBool,
    notify: Notify,
    children: Mutex<Vec<Arc<CancelNode>>>,
    callbacks: Mutex<Vec<CancelCallback>>,
}

impl CancelNode {
    fn new(cancelled: bool) -> Arc<Self> {
        Arc::new(Self {
            cancelled: AtomicBool::new(cancelled),
            notify: Notify::new(),
            children: Mutex::new(Vec::new()),
            callbacks: Mutex::new(Vec::new()),
        })
    }

    fn cancel_recursive(self: &Arc<Self>) -> usize {
        if self.cancelled.swap(true, Ordering::SeqCst) {
            return 0;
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
            cb();
        }

        let children = {
            let guard = self
                .children
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.clone()
        };
        let mut count = 1;
        for child in children {
            count += child.cancel_recursive();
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
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        Self {
            node: CancelNode::new(false),
        }
    }

    /// 当前令牌是否已取消。
    pub fn is_cancelled(&self) -> bool {
        self.node.cancelled.load(Ordering::SeqCst)
    }

    /// 触发取消并立即级联至所有后代令牌，返回本次新触发取消的节点数。
    pub fn cancel(&self) -> usize {
        self.node.cancel_recursive()
    }

    /// 派生一个受当前令牌管辖的子令牌；若父令牌已取消，子令牌创建即处于已取消态。
    pub fn child(&self) -> Self {
        let mut children = self
            .node
            .children
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.is_cancelled() {
            return Self {
                node: CancelNode::new(true),
            };
        }
        let child = CancelNode::new(false);
        children.push(Arc::clone(&child));
        Self { node: child }
    }

    /// 注册取消回调（例如中止 `JoinHandle` 或终止子进程组）。
    /// 若注册时令牌已经取消，回调将在当前调用内立即执行，杜绝竞态遗漏。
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
            callback();
            return;
        }
        callbacks.push(Box::new(callback));
    }

    /// 异步等待直至本令牌（或任意祖先令牌）被取消。
    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        loop {
            let notified = self.node.notify.notified();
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

    /// 为根会话创建或刷新一个活跃取消令牌。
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
        let token = CancelToken::new();
        guard.insert(session_id.to_string(), token.clone());
        token
    }

    /// 将子会话挂载到父会话令牌之下：父会话取消时，子会话（及其子孙）立即级联取消。
    pub fn attach_child_session(&self, parent_session_id: &str, child_session_id: &str) -> CancelToken {
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let parent = guard
            .entry(parent_session_id.to_string())
            .or_insert_with(CancelToken::new)
            .clone();
        let child = parent.child();
        guard.insert(child_session_id.to_string(), child.clone());
        child
    }

    /// 取消指定会话及其全部后代会话，返回本次新触发取消的节点总数。
    pub fn cancel_session_tree(&self, session_id: &str) -> usize {
        let token = {
            let guard = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.get(session_id).cloned()
        };
        token.map(|t| t.cancel()).unwrap_or(0)
    }

    /// 查询会话是否已被取消。
    pub fn is_session_cancelled(&self, session_id: &str) -> bool {
        let guard = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .get(session_id)
            .map(CancelToken::is_cancelled)
            .unwrap_or(false)
    }

    /// 清理已完结会话的取消令牌（避免长生命周期控制面内存无限增长）。
    pub fn remove_session(&self, session_id: &str) {
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn parent_cancel_cascades_to_children_and_grandchildren_with_callbacks() {
        let tree = CancellationTree::new();
        let root = tree.ensure_session_token("root-session");
        let child = tree.attach_child_session("root-session", "subagent-1");
        let grandchild = tree.attach_child_session("subagent-1", "subagent-1-1");

        let fired = Arc::new(AtomicUsize::new(0));
        for tok in [&root, &child, &grandchild] {
            let counter = Arc::clone(&fired);
            tok.on_cancel(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            });
        }

        assert_eq!(tree.cancel_session_tree("root-session"), 3);
        assert!(tree.is_session_cancelled("root-session"));
        assert!(tree.is_session_cancelled("subagent-1"));
        assert!(tree.is_session_cancelled("subagent-1-1"));
        assert_eq!(fired.load(Ordering::SeqCst), 3);

        // Late callback registration after cancel fires immediately without race.
        let late_fired = Arc::new(AtomicBool::new(false));
        let late_flag = Arc::clone(&late_fired);
        child.on_cancel(move || late_flag.store(true, Ordering::SeqCst));
        assert!(late_fired.load(Ordering::SeqCst));
    }

    #[test]
    fn async_waiter_wakes_immediately_on_parent_cancel() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async {
            let tree = Arc::new(CancellationTree::new());
            let _root = tree.ensure_session_token("parent");
            let child = tree.attach_child_session("parent", "child");

            let waiter = tokio::spawn(async move {
                child.cancelled().await;
                true
            });

            tokio::task::yield_now().await;
            assert_eq!(tree.cancel_session_tree("parent"), 2);
            let done = tokio::time::timeout(std::time::Duration::from_millis(200), waiter)
                .await
                .expect("child waiter must wake well within 200ms")
                .expect("waiter join ok");
            assert!(done);
        });
    }
}
