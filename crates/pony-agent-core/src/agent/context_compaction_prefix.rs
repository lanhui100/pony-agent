//! Wave 3：Prefix-Fork 压缩稳定前缀与分层上下文观测投影（从 `agent/context.rs` 拆出，
//! 确保 `context.rs` 行数净降且远离 3000 行 `size:check` 红线）。

use serde_json::Value;

use crate::agent::capabilities::TurnCapabilitySnapshot;
use crate::agent::capability_bridge::SkillDescriptor;
use crate::agent::context::{
    build_layered_turn_context_with_snapshot, join_non_empty_sections,
    render_native_messages_for_observation, render_provider_messages_for_observation,
    DefaultTurnContextBuilder, LayeredTurnContext, TurnContextBuilder,
};
use crate::agent::provider::{ProviderManager, ProviderMessage, ProviderRequestObservation};
use crate::agent::session::SessionSnapshot;

pub(crate) fn flatten_layered_input_messages(context: &LayeredTurnContext) -> Vec<ProviderMessage> {
    let mut messages = Vec::new();
    // 稳定系统前缀 (System Prefix)
    messages.extend(context.base_system_messages.clone());
    messages.extend(context.domain_profile_messages.clone());
    messages.extend(context.project_instruction_messages.clone());
    messages.extend(context.memory_messages.clone());
    // 单调历史对话 (Append-only Conversation Carry) 先行，确保长对话 KV Cache 稳定命中
    messages.extend(context.conversation_carry_messages.clone());
    // 当前轮次用户易变输入先于瞬态 <system-reminder>，确保 User_N 在下一轮落盘后仍复用前缀缓存
    messages.extend(context.volatile_input_messages.clone());
    // 易变上下文 (Volatile Context: 时间/Git分支/Focus/Goal/Skills) 作为尾部 <system-reminder>
    messages.extend(context.volatile_context_messages.clone());
    messages
}

pub(crate) fn flatten_layered_native_messages(context: &LayeredTurnContext) -> Vec<Value> {
    let mut messages = Vec::new();
    // 稳定系统前缀 (System Prefix)
    messages.extend(context.native_base_system_messages.clone());
    messages.extend(context.native_domain_profile_messages.clone());
    messages.extend(context.native_project_instruction_messages.clone());
    messages.extend(context.native_memory_messages.clone());
    // 单调历史对话 (Append-only Conversation Carry) 先行，确保长对话 KV Cache 稳定命中
    messages.extend(context.native_conversation_carry_messages.clone());
    // 当前轮次用户易变输入先于瞬态 <system-reminder>，确保 User_N 与协议 system 前缀唯一性均不被破坏
    messages.extend(context.native_volatile_input_messages.clone());
    // 易变上下文 (Volatile Context) 以 role=user <system-reminder> 置于请求尾部
    messages.extend(context.native_volatile_context_messages.clone());
    messages
}

/// 为 Prefix-Fork 上下文压缩构建会话的稳定系统前缀与前缀观测文本（兼容旧调用方，不含能力快照覆盖）。
#[cfg_attr(not(test), expect(dead_code, reason = "legacy compaction prefix helper retained for test parity"))]
pub(crate) fn stable_compaction_prefix(
    graph_name: &str,
    provider: &ProviderManager,
    session: &SessionSnapshot,
    harness_mode: pony_protocol::harness_mode::HarnessMode,
    planner_skills: &[SkillDescriptor],
    workspace_mode: Option<&str>,
) -> (Vec<ProviderMessage>, Vec<Value>, String, String) {
    stable_compaction_prefix_with_snapshot(
        graph_name,
        provider,
        session,
        harness_mode,
        planner_skills,
        workspace_mode,
        None,
    )
}

/// Wave 3：消费轮初冻结的 `TurnCapabilitySnapshot` 构建 Prefix-Fork 稳定前缀，
/// 保证压缩请求的 `stable_input_prefix` / `stable_native_prefix` 与主对话逐字节一致。
pub(crate) fn stable_compaction_prefix_with_snapshot(
    graph_name: &str,
    provider: &ProviderManager,
    session: &SessionSnapshot,
    harness_mode: pony_protocol::harness_mode::HarnessMode,
    planner_skills: &[SkillDescriptor],
    workspace_mode: Option<&str>,
    capability_snapshot: Option<&TurnCapabilitySnapshot>,
) -> (Vec<ProviderMessage>, Vec<Value>, String, String) {
    let mut retrieved =
        DefaultTurnContextBuilder.retrieve_context_state("", &[], workspace_mode, session, None, None);
    retrieved.turn_context.harness_mode = harness_mode;
    let layered = build_layered_turn_context_with_snapshot(
        graph_name,
        provider,
        &retrieved,
        planner_skills,
        capability_snapshot,
    );
    let stable_obs = build_request_observation_from_layered_context(&layered).stable_prefix_text;
    let semi_obs = if !layered.native_project_instruction_messages.is_empty()
        || !layered.native_memory_messages.is_empty()
    {
        join_non_empty_sections(&[
            render_native_messages_for_observation(&layered.native_project_instruction_messages),
            render_native_messages_for_observation(&layered.native_memory_messages),
        ])
    } else {
        join_non_empty_sections(&[
            render_provider_messages_for_observation(&layered.project_instruction_messages),
            render_provider_messages_for_observation(&layered.memory_messages),
        ])
    };
    let input_prefix = [
        layered.base_system_messages,
        layered.domain_profile_messages,
        layered.project_instruction_messages,
        layered.memory_messages,
    ]
    .concat();
    let native_prefix = [
        layered.native_base_system_messages,
        layered.native_domain_profile_messages,
        layered.native_project_instruction_messages,
        layered.native_memory_messages,
    ]
    .concat();
    (input_prefix, native_prefix, stable_obs, semi_obs)
}

pub(crate) fn build_request_observation_from_layered_context(
    context: &LayeredTurnContext,
) -> ProviderRequestObservation {
    let stable_prefix_text = if !context.native_base_system_messages.is_empty()
        || !context.native_domain_profile_messages.is_empty()
    {
        render_native_messages_for_observation(
            &[
                context.native_base_system_messages.clone(),
                context.native_domain_profile_messages.clone(),
            ]
            .concat(),
        )
    } else {
        render_provider_messages_for_observation(
            &[
                context.base_system_messages.clone(),
                context.domain_profile_messages.clone(),
            ]
            .concat(),
        )
    };
    let semi_stable_context_text = if !context.native_project_instruction_messages.is_empty()
        || !context.native_memory_messages.is_empty()
        || !context.native_conversation_carry_messages.is_empty()
        || !context.native_volatile_context_messages.is_empty()
    {
        join_non_empty_sections(&[
            render_native_messages_for_observation(&context.native_project_instruction_messages),
            render_native_messages_for_observation(&context.native_memory_messages),
            render_native_messages_for_observation(&context.native_conversation_carry_messages),
            render_native_messages_for_observation(&context.native_volatile_context_messages),
        ])
    } else {
        join_non_empty_sections(&[
            render_provider_messages_for_observation(&context.project_instruction_messages),
            render_provider_messages_for_observation(&context.memory_messages),
            render_provider_messages_for_observation(&context.conversation_carry_messages),
            render_provider_messages_for_observation(&context.volatile_context_messages),
        ])
    };
    let volatile_input_text = if context.native_volatile_input_messages.is_empty() {
        context.volatile_input_observation_text.clone()
    } else {
        render_native_messages_for_observation(&context.native_volatile_input_messages)
    };

    ProviderRequestObservation {
        stable_prefix_text,
        semi_stable_context_text,
        volatile_input_text,
        prefix_mutation_reasons: context.prefix_mutation_reasons.clone(),
        context_refresh_reason: context.context_refresh_reason.clone(),
        instruction_scope_sources: context.instruction_scope_sources.clone(),
        conversation_carry_mode: context.conversation_carry_mode.clone(),
        prompt_cache_key: None,
        structured_output: None,
    }
}

#[cfg(test)]
mod tests {
    use super::build_request_observation_from_layered_context;
    use crate::agent::context::LayeredTurnContext;
    use crate::agent::provider::{ProviderMessage, ProviderRole};
    use serde_json::json;

    #[test]
    fn observation_uses_native_branch_when_only_native_volatile_messages_present() {
        let context = LayeredTurnContext {
            volatile_context_messages: vec![ProviderMessage {
                role: ProviderRole::Developer,
                content: "normalized-volatile-should-not-win".to_string(),
            }],
            native_volatile_context_messages: vec![json!({
                "role": "developer",
                "content": "<system-reminder>\nEnvironment: cwd=/minimal\n</system-reminder>"
            })],
            ..Default::default()
        };
        let obs = build_request_observation_from_layered_context(&context);
        assert!(obs.semi_stable_context_text.contains("Environment: cwd=/minimal"));
        assert!(!obs.semi_stable_context_text.contains("normalized-volatile-should-not-win"));
    }

    #[test]
    fn observation_uses_native_branch_when_only_native_memory_messages_present() {
        let context = LayeredTurnContext {
            memory_messages: vec![ProviderMessage {
                role: ProviderRole::Developer,
                content: "normalized-memory-should-not-win".to_string(),
            }],
            native_memory_messages: vec![json!({
                "role": "developer",
                "content": "native-memory-entry"
            })],
            ..Default::default()
        };
        let obs = build_request_observation_from_layered_context(&context);
        assert!(obs.semi_stable_context_text.contains("native-memory-entry"));
        assert!(!obs.semi_stable_context_text.contains("normalized-memory-should-not-win"));
    }

    #[test]
    fn observation_falls_back_to_normalized_when_all_native_slices_empty() {
        let context = LayeredTurnContext {
            volatile_context_messages: vec![ProviderMessage {
                role: ProviderRole::Developer,
                content: "normalized-volatile-fallback".to_string(),
            }],
            ..Default::default()
        };
        let obs = build_request_observation_from_layered_context(&context);
        assert!(obs.semi_stable_context_text.contains("normalized-volatile-fallback"));
    }
}
