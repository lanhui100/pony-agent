---
name: harness-eval-evolve
description: 何时用：仅当用户明确点名要求评估 Pony Agent Harness 运行质量、基于某个 session_id/trace_id 沉淀 Bad Case、对比新旧版本或模型表现、或启动自进化评估巡检时——遵循原则导向与真实 Trace 取证，自主生成针对场景的评估方案并复用 lf trace / lf eval / scripts/eval/runner.py 完成闭环。
disable-model-invocation: true
---

# harness-eval-evolve —— Pony Agent 自进化评估指引（原则导向）

本技能是面向强模型的**评估宪法 + 工具手册 + 校准样例**：锁死事实纪律、输入契约与审批红线，保留评估方案设计的充分自主权，随模型能力提升持续有效。

## 真相源

- `AGENTS.md` —— 常载命约（凭据零入库、机器可查承诺配非零退出命令）
- `.agents/skills/README.md` —— 技能五要素契约与五条纪律
- `.agents/skills/langfuse-trace/SKILL.md` —— 只读取证面（`lf trace`，退出码 0/2/3/4/5）
- `.agents/skills/langfuse-eval/SKILL.md` —— 评估写入面（`lf eval`，退出码 0/2/3/4/5）
- `.agents/skills/trace-audit-loop/SKILL.md` —— 与本技能分工：`trace-audit-loop` 负责定时巡检队列与审计状态机；本技能负责按需/定向 Harness 评估、Bad Case 沉淀与版本 Diff 实验
- `scripts/eval/runner.py` & `scripts/eval/scoring.py` —— 无头批量执行、L1 规则体检与 L2 声明式验收
- `scripts/eval/score-configs.json` —— 9 项标准四维打分规范（名称 ≤ 35 字符）
- `.agents/notes/implemented/process/2026-12-11-harness-eval-evolve-loop.md` —— 评估闭环与当前 MVP 边界的 ADR

## 输入契约（缺 scope 即停）

开工前必须有明确锚点（满足其一即可）：`session_id`、`trace_id`、时间窗/标签切片、或目标 `dataset` 名称。**缺少任何锚点时直接停下向用户报告缺少的参数，不擅自拉全量线上数据或臆测范围。**

## 不可动摇的红线（锁死）

1. **真实 Trace 说话**：禁止凭感觉或零散日志下结论；每条归因必须锚定具体 `trace_id` 与 observation 节点。
2. **工具与权限边界**：只读取证走 `lf trace`，写任务集/绑定/打分走 `lf eval`，批量执行走 `scripts/eval/runner.py`；不重造 Langfuse 看板；自测数据一律用 `eval-selftest-<YYYYmmddTHHMMSS>` 前缀；严禁输出或落库明文密钥。
3. **人机审批停点（防 Reward Hacking）**：只读取证、生成本地用例草案、写入 `eval-selftest-*` 预演、跑对比实验与出诊断报告可自主完成；以下动作**必须先呈现证据与提案、经用户确认后再执行**：
   - 修改任何源码、系统提示词、Skill、配置、`scoring.py` 阈值或 L2 断言；
   - 向**正式** Langfuse 数据集写入/追加用例（`dataset add` 到非 `eval-selftest-*` 库）；
   - 归档/淘汰线上题库或调整 `score-configs.json`。

## 通用设计原则（由模型按场景自主组合）

面对有明确锚点的任意评估诉求，按以下坐标系**自主设计针对该场景的方案**（靠模型语义判断，不机械套固定模板）：

- **四维平衡**：同时审视**结果**（任务达成与稳定性）、**过程**（工具路径是否克制、有无死循环）、**效率**（步数/耗时/Token/缓存命中）、**稳健**（报错恢复与权限边界）。
- **三层漏斗**：优先用便宜且确定的 **L1 规则体检**（死循环/报错率/上下文峰值）与 **L2 声明式验收**（文本/正则/JSON/终态断言）锁定硬指标，再用 **L3 语义裁判**（Langfuse LLM-as-a-Judge 或定向复盘）抓软质量问题。
- **真实 Bad Case 三种冷冻原则**（复现最小触发条件，而非还原整个世界）：
  1. **决策 / 上下文类** → 冻结脱敏后的历史对话与工具输出快照；
  2. **代码 / 文件任务类** → 提炼 3–5 个文件的迷你固定夹具，或锁定历史 `git commit` SHA 临时检出；
  3. **外部工具 / 报错类** → 录制当年真实报错/异常输出作为固定替身（Stub/Mock）回放。
  - **当前 MVP 边界（诚实声明）**：`scripts/eval/runner.py` 当前仅支持单轮 `prompt` + 全局单一 `--workspace` + 纯声明式 L2，尚未自动消费 `metadata` 里的 `commit_sha`/`fixture`/`tool_stub`；复杂冷冻夹具需在独立隔离目录或专用测试脚本中承载，不得假定 Runner 会自动切换历史 commit。
- **版本 Diff 与题库演进**：用同一套题对比改前 Baseline 与改后 Run，核查目标故障改善且其它维度无退化。提议淘汰老题时**必须附带简化证据链四件套**（owner、producer/consumer 路径、消失/保留清单、最强反方），且**核心回归守门题永久豁免淘汰**。

## 机械工具参考（需在仓库根目录执行）

```bash
ROOT="$(git rev-parse --show-toplevel)"
LF="$ROOT/.agents/skills/langfuse-eval/bin/lf"

# 1) 连通性与打分规范同步（退出码 0/2/3/4/5 见 langfuse-eval/SKILL.md）
"$LF" health
python3 "$ROOT/scripts/eval/runner.py" sync-configs

# 2) 按会话或时间窗取证（只读）
"$LF" trace ls --session <session_id> --limit 10
"$LF" trace tree <trace_id>

# 3) 建库与沉淀 Bad Case（注意：--input 与 --from-trace 互斥！）
#    - 脱敏/最小夹具入库（推荐）：用 --input 并把来源 trace 记入 --meta
#    - --from-trace 仅在确认 trace.input 已脱敏且自足时原样沉淀
"$LF" eval dataset create <dataset> --description '<desc>'
"$LF" eval dataset add <dataset> --input '{"prompt":"..."}' --expected '...' --meta '{"source_trace_id":"<id>","tag":"<fault>"}'
"$LF" eval dataset add <dataset> --from-trace <trace_id> --meta '{"tag":"<fault>"}'
"$LF" eval run ls <dataset>

# 4) 单条 Trace 体检或批量版本实验（--json 可放子命令前后；加 --fail-on-error 可作门禁）
python3 "$ROOT/scripts/eval/runner.py" score-trace <trace_id> --json [--push]
python3 "$ROOT/scripts/eval/runner.py" run --dataset <dataset> --run <run_name> --json [--dry-run] [--fail-on-error]
python3 "$ROOT/scripts/eval/runner.py" run --cases-file "$ROOT/scripts/eval/sample-cases.json" --offline --agent-cmd '<ponycli_path>' --json
```

> 退出码说明：`runner.py run` 默认仅在绑定/推分失败或线上丢失 Trace 时返回 `exit 1`，业务指标是否通过以 `--json` 的 `summary` 为准；需要 L1/L2 失败直接非零退出时显式传 `--fail-on-error`。

## 校准样例（正反成对）

| 场景 | ✅ 正例 | ❌ 反例 | 判定依据（具体事实） |
|---|---|---|---|
| 沉淀需脱敏的失败样本 | 用 `lf trace tree <id>` 定位根因后，提炼脱敏后的最小 JSON 通过 `dataset add <ds> --input '...' --meta '{"source_trace_id":"<id>"}'` 准备草案，经确认后写入 | 同时传 `--input` 与 `--from-trace`，或直接 `--from-trace` 把未脱敏原始输入写入正式数据集 | `lf-eval` 中 `--input` 与 `--from-trace` 强制互斥（exit 2），且正式库无 API 删除口，未脱敏原样写入不可逆 |
| 判读 `runner.py run` 结果 | 检查 `--json` 输出的 `summary`（`l1_fail=1, l2_passed=1/2`）或传 `--fail-on-error`，如实报告失败项与具体 `trace_id` | 看到 `runner.py run` 返回 `exit 0` 就宣布「评估全部通过」 | `runner.py run` 不传 `--fail-on-error` 时仅反映运行与落库无异常，不代表 L1/L2 全绿 |
| 区分正常连续工具调用与死循环 | 同工具连续 3 次调用但入参不同（`loop_count=0`），或离线模式无入参（`loop_check_degraded=true`）时不误判死循环；仅同参连续 ≥3 次或 A→B 交替 ≥3 轮判 `fail` | 看到连续 3 次 `read_file` 读不同文件就报「死循环 FAIL」 | `scoring.py` 对完整入参做 SHA-256 比对，缺失入参时显式降级不误报 |

## 验证与报告格式

完成一次评估或 Bad Case 处理后，按下面格式向用户交付（缺项写 `-`，不编造）：

```
目标      <一句话说明本次评估/复盘的锚点与范围>
证据      <关键 trace_id / run_name 及 lf / runner 命令结果摘要>
四维诊断  结果=<...> | 过程=<...> | 效率=<...> | 稳健=<...>
改动建议  <具体到模块/策略的优化提案，或待确认的新增/降级用例草案>
待确认    <明确列出需要用户拍板的下一步动作（改代码 / 写入正式库 / 合并等）>
```

技能与 Runner 自证命令（均须非零失败可判）：

```bash
npm run eval:selftest
! grep -rnE "(sk|pk)-lf-[A-Za-z0-9]{8,}" .agents/skills/harness-eval-evolve/ scripts/eval/
```
