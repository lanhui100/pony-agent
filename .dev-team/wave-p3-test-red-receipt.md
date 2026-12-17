# wave-p3 Test Agent 红相收据（tests/cli-release-contract.spec.ts）

- 日期/分支：2026-12-17 · `refactor/single-binary-pony`（基线 9a83ffd4，未提交）
- 角色/写域：`test-agent-p3`；只改 `tests/cli-release-contract.spec.ts` + 本收据（未触碰 L2-AT 文件）
- 分级：L2-T（脚本/工作流静态契约 + 单测；无并发/网络 IO/锁/运行时 schema 变更，不升 L3）
- 依据：`.dev-team/contract-matrix-wave-p3-windows-cli-release.md` C-P3-1..C-P3-6
- 判据约定（实现侧契约）：`buildCliManifest` 默认要求双必需平台（`linux-x86_64` + `windows-x86_64`），
  传 `requirePlatform: null` 时不要求必需平台；`platformFromAssetName` 对缺 `.exe` 的 windows 名按
  Lead 裁决返回 `null`（fail-closed）。未 import 尚未导出的新名字（用 `CLI_PLATFORMS.filter(required)`）。

## 执行证据

- 命令：`npx vitest run tests/cli-release-contract.spec.ts`
- 退出码：**1**（红相；Node/vitest，无 Rust 编译）
- 结果：Test Files 1 failed (1)；Tests **15 failed | 16 passed (31)**；Duration ~722ms
- 性质确认：全部为预期 AssertionError（断言未满足），无语法/导入/夹具错误；失败均指向实现尚未落地：
  - 真值源/矩阵/PUBLISHED 仍只有 linux 两平台、NOT_PUBLISHED 仍含 windows-x86_64
  - `assetNameFor` 无 `.exe`、`platformFromAssetName` 带 `.exe` 返回 null
  - workflow 矩阵缺 windows / `windows-latest` / `steps.ver.outputs.asset` / `.exe` 兼容逻辑；
    Verify 段仍含旧拼名 `pony-tui_${ver}_${platform}`
  - `buildCliManifest` 拒绝 windows 平台、未强制双必需（仅 linux 不抛 /必需平台/）

## 失败用例（15）

1. release.yml 真的为每个发布平台准备了矩阵条目与 runner
2. 发布矩阵三平台，必需平台 linux-x86_64 + windows-x86_64
3. PUBLISHED_PLATFORM_IDS 含三平台且不含 macOS
4. NOT_PUBLISHED_PLATFORMS 不再含 windows-x86_64（保留 macOS）
5. assetNameFor：windows-x86_64 带 .exe，linux 不变
6. platformFromAssetName：带 .exe 反解 windows，无后缀/未知/错版本 null
7. release.yml 矩阵 runs_on / required / linux_deps 与 CLI_PLATFORMS 逐项一致
8. build-cli 版本断言兼容 pony(.exe) 并产出 steps.ver.outputs.asset
9. publish-cli Verify 段按 .platforms[].asset 核对（不含旧拼名）
10. windows-x86_64 进入发布矩阵不再红
11. buildCliManifest 产出双平台清单（windows 资产带 .exe）
12. 多平台按 key 排序且资产名各自带平台后缀（Windows .exe）
13. 双必需：仅 linux-x86_64（缺 windows-x86_64）⇒ 拒绝
14. 双必需：windows-x86_64 + linux-aarch64（缺 linux-x86_64）⇒ 拒绝
15. collectArtifactEntries 收 windows .exe 资产（sha256/size 正确）

## 绿相锚点 / 环境清理

- 保留绿相（16 passed）：HEAD 三方对齐、客户端词表+冻结清单名、无 `.exe` windows 拒收、未知平台拒收、
  macOS 仍在不发布表、`--no-required`(requirePlatform:null) 放行边缘平台、fail-closed 既有校验、旁证格式。
- fixture 目录 afterEach rmSync 回收（复跑后 2 分钟内残留 0）；/tmp 日志已删；未 git commit。
