# 契约矩阵：wave-p3 · Windows CLI/TUI 制品、`.exe` 资产命名与发布契约门禁（B1797495326626 · v1）

> 真值源：本文件 + `.dev-team/state.json`。**B 级**依据：跨脚本/工作流/契约测试多文件，改**
> 发布语义**（新增 Windows 平台进发布矩阵、资产命名与门禁规则），但**不新增运行时外部网络 IO /
> 后台任务 / 锁 / 线程 / 序列化 schema 变更**（`pony-cli-latest.json` 的 schema 字段不变，仅
> `platforms` 增加一条 + 资产名带 `.exe`）。审查要求：红相锚定 + 2 路 L3 + L2-AT；NFR 沿用既有基准。
> 前置：P1 `B1797495316281`、P2 `B1797495326495` 已闭环（当前基线 nextest 1081/1081、`contract:cli` exit 0）。

## 1. 契约条目

| ID | 契约 | 验收方式 | 证据锚点 |
| :--- | :--- | :--- | :--- |
| **C-P3-1** | 平台矩阵：`scripts/cli-platforms.mjs` 将 `windows-x86_64` 移出 `NOT_PUBLISHED_PLATFORMS` 并加入 `CLI_PLATFORMS`（`runner:"windows-latest"`、`required:true`、`linuxDeps:false`）；发布集合 = `linux-x86_64`(required) / `linux-aarch64`(optional) / `windows-x86_64`(required)；`macos-x86_64`/`macos-aarch64` 仍刻意不发布。必需平台集合改为数组 `REQUIRED_PLATFORMS = ["linux-x86_64","windows-x86_64"]`（移除单一 `REQUIRED_PLATFORM` 常量；`build-cli-manifest.mjs` 与测试同步） | `node scripts/check-cli-release-contract.mjs` exit 0 且输出发布平台含 windows-x86_64；单测断言 `PUBLISHED_PLATFORM_IDS`、`CLI_PLATFORMS` 条目与 `REQUIRED_PLATFORMS` | `scripts/cli-platforms.mjs:40-67`、`scripts/build-cli-manifest.mjs:27,57,144` |
| **C-P3-2** | 资产命名：`assetNameFor(platformId, version)` 对 `windows-x86_64` 返回 `pony-tui_<ver>_windows-x86_64.exe`；其余平台保持 `pony-tui_<ver>_<platform>` 不变；`platformFromAssetName(assetName, version)` 能反解带 `.exe` 的 Windows 资产为 `windows-x86_64`、旧式名反解不变、未知名/错版本返回 `null` | 单测直接断言两个函数（含 `linux-x86_64` 无后缀不变、`windows-x86_64.exe` 反解、`.exe` 缺失时反解为 null 或按未知名返回 null） | `scripts/cli-platforms.mjs:68-86` |
| **C-P3-3** | 清单装配：`buildCliManifest` 要求 `platforms` 同时包含全部 `REQUIRED_PLATFORMS`（缺任一 throw 必需平台）；`--no-required` 关闭全部必需检查；`collectArtifactEntries` 按 `assetNameFor` 扫描：识别 `pony-tui_<ver>_windows-x86_64.exe`，把不带 `.exe` 的 `pony-tui_<ver>_windows-x86_64` 或无扩展旧式 Windows 名判为未登记资产 throw | 单测：缺 windows 必需平台 throw；仅 windows+linux-aarch64 缺 linux 必需 throw；fixture 目录含 `.exe` 正确算出 sha256/size；`collectArtifactEntries` 对无 `.exe` windows 名 reject | `scripts/build-cli-manifest.mjs:50-135` |
| **C-P3-4** | `release.yml` build-cli 矩阵：新增 `windows-x86_64` 条目（`runs_on: windows-latest`、`required: true`、`linux_deps: false`）；三项与 `CLI_PLATFORMS` 的 `id/runner/required` 逐项一致（门禁校验，防 runner/required 漂移）；版本断言步骤跨平台解析 `target/release/pony`（存在 `.exe` 时用 `pony.exe`）并产出完整资产名（Windows 带 `.exe`）到 `steps.ver.outputs.asset`；上传 `cli-<platform>` artifact 的 `path` 使用 `steps.ver.outputs.asset`；构建命令仍为 `cargo build --release --locked -p pony-tui --bin pony` | `python3 -c "import yaml; yaml.safe_load(open('.github/workflows/release.yml'))"` exit 0；`node scripts/check-cli-release-contract.mjs` exit 0（含矩阵条目校验）；测试静态断言 workflow 文本含 windows-x86_64/windows-latest/`.exe` 资产名推导与 `steps.ver.outputs.asset` | `.github/workflows/release.yml:380-455`、`scripts/check-cli-release-contract.mjs:30-55` |
| **C-P3-5** | `publish-cli` 的 `Verify CLI manifest on draft release` 改用清单 `.platforms[].asset` 实际资产名（含 `.exe`）核对 release 资产，禁止用 `pony-tui_${ver}_${platform}` 重拼名（旧拼名对 Windows 必漏 `.exe`）；上传 glob 仍覆盖 `.exe`、`.sha256` 与清单；`publish-release` 既有按 `.platforms[].asset` 的校验不变 | 测试静态断言 workflow Verify 段按 `.platforms[].asset` 循环/读取且不再含 `pony-tui_${ver}_${platform}` 旧拼名；YAML 解析通过 | `.github/workflows/release.yml:526-563` |
| **C-P3-6** | 验收测试：`tests/cli-release-contract.spec.ts` 同步更新（不再断言 windows 缺席；覆盖 C-P3-1/2/3/4/5 的正反例）；新增 `tests/cli-release-contract-adversarial.spec.ts` L2-AT 对抗用例（篡改矩阵、缺必需平台、伪造 `.exe`/无后缀、未知平台、`--no-required` 边界、畸形清单/版本等确定性对抗；无网络/时序注入，`[L2-AT DEGRADED: 无新增IO面]` 说明写入收据） | `npx vitest run tests/cli-release-contract.spec.ts tests/cli-release-contract-adversarial.spec.ts` exit 0（红相阶段对应失败） | `tests/cli-release-contract.spec.ts`、`tests/cli-release-contract-adversarial.spec.ts` |
| **C-P3-7** | 决策与文档：新增 `.agents/notes/implemented/process/2026-12-17-windows-cli-artifact-and-exe-asset-naming.md`（含 `## Decision` / `## Alternatives considered` / `## Consequences`，记录：Windows 制品与 `.exe` 命名、双必需平台、Windows 自更新仍留 P4、`.so/.exe` 不改变的清单 schema）；在 `.agents/notes/implemented/process/2026-11-09-cli-release-platform-matrix.md` 的 Decision 1 处追加修订指引；`docs/architecture/system-design.md` 第 4 节/任务映射无需改动（已含 G2/P3） | `npm run adr:check` exit 0；`python3 ~/.agents/skills/dev-docs/scripts/dev-docs-lint.py docs/architecture/system-design.md` exit 0（蓝图未破坏） | 上述两 note、蓝本 |
| **C-P3-8** | 门禁不退化：`npm run contract:cli`、`npm run version:check`、`npm run size:check`、`node scripts/check-crate-layering.mjs`、`node scripts/check-bin-test-imports.mjs`、`node scripts/check-actions-policy...` 不引入新事件（workflow `on:` 不变）；前序 P1/P2 验收与 `nextest`（1081）保持可达；不触碰 `crates/**` / `scripts/clippy-baseline*` / `docs/observability.yaml` | Lead Join Barrier 收据（命令 + exit code） | `package.json`、`.github/workflows/release.yml`（`on:` 不变） |

## 2. 写域（并发安全）

- **Test Agent（test-agent-p3）**：`tests/cli-release-contract.spec.ts`、`.dev-team/wave-p3-test-red-receipt.md`
- **L2-AT Subagent**：`tests/cli-release-contract-adversarial.spec.ts`、`.dev-team/wave-p3-l2at-receipt.md`
- **Executor（executor-p3）**：`scripts/cli-platforms.mjs`、`scripts/build-cli-manifest.mjs`、`scripts/check-cli-release-contract.mjs`、`.github/workflows/release.yml`、`.dev-team/wave-p3-executor-receipt.md`
- **Lead**：契约矩阵、ADR notes、`.dev-team/state.json`、审查/收口收据；禁止改业务代码与冻结测试。

## 3. 基线（wave-p2 收口 9a83ffd4）

- 回归基线：`nextest ci -p pony-cli -p pony-tui` = **1081 passed / 0 failed / exit 0**；
  `npm run contract:cli` = exit 0（Linux-only 发布矩阵，windows-x86_64 在 NOT_PUBLISHED）；
  `npx vitest run tests/cli-release-contract.spec.ts` = 16 passed / exit 0（当前测试数）。

## 4. NFR 与可观测性

- 无新增网络 IO / 后台任务 / 锁 / 线程 / LLM 调用 / UI 交互面；`.dev-team/nfr-baseline.json` 不变（Lead 跑 `dev-nfr-lint.py` 留收据）。`docs/observability.yaml` 不变；收口跑 `audit-diff.sh --base <wave-p2 收口 9a83ffd4>` 与 `check-declaration.sh`，WARN 列明。
- 安全面：workflow 只读 `secrets.PONY_OTEL_TOKEN`（既有）；Windows 制品未签名，属已知（ADR 明确不阻塞，P4 安装说明提示 SmartScreen）。
