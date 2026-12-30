use pony_agent_core::agent::provider::{
    build_anthropic_test_request_payload, extract_anthropic_usage_from_sse_payload,
};
use pony_agent_core::agent::workspace_hotloader::get_global_workspace_hotloader;
use std::fs;

#[test]
fn red_test_workspace_hotloader_session_preservation_in_context() {
    let temp_dir = std::env::temp_dir().join(format!("test_hotloader_{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    fs::create_dir_all(&temp_dir).expect("create temp dir");
    let agents_md = temp_dir.join("AGENTS.md");
    fs::write(&agents_md, "# Rules Baseline v1").expect("write AGENTS.md");

    let hotloader = get_global_workspace_hotloader();
    let session_id = "test-session-cache-preservation";

    // 第一次调用：建立基线
    let (prefix1, notice1) = hotloader.resolve_session_prompt_context(session_id, 1, &temp_dir);
    assert!(prefix1.contains("# Rules Baseline v1"));
    assert!(notice1.is_none());

    // 模拟 mid-turn 用户修改了 AGENTS.md
    fs::write(&agents_md, "# Rules Baseline v2 Modified").expect("write modified AGENTS.md");

    // 第二次调用：静态前缀必须严格相等（确保 KV Cache 稳定命中！），增量以 Notice 出现
    let (prefix2, notice2) = hotloader.resolve_session_prompt_context(session_id, 2, &temp_dir);
    assert_eq!(prefix1, prefix2, "头部静态前缀必须严格一致，禁止篡改头部导致全量 KV Cache 失效");
    assert!(notice2.is_some(), "中途修改必须以 notice 形式通知");
    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn red_test_anthropic_usage_extracts_cache_tokens() {
    let raw_sse = "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":20,\"cache_creation_input_tokens\":100,\"cache_read_input_tokens\":350}}\n\n";
    let usage = extract_anthropic_usage_from_sse_payload(raw_sse);
    assert_eq!(usage.cache_hit_input_tokens, Some(350), "必须正确提取 Anthropic cache_read_input_tokens");
    assert_eq!(usage.cache_hit_source.as_deref(), Some("usage.cache_read_input_tokens"));
}

#[test]
fn red_test_anthropic_system_request_injects_cache_control() {
    let payload = build_anthropic_test_request_payload("You are Pony Agent", "Hello");
    // 检查 system 字段中是否包含 cache_control
    let system_val = &payload["system"];
    let contains_cache_control = match system_val {
        serde_json::Value::Array(arr) => arr.iter().any(|b| b.get("cache_control").is_some()),
        _ => false,
    };
    assert!(contains_cache_control, "Anthropic 系统提示词必须注入 cache_control 标记");
}

#[test]
fn test_prefix_mutation_reasons_real_collection() {
    use pony_agent_core::agent::context::*;
    use pony_agent_core::agent::provider::PrefixMutationReason;

    let session_context = SessionContext {
        conversation_id: "conv-1".to_string(),
        title: "Session Title".to_string(),
        summary: "Prior summary".to_string(),
        recent_history: Vec::new(),
        recent_attachment_assets: Vec::new(),
        turn_count: 101,
        last_referenced_file: None,
        env_info: None,
        last_compacted_trace_turn_id: None,
    };
    let retrieved = RetrievedContextState {
        turn_context: TurnContext {
            user_message: "hello".to_string(),
            images: Vec::new(),
            references_image: false,
            workspace_mode: None,
                harness_mode: pony_protocol::harness_mode::HarnessMode::Standard,
                meter_line: None,
                execution_boundary_summary: None,
                client_surface: None,
                turn_time_snapshot: None,
        },
        session_context,
        run_state: RunState {
            run_id: Some("run-1".to_string()),
            goal: Some("Test Goal".to_string()),
            phase: None,
            active_turn_id: None,
            last_completed_turn_id: None,
            resume_count: None,
            last_decision_summary: None,
            execution_checkpoint_status: None,
            execution_checkpoint_phase: None,
        },
        long_term_memory: LongTermMemory::default(),
        transcript: TranscriptContext::default(),
    };

    let reasons = pony_agent_core::agent::context::collect_prefix_mutation_reasons(&retrieved, &[], None, Some("history truncated"), false);
    assert!(reasons.contains(&PrefixMutationReason::SessionSummaryChanged), "必须捕获 SessionSummaryChanged");
    assert!(reasons.contains(&PrefixMutationReason::RunGoalChanged), "必须捕获 RunGoalChanged");
    assert!(reasons.contains(&PrefixMutationReason::HistoryBoundaryShifted), "必须捕获 HistoryBoundaryShifted");
}

#[test]
fn test_cross_turn_native_prefix_is_byte_identical_with_trailing_system_reminder() {
    use pony_agent_core::agent::compression::{
        compact_native_transcript_with_summary, wrap_summary_to_message,
    };
    use pony_agent_core::agent::config::{
        ProviderModelCapabilities, ResolvedProviderSelection, ThinkingParamPattern,
    };
    use pony_agent_core::agent::context::{DefaultTurnContextBuilder, TurnContextBuilder};
    use pony_agent_core::agent::provider::{ProviderAuthType, ProviderManager, ProviderProtocol};
    use pony_agent_core::agent::session::{EnvironmentInfo, SessionStore, TurnHistoryMessage};
    use serde_json::json;

    let provider = ProviderManager::new(ResolvedProviderSelection {
        requested_name: "deepseek".to_string(),
        provider_name: "deepseek".to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url: "https://example.invalid/v1".to_string(),
        auth_type: ProviderAuthType::Auto,
        api_key_env_var: "DEEPSEEK_API_KEY".to_string(),
        api_key: Some("test-key".to_string()),
        model: "deepseek-chat".to_string(),
        temperature: 0.2,
        max_output_tokens: 4096,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities {
            context_window_tokens: Some(128_000),
            supports_tools: true,
            supports_streaming: true,
            supports_image_input: false,
            supports_reasoning: true,
            ..Default::default()
        },
        thinking_param_pattern: ThinkingParamPattern::EffortStandard,
    });
    let builder = DefaultTurnContextBuilder;
    let sid = "cache-stability-e2e";
    let store = SessionStore::memory_only();

    // 模拟 Turn 1（已带环境变量）：[System..., User_1, <system-reminder>_1]
    {
        let mut snap = store.snapshot_at_readonly(Some(sid), None, &[]);
        snap.env_info = Some(EnvironmentInfo {
            cwd: "/tmp/ws".to_string(),
            platform: "linux".to_string(),
            shell: Some("bash".to_string()),
            os_version: None,
            current_date: "2026-11-27".to_string(),
            timezone: Some("UTC".to_string()),
            is_git_repo: true,
            git_branch: Some("main".to_string()),
        });
        snap.turn_count = 1;
        snap.last_referenced_file = Some("a.rs".to_string());
        let r1 = builder.retrieve_context_state("第一步读配置", &[], Some("coding"), &snap, None, None);
        let req1 = builder.build_request("coding", &provider, &r1, &[]);
        let u1_pos = req1
            .native_messages
            .iter()
            .position(|m| m["content"] == "第一步读配置")
            .unwrap();
        let prefix1 = &req1.native_messages[..=u1_pos];

        // 模拟 Turn 1 落盘 + 切换瞬态上下文进入 Turn 2
        snap.history = vec![
            TurnHistoryMessage {
                role: "user".to_string(),
                content: "第一步读配置".to_string(),
                ..Default::default()
            },
            TurnHistoryMessage {
                role: "assistant".to_string(),
                content: "配置已读取".to_string(),
                ..Default::default()
            },
        ];
        snap.provider_native_transcript = vec![
            json!({ "role": "user", "content": "第一步读配置" }),
            json!({ "role": "assistant", "content": "配置已读取", "reasoning_content": "ok" }),
        ];
        snap.turn_count = 2;
        snap.last_referenced_file = Some("b.rs".to_string());
        let r2 = builder.retrieve_context_state("第二步改代码", &[], Some("coding"), &snap, None, None);
        let req2 = builder.build_request("coding", &provider, &r2, &[]);

        // Turn 2 中到 User_1 为止的原生前缀必须与 Turn 1 到 User_1 逐消息全等（KV Cache 命中前提）
        assert_eq!(
            &req2.native_messages[..=u1_pos],
            prefix1,
            "Turn 2 的 [System + User_1] 前缀必须与 Turn 1 字节级完全一致"
        );
        // Volatile 必须作为 role=user 的 <system-reminder> 在尾部，对话中后部绝无 role=system
        let last = req2.native_messages.last().unwrap();
        assert_eq!(last["role"], "user");
        assert!(last["content"].as_str().unwrap().starts_with("<system-reminder>"));
        assert!(!req2.native_messages[u1_pos..]
            .iter()
            .any(|m| m["role"] == "system"));

        // 验证压缩注入 <session_summary> 后 native_tool_flow 请求能直接读到摘要
        let wrapped_summary = wrap_summary_to_message("<session_summary>goal: keep ctx</session_summary>");
        snap.provider_native_transcript = compact_native_transcript_with_summary(
            &snap.provider_native_transcript,
            1,
            Some(&wrapped_summary.content),
        );
        let r3 = builder.retrieve_context_state("第三步验收", &[], Some("coding"), &snap, None, None);
        let req3 = builder.build_request("coding", &provider, &r3, &[]);
        assert!(req3.native_messages.iter().any(|m| {
            m["content"]
                .as_str()
                .is_some_and(|c| c.contains("<session_summary>"))
        }));
    }
}

/// B1797122413219 正向不变量：当 Turn 1 实际发出的尾部 `<system-reminder>` 原样落盘进
/// `provider_native_transcript` 时，`req1.native_messages` 必须 100% 成为 `req2.native_messages` 的逐字节真前缀。
#[test]
fn prompt_cache_persisted_tail_reminder_preserves_full_turn1_prefix() {
    use pony_agent_core::agent::config::{
        ProviderModelCapabilities, ResolvedProviderSelection, ThinkingParamPattern,
    };
    use pony_agent_core::agent::context::{DefaultTurnContextBuilder, TurnContextBuilder};
    use pony_agent_core::agent::provider::{ProviderAuthType, ProviderManager, ProviderProtocol};
    use pony_agent_core::agent::session::{EnvironmentInfo, SessionStore};
    use serde_json::json;

    let provider = ProviderManager::new(ResolvedProviderSelection {
        requested_name: "deepseek".to_string(),
        provider_name: "deepseek".to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url: "https://example.invalid/v1".to_string(),
        auth_type: ProviderAuthType::Auto,
        api_key_env_var: "DEEPSEEK_API_KEY".to_string(),
        api_key: Some("test-key".to_string()),
        model: "deepseek-chat".to_string(),
        temperature: 0.2,
        max_output_tokens: 4096,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities {
            supports_tools: true,
            supports_image_input: false,
            supports_reasoning: true,
            ..Default::default()
        },
        thinking_param_pattern: ThinkingParamPattern::EffortStandard,
    });
    let builder = DefaultTurnContextBuilder;
    let store = SessionStore::memory_only();
    let sid = "cache-audit-session-persisted";

    let mut snap = store.snapshot_at_readonly(Some(sid), None, &[]);
    snap.env_info = Some(EnvironmentInfo {
        cwd: "/tmp/ws".to_string(),
        platform: "linux".to_string(),
        shell: Some("bash".to_string()),
        os_version: None,
        current_date: "2026-12-13".to_string(),
        timezone: Some("UTC".to_string()),
        is_git_repo: true,
        git_branch: Some("main".to_string()),
    });
    snap.turn_count = 1;
    snap.last_referenced_file = Some("src/lib.rs".to_string());

    let r1 = builder.retrieve_context_state("第一步排查缓存", &[], Some("coding"), &snap, None, None);
    let req1 = builder.build_request("coding", &provider, &r1, &[]);
    let u1_pos = req1
        .native_messages
        .iter()
        .position(|m| m["content"] == "第一步排查缓存")
        .expect("req1 应包含 User_1");
    assert!(
        req1.native_messages.len() > u1_pos + 1,
        "Turn 1 在 User_1 后应携带尾部 <system-reminder>"
    );
    let turn1_tail_reminder = req1.native_messages[u1_pos + 1].clone();
    assert!(
        turn1_tail_reminder["content"]
            .as_str()
            .is_some_and(|c| c.starts_with("<system-reminder>")),
        "User_1 后的消息应为尾部 <system-reminder>"
    );

    let mut snap_persisted = snap.clone();
    snap_persisted.provider_native_transcript = vec![
        json!({ "role": "user", "content": "第一步排查缓存" }),
        turn1_tail_reminder,
        json!({ "role": "assistant", "content": "已定位根因" }),
    ];
    snap_persisted.turn_count = 2;
    let r2 = builder.retrieve_context_state("第二步验证", &[], Some("coding"), &snap_persisted, None, None);
    let req2 = builder.build_request("coding", &provider, &r2, &[]);
    let common_prefix = req1
        .native_messages
        .iter()
        .zip(req2.native_messages.iter())
        .take_while(|(x, y)| x == y)
        .count();
    assert_eq!(
        common_prefix,
        req1.native_messages.len(),
        "持久化尾部 <system-reminder> 后，Turn 1 全量消息前缀必须在 Turn 2 中 100% 保持逐字节一致"
    );
}

/// Wave 1 正向红基线（`#[ignore]`，不锁死缺陷）：
/// 工具输出长度处于 `8,193..=12,000` 区间时，轮内发送与跨轮 `prune_native_messages_in_place`
/// 回放形态必须一致；Wave 1 统一 `PROVIDER_FOLLOWUP` 与 `TRANSCRIPT` 预算后去掉 `#[ignore]` 转绿。
#[test]
fn red_wave1_tool_result_over_8192_stays_stable_between_followup_and_transcript_prune() {
    use pony_protocol::tool_pruner::{prune_native_messages_in_place, split_head_tail, PruneBudget};
    use serde_json::json;

    let payload = "x".repeat(9_000);
    // 轮内 follow-up（12k 预算）发送原文（未裁剪）
    assert!(
        split_head_tail(&payload, PruneBudget::PROVIDER_FOLLOWUP).is_none(),
        "9,000 字符在 PROVIDER_FOLLOWUP 预算内原文发送"
    );
    let mut replay = vec![json!({
        "role": "tool",
        "tool_call_id": "call_1",
        "content": payload,
    })];
    prune_native_messages_in_place(&mut replay);
    assert_eq!(
        replay[0]["content"].as_str(),
        Some(payload.as_str()),
        "跨轮 transcript 回放不得改写轮内已发送的工具结果字节形态"
    );
}

/// Wave 3 跨会话前缀共享契约：
/// 同工作区下不同 `session_id` 的请求在 `User_1` 之前必须共享完整系统前缀（`semistable` 不嵌入 `session_id`）。
#[test]
fn red_wave3_cross_session_same_workspace_shares_prefix_up_to_user1() {
    use pony_agent_core::agent::config::{
        ProviderModelCapabilities, ResolvedProviderSelection, ThinkingParamPattern,
    };
    use pony_agent_core::agent::context::{DefaultTurnContextBuilder, TurnContextBuilder};
    use pony_agent_core::agent::provider::{ProviderAuthType, ProviderManager, ProviderProtocol};
    use pony_agent_core::agent::session::{EnvironmentInfo, SessionStore};

    let provider = ProviderManager::new(ResolvedProviderSelection {
        requested_name: "deepseek".to_string(),
        provider_name: "deepseek".to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url: "https://example.invalid/v1".to_string(),
        auth_type: ProviderAuthType::Auto,
        api_key_env_var: "DEEPSEEK_API_KEY".to_string(),
        api_key: Some("test-key".to_string()),
        model: "deepseek-chat".to_string(),
        temperature: 0.2,
        max_output_tokens: 4096,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities {
            supports_tools: true,
            supports_image_input: false,
            supports_reasoning: true,
            ..Default::default()
        },
        thinking_param_pattern: ThinkingParamPattern::EffortStandard,
    });
    let builder = DefaultTurnContextBuilder;
    let store = SessionStore::memory_only();
    let make_env = || EnvironmentInfo {
        cwd: "/tmp/ws".to_string(),
        platform: "linux".to_string(),
        shell: Some("bash".to_string()),
        os_version: None,
        current_date: "2026-12-13".to_string(),
        timezone: Some("UTC".to_string()),
        is_git_repo: true,
        git_branch: Some("main".to_string()),
    };

    let mut snap_a = store.snapshot_at_readonly(Some("cache-cross-a"), None, &[]);
    snap_a.env_info = Some(make_env());
    snap_a.turn_count = 1;
    let r_a = builder.retrieve_context_state("第一步排查缓存", &[], Some("coding"), &snap_a, None, None);
    let req_a = builder.build_request("coding", &provider, &r_a, &[]);

    let mut snap_b = store.snapshot_at_readonly(Some("cache-cross-b"), None, &[]);
    snap_b.env_info = Some(make_env());
    snap_b.turn_count = 1;
    let r_b = builder.retrieve_context_state("第一步排查缓存", &[], Some("coding"), &snap_b, None, None);
    let req_b = builder.build_request("coding", &provider, &r_b, &[]);

    let u1_pos = req_a
        .native_messages
        .iter()
        .position(|m| m["content"] == "第一步排查缓存")
        .expect("req_a 应包含 User_1");
    let common_prefix = req_a
        .native_messages
        .iter()
        .zip(req_b.native_messages.iter())
        .take_while(|(x, y)| x == y)
        .count();
    assert!(
        common_prefix >= u1_pos,
        "同工作区跨会话应在 User_1 之前共享完整系统前缀（common={common_prefix}, u1_pos={u1_pos}）"
    );
}


/// Phase 1 契约：TurnEvent::RuntimeReminder 仅投影进 `provider_native_transcript`（role=user），
/// 绝不污染面向 UI 的 `history`。
#[test]
fn phase1_runtime_reminder_projects_to_native_transcript_without_ui_history_pollution() {
    use pony_protocol::turn_event::TurnEvent;
    use pony_storage::session::event_projection::derive_session_projections;

    let reminder = "<system-reminder>\nEnvironment: cwd=/tmp/ws, git branch=main\n</system-reminder>";
    let events = vec![
        (1, "main".to_string(), TurnEvent::TurnStart { turn_id: "t1".to_string() }),
        (2, "main".to_string(), TurnEvent::UserMessage {
            turn_id: "t1".to_string(),
            text: "排查缓存命中率".to_string(),
            attachments: vec![],
            role: None,
            display_text: None,
        }),
        (3, "main".to_string(), TurnEvent::RuntimeReminder {
            turn_id: "t1".to_string(),
            text: reminder.to_string(),
        }),
        (4, "main".to_string(), TurnEvent::AssistantMessage {
            turn_id: "t1".to_string(),
            step: 0,
            text: "已定位根因".to_string(),
            reasoning_content: None,
            usage: None,
            chunk_missing: None,
            tool_calls: vec![],
            interrupted: None,
            protocol_replay_state: None,
        }),
        (5, "main".to_string(), TurnEvent::TurnEnd {
            turn_id: "t1".to_string(),
            reason: pony_protocol::turn_event::TurnEndReason::Completed,
            stop_reason: None,
            turn_duration_ms: None,
            error: None,
            failure_code: None,
        }),
    ];

    let derived = derive_session_projections(&events);
    // UI history must only have user + assistant (2 messages), zero <system-reminder>
    assert_eq!(derived.history.len(), 2);
    assert!(!derived.history.iter().any(|m| m.content.contains("<system-reminder>")));
    // Native transcript must preserve [User_1, <system-reminder>, Assistant_1]
    assert_eq!(derived.provider_native_transcript.len(), 3);
    assert_eq!(derived.provider_native_transcript[0]["content"], "排查缓存命中率");
    assert_eq!(derived.provider_native_transcript[1]["role"], "user");
    assert_eq!(derived.provider_native_transcript[1]["content"], reminder);
    assert_eq!(derived.provider_native_transcript[2]["role"], "assistant");
}

/// Phase 1 契约：相邻轮次 `<system-reminder>` 内容未变时自动去重，变更时追加新提醒，
/// 两种情况均保持 Turn N 全量消息前缀在 Turn N+1 中 100% 逐字节一致。
#[test]
fn phase1_system_reminder_deduplicates_when_unchanged_and_emits_on_change() {
    use pony_agent_core::agent::config::{
        ProviderModelCapabilities, ResolvedProviderSelection, ThinkingParamPattern,
    };
    use pony_agent_core::agent::context::{DefaultTurnContextBuilder, TurnContextBuilder};
    use pony_agent_core::agent::provider::{ProviderAuthType, ProviderManager, ProviderProtocol};
    use pony_agent_core::agent::session::{EnvironmentInfo, SessionStore};
    use serde_json::json;

    let provider = ProviderManager::new(ResolvedProviderSelection {
        requested_name: "deepseek".to_string(),
        provider_name: "deepseek".to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url: "https://example.invalid/v1".to_string(),
        auth_type: ProviderAuthType::Auto,
        api_key_env_var: "DEEPSEEK_API_KEY".to_string(),
        api_key: Some("test-key".to_string()),
        model: "deepseek-chat".to_string(),
        temperature: 0.2,
        max_output_tokens: 4096,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities {
            supports_tools: true,
            supports_image_input: false,
            supports_reasoning: true,
            ..Default::default()
        },
        thinking_param_pattern: ThinkingParamPattern::EffortStandard,
    });
    let builder = DefaultTurnContextBuilder;
    let store = SessionStore::memory_only();
    let sid = "cache-phase1-dedup";

    let mut snap = store.snapshot_at_readonly(Some(sid), None, &[]);
    snap.env_info = Some(EnvironmentInfo {
        cwd: "/tmp/ws".to_string(),
        platform: "linux".to_string(),
        shell: Some("bash".to_string()),
        os_version: None,
        current_date: "2026-12-18".to_string(),
        timezone: Some("UTC".to_string()),
        is_git_repo: true,
        git_branch: Some("main".to_string()),
    });
    snap.turn_count = 1;

    // Turn 1: emits <system-reminder>
    let r1 = builder.retrieve_context_state("第一轮", &[], Some("coding"), &snap, None, None);
    let req1 = builder.build_request("coding", &provider, &r1, &[]);
    let reminder1 = req1.native_messages.last().expect("Turn 1 应有尾部 <system-reminder>").clone();
    assert!(reminder1["content"].as_str().is_some_and(|c| c.starts_with("<system-reminder>")));

    // Turn 2: same env -> deduplicated, no duplicate <system-reminder>, 100% prefix match on Turn 1
    let mut snap2 = snap.clone();
    snap2.provider_native_transcript = vec![
        json!({ "role": "user", "content": "第一轮" }),
        reminder1.clone(),
        json!({ "role": "assistant", "content": "收到" }),
    ];
    snap2.turn_count = 2;
    let r2 = builder.retrieve_context_state("第二轮", &[], Some("coding"), &snap2, None, None);
    let req2 = builder.build_request("coding", &provider, &r2, &[]);
    let common_1_2 = req1.native_messages.iter().zip(req2.native_messages.iter()).take_while(|(a, b)| a == b).count();
    assert_eq!(common_1_2, req1.native_messages.len());
    assert_eq!(
        req2.native_messages.last().and_then(|m| m["content"].as_str()),
        Some("第二轮"),
        "环境未变时 Turn 2 应去重不重复发射 <system-reminder>"
    );

    // Turn 3: git branch changed -> emits updated <system-reminder>, 100% prefix match on Turn 2
    let mut snap3 = snap2.clone();
    snap3.env_info.as_mut().unwrap().git_branch = Some("feat/cache".to_string());
    snap3.provider_native_transcript.push(json!({ "role": "user", "content": "第二轮" }));
    snap3.provider_native_transcript.push(json!({ "role": "assistant", "content": "继续" }));
    snap3.turn_count = 3;
    let r3 = builder.retrieve_context_state("第三轮", &[], Some("coding"), &snap3, None, None);
    let req3 = builder.build_request("coding", &provider, &r3, &[]);
    let common_2_3 = req2.native_messages.iter().zip(req3.native_messages.iter()).take_while(|(a, b)| a == b).count();
    assert_eq!(common_2_3, req2.native_messages.len());
    assert!(
        req3.native_messages.last().and_then(|m| m["content"].as_str()).is_some_and(|c| c.starts_with("<system-reminder>") && c.contains("feat/cache")),
        "git 分支变化时 Turn 3 应发射更新后的 <system-reminder>"
    );
}

#[test]
fn phase4_mid_session_memory_addition_keeps_prefix_frozen_and_emits_volatile_delta() {
    use pony_agent_core::agent::config::{ProviderModelCapabilities, ResolvedProviderSelection, ThinkingParamPattern};
    use pony_agent_core::agent::context::{DefaultTurnContextBuilder, TurnContextBuilder};
    use pony_agent_core::agent::provider::ProviderManager;
    use pony_agent_core::agent::session::SessionSnapshot;
    use pony_protocol::provider_types::{ProviderAuthType, ProviderProtocol};

    let builder = DefaultTurnContextBuilder;
    let provider = ProviderManager::new(ResolvedProviderSelection {
        requested_name: "deepseek".to_string(),
        provider_name: "deepseek".to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url: "https://api.deepseek.com/v1".to_string(),
        auth_type: ProviderAuthType::Auto,
        api_key_env_var: "DEEPSEEK_API_KEY".to_string(),
        api_key: Some("sk-test".to_string()),
        model: "deepseek-reasoner".to_string(),
        temperature: 0.2,
        max_output_tokens: 4096,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities {
            supports_tools: true,
            supports_streaming: true,
            supports_reasoning: true,
            context_window_tokens: Some(128_000),
            ..Default::default()
        },
        thinking_param_pattern: ThinkingParamPattern::None,
    });
    let sid = format!("pa-phase4-e2e-{}", uuid::Uuid::new_v4());

    let mut session = SessionSnapshot {
        conversation_id: sid.clone(),
        title: "Phase 4 Freeze E2E".to_string(),
        summary: String::new(),
        history: Vec::new(),
        display_history: Vec::new(),
        replace_generation: 0,
        attachment_assets: Vec::new(),
        provider_native_transcript: Vec::new(),
        turn_trace_history: Vec::new(),
        long_term_memory_entries: Vec::new(),
        memory_write_evidence: Vec::new(),
        memory_write_hook_trace_records: Vec::new(),
        history_state_evidence: Vec::new(),
        history_state_audit_summary: pony_agent_core::agent::session::HistoryStateAuditSummary::default(),
        run_control_audit_summary: pony_agent_core::agent::session::build_missing_run_control_audit_summary(),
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
    };

    // Turn 0：无长期记忆，建立冻结基线
    let r0 = builder.retrieve_context_state("hello", &[], None, &session, None, None);
    let req0 = builder.build_request("main", &provider, &r0, &[]);
    assert!(!req0.observation.semi_stable_context_text.contains("Long-term memory status: available."));

    // Turn 1：会话中途新增一条长期记忆 -> 历史前 memory 前缀保持逐字节不变，新记忆落尾部 <system-reminder>
    session.turn_count = 1;
    session.long_term_memory_entries.push(pony_agent_core::agent::session::LongTermMemoryRecord {
        kind: "user_preference".to_string(),
        content: "Always answer in concise Chinese.".to_string(),
        source: "explicit_user_message".to_string(),
        updated_at_ms: 100,
    });
    let r1 = builder.retrieve_context_state("next step", &[], None, &session, None, None);
    let req1 = builder.build_request("main", &provider, &r1, &[]);
    let pre_user_input = |msgs: &[pony_agent_core::agent::provider::ProviderMessage]| {
        msgs.iter()
            .take_while(|m| !format!("{:?}", m.role).eq_ignore_ascii_case("user"))
            .map(|m| m.content.clone())
            .collect::<Vec<_>>()
    };
    let pre_user_native = |msgs: &[serde_json::Value]| {
        msgs.iter()
            .take_while(|m| m.get("role").and_then(|v| v.as_str()) != Some("user"))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(
        pre_user_input(&req1.input),
        pre_user_input(&req0.input),
        "会话中途新增记忆不得改写历史前 normalized 系统/记忆前缀"
    );
    assert_eq!(
        pre_user_native(&req1.native_messages),
        pre_user_native(&req0.native_messages),
        "会话中途新增记忆不得改写历史前 native 系统/记忆前缀"
    );
    let tail1 = req1.input.last().map(|m| m.content.as_str()).unwrap_or("");
    assert!(
        tail1.contains("[Session Memory Delta]")
            && tail1.contains("+ [user_preference] Always answer in concise Chinese."),
        "新增记忆必须通过尾部 volatile <system-reminder> 交付给模型，实际={tail1}"
    );
    let native_tail1 = req1
        .native_messages
        .last()
        .and_then(|m| m.get("content"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    assert!(
        native_tail1.contains("[Session Memory Delta]")
            && native_tail1.contains("+ [user_preference] Always answer in concise Chinese."),
        "native_messages 尾部同样必须交付新增记忆 delta，实际={native_tail1}"
    );

    // 发生压缩（last_compacted_trace_turn_id 变更）-> 前缀刷新包含长期记忆，尾部 delta 清空
    session.turn_count = 2;
    session.last_compacted_trace_turn_id = Some("turn-compact-1".to_string());
    let r2 = builder.retrieve_context_state("after compact", &[], None, &session, None, None);
    let req2 = builder.build_request("main", &provider, &r2, &[]);
    assert!(req2.observation.semi_stable_context_text.contains("Long-term memory status: available."));
    let tail2 = req2.input.last().map(|m| m.content.as_str()).unwrap_or("");
    assert!(!tail2.contains("[Session Memory Delta]"));
}


/// Phase 2 PR 确定性门禁：同一工作区下不同会话、不同用户输入，
/// 静态系统前缀、半稳定上下文、User_1 之前的 native_messages 以及工具列表序列化顺序必须逐字节一致，
/// 防止无意引入时间戳、UUID 或 HashMap 乱序导致全局 Prompt Cache 击穿。
#[test]
fn phase2_prompt_prefix_and_tool_surface_are_deterministic_across_different_prompts_and_sessions() {
    use pony_agent_core::agent::config::{
        ProviderModelCapabilities, ResolvedProviderSelection, ThinkingParamPattern,
    };
    use pony_agent_core::agent::context::{DefaultTurnContextBuilder, TurnContextBuilder};
    use pony_agent_core::agent::provider::{ProviderAuthType, ProviderManager, ProviderProtocol};
    use pony_agent_core::agent::session::{EnvironmentInfo, SessionStore};
    let provider = ProviderManager::new(ResolvedProviderSelection {
        requested_name: "deepseek".to_string(),
        provider_name: "deepseek".to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url: "https://example.invalid/v1".to_string(),
        auth_type: ProviderAuthType::Auto,
        api_key_env_var: "DEEPSEEK_API_KEY".to_string(),
        api_key: Some("test-key".to_string()),
        model: "deepseek-chat".to_string(),
        temperature: 0.2,
        max_output_tokens: 4096,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities {
            supports_tools: true,
            supports_image_input: false,
            supports_reasoning: true,
            ..Default::default()
        },
        thinking_param_pattern: ThinkingParamPattern::EffortStandard,
    });
    let builder = DefaultTurnContextBuilder;
    let store = SessionStore::memory_only();
    let make_env = || EnvironmentInfo {
        cwd: "/tmp/ws-cache-gate".to_string(),
        platform: "linux".to_string(),
        shell: Some("bash".to_string()),
        os_version: None,
        current_date: "2026-12-18".to_string(),
        timezone: Some("UTC".to_string()),
        is_git_repo: true,
        git_branch: Some("main".to_string()),
    };

    let mut snap_a = store.snapshot_at_readonly(Some("sess-det-a"), None, &[]);
    snap_a.env_info = Some(make_env());
    snap_a.turn_count = 1;
    let r_a = builder.retrieve_context_state("问题 A：解释分页逻辑", &[], Some("coding"), &snap_a, None, None);
    let req_a = builder.build_request("coding", &provider, &r_a, &[]);

    let mut snap_b = store.snapshot_at_readonly(Some("sess-det-b"), None, &[]);
    snap_b.env_info = Some(make_env());
    snap_b.turn_count = 1;
    let r_b = builder.retrieve_context_state("问题 B：检查缓存命中", &[], Some("coding"), &snap_b, None, None);
    let req_b = builder.build_request("coding", &provider, &r_b, &[]);

    assert_eq!(
        req_a.observation.stable_prefix_text,
        req_b.observation.stable_prefix_text,
        "静态系统前缀必须跨会话逐字节一致"
    );
    assert_eq!(
        req_a.observation.semi_stable_context_text,
        req_b.observation.semi_stable_context_text,
        "半稳定上下文不得夹带 session_id 或易变时间戳"
    );
    assert_eq!(
        req_a.observation.prompt_cache_key.as_deref(),
        Some("pony:sess-det-a"),
        "prompt_cache_key 必须按 session 稳定派生供副本亲和路由"
    );
    assert_eq!(
        req_b.observation.prompt_cache_key.as_deref(),
        Some("pony:sess-det-b"),
        "prompt_cache_key 必须按 session 稳定派生供副本亲和路由"
    );
    assert!(
        req_a.observation.prefix_mutation_reasons.is_empty()
            && req_b.observation.prefix_mutation_reasons.is_empty(),
        "首次干净构建不应出现意外的 prefix_mutation_reasons"
    );

    let u1_a = req_a
        .native_messages
        .iter()
        .position(|m| m["content"] == "问题 A：解释分页逻辑")
        .expect("req_a 必须包含 User_1");
    let u1_b = req_b
        .native_messages
        .iter()
        .position(|m| m["content"] == "问题 B：检查缓存命中")
        .expect("req_b 必须包含 User_1");
    assert_eq!(u1_a, u1_b, "User_1 之前的系统/前缀消息条数必须一致");
    assert_eq!(
        &req_a.native_messages[..u1_a],
        &req_b.native_messages[..u1_b],
        "User_1 之前的 native_messages 前缀必须逐字节一致"
    );
}
