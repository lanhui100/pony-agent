//! 统一 Hook 协议契约（Step 1A）。
//!
//! 将微观（`pony-agent-core` 单轮/动作级）与宏观（`pony-workflow` 节点/路由级）
//! 的全部拦截、观察、改写与门禁收敛为单一协议：`HookEvent -> HookDecision`。
//! - `Gate` 即 `BeforeNode` / `AfterNode` 上的 `Guard` 类 Hook；
//! - 动态提示词注入统一走 `BeforeModelCall` 的 `HookPatch::AppendMessage`（append-only），
//!   严禁通过 Hook 覆写会话级不可变 `system_prompt`。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;

pub const UNIFIED_HOOK_CONTRACT_VERSION: &str = "unified-hooks-v1";

/// 微观 7 点（单 Turn 内）+ 宏观 5 点（Workflow 节点/路由级），共 12 个规范化钩子点。
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum HookPoint {
    // 微观 7 点（pony-agent-core）
    TurnStart,
    BeforeModelCall,
    AfterModelCall,
    BeforeToolExec,
    AfterToolExec,
    TurnEnd,
    OnError,
    // 宏观 5 点（pony-workflow）
    BeforeNode,
    AfterNode,
    BeforeRoute,
    OnSuspend,
    OnResume,
}

impl HookPoint {
    /// 是否属于宏观工作流生命周期点。
    #[must_use]
    pub const fn is_macro(self) -> bool {
        matches!(
            self,
            Self::BeforeNode
                | Self::AfterNode
                | Self::BeforeRoute
                | Self::OnSuspend
                | Self::OnResume
        )
    }

    /// 是否允许 `AppendMessage`（append-only 提示词/上下文注入）。
    #[must_use]
    pub const fn allows_append_message(self) -> bool {
        matches!(self, Self::TurnStart | Self::BeforeModelCall)
    }
}

/// 消息角色（用于 `HookPatch::AppendMessage` 的 append-only 注入）。
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum HookMessageRole {
    System,
    Developer,
    User,
    Assistant,
    Tool,
}

/// 追加消息的持久化语义（避免使用 bool 参数以符合 clippy 门禁）。
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum AppendPersistence {
    /// 仅拼到当次 `ModelRequest` 尾部，不落盘（适合时间戳、单轮纠错提示）。
    #[default]
    Ephemeral,
    /// 持久追加到 `session-log` 历史中（适合阶段切换指令，保护前缀 KV Cache）。
    Persisted,
}

/// 只读运行时上下文快照（可跨进程 / HTTP 序列化透传）。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HookContext {
    pub session_id: String,
    pub turn_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, Value>,
}

/// 统一事件信封：可完整序列化，供 InProcess / RemoteHttp / Subprocess 三种载体共用。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HookEvent {
    pub contract_version: String,
    pub point: HookPoint,
    pub ctx: HookContext,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_state: Option<Value>,
    /// 仅当次 Turn 内存有效、不落盘且不发前端的瞬态上下文。
    #[serde(default)]
    pub ephemeral: BTreeMap<String, Value>,
    #[serde(default)]
    pub payload: Value,
}

impl HookEvent {
    #[must_use]
    pub fn new(point: HookPoint, ctx: HookContext, payload: Value) -> Self {
        Self {
            contract_version: UNIFIED_HOOK_CONTRACT_VERSION.to_string(),
            point,
            ctx,
            workflow_state: None,
            ephemeral: BTreeMap::new(),
            payload,
        }
    }
}

/// 声明式 Hook 补丁（严格禁止覆写会话级不可变 `system_prompt`）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HookPatch {
    /// 唯一合法的动态提示词/上下文注入方式（append-only）。
    AppendMessage {
        #[serde(default)]
        persistence: AppendPersistence,
        role: HookMessageRole,
        content: String,
    },
    /// 合并 payload 或工具参数 JSON 对象字段（禁止含 `system_prompt` / `systemPrompt` 键）。
    MergePayload { patch: Value },
    /// 替换工具返回值（仅 `AfterToolExec` 合法）。
    ReplaceToolOutput { output: String },
    /// 写入当次 Turn 瞬态键值。
    SetEphemeral { key: String, value: Value },
    /// 修改宏观工作流状态（仅宏观 5 点合法）。
    UpdateWorkflowState { patch: Value },
}

/// 统一 Hook 裁决（覆盖 Observe / Allow / Deny / Patch / Suspend / Terminate / SideEffect）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum HookDecision {
    Observe,
    Allow,
    Deny {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
    },
    Patch {
        patches: Vec<HookPatch>,
    },
    Suspend {
        request_id: String,
        prompt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    Terminate {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
    },
    SideEffect {
        effect_kind: String,
        payload: Value,
        #[serde(default)]
        requires_persistence_evidence: bool,
    },
}

impl HookDecision {
    #[must_use]
    pub const fn is_short_circuit(&self) -> bool {
        matches!(
            self,
            Self::Deny { .. } | Self::Suspend { .. } | Self::Terminate { .. }
        )
    }
}

/// Hook 载体类型声明（用于注册、审计与超时隔离策略）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HookTransport {
    InProcess,
    RemoteHttp {
        endpoint: String,
        #[serde(default = "default_hook_timeout_ms")]
        timeout_ms: u64,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
    Subprocess {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default = "default_hook_timeout_ms")]
        timeout_ms: u64,
    },
}

const fn default_hook_timeout_ms() -> u64 {
    5_000
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HookError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

impl HookError {
    #[must_use]
    pub fn non_retryable(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: false,
        }
    }

    #[must_use]
    pub fn retryable(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: true,
        }
    }
}

impl fmt::Display for HookError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for HookError {}

pub type HookFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 统一异步 Hook 执行器契约（兼容 InProcess / RemoteHttp / Subprocess 三种载体）。
pub trait HookExecutor: Send + Sync {
    fn id(&self) -> &str;
    fn transport(&self) -> &HookTransport;
    fn supported_points(&self) -> &[HookPoint];
    fn invoke<'a>(&'a self, event: &'a HookEvent) -> HookFuture<'a, Result<HookDecision, HookError>>;
}

/// 受保护的顶层键，禁止通过 `HookPatch::MergePayload` 曲线覆写会话级不可变 `system_prompt`。
const PROTECTED_PAYLOAD_KEYS: &[&str] = &["system_prompt", "systemPrompt"];

/// 校验单个 `HookPatch` 是否符合当前 `HookPoint` 的安全与不可变约束。
fn contains_protected_key_recursive(value: &Value, depth: usize) -> Option<&'static str> {
    if depth > 32 {
        return Some("max_depth_exceeded");
    }
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                for protected in PROTECTED_PAYLOAD_KEYS {
                    if k.eq_ignore_ascii_case(protected) {
                        return Some(protected);
                    }
                }
                if let Some(found) = contains_protected_key_recursive(v, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => {
            for item in items {
                if let Some(found) = contains_protected_key_recursive(item, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

pub fn validate_hook_patch(point: HookPoint, patch: &HookPatch) -> Result<(), HookError> {
    match patch {
        HookPatch::AppendMessage { role, .. } => {
            if !point.allows_append_message() {
                return Err(HookError::non_retryable(
                    "hook_patch_point_mismatch",
                    format!("AppendMessage is only allowed at TurnStart/BeforeModelCall, got {point:?}"),
                ));
            }
            if matches!(role, HookMessageRole::System) {
                return Err(HookError::non_retryable(
                    "immutable_system_prompt_violation",
                    "AppendMessage cannot use System role; use Developer or User to preserve immutable system_prompt",
                ));
            }
            Ok(())
        }
        HookPatch::MergePayload { patch: value } => {
            if let Some(key) = contains_protected_key_recursive(value, 0) {
                return Err(HookError::non_retryable(
                    "immutable_system_prompt_violation",
                    format!("HookPatch::MergePayload cannot overwrite protected key `{key}`"),
                ));
            }
            Ok(())
        }
        HookPatch::ReplaceToolOutput { .. } => {
            if point != HookPoint::AfterToolExec {
                return Err(HookError::non_retryable(
                    "hook_patch_point_mismatch",
                    format!("ReplaceToolOutput is only allowed at AfterToolExec, got {point:?}"),
                ));
            }
            Ok(())
        }
        HookPatch::SetEphemeral { key, .. } => {
            if key.trim().is_empty() {
                return Err(HookError::non_retryable(
                    "invalid_ephemeral_key",
                    "SetEphemeral key cannot be empty",
                ));
            }
            Ok(())
        }
        HookPatch::UpdateWorkflowState { patch } => {
            if !point.is_macro() {
                return Err(HookError::non_retryable(
                    "hook_patch_point_mismatch",
                    format!("UpdateWorkflowState is only allowed at macro workflow points, got {point:?}"),
                ));
            }
            if let Some(key) = contains_protected_key_recursive(patch, 0) {
                return Err(HookError::non_retryable(
                    "immutable_system_prompt_violation",
                    format!("UpdateWorkflowState cannot overwrite protected key `{key}`"),
                ));
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hook_point_covers_7_micro_and_5_macro_serde_roundtrip() {
        let all = [
            HookPoint::TurnStart,
            HookPoint::BeforeModelCall,
            HookPoint::AfterModelCall,
            HookPoint::BeforeToolExec,
            HookPoint::AfterToolExec,
            HookPoint::TurnEnd,
            HookPoint::OnError,
            HookPoint::BeforeNode,
            HookPoint::AfterNode,
            HookPoint::BeforeRoute,
            HookPoint::OnSuspend,
            HookPoint::OnResume,
        ];
        assert_eq!(all.iter().filter(|p| !p.is_macro()).count(), 7);
        assert_eq!(all.iter().filter(|p| p.is_macro()).count(), 5);
        for point in all {
            let encoded = serde_json::to_string(&point).unwrap();
            let decoded: HookPoint = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, point);
        }
    }

    #[test]
    fn hook_event_and_decision_roundtrip_all_variants() {
        let event = HookEvent::new(
            HookPoint::BeforeModelCall,
            HookContext {
                session_id: "sess-1".into(),
                turn_id: "turn-1".into(),
                tenant_id: Some("tenant-a".into()),
                ..HookContext::default()
            },
            json!({"model": "deepseek-v4-flash"}),
        );
        let decoded_ev: HookEvent =
            serde_json::from_str(&serde_json::to_string(&event).unwrap()).unwrap();
        assert_eq!(decoded_ev, event);

        let decisions = [
            HookDecision::Observe,
            HookDecision::Allow,
            HookDecision::Deny {
                reason: "locked".into(),
                code: Some("EDIT_LOCK".into()),
            },
            HookDecision::Patch {
                patches: vec![HookPatch::AppendMessage {
                    persistence: AppendPersistence::Persisted,
                    role: HookMessageRole::Developer,
                    content: "Enter modification stage".into(),
                }],
            },
            HookDecision::Suspend {
                request_id: "req-1".into(),
                prompt: "Approve layout?".into(),
                context: Some(json!({"page": 1})),
                timeout_ms: Some(30_000),
            },
            HookDecision::Terminate {
                reason: "quota exceeded".into(),
                code: Some("QUOTA_EXCEEDED".into()),
            },
            HookDecision::SideEffect {
                effect_kind: "audit_log".into(),
                payload: json!({"ok": true}),
                requires_persistence_evidence: true,
            },
        ];
        for decision in decisions {
            let decoded: HookDecision =
                serde_json::from_str(&serde_json::to_string(&decision).unwrap()).unwrap();
            assert_eq!(decoded, decision);
        }
    }

    #[test]
    fn validate_hook_patch_rejects_system_prompt_overwrite_in_merge_payload() {
        let snake = HookPatch::MergePayload {
            patch: json!({"system_prompt": "hijacked"}),
        };
        let err = validate_hook_patch(HookPoint::BeforeModelCall, &snake).unwrap_err();
        assert_eq!(err.code, "immutable_system_prompt_violation");

        let camel = HookPatch::MergePayload {
            patch: json!({"systemPrompt": "hijacked"}),
        };
        let err = validate_hook_patch(HookPoint::BeforeModelCall, &camel).unwrap_err();
        assert_eq!(err.code, "immutable_system_prompt_violation");
    }

    #[test]
    fn validate_hook_patch_enforces_point_scoped_variants() {
        let append = HookPatch::AppendMessage {
            persistence: AppendPersistence::Ephemeral,
            role: HookMessageRole::Developer,
            content: "hint".into(),
        };
        assert!(validate_hook_patch(HookPoint::BeforeModelCall, &append).is_ok());
        assert!(validate_hook_patch(HookPoint::AfterModelCall, &append).is_err());

        let replace = HookPatch::ReplaceToolOutput {
            output: "redacted".into(),
        };
        assert!(validate_hook_patch(HookPoint::AfterToolExec, &replace).is_ok());
        assert!(validate_hook_patch(HookPoint::BeforeToolExec, &replace).is_err());

        let wf = HookPatch::UpdateWorkflowState {
            patch: json!({"step": "review"}),
        };
        assert!(validate_hook_patch(HookPoint::AfterNode, &wf).is_ok());
        assert!(validate_hook_patch(HookPoint::BeforeModelCall, &wf).is_err());
    }
}
