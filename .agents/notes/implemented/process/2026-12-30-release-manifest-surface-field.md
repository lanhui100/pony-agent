# Agent Note: 发布清单增加 `surface` 字段区分桌面端与 CLI 运行面

Status: implemented

## Problem

仓库同时发布桌面端安装包（`latest.json` + `Pony.Agent_<ver>_x64-setup.exe`）与单二进制 CLI/TUI 制品（`pony-cli-latest.json` + `pony-tui_<core-ver>_<platform>`）。两块清单此前只靠文件名和字段形状区分，缺少显式的运行面标识：桌面端清单没有任何 `surface` 信号，CLI 资产 yet 仍以 `pony-tui_` 命名（而实际承载 `pony` 单二进制的 TUI 与 CLI 子命令）。一旦清单被误配到另一消费端，或未来新增其他运行面，消费侧无法 fail-closed 地识别「这份清单是不是给我的」。

## Decision

在不改动既有资产文件名（旧客户端靠清单里的 `asset` 寻址 + 更新签名绑定文件名）的前提下，在清单元数据层引入 `surface` 字段：

1. 真值源 `scripts/cli-platforms.mjs` 导出 `CLI_MANIFEST_SURFACE = "cli"` 与 `DESKTOP_MANIFEST_SURFACE = "desktop"`，与运行时 `ClientSurface` 词表对齐。
2. `scripts/build-cli-manifest.mjs` 装配 `pony-cli-latest.json` 时输出顶层 `"surface": "cli"`。
3. `.github/workflows/release.yml` 装配桌面端 `latest.json` 时输出 `"surface": "desktop"`（Tauri updater 2.x 忽略未知字段，安全）；发布后验证段下载两块清单并断言各自 `surface` 精确匹配，缺失或不符即失败。
4. 消费侧向后兼容、出现即校验：Rust `parse_cli_manifest`（`CliManifest.surface: Option<String>`）缺失放行、非 `cli` 拒绝；`scripts/install.sh` 的 POSIX awk 解析器认识 `surface` 顶层键并拒绝非 `cli`；`scripts/install.ps1` 同样校验。
5. `scripts/check-cli-release-contract.mjs` 增加门禁：workflow 文本必须含 `surface = "desktop"` 装配字面量，且调用 `buildCliManifest` 探针断言产出 `surface === "cli"`。
6. 人读契约 `docs/release/signed-updater.md` 的 manifest 示例与说明同提交更新。

## Alternatives considered

1. **直接把资产文件名改成 `pony-cli_` / 给桌面安装包加 `desktop` 前缀**。否决：桌面更新签名绑定文件名、`pony-cli-latest.json` 的资产名被清单装配器与安装脚本契约测试冻结，改名会破坏存量客户端的更新发现；后续要改可另起版本线过渡。
2. **只在发布说明或 release notes 里标注运行面**。否决：无法被消费侧机器校验，误配时仍静默；清单字段可被客户端、安装脚本与发布 gate 直接断言。
3. **把 `surface` 做成必填字段**。否决：存量清单（历史 release、镜像回滚面）没有该字段，强制必填会让旧版本发现链路直接断裂；采用「可选 + 出现必校验」保持兼容与 fail-closed 的平衡。

## Consequences

- 正面：两块清单自带运行面标识，消费侧与发布后验证均可 fail-closed 拦截错配；未改任何资产名，旧客户端零影响。
- 代价：`install.sh` / `install.ps1` / Rust 解析器 / 契约门与发布验证段各增加一处校验；新增运行面时需同步真值源常量与工作流装配字面量。
- 机械门禁：`npm run contract:cli`（surface 对齐）、`cargo test -p pony-agent-core --lib parse_cli_manifest`、`bash scripts/install-script.spec.sh`（含 `surface` 负样本）、`bash scripts/install-script-adversarial.spec.sh`、`npm run portable:ps1`。
