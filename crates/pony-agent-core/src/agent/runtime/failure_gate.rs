//! Tiered same-tool consecutive failure gate (P1-3 evolution).
//!
//! Replaces abrupt hard-kill on exploratory misses with a 3-tier escalation:
//! 1. **Error taxonomy**: separates `Exempt` (`non_zero_exit`), `Exploratory`
//!    (recoverable path/search/edit misses), and `Blocking` (fail-safe default).
//! 2. **Tier 1 soft advisory `<system-reminder>`**: injected into the trailing
//!    `ToolResult` at the batch boundary (JSON-safe, zero prompt-cache prefix
//!    mutation) before hitting the cap.
//! 3. **Tier 3 cap behavior**:
//!    - `Blocking` streaks hard-fail (`turn:failed`) at `effective_limit`
//!      (default 4 in Standard, 12 in Minimal, or explicit override).
//!    - Pure `Exploratory` streaks get a `2x` cap (8 Standard / 16 Minimal unless
//!      explicitly overridden), emit a final warning `<system-reminder>` at cap,
//!      and if the model still invokes the same failing tool on the next hop,
//!      trigger graceful no-tools `ToolRecovery` finalization instead of dropping
//!      turn context with `turn:failed`.

use pony_protocol::harness_mode::HarnessMode;
use pony_protocol::tool_contract::{ToolCall, ToolResult};

use super::convergence_reminder::attach_reminder_to_last_result_with_key;
use super::limits::{
    same_tool_failure_limit_details, MAX_ALLOWED_CONSECUTIVE_SAME_TOOL_FAILURES,
};
use super::stream_support::ConsecutiveFailureTracker;
use super::DispatchContext;

/// Telemetry fallback reason recorded when an exploratory same-tool streak
/// converges via graceful no-tools `ToolRecovery`.
pub(super) const SAME_TOOL_EXPLORATORY_RECOVERY_FALLBACK_REASON: &str =
    "same_tool_exploratory_recovery";

const FAILURE_GATE_REMINDER_JSON_KEY: &str = "failureGateReminder";

/// Ordered severity lattice for Gate 2 (`Exempt < Exploratory < Blocking`).
///
/// Within a batch or streak, higher severity always dominates so a blocking
/// failure can never be masked by exploratory misses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum FailureSeverity {
    Exempt,
    Exploratory,
    Blocking,
}

/// Effective mode of the current same-tool failure streak.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum StreakMode {
    #[default]
    PureExploratory,
    Blocking,
}

/// Classify a tool error code into the Gate 2 severity lattice.
///
/// Fail-safe default is [`FailureSeverity::Blocking`]: only explicitly
/// allowlisted exploratory codes are treated as recoverable misses.
pub(super) fn classify_failure_code(code: &str) -> FailureSeverity {
    match code {
        "non_zero_exit" => FailureSeverity::Exempt,
        "invalid_path"
        | "not_found"
        | "file_not_found"
        | "path_not_found"
        | "no_match"
        | "cas_conflict"
        | "fs_not_observed"
        | "not_a_file"
        | "not_a_directory"
        | "file_too_large"
        | "binary_file"
        | "command_not_found" => FailureSeverity::Exploratory,
        _ => FailureSeverity::Blocking,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SameToolFailureLimits {
    pub(super) effective_limit: usize,
    pub(super) soft_threshold: Option<usize>,
}

/// Resolve Gate 2 effective cap and Tier 1 soft reminder threshold.
///
/// Precedence:
/// 1. Explicit env/test override (`PONY_AGENT_MAX_CONSECUTIVE_SAME_TOOL_FAILURES`
///    or `SameToolFailureOverrideGuard`) is honored verbatim (no `2x` exploratory
///    multiplier and no minimal-mode floor).
/// 2. Otherwise, pure exploratory streaks receive `2x` the base limit (clamped to
///    `MAX_ALLOWED_CONSECUTIVE_SAME_TOOL_FAILURES`, yielding 8 in Standard and
///    16 in Minimal).
pub(super) fn resolve_same_tool_failure_limits(
    governed_context: Option<&DispatchContext>,
    session_id: Option<&str>,
    explicit_harness_mode: Option<HarnessMode>,
    streak_mode: StreakMode,
) -> SameToolFailureLimits {
    let (base_limit, has_explicit_override) =
        same_tool_failure_limit_details(governed_context, session_id, explicit_harness_mode);
    let effective_limit = if has_explicit_override || streak_mode == StreakMode::Blocking {
        base_limit
    } else {
        base_limit
            .saturating_mul(2)
            .min(MAX_ALLOWED_CONSECUTIVE_SAME_TOOL_FAILURES)
    };
    let soft_threshold = compute_soft_threshold(effective_limit, streak_mode);
    SameToolFailureLimits {
        effective_limit,
        soft_threshold,
    }
}

pub(super) fn compute_soft_threshold(
    effective_limit: usize,
    streak_mode: StreakMode,
) -> Option<usize> {
    if effective_limit <= 1 {
        None
    } else if effective_limit == 2 {
        Some(1)
    } else if streak_mode == StreakMode::PureExploratory && effective_limit >= 6 {
        Some(3)
    } else {
        Some(effective_limit.saturating_sub(1))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum BatchGateOutcome {
    Continue,
    HardFail { tool_name: String, limit: usize },
}

/// Settle the finished batch in `tracker` and apply Gate 2 batch-boundary policy:
/// - Blocking streak at cap -> [`BatchGateOutcome::HardFail`]
/// - Pure exploratory streak at cap -> inject Tier 3 final `<system-reminder>`
///   into trailing `ToolResult` (giving the model one chance to pivot or answer)
/// - Streak at `soft_threshold` -> inject Tier 1 gentle `<system-reminder>`
pub(super) fn apply_batch_failure_gate(
    tracker: &mut ConsecutiveFailureTracker,
    executed_calls: &[ToolCall],
    executed_results: &mut [ToolResult],
    governed_context: Option<&DispatchContext>,
    session_id: Option<&str>,
    explicit_harness_mode: Option<HarnessMode>,
) -> BatchGateOutcome {
    tracker.finish_batch();
    let count = tracker.same_tool_count();
    if count == 0 {
        return BatchGateOutcome::Continue;
    }

    let streak_mode = tracker.streak_mode();
    let limits = resolve_same_tool_failure_limits(
        governed_context,
        session_id,
        explicit_harness_mode,
        streak_mode,
    );
    let failing_tool = tracker
        .same_tool_name()
        .or_else(|| executed_calls.last().map(|c| c.name.as_str()))
        .unwrap_or("unknown");

    if streak_mode == StreakMode::Blocking && count >= limits.effective_limit {
        return BatchGateOutcome::HardFail {
            tool_name: failing_tool.to_string(),
            limit: limits.effective_limit,
        };
    }

    if executed_results.is_empty() {
        return BatchGateOutcome::Continue;
    }

    let last_code = tracker.last_error_code().unwrap_or("error");
    if streak_mode == StreakMode::PureExploratory && count >= limits.effective_limit {
        let reminder = build_final_exploratory_reminder(
            failing_tool,
            count,
            limits.effective_limit,
            last_code,
        );
        attach_reminder_to_last_result_with_key(
            executed_results,
            FAILURE_GATE_REMINDER_JSON_KEY,
            &reminder,
        );
    } else if limits.soft_threshold == Some(count) {
        let reminder = build_soft_advisory_reminder(
            failing_tool,
            count,
            limits.effective_limit,
            last_code,
            streak_mode,
        );
        attach_reminder_to_last_result_with_key(
            executed_results,
            FAILURE_GATE_REMINDER_JSON_KEY,
            &reminder,
        );
    }

    BatchGateOutcome::Continue
}

#[derive(Clone, Debug)]
pub(super) struct ExploratoryRecoveryMatch {
    pub(super) blocked_call: ToolCall,
    pub(super) reason: String,
}

/// Post-followup Option 2 intercept: when a pure exploratory streak has reached
/// its cap and the LLM's `next_tool_calls` STILL invokes the same failing tool
/// (anywhere in the batch), return the matched call and recovery reason so the
/// runtime invokes graceful no-tools `ToolRecovery` instead of looping.
pub(super) fn match_exploratory_recovery_trigger(
    tracker: &ConsecutiveFailureTracker,
    next_tool_calls: &[ToolCall],
    governed_context: Option<&DispatchContext>,
    session_id: Option<&str>,
    explicit_harness_mode: Option<HarnessMode>,
) -> Option<ExploratoryRecoveryMatch> {
    if tracker.streak_mode() != StreakMode::PureExploratory {
        return None;
    }
    let failing_tool = tracker.same_tool_name()?;
    let limits = resolve_same_tool_failure_limits(
        governed_context,
        session_id,
        explicit_harness_mode,
        StreakMode::PureExploratory,
    );
    let count = tracker.same_tool_count();
    if count < limits.effective_limit {
        return None;
    }
    let blocked_call = next_tool_calls
        .iter()
        .find(|call| call.name == failing_tool)?
        .clone();
    let reason = build_same_tool_exploratory_recovery_reason(
        failing_tool,
        count,
        limits.effective_limit,
        tracker.last_error_code(),
    );
    Some(ExploratoryRecoveryMatch {
        blocked_call,
        reason,
    })
}

fn build_soft_advisory_reminder(
    tool_name: &str,
    count: usize,
    limit: usize,
    last_code: &str,
    streak_mode: StreakMode,
) -> String {
    match streak_mode {
        StreakMode::PureExploratory => format!(
            "<system-reminder>\n\
[Repeated Tool Failure Advisory] `{tool_name}` has failed across {count} consecutive batches \
(latest error: `{last_code}`; exploratory cap: {limit}). Pause and switch strategy instead of \
guessing further—for example, inspect directory/git state (`List`, `Glob`, `Run`) to verify \
paths or targets, or report your verified findings if the target does not exist.\n\
</system-reminder>"
        ),
        StreakMode::Blocking => format!(
            "<system-reminder>\n\
[Repeated Tool Failure Warning] `{tool_name}` has hit blocking failures across {count} \
consecutive batches (latest error: `{last_code}`; hard limit: {limit}). One more consecutive \
failure on `{tool_name}` will stop this turn. Verify preconditions, switch to a different tool, \
or explain the blocker to the user.\n\
</system-reminder>"
        ),
    }
}

fn build_final_exploratory_reminder(
    tool_name: &str,
    count: usize,
    limit: usize,
    last_code: &str,
) -> String {
    format!(
        "<system-reminder>\n\
[Exploratory Tool Failure Cap Reached] `{tool_name}` has failed across {count}/{limit} \
consecutive batches (latest error: `{last_code}`). Do NOT call `{tool_name}` again next: \
either pivot to a different tool to verify workspace state, or synthesize your final answer \
from the verified evidence you already have. Calling `{tool_name}` again will end tool \
execution and force a final summary.\n\
</system-reminder>"
    )
}

fn build_same_tool_exploratory_recovery_reason(
    tool_name: &str,
    count: usize,
    limit: usize,
    last_code: Option<&str>,
) -> String {
    let code_note = last_code.unwrap_or("exploratory_error");
    format!(
        "工具 `{tool_name}` 已连续 {count} 批出现探索类失败（上限 {limit}，最近错误 `{code_note}`），\
且在收到提醒后仍继续调用 `{tool_name}`；已停止继续调用工具，请基于已有核实证据直接向用户总结当前状态与结论。"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_failure_code_separates_exempt_exploratory_and_blocking() {
        assert_eq!(classify_failure_code("non_zero_exit"), FailureSeverity::Exempt);
        for code in [
            "invalid_path",
            "not_found",
            "file_not_found",
            "path_not_found",
            "no_match",
            "cas_conflict",
            "fs_not_observed",
            "not_a_file",
            "not_a_directory",
            "file_too_large",
            "binary_file",
            "command_not_found",
        ] {
            assert_eq!(
                classify_failure_code(code),
                FailureSeverity::Exploratory,
                "expected exploratory for {code}"
            );
        }
        for code in [
            "permission_denied",
            "sandbox_denied",
            "sandbox_unavailable",
            "timeout",
            "invalid_arguments",
            "invalid_job_id",
            "http_error",
            "unknown_future_code",
        ] {
            assert_eq!(
                classify_failure_code(code),
                FailureSeverity::Blocking,
                "expected blocking for {code}"
            );
        }
        assert!(FailureSeverity::Exempt < FailureSeverity::Exploratory);
        assert!(FailureSeverity::Exploratory < FailureSeverity::Blocking);
    }

    #[test]
    fn compute_soft_threshold_handles_small_and_exploratory_limits() {
        assert_eq!(compute_soft_threshold(1, StreakMode::PureExploratory), None);
        assert_eq!(compute_soft_threshold(1, StreakMode::Blocking), None);
        assert_eq!(compute_soft_threshold(2, StreakMode::PureExploratory), Some(1));
        assert_eq!(compute_soft_threshold(2, StreakMode::Blocking), Some(1));
        assert_eq!(compute_soft_threshold(4, StreakMode::Blocking), Some(3));
        assert_eq!(compute_soft_threshold(4, StreakMode::PureExploratory), Some(3));
        assert_eq!(compute_soft_threshold(5, StreakMode::PureExploratory), Some(4));
        assert_eq!(compute_soft_threshold(6, StreakMode::PureExploratory), Some(3));
        assert_eq!(compute_soft_threshold(8, StreakMode::PureExploratory), Some(3));
        assert_eq!(compute_soft_threshold(16, StreakMode::PureExploratory), Some(3));
    }
}
