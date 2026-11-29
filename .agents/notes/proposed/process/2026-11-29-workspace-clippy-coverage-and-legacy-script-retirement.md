# Agent Note: 全 Workspace Clippy 棘轮补齐、旧双轨脚本退役与环境变量单一真源门禁

Status: proposed

> **人工已批准（2026-11-28）**：按**方案 A（3 个独立低风险 PR）**落地：
> ① 先退役 `verify-decisions.ps1`/`check-decisions.mjs`（CI 统一切 `npm run adr:check`）并建立 93 个 `PONY_*` 环境变量单一真源与同步门（`backlog:B1795916673865` / `B1795916673991`）；
> ② 经 CI 多平台 runner 补齐 6 个底层 crate Clippy 棘轮与 `tui`/`cli` `win32`/`darwin` 分册（`backlog:B1795916673284`）；
> ③ 在 `release.mjs` 补齐 `--target`/`--dry-run` 参数后再退役 `bump-version.ps1`。
> 本文件**仍留在 `proposed/`**直到全部三项在代码中闭环——批准 ≠ 实现，提前迁 `implemented/` 即假闭环。

## Problem

本次只读架构审计在构建、Lint 与配置治理面识别出三处已造成盲区与维护熵增的缺口（与既有 [2026-11-28-false-closure-adr-and-repo-hygiene-policy.md](./2026-11-28-false-closure-adr-and-repo-hygiene-policy.md) 互补）：

1. **6 个新拆底层 Crate 静默脱离 Clippy 棘轮，且 `tui`/`cli` 缺多平台分册**：
   - `package.json` 与 `.github/workflows/ci.yml` 仅对 4 个包运行 `check-clippy-baseline.mjs`：`pony-agent-core`、`pony-agent`（`src-tauri`）、`pony-tui`、`pony-cli`；
   - 2026-11-25 拆出的 6 个底层 crate（`pony-protocol`、`pony-observability`、`pony-provider`、`pony-storage`、`pony-tools`、`pony-acp`）未被任何 `rust:lint*` 覆盖，违背 `AGENTS.md` §3「拆 crate 必须同步确认新 crate 落在哪份基线（否则 lint 面静默脱管）」；
   - `scripts/clippy-baseline-tui.json`（1,315 条）与 `scripts/clippy-baseline-cli.json`（1,132 条）仅含 `linux` 平台分册，缺失 `win32`/`darwin`，在非 Linux 平台执行直接 exit 2。
2. **决策校验与版本 Bump 仍存在旧双轨脚本**：
   - `.github/workflows/ci.yml:97` 与 `.github/workflows/release.yml` 仍调用旧 `scripts/verify-decisions.ps1` → `scripts/check-decisions.mjs`（302L），与权威 `npm run adr:check`（`verify-note.sh` + `archive-verify.sh`）平行并存；
   - `package.json:98-103` 仍暴露仅支持 PowerShell 的 `scripts/bump-version.ps1`（380L），与跨平台 `scripts/release.mjs`（245L）双轨维护版本四处同步逻辑。
3. **环境变量失控膨胀且 94.6% 未登记**：
   - 全仓共检出 **93 个唯一 `PONY_*` 环境变量**，其中 **88 个**未出现在 `.env.example` 或任何结构化契约文件中，运维/CI/测试依赖的环境变量名缺乏单一真源与变更保护。

## Proposal

建议人工审批后按三项独立子任务落地：

1. **Clippy 棘轮全 Workspace 覆盖**：
   - 在 `scripts/check-clippy-baseline.mjs` 增加「Workspace 成员覆盖断言」（`Cargo.toml` 所有非 test-support 成员必须归属某份基线，否则 fail-closed）；
   - 为 6 个底层 crate 建立基线（或统一合入 workspace 级分包基线清单），并在 `lint-baseline-bootstrap.yml` 为 `tui`/`cli` 补齐 `win32` 与 `darwin` 平台分册。
2. **退役旧双轨脚本（单源化）**：
   - 将 `.github/workflows/ci.yml:97` 与 `release.yml` 的决策检查统一切换为 `npm run adr:check`，随后按 `change-review` 负空间程序删除 `scripts/verify-decisions.ps1` 与 `scripts/check-decisions.mjs` 并登记 `.meta/gates/no-residue.manifest`；
   - 将 `package.json` 的版本 bump 入口统一收敛到 `scripts/release.mjs`（按需补齐 `--target`/`--dry-run` 参数），退役 `scripts/bump-version.ps1`。
3. **建立 `PONY_*` 环境变量单一真源与同步门**：
   - 建立结构化环境变量清单（如 `.env.example` 分区表或 `docs/contracts/env-vars.json`），记录全部 93 个 `PONY_*` 变量的归属模块、默认值与用途；
   - 新增静态扫描门（接入 `npm run verify`），对代码树中新出现但未登记的 `PONY_*` 变量返回非零退出码。

## Alternatives considered

- **方案 A：全量补齐 11-crate Clippy 覆盖 + 退役双轨脚本 + 环境变量登记门（推荐）**。彻底封堵拆包后的 lint 脱管洞，消除 CI/发版脚本漂移，让 93 个环境变量受契约保护。
- **方案 B：只补 6 个 crate 的 Clippy 基线，保留旧 PowerShell 脚本与现状环境变量**。改动更少，但落选：CI 继续依赖 `verify-decisions.ps1` 会持续造成规则双写，且 88 个 undocumented 环境变量仍是运维红线隐患。
- **方案 C：把 6 个底层 crate 的 Clippy 合并进单次 `cargo clippy --workspace` 替换现有 4 份基线**。架构上最简洁，但需重锚全部现有 4 份基线 JSON 并调整 CI 分面矩阵；作为后续演进备选，首步以不破坏现有 `rust:lint` 入口为优。

## Acceptance criteria

1. `Cargo.toml` 全部生产 workspace member 均受 `rust:lint*` 棘轮看守，且全部基线文件覆盖 `linux`/`win32`/`darwin` 三平台。
2. `.github/workflows/ci.yml` 与 `release.yml` 不再引用 `verify-decisions.ps1`；`check-decisions.mjs`、`verify-decisions.ps1`、`bump-version.ps1` 按负空间程序清理并登记 `no-residue.manifest`。
3. 全仓 93 个 `PONY_*` 环境变量均有唯一真源登记，新增未登记变量触发非零退出门禁。

## Risks

- 为 6 个底层 crate 首次生成 Clippy 基线需在 Linux/Windows/macOS CI runner 上执行一次 bootstrap，可能短暂拉长 CI 首轮运行时间。
- 退役 `bump-version.ps1` 前需确认本地 Windows 开发者是否仍直接调用 `npm run version:core` / `version:tauri`，必要时由 `release.mjs` 兼容对应子命令参数。
