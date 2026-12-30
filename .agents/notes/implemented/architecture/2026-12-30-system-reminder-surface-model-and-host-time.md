# Agent Note: 在 `<system-reminder>` 中增量注入运行端标识、生效模型与宿主机时区时间锚点

Status: implemented

## Problem

在 `pony-agent` 现有上下文工程体系（`base` / `semistable` / `memory` 前缀冻结 + 尾部 `<system-reminder>` 结构化增量去重）下，模型在运行时仍存在三处影响交互准确性与自我认知的上下文盲区：

1. **运行端盲区（`ClientSurface`）**：同一会话可跨 `desktop` / `tui` / `cli` / `http` / `web` / `acp` 续聊，但模型不知道当前处于哪个运行端，容易给出与宿主界面不符的操作建议；同时 `http` / `web` / `acp` 入口尚未向 OTel 全局槽位注册 `client_surface`。
2. **生效模型与能力盲区（`ActiveModel`）**：用户在会话中途切换模型或触发持久化主备切换（promoted failover）后，新模型缺少自身标识、provider、上下文窗口与视觉能力的一手声明；若把这些信息塞进 `base` 系统提示或合并进 `Environment:`，则会导致整段历史 KV-Cache 前缀失效或重发整段 `Environment:` + 安全守则。
3. **时间粒度与时区歧义（`Time` + 宿主机时区）**：
   - `EnvironmentInfo.timezone`（`crates/pony-protocol/src/session_types.rs`）此前采用 `chrono::Local::now().format("%Z")`，在 Linux/macOS 上会输出歧义缩写（如 `CST` 同时对应 `+08:00` 与 `-06:00`），在 Windows 上还可能输出本地化长名称。
   - `Environment:` 仅提供日期（`date=YYYY-MM-DD`），跨小时或隔天续聊时模型既不知道当前宿主机本地时刻，也不知道距上一轮已经过去了多久；但若每轮无条件注入时间戳，则会逐轮破坏 `<system-reminder>` 静默去重与尾部前缀复用。

## Decision

全部三项增强均落在尾部 `<system-reminder>` 通道，严格零侵入 `base` / `semistable` / `memory` 冻结前缀，并将新增格式化、消毒与阈值逻辑收敛至独立子模块 `crates/pony-agent-core/src/agent/context/volatile_enrichment.rs`（避免触及 `context.rs` / `otel/mod.rs` 的 3000 行 `size:check` 红线）：

1. **Point 1 — 独立状态段 `ClientSurface`**：
   - `crates/pony-observability/src/otel/mod.rs` 新增只读访问器 `get_client_surface()`；补齐 `crates/pony-cli/src/{serve_cli.rs,web_cli.rs,acp.rs,acp_server.rs}` 的 `set_client_surface(...)` 注册（`"http"` / `"web"` / `"acp"`）。
   - `TurnContext` 新增 `client_surface: Option<String>`，在 `DefaultContextStateRetriever::retrieve` 冻结采集；`StatefulSectionKey::ClientSurface`（`Client surface: <surface>.` / 清除标记 `Client surface: none.`）独立参与 `diff_native_volatile_reminder` 增量去重。
   - `render_client_surface_section` 仅保留 `[a-z0-9_-]` 并拒绝字面量 `"none"`，防止控制字符注入与清除哨兵碰撞。
2. **Point 2 — 独立状态段 `ActiveModel`**：
   - 新增 `StatefulSectionKey::ActiveModel`（`Active model: <model> (provider=..., context_window=..., vision=...).` / 清除标记 `Active model: none.`），由 `volatile_context_notes` 从 `ProviderManager` 实时渲染。
   - 同模型续聊时 `volatile_reminder_diff` 自动跳过（0 token）；跨轮切换模型或发生持久化主备切换（promoted failover）时仅增量重发本段，不触发 `Environment:` / `Client surface:` 重发。
3. **Point 3 — 宿主机无歧义时区 + Ephemeral `Time:` 锚点与 `≥ 15m` 实用间隔**：
   - `crates/pony-protocol/src/session_types.rs` 新增 `format_host_timezone(&now)`，统一输出 `UTC±HH:MM`（`%:z`），替代 `collect_env_info()` 中的 `%Z`，严格对齐宿主机本地时区且兼容半小时/45 分钟时区（如 `UTC+05:30` / `UTC+05:45`）。
   - `TurnContext` 新增轮初冻结的 `turn_time_snapshot: Option<TurnTimeSnapshot>`（单次采集 `chrono::Local::now()` 得到分钟级本地时间与 `now_ms`，并记录 `previous_activity_ms`；空白新会话首轮 `turn_count == 0 && recent_history.is_empty()` 与 `updated_at_ms == 0` 强制置 `None`，时钟回拨 `now_ms <= prev` 安全降级无下溢）。
   - `Time:` **不进入** `StatefulSectionKey`（保持 ephemeral，永不发出 `Time: none.`）：
     - **距上一轮 `≥ 15m`（`TIME_ELAPSED_THRESHOLD_MS = 900_000 ms`）**：直接进入 `VolatileNotes.body`，当轮发出 `Time: <YYYY-MM-DD HH:MM UTC±HH:MM> (~<gap> since last turn).`（粗粒度间隔：`~15m` / `~45m` / `~1h30m` / `~2h` / `~1d3h`），不重发未变更的状态段；下一轮回到 `< 15m` 后恢复 0 token 静默。
     - **距上一轮 `< 15m` 或首轮**：进入 `VolatileNotes.initial_time_anchor`，在 `diff_native_volatile_reminder` 中仅当 `prior_state.is_empty()`（首轮或压缩后）随完整快照附带 `Time: <YYYY-MM-DD HH:MM UTC±HH:MM>.`；常规短间隔续聊（`< 15m` 且已有历史提醒）完全静默（0 token），保持 100% KV-Cache 前缀命中。

## Alternatives considered

1. **将 `Client surface` 与 `Active model` 写入 `base` 系统提示或合并进 `Environment:` 行**。否决：写入 `base` 会在跨端续聊或切换模型时直接击穿整段历史 KV-Cache；合并进 `Environment:` 则会在任一字段变化时把整段工作目录、平台命令口径与安全守则重复发送。
2. **每轮无条件注入带秒级精度的时间戳，或将 `Time:` 纳入 `StatefulSectionKey`**。否决：每轮变化的时间戳会让每轮尾部被迫追加 `<system-reminder>`，破坏 `context_cache_red_contract` 的同环境 0-token 去重契约；若纳入 `StatefulSectionKey`，静默恢复时还会发出无意义的 `Time: none.` 清除声明。
3. **保留 `%Z` 缩写或统一改为纯 `UTC` 时间**。否决：`%Z` 存在跨地区同名歧义（`CST`）与平台差异；纯 `UTC` 会让用户说「今天下午」「今晚」时模型与宿主机本地时区错位，采用宿主机本地时刻 + 无歧义 `UTC±HH:MM` 兼顾直观性与精确性。

## Consequences

- 正面：模型在所有运行端、模型切换/failover 及长间隔续聊场景下均能获得准确、低噪音、零前缀破坏的运行时自我认知；宿主机时区不再因 `%Z` 产生歧义；3 个修改点均经 2 路独立对抗审查（缓存/编译完整性视角 + 安全/时区边界视角）全量通过。
- 代价：`context.rs` 行数当前为 2982/3000、`otel/mod.rs` 为 2997/3000，后续新增上下文逻辑需继续落在 `volatile_enrichment.rs` 等独立子模块中以远离 3000 行上限；历史测试夹具若显式构造极小非零 `updated_at_ms`（如 `10`、`100`），仅在同时满足 `has_prior_turn` 时会触发间隔提示（不影响现有契约测试）。
- 机械门禁覆盖：`cargo test -p pony-protocol --lib timezone_tests`、`cargo test -p pony-agent-core --lib volatile_enrichment`、`cargo test -p pony-agent-core --lib volatile_reminder_diff`、`cargo test -p pony-agent-core --lib audit_issue6_volatile_notes`、`cargo test -p pony-agent-core --test runtime_suite context_cache_red_contract`、`cargo test -p pony-agent-core --test observability_suite langfuse_quality_fixes_test`、`cargo check -p pony-cli --lib`、`cargo clippy -p pony-protocol -p pony-observability -p pony-agent-core -p pony-cli --lib -- -A unfulfilled_lint_expectations -D warnings`、`node scripts/check-file-size.mjs --baseline scripts/file-size-baseline.json`。
