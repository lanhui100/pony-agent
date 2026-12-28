//! Per-turn soft convergence reminder (DeepSeek Harness guard pattern).
//!
//! Philosophy: "loops get broken with reminders, not blocks." When a single turn
//! accumulates many sequential tool hops without converging, inject an advisory
//! `<system-reminder>` onto the trailing `ToolResult` at the step boundary:
//! - Never mutates earlier messages or system prompt (zero prompt-cache prefix impact).
//! - Preserves strict `assistant(tool_use) -> tool(tool_result)` role alternation
//!   across OpenAI Chat Completions, OpenAI Responses API, and Anthropic Messages API.
//! - Never hard-kills legitimate long turns; nudges batching and convergence instead.

use pony_protocol::tool_contract::ToolResult;
use serde_json::{json, Value};
use std::sync::OnceLock;

/// Environment variable overriding the first hop at which a soft convergence reminder fires.
/// Set to `0`, `off`, `false`, or `none` to disable.
pub(super) const CONVERGENCE_REMINDER_START_HOP_ENV: &str =
    "PONY_AGENT_CONVERGENCE_REMINDER_START_HOP";

/// Default hop threshold for the first gentle convergence reminder.
pub(super) const DEFAULT_CONVERGENCE_REMINDER_START_HOP: usize = 16;

/// Interval (in hops) between subsequent escalating convergence reminders.
pub(super) const DEFAULT_CONVERGENCE_REMINDER_INTERVAL: usize = 8;

/// Upper bound for `PONY_AGENT_CONVERGENCE_REMINDER_START_HOP`.
pub(super) const MAX_ALLOWED_CONVERGENCE_REMINDER_START_HOP: usize = 512;

#[cfg(test)]
thread_local! {
    /// `Some(Some(n))` => override start hop to `n`; `Some(None)` => explicitly disable; `None` => use env.
    static START_HOP_OVERRIDE: std::cell::Cell<Option<Option<usize>>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
#[allow(dead_code)]
pub(super) fn set_convergence_reminder_start_hop_override(
    value: Option<Option<usize>>,
) -> Option<Option<usize>> {
    START_HOP_OVERRIDE.with(|slot| slot.replace(value))
}

/// Parse `PONY_AGENT_CONVERGENCE_REMINDER_START_HOP`.
/// - `None` => `Some(16)` (default enabled)
/// - `"0"` / `"off"` / `"false"` / `"none"` (case-insensitive) => `None` (disabled)
/// - `1..=512` => `Some(n)`
/// - Invalid / out-of-range => `Some(16)` (fail-safe default)
pub(super) fn parse_convergence_reminder_start_hop(raw: Option<&str>) -> Option<usize> {
    let Some(raw) = raw else {
        return Some(DEFAULT_CONVERGENCE_REMINDER_START_HOP);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(DEFAULT_CONVERGENCE_REMINDER_START_HOP);
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "0" | "off" | "false" | "none") {
        return None;
    }
    trimmed
        .parse::<usize>()
        .ok()
        .filter(|v| (1..=MAX_ALLOWED_CONVERGENCE_REMINDER_START_HOP).contains(v))
        .or(Some(DEFAULT_CONVERGENCE_REMINDER_START_HOP))
}

pub(super) fn convergence_reminder_start_hop() -> Option<usize> {
    #[cfg(test)]
    {
        if let Some(override_val) = START_HOP_OVERRIDE.with(|slot| slot.get()) {
            return override_val;
        }
    }
    static START_HOP: OnceLock<Option<usize>> = OnceLock::new();
    *START_HOP.get_or_init(|| {
        parse_convergence_reminder_start_hop(
            std::env::var(CONVERGENCE_REMINDER_START_HOP_ENV)
                .ok()
                .as_deref(),
        )
    })
}

/// Tracks per-turn soft convergence reminder cadence without hard-blocking execution.
#[derive(Debug, Clone)]
pub(super) struct ConvergenceReminderTracker {
    next_trigger_hop: Option<usize>,
    interval: usize,
    triggered_count: usize,
}

impl ConvergenceReminderTracker {
    pub(super) fn from_env() -> Self {
        Self::new(
            convergence_reminder_start_hop(),
            DEFAULT_CONVERGENCE_REMINDER_INTERVAL,
        )
    }

    pub(super) fn new(start_hop: Option<usize>, interval: usize) -> Self {
        Self {
            next_trigger_hop: start_hop.filter(|&n| n > 0),
            interval: interval.max(1),
            triggered_count: 0,
        }
    }

    /// Returns a gentle or escalating `<system-reminder>` when `completed_hops` reaches
    /// or crosses `next_trigger_hop`, advancing the next threshold by `interval`.
    pub(super) fn maybe_build_reminder(
        &mut self,
        completed_hops: usize,
        hard_limit: usize,
    ) -> Option<String> {
        let trigger_hop = self.next_trigger_hop?;
        if completed_hops < trigger_hop {
            return None;
        }
        self.triggered_count += 1;
        self.next_trigger_hop = Some(completed_hops.saturating_add(self.interval));
        let remaining = hard_limit.saturating_sub(completed_hops);
        if self.triggered_count == 1 {
            Some(format!(
                "<system-reminder>\n\
[Turn Convergence Check] This turn has executed {completed_hops} tool calls \
(remaining budget: {remaining}). Pause and assess progress:\n\
- Batch independent read-only or remote commands (e.g. combine multiple probes in one shell/SSH call) instead of issuing one small command per hop.\n\
- Prefer structured file tools (`Read`, `Edit`, `Write`, `Grep`, `Glob`) over ad-hoc inline scripts (`python3 -c`) for local inspection or edits.\n\
- If you already have enough verified evidence to answer or complete the task, stop exploring and present your final response now.\n\
</system-reminder>"
            ))
        } else {
            let count = self.triggered_count;
            Some(format!(
                "<system-reminder>\n\
[Turn Convergence Escalation #{count}] This turn has reached {completed_hops} tool calls \
(remaining budget: {remaining}). Avoid open-ended single-step probing or repeating similar commands. \
Consolidate any final necessary verification into at most 1-2 targeted calls, or synthesize your verified findings and conclude the turn now.\n\
</system-reminder>"
            ))
        }
    }

    /// Injects the reminder into the trailing `ToolResult` if triggered.
    /// Does not consume the trigger when `results` is empty.
    pub(super) fn maybe_inject_into_tool_results(
        &mut self,
        results: &mut [ToolResult],
        completed_hops: usize,
        hard_limit: usize,
    ) -> bool {
        if results.is_empty() {
            return false;
        }
        let Some(reminder) = self.maybe_build_reminder(completed_hops, hard_limit) else {
            return false;
        };
        attach_reminder_to_last_result(results, &reminder);
        true
    }
}

fn attach_reminder_to_last_result(results: &mut [ToolResult], reminder: &str) {
    attach_reminder_to_last_result_with_key(results, "convergenceReminder", reminder);
}

pub(super) fn attach_reminder_to_last_result_with_key(
    results: &mut [ToolResult],
    json_key: &str,
    reminder: &str,
) {
    let Some(last) = results.last_mut() else {
        return;
    };
    if let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(&last.output) {
        map.insert(
            json_key.to_string(),
            Value::String(reminder.to_string()),
        );
        match map.get_mut("summary") {
            Some(Value::Object(summary)) => match summary.get_mut("text") {
                Some(Value::String(text)) => {
                    if !text.is_empty() {
                        text.push_str("\n\n");
                    }
                    text.push_str(reminder);
                }
                None => {
                    summary.insert("text".to_string(), Value::String(reminder.to_string()));
                }
                // Preserve non-string `summary.text` untouched; `convergenceReminder` still carries the reminder.
                Some(_) => {}
            },
            None => {
                map.insert("summary".to_string(), json!({ "text": reminder }));
            }
            // Preserve non-object `summary` (e.g. string/null/array) untouched; `convergenceReminder` still carries the reminder.
            Some(_) => {}
        }
        if let Ok(serialized) = serde_json::to_string(&Value::Object(map)) {
            last.output = serialized;
            return;
        }
    }
    if !last.output.is_empty() {
        last.output.push_str("\n\n");
    }
    last.output.push_str(reminder);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_result(output: &str) -> ToolResult {
        ToolResult {
            tool_name: "Run".to_string(),
            status: "ok".to_string(),
            output: output.to_string(),
            duration_ms: 12,
        }
    }

    #[test]
    fn parse_start_hop_defaults_disables_and_clamps() {
        assert_eq!(parse_convergence_reminder_start_hop(None), Some(16));
        assert_eq!(parse_convergence_reminder_start_hop(Some("")), Some(16));
        assert_eq!(parse_convergence_reminder_start_hop(Some("0")), None);
        assert_eq!(parse_convergence_reminder_start_hop(Some("OFF")), None);
        assert_eq!(parse_convergence_reminder_start_hop(Some(" false ")), None);
        assert_eq!(parse_convergence_reminder_start_hop(Some("none")), None);
        assert_eq!(parse_convergence_reminder_start_hop(Some("20")), Some(20));
        assert_eq!(parse_convergence_reminder_start_hop(Some("512")), Some(512));
        // Out of range / invalid falls back to default 16
        assert_eq!(parse_convergence_reminder_start_hop(Some("999")), Some(16));
        assert_eq!(parse_convergence_reminder_start_hop(Some("abc")), Some(16));
    }

    #[test]
    fn tracker_fires_gentle_then_escalates_even_when_batch_skips_exact_threshold() {
        let mut tracker = ConvergenceReminderTracker::new(Some(16), 8);
        assert!(tracker.maybe_build_reminder(1, 500).is_none());
        assert!(tracker.maybe_build_reminder(15, 500).is_none());

        // Batch of 2 jumps 15 -> 17 (skipping exact 16): must still trigger gentle reminder once.
        let first = tracker
            .maybe_build_reminder(17, 500)
            .expect("should fire gentle reminder when crossing 16");
        assert!(first.contains("[Turn Convergence Check]"));
        assert!(first.contains("17 tool calls"));
        assert!(first.contains("remaining budget: 483"));

        // Next threshold is 17 + 8 = 25.
        assert!(tracker.maybe_build_reminder(24, 500).is_none());
        let second = tracker
            .maybe_build_reminder(25, 500)
            .expect("should fire escalation reminder at 25");
        assert!(second.contains("[Turn Convergence Escalation #2]"));
        assert!(second.contains("25 tool calls"));
    }

    #[test]
    fn disabled_tracker_never_fires() {
        let mut tracker = ConvergenceReminderTracker::new(None, 8);
        assert!(tracker.maybe_build_reminder(16, 500).is_none());
        assert!(tracker.maybe_build_reminder(100, 500).is_none());
    }

    #[test]
    fn inject_preserves_json_object_and_plain_text_and_ignores_empty_results() {
        let mut tracker = ConvergenceReminderTracker::new(Some(4), 4);
        let mut empty: Vec<ToolResult> = Vec::new();
        assert!(!tracker.maybe_inject_into_tool_results(&mut empty, 4, 100));

        // Trigger was NOT consumed by empty slice; next non-empty JSON result receives it.
        let mut json_results = vec![sample_result(
            r#"{"ok":true,"summary":{"text":"command output"}}"#,
        )];
        assert!(tracker.maybe_inject_into_tool_results(&mut json_results, 4, 100));
        let parsed: Value =
            serde_json::from_str(&json_results[0].output).expect("must remain valid JSON");
        assert!(parsed["convergenceReminder"]
            .as_str()
            .is_some_and(|s| s.contains("[Turn Convergence Check]")));
        assert!(parsed["summary"]["text"]
            .as_str()
            .is_some_and(|s| s.contains("command output") && s.contains("<system-reminder>")));

        // Escalation on plain-text result appends cleanly.
        let mut text_results = vec![sample_result("plain stdout line")];
        assert!(tracker.maybe_inject_into_tool_results(&mut text_results, 8, 100));
        assert!(text_results[0].output.starts_with("plain stdout line\n\n"));
        assert!(text_results[0]
            .output
            .contains("[Turn Convergence Escalation #2]"));
    }

    #[test]
    fn inject_never_overwrites_non_object_summary_or_non_string_summary_text() {
        let mut tracker = ConvergenceReminderTracker::new(Some(2), 2);

        let mut string_summary = vec![sample_result(r#"{"ok":true,"summary":"original string"}"#)];
        assert!(tracker.maybe_inject_into_tool_results(&mut string_summary, 2, 100));
        let parsed: Value =
            serde_json::from_str(&string_summary[0].output).expect("must remain valid JSON");
        assert_eq!(parsed["summary"], json!("original string"));
        assert!(parsed["convergenceReminder"]
            .as_str()
            .is_some_and(|s| s.contains("[Turn Convergence Check]")));

        let mut numeric_text = vec![sample_result(r#"{"ok":true,"summary":{"text":42}}"#)];
        assert!(tracker.maybe_inject_into_tool_results(&mut numeric_text, 4, 100));
        let parsed2: Value =
            serde_json::from_str(&numeric_text[0].output).expect("must remain valid JSON");
        assert_eq!(parsed2["summary"]["text"], json!(42));
        assert!(parsed2["convergenceReminder"]
            .as_str()
            .is_some_and(|s| s.contains("[Turn Convergence Escalation #2]")));
    }
}
