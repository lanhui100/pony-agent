# CI 时间经济性 ADR 审阅报告（2026-12-16）

> 审阅对象：[`2026-12-16-ci-pipeline-time-economics-and-windows-split`](../../.agents/notes/proposed/process/2026-12-16-ci-pipeline-time-economics-and-windows-split.md)（分支 `docs/ci-pipeline-time-economics-adr` @ `8d086010`，基于 `main f9396e54`）。
> 审阅日期：2026-12-16。全部结论均为对仓库真实文件的实查，命令见文末附录。
> 结论：**有条件通过** —— 4 项 P1 需在进入 Phase 0 前回写 ADR 或补进 Phase 0 实测清单，P2 在对应阶段 PR 前落字。本报告作为该 ADR 的审阅证据随分支留档。

---

## 一句话结论

**方向认可、有条件通过**：四类根因（Windows 单体串行 / 平台职责错配 / 重复计算 / 本地 pre-push 偏科）判断属实，方案拓扑与 Alternatives 论证扎实；但有 **4 项 P1 需在进入 Phase 0 前写进 ADR 或补进 Phase 0 实测清单**，否则落地时要么第一枪打红，要么吃掉全部收益。

---

## 一、事实核查（ADR 引用 vs 仓库实况）

| ADR 说法 | 实查结果 | 判定 |
| :--- | :--- | :--- |
| `verify` 跑在单台 `windows-latest`，串行前端/check/clippy/Python/测试 | `ci.yml:55` 起单 job，步骤顺序一致 | ✅ |
| `ci.yml:144-165` 逐个调 ~10 次 clippy | 基线有 10 份基线文件（9 非 Tauri + src-tauri），9 个按包 `rust:lint:*` + `rust:lint` + `rust:lint:tauri`，`rust:lint:coverage` 为元校验不跑 clippy → 确为 **10 次 cargo clippy** | ✅ 精确 |
| `clippy-baseline-cli.json` 1,132 键中 `pony-cli` 仅 15 键 | linux 1132 / own 15，darwin 1101/15，win32 1097/15 | ✅ 精确 |
| `ci.yml:139,249` 的 `RUSTFLAGS=-D warnings` 覆盖 `rust-lld` | 139/249 行确为 `RUSTFLAGS: -D warnings`；`.cargo/config.toml:37` 为 `rust-lld`（`jobs=8` 在 :34） | ✅ |
| `check-clippy-baseline.mjs:495-496` 清空 RUSTFLAGS | 实为 **492-493**（`delete env.RUSTFLAGS` / `CARGO_ENCODED_RUSTFLAGS`），且未清 `CARGO_TARGET_*_RUSTFLAGS`（ADR 已提正确修法） | △ 行号漂移 3 行 |
| `cargo-lane.sh:296` 600s 硬超时 | 实为 **485-488** 行；且 timeout 只注入 `cargo test`/`nextest` 子命令（:343），**`cargo check` 无 600s 超时** | △ 行号错 + 作用面需写明 |
| `invoke-rust-target.mjs` 在 ubuntu 默认经 lane | `shouldUseLane()`：有 `build-budget.json` 且 `PONY_BUILD_LANE!=0` 且非 win32 → 是；`PONY_BUILD_LANE=0` 可关 | ✅ |
| `.cargo/config.toml` 的 `jobs=8` / `incremental=true` 未被 CI 覆盖 | `ci.yml` 全文 grep 无 `CARGO_INCREMENTAL`/`CARGO_BUILD_JOBS`/`PONY_BUILD_LANE` | ✅ |
| `GUARD_MIN_LIVE_RATIO = 0.5` | 第 73 行定义、第 934 行用于判「扫描面收缩」 | ✅ |
| `test:ui-guard` 重跑 4 个 spec、旧阈值 80/85/79/71 | `package.json:83` 确为 4 个 spec + 80/85/79/71 | ✅ |
| 「将 `useWorkspaceTurnEvents.ts`、`useWorkspaceCommandsAndShortcuts.ts` 加入 `vitest.config.ts` 的 include」 | 两个文件**已在 `test:ui-guard` 的 subset include 里**（`package.json:83`），但不在 `vitest.config.ts:33-47` 全量 include 里 → 表述应改成「把 subset 口径并回全量口径」，否则读起来像从零新增 | △ 表述歧义 |
| `test:coverage` 全量 207 spec | 按 vitest include 口径（排除 `tests/e2e`）实为 **193** 个文件 | △ 数字需重测或标注口径 |
| `tests/release-notes.spec.ts:352-399` 依赖真实 tag v0.1.113/v0.1.114 | 该区间确有 ①②③ 用例调用 `--to v0.1.114 --from v0.1.113` | ✅（所以 `fetch-depth:0 + fetch-tags:true` 必须保留，ADR 说对了） |
| `render_ansi.py:38-42` 硬编码 Linux 字体路径 | :38-42 确为 `/usr/share/fonts/truetype/...` 五条常量 | ✅ |
| Ruleset 必过项 = `verify` / `governance` / `release-check` | `gh api .../rules/branches/main` 返回 `required_status_checks` 恰为这三项 | ✅（所以 `core-platform-check` 改名/并入 `verify-linux` 不破合并门） |
| `target-check*` 命中 `.gitignore:44`、`git-guard.mjs:36`、`clean-targets.sh:45` | 三处全部命中；另需登记 `artifacts-status.sh:32` 的显式 DIRS 数组（ADR 已写） | ✅ |
| `test:v10-freeze` 的 V10-3 实测 231.6s | `scripts/v10-freeze.mjs` 头注释明写「单例 231.6s，占该文件 94.8%」 | ✅ |
| ADR 格式门 | 在 `8d086010` 上跑 `bash .agents/skills/write-adr/verify-note.sh` → **exit 0，全部通过** | ✅ |
| 状态栏写「基线 `main @ ff2a00b3`」，分支实际基于 `f9396e54` | `ff2a00b3..f9396e54` 对 `.github/ scripts/ .githooks/ .cargo/ vitest.config.ts package.json` 零差异；建议改成 `f9396e54` 或注明两者 CI 面等价 | △ 笔误 |

补充实查：`--exclude pony-agent` 的「未裁剪」说法属实（`ci.yml:140` 无 exclude，`ci.yml:253/255` 有）；`core-platform-check` 在 ubuntu 上确实只有 `--lib` 单测 + 2 个 PTY 用例（`ci.yml:280-308`），与 ADR 第 2 条根因一致。

---

## 二、P1 —— 进入 Phase 0 前必须修或必须补测

### P1-1 Windows 门控测试清单与「机械守卫」自相矛盾（会首跑即红）

全仓 `crates/**` + `src-tauri/tests` 中含 `cfg(windows)` / `cfg!(windows)` / `cfg(not(unix))` 的测试文件共 **33 个**。ADR 给的 Windows 测试面（`tools_stop_suite` 全量 + `--lib` + 若干 filter）覆盖了大多数，但有 **2 个已存在的门控文件不在任何 filter 里**：

- `crates/pony-agent-core/tests/session_storage_suite/session_log_wiring.rs:109`（`#[cfg(not(unix))]` 空分支）
- `crates/pony-agent-core/tests/runtime_suite/wave42_global_config.rs:1044`（`#[cfg(not(unix))]` 显式跳过）

这两个文件都没被 ADR 在 `session_storage_suite` / `runtime_suite` 的 filter 列表点到。而按 §5 的守卫设计（「扫描含 cfg(...) 的文件，断言其所属测试目标/filter 已列入 Windows 清单」），守卫上线 **第一天就会红**，或者被迫放宽成文件级白名单 → 守卫退化。

修法二选一，写进 ADR：
- 把 `session_log_wiring`、`wave42_global_config` 的 filter 明确补入 Windows 清单（若它们确需 Windows 执行）；
- 或把守卫口径改成「**存在 Windows 专属断言**（非空 no-op 分支）的门控才强制入清单」，并在脚本里写死判据与正负样本 spec。

### P1-2 新槽位 `target-check-clippy` 没有缓存契约，会直接吃掉收益

现状 `ci.yml:84-97` 只有两份 rust-cache 映射：`v0-rust-check → target-check`、`v0-rust-test → target-test`。ADR 新增 `target-check-clippy` 槽位并登记了 `.gitignore`/`git-guard`/`clean-targets`/`invoke-rust-target`/`artifacts-status`，但 **§3/§4 没有一句话说这个槽位怎么缓存**。

后果：每个 PR 的 Clippy 步骤都在全新槽位里冷编「workspace 依赖闭包 + 7 个 crate」；Windows 上这一冷编 ≈ 8–12 分钟，正好把 35–50% 计费降幅与 ≤12 分钟墙钟目标全部抵掉；同时多出一份 ~1–2G 级缓存占用（AGENTS.md 已警告产物预算）。

必须补进 ADR：`Swatinem/rust-cache@v2` 加 `prefix-key: v0-rust-clippy` + `workspaces: . -> target-check-clippy`，并在 Phase 0 实测「冷编墙钟 + 缓存命中墙钟 + 缓存体积」。

### P1-3 与既有 ADR 的冲突/演化未交代（违反「每个事实一个家」）

1. **`2026-12-15-pause-macos-ci-matrix`（implemented，1 天前）** 的 Alternatives rejected 明写「改成 `workflow_dispatch`/**定时夜跑 macOS**：落选。夜跑仍消耗 macOS 分钟并维护一份无人回应的夜间红灯信号」；且其 Decision #2 承诺「恢复 macOS = 零代码，只需在 Variables 加 `CI_MACOS_ENABLED=true`」。本 ADR 的 L5 却把「可选 `macos-latest`」放回定时任务，并且把 PR 矩阵里的 `core-platform-check` 整 job 改名，等于一天内反转了上一条决策的落选理由。
   → 必须在本 ADR 显式写：**supersede / 修订** `2026-12-15-pause-macos-ci-matrix`，说明 L5 macOS 是否常开、`CI_MACOS_ENABLED` 开关语义迁移到哪个 job，并同提交更新那条 ADR 的状态与 `.meta/lints/README.md` 里「darwin 分册无值守」的两处说明。
2. **`2026-11-20-ci-scope-split` 约束 #1**：「`verify` 仍是同一个 job、仍必然出现并 success」是那篇 ADR 明文要求「改机制前必读」的约束。本方案把 `verify` 换成「ubuntu 聚合 job 替换原 verify」，语义等价但机制变了 → 需在本 ADR 写一行「已经演化该约束，fail-closed 聚合语义承接」。
3. `pr-review.yml` 以 `workflow_run: workflows:["CI"] + conclusion=='success'` 触发（`pr-review.yml:11-13,136-138`）：聚合 job 仍叫 `verify`、仍在 CI 工作流内，链路成立；但需顺带确认 `concurrency` 的 `cancel-in-progress` 不会让聚合 job 在取消后留下 stuck required check（建议聚合 job 用 `if: always() && !cancelled()` 已是正确写法，ADR 已写，✅）。

### P1-4 `--exclude pony-test-support` 被误加到 `cargo check`，静默缩小 deny-warnings 面

ADR 的 `verify-linux` 段写 `cargo check --workspace --exclude pony-test-support --lib --bins`。现状 `ci.yml:140/253` 是全 workspace **包含** `pony-test-support` 的。排除 `pony-test-support` 的正当理由只在 Clippy 一侧（`pony-protocol/test-support` feature unification 会破坏生产隔离不变量），对 `cargo check -D warnings` 没有同样理由。

→ 要么只在 Clippy 命令里 `--exclude`，`cargo check` 保持全量；要么在 ADR 写明该 crate 的 deny-warnings 由哪条命令替代看守（否则属于「门禁零降级」验收项的自破）。

---

## 三、P2 —— 建议修改（不阻断 Phase 0，但应在 Phase 1 PR 前落字）

1. **行号与数字纠偏**：`cargo-lane.sh` 超时 `485-488`（且只对 `test`/`nextest` 生效，`check` 无超时）；`childEnv()` 在 `check-clippy-baseline.mjs:492-493`；spec 文件数 193（vitest include 口径，排除 `tests/e2e`）；`test:ui-guard` 两个 composable 的表述改为「subset 口径并回全量」。
2. **Clippy 收敛的 feature-unification 面比 ADR 写的更宽**：单条 `cargo clippy --workspace ...` 会统一整个 workspace 的 feature set（不止 `pony-test-support` 与 `src-tauri` 两处）。建议 Phase 2 先跑一次 `rust:lint:json` 全量对照旧 9 份基线做逐键 diff（新增键必须人工 review，`--allow-growth` 不得批量放行），再切基线。
3. **聚合 `verify` 的 fail-closed 交叉断言要写成矩阵**：flag=true/false × 6 子 job 的期望（success / skipped）写死为表，并配一份负样本 spec（像 `.meta/gates/` 现有做法），否则「禁止非法 skipped」只是口头约定。
4. **`pre-push` 的两个未定义边界**：
   - `git merge-base "$local_sha" origin/main` 在无 `origin/main`、浅克隆或非 main 目标分支（push 到别的 remote/分支）时会算错或失败 → 需写明 fail-closed 行为（算不出就退回 `check:fast` 或明确告警跳过，不得静默放行）；
   - `--non-blocking` 目前只设计了 `flock -n`，但 `cargo-lane.sh` 在无 flock 的平台（macOS）走 mkdir 锁路径 → 两路都要支持非阻塞探测。
5. **新增 `nightly-regression.yml` 会撞 Actions 事件策略白名单**（今天刚踩的坑）：本分支之外的 `main`（`fix/actions-policy-workflow-run`）刚落地 `scripts/actions-policy-check.mjs`，`GUARDED_WORKFLOWS = [".github/workflows/pr-review.yml"]`。新增含 `schedule`/`push` 的工作流上线前，先手工核一次仓库 `restrict_action_events` 白名单（避免重演 #298 的 `workflow_run` 15 次 startup_failure），并把新工作流纳入该守卫表。
6. **Windows job 去掉 `npm ci`/`npm run build` 需实测背书**：`src-tauri/tauri.conf.json:10` 的 `frontendDist: ../dist` 与 `beforeBuildCommand` 只在真实打包/`tauri` CLI 路径用，`src-tauri/tests/` 五个文件 grep 无 `dist` 引用 → 静态看风险低，但现 `ci.yml` 在 `needs_tauri` 时明确跑 `npm ci + npm run build`（注释写「供后续 Tauri 集成与回归复用」）。务必把「W1/W2 去掉该步骤后 `pony-agent` 全量 nextest 仍绿」列入 Phase 0 实测项。

---

## 四、审阅给出的「验证方案」（比 ADR 的 4 项 Phase 0 多点 3 项）

Phase 0 建议实测 **7 项**，每项留下可复跑的收据（run id / 命令 / 墙钟 / 计费分钟）：

1. Linux 全量 `tui_suite`（含 `tui_audit_*`）通过性与墙钟 —— 决定 `verify-linux` 能否吃下跨平台全量；
2. Windows W1 vs W2 真实墙钟与计费（含 runner 启动固定开销）；
3. Windows Defender 排除收益（best-effort try/catch 是否值得保留）；
4. `target-check-clippy` 隔离前后：依赖重编次数、缓存体积、**冷编 + 命中两种墙钟（新增）**；
5. **Windows 去掉 `npm ci`/`npm run build` 后 `needs_tauri` 全量测试通过性（新增）**；
6. **聚合 `verify` 在 4 种形态（docs-only / 纯前端 / 全量 Rust / PR 中途取消）下的 skipped 断言真实值（新增）**；
7. **新 `nightly-regression.yml` 的 `schedule` 事件在仓库策略下能否启动（新增，人工触发一次 workflow_dispatch 兜底）**。

分阶段落地额外要求：
- Phase 1/2/3 每个 PR 里，**受影响旧 ADR**（`2026-12-15-pause-macos-ci-matrix`、`2026-11-20-ci-scope-split`、`.meta/lints/README.md`）同提交更新；
- Phase 1 PR 必过：`actionlint`、`npm run adr:check`、`scripts/actions-policy-check.mjs` 自检、ruleset 三项名称不变；
- 台账按 v3 约定记 `backlog/log/<批次>.jsonl`（record/resolve），不回写他人批次。

---

## 附录：核查命令（可复跑）

```bash
git fetch origin docs/ci-pipeline-time-economics-adr
git show 8d086010:.agents/notes/proposed/process/2026-12-16-ci-pipeline-time-economics-and-windows-split.md
git show f9396e54:.github/workflows/ci.yml | grep -n 'Clippy\|RUSTFLAGS\|invoke-rust-target'
git show f9396e54:package.json | grep -n '"test:\|"rust:lint'
git show f9396e54:vitest.config.ts | sed -n '28,75p'
git show f9396e54:scripts/check-clippy-baseline.mjs | grep -n 'GUARD_MIN_LIVE_RATIO\|delete env\.\|childEnv'
git show f9396e54:scripts/cargo-lane.sh | grep -n 'TEST_TIMEOUT\|CARGO_SUBCMD'
git grep -l -E 'cfg\(windows\)|cfg!\(windows\)|cfg\(not\(unix\)\)' f9396e54 -- 'crates/**/tests/**' 'src-tauri/tests/**'
gh api repos/lanhui100/pony-agent/rules/branches/main
bash .agents/skills/write-adr/verify-note.sh   # 在 8d086010 检出上跑，exit 0
```
