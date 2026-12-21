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
//! - **只读**：历史行不参与 live 刷新、不可进入、不可选中。

use serde::{Deserialize, Serialize};

use crate::agent::session::TurnTraceRecord;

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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HistoryAgentKind {
    Teammate,
    Subagent,
    AcpDelegate,
}

/// 从已落库 turn trace 重建历史在场智能体（按 trace 顺序，同类同 `name` 后者覆盖）。
///
/// 空实现占位：具体解析逻辑由 Executor-Rust 按契约 1 补齐。
pub fn agents_from_turn_traces(traces: &[TurnTraceRecord]) -> Vec<HistoryAgentRow> {
    let _ = traces;
    Vec::new()
}
