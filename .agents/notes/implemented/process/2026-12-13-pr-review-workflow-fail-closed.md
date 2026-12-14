# Agent Note: `pr-review.yml` 未配置网关密钥时改为 Fail-Closed 阻塞合并

Status: implemented

## Problem

`.github/workflows/pr-review.yml` 中的 `ponycli Headless Review` 作业在仓库未配置 `PONYLLM_GATEWAY_URL` 或 `PONYLLM_API_KEY` 时，会打印 `skipping ponycli headless review.` 并以退出码 `0` 结束，导致 GitHub Actions 将该必检门禁标记为 `success`（假绿），PR 在未经过 `ponycli` 自动审查的情况下即可合入 `main`。

## Decision

修改 `.github/workflows/pr-review.yml` 的 `secrets_check` 步骤为严格 Fail-Closed：
1. 对 `PONYLLM_GATEWAY_URL` 与 `PONYLLM_API_KEY` 去空白后分别校验非空（绝不回显密钥值）；
2. 任一缺失时写入 `configured=false`，输出 `::error::` 明确指出缺失的 secret 名称，并以 `exit 1` 失败退出，直接阻塞该 PR 的 `ponycli Headless Review` 检查。


- Increase the headless model review timeout budget from `300s` (5 min) to `1800s` (30 min) in both `scripts/pr-review.mjs` (`DEFAULT_TIMEOUT_SECS`) and `.github/workflows/pr-review.yml` (`--timeout-secs 1800`), with job `timeout-minutes: 40` to cover build overhead so larger or concurrent PR reviews do not waste tokens and fail with `ExitCode::Timeout (7)`.

## Alternatives considered

- **继续静默跳过仅打 Warning**：会继续在 PR 检查栏呈现绿色 `success`，违背 Fail-Closed 门禁语义，容易让未审核代码合入主干。
- **使用 `continue-on-error: true` 并仅发评论**：同样会让状态检查呈现通过，无法在分支保护层面阻断合并。

## Verification

- 本地模拟 `bash` 执行 `secrets_check` 脚本验证三种场景：均缺失（exit 1 + 列出两项）、仅缺其一（exit 1 + 精准列出缺失项）、均非空（exit 0 + 输出 `configured=true`）。
- 提交 PR 后，在未配置仓库 secrets 的环境下，`ponycli Headless Review` 立即呈红色失败并给出缺失项提示，实证阻塞生效。
