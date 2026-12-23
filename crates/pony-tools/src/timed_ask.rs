//! O1-A（B1795745933149）：`ask_user` timed 形态前台等待协调器。
//!
//! 契约：
//! - `timeoutSeconds == -1`（或未配置默认超时 / 非 Goal 普通对话缺省）：走既有 `WaitingHost` 挂起路径；
//! - `timeoutSeconds >= 0`（`0..=3600`）：先持久化 `PendingControlRequest`（确保问题始终可答），
//!   再在 `TimedAskSignal` 上有界等待；
//!   - 超时前收到 `answer_ask` => 直接返回 `{ pending: false, answered: true, callId, requestId, answer }`；
//!   - 超时前收到 `cancel_ask` => 返回 `{ pending: false, cancelled: true, callId, requestId, message }`；
//!   - 触发 turn / tool 取消 => 返回 `DispatchError::cancelled`；
//!   - 超时仍未回答 => 保留 `PendingControlRequest` 为 `Pending`（不作废、可随时作答），
//!     返回 `{ pending: true, callId, requestId, timeoutSeconds, message }` 让模型继续独立工作。

use crate::dispatcher::DispatchError;
use crate::tool_runtime::PendingControlRequestState;
use crate::tools::{ToolOutcome, ToolResult};
use pony_protocol::budget::CancellationToken;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

const WAIT_POLL_SLICE: Duration = Duration::from_millis(50);

/// Layer 1（Goal vs. 非 Goal 默认等待模式分层）：
/// - 非 Goal 普通对话：缺省走 `HardWait`（返回 `None`），保留 `ask_wait` 绑定无限等待，
///   避免 120 秒后用户点击无反应；
/// - Goal 模式（`TurnKind::GoalRound` 或会话存在活跃 `Armed` Goal）：沿用宿主配置的
///   `configured_default`（生产为 `Some(120)`）；
/// - 任何模式下模型显式传入 `timeoutSeconds`（`-1` 或 `0..=3600`）仍由 `parse_ask_wait_mode` 优先遵守。
pub(crate) fn effective_default_ask_timeout_seconds(
    context: &crate::dispatcher::DispatchContext,
    configured_default: Option<i64>,
) -> Option<i64> {
    let configured = configured_default?;
    if is_goal_mode_context(context) {
        Some(configured)
    } else {
        None
    }
}

fn is_goal_mode_context(context: &crate::dispatcher::DispatchContext) -> bool {
    if context.turn_kind.is_goal_round() {
        return true;
    }
    context
        .session_id
        .as_deref()
        .and_then(pony_storage::goal::active_goal_for_session)
        .is_some()
}

/// 进程内 timed ask 唤醒协调器（与 `pending_requests` 锁严格分离，遵循单锁纪律）。
#[derive(Default)]
pub(crate) struct TimedAskSignal {
    settled: Mutex<BTreeMap<String, (PendingControlRequestState, Option<Value>)>>,
    condvar: Condvar,
}

impl TimedAskSignal {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 控制请求终态落地后通知等待方（须在释放 `pending_requests` 锁后调用）。
    pub(crate) fn notify_settled(
        &self,
        request_id: &str,
        state: PendingControlRequestState,
        answer: Option<Value>,
    ) {
        let mut guard = self
            .settled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(request_id.to_string(), (state, answer));
        // 有界防泄漏：正常 waiter 唤醒后会立即 remove，此处仅防止无人等待的旧请求无限堆积。
        if guard.len() > 256 {
            if let Some(oldest) = guard.keys().next().cloned() {
                guard.remove(&oldest);
            }
        }
        self.condvar.notify_all();
    }

    /// 等待指定 `request_id` 在 `timeout_secs` 内被回答或取消；超时返回 `{pending: true, ...}`。
    pub(crate) fn wait_for_answer(
        &self,
        request_id: &str,
        call_id: &str,
        timeout_secs: u64,
        cancellation: &CancellationToken,
        turn_cancelled: impl Fn() -> bool,
    ) -> Result<ToolOutcome, DispatchError> {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(timeout_secs);
        let mut guard = self
            .settled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        loop {
            if let Some((state, answer)) = guard.remove(request_id) {
                return Ok(settled_outcome(&state, request_id, call_id, answer.as_ref(), u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)));
            }
            if cancellation.is_cancelled() || turn_cancelled() {
                return Err(DispatchError::cancelled("timed ask_user cancelled"));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(timed_pending_outcome(request_id, call_id, timeout_secs, u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)));
            }
            let wait_for = deadline.saturating_duration_since(now).min(WAIT_POLL_SLICE);
            let (next_guard, _) = self
                .condvar
                .wait_timeout(guard, wait_for)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next_guard;
        }
    }
}

fn ok_json_outcome(payload: &Value, duration_ms: u64) -> ToolOutcome {
    ToolOutcome::from_legacy_result(ToolResult {
        tool_name: pony_protocol::tool_contract::TOOL_ASK_USER.to_string(),
        status: "ok".to_string(),
        output: payload.to_string(),
        duration_ms,
    })
}

fn settled_outcome(
    state: &PendingControlRequestState,
    request_id: &str,
    call_id: &str,
    answer: Option<&Value>,
    duration_ms: u64,
) -> ToolOutcome {
    match state {
        PendingControlRequestState::Consumed => ok_json_outcome(
            &json!({
                "pending": false,
                "answered": true,
                "callId": call_id,
                "requestId": request_id,
                "answer": answer,
            }),
            duration_ms,
        ),
        _ => ok_json_outcome(
            &json!({
                "pending": false,
                "cancelled": true,
                "callId": call_id,
                "requestId": request_id,
                "message": "用户取消了该提问。",
            }),
            duration_ms,
        ),
    }
}

fn timed_pending_outcome(
    request_id: &str,
    call_id: &str,
    timeout_secs: u64,
    duration_ms: u64,
) -> ToolOutcome {
    ok_json_outcome(
        &json!({
            "pending": true,
            "callId": call_id,
            "requestId": request_id,
            "timeoutSeconds": timeout_secs,
            "message": "用户暂未回答，问题已保留在待答列表中，你可以先继续推进不依赖该回答的独立工作。",
        }),
        duration_ms,
    )
}
