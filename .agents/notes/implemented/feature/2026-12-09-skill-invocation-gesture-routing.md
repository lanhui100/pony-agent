# Agent Note: 点名技能即加载（runtime 语义层手势 + 常载强制契约）

Status: implemented

## Problem

真实会话 `pa_01a25a89-eed4-7641-ab93-c0464ce121f8`（`ponyllm / workbuddy/deepseek-v4.1-flash`）中，用户消息末尾写了「dev team诊断并修复。」，模型没有加载 `dev-team` 技能，而是单代理连续执行 144 步（125 次 Run / 18 次 Edit / 6 次 Write）。该会话 904 条事件里 `skill_load` 调用 0 次、`spawn_teammate`/`team_task_*` 0 次。

回放会话请求快照确认前置条件全部健康：技能目录里有 `dev-team` 完整描述、47 个工具里 `skill_load` 与全部团队工具齐全、system 段有 "Agent Teams is available in this session"。缺陷因此不在"技能缺失"，而在"点名→加载"这条链路上没有任何强制机制。

全库统计（`sessions.db`）：首条消息点名 `dev team` 的主会话 27 个，只有 7 个真的调用过 `skill_load`（26%）；漏掉的覆盖 deepseek / gemini / claude 多个模型，属系统性缺口。

对照 deepseek-harness（`packages/skill/tool-skill/src/index.ts`）有三处结构性差异：

1. 目录文案是行为约束（"If the user names a skill … call the skill tool with the exact skill name before taking task actions"），pony 只有 "available and loadable on demand"。
2. 工具描述是强制式（"Call it before acting on a task that names or clearly matches a skill"），pony 是"需要该技能的具体步骤时再按需读取"。
3. 确定性手势在 runtime `agent/pre-step`（扫 user 消息里空白边界的 `/name` token 并注入正文），pony 只在 TUI 输入层、且要求整条消息以 `/skill:` 开头，桌面/CLI/headless 没有等价路径。

## Decision

三波同批交付，均以「点名即加载」为验收真值：

1. **常载强制契约（P0）**：三条语义写进基础系统提示 `crates/pony-tools/src/system_prompt_template.rs` 的 `BASE_PROMPT_TEMPLATE`——① 用户点名技能或任务明显匹配技能描述时，动手前必须 `skill_load` 加载正文；② 清单只列名字与摘要，未加载不得据摘要执行；③ 正文已注入（手势或 `/skill:`）时不得重复加载。落点选 BASE 段而非技能目录，因为目录在 provider 窗口 < 32768 时整段不渲染（`context.rs` 的 `skill_catalog_budget`），强制语义放在那里等于"测试绿、真实小窗口会话不下发"。技能目录 header 只留一句短指引，工具名走 `{{tool:skill_load}}` 槽位由注册表渲染（B138 单一真源）。`skill_load` 工具描述同步改强制句式。
2. **runtime 语义层手势（P1）**：新增纯函数模块 `crates/pony-agent-core/src/agent/skill_invocation.rs`（`MessageSource` / `SkillGestureCandidate` / `GestureScan` / `scan_skill_gestures` / `gesture_injection_budget_bytes` / `assemble_skill_injection`），在 `turn_prep::prepare_turn` 装配一次，注入为**尾部 user 角色 instructions 块**（`planning_request.input` 与 native messages 同文本）。约束：
   - 只扫真实用户轮：会话 id 为 `team-*` / `subagent-*` 一律视为非用户来源（`MessageSource::from_session_id`）。
   - 门控与 `skill_load` 完全一致：`model_invocable`；`user_invocable && !model_invocable` 的技能人类须用 `/skill:<name>`，告警以 `mechanism=model_invocation_disabled` 区分。
   - 预算按窗口相对化：`min(64 KiB, input_budget_tokens × 4 × 10%)`，每轮 ≤3 个技能；预算放不下正文时降级为「技能名 + 一句指引」的名字桩（≤2 KiB）并落 `skill/gesture_truncated` 告警。绝对 64 KiB 在 32k 窗口占输入预算 ~71%，会触发历史清空（`context.rs` 的 `reserved_prefix >= input_budget` 分支）且溢出自救重跑 `prepare_turn` 后仍超限。
   - 幂等与跳过：同一轮同名只注入一次；消息已含 `=== SKILL ` / `<skill_content`（`/skill:` 产物或已注入）跳过；Ask/审批续轮回填的旧指令跳过。
   - 中和：渲染前用 `</?\s*[A-Za-z_][A-Za-z0-9_-]*` 统一转义正文内标签，覆盖 `</skill_instructions>` / `</skill_content>` / `</SYSTEM-REMINDER>` / `</ system-reminder>` 等变体；`render_skill_content` 是唯一渲染面。
3. **统一渲染与归一（P1/P2）**：`pony_tools::skill_body::render_skill_content(name, body)` 输出首行 `=== SKILL {name} ===`（兼容既有绿测 `skill_invocation_policy_contract.rs:194`）+ `<skill_content name="{escaped}">` + `<skill_instructions>` + 中性化正文；`skill_load` 工具结果、runtime 手势、TUI `/skill:` 三处共用。名称解析精确 → 归一（lowercase、空白/`_`→`-`）→ frontmatter `aliases`；归一或 alias 命中多个技能时全部弃用并落 `skill/alias_conflict`，不允许"点 A 载 B"。`whenToUse` 解析保留为元数据，不参与目录路由。
4. **可观测**：首轮用户文本命中技能名/别名但本轮既无 `skill_load` 也无手势注入时，`turn/end` 单发一次 `skill/invocation_miss`（字段 `session_id`/`turn_id`/`names`(≤8，仅已解析名)/`mechanism`/`truncated`），可直接聚合算触发率。

## Alternatives considered

- **只改提示词（不动 runtime 手势）**：否决。提示词是概率性约束，本缺陷的实测基线就是"模型看到目录也不加载"；没有确定性通道时无法把 26% 的触发率变成可验证的门。P0 仍保留（它把"该加载"从描述变成约束），但不足以单独交付。
- **把 TUI `/skill:` 扩展成任意位置 `/name`**：否决。手势需求横跨 TUI/桌面/CLI/headless 四个入口，写在 TUI 输入层只能覆盖一个；且输入层改写会把技能正文写进 user 文本，再次被 runtime 扫描形成二次注入。
- **plain-text 模糊匹配（"团队"→`dev-team`）**：否决。语义猜测不可机械判定，且失败方向危险（点 A 载 B）。只做名字归一与显式 `aliases`。
- **注入进 developer `system-reminder`（与 plan-mode/goal note 同段）**：否决。`wrap_system_reminder` 只 trim+拼接不转义，SKILL.md 正文可闭合包裹并以 developer 权威注入任意文本；改走 user 角色块后闭合标签不再提升权威，中和只作防御性第二道。
- **绝对 64 KiB 注入上限**：否决（审查实测）。32k 窗口 input_budget≈22.9k token，64 KiB≈16.4k token 占 71%，会清空整段历史；改相对预算 + 名字桩降级。
- **给 `HotloadedSkill` 直接加 `when_to_use`/`aliases` 字段**：暂缓。该结构体有 5 处字面量（含契约测试），扩字段会打断消费者；本轮用扩展结构/独立解析入口承载，避免跨 crate 结构体破坏。

## Consequences

- 提示词总字节 3833 → 4309，SP9 护栏上限由 3900 上调至 4500（`crates/pony-agent-core/tests/runtime_suite/system_prompt_contract.rs`），并在 `.dev-team/contracts/system-prompt-v2.md` 的冻结全文同步这 3 行。
- 新增 `agent::skill_invocation` 模块与 `skill_body::render_skill_content`；`tools/misc.rs` 的 `skill_load` 结果、TUI `/skill:` 注入全部改调同一渲染面，旧的三处各拼字符串路径消失。
- 会话行为变化：用户消息里出现 `/<kebab-name>` 且命中可被模型调用的技能时，正文会在该轮首个请求里以 user 角色块出现；模型不再需要先 `skill_load`。副作用是该轮输入 tokens 上升（受相对预算约束）。
- 新增事件 `skill/invocation_miss` / `skill/gesture_truncated` / `skill/alias_conflict`，只进本地事件流与日志字段，不上送外部服务。
- 已知局限（后续跟进，不在本波）：后台子代理结算通知由模型提供 description 并作为主会话排队消息派发，其文本若含 `/<name>` 仍可能被当成用户手势；本轮只按 `team-*`/`subagent-*` 会话前缀与成员登记判定来源，结算通知的来源标记需要 core 侧唯一常量后再收敛。账本 `B1796819716190` 另记 `scripts/cargo-lane.sh` 在继承 `GIT_AUTHOR_*` 时拼出 `env -u` 非法参数的缺陷（本波用 `PONY_TEST_KEEP_GIT_IDENTITY=1` 绕过）。
- 不新增跨端线缆字段、不新增持久化表，`sessions.db` 无迁移。
