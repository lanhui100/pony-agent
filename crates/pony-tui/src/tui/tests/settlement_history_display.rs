//! TUI crate 内验收测试：后台结算/子智能体/队友结算**详情**不得进入 TUI 消息流或历史加载。
//!
//! 契约真源：`.dev-team/contract-matrix-settlement-history-display.md`
//! （§3 C3/C7、§4.3 历史加载、§4.7 旧日志兼容）。
//!
//! ## 为什么在 crate 内（而非 `tests/tui_suite/`）
//! `hydrate_state_from_session`（`runtime_bridge/session_ops.rs`）是 `pub(crate)`
//! （经 `crate::tui::runtime_bridge` 再导出），集成测试不可达；本模块驱动**真实**历史
//! 加载函数 + 真实 SQLite 落盘会话（`persist_events`），断言 `TuiState.messages` 的可见形态。
//!
//! ## 用例映射
//! | 契约条目 | 用例 |
//! |---|---|
//! | C3 / §4.3 历史加载（新数据：display_text 摘要） | `hydrate_settlement_wakeup_session_restores_system_summary_without_detail_leak` |
//! | C3 / §4.3 历史加载（仅结算轮、无普通轮） | `hydrate_settlement_only_session_restores_system_summary_without_detail_leak` |
//! | C7 / §4.7 旧日志兼容（无 display_text + assistant 正文） | `hydrate_legacy_settlement_keeps_assistant_reply_without_detail_leak` |
//! | C7 / §4.7 旧日志兼容（仅旧结算轮，覆盖 message_state fallback 风险面） | `hydrate_legacy_settlement_only_session_never_leaks_detail` |
//!
//! ## 未覆盖（如实记录）
//! `consume_subagent_settlements`（`crate::tui::event_loop`）是模块私有 `fn`，且签名接收
//! `EventLoopCtx`（内含 `Terminal<CrosstermBackend<Stdout>>`，无 tty 不可构造）——兄弟测试
//! 模块既不可见也无法在单测里造上下文；已上报 Lead 请求抽 `pub(crate)` seam。§4.4 状态层护栏
//! 由集成测试 `tests/tui_suite/settlement_history_display.rs` 承担。
//!
//! ## 红相纪律
//! - 只读既有测试断言；不改既有用例。
//! - AAA 显式分区、零假测试律、无 `#[ignore]`、无固定 sleep。
//! - 会话数据落在用例私有临时 SQLite（`TempDb` Drop 回收），不触碰用户数据目录。

use super::*;
use crate::tui::runtime_bridge::hydrate_state_from_session;

use pony_agent_core::agent::control_plane::{HostControlPlane, HostControlPlaneBuilder};
use pony_agent_core::agent::graph::GraphRunStore;
use pony_agent_core::agent::orchestration::{
    format_settlement_timeline_label, format_subagent_settlement_message, SettlementActorKind,
    SubagentSettlementNotice, SUBAGENT_SETTLEMENT_HEADER,
};
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::SessionStore;
use pony_agent_core::agent::turn_event::TurnEvent;

use serde_json::{json, Value};

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

// ---------------------------------------------------------------------------
// 夹具与公共脚手架
// ---------------------------------------------------------------------------

const SETTLEMENT_DESCRIPTION: &str = "重构结算详情展示";
const SETTLEMENT_OUTPUT_MARKER: &str = "完整输出摘要-唯一关键字";
const SETTLEMENT_SUBAGENT_ID: &str = "sub-settle-1";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn notice(parent_session_id: &str) -> SubagentSettlementNotice {
    SubagentSettlementNotice {
        parent_session_id: parent_session_id.to_string(),
        subagent_id: SETTLEMENT_SUBAGENT_ID.to_string(),
        description: SETTLEMENT_DESCRIPTION.to_string(),
        stop_reason: "completed".to_string(),
        output_preview: Some(SETTLEMENT_OUTPUT_MARKER.to_string()),
        error: None,
        settled_at_ms: 1_700_000_000_000,
        actor_kind: Some(SettlementActorKind::Subagent),
    }
}

fn settlement_detail(parent_session_id: &str) -> String {
    format_subagent_settlement_message(&[notice(parent_session_id)])
}

fn settlement_summary(parent_session_id: &str) -> String {
    format_settlement_timeline_label(&[notice(parent_session_id)])
}

/// 只应存在于**详情**（模型面）的判定关键字；展示面任何消息正文都不得命中。
fn detail_leak_needles() -> [&'static str; 4] {
    [
        SUBAGENT_SETTLEMENT_HEADER,
        "输出摘要",
        SETTLEMENT_OUTPUT_MARKER,
        SETTLEMENT_SUBAGENT_ID,
    ]
}

/// 夹具判别力自检：详情必须真的带关键字，摘要必须真的干净（防止空断言假绿）。
fn assert_fixture_discriminates(detail: &str, summary: &str) {
    assert!(
        detail.starts_with(SUBAGENT_SETTLEMENT_HEADER),
        "夹具前提：详情必须以结算 header 开头，实际 = {detail:?}"
    );
    for needle in detail_leak_needles() {
        assert!(
            detail.contains(needle),
            "夹具前提：详情必须包含关键字 {needle:?}，实际 = {detail:?}"
        );
        assert!(
            !summary.contains(needle),
            "夹具前提：展示摘要不得包含详情关键字 {needle:?}，实际 = {summary:?}"
        );
    }
    assert_ne!(detail, summary, "夹具前提：详情与摘要必须是不同文本");
}

fn render_messages(state: &TuiState) -> String {
    state
        .messages
        .iter()
        .map(|message| format!("{:?}:{:?}", message.role, message.content))
        .collect::<Vec<_>>()
        .join(" | ")
}

fn assert_no_detail_leak(state: &TuiState, ctx: &str) {
    for message in &state.messages {
        for needle in detail_leak_needles() {
            assert!(
                !message.content.contains(needle),
                "{ctx}: 详情关键字 {needle:?} 泄漏进 TUI 消息（role={:?}），全部消息 = {}",
                message.role,
                render_messages(state)
            );
        }
    }
}

fn parse_event(value: Value) -> TurnEvent {
    serde_json::from_value(value).expect("事件 JSON 必须可反序列化（additive fail-soft）")
}

fn user_event_value(turn_id: &str, text: &str, display_text: Option<&str>) -> Value {
    let mut value = json!({
        "type": "user_message",
        "turn_id": turn_id,
        "text": text,
    });
    if let Some(display_text) = display_text {
        value["display_text"] = json!(display_text);
    }
    value
}

fn assistant_event_value(turn_id: &str, text: &str) -> Value {
    json!({
        "type": "assistant_message",
        "turn_id": turn_id,
        "step": 0,
        "text": text,
    })
}

/// 正常收口事件：不补 `turn_end` 时存储侧会按「崩溃中断轮」虚拟闭合，
/// 与本次验收的结算展示语义无关，故每个落盘轮都按生产形态显式收口。
fn turn_end_completed_event_value(turn_id: &str) -> Value {
    json!({
        "type": "turn_end",
        "turn_id": turn_id,
        "reason": "completed",
    })
}

/// 每条用例独立的临时目录，Drop 时递归回收（谁创建谁清理）。
struct TempDb {
    dir: PathBuf,
}

impl TempDb {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pony-agent-tui-settlement-{tag}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp db dir");
        Self { dir }
    }

    fn db_path(&self) -> PathBuf {
        self.dir.join("sessions.db")
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 落盘一个含 turn_events 的会话（生产 resume 形态：投影空 → 装载侧由事件重建）。
fn seed_sqlite_session(db_path: &Path, session_id: &str, turns: &[(&str, Vec<Value>)]) {
    let mut store = SessionStore::open_sqlite_at(db_path);
    store.stamp_workspace_id(session_id, "default");
    let branch = store
        .session_active_branch_id(session_id)
        .unwrap_or_else(|| "main".to_string());
    for (turn_id, values) in turns {
        let events: Vec<TurnEvent> = values.iter().cloned().map(parse_event).collect();
        let persisted = store.persist_events(session_id, turn_id, &branch, events);
        assert!(persisted, "persist_events 必须成功（turn={turn_id}）");
    }
    store.release_log_writers_for_test();
}

fn control_plane_with_store(store: SessionStore) -> HostControlPlane {
    let runtime = AgentRuntimeBuilder::new().session_store(store).build();
    // graph_run_store 显式给内存实现：避免单测写默认用户数据目录。
    HostControlPlaneBuilder::new()
        .runtime(runtime)
        .graph_run_store(GraphRunStore::new())
        .build()
}

fn hydrate_from_sqlite(db_path: &Path, session_id: &str) -> TuiState {
    let store = SessionStore::open_lazy_at(db_path);
    let control_plane = control_plane_with_store(store);
    let mut state = TuiState::default();
    state.session_id = session_id.to_string();
    hydrate_state_from_session(&mut state, &control_plane, session_id);
    state
}

// ---------------------------------------------------------------------------
// §4.3 / C3：历史加载（新数据：display_text 承载展示摘要）
// ---------------------------------------------------------------------------

/// C3 / §4.3：结算唤醒轮（`text`=详情、`display_text`=摘要）落盘后经
/// `hydrate_state_from_session` 回放：消息流只出现 `MessageRole::System` 摘要行，
/// 任何消息正文都不得出现详情关键字，普通轮原样保留。
#[test]
fn hydrate_settlement_wakeup_session_restores_system_summary_without_detail_leak() {
    // Arrange
    let sandbox = TempDb::new("new-wakeup");
    let session_id = "tui-hydrate-settlement-new";
    let detail = settlement_detail(session_id);
    let summary = settlement_summary(session_id);
    assert_fixture_discriminates(&detail, &summary);
    seed_sqlite_session(
        &sandbox.db_path(),
        session_id,
        &[
            (
                "turn-settle",
                vec![
                    user_event_value("turn-settle", &detail, Some(&summary)),
                    assistant_event_value("turn-settle", "已汇总结算结果"),
                    turn_end_completed_event_value("turn-settle"),
                ],
            ),
            (
                "turn-normal",
                vec![
                    user_event_value("turn-normal", "普通提问", None),
                    assistant_event_value("turn-normal", "普通回答"),
                    turn_end_completed_event_value("turn-normal"),
                ],
            ),
        ],
    );

    // Act
    let state = hydrate_from_sqlite(&sandbox.db_path(), session_id);

    // Assert —— C3：唯一 System 摘要行
    let system_contents: Vec<&str> = state
        .messages
        .iter()
        .filter(|message| message.role == MessageRole::System)
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(
        system_contents,
        vec![summary.as_str()],
        "C3/§4.3：结算唤醒轮必须还原为唯一 System 摘要行，实际消息 = {}",
        render_messages(&state)
    );

    // Assert —— 详情零泄漏
    assert_no_detail_leak(&state, "hydrate 新数据结算会话");

    // Assert —— 结算轮不得作为 User 气泡；普通用户轮原样保留
    let user_contents: Vec<&str> = state
        .messages
        .iter()
        .filter(|message| message.role == MessageRole::User)
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(
        user_contents,
        vec!["普通提问"],
        "C3/C6：结算轮不得产出 User 气泡，普通用户轮必须保留，实际消息 = {}",
        render_messages(&state)
    );
    let assistant_contents: Vec<&str> = state
        .messages
        .iter()
        .filter(|message| message.role == MessageRole::Assistant)
        .map(|message| message.content.as_str())
        .collect();
    assert!(
        assistant_contents.contains(&"已汇总结算结果")
            && assistant_contents.contains(&"普通回答"),
        "assistant 正文不得被误删，实际消息 = {}",
        render_messages(&state)
    );
    assert_eq!(
        state.status_text,
        format!("Resumed {session_id}"),
        "hydrate 必须完整跑完（状态行可证）"
    );
}

/// C3 / §4.3：会话里**只有结算唤醒轮**（无 assistant 回复、无普通轮）时，历史加载
/// 同样只还原 System 摘要行、不泄漏详情、不产出 User 气泡。
#[test]
fn hydrate_settlement_only_session_restores_system_summary_without_detail_leak() {
    // Arrange
    let sandbox = TempDb::new("new-only");
    let session_id = "tui-hydrate-settlement-only";
    let detail = settlement_detail(session_id);
    let summary = settlement_summary(session_id);
    assert_fixture_discriminates(&detail, &summary);
    seed_sqlite_session(
        &sandbox.db_path(),
        session_id,
        &[(
            "turn-settle",
            vec![
                user_event_value("turn-settle", &detail, Some(&summary)),
                turn_end_completed_event_value("turn-settle"),
            ],
        )],
    );

    // Act
    let state = hydrate_from_sqlite(&sandbox.db_path(), session_id);

    // Assert
    let system_contents: Vec<&str> = state
        .messages
        .iter()
        .filter(|message| message.role == MessageRole::System)
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(
        system_contents,
        vec![summary.as_str()],
        "C3/§4.3：仅结算轮会话必须还原为唯一 System 摘要行，实际消息 = {}",
        render_messages(&state)
    );
    assert_no_detail_leak(&state, "hydrate 仅结算轮会话");
    assert!(
        state
            .messages
            .iter()
            .all(|message| message.role != MessageRole::User),
        "C3：结算唤醒轮不得产出 User 气泡，实际消息 = {}",
        render_messages(&state)
    );
    assert_eq!(
        state.status_text,
        format!("Resumed {session_id}"),
        "hydrate 必须完整跑完（状态行可证）"
    );
}

// ---------------------------------------------------------------------------
// §4.7 / C7：旧日志兼容（无 display_text）
// ---------------------------------------------------------------------------

/// C7 / §4.7：无 `display_text` 的旧日志（正文以 `[子智能体结算通知]` 开头、带详情）
/// 加载不崩溃，且不得把详情当 `MessageRole::User` 气泡呈现；assistant 正文保留。
#[test]
fn hydrate_legacy_settlement_keeps_assistant_reply_without_detail_leak() {
    // Arrange
    let sandbox = TempDb::new("legacy-with-assistant");
    let session_id = "tui-hydrate-settlement-legacy";
    let detail = settlement_detail(session_id);
    let summary = settlement_summary(session_id);
    assert_fixture_discriminates(&detail, &summary);
    seed_sqlite_session(
        &sandbox.db_path(),
        session_id,
        &[(
            "turn-legacy",
            vec![
                user_event_value("turn-legacy", &detail, None),
                assistant_event_value("turn-legacy", "旧日志回答"),
                turn_end_completed_event_value("turn-legacy"),
            ],
        )],
    );

    // Act
    let state = hydrate_from_sqlite(&sandbox.db_path(), session_id);

    // Assert —— 非空锚点（防空断言假绿）
    assert!(
        state
            .messages
            .iter()
            .any(|message| message.role == MessageRole::Assistant
                && message.content == "旧日志回答"),
        "旧日志 assistant 正文必须保留，实际消息 = {}",
        render_messages(&state)
    );
    // Assert —— C7 红线：详情不得呈给用户（至少不得是 User 气泡）
    assert_no_detail_leak(&state, "hydrate 旧日志结算会话");
    assert!(
        state
            .messages
            .iter()
            .all(|message| !(message.role == MessageRole::User
                && message.content.contains(SUBAGENT_SETTLEMENT_HEADER))),
        "C7：旧日志结算详情不得作为 User 气泡呈现，实际消息 = {}",
        render_messages(&state)
    );
    assert_eq!(
        state.status_text,
        format!("Resumed {session_id}"),
        "hydrate 必须完整跑完（状态行可证）"
    );
}

/// C7 / §4.7：**只有**旧结算轮（无 assistant 回复）的会话——若实现层在
/// `ui_timeline` 回放时跳过旧结算行，`state.messages` 为空会落入 `message_state`
/// fallback 分支；该路径同样不得把详情当 User 气泡或任何消息正文泄漏。
#[test]
fn hydrate_legacy_settlement_only_session_never_leaks_detail() {
    // Arrange
    let sandbox = TempDb::new("legacy-only");
    let session_id = "tui-hydrate-settlement-legacy-only";
    let detail = settlement_detail(session_id);
    let summary = settlement_summary(session_id);
    assert_fixture_discriminates(&detail, &summary);
    seed_sqlite_session(
        &sandbox.db_path(),
        session_id,
        &[(
            "turn-legacy",
            vec![
                user_event_value("turn-legacy", &detail, None),
                turn_end_completed_event_value("turn-legacy"),
            ],
        )],
    );

    // Act
    let state = hydrate_from_sqlite(&sandbox.db_path(), session_id);

    // Assert —— 非空锚点：hydrate 必须跑完（即便消息区允许为空）
    assert_eq!(
        state.status_text,
        format!("Resumed {session_id}"),
        "C7 fail-soft：旧日志加载不得崩溃/中断（状态行可证）"
    );
    // Assert —— C7 红线：详情不得呈给用户（含 message_state fallback 分支）
    assert_no_detail_leak(&state, "hydrate 仅旧结算轮会话");
    assert!(
        state
            .messages
            .iter()
            .all(|message| message.role != MessageRole::User),
        "C7：旧结算轮不得呈现为 User 气泡，实际消息 = {}",
        render_messages(&state)
    );
}
