//! **历史会话**的只读抽屉回填：从已落库的 turn trace 重建 Agents / Tasks / Jobs 视图。
//!
//! 为什么需要这一层：名册（`orchestration::TEAM_STATE`）、子代理运行表、ACP 活跃注册表、
//! todo 注册表与作业注册表全部是**进程内内存表**，进程重启或 `pony resume` 之后必然全空 ——
//! 于是「只有 goals 还在」（goal 走 sidecar JSON）。抽屉的 Tasks / Agents / Jobs 三个页签
//! 因此对历史会话永远是空态。
//!
//! 数据源**只允许**是 `SessionSnapshot::turn_trace_history[].tool_activities[]`
//! （已落库、含 `arguments_text` / `result_text`）：不新增磁盘 schema、不读内存注册表、
//! 不触碰 500ms 常驻刷新（那是 live 源的唯一写入面，见 `projection::sync_drawer_live_sources`）。
//!
//! 纪律（契约 `.dev-team/contract-drawer-fix.md` 2.1）：
//! - fail-soft：JSON 解析失败 / 字段缺失 / 类型不符 ⇒ 跳过该条，**绝不**凭空造行、绝不 panic；
//! - `status == "planned"` 的 activity 一律跳过（未真正执行）；
//! - 未知工具名一律忽略；
//! - 同一 `task_id` / `job_id` / 子会话 id 重复出现 ⇒ upsert 去重（后者覆盖）；
//! - 历史作业一律 [`JobStatus::Completed`]（进程已结束，**严禁**标成 Running）；
//! - 不编造时刻：历史 activity 没有起始时间戳，故 `started_at(_ms)` 一律 `0`
//!   （渲染层的时长函数对 `0` 返回空串，即「不显示时长」，而不是显示一个假时长）；
//! - 队友历史行来自 `pony_agent_core::agent::history_agents` 的唯一解析器。
//!
//! （历史队友 / 子智能体 / ACP 三集合的唯一解析口径由
//! `pony_agent_core::agent::history_agents::agents_from_turn_traces` 提供。）

use serde_json::Value;

use pony_agent_core::agent::orchestration::SubagentRunStatus;
use pony_agent_core::agent::session::TurnTraceRecord;
use pony_agent_core::agent::telemetry::TurnToolActivity;

use super::jobs_panel::{JobStatus, JobViewRow};
use super::{tui_task_status_from_team_status, AcpDelegateRow, SubagentViewRow, TuiTask, TuiTaskStatus};

/// 历史会话里一个队友的只读行（来自 core 唯一解析器，不可进入、不可选中）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryTeammateRow {
    pub target: String,
    pub name: String,
    pub role: Option<String>,
    pub description: String,
    pub status: String,
    pub model: Option<String>,
    pub error: Option<String>,
}

/// 一次历史会话的抽屉视图快照（**只读**：不参与 live 刷新、不可进入、不可选中）。
///
/// 名义 `pub` + 私有模块（`mod session_history`）＝实际仍是 crate 内可见：与 `TaskCenterHitMap`
/// 同一惯例。为什么不能写 `pub(crate)`：`TuiState::history_snapshot` 是 `pub` 字段，
/// 类型若更窄会触发 `private_interfaces`，在 CI 的 `-D warnings` 下直接判红。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionHistorySnapshot {
    /// 最近一次 `todo_write` 的整表（工具语义即「整表替换」，故不做逐条 upsert）。
    pub todos: Vec<TuiTask>,
    /// 团队任务的最后一次已知状态（`team_task_create` / `team_task_update` 按 `task_id` upsert）。
    pub team_tasks: Vec<TuiTask>,
    /// 队友（`spawn_teammate`，由 core 唯一解析器重建，留给 Executor 接线填充）。
    pub teammates: Vec<HistoryTeammateRow>,
    /// 子智能体运行记录（`subagent` 按子会话 id upsert）。
    pub subagents: Vec<SubagentViewRow>,
    /// ACP 外部委派（`acp_delegate` 按 ACP 会话 id upsert）。
    pub acp: Vec<AcpDelegateRow>,
    /// 后台作业（`job_start` 按 job id upsert；状态恒 `Completed`）。
    pub jobs: Vec<JobViewRow>,
}

impl SessionHistorySnapshot {
    /// 快照是否全空（渲染层据此决定是否走历史兜底分支）。
    pub fn is_empty(&self) -> bool {
        self.todos.is_empty()
            && self.team_tasks.is_empty()
            && self.teammates.is_empty()
            && self.subagents.is_empty()
            && self.acp.is_empty()
            && self.jobs.is_empty()
    }

    /// 是否有**任务面**历史条目（`tasks_rows` 的历史兜底判据）。
    pub fn has_task_rows(&self) -> bool {
        !self.todos.is_empty() || !self.team_tasks.is_empty()
    }

    /// 是否有**智能体面**历史条目（`agents_rows` 的历史兜底判据）。
    pub fn has_agent_rows(&self) -> bool {
        !self.teammates.is_empty() || !self.subagents.is_empty() || !self.acp.is_empty()
    }
}

/// 从已持久化的会话 trace 重建只读历史视图。
///
/// 遍历顺序即 `turn_trace_history` 的顺序（时间推进方向），同一实体重复出现时后写覆盖前写。
/// 任何单条解析失败只影响该条，不中断整体重建。
pub(crate) fn from_traces(traces: &[TurnTraceRecord]) -> SessionHistorySnapshot {
    let mut snapshot = SessionHistorySnapshot::default();
    for trace in traces {
        for activity in &trace.tool_activities {
            if is_planned(activity) {
                continue;
            }
            match tool_key(activity).as_str() {
                "todowrite" => apply_todo_write(&mut snapshot, activity),
                "teamtaskcreate" | "teamtaskupdate" => apply_team_task(&mut snapshot, activity),
                "subagent" => apply_subagent(&mut snapshot, activity),
                "acpdelegate" => apply_acp_delegate(&mut snapshot, activity),
                "jobstart" => apply_job_start(&mut snapshot, activity),
                // 未知工具名：历史抽屉不关心，静默忽略。
                _ => {}
            }
        }
    }
    snapshot
}

// -----------------------------------------------------------------------------
// 工具名与 JSON 原语
// -----------------------------------------------------------------------------

/// activity 是否**未真正执行**（`planned` 只是计划，没有结果可回填）。
fn is_planned(activity: &TurnToolActivity) -> bool {
    activity.status.trim().eq_ignore_ascii_case("planned")
}

/// 工具名归一化键：`canonical_tool_name` 优先、回落 `name`，去分隔符后全小写。
///
/// 为什么不能只做 `to_lowercase`：同一工具在库里至少有三种写法
/// （`job_start` / `JobStart` / `job.start`），小写化后仍不相等；
/// 归一成 `jobstart` 这类无分隔符键才能把三种写法并到一处。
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

/// `choose` 位 JSON 文本解析（`arguments_text` / `result_text` 都是字符串化 JSON）。
///
/// 落库文本可能是展示投影（被截断），解析失败一律返回 `None`（fail-soft）。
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

/// 取对象上的**非空字符串**字段（缺失 / 类型不符 / 全空白 ⇒ `None`）。
fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// 取字符串数组字段（缺失 / 非数组 ⇒ 空；非字符串元素逐个跳过）。
fn string_list(value: &Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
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
    str_field(error, "message").map(str::to_string)
}

/// 命令拼装：`command` + 逐个参数（参数项非字符串 / 空白 ⇒ 跳过）。
fn compose_command(command: &str, args: Option<&Value>) -> String {
    let mut parts = vec![command.trim().to_string()];
    if let Some(items) = args.and_then(Value::as_array) {
        for item in items {
            if let Some(text) = item.as_str().map(str::trim).filter(|text| !text.is_empty()) {
                parts.push(text.to_string());
            }
        }
    }
    parts.join(" ")
}

// -----------------------------------------------------------------------------
// 各工具的回填
// -----------------------------------------------------------------------------

/// `todo_write`：`arguments_text.todos[]` **整表替换**前一次写入。
fn apply_todo_write(snapshot: &mut SessionHistorySnapshot, activity: &TurnToolActivity) {
    let Some(args) = parse_arguments(activity) else {
        return;
    };
    let Some(items) = args.get("todos").and_then(Value::as_array) else {
        return;
    };
    let mut todos = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let (Some(content), Some(status)) = (
            str_field(item, "content"),
            str_field(item, "status").and_then(todo_status_from_wire),
        ) else {
            continue;
        };
        todos.push(TuiTask {
            // todo 条目本身没有稳定 id（存储侧才生成），按写入顺序给一个会话内稳定序号。
            id: format!("todo-{}", index + 1),
            subject: content.to_string(),
            status,
            owner: None,
            blocked_by: Vec::new(),
            write_scopes: Vec::new(),
        });
    }
    snapshot.todos = todos;
}

/// todo 状态 wire 口径（`pending` / `in_progress` / `completed`）→ 视图枚举；未知值跳过。
fn todo_status_from_wire(status: &str) -> Option<TuiTaskStatus> {
    match status.trim().to_ascii_lowercase().as_str() {
        "pending" | "todo" => Some(TuiTaskStatus::Pending),
        "in_progress" | "in-progress" | "inprogress" => Some(TuiTaskStatus::InProgress),
        "completed" | "complete" | "done" => Some(TuiTaskStatus::Completed),
        "blocked" => Some(TuiTaskStatus::Blocked),
        _ => None,
    }
}

/// `team_task_create` / `team_task_update`：`result_text.result` 按 `task_id` upsert。
fn apply_team_task(snapshot: &mut SessionHistorySnapshot, activity: &TurnToolActivity) {
    let Some(result) = parse_result(activity) else {
        return;
    };
    // 失败调用不改看板（与 live 语义一致：没有成功就没有任务状态）。
    if !is_ok(&result) {
        return;
    }
    let Some(task) = result.get("result") else {
        return;
    };
    let (Some(task_id), Some(subject), Some(status)) = (
        str_field(task, "task_id"),
        str_field(task, "subject"),
        str_field(task, "status"),
    ) else {
        return;
    };
    let owner = str_field(task, "owner").map(str::to_string);
    let view = TuiTask {
        id: task_id.to_string(),
        subject: subject.to_string(),
        status: tui_task_status_from_team_status(status),
        owner,
        blocked_by: string_list(task, "blocked_by"),
        write_scopes: string_list(task, "write_scopes"),
    };
    match snapshot
        .team_tasks
        .iter_mut()
        .find(|existing| existing.id == view.id)
    {
        Some(existing) => *existing = view,
        None => snapshot.team_tasks.push(view),
    }
}

/// `subagent`：`arguments_text.description` + `result_text`（`ok` / `result.status` / `error.message`）。
///
/// 两种形态都要回填，否则用户看不到「某个子代理失败了」这条真实事实：
/// - 成功（`ok == true`）：`session_id` 取真实 `result.subagent_id`，状态取 `result.status`；
/// - 失败（`ok == false`）：没有 `subagent_id`，`session_id` 退回**真实落库的 activity id**
///   （不编造 UUID），状态记 [`SubagentRunStatus::Failed`]，`error` 取 `error.message`。
///   该 id 不是会话 id，渲染层据此判「不可进入」（历史行本来也不可选中）。
fn apply_subagent(snapshot: &mut SessionHistorySnapshot, activity: &TurnToolActivity) {
    let Some(result) = parse_result(activity) else {
        return;
    };
    let description = parse_arguments(activity)
        .as_ref()
        .and_then(|args| str_field(args, "description"))
        .unwrap_or_default()
        .to_string();
    let inner = result.get("result");
    let view = match (is_ok(&result), inner) {
        // 成功：`result` 里带真实子会话 id 与落库状态。
        (true, Some(inner)) => {
            let (Some(session_id), Some(status)) = (
                str_field(inner, "subagent_id"),
                str_field(inner, "status").and_then(subagent_status_from_wire),
            ) else {
                return;
            };
            let error = matches!(status, SubagentRunStatus::Failed)
                .then(|| error_message(&result).or_else(|| error_message(inner)))
                .flatten();
            SubagentViewRow {
                session_id: session_id.to_string(),
                description,
                status,
                started_at_ms: 0,
                finished_at_ms: None,
                error,
                model: str_field(inner, "resolved_model").map(str::to_string),
            }
        }
        // 失败：`{ok:false, error:{...}}` 没有子会话 id，退回真实落库的 activity id。
        //
        // 为什么**不**造一个 UUID：行身份只需「稳定 + 可追溯」，而历史行本就不可进入会话；
        // 造 UUID 会凭空多出一个看起来合法的 `subagent-*` 会话 id，反而让「能否进入」的判定误判。
        (false, _) => {
            let Some(error) = error_message(&result) else {
                return;
            };
            SubagentViewRow {
                session_id: activity.id.clone(),
                description,
                status: SubagentRunStatus::Failed,
                started_at_ms: 0,
                finished_at_ms: None,
                error: Some(error),
                model: None,
            }
        }
        // `ok:true` 但没有 `result` 对象：字段不全 ⇒ 跳过（不造行）。
        (true, None) => return,
    };
    match snapshot
        .subagents
        .iter_mut()
        .find(|existing| existing.session_id == view.session_id)
    {
        Some(existing) => *existing = view,
        None => snapshot.subagents.push(view),
    }
}

/// 子代理落库状态 → 视图枚举；未知值跳过（不猜成功/失败）。
fn subagent_status_from_wire(status: &str) -> Option<SubagentRunStatus> {
    match status.trim().to_ascii_lowercase().as_str() {
        "running" => Some(SubagentRunStatus::Running),
        "waiting_approval" | "waiting-approval" | "waitingapproval" => {
            Some(SubagentRunStatus::WaitingApproval)
        }
        "completed" | "complete" | "done" | "success" => Some(SubagentRunStatus::Completed),
        "failed" | "error" => Some(SubagentRunStatus::Failed),
        _ => None,
    }
}

/// `acp_delegate`：`arguments_text` 的 `agent`/`cwd`/`description` + `result_text.sessionId`。
///
/// `delegate_id` 在历史里没有真实数值口径（live 侧是活跃注册表的自增号），这里给快照内序号：
/// 它只作展示身份的占位，不参与任何跳转/注册表查询。
fn apply_acp_delegate(snapshot: &mut SessionHistorySnapshot, activity: &TurnToolActivity) {
    let Some(result) = parse_result(activity) else {
        return;
    };
    if !is_ok(&result) {
        return;
    }
    let Some(acp_session_id) = str_field(&result, "sessionId")
        .or_else(|| str_field(&result, "session_id"))
    else {
        return;
    };
    let args = parse_arguments(activity);
    let agent_id = str_field(&result, "agent")
        .or_else(|| args.as_ref().and_then(|args| str_field(args, "agent")));
    let Some(agent_id) = agent_id else {
        return;
    };
    let cwd = args
        .as_ref()
        .and_then(|args| str_field(args, "cwd"))
        .unwrap_or_default()
        .to_string();
    let description = args
        .as_ref()
        .and_then(|args| str_field(args, "description"))
        .map(str::to_string);
    let view = AcpDelegateRow {
        delegate_id: u64::try_from(snapshot.acp.len())
            .unwrap_or(u64::MAX)
            .saturating_add(1),
        agent_id: agent_id.to_string(),
        acp_session_id: acp_session_id.to_string(),
        // 历史 activity 不记录宿主会话归属：`None`（渲染层不依赖它做任何判定）。
        host_session_id: None,
        cwd,
        started_at_ms: 0,
        description,
    };
    match snapshot
        .acp
        .iter_mut()
        .find(|existing| existing.acp_session_id == view.acp_session_id)
    {
        Some(existing) => *existing = view,
        None => snapshot.acp.push(view),
    }
}

/// `job_start`：`arguments_text.command`/`args`/`description` + `result_text.result.job_id`。
///
/// 状态恒 [`JobStatus::Completed`]：落库的是**已完成的一轮**，进程必然已结束；
/// 标成 Running 会让状态条与 Jobs 页签长期谎报「还在跑」。
fn apply_job_start(snapshot: &mut SessionHistorySnapshot, activity: &TurnToolActivity) {
    let Some(result) = parse_result(activity) else {
        return;
    };
    if !is_ok(&result) {
        return;
    }
    let Some(inner) = result.get("result") else {
        return;
    };
    let Some(args) = parse_arguments(activity) else {
        return;
    };
    let (Some(job_id), Some(command)) = (str_field(inner, "job_id"), str_field(&args, "command"))
    else {
        return;
    };
    let view = JobViewRow {
        id: job_id.to_string(),
        command: compose_command(command, args.get("args")),
        description: str_field(&args, "description").map(str::to_string),
        status: JobStatus::Completed,
        started_at: 0,
    };
    match snapshot.jobs.iter_mut().find(|existing| existing.id == view.id) {
        Some(existing) => *existing = view,
        None => snapshot.jobs.push(view),
    }
}

#[cfg(test)]
mod unit_tests {
    //! 本模块的解析口径自检（跨模块验收在 `tui/tests/drawer_history_and_glyph_tests.rs`）。
    //!
    //! 样例 JSON 逐字取自真实库（`~/.local/share/PonyAgent/sessions.db`）的落库文本。

    use super::*;

    fn activity(
        name: &str,
        status: &str,
        arguments: &str,
        result: &str,
    ) -> TurnToolActivity {
        activity_with_id("act-1", name, status, arguments, result)
    }

    /// 显式指定落库 `activity.id`：需要断言「实现确实取用了该 id」时必须用它，
    /// 否则默认 `act-1` 会让断言即便实现硬编码也照样通过（假绿）。
    fn activity_with_id(
        id: &str,
        name: &str,
        status: &str,
        arguments: &str,
        result: &str,
    ) -> TurnToolActivity {
        TurnToolActivity {
            id: id.to_string(),
            name: name.to_string(),
            canonical_tool_name: Some(name.to_string()),
            display_name_zh: None,
            status: status.to_string(),
            description: String::new(),
            arguments_text: Some(arguments.to_string()),
            result_text: Some(result.to_string()),
            duration_seconds: None,
            parent_activity_id: None,
            artifacts: None,
            error: None,
            capability_invocation: None,
        }
    }

    fn trace(activities: Vec<TurnToolActivity>) -> TurnTraceRecord {
        TurnTraceRecord {
            turn_id: "turn-1".to_string(),
            title: String::new(),
            phase: "completed".to_string(),
            tool_activities: activities,
            ..TurnTraceRecord::default()
        }
    }

    #[test]
    fn job_start_becomes_completed_history_job() {
        let traces = vec![trace(vec![activity(
            "JobStart",
            "done",
            r#"{"args":["run","cli:build"],"command":"npm","description":"后台执行 release 构建并安装 CLI","timeoutMs":3600000}"#,
            r#"{"ok":true,"result":{"job_id":"4a22db36-c3ac-4175-9880-abd709e86f49","pid":845556,"status":"running"},"tool":"job_start"}"#,
        )])];
        let snapshot = from_traces(&traces);
        assert_eq!(snapshot.jobs.len(), 1);
        let job = &snapshot.jobs[0];
        assert_eq!(job.command, "npm run cli:build");
        assert_eq!(job.description.as_deref(), Some("后台执行 release 构建并安装 CLI"));
        assert_eq!(
            job.status,
            JobStatus::Completed,
            "历史作业进程已结束，绝不能是 Running"
        );
    }

    #[test]
    fn team_task_upsert_keeps_latest_owner_and_status() {
        let traces = vec![trace(vec![
            activity(
                "team_task_create",
                "done",
                r#"{"description":"建任务 E","subject":"E. 补验收测试","write_scopes":["crates/x/tests/"]}"#,
                r#"{"ok":true,"result":{"blocked_by":[],"created_at_ms":1797047655143,"description":"建任务 E","owner":null,"revision":1,"status":"pending","subject":"E. 补验收测试","task_id":"task-e","write_scopes":["crates/x/tests/"]},"tool":"team_task_create"}"#,
            ),
            activity(
                "team_task_update",
                "done",
                r#"{"action":"claim","expected_revision":1,"owner":"test-agent","task_id":"task-e"}"#,
                r#"{"ok":true,"result":{"blocked_by":["task-b"],"owner":"test-agent","revision":2,"status":"in_progress","subject":"E. 补验收测试","task_id":"task-e","write_scopes":["crates/x/tests/"]},"tool":"team_task_update"}"#,
            ),
        ])];
        let snapshot = from_traces(&traces);
        assert_eq!(snapshot.team_tasks.len(), 1, "同一 task_id 必须 upsert 去重");
        let task = &snapshot.team_tasks[0];
        assert_eq!(task.status, TuiTaskStatus::InProgress);
        assert_eq!(task.owner.as_deref(), Some("test-agent"));
        assert_eq!(task.blocked_by, vec!["task-b".to_string()]);
    }

    #[test]
    fn todo_write_replaces_whole_table_and_skips_planned() {
        let traces = vec![trace(vec![
            activity(
                "TodoWrite",
                "done",
                r#"{"description":"步骤","todos":[{"content":"A","status":"completed"},{"content":"B","status":"in_progress"}]}"#,
                r#"{"ok":true,"result":{"count":2},"tool":"todo_write"}"#,
            ),
            activity(
                "TodoWrite",
                "planned",
                r#"{"description":"计划","todos":[{"content":"C","status":"pending"}]}"#,
                "",
            ),
        ])];
        let snapshot = from_traces(&traces);
        assert_eq!(snapshot.todos.len(), 2, "planned 条目不得覆盖真实整表");
        assert_eq!(snapshot.todos[1].status, TuiTaskStatus::InProgress);
    }

    #[test]
    fn subagent_and_acp_rows_use_real_ids() {
        let traces = vec![trace(vec![
            activity(
                "subagent",
                "done",
                r#"{"description":"重派 Lane A 窄范围后端审核","prompt":"x","fork_context":false}"#,
                r#"{"ok":true,"result":{"output":null,"status":"running","subagent_id":"subagent-78fda3f1"},"tool":"subagent"}"#,
            ),
            activity(
                "acp_delegate",
                "done",
                r#"{"agent":"antigravity","cwd":"/home/dm/job_copilot","description":"外部 agent 审核 PR","prompt":"x"}"#,
                r#"{"agent":"antigravity","ok":true,"sessionId":"4dcf61a3-8334","stopReason":"end_turn","tool":"acp_delegate"}"#,
            ),
            activity_with_id(
                "act-subagent-failed",
                "subagent",
                "done",
                r#"{"prompt":"x"}"#,
                r#"{"error":{"code":"invalid_arguments","message":"missing prompt"},"ok":false}"#,
            ),
        ])];
        let snapshot = from_traces(&traces);
        // 成功行用真实 `subagent_id`；失败行（`ok:false` 无子会话 id）退回真实 `activity.id`，
        // 两者都必须回填 —— 否则「某个子代理失败了」这条真实事实在历史抽屉里完全消失。
        assert_eq!(snapshot.subagents.len(), 2, "成功与失败各一条：{snapshot:?}");
        let ok = snapshot
            .subagents
            .iter()
            .find(|row| row.session_id == "subagent-78fda3f1")
            .expect("必须回填成功的子代理行");
        assert_eq!(ok.status, SubagentRunStatus::Running);
        assert!(ok.error.is_none(), "成功行不得带错误：{ok:?}");
        let failed = snapshot
            .subagents
            .iter()
            .find(|row| row.status == SubagentRunStatus::Failed)
            .expect("必须回填失败的子代理行");
        // 这里刻意用**非默认** id（构造器默认 `act-1`）：若实现硬编码了别的 id，
        // 这条断言才会真的失败，从而证明「取用的是落库 activity.id」而不是碰巧相等。
        assert_eq!(
            failed.session_id, "act-subagent-failed",
            "失败行用真实落库 activity id，不得编造 UUID"
        );
        assert_eq!(failed.error.as_deref(), Some("missing prompt"));
        assert_eq!(snapshot.acp.len(), 1);
        assert_eq!(snapshot.acp[0].acp_session_id, "4dcf61a3-8334");
        assert_eq!(snapshot.acp[0].agent_id, "antigravity");
        assert!(!snapshot.is_empty());
    }

    #[test]
    fn malformed_payloads_never_panic_or_fabricate() {
        let traces = vec![trace(vec![
            activity("job_start", "done", "{not json", r#"{"ok":true}"#),
            activity("team_task_create", "done", "{}", r#"{"ok":true,"result":{"task_id":"t"}}"#),
            activity("todo_write", "done", r#"{"todos":"oops"}"#, ""),
        ])];
        let snapshot = from_traces(&traces);
        assert!(snapshot.is_empty(), "坏数据必须整条跳过：{snapshot:?}");
    }
}
