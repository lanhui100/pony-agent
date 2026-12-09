# 契约矩阵 v3：技能点名触发与正文注入（skill-invocation-routing）

- 任务：`task-71edb857-6448-4093-9ed3-50107ff72eb8`（已 complete，本文件为 **amend 重冻**，编号与实现符号对齐 v3）
- 分支：`feat/skill-invocation-routing`｜冻结日期：2026-12-09（Asia/Shanghai）
- 上游真源：`.dev-team/design-skill-invocation.md` §2（D1–D8）+ §6（第二轮复核 v3）+ Lead 2026-12-09 v3 定稿口径
- 取代：本文件 2026-12-09 初版（v1，矩阵按旧符号 `render_skill_body_block` / `render_user_gesture_injection` / `turn.skill_mention_without_load` 冻结）
- 状态词：`绿` = 已实现且门禁通过；`红` = 有测试且失败；`未实现` = 符号不存在；`未覆盖` = 无测试；`已作废` = 被 v3 取代（保留审计痕迹，不删除）
- **并发提示**：冻结期间执行者正在落 `crates/pony-agent-core/src/agent/skill_invocation.rs`，本次实测捕获过中间态编译错误（E0505，`:179`）；下表状态以「最近一次可复现证据」为准，收口时以执行者最终代码复跑。

## 0. 基线收据（本次实测）

| # | 命令 | 结果 |
|---|---|---|
| R1 | `PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p pony-tools --test skill_invocation_catalog_contract` | exit 0，**9 passed**（C1 + C1b 已绿） |
| R2 | `PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p pony-protocol --test skill_invocation_tool_description` | exit 0，**4 passed**（C2 已绿） |
| R3 | `PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p pony-agent-core --test skill_invocation_gesture_contract` | 编译失败 `E0432: unresolved import pony_agent_core::agent::skill_invocation`（运行时刻符号未落地；随后执行者已开始创建该文件） |
| R4 | `PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p pony-tui --test skill_invocation_shared_render` | 编译失败 `E0505`（`skill_invocation.rs:179`，执行者中间态；与测试断言无关） |
| R5 | `bash scripts/cargo-lane.sh check -p pony-protocol --lib` | exit 0（v1 基线，协议 crate 类型面未回退） |
| R6 | PT5（系统提示词契约门） | **未执行成功**：`.dev-team/contracts/system-prompt-v2.md` 仍为 3833，代码已 4309；且本特派员写域不含该文件（见 §10 F-1） |

> 本机 lane 的 git 身份清理段会拼出非法 `env -u` 调用，跑测试须加 `PONY_TEST_KEEP_GIT_IDENTITY=1`（v1 已报，未修）。

## 1. 冻结符号面（v3 唯一真源）

| 面 | 符号（逐字） | 落点 |
|---|---|---|
| 渲染 | `pony_tools::skill_body::render_skill_content(name: &str, body: &str) -> String` | `crates/pony-tools/src/skill_body.rs` |
| 手势 | `agent::skill_invocation::{MessageSource{User,Teammate,Tool,System}, SkillGestureCandidate, GestureScan{matched,conflicts,warnings}, scan_skill_gestures, gesture_injection_budget_bytes, SkillInjectionAssembly{text,injected,warnings,role}, assemble_skill_injection}` | `crates/pony-agent-core/src/agent/skill_invocation.rs` |
| 告警构造 | `agent::skill_invocation::invocation_miss_event(session_id, turn_id, names, mechanism) -> serde_json::Value` | 同上 |
| 注入角色 | `SkillInjectionRole::{User, Developer}`（v3 起手势注入用 **User** 角色块） | 同上 |
| 预算常量 | `MAX_SKILLS_PER_TURN=3`、`MAX_INJECTION_BUDGET_BYTES=64 KiB`、`MAX_NAME_STUB_BYTES=2 KiB` | 同上 |

## 2. 冻结基线文案

### B1 BASE_PROMPT 三条强制语义（v3 D1：常载段，不依赖技能目录）

```text
  * Skill invocation contract: when the user names a skill (for example `dev-team` or `/dev-team`) or the task clearly matches a skill description, you must call `skill_load` and load that skill's body before taking any action.
  * Skill catalog boundary: the catalog lists names and summaries only; never act on a skill whose body has not been loaded.
  * No duplicate loading: if the skill body was already injected this turn (skill gesture or `/skill:`), do not reload it.
```

- 插入位置：`Task planning` 与 `Handoff receipt contract` 之间（`crates/pony-tools/src/system_prompt_template.rs:30-32`，模板里 `skill_load` 走 `{{tool:skill_load}}` 槽位）。
- 渲染后总字节：**4309**（Executor 实测；v2.5.0 的 3833 + 476）。**不是 4307**（4307 是漏了 `skill_load` 两侧反引号的版本，差 2 字节）。
- 判定：`base_prompt_carries_all_three_mandatory_semantics`、`rendered_base_prompt_also_carries_all_three_mandatory_semantics`、`base_prompt_has_no_unnegated_optional_phrasing`（R1 已绿）。

### B1b 技能目录 header 短指引（v3 D1：只留操作性一句，不再承载三条长约束）

```text
=== AVAILABLE REUSABLE SKILLS ===
清单只列名字与摘要；本轮要用某技能，先调用 `{{tool:skill_load}}` 取正文，不得凭摘要执行。
```

- 判定：`catalog_header_keeps_short_operational_guidance`、`semantics_survive_catalog_budget_collapse`、`semantics_survive_catalog_truncation_to_short_lines`（R1 已绿）。

### B2 `skill_load` 工具描述（逐字，91 字符）

```text
按技能名加载已安装技能的 SKILL.md 正文。用户点名技能或任务明显匹配时，必须先调用本工具加载正文，再执行任务动作；不得凭技能清单摘要直接执行。正文已在本轮注入时不得重复加载。
```

- 判定：`skill_load_builtin_description_is_mandatory`、`skill_load_canonical_surface_description_is_mandatory`、`skill_load_description_is_identical_across_surfaces`、`skill_load_description_rejects_softened_variants`（R2 已绿）。

### B3 `render_skill_content` 规范正文块（唯一形状）

```text
=== SKILL {name} ===
<skill_content name="{escaped}">
<skill_instructions>
{escaped_body}
</skill_instructions>
</skill_content>
```

- 首行 `=== SKILL {name} ===` **必须保留**（兼容既有绿测 `crates/pony-agent-core/tests/runtime_suite/skill_invocation_policy_contract.rs:194`）。
- `{escaped}`：技能名做属性转义，`"` 不得逃逸出属性、不得伪造第二个 `<skill_content`。
- `{escaped_body}`：正则中和所有 `</?\s*[A-Za-z_][A-Za-z0-9_-]*` 形态标签（大小写/空白变体一并覆盖），块内只保留渲染器自身的闭合标签。
- **不携带** `[User invoked skill: …]` 前缀（前缀属各入口，不属统一面）。
- 判定：`crates/pony-tui/tests/skill_invocation_shared_render.rs`（`render_skill_content_has_the_frozen_canonical_shape`、`render_skill_content_neutralizes_all_hostile_tag_variants`、`render_skill_content_is_deterministic`、`skill_name_is_escaped_in_the_canonical_open_tag`）。

### B4 注入预算（v3 D3 + §6）

```text
budget_bytes = min(64 KiB, input_budget_tokens × 4 × 10%)
每轮最多 3 个技能；预算放不下正文时降级为「技能名 + 一句话指引」名字桩（总量 ≤ 2 KiB）；任何截断/降级落 skill/gesture_truncated。
```

- 判定：`injection_budget_is_min_of_64kib_and_relative_share`、`at_most_three_skills_per_turn`、`assembly_respects_the_given_budget`、`budget_too_small_degrades_to_name_stub`。

### B5 告警事件（v3 D7，唯一名）

```text
event = skill/invocation_miss
fields = session_id, turn_id, names(≤8, 首见顺序), mechanism, truncated
构造点 = invocation_miss_event(session_id, turn_id, names, mechanism)
mechanism ∈ {none, model_invocation_disabled}
```

- turn/end 单发，`(session_id, turn_id)` 即去重键；禁止每步重发、禁止携带 step/seq/时间戳、禁止上报原始 token。
- 判定：`crates/pony-agent-core/tests/skill_invocation_miss_event.rs`（`event_carries_every_d7_field`、`names_are_capped_at_eight_with_truncated_flag`、`event_does_not_leak_raw_tokens_or_per_step_fields`、`model_invocation_disabled_is_not_counted_as_model_miss`、`same_turn_construction_is_deterministic_and_dedupable`、`event_name_field_if_present_uses_the_single_source`）。

## 3. 契约矩阵（C1–C8，v3）

### C1 BASE_PROMPT 三条强制语义（绿）

| 编号 | 契约条目 | 判定方式（测试名） | 状态与证据 |
|---|---|---|---|
| C1.1 | 常载 BASE_PROMPT 含「点名/明显匹配 → 动手前必须 `skill_load`」 | `base_prompt_carries_all_three_mandatory_semantics` | 绿（R1；`system_prompt_template.rs:30`） |
| C1.2 | 常载 BASE_PROMPT 含「目录仅摘要，未加载不得据摘要执行」 | 同上（断言三条齐备） | 绿（R1；`:31`） |
| C1.3 | 常载 BASE_PROMPT 含「已注入不重复加载」 | 同上 | 绿（R1；`:32`） |
| C1.4 | 渲染后（占位符替换）仍三条齐备 | `rendered_base_prompt_also_carries_all_three_mandatory_semantics` | 绿（R1） |
| C1.5 | 不得含未否定的可选措辞（按需/需要时再…） | `base_prompt_has_no_unnegated_optional_phrasing` + `optional_phrasing_detector_is_not_vacuous` | 绿（R1） |
| C1.6 | 小窗口（目录整段跳过）时三条语义仍在 | `semantics_survive_catalog_budget_collapse` | 绿（R1；v1 的 F-2 缺口已被 D1 上移消解） |
| C1.7 | 逐字基线 B1 且渲染总字节 == 4309 | 需 PT5（`.dev-team/contracts/system-prompt-v2.md` §2/§6 同步后） | **红/未同步**：文档仍为 3833 且无三行（见 §10 F-1） |

### C1b 技能目录 header 短指引（绿）

| 编号 | 契约条目 | 判定方式（测试名） | 状态与证据 |
|---|---|---|---|
| C1b.1 | header 只留短指引（≤10 行、≤1024 bytes），不再承载三条长约束 | `catalog_header_keeps_short_operational_guidance` | 绿（R1；`workspace_hotloader.rs:1666`） |
| C1b.2 | header 工具名走 `{{tool:skill_load}}` 单一真源（B138） | 同文件源码断言（`rendered.contains("{{tool:skill_load}}")` 类） | 绿（R1；`workspace_hotloader.rs:1662-1666`） |
| C1b.3 | 不可信技能描述不得伪造 header 或削弱 BASE_PROMPT | `untrusted_skill_description_cannot_forge_catalog_header_or_weaken_base_prompt` | 绿（R1） |

### C2 `skill_load` 工具描述强制化（绿）

| 编号 | 契约条目 | 判定方式（测试名） | 状态与证据 |
|---|---|---|---|
| C2.1 | `builtin_tools()` 描述 == B2、强制句式、无未否定可选措辞、<600 字符 | `skill_load_builtin_description_is_mandatory` | 绿（R2；`schema.rs:854`） |
| C2.2 | canonical 契约视图与 builtin 面描述逐字一致 | `skill_load_description_is_identical_across_surfaces` | 绿（R2） |
| C2.3 | 否定式合法用法不误判为可选措辞 | `skill_load_description_rejects_softened_variants` | 绿（R2） |
| C2.4 | 视图面描述同样强制 | `skill_load_canonical_surface_description_is_mandatory` | 绿（R2） |

### C3 手势扫描（未实现；符号已开始落地）

| 编号 | 契约条目 | 判定方式（测试名） | 状态与证据 |
|---|---|---|---|
| C3.1 | 仅 `MessageSource::User` 扫描；`team-*`/`subagent-*` 由 `from_session_id` 判为非用户来源 | `session_prefix_team_and_subagent_are_non_user_sources`、`non_user_sources_cannot_forge_gestures` | 未实现（R3 E0432；目标符号 `scan_skill_gestures`） |
| C3.2 | token 语法 `(^|空白)/([a-z0-9]+(?:-[a-z0-9]+)*)(?=空白|$)`；反例不命中 | `blank_boundary_slash_token_matches_user_invocable_skill`、`non_gesture_tokens_do_not_match` | 未实现（同上） |
| C3.3 | 归一/别名形态的裸名点名也命中（`dev team`/`dev_team`/alias） | `plain_and_normalized_mentions_match_after_normalization` | 未实现（同上） |
| C3.4 | 工具输出回显的 `/<name>` 不可伪造注入 | `tool_output_echoing_a_gesture_cannot_forge_injection` | 未实现（同上） |
| C3.5 | 门控严格 `model_invocable`；`model_invocable=false` 永不手势注入 | `model_invocable_false_skills_are_never_gesture_injected` | 未实现（同上） |
| C3.6 | `user_invocable && !model_invocable` 报 `mechanism=model_invocation_disabled`，不混入 miss 统计 | `user_invocable_but_model_disabled_is_reported_as_its_own_mechanism` | 未实现（同上；`skill_invocation.rs:236` 已有 mechanism 字面） |
| C3.7 | 已含 `=== SKILL ` / `<skill_content` 的文本不重复触发 | `already_injected_text_does_not_retrigger_gesture` | 未实现（同上） |

### C4 注入装配（未实现）

| 编号 | 契约条目 | 判定方式（测试名） | 状态与证据 |
|---|---|---|---|
| C4.1 | 同一消息同名只注入一次（首见顺序去重） | `repeated_mention_in_one_message_injects_only_once` | 未实现（`assemble_skill_injection`） |
| C4.2 | 未知技能名回落普通文本，不报错 | `unknown_skill_name_falls_back_to_plain_text` | 未实现 |
| C4.3 | 每轮 ≤3 技能、预算 `min(64 KiB, tokens×4×10%)` | `at_most_three_skills_per_turn`、`injection_budget_is_min_of_64kib_and_relative_share` | 未实现（常量已落 `:30-32`） |
| C4.4 | 超预算截断并落 `skill/gesture_truncated`；不中断轮次 | `assembly_respects_the_given_budget` | 未实现（`:289` 已有字面） |
| C4.5 | 预算放不下正文降级名字桩 ≤2 KiB，保留点名信号 | `budget_too_small_degrades_to_name_stub` | 未实现（`:34` 已有常量） |
| C4.6 | 注入块为 **user 角色**（`SkillInjectionRole::User`），不是 developer system-reminder | `injection_block_is_a_user_role_block_not_a_developer_reminder` | 未实现（`SkillInjectionRole` 已定义 `:84`） |
| C4.7 | 正文四类闭合变体均被中和，注入体内不可闭合包裹 | `injected_body_cannot_close_any_wrapper_variant` | 未实现 |

### C5 渲染统一（未实现，唯一函数已落）

| 编号 | 契约条目 | 判定方式（测试名 / 命令） | 状态与证据 |
|---|---|---|---|
| C5.1 | 唯一函数 `render_skill_content(name, body)`，形状 == B3 | `render_skill_content_has_the_frozen_canonical_shape` | 未实现/中间态（`skill_body.rs:455` 已出现实现；红相因 core 中间态编译失败见 R4） |
| C5.2 | 正文标签中和在渲染函数内部完成（唯一面） | `render_skill_content_neutralizes_all_hostile_tag_variants` | 未实现/中间态（同上） |
| C5.3 | 同一输入逐字相同（确定性） | `render_skill_content_is_deterministic` | 未实现/中间态 |
| C5.4 | 技能名属性转义，不得伪造第二开标签 | `skill_name_is_escaped_in_the_canonical_open_tag` | 未实现/中间态 |
| C5.5 | `skill_load` 工具结果包含该函数输出 | 需 `crates/pony-tools/tests/` 断言（`misc.rs` 结果 == `render_skill_content`） | 未覆盖（`misc.rs` 仍内联 `=== SKILL`，待执行者改） |
| C5.6 | TUI `/skill:` 注入包含该函数输出，且不再自带正文模板 | `slash_dispatch_delegates_to_canonical_renderer`、`slash_dispatch_no_longer_carries_its_own_body_template` | 未实现（`slash_dispatch.rs:485-493` 仍内联） |
| C5.7 | TUI `/skill:` 前缀仍被识别为人类手势 | `slash_skill_prefix_stays_recognized_as_human_gesture` | 未实现/中间态 |
| C5.8 | 渲染格式串只允许出现在 `skill_body.rs` | `test "$(grep -rn '=== SKILL ' crates/*/src --include=*.rs \| grep -v 'src/skill_body.rs' \| wc -l)" -eq 0` | 红：`misc.rs:568`、`slash_dispatch.rs:486/491` 仍在 |

### C6 名称归一与别名（未实现）

| 编号 | 契约条目 | 判定方式（命令 / 测试名） | 状态与证据 |
|---|---|---|---|
| C6.1 | 精确名 → `normalize_skill_name`（lowercase、空白/`_`→`-`）→ aliases（同样归一） | `cargo test -p pony-tools skill_body::`（`normalize_skill_name_*`） | 未实现（`resolve_skill_by_name` 仍精确等值，`skill_body.rs:416-433`） |
| C6.2 | 归一或 alias 命中多个技能 → 全部弃用并落 `skill/alias_conflict` | `cargo test -p pony-tools skill_body::`（`alias_conflict_*`） | 未实现（`skill_invocation.rs:143,177` 已有 conflict 键口径） |
| C6.3 | 别名不得「点 A 载 B」 | 同上（冲突用例断言 `matched` 为空） | 未实现 |
| C6.4 | 归一不放宽手势 token 语法（`/Dev_Team` 不作手势） | `crates/pony-agent-core/tests/skill_invocation_gesture_contract.rs`（token 用例） | 未实现（v1 取舍保留：token 严格 kebab，归一作用于裸名与别名） |

### C7 点名未加载告警（未实现）

| 编号 | 契约条目 | 判定方式（测试名） | 状态与证据 |
|---|---|---|---|
| C7.1 | 事件名唯一 `skill/invocation_miss`，字段 == B5 | `event_carries_every_d7_field` | 未实现（`invocation_miss_event` 尚不存在） |
| C7.2 | `names` ≤8、首见顺序、超限 `truncated=true`（恰好 8 条为 false） | `names_are_capped_at_eight_with_truncated_flag` | 未实现 |
| C7.3 | 不泄漏原始 token / step / seq / 时间戳 | `event_does_not_leak_raw_tokens_or_per_step_fields` | 未实现 |
| C7.4 | `model_invocation_disabled` 不计为模型 miss | `model_invocation_disabled_is_not_counted_as_model_miss` | 未实现 |
| C7.5 | 同轮构造确定性、可去重、单发 | `same_turn_construction_is_deterministic_and_dedupable` | 未实现 |
| C7.6 | 事件体内若带名字字段必须等于唯一真源 | `event_name_field_if_present_uses_the_single_source` | 未实现 |

### C8 whenToUse（未实现）

| 编号 | 契约条目 | 判定方式（命令） | 状态与证据 |
|---|---|---|---|
| C8.1 | 解析 `whenToUse`（兼容 `when-to-use`）并保留 `Option<String>`（≤1024 字符） | `cargo test -p pony-tools when_to_use` | 未实现（frontmatter 未知键 `_ => {}`，`workspace_hotloader.rs:2925-2950`） |
| C8.2 | 扫描/持久化往返不丢（serde 默认兼容旧缓存） | 同上（roundtrip 用例） | 未实现（`HotloadedSkill` 无 serde default，`:142-155`） |
| C8.3 | 不参与目录路由：清单行格式不变、不渲染 whenToUse | 同上 | 未实现 |

## 4. 已作废条目（审计痕迹，不删除）

| 旧编号/符号 | 旧口径 | v3 处置 |
|---|---|---|
| 旧 C1（目录 header 承载三条语义） | 三条强制语义放技能清单 header | **已作废** → 迁 C1（BASE_PROMPT 常载段）+ C1b（header 短指引）；理由：小窗口目录整段跳过（D1/审查 B4） |
| `render_skill_body_block` | v1 冻结的唯一渲染函数名 | **已作废** → `render_skill_content(name, body)`（D5）；形状由 B3 取代 |
| `render_user_gesture_injection` | v1 的手势前缀渲染函数 | **已作废** → 前缀归各入口自持，统一面只保留 `render_skill_content` |
| 旧 B3 形状（仅 `=== SKILL` + 正文） | 无 `<skill_content>`/`<skill_instructions>` | **已作废** → B3 v3（首行保留 `=== SKILL`，其余用标签 + 中和） |
| 旧 C3.5「Q2 人类专用技能可被手势注入」 | `user_invocable && !model_invocable` 可注入 | **已作废** → 严格 `model_invocable` 门控；人类须 `/skill:`，以 `mechanism=model_invocation_disabled` 区分 |
| 旧 C4.5「单轮上限 262144 B / 3 技能」 | 绝对 256 KiB | **已作废** → `min(64 KiB, tokens×4×10%)` + 名字桩（B4） |
| 旧 C4.6「不增加 provider 往返」 | 仅性能口径 | **保留**（并入 C4.3/C4.4 的降级不中断语义），无独立编号 |
| 旧 C5.4「TUI `/skill:` 兼容」 | 改调共享渲染 | **保留** → C5.6/C5.7 |
| `turn.skill_mention_without_load` / `named_skills/loaded_skills/unloaded_skills/source` | v1 告警事件与字段集 | **已作废** → `skill/invocation_miss` + `session_id/turn_id/names/mechanism/truncated`（D7） |
| 旧 C7.4「按轮聚合，多消息仍一条」 | 聚合口径 | **保留**（B5「turn/end 单发」吸收） |
| `skill_mention_without_load_warning_contract.rs` 及其中 4 个测试名 | v1 测试文件 | **已作废** → `crates/pony-agent-core/tests/skill_invocation_miss_event.rs`（6 个测试） |

## 5. 靠 review（无机械门，逐条说明理由）

| 条目 | 为什么机器到不了 |
|---|---|
| BASE_PROMPT 文案的「模型是否真的照做」 | 门只能钉住文案与形状；真实服从度需线上统计 `skill/invocation_miss` 率 |
| `skill/invocation_miss` 统计口径可用性 | 事件可测，但「是否足以度量漏加载率」依赖查询侧口径 |
| whenToUse 内容质量 | 只要求解析保留、不进路由；内容是否准确属作者责任 |
| 名字桩文案可读性 | 只约束总量 ≤2 KiB 与含技能名，措辞优劣需 review |

## 6. 一键判定命令（收口用）

```bash
# C1/C1b、C2（已绿）
PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p pony-tools --test skill_invocation_catalog_contract
PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p pony-protocol --test skill_invocation_tool_description
# C3/C4
PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p pony-agent-core --test skill_invocation_gesture_contract
# C5
PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p pony-tui --test skill_invocation_shared_render
# C7
PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p pony-agent-core --test skill_invocation_miss_event
# C6/C8
PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p pony-tools skill_body::
PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p pony-tools when_to_use
# C5.8 单一格式串
test "$(grep -rn '=== SKILL ' crates/*/src --include=*.rs | grep -v 'src/skill_body.rs' | wc -l)" -eq 0
# C1.7 系统提示词契约门
PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p pony-agent-core --test tools_stop_suite
```

## 7. 与实现 / Lead 口径仍不一致的条目

- **F-1（P0-Doc 未完成，阻断 C1.7）**：`.dev-team/contracts/system-prompt-v2.md` §2 仍无三条技能契约、§6 仍登记 3833；本特派员写域仍只有本矩阵与 NFR 两个文件，`Edit` 被 `write_scope_denied` 拒绝。需 Lead 放宽写域或 Executor 自行落（插入文本见 B1，含 `skill_load` 两侧反引号，§6 写 **4309**）。
- **F-2（代码内字节硬断言）**：`crates/pony-agent-core/src/agent/context.rs:2831-2832` 仍 `assert_eq!(base_system_prompt().len(), 3833)`，4309 下必红（执行者范围）。
- **F-3（SP9 阈值）**：`crates/pony-agent-core/tests/runtime_suite/system_prompt_contract.rs:189` 护栏 `<= 3900`，实测 4309 已超；需裁决抬阈值或压缩文案（执行者/Lead 范围）。
- **F-4（契约文档内 4 处旧值）**：`system-prompt-v2.md` 第 9/118/145/147 行仍写 3833，与 §6 新值会自相矛盾；本特派员未获准改（超出「只改字节行」授权）。
- **F-5（实现中间态）**：`skill_invocation.rs:179` E0505（`conflicts` 借用后移动）为执行者正在修的问题；`render_skill_content` 已落 `skill_body.rs:455`，但 `misc.rs:568` / `slash_dispatch.rs:486-491` 仍内联格式串（C5.5/C5.6/C5.8 未收口）。
- **F-6（既有绿测约束）**：`runtime_suite/skill_invocation_policy_contract.rs:194` 逐字断言 `=== SKILL q1-loadable ===`；B3 保留首行即零迁移，改形状前必须先看这条。

## 8. 变更记录

| 日期 | 变更 | 作者 |
|---|---|---|
| 2026-12-09 | 初版冻结（v1，8 组 41 条） | protocol-agent |
| 2026-12-09 | **v3 amend 重冻**：B1 上移 BASE_PROMPT、B3 改 `render_skill_content`、C3/C4 对齐 `skill_invocation` 符号、C5 三入口包含关系、C7 改 `skill/invocation_miss`、C8 保留；旧符号与旧事件标「已作废」 | protocol-agent |
