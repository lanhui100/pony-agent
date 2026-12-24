# ADR: Tiered Same-Tool Consecutive Failure Recovery (P1-3 Evolution)

- **Date**: 2026-12-24
- **Status**: implemented
- **Related PR**: PR #364 (batch-scoped P1-3 failure gate)

## Context

PR #364 fixed intra-batch false positives by scoping Gate 2 (`ConsecutiveFailureTracker::same_tool_count`) to batch boundaries. However, cross-batch exploratory misses (e.g., probing candidate file paths with `Read` -> `invalid_path` or `Edit` -> `no_match`) still terminated the entire turn abruptly with `turn:failed` at 4 consecutive batches, dropping accumulated investigation context and forcing the user to type `继续`.

By contrast, `deepseek-harness` (`repeat-tool-reminder`) separates soft advisory reminders from hard blocks, and Pony already has both `<system-reminder>` step-boundary injection (`convergence_reminder.rs`) and graceful no-tools recovery finalization (`tool_recovery.rs`).

## Decision

1. **Error Severity Lattice (`Exempt < Exploratory < Blocking`)** in `crates/pony-agent-core/src/agent/runtime/failure_gate.rs`:
   - `Exempt`: `non_zero_exit` (still feeds Gate 1 triplet fingerprint gate; does not wipe another tool's Gate 2 streak in a mixed batch; standalone exempt batch resets Gate 2).
   - `Exploratory` (explicit allowlist): `invalid_path`, `not_found`, `file_not_found`, `path_not_found`, `no_match`, `cas_conflict`, `fs_not_observed`, `not_a_file`, `not_a_directory`, `file_too_large`, `binary_file`, `command_not_found`.
   - `Blocking` (fail-safe default): all other error codes (`permission_denied`, `sandbox_denied`, `timeout`, `invalid_arguments`, `invalid_job_id`, `http_error`, unknown codes).
   - Within a batch (`BatchFailureAcc`, committed once unconditionally at `finish_batch()` before steer/cancel guards), higher severity always dominates across both same-tool and cross-tool calls; across batches in the same streak, `StreakMode::Blocking` latches monotonically.

2. **3-Tier Graded Escalation**:
   - **Gate 1 (unchanged)**: Exact triplet `(tool, normalized_args, error_code)` consecutive failures >= 3 hard-stops immediately (`turn:failed`).
   - **Tier 1 (Soft Advisory `<system-reminder>`)**: Injected into the trailing `ToolResult` via shared JSON-safe `attach_reminder_to_last_result_with_key(..., "failureGateReminder", ...)` before `sync_batch_tool_results_to_hop_records` (zero prompt-cache prefix impact).
   - **Tier 2 / Tier 3 (Cap & Recovery)**:
     - Explicit override (`PONY_AGENT_MAX_CONSECUTIVE_SAME_TOOL_FAILURES` or test `SameToolFailureOverrideGuard`) is honored verbatim without scaling.
     - Without override: `Blocking` streaks hard-fail (`turn:failed`) at `base_limit` (4 Standard / 12 Minimal); pure `Exploratory` streaks scale to `(base_limit * 2).min(16)` (8 Standard / 16 Minimal).
     - At exploratory cap, emit a Tier 3 final warning `<system-reminder>` giving the model one follow-up to pivot to another tool or conclude directly. If `next_tool_calls` still invokes the same failing tool (scanned across the full batch), intercept beside `same_signatures.is_exhausted` and invoke `recover_tool_followup_completion*` (passing `blocked_assistant_message = None` when `next_tool_calls.len() > 1` to preserve strict 1:1 `tool_use` / `tool_result` pairing), recording `same_tool_exploratory_recovery` in `fallback_reason`.

3. **Known Boundary**:
   - Cross-tool ping-pong (`Read(fail) -> Search(fail) -> Read(fail)`) remains bounded by Gate 1, `same_signatures`, `convergence_reminder`, and `max_tool_followups` / `max_tool_hops`.

## Alternatives considered

1. **Immediate batch-boundary `ToolRecovery` (Option 1)**: Rejected because at the batch boundary `executed_calls`/`executed_results` have not yet been flushed into `accumulated_messages`, no `next_tool_call` exists to anchor `blocked_tool_call`, and it prevents the model from pivoting to a better tool (e.g. `List`/`Glob`) after receiving the cap warning.
2. **Tool-name allowlist (exempting `Read`/`Edit`/`Glob` by name)**: Rejected because a tool can fail with blocking errors (`permission_denied`, `sandbox_denied`, `timeout`); classifying by error code with fail-safe `Blocking` default is safer and generalizes across all tools.
3. **Graceful recovery for `Blocking` failures too**: Rejected because repeated auth/sandbox/timeout failures should surface deterministic `turn:failed` signals to UI/automation callers without spending extra LLM calls.
