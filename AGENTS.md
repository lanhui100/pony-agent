# AGENTS.md —— Pony Agent 工程治理总则与常载规则

> 本文是面向所有 Agent、开发团队与协作工具的统一导航索引与常载行动准则。

## 1. 体系入口地图（Tier 索引）

为杜绝事实重复与知识腐化，本项目所有事实严格执行分层存放：

- **文档标准与写作契约**：[`docs/AGENTS.md`](docs/AGENTS.md)（tier 分类法、写作规则、防腐化自查表）
- **工程宪章与治理根**：[`.meta/`](.meta/)
  - 成熟度与治理状态：[`.meta/meta.yaml`](.meta/meta.yaml)（当前定级：L2 承诺可验+文档分层）
  - 核心架构宪法：[`.meta/constitution/constitution.md`](.meta/constitution/constitution.md)
  - 门禁索引说明：[`.meta/gates/README.md`](.meta/gates/README.md)
  - Rust lint 表与口径：[`.meta/lints/README.md`](.meta/lints/README.md)（规则真值源 + 应用模式裁剪理由 + 实测底数；门为 `npm run rust:lint`）
  - 文档分层清单：[`.meta/docs-tier/README.md`](.meta/docs-tier/README.md)
- **技术决策记录 (ADR)**：[`.agents/notes/`](.agents/notes/)（最高优先级决策真源，技术方案选型、现在时记录、替代方案考量；受 `adr-verify` 强门禁保护）
- **架构与设计指南**：[`docs/architecture/`](docs/architecture/)（系统拓扑、模块交互、运行时设计）
- **待办任务与执行账本 (Backlog)**：[`backlog/`](backlog/)（唯一活账本，v3 **批次日志**：`backlog/log/<批次>.jsonl` 只追加、`fold` 现算视图、按批归档封存 `archive/batches/` + sha256 清单；契约见 [`backlog/README.md`](backlog/README.md)，由 `scripts/backlog.mjs` 驱动、`backlog-gate`（lint + doctor + verify-archive）门禁约束）
- **工程复用技能库**：[`.agents/skills/`](.agents/skills/)
- **历史归档档案（已冻结退役，只读）**：
  - OpenSpec 规范归档：[`openspec/`](openspec/)（历史规格与设计草案，见 [`RETIRED.md`](openspec/RETIRED.md)）
  - 历史决策归档：[`.agents/notes/archived/`](.agents/notes/archived/)（早期 0001~0123 篇 ADR 均已全量重构迁移并封印，核心架构见 `.agents/notes/implemented/architecture/`）

---

## 2. 核心架构约束与不变量

1. **Rust 核心与前端渲染职责分离**：
   - 调度、沙箱执行、持久化与大模型交互必须位于 `crates/pony-agent-core` 及 `src-tauri`。
   - 前端（Vue 3 / TypeScript）仅作交互界面与状态展示，模型网络流量严禁直接走前端 `fetch`。
2. **外部安全边界（Fail-Closed）**：
   - 桌面打开外部链接统一调用 `src/lib/open-external-url.ts`，Rust 后端强制执行 HTTPS 协议与严格 host 白名单（真值源：`src-tauri/src/platform.rs` 的 `ALLOWED_OPEN_HOSTS`，当前五项：`github.com`, `api.github.com`, `exa.ai`, `s3.ponyjob.top`, `s3.local.ponyjob.top`），Windows 平台使用 `ShellExecuteW` 唤起默认浏览器，严禁使用命令拼接。白名单增删必须与本条文档同提交更新。
3. **版本四处同步契约**：
   - `package.json`、`src-tauri/Cargo.toml`、`src-tauri/tauri.conf.json`、`.version.json` 必须保持严格同步。
   - 任何涉及版本的提交由 `npm run version:check`（真源 `scripts/check-version-sync.mjs`，`scripts/check-version-sync.ps1` 为转派薄壳）校验。

---

## 3. 本地与 CI 门禁命令速查

- **全量合规自检**：`npm run verify`（依次校验版本同步、决策记录、账本门、前端单测、构建、Rust 检查）
- **CI 变更面分流**：`.github/workflows/ci.yml` 的 `changes` job 用 `scripts/ci-scope.mjs` 判定——纯文档/账本 PR（`docs/`、`backlog/`、`openspec/`、`.agents/notes/`、`.agents/skills/`、根级 `*.md`）与**纯前端 UI 面 PR**（`src/**` 除 `src/types/`）跳过 Rust 全量步骤，其余路径照旧全量跑。口径 fail-safe 到「跑全量」（`.meta/` 下的 markdown 也算代码面；`src/types/` 是 Rust 线缆的 TS 镜像、`docs/contracts/` 是 Rust 测试的读盘事实源，两者刻意留在代码面）。负样本自检 `bash scripts/ci-scope.spec.sh`，真源 ADR `2026-11-20-ci-scope-split` 与 `2026-11-28-ci-frontend-scope-and-tauri-host-tests`。**同一份判定还驱动 `Pony Agent Review` 的跳过面**：`needs_review=false` 时不跑 LLM 审查（省约 20 分钟与一次网关往返），且该 PR 仍可自动合并（`auto-merge` 认「因纯文案而 skipped」这一形态）；跳过面只认**目录 + 文案扩展名**（`.md`/`.markdown`/`.txt`/`.jsonl`），`docs/contracts/`、`.agents/skills/`、根 `AGENTS.md`、`docs/AGENTS.md`、`docs/standards/` 与各目录内的非文案文件（如 `docs/observability.yaml`）刻意**不跳过**，红线路径命中时也照旧审查。真源 ADR `2026-12-15-docs-only-skip-headless-review`。
- **决策记录校验**：`npm run adr:check`（判定真源 `.agents/skills/write-adr/verify-note.sh`，pre-commit 调 `adr-verify.sh`）
- **非执行者测试证据门（dev-team 批次）**：`npm run contract:test-evidence -- --base <sha> --head <sha>`——判「dev-team 标记的提交范围改动了代码面时，提交信息里是否有一条产出者 ≠ 代码作者的 `Test-Evidence: <producer> | <command> | exit=<code>` trailer」；退出码 0 通过/跳过、1 违例、2 无法判定（给了 base 却解析不出，fail-closed）。`--base` 为**全零 sha**（GitHub「无前序提交」哨兵，新分支首次 push 的 `event.before` 即此值）时明确跳过并 exit 0，由同一提交的 pull_request 事件以有效 `base.sha` 复核。触发条件为显式 `Team-Run:` / `Dev-Team-Batch:` trailer（不扫正文 `dev-team` 字面，`B1795874788469`）；自检 `npm run contract:test-evidence:selftest`（P1–P7 正负样本 + N1/N1b/N2/N3/N3b 边界），接线 CI `ponygo-governance`，真源 ADR `2026-11-25-independent-test-evidence-gate`、`2026-11-27-governance-zero-base-sentinel`。
- **Actions 事件策略一致性**：`npm run actions:policy`（`scripts/check-actions-policy.mjs`）——判「workflow 声明的 `on:` 事件是否都在仓库 Actions 策略 `restrict_action_events.allowed_events` 白名单内」。这条依赖跨边界（策略在仓库设置里、workflow 在代码里，两侧互相看不见），只能机器比对：#298 给 `pr-review.yml` 加了 `workflow_run` 触发却没同步策略，导致该段连续 15 次 `startup_failure`（0 job、无日志、不可重跑）。**CI 只跑 `npm run actions:policy:selftest`**（`GET /actions/policies` 是管理员级端点，`GITHUB_TOKEN` 读不到 403），全量判定须在有 admin 的本地/推送前跑。真源 ADR `2026-12-16-actions-event-policy-blocks-workflow-run`。
- **版本同步校验**：`npm run version:check`
- **前端测试**：`npm test`（=`vitest run`，不含覆盖率门）——`V10-3`「全量里再跑一遍全量」已默认 skip（B1795831357586：零增量信号却占 ~231s/次），需要时跑 `npm run test:v10-freeze` 显式启用（CI 在 needs_frontend 时执行一次）
- **前端覆盖率门**：`npm run test:coverage`——include 覆盖 `src/stores/runtime/**`（7176 行主体）与三个 UI 文件，阈值 87/79/87/88 按新口径锚定；`npm run test:ui-guard` 是 3 个 UI spec 的子集口径（独立 include + 阈值，不套用全量阈值）。
- **Rust 编译检查**：`npm run cargo:check:shared`（debug 口径，默认 `cargo check`；全目标校验请传 `npm run cargo:check:shared -- --all-targets`）
- **release 面编译检查**：`npm run cargo:check:release`——`--release --locked -p pony-tui -p pony-cli --lib --bins`，与 `release.yml` 的 `build-cli` 逐字同口径（`-D warnings` + `--locked`）。CI 由**独立 ubuntu job `release-check`** 执行（与 `verify` 并行，墙钟增量 0，约 1 runner 分钟/PR，挂 `needs_rust` 门），专门看守「debug 能编、release 编不过」这一类破窗（`cfg(debug_assertions)` 门控与 `pub use`/import 不同步——#147 实证：debug 全绿、release `E0432`、`npm run cli:build` 100% 失败）。实测 4 核模拟 runner：冷编 2m36s、热编（只改 tui）3.4s。真源 ADR `2026-12-01-release-profile-compile-gate`。
- **Rust lint 棘轮（clippy 表在册）**：`npm run rust:lint`——存量在 `scripts/clippy-baseline.json` **按平台分册**冻结，新增/恶化非零退出；**四份扫描面**：`pony-agent-core`（`clippy-baseline.json`）、`pony-agent`（`-src-tauri`）、`pony-tui`（`-tui`，B1795831357716 新建）、`pony-cli`（`-cli`，同上），各自 `npm run rust:lint:tui` / `rust:lint:cli`，拆 crate 必须同步确认新 crate 落在哪份基线（否则 lint 面静默脱管）；改表/改 `clippy.toml` 阈值必须重基线（`npm run rust:lint:update`，检出上涨时须显式 `--allow-growth`）；门自检 `npm run rust:lint:selftest`。平台分册缺失时门 exit 2（在该平台跑一次 update 即可，勿套用别平台口径）。口径与波次见 [`.meta/lints/README.md`](.meta/lints/README.md)
- **并发构建预算（强制）**：并行 lane 的构建/测试一律走 `bash scripts/cargo-lane.sh <cargo 参数>`（8 job + 跨 target 目录全局 flock + nice 5；8 由 `bash scripts/build-bench.sh` 实测标定，见 `.dev-team/build-budget.json` 的 notes——冷编 4job 247.7s → 8job 151.5s，热编持平，峰值 rustc RSS 3.8G）；release / 全量回归只由 Lead 走 `bash scripts/cargo-lane.sh --heavy …` 独跑且与 lane 编译互斥。**负载熔断已落地**：1 分钟 load > `load_ceiling_factor`×核数 时先等（默认 300s/10s 轮询），超时继续但大声告警（共享机上的 load 常来自本仓之外，硬失败只会假红）；`--strict` 硬失败 exit 3、`--no-wait` 立即止损、`--allow-busy` 显式跳过。并发值单源 = `.dev-team/build-budget.json` 的 `max_jobs_per_lane`，`.cargo/config.toml` 的 `jobs` 只是「绕过 lane 直接敲 cargo」的兜底，两处漂移由 `cargo-lane.spec.sh` P6 判红；`npm run cargo:check:shared` / `cargo:test:shared` / `check:fast` 等入口经 `scripts/invoke-rust-target.mjs` 自动包成 lane 调用（`PONY_BUILD_LANE=0` 可临时关闭）。日常小改用 `npm run check:fast`（`--lib` 单 crate），`cargo:check:shared -- --all-targets` 留给收口。契约真源 `.dev-team/build-budget.json`（`python3 ~/.agents/skills/dev-team/scripts/dev-build-budget-lint.py .` 校验），负样本自检 `bash scripts/cargo-lane.spec.sh`；加速设施体检 `bash scripts/build-accel-check.sh`；**cgroup 护栏的探测必须先补齐 `XDG_RUNTIME_DIR`**（`probe_user_systemd()`；agent/CI/非登录 shell 里该变量常为空，直接判 `systemctl --user show-environment` 会因 `Failed to connect to bus` 而**静默降级成「构建无任何内存/CPU 上限」**且 exit code 仍为 0，spec 的 P31 专判这条回归）——降级只允许出现在真实的「无 user-systemd」环境，显式 fail-closed 用 `PONY_BUILD_CGROUP=1`；**sccache 与增量编译硬互斥**（CARGO_INCREMENTAL 存在时 sccache 直接 exit 101），故 lane 默认 `PONY_BUILD_SCCACHE=auto`——只在显式 `CARGO_INCREMENTAL=0` 或 `--release` 的冷编/全树场景注入 wrapper（并压 CARGO_INCREMENTAL=0），日常增量构建不注入；强制开启用 `PONY_BUILD_SCCACHE=1`（放弃增量换跨 worktree 复用）；并发/加速取值的实测入口 `bash scripts/build-bench.sh`（可重跑，输出可直接抄进 ADR）。**单源工具链与数据目录隔离**：lane 自动将 `${CARGO_HOME:-$HOME/.cargo}/bin` 置于 `/usr/local/bin` 与 `/usr/bin` 之前并同源钉住 `RUSTC`/`RUSTDOC`（防止双 rustc 混写 `target/` 报 E0514，`PONY_ALLOW_CUSTOM_RUSTC=1` 可豁免）；`test`/`nextest` 自动注入隔离 `PONY_AGENT_DATA_DIR` 并显式提示关闭方式（验证默认路径隔离请设 `PONY_TEST_ISOLATE_DATA_DIR=0`）。背景见 `.dev-team/rfc-2026-11-17-build-budget.md`（4 条 target 目录 × 16 job ⇒ load 45.86，release 90min 未完成 vs 单跑 3m07s）。
- **构建产物保留深度（分层）**：`bash scripts/artifacts-status.sh` 看体积与磁盘水位（>70% 非零退出，`--json` 供 CI）；`--budget` 另按 `.dev-team/artifacts-budget.json` 判单目录与 incremental 合计（超预算 exit 1，缺预算文件 fail-closed exit 3，`npm run artifacts:check`）。清理只用 `bash scripts/clean-targets.sh`——**默认 light 只删可再生产物**（`target-check*`/`target-test*`/`target-perf`/`target-codex-*`），根 `target/`（含 `target/release`）是热缓存**不删**；**`--incremental` 只删各槽位 `debug|release/incremental`**（2026-11-20 实测这块单独占 71G，删它只损失下一次增量复用，deps/build/release 全保留，5.5s 释放 68G——产物涨起来时**先用这一档**）；`--with-frontend` 才删 `dist`/`coverage`/`playwright-report`/`test-results`；`--deep` 才动根 `target/`，仅限四类触发：工具链升级、C/link 失败（`failed to run custom build`）、依赖大换血、磁盘 <20%。产物一律不入库；证据类落 `docs/release/evidence/`，过程类落 `/tmp` 并收口清理。负样本自检 `bash scripts/artifacts-tools.spec.sh`。当前实测产物 ≈78G（2026-11-20 清理前 147G），故禁止「多槽位同时长驻」。
- **可观测性归属先决**：新增/修改对外接口、网络 IO、后台任务、LLM 调用或 UI 交互前，先更新 `docs/observability.yaml` 的四维归属（适用 / N-A + 结构性理由）与收口点；验收跑
  `~/.agents/skills/observability-onboarding/scripts/audit-diff.sh` 与 `check-declaration.sh`（判定口径见该 skill 的 `references/declaration-rubric.md`）。N-A 必须写结构性理由，不得为让门禁变绿而伪造 `/metrics` 或改 `applicable`。
## 4. Git 并发与合并契约（多会话强制）

多会话同时 AI coding 时，冲突源头不是「谁写错代码」，而是共享索引、共享分支尖端与共享文件。以下四组硬规则无场景例外（决策真源：[ADR 2026-11-18](.agents/notes/implemented/process/2026-11-18-multi-session-git-contract.md)，操作手册：[`git-flow` skill](.agents/skills/git-flow/SKILL.md)）：

1. **写会话隔离（并发才建 worktree）**：单会话串行时直接在主工作区开 `<类型>/<主题>` 分支；**同一时刻 ≥2 个会话要写代码**时，后加入者必须 `git worktree add -b <类型>/<主题> ~/pony-agent-worktrees/<主题> origin/main`，主工作区不与其他会话共用索引，收口后 `git worktree remove <路径>`。判定口径与回退条件见 ADR [2026-11-20-worktree-on-demand](.agents/notes/implemented/process/2026-11-20-worktree-on-demand.md)。
2. **命名纪律**：分支 `<类型>/<任务号或主题>`，类型 ∈ {feat, fix, chore, docs, refactor, test, perf, build, ci, revert, release, integrate, backup, exp}；提交信息走 Conventional Commits（`fix(tui): 修复焦点丢失`）。
3. **`main` 只能经 PR 前进**：推特性分支 → 开 PR → Pony Agent Review 通过后启用 GitHub auto-merge 自动 Squash 合并（等 `verify` 等全部必需检查通过，不绕过门禁、无需人工点 Merge）；命中 `.github/redline-paths.txt` 的 PR 仍强制走 Pony Agent Review 并在提示词中标注高风险路径，审核 PASS 后同样放开自动合并（见 ADR `2027-01-01-auto-merge-all-reviewed-prs`）。本地 `pre-push`（`scripts/git-guard.mjs`）与远端 ruleset 双重拦截直推与历史改写；灾备确需直推时显式 `PONY_GUARD_ALLOW_MAIN_PUSH=1` 并在提交信息说明理由。
4. **发版不改写主干（统一 Squash + 合并后打 tag）**：`npm run release`（本地 bump + commit，不提前打 tag）→ 走 PR 统一用 **Squash** 合并进 `main` → `npm run release:push`（校验 `origin/main` 已含目标版本后基于 `origin/main` 打 tag 并推送触发发布）。

配套门禁：`npm run git:guard:selftest`（本地守卫正负样本自检，已接入 `npm run verify` 与 CI governance）、`npm run git:prune`（Squash 合并后的本地清理巡检：孤儿 worktree **以及没有挂 worktree 的已合并本地分支**；默认只读，`--apply` 执行删除；PR 合并后按「先 dry-run 再 apply」收口，见 ADR `2026-12-31-git-prune-unattached-branches`）、`gh api repos/lanhui100/pony-agent/rules/branches/main`（远端 Repository Ruleset 在册且返回规则数组；注意旧 `branches/main/protection` 接口为 404）。共享文件（四处同步版本文件）合并前须确认无并发写入；账本 v3 起按会话/发布面批次**各写各的** `backlog/log/<批次>.jsonl`（合并零冲突，不要再改他人的批次文件）；并发场景下版本 bump 收敛到发版 PR（`npm run release`）一次完成。

<!-- BEGIN constitution -->

## 常载命约（Standing Orders）

1. 任何非平凡变更都要落为 `.agents/notes/` 下一条带 `## Alternatives considered` 的决策记录（程序与校准样例见 `.agents/skills/write-adr/SKILL.md`）。
2. 凡机械可查的承诺，配一条非零退出的命令；机器到不了的，显式标注「靠 review」。
3. 删除代码前先搜消费者；恢复条件立法，拒绝「以后可能用得上」式怀旧。
4. 每个事实一个家：文档治理规则的家是 `docs/AGENTS.md`（agent 自动加载），人读契约是 README；改行为/契约的那次提交同步更新对应文档。
5. 非平凡交付必须在 backlog 账本留痕（record / start / resolve；v3 记账即写本会话批次日志，随 PR 提交 `backlog/log/<批次>.jsonl`）；账本一致性与租约对账由 `backlog-gate`（lint + doctor + verify-archive）机械校验，证据成立性靠 review。
6. 编码前先读规范：动手改代码前先加载并遵循 `docs/AGENTS.md` 与 `docs/standards/`（工程/文档/spec 三份），而非留到提交前才自审；凡脚本可查的新规同提交配门禁（G.3）。
<!-- END constitution -->
