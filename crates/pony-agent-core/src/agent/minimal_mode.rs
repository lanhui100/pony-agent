//! 极简模式（`HarnessMode::Minimal`）在 `pony-agent-core` 中的核心运行时适配。
//!
//! 刻意独立于 `context.rs` 与 `turn_stream.rs`（遵循 `size:check` 规模约束），集中收口：
//! 1. 有效 `HarnessMode` 解析（单轮显式 > 会话覆盖 > `AppSettings` > `Standard`）。
//! 2. 有效 `ToolSurfacePolicy` 交集计算（绝不放宽既有子代理/父级限制）。
//! 3. 极简分层 `TurnPromptContent` 组装（保留 `"You are Pony Agent"` 前缀，跳过 Team/Domain/Semistable/Memory/Goal/Todo/Plan/Skill）。
//! 4. Freehand 风格单行只读状态 Meter 生成。
//! 5. 极简模式下的连续同工具失败上限放宽（防止 `Run` 调试循环误熔断）。

use crate::agent::app_settings::AppSettingsStore;
use crate::agent::context::{RetrievedContextState, VolatileNotes};
use crate::agent::provider::ProviderManager;
use crate::agent::runtime::ToolSurfacePolicy;
use crate::agent::session::{last_context_input_tokens, SessionSnapshot};
use crate::agent::turn_prompt_content::TurnPromptContent;
use pony_protocol::harness_mode::{minimal_mode_allowed_tools, HarnessMode, VisionInputSupport};
use pony_tools::minimal_prompt::{
    build_minimal_volatile_body, minimal_base_prompt, MinimalVolatileContextInput,
};

/// 极简模式下同工具连续失败上限下界：探索与编译调试高度集中在 `Run`，避免 4 次非零退出误杀。
pub(crate) const MINIMAL_MODE_MAX_CONSECUTIVE_SAME_TOOL_FAILURES: usize = 12;

/// 解析本轮生效的 `HarnessMode`（显式入参 > 会话级覆盖 > 全局设置 > `Standard`）。
pub(crate) fn resolve_turn_harness_mode(
    session_id: Option<&str>,
    explicit: Option<HarnessMode>,
) -> HarnessMode {
    if let Some(mode) = explicit {
        return mode;
    }
    if let Some(session_mode) = session_id.and_then(pony_tools::harness_mode::session_harness_mode)
    {
        return session_mode;
    }
    let fallback = AppSettingsStore::new().load_view().harness_mode;
    pony_tools::harness_mode::resolve_harness_mode(session_id, explicit, fallback)
}

/// 解析会话级（用于后台压缩等无 `TurnInput` 路径）生效的 `HarnessMode`。
pub(crate) fn resolve_session_harness_mode(session_id: &str) -> HarnessMode {
    resolve_turn_harness_mode(Some(session_id), None)
}

/// 计算本轮生效的工具面策略：
/// - `Standard`：原样沿用 `base`。
/// - `Minimal`：与极简白名单（`Run`/`Read`/`Edit`/`Write` + 视觉路由时 `ViewImage`）取交集，
///   严格保留 `base` 的 `denied_tools` 与更窄的 `allowed_tools`，绝不放宽子代理限制。
pub(crate) fn effective_tool_surface_policy(
    base: &ToolSurfacePolicy,
    mode: HarnessMode,
    vision: VisionInputSupport,
) -> ToolSurfacePolicy {
    if !mode.is_minimal() {
        return base.clone();
    }
    let minimal_allowed = minimal_mode_allowed_tools(vision);
    let intersected: Vec<String> = minimal_allowed
        .into_iter()
        .filter(|tool| base.is_allowed(tool))
        .collect();
    ToolSurfacePolicy {
        allowed_tools: Some(intersected),
        denied_tools: base.denied_tools.clone(),
    }
}

/// 极简模式下的连续同工具失败熔断阈值。
pub(crate) fn effective_max_consecutive_same_tool_failures(
    base_limit: usize,
    mode: HarnessMode,
) -> usize {
    if mode.is_minimal() {
        base_limit.max(MINIMAL_MODE_MAX_CONSECUTIVE_SAME_TOOL_FAILURES)
    } else {
        base_limit
    }
}

/// 生成 Freehand 风格的单行只读状态 Meter（只报客观状态，不附带行为规则）。
pub(crate) fn build_minimal_meter_line(
    provider: &ProviderManager,
    session: &SessionSnapshot,
) -> String {
    let turn_number = session.turn_trace_history.len().saturating_add(1);
    let mut parts = vec![format!("[meter] turn {turn_number}")];

    match (
        last_context_input_tokens(session),
        provider.context_window_tokens(),
    ) {
        (Some(used), Some(window)) if window > 0 => {
            let pct = (u128::from(used) * 100 + u128::from(window) / 2) / u128::from(window);
            parts.push(format!("context {used}/{window} tokens ({pct}%)"));
        }
        (None, Some(window)) if window > 0 => {
            parts.push(format!("context 0/{window} tokens (0%)"));
        }
        (Some(used), None) => {
            parts.push(format!("context {used} tokens"));
        }
        _ => {}
    }

    let total_in: u64 = session
        .turn_trace_history
        .iter()
        .filter_map(|record| record.input_tokens)
        .fold(0u64, u64::saturating_add);
    let total_cached: u64 = session
        .turn_trace_history
        .iter()
        .filter_map(|record| record.cache_hit_input_tokens)
        .fold(0u64, u64::saturating_add);
    let total_out: u64 = session
        .turn_trace_history
        .iter()
        .filter_map(|record| record.output_tokens)
        .fold(0u64, u64::saturating_add);
    if total_in > 0 || total_out > 0 {
        parts.push(format!(
            "total in {total_in} (cached {total_cached}) out {total_out}"
        ));
    }

    parts.join(" | ")
}

/// 为极简模式构造单源 `TurnPromptContent`：
/// - `base`：若宿主显式配置 `immutable_system_prompt` 则优先保留，否则使用极简稳定提示词（不含 `TEAM_POLICY_TEMPLATE`）
/// - `domain_profile` / `semistable` / `memory`：全空（彻底省去 `AGENTS.md` 与 Skill 目录）
/// - `volatile`：仅保留最小 `Environment` + 可选图片能力提示 + 单行只读 Meter
pub(crate) fn build_minimal_turn_prompt_content(
    provider: &ProviderManager,
    retrieved: &RetrievedContextState,
    image_note: Option<&str>,
    meter_line: Option<&str>,
    immutable_system_prompt: Option<&str>,
) -> TurnPromptContent {
    let vision = VisionInputSupport::from(provider.supports_image_input());
    let env_info = retrieved.session_context.env_info.as_ref();
    let git_branch = env_info.and_then(|env| {
        env.is_git_repo
            .then(|| env.git_branch.as_deref().unwrap_or("detached"))
    });
    let volatile_body = build_minimal_volatile_body(&MinimalVolatileContextInput {
        cwd: env_info.map(|env| env.cwd.as_str()),
        platform: env_info.map(|env| env.platform.as_str()),
        shell: env_info.and_then(|env| env.shell.as_deref()),
        git_branch,
        meter_line,
        image_note,
    });
    let base_prompt = immutable_system_prompt
        .map_or_else(|| minimal_base_prompt(vision).to_string(), str::to_string);
    TurnPromptContent {
        base: vec![base_prompt],
        domain_profile: Vec::new(),
        semistable: Vec::new(),
        memory: Vec::new(),
        volatile: VolatileNotes::from_parts(volatile_body, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_policy_intersects_base_restrictions_without_escalating() {
        let unrestricted = ToolSurfacePolicy::default();
        let minimal_no_vision = effective_tool_surface_policy(
            &unrestricted,
            HarnessMode::Minimal,
            VisionInputSupport::Unsupported,
        );
        assert!(minimal_no_vision.is_allowed("Run"));
        assert!(minimal_no_vision.is_allowed("Read"));
        assert!(minimal_no_vision.is_allowed("Edit"));
        assert!(minimal_no_vision.is_allowed("Write"));
        assert!(!minimal_no_vision.is_allowed("ViewImage"));
        assert!(!minimal_no_vision.is_allowed("subagent"));
        assert!(!minimal_no_vision.is_allowed("TodoWrite"));

        let restricted_base = ToolSurfacePolicy {
            allowed_tools: Some(vec!["Read".to_string(), "TodoWrite".to_string()]),
            denied_tools: vec!["Write".to_string()],
        };
        let intersected = effective_tool_surface_policy(
            &restricted_base,
            HarnessMode::Minimal,
            VisionInputSupport::Supported,
        );
        assert!(intersected.is_allowed("Read"));
        assert!(!intersected.is_allowed("Run"));
        assert!(!intersected.is_allowed("Write"));
        assert!(!intersected.is_allowed("TodoWrite"));
        assert!(!intersected.is_allowed("ViewImage"));
    }

    #[test]
    fn effective_same_tool_failure_limit_relaxes_only_in_minimal_mode() {
        assert_eq!(
            effective_max_consecutive_same_tool_failures(4, HarnessMode::Standard),
            4
        );
        assert_eq!(
            effective_max_consecutive_same_tool_failures(4, HarnessMode::Minimal),
            MINIMAL_MODE_MAX_CONSECUTIVE_SAME_TOOL_FAILURES
        );
        assert_eq!(
            effective_max_consecutive_same_tool_failures(16, HarnessMode::Minimal),
            16
        );
    }

    #[test]
    fn minimal_prompt_and_compaction_prefix_stay_minimal_and_ordered() {
        use crate::agent::config::{
            ProviderModelCapabilities, ResolvedProviderSelection, ThinkingParamPattern,
        };
        use crate::agent::context::{
            stable_compaction_prefix, DefaultTurnContextBuilder, TurnContextBuilder,
        };
        use crate::agent::session::{
            build_missing_run_control_audit_summary, HistoryStateAuditSummary, SessionSnapshot,
            TurnTraceRecord,
        };
        use pony_protocol::provider_types::{ProviderAuthType, ProviderProtocol};

        let provider = ProviderManager::new(ResolvedProviderSelection {
            requested_name: "test-provider".to_string(),
            provider_name: "test-provider".to_string(),
            protocol: ProviderProtocol::OpenAiCompletions,
            base_url: "https://example.invalid/v1".to_string(),
            auth_type: ProviderAuthType::Auto,
            api_key_env_var: "TEST_API_KEY".to_string(),
            api_key: Some("test-key".to_string()),
            model: "test-model".to_string(),
            temperature: 0.2,
            max_output_tokens: 4096,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            capabilities: ProviderModelCapabilities {
                supports_tools: true,
                supports_streaming: true,
                supports_image_input: false,
                context_window_tokens: Some(128_000),
                ..Default::default()
            },
            thinking_param_pattern: ThinkingParamPattern::None,
        });
        let session = SessionSnapshot {
            display_history: Vec::new(),
            replace_generation: 0,
            conversation_id: "session-minimal-1".to_string(),
            title: "Minimal Test".to_string(),
            summary: String::new(),
            history: Vec::new(),
            attachment_assets: Vec::new(),
            provider_native_transcript: Vec::new(),
            turn_trace_history: vec![TurnTraceRecord {
                turn_id: "t-1".to_string(),
                input_tokens: Some(1000),
                cache_hit_input_tokens: Some(400),
                output_tokens: Some(250),
                ..Default::default()
            }],
            long_term_memory_entries: Vec::new(),
            memory_write_evidence: Vec::new(),
            memory_write_hook_trace_records: Vec::new(),
            history_state_evidence: Vec::new(),
            history_state_audit_summary: HistoryStateAuditSummary::default(),
            run_control_audit_summary: build_missing_run_control_audit_summary(),
            turn_count: 1,
            last_referenced_file: None,
            updated_at_ms: 0,
            history_nodes: Vec::new(),
            history_branches: Vec::new(),
            history_cursor: Default::default(),
            resolved_node_id: None,
            latest_node_id: None,
            env_info: None,
            workspace_id: None,
            last_compacted_trace_turn_id: None,
        };

        let meter = build_minimal_meter_line(&provider, &session);
        assert!(meter.starts_with("[meter] turn 2 | context "));
        assert!(meter.contains("total in 1000 (cached 400) out 250"));

        let retrieved = DefaultTurnContextBuilder.retrieve_context_state(
            "hello",
            &[],
            None,
            &session,
            None,
            None,
        );
        let content = build_minimal_turn_prompt_content(
            &provider,
            &retrieved,
            None,
            Some(meter.as_str()),
            None,
        );
        assert_eq!(content.base.len(), 1);
        assert!(content.base[0].starts_with("You are Pony Agent"));
        assert!(content.domain_profile.is_empty());
        assert!(content.semistable.is_empty());
        assert!(content.memory.is_empty());
        let volatile_text = content.volatile.render(None);
        assert!(volatile_text.contains("[meter] turn 2"));

        let (input_prefix, native_prefix, _stable_obs, _semi_obs) =
            stable_compaction_prefix("test-graph", &provider, &session, HarnessMode::Minimal, &[], None);
        assert_eq!(input_prefix.len(), 1);
        assert!(input_prefix[0].content.starts_with("You are Pony Agent"));
        assert_eq!(native_prefix.len(), 1);
    }

    #[test]
    fn standard_mode_preserves_base_tool_surface_zero_regression() {
        let base = ToolSurfacePolicy {
            allowed_tools: Some(vec![
                "Read".to_string(),
                "TodoWrite".to_string(),
                "subagent".to_string(),
            ]),
            denied_tools: vec!["Run".to_string()],
        };
        let resolved = effective_tool_surface_policy(
            &base,
            HarnessMode::Standard,
            VisionInputSupport::Unsupported,
        );
        assert_eq!(resolved.allowed_tools, base.allowed_tools);
        assert_eq!(resolved.denied_tools, base.denied_tools);
    }

    #[test]
    fn vision_capable_provider_enables_view_image_in_minimal_mode() {
        use crate::agent::config::{
            ProviderModelCapabilities, ResolvedProviderSelection, ThinkingParamPattern,
        };
        use crate::agent::context::{DefaultTurnContextBuilder, TurnContextBuilder};
        use crate::agent::session::{
            build_missing_run_control_audit_summary, HistoryStateAuditSummary, SessionSnapshot,
        };
        use pony_protocol::provider_types::{ProviderAuthType, ProviderProtocol};

        let vision_provider = ProviderManager::new(ResolvedProviderSelection {
            requested_name: "vision-provider".to_string(),
            provider_name: "vision-provider".to_string(),
            protocol: ProviderProtocol::OpenAiCompletions,
            base_url: "https://example.invalid/v1".to_string(),
            auth_type: ProviderAuthType::Auto,
            api_key_env_var: "TEST_API_KEY".to_string(),
            api_key: Some("test-key".to_string()),
            model: "vision-model".to_string(),
            temperature: 0.2,
            max_output_tokens: 4096,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            capabilities: ProviderModelCapabilities {
                supports_tools: true,
                supports_streaming: true,
                supports_image_input: true,
                context_window_tokens: Some(128_000),
                ..Default::default()
            },
            thinking_param_pattern: ThinkingParamPattern::None,
        });

        let vision = VisionInputSupport::from(vision_provider.supports_image_input());
        assert_eq!(vision, VisionInputSupport::Supported);
        let policy = effective_tool_surface_policy(
            &ToolSurfacePolicy::default(),
            HarnessMode::Minimal,
            vision,
        );
        assert!(policy.is_allowed("ViewImage"));
        assert!(policy.is_allowed("Run"));
        assert!(!policy.is_allowed("TodoWrite"));
        assert!(minimal_base_prompt(vision).contains("ViewImage"));

        let pinned = build_minimal_turn_prompt_content(
            &vision_provider,
            &DefaultTurnContextBuilder.retrieve_context_state(
                "hi",
                &[],
                None,
                &SessionSnapshot {
                    display_history: Vec::new(),
                    replace_generation: 0,
                    conversation_id: "session-minimal-immutable".to_string(),
                    title: "Immutable Test".to_string(),
                    summary: String::new(),
                    history: Vec::new(),
                    attachment_assets: Vec::new(),
                    provider_native_transcript: Vec::new(),
                    turn_trace_history: Vec::new(),
                    long_term_memory_entries: Vec::new(),
                    memory_write_evidence: Vec::new(),
                    memory_write_hook_trace_records: Vec::new(),
                    history_state_evidence: Vec::new(),
                    history_state_audit_summary: HistoryStateAuditSummary::default(),
                    run_control_audit_summary: build_missing_run_control_audit_summary(),
                    turn_count: 0,
                    last_referenced_file: None,
                    updated_at_ms: 0,
                    history_nodes: Vec::new(),
                    history_branches: Vec::new(),
                    history_cursor: Default::default(),
                    resolved_node_id: None,
                    latest_node_id: None,
                    env_info: None,
                    workspace_id: None,
                    last_compacted_trace_turn_id: None,
                },
                None,
                None,
            ),
            None,
            None,
            Some("You are a custom immutable host agent."),
        );
        assert_eq!(pinned.base, vec!["You are a custom immutable host agent.".to_string()]);
    }
}
