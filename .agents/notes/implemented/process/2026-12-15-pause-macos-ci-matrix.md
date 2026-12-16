# Agent Note: 暂挂 CI 的 macOS 平台检查矩阵条目（开关控制，零代码恢复）

Status: implemented

> **2026-12-16 拓扑演进补充**（ADR [`2026-12-16-ci-pipeline-time-economics-and-windows-split`](../../proposed/process/2026-12-16-ci-pipeline-time-economics-and-windows-split.md)）：`core-platform-check` 已拆分为 `verify-linux` 与独立条件 job `verify-macos`（`if: vars.CI_MACOS_ENABLED == 'true' && needs.changes.outputs.needs_rust != 'false'`）。`CI_MACOS_ENABLED=true` 零代码恢复开关与「不将 macOS 放进 L5 定时夜跑」的既定决策完全保持不变。

配套：[2026-12-02-pause-macos-cli-release](2026-12-02-pause-macos-cli-release.md)（已停 macOS 制品发布，注明「若后续要连 CI 一起摘，另立决策」；本条即该决策）。

## Problem

macOS 制品发布已于 2026-12-02 暂停，当前没有 macOS 发版计划；但 `.github/workflows/ci.yml`
的 `core-platform-check` 矩阵仍带 `macos-latest`，于是每轮带 Rust 改动的 PR 都要为它付
10 分钟 runner 排队 + 7 分钟执行（2026-12-15 实测，排队源于 hosted macOS 容量紧张），
而它甚至不在 `main` 的必需检查列表内（必需项：`verify` / `governance` / `release-check`），
既拖慢 PR 反馈回路的观感，也持续消耗配额。被它看守的 darwin clippy 分册当前无人消费：
客户端已对 macOS 明确报 `UnsupportedPlatform`，没有可回归的 macOS 制品。

## Decision

1. `.github/workflows/ci.yml` 的 `core-platform-check.matrix.os` 由字面量
   `[ubuntu-latest, macos-latest]` 改为仓库变量驱动：
   `os: ${{ fromJSON(vars.CI_MACOS_ENABLED == 'true' && '["ubuntu-latest","macos-latest"]' || '["ubuntu-latest"]') }}`。
   变量缺省/非 `"true"` 一律只跑 `ubuntu-latest`（fail-safe 到「少跑一个平台」，不会多跑）。
2. **恢复成本为零代码**：未来重启 macOS 发版时，在仓库 Settings → Variables 新增
   `CI_MACOS_ENABLED=true` 即可让 `core-platform-check (macos-latest)` 重新入列，无需改文件、无需 PR。
3. `darwin` clippy 分册（`scripts/clippy-baseline*.json` 的 `platforms.darwin`）**原样冻结在册**，
   不删不填；macOS 恢复后首跑若因跨平台分支改动产生计数漂移，按既有约定在 macOS runner 上
   `--update-baseline --allow-growth` 对齐。
4. 必需检查语义不变：`core-platform-check` 本来就不在必需项内，合并门 `verify` / `governance` /
   `release-check` 一字未改。
5. `.meta/lints/README.md` 两处「三分支各跑本平台分册」同步标注：macOS 分支暂挂、darwin 分册暂无值守。
6. 其它 workflow（`release.yml` / `pr-review.yml` / `lint-baseline-bootstrap.yml`）不动：
   前两者本就无 macOS 条目或与 macOS 无关。

## Alternatives considered

- **直接从矩阵删掉 `macos-latest`**：落选。恢复时得再改一次 workflow + 走 PR，且「为什么只有
  ubuntu」在文件里看不出来；变量开关把暂停/恢复留在运维面，代码里只留一行可读注释。
- **给 macOS 条目加 `if: false` 或注释掉**：落选。`if: false` 会让该 job 以 skipped 形态常驻
  每个 PR 的状态汇总（噪声），注释掉与「删掉」同义且更容易被误读成事故遗留。
- **改成 `workflow_dispatch` / 定时夜跑 macOS**：落选。当前无 macOS 发版计划，夜跑仍要消耗
  macOS runner 分钟并维护一份无人回应的夜间红灯信号；等有发版计划时再用变量一键打开。
- **保留现状（每隔几轮被 cancelled 一次）**：落选。实测单个 macOS job 占掉 17 分钟（10 排队 + 7 执行），
  是 PR 反馈墙上第二大的非必需耗时，且 cancelled 态持续污染状态汇总。
- **改用自托管 macOS runner**：落选，理由同 2026-12-02 条（需长期维护 Apple 硬件与签名环境）。

## Consequences

- 每个带 Rust 改动的 PR 少一个 macOS job：省 ~17 分钟 macOS 占位（不在关键路径上，关键路径仍是
  Windows `verify`），PR 状态页少一条 cancelled/skipped 噪声。
- **诚实条款**：`cfg(target_os = "macos")` 专属代码路径（`src-tauri/src/platform.rs` 的
  `open_external_url` macOS 分支、`crates/**` 的 darwin cfg 分支）暂时没有任何 CI 编译/测试/lint 看守；
  这段盲区的覆盖由「暂无 macOS 制品、无 macOS 用户路径」承担，不靠门禁。
- 恢复条件：重启 macOS 发版时设置 `CI_MACOS_ENABLED=true`，并把 `macos-aarch64` 按
  2026-12-02 条写回的 `CLI_PLATFORMS` / `release.yml` 矩阵（两处须同批，`npm run contract:cli` 判红）。
- 本机收据：`actionlint .github/workflows/ci.yml` → exit 0；`python3 -c "yaml.safe_load(cy.yml)"` 解析通过且
  `matrix.os` 为上述表达式；`bash .agents/skills/write-adr/verify-note.sh <.this file>` → 全部通过；
  `npm run adr:check` → verify-note 全部通过 + 归档 121 条一致（exit 0）。
