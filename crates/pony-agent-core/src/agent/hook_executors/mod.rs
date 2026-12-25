//! 统一 Hook 执行器实现（InProcess / RemoteHttp / Subprocess）与链式调度器。
//!
//! 对齐 `pony_protocol::unified_hooks` 契约：
//! - 支持 7 微观 + 5 宏观共 12 个挂载点；
//! - 所有 `HookPatch` 经 `validate_hook_patch` 校验（强制 append-only，严禁改写不可变 `system_prompt`）；
//! - 遇到 `Deny` / `Suspend` / `Terminate` 立即短路返回。

pub mod in_process;
pub mod remote_http;
pub mod subprocess;

use std::fmt;
use std::sync::Arc;

use pony_protocol::unified_hooks::{
    validate_hook_patch, HookDecision, HookError, HookEvent, HookExecutor, HookPatch, HookPoint,
    HookTransport,
};
use serde_json::Value;

pub use in_process::InProcessHookExecutor;
pub use remote_http::RemoteHttpHookExecutor;
pub use subprocess::SubprocessHookExecutor;

/// 记录一条已产生的副作用指令（供宿主执行或校验持久化证据）。
#[derive(Debug, Clone, PartialEq)]
pub struct HookSideEffectRecord {
    pub hook_id: String,
    pub effect_kind: String,
    pub payload: Value,
    pub requires_persistence_evidence: bool,
}

/// 调度执行后的聚合结果。
#[derive(Debug, Clone, PartialEq)]
pub enum HookDispatchOutcome {
    /// 全部放行，附带按注册顺序聚合的已校验补丁与副作用记录。
    Allowed {
        patches: Vec<HookPatch>,
        side_effects: Vec<HookSideEffectRecord>,
    },
    /// 被某条 Hook 拒绝。
    Denied {
        hook_id: String,
        code: Option<String>,
        reason: String,
    },
    /// 被某条 Hook 挂起等待外部恢复。
    Suspended {
        hook_id: String,
        request_id: String,
        prompt: String,
        context: Option<Value>,
        timeout_ms: Option<u64>,
    },
    /// 被某条 Hook 终止。
    Terminated {
        hook_id: String,
        code: Option<String>,
        reason: String,
    },
}

/// 统一 Hook 调度器：按注册顺序串行执行匹配当前 `HookPoint` 的执行器并聚合合法补丁。
#[derive(Default, Clone)]
pub struct UnifiedHookDispatcher {
    executors: Vec<Arc<dyn HookExecutor>>,
}

impl fmt::Debug for UnifiedHookDispatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnifiedHookDispatcher")
            .field("hook_count", &self.executors.len())
            .finish()
    }
}

impl UnifiedHookDispatcher {
    #[must_use]
    pub fn new() -> Self {
        Self {
            executors: Vec::new(),
        }
    }

    pub fn register(&mut self, executor: Arc<dyn HookExecutor>) -> &mut Self {
        self.executors.push(executor);
        self
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.executors.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.executors.len()
    }

    /// 根据协议层的 `HookTransport` 构造外部传输执行器（`InProcess` 需通过 `InProcessHookExecutor` 直接注册）。
    pub fn build_external_executor(
        id: impl Into<String>,
        points: Vec<HookPoint>,
        transport: &HookTransport,
    ) -> Result<Arc<dyn HookExecutor>, HookError> {
        let id = id.into();
        match transport {
            HookTransport::InProcess => Err(HookError::non_retryable(
                "invalid_hook_transport",
                "InProcess transport must be registered via InProcessHookExecutor",
            )),
            HookTransport::RemoteHttp {
                endpoint,
                timeout_ms,
                headers,
            } => Ok(Arc::new(RemoteHttpHookExecutor::new(
                id,
                points,
                endpoint.clone(),
                headers.clone(),
                *timeout_ms,
            )?)),
            HookTransport::Subprocess {
                command,
                args,
                timeout_ms,
            } => Ok(Arc::new(SubprocessHookExecutor::new(
                id,
                points,
                command.clone(),
                args.clone(),
                *timeout_ms,
            ))),
        }
    }

    /// 依次调度所有支持 `event.point` 的 Hook。
    ///
    /// - 对每条 `Patch { patches }` 逐一调用 `validate_hook_patch` 校验；
    /// - 遇到 `Deny` / `Suspend` / `Terminate` 立即短路返回。
    pub async fn dispatch(&self, event: &HookEvent) -> Result<HookDispatchOutcome, HookError> {
        let point = event.point;
        let mut collected_patches = Vec::new();
        let mut side_effects = Vec::new();

        for executor in &self.executors {
            let supported = executor.supported_points();
            if !supported.is_empty() && !supported.contains(&point) {
                continue;
            }
            let decision = executor.invoke(event).await?;
            match decision {
                HookDecision::Observe | HookDecision::Allow => {}
                HookDecision::Patch { patches } => {
                    for patch in patches {
                        validate_hook_patch(point, &patch)?;
                        collected_patches.push(patch);
                    }
                }
                HookDecision::SideEffect {
                    effect_kind,
                    payload,
                    requires_persistence_evidence,
                } => {
                    side_effects.push(HookSideEffectRecord {
                        hook_id: executor.id().to_string(),
                        effect_kind,
                        payload,
                        requires_persistence_evidence,
                    });
                }
                HookDecision::Deny { reason, code } => {
                    return Ok(HookDispatchOutcome::Denied {
                        hook_id: executor.id().to_string(),
                        code,
                        reason,
                    });
                }
                HookDecision::Suspend {
                    request_id,
                    prompt,
                    context,
                    timeout_ms,
                } => {
                    return Ok(HookDispatchOutcome::Suspended {
                        hook_id: executor.id().to_string(),
                        request_id,
                        prompt,
                        context,
                        timeout_ms,
                    });
                }
                HookDecision::Terminate { reason, code } => {
                    return Ok(HookDispatchOutcome::Terminated {
                        hook_id: executor.id().to_string(),
                        code,
                        reason,
                    });
                }
            }
        }

        Ok(HookDispatchOutcome::Allowed {
            patches: collected_patches,
            side_effects,
        })
    }
}
