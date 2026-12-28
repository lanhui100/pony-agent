//! 契约验收：历史会话的队友 / 子智能体 / ACP 回填（TUI 侧）
//! （契约真值 `.dev-team/contract-history-agents-backfill.md` 契约 2 / 契约 4.2）。
//!
//! 覆盖：
//! 1. `session_history::from_traces` 从 `spawn_teammate` / `subagent` / `acp_delegate`
//!    的真实落库形状重建 `teammates`，且 `has_agent_rows()` 为真；
//! 2. live 三源全空时 Agents 页签出现「队友（历史）」且队友 description 正文可见，
//!    历史行不可选中（`selectable_count == 0`）；
//! 3. Agents 页签徽标为 `0/总数`，总数包含历史队友；
//! 4. 工坊右栏 `project_right_cards` 在历史态补出卡片（`session_id = None`、`Idle`、
//!    `mention_target = None`），不因 live 空而整栏空白。

use serde_json::json;

use pony_agent_core::agent::session::TurnTraceRecord;
use pony_agent_core::agent::telemetry::TurnToolActivity;

use super::*;

const TEAMMATE_PROTOCOL_DESC: &str = "落唯一解析器并跑红相";
const TEAMMATE_TEST_DESC: &str = "写红相验收测试";
const SUBAGENT_DESC: &str = "重派 Lane A 窄范围后端审核";
const ACP_DESC: &str = "外部 agent 审核 PR";

/// 从真实落库 camelCase 形状反序列化一条工具活动。
fn activity(
    id: &str,
    name: &str,
    status: &str,
    arguments_text: &str,
    result_text: &str,
) -> TurnToolActivity {
    serde_json::from_value(json!({
        "id": id,
        "name": name,
        "status": status,
        "description": "",
        "argumentsText": arguments_text,
        "resultText": result_text,
    }))
    .expect("夹具必须是真实落库的 TurnToolActivity camelCase 形状")
}

fn trace(turn_id: &str, activities: Vec<TurnToolActivity>) -> TurnTraceRecord {
    TurnTraceRecord {
        turn_id: turn_id.to_string(),
        phase: "completed".to_string(),
        tool_activities: activities,
        ..TurnTraceRecord::default()
    }
}

/// 真实落库形状夹具：2 名队友 + 1 个子代理 + 1 个 ACP 委派（共 4 条历史智能体行）。
fn history_agent_traces() -> Vec<TurnTraceRecord> {
    vec![
        trace(
            "turn-1",
            vec![
                activity(
                    "call_spawn_protocol",
                    "spawn_teammate",
                    "done",
                    &json!({
                        "name": "protocol-agent",
                        "role": "coder",
                        "description": TEAMMATE_PROTOCOL_DESC,
                        "prompt": "落解析器"
                    })
                    .to_string(),
                    &json!({
                        "ok": true,
                        "tool": "spawn_teammate",
                        "result": {
                            "member": {
                                "target": "protocol-agent",
                                "name": "协议代理",
                                "role": "coder",
                                "status": "active",
                                "description": TEAMMATE_PROTOCOL_DESC,
                                "started_at_ms": 1_700_000_000_000u64
                            },
                            "delivery_state": "driving",
                            "resolved_model": "m-protocol"
                        }
                    })
                    .to_string(),
                ),
                activity(
                    "call_spawn_test",
                    "spawn_teammate",
                    "done",
                    &json!({
                        "name": "test-agent",
                        "role": "tester",
                        "description": TEAMMATE_TEST_DESC,
                        "prompt": "写测试"
                    })
                    .to_string(),
                    &json!({
                        "ok": true,
                        "tool": "spawn_teammate",
                        "result": {
                            "member": {
                                "target": "test-agent",
                                "name": "测试专员",
                                "role": "tester",
                                "status": "running",
                                "description": TEAMMATE_TEST_DESC,
                                "started_at_ms": 1_700_000_001_000u64
                            },
                            "delivery_state": "driving",
                            "resolved_model": "m-test"
                        }
                    })
                    .to_string(),
                ),
            ],
        ),
        trace(
            "turn-2",
            vec![
                activity(
                    "call_subagent",
                    "subagent",
                    "done",
                    &json!({"description": SUBAGENT_DESC, "prompt": "审 PR"}).to_string(),
                    &json!({
                        "ok": true,
                        "tool": "subagent",
                        "result": {
                            "subagent_id": "subagent-ok",
                            "status": "completed",
                            "resolved_model": "m-x",
                            "output": "审查完毕"
                        }
                    })
                    .to_string(),
                ),
                activity(
                    "call_acp",
                    "acp_delegate",
                    "done",
                    &json!({
                        "agent": "antigravity",
                        "cwd": "/tmp/work",
                        "description": ACP_DESC,
                        "prompt": "审 PR"
                    })
                    .to_string(),
                    &json!({
                        "ok": true,
                        "tool": "acp_delegate",
                        "sessionId": "acp-1",
                        "agent": "antigravity",
                        "stopReason": "end_turn"
                    })
                    .to_string(),
                ),
            ],
        ),
    ]
}

/// 历史会话 TuiState：live 三源全空、仅装入历史快照（resume 后的必然形态）。
fn history_only_state(snapshot: SessionHistorySnapshot) -> TuiState {
    let mut state = TuiState::default();
    state.session_id = format!("contract-history-agents-{}", uuid::Uuid::new_v4());
    state.history_snapshot = Some(snapshot);
    state.todos_state = None;
    state.task_board_state = None;
    state.agent_roster_state = None;
    state.subagent_runs = Vec::new();
    state.acp_delegates = Vec::new();
    state.jobs_state = None;
    state
}

#[test]
fn from_traces_builds_teammates_and_has_agent_rows() {
    // Arrange
    let traces = history_agent_traces();

    // Act
    let snapshot = crate::tui::session_history::from_traces(&traces);

    // Assert：teammates 非空且逐字段来自真实落库形状。
    assert!(
        !snapshot.teammates.is_empty(),
        "from_traces 必须从 spawn_teammate 重建历史队友：{snapshot:?}"
    );
    assert_eq!(
        snapshot.teammates.len(),
        2,
        "夹具含 2 名不同 target 的队友：{snapshot:?}"
    );
    let protocol = snapshot
        .teammates
        .iter()
        .find(|row| row.target == "protocol-agent")
        .unwrap_or_else(|| panic!("缺少 protocol-agent 历史队友：{snapshot:?}"));
    assert_eq!(protocol.description, TEAMMATE_PROTOCOL_DESC);
    assert_eq!(protocol.status, "active");
    assert_eq!(protocol.role.as_deref(), Some("coder"));
    assert_eq!(protocol.model.as_deref(), Some("m-protocol"));
    let tester = snapshot
        .teammates
        .iter()
        .find(|row| row.target == "test-agent")
        .unwrap_or_else(|| panic!("缺少 test-agent 历史队友：{snapshot:?}"));
    assert_eq!(tester.description, TEAMMATE_TEST_DESC);
    assert_eq!(tester.status, "running");
    assert_eq!(tester.role.as_deref(), Some("tester"));

    assert!(
        snapshot.has_agent_rows(),
        "teammates 必须纳入 has_agent_rows：{snapshot:?}"
    );
    assert!(
        !snapshot.is_empty(),
        "teammates 必须纳入 is_empty：{snapshot:?}"
    );
}

#[test]
fn history_teammates_render_in_agents_tab_and_stay_unselectable() {
    // Arrange
    let snapshot = crate::tui::session_history::from_traces(&history_agent_traces());
    let mut state = history_only_state(snapshot);
    state.task_center = Some(task_center::TaskCenterState::open_tab(
        task_center::TaskCenterTab::Agents,
    ));

    // Act
    let agents_text = task_center::content_lines(&state)
        .into_iter()
        .map(|(text, _)| text)
        .collect::<Vec<_>>()
        .join("\n");

    // Assert：分区标题与队友 description 正文都可见。
    assert!(
        agents_text.contains("队友（历史）"),
        "Agents 页签历史兜底必须有「队友（历史）」分区标题：{agents_text}"
    );
    assert!(
        agents_text.contains(TEAMMATE_PROTOCOL_DESC),
        "Agents 页签必须显示历史队友 protocol-agent 的 description 正文：{agents_text}"
    );
    assert!(
        agents_text.contains(TEAMMATE_TEST_DESC),
        "Agents 页签必须显示历史队友 test-agent 的 description 正文：{agents_text}"
    );

    // Assert：历史行一律不可选中（可选范围只看 live 源）。
    assert_eq!(
        task_center::selectable_count(&state),
        0,
        "历史队友行不得进入可选范围"
    );
    assert!(
        task_center::agent_picks(&state).is_empty(),
        "历史队友行不得产生 agent_picks"
    );
}

#[test]
fn agents_tab_badge_counts_history_teammates_with_zero_running() {
    // Arrange
    let snapshot = crate::tui::session_history::from_traces(&history_agent_traces());
    let mut state = history_only_state(snapshot);
    state.task_center = Some(task_center::TaskCenterState::open_tab(
        task_center::TaskCenterTab::Agents,
    ));

    // Act
    let badge = task_center::tab_badge(&state, task_center::TaskCenterTab::Agents);

    // Assert：历史态恒 0 运行中，总数 = 2 队友 + 1 子代理 + 1 ACP = 4。
    assert_eq!(
        badge.as_deref(),
        Some("0/4"),
        "历史态 Agents 徽标必须是 0/总数 且总数包含历史队友：{badge:?}"
    );
}

#[test]
fn studio_project_right_cards_backfills_history_agents_as_idle_cards() {
    // Arrange：live 三源全空，仅历史快照有智能体行；工坊模式 2 列。
    let snapshot = crate::tui::session_history::from_traces(&history_agent_traces());
    let mut state = history_only_state(snapshot);
    state.studio.mode = crate::tui::studio::ViewMode::Studio;
    state.studio.last_grid_cols = 2;

    // Act
    let cards = crate::tui::studio::model::project_right_cards(&state, 10_000);

    // Assert：至少补出一张历史卡片，且所有卡片均为只读空闲态（无进入会话 / 无 @ 投递 / 无动效）。
    assert!(
        !cards.is_empty(),
        "live 三源全空但历史快照有 agent 行时，工坊右栏必须补历史卡片"
    );
    for card in &cards {
        assert_eq!(
            card.session_id, None,
            "历史卡片不得绑定可进入的子会话 id（card key={}）：{card:?}",
            card.key
        );
        assert_eq!(
            card.state,
            crate::tui::studio::AgentVisualState::Idle,
            "历史卡片必须渲染为空闲态（历史进程已结束，不得谎报忙碌）：{card:?}"
        );
        assert_eq!(
            card.mention_target, None,
            "历史卡片不得提供 @ 搭档投递目标：{card:?}"
        );
    }
}
