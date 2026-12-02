# Agent Note: 暂停 macOS CLI 制品发布（runner 容量不可得）

Status: implemented

配套：[2026-11-09-cli-release-platform-matrix](2026-11-09-cli-release-platform-matrix.md)（本条只改其决策 1 的平台清单，其余决定不变）。

## Problem

`CLI_PLATFORMS` 把 `macos-aarch64` 登记为「尽力发布」（`required: false` + `continue-on-error`），
本意是「编不过就本轮缺该平台，不拖红发版」。但 2026-12-02 的真实失败形态不是编译失败，而是
**runner 拿不到**：`core-platform-check (macos-latest)` 与 `build-cli` 的 macOS 条目连续被
`cancelled`，annotation 明写 `The job was not acquired by Runner of type hosted even after
multiple attempts`（PR #159 连续两轮复现，重跑同样 cancelled）。

`continue-on-error` 只吸收「job 跑完但红」，吸收不了「job 压根没启动」这类取消态对状态汇总的污染；
而 `publish-cli` 每轮都要为这份注定缺席的制品打印 `[WARN] 本轮缺失平台 macos-aarch64`。
结果是：清单里长期承诺一个发不出来的平台，客户端 macOS 用户在 `pony update` 侧得到的仍是
`UnsupportedPlatform`，而发版侧持续为它消耗排队时间与告警噪声。

## Decision

1. `scripts/cli-platforms.mjs`：`macos-aarch64` 从 `CLI_PLATFORMS` 移出，登记进
   `NOT_PUBLISHED_PLATFORMS` 并写结构性理由与恢复条件。发布集合收敛为
   `linux-x86_64`（必需）/ `linux-aarch64`（尽力）。
2. `.github/workflows/release.yml`：`build-cli.matrix.include` 删除 `macos-aarch64` 四条。
   契约门要求「workflow 矩阵 == 真值源」，两处必须同批改（`npm run contract:cli`）。
3. 客户端零改动：`updater.rs::current_platform()` 词表保留 5 个平台标识——它是**协议词表**，
   不是发布集合；macOS 机器仍会被解析成 `macos-aarch64` 并在清单里查不到时显式报
   `UnsupportedPlatform`（错误串列出清单已有平台），而不是静默装错平台。
4. `tests/cli-release-contract.spec.ts` 同批改：矩阵断言翻转为 `not.toContain("macos-aarch64")`；
   「死制品」变异用例改用 `linux-aarch64` 作为无人可选的平台（删掉 macOS 后该用例否则会失去反例）；
   其余 4 处用 `macos-aarch64` 作样例平台的装配/扫描用例改用 `linux-aarch64`。
5. Windows 桌面端（NSIS 安装器 + updater 签名）与 `linux-x86_64`/`linux-aarch64` CLI 发布路径
   **不受影响**；`build-and-release` job 一字未改。

## Alternatives considered

- **保留条目、靠 `continue-on-error` 兜住**：落选。它兜的是「跑完但红」，兜不住「runner 拿不到 ⇒
  cancelled」；macOS 条目会持续以取消态污染状态汇总，且清单永久承诺一个发不出来的平台。
- **给 macOS 条目加 `if: false` / 注释掉**：落选。真值源与 workflow 会立刻不一致，
  `check-cli-release-contract` 判红；绕过门禁等于把「矩阵漂移」重新变成无人看守的静默失效。
- **只删 `release.yml` 矩阵、不动 `cli-platforms.mjs`**：落选，同上，契约门直接红（三方对齐是硬约束）。
- **收窄客户端词表到已发布平台**：落选。`current_platform()` 是协议词表，收窄会推翻 ADR 0087 C1 已冻结的
  API 面，并让 macOS 用户从「明确报不支持」退化为「平台无法识别」。
- **改用自托管 macOS runner**：落选（本轮）。需要长期维护一台 Apple 硬件 + 签名环境，
  成本远高于「等 hosted 容量恢复」；恢复条件已写进登记表，随时可接回。

## Consequences

- 发版不再排队等 macOS runner；`publish-cli` 的缺失平台告警从「每轮必有」变为零。
- macOS(Apple Silicon) CLI 自更新**暂时不可用**：`pony update` 会明确报 `UnsupportedPlatform`
  （清单里没有该平台），而不是像过去那样「清单承诺了但下载 404」。
- CI 的 `core-platform-check (macos-latest)` **仍在**（本轮不动 CI 矩阵）：PR 上仍可能看到该 job 以
  cancelled 收尾，但它不在 `main` 的必需检查列表内（必需项：`verify` / `governance` / `release-check`），
  不阻塞合并。若后续要连 CI 一起摘，另立决策。
- 恢复条件：`macos-latest` 稳定供给（连续多轮能 acquired 且不被 cancelled）时，从
  `NOT_PUBLISHED_PLATFORMS` 移回 `CLI_PLATFORMS` 并同批加回 `release.yml` 矩阵；两处不同批改会被契约门判红。
- 本机收据：`node scripts/check-cli-release-contract.mjs` → `发布平台 linux-x86_64 / linux-aarch64`，
  Exit 0；`npx vitest run tests/cli-release-contract.spec.ts` → 16 passed。
