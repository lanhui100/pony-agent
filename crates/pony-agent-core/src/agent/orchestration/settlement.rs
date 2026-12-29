use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{bump_team_activity, teammate_target_for_session, QueuedMessage, LEAD_TARGET};

/// 结算通知的发起角色：显式区分后台子智能体与团队队友。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettlementActorKind {
    Subagent,
    Teammate,
    Job,
}

/// 后台子智能体/队友结算通知（供父会话自动唤醒或 `drain_inbox` 回读）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentSettlementNotice {
    pub parent_session_id: String,
    pub subagent_id: String,
    pub description: String,
    /// `completed` / `waiting_approval` / `timeout` / `cancelled` / `failed`
    pub stop_reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub settled_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_kind: Option<SettlementActorKind>,
}

pub(super) const MAX_SUBAGENT_SETTLEMENTS_PER_SESSION: usize = 64;
pub(super) const SUBAGENT_OUTPUT_PREVIEW_MAX_CHARS: usize = 2_400;
const SUBAGENT_ERROR_PREVIEW_MAX_CHARS: usize = 400;
const SUBAGENT_DESC_MAX_CHARS: usize = 120;
const SUBAGENT_SETTLEMENT_BATCH_MAX_CHARS: usize = 12_000;
const TIMELINE_DESC_MAX_CHARS: usize = 28;

pub(super) fn truncate_preview(text: &str, max_chars: usize) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let count = trimmed.chars().count();
    if count <= max_chars {
        Some(trimmed.to_string())
    } else {
        let mut s: String = trimmed.chars().take(max_chars).collect();
        s.push('…');
        Some(s)
    }
}

/// 截断队友/子智能体结算输出摘要，超长时附带显式截断字符计数与 `drain_inbox` 完整读取提示，
/// 避免调用方误以为已收到全文或被迫二次唤醒队友重发。
pub(super) fn truncate_output_preview(text: &str, max_chars: usize) -> Option<String> {
    use std::fmt::Write as _;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let count = trimmed.chars().count();
    if count <= max_chars {
        Some(trimmed.to_string())
    } else {
        let mut s: String = trimmed.chars().take(max_chars).collect();
        let _ = write!(
            s,
            "…（已截断：显示 {max_chars}/{count} 字符，完整正文请通过 drain_inbox 读取）"
        );
        Some(s)
    }
}

pub(super) fn classify_subagent_stop_reason(err: Option<&str>) -> &'static str {
    match err.map(str::trim) {
        Some(e) if e.starts_with("subagent_timeout") => "timeout",
        Some(e) if e.starts_with("subagent_cancelled") => "cancelled",
        _ => "failed",
    }
}

/// 从 `catch_unwind` 的 panic payload 提取诊断文本（兼容 `&str` 与 `String`）。
pub(super) fn extract_panic_message(payload: &(dyn std::any::Any + Send)) -> Option<String> {
    if let Some(s) = payload.downcast_ref::<&str>() {
        truncate_preview(s, 200)
    } else if let Some(s) = payload.downcast_ref::<String>() {
        truncate_preview(s, 200)
    } else {
        None
    }
}

pub(super) fn format_panic_error(prefix: &str, payload: &(dyn std::any::Any + Send)) -> String {
    match extract_panic_message(payload) {
        Some(msg) => format!("{prefix}: {msg}"),
        None => prefix.to_string(),
    }
}

pub(super) fn settlement_actor_kind(notice: &SubagentSettlementNotice) -> SettlementActorKind {
    if let Some(kind) = notice.actor_kind {
        return kind;
    }
    let id = notice.subagent_id.trim();
    let lower = id.to_ascii_lowercase();
    if lower.starts_with("job:") || lower.starts_with("job-") {
        SettlementActorKind::Job
    } else if lower.starts_with("team-")
        || lower.starts_with("teammate-")
        || teammate_target_for_session(id).is_some()
    {
        SettlementActorKind::Teammate
    } else {
        SettlementActorKind::Subagent
    }
}

fn actor_kind_label(kind: SettlementActorKind) -> &'static str {
    match kind {
        SettlementActorKind::Teammate => "队友",
        SettlementActorKind::Subagent => "子智能体",
        SettlementActorKind::Job => "后台作业",
    }
}

fn format_single_settlement_line_with_budget(
    notice: &SubagentSettlementNotice,
    preview_budget: Option<&mut usize>,
) -> String {
    let actor_kind = settlement_actor_kind(notice);
    let kind_label = actor_kind_label(actor_kind);
    let display_id = if actor_kind == SettlementActorKind::Job {
        notice
            .subagent_id
            .strip_prefix("job:")
            .unwrap_or(&notice.subagent_id)
    } else {
        notice.subagent_id.as_str()
    };
    let desc = truncate_preview(&notice.description, SUBAGENT_DESC_MAX_CHARS)
        .unwrap_or_else(|| "未命名任务".to_string());
    let status_label = match notice.stop_reason.as_str() {
        "completed" => "已完成",
        "waiting_approval" => "等待审批",
        "timeout" => "已超时",
        "cancelled" => "已取消",
        _ => "执行失败",
    };
    let mut detail = format!("- [{kind_label}] {display_id}（{desc}）状态：{status_label}");
    if let Some(err) = notice
        .error
        .as_deref()
        .and_then(|e| truncate_preview(e, SUBAGENT_ERROR_PREVIEW_MAX_CHARS))
    {
        use std::fmt::Write;
        let _ = write!(detail, "\n  错误：{err}");
    }
    if actor_kind == SettlementActorKind::Subagent
        && !matches!(notice.stop_reason.as_str(), "completed" | "waiting_approval")
    {
        use std::fmt::Write;
        let _ = write!(
            detail,
            "\n  恢复提示：如需沿用既有进度，可用 fork_from=\"{display_id}\" 派生新子智能体（可切换其他模型接力），或用 resume_subagent_id=\"{display_id}\" 原地继续。"
        );
    }
    if let Some(preview) = notice
        .output_preview
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        use std::fmt::Write;
        if let Some(remaining) = preview_budget {
            let preview_len = preview.chars().count();
            if *remaining == 0 {
                let _ = write!(
                    detail,
                    "\n  输出摘要：（已达本批摘要上限，请按{kind_label} ID 查阅完整输出）"
                );
            } else if preview_len <= *remaining {
                *remaining -= preview_len;
                let _ = write!(detail, "\n  输出摘要：{preview}");
            } else {
                let clipped: String = preview.chars().take(*remaining).collect();
                *remaining = 0;
                let _ = write!(detail, "\n  输出摘要：{clipped}…（已按本批上限截断）");
            }
        } else {
            let _ = write!(detail, "\n  输出摘要：{preview}");
        }
    } else if notice.stop_reason == "completed" {
        detail.push_str("\n  输出摘要：（无文本输出）");
    }
    detail
}

pub(crate) fn format_single_settlement_line(notice: &SubagentSettlementNotice) -> String {
    format_single_settlement_line_with_budget(notice, None)
}

fn timeline_task_label(description: &str) -> String {
    let collapsed = description.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return "后台任务".to_string();
    }
    if collapsed.chars().count() <= TIMELINE_DESC_MAX_CHARS {
        collapsed
    } else {
        let mut s: String = collapsed.chars().take(TIMELINE_DESC_MAX_CHARS).collect();
        s.push('…');
        s
    }
}

/// 面向用户的时间线系统条目文案（TUI 与 Desktop 共用单一真源）：
/// `<状态图标> <子智能体/队友>「名称」<动作>`。
pub fn format_settlement_timeline_label(notices: &[SubagentSettlementNotice]) -> String {
    if notices.is_empty() {
        return String::new();
    }
    if notices.len() == 1 {
        let n = &notices[0];
        let kind = actor_kind_label(settlement_actor_kind(n));
        let name = timeline_task_label(&n.description);
        return match n.stop_reason.as_str() {
            "completed" => format!("✓\u{fe0e} {kind}「{name}」任务完成，已报告 lead"),
            "waiting_approval" => format!("‖ {kind}「{name}」等待你的审批"),
            "timeout" => format!("✘ {kind}「{name}」任务超时，已报告 lead"),
            "cancelled" => format!("○ {kind}「{name}」已取消"),
            _ => format!("✘ {kind}「{name}」任务失败，已报告 lead"),
        };
    }

    let total = notices.len();
    let mut names: Vec<String> = notices
        .iter()
        .take(3)
        .map(|n| timeline_task_label(&n.description))
        .collect();
    if total > 3 {
        if let Some(last) = names.last_mut() {
            last.push_str(" 等");
        }
    }
    let joined = names.join("、");
    let all_tm = notices
        .iter()
        .all(|n| settlement_actor_kind(n) == SettlementActorKind::Teammate);
    let all_sub = notices
        .iter()
        .all(|n| settlement_actor_kind(n) == SettlementActorKind::Subagent);
    let all_job = notices
        .iter()
        .all(|n| settlement_actor_kind(n) == SettlementActorKind::Job);
    let any_job = notices
        .iter()
        .any(|n| settlement_actor_kind(n) == SettlementActorKind::Job);
    let group = if all_tm {
        "名队友"
    } else if all_sub {
        "个子智能体"
    } else if all_job {
        "项后台作业"
    } else if any_job {
        "项后台任务"
    } else {
        "个子智能体/队友"
    };

    let has_err = notices.iter().any(|n| {
        !matches!(
            n.stop_reason.as_str(),
            "completed" | "waiting_approval" | "cancelled"
        )
    });
    let has_appr = notices.iter().any(|n| n.stop_reason == "waiting_approval");
    let all_appr = notices.iter().all(|n| n.stop_reason == "waiting_approval");
    let has_cancel = notices.iter().any(|n| n.stop_reason == "cancelled");
    let all_cancel = notices.iter().all(|n| n.stop_reason == "cancelled");

    if all_cancel {
        format!("○ {total} {group}已取消（{joined}）")
    } else if all_appr {
        format!("‖ {total} {group}等待你的审批（{joined}）")
    } else if has_err && has_appr {
        format!("✘ {total} {group}任务结束（{joined}，含异常及待审批），已报告 lead")
    } else if has_err {
        format!("✘ {total} {group}任务结束（{joined}，含异常），已报告 lead")
    } else if has_appr {
        format!("‖ {total} {group}有进展（{joined}），部分等待你的审批")
    } else if has_cancel {
        format!("✓\u{fe0e} {total} {group}任务结束（{joined}，含已取消），已报告 lead")
    } else {
        format!("✓\u{fe0e} {total} {group}任务完成（{joined}），已报告 lead")
    }
}

/// 判断该批结算通知是否需要自动唤醒空闲的主会话。
///
/// 仅包含「已取消」或「等待审批」时无需自动消耗一轮模型调用。
pub fn settlement_notices_need_lead_wakeup(notices: &[SubagentSettlementNotice]) -> bool {
    notices
        .iter()
        .any(|n| !matches!(n.stop_reason.as_str(), "cancelled" | "waiting_approval"))
}

/// 后台子代理结算通知的**唯一 header 前缀**。
///
/// 生成方（[`format_subagent_settlement_message`]）与手势来源判定
/// （`skill_invocation::MessageSource`）同源引用：结算通知是模型撰写的 `description`
/// 落成的主会话 user 消息，其文本里的 `/name` 绝不能被当成用户手势。
///
/// 真源在 `pony_storage::projection_timeline`（storage 不能反向依赖 core，故 UI 时间线/
/// 桌面投影/标题派生与 core 共用同一常量与 mailbox 剥离判据）；此处 re-export 保持本模块
/// 既有引用面。
pub use pony_storage::projection_timeline::{
    is_settlement_notification_text, settlement_notification_block,
    LEGACY_SETTLEMENT_NOTICE_TEXT, SUBAGENT_SETTLEMENT_BODY_SIGNATURE,
    SUBAGENT_SETTLEMENT_HEADER,
};

/// 将一条或多条子智能体/队友结算通知格式化为父会话可直接消费的通知消息（带合批字符预算上限）。
pub fn format_subagent_settlement_message(notices: &[SubagentSettlementNotice]) -> String {
    let all_tm = !notices.is_empty()
        && notices
            .iter()
            .all(|n| settlement_actor_kind(n) == SettlementActorKind::Teammate);
    let all_job = !notices.is_empty()
        && notices
            .iter()
            .all(|n| settlement_actor_kind(n) == SettlementActorKind::Job);
    let any_tm = notices
        .iter()
        .any(|n| settlement_actor_kind(n) == SettlementActorKind::Teammate);
    let any_job = notices
        .iter()
        .any(|n| settlement_actor_kind(n) == SettlementActorKind::Job);
    let subject = if all_tm {
        "以下队友任务已结束"
    } else if all_job {
        "以下后台作业已结束"
    } else if any_tm || any_job {
        "以下后台子智能体/队友/作业任务已结束"
    } else {
        "以下后台子智能体已结束"
    };
    let mut out = format!("{SUBAGENT_SETTLEMENT_HEADER}\n{subject}，请根据结果继续处理或汇总：\n");
    let mut preview_budget = SUBAGENT_SETTLEMENT_BATCH_MAX_CHARS;
    for notice in notices {
        out.push_str(&format_single_settlement_line_with_budget(
            notice,
            Some(&mut preview_budget),
        ));
        out.push('\n');
    }
    out.trim_end().to_string()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LeadInboxDelivery {
    AlsoEnqueue,
    TimelineOnly,
}

/// 宿主级后台结算就绪推送监听器：接收刚入队的 `parent_session_id`。
///
/// 返回 `true` 保持订阅；返回 `false`（如 TUI 通道已关闭、服务端已停机）时自动注销，避免泄漏。
pub type SettlementSignalListener = std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>;

type SignalListenerEntry = (u64, SettlementSignalListener);

/// 注册后台结算就绪推送监听器（归属当前活跃 `TeamRegistry`，避免多实例跨租户串扰）。
///
/// 返回唯一监听器 ID，供调用方在停机时通过 [`unregister_settlement_signal_listener`] 显式注销。
pub fn register_settlement_signal_listener(listener: SettlementSignalListener) -> u64 {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let mut guard = team_reg.settlement_signal_listeners();
    guard.push((id, listener));
    id
}

/// 按 ID 显式注销后台结算就绪推送监听器，避免无结算事件时已停机服务在注册表中残留闭包。
pub fn unregister_settlement_signal_listener(listener_id: u64) {
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let mut guard = team_reg.settlement_signal_listeners();
    guard.retain(|(id, _)| *id != listener_id);
}

fn notify_settlement_signal_listeners(parent_session_id: &str) {
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    let snapshot: Vec<SignalListenerEntry> = {
        let guard = team_reg.settlement_signal_listeners();
        if guard.is_empty() {
            return;
        }
        guard.clone()
    };
    let mut dead_ids = Vec::new();
    for (id, listener) in snapshot {
        let keep = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            listener(parent_session_id)
        }))
        .unwrap_or(false);
        if !keep {
            dead_ids.push(id);
        }
    }
    if !dead_ids.is_empty() {
        let mut guard = team_reg.settlement_signal_listeners();
        guard.retain(|(id, _)| !dead_ids.contains(id));
    }
}

fn record_settlement_inner(notice: SubagentSettlementNotice, delivery: LeadInboxDelivery) {
    let parent = notice.parent_session_id.trim().to_string();
    if parent.is_empty() {
        return;
    }
    let inbox_line =
        (delivery == LeadInboxDelivery::AlsoEnqueue).then(|| format_single_settlement_line(&notice));
    {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let mut lock = team_reg.subagent_settlements();
        let map = lock.get_or_insert_with(HashMap::new);
        let deque = map.entry(parent.clone()).or_default();
        while deque.len() >= MAX_SUBAGENT_SETTLEMENTS_PER_SESSION {
            deque.pop_front();
        }
        deque.push_back(notice);
    }
    if let Some(content) = inbox_line {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let mut inbox_lock = team_reg.inboxes();
        let inbox_map = inbox_lock.get_or_insert_with(HashMap::new);
        let deque = inbox_map.entry(LEAD_TARGET.to_string()).or_default();
        deque.push_back(QueuedMessage {
            id: format!("subagent-settlement-{}", Uuid::new_v4()),
            content,
            is_steer: false,
        });
    }
    bump_team_activity();
    notify_settlement_signal_listeners(&parent);
}

/// 记录一条后台子智能体结算通知，同步写入父会话唤醒队列、`lead` 收件箱，并触发团队活动边沿。
pub fn record_subagent_settlement(notice: SubagentSettlementNotice) {
    record_settlement_inner(notice, LeadInboxDelivery::AlsoEnqueue);
}

/// 记录一条队友轮次结算通知，仅写入父会话唤醒/时间线队列并触发团队活动边沿
/// （队友回执已由 `send_message(target: "lead", ...)` 单独投递，避免 Lead 收件箱双倍重复）。
pub(super) fn record_teammate_settlement(notice: SubagentSettlementNotice) {
    record_settlement_inner(notice, LeadInboxDelivery::TimelineOnly);
}

/// 取出并清空指定父会话名下尚未消费的全部后台子智能体/队友结算通知。
/// 记录一条后台作业结算通知，仅写入父会话唤醒/时间线队列并触发团队活动边沿（不污染全局 `lead` 收件箱）。
fn record_job_settlement(notice: SubagentSettlementNotice) {
    record_settlement_inner(notice, LeadInboxDelivery::TimelineOnly);
}

/// 检查指定父会话名下是否存在尚未消费的后台子智能体/队友/作业结算通知（不消费队列）。
pub fn has_pending_settlements_for_session(parent_session_id: &str) -> bool {
    ensure_job_settlement_bridge_installed();
    let parent = parent_session_id.trim();
    if parent.is_empty() {
        return false;
    }
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    bind_session_team_registry(parent, &team_reg);
    let lock = team_reg.subagent_settlements();
    lock.as_ref()
        .and_then(|map| map.get(parent))
        .is_some_and(|deque| !deque.is_empty())
}

/// 按宿主会话上下文等待团队成员、运行中子智能体或后台作业的下一次边沿变化（`wait_agent_for_session` 核心实现）。
///
/// 零丢边沿顺序：
/// 1. 前置捕获 `baseline = team_activity_version()`；
/// 2. 若本会话已有未消费 settlement，立即返回（不阻塞、不误报 `no-active-peer`）；
/// 3. 检查活跃队友、运行中子智能体、以及本会话运行中/结算在途的后台作业；
/// 4. 二次检查未消费 settlement（承接步骤 3 刚触发的作业终态转换或并发入队）；
/// 5. 无任何活跃对象则立即返回 `no-active-peer`，否则基于步骤 1 的 `baseline` 阻塞等待边沿。
pub(super) fn wait_agent_for_session_impl(
    args: &super::WaitAgentArgs,
    caller: &super::TeamCaller,
    host_session_id: Option<&str>,
) -> super::WaitAgentResult {
    const DEFAULT_WAIT_MS: u64 = 30_000;
    const MIN_WAIT_MS: u64 = 10_000;
    const MAX_WAIT_MS: u64 = 3_600_000;

    ensure_job_settlement_bridge_installed();
    let normalized_host = host_session_id.map(str::trim).filter(|s| !s.is_empty());
    let baseline = super::team_activity_version();

    let is_lead = caller.name == super::LEAD_TARGET;
    if is_lead && normalized_host.is_some_and(has_pending_settlements_for_session) {
        return super::WaitAgentResult {
            timed_out: false,
            no_progress: None,
        };
    }

    let active_peer_targets: Vec<String> = {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let lock = team_reg.teammates();
        lock.as_ref()
            .map(|map| {
                map.iter()
                    .filter(|(target, member)| {
                        target.as_str() != super::LEAD_TARGET
                            && target.as_str() != caller.name
                            && (member.status == super::TeammateStatus::Running
                                || member.status == super::TeammateStatus::Provisioning)
                    })
                    .map(|(target, _)| target.clone())
                    .collect()
            })
            .unwrap_or_default()
    };
    let has_active_peer = match normalized_host {
        Some(host) => active_peer_targets
            .iter()
            .any(|target| super::teammate_host_session(target).as_deref() == Some(host)),
        None => !active_peer_targets.is_empty(),
    };
    let has_running_subagent = normalized_host.is_some_and(|host| {
        let team_reg = crate::agent::orchestration_registry::active_team_registry();
        let lock = team_reg.subagent_runs();
        lock.as_ref().is_some_and(|runs| {
            runs.iter().any(|run| {
                run.parent_session_id.as_deref() == Some(host) && run.status.is_running()
            })
        })
    });
    let has_running_job = normalized_host.is_some_and(pony_tools::jobs::has_running_jobs_for_session);

    if is_lead && normalized_host.is_some_and(has_pending_settlements_for_session) {
        return super::WaitAgentResult {
            timed_out: false,
            no_progress: None,
        };
    }

    if !has_active_peer && !has_running_subagent && !has_running_job {
        return super::WaitAgentResult {
            timed_out: false,
            no_progress: Some(super::WaitAgentNoProgress {
                reason: "no-active-peer".to_string(),
                message: "No active Team member, subagent, or background job is running."
                    .to_string(),
            }),
        };
    }

    let timeout_ms = args
        .timeout_ms
        .unwrap_or(DEFAULT_WAIT_MS)
        .clamp(MIN_WAIT_MS, MAX_WAIT_MS);
    let resumed = super::wait_for_team_activity(baseline, std::time::Duration::from_millis(timeout_ms));
    super::WaitAgentResult {
        timed_out: !resumed,
        no_progress: None,
    }
}

pub fn drain_subagent_settlements_for_session(
    parent_session_id: &str,
) -> Vec<SubagentSettlementNotice> {
    ensure_job_settlement_bridge_installed();
    let parent = parent_session_id.trim();
    if parent.is_empty() {
        return Vec::new();
    }
    let team_reg = crate::agent::orchestration_registry::active_team_registry();
    bind_session_team_registry(parent, &team_reg);
    let mut lock = team_reg.subagent_settlements();
    let Some(map) = lock.as_mut() else {
        return Vec::new();
    };
    map.remove(parent)
        .map(|deque| deque.into_iter().collect())
        .unwrap_or_default()
}

/// B1797122317934：将 `pony_tools::jobs` 作业终态事件桥接到既有 settlement 通知总线（幂等只注册一次）。
///
/// 作业一旦结束（含非 0 退出），即刻写入父会话的 settlement 队列：
/// - 运行中：由 `turn_steer` 在下一跳拼入工具结果尾部；
/// - 空闲时：由 TUI/Desktop `consume_subagent_settlements` 按策略自动唤醒主会话；
/// - `killed` 映射为 `cancelled`（避免用户主动终止作业再触发额外模型调用）。
static SESSION_TEAM_REGISTRIES: std::sync::OnceLock<
    std::sync::Mutex<
        std::collections::HashMap<
            String,
            std::sync::Weak<crate::agent::orchestration_registry::TeamRegistry>,
        >,
    >,
> = std::sync::OnceLock::new();

/// 将宿主会话 id 弱引用绑定到其所属 `TeamRegistry`，供无线程本地上下文的全局后台作业钩子路由结算。
pub fn bind_session_team_registry(
    session_id: &str,
    registry: &std::sync::Arc<crate::agent::orchestration_registry::TeamRegistry>,
) {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return;
    }
    let map = SESSION_TEAM_REGISTRIES
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.len() > 256 {
        guard.retain(|_, weak| weak.strong_count() > 0);
    }
    guard.insert(trimmed.to_string(), std::sync::Arc::downgrade(registry));
}

fn resolve_session_team_registry(
    session_id: &str,
) -> Option<std::sync::Arc<crate::agent::orchestration_registry::TeamRegistry>> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let map = SESSION_TEAM_REGISTRIES.get()?;
    let mut guard = map.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(reg) = guard.get(trimmed).and_then(std::sync::Weak::upgrade) {
        Some(reg)
    } else {
        guard.remove(trimmed);
        None
    }
}

pub fn ensure_job_settlement_bridge_installed() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        pony_tools::jobs::set_job_settlement_hook(std::sync::Arc::new(|event| {
            let stop_reason = match event.status.as_str() {
                "completed" => "completed",
                "killed" => "cancelled",
                "timeout" => "timeout",
                _ => "failed",
            };
            let error = if stop_reason == "failed" || stop_reason == "timeout" {
                let fallback = if stop_reason == "timeout" {
                    "job timed out"
                } else {
                    "job failed"
                };
                match (event.exit_code, event.stderr_preview.as_deref()) {
                    (Some(code), Some(stderr)) if !stderr.trim().is_empty() => {
                        Some(format!("exit_code={code}: {}", stderr.trim()))
                    }
                    (Some(code), _) => Some(format!("exit_code={code}")),
                    (None, Some(stderr)) if !stderr.trim().is_empty() => {
                        Some(stderr.trim().to_string())
                    }
                    _ => Some(fallback.to_string()),
                }
            } else {
                None
            };
            let owner_sid = event.owner_session_id;
            let notice = SubagentSettlementNotice {
                parent_session_id: owner_sid.clone(),
                subagent_id: format!("job:{}", event.job_id),
                description: event.description,
                stop_reason: stop_reason.to_string(),
                output_preview: event.output_preview,
                error,
                settled_at_ms: event.settled_at_ms,
                actor_kind: Some(SettlementActorKind::Job),
            };
            if let Some(reg) = resolve_session_team_registry(&owner_sid) {
                crate::agent::orchestration_registry::with_team_registry(reg, || {
                    record_job_settlement(notice);
                });
            } else {
                record_job_settlement(notice);
            }
        }));
    });
}

#[cfg(test)]
mod settlement_output_preview_tests {
    use super::{truncate_output_preview, SUBAGENT_OUTPUT_PREVIEW_MAX_CHARS};

    #[test]
    fn output_preview_keeps_medium_report_and_marks_truncation_explicitly() {
        let medium = "a".repeat(1_500);
        assert_eq!(
            truncate_output_preview(&medium, SUBAGENT_OUTPUT_PREVIEW_MAX_CHARS).as_deref(),
            Some(medium.as_str()),
            "1500-char teammate report must fit within raised preview budget without truncation"
        );

        let long = "b".repeat(SUBAGENT_OUTPUT_PREVIEW_MAX_CHARS + 500);
        let truncated =
            truncate_output_preview(&long, SUBAGENT_OUTPUT_PREVIEW_MAX_CHARS).expect("non-empty");
        assert!(
            truncated.contains("已截断：显示"),
            "oversized teammate report must carry explicit truncation notice"
        );
        assert!(
            truncated.contains("drain_inbox"),
            "oversized teammate report must point caller to drain_inbox for full body"
        );
    }
}
