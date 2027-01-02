//! 会话级模型选择 · PR 284 审核 P1 独立对抗回归用例。
//!
//! 契约真源：`.agents/notes/implemented/architecture/2026-12-15-session-model-selection-two-state.md`
//! 「审核修复章节：PR 284 三条 P1」。
//!
//! 本文件由独立 Test Agent 编写（非执行者自证），针对执行者既有 4 例的证伪盲区补齐对抗覆盖：
//! - **P1-1**：起点注册表为空（`turn_start_selection == None`）+ 生产显式身份下，同 turn 内
//!   连续两次中途切模型（`m-b → m-c`）逐跳生效且最终只退休最后一次用掉的 `m-c`；
//! - **P1-2**：③ `resolves-to-current` 跳过分支不得污染 `last_used` 或误清 `pending`，
//!   且跳过后同 turn 再切到真正不同的可用模型可正常恢复生效；
//! - **P1-3**：生产显式身份下三跳（宽 → 中 → 窄）在第二边界收缩窗口时，完整保留开头全部
//!   `system/developer` 前缀、保持两轮工具往返 `tool_calls ↔ tool` 配对完整，且 token 严格
//!   单调下降并落进窄窗口预算。

use std::sync::PoisonError;

use super::*;
use crate::agent::model_selection::ModelSelectionState;
use crate::agent::tools::{ToolCall, ToolExecutor, ToolResult};

/// 别名解析器：把 `(alias_provider, alias_model)` 静默回落到当前身份 `(p-a, m-a)`，
/// 模拟注册表别名或未知 id 回落触发 `resolves-to-current` 分支；其余身份原样透传。
struct AliasingResolver {
    base_url: String,
    alias_provider: String,
    alias_model: String,
}

impl ProviderSelectionResolver for AliasingResolver {
    fn resolve_provider_selection(
        &self,
        provider_id: Option<&str>,
        model_id: Option<&str>,
    ) -> ResolvedProviderSelection {
        let is_alias = provider_id == Some(self.alias_provider.as_str())
            && model_id == Some(self.alias_model.as_str());
        let (provider_name, model) = if is_alias {
            ("p-a".to_string(), "m-a".to_string())
        } else {
            (
                provider_id.unwrap_or("p-a").to_string(),
                model_id.unwrap_or("m-a").to_string(),
            )
        };
        ResolvedProviderSelection {
            requested_name: provider_name.clone(),
            provider_name,
            protocol: ProviderProtocol::OpenAiCompletions,
            base_url: self.base_url.clone(),
            auth_type: ProviderAuthType::Auto,
            api_key_env_var: "MODEL_SELECTION_TEST_KEY".to_string(),
            api_key: Some("test-token".to_string()),
            model,
            temperature: 0.2,
            max_output_tokens: 1024,
            reasoning_effort: None,
            reasoning_budget_tokens: None,
            capabilities: ProviderModelCapabilities {
                context_window_tokens: Some(128_000),
                supports_tools: false,
                supports_streaming: false,
                supports_image_input: false,
                supports_reasoning: false,
                ..Default::default()
            },
            thinking_param_pattern: ThinkingParamPattern::None,
        }
    }
}

/// 两步切换执行器：第 1 次写入跳过目标；第 2 次先拍下跳过后的两态快照，再写入可用恢复目标。
struct SkipThenRecoverToolExecutor {
    registry: Arc<SessionModelSelectionRegistry>,
    session: String,
    skip_target: ModelSelection,
    recover_target: ModelSelection,
    cursor: AtomicUsize,
    snapshot_before_recover: Arc<Mutex<Option<ModelSelectionState>>>,
}

impl ToolExecutor for SkipThenRecoverToolExecutor {
    fn execute(&self, call: &ToolCall) -> ToolResult {
        match self.cursor.fetch_add(1, Ordering::SeqCst) {
            0 => {
                self.registry
                    .set_pending(&self.session, self.skip_target.clone());
            }
            1 => {
                *self
                    .snapshot_before_recover
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = self.registry.state(&self.session);
                self.registry
                    .set_pending(&self.session, self.recover_target.clone());
            }
            _ => {}
        }
        ToolResult {
            tool_name: call.name.clone(),
            status: "ok".to_string(),
            output: r#"{"entries":["Cargo.toml"]}"#.to_string(),
            duration_ms: 1,
            images: Vec::new(),
        }
    }
}

/// 提取出站 `messages` 开头连续的 `role == "system"` 前缀。
fn leading_system_prefix(messages: &[serde_json::Value]) -> Vec<serde_json::Value> {
    messages
        .iter()
        .take_while(|msg| msg.get("role").and_then(serde_json::Value::as_str) == Some("system"))
        .cloned()
        .collect()
}

/// 收集出站 `messages` 中所有 assistant `tool_calls[].id` 与 tool `tool_call_id` 序列。
fn collect_tool_pair_ids(messages: &[serde_json::Value]) -> (Vec<String>, Vec<String>) {
    let mut call_ids = Vec::new();
    let mut result_ids = Vec::new();
    for msg in messages {
        match msg.get("role").and_then(serde_json::Value::as_str) {
            Some("assistant") => {
                if let Some(calls) = msg.get("tool_calls").and_then(serde_json::Value::as_array) {
                    for call in calls {
                        if let Some(id) = call.get("id").and_then(serde_json::Value::as_str) {
                            call_ids.push(id.to_string());
                        }
                    }
                }
            }
            Some("tool") => {
                let id = msg
                    .get("tool_call_id")
                    .and_then(serde_json::Value::as_str)
                    .expect("P1-3: tool 消息必须携带 tool_call_id");
                result_ids.push(id.to_string());
            }
            _ => {}
        }
    }
    (call_ids, result_ids)
}

/// P1-1 对抗：起点注册表为空（`turn_start_selection == None`）+ 生产显式身份，
/// 同一 turn 内连续改写两次（m-b → m-c）必须逐跳生效，且最终退休到最后一次用掉的 m-c。
#[test]
fn p1_1_explicit_turn_with_empty_start_honors_consecutive_mid_turn_switches() {
    let _guard = TestRuntimeGuard::new();
    let registry = Arc::new(SessionModelSelectionRegistry::new());
    let provider = WbTurnLoopback::start(vec![
        wb_tool_decision_at("."),
        wb_tool_decision_at("./crates"),
        wb_final_answer("连续二次中途切换全部生效。"),
    ]);
    let mut runtime = wb_runtime(
        Box::new(EchoResolver {
            base_url: provider.base_url.clone(),
            fallback_model: "m-fallback".to_string(),
        }),
        Box::new(SequenceSwitchingToolExecutor {
            registry: Arc::clone(&registry),
            session: SESSION_A.to_string(),
            sequence: vec![sel("p-a", "m-b"), sel("p-a", "m-c")],
            cursor: AtomicUsize::new(0),
        }),
        Some(Arc::clone(&registry)),
    );
    let sink = WbSink::new();
    let mut input = turn_input(SESSION_A, Some("m-a"));
    input.provider_id = Some("p-a".to_string());

    runtime.start_turn_stream(&sink, "turn-p1-1-consecutive".to_string(), input);
    let models = provider.finish();

    assert_eq!(
        models,
        vec!["m-a".to_string(), "m-b".to_string(), "m-c".to_string()],
        "P1-1: 起点空态 + 显式身份下，连续两次中途切换必须逐跳出站 m-a → m-b → m-c；实际 = {models:?}"
    );
    let state = registry
        .state(SESSION_A)
        .expect("P1-1: 换绑并拿到响应后会话两态必须存在");
    assert_eq!(
        state.last_used,
        Some(sel("p-a", "m-c")),
        "P1-1: 最终 last_used 必须落到最后一次实际用掉的 m-c；实际 = {:?}",
        state.last_used
    );
    assert_eq!(
        state.pending, None,
        "P1-1: 最后一跳退休后 pending 必须清空；实际 = {:?}",
        state.pending
    );
}

/// P1-2 对抗：新选择命中 ③ `resolves-to-current` 跳过分支时，不得把未切过的别名
/// 退休成 `last_used`（原 `last_used` 与 `pending` 必须原样保留）；随后同 turn 切到
/// 真正不同的可用目标 m-b 必须能从跳过态正常恢复并生效。
#[test]
fn p1_2_resolves_to_current_skip_preserves_state_and_allows_later_switch() {
    let _guard = TestRuntimeGuard::new();
    let registry = Arc::new(SessionModelSelectionRegistry::new());
    registry.set_pending(SESSION_A, sel("p-a", "m-a"));
    let snapshot_before_recover = Arc::new(Mutex::new(None));
    let provider = WbTurnLoopback::start(vec![
        wb_tool_decision_at("."),
        wb_tool_decision_at("./crates"),
        wb_final_answer("跳过解析回当前身份后，再切新模型恢复生效。"),
    ]);
    let mut runtime = wb_runtime(
        Box::new(AliasingResolver {
            base_url: provider.base_url.clone(),
            alias_provider: "p-alias".to_string(),
            alias_model: "m-alias".to_string(),
        }),
        Box::new(SkipThenRecoverToolExecutor {
            registry: Arc::clone(&registry),
            session: SESSION_A.to_string(),
            skip_target: sel("p-alias", "m-alias"),
            recover_target: sel("p-a", "m-b"),
            cursor: AtomicUsize::new(0),
            snapshot_before_recover: Arc::clone(&snapshot_before_recover),
        }),
        Some(Arc::clone(&registry)),
    );
    let sink = WbSink::new();

    runtime.start_turn_stream(
        &sink,
        "turn-p1-2-alias-recover".to_string(),
        turn_input(SESSION_A, None),
    );
    let models = provider.finish();

    assert_eq!(
        models,
        vec!["m-a".to_string(), "m-a".to_string(), "m-b".to_string()],
        "P1-2: hop2 跳过别名保持 m-a，hop3 切到 m-b 必须恢复生效；实际 = {models:?}"
    );
    let after_skip = snapshot_before_recover
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("P1-2: 工具 2 必须已拍下跳过后的两态快照");
    assert_eq!(
        after_skip.last_used,
        Some(sel("p-a", "m-a")),
        "P1-2: resolves-to-current 跳过后 last_used 必须保持原 m-a，不得被 p-alias/m-alias 污染；实际 = {:?}",
        after_skip.last_used
    );
    assert_eq!(
        after_skip.pending,
        Some(sel("p-alias", "m-alias")),
        "P1-2: resolves-to-current 跳过不得误清 pending；实际 = {:?}",
        after_skip.pending
    );
    let final_state = registry
        .state(SESSION_A)
        .expect("P1-2: 恢复切换后会话两态必须存在");
    assert_eq!(
        final_state.last_used,
        Some(sel("p-a", "m-b")),
        "P1-2: 恢复切到 m-b 并发出请求后，last_used 必须更新为 m-b；实际 = {:?}",
        final_state.last_used
    );
    assert_eq!(
        final_state.pending, None,
        "P1-2: 恢复切换退休后 pending 必须清空；实际 = {:?}",
        final_state.pending
    );
}

/// P1-3 对抗：生产显式身份下三跳（宽 → 中 → 窄）在第二边界收缩窗口时，
/// hop3 必须：① 完整保留开头全部 system 前缀；② 保持两轮工具往返 `tool_calls` ↔ `tool`
/// 一一配对；③ token 较 hop1/hop2 严格下降并落进窄窗口预算。
#[test]
fn p1_3_second_boundary_shrink_preserves_system_prefix_and_tool_pairs() {
    let _guard = TestRuntimeGuard::new();
    let registry = Arc::new(SessionModelSelectionRegistry::new());
    registry.set_pending(SESSION_A, sel("p-wc", WC_WIDE_MODEL));
    let provider = WcWindowLoopback::start(vec![
        wb_tool_decision_at("."),
        wb_tool_decision_at("./crates"),
        wb_final_answer("系统前缀与工具配对在收缩后均保持完整。"),
    ]);
    let mut runtime = wb_runtime(
        Box::new(WcResolver {
            base_url: provider.base_url.clone(),
        }),
        Box::new(SequenceSwitchingToolExecutor {
            registry: Arc::clone(&registry),
            session: SESSION_A.to_string(),
            sequence: vec![sel("p-wc", WC_MID_MODEL), sel("p-wc", WC_NARROW_MODEL)],
            cursor: AtomicUsize::new(0),
        }),
        Some(Arc::clone(&registry)),
    );
    let sink = WcEventSink::new();
    let mut input = wc_turn_input(SESSION_A, wc_long_history(200), None);
    input.provider_id = Some("p-wc".to_string());
    input.model_id = Some(WC_WIDE_MODEL.to_string());

    runtime.start_turn_stream(&sink, "turn-p1-3-prefix-pairs".to_string(), input);
    let bodies = provider.bodies();
    let rejections = provider.rejections();
    let models = provider.finish();

    assert_eq!(
        models,
        vec![
            WC_WIDE_MODEL.to_string(),
            WC_MID_MODEL.to_string(),
            WC_NARROW_MODEL.to_string(),
        ],
        "P1-3 前置: 生产显式形态下三跳必须是宽 → 中 → 窄；实际 = {models:?}"
    );
    assert!(
        rejections.is_empty(),
        "P1-3: 窄窗口 hop3 不得被上游 400 拒收；实际 = {rejections:?}"
    );

    let hop1 = wc_messages(&bodies[0]);
    let hop3 = wc_messages(&bodies[2]);
    let hop1_prefix = leading_system_prefix(&hop1);
    let hop3_prefix = leading_system_prefix(&hop3);
    assert!(
        !hop1_prefix.is_empty(),
        "P1-3 前置: hop1 必须包含非空 system 前缀，否则无法证明前缀被保留"
    );
    assert_eq!(
        hop3_prefix, hop1_prefix,
        "P1-3: 窗口收缩不得把开头 system/developer 前缀当历史裁掉；hop1={} 条, hop3={} 条",
        hop1_prefix.len(),
        hop3_prefix.len()
    );

    let (call_ids, result_ids) = collect_tool_pair_ids(&hop3);
    assert_eq!(
        call_ids.len(),
        2,
        "P1-3: hop3 重建后必须完整保留前两跳的 2 次工具调用；实际 = {call_ids:?}"
    );
    assert_eq!(
        result_ids, call_ids,
        "P1-3: 收缩与重建不得拆散 tool_calls 与 tool result 配对；calls={call_ids:?}, results={result_ids:?}"
    );

    let hop1_tokens = wc_body_tokens(&bodies[0]).expect("P1-3: hop1 必须可估算 token");
    let hop2_tokens = wc_body_tokens(&bodies[1]).expect("P1-3: hop2 必须可估算 token");
    let hop3_tokens = wc_body_tokens(&bodies[2]).expect("P1-3: hop3 必须可估算 token");
    assert!(
        hop3_tokens < hop2_tokens
            && hop3_tokens < hop1_tokens
            && hop3_tokens <= WC_NARROW_WINDOW as usize,
        "P1-3: hop3 token 必须严格小于 hop1/hop2 且 ≤ 窄窗口 {WC_NARROW_WINDOW}；实际 hop1={hop1_tokens}, hop2={hop2_tokens}, hop3={hop3_tokens}"
    );
    assert!(
        sink.saw("turn:completed"),
        "P1-3: 窗口收缩后本轮必须正常完成（未观察到 turn:completed）"
    );
}
