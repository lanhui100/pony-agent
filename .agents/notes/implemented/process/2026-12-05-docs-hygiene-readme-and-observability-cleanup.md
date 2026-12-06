# Agent Note: 仓库文档卫生收口、src-tauri 包文档补齐与 observability.yaml 去重

Status: implemented

## Context

`B1795831359338` 追踪仓库卫生与文档漂移收口。此前批次已清理根目录 12 个临时 JSON、`AGENT.md` 冲突文件、`playground/rust-hello/{hello.exe,hello.pdb}`、`scripts/file-size-baseline.json.bak` 并接入 `scripts/check-root-allowlist.mjs`，且 10 个 workspace crate 的 `README.md` 已补齐，但仍残留以下未收口项：

1. `src-tauri/` 缺少顶层包文档 `README.md`；
2. 根目录 `README.md:50-52` 仍保留 3 处宿主机绝对路径 `C:/Users/HUAWEI/Documents/pony-agent/...`；
3. 活跃文档存在明确漂移：`crates/pony-agent-core/README.md` 仍写旧 `cli.rs`/`tui.rs` 与已退役 `docs/decisions/` 链接；`docs/architecture/runtime.md:279` 将 `DEFAULT_MAX_TOOL_FOLLOWUPS_PER_TURN` 写为 `12`（允许 `1..=32`），实际代码（`crates/pony-agent-core/src/agent/runtime/limits.rs`）为 `500`（允许 `1..=2048`）；`docs/standards/documentation.md`、`docs/tauri-rust-refactor.md`、`docs/audit/README.md` 与 `docs/INDEX.md` 仍指向已退役的 `AGENT.md`、`docs/decisions/` 与 `../management/task-system/`；`.meta/constitution/constitution.md` 核心不变量 4 仍写 `backlog/tasks.jsonl` 而非 v3 批次日志；
4. `docs/observability.yaml` 头部、中部与尾部累积了 620 行重复粘贴的各波次归属注释（含 25+ 次重复 `[decl-change-approved]` 提醒），且 `http_client` 的 `reqwest::Client` 清单仍停在旧路径、漏记 `crates/pony-agent-core/src/agent/updater.rs` 的 3 处客户端构造。

## Decision

1. **补齐 `src-tauri/README.md`**：记录 Tauri v2 薄壳宿主职责、16 个 `commands/` 业务域、`tauri_adapter.rs` / `turn_task_registry.rs` / `goal_events.rs` / `goal_resume.rs` / `platform.rs` 模块分工及五条架构不变量，并在 `docs/INDEX.md` 登记入口。
2. **修复根目录与活跃文档漂移**：
   - `README.md:50-52` 全部改为仓库内相对路径；
   - `crates/pony-agent-core/README.md` 对齐独立 workspace crate（`crates/pony-cli`、`crates/pony-tui`、`crates/pony-test-support`）与 `.agents/notes/implemented/` 有效 ADR 路径；
   - `docs/architecture/runtime.md` 对齐 `limits.rs` 真值（默认 `500`、范围 `1..=2048`）；
   - `docs/standards/documentation.md`、`docs/tauri-rust-refactor.md`、`docs/audit/README.md`、`docs/INDEX.md` 收敛失效的 `AGENT.md` / `docs/decisions/` / `../management/task-system/` 引用至 `AGENTS.md` / `.agents/notes/` / `docs/archive/task-system/` / `backlog/`；
   - `.meta/constitution/constitution.md` 核心不变量 4 对齐 v3 `backlog/log/<批次>.jsonl`（保留 `<!-- sync-body -->` 区块与 `AGENTS.md` 一致）。
3. **清理 `docs/observability.yaml` 重复注记并更新 `reqwest::Client` 清单**：
   - 移除头/中/尾 620 行重复的 PR 级 `#` 注释块（保留顶层头部说明、单条 D1 批准规则与全部 `dimensions` / `enforcement_points` / `note` 结构，文件从 2,081 行收紧至 1,461 行）；
   - 更新 `reviewed_at: "2026-12-05"` 并在 `note` 的 `(1) http_client` 准确列出当前 5 个生产模块的 `reqwest::Client` 构造点（含 `updater.rs`）；
   - 本波次提交信息显式携带 `[decl-change-approved]` 以通过 `scripts/observability/gate.mjs` D1 门禁。
4. **保留有真实消费者的遗留资产**：核查确认 `scripts/trace-audit-loop.py` 仍被 `tests/acceptance/stress-eval.spec.ts` 与 `tests/acceptance/wave2_b083_trace_audit.spec.ts` 消费，按常载命约 #3 予以保留；`docs/archive/`、`openspec/` 与 `.dev-team/` 历史证据目录保持只读不动。

## Alternatives considered

- **仅修 `README.md` 与 `src-tauri/README.md`，保留 `docs/observability.yaml` 2,081 行原样**：落选——无法消除 25+ 次重复注记导致的上下文噪音，也未补齐 `updater.rs` 的 `reqwest::Client` 清单。
- **一并删除 `scripts/trace-audit-loop.py` 与 `.dev-team/` 历史目录**：落选——`trace-audit-loop.py` 存在活跃验收测试消费者，直接删除会破坏回归套件；`.dev-team/` 含 `check-lock-discipline.py` 与多份预算基线，属于独立低优先级清理项，不应混入文档卫生收口波次。

## Consequences

- 正向：所有 10 个 workspace crate 与 `src-tauri` 均具备准确包文档；根目录与活跃文档无宿主机绝对路径或指向已退役目录的死链；`docs/observability.yaml` 精简 620 行且 `reqwest::Client` 清单与代码一致。
- 约束：未来修改 `docs/observability.yaml` 仍须携带 `[decl-change-approved]`，各波次归属说明统一记录在对应 `.agents/notes/` ADR 中，不再向 `observability.yaml` 头尾追加重复注释块。
