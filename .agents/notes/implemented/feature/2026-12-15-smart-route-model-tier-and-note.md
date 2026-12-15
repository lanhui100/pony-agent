# Agent Note: 智选（Smart Route）模型等级自动推断、简短备注与跨端交互完善

Status: implemented

## Problem

原有「委派池（Delegation Pool）」体系存在四处体验与能力缺口：

1. **命名拗口**：UI 与提示词中的「委派池」过于工程化，不利于用户理解其「主模型按子任务复杂度自主路由」的定位。
2. **等级几乎全为未分级**：虽然协议层已有 `light / standard / advanced` 三档，但 TUI 模型面板既无法设置等级也未展示智选/等级标识，新拉取的模型默认全部为 `unclassified`，导致按等级路由形同虚设。
3. **缺少用户经验注入渠道**：模型名和能力布尔位无法表达「前端样式强、响应快」「复杂后端架构一般」等实战体验，主模型难以据此择优派发。
4. **跨提供商总览缺失**：智选池天然跨多个提供商，但桌面端与 TUI 均只按当前提供商查看模型列表，无法一眼审视完整智选阵容。

## Decision

1. **统一用户态命名为「智选（Smart Route）」**，保留 `providers.json` 既有 JSON 键 `delegation_pool`（及 IPC `delegationPool`）不变，确保存量配置零迁移、100% 向后兼容。
2. **新增模型简短备注字段 `note: Option<String>`**：
   - 单行规范化（剔除非空白控制字符、折叠空白/换行为单空格、按 Unicode 码点上限 `MODEL_NOTE_MAX_CHARS = 60` 截断）；
   - 通过 `ModelCapabilitiesPatch` 定点写入 `providers.json`，并随 `[Smart Route Pool]` 注入主模型上下文（`| note=...`），供 Lead 在选型时参考。
3. **新增预设等级推断 `infer_model_tier`（Rust ↔ TS 镜像一致）**：
   - 显式声明的 `tier` 始终优先；未声明时按常见模型家族与后缀自动推断（支持带版本号前缀如 `qwen3-turbo` / `llama3.1-70b`、小数参数量 `1.5b` / `0.5b`、推理后缀 `thinking`/`reasoner`/`r1` 优先于 `flash`、`:/` 分隔符），未命中则保持未分级。
4. **排序与上下文注入策略**：
   - `cmp_pool_entry` 保持确定性全序：`tier(低→高：light → standard → advanced → unclassified) → is_preferred(优选优先) → model → provider_id → model_id`（TUI 与桌面端「智选总览」面板则按高阶 → 标准 → 轻量展示以便浏览），并在 `[Smart Route Pool]` 中附上任务复杂度 × 思考强度建议表。
   - **已知权衡**：用户切换优选（`Ctrl+F`）会调整同等级内的行序，在 Lead 活跃会话中可能触发一次 Prompt Prefix Cache 失效；这是为了让用户显式标记的优选模型在同一分层内获得最高优先级，且仅在用户主动改优选时发生一次。
5. **TUI 与桌面端全链路交互**：
   - **TUI**：`/models` 面板新增 `Tab` 三视图切换（`全部 / 优选 / 智选` 跨提供商总览，总览直接复用核心 `build_delegation_pool_entries` 单一真源）、`t` 快捷循环等级、`w` 能力编辑器新增 `能力等级` 与 `简短备注`（CJK 超宽尾部滑动窗口显示）、彩色徽标（`智选` / `高阶·推断` / `未分级`）、以及跨提供商 `(provider_id, model_id)` 复合键重锚与 `Ctrl+D` 目标提供商同步。
   - **桌面端（`ProviderConfigPage.vue`）**：新增独立于折叠模型列表区的跨提供商「智选总览 (N)」面板、备注输入框按 Unicode 码点计数（不依赖 UTF-16 `maxlength`）、模型等级首项更新为「自动」并统一回退展示。

## Alternatives considered

1. **重命名持久化字段 `delegation_pool` → `smart_route_pool`**：需要双写与版本迁移逻辑，且会破坏旧版 CLI/TUI 回滚兼容；保留既有键名、仅在 UI/提示词层升级为「智选 / Smart Route」风险最低，故否决。
2. **引入复杂多维打分矩阵（5+ 档位或人工权重分）**：用户维护成本过高，且模型迭代快导致静态分数迅速过期；「3 档等级 + 预设自动推断 + 60 字实战备注」兼顾低维护成本与高表达力，故否决。
3. **TUI 自行维护一套智选池字符串匹配器**：在 OpenRouter 含 `/` 模型名与 `provider_name/model` 别名上容易与核心路由分裂；直接复用 `build_delegation_pool_entries` 作为单一真源更可靠，故否决。
4. **把桌面端「智选总览」放在 `#model-list-body` 手风琴内部**：页面默认态模型列表折叠（ADR 0013），会导致直接点击「智选总览」无可见反馈；移至区头下方独立区块即可在任意折叠态即时展开，故否决。

## Consequences

- 存量 `providers.json` 无需任何手工改动即可直接享有预设等级推断与智选展示；未填 `note` 或 `tier` 的模型继续保持精简落盘（`skip_serializing_if = "Option::is_none"`）。
- Rust 侧核心测试与 TUI 跨提供商回归测试覆盖了协议规范化、预设推断、智选调度、跨提供商 `Ctrl+D` / `Enter`、以及 `Preferred` 视图移出末尾项钳位；前端单测与组件测试镜像覆盖了 Rust ↔ TS 契约一致性与折叠态总览交互。
