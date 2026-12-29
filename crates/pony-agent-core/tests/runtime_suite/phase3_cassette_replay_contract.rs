//! Phase 3 Stage 1：零外网、零 Token 成本的 Cassette Record/Replay 多轮编排回归套件。
//!
//! 覆盖三大高频多轮编排路径（全链路跑真实 `AgentRuntime` + 真实 `build_governed_executor`）：
//! 1. `Read(content_hash) → Edit(expectedHash) → Run(unittest) → Final` 零报错闭环 + Cassette 落盘回读一致；
//! 2. `Edit(stale hash) → cas_conflict → Read → Edit(real hash) → Final` CAS 冲突自愈闭环；
//! 3. 连续 3 次空搜索触发 `ConsecutiveEmptySearchGuard` 在第 4 跳请求中注入非阻断换策略提醒。

use pony_agent_core::agent::config::{
    ProviderModelCapabilities, ProviderSelectionResolver, ResolvedProviderSelection,
    ThinkingParamPattern,
};
use pony_agent_core::agent::context::DefaultTurnContextBuilder;
use pony_agent_core::agent::governed_executor::build_governed_executor;
use pony_agent_core::agent::planner::LocalTurnPlanner;
use pony_agent_core::agent::provider::{ProviderAuthType, ProviderProtocol};
use pony_agent_core::agent::runtime::{AgentRuntime, TurnInput, TurnStreamEvent};
use pony_protocol::telemetry::DefaultTurnTelemetryBuilder;
use pony_agent_core::agent::tools::compute_content_sha256;
use pony_agent_core::agent::turn_flow::TurnEventSink;
use pony_test_support::cassette_replay::{Cassette, CassetteEntry, CassetteReplayServer};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Mutex;

struct StaticResolver {
    selection: ResolvedProviderSelection,
}

impl ProviderSelectionResolver for StaticResolver {
    fn resolve_provider_selection(
        &self,
        _provider_id: Option<&str>,
        _model_id: Option<&str>,
    ) -> ResolvedProviderSelection {
        self.selection.clone()
    }
}

#[derive(Default)]
struct ReplaySink {
    events: Mutex<Vec<(String, TurnStreamEvent)>>,
}

impl ReplaySink {
    fn events(&self) -> Vec<(String, TurnStreamEvent)> {
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn terminal(&self) -> Option<(String, TurnStreamEvent)> {
        self.events()
            .into_iter()
            .rev()
            .find(|(name, _)| {
                matches!(
                    name.as_str(),
                    "turn:completed" | "turn:failed" | "turn:cancelled" | "turn:suspended"
                )
            })
    }
}

impl TurnEventSink for ReplaySink {
    fn emit(&self, name: &str, payload: TurnStreamEvent) {
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((name.to_string(), payload));
    }
}

fn unique_workspace(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "pony-phase3-replay-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp workspace");
    dir.canonicalize().unwrap_or(dir)
}

fn replay_selection(base_url: &str, tag: &str) -> ResolvedProviderSelection {
    ResolvedProviderSelection {
        requested_name: tag.to_string(),
        provider_name: tag.to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url: base_url.to_string(),
        auth_type: ProviderAuthType::Bearer,
        api_key_env_var: "PONY_CASSETTE_REPLAY_KEY".to_string(),
        api_key: Some("cassette-replay-token".to_string()),
        model: "cassette-replay".to_string(),
        temperature: 0.0,
        max_output_tokens: 512,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities {
            context_window_tokens: Some(128_000),
            supports_tools: true,
            supports_streaming: false,
            supports_image_input: false,
            supports_reasoning: false,
            ..Default::default()
        },
        thinking_param_pattern: ThinkingParamPattern::None,
    }
}

fn run_replay_turn(
    workspace: &std::path::Path,
    server: &CassetteReplayServer,
    tag: &str,
    message: &str,
) -> ReplaySink {
    let mut store = pony_test_support::memory_only_session_store();
    let ws_record = store
        .create_workspace(tag, &workspace.to_string_lossy())
        .expect("register temp workspace in memory store");
    let mut runtime = AgentRuntime::with_dependencies(
        store,
        Box::new(StaticResolver {
            selection: replay_selection(server.base_url(), tag),
        }),
        Box::new(build_governed_executor(Some(workspace.to_path_buf()), None)),
        Box::new(LocalTurnPlanner),
        Box::new(DefaultTurnContextBuilder),
        Box::new(DefaultTurnTelemetryBuilder),
    );
    let sink = ReplaySink::default();
    runtime.start_turn_stream(
        &sink,
        format!("turn-replay-{tag}"),
        TurnInput {
            message: message.to_string(),
            display_message: None,
            provider_id: None,
            model_id: None,
            reasoning_effort: None,
            workspace_mode: None,
            tool_authorization_mode: Some("full-access".to_string()),
            session_id: Some(format!("session-replay-{tag}")),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: Some(ws_record.id),
            harness_mode: None,
        },
    );
    sink
}

#[test]
fn phase3_replay_read_edit_run_coding_workflow_succeeds_with_zero_errors() {
    let _guard = crate::env_lock::lock();
    let workspace = unique_workspace("read-edit-run");
    let buggy = "def add(a, b):\n    return a - b\n";
    let test_file = "import unittest\nfrom calc import add\n\nclass T(unittest.TestCase):\n    def test_add(self):\n        self.assertEqual(add(2, 3), 5)\n";
    std::fs::write(workspace.join("calc.py"), buggy).expect("write calc.py");
    std::fs::write(workspace.join("test_calc.py"), test_file).expect("write test_calc.py");
    let expected_hash = compute_content_sha256(buggy);

    // 1) 构建 Cassette 并验证 JSON 落盘 → 回读无损 round-trip
    let original = Cassette::new(
        "read-edit-run-coding",
        vec![
            CassetteEntry::tool_calls(
                "rep-1",
                vec![("call_1", "Read", json!({ "path": "calc.py", "description": "读取 calc.py" }))],
                1200,
                0,
                40,
            ),
            CassetteEntry::tool_calls(
                "rep-2",
                vec![(
                    "call_2",
                    "Edit",
                    json!({
                        "path": "calc.py",
                        "oldText": "return a - b",
                        "newText": "return a + b",
                        "expectedHash": expected_hash,
                        "description": "修复 add 函数减法为加法"
                    }),
                )],
                1600,
                1100,
                55,
            ),
            CassetteEntry::tool_calls(
                "rep-3",
                vec![(
                    "call_3",
                    "Run",
                    json!({ "command": "python3 -m unittest test_calc.py", "description": "运行单测验证修复" }),
                )],
                1900,
                1500,
                35,
            ),
            CassetteEntry::final_text("rep-4", "已修复 calc.py 中的加法缺陷并通过单元测试。", 2100, 1800, 30),
        ],
    );
    let cassette_file = workspace.join(".cassette.json");
    original.save_to_file(&cassette_file).expect("save cassette");
    let loaded = Cassette::from_file(&cassette_file).expect("reload cassette");
    assert_eq!(original, loaded, "cassette JSON round-trip must be lossless");

    // 2) 用回读的 Cassette 驱动真实 AgentRuntime
    let server = CassetteReplayServer::start(loaded);
    let sink = run_replay_turn(&workspace, &server, "read-edit-run", "按步骤完成代码修复并运行测试");

    let (term_name, term_event) = sink.terminal().expect("must emit terminal event");
    assert_eq!(term_name, "turn:completed", "coding replay must complete: {}", serde_json::to_string(&term_event).unwrap_or_default());
    assert_eq!(server.remaining_entries(), 0, "all 4 cassette entries must be consumed");

    // 3) 验证真实文件已被修复、零工具报错、缓存命中统计透传
    let updated = std::fs::read_to_string(workspace.join("calc.py")).expect("read fixed calc.py");
    assert!(updated.contains("return a + b"), "calc.py must be fixed on disk: {updated}");
    let tool_errors: Vec<String> = sink
        .events()
        .into_iter()
        .filter(|(name, ev)| {
            name == "turn:tool"
                && serde_json::to_value(ev)
                    .ok()
                    .and_then(|v| v.get("status").and_then(|s| s.as_str()).map(|s| s == "error"))
                    .unwrap_or(false)
        })
        .map(|(_, ev)| serde_json::to_string(&ev).unwrap_or_default())
        .collect();
    assert!(tool_errors.is_empty(), "zero tool errors expected, got: {tool_errors:?}");
    assert!(
        term_event.cache_hit_input_tokens.unwrap_or(0) > 0,
        "cache_hit_input_tokens must propagate from cassette usage: {}",
        serde_json::to_string(&term_event).unwrap_or_default()
    );

    // 4) 验证 Record 导出自带真实请求摘要
    let recorded = server.to_recorded_cassette("read-edit-run-recorded");
    assert_eq!(recorded.entries.len(), 4);
    assert!(
        recorded.entries[1]
            .request_summary
            .as_ref()
            .is_some_and(|s| s.has_tool_result),
        "second request must record tool result in summary"
    );

    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn phase3_replay_cas_conflict_triggers_structured_rebase_and_recovery() {
    let _guard = crate::env_lock::lock();
    let workspace = unique_workspace("cas-recovery");
    let initial = "value = 1\n";
    std::fs::write(workspace.join("state.py"), initial).expect("write state.py");
    let real_hash = compute_content_sha256(initial);
    let stale_hash = compute_content_sha256("value = 0\n");

    let cassette = Cassette::new(
        "cas-conflict-rebase",
        vec![
            CassetteEntry::tool_calls(
                "cas-1",
                vec![(
                    "call_stale",
                    "Edit",
                    json!({
                        "path": "state.py",
                        "oldText": "value = 1",
                        "newText": "value = 2",
                        "expectedHash": stale_hash,
                        "description": "尝试用过期哈希编辑 state.py"
                    }),
                )],
                1000,
                0,
                40,
            ),
            CassetteEntry::tool_calls(
                "cas-2",
                vec![("call_read", "Read", json!({ "path": "state.py", "description": "重新读取 state.py 获取最新哈希" }))],
                1300,
                900,
                25,
            ),
            CassetteEntry::tool_calls(
                "cas-3",
                vec![(
                    "call_fixed",
                    "Edit",
                    json!({
                        "path": "state.py",
                        "oldText": "value = 1",
                        "newText": "value = 2",
                        "expectedHash": real_hash,
                        "description": "携带最新哈希重试编辑 state.py"
                    }),
                )],
                1600,
                1200,
                40,
            ),
            CassetteEntry::final_text("cas-4", "已完成 CAS 冲突重读并更新 state.py。", 1800, 1500, 20),
        ],
    );

    let server = CassetteReplayServer::start(cassette);
    let sink = run_replay_turn(&workspace, &server, "cas-recovery", "按步骤更新配置文件状态");

    let (term_name, _) = sink.terminal().expect("must emit terminal event");
    assert_eq!(term_name, "turn:completed");
    assert_eq!(server.remaining_entries(), 0);

    // 验证第 2 跳请求确实收到了 cas_conflict，且第 3 跳请求收到了 Read 返回的 content_hash
    let reqs = server.captured_requests();
    assert_eq!(reqs.len(), 4);
    assert!(
        reqs[1].to_string().contains("cas_conflict"),
        "2nd request must carry structured cas_conflict tool result"
    );
    assert!(
        reqs[2].to_string().contains(&real_hash),
        "3rd request must carry content_hash from Read"
    );
    let updated = std::fs::read_to_string(workspace.join("state.py")).expect("read state.py");
    assert_eq!(updated, "value = 2\n");

    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn phase3_replay_consecutive_empty_search_guard_injects_nudge_on_third_miss() {
    let _guard = crate::env_lock::lock();
    let workspace = unique_workspace("empty-search-guard");
    std::fs::write(workspace.join("hello.txt"), "hello world\n").expect("write hello.txt");

    let cassette = Cassette::new(
        "empty-search-guard",
        vec![
            CassetteEntry::tool_calls(
                "es-1",
                vec![("c1", "Search", json!({ "query": "nonexistent_alpha_xyz", "description": "首次搜索不存在符号" }))],
                900,
                0,
                20,
            ),
            CassetteEntry::tool_calls(
                "es-2",
                vec![("c2", "Search", json!({ "query": "nonexistent_beta_xyz", "description": "第二次搜索不存在符号" }))],
                1100,
                800,
                20,
            ),
            CassetteEntry::tool_calls(
                "es-3",
                vec![("c3", "Search", json!({ "query": "nonexistent_gamma_xyz", "description": "第三次搜索不存在符号" }))],
                1300,
                1000,
                20,
            ),
            CassetteEntry::final_text("es-4", "未找到目标符号，已停止无效搜索。", 1500, 1200, 20),
        ],
    );

    let server = CassetteReplayServer::start(cassette);
    let sink = run_replay_turn(&workspace, &server, "empty-search-guard", "按步骤检查目标符号是否存在");

    let (term_name, _) = sink.terminal().expect("must emit terminal event");
    assert_eq!(term_name, "turn:completed");
    assert_eq!(server.remaining_entries(), 0);

    // 验证第 4 跳请求中注入了 ConsecutiveEmptySearchGuard 的换策略提醒
    let reqs = server.captured_requests();
    assert_eq!(reqs.len(), 4);
    let req4 = reqs[3].to_string();
    assert!(
        req4.contains("连续") && req4.contains("搜索"),
        "4th request must contain ConsecutiveEmptySearchGuard nudge, got tail: {}",
        &req4[req4.len().saturating_sub(400)..]
    );

    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn phase3_replay_cassette_exhausted_fails_loudly_on_unexpected_extra_hop() {
    let _guard = crate::env_lock::lock();
    let workspace = unique_workspace("cassette-exhausted");
    std::fs::write(workspace.join("a.txt"), "hello\n").expect("write a.txt");

    // 仅录制 1 帧 tool_calls，故意缺少 followup 帧 → 第 2 跳请求必须触发 HTTP 500 cassette_exhausted
    let cassette = Cassette::new(
        "exhausted-negative",
        vec![CassetteEntry::tool_calls(
            "ex-1",
            vec![("c1", "Read", json!({ "path": "a.txt", "description": "读取 a.txt" }))],
            500,
            0,
            20,
        )],
    );

    let server = CassetteReplayServer::start(cassette);
    let sink = run_replay_turn(&workspace, &server, "cassette-exhausted", "按步骤读取文件");

    let (_term_name, term_event) = sink.terminal().expect("must emit terminal event");
    assert_eq!(
        server.overflow_count(),
        1,
        "cassette replay server must record exactly 1 overflow request"
    );
    let reason = term_event.fallback_reason.as_deref().unwrap_or("");
    assert!(
        reason.contains("cassette_exhausted"),
        "runtime must surface cassette_exhausted in fallback_reason, got: {}",
        serde_json::to_string(&term_event).unwrap_or_default()
    );

    let _ = std::fs::remove_dir_all(&workspace);
}
