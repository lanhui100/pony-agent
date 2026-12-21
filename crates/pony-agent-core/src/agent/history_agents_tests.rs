//! 契约验收：`history_agents::agents_from_turn_traces` 的唯一解析口径
//! （契约真值 `.dev-team/contract-history-agents-backfill.md` 契约 1 / 契约 4.1）。
//!
//! 夹具形状逐字取自实测落库 JSON（`sessions.db` 的 `toolActivities`）：
//! - `spawn_teammate` → `{ok:true,result:{member:{target,name,role,status,description,started_at_ms?},delivery_state,resolved_model?}}`；
//! - `subagent` → `{ok:true,result:{subagent_id,status,resolved_model?,output?}}` 或 `{ok:false,error:{code,message}}`；
//! - `acp_delegate` → `{ok:true,sessionId,agent,stopReason}` + `arguments_text {agent,cwd,description,prompt}`。
//!
//! 纪律：不预置/不读取任何进程内注册表（`TEAM_STATE` 等），本文件也不触碰它们。

use serde_json::{json, Value};

use crate::agent::history_agents::{agents_from_turn_traces, HistoryAgentKind};
use crate::agent::session::TurnTraceRecord;
use crate::agent::telemetry::TurnToolActivity;

/// 从真实落库 camelCase 形状反序列化一条工具活动（与 `sessions.db` 的落库字段一致）。
fn activity(
    id: &str,
    name: &str,
    canonical_tool_name: Option<&str>,
    status: &str,
    arguments_text: Option<&str>,
    result_text: Option<&str>,
) -> TurnToolActivity {
    let mut value = json!({
        "id": id,
        "name": name,
        "status": status,
        "description": "",
        "argumentsText": arguments_text,
        "resultText": result_text,
    });
    if let Some(canonical) = canonical_tool_name {
        value["canonicalToolName"] = Value::String(canonical.to_string());
    }
    serde_json::from_value::<TurnToolActivity>(value)
        .expect("夹具必须是真实落库的 TurnToolActivity camelCase 形状")
}

/// 构造一条只带 `tool_activities` 的 turn trace。
fn trace(turn_id: &str, activities: Vec<TurnToolActivity>) -> TurnTraceRecord {
    TurnTraceRecord {
        turn_id: turn_id.to_string(),
        phase: "completed".to_string(),
        tool_activities: activities,
        ..TurnTraceRecord::default()
    }
}

/// 测试用外部常量避免断言里写魔法字符串。
const PROTOCOL_FIRST_DESC: &str = "第一轮：梳理历史智能体契约";
const PROTOCOL_SECOND_DESC: &str = "第二轮：落唯一解析器并跑红相";
const TEST_AGENT_DESC: &str = "写红相验收测试";
const SUBAGENT_OK_DESC: &str = "重派 Lane A 窄范围后端审核";
const SUBAGENT_FAIL_DESC: &str = "失败的探索子代理";
const ACP_DESC: &str = "外部 agent 审核 PR";

/// 完整真实形状夹具：队友同名二次派生、子代理成功/失败、ACP 成功、planned、未知工具、坏 JSON。
fn real_shape_traces() -> Vec<TurnTraceRecord> {
    vec![
        trace(
            "turn-1",
            vec![
                // 队友第 1 次派生：protocol-agent（active，旧 description）。
                activity(
                    "call_spawn_1",
                    "spawn_teammate",
                    None,
                    "done",
                    Some(&json!({
                        "name": "protocol-agent",
                        "role": "coder",
                        "description": PROTOCOL_FIRST_DESC,
                        "prompt": "读契约"
                    })
                    .to_string()),
                    Some(&json!({
                        "ok": true,
                        "tool": "spawn_teammate",
                        "result": {
                            "member": {
                                "target": "protocol-agent",
                                "name": "协议代理",
                                "role": "coder",
                                "status": "active",
                                "description": PROTOCOL_FIRST_DESC,
                                "started_at_ms": 1_700_000_000_000u64
                            },
                            "delivery_state": "driving",
                            "resolved_model": "model-first"
                        }
                    })
                    .to_string()),
                ),
                // 队友第 2 次派生：同名 protocol-agent（running，新 description）⇒ 只留后者。
                // 这里走 `canonicalToolName` 优先于 `name`，同时验证工具名归一化。
                activity(
                    "call_spawn_2",
                    "SpawnTeammate",
                    Some("spawn_teammate"),
                    "done",
                    Some(&json!({
                        "name": "protocol-agent",
                        "role": "coder",
                        "description": PROTOCOL_SECOND_DESC,
                        "prompt": "落解析器"
                    })
                    .to_string()),
                    Some(&json!({
                        "ok": true,
                        "tool": "spawn_teammate",
                        "result": {
                            "member": {
                                "target": "protocol-agent",
                                "name": "协议代理",
                                "role": "coder",
                                "status": "running",
                                "description": PROTOCOL_SECOND_DESC,
                                "started_at_ms": 1_700_000_001_000u64
                            },
                            "delivery_state": "driving",
                            "resolved_model": "model-second"
                        }
                    })
                    .to_string()),
                ),
                // 队友失败：`{ok:false,error:{...}}` 没有成员身份 ⇒ 跳过、不产行。
                activity(
                    "call_spawn_fail",
                    "spawn_teammate",
                    None,
                    "error",
                    Some(&json!({
                        "name": "ghost-agent",
                        "role": "coder",
                        "description": "不该出现的失败队友",
                        "prompt": "x"
                    })
                    .to_string()),
                    Some(
                        &json!({
                            "ok": false,
                            "tool": "spawn_teammate",
                            "error": {"code": "spawn_failed", "message": "engine unavailable"}
                        })
                        .to_string(),
                    ),
                ),
                // 另一名队友：test-agent 成功。
                activity(
                    "call_spawn_3",
                    "spawn_teammate",
                    None,
                    "done",
                    Some(&json!({
                        "name": "test-agent",
                        "role": "tester",
                        "description": TEST_AGENT_DESC,
                        "prompt": "写测试"
                    })
                    .to_string()),
                    Some(&json!({
                        "ok": true,
                        "tool": "spawn_teammate",
                        "result": {
                            "member": {
                                "target": "test-agent",
                                "name": "测试专员",
                                "role": "tester",
                                "status": "completed",
                                "description": TEST_AGENT_DESC,
                                "started_at_ms": 1_700_000_002_000u64
                            },
                            "delivery_state": "driving",
                            "resolved_model": "m-test"
                        }
                    })
                    .to_string()),
                ),
                // planned：只是计划、没有执行 ⇒ 跳过（即便字段齐全）。
                activity(
                    "call_planned",
                    "spawn_teammate",
                    None,
                    "planned",
                    Some(&json!({"name": "planned-agent", "description": "不该出现"}).to_string()),
                    Some(&json!({
                        "ok": true,
                        "tool": "spawn_teammate",
                        "result": {
                            "member": {
                                "target": "planned-agent",
                                "name": "计划代理",
                                "role": "coder",
                                "status": "active",
                                "description": "不该出现"
                            },
                            "delivery_state": "not_started"
                        }
                    })
                    .to_string()),
                ),
                // 未知工具名：静默忽略。
                activity(
                    "call_unknown",
                    "web_search",
                    None,
                    "done",
                    Some(r#"{"query":"什么都能搜"}"#),
                    Some(r#"{"ok":true,"tool":"web_search","result":{"hits":1}}"#),
                ),
                // 坏 JSON（arguments / result 均非法）：不 panic、不产行。
                activity(
                    "call_bad_json",
                    "spawn_teammate",
                    None,
                    "done",
                    Some("{not json"),
                    Some("{\"ok\":true, broken"),
                ),
                // 字段缺失（member 无 target）：fail-soft 跳过，绝不造行。
                activity(
                    "call_missing_target",
                    "spawn_teammate",
                    None,
                    "done",
                    Some(&json!({"name": "no-target", "description": "缺 target"}).to_string()),
                    Some(&json!({
                        "ok": true,
                        "tool": "spawn_teammate",
                        "result": {
                            "member": {
                                "name": "无目标",
                                "role": "coder",
                                "status": "active",
                                "description": "缺 target"
                            },
                            "delivery_state": "driving"
                        }
                    })
                    .to_string()),
                ),
            ],
        ),
        trace(
            "turn-2",
            vec![
                // 子代理成功：带真实子会话 id（唯一应当产出 session_id Some 的路径）。
                activity(
                    "call_sub_ok",
                    "subagent",
                    None,
                    "done",
                    Some(&json!({"description": SUBAGENT_OK_DESC, "prompt": "审 PR"}).to_string()),
                    Some(&json!({
                        "ok": true,
                        "tool": "subagent",
                        "result": {
                            "subagent_id": "subagent-ok",
                            "status": "completed",
                            "resolved_model": "m-x",
                            "output": "审查完毕"
                        }
                    })
                    .to_string()),
                ),
                // 子代理失败：`{ok:false,error:{message}}`，无子会话 id ⇒ name = activity id。
                activity(
                    "call_fail_1",
                    "subagent",
                    None,
                    "error",
                    Some(&json!({"description": SUBAGENT_FAIL_DESC, "prompt": "跑"}).to_string()),
                    Some(&json!({
                        "ok": false,
                        "tool": "subagent",
                        "error": {"code": "subagent_timeout", "message": "subagent_timeout: exceeded 300s"}
                    })
                    .to_string()),
                ),
                // ACP 外部委派成功：实测落库形状是 `sessionId` / `agent` 在 result 根上。
                activity(
                    "call_acp",
                    "acp_delegate",
                    None,
                    "done",
                    Some(&json!({
                        "agent": "antigravity",
                        "cwd": "/tmp/work",
                        "description": ACP_DESC,
                        "prompt": "审 PR"
                    })
                    .to_string()),
                    Some(&json!({
                        "ok": true,
                        "tool": "acp_delegate",
                        "sessionId": "acp-1",
                        "agent": "antigravity",
                        "stopReason": "end_turn"
                    })
                    .to_string()),
                ),
                // ACP 失败：契约要求跳过。
                activity(
                    "call_acp_fail",
                    "acp_delegate",
                    None,
                    "error",
                    Some(&json!({"agent": "broken-acp", "cwd": "/tmp/work", "description": "失败委派"}).to_string()),
                    Some(&json!({
                        "ok": false,
                        "tool": "acp_delegate",
                        "error": {"code": "acp_failed", "message": "acp delegate failed"}
                    })
                    .to_string()),
                ),
            ],
        ),
    ]
}

#[test]
fn agents_from_turn_traces_rebuilds_real_shape_rows_field_by_field() {
    // Arrange
    let traces = real_shape_traces();

    // Act
    let rows = agents_from_turn_traces(&traces);

    // Assert：仅 5 条真实实体（失败队友 / planned / 未知工具 / 坏 JSON / 缺字段 / 失败 ACP 均不产行）。
    let names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["protocol-agent", "test-agent", "subagent-ok", "call_fail_1", "antigravity"],
        "行顺序必须按 trace 顺序、同类同 name 后者覆盖：{rows:?}"
    );
    assert!(
        !rows.iter().any(|row| row.name == "ghost-agent"),
        "spawn_teammate ok:false 不得产行：{rows:?}"
    );
    assert!(
        !rows.iter().any(|row| row.name == "planned-agent"),
        "status=planned 的 activity 不得产行：{rows:?}"
    );
    assert!(
        !rows.iter().any(|row| row.name == "no-target"),
        "必需字段缺失必须 fail-soft 跳过：{rows:?}"
    );
    assert!(
        !rows.iter().any(|row| row.name == "broken-acp"),
        "acp_delegate 失败必须跳过：{rows:?}"
    );

    // 队友 protocol-agent：同名二次派生只留后者（description/status/model 全部换新）。
    let protocol = &rows[0];
    assert_eq!(protocol.kind, HistoryAgentKind::Teammate);
    assert_eq!(protocol.name, "protocol-agent");
    assert_eq!(protocol.role.as_deref(), Some("coder"));
    assert_eq!(protocol.description, PROTOCOL_SECOND_DESC);
    assert_eq!(protocol.status, "running");
    assert_eq!(protocol.model.as_deref(), Some("model-second"));
    assert_eq!(protocol.error, None);
    assert_eq!(protocol.session_id, None, "队友历史行不得编造 session_id");

    // 队友 test-agent：另一名成功派生。
    let tester = &rows[1];
    assert_eq!(tester.kind, HistoryAgentKind::Teammate);
    assert_eq!(tester.name, "test-agent");
    assert_eq!(tester.role.as_deref(), Some("tester"));
    assert_eq!(tester.description, TEST_AGENT_DESC);
    assert_eq!(tester.status, "completed");
    assert_eq!(tester.model.as_deref(), Some("m-test"));
    assert_eq!(tester.error, None);
    assert_eq!(tester.session_id, None);

    // 子代理成功：name = subagent_id、status 原样 wire 值、description 取 arguments.description、
    // 且是唯一带真实 session_id 的路径。
    let sub_ok = &rows[2];
    assert_eq!(sub_ok.kind, HistoryAgentKind::Subagent);
    assert_eq!(sub_ok.name, "subagent-ok");
    assert_eq!(sub_ok.role, None, "子智能体 role 必须为 None");
    assert_eq!(sub_ok.description, SUBAGENT_OK_DESC);
    assert_eq!(sub_ok.status, "completed");
    assert_eq!(sub_ok.model.as_deref(), Some("m-x"));
    assert_eq!(sub_ok.error, None);
    assert_eq!(sub_ok.session_id.as_deref(), Some("subagent-ok"));

    // 子代理失败：name 回落真实 activity id、status = "failed"、error 保留 error.message。
    let sub_fail = &rows[3];
    assert_eq!(sub_fail.kind, HistoryAgentKind::Subagent);
    assert_eq!(sub_fail.name, "call_fail_1");
    assert_eq!(sub_fail.role, None);
    assert_eq!(sub_fail.description, SUBAGENT_FAIL_DESC);
    assert_eq!(sub_fail.status, "failed");
    assert_eq!(sub_fail.model, None);
    let error = sub_fail
        .error
        .as_deref()
        .expect("失败子代理必须保留 error.message");
    assert!(
        error.contains("subagent_timeout"),
        "失败原因必须包含 subagent_timeout：{error}"
    );
    assert_eq!(sub_fail.session_id, None, "失败子代理不得编造 session_id");

    // ACP 外部委派：name = agent_id、status 恒 "completed"、description 取 arguments.description、
    // 无 session_id / model / error。
    let acp = &rows[4];
    assert_eq!(acp.kind, HistoryAgentKind::AcpDelegate);
    assert_eq!(acp.name, "antigravity");
    assert_eq!(acp.role, None);
    assert_eq!(acp.description, ACP_DESC);
    assert_eq!(acp.status, "completed");
    assert_eq!(acp.model, None);
    assert_eq!(acp.error, None);
    assert_eq!(acp.session_id, None, "ACP 历史行不得编造 session_id");

    // 全表不变量：只有子代理成功路径的 session_id 为 Some。
    let with_session: Vec<&str> = rows
        .iter()
        .filter(|row| row.session_id.is_some())
        .map(|row| row.name.as_str())
        .collect();
    assert_eq!(
        with_session,
        vec!["subagent-ok"],
        "session_id 仅子代理成功路径有值：{rows:?}"
    );
}

#[test]
fn bad_or_incomplete_activities_are_skipped_without_panic_or_rows() {
    // Arrange：全是坏输入（坏 JSON / planned / 未知工具 / ok:false 队友）。
    let traces = vec![trace(
        "turn-bad",
        vec![
            activity(
                "bad-1",
                "spawn_teammate",
                None,
                "done",
                Some("{not json"),
                Some("{\"ok\":true, broken"),
            ),
            activity(
                "bad-2",
                "subagent",
                None,
                "done",
                Some(r#"{"description":"坏结果"}"#),
                Some("not-json-at-all"),
            ),
            activity(
                "bad-3",
                "subagent",
                None,
                "planned",
                Some(r#"{"description":"计划中的子代理"}"#),
                Some(r#"{"ok":true,"result":{"subagent_id":"s-plan","status":"completed"}}"#),
            ),
            activity(
                "bad-4",
                "mystery_tool",
                None,
                "done",
                Some("{}"),
                Some(r#"{"ok":true}"#),
            ),
            activity(
                "bad-5",
                "spawn_teammate",
                None,
                "error",
                Some(r#"{"name":"ghost"}"#),
                Some(r#"{"ok":false,"error":{"message":"boom"}}"#),
            ),
        ],
    )];

    // Act
    let rows = agents_from_turn_traces(&traces);

    // Assert
    assert!(
        rows.is_empty(),
        "坏输入 / planned / 未知工具 / ok:false 队友一律不得产行：{rows:?}"
    );
}

#[test]
fn agents_from_turn_traces_is_empty_for_empty_input_and_repeatable() {
    // Arrange
    let traces = real_shape_traces();

    // Act
    let first = agents_from_turn_traces(&traces);
    let second = agents_from_turn_traces(&traces);
    let empty = agents_from_turn_traces(&[]);

    // Assert：纯函数、不依赖进程内注册表（两次调用同结果；空输入空输出）。
    assert!(empty.is_empty(), "空 trace 列表必须返回空行集");
    assert_eq!(
        first, second,
        "同一输入两次调用必须完全一致（不读取任何进程内注册表）"
    );
}
