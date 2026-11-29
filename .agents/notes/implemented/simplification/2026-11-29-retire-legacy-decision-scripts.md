# Agent Note: 退役旧决策双轨脚本 verify-decisions.ps1 与 check-decisions.mjs

Status: implemented

## Problem

在 `.agents/notes/` 与 `.meta/gates/ci-verify.sh`（真源 `.agents/skills/write-adr/verify-note.sh` + `.meta/gates/archive-verify.sh`）成为本仓唯一 ADR 门禁之后，`.github/workflows/ci.yml:97` 与 `.github/workflows/release.yml:91` 仍保留调用旧版 `scripts/verify-decisions.ps1`（55 行）及其底层 `scripts/check-decisions.mjs`（302 行），与 `npm run adr:check` 构成两套平行决策校验入口，造成规则双写与维护熵增（详见 [2026-11-29-workspace-clippy-coverage-and-legacy-script-retirement.md](../../proposed/process/2026-11-29-workspace-clippy-coverage-and-legacy-script-retirement.md)）。

## Decision

按 `change-review` 负空间程序彻底退役旧决策双轨脚本，收敛至唯一权威入口 `npm run adr:check`：

1. 将 `.github/workflows/ci.yml` 与 `.github/workflows/release.yml` 的「决策记录校验」步骤统一切换为 `npm run adr:check`；
2. 删除 `scripts/verify-decisions.ps1` 与 `scripts/check-decisions.mjs`；
3. 同步更新 `scripts/check-ps1-portability.sh`（清空 `SELF_ADAPTING` 白名单项），并向 `.meta/gates/no-residue.manifest` 登记两条字面串守卫（范围：`scripts/` 与 `.github/`），防止旧入口回流。

## Removed surface

- `scripts/verify-decisions.ps1`（55 行，PowerShell 薄壳）
- `scripts/check-decisions.mjs`（302 行，旧决策校验脚本）
- `tests/decisions-gate.spec.ts`（旧决策校验脚本的 Vitest 单测）
- 负空间检索收据（删除后生产脚本与工作流零残留）：
  - `grep -rnF 'verify-decisions.ps1' scripts/ .github/ package.json` → 0 命中
  - `grep -rnF 'check-decisions.mjs' scripts/ .github/ package.json` → 0 命中

## Alternatives considered

- **方案 A：CI/Release 统一切 `npm run adr:check` 并删除两份旧脚本（本决策）**。消除双轨门禁漂移，直接减少 357 行冗余治理代码，且由 `no-residue.manifest` 机械防回流。
- **方案 B：保留 `verify-decisions.ps1` 作为 `npm run adr:check` 的 PowerShell 转发壳**。落选：CI 与本地均已直接运行 `npm run adr:check`，多留一层 PowerShell 壳毫无增量价值且增加 `ps1-portability` 白名单维护面。

## Reintroduction conditions

仅当本仓需要面向无 Bash 环境的纯 Windows 原生（非 Git Bash / WSL）离线校验且 `verify-note.sh` 无法运行时，方可在单一真源下重新评估独立 Node 入口，不得再与 `verify-note.sh` 平行维护两套判据。

## Consequences

- **正向**：决策校验单一真源收敛至 `npm run adr:check` / `bash .meta/gates/ci-verify.sh`；`scripts/` 净减 357 行；`.meta/gates/no-residue.manifest` 覆盖数由 16 条增至 20 条。
- **验证**：`bash .meta/gates/ci-verify.sh`、`bash scripts/check-ps1-portability.sh`、`bash scripts/check-ps1-portability.spec.sh` 均 exit 0。
