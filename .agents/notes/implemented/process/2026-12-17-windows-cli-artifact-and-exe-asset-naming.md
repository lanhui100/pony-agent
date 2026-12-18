# Agent Note: Windows CLI/TUI 制品与 `.exe` 资产命名（发布矩阵 P3）

Status: implemented

## Problem

`scripts/cli-platforms.mjs` 曾把 `windows-x86_64` 登记在 `NOT_PUBLISHED_PLATFORMS`（理由：运行中的
`.exe` 无法被自身替换，Windows 走桌面端 NSIS 安装包，ADR 0087 决定 7 / ADR 0108）。单二进制
`pony` 收敛（P1）后，Windows 用户仍拿不到 CLI/TUI 制品——与「像 codex/claude 一样提供 Windows
CLI/TUI」的目标直接冲突；同时 `assetNameFor` 无平台扩展名规则，清单装配与发布校验都按
`pony-tui_<ver>_<platform>` 重拼资产名，给 Windows 加 `.exe` 会在这两处断裂。

## Decision

1. **发布矩阵（真值源 `scripts/cli-platforms.mjs`）**：`windows-x86_64` 移出
   `NOT_PUBLISHED_PLATFORMS` 并加入 `CLI_PLATFORMS`（`runner:"windows-latest"`、`required:true`、
   `linuxDeps:false`）；发布集合 = `linux-x86_64`（必需）/ `linux-aarch64`（尽力）/
   `windows-x86_64`（必需）；`REQUIRED_PLATFORMS` 取代单数 `REQUIRED_PLATFORM` 常量；
   `macos-x86_64` / `macos-aarch64` 仍刻意不发布。
2. **资产命名**：`assetNameFor("windows-x86_64", ver)` = `pony-tui_<ver>_windows-x86_64.exe`，
   其余平台保持无后缀；`platformFromAssetName` 按各平台 `id + 扩展名` 精确反解，缺 `.exe` 的
   Windows 名返回 `null`（fail-closed），`collectArtifactEntries` 把无后缀/未知 Windows 名判为
   未登记资产 throw。清单 schema（`pony-cli-manifest`）与清单资产名（`pony-cli-latest.json`）
   **不变**。
3. **release.yml**：`build-cli` 矩阵加 `windows-x86_64`（windows-latest / required true /
   linux_deps false）；版本断言步骤跨平台（`shell: bash`，存在 `target/release/pony.exe` 时用它）
   并把完整资产名（含 `.exe`）写入 `steps.ver.outputs.asset`；上传 artifact 的 `path` 使用该输出；
   `publish-cli` 的 `Verify CLI manifest on draft release` 改用清单 `.platforms[].asset` 的实际
   资产名核对 release 资产，不再用 `pony-tui_${ver}_${platform}` 重拼。
4. **门禁**：`scripts/check-cli-release-contract.mjs` 增矩阵 `id/runner/required` 与真值源逐项对齐
   校验；`tests/cli-release-contract.spec.ts` 同步更新 + 新增 `tests/cli-release-contract-adversarial.spec.ts`
   L2-AT 篡改注入（删 windows 条目 / 改 runner / 改 required / 换未知平台 / 缺必需平台 / 畸形资产名）。
5. **范围边界**：Windows **自更新**（`pony update` 的 Windows 替换策略）不在本决策内，留 P4；
   在此之前 `updater.rs` 在 Windows 仍返回 `UnsupportedPlatform`（P4 实施退出后替换/helper 协议后
   启用）。本阶段只产出可下载的 Windows 制品。

## Alternatives considered

- **继续不发布 Windows（保留旧 ADR 0108 决定 1）**：落选。用户明确要求提供 Windows CLI/TUI 制品，
  且单二进制后只剩一个 `pony.exe`，分发成本低。
- **交叉编译 Windows 制品（`cross`/zigbuild）**：落选。`native-tls`/`keyring`/`mimalloc` 等 C 依赖
  在交叉目标上需成体系 sysroot，失败率高；原生 `windows-latest` runner 更接近用户机器（沿用 ADR 0108）。
- **资产名不带 `.exe`，由安装脚本补后缀**：落选。下载后不可直接执行、手动下载与 `.sha256` 旁证
  易错；`.exe` 让资产自描述且与 Windows 工具链原生一致。
- **把 windows 设为 `required:false` 尽力发布**：落选。Windows 是明确承诺，缺制品必须让发版红
  （双必需平台：`linux-x86_64` + `windows-x86_64`），而不是静默缺平台。

## Consequences

- `build-cli` 增加一个 `windows-latest` job（发版墙钟增量受 runner 并行约束）；任一必需平台缺制品
  ⇒ `build-cli-manifest` / publish 失败，不再静默缺平台。
- Windows 制品**未签名**：首次运行会有 SmartScreen 提示（已知，P4 安装说明中提示；不阻塞发布）。
- Windows 客户端在 P4 落地前执行 `pony update` 仍 fail-closed 报 `UnsupportedPlatform`；用户可通过
  P4 的 `install.ps1` 或手动下载 `pony-tui_<ver>_windows-x86_64.exe` 获得 `pony.exe`。
- 旧记录 [2026-11-09-cli-release-platform-matrix](2026-11-09-cli-release-platform-matrix.md) 的
  Decision 1 已被本条修订（该文 Decision 1 同步加指向本条的说明）。
- 清单 schema/清单资产名不变：既有 Linux/macOS 客户端不受影响（按平台 key 查表，Windows key 新出现）。
