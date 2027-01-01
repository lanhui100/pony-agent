# Agent Note: CI/发版流水线缓存合并、主干预热、可选 sccache 与 release 瘦身

Status: implemented

## Problem

PR 级 `ci.yml` 与发版 `release.yml` 存在四类可复现的耗时与缓存缺陷（PR #419 实测基线）：

1. **PR 级 CI 三段独立 rust-cache**：`verify-linux` / `verify-win` 分别挂 `v0-rust-check`（`target-check`）、`v0-rust-clippy`（`target-check-clippy`）与 `v0-rust-test`（`target-test`）三份缓存，同一批第三方依赖 `.rmeta` 在三份缓存里重复存取，缓存体积与上传/恢复时间线性放大。
2. **发版缓存只写不读（死缓存）**：`release.yml` 的 `Swatinem/rust-cache@v2` 在 tag push（`refs/tags/vX.Y.Z`）上运行，GitHub Actions 的缓存作用域使 tag 无法读取旧 tag 的缓存，却每次都写入约 1.85 GB 无人复用的条目。
3. **发版关键路径串行**：Windows `build-and-release` 内串行跑前端单测（`npm run test:unit`）与桌面构建；CLI 产物要等 `publish-cli` 才上传；release 二进制未剥离符号，体积与上传/下载耗时偏高。
4. **无跨 PR 的 release 编译复用**：桌面与 CLI 的 release 构建无法跨 PR 复用第三方依赖产物，冷编成本每次发版重付。

## Decision

1. **PR 级 CI 缓存合并为单步 `v1-rust-verify`**（`.github/workflows/ci.yml`）：`verify-linux` 与 `verify-win` 各保留 1 个 `Swatinem/rust-cache@v2`，`prefix-key: v1-rust-verify`，`workspaces` 一次覆盖 `target-check`、`target-check-clippy`、`target-test` 三个槽位；`verify-macos` 同样用 `v1-rust-verify` 但只覆盖 `target-check` 与 `target-check-clippy`。缓存合并后命中率与体积取舍：单条缓存的 `restore-keys` 覆盖面更大（任一槽位命中即恢复依赖产物），代价是三槽位合并为同一体积上限，但不再为同一批依赖付三份上传/下载成本。
2. **发版缓存改为只在 `main` 写入，并由主干预热**（`.github/workflows/release.yml`、`.github/workflows/nightly-regression.yml`）：桌面 `build-and-release` 用 `prefix-key: v1-rust-release`（`workspaces: . -> target`），CLI `build-cli` 用 `prefix-key: v1-rust-release-cli`，两者都加 `save-if: ${{ github.ref == 'refs/heads/main' }}`，停止 tag push 写死缓存。`nightly-regression.yml` 新增 `warm-release-cache` job（仅 `refs/heads/main` 且 `schedule` / `workflow_dispatch` 触发，`continue-on-error: true`），按 matrix 预热 `v1-rust-release`（Windows 桌面）与 `v1-rust-release-cli`（linux-x86_64 / linux-aarch64 / windows-x86_64 三端 CLI），后续所有 `vX.Y.Z` tag 发布读取默认分支缓存即可命中第三方依赖产物。
3. **可选 sccache 远程缓存**（`release.yml` 的 `build-and-release` 与 `build-cli`）：由 `vars.SCCACHE_BUCKET != ''` 门控，凭据使用独立的 `secrets.SCCACHE_S3_ACCESS_KEY` / `SCCACHE_S3_SECRET_KEY`（与 `MINIO_S3_*` 隔离，缺凭据时只告警跳过、不硬失败）；命中凭据时以 `::add-mask::` 打码后导出 `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`（sccache 的 S3 后端走 AWS 凭据链），并写 `SCCACHE_BUCKET` / `SCCACHE_ENDPOINT` / `SCCACHE_REGION=us-east-1` / `SCCACHE_S3_KEY_PREFIX`（桌面与 CLI 分前缀）/ `SCCACHE_S3_USE_SSL=true` 与 `RUSTC_WRAPPER=sccache`。sccache 与增量编译互斥，发版 job 已设 `CARGO_INCREMENTAL: "0"`。
4. **release 瘦身**：根 `Cargo.toml` 的 `[profile.release]` 增 `strip = "symbols"`；`src-tauri/Cargo.toml` 的 `[lib] crate-type` 由 `["staticlib", "cdylib", "rlib"]` 收窄为 `["rlib"]`。crate-type 仅 `rlib` 的前提已核实：全仓 `Cargo.toml` 无任何 `cdylib` / `staticlib` 消费者（无移动端/mobile 工程），桌面产物由 Tauri CLI 直接链接 `pony_agent_lib` 的 rlib，`cargo:check:release` 与 release workflow 均只构建 `--lib --bins`。`strip = "symbols"` 对 release 排障的影响：桌面/CLI 的 panic 回溯不再带符号名（无法就地符号化）；取舍是 CLI 二进制体积与上传/下载耗时下降，且崩溃上报仍能定位到函数地址与构建提交，需要符号化时用同 tag 源码重编复现。
5. **前端单测移出 Windows 关键路径且门禁不弱化**（`release.yml`）：新增独立 `frontend-check` job（`ubuntu-latest`，`needs: preflight`，检出目标 tag 全量历史后 `npm ci` + `npm run test:unit`）；`build-and-release` 不再执行 `npm run test:unit`；`publish-cli` 的 needs 含 `frontend-check`，`publish-release` 的 needs 显式声明 `[build-and-release, publish-cli, frontend-check]`，前端单测失败会阻塞 `publish-cli` 与 `publish-release`，不会出现「单测变红仍公开 release」。
6. **CLI 提前并行镜像**（`release.yml`）：新增 `mirror-cli` job（`needs: [build-cli]`，与 `build-and-release` 并行），上限 4 并发上传版本键 CLI 资产、`.sha256` 与归档清单并公网 HEAD 回验；严禁写入可变 `latest` 指针，重放已上线版本时自动延后至 `publish-release`，`publish-release` 不再重传 `pony-tui_*`，改为并行上传 + Draft Release 资产 `size` 的 `draft_size == declared_size == MinIO HEAD Content-Length` 三方交叉校验。

本决策修订了 [proposed ADR 2026-12-16](../../proposed/process/2026-12-16-ci-pipeline-time-economics-and-windows-split.md) §4 中逐字记录的旧缓存映射（`prefix-key: v0-rust-clippy` + `workspaces: . -> target-check-clippy`）：该映射已由第 1 条的 `v1-rust-verify` 单步多槽位缓存取代。

## Alternatives considered

- **保留 tag 写缓存（旧行为）**：每次发版写约 1.85 GB 无人可读的缓存条目，纯浪费存储与上传时间，且不产生任何命中收益，否决。
- **`strip = "debuginfo"` 而非 `strip = "symbols"`**：可保留符号名以支持崩溃回溯符号化，但瘦身幅度明显小于 `symbols`；当前发版瓶颈在 CLI 产物上传/下载与镜像，故取 `symbols` 并在本记录中登记符号化损失（需符号化时按同 tag 源码重编），`debuginfo` 留作后续若引入线上符号化服务时的替代。
- **把前端单测留在 `build-and-release`（Windows）**：串行在 Windows 2x 计费 runner 上且拖长发版关键路径；拆成 ubuntu 并行 job 并把 `frontend-check` 写进 `publish-cli` / `publish-release` 的 needs，在提速同时保持门禁等价，否决保留旧位置。
- **维持三段独立 rust-cache（`v0-rust-check` / `v0-rust-clippy` / `v0-rust-test`）**：缓存体积与恢复/上传时间随槽位数线性增长，同一批依赖重复存取；合并为单步多 `workspaces` 槽位后命中面更大，代价是单条缓存体积上限变大，可接受。
- **不引入 sccache、只靠 rust-cache 预热**：rust-cache 只复用依赖产物且按 key 失效，跨 PR 的增量复用面有限；sccache 以 `vars.SCCACHE_BUCKET` 门控为可选增强（未配置时零影响），否决「无条件启用」（凭据缺失会硬失败，违反 fail-closed 的告警跳过原则）。

## Consequences

- `verify-linux` / `verify-win` / `verify-macos` 的缓存键统一为 `v1-rust-verify`，旧 `v0-rust-check` / `v0-rust-clippy` / `v0-rust-test` 条目自然淘汰（无需手工清理）。
- 发版 tag push 不再写缓存；首次发版命中依赖 `nightly-regression.yml` 的 `warm-release-cache` 已跑过一次（`continue-on-error: true`，失败只影响命中率不影响发版正确性）。
- `strip = "symbols"` 与 `crate-type = ["rlib"]` 由 `tests/ci-release-perf-contract.spec.ts` 静态断言看守；`publish-release` 的三元 needs 由 `tests/pre-flight-release-workflow.spec.ts` 与 `tests/ci-release-perf-contract.spec.ts` 双处看守。
- 桌面端崩溃回溯失去符号名，需要符号化时按同 tag 源码重编复现。
