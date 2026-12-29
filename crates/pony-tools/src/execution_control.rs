use pony_protocol::budget::CancellationToken;
use pony_protocol::hooks::PersistedEffectEvidence;
use crate::stop_escalation::StopReason;
use pony_protocol::telemetry::{TurnToolActivity, TurnTraceStep};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// wave-60 C1：`StopTurnResponse.state` 的**封闭**取值集合（`"running"` 已废弃）。
///
/// 契约 §2 C1：`{"stopping","not_found","already_terminal"}`；新增值只能追加。
pub const STOP_TURN_STATE_STOPPING: &str = "stopping";
/// C1：未知 turn。
pub const STOP_TURN_STATE_NOT_FOUND: &str = "not_found";
/// C1：已处终态（cancelled/completed/failed）。
pub const STOP_TURN_STATE_ALREADY_TERMINAL: &str = "already_terminal";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionCheckpoint {
    pub contract_version: String,
    pub turn_id: String,
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub checkpoint_kind: String,
    pub recovery_mode: String,
    pub projected_runtime_phase: String,
    pub submission_command: Option<String>,
    pub resumable: bool,
    pub replayable: bool,
    pub status: String,
    pub phase: String,
    pub provider_requested_name: Option<String>,
    pub provider_name: Option<String>,
    pub provider_protocol: Option<String>,
    pub provider_model: Option<String>,
    pub provider_source: Option<String>,
    pub provider_mode: Option<String>,
    pub fallback_reason: Option<String>,
    pub completed_hops: usize,
    pub max_hops: usize,
    pub active_tool_name: Option<String>,
    pub trace_steps: Vec<TurnTraceStep>,
    pub tool_activities: Vec<TurnToolActivity>,
    #[serde(default)]
    pub persisted_effect_evidence: Vec<PersistedEffectEvidence>,
    pub error: Option<String>,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
    pub stop_requested_at_ms: Option<u64>,
    /// wave-60 §1：结构化停止原因（wire `stopReason`，取值见 `StopReason::as_str`）；
    /// 未记录 ⇒ `None`（终态呈现按 `"legacy"` 处理）。
    pub stop_reason: Option<String>,
    /// B-CTX-LOAD：本轮用户输入原话（供 C5 宽限监督收口时写入闭合历史与 trace，不依赖工作线程存活）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_message: Option<String>,
    /// B-CTX-LOAD：本轮在工具 hop 之间已产出的部分 assistant 正文（供 C5 收口保留中间输出）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_assistant_text: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StopTurnResponse {
    pub turn_id: String,
    pub accepted: bool,
    pub state: String,
    /// wave-60 C1：被接受时回带该轮的停止原因（wire `stopReason`）。
    pub stop_reason: Option<String>,
}

#[derive(Default)]
struct RegistryState {
    turns: HashMap<String, ExecutionCheckpoint>,
    /// wave-62 C1：每 turn 一个取消令牌。
    /// `register_turn` 负责创建/结转；`request_stop` 被接受时 `cancel()`；
    /// 只读出口是 [`ExecutionControlRegistry::cancellation_token`]。
    tokens: HashMap<String, Arc<CancellationToken>>,
    /// 运行中轮内插队（mid-turn steer）收件箱与 O(1) 信号位。
    steer_inboxes: HashMap<String, Vec<String>>,
    steer_signals: HashMap<String, Arc<AtomicBool>>,
}

/// PA-095 #3：可克隆（Arc 共享内部状态）——宿主与 builder 需各持一份句柄
/// （如 cancelled 对拍场景先 request_stop 再注入 builder）。
#[derive(Clone)]
pub struct ExecutionControlRegistry {
    state: std::sync::Arc<Mutex<RegistryState>>,
}

impl std::fmt::Debug for ExecutionControlRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionControlRegistry").finish_non_exhaustive()
    }
}

impl Default for ExecutionControlRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecutionControlRegistry {
    pub fn new() -> Self {
        Self {
            state: std::sync::Arc::new(Mutex::new(RegistryState::default())),
        }
    }

    pub fn register_turn(&self, turn_id: &str, session_id: Option<&str>, run_id: Option<&str>) {
        self.register_turn_inner(turn_id, session_id, run_id, None);
    }

    pub fn register_turn_with_cancellation(
        &self,
        turn_id: &str,
        session_id: Option<&str>,
        run_id: Option<&str>,
        cancellation: Arc<CancellationToken>,
    ) {
        self.register_turn_inner(turn_id, session_id, run_id, Some(cancellation));
    }

    fn register_turn_inner(
        &self,
        turn_id: &str,
        session_id: Option<&str>,
        run_id: Option<&str>,
        external_cancellation: Option<Arc<CancellationToken>>,
    ) {
        let now = now_timestamp_ms();
        let mut state = self.state.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] execution control lock poisoned");
            e.into_inner()
        });
        // PA-095 #3：重注册保留已设置的停止请求——turn 开始前 request_stop
        // 的语义应跨注册存活（否则宿主预注册+停止会被入口注册覆盖丢失）。
        // wave-60 C1：`stop_requested_at_ms` 与 `stop_reason` **一并结转**（原因粘滞）。
        let mut carried_stop_requested_at_ms = state
            .turns
            .get(turn_id)
            .and_then(|checkpoint| checkpoint.stop_requested_at_ms);
        if external_cancellation
            .as_deref()
            .is_some_and(CancellationToken::is_cancelled)
            && carried_stop_requested_at_ms.is_none()
        {
            carried_stop_requested_at_ms = Some(now);
        }
        let carried_stop_reason = state
            .turns
            .get(turn_id)
            .and_then(|checkpoint| checkpoint.stop_reason.clone());
        let mut checkpoint = ExecutionCheckpoint {
            contract_version: execution_checkpoint_contract_version().to_string(),
            turn_id: turn_id.to_string(),
            session_id: session_id.map(str::to_string),
            run_id: run_id.map(str::to_string),
            checkpoint_kind: "runtime_control".to_string(),
            recovery_mode: "replay_required".to_string(),
            projected_runtime_phase: "connecting".to_string(),
            submission_command: None,
            resumable: false,
            replayable: false,
            status: "running".to_string(),
            phase: "queued".to_string(),
            provider_requested_name: None,
            provider_name: None,
            provider_protocol: None,
            provider_model: None,
            provider_source: None,
            provider_mode: None,
            fallback_reason: None,
            completed_hops: 0,
            max_hops: 0,
            active_tool_name: None,
            trace_steps: Vec::new(),
            tool_activities: Vec::new(),
            persisted_effect_evidence: Vec::new(),
            error: None,
            started_at_ms: now,
            updated_at_ms: now,
            stop_requested_at_ms: carried_stop_requested_at_ms,
            stop_reason: carried_stop_reason,
            user_message: state
                .turns
                .get(turn_id)
                .and_then(|checkpoint| checkpoint.user_message.clone()),
            partial_assistant_text: state
                .turns
                .get(turn_id)
                .and_then(|checkpoint| checkpoint.partial_assistant_text.clone()),
        };
        refresh_execution_checkpoint_projection(&mut checkpoint);
        state.turns.insert(turn_id.to_string(), checkpoint);

        // wave-62 C1：每 turn 一个取消令牌。重注册**沿用既有实例**（取消态跨注册存活，
        // 否则"先 stop 后重注册"会让已置的停止对工具层不可见）；令牌只存在于 registry
        // 内部表，绝不进入 `ExecutionCheckpoint` 的序列化结构。
        let token = if let Some(ext) = external_cancellation {
            if let Some(existing) = state.tokens.get(turn_id) {
                if existing.is_cancelled() {
                    ext.cancel();
                }
            }
            ext
        } else {
            state
                .tokens
                .get(turn_id)
                .cloned()
                .unwrap_or_else(|| Arc::new(CancellationToken::new()))
        };
        state.tokens.insert(turn_id.to_string(), token);

        let steer_signal = state
            .steer_signals
            .get(turn_id)
            .cloned()
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        state.steer_signals.insert(turn_id.to_string(), steer_signal);
    }

    pub fn set_turn_user_message(&self, turn_id: &str, user_message: impl Into<String>) {
        let user_message = user_message.into();
        self.update(turn_id, |checkpoint| {
            checkpoint.user_message = Some(user_message);
        });
    }

    pub fn set_turn_partial_text(&self, turn_id: &str, partial_text: impl Into<String>) {
        let partial_text = partial_text.into();
        self.update(turn_id, |checkpoint| {
            checkpoint.partial_assistant_text = Some(partial_text);
        });
    }

    pub fn update<F>(&self, turn_id: &str, update: F)
    where
        F: FnOnce(&mut ExecutionCheckpoint),
    {
        let mut state = self.state.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] execution control lock poisoned");
            e.into_inner()
        });
        let Some(checkpoint) = state.turns.get_mut(turn_id) else {
            return;
        };
        update(checkpoint);
        checkpoint.contract_version = execution_checkpoint_contract_version().to_string();
        refresh_execution_checkpoint_projection(checkpoint);
        checkpoint.updated_at_ms = now_timestamp_ms();
        let is_terminal = matches!(checkpoint.status.as_str(), "completed" | "failed" | "cancelled");
        if is_terminal {
            if let Some(sig) = state.steer_signals.remove(turn_id) {
                sig.store(false, Ordering::Release);
            }
            state.steer_inboxes.remove(turn_id);
        }
    }

    /// wave-60 C1：结构化停止请求。
    ///
    /// 语义（契约 §2 C1，`state` 取值封闭）：
    /// - 运行中（`status == "running"`）且此前未请求过停止 ⇒ `accepted=true, state="stopping"`，
    ///   同时落盘 `stop_requested_at_ms` 与 `stop_reason`（wire 值）；
    /// - 运行中但此前已请求过停止 ⇒ `accepted=false, state="stopping"`（**幂等**：不重复派发，
    ///   也**不改写**首次记录的原因 —— 粘滞）；
    /// - 未知 turn ⇒ `accepted=false, state="not_found"`（不回带原因）；
    /// - 已终态 ⇒ `accepted=false, state="already_terminal"`。
    ///
    /// 本方法是**唯一**的停止置位点：checkpoint 的 `stop_requested_at_ms` 即读通道/宽限监督
    /// 观测的唯一取消源（不新建第二套取消状态）。
    pub fn request_stop(&self, turn_id: &str, stop_reason: StopReason) -> StopTurnResponse {
        let mut state = self.state.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] execution control lock poisoned");
            e.into_inner()
        });
        // wave-62 C1：只有**被接受**的停止才 cancel 该 turn 的取消令牌（拒绝路径不得置位，
        // 否则"已终态/未知/重复 stop"会误杀工具层仍在跑的调用）。
        let response = Self::apply_stop_request(&mut state, turn_id, stop_reason);
        if response.accepted {
            if let Some(token) = state.tokens.get(turn_id) {
                token.cancel();
            }
            if let Some(sig) = state.steer_signals.get(turn_id) {
                sig.store(false, Ordering::Release);
            }
            state.steer_inboxes.remove(turn_id);
        }
        response
    }

    /// `request_stop` 的 checkpoint 侧状态迁移（唯一实现；accept/拒绝判定全在此处）。
    fn apply_stop_request(
        state: &mut RegistryState,
        turn_id: &str,
        stop_reason: StopReason,
    ) -> StopTurnResponse {
        let Some(checkpoint) = state.turns.get_mut(turn_id) else {
            return StopTurnResponse {
                turn_id: turn_id.to_string(),
                accepted: false,
                state: STOP_TURN_STATE_NOT_FOUND.to_string(),
                stop_reason: None,
            };
        };

        if checkpoint.status != "running" {
            return StopTurnResponse {
                turn_id: turn_id.to_string(),
                accepted: false,
                state: STOP_TURN_STATE_ALREADY_TERMINAL.to_string(),
                stop_reason: None,
            };
        }

        // 幂等第 2 次：仍 running 但停止位已在位 ⇒ 不重复接受、不改写原因。
        if checkpoint.stop_requested_at_ms.is_some() {
            let sticky = checkpoint
                .stop_reason
                .clone()
                .or_else(|| Some(stop_reason.as_str().to_string()));
            return StopTurnResponse {
                turn_id: turn_id.to_string(),
                accepted: false,
                state: STOP_TURN_STATE_STOPPING.to_string(),
                stop_reason: sticky,
            };
        }

        let now = now_timestamp_ms();
        checkpoint.stop_requested_at_ms = Some(now);
        checkpoint.stop_reason = Some(stop_reason.as_str().to_string());
        checkpoint.updated_at_ms = now;

        StopTurnResponse {
            turn_id: turn_id.to_string(),
            accepted: true,
            state: STOP_TURN_STATE_STOPPING.to_string(),
            stop_reason: Some(stop_reason.as_str().to_string()),
        }
    }

    /// wave-62 C1：只读访问器（未知 turn ⇒ `None`）。
    ///
    /// 返回的是**同一实例**的 `Arc` 克隆：调用方（runtime / dispatcher）观测到的取消态与
    /// registry 内一致；`request_stop` 被接受时由本表唯一置位。
    pub fn cancellation_token(&self, turn_id: &str) -> Option<Arc<CancellationToken>> {
        let state = self.state.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] execution control lock poisoned");
            e.into_inner()
        });
        state.tokens.get(turn_id).cloned()
    }

    /// P0-2：列出指定会话下所有仍在运行且尚未置位停止的 `turn_id`（供级联取消树联动停止）。
    pub fn active_turn_ids_for_session(&self, session_id: &str) -> Vec<String> {
        let target = session_id.trim();
        if target.is_empty() {
            return Vec::new();
        }
        let state = self.state.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] execution control lock poisoned");
            e.into_inner()
        });
        state
            .turns
            .values()
            .filter(|cp| {
                cp.session_id.as_deref() == Some(target)
                    && cp.status == "running"
                    && cp.stop_requested_at_ms.is_none()
                    && !state
                        .tokens
                        .get(&cp.turn_id)
                        .is_some_and(|token| token.is_cancelled())
            })
            .map(|cp| cp.turn_id.clone())
            .collect()
    }

    pub fn is_stop_requested(&self, turn_id: &str) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] execution control lock poisoned");
            e.into_inner()
        });
        state
            .turns
            .get(turn_id)
            .and_then(|checkpoint| checkpoint.stop_requested_at_ms)
            .is_some()
            || state
                .tokens
                .get(turn_id)
                .is_some_and(|token| token.is_cancelled())
    }

    /// 向正在运行的 turn 注入一条轮内插队（mid-turn steer）用户消息。
    /// 仅当该 turn 存在、仍处于 `running` 且尚未收到停止请求时受理。
    pub fn inject_steer(&self, turn_id: &str, message: &str) -> bool {
        let trimmed = message.trim().to_string();
        if trimmed.is_empty() {
            return false;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] execution control lock poisoned");
            e.into_inner()
        });
        let eligible = state.turns.get(turn_id).is_some_and(|checkpoint| {
            checkpoint.status == "running" && checkpoint.stop_requested_at_ms.is_none()
        }) && !state
            .tokens
            .get(turn_id)
            .is_some_and(|token| token.is_cancelled());
        if !eligible {
            return false;
        }
        state
            .steer_inboxes
            .entry(turn_id.to_string())
            .or_default()
            .push(trimmed);
        let signal = state
            .steer_signals
            .entry(turn_id.to_string())
            .or_insert_with(|| Arc::new(AtomicBool::new(false)));
        signal.store(true, Ordering::Release);
        true
    }

    /// 获取 turn 的 O(1) 轮内插队信号句柄（供工具轮询转后台与流式守卫观测）。
    pub fn steer_signal(&self, turn_id: &str) -> Option<Arc<AtomicBool>> {
        let state = self.state.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] execution control lock poisoned");
            e.into_inner()
        });
        state.steer_signals.get(turn_id).cloned()
    }

    /// 检查该 turn 是否有待消费的轮内插队消息。
    pub fn has_pending_steer(&self, turn_id: &str) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] execution control lock poisoned");
            e.into_inner()
        });
        state
            .steer_signals
            .get(turn_id)
            .is_some_and(|sig| sig.load(Ordering::Acquire))
    }

    /// 原子取出并清空该 turn 的全部待消费轮内插队消息，同时复位信号位。
    pub fn take_pending_steers(&self, turn_id: &str) -> Vec<String> {
        let mut state = self.state.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] execution control lock poisoned");
            e.into_inner()
        });
        if let Some(sig) = state.steer_signals.get(turn_id) {
            sig.store(false, Ordering::Release);
        }
        state.steer_inboxes.remove(turn_id).unwrap_or_default()
    }

    pub fn load_checkpoint(
        &self,
        turn_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Option<ExecutionCheckpoint> {
        let state = self.state.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] execution control lock poisoned");
            e.into_inner()
        });
        if let Some(turn_id) = turn_id {
            return state.turns.get(turn_id).cloned();
        }

        let session_id = session_id?;
        state
            .turns
            .values()
            .filter(|checkpoint| checkpoint.session_id.as_deref() == Some(session_id))
            .max_by_key(|checkpoint| checkpoint.updated_at_ms)
            .cloned()
    }
}

pub fn execution_checkpoint_contract_version() -> &'static str {
    "execution-checkpoint-v1"
}

pub fn refresh_execution_checkpoint_projection(checkpoint: &mut ExecutionCheckpoint) {
    checkpoint.projected_runtime_phase = projected_runtime_phase_for(checkpoint);
    checkpoint.submission_command = projected_submission_command_for(checkpoint);
}

fn projected_submission_command_for(checkpoint: &ExecutionCheckpoint) -> Option<String> {
    if checkpoint.checkpoint_kind != "recovery" {
        return None;
    }

    if checkpoint.recovery_mode == "replay_required" {
        return Some("start_graph_run_stream".to_string());
    }

    checkpoint.run_id.as_ref()?;

    let normalized_phase = normalize_phase_token(&checkpoint.phase);
    let normalized_status = normalize_phase_token(&checkpoint.status);
    if normalized_phase == "failed"
        || normalized_phase == "cancelled"
        || normalized_status == "failed"
        || normalized_status == "cancelled"
    {
        return None;
    }

    if normalized_phase == "paused" {
        return Some("resume_graph_run_stream".to_string());
    }

    if (checkpoint.resumable && normalized_status == "ready")
        || normalized_phase == "ready"
        || normalized_phase == "waiting_user"
        || normalized_phase == "completed"
    {
        return Some("continue_graph_run_stream".to_string());
    }

    None
}

fn projected_runtime_phase_for(checkpoint: &ExecutionCheckpoint) -> String {
    if checkpoint.checkpoint_kind == "recovery" {
        let normalized_status = normalize_phase_token(&checkpoint.status);
        if normalized_status == "failed" {
            return "failed".to_string();
        }
        if normalized_status == "cancelled" {
            return "cancelled".to_string();
        }
        return "ready".to_string();
    }

    if let Some(phase) = normalize_runtime_phase_value(&checkpoint.phase) {
        return phase.to_string();
    }

    if checkpoint.active_tool_name.is_some()
        || checkpoint
            .tool_activities
            .iter()
            .any(|tool| tool.status == "running")
    {
        return "calling_tool".to_string();
    }

    if let Some(phase) = map_lifecycle_phase_to_runtime_phase(&checkpoint.phase) {
        return phase.to_string();
    }

    let normalized_status = normalize_phase_token(&checkpoint.status);
    if normalized_status == "cancelled" {
        return "cancelled".to_string();
    }
    if normalized_status == "failed" {
        return "failed".to_string();
    }
    "calling_model".to_string()
}

fn normalize_runtime_phase_value(phase: &str) -> Option<&'static str> {
    match normalize_phase_token(phase).as_str() {
        "idle" => Some("idle"),
        "connecting" => Some("connecting"),
        "ready" => Some("ready"),
        "completed" => Some("completed"),
        "cancelled" => Some("cancelled"),
        "calling_model" => Some("calling_model"),
        "calling_tool" => Some("calling_tool"),
        "failed" => Some("failed"),
        _ => None,
    }
}

fn map_lifecycle_phase_to_runtime_phase(phase: &str) -> Option<&'static str> {
    match normalize_phase_token(phase).as_str() {
        "created" | "preparing" | "building_context" | "checkpointing" | "queued" => {
            Some("connecting")
        }
        "calling_model" | "streaming_response" | "tool_result_integrating" => Some("calling_model"),
        "executing_tool" => Some("calling_tool"),
        "completed" => Some("completed"),
        "failed" => Some("failed"),
        "cancelled" => Some("cancelled"),
        other => normalize_runtime_phase_value(other),
    }
}

fn normalize_phase_token(value: &str) -> String {
    value.trim().to_lowercase().replace('-', "_")
}

#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
#[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
fn now_timestamp_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_stop_rejects_missing_and_terminal_turns() {
        let registry = ExecutionControlRegistry::new();

        let missing = registry.request_stop("missing", StopReason::User);
        assert!(!missing.accepted);
        assert_eq!(missing.state, "not_found");

        registry.register_turn("turn-1", Some("session-1"), None);
        registry.update("turn-1", |checkpoint| {
            checkpoint.status = "completed".to_string();
            checkpoint.phase = "ready".to_string();
        });

        let terminal = registry.request_stop("turn-1", StopReason::User);
        assert!(!terminal.accepted);
        assert_eq!(terminal.state, "already_terminal");
    }

    #[test]
    fn load_checkpoint_can_fallback_to_latest_session_turn() {
        let registry = ExecutionControlRegistry::new();
        registry.register_turn("turn-1", Some("session-1"), None);
        std::thread::sleep(std::time::Duration::from_millis(2));
        registry.register_turn("turn-2", Some("session-1"), None);

        let checkpoint = registry
            .load_checkpoint(None, Some("session-1"))
            .expect("session checkpoint");

        assert_eq!(checkpoint.turn_id, "turn-2");
    }

    #[test]
    fn recovery_checkpoint_projection_exposes_submission_command_and_projected_phase() {
        let mut checkpoint = ExecutionCheckpoint {
            contract_version: execution_checkpoint_contract_version().to_string(),
            turn_id: "turn-recovery".to_string(),
            session_id: Some("session-1".to_string()),
            run_id: Some("run-1".to_string()),
            checkpoint_kind: "recovery".to_string(),
            recovery_mode: "persisted_effect".to_string(),
            projected_runtime_phase: String::new(),
            submission_command: None,
            resumable: true,
            replayable: true,
            status: "ready".to_string(),
            phase: "paused".to_string(),
            provider_requested_name: None,
            provider_name: None,
            provider_protocol: None,
            provider_model: None,
            provider_source: None,
            provider_mode: None,
            fallback_reason: None,
            completed_hops: 0,
            max_hops: 0,
            active_tool_name: None,
            trace_steps: Vec::new(),
            tool_activities: Vec::new(),
            persisted_effect_evidence: Vec::new(),
            error: None,
            started_at_ms: 0,
            updated_at_ms: 0,
            stop_requested_at_ms: None,
            stop_reason: None,
            user_message: None,
            partial_assistant_text: None,
        };

        refresh_execution_checkpoint_projection(&mut checkpoint);
        assert_eq!(checkpoint.projected_runtime_phase, "ready");
        assert_eq!(
            checkpoint.submission_command.as_deref(),
            Some("resume_graph_run_stream")
        );

        checkpoint.phase = "ready".to_string();
        refresh_execution_checkpoint_projection(&mut checkpoint);
        assert_eq!(
            checkpoint.submission_command.as_deref(),
            Some("continue_graph_run_stream")
        );

        checkpoint.recovery_mode = "replay_required".to_string();
        refresh_execution_checkpoint_projection(&mut checkpoint);
        assert_eq!(
            checkpoint.submission_command.as_deref(),
            Some("start_graph_run_stream")
        );
    }

    #[test]
    fn steer_inbox_accepts_running_turn_and_rejects_stopping_or_terminal() {
        let registry = ExecutionControlRegistry::new();
        registry.register_turn("turn-steer-1", Some("sess-1"), None);

        let sig = registry.steer_signal("turn-steer-1").expect("steer signal must exist");
        assert!(!sig.load(Ordering::Acquire));

        assert!(registry.inject_steer("turn-steer-1", "  补充一条约束  "));
        assert!(sig.load(Ordering::Acquire));
        assert!(registry.has_pending_steer("turn-steer-1"));

        let drained = registry.take_pending_steers("turn-steer-1");
        assert_eq!(drained, vec!["补充一条约束".to_string()]);
        assert!(!sig.load(Ordering::Acquire));
        assert!(!registry.has_pending_steer("turn-steer-1"));

        // Stop requested ⇒ steer rejected
        let stop = registry.request_stop("turn-steer-1", StopReason::User);
        assert!(stop.accepted);
        assert!(!registry.inject_steer("turn-steer-1", "晚到的消息"));
    }

    #[test]
    fn active_turn_ids_for_session_filters_running_unstopped_turns() {
        let reg = ExecutionControlRegistry::new();
        reg.register_turn("t-run", Some("sess-1"), None);
        reg.register_turn("t-stopped", Some("sess-1"), None);
        reg.register_turn("t-other", Some("sess-2"), None);
        let _ = reg.request_stop("t-stopped", StopReason::User);

        let active = reg.active_turn_ids_for_session("sess-1");
        assert_eq!(active, vec!["t-run".to_string()]);
        assert!(reg.active_turn_ids_for_session("   ").is_empty());
    }

    #[test]
    fn register_turn_with_cancellation_bridges_external_token_to_stop_requested() {
        let reg = ExecutionControlRegistry::new();
        let token = Arc::new(CancellationToken::new());
        reg.register_turn_with_cancellation("t-ext", Some("sess-ext"), None, Arc::clone(&token));
        assert!(!reg.is_stop_requested("t-ext"));
        assert!(Arc::ptr_eq(
            &reg.cancellation_token("t-ext").expect("token exists"),
            &token
        ));

        token.cancel();
        assert!(reg.is_stop_requested("t-ext"));
    }

    #[test]
    fn externally_cancelled_token_excludes_active_turns_and_rejects_steer() {
        let reg = ExecutionControlRegistry::new();

        // 1) 已取消令牌预注册 ⇒ 初始化即置 stop_requested_at_ms，排除 active 且拒绝 steer
        let pre_cancelled = Arc::new(CancellationToken::new());
        pre_cancelled.cancel();
        reg.register_turn_with_cancellation(
            "t-pre",
            Some("sess-ext-2"),
            None,
            Arc::clone(&pre_cancelled),
        );
        assert!(reg.is_stop_requested("t-pre"));
        assert!(reg.active_turn_ids_for_session("sess-ext-2").is_empty());
        assert!(!reg.inject_steer("t-pre", "late"));

        // 2) 运行中外部令牌取消 ⇒ active 排除且 steer 拒绝
        let later_cancelled = Arc::new(CancellationToken::new());
        reg.register_turn_with_cancellation(
            "t-later",
            Some("sess-ext-2"),
            None,
            Arc::clone(&later_cancelled),
        );
        assert_eq!(
            reg.active_turn_ids_for_session("sess-ext-2"),
            vec!["t-later".to_string()]
        );
        assert!(reg.inject_steer("t-later", "on-time"));
        later_cancelled.cancel();
        assert!(reg.active_turn_ids_for_session("sess-ext-2").is_empty());
        assert!(!reg.inject_steer("t-later", "too-late"));
    }
}
