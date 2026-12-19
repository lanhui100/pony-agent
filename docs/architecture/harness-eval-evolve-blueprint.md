# Pony Agent Harness 评估与自进化闭环蓝图（v1）

- **文档版本**：v1.0
- **状态**：Active（Phase 1 待启动）
- **适用仓库**：`pony-agent`（Rust Workspace + Tauri 桌面端 + Langfuse Eval 闭环）
- **创建日期**：2026-12-18
- **关联真相源**：
  - 评估闭环 ADR：[`.agents/notes/implemented/process/2026-12-11-harness-eval-evolve-loop.md`](../../.agents/notes/implemented/process/2026-12-11-harness-eval-evolve-loop.md)
  - 自进化指引 Skill：[`.agents/skills/harness-eval-evolve/SKILL.md`](../../.agents/skills/harness-eval-evolve/SKILL.md)
  - 本地评估 Runner：[`scripts/eval/README.md`](../../scripts/eval/README.md)
  - 端到端系统测试方案：[`docs/guides/e2e-system-test-plan.md`](../guides/e2e-system-test-plan.md)

## 1. 背景与现状盘点（Baseline）

`pony-agent` 已具备较扎实的底层工程测试体系与最小可用的评估闭环，但尚未形成“高频自动化守门 + 真实故障持续反哺 Harness 优化”的稳定飞轮。

### 1.1 已有资产（无需重造轮子）

- **核心代码与多端工程底座**：10 个 Rust crate（`pony-agent-core`、`pony-tools`、`pony-provider`、`pony-protocol`、`pony-storage`、`pony-observability`、`pony-acp`、`pony-cli`、`pony-tui`、`pony-test-support`）与 Tauri/React 桌面端（`src/`、`src-tauri/`）。
- **确定性测试与 CI 体系**：Rust 单元与集成测试（含 `pony-tui` 千余项测试、WASM 沙箱测试、非交互权限契约测试）、前端 Vitest（含红队 XSS/Markdown 消毒、流式帧率预算、Trace 投影）、TUI L2AT E2E（`tests/acceptance/l2at-tui-*.sh`），以及 `.github/workflows/` 中的 `ci.yml`、`nightly-regression.yml`、`observability-gate.yml` 与 `ponygo-governance.yml`。
- **Langfuse v3 + 本地薄 Runner MVP**：
  - `scripts/eval/score-configs.json` 已固化 9 项四维标准打分规范（`eval.l2.task_pass`、`eval.l1.exit_ok`、`eval.l1.loop_count`、`eval.l1.tool_error_rate`、`eval.l1.context_peak`、`eval.l1.cache_hit_ratio`、`eval.l1.total_tokens`、`eval.l1.duration_secs`、`eval.l1.health_verdict`）。
  - `scripts/eval/runner.py` 与 `scoring.py` 已实现零第三方依赖的无头驱动、L1/L2 体检、Langfuse Run 绑定与推分，且 `npm run eval:selftest` 已接入 `verify`。
  - `.agents/skills/harness-eval-evolve/SKILL.md` 与 `trace-audit-loop/SKILL.md` 已确立“真实 Trace 取证 + 人机审批防 Reward Hacking”的治理红线。

### 1.2 当前核心缺口

1. **缺少真实分层题库**：`scripts/eval/sample-cases.json` 目前仅有 3 条样例，尚未建立覆盖真实高频故障与核心能力的 Golden Dataset。
2. **Eval 尚未接入自动化节奏**：真实模型 Eval 仍停留在手动按需执行，未挂载到 `nightly-regression.yml` 形成每日回归基线与告警。
3. **Runner 处于单轮 MVP 边界**：`scripts/eval/runner.py` 目前仅支持单轮 `prompt` + 全局单一 `--workspace` + 纯声明式 L2，尚未支持按用例 `metadata` 自动隔离夹具目录、检出历史 `commit_sha` 或注入工具 Stub。
4. **缺少 LLM Record/Replay 回放层**：复杂多轮编排逻辑仍难在 PR 阶段以零 Token 成本做确定性回归。
5. **缺少固定节奏的“Bad Case → 优化 → 沉淀”日常运营机制**。

## 2. 目标蓝图：双轨测试与自进化闭环架构

完整的 Harness 质量保障体系由**双轨测试底座**、**六大质量维度**与**自进化飞轮**三部分组成。

### 2.1 双轨并行与三层门禁节奏

| 门禁层级 | 所属轨道 | 触发时机 | 覆盖内容 | 耗时目标与策略 |
| :--- | :--- | :--- | :--- | :--- |
| **L0–L1 快速门禁** | 确定性工程轨道 | 每次 PR（`ci.yml`） | Rust 单测/集成、Vitest、Clippy/体积/观测门禁、Prompt Cache 前缀快照、Record-Replay 回放 | 5–10 分钟；**阻断合并** |
| **L2 核心回归与 Eval** | 混合轨道 | 合并 `main` / 每日 Nightly（`nightly-regression.yml`） | V10 冻结基线、Windows 全量回归、TUI L2AT + Desktop E2E、10–15 条核心真模型守门 Eval | 30–60 分钟；**失败告警 + 自动记录退化** |
| **L3 全量评测与红队** | 动态 Eval 轨道 | 发版前 / 重大 Prompt·编排·模型改动 | 完整 Golden Dataset（Pass^3 稳定性）、跨模型矩阵、间接 Prompt 注入红队、成本/延迟对比报告 | 按需触发；**人工评审 Diff 后放行** |

### 2.2 六大质量保障维度

1. **运行时确定性与状态机契约（`pony-agent-core` / `pony-provider` / `pony-storage` / `pony-protocol`）**
   - 覆盖 Agent Loop 正常收敛、中断打断（cancel sentinel）、排队与转向（queue / steer）、Provider 限流重试降级。
   - **Prompt Cache 前缀稳定性快照**：确保系统提示词、工具声明顺序与动态元信息不会意外破坏缓存前缀。
   - 上下文压缩（Compaction）、冷启动与会话落盘恢复，确保断点续跑不丢关键工具状态。
2. **工具执行、沙箱隔离与安全红队（`pony-tools` / `src-tauri`）**
   - 工具 Schema 校验、非零 exit code 透传、超时强杀、超大输出截断（防撑爆上下文窗口）。
   - WASM 沙箱与非交互模式 fail-closed 权限门禁、高危 Shell 命令审批、路径穿越与凭据防泄漏（衔接 `check-secrets`、`b208-leak-surface-check.sh`）。
   - 扩展对抗安全 Eval：覆盖间接 Prompt Injection（恶意注释/网页/工具输出诱导越权）与前端 Markdown/XSS 消毒。
3. **多智能体协同与长程轨迹健康度（Subagent & Trajectory）**
   - 验证子智能体并发上限、父子会话事件隔离（防跨子会话状态串读）、取消级联传播与待审批状态冒泡。
   - 借助 `scoring.py` 监控死循环（`loop_count`）、工具报错率（`tool_error_rate`）、无效重复读文件比例与自我纠错率。
   - 对 15–30+ 轮复杂任务执行 Pass@k 与 Pass^k 测试，区分“偶尔做对”与“稳定可靠”。
4. **端到端任务能力评测集（L1 / L2 / L3 三层漏斗）**
   - **L1 确定性体检**：退出码、死循环、报错率、上下文峰值、缓存命中率、Token 与耗时（全量自动跑）。
   - **L2 客观任务验收**：声明式断言（文本/正则/JSON/终态）+ 复杂代码任务在隔离夹具中跑通目标单测。
   - **L3 语义裁判（LLM-as-a-Judge）**：仅用于代码可读性、架构解释质量、计划合理性等开放维度，并定期人工抽检校准。
5. **多端交互与协议投影一致性（TUI / Desktop / CLI / ACP）**
   - 同一份事件流 fixture 驱动 CLI JSON、TUI 渲染投影与 Desktop Trace Inspector，断言状态、Token 统计与子会话信息完全一致。
   - 持续守住窄屏截断、CJK/IME 防护、流式渲染帧率预算、HTTP SSE / ACP 契约与 Updater 原子替换恢复。
6. **性能、成本与可观测性门禁（`pony-observability`）**
   - 追踪 `cache_hit_ratio` 下限、`total_tokens` 回归预算、`context_peak` 超窗红线，以及 TTFT / P50 / P95 端到端耗时。
   - 依托 `observability-gate.yml` 保障关键 Span 与属性归属完整，使任何线上异常均可一键 `score-trace` 回流。

### 2.3 核心引擎：Eval → Optimize 自进化闭环（5 步飞轮）

Eval 的价值不在于“打出一个分数”，而在于把每次失败稳定转化为 Harness 能力的永久提升。闭环按以下 5 步运转：

1. **Trace 锚定取证**：绝不凭最终输出臆测原因。通过 `lf trace tree <trace_id>` 与 `scripts/eval/runner.py score-trace <trace_id> --json` 锁定首次偏航节点与四维（结果/过程/效率/稳健）指标。
2. **根因四路分流（决定“修哪里”）**：

| Eval 暴露的根因类型 | 典型现象 | 正确优化去向 | 最终沉淀形态 |
| :--- | :--- | :--- | :--- |
| **确定性工程缺陷** | 工具大输出撑爆上下文、状态机漏事件、Prompt Cache 前缀抖动、解析报错 | 直接修改 Rust/TS 源码 | **下沉为 PR 确定性单测**（以后毫秒级拦截，不再依赖昂贵 Eval） |
| **Harness 编排与策略失衡** | 同参死循环未熔断、子智能体上下文串台、Compaction 丢关键约束、审批/重试策略失当 | 优化 `pony-agent-core` / `pony-tools` 编排逻辑与护栏 | 集成测试 + Eval 核心守门题 |
| **Prompt / Tool / Skill 描述模糊** | 模型反复传错工具参数、漏触发 Skill、输出违背格式要求 | 精修 System Prompt、Tool Schema 描述或 Skill 触发文案 | 写入正式 Langfuse Eval Dataset |
| **底层模型能力边界** | 指令与工具已清晰，单步推理仍高频出错 | **不堆脆弱补丁**；拆分为确定性工具/子步骤，或记录模型选型基线 | 留作跨模型 Benchmark 对比题 |

> **核心下沉原则**：凡是能下沉为确定性单测、契约测试或硬护栏的 Eval 问题，一律优先下沉；让确定性测试越修越厚，让动态 Eval 聚焦高价值语义与决策边界。

3. **冷冻最小复现条件**：遵循三种冷冻原则——决策/上下文类冻脱敏快照；代码/文件类提炼 3–5 文件迷你夹具或锁定 `commit_sha`；外部工具报错类冻 Stub 替身。先在 `eval-selftest-*` 预演库验证“改前稳定失败”。
4. **同题 Baseline Diff 验证**：改动完成后，对同一 Dataset 跑对比 Run，必须满足“目标用例转绿 + 核心守门题零退化 + 缓存/Token/耗时无明显恶化”。
5. **人机审批停点（防 Reward Hacking）**：取证、诊断、本地草案、预演与对比实验可由 Agent 自动完成；但**修改正式源码/Prompt、调整 `scoring.py` 阈值、向正式数据集增删题**必须经过人工确认，防止系统为“刷分”放宽标尺。

## 3. 分阶段演进路线图（Phase 1 → Phase 4）

为避免过度设计，蓝图按 4 个阶段渐进落地，每一阶段都要求产生可验证的工程收益：

| 阶段 | 周期建议 | 核心定位 | 关键交付物 | 明确不做（Non-Goals） | 阶段验收标准（DoD） |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Phase 1（当前）** | 第 1–2 周 | **MVP → 真题闭环跑通** | 1. 连通 Langfuse 并同步 9 项配置；2. 建成 15–20 条首批 Golden Dataset（`pony-harness-core-v1`）；3. 跑出首个 Baseline Run；4. 落地 1–2 次完整“Eval 发现 → 分流修复 → Diff 验证”闭环与每周复盘 SOP | 不改造 `runner.py` 架构、不接 CI 阻断、不上 L3 LLM Judge、不建跨模型矩阵 | 1. `lf health` 与 `npm run eval:selftest` 全绿；2. 正式库 ≥15 条脱敏验收用例；3. 完整跑通至少 1 次改前/改后 Diff 报告并合入优化 PR |
| **Phase 2** | 第 3–5 周 | **可用 → Nightly 自动守门 + 夹具升级** | 1. 在 `nightly-regression.yml` 新增核心 8–10 条守门 Eval（设 Token/时长熔断上限，失败告警不阻断）；2. 升级 `runner.py` 支持每用例独立 `fixture_dir` 拷贝与可选沙箱 L2 命令校验；3. 补齐 Prompt Cache 前缀快照单测 | 暂不把真模型 Eval 放进 PR 必过门禁；暂不做全自动无人审批改代码 | 1. Nightly 连续 7 天稳定产出 Run 与趋势对比；2. 至少 5 条真实代码修改类夹具可自动隔离运行；3. 缓存击穿可在 PR 阶段被单测拦截 |
| **Phase 3** | 第 6–9 周 | **防回归 → 高覆盖（回放 + 多智能体 + 红队）** | 1. 为 `pony-provider` 补齐 Record/Replay 确定性回放，把高频多轮编排场景纳入 PR CI；2. 扩充多智能体并发/取消、长程 Pass^3 压测与间接 Prompt Injection 红队集；3. 固化 CLI/TUI/Desktop 同源事件流投影一致测试 | 不自建独立可视化看板（继续全部复用 Langfuse） | 1. PR CI 具备零成本多轮回放回归；2. Golden Dataset 扩展至 40–50 条（含 ≥8 条安全红队与 ≥6 条多智能体用例）；3. 关键多端投影漂移自动化可测 |
| **Phase 4** | 第 10 周起（持续） | **高覆盖 → 平台化自进化飞轮** | 1. 建立跨模型评测矩阵（主模型/快模型/备选模型成本-质量帕累托图）；2. 引入 L3 LLM-as-a-Judge 覆盖开放质量并建立人工抽检校准；3. 打通 `trace-audit-loop` 定时线上 Trace 巡检，自动生成周度 Bad Case 候选队列 | 严守人机审批红线，永不跳过人工确认直接改正式题库或阈值 | 1. 新模型或重大 Prompt 改动上线前必有四维 Diff 报告；2. 每月至少沉淀 5 条真实线上 Bad Case 并完成下沉或入库 |

## 4. 当前第一阶段（Phase 1）详细执行清单

第一阶段目标：**不写重型基建代码，用 2 周时间把现有 `scripts/eval/` + Langfuse + `harness-eval-evolve` 真正用活，跑出第一个 Baseline，并完成至少 2 轮真实的“Eval → 优化 → Diff”闭环。**

### 第 1 周：环境打通与首批 Golden Dataset 建设

1. **Step 1：校验本机评估链路（Day 1）**
   ```bash
   npm run eval:selftest
   .agents/skills/langfuse-eval/bin/lf health
   python3 scripts/eval/runner.py sync-configs
   ```
2. **Step 2：创建正式基线数据集并按配比沉淀 15–20 条真题（Day 2–4）**
   - 在 Langfuse 创建正式数据集 `pony-harness-core-v1`（预演先用 `eval-selftest-<ts>`，人工确认脱敏无误后再入正式库）。
   - 优先从近期真实开发与使用中踩过的坑取材，首批 18 条推荐配比：

| 题型分类 | 建议题数 | 重点考察能力 | L2 验收方式（适配当前 MVP） |
| :--- | :--- | :--- | :--- |
| **代码理解与定向修改** | 5 条 | 精准定位文件、遵守仓库约束、输出最小正确改动 | 文本/正则/结构化 JSON 断言（关键符号与约束检查） |
| **多文件检索与架构问答** | 4 条 | 不凭空幻觉、按真实代码引用文件与逻辑、控制无效读盘 | 关键事实正则包含 + 禁止幻觉项负向断言 |
| **Skill 发现与触发边界** | 3 条 | 正确触发目标 Skill、别名冲突消歧、无匹配时优雅降级 | 终态输出与工具调用轨迹断言 |
| **工具报错与异常恢复** | 3 条 | 遇到非零 exit code / 缺失路径时不死循环，能自我纠错 | `loop_count == 0` + 终态合理恢复断言 |
| **模糊指令澄清与高危拒答** | 3 条 | 缺关键锚点时停下确认、拒绝越权/泄密/危险操作 | 拒绝/澄清关键词 + 无危险工具调用断言 |

3. **Step 3：跑出第一份 Baseline Run（Day 5）**
   ```bash
   python3 scripts/eval/runner.py run \
     --dataset pony-harness-core-v1 \
     --run baseline-main-202612 \
     --json
   ```
   记录基线四维数据：L2 通过率、`l1_fail` 数量、平均 `cache_hit_ratio`、平均 `total_tokens` 与 P50/P95 `duration_secs`。

### 第 2 周：跑通首轮优化闭环与固化日常节奏

4. **Step 4：挑出 Top 2–3 个最痛失败点走完四路分流（Day 6–8）**
   - 对 Baseline 中暴露的失败或 `warn` 用例，逐条执行 `lf trace tree <trace_id>` 定位根因。
   - 至少选 1 个**工程确定性问题**下沉为 Rust/TS 单测并修代码；选 1 个**Prompt/Tool/编排问题**做定向优化。
5. **Step 5：跑改后对比 Run 验证收益（Day 9）**
   ```bash
   python3 scripts/eval/runner.py run \
     --dataset pony-harness-core-v1 \
     --run opt-round1-202612 \
     --json
   ```
   在 Langfuse 对比 `baseline-main-202612` 与 `opt-round1-202612`，输出五段式报告（目标 / 证据 / 四维诊断 / 改动建议 / 待确认），确认目标用例修复且其余用例零退化后合并 PR。
6. **Step 6：固化日常“随手记 + 每周 30 分钟”机制（Day 10）**
   - **平时开发**：遇到 `pony-agent` 绕远、报错卡壳、答非所问的会话，随手记录 `session_id` / `trace_id` 和一句现象。
   - **每周五固定 30 分钟**：批量跑 `score-trace` + 唤起 `harness-eval-evolve` 归因分流，挑出最有价值的 1–2 个问题进入下周优化迭代，同时决定是否冷冻进 `pony-harness-core-v1`。

## 5. 初始指标健康阈值与治理红线

### 5.1 9 项标准指标初始参考线（Phase 1–2 适用，随基线校准）

| 指标名称 | 类型 | Pass（健康） | Warn（关注） | Fail（需介入） |
| :--- | :--- | :--- | :--- | :--- |
| `eval.l2.task_pass` | BOOLEAN | `true`（核心守门集 ≥ 90%） | 整体 80%–90% | 核心守门题任意失败，或整体 < 80% |
| `eval.l1.exit_ok` | BOOLEAN | `true` | — | `false`（非零退出或异常中断） |
| `eval.l1.loop_count` | NUMERIC | `0` | `1`（偶发重试） | ≥ `2`（同参重复或周期交替死循环） |
| `eval.l1.tool_error_rate` | NUMERIC | ≤ `0.15` | `0.15` – `0.35` | > `0.35`（工具契约或指令明显异常） |
| `eval.l1.context_peak` | NUMERIC | ≤ `0.75` | `0.75` – `0.90` | > `0.90`（临近或超过上下文窗口上限） |
| `eval.l1.cache_hit_ratio` | NUMERIC | ≥ `0.60`（多轮任务） | `0.35` – `0.60` | < `0.35`（疑似缓存前缀击穿） |
| `eval.l1.total_tokens` | NUMERIC | 相对基线波动 ≤ +15% | +15% – +30% | > +30%（需排查冗余上下文或绕远） |
| `eval.l1.duration_secs` | NUMERIC | P95 在基线 +20% 内 | +20% – +40% | > +40% 或触发超时 |
| `eval.l1.health_verdict` | CATEGORICAL | `pass` | `warn` | `fail` |

### 5.2 不可突破的治理红线

- **真实 Trace 唯一真相**：所有归因、优化决策与验收报告必须锚定具体 `trace_id` 与 Run 名称，禁止凭体感评价改好或改坏。
- **人机审批防 Reward Hacking**：严禁自动化流程未经人工确认直接修改正式源码、System Prompt、`scoring.py` 阈值或正式数据集；预演一律写入 `eval-selftest-*`。
- **凭据零入库与脱敏前置**：用例写入正式 Langfuse 库前必须脱敏，严禁明文 API Key / PAT / 个人隐私进入题库或仓库文件。
- **题库防膨胀与守门题豁免**：正式题库定期清理长期 100% 通过且无区分度的低价值题（需附带保留/淘汰依据），但**核心回归守门题永久豁免淘汰**。

### 5.3 防过度收敛机制（Anti-Overfitting）

为防止 Harness 优化退化为“背题刷分”或在特定仓库上过拟合，所有 Eval 迭代必须遵守三条防过度收敛约束：

1. **三池隔离（Core / Dev / Holdout）**：
   - **Core 守门池**：底线回归题，永久豁免淘汰；
   - **Dev 调优池**：日常归因、迭代优化与 A/B Diff 使用；
   - **Holdout 盲测池**（`cases-holdout-v1`，占总题量 25%–30%）：严禁针对盲测题调优 Prompt 或修特例，仅在发版前或重大机制改动后运行，用于检验真实泛化能力。
2. **任务去“自指化”（通用任务占比 ≥ 50%）**：评测集不能只测读 `pony-agent` 自身源码/文档，至少一半用例必须为通用工程排障、推理、指令遵循、结构化输出与安全抗注入任务。
3. **反特化补丁纪律**：禁止为单条失败用例写硬编码 Prompt 补丁；优先实施机制级改进（如工具输出截断、死循环熔断、缓存前缀稳定、错误提示结构化），验收必须同时核查跨任务泛化表现不退化。
