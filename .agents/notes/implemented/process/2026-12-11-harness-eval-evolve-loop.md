# Agent Note: 引入 Pony Agent Harness 评估闭环与自进化指引

Status: implemented

## Problem

Pony Agent 已有单元测试、TUI/桌面端 E2E 测试以及 `langfuse-trace` / `langfuse-eval` 读写技能，但仍缺两块拼图：
1. **缺少执行闭环**：Langfuse v3 能承担任务集管理、实验对比、打分存储与 L3 LLM-as-a-Judge，但它无法直接驱动本机无头 `ponycli` 执行任务，也无法跑确定性的 L1 规则体检（死循环、报错率、上下文峰值）与 L2 声明式验收。
2. **缺少自进化指引**：真实使用中遇到失败 session 或定期做 Harness 巡检时，需要一份能由用户点名启动的操作规范，同时又不能写成僵化剧本限制更强模型的场景自主设计能力。

## Decision

建立「**Langfuse 扛平台 + 本地极薄 Runner + 原则导向 Skill**」三件套：

- **本地评估 Runner（`scripts/eval/`）**：
  - `score-configs.json`：固化 9 项四维打分规范（`eval.l2.task_pass`、`eval.l1.exit_ok`、`eval.l1.loop_count`、`eval.l1.tool_error_rate`、`eval.l1.context_peak`、`eval.l1.cache_hit_ratio`、`eval.l1.total_tokens`、`eval.l1.duration_secs`、`eval.l1.health_verdict`），经 `lf eval score config-sync` 幂等同步；写分前通过 `lf eval score config-ls --json` 拉取 `configId` 透传，确保 `CATEGORICAL` 正确换算数值。
  - `scoring.py` & `runner.py`：零第三方依赖；驱动无头 `ponycli`（`pony.headless.result.v1`，线上评估模式显式注入 `PONY_OTEL_FORCE_REPORT=1` 以绕开默认隐私门禁），全程复用 `.agents/skills/langfuse-eval/bin/lf`（`lf trace` 取树、`lf eval` 绑定 Run 与批量推分），Runner 本身不碰密钥、不直连 Langfuse HTTP API。
  - `runner.spec.py`（`npm run eval:selftest`，已接入 `verify`）：内置 Mock Langfuse v3 Server，真实调用 `lf-trace` 与 `lf-eval` CLI 验证全链路及 L1/L2 边界单测。
- **原则导向自进化 Skill（`.agents/skills/harness-eval-evolve/SKILL.md`）**：
  - 标 `disable-model-invocation: true`（仅用户点名触发）并设输入契约（缺锚点即停）；明确与 `.agents/skills/trace-audit-loop/SKILL.md` 的分工边界；
  - 锁死红线（真实 Trace 取证、复用 `lf` 边界；修改代码/提示词/阈值、写入非 `eval-selftest-*` 正式数据集、归档淘汰题库前必须人工审批防 reward hacking）；
  - 沉淀通用方法论（四维平衡、三层漏斗、真实 Bad Case 三种冷冻原则、版本 Diff 优先于绝对分），不穷举死场景。

## Alternatives considered

1. **在本地自建评估数据库、看板与裁判调度器**：与既有 Langfuse v3 的 Datasets / Dataset Runs / Scores / LLM-as-a-Judge 能力高度重叠，维护成本高。否决。
2. **在 Skill 中穷举全场景并写死固定执行步骤**：场景无法穷举，且随着模型能力提升，过细的硬编码流程反而限制模型因题施策。否决，改为「薄宪法 + 工具手册 + 校准样例」。
3. **允许 L2 验收执行用例 JSON 里的任意 shell 命令**：存在命令注入风险；MVP 阶段收敛为纯声明式断言（文本/正则/JSON/终态），复杂代码验收由独立沙箱测试任务承担。

## Consequences

- `pony-agent` 具备零外部依赖的本地自测（`npm run eval:selftest`）与对接线上 Langfuse 的完整评估闭环（`npm run eval:run`）。
- **当前 MVP 边界**：`scripts/eval/runner.py` 目前仅支持单轮 `prompt` + 全局单一 `--workspace` + 纯声明式 L2，尚未自动按用例 `metadata` 检出历史 `git commit` 或注入工具 Stub；复杂冷冻夹具在 Runner 补齐隔离/回放能力前由独立夹具目录或专用测试脚本承载。
- 线上真实实验依赖本机已配置 Langfuse 凭据（`~/.config/langfuse/credentials` 与 `LANGFUSE_EVAL_TOKEN`）及可用 `ponycli`；无凭据环境可通过 `npm run eval:selftest` 或 `--cases-file --offline --agent-cmd <path>` 验证逻辑。
- 自进化飞轮将「修改 Harness 代码/配置、写入正式题库、淘汰旧题」显式设为人工拍板停点，确保评估标尺不被自动化流程漂移或刷分。
