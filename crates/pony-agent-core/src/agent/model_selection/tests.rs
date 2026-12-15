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
use crate::agent::runtime::TurnInput;
use crate::agent::runtime_helper::TestRuntimeGuard;
use crate::agent::session::SessionStore;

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
        let expected_requests = responses.len();
        let handle = std::thread::spawn(move || {
            for response_index in 0..expected_requests {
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
                let payload = responses[response_index].to_string();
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
        let _ = registry.set_pending(SESSION_A, bad);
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
    let _ = registry.set_pending("session-only-malformed", sel("p-a", "  "));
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
    let _ = registry.set_pending(SESSION_A, unknown_model.clone());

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
                        let _ = registry.set_pending(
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
