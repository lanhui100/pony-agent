//! 队列结构化日志与 Goal 自动续轮驱动器。

use std::sync::Arc;

use pony_agent_core::agent::control_plane::HostControlPlane;

use crate::tui::{
    ChatMessage, GoalRoundCancelToken, MessageRole, GoalRoundLoopLease, GoalRoundLoopLeaseRegistry, QueueFeedbackChannel,
    StartTurnStreamCommand, TuiState, TurnInput, UiEvent, goal_rounds_must_yield_to_pending_requests, now_epoch_ms, tui_goal_from_goal,
};

use super::turn_sink::{CurrentTurnIdGuard, CurrentTurnIdRegistry, TuiTurnSink, TuiTurnSinkGuard};

/// C16：队列/派发路径的结构化运行日志（复用 `otel::log` 既有 JSON 通道，不另造轮子）。
///
/// 通道语义（照抄既有实现，勿在调用点重写）：单行 JSON → stdout + 注入的落盘文件
/// （512KiB 轮转 / 写入失败降级 / 输出前统一脱敏）；`trace_id` 传 `None` 时由
/// `otel::log` 回落到当前活跃 turn 的真实 trace_id。
/// 结构化字段：`event`（事件名）、`session_id`、`turn_id`，外加调用方给定的 `extras`。
/// C22+C23：把一条队列反馈落到其主通道，并统一写一份 `queue_notice`。
///
/// - `SystemMessage`（C4/C6）：**流式期不 push System 消息** —— 那会打断流式 assistant 气泡的
///   `messages.last()` 不变量（把正文拆行）；改由 `queue_notice` 经常驻指标行渲染。非流式期
///   额外 push 一条 System 消息保留历史留痕。
/// - `StatusText`（C2）：写 `status_text`（stopping 期间不覆盖「正在安全收口」提示）。
pub(crate) fn apply_queue_feedback(state: &mut TuiState, channel: QueueFeedbackChannel, receipt: String) {
    state.queue_notice = Some((receipt.clone(), std::time::Instant::now()));
    match channel {
        QueueFeedbackChannel::SystemMessage => {
            if !state.is_streaming {
                state.messages.push(ChatMessage {
                    role: MessageRole::System,
                    content: receipt.clone(),
                    timestamp_ms: now_epoch_ms(),
                });
            }
        }
        QueueFeedbackChannel::StatusText => {
            if state.stopping_turn_id.is_none() {
                state.status_text.clone_from(&receipt);
            }
        }
    }
    state.set_status_notice(receipt);
}

pub(crate) fn tui_queue_log(
    level: &str,
    event: &str,
    state: &TuiState,
    extras: &[(&str, serde_json::Value)],
) {
    let turn_id = state
        .streaming_turn_id
        .clone()
        .or_else(|| state.stopping_turn_id.clone());
    let mut fields: Vec<(&str, serde_json::Value)> = vec![
        ("event", serde_json::json!(event)),
        ("session_id", serde_json::json!(state.session_id.as_str())),
        ("turn_id", serde_json::json!(turn_id)),
        ("streaming", serde_json::json!(state.is_streaming)),
    ];
    fields.extend(extras.iter().cloned());
    let mut sink: Vec<u8> = Vec::new();
    pony_agent_core::agent::otel::log::log_json_with_extras(
        level,
        event,
        None,
        &fields,
        &mut sink,
    );
}

/// 契约 F-G3（ADR 0092）：会话内是否仍有**待作答**的 Ask / 审批请求。
///
/// 有未作答宿主请求时，goal 自动续轮必须让位：续轮会立刻开新 turn，而新 turn 入口会把仍
/// 等待作答的提问判为过期（面板上屏「该提问已失效」），模型只能重复提问。
pub fn session_has_pending_host_requests(
    control_plane: &HostControlPlane,
    session_id: &str,
) -> bool {
    let asks = control_plane.list_pending_asks(Some(session_id));
    let approvals = control_plane.list_pending_approvals(session_id);
    goal_rounds_must_yield_to_pending_requests(
        asks.as_array().map_or(0, Vec::len),
        approvals.as_array().map_or(0, Vec::len),
    )
}

/// PA-172 §8 B5：待作答宿主请求的**分量计数** `(asks, approvals)`。
///
/// 让位判定仍是 [`goal_rounds_must_yield_to_pending_requests`]（真值不变）；本函数只为
/// `goal_rounds_yield_pending_requests` 日志提供 `pending_requests` 字段（原先让位是静默 break）。
pub fn session_pending_host_request_count(
    control_plane: &HostControlPlane,
    session_id: &str,
) -> (usize, usize) {
    let asks = control_plane.list_pending_asks(Some(session_id));
    let approvals = control_plane.list_pending_approvals(session_id);
    (
        asks.as_array().map_or(0, Vec::len),
        approvals.as_array().map_or(0, Vec::len),
    )
}

/// O1-B（2026-11-27）：宿主作答（Ask / 审批）之后**重入** goal 自动续轮。
///
/// 为什么必须有它：本仓把「人类输入」建模成 turn 终态（`WaitingHost` ⇒ `suspended` ⇒ 循环退出），
/// 于是 Ask/审批与 goal 续轮在同一维度上互斥。作答后的那次 run-bound 单步跑完若没人把循环重新
/// 拉起来，目标就永久停在 `active + Armed`，而 UI 仍显示「进行中」（审核报告 P0-1）。
///
/// 判定口径（单一 gate，与循环内同源）：
/// - `Completed` ⇒ 继续推进（先确认该会话仍有 Armed 目标、且**没有**新的待作答请求）；
/// - `Suspended` ⇒ 链式挂起（作答后又撞审批/提问）：**Pause**，可见原因 `TurnSuspended`，
///   等人继续作答（下一轮作答会再次走到本函数）；
/// - 其余 ⇒ 按 gate 的停止原因可见上报（绝不静默）。
///
/// 注意：这里**不**重置取消令牌（用户按过 Esc 就该停），由 `goal_round_gate` 的 `cancelled` 判据兜住。
#[expect(clippy::too_many_arguments, reason = "目标续轮桥接参数历史签名")]
pub(crate) fn resume_goal_rounds_after_host_answer(
    outcome: &pony_agent_core::agent::control_plane::TurnStreamOutcome,
    turn_control_plane: &Arc<HostControlPlane>,
    sink: &Arc<TuiTurnSink>,
    turn_input: &TurnInput,
    session_id: &str,
    cancel: &GoalRoundCancelToken,
    current_turn: &CurrentTurnIdRegistry,
    loop_lease: &GoalRoundLoopLeaseRegistry,
) {
    use pony_agent_core::agent::control_plane::TurnStreamOutcome;
    use pony_agent_core::agent::goal::{
        active_goal_for_session, goal_round_outcome_gate, GoalRoundGateDecision,
        GoalRoundStepOutcome, GoalRoundStopReason,
    };

    let step = match outcome {
        TurnStreamOutcome::Completed => GoalRoundStepOutcome::Completed,
        TurnStreamOutcome::Failed { .. } => GoalRoundStepOutcome::Failed,
        TurnStreamOutcome::Suspended => GoalRoundStepOutcome::Suspended,
        TurnStreamOutcome::Cancelled => GoalRoundStepOutcome::Cancelled,
        TurnStreamOutcome::Unknown => GoalRoundStepOutcome::Unclassified,
    };

    // 无 Armed 目标 ⇒ 作答只服务了这一轮，没有可续的目标（不冒充「续轮已停止」）。
    let Some(goal) = active_goal_for_session(session_id) else {
        return;
    };

    match goal_round_outcome_gate(step) {
        GoalRoundGateDecision::Continue => {
            let _ = run_goal_rounds(
                turn_control_plane,
                sink,
                turn_input,
                session_id,
                cancel,
                current_turn,
                loop_lease,
            );
        }
        GoalRoundGateDecision::Pause => {
            // 链式挂起：目标仍 Armed，下一轮作答会再次重入；此处只把「暂停」讲清楚。
            report_goal_rounds_stopped(
                sink,
                session_id,
                GoalRoundStopReason::TurnSuspended,
                0,
                goal.rounds_started,
                goal.max_goal_rounds,
            );
        }
        GoalRoundGateDecision::Stop(reason) => {
            report_goal_rounds_stopped(
                sink,
                session_id,
                reason,
                0,
                goal.rounds_started,
                goal.max_goal_rounds,
            );
        }
    }
}

/// 契约 F-G①/F-G3（ADR 0092）+ PA-171 C1/C2：goal 自动续轮主循环。
///
/// 停止判据（判定顺序冻结于 `.dev-team/contract-matrix-pa171.md` §2.3 C1-T3）：
/// - **C1**：同一循环内连续 [`pony_agent_core::agent::goal::MAX_CONSECUTIVE_GOAL_ROUND_FAILURES`]
///   轮以 `failed` 终态结束（一次上游 429 不再被重放成 16 轮）；
/// - **C2**：`rounds_started` 用满 `max_goal_rounds`（且**失败轮不推进预算**）；
/// - 既有 F-G 判据：Esc 取消 / 每线程 8 轮上限（⇒ `AutoContinueBudget`）/ 仍有待作答宿主请求。
///
/// 停止必须**可见**（`UiEvent::GoalRoundsStopped` → 状态行 + 消息区），绝不静默 `break`。
/// 独立成函数，避免继续把 `tui_event_loop` 撑大（规模门禁是只许降不许升的棘轮）。
/// 返回 `needs_streaming_reset`：`true` 表示未产生任何终态事件就退出（调用方若预先置了
/// `is_streaming = true`，须发 `GoalAutoStartAborted` 复位）。
pub(crate) fn run_goal_rounds(
    turn_control_plane: &Arc<HostControlPlane>,
    sink: &Arc<TuiTurnSink>,
    turn_input: &TurnInput,
    session_id: &str,
    cancel: &GoalRoundCancelToken,
    current_turn: &CurrentTurnIdRegistry,
    loop_lease: &GoalRoundLoopLeaseRegistry,
) -> bool {
    use pony_agent_core::agent::goal::{
        advance_goal_round_for_outcome, build_goal_round_message,
        GoalRoundOutcome, GoalRoundStopReason,
    };

    // C1-T2：单循环所有权。抢不到租约 ⇒ 另一个轮次线程正在推进 goal 轮，本线程直接返回
    // （幂等让位，不新增轮次），这正是「16 = 2×8」多循环叠加的正面消除点。
    let Some(_lease) = GoalRoundLoopLease::try_acquire(loop_lease, session_id) else {
        // 不得静默 return（矩阵 G7）：同一会话的另一循环已在推进本轮，本线程让位并**可见上报**。
        let (rounds_started, max_rounds) =
            pony_agent_core::agent::goal::active_goal_for_session(session_id)
                .map_or((0, 0), |goal| (goal.rounds_started, goal.max_goal_rounds));
        report_goal_rounds_stopped(
            sink,
            session_id,
            GoalRoundStopReason::LoopAlreadyOwned,
            0,
            rounds_started,
            max_rounds,
        );
        return true;
    };

    let mut consecutive: u32 = 0;
    // C1：连续失败计数（本循环局部，随循环消亡；旧实现只数「开了几轮」）。
    let mut failures: u32 = 0;
    let mut awaiting_terminal = true;
    loop {
        let Some(active_goal) = pony_agent_core::agent::goal::active_goal_for_session(session_id)
        else {
            // PA-172 §8 B5（遗留 #23）：旧实现是**裸 break** —— 用户只看到横幅停在原轮数，
            // 不知道「为什么不再续轮」。无进行中的目标是一个可见停止原因
            // （additive `NoActiveGoal`，不由 `goal_round_stop_reason` 三值真值表产出）。
            report_goal_rounds_stopped(
                sink,
                session_id,
                GoalRoundStopReason::NoActiveGoal,
                failures,
                0,
                0,
            );
            break;
        };
        // O2（2026-11-27）：轮次边界判定走**唯一** gate（与 core 循环同一函数，不再各写一套）。
        //
        // 顺序与语义（真源 `pony_storage::goal::goal_round_gate`）：有待作答 Ask/审批 ⇒ **Pause**
        // （让位，且不计失败、不烧预算；作答后宿主会重入续轮）→ 连续失败熔断 → 目标预算 →
        // 每线程自动续轮预算。旧实现在这里先手工判让位、再拼两个判据，正是判据漂移的入口。
        let (pending_asks, pending_approvals) =
            session_pending_host_request_count(turn_control_plane, session_id);
        let decision = pony_agent_core::agent::goal::goal_round_gate(
            pony_agent_core::agent::goal::GoalRoundGateInput {
                has_active_goal: true,
                cancelled: cancel.is_cancelled_for(session_id),
                pending_asks,
                pending_approvals,
                consecutive_failures: failures,
                rounds_started: active_goal.rounds_started,
                max_rounds: active_goal.max_goal_rounds,
                consecutive_auto_continues: consecutive,
                max_auto_continues:
                    u32::try_from(pony_agent_core::agent::planner::MAX_CONSECUTIVE_AUTO_CONTINUES).unwrap_or(u32::MAX),
            },
        );
        if decision.is_pause() {
            // PA-172 §8 B5：让位可见原因由 Ask/审批面板承担，但**必须**留结构化日志
            // （矩阵 G5：不得静默跳过）。暂停语义：目标仍 Armed，作答后重入续轮。
            log_goal_rounds_yield_pending_requests(
                session_id,
                pending_asks.saturating_add(pending_approvals),
            );
        }
        if let Some(reason) = decision.stop_reason() {
            report_goal_rounds_stopped(
                sink,
                session_id,
                reason,
                failures,
                active_goal.rounds_started,
                active_goal.max_goal_rounds,
            );
            break;
        }
        // C2-S2：轮次号 = 只读快照派生（`rounds_started + 1`）；预算只在**本轮成功后**推进。
        let round = active_goal.rounds_started.saturating_add(1);
        let msg =
            build_goal_round_message(&active_goal.objective, round, active_goal.max_goal_rounds);
        let next_turn_id = format!("turn-goal-{round}-{}", uuid::Uuid::new_v4());
        // 契约 F-G②：先注册 sink，再回写本轮 turn_id；续轮与首轮同一停止生命周期。
        let _next_turn_sink_guard =
            TuiTurnSinkGuard::new(turn_control_plane, &next_turn_id, Arc::clone(sink));
        let _next_turn_id_guard =
            CurrentTurnIdGuard::new(current_turn, session_id, next_turn_id.clone());
        let mut next_input = turn_input.clone();
        next_input.message = msg;
        next_input.display_message = Some(format!(
            "[goal round {round}] 推进目标：{}",
            active_goal.objective
        ));
        let next_cmd = StartTurnStreamCommand {
            turn_id: next_turn_id,
            input: next_input,
        };
        consecutive += 1;
        awaiting_terminal = true;
        // C1 真值：只拿 `Result` 不够 —— 429 轮是「执行成功 + failed 终态」，
        // 故走检查版入口拿终态归约；`Err` = 该轮已执行过但收口失败（不重跑，按失败轮计）。
        match turn_control_plane.start_turn_stream_checked(sink.as_ref(), next_cmd) {
            Ok(pony_agent_core::agent::control_plane::TurnStreamOutcome::Completed) => {
                awaiting_terminal = false;
                failures = 0;
                // C2：只有成功轮推进 `rounds_started`。
                match advance_goal_round_for_outcome(&active_goal.id, GoalRoundOutcome::Succeeded) {
                    Ok(updated) => {
                        // 投影同步：本轮预算变化立即反映到横幅（终态事件的刷新早于本行）。
                        let _ = sink.tx.send(UiEvent::GoalUpdated {
                            goal: tui_goal_from_goal(&updated),
                            session_id: session_id.to_string(),
                        });
                    }
                    Err(error) => {
                        // 预算推进失败 ⇒ 停（不得让"轮次已跑完但预算没记"静默演变成无限续轮）。
                        pony_agent_core::agent::otel::log::log_json_with_fields(
                            "error",
                            "goal_round_advance_failed",
                            None,
                            &[
                                // PA-172 §8 B6：`stage` 值域封闭（`after_turn` / `planner`）；
                                // 本处属「本轮成功后推进预算」⇒ `after_turn`。
                                ("stage", serde_json::json!("after_turn")),
                                ("session_id", serde_json::json!(session_id)),
                                ("goal_id", serde_json::json!(&active_goal.id)),
                                ("error", serde_json::json!(error)),
                            ],
                        );
                        report_goal_rounds_stopped(
                            sink,
                            session_id,
                            // PA-172 §8 B4（遗留 #9）：落盘失败**不是**「预算用尽」（预算其实没用完），
                            // 旧实现复用 `BudgetExhausted` 文案 ⇒ 用户看到错误的停止原因。
                            GoalRoundStopReason::BudgetPersistFailed,
                            failures,
                            active_goal.rounds_started,
                            active_goal.max_goal_rounds,
                        );
                        break;
                    }
                }
            }
            // C2：失败轮**不推进预算**，只累计连续失败。
            Ok(pony_agent_core::agent::control_plane::TurnStreamOutcome::Failed { .. }) => {
                awaiting_terminal = false;
                failures = failures.saturating_add(1);
            }
            // 取消 / 挂起 / 无可采终态：本轮不成功 ⇒ 停止续轮（不烧预算、不计失败），
            // 并把自己作为**同一个停止上报路径**（状态行 + 消息区 + 结构化日志），不留静默 break。
            Ok(outcome) => {
                if !matches!(
                    outcome,
                    pony_agent_core::agent::control_plane::TurnStreamOutcome::Unknown
                ) {
                    awaiting_terminal = false;
                }
                report_goal_rounds_stopped(
                    sink,
                    session_id,
                    goal_round_stop_reason_for_outcome(&outcome),
                    failures,
                    active_goal.rounds_started,
                    active_goal.max_goal_rounds,
                );
                break;
            }
            // 该轮已执行过但收口失败（无可用终态）：对齐契约矩阵 §2.3 C1-T3 的 `Err(_) => break`
            // ——立即停止新增 goal 轮，**不计连续失败**（无终态依据不冒充失败轮）、不烧预算。
            Err(error) => {
                log_and_report_goal_round_error(sink, session_id, &active_goal.id, failures, active_goal.rounds_started, active_goal.max_goal_rounds, &error);
                break;
            }
        }
    }
    awaiting_terminal
}

// PA-172 §7.1（遗留 #7/#12）：`GoalRoundLoopLease` / `GoalRoundLoopLeaseRegistry` 与
// `new_goal_round_loop_lease_registry` 已抽入库模块 `agent::goal_lease`（文件顶部 `use`），
// 本处不再保留本地定义（旧 doc 首句「`Arc<AtomicBool>` 的 compare-exchange」为陈旧注释）。

/// PA-171 C1/C2：把续轮停止原因回写 TUI（状态行 + 消息区），**不得静默 break**。
///
/// 所有停止原因都回写（含 Esc 取消）：`visible_line()` 的「用户取消」措辞比既有
/// 「已停止」更具体，且 `TuiState::goal_rounds_stopped` 需要结构化留痕（C1-T4）。
fn log_and_report_goal_round_error(
    sink: &TuiTurnSink,
    session_id: &str,
    goal_id: &str,
    failures: u32,
    rounds_started: u32,
    max_goal_rounds: u32,
    error: &str,
) {
    pony_agent_core::agent::otel::log::log_json_with_fields(
        "warn",
        "goal_round_turn_failed",
        None,
        &[
            ("session_id", serde_json::json!(session_id)),
            ("goal_id", serde_json::json!(goal_id)),
            ("error", serde_json::json!(error)),
        ],
    );
    report_goal_rounds_stopped(
        sink,
        session_id,
        pony_agent_core::agent::goal::GoalRoundStopReason::TurnUnclassified,
        failures,
        rounds_started,
        max_goal_rounds,
    );
}

pub(crate) fn report_goal_rounds_stopped(
    sink: &TuiTurnSink,
    session_id: &str,
    reason: pony_agent_core::agent::goal::GoalRoundStopReason,
    consecutive_failures: u32,
    rounds_started: u32,
    max_rounds: u32,
) {
    log_goal_rounds_stopped(
        session_id,
        reason.code(),
        consecutive_failures,
        rounds_started,
        max_rounds,
    );
    let status_line = reason.visible_line();
    let _ = sink.tx.send(UiEvent::GoalRoundsStopped {
        reason,
        status_line,
        // B1：带上本循环所属会话 ⇒ 事件循环可判别跨会话上报（只记日志，不污染当前会话 UI）。
        session_id: Some(session_id.to_string()),
    });
}

/// PA-171 C1：把「本轮不成功但无停止原因枚举」的终态归约为可见停止原因。
///
/// `Cancelled` ⇒ 既有 `Cancelled` 文案；`Suspended` ⇒ 挂起（等待用户）；其余（`Unknown`，
/// 以及调用方已单独处理的 `Completed`/`Failed`）⇒ `TurnUnclassified`（不知道成没成）。
pub(crate) fn goal_round_stop_reason_for_outcome(
    outcome: &pony_agent_core::agent::control_plane::TurnStreamOutcome,
) -> pony_agent_core::agent::goal::GoalRoundStopReason {
    // O2（2026-11-27）：终态 → 停止原因的映射**不再**是本文件自造的第六份真值表，统一走
    // `goal::goal_round_outcome_gate`（与 core 循环、首轮门同一函数）。
    //
    // 语义差别只有一处：旧实现把 `Completed` 映射成 `TurnUnclassified`（因为该分支只会在
    // 「已确认不是成功收口」时被调用）；新映射对 `Completed` 返回 `Continue`（无停止原因），
    // 故这里显式保留 `TurnUnclassified` 兜底——调用方只在**非成功**路径上使用本函数。
    use pony_agent_core::agent::goal::{
        goal_round_outcome_gate, GoalRoundGateDecision, GoalRoundStepOutcome, GoalRoundStopReason,
    };
    let step = match outcome {
        pony_agent_core::agent::control_plane::TurnStreamOutcome::Cancelled => {
            GoalRoundStepOutcome::Cancelled
        }
        pony_agent_core::agent::control_plane::TurnStreamOutcome::Suspended => {
            GoalRoundStepOutcome::Suspended
        }
        pony_agent_core::agent::control_plane::TurnStreamOutcome::Failed { .. }
        | pony_agent_core::agent::control_plane::TurnStreamOutcome::Unknown
        | pony_agent_core::agent::control_plane::TurnStreamOutcome::Completed => {
            GoalRoundStepOutcome::Unclassified
        }
    };
    match goal_round_outcome_gate(step) {
        GoalRoundGateDecision::Stop(reason) => reason,
        // `Pause`（Suspended）在本调用方的契约里读作「续轮让位」的可见原因 ⇒ `TurnSuspended`。
        GoalRoundGateDecision::Pause => GoalRoundStopReason::TurnSuspended,
        GoalRoundGateDecision::Continue => GoalRoundStopReason::TurnUnclassified,
    }
}

// PA-171 C1/C2 的 `goal_round_stop_reason_tag` 已删除：日志 `reason` 字段的唯一来源
// 收敛到 `GoalRoundStopReason::code()`（core 层枚举），本文件不再保留第二份字符串表
// ——两份表并存正是「日志 tag 与枚举漂移」的根因（一处改文案、一处忘改，审计面静默错配）。

/// PA-171（NFR wave68_logging_events）：续轮停止的**唯一结构化出口**。
///
/// 字段逐字按 `.dev-team/nfr-baseline-wave68.json` → `wave68_logging_events[goal_rounds_stopped]`：
/// `trace_id`（由 `log_json_with_fields` 自动补齐并保证键存在）/ `session_id` / `reason` /
/// `consecutive_failures` / `rounds_started` / `max_rounds`。禁止退回裸 `eprintln`。
pub(crate) fn log_goal_rounds_stopped(
    session_id: &str,
    reason: &str,
    consecutive_failures: u32,
    rounds_started: u32,
    max_rounds: u32,
) {
    pony_agent_core::agent::otel::log::log_json_with_fields(
        "info",
        "goal_rounds_stopped",
        None,
        &[
            ("session_id", serde_json::json!(session_id)),
            ("reason", serde_json::json!(reason)),
            ("consecutive_failures", serde_json::json!(consecutive_failures)),
            ("rounds_started", serde_json::json!(rounds_started)),
            ("max_rounds", serde_json::json!(max_rounds)),
        ],
    );
}

/// PA-172 §8 B5（遗留 #23）：续轮为待作答宿主请求**让位**的结构化日志。
///
/// 让位语义本身不变（不新增停止变体；用户可见原因由既有 Ask/审批面板承担），但原先该
/// `break` 是静默的 ⇒ 补一条可审计留痕。字段：`session_id` / `pending_requests`（Ask + 审批总数）。
pub(crate) fn log_goal_rounds_yield_pending_requests(session_id: &str, pending_requests: usize) {
    pony_agent_core::agent::otel::log::log_json_with_fields(
        "info",
        "goal_rounds_yield_pending_requests",
        None,
        &[
            ("session_id", serde_json::json!(session_id)),
            ("pending_requests", serde_json::json!(pending_requests)),
        ],
    );
}
