# Agent Note: 智选（Smart Route）一致性、备注安全与池路由语义加固

Status: implemented

## Problem

审计 [2026-12-15-smart-route-model-tier-and-note.md](2026-12-15-smart-route-model-tier-and-note.md)（#285）落地实现时，发现六类可复现的边界缺陷与口径漂移：

1. **预设等级推断存在盲区**：小参数量枚举表漏掉 `0.6b` 等常见值（`qwen3-0.6b` 误判 `standard`）；`mistral-large-*` / `llama-3.1-405b` 等大模型仅判 `standard`；`chatgpt-4o-latest`、`gpt-oss-120b` 落为未分级。
2. **备注规范化 Rust ↔ TS 并非严格 1:1**：Rust 用 `is_control()/is_whitespace()`、TS 用显式正则，`U+0085`(NEL) 与 `U+FEFF` 两端结果不同；两端都未剥离 BiDi 覆盖符与零宽等 Cf 格式字符，而 `note` 会进入 Lead 的 system/developer 提示词。
3. **备注超限静默处理**：TUI 满 60 字符后静默吞键、无任何提示；桌面端允许继续输入并在保存时静默截断。
4. **智选池成员判定三处口径不一致**：核心 `entry_qualified_match` 与 TUI 认 `provider_id/model` 和 `provider_name/model` 两种限定前缀，桌面 `delegationPoolAliases` 只认 `providerId/*`；旧配置里 `Provider Name/model` 条目在桌面显示「未加入」且无法一键移出。
5. **仅按能力委派时选型语义不透明**：`resolve_declarative_target` 在只给 `required_capabilities`（无 `tier`）时恒取排序首位 = 最低等级模型，用户优选的高阶能力模型无优先权；池上下文指南未说明。
6. **TUI 面板状态与文档缺口**：`Tab` 切视图丢失选中锚点；空视图按 Enter 直接关闭面板且 `keys_modal.rs` 仍追加「已切换模型」消息；`is_model_in_delegation_pool` 只做精确匹配、依赖调用方传别名，易被新调用方误用。

## Decision

1. **tier 推断参数阈值化（C8）**：`infer_model_tier` / `inferModelTier` 以 `^(\d+(\.\d+)?)b$` 解析参数量，`0 < v ≤ 8.0` 一律 Light（取代枚举表）；Advanced 词表补 `large`；`chatgpt` 视作 `gpt` 家族（`chatgpt-4/4o/5`）；`gpt-oss-*` 归 Standard。既有判定优先级与其余规则保持不变。
2. **note 规范化严格对齐 + 剥离格式符（C9）**：两端同集合剥离 Cf/BiDi/零宽（`U+00AD`、`U+061C`、`U+180E`、`U+200B..=U+200F`、`U+202A..=U+202E`、`U+2060..=U+2064`、`U+2066..=U+206F`、`U+FEFF`、`U+FFF9..=U+FFFB`）；`U+0085` 统一按空白折叠；保留 ≤60 Unicode 码点、折叠空白、trim 与空值 `None` 语义。
3. **共享夹具单真源（C13）**：新增 `tests/fixtures/smart-route-parity.json` 作为 tier + note 的跨端一致性夹具，Rust（`include_str!`）与 TS（`fs.readFileSync`）在同一文件上逐条断言，任何一侧漂移立即判红。
4. **池成员别名口径统一（C10 / C17）**：TS `delegationPoolAliases` / `isInDelegationPool` / `toggleDelegationPool` 增加可选 `providerName`，补齐 `providerName/id`、`providerName/model` 别名；桌面调用点透传 provider 显示名。TUI 新增 `is_model_item_in_delegation_pool(state, provider_id, id, model)` 单一封装（快照优先、否则走别名），`panels.rs` 委托调用，原 `is_model_in_delegation_pool` 仅保留精确匹配语义。
5. **能力委派优先优选（C11）**：`resolve_declarative_target` 在无 `target_tier` 时先取 `is_preferred` 的候选，否则回退首个（最低等级）；`[Smart Route Pool]` Guidelines 同步说明。`try_global_default_fallback`（可回落池外全局默认，fail-soft）与 `resolve_default_target`（宿主已在运行故 `HostAvailabilityCheck::Skip`）语义补文档注释。
6. **备注超限可见（C14）**：TUI 满 60 后再输入即设 `edit.error = "简短备注最多 60 个字符"`（不改变缓冲）；桌面端 `saveModelForm` 在码点数超 60 时拒绝保存并 `showToast` 提示，不再静默截断。
7. **TUI 面板状态（C15 / C16）**：`cycle_model_panel_filter` 切换视图前捕获当前选中项 `(provider_id, id)`，切换后按复合键/模型 id 重锚并钳位；`select_current_model` 空视图返回 `None` 时不关闭面板并给出状态提示，`keys_modal.rs` 仅在 `Some` 时追加切换消息。
8. **保留 `active_default_model_selector` 原语义（原 C12 否决）**：该函数要求显式 `selected_provider_id` 是有意安全不变量——无显式默认时禁止回落全局默认，否则 `explicit_model_in_pool_never_escapes_to_forbidden_provider` 等不变量被打破（智选池内目标不可用时会逃逸到未授权 provider）。改动尝试使既有测试转红，已回退；仅保留两者差异的文档说明。

## Alternatives considered

1. **在 TUI 与桌面端各自维护一份 tier 推断/note 规则并靠人工同步**。否决：审计已证实手工镜像会漂移（U+0085/U+FEFF 分叉）；改为共享 JSON 夹具由两端测试共同读取，把漂移变成机器可见的红灯。
2. **让 `active_default_model_selector` 像 `active_default_model_id` 一样回落首个 provider**。否决：`active_default_model_id` 服务于 UI 展示，而 `active_default_model_selector` 是路由回落入口；回落首个 provider 会让未显式选默认时也能落进任意 provider，破坏池白名单不变量（已有 2 条测试守在门口）。
3. **备注超限时直接静默截断（现状）或禁止输入**。否决：静默截断会让用户丢失已输入内容且无感知；TUI 端改为报错提示、桌面端拒绝保存提示，既保留输入又不骗用户。
4. **仅按能力委派时强制要求 `tier`**。否决：会破坏 Lead 的自然用法（只关心图像/音频能力）；改为「未指定 tier 时优选优先、否则最低等级」，兼顾成本与用户意图。
5. **把 Cf/BiDi 过滤放到 Lead 提示词渲染层而非规范化层**。否决：规范化层是两端共用真源（落盘、展示、注入三处一致）；渲染层再剥一次会成为第二份规则，易漂移。

## Consequences

- 正面：`qwen3-0.6b`、`mistral-large-*`、`chatgpt-4o-latest`、`gpt-oss-120b` 等不再误分级/落空；`note` 无法携带 BiDi/零宽不可见字符污染 Lead 提示词；Rust 与 TS 的 tier/note 行为由同一夹具锁死；桌面端可识别/移出 legacy `providerName/model` 条目；能力委派优先尊重用户优选；TUI 视图切换不丢选中项、空视图不再误报切换；超限输入有明确反馈。
- 风险与注意：`tests/fixtures/smart-route-parity.json` 成为跨端契约文件，新增规则必须同时改两端并在夹具补用例；`resolve_declarative_target` 无 tier 分支行为由「恒最低等级」改为「优选优先」——对于配置了 preferred 模型的用户会改变委派选型，但仅在未指定 tier 且只用能力约束时生效；`providerName` 别名匹配增加一次字符串比较开销，可忽略。
- 验证：`bash scripts/cargo-lane.sh test -p pony-protocol --lib delegation`（6/6）、`bash scripts/cargo-lane.sh test -p pony-provider --lib delegation`（10/10）、`npx vitest run src/stores/__tests__/provider-tier.spec.ts`（8/8）；详见 `.dev-team/t2-rust-receipt.md`、`.dev-team/t3-ui-receipt.md`。
