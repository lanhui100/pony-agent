//! Wave 2：`McpOverlayModule`（投影期外部工具过滤器）。
//!
//! 保留进程级全局 MCP 通道单例（`install_mcp_tool_channel`），过滤发生在每个实例的投影期而非安装期：
//! - `ExecutionPolicy.disallowed_tools` / `allowed_tools` 始终生效；
//! - `PermissionProfile::ReadOnly` 下仅投影 `ToolKind::Read` 的外部工具；
//! - `HostInteraction::NonInteractive` 下跳过 `requires_approval == true` 的外部工具（与执行期 `external_requires_approval` fail-closed 口径完全一致）；
//! - 计划在 Wave 3 `TurnCapabilitySnapshot` 阶段统一接入 `HostControlPlane` 运行时投影路径。

use pony_protocol::execution_policy::{ExecutionPolicy, HostInteraction, PermissionProfile};
use pony_protocol::tool_contract::{ToolDescriptor, ToolKind, ToolPermissionScope};

use super::{AssemblyContext, CapabilityCategory, CapabilityModule};

/// MCP 外部工具投影覆盖模块（0 项内建 primitive；规则由实例 `ExecutionPolicy` 驱动）。
#[derive(Debug)]
pub struct McpOverlayModule;

impl CapabilityModule for McpOverlayModule {
    fn id(&self) -> &'static str {
        "mcp_overlay"
    }

    fn category(&self) -> CapabilityCategory {
        CapabilityCategory::Overlay
    }

    fn register(&self, _ctx: &mut AssemblyContext<'_>) {
        // 无内建 primitive：外部工具由运行时投影期通过 `project_external_descriptors` 按实例 policy 过滤。
    }
}

/// 实例投影期外部（MCP / Skill / Dynamic）工具过滤器。
#[must_use]
pub fn project_external_descriptors(
    descriptors: &[ToolDescriptor],
    policy: &ExecutionPolicy,
) -> Vec<ToolDescriptor> {
    descriptors
        .iter()
        .filter(|descriptor| is_external_descriptor_allowed(descriptor, policy))
        .cloned()
        .collect()
}

/// 判定单个外部工具描述符在给定实例 `ExecutionPolicy` 下是否允许投影到实例工具面。
#[must_use]
pub fn is_external_descriptor_allowed(
    descriptor: &ToolDescriptor,
    policy: &ExecutionPolicy,
) -> bool {
    let model = descriptor.identity.model_name.as_str();
    let primitive = descriptor.identity.primitive_name.as_str();
    let descriptor_id = descriptor.identity.descriptor_id.as_str();

    if policy.is_tool_disallowed(model, primitive, descriptor_id) {
        return false;
    }
    if !policy.is_tool_in_allowed_set(model, primitive, descriptor_id) {
        return false;
    }
    if policy.profile == PermissionProfile::ReadOnly {
        let has_write_or_exec_scope = descriptor
            .permission_declaration
            .scopes
            .iter()
            .any(|s| matches!(s, ToolPermissionScope::WorkspaceWrite | ToolPermissionScope::WorkspaceExecute));
        if has_write_or_exec_scope
            || !matches!(descriptor.kind, ToolKind::Read | ToolKind::Search)
        {
            return false;
        }
    }
    if policy.interaction == HostInteraction::NonInteractive
        && descriptor.permission_declaration.requires_approval
    {
        // 与 governed_executor::external_approval_decision 口径保持一致：
        // 非交互态下 requires_approval 的外部工具在执行期将被 fail-closed 拒绝，投影期一并裁剪。
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use pony_protocol::execution_policy::ToolSpecPattern;
    use pony_protocol::tool_contract::{
        ToolDescriptorSource, ToolDisplayMetadata, ToolExecutionPolicy, ToolExposure,
        ToolHandlerProvenance, ToolIdentity, ToolPermissionDeclaration,
    };
    use serde_json::json;

    fn sample_mcp_descriptor(
        id: &str,
        model_name: &str,
        kind: ToolKind,
        requires_approval: bool,
    ) -> ToolDescriptor {
        ToolDescriptor {
            identity: ToolIdentity {
                descriptor_id: format!("mcp:srv:{id}"),
                model_name: model_name.to_string(),
                canonical_name: id.to_string(),
                primitive_name: id.to_string(),
                source: ToolDescriptorSource::Mcp,
            },
            aliases: Vec::new(),
            description: "sample mcp tool".to_string(),
            input_schema: json!({"type": "object"}),
            kind,
            exposure: ToolExposure::ModelVisible,
            permission_declaration: ToolPermissionDeclaration {
                scopes: std::collections::BTreeSet::new(),
                requires_approval,
                host_mediated: false,
                approval_mode: None,
            },
            execution_policy: ToolExecutionPolicy::default(),
            display_metadata: ToolDisplayMetadata::default(),
            handler_provenance: ToolHandlerProvenance {
                handler_kind: "mcp".to_string(),
                source_id: "srv".to_string(),
            },
            source_revision: "v1".to_string(),
            composed_descriptor_ids: Vec::new(),
        }
    }

    #[test]
    fn non_interactive_readonly_filters_write_and_unapproved_mcp_tools() {
        let ro_safe = sample_mcp_descriptor("ro_safe", "McpRoSafe", ToolKind::Read, false);
        let ro_ask = sample_mcp_descriptor("ro_ask", "McpRoAsk", ToolKind::Read, true);
        let wr_tool = sample_mcp_descriptor("wr", "McpWrite", ToolKind::Write, false);

        let policy = ExecutionPolicy::non_interactive(PermissionProfile::ReadOnly);
        let projected = project_external_descriptors(&[ro_safe.clone(), ro_ask.clone(), wr_tool], &policy);
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].identity.descriptor_id, ro_safe.identity.descriptor_id);

        // 与 governed_executor 执行期保持一致：非交互态下 requires_approval 工具即使在 allowed_tools 中也不得投影
        let mut preauth_policy = policy;
        preauth_policy.allowed_tools = Some(vec![ToolSpecPattern::tool_name("McpRoAsk")]);
        let projected2 = project_external_descriptors(&[ro_safe, ro_ask], &preauth_policy);
        assert!(projected2.is_empty());
    }
}
