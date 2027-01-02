//! 会话级模型选择 · 核心层断言（W2 锚定）
//!
//! 契约真源：`.dev-team/contract-matrix-session-model-selection.md` §1 解析优先级公式、
//! §3 断言面（C3 / C4 / C5 行为面）、§4 对抗注入面（A1–A4）。
//!
//! # 接线方式
//!
//! 本文件由 `crate::agent::model_selection` 以 `#[cfg(test)] mod tests;` 引入。
//! 目标符号 `SessionModelSelectionRegistry`（`set_pending` / `record_used` / `current` /
//! `clear_session`）与 `HostControlPlane::model_selection_registry()` 在 W2 红相阶段
//! **尚不存在**，故这些用例的红相形态是「编译失败(符号缺失)」。
//!
//! # 断言纪律
//!
//! - 每条测试的文档注释以契约 ID 开头；函数名同样携带 ID，便于 `cargo test c3` 单点复跑。
//! - 每条断言都能真的失败：无 `assert!(true)`、无「只断言不 panic」、无空循环。
//! - A3 的并发是**真并发**（`std::thread::scope` + 100 线程），不是 sleep 盲猜。
//! - C3 / C5 用**真实回环 HTTP 服务**捕获出站请求体，断言的是「真的发出去了什么」，
//!   而不是「内存里记了个字段」。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pony_protocol::model_selection::ModelSelection;

use crate::agent::config::{
    ProviderModelCapabilities, ProviderSelectionResolver, ResolvedProviderSelection,
    ThinkingParamPattern,
};
use crate::agent::control_plane::{HostControlPlaneBuilder, RunTurnCommand};
use crate::agent::model_selection::SessionModelSelectionRegistry;
use crate::agent::provider::{ProviderAuthType, ProviderProtocol};
use crate::agent::runtime::{TurnInput, TurnStreamEvent};
use crate::agent::runtime_helper::TestRuntimeGuard;
use crate::agent::session::SessionStore;
use crate::agent::turn_flow::TurnEventSink;

// ---------------------------------------------------------------------------
// 夹具
// ---------------------------------------------------------------------------

/// 构造一个身份完整的选择。
fn sel(provider: &str, model: &str) -> ModelSelection {
    ModelSelection {
        provider_id: provider.to_string(),
        model_id: model.to_string(),
        reasoning_effort: None,
    }
}

const SESSION_A: &str = "session-model-selection-a";
const SESSION_B: &str = "session-model-selection-b";

/// 回环 HTTP 服务：记录每个请求体，返回固定 OpenAI 兼容补全。
///
/// 为什么真起服务：C3 / C5 要证明「实际发出去的 model 是什么」「实际记下的 provider_model
/// 是什么」。只在内存里断言字段，等于相信实现自述。
struct LoopbackProvider {
    base_url: String,
    bodies: Arc<Mutex<Vec<String>>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl LoopbackProvider {
    fn start(expected_requests: usize) -> Self {
        let completion = serde_json::json!({
            "choices": [{
                "message": {"role": "assistant", "content": "收到。"}
            }],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
        });
        Self::start_with_responses(vec![completion; expected_requests])
    }

    /// 按序返回给定响应体（用于「首跳工具调用 → followup 终答」这类多跳用例）。
    fn start_with_responses(responses: Vec<serde_json::Value>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定回环端口");
        let address = listener.local_addr().expect("读取回环地址");
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let bodies_for_thread = Arc::clone(&bodies);
        let handle = std::thread::spawn(move || {
            for response_body in &responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let Some(body) = read_http_request_body(&mut stream) else {
                    continue;
                };
                bodies_for_thread
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(body);
                let payload = response_body.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        Self {
            base_url: format!("http://{address}/v1"),
            bodies,
            handle: Some(handle),
        }
    }

    fn bodies(&self) -> Vec<String> {
        self.bodies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 从捕获到的请求体里取出 `model` 字段（出站真实值）。
    fn models(&self) -> Vec<String> {
        self.bodies()
            .iter()
            .map(|body| {
                let parsed: serde_json::Value = serde_json::from_str(body)
                    .unwrap_or_else(|error| panic!("请求体必须是合法 JSON：{error}；body = {body}"));
                parsed
                    .get("model")
                    .and_then(|value| value.as_str())
                    .unwrap_or_else(|| panic!("请求体必须携带 model 字段；body = {body}"))
                    .to_string()
            })
            .collect()
    }

    fn join(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// 读一条 HTTP 请求的 body（Content-Length 口径）。
fn read_http_request_body(stream: &mut std::net::TcpStream) -> Option<String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        let Some(header_end) = find_header_end(&buffer) else {
            continue;
        };
        let headers = String::from_utf8_lossy(&buffer[..header_end]).to_string();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.eq_ignore_ascii_case("content-length") {
                    value.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        let body_start = header_end + 4;
        while buffer.len() < body_start + content_length {
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
        }
        let end = (body_start + content_length).min(buffer.len());
        return Some(String::from_utf8_lossy(&buffer[body_start..end]).to_string());
    }
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

/// 解析器替身：把「传进来的 provider_id / model_id」原样落成 selection。
///
/// 它是 C3 的观测面——解析优先级错了，这里收到的值就错，出站请求体的 `model` 也错。
struct EchoResolver {
    base_url: String,
    fallback_model: String,
}

impl ProviderSelectionResolver for EchoResolver {
    fn resolve_provider_selection(
        &self,
        provider_id: Option<&str>,
        model_id: Option<&str>,
    ) -> ResolvedProviderSelection {
        ResolvedProviderSelection {
            requested_name: provider_id.unwrap_or("p-default").to_string(),
            provider_name: provider_id.unwrap_or("p-default").to_string(),
            protocol: ProviderProtocol::OpenAiCompletions,
            base_url: self.base_url.clone(),
            auth_type: ProviderAuthType::Auto,
            api_key_env_var: "MODEL_SELECTION_TEST_KEY".to_string(),
            api_key: Some("test-token".to_string()),
            model: model_id.unwrap_or(&self.fallback_model).to_string(),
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

/// 最小工具执行器：只为 C5 的 followup 用例提供一次确定性工具结果。
struct ListFilesToolExecutor;

impl crate::agent::tools::ToolExecutor for ListFilesToolExecutor {
    fn execute(
        &self,
        call: &crate::agent::tools::ToolCall,
    ) -> crate::agent::tools::ToolResult {
        crate::agent::tools::ToolResult {
            tool_name: call.name.clone(),
            status: "ok".to_string(),
            output: "{\"entries\":[\"Cargo.toml\"]}".to_string(),
            duration_ms: 1,
            images: Vec::new(),
        }
    }
}

/// 一轮无工具对话的输入（模型字段由调用方按用例填充）。
fn turn_input(session: &str, model_id: Option<&str>) -> TurnInput {
    TurnInput {
        message: "模型选择契约用例".to_string(),
        display_message: None,
        provider_id: None,
        model_id: model_id.map(str::to_string),
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some(session.to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
        harness_mode: None,
    }
}

// ---------------------------------------------------------------------------
// C4 会话隔离
// ---------------------------------------------------------------------------

/// C4：session A 的 `pending` 不得影响 session B 的解析。
#[test]
fn c4_pending_of_one_session_does_not_leak_into_another() {
    // Arrange
    let registry = SessionModelSelectionRegistry::new();
    registry.set_pending(SESSION_A, sel("p-a", "m-only-in-a"));
    registry.set_pending(SESSION_B, sel("p-b", "m-only-in-b"));

    // Act
    let a = registry.current(SESSION_A);
    let b = registry.current(SESSION_B);

    // Assert
    assert_eq!(
        a.as_ref().map(|s| s.model_id.as_str()),
        Some("m-only-in-a"),
        "C4: A 必须解析到自己写入的选择"
    );
    assert_eq!(
        b.as_ref().map(|s| s.model_id.as_str()),
        Some("m-only-in-b"),
        "C4: B 必须解析到自己的选择，不得被 A 覆盖（会话隔离）"
    );
    assert_ne!(a, b, "C4: 反向探针——两个会话的选择不得退化成同一份");
}

/// C4：`clear_session(A)` 后 A 的 `pending` 必须不再生效（回落 `last_used` **或** `None`），
/// B 不受影响。契约原文允许回落 `None`，因此这里只锁「pending 不得继续生效」与「不波及 B」。
#[test]
fn c4_clear_session_drops_pending_and_leaves_other_sessions_intact() {
    // Arrange：A 既有已生效事实，又有已选未用；B 保持独立
    let registry = SessionModelSelectionRegistry::new();
    registry.record_used(SESSION_A, sel("p-a", "m-used-a"));
    registry.set_pending(SESSION_A, sel("p-a", "m-pending-a"));
    registry.set_pending(SESSION_B, sel("p-b", "m-pending-b"));
    assert_eq!(
        registry
            .current(SESSION_A)
            .as_ref()
            .map(|s| s.model_id.as_str()),
        Some("m-pending-a"),
        "C4 前置：清空前 A 必须解析到 pending（否则后续断言无意义）"
    );

    // Act
    registry.clear_session(SESSION_A);

    // Assert 1：pending 不得再生效（回落 `last_used` 或 `None` 都合规，契约原文二者皆允许）
    let after_clear = registry
        .current(SESSION_A)
        .as_ref()
        .map(|s| s.model_id.clone());
    assert_ne!(
        after_clear.as_deref(),
        Some("m-pending-a"),
        "C4: clear_session 之后 pending 不得再继续生效，实际 = {after_clear:?}"
    );
    assert!(
        matches!(after_clear.as_deref(), None | Some("m-used-a")),
        "C4: 清空后只允许回落 last_used 或 None，实际 = {after_clear:?}"
    );
    // Assert 2：B 完全不受影响
    assert_eq!(
        registry
            .current(SESSION_B)
            .as_ref()
            .map(|s| s.model_id.as_str()),
        Some("m-pending-b"),
        "C4: clear_session(A) 不得波及 B"
    );
}

/// C4：从未写入过的会话解析为 `None`（**不得**回落任何默认值）。
#[test]
fn c4_unknown_session_resolves_to_none_without_default_fallback() {
    // Arrange
    let registry = SessionModelSelectionRegistry::new();
    registry.set_pending(SESSION_A, sel("p-a", "m-a"));

    // Act
    let unknown = registry.current("session-never-touched");

    // Assert
    assert_eq!(
        unknown, None,
        "C4: 陌生会话必须返回 None —— 伪造默认值会让「没选过」伪装成「选了默认项」"
    );
}

// ---------------------------------------------------------------------------
// C3 解析优先级（显式 > 会话级 pending > 注册表默认）
// ---------------------------------------------------------------------------

/// C3：显式 `TurnInput.model_id = Some("m-x")` 时，即使会话级 `pending = Some("m-y")`，
/// 真正发出去的模型必须是 `m-x`（显式优先，逐字等价既有行为）。
#[test]
fn c3_explicit_model_id_wins_over_session_pending() {
    let _guard = TestRuntimeGuard::new();
    // Arrange：会话级已选 m-y
    let mut provider = LoopbackProvider::start(1);
    let runtime = crate::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .provider_resolver(Box::new(EchoResolver {
            base_url: provider.base_url.clone(),
            fallback_model: "m-registry-default".to_string(),
        }))
        .build();
    let control_plane = HostControlPlaneBuilder::new().runtime(runtime).build();
    control_plane
        .model_selection_registry()
        .set_pending(SESSION_A, sel("p-a", "m-y"));

    // Act：显式指定 m-x 发一轮
    let result = control_plane.run_turn(RunTurnCommand {
        input: turn_input(SESSION_A, Some("m-x")),
    });
    provider.join();

    // Assert：出站模型是显式值
    let models = provider.models();
    assert_eq!(
        models.len(),
        1,
        "C3: 本轮必须恰好发出一次 provider 请求，实际 = {models:?}"
    );
    assert_eq!(
        models[0], "m-x",
        "C3: 显式 model_id 必须压过会话级 pending（m-y），实际发出 = {:?}",
        models[0]
    );
    assert!(
        !result.provider_model.is_empty(),
        "C3: 终态必须回报真实使用的模型，实际 = {:?}",
        result.provider_model
    );
}

/// C3（反向）：两个显式字段都为 `None` 时，会话级 `pending` 必须成为解析结果。
#[test]
fn c3_session_pending_is_used_when_no_explicit_model() {
    let _guard = TestRuntimeGuard::new();
    // Arrange：会话级已选 m-y，注册表默认是另一个值
    let mut provider = LoopbackProvider::start(1);
    let runtime = crate::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .provider_resolver(Box::new(EchoResolver {
            base_url: provider.base_url.clone(),
            fallback_model: "m-registry-default".to_string(),
        }))
        .build();
    let control_plane = HostControlPlaneBuilder::new().runtime(runtime).build();
    control_plane
        .model_selection_registry()
        .set_pending(SESSION_A, sel("p-a", "m-y"));

    // Act：不指定任何显式模型
    control_plane.run_turn(RunTurnCommand {
        input: turn_input(SESSION_A, None),
    });
    provider.join();

    // Assert：出站模型是会话级 pending，不是注册表默认
    let models = provider.models();
    assert_eq!(
        models.len(),
        1,
        "C3: 本轮必须恰好发出一次 provider 请求，实际 = {models:?}"
    );
    assert_eq!(
        models[0], "m-y",
        "C3: 无显式选择时会话级 pending 必须生效，实际发出 = {:?}",
        models[0]
    );
}

// ---------------------------------------------------------------------------
// C5 per-call 归因（行为面）
// ---------------------------------------------------------------------------

/// C5：`ProviderCallCacheRecord.provider_model` 记录**该次调用真实使用**的模型；
/// 键缺席表示未知，禁止空串占位。
#[test]
fn c5_every_call_records_the_model_actually_used() {
    let _guard = TestRuntimeGuard::new();
    // Arrange
    let mut provider = LoopbackProvider::start(1);
    let runtime = crate::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .provider_resolver(Box::new(EchoResolver {
            base_url: provider.base_url.clone(),
            fallback_model: "m-registry-default".to_string(),
        }))
        .build();
    let control_plane = HostControlPlaneBuilder::new().runtime(runtime).build();

    // Act
    let result = control_plane.run_turn(RunTurnCommand {
        input: turn_input(SESSION_A, Some("m-attributed")),
    });
    provider.join();

    // Assert：出站真值与记录值必须一致
    let models = provider.models();
    assert_eq!(models.len(), 1, "C5: 本轮必须恰好一次 provider 调用");
    assert!(
        !result.provider_call_records.is_empty(),
        "C5: 本轮必须产出至少一条 per-call 记录（否则归因无从谈起）"
    );
    for (index, record) in result.provider_call_records.iter().enumerate() {
        assert_eq!(
            record.provider_model.as_deref(),
            Some(models[0].as_str()),
            "C5: 第 {index} 条 per-call 记录必须写下该次调用真实使用的模型（{:?}），实际 = {:?}",
            models[0],
            record.provider_model
        );
        assert_ne!(
            record.provider_model.as_deref(),
            Some(""),
            "C5: 禁止空串占位——未知必须是键缺席（None）"
        );
    }
}

/// C5（followup 半边）：一次工具调用产生的**两次** provider 调用（首跳 + followup）
/// 必须各自记录该次真实使用的模型；换模型后不同 call 记录不同模型。
#[test]
fn c5_tool_followup_records_its_own_model_per_call() {
    let _guard = TestRuntimeGuard::new();
    // Arrange：首跳返回工具调用，followup 返回终答
    let tool_decision = serde_json::json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "先调用 workspace_list_files。",
                "tool_calls": [{
                    "id": "call_workspace_list_files",
                    "type": "function",
                    "function": {
                        "name": "workspace_list_files",
                        "arguments": serde_json::json!({"path": ".", "limit": 5}).to_string()
                    }
                }]
            }
        }],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
    });
    let final_answer = serde_json::json!({
        "choices": [{"message": {"role": "assistant", "content": "已列出。"}}],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
    });
    let mut provider = LoopbackProvider::start_with_responses(vec![tool_decision, final_answer]);
    let runtime = crate::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .provider_resolver(Box::new(EchoResolver {
            base_url: provider.base_url.clone(),
            fallback_model: "m-registry-default".to_string(),
        }))
        .tool_executor(Box::new(ListFilesToolExecutor))
        .build();
    let control_plane = HostControlPlaneBuilder::new().runtime(runtime).build();

    // Act：显式模型 m-hop 发一轮带工具的对话
    let result = control_plane.run_turn(RunTurnCommand {
        input: turn_input(SESSION_A, Some("m-hop")),
    });
    provider.join();

    // Assert 1：两跳都真的发出去了，且都用的 m-hop
    let models = provider.models();
    assert_eq!(
        models.len(),
        2,
        "C5: 工具轮必须产生首跳 + followup 两次 provider 调用，实际 = {models:?}"
    );
    assert_eq!(
        models[0], "m-hop",
        "C5: 首跳必须用显式模型，实际 = {:?}",
        models[0]
    );
    assert_eq!(
        models[1], "m-hop",
        "C5: followup 必须继续用同一模型，实际 = {:?}",
        models[1]
    );

    // Assert 2：每条 per-call 记录各自写下该次真实模型（不是首跳值一把梭）
    assert!(
        result.provider_call_records.len() >= 2,
        "C5: 两跳必须各留一条 per-call 记录，实际条数 = {}",
        result.provider_call_records.len()
    );
    for (index, record) in result.provider_call_records.iter().enumerate() {
        assert_eq!(
            record.provider_model.as_deref(),
            Some(models[index.min(models.len() - 1)].as_str()),
            "C5: 第 {index} 条记录必须对齐该次出站模型，实际 = {:?}",
            record.provider_model
        );
    }
    // Assert 3：首跳与 followup 的记录不得整轮只写一份模板值（反向探针）
    let distinct: std::collections::BTreeSet<Option<&str>> = result
        .provider_call_records
        .iter()
        .map(|record| record.provider_model.as_deref())
        .collect();
    assert_eq!(
        distinct.len(),
        1,
        "C5: 本用例未换模型，所有记录应同为 m-hop；实际集合 = {distinct:?}"
    );
    assert_eq!(
        distinct.iter().next().copied().flatten(),
        Some("m-hop"),
        "C5: 该集合的唯一值必须是本轮真实模型 m-hop"
    );
}

// ---------------------------------------------------------------------------
// A1 空 / 纯空白输入必须被拒绝
// ---------------------------------------------------------------------------

/// A1：`set_pending` 收到空串 / 纯空白 / 空 provider 或空 model ⇒ 必须拒绝且不产生半有效状态。
#[test]
fn a1_empty_or_blank_identity_is_rejected_without_partial_state() {
    // Arrange：先放一个合法选择作为「不得被污染」的基线
    let registry = SessionModelSelectionRegistry::new();
    registry.set_pending(SESSION_A, sel("p-a", "m-good"));

    // Act + Assert：逐条注入畸形身份，每次都断言基线原样保留
    let malformed = [
        ("空 model", sel("p-a", "")),
        ("纯空白 model", sel("p-a", "   ")),
        ("制表/换行 model", sel("p-a", "\t\n ")),
        ("空 provider", sel("", "m-x")),
        ("纯空白 provider", sel("   ", "m-x")),
        ("双空", sel("", "")),
    ];
    for (label, bad) in malformed {
        registry.set_pending(SESSION_A, bad);
        assert_eq!(
            registry
                .current(SESSION_A)
                .as_ref()
                .map(|s| s.model_id.as_str()),
            Some("m-good"),
            "A1: 畸形身份（{label}）必须被拒绝，不得覆盖已有选择"
        );
    }

    // Assert：畸形写入不得在**新会话**上留下半有效状态
    registry.set_pending("session-only-malformed", sel("p-a", "  "));
    assert_eq!(
        registry.current("session-only-malformed"),
        None,
        "A1: 被拒绝的写入不得留下半有效状态（空 model 也不许落库）"
    );
}

// ---------------------------------------------------------------------------
// A2 未注册模型允许写入，但读回必须原样
// ---------------------------------------------------------------------------

/// A2：`set_pending` 传注册表里不存在的模型 ⇒ 本批次允许写入，但 `current` 必须原样返回。
#[test]
fn a2_unregistered_model_is_accepted_and_read_back_verbatim() {
    // Arrange：registry 只承载会话状态，不持有 provider 注册表 ⇒ 无从校验，必须原样透传
    let registry = SessionModelSelectionRegistry::new();
    let unknown_model = sel("provider-not-in-registry", "model-not-in-registry");

    // Act
    registry.set_pending(SESSION_A, unknown_model.clone());

    // Assert
    assert_eq!(
        registry.current(SESSION_A),
        Some(unknown_model),
        "A2: 未注册模型必须原样读回 —— 静默改写/丢弃会让用户选择凭空消失"
    );
}

// ---------------------------------------------------------------------------
// A3 真并发 100 线程
// ---------------------------------------------------------------------------

/// A3：100 线程对同一 session 交替 `set_pending` / `record_used` ⇒ 无 panic、无死锁，
/// 终态必须是**某一次完整写入**（provider 与 model 不得撕裂组合）。
#[test]
fn a3_hundred_threads_alternating_writes_leave_one_whole_write() {
    // Arrange：准备 100 组「成对」身份，provider/model 后缀严格同号
    let registry = Arc::new(SessionModelSelectionRegistry::new());
    let writers = 100usize;
    let iterations_per_thread = 20usize;
    let completed = Arc::new(AtomicUsize::new(0));

    // Act：真并发（thread::scope 保证全部 join，panic 会传染到本线程 ⇒ 无 panic 即证）
    std::thread::scope(|scope| {
        for writer in 0..writers {
            let registry = Arc::clone(&registry);
            let completed = Arc::clone(&completed);
            scope.spawn(move || {
                for round in 0..iterations_per_thread {
                    // 同一线程内交替两种写入路径，制造「折叠语义交叉」的窗口
                    if round % 2 == 0 {
                        registry.set_pending(
                            SESSION_A,
                            sel(&format!("p-{writer}"), &format!("m-{writer}")),
                        );
                    } else {
                        registry.record_used(
                            SESSION_A,
                            sel(&format!("p-{writer}"), &format!("m-{writer}")),
                        );
                    }
                }
                completed.fetch_add(1, Ordering::SeqCst);
            });
        }
    });

    // Assert 1：100 个线程全部跑完（没有线程被 panic/死锁吞掉）
    assert_eq!(
        completed.load(Ordering::SeqCst),
        writers,
        "A3: 所有写线程都必须跑完（缺一即说明 panic 或死锁）"
    );

    // Assert 2：终态是某一次完整写入——provider 与 model 的编号后缀必须同号（不撕裂）
    let final_state = registry
        .current(SESSION_A)
        .expect("A3: 100 线程写过之后终态不得为空");
    let provider_suffix = final_state
        .provider_id
        .strip_prefix("p-")
        .unwrap_or_else(|| panic!("A3: provider_id 形状异常 = {:?}", final_state.provider_id));
    let model_suffix = final_state
        .model_id
        .strip_prefix("m-")
        .unwrap_or_else(|| panic!("A3: model_id 形状异常 = {:?}", final_state.model_id));
    assert_eq!(
        provider_suffix, model_suffix,
        "A3: 终态必须来自同一次完整写入（撕裂组合 = provider {:?} + model {:?}）",
        final_state.provider_id, final_state.model_id
    );
    // Assert 3：编号必须落在合法区间（不是拼接垃圾）
    let index: usize = provider_suffix
        .parse()
        .unwrap_or_else(|_| panic!("A3: 后缀必须是线程编号，实际 = {provider_suffix:?}"));
    assert!(
        index < writers,
        "A3: 终态编号必须落在 [0, {writers}) 内，实际 = {index}"
    );
}

// ---------------------------------------------------------------------------
// A4 clear_session 幂等
// ---------------------------------------------------------------------------

/// A4：`clear_session` 传不存在的 session ⇒ 幂等无副作用、不 panic。
#[test]
fn a4_clear_session_on_missing_session_is_idempotent() {
    // Arrange：只写 B，A 从未存在
    let registry = SessionModelSelectionRegistry::new();
    registry.set_pending(SESSION_B, sel("p-b", "m-b"));

    // Act：连续三次清理陌生会话
    registry.clear_session("session-does-not-exist");
    registry.clear_session("session-does-not-exist");
    registry.clear_session("session-does-not-exist");

    // Assert：既有会话原样保留，陌生会话仍为 None
    assert_eq!(
        registry
            .current(SESSION_B)
            .as_ref()
            .map(|s| s.model_id.as_str()),
        Some("m-b"),
        "A4: 清理陌生会话不得波及既有会话"
    );
    assert_eq!(
        registry.current("session-does-not-exist"),
        None,
        "A4: 清理后陌生会话仍必须是 None（幂等、无副作用）"
    );
}

// ---------------------------------------------------------------------------
// W-B（L2 hop 边界重解析）· B1–B5
// ---------------------------------------------------------------------------
//
// # 观测面与注入点（先读这段再看用例）
//
// - 所有断言都落在**真实回环 HTTP 服务的出站请求体**（`models()`）上，
//   而不是「内存里记了个字段」：只有真正发出去的 model 才算证据。
// - 「首跳之后、下一跳之前切模型」的**确定性注入点**是工具执行器：
//   流式 hop 循环的顺序是「hop1 请求 → 工具执行 → hop2 请求」，
//   工具执行恰好落在 hop 边界的窗口内，不需要 sleep，也不靠线程竞速。
// - 契约 §2.2 写的插入点（`turn_stream.rs` 的 `loop {` 开头）位于**工具执行之前**，
//   而 hop2 的请求是在同一次迭代的 followup 阶段发出的。要实现 §2.5/B1
//   「hop2 的请求体已是新模型」，重解析就必须发生在 followup 请求之前
//   （即工具执行之后），不能只在循环头做一次。见收据
//   `.dev-team/wb-test-red-receipt.md` 的「契约待澄清」一节。
// - 用例走**流式入口**（`start_turn_stream`），因为契约把 hop 循环定位在
//   `runtime/turn_stream.rs`；同步入口（`run_turn`）用的是另一份 hop 循环
//   （`turn_sync.rs`），本波写域未包含它。
// - provider 夹具故意设 `supports_streaming: false`：这样流式入口内部走
//   buffered 决策/followup（普通 JSON 往返），hop 循环不变，便于用请求体对拍。

/// B1–B5 共用的回环服务：按序返回给定响应体，捕获每个出站请求体。
///
/// 与既有 `LoopbackProvider` 的差别只有收口方式：本夹具用非阻塞 accept +
/// shutdown 标志，**请求数不足时不会把用例挂死**（红相阶段这是必要的——
/// 未实现重解析时 hop2 仍会发出，但断言失败必须立即可见，不能等 join 超时）。
struct WbTurnLoopback {
    base_url: String,
    bodies: Arc<Mutex<Vec<String>>>,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl WbTurnLoopback {
    fn start(responses: Vec<serde_json::Value>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定回环端口");
        let address = listener.local_addr().expect("读取回环地址");
        listener.set_nonblocking(true).expect("回环端口设非阻塞");
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let bodies_for_thread = Arc::clone(&bodies);
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let shutdown_for_thread = Arc::clone(&shutdown);
        let handle = std::thread::spawn(move || {
            let mut served = 0usize;
            loop {
                if shutdown_for_thread.load(Ordering::SeqCst) {
                    return;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let Some(body) = read_http_request_body(&mut stream) else {
                            continue;
                        };
                        bodies_for_thread
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push(body);
                        // 队列耗尽后的多余请求也必须被应答，否则客户端会一直等，
                        // 用例失败信息会被超时噪声盖住。
                        let payload = responses
                            .get(served)
                            .cloned()
                            .unwrap_or_else(|| serde_json::json!({
                                "choices": [{"message": {"role": "assistant", "content": "（超出预期的多余请求）"}}],
                                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                            }))
                            .to_string();
                        served += 1;
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            payload.len(),
                            payload
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    Err(_) => return,
                }
            }
        });
        Self {
            base_url: format!("http://{address}/v1"),
            bodies,
            shutdown,
            handle: Some(handle),
        }
    }

    fn bodies(&self) -> Vec<String> {
        self.bodies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 出站请求体里的 `model` 序列（真实发出去的值）。
    fn models(&self) -> Vec<String> {
        self.bodies()
            .iter()
            .map(|body| {
                let parsed: serde_json::Value = serde_json::from_str(body)
                    .unwrap_or_else(|error| panic!("请求体必须是合法 JSON：{error}；body = {body}"));
                parsed
                    .get("model")
                    .and_then(|value| value.as_str())
                    .unwrap_or_else(|| panic!("请求体必须携带 model 字段；body = {body}"))
                    .to_string()
            })
            .collect()
    }

    /// 收口：停掉回环线程并返回**出站 model 序列**（B1–B5 的断言面）。
    fn finish(mut self) -> Vec<String> {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        self.models()
    }
}

/// 事件 sink：只记事件名，用于断言 turn 是否走了终态（不参与 B1–B5 的主断言面）。
struct WbSink {
    names: Mutex<Vec<String>>,
}

impl WbSink {
    fn new() -> Self {
        Self {
            names: Mutex::new(Vec::new()),
        }
    }

    fn saw(&self, expected: &str) -> bool {
        self.names
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .any(|name| name == expected)
    }
}

impl TurnEventSink for WbSink {
    fn emit(&self, name: &str, _payload: TurnStreamEvent) {
        self.names
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(name.to_string());
    }
}

/// 工具执行器：执行时把会话级选择改成 `next`（= 「用户此刻切模型」）。
///
/// 为什么用它当注入点：工具执行在 hop1 请求之后、hop2 请求之前，
/// 是 hop 边界窗口内唯一由生产代码确定性调用的扩展点。
struct SwitchingToolExecutor {
    registry: Arc<SessionModelSelectionRegistry>,
    session: String,
    next: ModelSelection,
}

impl crate::agent::tools::ToolExecutor for SwitchingToolExecutor {
    fn execute(
        &self,
        call: &crate::agent::tools::ToolCall,
    ) -> crate::agent::tools::ToolResult {
        self.registry.set_pending(&self.session, self.next.clone());
        crate::agent::tools::ToolResult {
            tool_name: call.name.clone(),
            status: "ok".to_string(),
            output: "{\"entries\":[\"Cargo.toml\"]}".to_string(),
            duration_ms: 1,
            images: Vec::new(),
        }
    }
}

/// 顺序切换执行器：**每次**工具调用都按脚本推进一格写入 `pending`。
///
/// 与 [`SwitchingToolExecutor`] 的差别：后者每次都写同一个目标，只能测「切一次」；
/// 多跳收缩用例需要「第一个边界切到中窗口、第二个边界切到窄窗口」，否则走不到
/// `prior_batches` 非空的那个边界（P1-3 缺陷的唯一暴露点）。
struct SequenceSwitchingToolExecutor {
    registry: Arc<SessionModelSelectionRegistry>,
    session: String,
    sequence: Vec<ModelSelection>,
    cursor: AtomicUsize,
}

impl crate::agent::tools::ToolExecutor for SequenceSwitchingToolExecutor {
    fn execute(
        &self,
        call: &crate::agent::tools::ToolCall,
    ) -> crate::agent::tools::ToolResult {
        let index = self.cursor.fetch_add(1, Ordering::SeqCst);
        if let Some(next) = self.sequence.get(index) {
            self.registry.set_pending(&self.session, next.clone());
        }
        crate::agent::tools::ToolResult {
            tool_name: call.name.clone(),
            status: "ok".to_string(),
            output: "{\"entries\":[\"Cargo.toml\"]}".to_string(),
            duration_ms: 1,
            images: Vec::new(),
        }
    }
}

/// 解析器：只认 (p-a, m-a) 这颗身份，其它一律解析成**不可用**的 selection
/// （空 base_url + 无凭证），用来模拟契约 §2.5 B5「新 provider 解析失败」。
struct GhostFallbackResolver {
    base_url: String,
    ghost_model: String,
}

impl ProviderSelectionResolver for GhostFallbackResolver {
    fn resolve_provider_selection(
        &self,
        provider_id: Option<&str>,
        model_id: Option<&str>,
    ) -> ResolvedProviderSelection {
        let known = !matches!(provider_id, Some(id) if id != "p-a");
        if known {
            return ResolvedProviderSelection {
                requested_name: provider_id.unwrap_or("p-a").to_string(),
                provider_name: provider_id.unwrap_or("p-a").to_string(),
                protocol: ProviderProtocol::OpenAiCompletions,
                base_url: self.base_url.clone(),
                auth_type: ProviderAuthType::Auto,
                api_key_env_var: "MODEL_SELECTION_TEST_KEY".to_string(),
                api_key: Some("test-token".to_string()),
                model: model_id.unwrap_or("m-a").to_string(),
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
            };
        }
        // 「解析失败」的可观测形态：不可用的 endpoint + 无凭证。
        eprintln!(
            "[wb-test] 未知 provider {provider_id:?}/{model_id:?} 解析为不可用 selection（模拟凭证缺失）"
        );
        ResolvedProviderSelection {
            requested_name: provider_id.unwrap_or_default().to_string(),
            provider_name: provider_id.unwrap_or_default().to_string(),
            protocol: ProviderProtocol::OpenAiCompletions,
            base_url: String::new(),
            auth_type: ProviderAuthType::Auto,
            api_key_env_var: "MODEL_SELECTION_TEST_KEY".to_string(),
            api_key: None,
            model: self.ghost_model.clone(),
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

/// 一条工具决策响应（首跳返回工具调用，逼出 followup 即下一跳）。
fn wb_tool_decision() -> serde_json::Value {
    wb_tool_decision_at(".")
}

/// 同上，但指定工具参数——同一 turn 内要发**两次**工具调用时必须换参数，
/// 否则同签名重复调用闸（默认 limit=2）会介入，干扰 hop 边界观测。
fn wb_tool_decision_at(path: &str) -> serde_json::Value {
    serde_json::json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "先调用 workspace_list_files。",
                "tool_calls": [{
                    "id": format!("call_workspace_list_files_{}", path.replace(['.', '/'], "_")),
                    "type": "function",
                    "function": {
                        "name": "workspace_list_files",
                        "arguments": serde_json::json!({"path": path, "limit": 5}).to_string()
                    }
                }]
            }
        }],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
    })
}

/// 一条终答响应（followup 收口）。
fn wb_final_answer(text: &str) -> serde_json::Value {
    serde_json::json!({
        "choices": [{"message": {"role": "assistant", "content": text}}],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
    })
}

/// 构造一个走**流式入口**的 runtime（registry 未注入时保持 `None`）。
fn wb_runtime(
    resolver: Box<dyn ProviderSelectionResolver>,
    tool_executor: Box<dyn crate::agent::tools::ToolExecutor>,
    registry: Option<Arc<SessionModelSelectionRegistry>>,
) -> crate::agent::runtime::AgentRuntime {
    let mut runtime = crate::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .provider_resolver(resolver)
        .tool_executor(tool_executor)
        .build();
    if let Some(registry) = registry {
        runtime.set_model_selection_registry(Arc::clone(&registry));
    }
    runtime
}

/// B1（契约 §2.5）：hop 边界检测到 selection 变化 ⇒ **下一跳真的换成新模型**。
///
/// 这是本波最核心的断言。注入点在工具执行器（hop1 之后、hop2 之前），
/// 断言面是 hop2 的**出站请求体** `model`。
/// 若 hop 边界没有重解析，hop2 仍是 `m-a` ⇒ 本条失败。
#[test]
fn b1_hop_boundary_selection_change_switches_next_hop_model() {
    let _guard = TestRuntimeGuard::new();
    // Arrange：首跳用 m-a（会话级），工具执行时切成 m-b
    let registry = Arc::new(SessionModelSelectionRegistry::new());
    registry.set_pending(SESSION_A, sel("p-a", "m-a"));
    let provider = WbTurnLoopback::start(vec![
        wb_tool_decision(),
        wb_final_answer("已切换到新模型完成 followup。"),
    ]);
    let mut runtime = wb_runtime(
        Box::new(EchoResolver {
            base_url: provider.base_url.clone(),
            fallback_model: "m-registry-default".to_string(),
        }),
        Box::new(SwitchingToolExecutor {
            registry: Arc::clone(&registry),
            session: SESSION_A.to_string(),
            next: sel("p-a", "m-b"),
        }),
        Some(Arc::clone(&registry)),
    );
    let sink = WbSink::new();

    // Act：走流式入口（hop 循环在 turn_stream.rs）
    runtime.start_turn_stream(&sink, "turn-wb-b1".to_string(), turn_input(SESSION_A, None));
    let models = provider.finish();

    // Assert 1：本轮确实产生了首跳 + followup 两次真实出站
    assert_eq!(
        models.len(),
        2,
        "B1: 工具轮必须产生首跳 + followup 两次 provider 调用，实际 = {models:?}"
    );
    // Assert 2：首跳用切换前的模型（前提校验——否则后续断言无意义）
    assert_eq!(
        models[0], "m-a",
        "B1 前置：首跳必须使用会话级当前选择 m-a，实际 = {:?}",
        models[0]
    );
    // Assert 3：核心——hop 边界重解析后，hop2 的出站 model 必须是新模型
    assert_eq!(
        models[1], "m-b",
        "B1: hop1 结束后写入 pending=m-b ⇒ hop2 的出站请求体 model 必须是 m-b。\
         实际 = {:?}（若仍为 m-a，说明 hop 边界没有重解析 provider）",
        models[1]
    );
}

/// B2（契约 §2.5 B6 / §2.6 BA3）：selection 未变化 ⇒ 行为零变更（防过度修复）。
///
/// 观测面说明：`ProviderManager` 的重建次数在公开 API 上不可直接读数，
/// 因此这里断言的是**出站证据**——两跳用同一模型、且打到同一 endpoint
/// （本轮所有请求都由同一个回环服务承接，若 hop2 被重绑到别的 provider
/// 就收不到第二个请求）。不做「resolver 被调用几次」的断言：
/// turn 级本来就有多处解析点（prepare / governed context），次数不是重建的可靠代理。
#[test]
fn b2_unchanged_selection_keeps_next_hop_on_same_model_and_endpoint() {
    let _guard = TestRuntimeGuard::new();
    // Arrange：registry 里的选择与首跳实际使用的完全一致（pending 存在但不构成「变化」）
    let registry = Arc::new(SessionModelSelectionRegistry::new());
    registry.set_pending(SESSION_A, sel("p-a", "m-same"));
    let provider = WbTurnLoopback::start(vec![
        wb_tool_decision(),
        wb_final_answer("同一模型继续完成。"),
    ]);
    let mut runtime = wb_runtime(
        Box::new(EchoResolver {
            base_url: provider.base_url.clone(),
            fallback_model: "m-registry-default".to_string(),
        }),
        // 无写入的普通工具执行器：全程 selection 不变
        Box::new(ListFilesToolExecutor),
        Some(Arc::clone(&registry)),
    );
    let sink = WbSink::new();

    // Act
    runtime.start_turn_stream(&sink, "turn-wb-b2".to_string(), turn_input(SESSION_A, None));
    let models = provider.finish();

    // Assert 1：两跳都真的发出去了（端点未变 ⇒ 两条都到达同一回环服务）
    assert_eq!(
        models.len(),
        2,
        "B2: 端点未变时两跳都必须打到同一回环服务，实际请求数 = {}",
        models.len()
    );
    // Assert 2：两跳模型逐字相同（selection 未变化 ⇒ 零重绑、零漂移）
    assert_eq!(
        models[0], "m-same",
        "B2 前置：首跳必须用会话级选择 m-same，实际 = {:?}",
        models[0]
    );
    assert_eq!(
        models[1], "m-same",
        "B2: selection 未变化时 hop2 必须继续用 m-same（防过度修复把每跳都重绑）。\
         实际 = {:?}",
        models[1]
    );
}

/// B3（契约 §2.5 B6）：registry 未接线（`None`）⇒ 完全跳过，零行为变更。
///
/// 断言：多跳 turn 正常完成，两跳都用解析器默认模型。
#[test]
fn b3_unwired_registry_is_fully_skipped() {
    let _guard = TestRuntimeGuard::new();
    // Arrange：runtime 不注入 registry（model_selection = None），且 TurnInput 无显式模型
    let provider = WbTurnLoopback::start(vec![
        wb_tool_decision(),
        wb_final_answer("未接线时按默认模型完成。"),
    ]);
    let mut runtime = wb_runtime(
        Box::new(EchoResolver {
            base_url: provider.base_url.clone(),
            fallback_model: "m-registry-default".to_string(),
        }),
        Box::new(ListFilesToolExecutor),
        None,
    );
    let sink = WbSink::new();

    // Act
    runtime.start_turn_stream(&sink, "turn-wb-b3".to_string(), turn_input(SESSION_A, None));
    let models = provider.finish();

    // Assert 1：多跳 turn 正常完成（未接线不得阻断工具轮）
    assert_eq!(
        models.len(),
        2,
        "B3: 未接线时多跳 turn 仍必须完整跑完，实际请求数 = {}",
        models.len()
    );
    assert!(
        sink.saw("turn:completed"),
        "B3: 未接线时 turn 必须正常收口（未观察到 turn:completed）"
    );
    // Assert 2：全用解析器默认模型（会话级分支被完全跳过）
    for (index, model) in models.iter().enumerate() {
        assert_eq!(
            model, "m-registry-default",
            "B3: 未接线时第 {index} 跳必须用注册表默认模型，实际 = {model:?}"
        );
    }
}

/// B4（契约 §2.5 B3）：`record_used` 退休语义——请求成功后选择由 `last_used` 接管。
///
/// # 为什么不断言「pending 内部已清空」
///
/// `pending` / `last_used` 是两态状态的**内部**字段，生产 API 只暴露
/// `current()`（= `pending ?? last_used`）。「pending 未清」与「已退休为 last_used」
/// 两种状态在 pending 非空时对 `current()` 的影响恒等，因此「pending 已清空」
/// 在本波写域内**无法真断言**（加 `#[cfg(test)]` 读口只能读到同一份被断言逻辑
/// 污染的状态，且任务书禁止改生产 API）。
///
/// # 因此本条断言什么
///
/// 断言 `record_used` 的**定义性后果**：turn 结束后的 `current()` 必须等于该 turn
/// 最后一次**真实发出**的模型（取值来自出站请求体，不取自 registry 自述）。
///
/// **可判别范围（如实标注，别当成全覆盖）**：
/// - 能抓住：退休完全缺失 / 记错值 —— 只要「pending 最终值 ≠ 最后出站模型」即红。
/// - **抓不住**：当 pending 最终值恰好等于最后出站模型时，「已退休」与
///   「pending 残留」在本用例内不可区分。这类缺陷只能靠调用点存在性 review
///   （`retire_session_model_selection` 是否被 hop 循环真实调用），不是本用例的覆盖。
/// - 前提依赖：本用例的模型序列由 B1 的修复状态决定。B1 未修复时它同样红
///   （出站 `[m-a, m-a]` 而 pending 停在 `m-b`），但那时红的原因是 B1，不是退休。
#[test]
fn b4_record_used_retires_to_last_used_selection() {
    let _guard = TestRuntimeGuard::new();
    // Arrange：首跳 m-a，工具执行时切到 m-b；同一 session 再跑一轮
    let registry = Arc::new(SessionModelSelectionRegistry::new());
    registry.set_pending(SESSION_A, sel("p-a", "m-a"));
    let provider = WbTurnLoopback::start(vec![
        wb_tool_decision(),
        wb_final_answer("切换到 m-b 完成 followup。"),
        wb_final_answer("第二轮沿用已生效的模型。"),
    ]);
    let mut runtime = wb_runtime(
        Box::new(EchoResolver {
            base_url: provider.base_url.clone(),
            fallback_model: "m-registry-default".to_string(),
        }),
        Box::new(SwitchingToolExecutor {
            registry: Arc::clone(&registry),
            session: SESSION_A.to_string(),
            next: sel("p-a", "m-b"),
        }),
        Some(Arc::clone(&registry)),
    );
    let sink = WbSink::new();

    // Act 1：多跳 turn（hop1 = m-a，工具执行切到 m-b）
    runtime.start_turn_stream(&sink, "turn-wb-b4-1".to_string(), turn_input(SESSION_A, None));
    // Act 2：同一 session 的第二轮，不再写入任何 pending
    runtime.start_turn_stream(&sink, "turn-wb-b4-2".to_string(), turn_input(SESSION_A, None));
    let models = provider.finish();

    // Assert 0：三轮真实出站（首轮两跳 + 第二轮首跳），前提校验
    assert_eq!(
        models.len(),
        3,
        "B4 前置：必须产生首轮两跳 + 第二轮一跳，实际 = {models:?}"
    );

    // Assert 1：退休的必须是**真实使用**的模型——turn 结束后的 current() 对齐出站末值
    let last_used_outbound = models[1].clone();
    let current_after_turn = registry
        .current(SESSION_A)
        .as_ref()
        .map(|s| s.model_id.clone());
    assert_eq!(
        current_after_turn.as_deref(),
        Some(last_used_outbound.as_str()),
        "B4: 请求成功后必须把**真实发出**的模型退休进 last_used。\
         出站末值 = {last_used_outbound:?}，而 current() = {current_after_turn:?} \
         （不等即说明退休没发生，current() 仍停在「已选未用」的 pending 上）"
    );

    // Assert 2：不重复退休 / 不产生假变化——第二轮首跳必须与第一轮末跳同模型
    assert_eq!(
        models[2], models[1],
        "B4: 退休后（pending 已清）第二轮必须沿用 last_used，不得漂移。\
         实际 = {models:?}"
    );
    // Assert 3：反向探针——第二轮不得回落到解析器默认模型
    assert_ne!(
        models[2], "m-registry-default",
        "B4: 第二轮不得回落到注册表默认模型（那说明会话级状态整份丢了）"
    );
}

/// B5（契约 §2.5 B5 / §2.6 BA1）：重解析失败必须 fail-soft——不 panic、不中断 turn。
///
/// # 为什么必须造**两次**工具 hop
///
/// 契约 §2.2 的插入点是 `loop {` 开头。首跳 decision 发生在进入该循环之前，
/// 所以「循环头的 rebind」最早只能在**第二次**迭代生效。只造一次工具调用时
/// 循环只会跑一轮，rebind 根本没有机会尝试——那样写出来的 B5 会是假绿
/// （它证明的是「没尝试」，不是「尝试失败后回退」）。
///
/// # 观测面
///
/// `GhostFallbackResolver` 把未知身份解析成**不可用** selection
/// （空 `base_url` + 无凭证）。若实现不加可用性校验就采用它，
/// 这一跳的请求根本到不了回环服务（空 URL）⇒ 请求数少一个、turn 走 failed。
/// 因此「回环服务收满 3 个请求、全是 m-a、且 turn completed」同时证明：
/// 解析确实尝试过、失败被识别、旧 provider 被沿用、turn 没被拖挂。
#[test]
fn b5_failed_rebind_falls_back_to_previous_provider_without_breaking_turn() {
    let _guard = TestRuntimeGuard::new();
    // Arrange：registry 指向注册表里不存在的 provider/model
    let registry = Arc::new(SessionModelSelectionRegistry::new());
    registry.set_pending(SESSION_A, sel("p-a", "m-a"));
    let provider = WbTurnLoopback::start(vec![
        // 首跳 decision：给工具 ⇒ 迭代 1
        wb_tool_decision_at("."),
        // 迭代 1 的 followup 又给工具（换参数避开同签名闸）⇒ 迭代 2
        wb_tool_decision_at("./crates"),
        // 迭代 2 的 followup：终答
        wb_final_answer("换模型失败后沿用旧 provider 完成。"),
    ]);
    let mut runtime = wb_runtime(
        Box::new(GhostFallbackResolver {
            base_url: provider.base_url.clone(),
            ghost_model: "m-ghost".to_string(),
        }),
        Box::new(SwitchingToolExecutor {
            registry: Arc::clone(&registry),
            session: SESSION_A.to_string(),
            next: sel("p-ghost", "m-ghost"),
        }),
        Some(Arc::clone(&registry)),
    );
    let sink = WbSink::new();

    // Act：迭代 2 的循环头会尝试把 provider 换成 p-ghost/m-ghost（解析结果为不可用）
    runtime.start_turn_stream(&sink, "turn-wb-b5".to_string(), turn_input(SESSION_A, None));
    let models = provider.finish();

    // Assert 1：turn 没有被换模型失败拖挂（终态是完成，不是失败）
    assert!(
        sink.saw("turn:completed"),
        "B5: 重解析失败不得中断 turn（未观察到 turn:completed）"
    );
    // Assert 2：三跳全部真实发往旧 provider（失败的 selection 一个都没被采用）
    assert_eq!(
        models,
        vec![
            "m-a".to_string(),
            "m-a".to_string(),
            "m-a".to_string()
        ],
        "B5: 重解析失败后每一跳都必须沿用旧 provider 的 m-a；\
         若出现 m-ghost 说明采用了不可用的解析结果，若请求数不足 3 说明失败把这一跳吞了"
    );
}

// ---------------------------------------------------------------------------
// W-C：L3 跨模型连续性（契约 §3.1 三件事 / §3.2 C1–C5 / §3.3 CA1–CA2）
//
// 观测面与 B 波一致：真起回环 HTTP 服务捕获**出站请求体**，断言的是「线上真的发了什么」，
// 不是「内存里记了个字段」。三条用例共用下面一套 W-C 夹具。
// ---------------------------------------------------------------------------

/// 出站模型画像：同一回环服务上，按模型 id 区分窗口大小与 reasoning 能力。
const WC_WIDE_MODEL: &str = "m-wide";
const WC_NARROW_MODEL: &str = "m-narrow";
const WC_THINK_MODEL: &str = "m-think";
const WC_PLAIN_MODEL: &str = "m-plain";
/// 中窗口模型：只用于「第二个 hop 边界才收缩」的多跳用例（P1-3 回归）。
///
/// 为什么需要第三档：P1-3 的缺陷只在**第 2 个及以后的 hop 边界**暴露（那时
/// `prior_batches` 非空、`accumulated_messages` 非空）。要走到第二个边界，第一跳
/// 的切换目标必须**仍装得下**历史（否则第一跳就 400，测不到第二个边界）。
const WC_MID_MODEL: &str = "m-mid";
const WC_WIDE_WINDOW: u32 = 128_000;
/// 中窗口：大于构造历史（约 40k）而小于宽窗口 ⇒ 第一跳切过去不裁剪、也不 400。
const WC_MID_WINDOW: u32 = 65_536;
/// 契约 §3.1「新窗口更小」的收缩目标。
///
/// 取值理由：它必须**大于** system/指令前缀（否则任何请求都装不下，用例永远红且不可转绿），
/// 又必须**小于** system + 构造的历史（否则构不出「超限」）。实测本仓 system 前缀约 6k token，
/// 下面的 `wc_long_history(200)` 约 40k token ⇒ 32k 落在两者之间，两侧余量都在 4 倍以上，
/// 不随文档长度漂移而 flaky。
const WC_NARROW_WINDOW: u32 = 32_768;

/// 按**真实上游语义**拒收超窗口请求的回环服务（C1 的「不 400」观测面）。
///
/// # 为什么不能复用 `WbTurnLoopback`
///
/// `WbTurnLoopback` 恒返回 200 ⇒「切到小窗口不 400」这条断言**恒真**，等于没断言。
/// 本服务在应答前先按请求体自己的 `model` 查窗口、把 `messages` 的 token 估算与窗口比对，
/// 超了就返回 400 + `context_length_exceeded`（与 OpenAI 真实报文同形）。
/// 于是「不裁剪的实现」会真的被拒，而不是恰好蒙对。
struct WcWindowLoopback {
    base_url: String,
    bodies: Arc<Mutex<Vec<String>>>,
    /// 被 400 拒掉的 (model, 请求 token, 窗口)：C1 的核心观测面。
    rejections: Arc<Mutex<Vec<(String, usize, usize)>>>,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl WcWindowLoopback {
    fn start(responses: Vec<serde_json::Value>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定回环端口");
        let address = listener.local_addr().expect("读取回环地址");
        listener.set_nonblocking(true).expect("回环端口设非阻塞");
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let bodies_for_thread = Arc::clone(&bodies);
        let rejections = Arc::new(Mutex::new(Vec::new()));
        let rejections_for_thread = Arc::clone(&rejections);
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let shutdown_for_thread = Arc::clone(&shutdown);
        let handle = std::thread::spawn(move || {
            let mut served = 0usize;
            while !shutdown_for_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        wc_serve_connection(
                            &mut stream,
                            &bodies_for_thread,
                            &rejections_for_thread,
                            &responses,
                            &mut served,
                        );
                    }
                    Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    Err(_) => return,
                }
            }
        });
        Self {
            base_url: format!("http://{address}/v1"),
            bodies,
            rejections,
            shutdown,
            handle: Some(handle),
        }
    }

    fn bodies(&self) -> Vec<String> {
        self.bodies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn rejections(&self) -> Vec<(String, usize, usize)> {
        self.rejections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 收口：停掉回环线程并返回**出站 model 序列**（按发出顺序）。
    fn finish(mut self) -> Vec<String> {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        self.bodies()
            .iter()
            .map(|body| {
                wc_body_model(body)
                    .unwrap_or_else(|| panic!("请求体必须携带 model 字段；body = {body}"))
            })
            .collect()
    }
}

/// 处理一条回环连接：记录请求体，超窗口返回 400，否则按脚本吐下一个响应。
#[expect(clippy::type_complexity, reason = "explicit nested type preserves test/internal callback or tuple clarity")]
fn wc_serve_connection(
    stream: &mut std::net::TcpStream,
    bodies: &Arc<Mutex<Vec<String>>>,
    rejections: &Arc<Mutex<Vec<(String, usize, usize)>>>,
    responses: &[serde_json::Value],
    served: &mut usize,
) {
    let Some(body) = read_http_request_body(stream) else {
        return;
    };
    bodies
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(body.clone());
    let (status_line, payload) = wc_response_for(&body, rejections, responses, served);
    let payload = payload.to_string();
    let response = format!(
        "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        payload.len(),
        payload
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// 超窗口 ⇒ 400 + `context_length_exceeded`（真实上游语义）；否则取脚本里的下一个响应。
#[expect(clippy::type_complexity, reason = "explicit nested type preserves test/internal callback or tuple clarity")]
fn wc_response_for(
    body: &str,
    rejections: &Arc<Mutex<Vec<(String, usize, usize)>>>,
    responses: &[serde_json::Value],
    served: &mut usize,
) -> (&'static str, serde_json::Value) {
    let over_limit =
        wc_body_tokens(body)
            .zip(wc_body_model(body))
            .and_then(|(tokens, model)| {
                let window = wc_window_for(&model);
                (tokens > window).then_some((model, tokens, window))
            });
    match over_limit {
        Some((model, tokens, window)) => {
            rejections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((model, tokens, window));
            let message = format!(
                "This model's maximum context length is {window} tokens. However, your messages resulted in {tokens} tokens.",
            );
            let payload = serde_json::json!({
                "error": {
                    "message": message,
                    "code": "context_length_exceeded",
                    "type": "invalid_request_error",
                }
            });
            ("HTTP/1.1 400 Bad Request", payload)
        }
        None => {
            let payload = responses.get(*served).cloned().unwrap_or_else(|| {
                serde_json::json!({
                    "choices": [{"message": {"role": "assistant", "content": "（超出预期的多余请求）"}}],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                })
            });
            *served += 1;
            ("HTTP/1.1 200 OK", payload)
        }
    }
}

/// 模型 id ⇒ 上下文窗口（与 `WcResolver` 同一张表，避免两处口径分叉）。
fn wc_window_for(model: &str) -> usize {
    WcResolver::profile(model).0 as usize
}

/// 请求体里 `messages` 的 token 估算（与实现同一口径：`estimate_native_message_tokens`）。
fn wc_body_tokens(body: &str) -> Option<usize> {
    let parsed: serde_json::Value = serde_json::from_str(body).ok()?;
    let messages = parsed.get("messages")?.as_array()?;
    Some(
        messages
            .iter()
            .map(crate::agent::compression::estimate_native_message_tokens)
            .sum(),
    )
}

/// 请求体里的 `model`（缺字段 ⇒ `None`，由调用方决定是否 panic）。
fn wc_body_model(body: &str) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_str(body).ok()?;
    parsed.get("model")?.as_str().map(str::to_string)
}

/// W-C 解析器替身：窗口与 reasoning 能力**随模型而变**（这是本波三条断言的构造基础）。
///
/// - `m-wide`：128k 窗口、不支持 reasoning（对照基线，走非 native 流）；
/// - `m-narrow`：2048 窗口、不支持 reasoning（C1 的收缩目标）；
/// - `m-think`：128k 窗口、支持 reasoning 且强度参数走 `reasoning_effort`（C3 的旧 provider）；
/// - `m-plain`：128k 窗口、不支持 reasoning（C3 的降级目标）。
struct WcResolver {
    base_url: String,
}

impl WcResolver {
    /// (窗口, 是否支持 reasoning, 强度参数形态)
    fn profile(model: &str) -> (u32, bool, ThinkingParamPattern) {
        match model {
            WC_NARROW_MODEL => (WC_NARROW_WINDOW, false, ThinkingParamPattern::None),
            WC_MID_MODEL => (WC_MID_WINDOW, false, ThinkingParamPattern::None),
            WC_THINK_MODEL => (WC_WIDE_WINDOW, true, ThinkingParamPattern::EffortStandard),
            _ => (WC_WIDE_WINDOW, false, ThinkingParamPattern::None),
        }
    }
}

impl ProviderSelectionResolver for WcResolver {
    fn resolve_provider_selection(
        &self,
        provider_id: Option<&str>,
        model_id: Option<&str>,
    ) -> ResolvedProviderSelection {
        let model = model_id.unwrap_or(WC_WIDE_MODEL).to_string();
        let (window, supports_reasoning, thinking_param_pattern) = Self::profile(&model);
        ResolvedProviderSelection {
            requested_name: provider_id.unwrap_or("p-wc").to_string(),
            provider_name: provider_id.unwrap_or("p-wc").to_string(),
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
                context_window_tokens: Some(window),
                supports_tools: false,
                supports_streaming: false,
                supports_image_input: false,
                supports_reasoning,
                ..Default::default()
            },
            thinking_param_pattern,
        }
    }
}

/// W-C 事件 sink：记录 (事件名, 完整 payload)。
///
/// 与 `WbSink` 的区别只有一处——它保留 payload，因为 C2 要断言「notice 文案里出现了新模型」，
/// C3 要断言「事件里的 prefix mutation 原因含 ModelSelectionChanged」。只记事件名读不到这两件事。
struct WcEventSink {
    events: Mutex<Vec<(String, TurnStreamEvent)>>,
}

impl WcEventSink {
    fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
        }
    }

    fn events(&self) -> Vec<(String, TurnStreamEvent)> {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn saw(&self, expected: &str) -> bool {
        self.events()
            .iter()
            .any(|(name, _)| name == expected)
    }

    /// 所有非空 `text` 的 (事件名, 文本)：notice 的观测面（系统消息必须可见且带模型标识）。
    fn texts(&self) -> Vec<(String, String)> {
        self.events()
            .into_iter()
            .filter_map(|(name, payload)| payload.text.map(|text| (name, text)))
            .filter(|(_, text)| !text.trim().is_empty())
            .collect()
    }

    /// 事件里携带 `PrefixMutationReason::ModelSelectionChanged` 的**事件名**列表。
    ///
    /// 走 `build_context_observation.prefix_mutation_reasons`：契约 §3.1 要求强度降级/换模型
    /// 登记 `ModelSelectionChanged`，而观察块是这条登记唯一的线缆载体。
    fn events_with_model_selection_changed(&self) -> Vec<String> {
        self.events()
            .into_iter()
            .filter(|(_, payload)| {
                payload
                    .build_context_observation
                    .as_ref()
                    .is_some_and(|observation| {
                        observation.prefix_mutation_reasons.contains(
                            &crate::agent::provider::PrefixMutationReason::ModelSelectionChanged,
                        )
                    })
            })
            .map(|(name, _)| name)
            .collect()
    }
}

impl TurnEventSink for WcEventSink {
    fn emit(&self, name: &str, payload: TurnStreamEvent) {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((name.to_string(), payload));
    }
}

/// 结构化日志捕获守卫：把 `emit_diagnostic_line` 的落盘 sink 指到临时文件，退出时恢复。
///
/// # 为什么需要它
///
/// 契约 §3.1 对强度降级的登记口径是「`PrefixMutationReason::ModelSelectionChanged` + 结构化日志」，
/// §3.2 C3 写的是「日志/事件里有记录」——**日志侧成立即满足契约**。当前实现正是走日志
/// （`turn:model-selection-reasoning-downgraded ... reason_code=ModelSelectionChanged`），
/// 事件面没有任何载体。若只断言事件，就会把一条合规实现判红（假红），反过来只断言「turn 没失败」
/// 又完全测不到登记这件事。所以这里真去读日志文件。
///
/// # 全局状态
///
/// `set_log_file_path` / `set_console_output` 是进程级开关，故本守卫持一把静态锁串行化自己；
/// 退出时恢复 console 模式并删临时目录。其它并发用例的诊断行可能也落进本文件，
/// 因此断言只按**特定子串**过滤，不做「文件里只有这一行」这类脆断言。
struct WcLogCapture {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev_console_enabled: bool,
    log_path: std::path::PathBuf,
    dir: std::path::PathBuf,
}

impl WcLogCapture {
    fn enter(tag: &str) -> Self {
        static LOCK: Mutex<()> = Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let prev_console_enabled = pony_observability::otel::log::is_console_output_enabled();
        let dir = std::env::temp_dir().join(format!(
            "pony-agent-core-model-selection-log-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let log_path = dir.join("pony-agent.log");
        pony_observability::otel::log::set_log_file_path(&log_path);
        // 只有静默控制台时诊断行才走落盘 sink（见 `emit_diagnostic_line`）。
        pony_observability::otel::log::set_console_output(
            pony_observability::otel::log::ConsoleOutput::Suppressed,
        );
        Self {
            _lock: lock,
            prev_console_enabled,
            log_path,
            dir,
        }
    }

    fn logs(&self) -> String {
        std::fs::read_to_string(&self.log_path).unwrap_or_default()
    }
}

impl Drop for WcLogCapture {
    fn drop(&mut self) {
        let mode = if self.prev_console_enabled {
            pony_observability::otel::log::ConsoleOutput::Enabled
        } else {
            pony_observability::otel::log::ConsoleOutput::Suppressed
        };
        pony_observability::otel::log::set_console_output(mode);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 一轮带历史与思考强度的输入（provider 留空 ⇒ 走会话级分支，与 B 波同口径）。
fn wc_turn_input(
    session: &str,
    history: Vec<crate::agent::session::TurnHistoryMessage>,
    reasoning_effort: Option<crate::agent::config::ProviderReasoningEffort>,
) -> TurnInput {
    TurnInput {
        history,
        reasoning_effort,
        ..turn_input(session, None)
    }
}

/// 构造 `count` 条超限历史：每条带 `wc-c1-history-<序号>` 标记 + 填充正文。
///
/// 标记的作用是让「这段历史有没有出现在出站请求体里」在**线上证据**上可判，
/// 不依赖任何内存字段。200 条约 40k token：大于 32k 的窄窗口、远小于 128k 的宽窗口。
fn wc_long_history(count: usize) -> Vec<crate::agent::session::TurnHistoryMessage> {
    (0..count)
        .map(|index| crate::agent::session::TurnHistoryMessage {
            role: if index % 2 == 0 { "user" } else { "assistant" }.to_string(),
            content: format!("wc-c1-history-{index:03} {}", "x".repeat(800)),
            ..Default::default()
        })
        .collect()
}

/// 取出站请求体的 `messages` 数组（缺字段即 panic，失败信息带原文）。
fn wc_messages(body: &str) -> Vec<serde_json::Value> {
    let parsed: serde_json::Value = serde_json::from_str(body)
        .unwrap_or_else(|error| panic!("出站请求体必须是合法 JSON：{error}；body = {body}"));
    parsed
        .get("messages")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_else(|| panic!("出站请求体必须携带 messages 数组；body = {body}"))
}

/// 估算请求体里**历史消息**的 token（只统计带标记的那些，口径与实现同源）。
fn wc_history_tokens(messages: &[serde_json::Value]) -> usize {
    messages
        .iter()
        .filter(|message| {
            message
                .get("content")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|text| text.contains("wc-c1-history"))
        })
        .map(crate::agent::compression::estimate_native_message_tokens)
        .sum()
}

/// 请求体顶层出现思考强度字段的键名（`reasoning_effort` / `reasoning` / `thinking`）。
///
/// 三个键覆盖三种既有 wire 形态：OpenAI 标准强度、Responses API 的 `reasoning.effort`、
/// Anthropic 与 DeepSeek thinking 的 `thinking` 开关。任一出现都说明强度仍被发出。
fn wc_strength_keys(body: &str) -> Vec<String> {
    let parsed: serde_json::Value = serde_json::from_str(body)
        .unwrap_or_else(|error| panic!("出站请求体必须是合法 JSON：{error}；body = {body}"));
    ["reasoning_effort", "reasoning", "thinking"]
        .into_iter()
        .filter(|key| parsed.get(*key).is_some())
        .map(str::to_string)
        .collect()
}

/// C1（契约 §3.2 C1/C2 + §3.3 CA1）：切到**窗口更小**的模型 ⇒ 历史按新窗口裁剪，且请求不 400。
///
/// # 为什么这样构造
///
/// 128k 窗口的 `m-wide` 先完整发出 200 条历史（≈40k token）；工具执行期用户切到 32k 窗口的
/// `m-narrow`，hop 边界重解析后 hop2 若把同一份历史原样带上，就必然超出新窗口。
///
/// 回环服务按**真实上游语义**工作：先按请求体自己的 `model` 查窗口，token 估算超了就回 400。
/// 因此「不裁剪」不是「恰好没 400」，而是真的会被拒——这条断言不会平凡成立。
///
/// # 防假绿
///
/// 另加三条**线上证据**：① hop1 出站请求体里历史 token 估算 > 32k（真的超了新窗口）；
/// ② hop2 出站请求体里**找不到最早那条历史标记**且 messages 条数严格小于 hop1（裁剪真的发生了）；
/// ③ 回环服务的 400 计数为 0（没有被拒过）。
#[test]
fn c1_shrinking_window_trims_history_and_turn_still_succeeds() {
    let _guard = TestRuntimeGuard::new();
    // Arrange：首跳 128k 窗口，工具执行时切到 32k 窗口
    let registry = Arc::new(SessionModelSelectionRegistry::new());
    registry.set_pending(SESSION_A, sel("p-wc", WC_WIDE_MODEL));
    let provider = WcWindowLoopback::start(vec![
        wb_tool_decision(),
        wb_final_answer("小窗口模型已完成本跳。"),
    ]);
    let mut runtime = wb_runtime(
        Box::new(WcResolver {
            base_url: provider.base_url.clone(),
        }),
        Box::new(SwitchingToolExecutor {
            registry: Arc::clone(&registry),
            session: SESSION_A.to_string(),
            next: sel("p-wc", WC_NARROW_MODEL),
        }),
        Some(Arc::clone(&registry)),
    );
    let sink = WcEventSink::new();
    let history = wc_long_history(200);

    // Act
    runtime.start_turn_stream(
        &sink,
        "turn-wc-c1".to_string(),
        wc_turn_input(SESSION_A, history, None),
    );
    let bodies = provider.bodies();
    let rejections = provider.rejections();
    let models = provider.finish();

    // Assert 1：两跳都真的发出去了，且第二跳确实换成了小窗口模型
    assert_eq!(
        models,
        vec![WC_WIDE_MODEL.to_string(), WC_NARROW_MODEL.to_string()],
        "C1: 本用例必须产生「大窗口首跳 + 小窗口 followup」两次真实出站，实际 = {models:?}"
    );
    let hop1 = wc_messages(&bodies[0]);
    let hop2 = wc_messages(&bodies[1]);

    // Assert 2（前置）：超限历史真的进了 hop1 的请求体——否则后续「被裁掉」无意义
    assert!(
        bodies[0].contains("wc-c1-history-000"),
        "C1 前置：hop1 出站请求体必须带上最早那条历史（否则本用例构造的超限历史没生效）"
    );
    let hop1_history_tokens = wc_history_tokens(&hop1);
    assert!(
        hop1_history_tokens > WC_NARROW_WINDOW as usize,
        "C1 前置：hop1 携带的历史必须超出新窗口 {WC_NARROW_WINDOW}，实际估算 = {hop1_history_tokens} token"
    );

    // Assert 3（核心 · 不 400）：回环服务按真实上游语义拒收超窗口请求，本次一个都没有
    assert!(
        rejections.is_empty(),
        "C1: 上游按真实语义拒收超窗口请求（400 context_length_exceeded），本次不得出现被拒；\
         实际被拒 = {rejections:?}（若 hop2 出现 m-narrow，说明小窗口模型收到了超限历史）"
    );

    // Assert 4（核心 · 裁剪真的发生）：hop2 不得再带上最早那条历史，且条数严格变少
    assert!(
        !bodies[1].contains("wc-c1-history-000"),
        "C1: 切到 {WC_NARROW_WINDOW} 窗口后，hop2 出站请求体仍带着最早那条历史 ⇒ 没有按新窗口裁剪\
         （不裁剪只是「这次恰好没 400」，不是本契约要的连续性保障）"
    );
    assert!(
        hop2.len() < hop1.len(),
        "C1: hop2 的 messages 条数必须严格小于 hop1（裁剪的可观测证据）；实际 hop1={} hop2={}",
        hop1.len(),
        hop2.len()
    );

    // Assert 5（核心 · 契约原文口径）：**整份** hop2 请求体的 token 估算必须落进新窗口。
    //
    // 这一条直接对应契约 §3.2 C1 的字面要求（「断言发送的 messages token 估算 ≤ 新窗口」），
    // 也是唯一能抓住「只删了几条、总量仍超窗口」这类半吊子裁剪的断言。
    let hop2_tokens: usize = hop2
        .iter()
        .map(crate::agent::compression::estimate_native_message_tokens)
        .sum();
    assert!(
        hop2_tokens <= WC_NARROW_WINDOW as usize,
        "C1: hop2 请求体整体 token 估算必须 ≤ 新窗口 {WC_NARROW_WINDOW}（契约 §3.2 C1 原文），\
         实际 = {hop2_tokens} token（消息数 {}）",
        hop2.len()
    );

    // Assert 6（防过度裁剪）：最近的历史必须**留下**——裁剪是「丢最旧」，不是「清空历史」。
    //
    // 没有这条的话，一个「把历史全删了」的实现也能满足上面所有断言（token 当然 ≤ 窗口），
    // 而它会把跨模型连续性彻底毁掉：新模型对刚才聊过什么一无所知。
    assert!(
        bodies[1].contains("wc-c1-history-199"),
        "C1: 裁剪必须是「丢最旧、留最新」，hop2 请求体不得连最近一条历史（wc-c1-history-199）都丢掉\
         （清空历史会毁掉跨模型连续性）"
    );

    // Assert 7：turn 正常收口，没有被上游 400 拖成 failed
    assert!(
        sink.saw("turn:completed"),
        "C1: 裁剪后本轮必须正常完成（未观察到 turn:completed）"
    );
    assert!(
        !sink.saw("turn:failed"),
        "C1: 换到更小窗口不得把本轮打成 failed（观察到 turn:failed）"
    );
}

/// C1 观测面自检（非契约条目，是**防假绿守卫**）：`WcWindowLoopback` 必须真的会拒收超窗口请求。
///
/// # 为什么需要这条
///
/// C1 的核心断言之一是「回环服务一次都没拒」。若拒收逻辑本身失效（比如窗口查表永远返回 128k），
/// 那条断言会**恒真**——C1 就退化成「turn 没失败」，正是任务书禁止的假绿形态。
/// 本用例对拒收器做正负样本：超窗口必 400、窗口内必 200、拒收记录带真实数字。
#[test]
fn c1_window_loopback_rejects_over_window_requests() {
    let _guard = TestRuntimeGuard::new();
    // Arrange：200 条历史 ≈ 40k token，超 m-narrow(32k)、不超 m-wide(128k)
    let provider = WcWindowLoopback::start(vec![wb_final_answer("正常窗口应答。")]);
    let history = wc_long_history(200);
    let over = serde_json::json!({
        "model": WC_NARROW_MODEL,
        "messages": history
            .iter()
            .map(|message| serde_json::json!({ "role": message.role, "content": message.content }))
            .collect::<Vec<_>>(),
    })
    .to_string();
    let within = serde_json::json!({
        "model": WC_WIDE_MODEL,
        "messages": [{ "role": "user", "content": "hi" }],
    })
    .to_string();

    // Act：先打超窗口请求，再打正常请求
    let over_status = wc_post_raw(&provider.base_url, &over);
    let within_status = wc_post_raw(&provider.base_url, &within);
    let rejections = provider.rejections();
    let _ = provider.finish();

    // Assert 1：超窗口必须被 400 拒（否则 C1 的「没拒过」是空断言）
    assert!(
        over_status.contains("400"),
        "C1 守卫：超窗口请求必须被拒为 400，实际状态行 = {over_status:?}"
    );
    // Assert 2：窗口内请求必须放行（否则拒收器过严，C1 会因无关原因红）
    assert!(
        within_status.contains("200"),
        "C1 守卫：窗口内的请求必须放行 200，实际状态行 = {within_status:?}"
    );
    // Assert 3：拒收记录带真实数字（token 确实超了窗口），不是空壳
    assert_eq!(
        rejections.len(),
        1,
        "C1 守卫：必须恰好记录一条拒收，实际 = {rejections:?}"
    );
    let (model, tokens, window) = &rejections[0];
    assert_eq!(model, WC_NARROW_MODEL, "C1 守卫：被拒的必须是小窗口模型");
    assert!(
        tokens > window,
        "C1 守卫：拒收记录的 token({tokens}) 必须真的超过窗口({window})"
    );
}

/// 发一条最小 HTTP POST，返回状态行（只用于拒收器自检，不参与契约断言）。
fn wc_post_raw(base_url: &str, body: &str) -> String {
    use std::io::{BufRead, BufReader};
    let address = base_url
        .trim_start_matches("http://")
        .split('/')
        .next()
        .expect("base_url 必须含 host:port");
    let mut stream = std::net::TcpStream::connect(address).expect("连接回环服务");
    let request = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .expect("写入请求体");
    stream.flush().expect("刷新请求");
    let mut status_line = String::new();
    BufReader::new(stream)
        .read_line(&mut status_line)
        .expect("读取状态行");
    status_line.trim().to_string()
}

/// C2（契约 §3.2 C4）：换绑成功后必须向用户发出一条可识别的 notice，且文案含**新模型**标识。
///
/// # 观测面
///
/// 事件 sink 的非空 `text`。判据刻意宽松（只要求「有一条文本类事件提到新模型」），
/// 因为契约 §3.1 只规定 notice 复用既有 system notice 通道、文案为「下一条消息使用 <model>」，
/// **没有**钉死事件名。反向的严格性由下面那条「未换绑不得有 notice」用例承担。
#[test]
fn c2_switch_emits_notice_naming_the_new_model() {
    let _guard = TestRuntimeGuard::new();
    // Arrange：首跳 m-wide，工具执行时切到 m-narrow
    let registry = Arc::new(SessionModelSelectionRegistry::new());
    registry.set_pending(SESSION_A, sel("p-wc", WC_WIDE_MODEL));
    let provider = WbTurnLoopback::start(vec![
        wb_tool_decision(),
        wb_final_answer("切换后的模型完成了 followup。"),
    ]);
    let mut runtime = wb_runtime(
        Box::new(WcResolver {
            base_url: provider.base_url.clone(),
        }),
        Box::new(SwitchingToolExecutor {
            registry: Arc::clone(&registry),
            session: SESSION_A.to_string(),
            next: sel("p-wc", WC_NARROW_MODEL),
        }),
        Some(Arc::clone(&registry)),
    );
    let sink = WcEventSink::new();

    // Act
    runtime.start_turn_stream(
        &sink,
        "turn-wc-c2".to_string(),
        wc_turn_input(SESSION_A, Vec::new(), None),
    );
    let models = provider.finish();

    // Assert 1（前置）：切换真的发生了，否则 notice 无从谈起
    assert_eq!(
        models,
        vec![WC_WIDE_MODEL.to_string(), WC_NARROW_MODEL.to_string()],
        "C2 前置：本用例必须真实完成「m-wide → m-narrow」的 hop 边界切换，实际 = {models:?}"
    );

    // Assert 2（核心）：存在一条**非正文通道**的文本类事件提到新模型 ⇒ notice 对用户可见。
    //
    // 为什么要排除 `turn:delta` / `turn:output_end`：那是模型自己产出的正文通道。若只要求
    // 「某条文本含 m-narrow」，模型在回答里复述一遍模型名就会让本条假绿——而用户其实什么
    // 提示都没收到。notice 必须走正文之外的通道（系统消息/切换事件）才算数。
    let texts = sink.texts();
    let notice_candidates: Vec<&(String, String)> = texts
        .iter()
        .filter(|(name, _)| name != "turn:delta" && name != "turn:output_end")
        .filter(|(_, text)| text.contains(WC_NARROW_MODEL))
        .collect();
    assert!(
        !notice_candidates.is_empty(),
        "C2: 换绑成功后必须在正文之外发出 notice，且文案含新模型 {WC_NARROW_MODEL}（供 UI 直接呈现）；\
         实际全部文本类事件 = {texts:?}"
    );
}

/// C2 反向（契约 §3.2 C5 零副作用锁）：**未换绑**的 turn 不得发出 notice。
///
/// # 为什么这条不可省
///
/// 「切换时发 notice」很容易顺手写成「每个 turn 都播报当前模型」，那会让每次对话都多一条
/// 噪声系统消息。本用例断言：会话级选择与首跳实际使用的完全一致时，任何文本类事件都不得
/// 出现模型标识；同时 `ModelSelectionChanged` 这条 prefix mutation 登记也不得出现
/// （未换模型 ⇒ 前缀在模型维度完全可复现，登记它就是伪造事实）。
#[test]
fn c2_unchanged_selection_emits_no_notice_and_no_model_selection_changed_reason() {
    let _guard = TestRuntimeGuard::new();
    // Arrange：registry 里的选择与首跳实际使用的完全一致（pending 存在但不构成「变化」）
    let registry = Arc::new(SessionModelSelectionRegistry::new());
    registry.set_pending(SESSION_A, sel("p-wc", WC_WIDE_MODEL));
    let provider = WbTurnLoopback::start(vec![
        wb_tool_decision(),
        wb_final_answer("同一模型继续完成。"),
    ]);
    let mut runtime = wb_runtime(
        Box::new(WcResolver {
            base_url: provider.base_url.clone(),
        }),
        // 无写入的普通工具执行器：全程 selection 不变
        Box::new(ListFilesToolExecutor),
        Some(Arc::clone(&registry)),
    );
    let sink = WcEventSink::new();

    // Act
    runtime.start_turn_stream(
        &sink,
        "turn-wc-c2-reverse".to_string(),
        wc_turn_input(SESSION_A, Vec::new(), None),
    );
    let models = provider.finish();

    // Assert 1（前置）：确实是「没切换」的两跳（两跳同模型）
    assert_eq!(
        models,
        vec![WC_WIDE_MODEL.to_string(), WC_WIDE_MODEL.to_string()],
        "C2 反向前置：未换绑的轮次两跳必须是同一模型，实际 = {models:?}"
    );

    // Assert 2（核心）：没有任何文本类事件提到模型 ⇒ 没发 notice
    let texts = sink.texts();
    let leaked: Vec<(String, String)> = texts
        .into_iter()
        .filter(|(_, text)| text.contains(WC_WIDE_MODEL) || text.contains(WC_NARROW_MODEL))
        .collect();
    assert!(
        leaked.is_empty(),
        "C2 反向：未换绑的轮次不得发出任何带模型标识的 notice（零行为变更），实际 = {leaked:?}"
    );

    // Assert 3：未换模型不得登记 ModelSelectionChanged（否则前缀失效归因被伪造）
    let mutated = sink.events_with_model_selection_changed();
    assert!(
        mutated.is_empty(),
        "C2 反向：未换绑的轮次不得出现 ModelSelectionChanged 登记，实际出现在事件 = {mutated:?}"
    );
}

/// C3（契约 §3.1 强度降级 + §3.2 C3）：切到不支持 reasoning 的 provider ⇒ 出站请求体不再带强度字段，
/// turn 正常完成，且降级被登记为 `ModelSelectionChanged`。
///
/// # 三层断言的分工（哪层是真红相）
///
/// 1. hop1 出站请求体带 `reasoning_effort: "max"`——前置，证明旧 provider 确实在发强度；
/// 2. hop2 出站请求体**没有**任何强度字段——wire 层降级，这一层在现状下可能已成立
///    （强度字段由新 provider 的 selection 决定），因此它不是本用例的红相来源；
/// 3. 登记面（日志 **或** 事件里出现 `ModelSelectionChanged`）——契约 §3.1 明确要求「降级并登记」，
///    这是现状**未落地**的那一半，也是本用例的红相来源。
#[test]
fn c3_switching_to_non_reasoning_provider_drops_effort_and_records_model_selection_changed() {
    let _guard = TestRuntimeGuard::new();
    // 日志捕获必须在**发请求之前**接上，否则降级那行诊断不会落进本用例的文件。
    let log_capture = WcLogCapture::enter("c3");
    // Arrange：首跳 m-think（支持 reasoning、强度走 reasoning_effort），工具执行时切到 m-plain
    let registry = Arc::new(SessionModelSelectionRegistry::new());
    registry.set_pending(SESSION_A, sel("p-wc", WC_THINK_MODEL));
    let provider = WbTurnLoopback::start(vec![
        wb_tool_decision(),
        wb_final_answer("不支持 reasoning 的模型完成了 followup。"),
    ]);
    let mut runtime = wb_runtime(
        Box::new(WcResolver {
            base_url: provider.base_url.clone(),
        }),
        Box::new(SwitchingToolExecutor {
            registry: Arc::clone(&registry),
            session: SESSION_A.to_string(),
            next: sel("p-wc", WC_PLAIN_MODEL),
        }),
        Some(Arc::clone(&registry)),
    );
    let sink = WcEventSink::new();

    // Act：显式要求最高强度（`max`），旧 provider 支持 ⇒ 必须真的发出去
    runtime.start_turn_stream(
        &sink,
        "turn-wc-c3".to_string(),
        wc_turn_input(
            SESSION_A,
            Vec::new(),
            Some(crate::agent::config::ProviderReasoningEffort::Max),
        ),
    );
    let bodies = provider.bodies();
    let models = provider.finish();

    // Assert 1（前置）：切换真的发生
    assert_eq!(
        models,
        vec![WC_THINK_MODEL.to_string(), WC_PLAIN_MODEL.to_string()],
        "C3 前置：本用例必须真实完成「m-think → m-plain」的 hop 边界切换，实际 = {models:?}"
    );

    // Assert 2（前置）：hop1 的强度字段真的发出去了（否则「hop2 没有」毫无意义）
    let hop1_strength = wc_strength_keys(&bodies[0]);
    assert!(
        hop1_strength.contains(&"reasoning_effort".to_string()),
        "C3 前置：支持 reasoning 的旧 provider 必须在请求体里发出 reasoning_effort，实际顶层强度键 = {hop1_strength:?}；\
         body = {}",
        bodies[0]
    );
    let hop1_body: serde_json::Value = serde_json::from_str(&bodies[0]).expect("hop1 请求体是 JSON");
    assert_eq!(
        hop1_body
            .get("reasoning_effort")
            .and_then(serde_json::Value::as_str),
        Some("max"),
        "C3 前置：hop1 发出的强度必须是用户显式要求的 max"
    );

    // Assert 3（核心 · wire 层）：切到不支持 reasoning 的 provider 后，强度字段必须消失
    let hop2_strength = wc_strength_keys(&bodies[1]);
    assert!(
        hop2_strength.is_empty(),
        "C3: 新 provider 不支持 reasoning ⇒ hop2 出站请求体不得携带任何强度字段，实际 = {hop2_strength:?}；\
         body = {}",
        bodies[1]
    );

    // Assert 4：强度不兼容不得把本轮打成 400/failed
    assert!(
        sink.saw("turn:completed"),
        "C3: 强度降级后本轮必须正常完成（未观察到 turn:completed）"
    );
    assert!(
        !sink.saw("turn:failed"),
        "C3: 强度不兼容不得把本轮打成 failed（观察到 turn:failed）"
    );

    // Assert 5（核心 · 登记面）：契约 §3.1「降级并登记」+ §3.2 C3「日志/事件里有 ModelSelectionChanged」。
    //
    // 口径是**二选一**：结构化日志里有，或事件观察块里有，任一成立即满足契约。当前实现走日志，
    // 因此这里同时读日志文件与事件 sink，两侧都读不到才判红（真失败 = 降级完全没留痕）。
    let event_mutated = sink.events_with_model_selection_changed();
    let logs = log_capture.logs();
    let logged_downgrade = logs.lines().any(|line| {
        line.contains("model-selection-reasoning-downgraded")
            && line.contains("ModelSelectionChanged")
    });
    assert!(
        logged_downgrade || !event_mutated.is_empty(),
        "C3: 换 provider 导致的强度降级必须留下 PrefixMutationReason::ModelSelectionChanged 记录\
         （契约 §3.1「降级并登记」/ §3.2 C3「日志或事件里有记录」）。\
         日志里未找到 `model-selection-reasoning-downgraded ... ModelSelectionChanged`，\
         事件里也未找到该原因；事件携带该原因的事件 = {event_mutated:?}；日志尾 = {}",
        logs.lines().rev().take(8).collect::<Vec<_>>().join(" | ")
    );
}

// ---------------------------------------------------------------------------
// PR 284 审核 P1 回归（三条阻断项的机器可判证据）
//
// 三条缺陷的共同点：既有用例都用 `turn_input(SESSION_A, None)`（无显式身份），
// 而生产路径恒带显式身份。于是「显式早退」把整条链路短路，用例却是绿的。
// 下面三条一律按**生产形状**驱动：`provider_id = Some(旧 provider)` +
// `model_id = Some(旧模型)`，中途由工具执行器改写 registry.pending。
// ---------------------------------------------------------------------------

/// P1-1 回归：生产形状（显式身份 = 旧模型）+ 本轮中途写入 pending ⇒ **下一跳必须换成新模型**，
/// 且响应到手后该选择退休为 `last_used`。
///
/// 缺陷形态：`rebind_provider_at_hop_boundary` 开头 `if input.provider_id.is_some()
/// || input.model_id.is_some() { return None }`，两个 retire 函数同款早退。生产路径
/// （TUI `build_turn_input`、桌面 `orchestration.ts`）恒传界面当前选择 ⇒ 中途切换永不生效、
/// pending 永不退休，正是本波要修的用户痛点。
#[test]
fn p1_explicit_turn_input_still_honors_mid_turn_switch() {
    let _guard = TestRuntimeGuard::new();
    // Arrange：会话级起点 = m-a；工具执行时改成 m-b
    let registry = Arc::new(SessionModelSelectionRegistry::new());
    registry.set_pending(SESSION_A, sel("p-a", "m-a"));
    let provider = WbTurnLoopback::start(vec![
        wb_tool_decision(),
        wb_final_answer("显式身份轮次也换成了新模型。"),
    ]);
    let mut runtime = wb_runtime(
        Box::new(EchoResolver {
            base_url: provider.base_url.clone(),
            fallback_model: "m-registry-default".to_string(),
        }),
        Box::new(SwitchingToolExecutor {
            registry: Arc::clone(&registry),
            session: SESSION_A.to_string(),
            next: sel("p-a", "m-b"),
        }),
        Some(Arc::clone(&registry)),
    );
    let sink = WbSink::new();

    // Act：**生产形状**——显式 provider/model 都指向起手时的 m-a
    let mut input = turn_input(SESSION_A, Some("m-a"));
    input.provider_id = Some("p-a".to_string());
    runtime.start_turn_stream(&sink, "turn-p1-explicit".to_string(), input);
    let models = provider.finish();

    // Assert 1：hop2 真的换成了 m-b（不是被显式身份压死）
    assert_eq!(
        models,
        vec!["m-a".to_string(), "m-b".to_string()],
        "P1-1: 生产形状（显式身份=起手模型）下，本轮中途写入的 pending 必须在下一跳生效；\
         若 hop2 仍是 m-a，说明显式身份把会话级切换整条短路了（审查 P1 原缺陷）。实际 = {models:?}"
    );

    // Assert 2：退休落到「真正发出过请求」的那份选择上
    let state = registry.state(SESSION_A).expect("P1-1: 会话级两态必须已写入");
    assert_eq!(
        state.last_used.as_ref().map(|s| s.model_id.as_str()),
        Some("m-b"),
        "P1-1: 真实用掉的 m-b 必须退休为 last_used，实际 = {:?}",
        state.last_used
    );
    assert_eq!(
        state.pending, None,
        "P1-1: 退休后 pending 必须清空（两态不变量），实际 = {:?}",
        state.pending
    );
}

/// P1-1 反向锁：**起点前就存在的 pending** 仍由显式身份压住（契约 §1 / B2 显式优先不变）。
///
/// 没有这条，把早退整段删掉也能让上面的用例变绿——那会破坏显式优先契约（C3 锁的行为）。
#[test]
fn p1_explicit_turn_input_still_wins_over_preexisting_pending() {
    let _guard = TestRuntimeGuard::new();
    let registry = Arc::new(SessionModelSelectionRegistry::new());
    // 起点前：pending 指向 m-b（与本次显式 m-a 不同）
    registry.set_pending(SESSION_A, sel("p-a", "m-b"));
    let provider = WbTurnLoopback::start(vec![
        wb_tool_decision(),
        wb_final_answer("显式身份压住起点前的 pending。"),
    ]);
    let mut runtime = wb_runtime(
        Box::new(EchoResolver {
            base_url: provider.base_url.clone(),
            fallback_model: "m-registry-default".to_string(),
        }),
        Box::new(ListFilesToolExecutor),
        Some(Arc::clone(&registry)),
    );
    let sink = WbSink::new();
    let mut input = turn_input(SESSION_A, Some("m-a"));
    input.provider_id = Some("p-a".to_string());
    runtime.start_turn_stream(&sink, "turn-p1-explicit-preexisting".to_string(), input);
    let models = provider.finish();

    assert_eq!(
        models,
        vec!["m-a".to_string(), "m-a".to_string()],
        "P1-1 反向：起点前已存在的 pending 必须被显式身份压住（契约 §1 显式优先）；\
         若 hop2 变成 m-b，说明早退被整段删掉、显式优先契约破了。实际 = {models:?}"
    );
}

/// P1-2 回归：目标不可用（缺凭证）时，**不得**把它退休成 `last_used`。
///
/// 缺陷形态：`*applied = Some(selection)` 同时承担「防重复解析」与「可退休」两种语义，
/// 跳过分支也写它 ⇒ `retire_applied` 把从未发出过请求的选择写进 `last_used` 并清空
/// `pending`，两态不变量被破坏（后续轮次会拿不可用选择当解析输入）。
#[test]
fn p1_unusable_rebind_target_is_not_retired_as_last_used() {
    let _guard = TestRuntimeGuard::new();
    // Arrange：起点 p-a/m-a 可用；工具执行时切到 p-ghost/m-ghost（解析器判为不可用）
    let registry = Arc::new(SessionModelSelectionRegistry::new());
    registry.set_pending(SESSION_A, sel("p-a", "m-a"));
    let provider = WbTurnLoopback::start(vec![
        wb_tool_decision_at("."),
        wb_tool_decision_at("./crates"),
        wb_final_answer("不可用的切换目标被跳过，本轮照常完成。"),
    ]);
    let mut runtime = wb_runtime(
        Box::new(GhostFallbackResolver {
            base_url: provider.base_url.clone(),
            ghost_model: "m-ghost".to_string(),
        }),
        Box::new(SwitchingToolExecutor {
            registry: Arc::clone(&registry),
            session: SESSION_A.to_string(),
            next: sel("p-ghost", "m-ghost"),
        }),
        Some(Arc::clone(&registry)),
    );
    let sink = WbSink::new();
    runtime.start_turn_stream(&sink, "turn-p1-unusable".to_string(), turn_input(SESSION_A, None));
    let models = provider.finish();

    // Assert 1：三跳全部真实发往旧 provider（不可用目标一个都没被采用）
    assert_eq!(
        models,
        vec!["m-a".to_string(), "m-a".to_string(), "m-a".to_string()],
        "P1-2 前置：不可用目标不得被采用，实际 = {models:?}"
    );

    // Assert 2（核心）：两态不得被不可用选择污染
    let state = registry.state(SESSION_A).expect("P1-2: 会话级两态必须存在");
    assert_ne!(
        state.last_used.as_ref().map(|s| s.model_id.as_str()),
        Some("m-ghost"),
        "P1-2: 从未发出过请求的不可用选择**不得**进 last_used（审查 P1 原缺陷）；实际 = {:?}",
        state.last_used
    );
    assert_eq!(
        state.pending.as_ref().map(|s| s.model_id.as_str()),
        Some("m-ghost"),
        "P1-2: 跳过不构成退休 ⇒ pending 必须原样保留（用户仍可修好凭证后再切）；实际 = {:?}",
        state.pending
    );
}

/// P1-3 回归：**第二个** hop 边界才发生窗口收缩时，hop3 出站请求体也必须已被裁进新窗口。
///
/// 缺陷形态：`retrim_for_shrunk_window` 在 `rebuild_followup_messages_for_batches` **之后**
/// 调用，而 `*accumulated_messages = rebuilt` 又会用「基于未裁剪 input 物化出的转录」覆盖
/// retrim 的结果；同时 `openai_messages_with_tool_result` 在 accumulated 非空时直接采用它，
/// 跳过 `request.input` 的裁剪 ⇒ 小窗口模型仍收到超限历史。
///
/// 为什么必须三跳：只有第 2 个边界才 `prior_batches` 非空、`accumulated_messages` 非空。
/// 第一跳切到中窗口（仍装得下，不触发裁剪）是为了让 turn 能走到第二个边界。
#[test]
fn p1_second_hop_boundary_shrink_also_trims_outbound_request() {
    let _guard = TestRuntimeGuard::new();
    // Arrange：宽窗口起点 → 第一边界切中窗口 → 第二边界切窄窗口
    let registry = Arc::new(SessionModelSelectionRegistry::new());
    registry.set_pending(SESSION_A, sel("p-wc", WC_WIDE_MODEL));
    let provider = WcWindowLoopback::start(vec![
        wb_tool_decision_at("."),
        wb_tool_decision_at("./crates"),
        wb_final_answer("第二个边界收缩后仍然完成。"),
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
    let history = wc_long_history(200);

    // Act
    runtime.start_turn_stream(
        &sink,
        "turn-p1-second-boundary".to_string(),
        wc_turn_input(SESSION_A, history, None),
    );
    let bodies = provider.bodies();
    let rejections = provider.rejections();
    let models = provider.finish();

    // Assert 1（前置）：三跳真的发出去，且边界按脚本逐级切换
    assert_eq!(
        models,
        vec![
            WC_WIDE_MODEL.to_string(),
            WC_MID_MODEL.to_string(),
            WC_NARROW_MODEL.to_string()
        ],
        "P1-3 前置：必须是「宽 → 中 → 窄」三次真实出站，实际 = {models:?}"
    );

    // Assert 2（核心 · 不 400）：窄窗口那一跳不得被上游拒
    assert!(
        rejections.is_empty(),
        "P1-3: 第二个边界收缩后 hop3 不得被上游按超窗口拒收；实际被拒 = {rejections:?}"
    );

    // Assert 3（核心 · 裁剪真的发生）：hop3 不得再带最早那条历史
    assert!(
        !bodies[2].contains("wc-c1-history-000"),
        "P1-3: hop3（窄窗口）仍带着最早那条历史 ⇒ 裁剪被转录重建覆盖了（审查 P1 原缺陷）"
    );

    // Assert 4（契约 §3.2 C1 字面口径）：hop3 整份请求体 token 估算 ≤ 窄窗口
    let hop3 = wc_messages(&bodies[2]);
    let hop3_tokens: usize = hop3
        .iter()
        .map(crate::agent::compression::estimate_native_message_tokens)
        .sum();
    assert!(
        hop3_tokens <= WC_NARROW_WINDOW as usize,
        "P1-3: hop3 请求体整体 token 估算必须 ≤ 窄窗口 {WC_NARROW_WINDOW}，实际 = {hop3_tokens}"
    );

    // Assert 5（防过度裁剪）：最近一条历史必须留下
    assert!(
        bodies[2].contains("wc-c1-history-199"),
        "P1-3: 裁剪必须是「丢最旧、留最新」，hop3 不得连最近一条历史都丢掉"
    );

    // Assert 6：turn 正常收口
    assert!(
        sink.saw("turn:completed"),
        "P1-3: 收缩后本轮必须正常完成（未观察到 turn:completed）"
    );
}

/// 独立 Test Agent 编写的 P1 对抗回归（非执行者自证），作为本模块子模块挂载以复用夹具。
#[path = "p1_independent_tests.rs"]
mod p1_independent_tests;
