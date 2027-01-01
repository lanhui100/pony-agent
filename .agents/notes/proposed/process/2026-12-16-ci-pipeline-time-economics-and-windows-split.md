# Agent Note: 全链路 CI/CD 与本地门禁时间经济性分层及 Windows 专属拆分

Status: proposed

> **方案状态（2026-12-16，v4 审阅回写定稿）**：基线 `main` @ `f9396e54`（与 `ff2a00b3` 在 `.github/`、`scripts/`、`.githooks/`、`.cargo/`、`vitest.config.ts`、`package.json` 零差异）。本方案已吸收三轮审核意见——两路独立子智能体对抗式审核 + 仓库实查审阅报告（[`docs/audit/adr-ci-pipeline-time-economics-review-2026-12-16.md`](../../../docs/audit/adr-ci-pipeline-time-economics-review-2026-12-16.md)，4 项 P1 与 6 项 P2 全部回写闭环）。待 Phase 0 七项实测与 Phase 1–3 落地后再按流程迁移至 `implemented/process/`。
>
> **关联旧 ADR 演进声明**：
> - **承接并演化 [`2026-11-20-ci-scope-split`](../../implemented/process/2026-11-20-ci-scope-split.md)**（约束 #1）：`verify` 从单台 Windows job 演进为 `ubuntu-latest` fail-closed 聚合门禁，Ruleset 必过项（`verify` / `governance` / `release-check`）及「必过即出现且 success」语义完全承接；
> - **承接并修订 [`2026-12-15-pause-macos-ci-matrix`](../../implemented/process/2026-12-15-pause-macos-ci-matrix.md)**：尊重其「不跑 macOS 定时夜跑」的既定决策，**不将 macOS 放进 L5 定时任务**；原 `core-platform-check` 的 `CI_MACOS_ENABLED=true` 零代码恢复开关迁移至 `ci.yml` 独立条件 job `verify-macos`（缺省关闭，零代码一键恢复），Phase 1 PR 同步更新该旧 ADR 与 `.meta/lints/README.md`。

## Problem

当前 `.github/workflows/ci.yml` 的必过门禁 `verify` 在全量 PR 上耗时约 **30 分钟**，且本地钩子与远端 CI 之间缺乏统一的时间经济性分工。对照 `main`（`f9396e54`）的 `ci.yml`、`.githooks/`、`scripts/check-clippy-baseline.mjs`、`scripts/v10-freeze.mjs`、`scripts/cargo-lane.sh`、`vitest.config.ts`、`.cargo/config.toml`，核心根因集中在五处：

1. **单体 Windows 串行瓶颈**：`ci.yml:55` 起 `verify` 跑在单台 `windows-latest` 上，串行执行「全部前端构建与 3 套 Vitest」→「全工作区 `cargo check`」→「10 次独立 `cargo clippy`」→「Python 依赖裸装」→「5 段 Rust 测试（nextest + `--doc` + 同进程回归 + TUI/CLI + Tauri）」，同时拉取/上传 `v0-rust-check` 和 `v0-rust-test` 两份大缓存。
2. **平台职责错配**：
   - 平台无关的 Node/Vitest 任务全压在 Windows（I/O 与进程创建更慢，且 GitHub Actions 分钟计费为 Linux 的 2 倍）。
   - `ubuntu-latest` 的 `core-platform-check`（`ci.yml:280-308`）仅跑 `--lib` 单测与 2 个 PTY 用例，把大量纯跨平台集成测试（`observability_suite`、`session_storage_suite` 主体、`acp_suite` 主体、`tui_audit_*`）和 `cargo test --doc`（Windows 上每个 doctest 单独编译链接 `.exe`）全丢给 Windows。
3. **重复计算与隐藏重编放大器**：
   - **Clippy 10 次串行调度且基线高度重复记账**：`ci.yml:144-165` 逐个调用 10 次 `cargo clippy -p <pkg>`（不带 `--no-deps`），导致 10 份基线反复统计同一批上游依赖 crate（如 `clippy-baseline-cli.json` 的 linux 1,132 键中 `pony-cli` 自身仅 15 键，win32 1,097/15）。
   - **`target-check` 内 `RUSTFLAGS` 指纹分叉与 `rust-lld` 失效**：`ci.yml:139,249` 给 `cargo check` 设 `RUSTFLAGS=-D warnings`，会覆盖 `.cargo/config.toml:37` 的 Windows `linker=rust-lld` 配置（proc-macro/build-script 静默回退到慢速 `link.exe`），紧接着 `scripts/check-clippy-baseline.mjs:492-493` 清空 `RUSTFLAGS` / `CARGO_ENCODED_RUSTFLAGS`，导致第三方依赖 `.rmeta` 在同一槽位内二次编译且缓存体积翻倍。
   - **前端 3 重重跑**：`test:coverage`（按 `vitest.config.ts` include 口径排除 `tests/e2e` 共 **193** 个 spec，已含 V10-1/V10-2/V10-4）→ `test:ui-guard`（`package.json:83`，重跑 4 个核心 UI spec）→ `test:v10-freeze`（打开 `PDS_V10_FULL_SUITE=1` 触发 V10-3 串行再跑一遍全量 Vitest，实测单例 231.6s）。
   - **Tauri 检查未裁剪**：`ci.yml:140` 未像 `ci.yml:253,255` 那样在 `needs_tauri != 'true'` 时加 `--exclude pony-agent`。
4. **CI Runner 配置缺陷**：`.cargo/config.toml:34` 默认开启 `jobs = 8` 且 profile 设 `incremental = true`，`ci.yml` 未设置 `CARGO_INCREMENTAL=0`、`CARGO_BUILD_JOBS=4` 与 `PONY_BUILD_LANE=0`；`ubuntu-latest` 上 `invoke-rust-target.mjs` 默认经 `scripts/cargo-lane.sh` 执行，对 `cargo test`/`nextest` 子命令注入 `600s` 硬超时（`cargo-lane.sh:35,306-309,485-488`，`cargo check` 无超时），大套件冷编测试存在 600s 误杀风险。
5. **本地 `pre-push` 偏科**：`.githooks/pre-push` 无条件只跑 `npm run typecheck`，改纯 Rust 既白跑前端、又不拦截最常见的 Rust 编译错误。

## Proposal

建立从 `pre-commit` 到 `nightly` 的**五层时间经济性门禁体系**，按平台职责拆分 CI 并行拓扑，并严守 fail-closed 零降级底线。

### 1. 五层全链路时间经济性分工

| 层级 | 触发时机 | 时间预算 | 运行环境 | 职责与核心门禁 |
| :--- | :--- | :--- | :--- | :--- |
| **L1 `pre-commit`** | 每次 `git commit` | 1–3 秒 | 本地 | 保持现状：`adr-verify.sh` + `git-guard.mjs pre-commit` + `backlog-gate.sh` |
| **L2 `pre-push`** | 每次 `git push` | 5–15 秒 | 本地 | `git-guard.mjs pre-push` + 基于缓存 stdin 的变更面动态路由（非阻塞，支持 `flock` 与 `mkdir` 双锁路径） |
| **L3 PR 快速门** | PR / push | 1–3 分钟 | `ubuntu-latest` | 既有 `ponygo-governance`、`observability-gate`、`changes` + 新增 `verify-frontend`（`npm ci` + `frontend:layering` + `build` + `test:coverage`（含 V10-1/2/4）+ 重锚版 `check-ui-guard-coverage.mjs`） |
| **L4 PR 并行主门禁** | PR / push | 8–12 分钟 | Ubuntu + Windows 并行（+ 按需 macOS 开关） | `verify-linux`（跨平台全量）‖ Windows 专属验证（Phase 0 实测拍板单 job W1 或双 job W2）‖ `release-check`（无 job 级 `if:`）‖ `verify-macos`（`vars.CI_MACOS_ENABLED == 'true'`）→ 轻量聚合 job `verify`（`ubuntu-latest`, 10s） |
| **L5 低频重回归** | `push: main` / 每日定时 / 手动 | 20–30 分钟 | Ubuntu + Windows（不含 macOS） | V10-3 串行全量复跑（`test:v10-freeze`，挂 `push: main` + 定时）+ Windows 全量非专属集成套件与 `--doc` 每日兜底 |

### 2. L2 `pre-push` 精确变更面动态路由（`.githooks/pre-push` + `scripts/cargo-lane.sh`）

1. **缓存 stdin 防耗尽**：入口先执行 `PUSH_REFS="$(cat)"`，通过管道喂给 `node scripts/git-guard.mjs pre-push` 执行既有推送纪律校验。
2. **精准跳过与 fail-safe diff**：逐行解析 `<local_ref> <local_sha> <remote_ref> <remote_sha>`：
   - 全部记录为纯删除（`local_sha` 全 0）或纯 Tag 推送（`local_ref` 或 `remote_ref` 匹配 `refs/tags/*`）时直接放行；
   - 已有远端分支用 `remote_sha..local_sha`，首次推送新分支用 `git merge-base "$local_sha" origin/main` 计算变更文件列表送入 `ci-scope` 分类逻辑；
   - **未定义边界处理（fail-safe，不得静默放行）**：若无 `origin/main`、浅克隆或推送至非 main 目标分支导致 `merge-base` 失败，明确打印告警并退化执行 `npm run check:fast`（或由环境变量 `PONY_SKIP_PUSH_RUST_CHECK=1` 显式跳过），绝不静默当纯文档放行。
3. **动态路由与双锁非阻塞护栏**：
   - 纯文档改动直接放行（< 1s）；改前端且存在 `node_modules` 时执行 `npm run typecheck`。
   - 改 Rust 时：若 `target-check` 不存在（冷 worktree）则打印提示并跳过；为 `scripts/cargo-lane.sh` 新增 `--non-blocking` 与环境变量 `PONY_BUILD_LANE_NONBLOCKING=1`，**同时支持 `flock -n` 与无 flock 平台（macOS）的 POSIX `mkdir` 原子锁单次尝试**（`cargo-lane.sh:87-99`）并跳过 300s 负载等待——锁被占或高负载时打印告警立即跳过，严禁卡死 `git push`。
   - 涉及 1–4 个 crate 且未改根 `Cargo.toml`/`Cargo.lock` 时单次跑受影响 crate 的 `cargo check -p <crates> --lib`；超出范围降级为 `npm run check:fast`。

### 3. CI 拓扑拆分与 Fail-Closed 聚合契约（`.github/workflows/ci.yml`）

- **`verify-frontend`（`ubuntu-latest`）**
  - 触发条件（fail-closed 否定式）：`if: needs.changes.outputs.needs_frontend != 'false' || needs.changes.outputs.needs_tauri != 'false'`。
  - Checkout：**必须保持 `fetch-depth: 0` + `fetch-tags: true`**（保护 `tests/release-notes.spec.ts:352-399` 对真实历史 tag `v0.1.113`/`v0.1.114` 的验证）。
  - 步骤：`npm ci` → `frontend:layering` → `npm run build` → `npm run test:coverage`（已含 V10-1/V10-2/V10-4）→ `node scripts/check-ui-guard-coverage.mjs`。
- **`verify-linux`（取代原 `core-platform-check` Ubuntu 分支，`ubuntu-latest`）**
  - 触发条件：`if: needs.changes.outputs.needs_rust != 'false'`。
  - Checkout 与环境：`fetch-depth: 1`；job 级 `env` 设置 **`CARGO_INCREMENTAL: "0"`、`PONY_BUILD_LANE: "0"`、`CARGO_BUILD_JOBS: "4"`**。
  - 依赖与缓存：挂载 `v0-rust-check`（`target-check`）、**`v0-rust-clippy`（`target-check-clippy`）** 与 `v0-rust-test`（`target-test`）；安装 `cargo-nextest` + Linux 系统依赖 + `setup-python@v5`（3.11，`cache: pip`，仅 `needs_tui != 'false' || needs_cli != 'false'` 时装 `pillow fonttools`；`tools/tui-audit/render_ansi.py:38-42` 硬编码 Linux 字体路径）。
  - **Check（保持全量含 `pony-test-support`，绝不缩小 deny-warnings 面）**：`needs_tauri != 'false'` 时执行 `cargo check --workspace --lib --bins`；`needs_tauri == 'false'` 时仅排除 `pony-agent`（`cargo check --workspace --exclude pony-agent --lib --bins`）。
  - **Clippy**：`rust:lint:selftest` + 收敛后的 `platforms.linux` Clippy（仅 Clippy 排除 `pony-test-support`，走 `target-check-clippy`）+ `rust:lint:coverage`。
  - **全量跨平台测试**：`needs_core != 'false'` 跑 7 个 core crate 全量 `nextest` + `cargo test --doc` + 同进程防污染回归（`runtime_suite` + `tools_stop_suite wave37_tool_surface`）；`needs_tui != 'false' || needs_cli != 'false'` 跑 `pony-tui` / `pony-cli` 全量 `nextest`（含 `tui_audit_*` 与 Linux PTY 族）；`needs_tauri != 'false'` 跑 `pony-agent` 全量 `nextest`。
- **Windows 专属验证（`windows-latest`）**
  - 触发条件：严格门控于 `if: needs.changes.outputs.needs_rust != 'false'`（纯前端/纯文档 PR 绝不启动 Windows runner；版本一致性本体已由 `ponygo-governance` 在 Ubuntu 必跑，`check-version-sync.ps1` 仅随 Windows job 顺带验薄壳入口）。
  - 拓扑选型：Phase 0 实测对比 **W1（单台瘦身 `verify-win`）** 与 **W2（并行 `verify-win-check` + `verify-win-test`）** 的墙钟与计费；若 W1 已 ≤ 10 分钟则用 W1，否则用 W2。
  - 缓存与环境：`fetch-depth: 1`、`CARGO_INCREMENTAL: "0"`，不安装 Python/Pillow/fontTools，去掉 `npm ci`/`npm run build`（经 Phase 0 #5 实测背书）；挂 `v0-rust-check`、`v0-rust-clippy`（`target-check-clippy`）与 `v0-rust-test`；Defender 排除使用 `$env:GITHUB_WORKSPACE`、`Join-Path $env:USERPROFILE '.cargo'` 与 `try/catch` best-effort 容错（Phase 0 #3 实测有效才保留）。
  - **Windows Check（含 `pony-test-support`，不缩面）& Clippy**：`./scripts/check-version-sync.ps1` + `cargo check`（step 级 env 设 `CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="-C linker=rust-lld -D warnings"` 保住 `rust-lld`，`needs_tauri == 'false'` 时仅 `--exclude pony-agent`）+ 收敛后的 `platforms.win32` Clippy（走 `target-check-clippy`）+ `rust:lint:coverage`。
  - **完整 Windows 专属测试面**（覆盖全仓 33 个含 `cfg(windows)` / `cfg!(windows)` / `cfg(not(unix))` 测试文件中的全部 31 个非空分支文件；其余 2 个空 no-op 跳过分支见 §5 守卫口径）：
    - `needs_core != 'false'`：`pony-tools`/`pony-acp`/`pony-provider`/`pony-storage`/`pony-agent-core` 的 `--lib`；`tools_stop_suite` 全量；`session_storage_suite` 的 `p1_multiprocess_writers|storage_stage0_busy_locked_retry|test_support_data_dir_isolation`（Win32 `LockFileEx` 跨进程锁与 `SQLITE_BUSY` 写锁重试）；`runtime_suite` 的 `skill_invocation_policy_contract|teammate_git_identity|default_workspace_red_phase|wave58_singleton_isolation`；`acp_suite` 的 `acp_capabilities_contract`（B230 verbatim 路径）；`p0_infra_foundation`。
    - `needs_tui != 'false'`：`pony-tui --lib` + `tui_suite` 的 `tui_dialog_wave39|tui_render_layout`。
    - `needs_cli != 'false'`：`cli_suite` 的 `ponycli_e2e_regression`。
    - `needs_tauri != 'false'`：`pony-agent` 全量（lib + 5 个宿主回归）。
- **`verify-macos`（`macos-latest`，承接 `2026-12-15-pause-macos-ci-matrix`）**：`if: vars.CI_MACOS_ENABLED == 'true' && needs.changes.outputs.needs_rust != 'false'`，缺省不触发，保持「新增仓库变量零代码恢复 macOS」承诺。
- **`release-check`（`ubuntu-latest`）**：Ruleset 必过项，**严格禁止添加 job 级 `if:`**；补齐 `fetch-depth: 1`、`CARGO_INCREMENTAL: "0"`、`PONY_BUILD_LANE: "0"`、`CARGO_BUILD_JOBS: "4"`。
- **聚合门禁 `verify`（`ubuntu-latest`，约 10s）**：`if: ${{ always() && !cancelled() }}`，由独立脚本（附负样本 `.spec.mjs`，同 `.meta/gates/` 风格）按下方**死锁真值矩阵**校验：

| 上游 Job | `needs_rust=false, needs_frontend=false, needs_tauri=false`（docs-only） | `needs_rust=false, needs_frontend=true`（纯前端） | `needs_rust=true`（全量/含后端） | 任何非法/空 flag 或 `failure`/`cancelled` |
| :--- | :--- | :--- | :--- | :--- |
| `changes` | 必须 `success` | 必须 `success` | 必须 `success` | **立即 exit 1** |
| `verify-frontend` | 允许 `skipped` / `success` | **必须 `success`** | `needs_frontend \|\| needs_tauri` 为真则**必须 `success`** | **立即 exit 1** |
| `verify-linux` | 允许 `skipped` / `success` | 允许 `skipped` / `success` | **必须 `success`** | **立即 exit 1** |
| Windows job（W1/W2） | 允许 `skipped` / `success` | 允许 `skipped` / `success` | **必须 `success`** | **立即 exit 1** |
| `release-check` | **必须 `success`** | **必须 `success`** | **必须 `success`** | **立即 exit 1** |
| `verify-macos` | 允许 `skipped` / `success` | 允许 `skipped` / `success` | 仅 `CI_MACOS_ENABLED=='true'` 时必须 `success`，否则允许 `skipped` | **立即 exit 1** |

### 4. Clippy 2 分册收敛与 `target-check-clippy` 缓存契约

- **收敛为 2 份去重基线**：仅 Clippy 脚本常量强制写死 `--exclude pony-test-support`（阻断 `pony-protocol/test-support` feature unification）；将 9 份非 Tauri 传递依赖基线收敛为 1 份 `scripts/clippy-baseline-workspace.json`（固定命令 `cargo clippy --workspace --exclude pony-test-support --exclude pony-agent --lib --bins`，同时隔离 `src-tauri` 的 `tokio/full`），保留 `scripts/clippy-baseline-src-tauri.json` 仅在 `needs_tauri != 'false'` 时按需执行；同步更新 `rust:lint:coverage` 并保留全部既有反 fail-open 护栏（含 `GUARD_MIN_LIVE_RATIO = 0.5`）。
- **Feature-Unification 切换闸门（Phase 2 必做）**：单条 `cargo clippy --workspace ...` 会统一整个非 Tauri workspace 的 feature set（不止 `pony-test-support` 与 `src-tauri`）。切换基线前，必须在 Linux 与 Windows 上跑一次 `rust:lint:json` 与旧 9 份基线做逐键 diff，**任何新增键均需人工 review，严禁批量 `--allow-growth` 放行**。
- **`target-check-clippy` 槽位与显式缓存契约**：
  - 槽位命名 `target-check-clippy`（天然命中 `.gitignore:44`、`scripts/git-guard.mjs:36`、`scripts/clean-targets.sh:45` 的 `target-check*` 规则，同步登记到 `scripts/invoke-rust-target.{mjs,ps1}`、`tests/invoke-rust-target-slots.spec.ts` 与 `scripts/artifacts-status.sh:32`）。
  - **CI 显式缓存映射**：原提案为在 `verify-linux` 与 Windows job 中均配置 `Swatinem/rust-cache@v2`：`prefix-key: v0-rust-clippy`，`workspaces: . -> target-check-clippy`（绝不让 Clippy 槽位每次 PR 冷编）；该映射已由 [ADR 2027-01-01 CI/发版流水线缓存合并、主干预热、可选 sccache 与 release 瘦身](../../implemented/process/2027-01-01-ci-release-pipeline-cache-warm-and-strip.md) 取代——`verify-linux` / `verify-win` / `verify-macos` 合并为单步 `prefix-key: v1-rust-verify`，`workspaces` 同时覆盖 `target-check`、`target-check-clippy` 与 `target-test`（macOS 只覆盖前两者）。
  - 保持 `CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS` 严格为 `cargo check` 的 step 级 env，并在 `scripts/check-clippy-baseline.mjs:488` 的 `childEnv()` 中防御性删除所有 `/^CARGO_TARGET_.*_RUSTFLAGS$/`。

### 5. 前端覆盖率去重、L5 低频回归与机械防漏检守卫

- **`ui-guard` 防稀释重锚**：将 `test:ui-guard`（`package.json:83`）subset include 中的 `useWorkspaceTurnEvents.ts` 与 `useWorkspaceCommandsAndShortcuts.ts` **并回 `vitest.config.ts` 全量 include** 并重锚全局阈值；新增 `scripts/check-ui-guard-coverage.mjs`（附 `.spec.mjs`）消费 `coverage/vitest/coverage-summary.json`，严禁沿用旧 4-spec 阈值 `80/85/79/71`，按全量 193-spec 实测值上调重锚 6 文件聚合阈值并为这 2 个 composable 设单文件底线；保留 `npm run test:ui-guard` 供本地单跑。
- **L5 `.github/workflows/nightly-regression.yml` 与事件白名单核验**：
  - 显式修订 B1795831357586：V10-1/2/4 继续留在 PR 级 `verify-frontend`，仅将 231.6s 的 V10-3（`npm run test:v10-freeze`）迁至 `push: main` + 每日 UTC 19:00 定时；同时每日定时跑 Windows 全量非专属集成套件 + `--doc` 兜底（不含 macOS）。
  - **Actions 事件策略守卫**：上线前先核验仓库 `restrict_action_events` 白名单支持 `schedule` / `push` / `workflow_dispatch`，并将 `.github/workflows/nightly-regression.yml` 纳入 `scripts/actions-policy-check.mjs` 的 `GUARDED_WORKFLOWS`，避免 `startup_failure`。
- **Windows 门控测试机械守卫（避免空 no-op 分支首跑即红）**：
  - 新增守卫脚本接入 `ponygo-governance`，扫描 `crates/**/tests/` 与 `src-tauri/tests/` 中的 `cfg(windows)` / `cfg!(windows)` / `cfg(not(unix))`；
  - **精确判据**：仅对**存在非空 Windows 专属逻辑/断言**的门控文件强制要求被 `ci.yml` Windows 清单覆盖；对纯空跳过桩（如 `session_log_wiring.rs:109` 与 `wave42_global_config.rs:1044` 的 `#[cfg(not(unix))] { let _ = ...; }`）按静态块结构识别并豁免，同时配正负样本 `.spec.mjs` 防止守卫退化。

### 6. Phase 0 七项实测验证与分阶段实施

**Phase 0（前置实测，每项留存 run id / 命令 / 墙钟 / 计费分钟收据）**：
1. Linux 全量 `tui_suite`（含 `tui_audit_*`）通过性与墙钟；
2. Windows W1（单瘦身 job）vs W2（双并行 job）真实墙钟与计费（含 runner 启动固定开销）；
3. Windows Defender 排除收益（best-effort `try/catch` 是否值得保留）；
4. `target-check-clippy` 隔离前后：依赖重编次数、缓存体积、**冷编 + 缓存命中两种墙钟**；
5. **Windows 去掉 `npm ci`/`npm run build` 后 `needs_tauri` 全量 `pony-agent` nextest 通过性**；
6. **聚合 `verify` 在 4 种形态（docs-only / 纯前端 / 全量 Rust / PR 中途取消）下的真值矩阵实测**；
7. **`nightly-regression.yml` 的 `schedule` 与 `workflow_dispatch` 在仓库事件策略白名单下的真实启动验证**。

**分阶段 PR 落地与伴随检查**：
- **Phase 1（PR 1：CI 拓扑重构、Windows 瘦身、前端去重与 L5）**：拆分 `verify-frontend`、`verify-linux`、Windows 专属 job（W1/W2）、`verify-macos` 及 fail-closed 聚合 `verify`（含真值矩阵 `.spec.mjs`）；落地 `CARGO_INCREMENTAL=0` / `PONY_BUILD_LANE=0` / `CARGO_BUILD_JOBS=4` / `rust-lld` 修复 / `--exclude pony-agent` / 纯 Rust `fetch-depth: 1` / 重锚 `check-ui-guard-coverage.mjs` / `nightly-regression.yml`（接入 `actions-policy-check.mjs`）；**同提交更新** `2026-12-15-pause-macos-ci-matrix`、`2026-11-20-ci-scope-split` 与 `.meta/lints/README.md`。必过：`actionlint`、`npm run adr:check`、`scripts/actions-policy-check.mjs` 自检、Ruleset 三项名称不变。
- **Phase 2（PR 2：Clippy 2 分册收敛）**：升级 `scripts/check-clippy-baseline.mjs`（仅 Clippy `--exclude pony-test-support`、`childEnv()` 清空 `/^CARGO_TARGET_.*_RUSTFLAGS$/`），先做全量逐键 diff 审核，再收敛为 2 份基线并登记 `target-check-clippy` 槽位与 `v0-rust-clippy` 缓存。
- **Phase 3（PR 3：`pre-push` 动态路由 + Windows 门控测试守卫）**：升级 `.githooks/pre-push` 与 `scripts/cargo-lane.sh --non-blocking`（`flock` + `mkdir` 双锁）；上线 Windows 门控测试守卫脚本及正负样本 spec。
- **台账规范**：按 v3 约定记录至独立 `backlog/log/<批次>.jsonl`（record/resolve），不回写他人批次。

## Alternatives considered

- **方案 A：五层时间经济性分工 + Ubuntu 跨平台全量 / Windows 专属瘦身 + Clippy 2 分册收敛（`target-check-clippy` 独立缓存）+ fail-closed 聚合 `verify`（推荐）**。同时解决 PR 墙钟耗时、Windows 2x 计费、缓存二次编译与本地 `pre-push` 偏科四类根因，且通过机械守卫与 L5 每日回归保证零漏检。
- **方案 B：不改 job 拓扑，仅在原单体 Windows `verify` 内做微调（`CARGO_INCREMENTAL=0` + Defender 排除 + `--exclude pony-agent`）**。改动最小，但落选：前端与跨平台全量测试仍串行卡在 Windows 关键路径上，墙钟时间最多压到 20–24 分钟，无法解决平台职责错配与 2x 计费问题。
- **方案 C：保留 10 份现有 Clippy 传递依赖基线，仅用单次 `cargo clippy --workspace` 按包分桶核对**。否决：现有 10 份基线均含传递依赖闭包，按包分桶会立刻击穿 `GUARD_MIN_LIVE_RATIO = 0.5` 报 exit 2，且未排除 `pony-test-support` 会触发 `pony-protocol/test-support` feature unification 破坏生产隔离不变量。
- **方案 D：把全量 Clippy 与核心集成测试前移到 `pre-push`**。否决：将推送耗时拉长到分钟级并叠加 `cargo-lane.sh` 锁等待，必然诱发习惯性 `--no-verify`，使本地门禁形同虚设。
- **方案 E：将 macOS 检查迁入 L5 定时夜跑**。否决：与 `2026-12-15-pause-macos-ci-matrix` 已落地的决策冲突（当前无 macOS 发版计划，夜跑仍消耗配额并制造无人回应的夜间红灯）；改为在 `ci.yml` 保留 `CI_MACOS_ENABLED=true` 零代码恢复开关。

## Acceptance criteria

1. **PR 耗时目标**：全量 Rust + 前端 PR 的 `CI / verify` 总墙钟时间 **≤ 12 分钟**（对比基线 ~30 分钟降幅 ≥ 60%）；纯前端 PR 不启动 `windows-latest` runner，总耗时 **≤ 3 分钟**。
2. **成本目标**：`windows-latest` 单次 PR 计费分钟数下降 **35–50%**（Phase 0 实测拍板 W1 或 W2，且 `v0-rust-clippy` 缓存命中后不吃掉收益）。
3. **门禁零降级**：全量 `cargo check`（含 `pony-test-support`）、Workspace + Tauri Clippy 基线（`platforms.linux` / `platforms.win32`）、`test:coverage`（含 V10-1/2/4）、重锚版 `check-ui-guard-coverage.mjs`、全量跨平台测试、完整 Windows 语义测试面、Windows 门控测试机械守卫、聚合 `verify` 真值矩阵单测、Ruleset 必过项（`verify` / `governance` / `release-check`）、`actions-policy-check.mjs` 及 `pr-review.yml` 触发链路 100% 绿灯且 fail-closed。
4. **本地体验达标**：`pre-push` 在纯文档/纯删除/纯 tag 推送时 < 1 秒放行，增量前端/Rust 检查稳在 5–15 秒内，后台存在其他 cargo 构建（`flock` 或 `mkdir` 锁）或冷 worktree 时绝不阻塞卡死，无法解析 `merge-base` 时显式降级不静默放行。
