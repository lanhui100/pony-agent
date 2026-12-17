# Pony Agent Harness Eval Runner

基于 Langfuse v3（`lf trace` / `lf eval` 门面）的轻量 Harness 评估闭环：

- **Langfuse 承担**：任务集（Datasets）、版本实验对比（Dataset Runs）、打分存储（Scores）与 L3 LLM-as-a-Judge。
- **本目录承担**：无头驱动 `pony`（CLI 子命令）执行用例、L1 确定性规则体检（死循环、报错率、上下文峰值、缓存命中、Token、耗时）、L2 声明式任务验收，以及经由 `bin/lf` 回写 Run 绑定与分数。

## 文件说明

- `score-configs.json`：9 个标准四维打分项规范（名称均 ≤ 35 字符，幂等同步至 Langfuse）。
- `scoring.py`：L1 规则体检与 L2 声明式验收纯函数引擎（零第三方依赖）。
- `runner.py`：评估 Runner CLI（`sync-configs` / `run` / `score-trace`），全程复用 `.agents/skills/langfuse-eval/bin/lf`。
- `sample-cases.json`：3 条标准用例样例（支持离线 `--cases-file --offline` 演练）。
- `runner.spec.py`：内置 Mock Langfuse v3 Server 的端到端自测（真实调用 `lf-trace` 与 `lf-eval`）。

## 常用命令

```bash
# 1) 本地端到端自测（零外部依赖、无需凭据）
npm run eval:selftest

# 2) 首次使用：幂等同步打分项规范到 Langfuse
python3 scripts/eval/runner.py sync-configs

# 3) 拉取 Langfuse 数据集跑一轮版本实验
python3 scripts/eval/runner.py run \
  --dataset pony-harness-core \
  --run main-20261211

# 4) 对单条已有线上 Trace 跑 L1 规则体检（可选 --push 写回）
python3 scripts/eval/runner.py score-trace <trace_id> --push

# 5) 离线演练（不访问 Langfuse）
python3 scripts/eval/runner.py run \
  --cases-file scripts/eval/sample-cases.json \
  --offline
```
