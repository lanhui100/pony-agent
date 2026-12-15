# Agent Note: Ask 恢复回落路径保留 TurnKind::AskResume 并可取消地等过短窗口 429 冷却

Status: implemented

## Problem

当上一轮因上游限流（429）失败并使 graph run 进入终态（`Failed`）后，用户作答 Ask 触发 `HostControlPlane::continue_ask_resume_turn_stream_checked`（`crates/pony-agent-core/src/agent/control_plane/ask_resume_commands.rs`）：

1. `continue_bound_graph_run_stream` 返回 `BoundContinuation::NotContinuable`，回落到 `start_ask_aware_turn_stream` 时丢失了 `TurnKind::AskResume` 权威类别。
2. 若前序失败轮在 `ProviderCooldownRegistry` 中仍留有短窗口 `rate_limited` 冷却（例如剩余 1s），回落轮会立刻命中 `ProviderManager::ensure_not_cooling()` 并以 `provider_cooldown_active=short_circuit` 0-HTTP 直接失败，即便用户已经等待并提交了新的 Ask 答案。
3. 若回落等待短冷却发生在 `execution_control.register_turn` 之前，宿主调用 `HostControlPlane::stop_turn`（Ctrl+C / Esc / Alt+S）会因 `turn_id` 尚未登记而返回 `accepted=false, state="not_found"`，导致等待无法被 `stop_turn` 中断。

相关既有决策：`.agents/notes/implemented/bug-fix/2026-11-24-followup-retry-transcript-and-upstream-window.md`（定义 `SHORT_429_WAIT_MAX_MS` 与 `COOLDOWN_EXPIRY_SLACK_MS`）、`.agents/notes/implemented/bug-fix/2026-11-27-goal-turn-kind-and-dual-budget.md`（定义 `TurnKind::AskResume` 权威类别传递）。

## Decision

在 `crates/pony-agent-core/src/agent/control_plane/ask_resume_commands.rs` 的 `BoundContinuation::NotContinuable` 回落分支实施以下最小修复：

1. **显式保留 `TurnKind::AskResume`**：拆出 `start_ask_aware_turn_stream_with_kind`，将 `Some(TurnKind::AskResume)` 透传至 `PreparedGraphRunStream.turn_kind` 与 `start_turn_stream_legacy` 的 `RunTurnFacts.turn_kind`。
2. **仅对短窗口 `rate_limited` 冷却执行可取消等待**：
   - 在 `prepare_ask_resume_fallback_cooldown` / `wait_out_short_ask_resume_cooldown` 中复用 `runtime.resolve_provider`、`pony_provider::provider::cooldown_key_for`、`cooldown_registry.remaining` 与 `class_for`。
   - 仅当冷却类别为 `rate_limited` 且剩余时长 `<= pony_provider::retry::SHORT_429_WAIT_MAX_MS`（30s）时，等待 `remaining + COOLDOWN_EXPIRY_SLACK_MS`（250ms）；长冷却（`> 30s`）或 `quota` 等非限流冷却直接放行给 `ensure_not_cooling()` 快速失败（0 HTTP）。
3. **预登记 `execution_control` 以支持 `stop_turn` 取消与正式 `turn:cancelled` 收口**：
   - 进入短冷却轮询循环前先调用 `cancel_tree.ensure_session_token(sid)`（复用活跃令牌并重置可能遗留的已取消令牌）和 `self.execution_control.register_turn(&command.turn_id, session_id, None)`，使 `stop_turn` 能命中并返回 `accepted=true`。
   - 轮询步长 50ms 检查 `execution_control.is_stop_requested(&command.turn_id)` 与 `cancel_tree.is_session_cancelled(sid)`，并在返回 `Waited` 前复检取消位；`register_turn` 的粘滞停止位确保后续启动不会覆盖取消状态。
   - 若等待期间被取消（`AskResumeCooldownWaitOutcome::Cancelled`），不返回 `Err`（避免宿主 TUI 合成 `UiEvent::StreamFailed`），而是在持有 `RecordingTurnEventSink` 的调用层通过 `claim_terminal_status(&self.execution_control, turn_id, "cancelled")` 原子认领终态，调用 `emit_stream_cancelled`（携带 `turn_id` / `session_id` / `stop_reason`）发射恰一条 `turn:cancelled` 终态事件，清理会话取消令牌（`cancel_tree.remove_session`），并返回 `Ok(TurnStreamOutcome::Cancelled)`。

## Alternatives considered

1. **在 `ProviderManager::ensure_not_cooling()` 中为 `AskResume` 开后门直接跳过冷却检查**。否决：破坏「冷却期内严格 0 次 HTTP」的不变量，且容易导致刚被上游 429 限流的请求在窗口未过时继续打向网关。
2. **在 `continue_ask_resume_turn_stream_checked` 里对所有冷却（含长窗口 / quota）一律等待或清表**。否决：长窗口（如 1 小时配额耗尽）静默等待会造成 30s+ 假死，直接清表则会绕过跨会话保护。
3. **仅轮询 `cancel_tree.is_session_cancelled` 而不预登记 `execution_control`**。否决：TUI 的 `stop_turn` 先经 `execution_control.request_stop`，未登记时直接返回 `not_found` 导致 Ctrl+C / Esc / Alt+S 失效。

## Consequences

- 终态 `Failed` run 上触发 Ask 恢复回落时，若仅剩短窗口 `rate_limited` 冷却，会先等过剩余窗口再以 `TurnKind::AskResume` 发出真实 HTTP，不再 0-HTTP 误杀。
- 长冷却与 `quota` 冷却保持 0-HTTP 快速失败，行为与既有契约一致。
- 短冷却等待期间无论是会话级取消还是 `stop_turn` 都能立即中止，走正式 `turn:cancelled` 终态并返回 `Ok(TurnStreamOutcome::Cancelled)`（不触发 `StreamFailed`），同时清理会话取消令牌并将 checkpoint 收口为 `cancelled`，不留悬空 `running` 状态。
