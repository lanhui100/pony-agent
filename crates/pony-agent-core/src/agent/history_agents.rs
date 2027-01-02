//! **历史会话**里「在场智能体」的唯一只读解析层（队友 / 子智能体 / ACP 外部委派）。
//!
//! 为什么需要这一层：名册（`TEAM_STATE`）、子代理运行表与 ACP 活跃注册表都是**进程内内存表**，
//! 进程重启或 `pony resume` 之后必然全空。历史视图只能从已落库的 turn trace 重建；
//! 契约（`.dev-team/contract-history-agents-backfill.md` 契约 1）要求 TUI 与桌面端共用这一份
//! 解析口径，禁止各自复制解析。
//!
//! 纪律：
//! - **fail-soft**：JSON 解析失败 / 类型不符 / 必需字段缺失 / `planned` 状态 ⇒ 跳过该条，
//!   绝不 panic、绝不凭空造行；
//! - **不读内存表**：函数签名只吃 `&[TurnTraceRecord]`，不触碰任何进程内注册表；
//! - **不编造**：没有真实子会话 id ⇒ `session_id = None`；没有落库时刻 ⇒ 不产出时间戳；
//! - **只读**：历史行不参与 live 刷新、不可进入、不可选中；
//! - **去重**：同一 `(kind, name)` 后者覆盖前者，但保留首次出现的行顺序。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::session::TurnTraceRecord;
use crate::agent::telemetry::TurnToolActivity;

/// 历史会话里一个「在场智能体」的只读行（队友 / 子智能体 / ACP 外部委派）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryAgentRow {
    pub kind: HistoryAgentKind,
    /// 队友 target / 子智能体子会话 id 兜底 / ACP agent_id（稳定身份，用于 upsert 去重与渲染键）。
    pub name: String,
    /// 队友角色（`member.role`）；子智能体与 ACP 为 `None`。
    pub role: Option<String>,
    /// 展示主文案：队友 description → 子智能体 `arguments.description` → ACP `arguments.description`。
    pub description: String,
    /// wire 原样状态（`running` / `active` / `completed` / `failed` / `inactive` / `interrupted` …）。
    pub status: String,
    pub model: Option<String>,
    pub error: Option<String>,
    /// 真实子会话 id：仅 `subagent` 成功路径有（`result.subagent_id`）。
    /// 队友 / ACP / 失败子代理 ⇒ `None`（历史行不可进入，禁止编造 UUID）。
    pub session_id: Option<String>,
    /// ACP 的 ACP 会话 id（`result.sessionId` / `result.session_id`）；其他 kind 为 `None`。
    ///
    /// 为什么不复用 `session_id`：ACP 会话 id 不是本产品可加载的子会话 id，
    /// 契约要求 `session_id = None`（禁止历史行进入），但 TUI 的 ACP 行仍需真实 id 作去重与展示键。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    /// ACP 的 `arguments.cwd`（TUI 的历史 ACP 行在 description 缺失时回退展示其末段）；其他 kind 为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// 可选子智能体或队友的简短显示名称（避免把 UUID 直接暴露到界面）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HistoryAgentKind {
    Teammate,
    Subagent,
    AcpDelegate,
}

/// 从已落库 turn trace 重建历史在场智能体（按 trace 顺序，同类同 `name` 后者覆盖）。
pub fn agents_from_turn_traces(traces: &[TurnTraceRecord]) -> Vec<HistoryAgentRow> {
    let mut rows: Vec<HistoryAgentRow> = Vec::new();
    for trace in traces {
        for activity in &trace.tool_activities {
            if is_planned(activity) {
                continue;
            }
            let row = match tool_key(activity).as_str() {
                "spawnteammate" => row_from_spawn_teammate(activity),
                "subagent" => row_from_subagent(activity),
                "acpdelegate" => row_from_acp_delegate(activity),
                // 未知工具名：本解析层不关心，静默忽略。
                _ => None,
            };
            if let Some(row) = row {
                upsert_row(&mut rows, row);
            }
        }
    }
    rows
}

/// 同 `(kind, name)` 后者覆盖，但保留首次出现的位置。
fn upsert_row(rows: &mut Vec<HistoryAgentRow>, row: HistoryAgentRow) {
    match rows
        .iter_mut()
        .find(|existing| existing.kind == row.kind && existing.name == row.name)
    {
        Some(existing) => *existing = row,
        None => rows.push(row),
    }
}

/// `spawn_teammate`：`{ok:true,result:{member:{target,status,name,role,description,model?},resolved_model?}}`。
/// `{ok:false}` 没有成员身份 ⇒ 跳过。
fn row_from_spawn_teammate(activity: &TurnToolActivity) -> Option<HistoryAgentRow> {
    let result = parse_result(activity)?;
    if !is_ok(&result) {
        return None;
    }
    let inner = result.get("result")?;
    let member = inner.get("member")?;
    let target = str_field(member, "target")?;
    let status = str_field(member, "status")?;
    let description = str_field(member, "description")
        .or_else(|| str_field(member, "name"))
        .unwrap_or(target)
        .to_string();
    Some(HistoryAgentRow {
        kind: HistoryAgentKind::Teammate,
        name: target.to_string(),
        role: string_field(member, "role"),
        description,
        status: status.to_string(),
        model: string_field(inner, "resolved_model").or_else(|| string_field(member, "model")),
        error: string_field(member, "last_error"),
        session_id: None,
        identity: None,
        cwd: None,
        display_name: string_field(member, "name"),
    })
}

/// `subagent`：
/// - 成功（`ok == true`）：必需 `result.subagent_id` + `result.status`，`session_id = subagent_id`；
/// - 失败（`ok == false`）：必需 `error.message`，`name = activity.id`，`status = "failed"`，
///   不编造 session_id（`None`）。
fn row_from_subagent(activity: &TurnToolActivity) -> Option<HistoryAgentRow> {
    let result = parse_result(activity)?;
    let args = parse_arguments(activity);
    let description = args
        .as_ref()
        .and_then(|args| str_field(args, "description"))
        .unwrap_or_default()
        .to_string();
    let display_name = args.as_ref().and_then(|args| string_field(args, "name"));
    let role = args.as_ref().and_then(|args| string_field(args, "role"));
    if is_ok(&result) {
        let inner = result.get("result")?;
        let subagent_id = str_field(inner, "subagent_id")?;
        let status = str_field(inner, "status")?;
        return Some(HistoryAgentRow {
            kind: HistoryAgentKind::Subagent,
            name: subagent_id.to_string(),
            role,
            description,
            status: status.to_string(),
            model: string_field(inner, "resolved_model"),
            // 失败态的子代理错误可能挂在 `result.error`，也可能挂在 `result.result.error`（既有落库形状）。
            error: error_message(&result).or_else(|| error_message(inner)),
            session_id: Some(subagent_id.to_string()),
            identity: None,
            cwd: None,
            display_name,
        });
    }
    if !matches!(result.get("ok").and_then(Value::as_bool), Some(false)) {
        return None;
    }
    let error = error_message(&result)?;
    let activity_id = activity.id.trim();
    if activity_id.is_empty() {
        return None;
    }
    Some(HistoryAgentRow {
        kind: HistoryAgentKind::Subagent,
        name: activity_id.to_string(),
        role,
        description,
        status: "failed".to_string(),
        model: None,
        error: Some(error),
        session_id: None,
        identity: None,
        cwd: None,
        display_name,
    })
}

/// `acp_delegate`：`{ok:true,sessionId|session_id,agent}` + `arguments {agent, cwd, description}`；
/// 失败跳过。`name = agent_id`、`status` 恒 `completed`。
fn row_from_acp_delegate(activity: &TurnToolActivity) -> Option<HistoryAgentRow> {
    let result = parse_result(activity)?;
    if !is_ok(&result) {
        return None;
    }
    let acp_session_id =
        str_field(&result, "sessionId").or_else(|| str_field(&result, "session_id"))?;
    let args = parse_arguments(activity);
    let agent_id = str_field(&result, "agent")
        .or_else(|| args.as_ref().and_then(|args| str_field(args, "agent")))?;
    let description = args
        .as_ref()
        .and_then(|args| str_field(args, "description"))
        .unwrap_or_default()
        .to_string();
    let cwd = args
        .as_ref()
        .and_then(|args| str_field(args, "cwd"))
        .map(str::to_string);
    Some(HistoryAgentRow {
        kind: HistoryAgentKind::AcpDelegate,
        name: agent_id.to_string(),
        role: None,
        description,
        status: "completed".to_string(),
        model: None,
        error: None,
        session_id: None,
        identity: Some(acp_session_id.to_string()),
        cwd,
        display_name: None,
    })
}

// -----------------------------------------------------------------------------
// wire 原语
// -----------------------------------------------------------------------------

/// activity 是否**未真正执行**（`planned` 只是计划，没有结果可回填）。
fn is_planned(activity: &TurnToolActivity) -> bool {
    activity.status.trim().eq_ignore_ascii_case("planned")
}

/// 工具名归一化键：`canonical_tool_name` 优先、回落 `name`，去分隔符后全小写。
fn tool_key(activity: &TurnToolActivity) -> String {
    let raw = activity
        .canonical_tool_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(activity.name.as_str());
    raw.chars()
        .filter(|ch| !matches!(ch, '_' | '-' | '.' | ' '))
        .collect::<String>()
        .to_ascii_lowercase()
}

/// 落库文本是字符串化 JSON；空白与解析失败一律 `None`（fail-soft）。
fn parse_json(text: Option<&str>) -> Option<Value> {
    let text = text?.trim();
    if text.is_empty() {
        return None;
    }
    serde_json::from_str::<Value>(text).ok()
}

fn parse_arguments(activity: &TurnToolActivity) -> Option<Value> {
    parse_json(activity.arguments_text.as_deref())
}

fn parse_result(activity: &TurnToolActivity) -> Option<Value> {
    parse_json(activity.result_text.as_deref())
}

/// 对象上的**非空字符串**字段（缺失 / 类型不符 / 空白 ⇒ `None`），返回去空白后的切片。
fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    str_field(value, key).map(str::to_string)
}

/// 包装结果的成败判定：`{"ok": true, ...}` 才算成功。
fn is_ok(result: &Value) -> bool {
    result.get("ok").and_then(Value::as_bool).unwrap_or(false)
}

/// 失败信息提取（`{"error":{"message":..}}` 或 `{"error":".."}` 两种形态）。
fn error_message(value: &Value) -> Option<String> {
    let error = value.get("error")?;
    if let Some(text) = error.as_str().map(str::trim).filter(|text| !text.is_empty()) {
        return Some(text.to_string());
    }
    string_field(error, "message")
}
