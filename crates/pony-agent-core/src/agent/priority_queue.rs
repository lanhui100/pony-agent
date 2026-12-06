//! P1-A：有界优先级子代理并发许可队列（替代超限直接 `subagent_busy` 拒单）。
//!
//! 核心不变量：
//! - 并发上限恒受 `1..=SUBAGENT_MAX_CONCURRENT_CEILING` 约束；
//! - 队列深度有硬上限（`max_queue_depth`），满载立即背压返回 `QueueFull`；
//! - 严格按 `(priority DESC, seq ASC)` 出队，高优先级插队、同优先级 FIFO 防饥饿；
//! - 支持 `CancelToken` 即刻唤醒退出排队（无轮询延迟）；
//! - 任何提前退出或 panic 展开路径均通过 RAII 守卫清理 waiter 并唤醒后继，绝不死锁。

use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::agent::cancel_tree::CancelToken;
use crate::agent::subagent_runtime::{
    normalize_subagent_max_concurrent, DEFAULT_SUBAGENT_MAX_CONCURRENT,
    SUBAGENT_MAX_CONCURRENT_CEILING, SUBAGENT_MAX_PROMPT_BYTES,
};

/// 默认有界等待队列深度。
pub const DEFAULT_SUBAGENT_MAX_QUEUE_DEPTH: usize = 32;

/// 生产控制面默认排队等待上限（30s）：并发满载时先排队等待而非立即 `subagent_busy` 拒单。
pub const DEFAULT_PRODUCTION_QUEUE_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// P1-1：有界优先级队列背压指标快照（供控制面观测与告警）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentQueueMetrics {
    pub inflight: usize,
    pub max_concurrent: usize,
    pub queue_depth: usize,
    pub max_queue_depth: usize,
    pub total_admitted: u64,
    pub total_enqueued: u64,
    pub total_rejected_full: u64,
    pub total_timed_out: u64,
    pub total_cancelled: u64,
}

/// 子代理调度优先级（数值越大越先出队）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum SubagentPriority {
    Background = 0,
    #[default]
    Normal = 1,
    High = 2,
    Critical = 3,
}

/// 队列配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubagentQueueConfig {
    pub max_queue_depth: usize,
    pub default_wait_timeout: Duration,
}

impl SubagentQueueConfig {
    /// 生产默认配置：有界深度 32 + 30s 排队等待，取代并发超限时直接 `subagent_busy` 拒单。
    pub fn production_default() -> Self {
        Self {
            max_queue_depth: DEFAULT_SUBAGENT_MAX_QUEUE_DEPTH,
            default_wait_timeout: DEFAULT_PRODUCTION_QUEUE_WAIT_TIMEOUT,
        }
    }
}

impl Default for SubagentQueueConfig {
    fn default() -> Self {
        Self {
            max_queue_depth: DEFAULT_SUBAGENT_MAX_QUEUE_DEPTH,
            // 默认 0ms 保持既有 `subagent_busy` 瞬时契约；生产控制面或调用方可显式开启排队等待。
            default_wait_timeout: Duration::ZERO,
        }
    }
}

/// 准入失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentQueueError {
    PromptTooLarge,
    QueueFull,
    WaitTimeout,
    Cancelled,
}

impl SubagentQueueError {
    pub fn as_contract_str(self) -> &'static str {
        match self {
            Self::PromptTooLarge => "prompt_too_large",
            Self::QueueFull => "subagent_queue_full",
            Self::WaitTimeout => "subagent_busy",
            Self::Cancelled => "subagent_cancelled",
        }
    }
}

impl std::fmt::Display for SubagentQueueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_contract_str())
    }
}

struct WaiterEntry {
    id: u64,
    priority: SubagentPriority,
    seq: u64,
    cancelled: bool,
}

struct QueueInner {
    inflight: usize,
    max_concurrent: usize,
    max_queue_depth: usize,
    default_wait_timeout: Duration,
    next_seq: u64,
    waiters: Vec<WaiterEntry>,
    total_admitted: u64,
    total_enqueued: u64,
    total_rejected_full: u64,
    total_timed_out: u64,
    total_cancelled: u64,
}

impl QueueInner {
    fn head_active_waiter_id(&self) -> Option<u64> {
        self.waiters
            .iter()
            .filter(|w| !w.cancelled)
            .max_by(|a, b| a.priority.cmp(&b.priority).then_with(|| b.seq.cmp(&a.seq)))
            .map(|w| w.id)
    }

    fn active_waiter_count(&self) -> usize {
        self.waiters.iter().filter(|w| !w.cancelled).count()
    }

    fn remove_waiter(&mut self, waiter_id: u64) -> bool {
        let before = self.waiters.len();
        self.waiters.retain(|w| w.id != waiter_id);
        self.waiters.len() < before
    }
}

/// 归属于 [`SubagentPermitQueue`] 的并发许可守卫；Drop 时归还许可并唤醒队首等待者。
pub struct QueuedSubagentPermit {
    shared: Arc<(Mutex<QueueInner>, Condvar)>,
}

impl std::fmt::Debug for QueuedSubagentPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueuedSubagentPermit").finish()
    }
}

impl Drop for QueuedSubagentPermit {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        let mut inner = lock.lock().unwrap_or_else(PoisonError::into_inner);
        inner.inflight = inner.inflight.saturating_sub(1);
        cvar.notify_all();
    }
}

/// 防止等待线程因超时、取消或 panic 退出时残留僵尸 waiter 的 RAII 守卫。
struct WaiterCleanupGuard<'a> {
    shared: &'a Arc<(Mutex<QueueInner>, Condvar)>,
    waiter_id: u64,
    armed: bool,
}

impl Drop for WaiterCleanupGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let (lock, cvar) = &**self.shared;
        let mut inner = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if inner.remove_waiter(self.waiter_id) {
            cvar.notify_all();
        }
    }
}

/// 按实例隔离的有界优先级并发许可队列。
pub struct SubagentPermitQueue {
    shared: Arc<(Mutex<QueueInner>, Condvar)>,
}

impl std::fmt::Debug for SubagentPermitQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubagentPermitQueue")
            .field("max_concurrent", &self.max_concurrent())
            .field("inflight", &self.inflight())
            .field("queued", &self.queue_len())
            .finish()
    }
}

impl SubagentPermitQueue {
    pub fn new(configured_max: Option<usize>, config: SubagentQueueConfig) -> Self {
        let effective = normalize_subagent_max_concurrent(configured_max)
            .unwrap_or(DEFAULT_SUBAGENT_MAX_CONCURRENT);
        Self {
            shared: Arc::new((
                Mutex::new(QueueInner {
                    inflight: 0,
                    max_concurrent: effective,
                    max_queue_depth: config.max_queue_depth,
                    default_wait_timeout: config.default_wait_timeout,
                    next_seq: 1,
                    waiters: Vec::new(),
                    total_admitted: 0,
                    total_enqueued: 0,
                    total_rejected_full: 0,
                    total_timed_out: 0,
                    total_cancelled: 0,
                }),
                Condvar::new(),
            )),
        }
    }

    pub fn max_concurrent(&self) -> usize {
        let (lock, _) = &*self.shared;
        lock.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .max_concurrent
            .clamp(1, SUBAGENT_MAX_CONCURRENT_CEILING)
    }

    pub fn set_max_concurrent(&self, configured: Option<usize>) -> usize {
        let effective = normalize_subagent_max_concurrent(configured)
            .unwrap_or(DEFAULT_SUBAGENT_MAX_CONCURRENT);
        let (lock, cvar) = &*self.shared;
        let mut inner = lock.lock().unwrap_or_else(PoisonError::into_inner);
        inner.max_concurrent = effective;
        cvar.notify_all();
        effective
    }

    pub fn set_queue_config(&self, config: SubagentQueueConfig) {
        let (lock, cvar) = &*self.shared;
        let mut inner = lock.lock().unwrap_or_else(PoisonError::into_inner);
        inner.max_queue_depth = config.max_queue_depth;
        inner.default_wait_timeout = config.default_wait_timeout;
        cvar.notify_all();
    }

    pub fn default_wait_timeout(&self) -> Duration {
        let (lock, _) = &*self.shared;
        lock.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .default_wait_timeout
    }

    pub fn inflight(&self) -> usize {
        let (lock, _) = &*self.shared;
        lock.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .inflight
    }

    pub fn queue_len(&self) -> usize {
        let (lock, _) = &*self.shared;
        lock.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active_waiter_count()
    }

    /// P1-1：返回当前有界优先级队列的实时背压指标快照。
    pub fn metrics(&self) -> SubagentQueueMetrics {
        let (lock, _) = &*self.shared;
        let inner = lock.lock().unwrap_or_else(PoisonError::into_inner);
        SubagentQueueMetrics {
            inflight: inner.inflight,
            max_concurrent: inner.max_concurrent,
            queue_depth: inner.active_waiter_count(),
            max_queue_depth: inner.max_queue_depth,
            total_admitted: inner.total_admitted,
            total_enqueued: inner.total_enqueued,
            total_rejected_full: inner.total_rejected_full,
            total_timed_out: inner.total_timed_out,
            total_cancelled: inner.total_cancelled,
        }
    }

    /// 申请并发许可：有余量且无更高优先级排队者时立即放行；否则进入有界优先级队列等待，
    /// 支持取消令牌即刻唤醒退出。
    pub fn acquire(
        &self,
        prompt: &str,
        priority: SubagentPriority,
        wait_timeout: Option<Duration>,
        cancel_token: Option<&CancelToken>,
    ) -> Result<QueuedSubagentPermit, SubagentQueueError> {
        if prompt.len() > SUBAGENT_MAX_PROMPT_BYTES {
            return Err(SubagentQueueError::PromptTooLarge);
        }
        if cancel_token.is_some_and(CancelToken::is_cancelled) {
            let (lock, _) = &*self.shared;
            let mut inner = lock.lock().unwrap_or_else(PoisonError::into_inner);
            inner.total_cancelled += 1;
            return Err(SubagentQueueError::Cancelled);
        }

        let (lock, cvar) = &*self.shared;
        let mut inner = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let effective_timeout = wait_timeout.unwrap_or(inner.default_wait_timeout);

        // 快路径：有余量且无人排队，直接放行。
        if inner.inflight < inner.max_concurrent && inner.active_waiter_count() == 0 {
            inner.inflight += 1;
            inner.total_admitted += 1;
            return Ok(QueuedSubagentPermit {
                shared: Arc::clone(&self.shared),
            });
        }

        // 不等待模式直接返回 WaitTimeout（映射为既有 `subagent_busy`）。
        if effective_timeout.is_zero() {
            inner.total_timed_out += 1;
            return Err(SubagentQueueError::WaitTimeout);
        }

        // 队列满载：立即背压拒单。
        if inner.active_waiter_count() >= inner.max_queue_depth {
            inner.total_rejected_full += 1;
            return Err(SubagentQueueError::QueueFull);
        }

        let waiter_id = inner.next_seq;
        inner.next_seq = inner.next_seq.wrapping_add(1).max(1);
        inner.total_enqueued += 1;
        inner.waiters.push(WaiterEntry {
            id: waiter_id,
            priority,
            seq: waiter_id,
            cancelled: false,
        });
        drop(inner);

        let mut cleanup = WaiterCleanupGuard {
            shared: &self.shared,
            waiter_id,
            armed: true,
        };

        // 在释放锁后基于短生命周期子令牌注册取消回调：
        // 1) 防止与 CancelToken 内部锁形成嵌套锁序；
        // 2) acquire 返回时 wait_token 立即 Drop，回调闭包随之释放，绝不在长生命周期父令牌上累积泄漏。
        let wait_token = cancel_token.map(CancelToken::child);
        if let Some(token) = wait_token.as_ref() {
            let shared_for_cancel = Arc::clone(&self.shared);
            token.on_cancel(move || {
                let (l, cv) = &*shared_for_cancel;
                let mut guard = l.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(entry) = guard.waiters.iter_mut().find(|w| w.id == waiter_id) {
                    entry.cancelled = true;
                }
                cv.notify_all();
            });
        }
        let deadline = Instant::now().checked_add(effective_timeout);

        let mut inner = lock.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            let is_cancelled = wait_token.as_ref().is_some_and(CancelToken::is_cancelled)
                || inner
                    .waiters
                    .iter()
                    .find(|w| w.id == waiter_id)
                    .is_none_or(|w| w.cancelled);
            if is_cancelled {
                inner.remove_waiter(waiter_id);
                inner.total_cancelled += 1;
                cleanup.armed = false;
                cvar.notify_all();
                return Err(SubagentQueueError::Cancelled);
            }

            if inner.inflight < inner.max_concurrent
                && inner.head_active_waiter_id() == Some(waiter_id)
            {
                inner.remove_waiter(waiter_id);
                inner.inflight += 1;
                inner.total_admitted += 1;
                cleanup.armed = false;
                cvar.notify_all();
                return Ok(QueuedSubagentPermit {
                    shared: Arc::clone(&self.shared),
                });
            }

            if let Some(dl) = deadline {
                let Some(remaining) = dl.checked_duration_since(Instant::now()) else {
                    inner.remove_waiter(waiter_id);
                    inner.total_timed_out += 1;
                    cleanup.armed = false;
                    cvar.notify_all();
                    return Err(SubagentQueueError::WaitTimeout);
                };
                if remaining.is_zero() {
                    inner.remove_waiter(waiter_id);
                    inner.total_timed_out += 1;
                    cleanup.armed = false;
                    cvar.notify_all();
                    return Err(SubagentQueueError::WaitTimeout);
                }
                let (next_inner, _) = cvar
                    .wait_timeout(inner, remaining)
                    .unwrap_or_else(PoisonError::into_inner);
                inner = next_inner;
            } else {
                inner = cvar.wait(inner).unwrap_or_else(PoisonError::into_inner);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn high_priority_waiter_preempts_normal_and_background_waiters() {
        let queue = Arc::new(SubagentPermitQueue::new(
            Some(1),
            SubagentQueueConfig {
                max_queue_depth: 8,
                default_wait_timeout: Duration::from_secs(5),
            },
        ));
        let initial = queue
            .acquire("init", SubagentPriority::Normal, None, None)
            .expect("initial permit");

        let (order_tx, order_rx) = mpsc::channel::<&'static str>();
        let q_bg = Arc::clone(&queue);
        let tx_bg = order_tx.clone();
        let t_bg = std::thread::spawn(move || {
            let _p = q_bg
                .acquire("bg", SubagentPriority::Background, None, None)
                .expect("bg acquires");
            let _ = tx_bg.send("background");
        });

        // 等待 bg 进入队列
        while queue.queue_len() < 1 {
            std::thread::sleep(Duration::from_millis(5));
        }

        let q_hi = Arc::clone(&queue);
        let tx_hi = order_tx.clone();
        let t_hi = std::thread::spawn(move || {
            let _p = q_hi
                .acquire("hi", SubagentPriority::High, None, None)
                .expect("hi acquires");
            let _ = tx_hi.send("high");
        });

        while queue.queue_len() < 2 {
            std::thread::sleep(Duration::from_millis(5));
        }

        let q_crit = Arc::clone(&queue);
        let tx_crit = order_tx;
        let t_crit = std::thread::spawn(move || {
            let _p = q_crit
                .acquire("crit", SubagentPriority::Critical, None, None)
                .expect("crit acquires");
            let _ = tx_crit.send("critical");
        });

        while queue.queue_len() < 3 {
            std::thread::sleep(Duration::from_millis(5));
        }

        // 释放初始许可，队列按 Critical -> High -> Background 依次出队
        drop(initial);
        t_crit.join().expect("crit join");
        t_hi.join().expect("hi join");
        t_bg.join().expect("bg join");

        let first = order_rx.recv().expect("first");
        let second = order_rx.recv().expect("second");
        let third = order_rx.recv().expect("third");
        assert_eq!((first, second, third), ("critical", "high", "background"));
        assert_eq!(queue.inflight(), 0);
        assert_eq!(queue.queue_len(), 0);
    }

    #[test]
    fn bounded_queue_rejects_with_queue_full_and_cancel_wakes_immediately() {
        let queue = Arc::new(SubagentPermitQueue::new(
            Some(1),
            SubagentQueueConfig {
                max_queue_depth: 1,
                default_wait_timeout: Duration::from_secs(5),
            },
        ));
        let _initial = queue
            .acquire("init", SubagentPriority::Normal, None, None)
            .expect("initial");

        let tok = CancelToken::new();
        let tok_wait = tok.clone();
        let q_wait = Arc::clone(&queue);
        let t_wait = std::thread::spawn(move || {
            q_wait.acquire(
                "queued",
                SubagentPriority::Normal,
                Some(Duration::from_secs(5)),
                Some(&tok_wait),
            )
        });

        while queue.queue_len() < 1 {
            std::thread::sleep(Duration::from_millis(5));
        }

        // 队列容量=1 已满，第 2 个排队者立即得到 QueueFull 背压
        let overflow = queue.acquire(
            "overflow",
            SubagentPriority::Critical,
            Some(Duration::from_secs(1)),
            None,
        );
        assert_eq!(overflow.err(), Some(SubagentQueueError::QueueFull));

        // 取消令牌立即唤醒排队者，无需等 5s 超时
        let started = Instant::now();
        tok.cancel();
        let wait_res = t_wait.join().expect("waiter join");
        assert_eq!(wait_res.err(), Some(SubagentQueueError::Cancelled));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(queue.queue_len(), 0);
    }

    #[test]
    fn same_priority_is_fifo_wait_timeout_returns_busy_and_scale_up_wakes_waiter() {
        let queue = Arc::new(SubagentPermitQueue::new(
            Some(1),
            SubagentQueueConfig {
                max_queue_depth: 8,
                default_wait_timeout: Duration::from_secs(5),
            },
        ));
        let hold = queue
            .acquire("init", SubagentPriority::Normal, None, None)
            .expect("init");

        // 1. WaitTimeout 到期返回 WaitTimeout (映射 subagent_busy)
        let timed_out = queue.acquire(
            "short-wait",
            SubagentPriority::Normal,
            Some(Duration::from_millis(25)),
            None,
        );
        assert_eq!(timed_out.err(), Some(SubagentQueueError::WaitTimeout));

        // 2. 同优先级 FIFO（seq ASC）
        let (tx, rx) = mpsc::channel::<usize>();
        let q1 = Arc::clone(&queue);
        let tx1 = tx.clone();
        let t1 = std::thread::spawn(move || {
            let _p = q1
                .acquire("n1", SubagentPriority::Normal, None, None)
                .expect("n1");
            let _ = tx1.send(1);
        });
        while queue.queue_len() < 1 {
            std::thread::sleep(Duration::from_millis(5));
        }

        let q2 = Arc::clone(&queue);
        let tx2 = tx;
        let t2 = std::thread::spawn(move || {
            let _p = q2
                .acquire("n2", SubagentPriority::Normal, None, None)
                .expect("n2");
            let _ = tx2.send(2);
        });
        while queue.queue_len() < 2 {
            std::thread::sleep(Duration::from_millis(5));
        }

        // 3. set_max_concurrent 动态扩容应立即唤醒队首等待者（即使 hold 未释放）
        assert_eq!(queue.set_max_concurrent(Some(2)), 2);
        t1.join().expect("t1");
        t2.join().expect("t2");
        assert_eq!(rx.recv().expect("first"), 1);
        assert_eq!(rx.recv().expect("second"), 2);
        drop(hold);
        assert_eq!(queue.inflight(), 0);
    }

    #[test]
    fn queue_metrics_track_admitted_enqueued_rejected_timeout_and_cancel() {
        let queue = Arc::new(SubagentPermitQueue::new(
            Some(1),
            SubagentQueueConfig {
                max_queue_depth: 1,
                default_wait_timeout: Duration::from_millis(40),
            },
        ));
        let p0 = queue
            .acquire("p0", SubagentPriority::Normal, None, None)
            .expect("first permit");
        let cancel_tok = CancelToken::new();
        let q1 = Arc::clone(&queue);
        let c1 = cancel_tok.clone();
        let h1 = std::thread::spawn(move || {
            q1.acquire(
                "w1",
                SubagentPriority::Normal,
                Some(Duration::from_secs(2)),
                Some(&c1),
            )
        });
        while queue.queue_len() < 1 {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            queue
                .acquire(
                    "overflow",
                    SubagentPriority::High,
                    Some(Duration::from_millis(50)),
                    None
                )
                .unwrap_err(),
            SubagentQueueError::QueueFull
        );
        cancel_tok.cancel();
        assert_eq!(h1.join().unwrap().unwrap_err(), SubagentQueueError::Cancelled);

        assert_eq!(
            queue
                .acquire(
                    "timeout",
                    SubagentPriority::Normal,
                    Some(Duration::from_millis(15)),
                    None
                )
                .unwrap_err(),
            SubagentQueueError::WaitTimeout
        );
        // 预取消快路径也必须计入 total_cancelled
        let precancelled = CancelToken::new();
        precancelled.cancel();
        assert_eq!(
            queue
                .acquire("pre", SubagentPriority::Normal, None, Some(&precancelled))
                .unwrap_err(),
            SubagentQueueError::Cancelled
        );
        let m = queue.metrics();
        assert_eq!(m.inflight, 1);
        assert_eq!(m.max_concurrent, 1);
        assert_eq!(m.queue_depth, 0);
        assert_eq!(m.max_queue_depth, 1);
        assert_eq!(m.total_admitted, 1);
        assert_eq!(m.total_enqueued, 2);
        assert_eq!(m.total_rejected_full, 1);
        assert_eq!(m.total_cancelled, 2);
        assert_eq!(m.total_timed_out, 1);
        drop(p0);
        assert_eq!(queue.metrics().inflight, 0);
    }
}
