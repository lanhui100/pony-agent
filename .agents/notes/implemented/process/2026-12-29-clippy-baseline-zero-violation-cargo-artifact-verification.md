# Agent Note: Clippy 棘轮门合法零违例的 Cargo 产物与构建完成校验

Status: implemented

## Problem

在 PR #378（分 12 个波次清零工作区全部 2,945 条 Rust 编译/Rustdoc/严格 Clippy 存量告警）收官后，工作区 `--workspace --exclude pony-test-support --exclude pony-agent` 的真实严格 Clippy 违例数降至 0。

然而 `scripts/check-clippy-baseline.mjs` 原先的反 fail-open 网格失效守卫采用无条件判据：只要 `parseCargoJsonStream` 统计到的可计数诊断 `messageCount === 0`，一律抛出 `ConfigError` 并以 `exit 2` 阻断（「扫描面失效：0 条可计数诊断」）。这一判据在工作区存在存量债时能拦截 `--message-format json` 被吞或 cargo 静默空跑，但在工作区存量真正清零后，合法的零告警构建反而被门禁误判为 `exit 2`，导致零违例基线无法落地。

同时，`scripts/clippy-baseline-workspace.json` 按平台分册记账（`linux` / `win32` / `darwin`）。若仅清零 `linux` 分册而保留 `win32`（1,205 条 / 2,923 计数）与 `darwin`（1,218 条 / 2,948 计数）旧基线，则在代码告警清零后，Windows（`verify-win`）与 macOS 实测违例归零会命中 `<50%` 收缩守卫（`baseTotal > 0 && liveTotal < baseTotal * 0.5` ⇒ `exit 2`），把主干必需检查打红。

相关既有决策：
- [2026-11-18-rust-quality-gate-and-skills.md](2026-11-18-rust-quality-gate-and-skills.md)

## Decision

1. **以 Cargo JSON 流的编译产物与构建完成记录作为合法零违例的客观凭证（`scripts/check-clippy-baseline.mjs`）**：
   - `parseCargoJsonStream` 新增观测两个 Cargo 原生 JSON 事件：`reason === "compiler-artifact"`（累计 `artifactCount`）与 `reason === "build-finished"`（当且仅当 `record.success === true` 置 `buildFinished = true`）。
   - 定义 `cargoScanVerified = artifactCount > 0 && buildFinished`。当且仅当 `messageCount === 0 && !cargoScanVerified` 时触发 `exit 2`（扫描面失效）。
   - 保持全部既有 fail-closed 护栏不变：空流（`artifactCount === 0`）、截断流（无 `build-finished`）、构建失败（`build-finished` 且 `success: false`）、未知 lint（`E0602` / `unknown_lints`）、非零基线下的 `<50%` 收缩守卫（`baseTotal > 0 && liveTotal < baseTotal * 0.5`）仍全部 `exit 2`。
2. **补齐机械自测（`scripts/check-clippy-baseline.spec.mjs`）**：
   - 新增 `C7b` 回归用例，覆盖四类边界：① `compiler-artifact` + `build-finished(success: true)` 且 `baseTotal === 0` ⇒ `exit 0`；② 空流 ⇒ `exit 2`；③ 仅有 `compiler-artifact` 但缺失 `build-finished`（截断流）⇒ `exit 2`；④ `build-finished(success: false)` ⇒ `exit 2`。
3. **三平台代码与基线同步收口至零（`scripts/clippy-baseline-workspace.json`）**：
   - 同步清零 `win32` 与 `darwin` 条件编译分支（`#[cfg(windows)]`、`#[cfg(not(unix))]`、`#[cfg(not(target_os = "linux"))]`）中的剩余严格 Clippy 违例，并将仅在 Unix 分支触发的 `#[expect(...)]` 收敛为 `#[cfg_attr(unix, expect(...))]`，避免 Windows 侧触发 `unfulfilled_lint_expectations`。
   - 将 `scripts/clippy-baseline-workspace.json` 的 `linux`、`win32`、`darwin` 三个平台分册一并收紧至 `entries: []`（实测 0 / 基线 0），使三平台均满足「实测 = 基线 = 0」且不触发 `<50%` 收缩守卫。

## Alternatives considered

1. **保留「0 条诊断即红（`messageCount === 0` ⇒ `exit 2`）」，改用 `--no-deps` 或分模块拆分跑并在基线中保留 1 条哨兵告警**。否决：一旦工作区代码真正清零，无论整仓跑还是分 crate 跑，合法零告警都必然产生 0 条诊断；人为保留“哨兵告警”违背零告警治理目标且污染源码，维护成本高且语义扭曲。
2. **直接删除 `messageCount === 0` 网格失效守卫，只要无告警即放行**。否决：属于 fail-open 退化。若上游调用链吞掉 `--message-format json`、重定向错流、或 `--from-json` 传入空/损坏夹具，门禁会静默 `exit 0` 假绿，重新打开 2026-11-18 封堵的扫描面失效漏洞。
3. **仅凭 `cargo clippy` 进程退出码为 `0` 放行零诊断，不解析 JSON 流中的产物与完成事件**。否决：`--from-json` 离线复算与门禁自测场景没有子进程退出码；此外包装脚本或管道截断仍可能在 stdout 丢流时返回退出码 0。同时要求 JSON 流内同时出现 `compiler-artifact > 0` 与 `build-finished(success: true)`，既覆盖实时运行也覆盖 `--from-json`，证明 Cargo 真实完成了目标编译检查且输出流完整。
4. **先合并仅清零 `linux` 分册的 PR，留待后续在 Windows/macOS 机器上再跑 `rust:lint:update` 收紧其余两平台**。否决：合入 `main` 后代码已清零，`win32` 与 `darwin` 旧基线（2,923 / 2,948 计数）与实测 0 的落差会立刻命中 `<50%` 收缩守卫，导致主干 `verify-win` 必过检查持续变红，阻塞所有后续 PR。

## Consequences

- 正面：工作区严格 Clippy 门禁得以在「全仓 0 告警、0 存量基线」下持续生效（后续任何新增严格 Clippy 违例立刻 `exit 1` 阻断），同时保留对空流、截断流、失败构建与非零基线异常收缩的 fail-closed 保护；`linux` / `win32` / `darwin` 三平台基线口径完全一致。
- 代价：`check-clippy-baseline.mjs` 的零诊断放行依赖 Cargo `--message-format json` 持续输出 `compiler-artifact` 与 `build-finished` 事件（Cargo 稳定公开 JSON 协议字段）；若未来上游调整字段名，门禁将 fail-closed 报 `exit 2` 并由 `rust:lint:selftest` 立即暴露。
- 机械门禁覆盖：`npm run rust:lint`、`npm run rust:lint:selftest`、`npm run rust:lint:coverage`、`npm run size:check`、`npm run adr:check`、`npm run backlog:gate` 以及 CI 的 `verify-linux` / `verify-win`。
