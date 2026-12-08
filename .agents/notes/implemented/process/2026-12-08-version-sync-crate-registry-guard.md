# Agent Note: 版本同步门禁补齐工作区 crate 清单双向防脱管与独立版本线自检

Status: implemented

## Problem

`scripts/check-version-sync.mjs` 此前通过静态数组 `coreCargoFiles` 枚举 9 个 core crate 并与 `.version.json` 的 `core` 三元组比对，存在两处治理缺口：

1. **清单脱管无校验**：`crates/pony-test-support/Cargo.toml`（`publish = false`，仅作各 crate 的 `dev-dependency` 使用，版本为 `0.1.0`）未列入 `coreCargoFiles`；更重要的是脚本从未对比磁盘上 `crates/*/Cargo.toml` 的实际目录集合，未来拆分或新增 crate 时会静默绕过版本检查。
2. **缺少自检与门禁接线**：版本同步脚本没有配套的正负样本自检来守卫「独立版本线锚点校验不退化」「新增未登记 crate 必红」「独立清单与主清单脱节必红」，也未接入 `npm run verify` 与 `ponygo-governance` 工作流。

## Decision

1. **全量登记与双向脱管检测**：
   - 将 `crates/pony-test-support/Cargo.toml` 纳入 `coreCargoFiles`（共 10 个工作区 crate）。
   - 在 `scripts/check-version-sync.mjs` 新增 `discoverCoreCargoFiles()` 动态扫描 `crates/*/Cargo.toml`，并与 `coreCargoFiles` 做双向集合比对（发现未登记 crate 或已删除残留项即报错退出）。
2. **显式独立版本线锚点（非跳过豁免）**：
   - 新增 `independentVersionLines` 映射声明 `crates/pony-test-support/Cargo.toml -> "0.1.0"` 及结构性理由（`publish = false` 仅用于测试构建图，不跟随 core 发布线），并检查 `independentVersionLines` 的键必须同时登记于 `coreCargoFiles`；若文件版本偏离声明锚点仍非零退出。
3. **新增正负样本自检并接入双门禁**：
   - 新增 `scripts/check-version-sync.spec.mjs`（在 `os.tmpdir()` 隔离副本内运行，不改动工作区真实文件），覆盖 13 条判据（`P1` 干净放行、`N1` core 改歪、`N2a/N2b` 独立版本线锚点匹配与偏离、`N3a–N3d` tauri 四处同步、`C1/C2` 覆盖率与新增未登记 crate、`N4` 缺失可读报错、`N5a/N5b` 独立清单脱管与锚点漂移）。
   - 在 `package.json` 新增 `version:check:selftest` 并接入 `verify` 与 `.github/workflows/ponygo-governance.yml`。

## Alternatives considered

- **方案 A：把 `pony-test-support` 并入 core 发布版本线（随 `scripts/release.mjs` 一起 bump）**。落选：`pony-test-support` 声明 `publish = false` 且仅进入测试依赖图，不对外发布，每次发版改动它只会增加无意义噪声。
- **方案 B：在 `check-version-sync.mjs` 里写白名单直接跳过 `pony-test-support` 检查**。落选：跳过检查会让该文件彻底失去防篡改护栏，且未来可能被误用作免检逃生门；改用显式版本锚点既不跟随发布线又保持 fail-closed 校验。

## Consequences

- **正向**：工作区 `crates/` 下所有 10 个 crate 均受双向清单与版本检查覆盖；新增、删除 crate 或修改独立版本线锚点均会立刻阻断 `npm run version:check`，13 条自检判据随 `verify` 与 `ponygo-governance` 自动守护。
- **注意**：`scripts/release.mjs` 仍只管理跟随 core 发布线的 9 个 crate；未来新增跟随发布线的 crate 时须同步更新 `coreCargoFiles` 与 `scripts/release.mjs`，若属非发布独立线则须在 `independentVersionLines` 写明锚点与结构性理由。
