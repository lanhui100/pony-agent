//! 4 通道工具执行结果信封（Step 3）。
//!
//! 严格分离：
//! 1. `model_content`：仅此通道回传给 LLM 上下文窗口；
//! 2. `ui_artifacts`：前端卡片/预览/富媒体附件，绝不自动注入 LLM Prompt；
//! 3. `state_patch`：可选确定性状态变更补丁；
//! 4. `telemetry`：耗时、字节数、状态、租户/会话与并发模式遥测。

use pony_protocol::tool_types::{
    ToolExecutionStatus, ToolOutcome as ProtocolToolOutcome, ToolResult,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::scoped_registry::ToolConcurrencyMode;

/// 工具执行结果状态。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcomeStatus {
    #[default]
    Ok,
    Error,
    Cancelled,
}

/// 第 4 通道：工具执行遥测指标。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ToolTelemetry {
    pub tool_name: String,
    pub status: ToolOutcomeStatus,
    pub duration_ms: u64,
    pub model_bytes: usize,
    pub artifact_count: usize,
    pub has_state_patch: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency_mode: Option<ToolConcurrencyMode>,
}

/// 4 通道工具结果信封（对外也可按 `ToolOutcomeEnvelope` 别名引用，避免与旧 `pony_protocol::tool_types::ToolOutcome` 混淆）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ToolOutcomeEnvelope {
    pub model_content: Value,
    #[serde(default)]
    pub ui_artifacts: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_patch: Option<Value>,
    pub telemetry: ToolTelemetry,
}

impl ToolOutcomeEnvelope {
    #[must_use]
    pub fn text(tool_name: impl Into<String>, text: impl Into<String>) -> Self {
        let content = Value::String(text.into());
        Self::json(tool_name, content)
    }

    #[must_use]
    pub fn json(tool_name: impl Into<String>, model_content: Value) -> Self {
        let model_bytes = serde_json::to_vec(&model_content)
            .map(|b| b.len())
            .unwrap_or(0);
        Self {
            model_content,
            ui_artifacts: Vec::new(),
            state_patch: None,
            telemetry: ToolTelemetry {
                tool_name: tool_name.into(),
                status: ToolOutcomeStatus::Ok,
                duration_ms: 0,
                model_bytes,
                artifact_count: 0,
                has_state_patch: false,
                tenant_id: None,
                session_id: None,
                concurrency_mode: None,
            },
        }
    }

    #[must_use]
    pub fn error(
        tool_name: impl Into<String>,
        code: &str,
        message: impl Into<String>,
    ) -> Self {
        let msg = message.into();
        let body = json!({
            "ok": false,
            "error": {
                "code": code,
                "kind": code,
                "message": msg,
            }
        });
        let mut out = Self::json(tool_name, body);
        out.telemetry.status = ToolOutcomeStatus::Error;
        out
    }

    #[must_use]
    pub fn with_ui_artifact(mut self, artifact: Value) -> Self {
        self.ui_artifacts.push(artifact);
        self.telemetry.artifact_count = self.ui_artifacts.len();
        self
    }

    #[must_use]
    pub fn with_state_patch(mut self, patch: Value) -> Self {
        self.state_patch = Some(patch);
        self.telemetry.has_state_patch = true;
        self
    }

    #[must_use]
    pub fn with_duration_ms(mut self, duration_ms: u64) -> Self {
        self.telemetry.duration_ms = duration_ms;
        self
    }

    #[must_use]
    pub fn with_scope(
        mut self,
        tenant_id: Option<String>,
        session_id: Option<String>,
    ) -> Self {
        self.telemetry.tenant_id = tenant_id;
        self.telemetry.session_id = session_id;
        self
    }

    #[must_use]
    pub fn with_concurrency_mode(mut self, mode: ToolConcurrencyMode) -> Self {
        self.telemetry.concurrency_mode = Some(mode);
        self
    }

    /// 转换为旧版 `ToolResult`：严格仅透传 `model_content`，绝不泄漏 `ui_artifacts` 与 `state_patch`。
    #[must_use]
    pub fn into_legacy_result(self) -> ToolResult {
        let output = match self.model_content {
            Value::String(s) => s,
            other => serde_json::to_string(&other).unwrap_or_default(),
        };
        let status = match self.telemetry.status {
            ToolOutcomeStatus::Ok => "ok",
            ToolOutcomeStatus::Error => "error",
            ToolOutcomeStatus::Cancelled => "cancelled",
        };
        ToolResult {
            tool_name: self.telemetry.tool_name,
            status: status.to_string(),
            output,
            duration_ms: self.telemetry.duration_ms,
            images: Vec::new(),
        }
    }

    /// 转换为 `pony_protocol::tool_types::ToolOutcome`。
    #[must_use]
    pub fn into_protocol_outcome(self) -> ProtocolToolOutcome {
        let status = match self.telemetry.status {
            ToolOutcomeStatus::Ok => ToolExecutionStatus::Ok,
            ToolOutcomeStatus::Error => ToolExecutionStatus::Error,
            ToolOutcomeStatus::Cancelled => ToolExecutionStatus::Cancelled,
        };
        ProtocolToolOutcome {
            execution_status: status,
            control_outcome: None,
            result: Some(self.into_legacy_result()),
        }
    }
}
