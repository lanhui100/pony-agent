//! 宏级统一钩子调度器与 Patch 校验/应用器。
//!
//! 覆盖 5 个宏级切入点：`BeforeNode` / `AfterNode` / `BeforeRoute` / `OnSuspend` / `OnResume`。
//! 业务门禁（Gate）直接作为 `BeforeNode` 或 `AfterNode` Hook 返回 `Deny` / `Suspend` / `Terminate`。

use std::fmt;
use std::sync::Arc;

use pony_protocol::unified_hooks::{
    validate_hook_patch, HookDecision, HookError, HookEvent, HookExecutor, HookPatch, HookPoint,
};
use serde_json::Value;

use crate::error::WorkflowError;
use crate::state::WorkflowContext;

const MAX_PROTECTED_SCAN_DEPTH: usize = 32;

/// 宏级钩子链调度结果。
#[derive(Clone, Debug, PartialEq)]
pub enum MacroHookOutcome {
    Allowed {
        patches: Vec<HookPatch>,
    },
    Denied {
        hook_id: String,
        code: Option<String>,
        reason: String,
    },
    Suspended {
        hook_id: String,
        request_id: String,
        prompt: String,
        context: Option<Value>,
        timeout_ms: Option<u64>,
    },
    Terminated {
        hook_id: String,
        code: Option<String>,
        reason: String,
    },
}

/// 零重依赖的宏级钩子串行调度器，兼容所有实现 `pony_protocol::unified_hooks::HookExecutor` 的执行器。
#[derive(Default, Clone)]
pub struct MacroHookRunner {
    executors: Vec<Arc<dyn HookExecutor>>,
}

impl fmt::Debug for MacroHookRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacroHookRunner")
            .field("hook_count", &self.executors.len())
            .finish()
    }
}

impl MacroHookRunner {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, executor: Arc<dyn HookExecutor>) -> &mut Self {
        self.executors.push(executor);
        self
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.executors.is_empty()
    }

    pub async fn dispatch(&self, event: &HookEvent) -> Result<MacroHookOutcome, HookError> {
        let mut collected_patches = Vec::new();
        for executor in &self.executors {
            let points = executor.supported_points();
            if !points.is_empty() && !points.contains(&event.point) {
                continue;
            }
            let decision = executor.invoke(event).await?;
            match decision {
                HookDecision::Allow | HookDecision::Observe => {}
                HookDecision::SideEffect { .. } => {}
                HookDecision::Patch { patches } => {
                    for patch in patches {
                        validate_hook_patch(event.point, &patch)?;
                        collected_patches.push(patch);
                    }
                }
                HookDecision::Deny { reason, code } => {
                    return Ok(MacroHookOutcome::Denied {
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
                    return Ok(MacroHookOutcome::Suspended {
                        hook_id: executor.id().to_string(),
                        request_id,
                        prompt,
                        context,
                        timeout_ms,
                    });
                }
                HookDecision::Terminate { reason, code } => {
                    return Ok(MacroHookOutcome::Terminated {
                        hook_id: executor.id().to_string(),
                        code,
                        reason,
                    });
                }
            }
        }
        Ok(MacroHookOutcome::Allowed {
            patches: collected_patches,
        })
    }
}

/// 将已校验的宏级 Patch 应用到 `WorkflowContext` 与当前步骤 `payload`。
pub fn apply_macro_patches(
    point: HookPoint,
    patches: &[HookPatch],
    ctx: &mut WorkflowContext,
    payload: &mut Value,
) -> Result<(), WorkflowError> {
    for patch in patches {
        validate_hook_patch(point, patch)?;
        match patch {
            HookPatch::MergePayload { patch: delta } => {
                if let Some(forbidden) = contains_protected_key(delta, 0) {
                    return Err(WorkflowError::InvalidPatch {
                        reason: format!("MergePayload cannot touch protected key `{forbidden}`"),
                    });
                }
                deep_merge_json(payload, delta, 0)?;
            }
            HookPatch::SetEphemeral { key, value } => {
                ctx.ephemeral.insert(key.clone(), value.clone());
            }
            HookPatch::UpdateWorkflowState { patch: delta } => {
                if let Some(forbidden) = contains_protected_key(delta, 0) {
                    return Err(WorkflowError::InvalidPatch {
                        reason: format!(
                            "UpdateWorkflowState cannot touch protected key `{forbidden}`"
                        ),
                    });
                }
                deep_merge_json(&mut ctx.state.data, delta, 0)?;
            }
            HookPatch::AppendMessage { .. } | HookPatch::ReplaceToolOutput { .. } => {
                return Err(WorkflowError::InvalidPatch {
                    reason: format!("unsupported macro patch at {point:?}"),
                });
            }
        }
    }
    Ok(())
}

fn contains_protected_key(value: &Value, depth: usize) -> Option<&'static str> {
    if depth > MAX_PROTECTED_SCAN_DEPTH {
        return Some("max_depth_exceeded");
    }
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if k.eq_ignore_ascii_case("system_prompt")
                    || k.eq_ignore_ascii_case("systemprompt")
                {
                    return Some("system_prompt");
                }
                if let Some(found) = contains_protected_key(v, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items
            .iter()
            .find_map(|item| contains_protected_key(item, depth + 1)),
        _ => None,
    }
}

fn deep_merge_json(target: &mut Value, delta: &Value, depth: usize) -> Result<(), WorkflowError> {
    if depth > MAX_PROTECTED_SCAN_DEPTH {
        return Err(WorkflowError::InvalidPatch {
            reason: format!(
                "JSON patch exceeded maximum merge depth ({MAX_PROTECTED_SCAN_DEPTH})"
            ),
        });
    }
    match (target, delta) {
        (Value::Object(target_map), Value::Object(delta_map)) => {
            for (k, v) in delta_map {
                match target_map.get_mut(k) {
                    Some(existing) => deep_merge_json(existing, v, depth + 1)?,
                    None => {
                        target_map.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (slot, other) => {
            *slot = other.clone();
        }
    }
    Ok(())
}
