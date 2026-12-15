# Agent Note: Decision 作用域允许在预算内等待 entered 短窗口 429 冷却（B1797239095876）

Status: implemented

## Problem

既有 PA-171 C3-P2 与 [2026-11-24-followup-retry-transcript-and-upstream-window.md](2026-11-24-followup-retry-transcript-and-upstream-window.md) 将短窗口 429 的预算内等待限定在 `ProviderRetryScope::Followup`，而对对话首跳（`ProviderRetryScope::Decision`）维持「命中 429 冷却标记即 0 次 sleep 立即 Abort」的策略。

该策略能避免首跳在无 `Retry-After` 或长冷却窗口（默认 60s）上白等一分钟，但在上游返回**真实 HTTP 429 且携带显式短窗口 `Retry-After`（如 1s–30s）**的瞬时限流场景下会产生明显副作用：

1. 单 provider 配置下，首跳 0 次 sleep 直接失败返回给用户，明明等待数秒即可在下一跳成功；
2. 多 provider 配置下，短暂 1s–5s 抖动也会触发不必要的跨 provider 换手，损失主模型一致性与 prompt cache 命中率。

因此需要在不破坏「冷却期 0 次 HTTP」与「首跳不进入 20s→40s 盲猜长退避」两条红线的前提下，统一 `Decision` 与 `Followup` 对显式短窗口 429 的准入契约。

## Decision

变更治理代码路径：`crates/pony-provider/src/provider/retry_ops.rs`（`eligible_short_429_wait_ms`、`ProviderRetryScope`、`retry_provider_scoped_with_report_config`）、`crates/pony-provider/src/retry.rs`（`COOLDOWN_ACTIVE_MARKER`、`SHORT_429_WAIT_MAX_MS`、`COOLDOWN_EXPIRY_SLACK_MS`、`SHORT_429_MAX_WAITS`）与 `crates/pony-provider/src/provider/tests_retry_window.rs`。

1. **统一准入契约（`eligible_short_429_wait_ms` 唯一判据）**：
   同时满足以下全部条件时，允许在剩余预算内等待 `Retry-After + 250ms` 后重试，**`Decision` / `Followup` 均适用**：
   - `!budget.is_exhausted()`（严格受 `max_retries` / `decision_max_attempts` 与 `total_budget_ms` 双重约束，绝不超额重试）；
   - 冷却标记来源为 `CooldownMarkerSource::Entered`（本轮真实收到上游 429 响应并登记冷却）；
   - 错误分类 `classify_error_class(err) == "rate_limited"`（排除 `quota`）；
   - 头部段显式 `0 < Retry-After <= SHORT_429_WAIT_MAX_MS`（30s）；
   - `window_ms + COOLDOWN_EXPIRY_SLACK_MS`（窗口 + 250ms 计时抖动余量）装得进当前剩余预算 `budget.total_budget_ms - budget.elapsed_ms`；
   - 本跳短窗口等待次数 `< SHORT_429_MAX_WAITS`（2 次）。
2. **保留红线**：
   - `CooldownMarkerSource::ShortCircuit`（发送前即被冷却短路，0 次 HTTP）与 `quota` 错误仍一律立即 Abort（0 次 sleep、0 次 HTTP），防止冷却期内并发/连续请求排队重撞上游；
   - 缺失 `Retry-After`、`Retry-After > 30s`、超剩余预算或已耗尽重试次数时仍立即 Abort；
   - `Decision` 仍**不切入** `Followup` 专用的 20s→40s rate-limit 盲猜长退避曲线（`use_rate_limit` 保持仅 `Followup`）。
3. **最坏首 token 延迟（TTFT）上界**：
   - 单次短窗口等待上限为 `SHORT_429_WAIT_MAX_MS + COOLDOWN_EXPIRY_SLACK_MS = 30_250ms`，单跳最多触发 `SHORT_429_MAX_WAITS = 2` 次，且每次必须装得进剩余 `total_budget_ms`；
   - 在默认 `Decision` 短退避配置（`UPSTREAM_RETRY_BUDGET_MS_DEFAULT = 60_000ms`）下，两次满额 30s 等待合计 `60_500ms > 60_000ms`，第二次会被预算闸门拒绝，故默认配置下首跳累计 sleep 上界严格受限于 `<= 60_000ms`（若用户显式调高 `retry_budget_ms > 60_500ms`，则两次短窗口等待之和封顶为 `60_500ms`）；叠加各次 HTTP 尝试自身耗时后，仍受聚合墙钟上限 `UPSTREAM_AGGREGATE_DEADLINE_MS_MAX = 180_000ms` 兜底。
4. **取消时延**：
   - 等待通过 `StdThreadSleeper::sleep`（`crates/pony-provider/src/retry.rs`）以 **50ms 切片**轮询 `cancelled` 与 `current_http_cancellation_requested()`，且重试循环在休眠前后及每次失败后均检查取消状态与 `no_retry_hint`；
   - 用户在短窗口 429 等待期间取消请求时，中止时延上界为 **≤ 50ms**（加线程调度抖动），不会出现 30s 不可取消阻塞。

## Alternatives considered

- **维持 Decision 首跳一律 0 次 sleep 快失败（原 PA-171 C3-P2 口径）**：瞬时 1s–5s 限流也会立即中断单 provider 首轮对话或触发不必要的跨 provider 换手，用户体验受损，否决。
- **放开 `use_rate_limit`，让 Decision 也切入 20s→40s rate-limit 盲猜长退避**：无 `Retry-After` 或长冷却窗口下会让用户在看到首 token 前盲等 20s–60s，违背首跳低延迟护栏，否决。
- **为 Decision 单独设置更短窗口上限（如 5s/10s）或独立常量**：导致 Decision/Followup 出现两套短窗口阈值与双份配置口径；30s 已严格小于默认 60s 冷却且有 `total_budget_ms` 与 50ms 可取消休眠兜底，复用同一常量与单一准入函数 `eligible_short_429_wait_ms` 更简洁一致，否决。
- **对 `short_circuit` 也放行短窗口等待**：冷却期内多次请求会反复排队重撞同一上游，直接破坏「冷却期 0 次 HTTP」红线，否决。

## Consequences

- 取代 [2026-11-24-followup-retry-transcript-and-upstream-window.md](2026-11-24-followup-retry-transcript-and-upstream-window.md) 中「`Decision` 作用域仍维持冷却期 0 次 HTTP / 0 次 sleep」的旧表述；两处笔记与 `crates/pony-provider/src/retry.rs` 注释已同提交对齐并双向引用。
- `eligible_short_429_wait_ms` 增加 `budget.is_exhausted()` 守卫，修补了连续 429 或末次尝试命中短窗口 429 时可能越过 `max_retries` 的边界缺口。
- `crates/pony-provider/src/provider/tests_retry_window.rs` 新增 6 条 `Decision` 短窗口回归测试，锁住 `entered` 1s 等待重试、`short_circuit` 立即 Abort、`> 30s` 立即 Abort、超预算立即 Abort、连续 429 遵守 `max_retries` 与 503 后末次 429 不超额重试。
