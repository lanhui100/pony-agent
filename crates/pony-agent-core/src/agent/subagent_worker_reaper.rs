//! 后台滞留子代理 worker 线程的登记与惰性回收器。
//!
//! 当子代理在 cancel/timeout 后 500ms 宽限期内仍未退出时，将 `JoinHandle`
//! 托管到此模块，避免直接 drop 造成线程状态无人跟踪；后续登记或查询数量时顺手回收已完成线程。

use std::sync::{Mutex, OnceLock, PoisonError};
use std::thread::JoinHandle;

static ORPHAN_SUBAGENT_WORKERS: OnceLock<Mutex<Vec<JoinHandle<()>>>> = OnceLock::new();

fn orphan_workers_registry() -> &'static Mutex<Vec<JoinHandle<()>>> {
    ORPHAN_SUBAGENT_WORKERS.get_or_init(|| Mutex::new(Vec::new()))
}

fn reap_finished_orphan_workers(list: &mut Vec<JoinHandle<()>>) {
    let mut still_running = Vec::with_capacity(list.len());
    for handle in list.drain(..) {
        if handle.is_finished() {
            let _ = handle.join();
        } else {
            still_running.push(handle);
        }
    }
    *list = still_running;
}

pub(crate) fn reap_or_track_worker(handle: JoinHandle<()>, session_id: &str, reason: &str) {
    if handle.is_finished() {
        let _ = handle.join();
        return;
    }
    let mut list = orphan_workers_registry()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    reap_finished_orphan_workers(&mut list);
    list.push(handle);
    tracing::warn!(
        session_id = session_id,
        reason = reason,
        active_orphan_workers = list.len(),
        "subagent worker did not exit within 500ms grace period; tracked in orphan reaper"
    );
}

/// 当前仍在后台滞留、尚未回收的子代理 worker 线程数（供诊断与测试断言）。
pub fn active_orphan_subagent_worker_count() -> usize {
    let mut list = orphan_workers_registry()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    reap_finished_orphan_workers(&mut list);
    list.len()
}
