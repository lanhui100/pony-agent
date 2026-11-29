# Agent Note: 收敛版本同步至 scripts/release.mjs 并退役 PowerShell 双轨脚本 bump-version.ps1

Status: implemented

## Problem

仓库存在两套并行的版本 bump 实现：`scripts/release.mjs`（246 行，跨平台 Node）与 `scripts/bump-version.ps1`（380 行，Windows-only PowerShell），`package.json:98-103` 的 `version:core`、`version:tauri`、`version:minor`、`version:major`、`version:dryrun`、`version:show` 仍全部硬编码调用 `pwsh` 与 `bump-version.ps1`，在 Linux/macOS 开发环境直接失败且导致版本同步逻辑双写维护（详见 [2026-11-29-workspace-clippy-coverage-and-legacy-script-retirement.md](../../proposed/process/2026-11-29-workspace-clippy-coverage-and-legacy-script-retirement.md)）。

## Decision

将全部版本查询与 bump 入口统一收敛至跨平台 `scripts/release.mjs`，并按 `change-review` 负空间程序退役 `scripts/bump-version.ps1`：

1. 在 `scripts/release.mjs` 补齐 `--dry-run`（仅打印预期版本变更、零文件写入与零 Git 变更）与 `--show`（只读打印 `core` / `tauri` 当前版本）两个参数（`--target` 与 `--segment` 原已支持）；
2. 将 `package.json` 的 `version:core`、`version:tauri`、`version:minor`、`version:major`、`version:dryrun`、`version:show` 全部切为 `node scripts/release.mjs ...`；
3. 删除 `scripts/bump-version.ps1`（380 行），清空 `scripts/check-ps1-portability.sh` 的 `WINDOWS_ONLY` 白名单并改造 `scripts/check-ps1-portability.spec.sh` P4 改用沙箱合成脚本自检，同步更新 `scripts/lib/posix-dispatch.ps1`、`scripts/check-cli-manifest-advances.mjs`、`docs/guides/rust-agent.md` 注释，并在 `.meta/gates/no-residue.manifest` 登记 `bump-version.ps1` 零残留守卫。

## Removed surface

- `scripts/bump-version.ps1`（380 行，Windows-only 版本 bump 脚本）
- 负空间检索收据（删除后生产脚本与工作流零残留）：
  - `grep -rnF 'bump-version.ps1' scripts/ .github/ package.json` → 0 命中

## Alternatives considered

- **方案 A：在 `scripts/release.mjs` 补齐 `--dry-run`/`--show` 并删除 `bump-version.ps1`（本决策）**。实现全平台一致的版本脚本入口，净减 380 行重复 PowerShell 代码，并彻底清零 `check-ps1-portability.sh` 中的 Windows-only 技术债白名单。
- **方案 B：保留 `bump-version.ps1` 作为 `release.mjs` 的 PowerShell 转发薄壳**。落选：`package.json` 已直接用 `node scripts/release.mjs`，保留 `.ps1` 壳毫无必要且增加维护面。

## Reintroduction conditions

仅当未来出现必须依赖 Windows 原生 PowerShell COM/证书签名的独立版本处理步骤且 Node 无法桥接时，方可按 `check-ps1-portability.sh` 规范新增独立脚本并单独登记 ADR，不得恢复双轨版本同步逻辑。

## Consequences

- **正向**：全仓版本 bump 与查询脚本实现 100% 跨平台单源化；`scripts/check-ps1-portability.sh` 的 `WINDOWS_ONLY` 白名单清零；`scripts/` 净减 380 行。
- **验证**：`node scripts/release.mjs --show`、`node scripts/release.mjs --dry-run`、`node scripts/release-push.spec.mjs`、`bash scripts/check-ps1-portability.sh`、`bash scripts/check-ps1-portability.spec.sh`、`bash .meta/gates/ci-verify.sh` 全部 exit 0。
