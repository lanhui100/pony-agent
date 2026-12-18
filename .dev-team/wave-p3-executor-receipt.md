# wave-p3 Executor 收据（Windows CLI/TUI 制品、`.exe` 命名、发布契约对齐）

- 日期/分支：2026-12-17 · `refactor/single-binary-pony`（未提交）
- 角色/写域：`executor-p3`；仅改 `scripts/cli-platforms.mjs`、`scripts/build-cli-manifest.mjs`、`scripts/check-cli-release-contract.mjs`、`.github/workflows/release.yml`、本收据。
- 冻结测试/契约/ADR/state：未触碰。工作区另有 ADR 改动（`.agents/notes/implemented/process/2026-11-09-cli-release-platform-matrix.md` 与新增 `2026-12-17-windows-cli-artifact-and-exe-asset-naming.md`），非本 Executor 写域，未触碰。

## 契约落点

- **C-P3-1** `scripts/cli-platforms.mjs`：`CLI_PLATFORMS` 新增 `windows-x86_64`（runner `windows-latest` / required `true` / linuxDeps `false` / assetExtension `.exe`）；`NOT_PUBLISHED_PLATFORMS` 移除 windows、保留 macOS 两条理由；`REQUIRED_PLATFORMS = ["linux-x86_64","windows-x86_64"]`（移除 `REQUIRED_PLATFORM`）；`evaluateReleaseContract` 遍历必需平台并新增 `workflowMatrixEntries` 校验（唯一性、runner/required/linux_deps 逐项一致）。
- **C-P3-2** `scripts/cli-platforms.mjs`：`assetNameFor` 对 windows-x86_64 返回 `pony-tui_<ver>_windows-x86_64.exe`、其余无后缀；`platformFromAssetName` 按各发布平台期望资产名精确匹配（缺 `.exe` windows、未知、错版本、非字符串均 `null`）。
- **C-P3-3** `scripts/build-cli-manifest.mjs`：`buildCliManifest` 默认要求全部 `REQUIRED_PLATFORMS`（`null` 关闭，数组逐项，字符串兼容）；严格版本 `^\d+\.\d+\.\d+$`（拒绝尾空格/v 前缀，弥补上游 `parseCliVersion` 宽容解析）；`collectArtifactEntries` 经 `assetNameFor` 识别 `.exe` 并按未登记资产拒绝无后缀/大写 `.EXE`；usage 文本同步双必需平台。
- **C-P3-4** `.github/workflows/release.yml`：build-cli 矩阵新增 windows-x86_64 条目；版本断言步骤 `shell: bash` 以 `[ -f target/release/pony.exe ]` 选择 `pony.exe`/`pony`，按平台推导 `.exe` 扩展名生成 `asset=pony-tui_${ver}_${TARGET_PLATFORM}${ext}`，写 `ver=` 与 `asset=` 到 `$GITHUB_OUTPUT`；上传 artifact `path: ${{ steps.ver.outputs.asset }}`。
- **C-P3-5** `.github/workflows/release.yml`：`publish-cli` Verify 段读取 `/tmp/pony-cli-latest.json` 的 `m.platforms` 逐项取 `p.asset` 与 release 资产名比对，删除旧 `pony-tui_${ver}_${platform}` 重拼循环；上传 glob 保持 `pony-tui_"${ver}"_*`（覆盖 `.exe`/`.sha256`）与清单。
- **C-P3-6** 冻结测试：`tests/cli-release-contract.spec.ts` 31/31、`tests/cli-release-contract-adversarial.spec.ts` 14/14 全绿。

## 执行证据（真实命令 + 退出码）

- `npx vitest run tests/cli-release-contract.spec.ts` → exit 0，Tests **31 passed (31)**
- `npx vitest run tests/cli-release-contract-adversarial.spec.ts` → exit 0，Tests **14 passed (14)**
- `npx vitest run tests/cli-release-contract.spec.ts tests/cli-release-contract-adversarial.spec.ts` → exit 0，Test Files 2 passed，Tests **45 passed (45)**
- `npm run contract:cli` → exit 0，输出 `CLI 发布契约 ok：发布平台 linux-x86_64 / linux-aarch64 / windows-x86_64；客户端词表 linux-aarch64 / linux-x86_64 / macos-aarch64 / macos-x86_64 / windows-x86_64；清单资产名冻结为 pony-cli-latest.json`
- `python3 -c "import yaml; yaml.safe_load(open('.github/workflows/release.yml')); print('YAML_OK')"` → exit 0，`YAML_OK`
- `npm run version:check` → exit 0，`PASSED: All version files are synchronized.`
- `npm run size:check` → exit 0，`FILE-SIZE GATE: 0 new violation(s) / 54 over limit / 54 grandfathered / 3 shrunken baseline entr(ies)`
- `node scripts/check-crate-layering.mjs` → exit 0，`[crate-layering] PASS（校验 11 个 workspace 成员，0 新增跨层违规，0 条工单豁免）`
- `node scripts/check-bin-test-imports.mjs` → exit 0，`[PASS] bin-as-module 棘轮门禁通过：当前 0 文件/0 处（基线 0 文件/0 处）`
- `git diff --stat`（本写域 4 文件）：`release.yml 37 +/-`、`build-cli-manifest.mjs 44`、`check-cli-release-contract.mjs 2`、`cli-platforms.mjs 151`，合计 `4 files changed, 187 insertions(+), 47 deletions(-)`；本收据为新增文件。

## 偏差 / 遗留

- 无 Rust 编译/cargo 运行（本波只涉及发布脚本/工作流与契约测试）。
- 严格版本校验落在 `buildCliManifest`（`check-cli-manifest-advances.mjs` 在写域外，未改）；`parseCliVersion` 保持原实现。
- Windows `.exe` 未签名属已知（P4 安装说明提示 SmartScreen）；Windows 自更新仍留 P4，不在本波。
- 未 git commit/push；工作区其它 ADR 改动非本 Executor 产生。
