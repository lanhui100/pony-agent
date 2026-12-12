---
name: harness-eval-evolve
description: 何时用：用户要求评估 Pony Agent Harness 运行质量、基于某个 session_id/trace_id 沉淀 Bad Case、对比新旧版本或模型表现、或启动定期/改后自进化评估巡检时——遵循原则导向与真实 Trace 取证，自主生成针对场景的评估方案并复用 lf trace / lf eval / scripts/eval/runner.py 完成闭环。
---

# harness-eval-evolve —— Pony Agent 自进化评估指引（原则导向）

本技能不是死板剧本，而是面向强模型的**评估宪法 + 工具手册 + 校准样例**：锁死事实纪律与审批红线，保留评估方案设计的充分自主权，随模型能力提升持续有效。

## 真相源

- `AGENTS.md` —— 常载命约（凭据零入库、机器可查承诺配命令）
- `.agents/skills/langfuse-trace/SKILL.md` —— 只读取证面（`lf trace`）
- `.agents/skills/langfuse-eval/SKILL.md` —— 评估写入面（`lf eval`）
- `scripts/eval/runner.py` & `scripts/eval/scoring.py` —— 无头批量执行、L1 规则体检与 L2 声明式验收
- `scripts/eval/score-configs.json` —— 标准四维打分项规范（名称 ≤ 35 字符）
- `.agents/notes/implemented/process/2026-12-11-harness-eval-evolve-loop.md` —— 本评估闭环的架构决策记录

## 不可动摇的红线（锁死）

1. **真实 Trace 说话**：禁止凭感觉或零散日志下结论；每条归因必须锚定具体 `trace_id` 与 observation 节点。
2. **工具与权限边界**：只读取证走 `lf trace`，写任务集/绑定/打分走 `lf eval`，批量执行走 `scripts/eval/runner.py`；不重造 Langfuse 看板或自建存储；自测数据一律用 `eval-selftest-<YYYYmmddTHHMMSS>` 前缀；严禁输出或落库明文密钥。
3. **人机审批停点（防 Reward Hacking）**：取证、切片入库、设计针对性用例、跑对比实验、产出诊断报告可自主完成；**修改 Harness 源码、调整打分标准、或归档/淘汰线上题库**前必须呈现证据与 Diff 提案，经用户确认后再执行。

## 通用设计原则（由模型按场景自主组合）

面对用户一句话的任意评估诉求，按以下坐标系**自主设计针对该场景的方案**（靠模型语义判断，不机械套固定模板）：

- **四维平衡**：同时审视**结果**（任务达成与稳定性）、**过程**（工具路径是否克制、有无死循环）、**效率**（步数/耗时/Token/缓存命中）、**稳健**（报错恢复与权限边界），避免单看正确率掩盖退化。
- **三层漏斗**：优先用便宜且确定的 **L1 规则体检**（死循环/报错率/上下文峰值）与 **L2 客观验收**（文本/JSON/终态断言）锁定硬指标，再用 **L3 语义裁判**（Langfuse LLM-as-a-Judge 或定向复盘）抓软质量问题。
- **真实 Bad Case 三种冷冻法**（复现最小触发条件，而非还原整个世界）：
  1. **决策 / 上下文类** → 冻结脱敏后的历史对话与工具输出快照；
  2. **代码 / 文件任务类** → 提炼 3–5 个文件的迷你固定夹具，或锁定历史 `git commit` SHA 临时检出；
  3. **外部工具 / 报错类** → 录制当年真实报错/异常输出作为固定替身（Stub/Mock）回放。
- **版本 Diff 优先于绝对分**：用同一套题对比改前 Baseline 与改后 Run，重点检查「目标故障标签是否改善」与「其它标签是否被误伤退化」；对连续多版本 100% 稳定通过的老题提出降级/淘汰建议，保持核心题库锋利。

## 机械工具参考（按需调用）

```bash
LF=.agents/skills/langfuse-eval/bin/lf

# 1) 连通性与打分规范同步
$LF health
python3 scripts/eval/runner.py sync-configs

# 2) 按会话或时间窗取证（只读）
$LF trace ls --session <session_id> --limit 10
$LF trace tree <trace_id>

# 3) 沉淀 Bad Case 或单条 Trace L1 体检
$LF eval dataset add <dataset> --from-trace <trace_id> --meta '{"tag":"<fault>"}'
python3 scripts/eval/runner.py score-trace <trace_id> [--push]

# 4) 跑一轮版本对比实验（线上数据集或本地离线夹具）
python3 scripts/eval/runner.py run --dataset <dataset> --run <run_name>
python3 scripts/eval/runner.py run --cases-file scripts/eval/sample-cases.json --offline
```

## 校准样例（正反成对）

| 场景 | ✅ 正例 | ❌ 反例 | 判定依据（具体事实） |
|---|---|---|---|
| 用户指定失败 session 做 Bad Case | 先 `lf trace ls --session <id>` + `lf trace tree` 定位到第 4 步 `grep_search` 连续 4 次同参报错，提炼最小复现夹具并用 `--from-trace` 入库，停在修复提案等确认 | 直接把用户原话拷进 `--input`，不看 trace 就改提示词并提交代码 | 原话依赖实时环境无法复测；未看树无法区分模型问题还是工具报错问题；跳过审批违反红线 |
| 用户要求评估某个新场景（如多 Agent 压缩损耗） | 按四维原则自主切片相关 Trace，设计针对上下文峰值与最终交付的对比实验，输出改前/改后 Diff 与具体 `trace_id` 证据 | 回复「Skill 里没写多 Agent 压缩模板，无法评估」或只给一段定性感想 | Skill 只定原则与工具，具体评估方案应由模型结合场景自主生成并量化取证 |
| 题库持续演进 | 指出 3 条连续 5 个 Run 均为 `pass` 的旧题建议移出核心集，同时提议把本周 2 条新翻车 Trace 沉淀入库，待用户拍板 | 自行覆盖/废弃线上已有用例，或为了提高通过率放宽 L2 断言 | 调整考题或放宽标尺属于评判标准变更，必须显式呈现证据交人确认 |

## 验证与报告格式

完成一次评估或 Bad Case 处理后，按下面格式向用户交付（缺项写 `-`，不编造）：

```
目标      <一句话说明本次评估/复盘的场景与范围>
证据      <关键 trace_id / run_name 及 lf 命令结果摘要>
四维诊断  结果=<...> | 过程=<...> | 效率=<...> | 稳健=<...>
改动建议  <具体到模块/策略的优化提案，或新增/降级用例清单>
待确认    <明确列出需要用户拍板的下一步动作（改代码 / 入库 / 合并等）>
```

技能与 Runner 自证命令：

```bash
npm run eval:selftest
grep -rnE "(sk|pk)-lf-[A-Za-z0-9]{8,}" .agents/skills/harness-eval-evolve/ scripts/eval/ ; echo "expect 0 hits"
```
