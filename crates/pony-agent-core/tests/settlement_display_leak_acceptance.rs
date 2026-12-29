//! 红相验收测试：后台结算/子智能体/队友结算**详情**不得进入消息流或历史加载。
//!
//! 契约真源：`.dev-team/contract-matrix-settlement-history-display.md`
//! （§3 C1~C7 / §4 L2-T 功能契约 + L2-AT 对抗用例）。
//!
//! ## 红相纪律（Test Agent 冻结）
//! - 本文件由 Test Agent 编写并冻结：实现侧（Executor）只读，不得就地改断言；
//!   契约若需变更，由 Lead 原地改写契约矩阵后由 Test Agent 重写用例。
//! - 零假测试律：每条用例 AAA 显式分区，断言对象是**真实返回值 / 落盘事件 JSON / 投影行**，
//!   不存在「跑通即绿」的空用例；无 `#[ignore]`、无吞异常。
//! - 红相形态：未实现前**编译通过且断言失败**。新字段 `display_text` 一律经 `serde_json`
//!   构造 / 序列化检查 JSON 键，不引用编译期不存在的结构体字段。
//! - 数据卫生：所有 SQLite / 数据目录落独立临时沙箱（`TempSandbox` + `DataDirGuard`），
//!   用例结束回收；不触碰用户真实会话库。
//!
//! ## 用例映射
//! | 契约条目 | 用例 |
//! |---|---|
//! | C4 事件 schema additive | `event_schema_user_message_carries_additive_display_text` / `legacy_event_without_display_text_deserializes_fail_soft` |
//! | §4.1 事件层（真实运行链路） | `runtime_settlement_wakeup_turn_persists_detail_and_summary_display_text` |
//! | §4.1 / C6 普通轮零回归 | `runtime_normal_user_turn_persists_no_display_text` |
//! | §4.2 / C5 双投影 | `dual_projection_model_keeps_detail_ui_timeline_uses_summary_system` |
//! | §4.2 / C5 压缩后不变量 | `dual_projection_after_compaction_keeps_settlement_system_invariants` |
//! | §4.5 / C2 模型面保真 | 同上（`history_from_turn_events` / `session.history` 断言） |
//! | §4.6 / C5 桌面投影 | `desktop_message_projection_maps_settlement_to_system_entry` |
//! | §4.7 / C7 旧日志兼容 | `legacy_settlement_event_never_renders_detail_as_user_bubble` / `legacy_event_without_display_text_deserializes_fail_soft` |
//! | L2-AT 畸形 display_text | `adversarial_malformed_display_text_is_deterministic_and_never_blank_system` |
//! | L2-AT 压缩+结算+旧日志混合 fold | `adversarial_mixed_compaction_settlement_legacy_fold_keeps_dual_projection_aligned` |

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use pony_agent_core::agent::config::{
    ProviderModelCapabilities, ProviderSelectionResolver, ResolvedProviderSelection,
    ThinkingParamPattern,
};
use pony_agent_core::agent::control_plane::{
    HostControlPlane, HostControlPlaneBuilder, SessionRuntimeViewQuery, StartTurnStreamCommand,
};
use pony_agent_core::agent::graph::GraphRunStore;
use pony_agent_core::agent::orchestration::{
    format_settlement_timeline_label, format_subagent_settlement_message, SettlementActorKind,
    SubagentSettlementNotice, SUBAGENT_SETTLEMENT_HEADER,
};
use pony_agent_core::agent::provider::{ProviderAuthType, ProviderProtocol};
use pony_agent_core::agent::runtime::{AgentRuntimeBuilder, TurnInput, TurnStreamEvent};
use pony_agent_core::agent::session::{
    history_from_turn_events, HistoryMessageKind, SessionStore,
};
use pony_agent_core::agent::turn_event::TurnEvent;
use pony_agent_core::agent::turn_flow::TurnEventSink;
use pony_storage::projection_timeline::{
    display_history_from_turn_events, rebuild_single_history_and_timeline,
};

// ---------------------------------------------------------------------------
// 夹具与公共脚手架
// ---------------------------------------------------------------------------

const SETTLEMENT_DESCRIPTION: &str = "重构结算详情展示";
const SETTLEMENT_OUTPUT_MARKER: &str = "完整输出摘要-唯一关键字";
const SETTLEMENT_DETAIL_MARKER_2: &str = "第二批输出摘要-唯一关键字";

/// 只应存在于**详情**（模型面）的判定关键字；展示面任何消息正文都不得命中。
fn detail_leak_needles(marker: &str) -> Vec<String> {
    vec![
        SUBAGENT_SETTLEMENT_HEADER.to_string(),
        "输出摘要".to_string(),
        marker.to_string(),
    ]
}

fn notice(parent_session_id: &str, subagent_id: &str, description: &str, output_preview: &str) -> SubagentSettlementNotice {
    SubagentSettlementNotice {
        parent_session_id: parent_session_id.to_string(),
        subagent_id: subagent_id.to_string(),
        description: description.to_string(),
        stop_reason: "completed".to_string(),
        output_preview: Some(output_preview.to_string()),
        error: None,
        settled_at_ms: 1_700_000_000_000,
        actor_kind: Some(SettlementActorKind::Subagent),
    }
}

fn settlement_notice(parent_session_id: &str) -> SubagentSettlementNotice {
    notice(
        parent_session_id,
        "sub-settle-1",
        SETTLEMENT_DESCRIPTION,
        SETTLEMENT_OUTPUT_MARKER,
    )
}

fn settlement_detail(parent_session_id: &str) -> String {
    format_subagent_settlement_message(&[settlement_notice(parent_session_id)])
}

fn settlement_summary(parent_session_id: &str) -> String {
    format_settlement_timeline_label(&[settlement_notice(parent_session_id)])
}

fn assert_no_detail_leak(content: &str, ctx: &str) {
    for needle in detail_leak_needles(SETTLEMENT_OUTPUT_MARKER) {
        assert!(
            !content.contains(&needle),
            "{ctx}: 详情关键字 {needle:?} 泄漏进展示正文 {content:?}"
        );
    }
}

fn parse_event(value: Value) -> TurnEvent {
    serde_json::from_value(value).expect("事件 JSON 必须可反序列化（additive fail-soft）")
}

fn event_json(event: &TurnEvent) -> Value {
    serde_json::to_value(event).expect("事件必须可序列化为 JSON")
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

fn seq_events(values: Vec<Value>) -> Vec<(u64, TurnEvent)> {
    values
        .into_iter()
        .enumerate()
        .map(|(index, value)| ((index as u64) + 1, parse_event(value)))
        .collect()
}

/// 每条用例独立的临时目录，Drop 时递归回收（谁创建谁清理）。
struct TempSandbox {
    dir: PathBuf,
}

impl TempSandbox {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "pony-agent-it-settlement-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create sandbox dir");
        Self { dir }
    }

    fn db_path(&self) -> PathBuf {
        self.dir.join("sessions.db")
    }
}

impl Drop for TempSandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 把进程级数据目录（HOME/XDG/LOCALAPPDATA）钉到本用例沙箱，Drop 时原样还原。
struct DataDirGuard {
    _sandbox: TempSandbox,
    prev: Vec<(&'static str, Option<OsString>)>,
}

impl DataDirGuard {
    fn new(tag: &str) -> Self {
        let sandbox = TempSandbox::new(tag);
        let keys = ["XDG_DATA_HOME", "HOME", "LOCALAPPDATA"];
        let prev = keys
            .iter()
            .map(|key| (*key, std::env::var_os(key)))
            .collect();
        for key in keys {
            std::env::set_var(key, &sandbox.dir);
        }
        Self {
            _sandbox: sandbox,
            prev,
        }
    }
}

impl Drop for DataDirGuard {
    fn drop(&mut self) {
        for (key, value) in &self.prev {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

/// 落盘一个含 turn_events 的会话（生产 resume 形态：投影空 → 装载侧由事件重建）。
fn seed_sqlite_session(db_path: &Path, session_id: &str, turns: &[(&str, Vec<Value>)]) {
    {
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
}

fn control_plane_with_store(store: SessionStore) -> HostControlPlane {
    let runtime = AgentRuntimeBuilder::new().session_store(store).build();
    HostControlPlaneBuilder::new().runtime(runtime).build()
}

fn runtime_view(control_plane: &HostControlPlane, session_id: &str) -> pony_agent_core::agent::control_plane::SessionRuntimeView {
    control_plane.load_session_runtime_view(SessionRuntimeViewQuery {
        session_id: Some(session_id.to_string()),
        turn_id: None,
        node_id: None,
        run_id: None,
    })
}

// ---------------------------------------------------------------------------
// C4：事件 schema additive（display_text 键）
// ---------------------------------------------------------------------------

/// §4.1 / C4：`TurnEvent::UserMessage` 的 `display_text` 是 additive 字段——
/// 旧读端不认识就丢（红相现状），实现后必须原样往返。
#[test]
fn event_schema_user_message_carries_additive_display_text() {
    // Arrange
    let detail = settlement_detail("schema-session");
    let summary = settlement_summary("schema-session");
    let raw = user_event_value("turn-schema", &detail, Some(&summary));

    // Act
    let event = parse_event(raw);
    let serialized = event_json(&event);

    // Assert
    assert_eq!(
        serialized.get("type").and_then(Value::as_str),
        Some("user_message"),
        "事件类型必须是 user_message，实际 = {serialized}"
    );
    assert_eq!(
        serialized.get("text").and_then(Value::as_str),
        Some(detail.as_str()),
        "C2/C4：模型面 text 必须保持详情原文"
    );
    assert_eq!(
        serialized.get("display_text").and_then(Value::as_str),
        Some(summary.as_str()),
        "C4：UserMessage 必须 additive 保留 display_text（展示摘要），实际事件 = {serialized}"
    );
}

/// C4/C7：旧日志（无 `display_text` 键）必须仍可反序列化，且序列化不凭空造键。
#[test]
fn legacy_event_without_display_text_deserializes_fail_soft() {
    // Arrange
    let raw = json!({
        "type": "user_message",
        "turn_id": "turn-legacy-schema",
        "text": "旧日志用户消息",
    });

    // Act
    let event = parse_event(raw);
    let serialized = event_json(&event);

    // Assert
    assert_eq!(
        serialized.get("text").and_then(Value::as_str),
        Some("旧日志用户消息"),
        "旧日志正文必须原样保留"
    );
    assert!(
        serialized.get("display_text").is_none(),
        "无 display_text 的旧日志序列化后不得凭空造键，实际 = {serialized}"
    );
}

/// R12（审查 L3-P）：storage 的旧日志结算前缀与 core 的结算 header 是两份字面量——
/// 必须机械锁定逐字一致，防止文案漂移后 legacy 识别（C7 fail-soft）静默失效。
#[test]
fn legacy_settlement_detail_prefix_matches_core_settlement_header() {
    assert_eq!(
        pony_storage::projection_timeline::LEGACY_SETTLEMENT_DETAIL_PREFIX,
        SUBAGENT_SETTLEMENT_HEADER,
        "R12：storage 旧日志结算前缀必须与 core SUBAGENT_SETTLEMENT_HEADER 逐字一致（防文案漂移）"
    );
}

// ---------------------------------------------------------------------------
// §4.2 / C5 / §4.5：双投影（模型面 vs UI 时间线）
// ---------------------------------------------------------------------------

/// §4.2 + §4.5：同一批事件，模型面保留详情（role=user），UI 时间线收敛为摘要（role=system）。
#[test]
fn dual_projection_model_keeps_detail_ui_timeline_uses_summary_system() {
    // Arrange
    let detail = settlement_detail("dual-proj");
    let summary = settlement_summary("dual-proj");
    let events = seq_events(vec![
        user_event_value("turn-settle", &detail, Some(&summary)),
        assistant_event_value("turn-settle", "已汇总结算结果"),
        user_event_value("turn-normal", "普通提问", None),
        assistant_event_value("turn-normal", "普通回答"),
    ]);

    // Act
    let model = history_from_turn_events(&events);
    let (timeline, _generation) = display_history_from_turn_events(&events);

    // Assert —— 模型面（C2/C5）：详情 + role=user
    let model_settlement = model
        .iter()
        .find(|message| message.turn_id.as_deref() == Some("turn-settle") && message.role == "user")
        .unwrap_or_else(|| panic!("模型面必须保留结算轮 user 消息，实际 = {model:?}"));
    assert_eq!(
        model_settlement.content, detail,
        "C2/C5：模型面 content 必须保持详情原文（含输出摘要与子任务 ID）"
    );
    let model_normal = model
        .iter()
        .find(|message| message.turn_id.as_deref() == Some("turn-normal") && message.role == "user")
        .unwrap_or_else(|| panic!("模型面必须保留普通用户轮，实际 = {model:?}"));
    assert_eq!(model_normal.content, "普通提问", "C6：普通用户轮模型面逐字不变");

    // Assert —— UI 时间线（C5）：摘要 + role=system，普通轮仍 role=user
    let ui_settlement = timeline
        .iter()
        .find(|message| message.turn_id.as_deref() == Some("turn-settle") && !message.is_compaction_checkpoint())
        .unwrap_or_else(|| panic!("UI 时间线必须保留结算轮行，实际 = {timeline:?}"));
    assert_eq!(
        ui_settlement.role, "system",
        "C5：结算唤醒轮在 UI 时间线必须是 system 行（非 user 槽），实际 = {ui_settlement:?}"
    );
    assert_eq!(
        ui_settlement.content, summary,
        "C5：UI 时间线 content 必须是展示摘要，实际 = {ui_settlement:?}"
    );
    for message in &timeline {
        assert_no_detail_leak(&message.content, "dual_projection UI 时间线");
    }
    let ui_normal = timeline
        .iter()
        .find(|message| message.turn_id.as_deref() == Some("turn-normal") && message.role == "user")
        .unwrap_or_else(|| panic!("C6：普通用户轮 UI 时间线必须仍是 user 行，实际 = {timeline:?}"));
    assert_eq!(ui_normal.content, "普通提问");
}

/// §4.2：压缩（HistorySquash）后双投影不变量保持：模型面看摘要检查点 + 保留窗口，
/// UI 时间线保留压缩前前文 + 原位检查点，结算行始终 system 摘要。
#[test]
fn dual_projection_after_compaction_keeps_settlement_system_invariants() {
    // Arrange
    let detail = settlement_detail("compaction-proj");
    let summary = settlement_summary("compaction-proj");
    let mut events = seq_events(vec![
        user_event_value("turn-settle", &detail, Some(&summary)),
        assistant_event_value("turn-settle", "已汇总结算结果"),
        user_event_value("turn-normal", "压缩前提问", None),
        assistant_event_value("turn-normal", "压缩前回答"),
    ]);
    // seq5：压缩到 seq4 之前（模型面只留检查点 + 后续窗口；UI 保留前文并原位插检查点）。
    events.push((
        5,
        TurnEvent::HistorySquash {
            base_seq: 4,
            summary_message: "会话压缩摘要".to_string(),
        },
    ));
    events.push((
        6,
        parse_event(user_event_value(
            "turn-settle-2",
            &settlement_detail("compaction-proj-2"),
            Some(&settlement_summary("compaction-proj-2")),
        )),
    ));
    events.push((7, parse_event(assistant_event_value("turn-settle-2", "压缩后结算回答"))));
    events.push((8, parse_event(user_event_value("turn-normal-2", "压缩后提问", None))));
    events.push((9, parse_event(assistant_event_value("turn-normal-2", "压缩后回答"))));

    // Act
    let (model, timeline, generation) = rebuild_single_history_and_timeline(&events);

    // Assert —— 模型面
    assert_eq!(generation, 1, "压缩必须推进 replace_generation");
    assert_eq!(
        model.first().map(|message| (message.role.as_str(), message.content.as_str(), message.kind)),
        Some(("user", "会话压缩摘要", Some(HistoryMessageKind::CompactionCheckpoint))),
        "模型面头部必须是压缩检查点，实际 = {model:?}"
    );
    let model_settle_2 = model
        .iter()
        .find(|message| message.turn_id.as_deref() == Some("turn-settle-2") && message.role == "user")
        .unwrap_or_else(|| panic!("压缩后模型面必须保留结算轮详情，实际 = {model:?}"));
    assert_eq!(
        model_settle_2.content,
        settlement_detail("compaction-proj-2"),
        "C2/C5：压缩后模型面仍必须是详情原文"
    );
    // C5：被压缩掉的旧结算轮（turn-settle）不得在模型面复活——按轮次身份判，
    // 不用共享的输出摘要关键字（新轮 turn-settle-2 的详情同样含它）。
    assert!(
        model
            .iter()
            .all(|message| message.turn_id.as_deref() != Some("turn-settle")),
        "C5：被压缩掉的旧结算轮 turn-settle 不得在模型面复活：{model:?}"
    );
    assert!(
        model
            .iter()
            .all(|message| message.content != "已汇总结算结果"),
        "C5：被压缩掉的旧结算轮 assistant 正文不得在模型面复活：{model:?}"
    );
    let model_settlement_rows: Vec<_> = model
        .iter()
        .filter(|message| {
            message.role == "user" && message.content.contains(SUBAGENT_SETTLEMENT_HEADER)
        })
        .collect();
    assert_eq!(
        model_settlement_rows.len(),
        1,
        "C5：压缩后模型面只应保留一条结算详情行（turn-settle-2），实际 = {model:?}"
    );
    assert_eq!(
        model_settlement_rows[0].turn_id.as_deref(),
        Some("turn-settle-2"),
        "C5：模型面保留的结算详情行必须属于压缩后的新轮"
    );

    // Assert —— UI 时间线（保留压缩前前文 + 原位检查点）
    let checkpoint_index = timeline
        .iter()
        .position(|message| message.is_compaction_checkpoint())
        .unwrap_or_else(|| panic!("UI 时间线必须含压缩检查点，实际 = {timeline:?}"));
    let pre_normal_index = timeline
        .iter()
        .position(|message| message.content == "压缩前提问")
        .unwrap_or_else(|| panic!("UI 时间线必须保留压缩前普通提问，实际 = {timeline:?}"));
    let post_normal_index = timeline
        .iter()
        .position(|message| message.content == "压缩后提问")
        .unwrap_or_else(|| panic!("UI 时间线必须含压缩后普通提问，实际 = {timeline:?}"));
    assert!(
        pre_normal_index < checkpoint_index && checkpoint_index < post_normal_index,
        "压缩检查点必须原位落在压缩前/后消息之间：{timeline:?}"
    );
    let ui_settle_1 = timeline
        .iter()
        .find(|message| message.turn_id.as_deref() == Some("turn-settle"))
        .unwrap_or_else(|| panic!("UI 时间线必须保留压缩前结算行，实际 = {timeline:?}"));
    assert_eq!(ui_settle_1.role, "system", "压缩前结算行在 UI 时间线必须是 system");
    assert_eq!(ui_settle_1.content, summary, "压缩前结算行内容必须是摘要");
    let ui_settle_2 = timeline
        .iter()
        .find(|message| message.turn_id.as_deref() == Some("turn-settle-2"))
        .unwrap_or_else(|| panic!("UI 时间线必须含压缩后结算行，实际 = {timeline:?}"));
    assert_eq!(ui_settle_2.role, "system", "压缩后结算行在 UI 时间线必须是 system");
    assert_eq!(
        ui_settle_2.content,
        settlement_summary("compaction-proj-2"),
        "压缩后结算行内容必须是摘要"
    );
    for message in &timeline {
        for needle in detail_leak_needles(SETTLEMENT_OUTPUT_MARKER)
            .into_iter()
            .chain(detail_leak_needles(SETTLEMENT_DETAIL_MARKER_2))
        {
            assert!(
                !message.content.contains(&needle),
                "UI 时间线不得泄漏详情关键字 {needle:?}：{message:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// §4.6 / C5：桌面端 message_state 投影
// ---------------------------------------------------------------------------

/// §4.6：`project_message_state` 对 UI 时间线中的 system 结算行输出
/// `role: "system"` + content=摘要，且不产出 user 条目；模型面 `session.history` 仍保详情。
#[test]
fn desktop_message_projection_maps_settlement_to_system_entry() {
    let _env_guard = pony_test_support::env_lock();
    let _data_guard = DataDirGuard::new("desktop-projection");
    let sandbox = TempSandbox::new("desktop-projection-db");
    let db_path = sandbox.db_path();
    let session_id = "desktop-settlement-session";
    let detail = settlement_detail(session_id);
    let summary = settlement_summary(session_id);

    // Arrange：落盘含结算唤醒轮的会话（投影空 → 装载侧由事件重建，复现现网 resume 形态）。
    seed_sqlite_session(
        &db_path,
        session_id,
        &[(
            "turn-settle",
            vec![
                user_event_value("turn-settle", &detail, Some(&summary)),
                assistant_event_value("turn-settle", "已汇总结算结果"),
            ],
        )],
    );

    // Act
    let store = SessionStore::open_lazy_at(&db_path);
    let control_plane = control_plane_with_store(store);
    let view = runtime_view(&control_plane, session_id);

    // Assert —— 桌面 message_state（C5）
    let entries = &view.message_state.messages;
    let system_entries: Vec<_> = entries.iter().filter(|entry| entry.role == "system").collect();
    assert_eq!(
        system_entries.len(),
        1,
        "§4.6：结算行必须投影为唯一 system 条目，实际 entries = {entries:?}"
    );
    assert_eq!(
        system_entries[0].content, summary,
        "§4.6：system 条目正文必须是展示摘要"
    );
    assert!(
        entries.iter().all(|entry| entry.role != "user"),
        "§4.6：结算唤醒轮不得产出 user 条目，实际 entries = {entries:?}"
    );
    for entry in entries {
        assert_no_detail_leak(&entry.content, "desktop message_state");
    }
    assert!(
        entries.iter().any(|entry| entry.role == "assistant" && entry.content == "已汇总结算结果"),
        "assistant 条目必须保留，实际 entries = {entries:?}"
    );

    // Assert —— 模型面（C2/C5）：session.history 仍保留详情
    let model_user = view
        .session
        .history
        .iter()
        .find(|message| message.role == "user")
        .unwrap_or_else(|| panic!("模型面必须保留 user 详情行，实际 = {:?}", view.session.history));
    assert_eq!(
        model_user.content, detail,
        "C2/C5：session.history（模型面）必须是详情原文"
    );
}

// ---------------------------------------------------------------------------
// §4.7 / C7：旧日志兼容（无 display_text）
// ---------------------------------------------------------------------------

/// C7：无 `display_text` 的旧日志回放不崩溃；且不得把结算详情当用户气泡呈现。
#[test]
fn legacy_settlement_event_never_renders_detail_as_user_bubble() {
    // Arrange
    let detail = settlement_detail("legacy-session");
    assert!(
        detail.starts_with(SUBAGENT_SETTLEMENT_HEADER),
        "前提：详情以结算 header 开头，实际 = {detail:?}"
    );
    let events = seq_events(vec![
        user_event_value("turn-legacy", &detail, None),
        assistant_event_value("turn-legacy", "旧日志回答"),
    ]);

    // Act
    let (timeline, _generation) = display_history_from_turn_events(&events);
    let model = history_from_turn_events(&events);

    // Assert —— 旧日志 fail-soft：模型面仍保留详情（模型上下文不丢信息）
    let model_user = model
        .iter()
        .find(|message| message.role == "user")
        .unwrap_or_else(|| panic!("旧日志模型面必须保留 user 行，实际 = {model:?}"));
    assert_eq!(model_user.content, detail, "旧日志模型面逐字保留原文");

    // Assert —— 展示面红线：不得把详情当 user 气泡呈现
    assert!(
        !timeline
            .iter()
            .any(|message| message.role == "user" && message.content.contains(SUBAGENT_SETTLEMENT_HEADER)),
        "C7：旧日志结算详情不得作为 user 气泡呈现，实际 = {timeline:?}"
    );
    assert!(
        !timeline
            .iter()
            .any(|message| message.role == "user"
                && detail_leak_needles(SETTLEMENT_OUTPUT_MARKER)
                    .iter()
                    .any(|needle| message.content.contains(needle))),
        "C7：旧日志结算详情关键字不得出现在 user 气泡，实际 = {timeline:?}"
    );
    assert!(
        timeline.iter().any(|message| message.content == "旧日志回答"),
        "旧日志 assistant 正文不得被误删，实际 = {timeline:?}"
    );
}

// ---------------------------------------------------------------------------
// L2-AT 对抗用例
// ---------------------------------------------------------------------------

/// L2-AT：`display_text` 为空串 / 仅空白 / 含换行 / 超长时行为确定：
/// 不产生空白 system 行；非空畸形值仍走 system 摘要语义且不泄漏详情。
#[test]
fn adversarial_malformed_display_text_is_deterministic_and_never_blank_system() {
    let detail = settlement_detail("adversarial");
    let long_summary = format!("✓\u{fe0e} 子智能体「超长摘要」{}", "很长的展示摘要".repeat(2_000));
    let cases: Vec<(&str, String)> = vec![
        ("empty", String::new()),
        ("whitespace_only", "   \n\t  ".to_string()),
        ("multiline", "✓\u{fe0e} 子智能体「重构结算详情展示」任务完成\n第二行说明".to_string()),
        ("very_long", long_summary),
    ];

    for (label, display_text) in cases {
        // Arrange
        let events = seq_events(vec![
            user_event_value("turn-adv", &detail, Some(&display_text)),
            assistant_event_value("turn-adv", "已汇总"),
        ]);

        // Act
        let (timeline, _generation) = display_history_from_turn_events(&events);
        let (timeline_again, _) = display_history_from_turn_events(&events);

        // Assert —— 确定性（两次折叠逐字段一致）
        let once: Vec<(String, String)> = timeline
            .iter()
            .map(|message| (message.role.clone(), message.content.clone()))
            .collect();
        let twice: Vec<(String, String)> = timeline_again
            .iter()
            .map(|message| (message.role.clone(), message.content.clone()))
            .collect();
        assert_eq!(once, twice, "[{label}] 折叠必须确定性");

        // Assert —— 不产生空白 system 行；消息数固定 1 条 user 对应 1 条 settlement 行
        assert_eq!(
            timeline.len(),
            2,
            "[{label}] 单轮 user + assistant 必须折叠为 2 行，实际 = {timeline:?}"
        );
        assert!(
            timeline
                .iter()
                .all(|message| !(message.role == "system" && message.content.trim().is_empty())),
            "[{label}] 不得产生空白/纯空白 system 行，实际 = {timeline:?}"
        );
        assert!(
            timeline.iter().all(|message| !message.content.trim().is_empty()),
            "[{label}] 展示行正文不得为空白，实际 = {timeline:?}"
        );

        let settlement_row = &timeline[0];
        if display_text.trim().is_empty() {
            // 契约 fail-soft：空/仅空白回落 user 或保留详情，但不得伪造空白 system 行。
            if settlement_row.role == "system" {
                assert_no_detail_leak(&settlement_row.content, &format!("[{label}] system 回落"));
            }
        } else {
            assert_eq!(
                settlement_row.role, "system",
                "[{label}] 非空畸形 display_text 仍必须走 system 摘要语义，实际 = {settlement_row:?}"
            );
            assert_no_detail_leak(&settlement_row.content, &format!("[{label}] system 摘要"));
        }
    }
}

/// L2-AT：压缩检查点 + 结算唤醒轮 + 旧日志混合事件流 fold 后双投影各自正确、不串位。
#[test]
fn adversarial_mixed_compaction_settlement_legacy_fold_keeps_dual_projection_aligned() {
    // Arrange
    let legacy_marker = "旧日志输出摘要-唯一关键字";
    let legacy_detail = format_subagent_settlement_message(&[notice(
        "mixed-session",
        "sub-legacy",
        "旧日志结算任务",
        legacy_marker,
    )]);
    let new_detail = format_subagent_settlement_message(&[notice(
        "mixed-session",
        "sub-new",
        "新结算任务",
        SETTLEMENT_DETAIL_MARKER_2,
    )]);
    let new_summary = format_settlement_timeline_label(&[notice(
        "mixed-session",
        "sub-new",
        "新结算任务",
        SETTLEMENT_DETAIL_MARKER_2,
    )]);

    let mut events = seq_events(vec![
        // 旧日志（无 display_text）结算轮
        user_event_value("turn-legacy", &legacy_detail, None),
        assistant_event_value("turn-legacy", "旧日志回答"),
        // 压缩前普通轮
        user_event_value("turn-pre", "压缩前提问", None),
        assistant_event_value("turn-pre", "压缩前回答"),
    ]);
    // 压缩到 seq4 之前
    events.push((
        5,
        TurnEvent::HistorySquash {
            base_seq: 4,
            summary_message: "混合流压缩摘要".to_string(),
        },
    ));
    events.push((
        6,
        parse_event(user_event_value("turn-new", &new_detail, Some(&new_summary))),
    ));
    events.push((7, parse_event(assistant_event_value("turn-new", "新结算回答"))));
    events.push((8, parse_event(user_event_value("turn-post", "压缩后提问", None))));
    events.push((9, parse_event(assistant_event_value("turn-post", "压缩后回答"))));

    // Act
    let (model, timeline, generation) = rebuild_single_history_and_timeline(&events);

    // Assert —— 模型面：检查点 + 压缩后结算详情（不串位、不复活旧轮）
    assert_eq!(generation, 1, "混合流压缩必须推进 replace_generation");
    assert_eq!(
        model.first().map(|message| message.content.as_str()),
        Some("混合流压缩摘要"),
        "模型面头部必须是压缩检查点摘要，实际 = {model:?}"
    );
    assert!(
        model.iter().all(|message| message.content != legacy_detail
            && message.content != "压缩前提问"
            && message.content != "旧日志回答"),
        "模型面不得复活被压缩的旧日志/压缩前轮次，实际 = {model:?}"
    );
    let model_new = model
        .iter()
        .find(|message| message.turn_id.as_deref() == Some("turn-new") && message.role == "user")
        .unwrap_or_else(|| panic!("模型面必须含压缩后结算轮详情，实际 = {model:?}"));
    assert_eq!(model_new.content, new_detail, "模型面结算详情不得串位/截断");
    let model_post = model
        .iter()
        .find(|message| message.turn_id.as_deref() == Some("turn-post") && message.role == "user")
        .unwrap_or_else(|| panic!("模型面必须含压缩后普通提问，实际 = {model:?}"));
    assert_eq!(model_post.content, "压缩后提问", "模型面普通轮不得串位");

    // Assert —— UI 时间线：旧日志结算不呈 user 气泡；新结算为 system 摘要；检查点原位；顺序不串位
    assert!(
        !timeline
            .iter()
            .any(|message| message.role == "user" && message.content.contains(SUBAGENT_SETTLEMENT_HEADER)),
        "C7：混合流里旧日志结算详情不得成为 user 气泡，实际 = {timeline:?}"
    );
    assert!(
        !timeline.iter().any(|message| message.role == "assistant"
            && (message.content.contains(legacy_marker) || message.content.contains("输出摘要"))),
        "旧日志详情不得污染 assistant 行，实际 = {timeline:?}"
    );
    let ui_new = timeline
        .iter()
        .find(|message| message.turn_id.as_deref() == Some("turn-new"))
        .unwrap_or_else(|| panic!("UI 时间线必须含压缩后结算行，实际 = {timeline:?}"));
    assert_eq!(ui_new.role, "system", "压缩后结算行必须是 system，实际 = {ui_new:?}");
    assert_eq!(ui_new.content, new_summary, "压缩后结算行必须是展示摘要");
    for needle in detail_leak_needles(SETTLEMENT_DETAIL_MARKER_2) {
        assert!(
            !timeline.iter().any(|message| message.content.contains(&needle)),
            "新结算详情关键字 {needle:?} 泄漏进 UI 时间线：{timeline:?}"
        );
    }

    let legacy_index = timeline
        .iter()
        .position(|message| message.content.contains("旧日志回答"))
        .unwrap_or_else(|| panic!("UI 时间线必须保留旧日志 assistant 回答，实际 = {timeline:?}"));
    let checkpoint_index = timeline
        .iter()
        .position(|message| message.is_compaction_checkpoint())
        .unwrap_or_else(|| panic!("UI 时间线必须含压缩检查点，实际 = {timeline:?}"));
    let pre_index = timeline
        .iter()
        .position(|message| message.content == "压缩前回答")
        .unwrap_or_else(|| panic!("UI 时间线必须保留压缩前回答，实际 = {timeline:?}"));
    let new_index = timeline
        .iter()
        .position(|message| message.turn_id.as_deref() == Some("turn-new"))
        .unwrap_or_else(|| panic!("UI 时间线必须含新结算行，实际 = {timeline:?}"));
    let post_index = timeline
        .iter()
        .position(|message| message.content == "压缩后提问")
        .unwrap_or_else(|| panic!("UI 时间线必须含压缩后提问，实际 = {timeline:?}"));
    assert!(
        legacy_index < checkpoint_index
            && checkpoint_index < new_index
            && new_index < post_index,
        "混合流 UI 时间线顺序不得串位：legacy={legacy_index} checkpoint={checkpoint_index} new={new_index} post={post_index} timeline={timeline:?}"
    );
    assert!(
        pre_index < checkpoint_index,
        "压缩前回答必须位于检查点之前：pre={pre_index} checkpoint={checkpoint_index} timeline={timeline:?}"
    );
    let ui_post = timeline
        .iter()
        .find(|message| message.turn_id.as_deref() == Some("turn-post") && message.role == "user")
        .unwrap_or_else(|| panic!("UI 时间线普通轮必须保持 user 行，实际 = {timeline:?}"));
    assert_eq!(ui_post.content, "压缩后提问", "C6：普通轮 UI 行不得串位");
}

// ---------------------------------------------------------------------------
// §4.1 / C2 / C5：真实运行链路（TurnInput.display_message → turn:started → TurnEvent）
// ---------------------------------------------------------------------------

/// 经真实 `HostControlPlane::start_turn_stream_checked` + 本地回环 mock provider 跑一轮：
/// 结算唤醒形态（message=详情, display_message=摘要）必须产生
/// `TurnEvent::UserMessage { text: 详情, display_text: Some(摘要) }`；
/// 模型面 `session.history` 保详情，UI 时间线呈现 system 摘要行。
#[test]
fn runtime_settlement_wakeup_turn_persists_detail_and_summary_display_text() {
    let _env_guard = pony_test_support::env_lock();
    let _rt = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
    let _data_guard = DataDirGuard::new("runtime-wakeup");
    let sandbox = TempSandbox::new("runtime-wakeup-db");
    let workspace = sandbox.dir.join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let db_path = sandbox.db_path();
    let session_id = "runtime-settlement-session";
    let detail = settlement_detail(session_id);
    let summary = settlement_summary(session_id);

    let server = MockProviderServer::start(vec!["已汇总结算结果".to_string()]);
    let control_plane = control_plane_with_mock_provider(server.base_url.clone(), &workspace, &db_path);
    let sink = RecordingSink::new();

    // Act
    let mut input = turn_input(session_id, &detail);
    input.display_message = Some(summary.clone());
    run_turn(&control_plane, &sink, session_id, "turn-settle-1", input);

    // Assert —— 持久化事件（C2/C4）
    let events = control_plane
        .load_turn_events_checked(session_id, None)
        .expect("读取已落盘事件流不得失败");
    let user_event = events
        .iter()
        .find(|(_, _, event)| {
            matches!(
                event,
                TurnEvent::UserMessage { turn_id, .. } if turn_id == "turn-settle-1"
            )
        })
        .map(|(_, _, event)| event)
        .unwrap_or_else(|| panic!("必须落盘结算唤醒轮的 user_message 事件，实际 = {events:?}"));
    let user_json = event_json(user_event);
    assert_eq!(
        user_json.get("text").and_then(Value::as_str),
        Some(detail.as_str()),
        "C2：持久化事件 text 必须保持模型面详情原文"
    );
    assert_eq!(
        user_json.get("display_text").and_then(Value::as_str),
        Some(summary.as_str()),
        "C4/§4.1：结算唤醒轮事件必须携带 display_text=展示摘要，实际事件 = {user_json}"
    );

    // R5 #3：wire `displayText`——turn:started 载荷同样必须携带展示摘要。
    let started = sink
        .payload_for("turn:started", "turn-settle-1")
        .expect("必须捕获结算唤醒轮的 turn:started 事件");
    let started_json =
        serde_json::to_value(&started).expect("turn:started 载荷必须可序列化为 JSON");
    assert_eq!(
        started.display_text.as_deref(),
        Some(summary.as_str()),
        "R5 #3：turn:started 载荷 display_text 必须为展示摘要，实际 wire = {started_json}"
    );
    assert_eq!(
        started_json.get("displayText").and_then(Value::as_str),
        Some(summary.as_str()),
        "R5 #3：turn:started wire 键 displayText 必须为展示摘要，实际 = {started_json}"
    );

    // Assert —— 模型面 / UI 时间线（C2/C5）
    let view = runtime_view(&control_plane, session_id);
    let model_user = view
        .session
        .history
        .iter()
        .find(|message| message.role == "user")
        .unwrap_or_else(|| panic!("模型面必须含结算轮 user 行，实际 = {:?}", view.session.history));
    assert_eq!(
        model_user.content, detail,
        "C2/C5：session.history（模型面）必须保留详情（含输出摘要与子任务 ID）"
    );
    let timeline = view.session.ui_timeline();
    let ui_settlement = timeline
        .iter()
        .find(|message| message.turn_id.as_deref() == Some("turn-settle-1"))
        .unwrap_or_else(|| panic!("UI 时间线必须含结算轮行，实际 = {timeline:?}"));
    assert_eq!(
        ui_settlement.role, "system",
        "C5：UI 时间线结算轮必须是 system 摘要行，实际 = {ui_settlement:?}"
    );
    assert_eq!(
        ui_settlement.content, summary,
        "C5：UI 时间线结算行内容必须是展示摘要"
    );
    for message in timeline {
        assert_no_detail_leak(&message.content, "runtime ui_timeline");
    }
}

/// §4.1 / C6：普通用户轮（display_message=None）事件 `display_text` 缺省，UI 时间线仍 role=user。
#[test]
fn runtime_normal_user_turn_persists_no_display_text() {
    let _env_guard = pony_test_support::env_lock();
    let _rt = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
    let _data_guard = DataDirGuard::new("runtime-normal");
    let sandbox = TempSandbox::new("runtime-normal-db");
    let workspace = sandbox.dir.join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let db_path = sandbox.db_path();
    let session_id = "runtime-normal-session";

    let server = MockProviderServer::start(vec!["普通回答".to_string()]);
    let control_plane = control_plane_with_mock_provider(server.base_url.clone(), &workspace, &db_path);
    let sink = RecordingSink::new();

    // Act
    run_turn(
        &control_plane,
        &sink,
        session_id,
        "turn-normal-1",
        turn_input(session_id, "普通提问"),
    );

    // Assert —— 事件层
    let events = control_plane
        .load_turn_events_checked(session_id, None)
        .expect("读取已落盘事件流不得失败");
    let user_event = events
        .iter()
        .find(|(_, _, event)| {
            matches!(
                event,
                TurnEvent::UserMessage { turn_id, .. } if turn_id == "turn-normal-1"
            )
        })
        .map(|(_, _, event)| event)
        .unwrap_or_else(|| panic!("必须落盘普通轮的 user_message 事件，实际 = {events:?}"));
    let user_json = event_json(user_event);
    assert_eq!(
        user_json.get("text").and_then(Value::as_str),
        Some("普通提问"),
        "普通轮事件 text 必须是用户原文"
    );
    assert!(
        user_json.get("display_text").is_none(),
        "C6：普通用户轮不得写入 display_text，实际事件 = {user_json}"
    );
    let started = sink
        .payload_for("turn:started", "turn-normal-1")
        .expect("必须捕获普通用户轮的 turn:started 事件");
    let started_json =
        serde_json::to_value(&started).expect("turn:started 载荷必须可序列化为 JSON");
    assert_eq!(
        started.display_text, None,
        "R5 #3/C6：普通用户轮 turn:started display_text 必须缺省，实际 wire = {started_json}"
    );
    assert!(
        started_json.get("displayText").is_none(),
        "C6：普通用户轮 wire 不得出现 displayText，实际 = {started_json}"
    );

    // Assert —— 双投影零回归
    let view = runtime_view(&control_plane, session_id);
    let model_user = view
        .session
        .history
        .iter()
        .find(|message| message.role == "user")
        .unwrap_or_else(|| panic!("模型面必须含普通用户行，实际 = {:?}", view.session.history));
    assert_eq!(model_user.content, "普通提问");
    let ui_user = view
        .session
        .ui_timeline()
        .iter()
        .find(|message| message.turn_id.as_deref() == Some("turn-normal-1"))
        .unwrap_or_else(|| panic!("UI 时间线必须含普通用户行，实际 = {:?}", view.session.ui_timeline()));
    assert_eq!(ui_user.role, "user", "C6：普通用户轮 UI 时间线必须保持 role=user");
    assert_eq!(ui_user.content, "普通提问");
}

// ---------------------------------------------------------------------------
// R5（对抗审查 .dev-team/review-settlement-display-B.json）新增盲区用例
// ---------------------------------------------------------------------------

/// R1/R5 #2：mailbox 前缀包裹的结算唤醒轮（`inject_mailbox_into_turn_input` 生产形态）。
///
/// `TurnInput.message = "[Inbox Messages]\n- (mate): 一条信箱消息\n\n" + 结算详情`，
/// `display_message = 展示摘要`。事件层 `text` 必须原样保留「mailbox 前缀 + 详情」（C2 不改写）
/// 且仍判为结算轮携带 `display_text = Some(摘要)`；模型面 `session.history` 保详情 user 行；
/// UI 时间线为 system 摘要行且不含任何详情关键字。
#[test]
fn runtime_mailbox_prefixed_settlement_wakeup_keeps_display_text_and_ui_summary() {
    let _env_guard = pony_test_support::env_lock();
    let _rt = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
    let _data_guard = DataDirGuard::new("runtime-mailbox");
    let sandbox = TempSandbox::new("runtime-mailbox-db");
    let workspace = sandbox.dir.join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let db_path = sandbox.db_path();
    let session_id = "runtime-mailbox-settlement-session";
    let detail = settlement_detail(session_id);
    let summary = settlement_summary(session_id);
    let mailbox_prefix = "[Inbox Messages]\n- (mate): 一条信箱消息\n\n";
    let prefixed_detail = format!("{mailbox_prefix}{detail}");

    let server = MockProviderServer::start(vec!["已汇总结算结果".to_string()]);
    let control_plane =
        control_plane_with_mock_provider(server.base_url.clone(), &workspace, &db_path);
    let sink = RecordingSink::new();

    // Act：真实 turn 链路（mailbox 前缀已按生产注入形态拼在模型面 message 前）。
    let mut input = turn_input(session_id, &prefixed_detail);
    input.display_message = Some(summary.clone());
    run_turn(&control_plane, &sink, session_id, "turn-mailbox-1", input);

    // Assert —— 事件层（R1：带 mailbox 前缀仍必须识别为结算唤醒轮）
    let events = control_plane
        .load_turn_events_checked(session_id, None)
        .expect("读取已落盘事件流不得失败");
    let user_event = events
        .iter()
        .find(|(_, _, event)| {
            matches!(
                event,
                TurnEvent::UserMessage { turn_id, .. } if turn_id == "turn-mailbox-1"
            )
        })
        .map(|(_, _, event)| event)
        .unwrap_or_else(|| panic!("必须落盘 mailbox 结算唤醒轮的 user_message 事件，实际 = {events:?}"));
    let user_json = event_json(user_event);
    assert_eq!(
        user_json.get("text").and_then(Value::as_str),
        Some(prefixed_detail.as_str()),
        "C2：事件 text 必须原样保留 mailbox 前缀 + 详情（不改写），实际事件 = {user_json}"
    );
    assert_eq!(
        user_json.get("display_text").and_then(Value::as_str),
        Some(summary.as_str()),
        "R1：mailbox 前缀包裹的结算唤醒轮必须仍携带 display_text=展示摘要，实际事件 = {user_json}"
    );

    // Assert —— wire `turn:started` 同样携带 displayText（R5 #3）
    let started = sink
        .payload_for("turn:started", "turn-mailbox-1")
        .expect("必须捕获 mailbox 结算轮的 turn:started 事件");
    let started_json =
        serde_json::to_value(&started).expect("turn:started 载荷必须可序列化为 JSON");
    assert_eq!(
        started_json.get("displayText").and_then(Value::as_str),
        Some(summary.as_str()),
        "R1/R5 #3：mailbox 结算轮 turn:started wire displayText 必须为展示摘要，实际 = {started_json}"
    );

    // Assert —— 模型面 / UI 时间线（C2/C5）
    let view = runtime_view(&control_plane, session_id);
    let model_user = view
        .session
        .history
        .iter()
        .find(|message| message.role == "user")
        .unwrap_or_else(|| panic!("模型面必须含 mailbox 结算轮 user 行，实际 = {:?}", view.session.history));
    assert_eq!(
        model_user.content, prefixed_detail,
        "C2：session.history（模型面）必须原样保留 mailbox 前缀 + 详情"
    );
    let timeline = view.session.ui_timeline();
    let ui_settlement = timeline
        .iter()
        .find(|message| message.turn_id.as_deref() == Some("turn-mailbox-1"))
        .unwrap_or_else(|| panic!("UI 时间线必须含 mailbox 结算轮行，实际 = {timeline:?}"));
    assert_eq!(
        ui_settlement.role, "system",
        "R1/C5：UI 时间线结算轮必须是 system 摘要行，实际 = {ui_settlement:?}"
    );
    assert_eq!(
        ui_settlement.content, summary,
        "R1/C5：UI 时间线结算行正文必须是展示摘要"
    );
    for message in timeline {
        assert_no_detail_leak(&message.content, "mailbox ui_timeline");
        assert!(
            !message.content.contains("一条信箱消息"),
            "UI 时间线结算摘要不得泄漏 mailbox 前缀正文：{message:?}"
        );
    }
}

/// R14：信箱消息正文**含空行**（多段消息）时，结算唤醒仍必须被正确识别：
/// `TurnInput.message = "[Inbox Messages]\n- (mate): 第一段\n\n第二段\n\n" + 结算详情`，
/// 事件层 `display_text == Some(摘要)`（模型面 `text` 原样含 mailbox 前缀），
/// `ui_timeline()` 为 system 摘要行且不泄漏任何详情/信箱正文关键字。
#[test]
fn runtime_mailbox_multiline_body_settlement_wakeup_keeps_display_text_and_ui_summary() {
    let _env_guard = pony_test_support::env_lock();
    let _rt = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
    let _data_guard = DataDirGuard::new("runtime-mailbox-multiline");
    let sandbox = TempSandbox::new("runtime-mailbox-multiline-db");
    let workspace = sandbox.dir.join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let db_path = sandbox.db_path();
    let session_id = "runtime-mailbox-multiline-session";
    let detail = settlement_detail(session_id);
    let summary = settlement_summary(session_id);
    let mailbox_prefix = "[Inbox Messages]\n- (mate): 第一段\n\n第二段\n\n";
    let prefixed_detail = format!("{mailbox_prefix}{detail}");

    let server = MockProviderServer::start(vec!["已汇总结算结果".to_string()]);
    let control_plane =
        control_plane_with_mock_provider(server.base_url.clone(), &workspace, &db_path);
    let sink = RecordingSink::new();

    // Act：真实 turn 链路（信箱正文含空行，依赖鲁棒结构判定而非首个 \n\n 切分）。
    let mut input = turn_input(session_id, &prefixed_detail);
    input.display_message = Some(summary.clone());
    run_turn(
        &control_plane,
        &sink,
        session_id,
        "turn-mailbox-multiline-1",
        input,
    );

    // Assert —— 事件层（R14：多段信箱正文含空行仍须判为结算唤醒轮）
    let events = control_plane
        .load_turn_events_checked(session_id, None)
        .expect("读取已落盘事件流不得失败");
    let user_event = events
        .iter()
        .find(|(_, _, event)| {
            matches!(
                event,
                TurnEvent::UserMessage { turn_id, .. } if turn_id == "turn-mailbox-multiline-1"
            )
        })
        .map(|(_, _, event)| event)
        .unwrap_or_else(|| {
            panic!("必须落盘多段 mailbox 结算唤醒轮的 user_message 事件，实际 = {events:?}")
        });
    let user_json = event_json(user_event);
    assert_eq!(
        user_json.get("text").and_then(Value::as_str),
        Some(prefixed_detail.as_str()),
        "C2：事件 text 必须原样保留 mailbox 前缀 + 详情（不改写），实际事件 = {user_json}"
    );
    assert_eq!(
        user_json.get("display_text").and_then(Value::as_str),
        Some(summary.as_str()),
        "R14：信箱正文含空行时 display_text 必须仍为展示摘要，实际事件 = {user_json}"
    );

    let started = sink
        .payload_for("turn:started", "turn-mailbox-multiline-1")
        .expect("必须捕获多段 mailbox 结算轮的 turn:started 事件");
    let started_json =
        serde_json::to_value(&started).expect("turn:started 载荷必须可序列化为 JSON");
    assert_eq!(
        started_json.get("displayText").and_then(Value::as_str),
        Some(summary.as_str()),
        "R14：多段 mailbox 结算轮 turn:started wire displayText 必须为展示摘要，实际 = {started_json}"
    );

    // Assert —— 模型面 / UI 时间线
    let view = runtime_view(&control_plane, session_id);
    let model_user = view
        .session
        .history
        .iter()
        .find(|message| message.role == "user")
        .unwrap_or_else(|| panic!("模型面必须含多段 mailbox 结算轮 user 行，实际 = {:?}", view.session.history));
    assert_eq!(
        model_user.content, prefixed_detail,
        "C2：session.history（模型面）必须原样保留 mailbox 前缀 + 详情"
    );
    let timeline = view.session.ui_timeline();
    let ui_settlement = timeline
        .iter()
        .find(|message| message.turn_id.as_deref() == Some("turn-mailbox-multiline-1"))
        .unwrap_or_else(|| panic!("UI 时间线必须含多段 mailbox 结算轮行，实际 = {timeline:?}"));
    assert_eq!(
        ui_settlement.role, "system",
        "R14/C5：UI 时间线结算轮必须是 system 摘要行，实际 = {ui_settlement:?}"
    );
    assert_eq!(
        ui_settlement.content, summary,
        "R14/C5：UI 时间线结算行正文必须是展示摘要"
    );
    for message in timeline {
        assert_no_detail_leak(&message.content, "mailbox multiline ui_timeline");
        for mailbox_body in ["第一段", "第二段"] {
            assert!(
                !message.content.contains(mailbox_body),
                "UI 时间线结算摘要不得泄漏 mailbox 正文 {mailbox_body:?}：{message:?}"
            );
        }
    }
}

/// R5 #1 / R13：生产 resume 的**会话日志 fold 重载路径**（新日志：会话日志 + turn_events 都有）。
///
/// 落盘会话同时写 `AppendMessage` 会话日志（history 为结算详情 user 行）与 `turn_events`
/// （`UserMessage` 带 `display_text = Some(摘要)`）。`SessionStore::open_lazy_at` + `runtime_view`
/// 装载后：
/// - `session.history`（模型面）保留详情 user 行；
/// - `session.ui_timeline()`（展示面）必须是**真实摘要** system 行（不是旧日志占位通告），
///   且不含任何详情关键字。
#[test]
fn resume_log_fold_reload_keeps_model_detail_and_ui_system_notice() {
    let _env_guard = pony_test_support::env_lock();
    let _data_guard = DataDirGuard::new("resume-log-fold");
    let sandbox = TempSandbox::new("resume-log-fold-db");
    let db_path = sandbox.db_path();
    let session_id = "resume-log-fold-settlement";
    let detail = settlement_detail(session_id);
    let summary = settlement_summary(session_id);

    // Arrange：AppendMessage 会话日志 + turn_events（UserMessage 带 display_text）同时落盘。
    {
        let mut store = SessionStore::open_sqlite_at(&db_path);
        store.stamp_workspace_id(session_id, "default");
        let snapshot = store.append_turn_with_kind(
            Some(session_id),
            &detail,
            "已汇总结算结果",
            None,
            Vec::new(),
            None,
            Some("turn-settle"),
        );
        assert_eq!(
            snapshot.history.first().map(|message| message.content.as_str()),
            Some(detail.as_str()),
            "前提：append_turn 落盘模型面 history 必须含结算详情 user 行"
        );
        let branch = store
            .session_active_branch_id(session_id)
            .unwrap_or_else(|| "main".to_string());
        let events: Vec<TurnEvent> = vec![
            parse_event(user_event_value("turn-settle", &detail, Some(&summary))),
            parse_event(assistant_event_value("turn-settle", "已汇总结算结果")),
        ];
        assert!(
            store.persist_events(session_id, "turn-settle", &branch, events),
            "前提：turn_events（含 display_text）必须成功落盘"
        );
        store.release_log_writers_for_test();
    }

    // Act：生产稀疏装载路径（日志 fold 为真源 + 事件重建摘要）。
    let store = SessionStore::open_lazy_at(&db_path);
    let control_plane = control_plane_with_store(store);
    let view = runtime_view(&control_plane, session_id);

    // Assert —— 模型面（C2/C5）：history 必须保留详情 user 行
    let model_user = view
        .session
        .history
        .iter()
        .find(|message| message.role == "user")
        .unwrap_or_else(|| panic!("重载后模型面必须含结算详情 user 行，实际 = {:?}", view.session.history));
    assert_eq!(
        model_user.content, detail,
        "C2/C5：日志 fold 重载后 session.history（模型面）必须保留详情原文"
    );

    // Assert —— UI 时间线（C5/R13）：必须为**真实摘要** system 行，不得退化为占位通告
    let timeline = view.session.ui_timeline();
    assert!(
        !timeline
            .iter()
            .any(|message| message.role == "user"
                && detail_leak_needles(SETTLEMENT_OUTPUT_MARKER)
                    .iter()
                    .any(|needle| message.content.contains(needle))),
        "R5 #1/C7：日志 fold 重载后结算详情不得作为 user 行进入 ui_timeline，实际 = {timeline:?}"
    );
    let ui_settlement = timeline
        .iter()
        .find(|message| message.role == "system")
        .unwrap_or_else(|| panic!("R13/C5：ui_timeline 必须给出 system 摘要行，实际 = {timeline:?}"));
    assert_eq!(
        ui_settlement.content, summary,
        "R13：有 turn_events（带 display_text）的新日志重载后 ui_timeline 必须是真实摘要，实际 = {timeline:?}"
    );
    assert_ne!(
        ui_settlement.content,
        pony_storage::projection_timeline::LEGACY_SETTLEMENT_NOTICE_TEXT,
        "R13：新日志不得退化成旧日志占位通告"
    );
    for message in timeline {
        assert_no_detail_leak(&message.content, "resume log fold ui_timeline");
    }
    assert!(
        timeline
            .iter()
            .any(|message| message.role == "assistant" && message.content == "已汇总结算结果"),
        "重载后 assistant 正文不得丢失，实际 = {timeline:?}"
    );
}

/// R13 / C7：**真旧日志**（只有 AppendMessage 会话日志、无 turn_events）→
/// 加载后 UI 时间线为 system 固定占位通告且不含详情；模型面 history 仍保留详情 user 行。
#[test]
fn resume_log_fold_without_turn_events_renders_legacy_system_notice() {
    let _env_guard = pony_test_support::env_lock();
    let _data_guard = DataDirGuard::new("resume-log-fold-legacy");
    let sandbox = TempSandbox::new("resume-log-fold-legacy-db");
    let db_path = sandbox.db_path();
    let session_id = "resume-log-fold-legacy-settlement";
    let detail = settlement_detail(session_id);

    // Arrange：只落 AppendMessage 会话日志（无 turn_events，无 display_text 载体）。
    {
        let mut store = SessionStore::open_sqlite_at(&db_path);
        store.stamp_workspace_id(session_id, "default");
        let snapshot = store.append_turn_with_kind(
            Some(session_id),
            &detail,
            "已汇总结算结果",
            None,
            Vec::new(),
            None,
            Some("turn-legacy"),
        );
        assert_eq!(
            snapshot.history.first().map(|message| message.content.as_str()),
            Some(detail.as_str()),
            "前提：基础场景 history 必须含结算详情 user 行"
        );
        store.release_log_writers_for_test();
    }

    // Act
    let store = SessionStore::open_lazy_at(&db_path);
    let control_plane = control_plane_with_store(store);
    let view = runtime_view(&control_plane, session_id);

    // Assert —— 模型面仍保详情
    let model_user = view
        .session
        .history
        .iter()
        .find(|message| message.role == "user")
        .unwrap_or_else(|| panic!("旧日志重载后模型面必须含结算详情 user 行，实际 = {:?}", view.session.history));
    assert_eq!(model_user.content, detail, "C7：旧日志模型面 history 保详情原文");

    // Assert —— UI 时间线为固定占位通告且不含详情
    let timeline = view.session.ui_timeline();
    assert!(
        !timeline
            .iter()
            .any(|message| message.role == "user"
                && detail_leak_needles(SETTLEMENT_OUTPUT_MARKER)
                    .iter()
                    .any(|needle| message.content.contains(needle))),
        "R13/C7：真旧日志结算详情不得作为 user 行进入 ui_timeline，实际 = {timeline:?}"
    );
    let ui_settlement = timeline
        .iter()
        .find(|message| message.role == "system")
        .unwrap_or_else(|| panic!("R13/C7：真旧日志 ui_timeline 必须给出 system 占位通告，实际 = {timeline:?}"));
    assert_eq!(
        ui_settlement.content,
        pony_storage::projection_timeline::LEGACY_SETTLEMENT_NOTICE_TEXT,
        "R13/C7：无 turn_events 的真旧日志必须回落固定占位通告，实际 = {timeline:?}"
    );
    for message in timeline {
        assert_no_detail_leak(&message.content, "legacy resume log fold ui_timeline");
    }
}

/// R2/R5 #4：同一 turn 的重复 `UserMessage` 事件（带 display_text）——
/// 模型面按 turn 去重为 1 条详情 user 行，UI 时间线必须 1:1 只保留 1 条 system 摘要行。
#[test]
fn duplicate_user_message_in_same_turn_keeps_model_and_ui_timeline_one_to_one() {
    // Arrange：同 turn 两条 UserMessage（B222 真实场景）+ 一条 assistant。
    let detail = settlement_detail("dup-turn");
    let summary = settlement_summary("dup-turn");
    let events = seq_events(vec![
        user_event_value("turn-dup", &detail, Some(&summary)),
        user_event_value("turn-dup", &detail, Some(&summary)),
        assistant_event_value("turn-dup", "已汇总结算结果"),
    ]);

    // Act
    let model = history_from_turn_events(&events);
    let (timeline, _generation) = display_history_from_turn_events(&events);

    // Assert —— 模型面：1 条详情 user 行（按 turn_id 幂等）
    let model_users: Vec<_> = model.iter().filter(|message| message.role == "user").collect();
    assert_eq!(
        model_users.len(),
        1,
        "模型面同轮重复 UserMessage 必须按 turn 去重为 1 条 user 行，实际 = {model:?}"
    );
    assert_eq!(model_users[0].content, detail, "模型面保留详情原文");

    // Assert —— UI 时间线：1 条 system 摘要行（不得重复），与模型面 1:1
    let system_rows: Vec<_> = timeline
        .iter()
        .filter(|message| message.role == "system")
        .collect();
    assert_eq!(
        system_rows.len(),
        1,
        "R2/R5 #4：同轮重复 UserMessage 不得产生重复 system 摘要行，实际 = {timeline:?}"
    );
    assert_eq!(
        system_rows[0].content, summary,
        "R2：保留的 system 行正文必须是展示摘要"
    );
    assert_eq!(
        timeline.len(),
        2,
        "UI 时间线应为 1 条 system 摘要 + 1 条 assistant，实际 = {timeline:?}"
    );
    for message in &timeline {
        assert_no_detail_leak(&message.content, "duplicate turn ui_timeline");
    }
    assert!(
        timeline
            .iter()
            .any(|message| message.role == "assistant" && message.content == "已汇总结算结果"),
        "assistant 行不得被去重误删，实际 = {timeline:?}"
    );
}

/// R15 #2 / R8 同口径：同轮重复 `UserMessage` 且 `display_text` 不同（先 S1 后 S2）——
/// last-wins：UI 时间线仅 1 条 system 行且内容为 S2；模型面 1 条 user 详情行（取最后正文）。
#[test]
fn duplicate_user_message_same_turn_is_last_wins_for_display_text_and_detail() {
    // Arrange
    let parent = "dup-last-wins";
    let notice_v1 = notice(parent, "sub-v1", "第一版结算任务", "第一版输出关键字");
    let notice_v2 = notice(parent, "sub-v2", "第二版结算任务", "第二版输出关键字");
    let detail1 = format_subagent_settlement_message(std::slice::from_ref(&notice_v1));
    let summary1 = format_settlement_timeline_label(&[notice_v1]);
    let detail2 = format_subagent_settlement_message(std::slice::from_ref(&notice_v2));
    let summary2 = format_settlement_timeline_label(&[notice_v2]);
    assert_ne!(summary1, summary2, "前提：两版摘要必须不同（用于区分 last-wins）");
    assert_ne!(detail1, detail2, "前提：两版正文必须不同");

    let events = seq_events(vec![
        user_event_value("turn-dup-last", &detail1, Some(&summary1)),
        user_event_value("turn-dup-last", &detail2, Some(&summary2)),
        assistant_event_value("turn-dup-last", "已汇总结算结果"),
    ]);

    // Act
    let model = history_from_turn_events(&events);
    let (timeline, _generation) = display_history_from_turn_events(&events);

    // Assert —— 模型面：1 条 user 详情行且取最后正文（detail2）
    let model_users: Vec<_> = model.iter().filter(|message| message.role == "user").collect();
    assert_eq!(
        model_users.len(),
        1,
        "模型面同轮重复 UserMessage 必须去重为 1 条 user 行，实际 = {model:?}"
    );
    assert_eq!(
        model_users[0].content, detail2,
        "R15 #2/R8：模型面必须取最后正文（last-wins），实际 = {model:?}"
    );

    // Assert —— UI 时间线：1 条 system 行且内容为 S2（last-wins）
    let system_rows: Vec<_> = timeline
        .iter()
        .filter(|message| message.role == "system")
        .collect();
    assert_eq!(
        system_rows.len(),
        1,
        "R15 #2：同轮重复 UserMessage 只应保留 1 条 system 行，实际 = {timeline:?}"
    );
    assert_eq!(
        system_rows[0].content, summary2,
        "R15 #2/R8：UI 摘要必须 last-wins 取 S2，实际 = {timeline:?}"
    );
    assert_eq!(
        timeline.len(),
        2,
        "UI 时间线应为 1 条 system 摘要 + 1 条 assistant，实际 = {timeline:?}"
    );
    for message in &timeline {
        assert_no_detail_leak(&message.content, "duplicate last-wins ui_timeline");
    }
    assert!(
        timeline
            .iter()
            .any(|message| message.role == "assistant" && message.content == "已汇总结算结果"),
        "assistant 行不得被去重误删，实际 = {timeline:?}"
    );
}

// ---------------------------------------------------------------------------
// 本地回环 mock provider（确定性、无外网；与既有验收测试同源形态）
// ---------------------------------------------------------------------------

struct RecordingSink {
    captured: Mutex<Vec<(String, TurnStreamEvent)>>,
}

impl RecordingSink {
    fn new() -> Self {
        Self {
            captured: Mutex::new(Vec::new()),
        }
    }

    fn names(&self) -> Vec<String> {
        self.captured
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// 取指定 `(事件名, turn_id)` 的已捕获事件载荷（用于 wire 字段断言，如 `turn:started`）。
    fn payload_for(&self, name: &str, turn_id: &str) -> Option<TurnStreamEvent> {
        self.captured
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|(event_name, payload)| event_name == name && payload.turn_id == turn_id)
            .map(|(_, payload)| payload.clone())
    }
}

impl TurnEventSink for RecordingSink {
    fn emit(&self, name: &str, payload: TurnStreamEvent) {
        self.captured
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((name.to_string(), payload));
    }
}

fn turn_input(session_id: &str, message: &str) -> TurnInput {
    TurnInput {
        message: message.to_string(),
        display_message: None,
        provider_id: None,
        model_id: None,
        reasoning_effort: None,
        workspace_mode: None,
        tool_authorization_mode: None,
        session_id: Some(session_id.to_string()),
        node_id: None,
        history: Vec::new(),
        images: Vec::new(),
        workspace_id: None,
        harness_mode: None,
    }
}

fn run_turn(
    control_plane: &HostControlPlane,
    sink: &RecordingSink,
    _session_id: &str,
    turn_id: &str,
    input: TurnInput,
) {
    let outcome = control_plane.start_turn_stream_checked(
        sink,
        StartTurnStreamCommand {
            turn_id: turn_id.to_string(),
            input,
        },
    );
    assert!(
        outcome.is_ok(),
        "轮次 {turn_id} 必须以 Ok 收口，实际 = {:?}",
        outcome.err()
    );
    let names = sink.names();
    assert!(
        names.iter().any(|name| name == "turn:completed"),
        "轮次 {turn_id} 必须出现 turn:completed，实际事件序列 = {names:?}"
    );
}

struct MockProviderServer {
    base_url: String,
    addr: String,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockProviderServer {
    fn start(replies: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("mock addr").port();
        let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_for_thread = Arc::clone(&shutdown);

        let handle = std::thread::spawn(move || {
            while !shutdown_for_thread.load(Ordering::SeqCst) {
                let Ok((mut stream, _addr)) = listener.accept() else {
                    return;
                };
                let _body = read_http_request_body(&mut stream);
                let reply = replies
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .pop_front()
                    .unwrap_or_else(|| "mock-queue-exhausted".to_string());
                write_http_json(&mut stream, &text_completion_body(&reply));
            }
        });

        Self {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            addr: format!("127.0.0.1:{port}"),
            shutdown,
            handle: Some(handle),
        }
    }
}

impl Drop for MockProviderServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr.clone());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_http_request_body(stream: &mut TcpStream) -> String {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_length = 0usize;
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(_) => break,
        }
        if header_end.is_none() {
            if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                header_end = Some(index + 4);
                let headers = String::from_utf8_lossy(&buffer[..index + 4]).to_lowercase();
                for line in headers.lines() {
                    if let Some(value) = line.strip_prefix("content-length:") {
                        content_length = value.trim().parse::<usize>().unwrap_or(0);
                    }
                }
            }
        }
        if let Some(header_end) = header_end {
            if buffer.len().saturating_sub(header_end) >= content_length {
                break;
            }
        }
    }
    let body_start = header_end.unwrap_or(buffer.len());
    String::from_utf8_lossy(&buffer[body_start..]).to_string()
}

fn write_http_json(stream: &mut TcpStream, body: &str) {
    let payload = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(payload.as_bytes());
    let _ = stream.flush();
}

fn text_completion_body(text: &str) -> String {
    json!({
        "choices": [{ "message": { "role": "assistant", "content": text } }],
        "usage": { "prompt_tokens": 7, "completion_tokens": 7, "total_tokens": 14 }
    })
    .to_string()
}

struct StaticProviderResolver {
    selection: ResolvedProviderSelection,
}

impl ProviderSelectionResolver for StaticProviderResolver {
    fn resolve_provider_selection(
        &self,
        _provider_id: Option<&str>,
        _model_id: Option<&str>,
    ) -> ResolvedProviderSelection {
        self.selection.clone()
    }
}

fn provider_selection(base_url: String) -> ResolvedProviderSelection {
    ResolvedProviderSelection {
        requested_name: "settlement-test".to_string(),
        provider_name: "settlement-test".to_string(),
        protocol: ProviderProtocol::OpenAiCompletions,
        base_url,
        auth_type: ProviderAuthType::Auto,
        api_key_env_var: "SETTLEMENT_TEST_API_KEY".to_string(),
        api_key: Some("settlement-test-key".to_string()),
        model: "settlement-test-model".to_string(),
        temperature: 0.0,
        max_output_tokens: 256,
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        capabilities: ProviderModelCapabilities {
            context_window_tokens: Some(8_192),
            supports_tools: true,
            supports_streaming: false,
            supports_image_input: false,
            supports_reasoning: false,
            ..Default::default()
        },
        thinking_param_pattern: ThinkingParamPattern::EffortStandard,
    }
}

fn control_plane_with_mock_provider(
    base_url: String,
    workspace: &Path,
    db_path: &Path,
) -> HostControlPlane {
    let session_store = SessionStore::open_sqlite_at(db_path);
    let runtime = AgentRuntimeBuilder::new()
        .session_store(session_store)
        .provider_resolver(Box::new(StaticProviderResolver {
            selection: provider_selection(base_url),
        }))
        .workspace_root(workspace)
        .build();
    HostControlPlaneBuilder::new()
        .runtime(runtime)
        .graph_run_store(GraphRunStore::new())
        .build()
}
