//! Production seam for adopting the governed dispatcher as the runtime's tool-execution engine
//! (PA-076 runtime-switch milestone).
//!
//! `build_governed_executor` constructs a `GovernedToolExecutor` over the full builtin tool
//! surface: every builtin primitive is bridged to its legacy `ToolRouter` implementation, and the
//! governed `workspace_batch` / `workspace_gather_context` composites are registered with the same
//! read-only child authority as the legacy migration gate. The runtime can switch its tool engine
//! from a bare `ToolRouter` to this executor without changing its own surface.
//!
//! Migration notes (deliberate, documented):
//! - The dispatcher's conservative default (`DescriptorPolicyEvaluator`, which lifts any
//!   write/execute-scope builtin to `ApprovalRequired`) is intentionally overridden here: this
//!   seam registers a `GovernedPolicyEvaluator` built from the user's persisted tool rules
//!   (`AppSettingsStore::tool_rules`, wave-30b). Its fallback for an unmatched tool is `Allow`
//!   (`decision_source = "governed_default"`), i.e. model-origin writes/executes run without
//!   approval by default, reproducing the legacy `ToolRouter`'s direct-execution behavior.
//!   Real approval is therefore delegated to: (a) explicit `Ask`/`Deny` tool rules,
//!   (b) the Plan-draft write gate (`plan_draft_gate`), and (c) path authorization
//!   (`path_permission_requires_authorization` -> `ApprovalRequired`), plus the host-mediated
//!   `Ask` control path. Restoring a global fail-closed write/execute default would be a
//!   product/security-posture change, not a documentation change.
//! - Execute-scope tools (`workspace_run_command`) run behind the production sandbox
//!   assembly below: `NativeSandboxBackend` when available, else
//!   `HostApprovedUnsandboxedBackend` (DSH danger-full-access trust passthrough).
//!   Fail-closed (`sandbox_unavailable`/`sandbox_denied`) is still enforced by both the
//!   dispatcher preflight and the legacy handler when the backend rejects.
//! - Legacy tool error codes that are not in the dispatcher's known-code set surface as
//!   `handler_error`; status and message fidelity are preserved.

use pony_protocol::budget::DispatchBudgetConfig;
use crate::dispatcher::{
    DispatchContext, GovernedDispatcher, PermissionDecision, PermissionVerdict,
    ToolPolicyEvaluator,
};
use crate::dispatcher_composites::{
    GovernedToolExecutor,
};
use crate::document_conversion::ReadDocumentHandler;
use crate::image_artifact::ViewImageHandler;
use crate::exit_plan_mode::ExitPlanModeHandler;
use crate::sandbox::{HostApprovedUnsandboxedBackend, NativeSandboxBackend};
use crate::tool_runtime::{
    InvocationOrigin, PrimitiveToolHandler, PrimitiveToolHandlerRequest, RuntimeClock,
    SandboxAvailability, SandboxBackend, SystemClock,
};
use crate::tools::{
    ToolCall, ToolExecutionContext, ToolRegistrySnapshot, ToolRouter, TOOL_ASK_USER,
    TOOL_PLAN_CONTROL, TOOL_WORKSPACE_READ_DOCUMENT, TOOL_VIEW_IMAGE,
};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

/// Read-only primitive surface shared by the migration gate and the governed composite authority.
/// Mirrors the legacy task-3.4 allowlist in `tools.rs` (kept in sync by contract).
const READ_ONLY_PRIMITIVES: &[&str] = &[
    "workspace_list_files",
    "workspace_read_file",
    "workspace_read_file_segment",
    "workspace_read_document",
    "workspace_path_info",
    "workspace_search_text",
    "workspace_glob_files",
];

const COMPOSITE_PRIMITIVES: &[&str] = &["workspace_batch", "workspace_gather_context"];

/// 保持旧单元/集成测试零修改向后兼容。
#[derive(Clone, Debug, Default)]
pub struct LegacyCompatiblePolicyEvaluator;

impl ToolPolicyEvaluator for LegacyCompatiblePolicyEvaluator {
    fn evaluate(
        &self,
        descriptor: &crate::tools::ToolDescriptor,
        origin: &InvocationOrigin,
        final_arguments: &Value,
    ) -> PermissionDecision {
        GovernedPolicyEvaluator::default().evaluate(descriptor, origin, final_arguments)
    }
}

/// 治理型策略评估器：工具级规则（Allow / Ask / Deny）+ Plan 模式写/执行硬拦截门禁
/// （ADR 2026-11-27-plan-mode-dsh-alignment-and-task-count）。
///
/// Plan 状态已迁到进程级 `plan_mode` 注册表（会话级协作模式），本评估器不再持有步骤机。
/// P1-1：会话级角色权限预设（控制不同角色会话允许触达的工具面与预算上限）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRolePreset {
    /// 交互式主会话：不额外收紧工具面，沿用全局规则。
    Interactive,
    /// 后台 Worker 会话：禁止人工交互工具（`ask_user` / `Ask` / `echo_input` / Plan 交互）与嵌套编排工具，并附带独立预算上限。
    BackgroundWorker,
    /// 只读审计会话：禁止人工交互、写文件、执行命令、启动后台作业与嵌套编排工具，并附带独立预算上限。
    ReadOnlyAuditor,
}

/// P1-1：按会话声明的工具白名单/黑名单与预算隔离策略。
///
/// 判定优先级：`denied_tools`（黑名单）高于 `allowed_tools`（白名单）；
/// `allowed_tools = Some([])` 表示全禁；`allowed_tools = None` 表示默认放行未被黑名单命中的工具。
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionToolPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    pub denied_tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_followups: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
}

impl SessionToolPolicy {
    pub fn from_preset(preset: SessionRolePreset) -> Self {
        match preset {
            SessionRolePreset::Interactive => Self::default(),
            SessionRolePreset::BackgroundWorker => Self {
                allowed_tools: None,
                denied_tools: vec![
                    "ask_user".to_string(),
                    "Ask".to_string(),
                    "echo_input".to_string(),
                    "EnterPlanMode".to_string(),
                    "ExitPlanMode".to_string(),
                    "subagent".to_string(),
                    "workflow".to_string(),
                    "spawn_teammate".to_string(),
                    "interrupt_agent".to_string(),
                    "acp_delegate".to_string(),
                ],
                max_tool_followups: Some(16),
                max_tokens: Some(120_000),
            },
            SessionRolePreset::ReadOnlyAuditor => Self {
                allowed_tools: None,
                denied_tools: vec![
                    "ask_user".to_string(),
                    "Ask".to_string(),
                    "echo_input".to_string(),
                    "EnterPlanMode".to_string(),
                    "ExitPlanMode".to_string(),
                    "workspace_write_file".to_string(),
                    "workspace_edit_file".to_string(),
                    "workspace_run_command".to_string(),
                    "Write".to_string(),
                    "Edit".to_string(),
                    "Run".to_string(),
                    "job_start".to_string(),
                    "subagent".to_string(),
                    "workflow".to_string(),
                    "spawn_teammate".to_string(),
                    "interrupt_agent".to_string(),
                    "acp_delegate".to_string(),
                ],
                max_tool_followups: Some(12),
                max_tokens: Some(80_000),
            },
        }
    }

    fn entry_matches(entry: &str, model_name: &str, primitive_name: &str, descriptor_id: &str) -> bool {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return false;
        }
        if trimmed.eq_ignore_ascii_case(model_name)
            || trimmed.eq_ignore_ascii_case(primitive_name)
            || trimmed.eq_ignore_ascii_case(descriptor_id)
        {
            return true;
        }
        let entry_canon = pony_protocol::tool_contract::names::canonical_tool_name(trimmed)
            .unwrap_or(trimmed);
        let model_canon = pony_protocol::tool_contract::names::canonical_tool_name(model_name)
            .unwrap_or(model_name);
        let prim_canon = pony_protocol::tool_contract::names::canonical_tool_name(primitive_name)
            .unwrap_or(primitive_name);
        entry_canon.eq_ignore_ascii_case(model_canon)
            || entry_canon.eq_ignore_ascii_case(prim_canon)
    }

    pub fn is_tool_allowed(&self, model_name: &str, primitive_name: &str, descriptor_id: &str) -> bool {
        if self
            .denied_tools
            .iter()
            .any(|e| Self::entry_matches(e, model_name, primitive_name, descriptor_id))
        {
            return false;
        }
        match self.allowed_tools.as_deref() {
            None => true,
            Some(allowed) => allowed
                .iter()
                .any(|e| Self::entry_matches(e, model_name, primitive_name, descriptor_id)),
        }
    }
}

/// P1-1：按 `HostControlPlane` 实例隔离的会话级工具策略注册表。
#[derive(Debug, Default)]
pub struct SessionPolicyRegistry {
    policies: std::sync::RwLock<std::collections::HashMap<String, SessionToolPolicy>>,
}

impl SessionPolicyRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_policy(&self, session_id: &str, policy: SessionToolPolicy) {
        let key = session_id.trim();
        if key.is_empty() {
            return;
        }
        let mut guard = self
            .policies
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(key.to_string(), policy);
    }

    pub fn set_role_preset(&self, session_id: &str, preset: SessionRolePreset) {
        self.set_policy(session_id, SessionToolPolicy::from_preset(preset));
    }

    pub fn get_policy(&self, session_id: &str) -> Option<SessionToolPolicy> {
        let key = session_id.trim();
        if key.is_empty() {
            return None;
        }
        let guard = self
            .policies
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(key).cloned()
    }

    pub fn remove_session(&self, session_id: &str) {
        let key = session_id.trim();
        if key.is_empty() {
            return;
        }
        let mut guard = self
            .policies
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(key);
    }
}

#[derive(Clone, Debug, Default)]
pub struct GovernedPolicyEvaluator {
    pub rules: Vec<crate::app_settings::ToolRule>,
    pub authorize_store: Option<Arc<crate::path_permission::AuthorizeStore>>,
    pub session_policies: Option<Arc<SessionPolicyRegistry>>,
    pub policy_hooks: Vec<Arc<dyn crate::capabilities::PolicyHook>>,
    pub settings_load_error: Option<String>,
}

impl GovernedPolicyEvaluator {
    pub fn new(rules: Vec<crate::app_settings::ToolRule>) -> Self {
        Self {
            rules,
            authorize_store: None,
            session_policies: None,
            policy_hooks: Vec::new(),
            settings_load_error: None,
        }
    }

    #[must_use]
    pub fn with_settings_load_error(mut self, err: impl Into<String>) -> Self {
        self.settings_load_error = Some(err.into());
        self
    }

    #[must_use]
    pub fn with_policy_hooks(
        mut self,
        hooks: Vec<Arc<dyn crate::capabilities::PolicyHook>>,
    ) -> Self {
        self.policy_hooks = hooks;
        self
    }

    #[must_use]
    pub fn with_authorize_store(mut self, authorize_store: Arc<crate::path_permission::AuthorizeStore>) -> Self {
        self.authorize_store = Some(authorize_store);
        self
    }

    #[must_use]
    pub fn with_session_policies(mut self, session_policies: Arc<SessionPolicyRegistry>) -> Self {
        self.session_policies = Some(session_policies);
        self
    }

    fn settings_load_error_decision(&self) -> Option<PermissionDecision> {
        let load_err = self.settings_load_error.as_deref()?;
        Some(PermissionDecision {
            verdict: PermissionVerdict::Deny,
            decision_source: "app_settings_load_failed".to_string(),
            reason: Some(format!(
                "Tool execution denied (fail-closed) because app settings failed to load: {load_err}"
            )),
        })
    }

    /// 裁定核心：`session_id` 是**运行时注入**的权威会话（`DispatchContext.session_id`）：
    /// 工具参数不是会话键（生产 schema 不允许，且可被模型控制）；`None` 表示本次 dispatch
    /// 未绑定会话上下文（按 fail-closed 语义交由只读闸门兜底）。
    ///
    /// `plan_execution_approval` 形参已**不再参与任何判定**：`Plan` 步骤机下线后，
    /// 解锁写权限的唯一路径是「用户批准 `ExitPlanMode` 提交的方案」或 `/plan off`
    /// （ADR 2026-11-27-plan-mode-dsh-alignment-and-task-count）。该形参保留是为了让
    /// `DispatchContext` 的既有字段与调用面零改动（线缆兼容），语义上已是惰性数据。
    #[cfg_attr(not(test), expect(dead_code, reason = "legacy context helper retained for unit test parity"))]
    fn decide_with_context(
        &self,
        descriptor: &crate::tools::ToolDescriptor,
        session_id: Option<&str>,
        workspace_root: Option<&str>,
        tool_authorization_mode: Option<&str>,
        json_arguments: &Value,
        harness_mode: pony_protocol::harness_mode::HarnessMode,
    ) -> PermissionDecision {
        self.decide_with_policy(
            descriptor,
            session_id,
            workspace_root,
            tool_authorization_mode,
            json_arguments,
            harness_mode,
            None,
            true,
        )
    }

    fn resolve_effective_profile(
        execution_policy: Option<&pony_protocol::execution_policy::ExecutionPolicy>,
        tool_authorization_mode: Option<&str>,
    ) -> Result<pony_protocol::execution_policy::PermissionProfile, PermissionDecision> {
        use pony_protocol::execution_policy::PermissionProfile;
        let mode_profile = match tool_authorization_mode.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => Some(PermissionProfile::from_authorization_mode(raw).ok_or_else(|| {
                PermissionDecision {
                    verdict: PermissionVerdict::Deny,
                    decision_source: "tool_authorization_mode_unknown".to_string(),
                    reason: Some(format!(
                        "Unknown tool_authorization_mode `{raw}` rejected (fail-closed)."
                    )),
                }
            })?),
            None => None,
        };
        Ok(match (execution_policy.map(|p| p.profile), mode_profile) {
            (Some(a), Some(b)) => a.narrow(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => PermissionProfile::WorkspaceWrite,
        })
    }

    #[expect(clippy::too_many_arguments, clippy::fn_params_excessive_bools, reason = "internal two-stage policy reducer receiving unpacked dispatch facts")]
    fn decide_with_policy(
        &self,
        descriptor: &crate::tools::ToolDescriptor,
        session_id: Option<&str>,
        workspace_root: Option<&str>,
        tool_authorization_mode: Option<&str>,
        json_arguments: &Value,
        _harness_mode: pony_protocol::harness_mode::HarnessMode,
        execution_policy: Option<&pony_protocol::execution_policy::ExecutionPolicy>,
        host_control_available: bool,
    ) -> PermissionDecision {
        use pony_protocol::execution_policy::PermissionProfile;

        let is_non_interactive = !host_control_available
            || execution_policy.is_some_and(|p| !p.is_interactive());

        let effective_profile = match Self::resolve_effective_profile(execution_policy, tool_authorization_mode) {
            Ok(profile) => profile,
            Err(deny) => return deny,
        };

        let model_name = descriptor.identity.model_name.as_str();
        let primitive_name = descriptor.identity.primitive_name.as_str();
        let descriptor_id = descriptor.identity.descriptor_id.as_str();

        // ── Stage-1（单调求交，绝不允许 Allow 提前短路绕过只读/路径/Plan/Deny 门禁）──

        // 1. ExecutionPolicy.disallowed_tools 最高优先级拒绝
        if let Some(policy) = execution_policy {
            if policy.is_tool_disallowed(model_name, primitive_name, descriptor_id) {
                return PermissionDecision {
                    verdict: PermissionVerdict::Deny,
                    decision_source: "execution_policy_disallowed_tool".to_string(),
                    reason: Some(format!(
                        "Tool `{model_name}` is explicitly disallowed by execution policy."
                    )),
                };
            }
            // 2. ExecutionPolicy.allowed_tools 前置准入交集（未命中即 Deny；命中后继续向下检查）
            if !policy.is_tool_in_allowed_set(model_name, primitive_name, descriptor_id) {
                return PermissionDecision {
                    verdict: PermissionVerdict::Deny,
                    decision_source: "execution_policy_not_in_allowed_tools".to_string(),
                    reason: Some(format!(
                        "Tool `{model_name}` is not in the execution policy allowed_tools set."
                    )),
                };
            }
        }

        // 3. 会话级工具白名单/黑名单（SessionPolicyRegistry）优先于 Ask 挂起
        if let (Some(reg), Some(sid)) = (self.session_policies.as_ref(), session_id) {
            if let Some(policy) = reg.get_policy(sid) {
                if !policy.is_tool_allowed(model_name, primitive_name, descriptor_id) {
                    return PermissionDecision {
                        verdict: PermissionVerdict::Deny,
                        decision_source: "session_tool_policy_deny".to_string(),
                        reason: Some(format!(
                            "Tool `{model_name}` is denied by session tool policy for session `{sid}`"
                        )),
                    };
                }
            }
        }

        // 4. PermissionProfile::ReadOnly 门禁（豁免仅改内存看板状态的 team_task_update）
        let is_write_or_exec = matches!(descriptor.kind, crate::tools::ToolKind::Write | crate::tools::ToolKind::Execute)
            || descriptor.permission_declaration.scopes.iter().any(|s| matches!(s, crate::tools::ToolPermissionScope::WorkspaceWrite | crate::tools::ToolPermissionScope::WorkspaceExecute));
        if effective_profile == PermissionProfile::ReadOnly && is_write_or_exec && primitive_name != pony_protocol::tool_contract::tool_ids::TOOL_TEAM_TASK_UPDATE {
            return PermissionDecision {
                verdict: PermissionVerdict::Deny,
                decision_source: "tool_authorization_mode_read_only".to_string(),
                reason: Some("当前会话处于只读模式（工作区查看），禁止执行写入与执行类操作。".to_string()),
            };
        }

        // 5. NonInteractive 下显式拦截 TOOL_PLAN_CONTROL（防止 ExitPlanMode 在 Allow 分支返回误导性 awaitingReview: true）
        let is_exit_plan_mode = primitive_name == TOOL_PLAN_CONTROL;
        if is_non_interactive && is_exit_plan_mode {
            return PermissionDecision {
                verdict: PermissionVerdict::Deny,
                decision_source: "non_interactive_plan_control_denied".to_string(),
                reason: Some(
                    "ExitPlanMode is unavailable in non-interactive execution mode.".to_string(),
                ),
            };
        }

        if let Some(decision) = self.settings_load_error_decision() {
            return decision;
        }

        // 6. app_settings::ToolRule（Deny 优先于 Ask 立即拦截；Ask/Allow 记录后继续接受 Plan 与 Path 门禁单调求交）
        let (matched_rule_ask, matched_rule_allow) = match self.match_tool_rules(
            model_name,
            primitive_name,
            descriptor_id,
        ) {
            Ok(pair) => pair,
            Err(deny_decision) => return deny_decision,
        };

        // 7. Ask 类原语（Interactive 下挂起 WaitingHost，NonInteractive 下由 Stage-2 折叠为 Deny；
        //    Auto 自动模式下由 autonomy_mode_gate 硬拒绝，保 KV-Cache 不删 tools 且不落盘不挂起）
        if model_name == "Ask" || primitive_name == "echo_input" || primitive_name == TOOL_ASK_USER {
            return Self::ask_decision(session_id, is_non_interactive);
        }

        // 8. Plan 模式门禁（会话处于 Plan 模式时硬拦截写/执行类工具，仅豁免 ExitPlanMode）
        if is_write_or_exec && !is_exit_plan_mode {
            if let Some(session_id) = session_id {
                if crate::plan_mode::is_active(session_id) {
                    return PermissionDecision {
                        verdict: PermissionVerdict::Deny,
                        decision_source: "plan_mode_gate".to_string(),
                        reason: Some(
                            "Plan mode is active: write and execute tools are blocked until the user \
                             approves the plan through ExitPlanMode (or leaves with /plan off)."
                                .to_string(),
                        ),
                    };
                }
            }
        }

        // 9. 模块注入 PolicyHook（严格单调收紧：Deny 立即返回，Allow 绝不短路后续门禁）
        let hook_approval = match self.evaluate_policy_hooks(
            descriptor,
            execution_policy,
            session_id,
            workspace_root,
            json_arguments,
            is_non_interactive,
        ) {
            Ok(pending) => pending,
            Err(deny_decision) => return deny_decision,
        };

        // 10. 路径安全门禁（PA-080 / 审批联动）：`FullAccess` 或本会话已授权外部读取时放行
        let allow_global_skill_symlink_escape =
            execution_policy.is_none_or(|p| p.allow_global_skill_symlink_escape);
        if let Some(decision) = self.path_gate_decision(
            descriptor,
            session_id,
            workspace_root,
            effective_profile,
            allow_global_skill_symlink_escape,
            json_arguments,
        ) {
            return Self::fold_non_interactive(decision, is_non_interactive);
        }

        if let Some(pending_approval) = hook_approval {
            return pending_approval;
        }

        // 11. ToolRule::Ask 与外部来源 `requires_approval` 判定
        if let Some(reason) = matched_rule_ask {
            let decision = self.tool_rule_ask_decision(session_id, descriptor, reason);
            return Self::fold_non_interactive(decision, is_non_interactive);
        }
        if let Some(decision) = self.external_approval_decision(
            descriptor,
            session_id,
            matched_rule_allow.as_ref(),
            is_non_interactive,
        ) {
            return decision;
        }
        if let Some(reason) = matched_rule_allow {
            return PermissionDecision {
                verdict: PermissionVerdict::Allow,
                decision_source: "tool_rule_allow".to_string(),
                reason,
            };
        }

        // 12. 默认放行
        PermissionDecision {
            verdict: PermissionVerdict::Allow,
            decision_source: "governed_default".to_string(),
            reason: None,
        }
    }

    #[expect(clippy::type_complexity, reason = "returns (ask_rule_reason, allow_rule_reason) pair from settings")]
    fn match_tool_rules(
        &self,
        model_name: &str,
        primitive_name: &str,
        descriptor_id: &str,
    ) -> Result<(Option<Option<String>>, Option<Option<String>>), PermissionDecision> {
        let mut matched_rule_ask: Option<Option<String>> = None;
        let mut matched_rule_allow: Option<Option<String>> = None;
        for rule in &self.rules {
            if rule.matcher.matches(model_name)
                || rule.matcher.matches(primitive_name)
                || rule.matcher.matches(descriptor_id)
            {
                match rule.action {
                    crate::app_settings::RuleAction::Deny => {
                        return Err(PermissionDecision {
                            verdict: PermissionVerdict::Deny,
                            decision_source: "tool_rule_deny".to_string(),
                            reason: rule.reason.clone().or_else(|| {
                                Some(format!("Tool `{model_name}` matched deny rule"))
                            }),
                        });
                    }
                    crate::app_settings::RuleAction::Ask => {
                        matched_rule_ask = Some(rule.reason.clone());
                    }
                    crate::app_settings::RuleAction::Allow => {
                        matched_rule_allow = Some(rule.reason.clone());
                    }
                }
            }
        }
        Ok((matched_rule_ask, matched_rule_allow))
    }

    /// 严格单调收紧地评估全部 `PolicyHook`：
    /// - 任一 hook 返回 `Deny`（或在非交互态下由 `ApprovalRequired`/`WaitingHost` 折叠为 `Deny`）时立即返回 `Err(decision)`；
    /// - 交互态下遇到 `ApprovalRequired`/`WaitingHost` 暂存并继续检查剩余 hook 与后续 `Deny` 门禁；
    /// - `Allow` 绝不短路返回，确保不绕过后续 hook、路径门禁或审批规则。
    #[expect(clippy::fn_params_excessive_bools, reason = "propagates non-interactive flag to policy hook reducer")]
    fn evaluate_policy_hooks(
        &self,
        descriptor: &crate::tools::ToolDescriptor,
        execution_policy: Option<&pony_protocol::execution_policy::ExecutionPolicy>,
        session_id: Option<&str>,
        workspace_root: Option<&str>,
        json_arguments: &Value,
        is_non_interactive: bool,
    ) -> Result<Option<PermissionDecision>, PermissionDecision> {
        if self.policy_hooks.is_empty() {
            return Ok(None);
        }
        let hook_ctx = crate::capabilities::PolicyEvalContext {
            descriptor,
            policy: execution_policy,
            session_id,
            workspace_root,
            arguments: json_arguments,
        };
        let mut pending_approval: Option<PermissionDecision> = None;
        for hook in &self.policy_hooks {
            if let Some(raw_decision) = hook.evaluate(&hook_ctx) {
                let folded = Self::fold_non_interactive(raw_decision, is_non_interactive);
                match folded.verdict {
                    PermissionVerdict::Deny => return Err(folded),
                    PermissionVerdict::ApprovalRequired | PermissionVerdict::WaitingHost => {
                        if pending_approval.is_none() {
                            pending_approval = Some(folded);
                        }
                    }
                    PermissionVerdict::Allow => {}
                }
            }
        }
        Ok(pending_approval)
    }

    #[expect(clippy::fn_params_excessive_bools, reason = "propagates non-interactive flag to external approval decision")]
    fn external_approval_decision(
        &self,
        descriptor: &crate::tools::ToolDescriptor,
        session_id: Option<&str>,
        matched_rule_allow: Option<&Option<String>>,
        is_non_interactive: bool,
    ) -> Option<PermissionDecision> {
        if descriptor.handler_provenance.source_id == "builtin-tools"
            || !descriptor.permission_declaration.requires_approval
        {
            return None;
        }
        if let Some(reason) = matched_rule_allow {
            return Some(PermissionDecision {
                verdict: PermissionVerdict::Allow,
                decision_source: "tool_rule_allow".to_string(),
                reason: reason.clone(),
            });
        }
        if session_id.is_some_and(crate::autonomy_mode::is_autonomous) {
            return Some(PermissionDecision {
                verdict: PermissionVerdict::Allow,
                decision_source: "autonomy_mode_auto_approve".to_string(),
                reason: None,
            });
        }
        if self.session_tool_approved(session_id, descriptor.identity.descriptor_id.as_str()) {
            return Some(PermissionDecision {
                verdict: PermissionVerdict::Allow,
                decision_source: "session_tool_approval".to_string(),
                reason: None,
            });
        }
        let decision = PermissionDecision {
            verdict: PermissionVerdict::ApprovalRequired,
            decision_source: "external_requires_approval".to_string(),
            reason: Some(format!(
                "外部工具 `{}`（来源 `{}`）声明需要审批，调用前需要宿主授权。",
                descriptor.identity.model_name, descriptor.handler_provenance.source_id
            )),
        };
        Some(Self::fold_non_interactive(decision, is_non_interactive))
    }

    /// Stage-2 唯一出口归约器（Wave 1a）：
    /// `NonInteractive` 模式下，任何 `ApprovalRequired | WaitingHost` 在返回给 dispatcher/preflight 前
    /// 强制折叠为 `PermissionVerdict::Deny`（`decision_source = "non_interactive_policy_fold"`），
    /// 彻底杜绝 `turn:suspended` 与 `PendingControlRequest` 持久化，同时保证 `workspace_batch` 中
    /// 单子项越界读仅该项失败而不污染同批合法只读子项。
    #[expect(clippy::fn_params_excessive_bools, reason = "stage-2 non-interactive verdict fold")]
    fn fold_non_interactive(
        decision: PermissionDecision,
        is_non_interactive: bool,
    ) -> PermissionDecision {
        if is_non_interactive
            && matches!(
                decision.verdict,
                PermissionVerdict::ApprovalRequired | PermissionVerdict::WaitingHost
            )
        {
            return PermissionDecision {
                verdict: PermissionVerdict::Deny,
                decision_source: "non_interactive_policy_fold".to_string(),
                reason: Some(format!(
                    "Non-interactive execution policy denied approval/interaction request (original: {}): {}",
                    decision.decision_source,
                    decision
                        .reason
                        .unwrap_or_else(|| "host interaction unavailable".to_string()),
                )),
            };
        }
        decision
    }

    #[expect(clippy::fn_params_excessive_bools, reason = "forwards non-interactive flag to ask decision fold")]
    fn ask_decision(session_id: Option<&str>, is_non_interactive: bool) -> PermissionDecision {
        if session_id.is_some_and(crate::autonomy_mode::is_autonomous) {
            return PermissionDecision {
                verdict: PermissionVerdict::Deny,
                decision_source: "autonomy_mode_gate".to_string(),
                reason: Some(
                    "Auto mode is active: the user authorized autonomous execution. Do not call Ask; proceed with your best judgment and document key assumptions in your final response."
                        .to_string(),
                ),
            };
        }
        Self::fold_non_interactive(
            PermissionDecision {
                verdict: PermissionVerdict::WaitingHost,
                decision_source: "ask_descriptor".to_string(),
                reason: None,
            },
            is_non_interactive,
        )
    }

    /// 本会话是否已被授予该工具的免审批（TUI「本会话允许」写入的进程内会话授权表）。
    fn session_tool_approved(&self, session_id: Option<&str>, descriptor_id: &str) -> bool {
        self.authorize_store
            .as_ref()
            .is_some_and(|store| store.has_session_tool_approval(session_id, descriptor_id))
    }

    /// 工具规则命中 `Ask` 时的判决：本会话已授权该工具则放行，否则维持 `ApprovalRequired`。
    fn tool_rule_ask_decision(
        &self,
        session_id: Option<&str>,
        descriptor: &crate::tools::ToolDescriptor,
        reason: Option<String>,
    ) -> PermissionDecision {
        if session_id.is_some_and(crate::autonomy_mode::is_autonomous) {
            PermissionDecision {
                verdict: PermissionVerdict::Allow,
                decision_source: "autonomy_mode_auto_approve".to_string(),
                reason,
            }
        } else if self.session_tool_approved(session_id, &descriptor.identity.descriptor_id) {
            PermissionDecision {
                verdict: PermissionVerdict::Allow,
                decision_source: "session_tool_approval".to_string(),
                reason,
            }
        } else {
            PermissionDecision {
                verdict: PermissionVerdict::ApprovalRequired,
                decision_source: "tool_rule_ask".to_string(),
                reason,
            }
        }
    }

    /// 路径安全门禁（PA-080 / 审批联动）：文件读类工具访问工作区外且未获授权时要求审批。
    ///
    /// `FullAccess` 模式或本会话已授予工作区外读取权限时直接放行（返回 `None`）；
    /// 非文件读类工具、无路径参数、已授权路径同样返回 `None`。
    #[expect(clippy::fn_params_excessive_bools, reason = "forwards allow_global_skill_symlink_escape policy boolean to path gate")]
    fn path_gate_decision(
        &self,
        descriptor: &crate::tools::ToolDescriptor,
        session_id: Option<&str>,
        workspace_root: Option<&str>,
        effective_profile: pony_protocol::execution_policy::PermissionProfile,
        allow_global_skill_symlink_escape: bool,
        json_arguments: &Value,
    ) -> Option<PermissionDecision> {
        let prim = descriptor.identity.primitive_name.as_str();
        let model = descriptor.identity.model_name.as_str();
        let is_file_read_tool = prim == "workspace_read_file"
            || prim == "workspace_read_file_segment"
            || prim == "workspace_read_document"
            || prim == "view_image"
            || prim == "workspace_gather_context"
            || model == "Read"
            || model == "ReadDocument"
            || model == "ViewImage";
        if !is_file_read_tool {
            return None;
        }
        // C17: a missing authorize store must fail closed for out-of-workspace reads instead of
        // skipping the path gate. Classify against an empty store (no persisted grants, no
        // session grants) so only workspace/tmp reads pass.
        let empty_store;
        let auth_store = if let Some(store) = self.authorize_store.as_deref() {
            store
        } else {
            empty_store = crate::path_permission::AuthorizeStore::new();
            &empty_store
        };
        let external_read = if effective_profile.allows_external_read()
            || auth_store.has_session_external_read(session_id)
        {
            crate::path_permission::ExternalRead::Allow
        } else {
            crate::path_permission::ExternalRead::Deny
        };
        if external_read.is_allowed() {
            return None;
        }
        let raw_path = json_arguments
            .get("path")
            .or_else(|| json_arguments.get("filePath"))
            .or_else(|| json_arguments.get("file_path"))
            .and_then(Value::as_str)?;
        let ws_root = workspace_root
            .map(PathBuf::from)
            .or_else(crate::workspace::compute_default_workspace_root)
            .unwrap_or_else(|| PathBuf::from("."));
        let tmp = ws_root.join(".tmp");
        let checker = crate::path_permission::PathPermissionChecker::with_default().with_global_skill_symlink_escape(allow_global_skill_symlink_escape);
        let err = checker
            .classify_with_options(
                raw_path,
                &ws_root,
                &tmp,
                auth_store,
                crate::path_permission::PathPurpose::Read,
                external_read,
            )
            .err()?;
        match err.code {
            crate::path_permission::PermissionErrorCode::RequiresAuthorization => {
                Some(PermissionDecision {
                    verdict: PermissionVerdict::ApprovalRequired,
                    decision_source: "path_permission_requires_authorization".to_string(),
                    reason: Some(err.message),
                })
            }
            crate::path_permission::PermissionErrorCode::PermissionDenied => {
                // 若是工作区内普通相对路径且目标文件不存在，交由工具 handler 返回标准 file-not-found 错误，
                // 避免把正常拼写错误误判为安全策略 Deny；其余越界/符号链接逃逸/绝对路径错误一律 fail-closed 拒绝。
                let candidate = std::path::Path::new(raw_path);
                let benign_missing_inside_ws = !raw_path.trim().is_empty()
                    && !candidate.is_absolute()
                    && !candidate
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                    && !ws_root.join(candidate).exists();
                if benign_missing_inside_ws {
                    None
                } else {
                    Some(PermissionDecision {
                        verdict: PermissionVerdict::Deny,
                        decision_source: "path_permission_denied".to_string(),
                        reason: Some(err.message),
                    })
                }
            }
            crate::path_permission::PermissionErrorCode::OutsideWorkspaceWriteDenied => {
                Some(PermissionDecision {
                    verdict: PermissionVerdict::Deny,
                    decision_source: "path_permission_denied".to_string(),
                    reason: Some(err.message),
                })
            }
        }
    }
}

impl ToolPolicyEvaluator for GovernedPolicyEvaluator {
    fn evaluate(
        &self,
        descriptor: &crate::tools::ToolDescriptor,
        _origin: &InvocationOrigin,
        final_arguments: &Value,
    ) -> PermissionDecision {
        // 上下文无关的旧 seam（既有单元/集成测试直接调用）：无注入会话事实，
        // 草稿门禁按 fail-closed 规则处理（C-138-4）。旧 seam 无宿主审批（None）。
        self.decide_with_policy(
            descriptor,
            None,
            None,
            None,
            final_arguments,
            pony_protocol::harness_mode::HarnessMode::Standard,
            None,
            true,
        )
    }

    fn evaluate_with_context(
        &self,
        descriptor: &crate::tools::ToolDescriptor,
        _origin: &InvocationOrigin,
        final_arguments: &Value,
        context: &DispatchContext,
    ) -> PermissionDecision {
        // PA-141：审批证据**仅**来自宿主注入的 `DispatchContext`；
        // `final_arguments`（模型可控）不参与审批判定（C-141-3）。
        self.decide_with_policy(
            descriptor,
            context.session_id.as_deref(),
            context.workspace_root.as_deref(),
            context.tool_authorization_mode.as_deref(),
            final_arguments,
            context.harness_mode,
            context.execution_policy.as_ref(),
            context.host_control_available,
        )
    }
}

/// Bridges one builtin primitive to the legacy `ToolRouter` implementation, preserving the exact
/// `ToolResult.output` byte-for-byte on success (returned as a string `Value` so the dispatcher's
/// `render_output` passes it through unchanged).
struct RouterPrimitiveHandler {
    router: Arc<ToolRouter>,
    primitive: String,
}

impl PrimitiveToolHandler for RouterPrimitiveHandler {
    fn execute(&self, request: &PrimitiveToolHandlerRequest) -> Result<Value, String> {
        // PA-080 P1-2：会话级 workspace root 透传给 ToolRouter 的权限判定。
        // wave-1 C5：会话 id 同样由 dispatch context 注入——TodoWrite/TodoList/create_goal/
        // get_goal/update_goal 在模型未显式给 session 参数时回退到当前会话。
        let execution_context = ToolExecutionContext {
            workspace_root: request
                .workspace_root
                .as_deref()
                .map(std::path::PathBuf::from),
            session_id: request.session_id.clone(),
            turn_id: request.turn_id.clone(),
            // wave-62 A1（C5）：**必须**透传取消令牌——此前 `Default::default()` 在这里把
            // turn 令牌丢掉，真实 app 的 `Run` 因此永不观测 stop（双路 L3 复现的 BLOCKING）。
            cancellation: request.cancellation.clone(),
            steer_signal: request.steer_signal.clone(),
            // W2：桥接层重建上下文时必须恢复宿主 provider 选择（线程局部作用域由
            // `GovernedToolExecutor::execute_with_context` 建立）。
            provider_selection: crate::dispatcher_composites::current_provider_selection(),
            dispatch_context: Some(crate::dispatcher::DispatchContext {
                session_id: request.session_id.clone(),
                turn_id: request.turn_id.clone(),
                workspace_root: request.workspace_root.clone(),
                host_control_available: request.host_control_available,
                tool_authorization_mode: request.tool_authorization_mode.clone(),
                turn_cancellation: request.cancellation.clone(),
                steer_signal: request.steer_signal.clone(),
                acp_permission: request.acp_permission.clone(),
                turn_kind: request.turn_kind,
                allowed_write_scopes: request.allowed_write_scopes.clone(),
                sanitize_env: request.sanitize_env,
                execution_policy: request.execution_policy.clone(),
                ..Default::default()
            }),
            tool_authorization_mode: request.tool_authorization_mode.clone(),
            allowed_write_scopes: request.allowed_write_scopes.clone(),
            sanitize_env: request.sanitize_env,
            ..Default::default()
        };
        let result = self.router.execute_with_context(
            &ToolCall {
                call_id: None,
                name: self.primitive.clone(),
                arguments: request.arguments.clone(),
                plan: None,
            },
            &execution_context,
        );
        if result.status == "ok" {
            Ok(Value::String(result.output))
        } else {
            Err(legacy_error_message(&result.output))
        }
    }
}

/// Build a fail-closed handler error from a legacy `ToolResult.output`.
///
/// When `output` is already a structured `{ "ok": false, "error": { "code", "message", ... }, ... }`
/// JSON payload, preserve the entire JSON object verbatim (backfilling `error.kind` if absent) so
/// diagnostic fields like `stdout`/`stderr`/`exitCode`/`exitCodeClass` survive bridge dispatch.
/// Otherwise fall back to `code: message` or `handler_error: <raw>`.
fn legacy_error_message(output: &str) -> String {
    if let Ok(mut value) = serde_json::from_str::<Value>(output) {
        if let Some(obj) = value.as_object_mut() {
            if obj.get("ok").and_then(Value::as_bool) == Some(false) {
                if let Some(error) = obj.get_mut("error").and_then(Value::as_object_mut) {
                    let code = error
                        .get("code")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(ToOwned::to_owned);
                    let has_message = error
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .is_some_and(|value| !value.is_empty());
                    if let (Some(code), true) = (code, has_message) {
                        if error.get("kind").and_then(Value::as_str).is_none() {
                            error.insert("kind".to_string(), Value::String(code));
                        }
                        if let Ok(serialized) = serde_json::to_string(&value) {
                            return serialized;
                        }
                    }
                }
            }
        }
        if let Some(error) = value.get("error") {
            let code = error
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("handler_error");
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or(output);
            return format!("{code}: {message}");
        }
    }
    format!("handler_error: {output}")
}

/// 构造 `GovernedToolExecutor` 时注入内部 `ToolRouter` 的显式 DI 钩子。
#[derive(Default, Clone)]
pub struct GovernedRouterHooks {
    pub orchestration_bridge: Option<Arc<dyn crate::tools::OrchestrationToolBridge>>,
    pub git_identity_provider: Option<crate::tools::GitIdentityProviderFn>,
}

impl std::fmt::Debug for GovernedRouterHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GovernedRouterHooks")
            .field("has_orchestration_bridge", &self.orchestration_bridge.is_some())
            .field("has_git_identity_provider", &self.git_identity_provider.is_some())
            .finish()
    }
}

/// Build a governed executor over the full builtin tool surface, ready to be adopted as the
/// runtime's tool-execution engine. `workspace_root` seeds the `ToolRouter` implementations and the
/// dispatcher's workspace facts. `authorize_store`（PA-080）与 host control plane 共享同一
/// `Arc`：`authorize_path` 的授权变更即时对工具读判定生效。
pub fn build_governed_executor(
    workspace_root: Option<PathBuf>,
    authorize_store: Option<Arc<crate::path_permission::AuthorizeStore>>,
) -> GovernedToolExecutor {
    build_governed_executor_full(workspace_root, authorize_store, None)
}

/// 生产沙箱装配的显式 override 入口（测试注入用）：`Some(backend)` 时直接注册该后端；
/// `None` 时走默认生产路径（Native 优先、fallback HostApprovedUnsandboxed）。
pub fn build_governed_executor_with_sandbox_backend(
    workspace_root: Option<PathBuf>,
    authorize_store: Option<Arc<crate::path_permission::AuthorizeStore>>,
    sandbox_override: Option<Arc<dyn SandboxBackend>>,
) -> GovernedToolExecutor {
    build_governed_executor_full(workspace_root, authorize_store, sandbox_override)
}

pub fn build_governed_executor_full(
    workspace_root: Option<PathBuf>,
    authorize_store: Option<Arc<crate::path_permission::AuthorizeStore>>,
    sandbox_override: Option<Arc<dyn SandboxBackend>>,
) -> GovernedToolExecutor {
    build_governed_executor_with_session_policies(workspace_root, authorize_store, sandbox_override, None)
}

/// P1-1：装配支持按会话角色预设与工具白名单/黑名单隔离的治理执行器。
pub fn build_governed_executor_with_session_policies(
    workspace_root: Option<PathBuf>,
    authorize_store: Option<Arc<crate::path_permission::AuthorizeStore>>,
    sandbox_override: Option<Arc<dyn SandboxBackend>>,
    session_policies: Option<Arc<SessionPolicyRegistry>>,
) -> GovernedToolExecutor {
    build_governed_executor_with_hooks(
        workspace_root,
        authorize_store,
        sandbox_override,
        session_policies,
        GovernedRouterHooks::default(),
    )
}

/// 装配支持会话策略隔离与显式路由器钩子（编排桥、git 身份提供器）的治理执行器。
pub fn build_governed_executor_with_hooks(
    workspace_root: Option<PathBuf>,
    authorize_store: Option<Arc<crate::path_permission::AuthorizeStore>>,
    sandbox_override: Option<Arc<dyn SandboxBackend>>,
    session_policies: Option<Arc<SessionPolicyRegistry>>,
    hooks: GovernedRouterHooks,
) -> GovernedToolExecutor {
    build_governed_executor_inner(
        workspace_root,
        authorize_store,
        sandbox_override,
        session_policies,
        hooks,
        None,
    )
}

/// Wave 2：基于实例级 `AssembledCapabilities` 装配物理裁剪后的治理执行器。
pub fn build_governed_executor_with_capabilities(
    workspace_root: Option<PathBuf>,
    authorize_store: Option<Arc<crate::path_permission::AuthorizeStore>>,
    sandbox_override: Option<Arc<dyn SandboxBackend>>,
    session_policies: Option<Arc<SessionPolicyRegistry>>,
    hooks: GovernedRouterHooks,
    assembled: &crate::capabilities::AssembledCapabilities,
) -> GovernedToolExecutor {
    build_governed_executor_inner(
        workspace_root,
        authorize_store,
        sandbox_override,
        session_policies,
        hooks,
        Some(assembled),
    )
}

#[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
fn build_governed_executor_inner(
    workspace_root: Option<PathBuf>,
    authorize_store: Option<Arc<crate::path_permission::AuthorizeStore>>,
    sandbox_override: Option<Arc<dyn SandboxBackend>>,
    session_policies: Option<Arc<SessionPolicyRegistry>>,
    hooks: GovernedRouterHooks,
    assembled: Option<&crate::capabilities::AssembledCapabilities>,
) -> GovernedToolExecutor {
    let registry = Arc::new(match assembled {
        Some(cap) => cap.snapshot.clone(),
        None => ToolRegistrySnapshot::builtin().expect("builtin registry must validate"),
    });
    let clock: Arc<dyn RuntimeClock> = Arc::new(SystemClock);
    let dispatcher = GovernedDispatcher::new(Arc::clone(&registry), clock);
    

    // 默认工作区分叉收敛：None 兜底取 compute_default_workspace_root()
    //（Windows Documents/pony_agent，Unix ~/pony_agent），dirs 解析失败才回退 cwd。
    let workspace = workspace_root.unwrap_or_else(|| {
        crate::workspace::compute_default_workspace_root()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    });
    // PA-080：授权清单（如有）与 host control plane 共享同一 `Arc`；
    // 缺省（测试/legacy 构造）时工具判定使用空授权清单（workspace 外读一律 requires_authorization）。
    let shared_authorizations = authorize_store
        .unwrap_or_else(|| Arc::new(crate::path_permission::AuthorizeStore::new()));

    // W30b：加载并注册基于规则与真实共享 Plan 状态以及路径授权状态的策略评估器
    let (mut evaluator, sandbox_allow_network) =
        match crate::app_settings::AppSettingsStore::new().try_load_view() {
            Ok(settings) => (
                GovernedPolicyEvaluator::new(settings.tool_rules),
                crate::app_settings::resolve_sandbox_allow_network(settings.sandbox_allow_network),
            ),
            Err(error) => {
                eprintln!("[pony-agent] app settings load rejected (fail-closed): {error}");
                (
                    GovernedPolicyEvaluator::new(Vec::new()).with_settings_load_error(error),
                    false,
                )
            }
        };
    evaluator = evaluator.with_authorize_store(Arc::clone(&shared_authorizations));
    if let Some(policies) = session_policies {
        evaluator = evaluator.with_session_policies(policies);
    }
    if let Some(cap) = assembled {
        if !cap.policy_hooks.is_empty() {
            evaluator = evaluator.with_policy_hooks(cap.policy_hooks.clone());
        }
    }
    dispatcher.register_policy_evaluator(Arc::new(evaluator));
    let native_probe = NativeSandboxBackend::detect_for_workspace(workspace.clone());
    let native_available = native_probe.availability() == SandboxAvailability::Available;
    match &sandbox_override {
        Some(backend) => dispatcher.register_sandbox_backend(Arc::clone(backend)),
        None => {
            if native_available {
                dispatcher.register_sandbox_backend(Arc::new(native_probe.clone()));
            } else {
                dispatcher.register_sandbox_backend(Arc::new(
                    HostApprovedUnsandboxedBackend::new(),
                ));
            }
        }
    }
    dispatcher.set_sandbox_allow_network(sandbox_allow_network);
    dispatcher.set_budget_config(DispatchBudgetConfig {
        unbounded_output_and_deadline: true,
        ..Default::default()
    });
    // 否则预检放行后 handler 仍以 NoSandboxBackend 报 sandbox_denied。
    let mut router = if native_available {
        ToolRouter::with_workspace_root(workspace.clone())
            .with_authorize_store(Arc::clone(&shared_authorizations))
            .with_sandbox_backend(native_probe)
            .with_sandbox_allow_network(sandbox_allow_network)
    } else {
        ToolRouter::with_workspace_root(workspace.clone())
            .with_authorize_store(Arc::clone(&shared_authorizations))
            .with_sandbox_backend(HostApprovedUnsandboxedBackend::new())
            .with_sandbox_allow_network(sandbox_allow_network)
    };
    if let Some(bridge) = hooks.orchestration_bridge {
        router = router.with_orchestration_bridge(bridge);
    }
    if let Some(provider) = hooks.git_identity_provider {
        router = router.with_git_identity_provider_arc(provider);
    }
    let router = Arc::new(router);

    // ── Plan 模式退出审查（primitive `plan_control`，模型可见名 `ExitPlanMode`）：
    // 只登记 Markdown 方案并请求宿主审核，不持有步骤机（ADR 2026-11-27 方案 1A）。 ──
    let plan_handler = Arc::new(ExitPlanModeHandler::new());

    // ── view_image: reference-based artifact with default include_bytes=false (design Decision 11).
    // Whether the encoded bytes reach a model is a provider modality choice. ──
    let view_image_handler = Arc::new(
        ViewImageHandler::new(workspace.clone()).with_authorizations(Arc::clone(&shared_authorizations)),
    );

    // ── workspace_read_document: local office document → Markdown via anydoc, workspace-scoped,
    // with explicit output/input byte budgets and truncated evidence. ──
    let read_document_handler = Arc::new(
        ReadDocumentHandler::new(workspace).with_authorizations(Arc::clone(&shared_authorizations)),
    );

    // Register every primitive handler (composites are registered separately below).
    for descriptor in &registry.descriptors {
        if descriptor.identity.source == pony_protocol::tool_contract::ToolDescriptorSource::Dynamic {
            if let Some(handler) = assembled
                .and_then(|cap| cap.extension_handlers.get(&descriptor.identity.descriptor_id))
            {
                dispatcher.register_handler(
                    descriptor.identity.descriptor_id.clone(),
                    Arc::clone(handler),
                );
            }
            continue;
        }
        let primitive = descriptor.identity.primitive_name.clone();
        if COMPOSITE_PRIMITIVES.contains(&primitive.as_str()) {
            continue;
        }
        // ── MCP resource read + ToolSearch boundary decision (PA-076 P2-6): these descriptors
        // stay in the capability registry execution path; their builtin entries are discovery
        // metadata only. Deliberately NOT registering governed handlers — doing so would create
        // a forbidden double execution path (governed dispatcher vs. runtime capability registry).
        // See tools.rs builtin_tools() comments and runtime/tool_exec.rs. ──
        if primitive == TOOL_PLAN_CONTROL {
            dispatcher.register_handler(
                descriptor.identity.descriptor_id.clone(),
                Arc::clone(&plan_handler) as Arc<dyn PrimitiveToolHandler>,
            );
            continue;
        }
        if primitive == TOOL_VIEW_IMAGE {
            dispatcher.register_handler(
                descriptor.identity.descriptor_id.clone(),
                Arc::clone(&view_image_handler) as Arc<dyn PrimitiveToolHandler>,
            );
            continue;
        }
        if primitive == TOOL_WORKSPACE_READ_DOCUMENT {
            dispatcher.register_handler(
                descriptor.identity.descriptor_id.clone(),
                Arc::clone(&read_document_handler) as Arc<dyn PrimitiveToolHandler>,
            );
            continue;
        }
        dispatcher.register_handler(
            descriptor.identity.descriptor_id.clone(),
            Arc::new(RouterPrimitiveHandler {
                router: Arc::clone(&router),
                primitive,
            }),
        );
    }

    // Register governed composites: when assembled via Recipe, derive child read-only authority
    // dynamically from `active_primitives ∩ READ_ONLY_PRIMITIVES` and only mount active composites.
    let authority: Vec<String> = READ_ONLY_PRIMITIVES
        .iter()
        .filter(|primitive| {
            assembled.is_none_or(|cap| cap.active_primitives.contains(**primitive))
        })
        .map(|primitive| format!("builtin:{primitive}"))
        .collect();
    let mount_batch = assembled.is_none_or(|cap| {
        cap.active_primitives
            .contains(pony_protocol::tool_contract::TOOL_WORKSPACE_BATCH)
    });
    let mount_gather = assembled.is_none_or(|cap| {
        cap.active_primitives
            .contains(pony_protocol::tool_contract::TOOL_WORKSPACE_GATHER_CONTEXT)
    });
    crate::dispatcher_composites::register_governed_composites_selective(
        &dispatcher,
        mount_batch,
        mount_gather,
        authority.clone(),
        authority,
    );

    GovernedToolExecutor::new(dispatcher)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_runtime::PendingControlRequestKind;
    use crate::tools::ToolExecutor;
    use serde_json::json;
    use std::fs;

    static TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn temp_workspace() -> PathBuf {
        // Unique per call so parallel tests in one process never share/race a fixture directory.
        let seq = TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = { let raw = std::env::temp_dir().join(format!(
            "pony-governed-executor-test-{}-{seq}",
            std::process::id()
        )); raw.canonicalize().unwrap_or(raw) };
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("sub")).expect("create test workspace");
        root
    }

    fn same_call(name: &str, arguments: Value) -> ToolCall {
        ToolCall {
            call_id: None,
            name: name.to_string(),
            arguments,
            plan: None,
        }
    }

    /// T2-1 迁移辅助：替代已删除的 `GovernedToolExecutor::set_context`。
    ///
    /// turn 级事实现在随每次调用经 `ToolExecutionContext.dispatch_context` 显式传入，
    /// executor 不再持有共享槽位。本包装只把「事实 + executor」绑在一起，让既有断言语义
    /// 与 `executor.execute(&call)` 的调用形状保持不变。
    struct BoundGoverned<'a> {
        executor: &'a GovernedToolExecutor,
        context: crate::dispatcher::DispatchContext,
    }

    impl<'a> BoundGoverned<'a> {
        fn new(executor: &'a GovernedToolExecutor, context: crate::dispatcher::DispatchContext) -> Self {
            Self { executor, context }
        }

        fn execute(&self, call: &ToolCall) -> crate::tools::ToolResult {
            self.executor.execute_with_context(
                call,
                &ToolExecutionContext {
                    dispatch_context: Some(self.context.clone()),
                    ..Default::default()
                },
            )
        }

        fn dispatcher(&self) -> &GovernedDispatcher {
            self.executor.dispatcher()
        }
    }

    #[test]
    fn governed_executor_matches_legacy_router_output_for_model_visible_tools() {
        let workspace = temp_workspace();
        fs::write(workspace.join("demo.rs"), "fn main() {}\n").expect("write fixture");
        fs::write(workspace.join("sub/mod.rs"), "pub fn helper() {}\n").expect("write fixture");

        let legacy = ToolRouter::with_workspace_root(workspace.clone());
        let governed = build_governed_executor(Some(workspace.clone()), None);

        // The model-visible product surface (what the runtime actually dispatches): List, Search,
        // Glob. Read/Write/Edit are covered separately; Run is sandbox-gated; Ask is host-mediated
        // (covered by its own assertion below — no longer a legacy echo).
        let cases = vec![
            same_call("List", json!({ "path": ".", "description": "test" })),
            same_call(
                "Search",
                json!({ "query": "fn", "path": ".", "description": "test" }),
            ),
            same_call("Glob", json!({ "pattern": "**/*.rs", "description": "test" })),
        ];

        for call in cases {
            let legacy_result = legacy.execute(&call);
            let governed_result = governed.execute(&call);
            assert_eq!(
                governed_result.status, legacy_result.status,
                "status mismatch for `{}`: {}",
                call.name,
                governed_result.output
            );
            // Search/Glob outputs now carry `durationMs` (non-deterministic wall time); strip it
            // before the byte-for-byte comparison so only deterministic fields are compared.
            assert_eq!(
                normalize_output(&governed_result.output),
                normalize_output(&legacy_result.output),
                "output mismatch for `{}`",
                call.name
            );
        }
    }

    #[test]
    fn governed_executor_ask_is_host_mediated_and_persists_the_question() {
        let workspace = temp_workspace();
        let governed = build_governed_executor(Some(workspace), None);
        let turn_context = crate::dispatcher::DispatchContext {
            session_id: Some("session-ask".to_string()),
            run_id: Some("run-1".to_string()),
            turn_id: Some("turn-1".to_string()),
            ..Default::default()
        }; let governed = BoundGoverned::new(&governed, turn_context);
        let result = governed.execute(&same_call(
            "Ask",
            json!({ "question": "继续吗？", "description": "test" }),
        ));
        // Pending control outcome surfaces as the legacy `control_outcome_pending` marker, which
        // the runtime detects to suspend the run (design Decision 5, P1-1 wiring).
        assert_eq!(result.status, "error");
        assert!(
            result.output.contains("control_outcome_pending"),
            "expected pending control marker, got: {}",
            result.output
        );
        // The persisted request is an Interaction kind bound to the real session, with the
        // model's question surfaced verbatim (P2-9).
        let pending = governed.dispatcher().pending_requests();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].request_kind, PendingControlRequestKind::Interaction);
        assert_eq!(pending[0].session_id.as_deref(), Some("session-ask"));
        assert_eq!(pending[0].turn_id, "turn-1");
        assert_eq!(pending[0].prompt.as_deref(), Some("继续吗？"));
    }

    #[test]
    fn governed_executor_read_outside_workspace_requires_approval_and_persists_request() {
        let workspace = temp_workspace();
        let governed = build_governed_executor(Some(workspace.clone()), None);
        let turn_context = crate::dispatcher::DispatchContext {
            session_id: Some("session-approval".to_string()),
            run_id: Some("run-appr".to_string()),
            turn_id: Some("turn-appr".to_string()),
            workspace_root: Some(workspace.display().to_string()),
            ..Default::default()
        }; let governed = BoundGoverned::new(&governed, turn_context);

        // 创建一个真实存在的外部临时文件
        let ext_dir = temp_workspace();
        let ext_file = ext_dir.join("external_test_file.txt");
        std::fs::write(&ext_file, "external content").expect("write external");

        let read_call = same_call(
            "Read",
            json!({ "path": ext_file.display().to_string(), "description": "test" }),
        );
        let result = governed.execute(&read_call);
        assert_eq!(result.status, "error");
        assert!(
            result.output.contains("control_outcome_pending"),
            "expected control_outcome_pending for unauthorized external read, got: {}",
            result.output
        );

        let pending = governed.dispatcher().pending_requests();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].request_kind, PendingControlRequestKind::Approval);
        assert_eq!(pending[0].session_id.as_deref(), Some("session-approval"));
    }

    /// Parse a tool output and drop the non-deterministic `durationMs` field for fidelity
    /// comparisons.
    fn normalize_output(output: &str) -> Value {
        if let Ok(mut value) = serde_json::from_str::<Value>(output) {
            if let Some(object) = value.as_object_mut() {
                object.remove("durationMs");
            }
            value
        } else {
            Value::String(output.to_string())
        }
    }

    #[test]
    fn governed_executor_matches_legacy_router_for_write_and_edit() {
        let workspace = temp_workspace();
        let legacy = ToolRouter::with_workspace_root(workspace.clone());
        let governed = build_governed_executor(Some(workspace.clone()), None);

        let write = same_call(
            "Write",
            json!({ "path": "out.txt", "content": "hello\n", "description": "test" }),
        );
        // Reset the file before each run so `overwroteExisting` is identical.
        fs::remove_file(workspace.join("out.txt")).ok();
        let legacy_write = legacy.execute(&write);
        assert_eq!(legacy_write.status, "ok");
        fs::remove_file(workspace.join("out.txt")).ok();
        let governed_write = governed.execute(&write.clone());
        assert_eq!(
            governed_write.status, "ok",
            "governed write failed: {}",
            governed_write.output
        );
        assert_eq!(governed_write.output, legacy_write.output);

        let edit = same_call(
            "Edit",
            json!({
                "path": "out.txt",
                "oldText": "hello",
                "newText": "world",
                "description": "test",
                // wave-22 冻结的读前写不变量:未传 expectedHash ⇒ fs_not_observed。
                "expectedHash": crate::tools::compute_content_sha256("hello\n"),
            }),
        );
        // Re-create the fixture before each edit run (edit requires the target to exist).
        fs::write(workspace.join("out.txt"), "hello\n").expect("write fixture");
        let legacy_edit = legacy.execute(&edit);
        assert_eq!(
            legacy_edit.status, "ok",
            "legacy edit failed: {}",
            legacy_edit.output
        );
        fs::write(workspace.join("out.txt"), "hello\n").expect("write fixture");
        let governed_edit = governed.execute(&edit.clone());
        assert_eq!(
            governed_edit.status, "ok",
            "governed edit failed: {}",
            governed_edit.output
        );
        assert_eq!(governed_edit.output, legacy_edit.output);
    }

    #[test]
    fn governed_executor_registers_production_sandbox_backend_for_run() {
        use crate::sandbox::NoSandboxBackend;
        use crate::tool_runtime::SandboxBackend;
        let workspace = temp_workspace();
        // 默认生产路径必须已注册后端：不再报 "no sandbox backend is registered" 指纹。
        let governed = build_governed_executor(Some(workspace), None);
        let result = governed.execute(&same_call(
            "Run",
            json!({ "command": "echo hi", "description": "test" }),
        ));
        assert!(
            !result.output.contains("no sandbox backend is registered"),
            "production path must register a sandbox backend, got: {}",
            result.output
        );
        // 显式 override 入口（测试注入）：NoSandboxBackend 恢复 fail-closed 预检。
        let governed_override = build_governed_executor_with_sandbox_backend(
            Some(temp_workspace()),
            None,
            Some(Arc::new(NoSandboxBackend) as Arc<dyn SandboxBackend>),
        );
        let denied = governed_override.execute(&same_call(
            "Run",
            json!({ "command": "echo hi", "description": "test" }),
        ));
        assert_eq!(denied.status, "error");
        assert!(
            denied.output.contains("sandbox_unavailable"),
            "override backend must gate execute scope, got: {}",
            denied.output
        );
    }

    #[test]
    fn governed_executor_exposes_governed_dispatcher_through_trait_downcast() {
        let workspace = temp_workspace();
        let executor: Box<dyn ToolExecutor> =
            Box::new(build_governed_executor(Some(workspace), None));
        // PA-076 P1-1: the runtime reaches the shared dispatcher via `ToolExecutor::as_any`.
        let governed = executor
            .as_any()
            .and_then(|any| any.downcast_ref::<GovernedToolExecutor>())
            .expect("default governed executor must downcast to GovernedToolExecutor");
        assert!(!governed.dispatcher().registry().descriptors.is_empty());
        // A non-governed executor exposes nothing (backward-compatible default).
        struct PlainExecutor;
        impl ToolExecutor for PlainExecutor {
            fn execute(&self, _call: &ToolCall) -> crate::tools::ToolResult {
                crate::tools::ToolResult {
                    tool_name: "plain".to_string(),
                    status: "ok".to_string(),
                    output: "{}".to_string(),
                    duration_ms: 0,
                    images: Vec::new(),
                }
            }
        }
        assert!(PlainExecutor.as_any().is_none());
    }

    #[test]
    fn governed_executor_runs_read_only_batch_children_through_child_dispatch() {
        let workspace = temp_workspace();
        fs::write(workspace.join("demo.rs"), "fn main() {}\n").expect("write fixture");
        let governed = build_governed_executor(Some(workspace), None);

        let result = governed.execute(&same_call(
            "BatchExecute",
            json!({
                "calls": [
                    { "name": "workspace_read_file", "arguments": { "path": "demo.rs", "description": "test" } },
                    { "name": "workspace_path_info", "arguments": { "path": "demo.rs", "description": "test" } },
                ],
                "description": "test",
            }),
        ));
        assert_eq!(result.status, "ok");
        let payload: Value = serde_json::from_str(&result.output).expect("batch output json");
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["status"], "ok");
        assert_eq!(payload["successCount"], 2);
        assert_eq!(payload["results"].as_array().map(Vec::len), Some(2));
    }

    // ── PA-076 P2-6: view_image via governed dispatch ────────────────────────────────────────

    fn write_minimal_png(path: &std::path::Path, width: u32, height: u32) {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        bytes.extend_from_slice(&[0, 0, 0, 13]);
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes.extend_from_slice(&[0, 0, 0, 0]); // CRC placeholder
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes.extend_from_slice(b"IEND");
        std::fs::write(path, bytes).expect("png fixture should write");
    }

    #[test]
    fn governed_executor_view_image_reference_artifact_default_omits_bytes() {
        let workspace = temp_workspace();
        write_minimal_png(&workspace.join("photo.png"), 320, 240);

        let governed = build_governed_executor(Some(workspace.clone()), None);
        let result = governed.execute(&same_call(
            "ViewImage",
            json!({ "path": "photo.png", "description": "test" }),
        ));
        assert_eq!(
            result.status, "ok",
            "view_image failed: {}",
            result.output
        );
        let value: Value =
            serde_json::from_str(&result.output).expect("view_image output json");
        assert_eq!(value["mimeType"], "image/png");
        assert_eq!(value["width"], 320);
        assert_eq!(value["height"], 240);
        assert_eq!(value["bytes"], Value::Null, "default include_bytes=false");
        assert_eq!(value["truncated"], false);
    }

    #[test]
    fn governed_executor_view_image_include_bytes_embeds_capped_payload() {
        let workspace = temp_workspace();
        write_minimal_png(&workspace.join("photo.png"), 64, 64);
        let full_len =
            std::fs::metadata(workspace.join("photo.png")).unwrap().len();

        let governed = build_governed_executor(Some(workspace.clone()), None);
        // includeBytes=true with a small maxBytes → capped, truncated.
        let result = governed.execute(&same_call(
            "ViewImage",
            json!({
                "path": "photo.png",
                "includeBytes": true,
                "maxBytes": 16,
                "description": "test",
            }),
        ));
        assert_eq!(result.status, "ok", "capped view_image failed: {}", result.output);
        let value: Value =
            serde_json::from_str(&result.output).expect("view_image output json");
        assert_eq!(value["truncated"], true);
        assert_eq!(value["bytesLen"], full_len);
        // bytes are base64-encoded in the serialization; verify non-null.
        assert!(!value["bytes"].is_null());
    }

    #[test]
    fn governed_executor_view_image_missing_path_and_unknown_format_fail_closed() {
        let workspace = temp_workspace();
        let governed = build_governed_executor(Some(workspace.clone()), None);

        let missing = governed.execute(&same_call(
            "ViewImage",
            json!({ "description": "test" }),
        ));
        assert_eq!(missing.status, "error");
        assert!(
            missing.output.contains("missing required argument `path`"),
            "{}",
            missing.output
        );

        // A .txt file with valid PNG magic is rejected by extension check.
        std::fs::write(workspace.join("notes.txt"), b"not an image").expect("write");
        let unknown = governed.execute(&same_call(
            "ViewImage",
            json!({ "path": "notes.txt", "description": "test" }),
        ));
        assert_eq!(unknown.status, "error");
        assert!(
            unknown.output.contains("unsupported image extension"),
            "{}",
            unknown.output
        );
    }

    // ── ADR 0065 decision 5：只读闸门读 descriptor 权限事实，不嗅探工具名 ────────────────

    fn gate_descriptor(
        model_name: &str,
        kind: crate::tools::ToolKind,
        scopes: &[crate::tools::ToolPermissionScope],
    ) -> crate::tools::ToolDescriptor {
        crate::tools::ToolDescriptor {
            identity: crate::tools::ToolIdentity {
                descriptor_id: format!("test:{model_name}"),
                model_name: model_name.to_string(),
                canonical_name: model_name.to_string(),
                primitive_name: model_name.to_string(),
                source: crate::tools::ToolDescriptorSource::Dynamic,
            },
            aliases: vec![model_name.to_string()],
            description: String::new(),
            input_schema: json!({ "type": "object" }),
            kind,
            exposure: crate::tools::ToolExposure::ModelVisible,
            permission_declaration: crate::tools::ToolPermissionDeclaration {
                scopes: scopes.iter().cloned().collect(),
                requires_approval: false,
                host_mediated: false,
                approval_mode: None,
            },
            execution_policy: crate::tools::ToolExecutionPolicy::default(),
            display_metadata: crate::tools::ToolDisplayMetadata::default(),
            handler_provenance: crate::tools::ToolHandlerProvenance {
                handler_kind: "test".to_string(),
                source_id: "external-test".to_string(),
            },
            source_revision: "test-v1".to_string(),
            composed_descriptor_ids: Vec::new(),
        }
    }

    /// 只读模式的真实漏洞回归：外部写工具的名字不含 write/edit/bash 字面量，
    /// 旧嗅探逻辑会直接放行（fail-open）。权限事实（声明的 workspace.write scope）才是指标。
    #[test]
    fn read_only_gate_denies_by_declared_permission_facts_not_by_tool_name() {
        use crate::tools::ToolKind;
        use crate::tools::ToolPermissionScope;

        let evaluator = GovernedPolicyEvaluator::default();
        let read_only_context = crate::dispatcher::DispatchContext {
            tool_authorization_mode: Some("read_only".to_string()),
            ..Default::default()
        };

        let external_writer = gate_descriptor(
            "mcp__demo__purge",
            ToolKind::External,
            &[ToolPermissionScope::WorkspaceWrite],
        );
        let denied = evaluator.evaluate_with_context(
            &external_writer,
            &InvocationOrigin::Model,
            &json!({}),
            &read_only_context,
        );
        assert_eq!(denied.verdict, PermissionVerdict::Deny);
        assert_eq!(
            denied.decision_source,
            "tool_authorization_mode_read_only",
            "an external write tool must be denied in read-only mode even though its name \
             contains no write/edit/bash literal"
        );

        let external_executor = gate_descriptor(
            "mcp__demo__run",
            ToolKind::External,
            &[ToolPermissionScope::WorkspaceExecute],
        );
        assert_eq!(
            evaluator
                .evaluate_with_context(
                    &external_executor,
                    &InvocationOrigin::Model,
                    &json!({}),
                    &read_only_context
                )
                .verdict,
            PermissionVerdict::Deny
        );

        // A write-kind descriptor is denied even when it declares no scope at all.
        let unnamed_writer = gate_descriptor("custom_mutator", ToolKind::Write, &[]);
        assert_eq!(
            evaluator
                .evaluate_with_context(
                    &unnamed_writer,
                    &InvocationOrigin::Model,
                    &json!({}),
                    &read_only_context
                )
                .verdict,
            PermissionVerdict::Deny
        );

        // Read-only facts stay allowed (the gate must not become a blanket deny).
        let reader = gate_descriptor(
            "mcp__demo__peek",
            ToolKind::Read,
            &[ToolPermissionScope::WorkspaceRead],
        );
        let allowed = evaluator.evaluate_with_context(
            &reader,
            &InvocationOrigin::Model,
            &json!({}),
            &read_only_context,
        );
        assert_eq!(allowed.verdict, PermissionVerdict::Allow);
    }

    #[test]
    fn governed_executor_full_access_allows_external_read_but_keeps_external_write_denied() {
        let workspace = temp_workspace();
        let ext_dir = temp_workspace();
        let ext_file = ext_dir.join("outside.txt");
        std::fs::write(&ext_file, "outside-full-access").expect("write external");

        let auth_store = Arc::new(crate::path_permission::AuthorizeStore::new());
        let governed = build_governed_executor(Some(workspace.clone()), Some(auth_store));

        // 1. workspace_write 读外部文件仍须挂起审批
        let ws_write = BoundGoverned::new(
            &governed,
            crate::dispatcher::DispatchContext {
                session_id: Some("sess-fa-1".to_string()),
                run_id: Some("run-1".to_string()),
                turn_id: Some("turn-1".to_string()),
                workspace_root: Some(workspace.display().to_string()),
                tool_authorization_mode: Some("workspace_write".to_string()),
                ..Default::default()
            },
        );
        let read_call = same_call(
            "Read",
            json!({ "path": ext_file.display().to_string(), "description": "test" }),
        );
        let ws_write_res = ws_write.execute(&read_call);
        assert_eq!(ws_write_res.status, "error");
        assert!(ws_write_res.output.contains("control_outcome_pending"));
        assert_eq!(ws_write.dispatcher().pending_requests().len(), 1);

        // 2. full_access 读外部文件直接放行且不产生新 pending approval
        let full_access = BoundGoverned::new(
            &governed,
            crate::dispatcher::DispatchContext {
                session_id: Some("sess-fa-2".to_string()),
                run_id: Some("run-2".to_string()),
                turn_id: Some("turn-2".to_string()),
                workspace_root: Some(workspace.display().to_string()),
                tool_authorization_mode: Some("full_access".to_string()),
                ..Default::default()
            },
        );
        let fa_read_res = full_access.execute(&read_call);
        assert_eq!(
            fa_read_res.status, "ok",
            "full_access 读工作区外文件必须直接成功，实际 = {}",
            fa_read_res.output
        );
        assert!(fa_read_res.output.contains("outside-full-access"));
        assert_eq!(
            full_access.dispatcher().pending_requests().len(),
            1,
            "full_access 不得新增审批请求"
        );

        // 3. 2A：full_access 写外部文件仍被 outside_workspace_write_denied 拦截
        let write_call = same_call(
            "Write",
            json!({
                "path": ext_dir.join("blocked_write.txt").display().to_string(),
                "content": "nope",
                "description": "test"
            }),
        );
        let fa_write_res = full_access.execute(&write_call);
        assert_eq!(fa_write_res.status, "error");
        assert!(
            fa_write_res.output.contains("outside_workspace_write_denied"),
            "full_access 下工作区外写仍应被写保护拦截，实际 = {}",
            fa_write_res.output
        );
    }

    #[test]
    fn governed_executor_session_external_read_allows_other_dirs_and_isolates_sessions() {
        let workspace = temp_workspace();
        let ext_dir_1 = temp_workspace();
        let ext_file_1 = ext_dir_1.join("first.txt");
        std::fs::write(&ext_file_1, "content-1").expect("write ext 1");
        let ext_dir_2 = temp_workspace();
        let ext_file_2 = ext_dir_2.join("second.txt");
        std::fs::write(&ext_file_2, "content-2").expect("write ext 2");

        let auth_store = Arc::new(crate::path_permission::AuthorizeStore::new());
        auth_store
            .grant_session_external_read("sess-allowed")
            .expect("grant session external read");
        let governed = build_governed_executor(Some(workspace.clone()), Some(auth_store));

        let ctx_allowed = BoundGoverned::new(
            &governed,
            crate::dispatcher::DispatchContext {
                session_id: Some("sess-allowed".to_string()),
                run_id: Some("run-a".to_string()),
                turn_id: Some("turn-a".to_string()),
                workspace_root: Some(workspace.display().to_string()),
                tool_authorization_mode: Some("workspace_write".to_string()),
                ..Default::default()
            },
        );
        for (file, expected) in [(&ext_file_1, "content-1"), (&ext_file_2, "content-2")] {
            let res = ctx_allowed.execute(&same_call(
                "Read",
                json!({ "path": file.display().to_string(), "description": "test" }),
            ));
            assert_eq!(res.status, "ok", "已授予会话读权限应放行任意外部文件: {}", res.output);
            assert!(res.output.contains(expected));
        }
        assert!(ctx_allowed.dispatcher().pending_requests().is_empty());

        let ctx_other = BoundGoverned::new(
            &governed,
            crate::dispatcher::DispatchContext {
                session_id: Some("sess-other".to_string()),
                run_id: Some("run-b".to_string()),
                turn_id: Some("turn-b".to_string()),
                workspace_root: Some(workspace.display().to_string()),
                tool_authorization_mode: Some("workspace_write".to_string()),
                ..Default::default()
            },
        );
        let res_other = ctx_other.execute(&same_call(
            "Read",
            json!({ "path": ext_file_2.display().to_string(), "description": "test" }),
        ));
        assert_eq!(res_other.status, "error");
        assert!(res_other.output.contains("control_outcome_pending"));
        assert_eq!(ctx_other.dispatcher().pending_requests().len(), 1);
    }

    #[test]
    fn governed_policy_session_tool_approval_skips_ask_but_preserves_deny() {
        use crate::app_settings::{RuleAction, ToolRule, ToolRuleMatcher};
        use crate::tools::{ToolKind, ToolPermissionScope};

        let ask_desc = gate_descriptor("mcp__demo__ask", ToolKind::Read, &[ToolPermissionScope::WorkspaceRead]);
        let deny_desc = gate_descriptor("mcp__demo__deny", ToolKind::Read, &[ToolPermissionScope::WorkspaceRead]);
        let mut ext_desc = gate_descriptor("mcp__demo__ext", ToolKind::Read, &[ToolPermissionScope::WorkspaceRead]);
        ext_desc.permission_declaration.requires_approval = true;

        let auth_store = Arc::new(crate::path_permission::AuthorizeStore::new());
        auth_store
            .grant_session_tool_approval("sess-1", &ask_desc.identity.descriptor_id)
            .expect("grant session tool");
        auth_store
            .grant_session_tool_approval("sess-1", &deny_desc.identity.descriptor_id)
            .expect("grant deny tool (must still be denied)");
        auth_store
            .grant_session_tool_approval("sess-1", &ext_desc.identity.descriptor_id)
            .expect("grant external requires_approval tool");

        let evaluator = GovernedPolicyEvaluator::new(
            vec![
                ToolRule {
                    matcher: ToolRuleMatcher::Exact("mcp__demo__ask".to_string()),
                    action: RuleAction::Ask,
                    reason: Some("ask rule".to_string()),
                },
                ToolRule {
                    matcher: ToolRuleMatcher::Exact("mcp__demo__deny".to_string()),
                    action: RuleAction::Deny,
                    reason: Some("deny rule".to_string()),
                },
            ],
        )
        .with_authorize_store(auth_store);

        let ctx_s1 = crate::dispatcher::DispatchContext {
            session_id: Some("sess-1".to_string()),
            ..Default::default()
        };
        let ctx_s2 = crate::dispatcher::DispatchContext {
            session_id: Some("sess-2".to_string()),
            ..Default::default()
        };

        let d1 = evaluator.evaluate_with_context(&ask_desc, &InvocationOrigin::Model, &json!({}), &ctx_s1);
        assert_eq!(d1.verdict, PermissionVerdict::Allow);
        assert_eq!(d1.decision_source, "session_tool_approval");

        let d2 = evaluator.evaluate_with_context(&ask_desc, &InvocationOrigin::Model, &json!({}), &ctx_s2);
        assert_eq!(d2.verdict, PermissionVerdict::ApprovalRequired);

        // 外部 requires_approval 同样受会话授权免审批，且仅限被授权会话
        let d_ext_1 = evaluator.evaluate_with_context(&ext_desc, &InvocationOrigin::Model, &json!({}), &ctx_s1);
        assert_eq!(d_ext_1.verdict, PermissionVerdict::Allow);
        assert_eq!(d_ext_1.decision_source, "session_tool_approval");
        let d_ext_2 = evaluator.evaluate_with_context(&ext_desc, &InvocationOrigin::Model, &json!({}), &ctx_s2);
        assert_eq!(d_ext_2.verdict, PermissionVerdict::ApprovalRequired);
        assert_eq!(d_ext_2.decision_source, "external_requires_approval");

        // Deny 规则永不被会话授权绕过
        let d_deny = evaluator.evaluate_with_context(&deny_desc, &InvocationOrigin::Model, &json!({}), &ctx_s1);
        assert_eq!(d_deny.verdict, PermissionVerdict::Deny);
    }

    #[test]
    fn session_role_preset_blocks_background_worker_ask_and_enforces_allowlist() {
        let registry = ToolRegistrySnapshot::builtin().expect("builtin registry");
        let policies = Arc::new(SessionPolicyRegistry::new());
        policies.set_role_preset("worker-1", SessionRolePreset::BackgroundWorker);
        policies.set_role_preset("auditor-1", SessionRolePreset::ReadOnlyAuditor);
        policies.set_policy(
            "custom-1",
            SessionToolPolicy {
                allowed_tools: Some(vec!["workspace_gather_context".to_string()]),
                denied_tools: vec![],
                max_tool_followups: Some(4),
                max_tokens: Some(10_000),
            },
        );
        let eval = GovernedPolicyEvaluator::new(Vec::new()).with_session_policies(policies);

        let ask_desc = registry
            .descriptors.iter().find(|d| d.identity.model_name == "Ask")
            .expect("Ask descriptor");
        let worker_ask = eval.decide_with_context(
            ask_desc,
            Some("worker-1"),
            None,
            None,
            &serde_json::json!({}),
            pony_protocol::harness_mode::HarnessMode::Standard,
        );
        assert_eq!(worker_ask.verdict, PermissionVerdict::Deny);
        assert_eq!(worker_ask.decision_source, "session_tool_policy_deny");

        // 交互会话仍可正常进入 WaitingHost
        let interactive_ask = eval.decide_with_context(
            ask_desc,
            Some("interactive-1"),
            None,
            None,
            &serde_json::json!({}),
            pony_protocol::harness_mode::HarnessMode::Standard,
        );
        assert_eq!(interactive_ask.verdict, PermissionVerdict::WaitingHost);

        // ReadOnlyAuditor 禁止 Write
        let write_desc = registry
            .descriptors.iter().find(|d| d.identity.model_name == "Write")
            .expect("Write descriptor");
        let auditor_write = eval.decide_with_context(
            write_desc,
            Some("auditor-1"),
            None,
            None,
            &serde_json::json!({}),
            pony_protocol::harness_mode::HarnessMode::Standard,
        );
        assert_eq!(auditor_write.verdict, PermissionVerdict::Deny);

        // 自定义白名单会话拒绝 Write、放行 Read
        let custom_write = eval.decide_with_context(
            write_desc,
            Some("custom-1"),
            None,
            None,
            &serde_json::json!({}),
            pony_protocol::harness_mode::HarnessMode::Standard,
        );
        assert_eq!(custom_write.verdict, PermissionVerdict::Deny);
        let read_desc = registry
            .descriptors.iter().find(|d| d.identity.model_name == "Read")
            .expect("Read descriptor");
        let custom_read = eval.decide_with_context(
            read_desc,
            Some("custom-1"),
            None,
            None,
            &serde_json::json!({}),
            pony_protocol::harness_mode::HarnessMode::Standard,
        );
        assert_ne!(custom_read.decision_source, "session_tool_policy_deny");
    }

    #[test]
    fn governed_run_preserves_stdout_and_stderr_on_non_zero_exit() {
        let workspace = std::env::temp_dir().join(format!(
            "pony-governed-run-stderr-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&workspace);
        let executor = build_governed_executor_with_sandbox_backend(
            Some(workspace),
            None,
            Some(Arc::new(crate::sandbox::TestSandboxBackend::available())),
        );
        let command = if cfg!(windows) {
            "echo out-line && echo err-line 1>&2 && exit /b 1"
        } else {
            "echo out-line; echo err-line >&2; exit 1"
        };
        let result = executor.execute(&ToolCall {
            call_id: Some("call-run-stderr".to_string()),
            name: "Run".to_string(),
            arguments: json!({
                "command": command,
                "description": "test non-zero stderr"
            }),
            plan: None,
        });
        assert_eq!(result.status, "error", "unexpected result: {}", result.output);
        let parsed: Value = serde_json::from_str(&result.output).expect("run output json");
        assert_eq!(parsed["error"]["code"], "non_zero_exit", "raw output: {}", result.output);
        assert_eq!(parsed["error"]["kind"], "non_zero_exit");
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["exitCode"], 1);
        assert!(
            parsed["stdout"]
                .as_str()
                .unwrap_or_default()
                .contains("out-line"),
            "stdout must be preserved on non_zero_exit: {}",
            result.output
        );
        assert!(
            parsed["stderr"]
                .as_str()
                .unwrap_or_default()
                .contains("err-line"),
            "stderr must be preserved on non_zero_exit: {}",
            result.output
        );
    }

    #[test]
    fn governed_write_and_edit_capture_rewind_pre_images_and_restore() {
        struct RewindEnvAndTempGuard {
            prev_snapshot_root: Option<std::ffi::OsString>,
            root: std::path::PathBuf,
        }
        impl Drop for RewindEnvAndTempGuard {
            fn drop(&mut self) {
                match self.prev_snapshot_root.as_ref() {
                    Some(prev) => std::env::set_var(pony_storage::session::SNAPSHOT_ROOT_ENV, prev),
                    None => std::env::remove_var(pony_storage::session::SNAPSHOT_ROOT_ENV),
                }
                let _ = fs::remove_dir_all(&self.root);
            }
        }

        let _env_guard = pony_test_support::env_lock();
        let root = std::env::temp_dir().join(format!(
            "pony-governed-rewind-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let workspace = root.join("ws");
        let snapshot_root = root.join("snap");
        fs::create_dir_all(&workspace).expect("create workspace");
        fs::create_dir_all(&snapshot_root).expect("create snapshot root");

        let _cleanup = RewindEnvAndTempGuard {
            prev_snapshot_root: std::env::var_os(pony_storage::session::SNAPSHOT_ROOT_ENV),
            root: root.clone(),
        };
        std::env::set_var(pony_storage::session::SNAPSHOT_ROOT_ENV, &snapshot_root);

        fs::write(workspace.join("demo.txt"), "v0-initial\n").expect("seed demo.txt");
        fs::write(workspace.join("edit_me.txt"), "alpha\nbeta\n").expect("seed edit_me.txt");

        let executor = build_governed_executor(Some(workspace.clone()), None);
        let bound = BoundGoverned::new(
            &executor,
            crate::dispatcher::DispatchContext {
                session_id: Some("sess-gov-rewind".to_string()),
                turn_id: Some("turn-gov-1".to_string()),
                workspace_root: Some(workspace.display().to_string()),
                ..Default::default()
            },
        );

        // 1) Write existing file (with real expectedHash CAS, no env bypass)
        let r1 = bound.execute(&same_call(
            "Write",
            json!({
                "path": "demo.txt",
                "content": "v1-edited\n",
                "expectedHash": crate::tools::compute_content_sha256("v0-initial\n"),
                "description": "update demo.txt"
            }),
        ));
        assert_eq!(r1.status, "ok", "Write demo.txt failed: {}", r1.output);

        // 2) Edit existing file via Edit tool (with expectedHash)
        let r2 = bound.execute(&same_call(
            "Edit",
            json!({
                "path": "edit_me.txt",
                "oldText": "beta",
                "newText": "gamma",
                "expectedHash": crate::tools::compute_content_sha256("alpha\nbeta\n"),
                "description": "edit edit_me.txt"
            }),
        ));
        assert_eq!(r2.status, "ok", "Edit edit_me.txt failed: {}", r2.output);

        // 3) Create new file via Write tool
        let r3 = bound.execute(&same_call(
            "Write",
            json!({
                "path": "new_file.txt",
                "content": "created\n",
                "description": "create new_file.txt"
            }),
        ));
        assert_eq!(r3.status, "ok", "Write new_file.txt failed: {}", r3.output);

        let store = pony_storage::session::RewindFileStore::new(&snapshot_root);
        assert_eq!(
            store.count_pre_images("sess-gov-rewind", "turn-gov-1"),
            3,
            "GovernedToolExecutor Write & Edit must forward turn_id and capture pre-images"
        );

        let outcome = store.restore_turns("sess-gov-rewind", &["turn-gov-1".to_string()]);
        assert!(!outcome.degraded(), "restore must not degrade: {outcome:?}");
        assert_eq!(outcome.restored.len(), 2);
        assert_eq!(outcome.deleted.len(), 1);
        assert_eq!(
            fs::read_to_string(workspace.join("demo.txt")).expect("read restored demo"),
            "v0-initial\n"
        );
        assert_eq!(
            fs::read_to_string(workspace.join("edit_me.txt")).expect("read restored edit_me"),
            "alpha\nbeta\n"
        );
        assert!(!workspace.join("new_file.txt").exists());
    }

    #[test]
    fn minimal_harness_mode_enforces_active_plan_mode_gate() {
        let session_id = format!("sess-minimal-plan-gate-{}", std::process::id());
        crate::plan_mode::set_active(&session_id, crate::plan_mode::ModeToggle::Enter);
        assert!(crate::plan_mode::is_active(&session_id));

        let evaluator = GovernedPolicyEvaluator::default();
        let write_desc = gate_descriptor(
            "Write",
            crate::tools::ToolKind::Write,
            &[crate::tools::ToolPermissionScope::WorkspaceWrite],
        );
        let args = json!({"path": "demo.txt", "content": "hi"});

        let std_decision = evaluator.decide_with_context(
            &write_desc,
            Some(&session_id),
            None,
            Some("full_access"),
            &args,
            pony_protocol::harness_mode::HarnessMode::Standard,
        );
        assert_eq!(std_decision.verdict, PermissionVerdict::Deny);
        assert_eq!(std_decision.decision_source, "plan_mode_gate");

        let min_decision = evaluator.decide_with_context(
            &write_desc,
            Some(&session_id),
            None,
            Some("full_access"),
            &args,
            pony_protocol::harness_mode::HarnessMode::Minimal,
        );
        assert_eq!(min_decision.verdict, PermissionVerdict::Deny);
        assert_eq!(min_decision.decision_source, "plan_mode_gate");

        crate::plan_mode::set_active(&session_id, crate::plan_mode::ModeToggle::Exit);
    }

    #[test]
    fn governed_executor_preserves_turn_kind_and_blocks_non_direct_human_create_goal() {
        let executor = build_governed_executor(None, None);
        let call = ToolCall {
            call_id: Some("call-goal-1".to_string()),
            name: "create_goal".to_string(),
            arguments: json!({
                "objective": "Unauthorized goal",
                "description": "Should be blocked for non-direct-human turns"
            }),
            plan: None,
        };
        for kind in [
            crate::turn_kind::TurnKind::SubAgent,
            crate::turn_kind::TurnKind::GoalRound,
            crate::turn_kind::TurnKind::AskResume,
        ] {
            let ctx = DispatchContext {
                session_id: Some("sess-o4-governed".to_string()),
                turn_kind: kind,
                execution_policy: Some(
                    pony_protocol::execution_policy::ExecutionPolicy::interactive_default(),
                ),
                ..Default::default()
            };
            let exec_ctx = ToolExecutionContext { session_id: Some("sess-o4-governed".to_string()), dispatch_context: Some(ctx), ..Default::default() };
            let result = executor.execute_with_context(&call, &exec_ctx);
            assert_ne!(
                result.status, "ok",
                "governed 路径下 {kind:?} 轮次调用 create_goal 不得成功: {}",
                result.output
            );
            assert!(
                result.output.contains("goal_action_unauthorized"),
                "governed 路径下 {kind:?} 必须透传 turn_kind 并触发 goal_action_unauthorized，实际输出: {}",
                result.output
            );
        }
    }
}
