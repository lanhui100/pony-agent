# Agent Note: Harness 极简模式（Minimal Mode）设计与落地

Status: implemented

## Problem

当前 `pony-agent` 默认以全功能编排模式运行：向模型暴露 40 个内建工具（Schema 约 10K–13K tokens）与外部 MCP 工具，并在四层 Prompt 中注入 `BASE_PROMPT_TEMPLATE`、`TEAM_POLICY_TEMPLATE`、`domain_profile`、`AGENTS.md`（上限 64 KiB）、Skills 目录（上限 16 KiB）以及 Goal/Todo/Plan 易变提醒。空会话首轮固定上下文开销可达 15K–30K+ tokens。

业界对 DeepSeek Harness（`minimal` / `sdk-minimal`）、Pi Agent（4 核心工具 + 精简 Prompt）与 Microsoft Freehand（`arXiv:2612.02442`）的源码与基准研究表明：
1. 对前沿强推理模型，过度编排的 Prompt 与冗余工具面会造成工具选择干扰与额外 Token/耗时成本；
2. 对次一级/较弱模型，完全取消重型编排护栏反而会导致 5.1–6.7 pp 的准确率退化。

因此需要一个正交、可选的极简运行模式，既能为前沿强模型与基准评测释放极简 Harness 的性能与成本收益，又不破坏默认 `Standard` 模式对多模型与团队协作场景的稳定性。

## Decision

引入正交枚举 **`HarnessMode { Standard, Minimal }`**（默认 `Standard`，零破坏向后兼容），采用「Pi 四工具底盘 + DeepSeek 终态极简 Prompt + Freehand 轻量单行 Meter」的组合设计：

1. **协议与持久化单源**：
   - 在 `crates/pony-protocol/src/harness_mode.rs` 定义 `HarnessMode`、`VisionInputSupport` 与 `minimal_mode_allowed_tools()`（基础 4 工具：`Run`、`Read`、`Edit`、`Write`；视觉模型追加 `ViewImage`）。
   - 在 `crates/pony-tools/src/app_settings.rs` 新增持久化字段 `harness_mode`（落盘键 `harnessMode`，缺省 `standard`），在 `crates/pony-tools/src/harness_mode.rs` 提供会话级 `HarnessModeStore`，解析优先级严格为：`单轮显式 TurnInput/CLI > 会话级覆盖（TUI /mode）> AppSettings 默认 > Standard`。
2. **极简 Prompt 与上下文对齐**：
   - 新增独立模块 `crates/pony-tools/src/minimal_prompt.rs`（避免膨胀 2,999 行的 `context.rs`），保留 `"You are Pony Agent"` 首句以兼容 `prompt_layers_are_ordered()` 层序不变量，跳过 `TEAM_POLICY_TEMPLATE`、`domain_profile`、`semistable`（`AGENTS.md`/Skills 目录）、`memory` 与 Goal/Todo/Plan 注入。
   - 易变层仅保留最小 `Environment(cwd, platform, shell, git_branch)`、必要图片能力说明与 Freehand 风格单行只读状态 Meter（`[meter] turn N | context X/Y tokens (...) | total in ...`）。
   - `stable_compaction_prefix()` 同步感知会话 `HarnessMode`，确保 Prefix-Fork 压缩前缀与主对话 KV-Cache 一致。
3. **双守门工具裁剪与防误熔断**：
   - 在 `crates/pony-agent-core/src/agent/minimal_mode.rs` 实现 `effective_tool_surface_policy()`，将极简白名单与 `self.tool_surface_policy` 取交集（绝不放宽子代理限制），并在 `turn_prep.rs`（跳过外部 MCP、Skills 与 Plan 提交）与 `tool_exec.rs`（经 `DispatchContext` → `ToolExecutionContext` 透传）实施双守门。
   - **Plan 模式安全边界**：`governed_executor` 始终强制执行 `plan_mode_gate`（不因极简模式静默绕过写/执行保护）；在 TUI/CLI 中从 Plan 模式切换至 `/mode minimal` 时显式退出 Plan 模式并回执提示，在极简模式下调用 `/plan` 时明确拒绝并提示先切回 `standard`。
   - 在 `limits.rs` 中对 `HarnessMode::Minimal` 将 `max_consecutive_same_tool_failures` 下界放宽至 12（`Standard` 保持 4），避免探索与调试高度集中在 `Run` 上时因连续 4 次非零退出触发误熔断。
4. **三端入口与契约同步**：
   - CLI（`crates/pony-cli`）支持 `--harness-mode <standard|minimal>` 与 `--minimal`；TUI（`crates/pony-tui`）支持 `/mode [minimal|standard]` 斜杠命令与状态提示；Desktop UI（`src/types/`、`src/stores/`、`src/components/config/`）同步 TS 类型、设置开关与 `TurnInput.harnessMode` 透传。

## Alternatives considered

- **方案 A：照搬 Freehand 纯 `Run`（单 Bash 工具）+ 模型裸写 `transcript.json` 自管理上下文**。落选：纯 `Run` 会绕过 `Write`/`Edit` 的 `write_with_rewind_capture()` 与 `cas_conflict` 并发写保护，破坏 `/rewind` 与 Diff 卡片；裸写 `transcript.json` 与现有 SQLite/JSONL 持久化体系冲突，且 Freehand 消融实验已表明准确率与绝大部分省钱收益来自精简 Prompt 与裁剪工具，而非 `transcript.json` 自编辑。
- **方案 B：直接把 `Minimal` 塞进现有 `WorkspaceMode`（`coding` | `work`）**。落选：`WorkspaceMode` 表达领域任务偏好，`HarnessMode` 表达工具面与编排强度，二者语义正交，混用会破坏现有设置页与领域提示词契约。
- **方案 C：保留 `Standard` 为默认，新增正交 `HarnessMode::Minimal` + Pi 四工具底盘 + 轻量 Meter（本决策）**。既降低首轮固定上下文 60%–80%，又完整保留 Rewind/Diff/UI 卡片与弱模型默认护栏。

## Consequences

- **正向**：前沿强推理模型与评测场景可一键切换极简模式，大幅降低首轮固定 Token 与多工具选择干扰；默认 `Standard` 行为零变化；新代码拆独立模块满足 `size:check` 与 `fn_params_excessive_bools = 0` 门禁。
- **代价与后续**：极简模式下不注入项目 `AGENTS.md` 与外部 MCP 工具，依赖团队协作、Plan Mode 或自定义 Skills 的任务仍应使用 `Standard` 模式；后续可基于 `scripts/eval/runner.py` 实测数据按需评估纯 Shell 评测子档位。
