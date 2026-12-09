# Agent Note: 子智能体/队友子会话漏进 `/resume` 与初始化页「最近会话」

Status: implemented

## Problem

用户可见回归：TUI 的 `/resume` 列表与空态初始化页「最近会话」里，出现了子智能体与
teammate 的会话记录。

根因是**两处口径不同步**：

1. **前缀真源分裂**。队友子会话由 `register_teammate` 生成 `team-{target}-{8hex}`
   （`crates/pony-agent-core/src/agent/orchestration.rs` 的 `TEAMMATE_SESSION_PREFIX = "team-"`），
   而 `crates/pony-storage/src/session/id.rs` 的 `classify_session_id` 只认历史的
   `teammate-` 前缀 ⇒ `team-*` 被判成主会话，`is_main_session_id` 返回 `true`。
   `/resume` 的 C2 可见性谓词（`crates/pony-tui/src/tui/resume_list.rs::session_visible`）
   直接消费该判定，于是队友会话整条漏出。
2. **初始化页自建过滤**。`crates/pony-tui/src/tui/splash.rs::splash_recent_sessions`
   只过滤 `archived` 与当前会话，**完全没调用**主会话判定 ⇒ 子智能体（`subagent-*`）
   与队友会话都会出现在「最近会话」预览里。

## Decision

1. `classify_session_id` 同时识别现行 `team-` 与历史 `teammate-` 前缀，两者都归
   `SessionIdKind::Teammate`；新增常量 `TEAM_SESSION_PREFIX` 并在注释里钉死与 core
   `orchestration.rs` 的同源关系（两处漂移即回归）。
2. `splash_recent_sessions` 增加 `is_main_session_id(&item.id)` 过滤，与 `/resume`
   的 C2 口径统一到**同一个判定函数**，不再自建过滤。
3. 同步契约文档 `.dev-team/contract-matrix-tui-resume-archive.md` 的 C2 与 T3 行，
   把 `team-*` 写进「恒不可见」清单。

回归锚点：

- `crates/pony-storage/src/session/id.rs`：`classify_covers_every_known_shape` 增
  `team-reviewer-1a2b3c4d ⇒ Teammate`；`is_main_session_id_matches_legacy_semantics`
  增 `!is_main_session_id("team-reviewer-1a2b3c4d")`。
- `crates/pony-agent-core/tests/session_storage_suite/session_id_contract.rs`：
  同口径的跨 crate 契约断言。
- `crates/pony-tui/src/tui/tests/splash_gradient_tests.rs`：
  `splash_recent_sessions_hides_subagent_and_teammate_sessions`（team-/subagent-/teammate-
  全部不出现，导航条数与可见条数同源）。

## Alternatives considered

- **只在 TUI 侧加前缀判断**：`/resume`、splash、`startup_meta` 的「最近会话」、`pony resume`
  各有一份消费点，分散判断必然再次漂移；把判定收回 `pony-storage` 的 id 分类才是单一真源。
- **按「是否有 parent/host 元数据」过滤**：`SessionOverview` 当前没有归属字段，加字段要动
  磁盘索引与迁移脚本，成本远高于前缀口径；且现存 `subagent-*` / `team-*` 都是稳定前缀。
- **把 `team-` 收紧成「`team-` + 8 hex 后缀」的形态校验**：更防误伤用户手填 id，但与 core
  的 `TEAMMATE_SESSION_PREFIX` 判定（纯前缀）不一致，会制造第二套口径；产品内没有生成
  `team-*` 形态会话的入口（仅 `pony --resume <id>` 接受任意手输串），先按前缀对齐。

## Consequences

- `/resume`、初始化页最近会话、`startup_meta` 的「最近一次会话」、`pony resume` 无参入口
  现在都跳过子智能体/队友会话，四处行为同源。
- 若未来子会话改用新的 id 形态（不再带前缀），必须同步 `classify_session_id` 与 core 的
  前缀常量；否则本回归会以同样方式重现。
