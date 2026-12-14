# Agent Note: 宪法补第 6 条「编码前先读规范」并保留 CLAUDE.md 符号链接投影

Status: implemented

## Problem

ponygo 框架 v2.13.1 把「编码前先读规范」提升为常载命约（框架侧第 8 条）：规范要在动手改代码前加载，而不是留到提交前才自审。本仓宪法只有 5 条命约，没有这一条，agent 进场后仍可能先写代码、后补规范核对。

同一次升级暴露第二个问题：本仓 `CLAUDE.md` 是指向 `AGENTS.md` 的符号链接（`120000`，单一真源，一份字节两处可见）。旧版 `ponygo sync` 用 `mktemp + mv` 原子替换写投影，`mv` 换掉的是**目录项**，即链接本身，一次 sync 之后 `CLAUDE.md` 静默变成 `100644` 普通副本，两份文件从此各自演化，而命令输出仍报「已投影」。2026-12-13 首次触发时靠 `git checkout -- CLAUDE.md` 手工恢复，根因未修，下次 sync 会复发。

## Decision

1. 在 `.meta/constitution/constitution.md` 的常载命约节补第 6 条「编码前先读规范」，落点是本仓真实的家：`docs/AGENTS.md`（文档标准，agent 自动加载）与 `docs/standards/`（工程 / 文档 / spec-driven 三份），不引入 `docs/core-guidelines/`——本仓规则量还不足以拆编号体系，且该目录是「项目自建」的可选层，不是框架交付物。
2. 升级框架 CLI 到含符号链接修复的版本（`projection_write` 穿透链接写目标，链环 fail-closed）后再执行 `ponygo sync`，使 `CLAUDE.md -> AGENTS.md` 布局在投影后仍是链接。
3. 不新增门禁：本条的机械影子是既有 2.6 投影新鲜度判据（内容必须等于 canonical 投影），「是否真的先读规范」是语义判断，由 review 判；按 G.3，能脚本化的新规才同提交配门禁，这一条不能。

## Alternatives considered

- **在宪法里抄框架第 8 条原文（含 `docs/core-guidelines/`）**：否决——本仓没有该目录，指向不存在的路径是假承诺；框架原文自己写的就是「项目自建的」，指向实例真实的家才成立。
- **把编码细则直接写进宪法**：否决——宪法只放 1–3 行常载指针，细则归 `docs/standards/`；两条规则写两处必然漂移（命约 4「每个事实一个家」）。
- **不跑 sync，只改宪法**：否决——2.6 判据会比较 `AGENTS.md` / `CLAUDE.md` 的投影块与宪法 canonical 投影，只改源不投影会让 `status` 立刻报 FAIL。
- **把 `CLAUDE.md` 改成独立普通文件、承认两份副本**：否决——本仓是 445 条决策、多 agent 协作的重仓，两份常载命约各自演化只是把同步成本转给人；链接布局是既定事实，工具应当尊重它。
- **本地每次 sync 后用脚本把链接重建回去**：否决——治标：任何忘记跑脚本的时刻都会留下普通文件副本，且新增脚本本身是又一次「同一规则第二个实现」。

## Consequences

- `ponygo status` / `audit` 的 2.6 判据在链接布局下仍 PASS（读的是解引用后的内容），且 sync 不再改写布局。
- 本仓 agent 进场即见「编码前先读规范」，细则的唯一家仍是 `docs/standards/` 与 `docs/AGENTS.md`。
- 框架侧修复已落 `ponygo` 仓 ADR `2026-12-14-sync-preserves-symlink-projection`，回归断言并入 `s05_sync_idempotent`。
