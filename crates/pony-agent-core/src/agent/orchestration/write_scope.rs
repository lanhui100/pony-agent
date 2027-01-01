//! 队友并发写域隔离与失败重放策略辅助模块。
//!
//! 职责单一地收口：
//! - 写域/允许工具表的归一化读写（统一走 `normalize_target`，消除混合大小写鬼键）；
//! - 共享工作区同宿主活跃/本轮重叠队友写域计算（`peer_write_scopes_for_session`）；
//! - 队友驱动失败重放白名单（仅对执行前可重试错误放行，后置校验或确定性拒绝 fail-closed）。

use std::collections::{BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use super::{
    ensure_target_in_caller_host, is_driving, normalize_optional_allowed_tools, normalize_target,
    now_unix_ms, tasks, teammate_host_session, teammate_target_for_session, TeamCaller,
    TeammateStatus, LEAD_TARGET,
};

pub(super) fn set_teammate_write_scopes(target: &str, scopes: Option<Vec<String>>) {
    let target = normalize_target(target);
    if target.is_empty() {
        return;
    }
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let mut g = team_reg.teammate_write_scopes();
    let m = g.get_or_insert_with(HashMap::new);
    if let Some(l) = scopes {
        m.insert(target, l);
    } else {
        m.remove(&target);
    }
}

pub(super) fn teammate_write_scopes(target: &str) -> Option<Vec<String>> {
    let target = normalize_target(target);
    if target.is_empty() {
        return None;
    }
    crate::agent::orchestration_registry::active_team_registry()
        .teammate_write_scopes()
        .as_ref()
        .and_then(|m| m.get(&target).cloned())
}

pub(super) fn set_teammate_allowed_tools(target: &str, tools: Option<Vec<String>>) {
    let target = normalize_target(target);
    if target.is_empty() {
        return;
    }
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let mut g = team_reg.teammate_allowed_tools();
    let m = g.get_or_insert_with(HashMap::new);
    if let Some(l) = tools {
        m.insert(target, l);
    } else {
        m.remove(&target);
    }
}

/// P2-5：登记/清除 teammate 的独立 worktree 声明（`None` = 清除，回落共享工作区）。
pub(super) fn set_teammate_use_worktree(target: &str, use_worktree: Option<bool>) {
    let target = normalize_target(target);
    if target.is_empty() {
        return;
    }
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let mut g = team_reg.teammate_use_worktree();
    let m = g.get_or_insert_with(HashMap::new);
    if let Some(flag) = use_worktree {
        m.insert(target, flag);
    } else {
        m.remove(&target);
    }
}

/// P2-5：读取 teammate 的独立 worktree 声明（缺条目 = `false`，共享工作区）。
pub(super) fn teammate_use_worktree(target: &str) -> bool {
    let target = normalize_target(target);
    if target.is_empty() {
        return false;
    }
    crate::agent::orchestration_registry::active_team_registry()
        .teammate_use_worktree()
        .as_ref()
        .and_then(|m| m.get(&target).copied())
        .unwrap_or(false)
}

pub(super) fn teammate_allowed_tools(target: &str) -> Option<Vec<String>> {
    let target = normalize_target(target);
    if target.is_empty() {
        return None;
    }
    crate::agent::orchestration_registry::active_team_registry()
        .teammate_allowed_tools()
        .as_ref()
        .and_then(|m| m.get(&target).cloned())
}

pub(super) fn set_teammate_parent_policy(
    target: &str,
    policy: Option<pony_protocol::execution_policy::ExecutionPolicy>,
) {
    let target = normalize_target(target);
    if target.is_empty() {
        return;
    }
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let mut g = team_reg.teammate_parent_policies();
    let m = g.get_or_insert_with(HashMap::new);
    if let Some(p) = policy {
        m.insert(target, p);
    } else {
        m.remove(&target);
    }
}

pub(super) fn teammate_parent_policy(
    target: &str,
) -> Option<pony_protocol::execution_policy::ExecutionPolicy> {
    let target = normalize_target(target);
    if target.is_empty() {
        return None;
    }
    crate::agent::orchestration_registry::active_team_registry()
        .teammate_parent_policies()
        .as_ref()
        .and_then(|m| m.get(&target).cloned())
}

/// 记录 teammate 的最新活跃时间戳（毫秒），供 `peer_write_scopes_for_session` 判定与某轮是否重叠。
pub(super) fn touch_teammate_activity(target: &str) {
    let target = normalize_target(target);
    if target.is_empty() || target == LEAD_TARGET {
        return;
    }
    let now = now_unix_ms();
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let mut g = team_reg.teammate_last_active_ms();
    g.get_or_insert_with(HashMap::new).insert(target, now);
}

fn teammate_last_active_ms(target: &str) -> Option<u64> {
    let target = normalize_target(target);
    crate::agent::orchestration_registry::active_team_registry()
        .teammate_last_active_ms()
        .as_ref()
        .and_then(|m| m.get(&target).copied())
}

fn teammate_is_running(target: &str) -> bool {
    crate::agent::orchestration_registry::active_team_registry()
        .teammates()
        .as_ref()
        .and_then(|m| m.get(target))
        .is_some_and(|member| member.status == TeammateStatus::Running)
}

/// 返回与当前队友子会话同宿主且在本轮时间窗内有并发重叠的其它队友写域白名单。
///
/// 约束（安全边界）：
/// 1. **对称宿主隔离**：`teammate_host_session(&target) == self_host`——无宿主的队友绝不吸收带宿主队友的写域；
/// 2. **并发活性窗过滤**：仅包含仍在驱动/运行，或在本轮开始（`turn_started_at_ms`）之后仍有过活动的队友；
///    早已结束/失败/中断的队友写域立即失效，防止后置 git diff 检查被永久放宽。
pub(crate) fn peer_write_scopes_for_session(
    session_id: &str,
    turn_started_at_ms: u64,
) -> Vec<String> {
    let Some(self_target) = teammate_target_for_session(session_id) else {
        return Vec::new();
    };
    let self_host = teammate_host_session(&self_target);
    let entries: Vec<(String, Vec<String>)> = {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let g = team_reg.teammate_write_scopes();
        g.as_ref()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default()
    };
    let mut peers = BTreeSet::new();
    for (target, scopes) in entries {
        if target == self_target || target == LEAD_TARGET {
            continue;
        }
        if teammate_host_session(&target) != self_host {
            continue;
        }
        let overlaps_turn = is_driving(&target)
            || teammate_is_running(&target)
            || teammate_last_active_ms(&target).is_some_and(|ts| ts >= turn_started_at_ms);
        if !overlaps_turn {
            continue;
        }
        peers.extend(scopes);
    }
    peers.into_iter().collect()
}

/// 解析子智能体的时间预算（人类可读 `timeout` 优先，兼容毫秒 `timeout_ms`；两者同传非零时 fail-closed）。
pub(super) fn resolve_delegated_timeout_ms(
    timeout: Option<&str>,
    timeout_ms: Option<u64>,
) -> Result<u64, String> {
    let trimmed_timeout = timeout.map(str::trim).filter(|s| !s.is_empty());
    match (trimmed_timeout, timeout_ms) {
        (Some(_), Some(ms)) if ms > 0 => Err(
            "invalid_arguments: 不能同时传入 `timeout` 与非零 `timeout_ms`，请择一指定时间预算"
                .to_string(),
        ),
        (Some(raw), _) => {
            let secs = pony_protocol::execution_policy::parse_human_duration_secs(raw)
                .map_err(|err| format!("invalid_arguments: 无效的 timeout `{raw}`：{err}"))?;
            Ok(secs.saturating_mul(1_000))
        }
        (None, Some(ms)) => Ok(ms),
        (None, None) => Ok(0),
    }
}

/// 将队友声明的 `timeout` 锚定并单调收紧进父策略，使队友跨轮共享同一截止线且不超过父会话剩余时间。
pub(super) fn apply_teammate_timeout_to_policy(
    parent_policy: Option<pony_protocol::execution_policy::ExecutionPolicy>,
    timeout: Option<&str>,
) -> Result<Option<pony_protocol::execution_policy::ExecutionPolicy>, String> {
    let Some(raw) = timeout.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(parent_policy);
    };
    let secs = pony_protocol::execution_policy::parse_human_duration_secs(raw)
        .map_err(|err| format!("invalid_arguments: 无效的 timeout `{raw}`：{err}"))?;
    let now = now_unix_ms();
    let time_budget = pony_protocol::execution_policy::ExecutionBudget {
        timeout_secs: Some(secs),
        deadline_unix_ms: Some(now.saturating_add(secs.saturating_mul(1_000))),
        ..pony_protocol::execution_policy::ExecutionBudget::default()
    };
    let updated = match parent_policy {
        Some(mut p) => {
            p.budget = p
                .budget
                .with_anchored_deadline(now)
                .narrow(&time_budget)
                .clamp_timeout_to_deadline(now);
            p
        }
        None => pony_protocol::execution_policy::ExecutionPolicy {
            budget: time_budget,
            ..pony_protocol::execution_policy::ExecutionPolicy::interactive_default()
        },
    };
    Ok(Some(updated))
}

/// 仅对执行前瞬时排队类错误保留 `requeue_messages`（fail-closed 白名单）。
///
/// `subagent_timeout`、`subagent_cancelled`、`write_scope_violation`、panic、策略拒绝等
/// 一律禁止把已消费消息插回队首重放。
pub(super) fn should_requeue_on_drive_error(err: &str) -> bool {
    let t = err.trim();
    t.starts_with("subagent_busy") || t.starts_with("subagent_queue_full")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateTeammateScopeArgs {
    pub target: String,
    #[serde(default)]
    pub write_scopes: Option<Vec<String>>,
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateTeammateScopeResult {
    pub target: String,
    pub updated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_scopes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
}

/// 仅限 Team Lead 调用：动态更新已派生队友的 `write_scopes` / `allowed_tools`（B1797337463915）。
///
/// - 省略字段（`None`）保持不变；`Some(vec![])` 显式清空（`write_scopes: Some([])` = 只读）；
/// - 校验前置（fail-fast）：任一字段非法时直接返回错误，不改动既有 `write_scopes` 或 `allowed_tools`；
/// - 更新写入 `active_team_registry()` 后，该队友下一次 `run_drive_turn` 即时生效，无需重建会话。
pub fn update_teammate_scope_as(
    args: UpdateTeammateScopeArgs,
    caller: &TeamCaller,
) -> Result<UpdateTeammateScopeResult, String> {
    update_teammate_scope_as_for_host(args, caller, None)
}

pub fn update_teammate_scope_as_for_host(
    args: UpdateTeammateScopeArgs,
    caller: &TeamCaller,
    caller_host: Option<&str>,
) -> Result<UpdateTeammateScopeResult, String> {
    caller.require_resolved()?;
    if !caller.is_lead {
        return Err(format!(
            "update_teammate_scope requires the Team Lead; caller `{}` is a teammate",
            caller.name
        ));
    }
    if args.write_scopes.is_none() && args.allowed_tools.is_none() {
        return Err(
            "update_teammate_scope requires at least one of `write_scopes` or `allowed_tools`"
                .to_string(),
        );
    }
    let target = normalize_target(&args.target);
    if target.is_empty() {
        return Err("target must not be empty".to_string());
    }
    if target == LEAD_TARGET {
        return Err("cannot update scope for `lead`".to_string());
    }

    // 先验证队友存在（短持锁并立即释放，避免与写域/宿主表嵌套加锁）。
    let exists = {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let lock = team_reg.teammates();
        lock.as_ref().is_some_and(|map| map.contains_key(&target))
    };
    if !exists {
        return Err(format!("teammate `{target}` does not exist"));
    }

    // 跨会话归属门：只要调用方或目标任一方绑定了宿主会话，就必须严格一致（fail-closed）；
    // 仅当双方均未绑定宿主会话（单会话/无宿主单测直调 `update_teammate_scope_as`）时豁免归属校验。
    let has_caller_host = caller_host.map(str::trim).is_some_and(|id| !id.is_empty());
    let has_target_host = teammate_host_session(&target).is_some();
    if has_caller_host || has_target_host {
        ensure_target_in_caller_host(caller_host, &target)?;
    }

    // Fail-fast 校验：先校验全部待更新字段，再一次性写入，避免半更新污染原状态。
    let validated_write_scopes = match args.write_scopes {
        Some(raw) => Some(tasks::normalize_write_scopes(raw)?),
        None => None,
    };
    let validated_allowed_tools = normalize_optional_allowed_tools(args.allowed_tools);

    if let Some(scopes) = validated_write_scopes {
        set_teammate_write_scopes(&target, Some(scopes));
    }
    if let Some(tools) = validated_allowed_tools {
        // 显式传空数组（或全空白归一化后为空）表示清除自定义工具白名单限制、恢复队友默认工具集
        // （调用 `set_teammate_allowed_tools(..., None)` 删条目，避免落成 `SessionToolPolicy.allowed_tools = Some([])` 全禁）。
        if tools.is_empty() {
            set_teammate_allowed_tools(&target, None);
        } else {
            set_teammate_allowed_tools(&target, Some(tools));
        }
    }

    let effective_write_scopes = teammate_write_scopes(&target);
    let effective_allowed_tools = teammate_allowed_tools(&target);
    tracing::info!(
        target: "pony_core",
        teammate = %target,
        write_scopes = ?effective_write_scopes,
        allowed_tools = ?effective_allowed_tools,
        "[team] updated teammate scope"
    );
    Ok(UpdateTeammateScopeResult {
        target,
        updated: true,
        write_scopes: effective_write_scopes,
        allowed_tools: effective_allowed_tools,
    })
}

#[cfg(test)]
mod time_budget_delegation_tests {
    use super::*;
    use pony_protocol::execution_policy::{ExecutionBudget, ExecutionPolicy};

    #[test]
    fn resolve_delegated_timeout_ms_supports_human_duration_and_rejects_conflict() {
        assert_eq!(resolve_delegated_timeout_ms(None, None).unwrap(), 0);
        assert_eq!(resolve_delegated_timeout_ms(None, Some(0)).unwrap(), 0);
        assert_eq!(
            resolve_delegated_timeout_ms(None, Some(45_000)).unwrap(),
            45_000
        );
        assert_eq!(
            resolve_delegated_timeout_ms(Some("5m"), None).unwrap(),
            300_000
        );
        assert_eq!(
            resolve_delegated_timeout_ms(Some("1h30m"), Some(0)).unwrap(),
            5_400_000
        );
        assert!(resolve_delegated_timeout_ms(Some("5m"), Some(60_000)).is_err());
        assert!(resolve_delegated_timeout_ms(Some("0s"), None).is_err());
        assert!(resolve_delegated_timeout_ms(Some("31d"), None).is_err());
    }

    #[test]
    fn apply_teammate_timeout_narrows_parent_deadline_monotonically() {
        let now = now_unix_ms();
        let parent = ExecutionPolicy {
            budget: ExecutionBudget {
                timeout_secs: Some(300),
                deadline_unix_ms: Some(now.saturating_add(120_000)), // 2m remaining
                ..ExecutionBudget::default()
            },
            ..ExecutionPolicy::interactive_default()
        };

        // Teammate asking for 10m must stay capped at parent's remaining 2m deadline.
        let narrowed = apply_teammate_timeout_to_policy(Some(parent.clone()), Some("10m"))
            .unwrap()
            .expect("policy");
        assert_eq!(narrowed.budget.deadline_unix_ms, parent.budget.deadline_unix_ms);
        assert!(narrowed.budget.timeout_secs.unwrap() <= 120);

        // Teammate asking for 30s narrows tighter than parent's 2m remaining.
        let tighter = apply_teammate_timeout_to_policy(Some(parent), Some("30s"))
            .unwrap()
            .expect("policy");
        assert!(tighter.budget.timeout_secs.unwrap() <= 30);

        // Teammate with no parent policy gets its own anchored deadline.
        let standalone = apply_teammate_timeout_to_policy(None, Some("15m"))
            .unwrap()
            .expect("policy");
        assert_eq!(standalone.budget.timeout_secs, Some(900));
        assert!(standalone.budget.deadline_unix_ms.is_some());
    }
}
