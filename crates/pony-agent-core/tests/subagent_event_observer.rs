//! 红相验收 · C2「子代理实时事件镜像」。
//!
//! 契约：`.dev-team/contract-matrix-subagent-session-view.md` §C2
//! —— core 暴露进程级观察者槽，`SubagentStreamCollectorSink` 在完成自身收集后
//! 原样把 `(name, payload)` 转发给观察者；观察者缺失时零开销且收集语义不变。
//!
//! 红相判据：实现前因找不到 `set_subagent_event_observer` 等符号而**编译失败**。

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use pony_agent_core::agent::runtime::TurnStreamEvent;
use pony_agent_core::agent::subagent_runtime::{
    clear_subagent_event_observer, forward_subagent_event_to_observer, set_subagent_event_observer,
    subagent_collector_sink_probe,
};
use pony_agent_core::agent::turn_flow::TurnEventSink;

/// 串行化守卫：观察者槽是**进程级单点**（与 `SUBAGENT_ENGINE` 同构），
/// 而 Rust 测试默认多线程并行 ⇒ 三个用例会互相 clear/set 踩踏。
/// 这里用一把测试级互斥锁把本文件的用例串行化（不改任何断言）。
fn observer_test_guard() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 记录型观察者：把收到的 `(事件名, sessionId, text)` 逐条存进共享向量。
///
/// 必须连 `text` 一起记：C2 的「先转发、后收集」顺序只有用正文存在性才能判死 ——
/// 收集分支会 `mem::take(payload.text)`，顺序一旦颠倒，观察者收到的是被掏空的事件。
#[derive(Default)]
struct RecordingSink {
    #[expect(clippy::type_complexity, reason = "explicit nested type preserves test/internal callback or tuple clarity")]
    seen: Mutex<Vec<(String, Option<String>, Option<String>)>>,
}

impl RecordingSink {
    fn snapshot(&self) -> Vec<(String, Option<String>, Option<String>)> {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl TurnEventSink for RecordingSink {
    fn emit(&self, name: &str, payload: TurnStreamEvent) {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((name.to_string(), payload.session_id, payload.text));
    }
}

fn event(session_id: &str, text: &str) -> TurnStreamEvent {
    serde_json::from_value(serde_json::json!({
        "turnId": format!("subagent:{session_id}:1"),
        "sessionId": session_id,
        "text": text,
        "kind": "delta",
    }))
    .expect("TurnStreamEvent 必须可由 wire JSON 反序列化")
}

/// C2：注册观察者后，转发入口必须把 `(name, payload)` 原样送达。
#[test]
fn observer_receives_forwarded_subagent_events() {
    let _guard = observer_test_guard();
    clear_subagent_event_observer();
    let sink = Arc::new(RecordingSink::default());
    set_subagent_event_observer(sink.clone());

    forward_subagent_event_to_observer("turn:delta", &event("subagent-c2", "分析中"));
    forward_subagent_event_to_observer("turn:completed", &event("subagent-c2", "完成"));

    let seen = sink.snapshot();
    assert_eq!(
        seen,
        vec![
            (
                "turn:delta".to_string(),
                Some("subagent-c2".to_string()),
                Some("分析中".to_string())
            ),
            (
                "turn:completed".to_string(),
                Some("subagent-c2".to_string()),
                Some("完成".to_string())
            ),
        ],
        "C2 失败：观察者必须收到原样转发的 (name, payload.session_id, payload.text)"
    );
    clear_subagent_event_observer();
}

/// C2 生产路径（评审 P1 `observer-test-bypasses-collector-sink`）：
/// 必须经过真实 `SubagentStreamCollectorSink::emit`，而不是直接调转发函数。
///
/// 判据（对顺序敏感，改顺序必红）：
/// 1. 观察者收到的 `text` 与输入一致（转发发生在收集 `mem::take` 之前）；
/// 2. 收集侧仍拿到该增量（转发不破坏收集语义）；
/// 3. 终态到达后 `saw_terminal=true` 且助手正文收口为终态文本。
#[test]
fn collector_sink_emit_forwards_before_collecting() {
    let _guard = observer_test_guard();
    clear_subagent_event_observer();
    let sink = Arc::new(RecordingSink::default());
    set_subagent_event_observer(sink.clone());

    let (saw_terminal, delta_text, assistant_text) = subagent_collector_sink_probe(&[
        ("turn:delta", event("subagent-c2-probe", "第一段")),
        ("turn:delta", event("subagent-c2-probe", "第二段")),
        ("turn:completed", event("subagent-c2-probe", "收口正文")),
    ]);

    let seen = sink.snapshot();
    assert_eq!(
        seen.iter().map(|(n, _, t)| (n.as_str(), t.as_deref())).collect::<Vec<_>>(),
        vec![
            ("turn:delta", Some("第一段")),
            ("turn:delta", Some("第二段")),
            ("turn:completed", Some("收口正文")),
        ],
        "C2 失败：观察者必须收到**未被收集掏空**的正文（转发必须在收集之前）"
    );
    assert!(saw_terminal, "C2 失败：终态事件后收集侧必须见到 saw_terminal");
    assert_eq!(delta_text, "第一段第二段", "C2 失败：收集侧增量正文不得丢失");
    assert_eq!(assistant_text, "收口正文", "C2 失败：收集侧助手正文必须收口为终态文本");

    clear_subagent_event_observer();
}

/// C2 对抗注入（L2-AT-1）：未注册观察者时转发不得 panic（零开销静默丢弃）。
#[test]
fn forward_without_observer_is_silent_and_does_not_panic() {
    let _guard = observer_test_guard();
    clear_subagent_event_observer();
    forward_subagent_event_to_observer("turn:delta", &event("subagent-c2-none", "无观察者"));
    forward_subagent_event_to_observer("turn:failed", &event("subagent-c2-none", "失败"));
    // 走到这里即证明未 panic；再确认清空后注册-清空幂等。
    clear_subagent_event_observer();
    clear_subagent_event_observer();
}

/// C2 对抗注入（L2-AT-2）：观察者替换后旧观察者不再收到事件（槽语义唯一）。
#[test]
fn replacing_observer_stops_old_delivery() {
    let _guard = observer_test_guard();
    clear_subagent_event_observer();
    let first = Arc::new(RecordingSink::default());
    let second = Arc::new(RecordingSink::default());

    set_subagent_event_observer(first.clone());
    forward_subagent_event_to_observer("turn:delta", &event("subagent-c2-r", "第一批"));

    set_subagent_event_observer(second.clone());
    forward_subagent_event_to_observer("turn:delta", &event("subagent-c2-r", "第二批"));

    assert_eq!(
        first.snapshot().len(),
        1,
        "C2 失败：被替换的旧观察者不得继续收事件"
    );
    assert_eq!(
        second.snapshot().len(),
        1,
        "C2 失败：新观察者必须收到替换后的事件"
    );
    clear_subagent_event_observer();
}
