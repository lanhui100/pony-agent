# Agent Note: Pony Agent Review CI OTel 上报、缓存未命中降级加速与 ADR 阻断粒度校准

Status: implemented

## Problem

对升级后最近 35 个 PR（#375–#409）的 `PR Review & Redline Gate` 流水线运行历史与 Langfuse（`https://otel.ponyjob.top`）观测链路进行审计后，发现三处影响可观测性、执行时延与评审信噪比的待优化项：

1. **CI 侧缺少 Langfuse/OTel trace 上报与评论运行元数据**：`.github/workflows/pr-review.yml` 调用 `pony` 执行无头审核时未注入 `PONY_OTEL_TOKEN` / `PONY_OTEL_FORCE_REPORT`，导致线上 CI 审核运行无法在 Langfuse 检索 trace；同时 `scripts/pr-review.mjs` 的正常审核评论与最终 JSON 产物未透出 `session_id` / `turn_id` / `duration_ms`，非零退出（如 `exit=5/7`）的 Fail-Closed 路径也未从 `ResultEnvelope` 提取 `session_id` 写入诊断元数据，排障成本偏高。
2. **主干推进与 auto-merge 导致的 `pony` 缓存未命中冷编译过慢**：一方面，auto-merge 由 `GITHUB_TOKEN` 推送不触发 `push: main`，人工通过 `workflow_dispatch` 补跑 `ci.yml` 时，`warm-pony-review-cache` 仅判断 `github.event_name == 'push'` 导致预热被跳过；另一方面，当 `pr-review.yml` 发生 `pony_cache` 精确命中失败时，回退构建 `cargo build -p pony-tui --bin pony` 未复用 `warm-pony-review-cache` 产出的只读 Rust 编译缓存（`Swatinem/rust-cache@v2` `prefix-key: v0-rust-review-warm`），被迫从零全量冷编译。
3. **ADR 治理审核的 P1 阻断粒度偏粗**：`.agents/skills/pr-review/SKILL.md` 此前仅概括性要求核对同提交 ADR，未明确区分「文档/证据造假或重大契约/红线变更缺失 ADR（必须 P1 阻断，如 #403/#406）」与「局部单点修复/内部微调未写 ADR（应归入 P2 `notes`，如 #409）」，导致常规小修可能因缺少 ADR 被过度阻断。

相关既有决策：
- [2026-12-28-pr-review-diff-visibility-cache-and-ci-crate-coverage.md](2026-12-28-pr-review-diff-visibility-cache-and-ci-crate-coverage.md)
- [2026-12-16-review-gate-hardening.md](2026-12-16-review-gate-hardening.md)

## Decision

1. **接入可选 Fail-Open 的 CI OTel/Langfuse 上报并透出运行元数据**：
   - `.github/workflows/pr-review.yml`：`Run Pony Agent Review` 步骤注入 `PR_NUMBER`、`PONY_OTEL_TOKEN: ${{ secrets.PONY_OTEL_TOKEN }}` 与 `OTEL_EXPORTER_OTLP_ENDPOINT: ${{ vars.PONY_OTEL_ENDPOINT }}`（显式映射 GitHub Actions 仓库变量 `vars.PONY_OTEL_ENDPOINT` → 运行时环境变量 `OTEL_EXPORTER_OTLP_ENDPOINT`）。使用单行 `node -e` 严格校验并裁剪首尾空白（保留 `Bearer <token>` 内部空格、拒绝含 `\r`/`\n` 的多行脏值、端点校验 `^https?://\S+$`）；仅当 token 有效时导出 `PONY_OTEL_FORCE_REPORT="1"`、`PONY_OTEL_ENVIRONMENT="ci-pr-review"`、`PONY_OTEL_USER_ID="pr-${PR_NUMBER:-unknown}"`，否则 `unset` 全部 5 个 OTel 变量，全程不打印 token 且严格 fail-open。
   - `scripts/pr-review.mjs`：新增并导出 `formatRunMetaParts(meta)`（清洗 `\r`/`\n`/`` ` `` 后再 `trim()`，忽略负值与非有限耗时）；在 `renderMarkdownReport`、`renderFailClosedMarkdown` 与 `finalPayload` 统一透出 `session_id` / `turn_id` / `duration_ms`；升级 `readFailureDiagFromStdout` 返回 `{ excerpt, sessionId, turnId }`，确保非零退出与总超时路径也在 Fail-Closed 报告中保留运行元数据。
   - `scripts/pr-review.spec.mjs`：新增第 15 节回归测试，覆盖 workflow OTel 接线与非打印约束、`formatRunMetaParts` 清洗边界、嵌入 JSON 兼容性及 `readFailureDiagFromStdout` 双形态失败封套解析。
2. **缓解 `pony` 二进制缓存未命中时的冷编译惩罚（保持严格只读与受信主干隔离）**：
   - `.github/workflows/ci.yml`：`warm-pony-review-cache` 触发条件扩展为 `(github.event_name == 'push' || github.event_name == 'workflow_dispatch') && github.ref == 'refs/heads/main'`，并在其 `Swatinem/rust-cache@v2` 步骤显式配置 `shared-key: pony-review-build`（避免默认以 `GITHUB_JOB` 作为 key 段导致跨 job 无法命中）；仍不进入 `verify.needs`。
   - `.github/workflows/pr-review.yml`：保持 `actions/cache/restore@v4` 纯只读恢复与完全一致的 `pony-linux-x86_64-v1-${{ hashFiles(...) }}` 精确 key；在 `pony_cache` 未命中分支新增纯只读、fail-open（`continue-on-error: true`）的 `Swatinem/rust-cache@v2`（`prefix-key: v0-rust-review-warm`、`shared-key: pony-review-build`、`workspaces: trusted-base -> target`、`save-if: "false"`），并为回退构建步骤对齐 `CARGO_INCREMENTAL=0` / `PONY_BUILD_LANE=0` / `CARGO_BUILD_JOBS=4`。
   - `scripts/pr-review.spec.mjs`：更新第 12 节静态契约断言，校验两端 `Swatinem/rust-cache@v2` 的 `prefix-key` / `shared-key` / `workspaces` 逐字对齐，以及 `pr-review.yml` 的只读与 `continue-on-error: true` 配置（真实跨 job 命中效果由合并后主干预热及首次缓存未命中 run 日志验证）。
3. **校准 `.agents/skills/pr-review/SKILL.md` 中的 ADR 治理 P1/P2 粒度**：
   - 明确 **P1 阻断** 仅适用于：(a) 同提交 ADR/账本/文档与真实 `git diff` 矛盾或存在证据造假；(b) 变更触及对外契约（接口/协议/CLI 退出码/环境变量）、跨模块架构行为、安全边界/白名单或命中 `.github/redline-paths.txt` 红线路径却缺失同提交 ADR 或契约文档更新。
   - 明确局部单点缺陷修复、内部实现微调、测试补齐或小范围文案/样式修正（未改变对外契约、安全边界且未命中红线路径）若无 ADR 仅可作为 **P2 非阻断** 写入 `notes`，严禁仅因“缺少 ADR”阻断合并，并在 `scripts/pr-review.spec.mjs` 增设回归断言。

## Alternatives considered

1. **在 `pr-review.yml` 的 `pony_cache` 增加 `restore-keys: pony-linux-x86_64-v1-` 直接复用旧主干 `pony` 二进制**。否决：当主干同时演进了 `scripts/pr-review.mjs` 调用参数与 `pony-cli` 参数面时，复用陈旧二进制可能引发未知参数导致 Fail-Closed 误阻断；改为在未命中时通过同 `shared-key` 的只读 `Swatinem/rust-cache@v2`（`save-if: "false"`）加速编译当前 `trusted-base` 源码，既保证二进制与主干 100% 同版本，又把回退构建从全量冷编降为复用缓存重编。
2. **使用 `sed`/`tr` 在 shell 中裁剪 `PONY_OTEL_TOKEN` 与 `OTEL_EXPORTER_OTLP_ENDPOINT`**。否决：`tr -d '[:space:]'` 会破坏 `Bearer <token>` 内部空格，而 `sed` 按行裁剪会残留前导换行或多行 secret；改为利用同步骤已就绪的 `node -e` 执行单行严格校验与 `^https?://\S+$` 端点校验，语义更确定且无命令注入面。
3. **完全取消 ADR 的 P1 阻断能力，全部降级为 P2**。否决：#403 与 #406 已证明审查员对 ADR/证据矛盾的 P1 拦截极具价值；保留“矛盾造假 + 重大契约/架构/红线缺失 ADR”为 P1，仅将局部小修缺 ADR 降级为 P2，可在不削弱治理防线的前提下消除误阻断。

## Consequences

- 正面：仓库配置 `secrets.PONY_OTEL_TOKEN` 后即可在 Langfuse 按 `env=ci-pr-review` 与 `user_id=pr-<N>` 检索每次 CI 审核 trace，未配置时零外联且 fail-open；每条 PR 审核评论（含失败路径）自带 `session_id`/`turn_id`/`耗时` 便于直达 trace；`pony_cache` 未命中时的回退构建复用只读 Cargo 依赖缓存且 `workflow_dispatch` 也能预热缓存；局部小修不再因缺 ADR 被误拦。
- 代价：本 PR 命中 `.github/redline-paths.txt`（`.github/workflows/**`、`scripts/pr-review*`、`.agents/skills/pr-review/SKILL.md`），审核通过后需按红线流程确认合并。
- 机械门禁覆盖：`npm run review:pr:selftest`、`npm run actions:policy:selftest`、`npm run adr:check`、`npm run version:check`。
