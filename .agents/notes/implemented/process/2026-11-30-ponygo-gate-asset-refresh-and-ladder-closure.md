# Agent Note: 门资产刷新为 ponygo v2.12.0 模板并补齐 1.9/3.4 判据

Status: implemented

## Problem

`ponygo audit` 长期 exit 1，级自洽验证有 4 条判据不成立，其中 2.1 的根因比表面更严重：

1. **2.1 门资产漂移，但方向是「实例落后」而非「实例增强」**。`.meta/.ponygo-seed` 缺失（旧实例）导致 8 处漂移全部归为 `unknown`。与当前安装的 ponygo（v2.12.0，`~/ponygo/ponygo` 与 `/home/dm/.local/bin/ponygo` 同 sha256 `5e0ee52…`）内嵌模板逐文件比对后确认：**模板独有行远多于实例独有行**（`verify-note.sh` 272 vs 30、`adr-verify.sh` 97 vs 7、`adr-verify.spec.sh` 199 vs 9，实例 `verify-note.sh` 仅 270 行且**完全不支持 `--json`**，模板 512 行）。即实例是旧版框架资产，且已弱化（`adr-verify.sh` 用 `--diff-filter=ACMR` 漏掉删除、A6 缺失优雅回退而非 fail-closed）。
2. **`ponygo upgrade adopt` 无法执行**：它靠解析 `verify-note.sh --json` 的 baseline 块计算指纹，实例旧脚本没有该输出 → exit 2「无法解析 baseline 块（版本不匹配？）」。因此「冻结存量违例」这条路在实例侧被自身的旧资产堵死。
3. **2.6 投影漂移**：`.meta/constitution/constitution.md` 的 Standing Order #5 停在 `backlog-gate（lint + doctor）`，而根 `AGENTS.md` 已是 v3 批次日志 + `verify-archive` 版本；`ponygo sync` 若直接跑会把 AGENTS.md 的新版正文**覆盖回旧版**。
4. **1.9c 包文档缺失 11 个目录**：9 个 `crates/*` 无 `AGENTS.md`/`README.md`，`src/composables` 与 `src/styles` 未入豁免清单。
5. **3.4 技能形状不完整**：`.agents/skills/git-flow/SKILL.md` 缺「真相源 / 步骤 / 校准样例 / 验证与报告」四小节（围栏内标题不计）。

## Decision

按 ponygo 自己给出的修复路径收口，不新增自研门禁：

1. **执行 `ponygo upgrade apply`** 把 `UPGRADE_UNIVERSE` 内 9 处漂移刷新为 v2.12.0 内嵌模板（`verify-note.sh` 升级到 512 行、支持 `--json` 与存量基线；`adr-verify.sh` 升级到 `--diff-filter=ACMRD` + A6 fail-closed；`no-residue.sh` 升级到 `rg --hidden --no-ignore`），并由 apply 重签 `.meta/.ponygo-seed`（`framework a508744d`，入库）。`.meta/docs-tier/README.md` 因 docs-tier 已激活按 ponygo 口径跳过。
2. **实例自有内容迁出 `UPGRADE_UNIVERSE`**：原写在 `.meta/gates/README.md` 的 `git-guard.mjs` / `scratch-hygiene.sh` 段被 apply 抹掉后不写回该文件，迁入 `.meta/gates/INSTANCE-GATES.md`（该文件本就为「实例门不制造骨架漂移」而存在），并把 scratch-hygiene / git-guard 补进其「承诺 → 命令」表。
3. **2.6 以 AGENTS.md 现文为准**：先改 `constitution.md` 的 sync-body 第 5 条与 AGENTS.md 对齐，再跑 `ponygo sync`（顺序反了会把 v3 内容覆盖掉）。`sync` 会把符号链接 `CLAUDE.md → AGENTS.md` 实体化，收口后 `git checkout -- CLAUDE.md` 恢复链接。
4. **1.9c**：9 个 crate 各补 `README.md`（配置与语义 / 限制与边界 / 验证三段，内容取自各 crate `lib.rs` 模块表与 `scripts/check-crate-layering.mjs` 的 L0–L5 登记）；`src/composables`、`src/styles` 按既有「SPA 前端工程不单独建包文档」口径加入 `.meta/docs-tier/exemptions`。
5. **3.4**：`git-flow/SKILL.md` 补齐四小节，内容锚定 `scripts/git-guard.mjs` / `.githooks/` / 远端 ruleset 的事实，不新造流程。

## Alternatives considered

- **`ponygo upgrade adopt` 冻结存量违例（原计划 A）**。落选：实测 exit 2——它依赖实例侧 `verify-note.sh --json`，而该脚本正是待修旧资产；且 adopt 只冻结 ADR 格式违例，**不解决 2.1 门资产漂移**。先 adopt 再修等于让一个坏门给另一个坏门签字。
- **`git restore` 回模板字节（逐个恢复）**。与 apply 等价但更易漏项（9 处漂移 + 可选资产 + seed 重签），且 apply 是 ponygo 声明的唯一刷新路径，能同时保证 seed 与 drift 分类自洽。
- **把 `git-guard` 段原样写回 `.meta/gates/README.md`**。落选：该文件在 `UPGRADE_UNIVERSE` 内逐字节锁定，写回即刻重新制造 2.1 漂移（历史已证明：本次 drift 的 README 项就是这么来的）。
- **给 `src/composables` / `src/styles` 各建包文档**。落选：两者分别只有 501 行与 305 行、无独立运行契约，与已豁免的 `stores`/`lib`/`types`/`components`/`assets` 同性质；单独建文档会制造「同一事实两个家」。
- **不用 apply，改自研脚本 patch 门资产**。落选：门资产是框架不可变资产，自研 patch 会让下次 `upgrade --check` 继续报漂移，等于把问题推给下一个维护者。

## Consequences

- `ponygo audit` 从 exit 1（15/16）转为 **exit 0（16/16，漂移 0 处）**，级自洽验证通过（L0–L2 判据 1.1–1.9 PASS；1.10 由 A1/A4 门把关）。
- 门资产能力是**净增强**，已用负样本自检取证：`adr-verify.spec.sh` 40 asserts/25 rejects、`archive-verify.spec.sh` 5 类负样本 + 1 合法样本、`no-residue.spec.sh` 34 asserts/11 rejects、`ci-verify.sh` 四段全通过、`npm run adr:check`（全树 ADR + 121 条归档封印）通过。新增强点在 A6 fail-closed（删/掏空/假门一律拒绝）与删除 ADR 必须同入册简化记录（`--diff-filter=ACMRD`）。
- **`.meta/.ponygo-seed` 入库**：此后 drift 分类从 `unknown` 变为 `in-sync/stale/modified`，改动门资产会被明确区分「模板前进」与「实例篡改」。代价是每次 upgrade apply 都会改写该文件，并发会话需避免同时跑。
- **pre-commit 哨兵块仍是 v1**（无 A1 缺失 fail-closed）：ponygo 提示重跑 `ponygo init` 升级 v2，但 `init` 会连带触碰投影块，本次刻意不做，登记为后续项。
- 新增 9 个 crate `README.md` 与 `src/composables`/`src/styles` 豁免：文档面从「只 core 有包文档」转为全 crate 覆盖，代价是后续 crate 增减时需同步维护该清单（1.9c 会机械判红，不会静默漏）。
- `git-flow` 技能新增四小节后，3.4 判据绿；内容引用 `scripts/git-guard.mjs` 为判定真源，守卫行为变化时该技能需同提交更新。

## 验证与收据

```
ponygo audit            → exit 0，命中 16/16，漂移 0 处
ponygo status           → 骨架完整；seed in-sync 16 / stale 0 / modified 0 / unknown 0
bash .meta/gates/adr-verify.spec.sh    → 40 asserts / 25 rejects，exit 0
bash .meta/gates/archive-verify.spec.sh → 5 负样本 + 1 合法样本，exit 0
bash .meta/gates/no-residue.spec.sh    → 34 asserts / 11 rejects，exit 0
bash .meta/gates/ci-verify.sh          → 四段通过，exit 0
npm run adr:check / backlog:gate / version:check / placeholder:check /
  root:allowlist:check / layering:check / frontend:layering:check / size:check → 全 exit 0
```
