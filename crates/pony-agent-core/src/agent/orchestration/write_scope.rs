//! 队友并发写域隔离与失败重放策略辅助模块。
//!
//! 职责单一地收口：
//! - 写域/允许工具表的归一化读写（统一走 `normalize_target`，消除混合大小写鬼键）；
//! - 共享工作区同宿主活跃/本轮重叠队友写域计算（`peer_write_scopes_for_session`）；
//! - 队友驱动失败重放白名单（仅对执行前可重试错误放行，后置校验或确定性拒绝 fail-closed）。

use std::collections::{BTreeSet, HashMap};

use super::{
    is_driving, normalize_target, now_unix_ms, teammate_host_session, teammate_target_for_session,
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
