//! TUI 侧红相验收测试：后台结算/子智能体/队友结算**详情**不得进入消息流。
//!
//! 契约真源：`.dev-team/contract-matrix-settlement-history-display.md`
//! （§4.4 实时消费：运行中软注入 / 空闲唤醒只出现面向用户的摘要 System 行）。
//!
//! ## 覆盖边界（诚实声明）
//! 本文件是集成测试（独立 crate），只能触达 `pony_tui` 的**公共 API**：
//! - 运行中软注入路径：`UiEvent::SubagentSettled(摘要)` → `SessionLiveView::apply_background_event`
//!   （后台会话实时消费真实实现）→ `restore_into` 还原到 `TuiState`；
//! - 空闲唤醒路径的状态层护栏：`TuiState::push_subagent_settled_notice`（`consume_subagent_settlements`
//!   的真实落点）+ 空白文本不得产生空白 System 行。
//!
//! `hydrate_state_from_session`（历史加载）与 `consume_subagent_settlements`（空闲消费函数本体）
//! 为 `pub(crate)` / 模块私有，集成测试不可达；其行为需 crate 内单测覆盖（见 Lead 汇报的写域请求）。
//!
//! ## 红相纪律
//! - 只读既有测试断言；不改既有用例。
//! - AAA 显式分区、零假测试律、无 `#[ignore]`、无吞异常。
//! - 无固定 sleep、无外网、无用户数据目录访问（纯内存状态）。

use pony_tui as tui;
use tui::tui::{MessageRole, SessionLiveView, TuiState, UiEvent};

use pony_agent_core::agent::orchestration::{
    format_settlement_timeline_label, format_subagent_settlement_message, SettlementActorKind,
    SubagentSettlementNotice, SUBAGENT_SETTLEMENT_HEADER,
};

const SETTLEMENT_DESCRIPTION: &str = "重构结算详情展示";
const SETTLEMENT_OUTPUT_MARKER: &str = "完整输出摘要-唯一关键字";

fn notice(parent_session_id: &str, actor_kind: SettlementActorKind, subagent_id: &str) -> SubagentSettlementNotice {
    SubagentSettlementNotice {
        parent_session_id: parent_session_id.to_string(),
        subagent_id: subagent_id.to_string(),
        description: SETTLEMENT_DESCRIPTION.to_string(),
        stop_reason: "completed".to_string(),
        output_preview: Some(SETTLEMENT_OUTPUT_MARKER.to_string()),
        error: None,
        settled_at_ms: 1_700_000_000_000,
        actor_kind: Some(actor_kind),
    }
}

fn subagent_notice(parent_session_id: &str) -> SubagentSettlementNotice {
    notice(parent_session_id, SettlementActorKind::Subagent, "sub-settle-1")
}

fn settlement_detail(parent_session_id: &str) -> String {
    format_subagent_settlement_message(&[subagent_notice(parent_session_id)])
}

fn settlement_summary(parent_session_id: &str) -> String {
    format_settlement_timeline_label(&[subagent_notice(parent_session_id)])
}

/// 只应存在于详情（模型面）的判定关键字；展示面任何消息正文都不得命中。
fn detail_leak_needles() -> [&'static str; 4] {
    [
        SUBAGENT_SETTLEMENT_HEADER,
        "输出摘要",
        SETTLEMENT_OUTPUT_MARKER,
        "sub-settle-1",
    ]
}

fn assert_no_detail_leak(content: &str, ctx: &str) {
    for needle in detail_leak_needles() {
        assert!(
            !content.contains(needle),
            "{ctx}: 详情关键字 {needle:?} 泄漏进 TUI 消息 {content:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// §4.4 / C1：运行中软注入（后台会话实时消费路径）
// ---------------------------------------------------------------------------

/// §4.4：`turn:subagent_settled` 事件携带的是**摘要**，经 `UiEvent::SubagentSettled`
/// 进入后台会话视图后只产生一条 System 摘要行——无详情、无用户/助手气泡；
/// 还原到活动 `TuiState` 后不变量保持；空白文本不得产生空白 System 行。
#[test]
fn background_live_view_settlement_event_renders_only_system_summary_row() {
    // Arrange
    let session_id = "tui-live-view-settlement";
    let summary = settlement_summary(session_id);
    let detail = settlement_detail(session_id);
    assert!(
        detail.contains(SUBAGENT_SETTLEMENT_HEADER)
            && detail.contains(SETTLEMENT_OUTPUT_MARKER)
            && detail.contains("sub-settle-1"),
        "前提：详情必须含 header / 输出摘要 / 子任务 ID，实际 = {detail:?}"
    );
    assert!(
        SessionLiveView::is_routable_background_event(&UiEvent::SubagentSettled(summary.clone())),
        "SubagentSettled 必须是后台会话视图可路由事件"
    );
    let mut live = SessionLiveView::default();

    // Act
    let changed = live.apply_background_event(&UiEvent::SubagentSettled(summary.clone()));

    // Assert：只出现一条 System 摘要行
    assert!(changed, "结算摘要事件必须被后台会话视图消费");
    assert_eq!(
        live.messages.len(),
        1,
        "C1：运行中软注入只应写入一条 System 摘要行，实际 = {:?}",
        live.messages
    );
    let row = &live.messages[0];
    assert_eq!(row.role, MessageRole::System, "C1：实时行必须是 System 角色");
    assert_eq!(row.content, summary, "C1：实时行正文必须是展示摘要");
    for message in &live.messages {
        assert_no_detail_leak(&message.content, "后台会话实时结算消费");
        assert!(
            !matches!(message.role, MessageRole::User | MessageRole::Assistant),
            "C1：结算消费不得产生用户/助手气泡，实际 = {:?}",
            live.messages
        );
    }
    assert!(live.has_live_events, "真实消费结算事件必须置 has_live_events");

    // Assert：还原到活动视口后不变量保持
    let mut state = TuiState::default();
    state.session_id = session_id.to_string();
    live.restore_into(&mut state);
    assert_eq!(state.messages.len(), 1, "还原后消息行数不得变化");
    assert_eq!(state.messages[0].role, MessageRole::System);
    assert_eq!(state.messages[0].content, summary);

    // Assert：空白文本不得产生空白 System 行（L2-AT 口径）
    let mut blank_live = SessionLiveView::default();
    let blank_changed =
        blank_live.apply_background_event(&UiEvent::SubagentSettled("   \n\t ".to_string()));
    assert!(!blank_changed, "空白结算摘要不得被消费");
    assert!(
        blank_live.messages.is_empty(),
        "不得产生空白 System 行，实际 = {:?}",
        blank_live.messages
    );
}

// ---------------------------------------------------------------------------
// §4.4 / C1：空闲唤醒路径的状态层护栏
// ---------------------------------------------------------------------------

/// §4.4：`TuiState::push_subagent_settled_notice`（`consume_subagent_settlements` 的真实落点）
/// 只接受展示摘要并写入 System 行；空白文本为 no-op（不产生空白 System 行）。
#[test]
fn push_subagent_settled_notice_writes_only_summary_system_row() {
    // Arrange
    let session_id = "tui-idle-settlement";
    let summary = settlement_summary(session_id);
    let detail = settlement_detail(session_id);
    assert!(
        detail.starts_with(SUBAGENT_SETTLEMENT_HEADER),
        "前提：详情以结算 header 开头，实际 = {detail:?}"
    );
    let mut state = TuiState::default();
    state.session_id = session_id.to_string();

    // Act
    state.push_subagent_settled_notice(summary.clone());

    // Assert
    assert_eq!(
        state.messages.len(),
        1,
        "C1：空闲结算只应写入一条 System 摘要行，实际 = {:?}",
        state.messages
    );
    let row = &state.messages[0];
    assert_eq!(row.role, MessageRole::System, "C1：空闲结算行必须是 System 角色");
    assert_eq!(row.content, summary, "C1：空闲结算行正文必须是展示摘要");
    assert_no_detail_leak(&row.content, "空闲唤醒结算行");
    assert!(
        state
            .messages
            .iter()
            .all(|message| !matches!(message.role, MessageRole::User | MessageRole::Assistant)),
        "C1：空闲结算不得产生用户/助手气泡，实际 = {:?}",
        state.messages
    );

    // Assert：空白文本 no-op（不得产生空白 System 行）
    state.push_subagent_settled_notice("  \n\t ");
    assert_eq!(
        state.messages.len(),
        1,
        "空白摘要不得追加空白 System 行，实际 = {:?}",
        state.messages
    );
}

/// C1 文案真源护栏：三种结算角色的时间线摘要均不含输出摘要 / 详情 header / 子任务 ID。
#[test]
fn settlement_timeline_summary_never_carries_output_preview_for_all_actor_kinds() {
    let cases = [
        (SettlementActorKind::Subagent, "sub-1"),
        (SettlementActorKind::Teammate, "team-dev"),
        (SettlementActorKind::Job, "job-1"),
    ];
    for (actor_kind, subagent_id) in cases {
        // Arrange
        let notices = vec![notice("tui-format-session", actor_kind, subagent_id)];

        // Act
        let summary = format_settlement_timeline_label(&notices);
        let detail = format_subagent_settlement_message(&notices);

        // Assert
        assert!(!summary.trim().is_empty(), "{actor_kind:?}: 摘要不得为空");
        assert!(
            detail.contains(SUBAGENT_SETTLEMENT_HEADER)
                && detail.contains(SETTLEMENT_OUTPUT_MARKER),
            "{actor_kind:?}: 前提——详情必须含 header 与输出摘要，实际 = {detail:?}"
        );
        assert_no_detail_leak(&summary, &format!("{actor_kind:?} 时间线摘要"));
        assert!(
            !summary.contains(subagent_id),
            "{actor_kind:?}: 摘要不得携带子任务 ID {subagent_id:?}，实际 = {summary:?}"
        );
    }
}
