//! 团队共享看板（Team Task Board）与任务写域协调模块。
//!
//! 从 `orchestration.rs` 拆分以守住文件与函数规模门禁，并保持全部公开符号由
//! `orchestration` 原路径再导出（对外契约零变化）。

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use super::{
    bump_team_activity, ensure_target_in_caller_host, normalize_target, now_unix_ms,
    HostEnforcement, TeamCaller, LEAD_TARGET,
};

pub(super) const MAX_TEAM_TASKS: usize = 256;
pub(super) const MAX_TASK_SUBJECT_CHARS: usize = 200;
pub(super) const MAX_TASK_DESCRIPTION_CHARS: usize = 16_384;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverlapScope {
    HostOnly,
    AllTasks,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamTaskAction {
    Claim,
    Complete,
    Release,
    Delete,
    Edit,
    SetDependencies,
    /// 已完成任务回退为待认领（**仅 Lead**）。
    ///
    /// 补齐 `completed` 终态的回程票：任务被判「完成」后发现没做完（或验收不通过）时，
    /// 此前只能 `delete` 再重建，任务 id 与历史依赖链全部丢失。
    Reopen,
    /// 把进行中任务改派给另一个成员（**仅 Lead**）。
    ///
    /// 补齐「owner 卡死」：队友 failed/interrupted 后任务仍挂在它名下，
    /// 其他人无法 `claim`（`task is owned by`），此前只能 Lead 先 `release` 再让对方 `claim`，
    /// 两次 CAS 之间可能被抢。
    Reassign,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamTaskItem {
    pub task_id: String,
    pub subject: String,
    pub description: String,
    pub status: String,
    pub owner: Option<String>,
    pub revision: u64,
    pub write_scopes: Vec<String>,
    pub blocked_by: Vec<String>,
    /// 创建时刻（Unix 毫秒）。任务板以它为「生成次序」的稳定排序键；
    /// 同一毫秒内创建的多个任务以 `task_id` 作为次级键保证确定性。
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamTaskCreateArgs {
    pub subject: String,
    pub description: String,
    pub write_scopes: Option<Vec<String>>,
    pub blocked_by: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamTaskUpdateArgs {
    pub task_id: String,
    pub expected_revision: u64,
    pub action: TeamTaskAction,
    pub owner: Option<String>,
    pub subject: Option<String>,
    pub description: Option<String>,
    pub write_scopes: Option<Vec<String>>,
    pub blocked_by: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamTaskGetArgs {
    pub task_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamTaskListResult {
    pub tasks: Vec<TeamTaskItem>,
}

/// 登记 team task 的宿主会话归属（创建阶段调用）。
pub fn set_team_task_host_session(task_id: &str, host_session_id: &str) {
    let task_id = task_id.trim();
    let host_session_id = host_session_id.trim();
    if task_id.is_empty() || host_session_id.is_empty() {
        return;
    }
    let _team_reg = crate::agent::orchestration_registry::active_team_registry();
    let mut lock = _team_reg.team_task_host_sessions();
    let map = lock.get_or_insert_with(HashMap::new);
    map.insert(task_id.to_string(), host_session_id.to_string());
}

/// 某宿主会话名下的 team task 列表（过滤掉其他会话创建的任务）。
///
/// 与 [`team_task_list`] 同源（同一 `TEAM_STATE.tasks` 表与 `deleted` 过滤），只多一道归属过滤。
pub fn team_task_list_for_session(host_session_id: &str) -> Result<TeamTaskListResult, String> {
    let host_session_id = host_session_id.trim();
    if host_session_id.is_empty() {
        return team_task_list();
    }
    let mut list = team_task_list()?;
    let _team_reg = crate::agent::orchestration_registry::active_team_registry();
    let lock = _team_reg.team_task_host_sessions();
    if let Some(map) = lock.as_ref() {
        list.tasks
            .retain(|task| map.get(&task.task_id).map(String::as_str) == Some(host_session_id));
    } else {
        // 没有任何归属登记：严格隔离 —— 不把无主任务串给任意会话。
        list.tasks.clear();
    }
    Ok(list)
}

/// 某宿主会话名下的单个 team task（**模型可见路径必须走这一支**）。
///
/// 与 [`team_task_get`] 同源，只多一道宿主归属校验：任务归属登记表里查不到该任务、或
/// 归属其他宿主会话 ⇒ 一律按「不存在」拒绝（fail-closed，不泄露「任务存在但不属于你」）。
///
/// **deleted 语义**：已删除任务按「不存在」拒绝，与 [`team_task_list_for_session`] 的过滤口径
/// 一致 —— 列表里看不到的任务，单条查询也不该拿到，否则 `get` 会成为绕过 `delete` 终态的后门。
pub fn team_task_get_for_session(
    args: TeamTaskGetArgs,
    host_session_id: &str,
) -> Result<TeamTaskItem, String> {
    let host_session_id = host_session_id.trim();
    if host_session_id.is_empty() {
        // 无宿主上下文 ⇒ 归属不可证，按严格隔离拒绝（与 `team_task_list_for_session`
        // 空宿主回落到全量的口径不同：读单条没有「本会话」可谈，宁可拒绝）。
        return Err("team task lookup requires a known host session".to_string());
    }
    let task = team_task_get(args)?;
    if task.status == "deleted" {
        return Err(format!("Task not found: {}", task.task_id));
    }
    let _team_reg = crate::agent::orchestration_registry::active_team_registry();
    let lock = _team_reg.team_task_host_sessions();
    let owned = lock
        .as_ref()
        .and_then(|map| map.get(&task.task_id))
        .is_some_and(|owner| owner == host_session_id);
    if !owned {
        // 不区分「无归属登记」与「属于别的会话」：两者都只回同一个错误，避免存在性泄露。
        return Err(format!("Task not found: {}", task.task_id));
    }
    Ok(task)
}

/// 任务文本校验：非空 + 长度预算。
pub(super) fn validate_task_text(subject: &str, description: &str) -> Result<(), String> {
    if subject.trim().is_empty() {
        return Err("task subject must not be empty".to_string());
    }
    if subject.chars().count() > MAX_TASK_SUBJECT_CHARS {
        return Err(format!(
            "task subject exceeds {MAX_TASK_SUBJECT_CHARS} characters"
        ));
    }
    if description.chars().count() > MAX_TASK_DESCRIPTION_CHARS {
        return Err(format!(
            "task description exceeds {MAX_TASK_DESCRIPTION_CHARS} characters"
        ));
    }
    Ok(())
}

/// 写域归一化（收口到 `pony_tools::write_scope_match` 单源）：
/// 拒绝空串、`.`/`./`、绝对路径、`..`、盘符及不支持的通配（仅允许结尾 `/**`），去重保序。
pub(super) fn normalize_write_scopes(scopes: Vec<String>) -> Result<Vec<String>, String> {
    pony_tools::write_scope_match::validate_write_scopes(&scopes)?;
    let mut normalized: Vec<String> = Vec::new();
    for scope in scopes {
        let scope = scope.trim();
        let parsed = pony_tools::write_scope_match::normalize_write_scope(scope)?;
        if parsed.is_none() {
            return Err(format!(
                "write scope `{scope}` must be workspace-relative normal path without `.` / `..` / drive prefix"
            ));
        }
        if !normalized.iter().any(|existing| existing == scope) {
            normalized.push(scope.to_string());
        }
    }
    Ok(normalized)
}

/// 依赖校验：不得自引用、不得重复、不得引用不存在或已删除的任务。
pub(super) fn validate_dependencies(
    map: &HashMap<String, TeamTaskItem>,
    task_id: &str,
    deps: &[String],
) -> Result<(), String> {
    let mut seen: HashSet<&str> = HashSet::new();
    for dep in deps {
        if dep == task_id {
            return Err("a task cannot block itself".to_string());
        }
        if !seen.insert(dep.as_str()) {
            return Err(format!("duplicate dependency `{dep}`"));
        }
        if map.get(dep).is_none_or(|task| task.status == "deleted") {
            return Err(format!("dependency `{dep}` does not exist"));
        }
    }
    Ok(())
}

/// 依赖宿主归属校验（锁序：先取归属表再释放，绝不与 `tasks` 锁嵌套）。
///
/// 任一依赖不属于调用方宿主会话（含无归属或属他会话）一律按「不存在」拒绝，避免存在性泄露。
fn ensure_dependencies_in_caller_host(deps: &[String], caller_host: &str) -> Result<(), String> {
    if deps.is_empty() {
        return Ok(());
    }
    let _team_reg = crate::agent::orchestration_registry::active_team_registry();
    let lock = _team_reg.team_task_host_sessions();
    for dep in deps {
        let owned = lock
            .as_ref()
            .and_then(|map| map.get(dep))
            .is_some_and(|owner| owner == caller_host);
        if !owned {
            return Err(format!("dependency `{dep}` does not exist"));
        }
    }
    Ok(())
}

/// 依赖环检测：从候选任务出发，沿 `blocked_by` 深度优先，回到自身即为环。
pub(super) fn has_dependency_cycle(
    map: &HashMap<String, TeamTaskItem>,
    task_id: &str,
    deps: &[String],
) -> bool {
    fn visit(
        map: &HashMap<String, TeamTaskItem>,
        root: &str,
        current: &str,
        root_deps: &[String],
        visited: &mut HashSet<String>,
    ) -> bool {
        let deps: &[String] = if current == root {
            root_deps
        } else {
            let Some(task) = map.get(current) else {
                return false;
            };
            &task.blocked_by
        };
        for dep in deps {
            if dep == root {
                return true;
            }
            if !visited.insert(dep.clone()) {
                continue;
            }
            if visit(map, root, dep, root_deps, visited) {
                return true;
            }
        }
        false
    }

    let mut visited: HashSet<String> = HashSet::new();
    visit(map, task_id, task_id, deps, &mut visited)
}

/// 就绪判定：全部依赖已完成（缺失依赖视为未就绪，绝不默认放行）。
pub(super) fn task_ready(map: &HashMap<String, TeamTaskItem>, task: &TeamTaskItem) -> bool {
    task.blocked_by.iter().all(|dep| {
        map.get(dep)
            .is_some_and(|blocker| blocker.status == "completed")
    })
}

/// 授权：任务当前 owner 或 Team Lead 才能变更。
pub(super) fn authorize_task(caller: &TeamCaller, task: &TeamTaskItem) -> Result<(), String> {
    if caller.is_lead {
        return Ok(());
    }
    match task.owner.as_deref() {
        Some(owner) if owner == caller.name => Ok(()),
        Some(owner) => Err(format!(
            "task `{}` is owned by `{owner}`; caller `{}` is not authorized",
            task.task_id, caller.name
        )),
        None => Err(format!(
            "task `{}` has no owner; only the Team Lead can mutate it",
            task.task_id
        )),
    }
}

pub fn team_task_create(args: TeamTaskCreateArgs) -> Result<TeamTaskItem, String> {
    team_task_create_as(args, &TeamCaller::lead())
}

/// 以显式调用者身份创建任务（库层入口，无宿主上下文）。
pub fn team_task_create_as(
    args: TeamTaskCreateArgs,
    caller: &TeamCaller,
) -> Result<TeamTaskItem, String> {
    team_task_create_inner(args, caller, None, HostEnforcement::Unchecked)
}

/// 带宿主会话归属校验的任务创建入口（**模型可见工具层必须走这一支**）。
///
/// - `blocked_by` 中的全部依赖必须归属当前宿主会话（fail-closed，防止跨会话依赖与存在性泄露）；
/// - 创建成功后自动登记新任务的宿主会话归属。
pub fn team_task_create_as_for_host(
    args: TeamTaskCreateArgs,
    caller: &TeamCaller,
    caller_host: Option<&str>,
) -> Result<TeamTaskItem, String> {
    team_task_create_inner(args, caller, caller_host, HostEnforcement::Enforce)
}

fn team_task_create_inner(
    args: TeamTaskCreateArgs,
    caller: &TeamCaller,
    caller_host: Option<&str>,
    host_enforcement: HostEnforcement,
) -> Result<TeamTaskItem, String> {
    caller.require_resolved()?;
    let enforced_host = if matches!(host_enforcement, HostEnforcement::Enforce) {
        let host = caller_host
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| "team task create requires a known host session".to_string())?;
        Some(host)
    } else {
        None
    };
    validate_task_text(&args.subject, &args.description)?;
    let write_scopes = normalize_write_scopes(args.write_scopes.unwrap_or_default())?;
    let blocked_by = args.blocked_by.unwrap_or_default();
    if let Some(host) = enforced_host {
        ensure_dependencies_in_caller_host(&blocked_by, host)?;
    }

    let _team_reg = crate::agent::orchestration_registry::active_team_registry();

    let mut lock = _team_reg.tasks();
    let map = lock.get_or_insert_with(HashMap::new);

    let active = map.values().filter(|task| task.status != "deleted").count();
    if active >= MAX_TEAM_TASKS {
        return Err(format!("Team task limit {MAX_TEAM_TASKS} reached"));
    }

    let task_id = format!("task-{}", Uuid::new_v4());
    validate_dependencies(map, &task_id, &blocked_by)?;
    if has_dependency_cycle(map, &task_id, &blocked_by) {
        return Err("task dependencies must not form a cycle".to_string());
    }
    let task = TeamTaskItem {
        task_id: task_id.clone(),
        subject: args.subject,
        description: args.description,
        status: "pending".to_string(),
        owner: None,
        revision: 1,
        write_scopes,
        blocked_by,
        created_at_ms: now_unix_ms(),
    };
    map.insert(task_id, task.clone());
    drop(lock);
    if let Some(host) = enforced_host {
        set_team_task_host_session(&task.task_id, host);
    }
    bump_team_activity();

    Ok(task)
}

/// 任务级 `write_scopes` 的**重叠告警**（advisory，不拦写）。
///
/// 决策见 ADR `2026-12-09-task-write-scope-advisory`：任务级写域是协调元数据，**不是**硬边界
/// —— 它从不参与 claim 校验、也不参与工具级实时拦截。真正强制写边界的是派生时传的
/// `write_scopes`（`spawn_teammate` / `subagent`）。本函数只回答「这个任务的预期写域与看板上
/// 其它在办任务是否重叠」，供调用方提示，**返回告警文本而非错误**。
///
/// 只与仍在办（`pending` / `in_progress`）的任务比较：已完成/已删除的任务不再是并发写风险，
/// 拿它们告警只会制造噪声。重叠判定走 `pony_tools::write_scope_match::write_scopes_overlap`，
/// 与硬边界同源。
///
/// `exclude_task_id` 用于任务编辑时排除自身；创建时传 `None`（新任务尚未入表）。
///
/// 库层入口（全看板范围）；按宿主会话隔离的调用方请走
/// [`task_write_scope_overlap_warnings_for_session`]。
pub fn task_write_scope_overlap_warnings(
    scopes: &[String],
    exclude_task_id: Option<&str>,
) -> Vec<String> {
    task_write_scope_overlap_warnings_inner(scopes, exclude_task_id, None, OverlapScope::AllTasks)
}

/// 按宿主会话隔离的任务级 `write_scopes` 重叠告警（只与同宿主的在办任务比较，不泄露他会话任务）。
///
/// 当 `host_session_id` 为 `None` 或空白时返回空列表（fail-closed，避免跨会话暴露他会话 `task_id` / `subject`）。
pub fn task_write_scope_overlap_warnings_for_session(
    scopes: &[String],
    exclude_task_id: Option<&str>,
    host_session_id: Option<&str>,
) -> Vec<String> {
    let Some(host) = host_session_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return Vec::new();
    };
    task_write_scope_overlap_warnings_inner(
        scopes,
        exclude_task_id,
        Some(host),
        OverlapScope::HostOnly,
    )
}

fn task_write_scope_overlap_warnings_inner(
    scopes: &[String],
    exclude_task_id: Option<&str>,
    host_session_id: Option<&str>,
    overlap_scope: OverlapScope,
) -> Vec<String> {
    if scopes.is_empty() {
        return Vec::new();
    }
    // 锁序：先取归属表再释放，绝不与 `tasks` 锁嵌套。
    let owned_task_ids: Option<HashSet<String>> = match (host_session_id, overlap_scope) {
        (Some(host), _) => {
            let _team_reg = crate::agent::orchestration_registry::active_team_registry();
            let host_lock = _team_reg.team_task_host_sessions();
            let ids = if let Some(map) = host_lock.as_ref() {
                map.iter()
                    .filter(|(_, owner)| owner.as_str() == host)
                    .map(|(task_id, _)| task_id.clone())
                    .collect()
            } else {
                HashSet::new()
            };
            Some(ids)
        }
        (None, OverlapScope::AllTasks) => None,
        (None, OverlapScope::HostOnly) => return Vec::new(),
    };
    let _team_reg = crate::agent::orchestration_registry::active_team_registry();
    let lock = _team_reg.tasks();
    let Some(map) = lock.as_ref() else {
        return Vec::new();
    };
    let mut warnings: Vec<String> = map
        .values()
        .filter(|task| task.status == "pending" || task.status == "in_progress")
        .filter(|task| Some(task.task_id.as_str()) != exclude_task_id)
        .filter(|task| {
            owned_task_ids
                .as_ref()
                .is_none_or(|ids| ids.contains(&task.task_id))
        })
        .filter(|task| {
            pony_tools::write_scope_match::write_scopes_overlap(scopes, &task.write_scopes)
        })
        .map(|task| {
            format!(
                "write scopes {:?} overlap with task `{}` ({}) — advisory only, not enforced",
                scopes, task.task_id, task.subject
            )
        })
        .collect();
    // 稳定排序，避免 HashMap 迭代序让告警顺序每次不同。
    warnings.sort();
    warnings
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "保持既有公开 API 签名，供 JSON/serde 入口与现有调用方直接传值"
)]
pub fn team_task_get(args: TeamTaskGetArgs) -> Result<TeamTaskItem, String> {
    let _team_reg = crate::agent::orchestration_registry::active_team_registry();
    let lock = _team_reg.tasks();
    let map = lock.as_ref().ok_or_else(|| "No tasks exist".to_string())?;
    let task = map
        .get(&args.task_id)
        .ok_or_else(|| format!("Task not found: {}", args.task_id))?;
    Ok(task.clone())
}

fn ensure_task_in_caller_host(task_id: &str, caller_host: &str) -> Result<(), String> {
    let owned = crate::agent::orchestration_registry::active_team_registry()
        .team_task_host_sessions()
        .as_ref()
        .and_then(|map| map.get(task_id))
        .is_some_and(|owner| owner == caller_host);
    if owned {
        Ok(())
    } else {
        // 与 `team_task_get_for_session` 同口径：不区分「无归属」与「属他会话」，避免存在性泄露。
        Err(format!("Task not found: {task_id}"))
    }
}

pub fn team_task_update(args: TeamTaskUpdateArgs) -> Result<TeamTaskItem, String> {
    team_task_update_as(args, &TeamCaller::lead())
}

/// 以显式调用者身份执行 CAS 任务流转（库层入口，无宿主上下文）。
pub fn team_task_update_as(
    args: TeamTaskUpdateArgs,
    caller: &TeamCaller,
) -> Result<TeamTaskItem, String> {
    team_task_update_inner(args, caller, None, HostEnforcement::Unchecked)
}

/// 带宿主会话归属校验的任务流转入口（**模型可见与桌面端必须走这一支**）。
///
/// - 校验放在 CAS revision 校验之前，防止未授权方探测 revision；
/// - `Reassign` 目标成员（非 `lead`）亦必须归属当前宿主会话，禁止跨会话改派。
pub fn team_task_update_as_for_host(
    args: TeamTaskUpdateArgs,
    caller: &TeamCaller,
    caller_host: Option<&str>,
) -> Result<TeamTaskItem, String> {
    team_task_update_inner(args, caller, caller_host, HostEnforcement::Enforce)
}

fn team_task_update_inner(
    args: TeamTaskUpdateArgs,
    caller: &TeamCaller,
    caller_host: Option<&str>,
    host_enforcement: HostEnforcement,
) -> Result<TeamTaskItem, String> {
    // 授权必须**先于** CAS revision 校验：否则未授权调用者能靠错误文本区分
    // 「revision 不匹配」与「无权限」（信息泄露，且 fail-closed 不彻底）。
    caller.require_resolved()?;
    if matches!(host_enforcement, HostEnforcement::Enforce) {
        let host = caller_host
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| "team task update requires a known host session".to_string())?;
        ensure_task_in_caller_host(&args.task_id, host)?;
        if matches!(args.action, TeamTaskAction::Reassign) {
            if let Some(new_owner) = args.owner.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
                if normalize_target(new_owner) != LEAD_TARGET {
                    ensure_target_in_caller_host(Some(host), new_owner)?;
                }
            }
        }
        if matches!(args.action, TeamTaskAction::SetDependencies) {
            if let Some(deps) = args.blocked_by.as_deref() {
                ensure_dependencies_in_caller_host(deps, host)?;
            }
        }
    }
    let _team_reg = crate::agent::orchestration_registry::active_team_registry();
    let mut lock = _team_reg.tasks();
    let map = lock.as_mut().ok_or_else(|| "No tasks exist".to_string())?;
    let snapshot = map
        .get(&args.task_id)
        .ok_or_else(|| "Task not found".to_string())?
        .clone();

    if snapshot.revision != args.expected_revision {
        return Err(format!(
            "CAS revision mismatch: expected {}, got {}",
            args.expected_revision, snapshot.revision
        ));
    }
    if snapshot.status == "deleted" {
        return Err(format!("Task {} is deleted", snapshot.task_id));
    }

    let mut next = snapshot.clone();
    apply_team_task_action(map, &snapshot, &mut next, args, caller)?;

    next.revision = snapshot.revision + 1;
    map.insert(next.task_id.clone(), next.clone());
    drop(lock);
    bump_team_activity();
    Ok(next)
}

fn apply_team_task_action(
    map: &HashMap<String, TeamTaskItem>,
    snapshot: &TeamTaskItem,
    next: &mut TeamTaskItem,
    args: TeamTaskUpdateArgs,
    caller: &TeamCaller,
) -> Result<(), String> {
    match args.action {
        TeamTaskAction::Claim => apply_task_claim(map, snapshot, next, args.owner, caller),
        TeamTaskAction::Complete => {
            authorize_task(caller, snapshot)?;
            if snapshot.status != "in_progress" {
                return Err(format!(
                    "only an in-progress task can complete (task {} is {})",
                    snapshot.task_id, snapshot.status
                ));
            }
            next.status = "completed".to_string();
            Ok(())
        }
        TeamTaskAction::Release => {
            authorize_task(caller, snapshot)?;
            if snapshot.status != "in_progress" {
                return Err(format!(
                    "only an in-progress task can be released (task {} is {})",
                    snapshot.task_id, snapshot.status
                ));
            }
            next.status = "pending".to_string();
            next.owner = None;
            Ok(())
        }
        TeamTaskAction::Delete => {
            authorize_task(caller, snapshot)?;
            let dependent = map.values().find(|task| {
                task.status != "deleted"
                    && task.task_id != snapshot.task_id
                    && task.blocked_by.iter().any(|dep| dep == &snapshot.task_id)
            });
            if let Some(dependent) = dependent {
                return Err(format!(
                    "task `{}` still blocks `{}`",
                    snapshot.task_id, dependent.task_id
                ));
            }
            next.status = "deleted".to_string();
            Ok(())
        }
        TeamTaskAction::Edit => apply_task_edit(snapshot, next, args, caller),
        TeamTaskAction::SetDependencies => {
            authorize_task(caller, snapshot)?;
            let deps = args
                .blocked_by
                .ok_or_else(|| "set_dependencies requires blocked_by".to_string())?;
            validate_dependencies(map, &snapshot.task_id, &deps)?;
            if has_dependency_cycle(map, &snapshot.task_id, &deps) {
                return Err("task dependencies must not form a cycle".to_string());
            }
            next.blocked_by = deps;
            Ok(())
        }
        TeamTaskAction::Reopen => {
            // 仅 Lead：回退他人已交付的工作会绕过验收，属编排权而非执行权。
            if !caller.is_lead {
                return Err("only the Team Lead can reopen a completed task".to_string());
            }
            if snapshot.status != "completed" {
                return Err(format!(
                    "only a completed task can be reopened (task {} is {})",
                    snapshot.task_id, snapshot.status
                ));
            }
            // 回到 `pending` 且清空 owner：任务须被重新认领，而不是继续挂在原生产者名下
            // （否则 reopen 后没人能 claim，等于没回退）。
            next.status = "pending".to_string();
            next.owner = None;
            Ok(())
        }
        TeamTaskAction::Reassign => apply_task_reassign(snapshot, next, args.owner.as_deref(), caller),
    }
}

fn apply_task_claim(
    map: &HashMap<String, TeamTaskItem>,
    snapshot: &TeamTaskItem,
    next: &mut TeamTaskItem,
    requested_owner: Option<String>,
    caller: &TeamCaller,
) -> Result<(), String> {
    if snapshot.status != "pending" {
        return Err(format!(
            "only a pending task can be claimed (task {} is {})",
            snapshot.task_id, snapshot.status
        ));
    }
    if let Some(owner) = snapshot.owner.as_deref() {
        if owner != caller.name && !caller.is_lead {
            return Err(format!("task `{}` is owned by `{owner}`", snapshot.task_id));
        }
    }
    let normalized_owner = match requested_owner {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("claim owner must not be empty".to_string());
            }
            Some(trimmed.to_string())
        }
        None => None,
    };
    if let Some(requested) = normalized_owner.as_deref() {
        if !caller.is_lead && requested != caller.name {
            return Err("a teammate can only claim a task for itself".to_string());
        }
    }
    if !task_ready(map, snapshot) {
        return Err(format!(
            "task `{}` is blocked by unfinished dependencies",
            snapshot.task_id
        ));
    }
    next.status = "in_progress".to_string();
    next.owner = Some(if caller.is_lead {
        normalized_owner.unwrap_or_else(|| caller.name.clone())
    } else {
        caller.name.clone()
    });
    Ok(())
}

fn apply_task_edit(
    snapshot: &TeamTaskItem,
    next: &mut TeamTaskItem,
    args: TeamTaskUpdateArgs,
    caller: &TeamCaller,
) -> Result<(), String> {
    authorize_task(caller, snapshot)?;
    if args.subject.is_none() && args.description.is_none() && args.write_scopes.is_none() {
        return Err("task edit requires subject, description, or write_scopes".to_string());
    }
    if let Some(subject) = args.subject {
        next.subject = subject;
    }
    if let Some(description) = args.description {
        next.description = description;
    }
    if let Some(scopes) = args.write_scopes {
        next.write_scopes = normalize_write_scopes(scopes)?;
    }
    validate_task_text(&next.subject, &next.description)
}

fn apply_task_reassign(
    snapshot: &TeamTaskItem,
    next: &mut TeamTaskItem,
    requested_owner: Option<&str>,
    caller: &TeamCaller,
) -> Result<(), String> {
    // 仅 Lead：改派等于替别人交出任务，属编排权。
    if !caller.is_lead {
        return Err("only the Team Lead can reassign a task".to_string());
    }
    if snapshot.status != "in_progress" {
        return Err(format!(
            "only an in-progress task can be reassigned (task {} is {})",
            snapshot.task_id, snapshot.status
        ));
    }
    let new_owner = requested_owner
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| "reassign requires owner".to_string())?;
    // 目标必须是已登记成员，避免把任务挂到不存在的名字上（owner 卡死的另一种形态）。
    if !map_is_registered_member(new_owner) {
        return Err(format!(
            "reassign target `{new_owner}` is not a registered team member"
        ));
    }
    next.owner = Some(new_owner.to_string());
    Ok(())
}

/// 判定 `name` 是否为已登记的团队成员（含伪成员 `lead`）。
///
/// `reassign` 用它拒绝把任务挂到不存在的名字上——那会让任务进入另一种「owner 卡死」：
/// 名字不在名册里，任何人都无法通过 `claim` 的 `owner` 校验接手。
fn map_is_registered_member(name: &str) -> bool {
    let name = name.trim();
    if name.is_empty() {
        return false;
    }
    if name == LEAD_TARGET {
        return true;
    }
    crate::agent::orchestration_registry::active_team_registry()
        .teammates()
        .as_ref()
        .is_some_and(|members| members.contains_key(&normalize_target(name)))
}

pub fn team_task_list() -> Result<TeamTaskListResult, String> {
    let _team_reg = crate::agent::orchestration_registry::active_team_registry();
    let lock = _team_reg.tasks();
    // D3 修复：软删除（delete ⇒ status="deleted"）任务不得再出现在看板 ——
    // TUI 投影对未知状态一律降级 Pending，泄漏的 deleted 任务会伪装成待办
    //（2026-11-08 live 实证：两条已删除探针任务仍列在 /tasks）。
    let mut tasks: Vec<TeamTaskItem> = if let Some(ref map) = *lock {
        map.values()
            .filter(|task| task.status != "deleted")
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    // 生成次序：created_at_ms 升序，同毫秒以 task_id 作次级键，保证确定性。
    tasks.sort_by(|a, b| {
        a.created_at_ms
            .cmp(&b.created_at_ms)
            .then_with(|| a.task_id.cmp(&b.task_id))
    });
    Ok(TeamTaskListResult { tasks })
}
