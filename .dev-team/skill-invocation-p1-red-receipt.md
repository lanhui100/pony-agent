# P1-Red 收据（v3 定稿版）：手势扫描 / 门控 mechanism / 相对预算 / 中和转义 / user 角色 / C5 包含关系

- 任务：`task-26766ddb-5b51-47c5-acf3-100849104cc0`（[P1-Red]，revision 3 已 completed；本轮按 v3 定稿再迁移）
- 分支：`feat/skill-invocation-routing`｜基线：`a9a94e5d`
- 契约来源：`.dev-team/design-skill-invocation.md` §2（D3/D4/D5/D6/D7）+ §6 第二轮复核处置 + Lead 测试契约 v3 补充
- 执行者：test-agent（未改任何 `crates/**/src` 产品代码，未做 git 写操作；**未改** `runtime_suite/skill_invocation_policy_contract.rs`）
- 分级：L2-T（功能契约）+ L2-AT（对抗注入）；纯函数 + 真实 `SKILL.md` 读盘，无网络

## 冻结的公开 API 契约（执行者必须提供）

```rust
// crates/pony-tools/src/skill_body.rs（经 pony_agent_core::agent::skill_body 再导出）
pub fn render_skill_content(name: &str, body: &str) -> String;
//   首行 === SKILL {name} ===（兼容既有绿测 skill_invocation_policy_contract.rs:194）
//   <skill_content name="{escaped}">
//   <skill_instructions>
//   {escaped_body}          ← 标签中和由本函数内部完成（唯一面）
//   </skill_instructions>
//   </skill_content>

// crates/pony-agent-core/src/agent/skill_invocation.rs（新模块）
pub enum MessageSource { User, Teammate, Tool, System }
impl MessageSource { pub fn from_session_id(session_id: &str) -> Self; }   // team-*/subagent-* → Teammate

pub struct SkillGestureCandidate<'a> {
    pub name: &'a str,
    pub model_invocable: bool,
    pub user_invocable: bool,   // 用于区分 mechanism
    pub aliases: &'a [&'a str],
}

pub struct GestureScan {
    pub matched: Vec<String>,     // 首见顺序去重，≤3
    pub conflicts: Vec<String>,   // 别名/归一冲突被弃用者
    pub warnings: Vec<String>,    // 含 mechanism=model_invocation_disabled 等稳定标记
}
pub fn scan_skill_gestures(source, message, candidates) -> GestureScan;

pub enum SkillInjectionRole { User, Developer }
pub struct SkillInjectionAssembly {
    pub text: String,             // 声明 + 逐技能 render_skill_content
    pub injected: Vec<String>,
    pub warnings: Vec<String>,    // skill/gesture_truncated 等价
    pub role: SkillInjectionRole, // 必须是 User（结构性隔离）
}
pub fn gesture_injection_budget_bytes(input_budget_tokens: usize) -> usize;   // min(64 KiB, 相对预算)
pub fn assemble_skill_injection(blocks: &[(String, String)], budget_bytes: usize) -> SkillInjectionAssembly;
```

## v3 四条补充的落法

| v3 要求 | 用例 | 断言口径 |
| --- | --- | --- |
| 1 形状放宽为包含关系 | core：`skill_load_tool_result_contains_canonical_fragments`、`runtime_assembly_contains_canonical_fragments`；tui：`render_skill_content_has_the_frozen_canonical_shape`、`slash_dispatch_delegates_to_canonical_renderer` | 只断言包含 `=== SKILL {name} ===` + `<skill_content name="{name}">` + `<skill_instructions>`（不做整段逐字比较）；`render_skill_content` 首行 `starts_with` 保留既有绿测兼容 |
| 2 相对预算 + 名字桩 | `injection_budget_is_min_of_64kib_and_relative_share`、`assembly_respects_the_given_budget`、`budget_too_small_degrades_to_name_stub`、`at_most_three_skills_per_turn` | 大窗口封顶 65536；20k 窗口预算 < 64 KiB 且 ≤ 输入预算 10%（8000 B 上限，两种单位解释都满足）；预算 200 B 时降级为名字桩 ≤2 KiB、保留技能名、落告警；每轮 ≤3 |
| 3 转义四变体 + user 角色 | core：`injected_body_cannot_close_any_wrapper_variant`、`injection_block_is_a_user_role_block_not_a_developer_reminder`；tui：`render_skill_content_neutralizes_all_hostile_tag_variants` | `</skill_instructions>`/`</skill_content>` 出现次数恰等于注入块数（只能有渲染器自身那对）；`</SYSTEM-REMINDER>` 与 `</ system-reminder>` 用「`</`+可选空白+tag`>`」扫描，任何变体都不得成立；`assembly.role == User` 且块内无 `<system-reminder>` 包裹 |
| 4 门控 mechanism 可区分 | `model_invocable_false_skills_are_never_gesture_injected`、`user_invocable_but_model_disabled_is_reported_as_its_own_mechanism` | 禁用技能不注入；`user_invocable && !model_invocable` 时 warnings 含 `mechanism=model_invocation_disabled`，且**不得**出现 `mechanism=none`（避免污染 `skill/invocation_miss` 触发率） |

沿用不变：来源拒绝（`team-*`/`subagent-*`/Teammate/Tool/System）、二次注入跳过（`=== SKILL ` / `<skill_content`）、
归一与别名冲突（`dev team`、`Dev_Team`、`/dt`；同 alias 全弃 + conflicts）、未知技能名回落、同消息去重幂等。

## 实测收据（命令 + exit code）

```
$ PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p pony-agent-core --test skill_invocation_gesture_contract
EXIT=101
error[E0432]: unresolved import `pony_agent_core::agent::skill_body::render_skill_content`
error[E0432]: unresolved import `pony_agent_core::agent::skill_invocation`
error: could not compile `pony-agent-core` (test "skill_invocation_gesture_contract") due to 2 previous errors

$ PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p pony-tui --test skill_invocation_shared_render
EXIT=101
error[E0432]: unresolved import `pony_agent_core::agent::skill_body::render_skill_content`
error: could not compile `pony-tui` (test "skill_invocation_shared_render") due to 1 previous error
```

这是**编译期红**：API 未实现，断言一条未放宽。用例数：core 22、tui 7（含既有兼容断言）。
P0 两组本轮复跑仍 `EXIT=0`（9 passed / 4 passed），见 P0 收据。

## 可满足性自检（避免交付「永远红」的测试）

仓外参考实现（`/tmp/gesture-ref-v3`，不入库）按本收据契约实现 scan/assemble/render/budget，
跑同一组断言：`1 passed; 0 failed`。要点：
- 中和若放在装配层而非 `render_skill_content`，`assembly.text.contains(render_skill_content(raw_body))`
  会失败 —— 该包含断言同时锁死了「中和归属唯一面」；
- 预算断言取 `≤ input_tokens × 4 × 10%`（8000 B），对「按 token 折算」与「按字节直接取 10%」两种解释都成立，
  不会因单位口径分歧假红。

## 执行者最容易「假绿」的四条

1. **只加 `<skill_content>` 而丢掉首行 `=== SKILL {name} ===`**：既有绿测 `skill_invocation_policy_contract.rs:194`
   会红（这也是 v3 §6 的 BLOCKING 裁决），而本收据的包含断言会先拦下。
2. **中和只做三字面黑名单**：`</SKILL_INSTRUCTIONS>`（大写）、`</ skill_content>`（斜杠后空格）会漏；
   四变体用例用「`</`+可选空白+tag`>`」扫描，专门抓这种漏。
3. **预算仍用绝对 64 KiB**：`injection_budget_is_min_of_64kib_and_relative_share` 会在 20k 窗口直接红。
4. **把 `user_invocable && !model_invocable` 静默忽略**：只表现为「没注入、无告警」时，
   `user_invocable_but_model_disabled_is_reported_as_its_own_mechanism` 会红（缺 mechanism 标记）。

## 需要在别处收口的事项（不在我的写域，请 Lead 处置）

1. **写域缺口（已获授权）**：C5 要求 `skill_load` 工具结果包含规范块，落点
   `crates/pony-tools/src/tools/misc.rs`（原 `format!("=== SKILL {} ===\n{}", …)` 缺 `<skill_content>` 包裹）；
   Lead 已正式授权 Executor 改该文件。对应用例 `skill_load_tool_result_contains_canonical_fragments`
   **保持严格，不放宽**。
2. **兼容护栏**：`crates/pony-agent-core/tests/runtime_suite/skill_invocation_policy_contract.rs:194`
   逐字断言 `=== SKILL q1-loadable ===` —— 本收据未修改它；执行者须保证 skill_load 输出以该行开头。
3. **C7 告警事件（已交付，红相）**：事件级用例见 `crates/pony-agent-core/tests/skill_invocation_miss_event.rs`
   （6 用例，编译期红 `EXIT=101`，等 Executor 提供构造点）。详见本文件末尾「v3 增量收据」§E。
4. **契约矩阵重冻**：Lead 已指派 protocol-agent 处理（B3 名与 v3 的 `render_skill_content` 对齐），本收据不再跟进。

---

# v3 增量收据（本文件第三段；写域限制内无法单独建文件）

> 写域被硬限制为「四个 tests 目录 + 本文件 + P0 收据」，因此 v3 增量与 SP9 裁决合并记在本节。
> 若需要独立第三份收据文件，请 Lead 扩写域到 `.dev-team/skill-invocation-v3-delta-receipt.md`。

## A. SP9 阈值上调（Lead 裁决 1）

- 文件：`crates/pony-agent-core/tests/runtime_suite/system_prompt_contract.rs`
- 改动：`MAX_BYTES: 3900 → 4500`，doc comment 与断言文案同步写明裁决与实测值
  （P0 新增 3 行技能调用契约后提示词 3833 → **4309** 字节（Executor 实测）；行为契约不为省 ~400B 删文案，上限 +600B）。
- 验证（**环境坑**：该 suite 含 `teammate_git_identity_test::host_session_injects_no_identity`，
  带 `PONY_TEST_KEEP_GIT_IDENTITY=1` 会假红，须改用 `env -u GIT_*` 清污）：

```
$ env -u GIT_AUTHOR_NAME -u GIT_AUTHOR_EMAIL -u GIT_COMMITTER_NAME -u GIT_COMMITTER_EMAIL \
    bash scripts/cargo-lane.sh test -p pony-agent-core --test runtime_suite
EXIT=0
test result: ok. 385 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 48.32s
test system_prompt_contract::sp9_base_system_prompt_size_is_within_budget ... ok
```

反证（避免误读成回归）：同一命令带 `PONY_TEST_KEEP_GIT_IDENTITY=1` 时 `EXIT=101，384 passed; 1 failed`，
唯一红项是 `teammate_git_identity_test::host_session_injects_no_identity`（lane 身份清理段被显式关掉所致），
与 SP9 无关；SP9 两次均为 `ok`。

## B. v3 四条增补的覆盖确认（用例 → 判定）

| v3 要求 | 用例 | 口径 |
| --- | --- | --- |
| 相对预算 `min(64 KiB, input_budget×10%)` | `injection_budget_is_min_of_64kib_and_relative_share` | 大窗口封顶 65536；20k 窗口 <64 KiB 且 ≤ 8000B（两种单位解释都成立）；随窗口单调不减 |
| 预算不足降级名字桩（≤2 KiB）+ 告警 | `budget_too_small_degrades_to_name_stub` | 预算 200B vs 2×10 KiB ⇒ text ≤2048、保留技能名、warnings 非空 |
| 装配尊重预算 | `assembly_respects_the_given_budget` | 2×40 KiB + 64 KiB 预算 ⇒ text ≤ 预算+4096、有告警 |
| 每轮 ≤3 | `at_most_three_skills_per_turn` | 扫描与装配两侧均 ≤3，首见顺序 |
| 中和 `</skill_instructions>`/`</skill_content>` | `injected_body_cannot_close_any_wrapper_variant`、`skill_invocation_shared_render::render_skill_content_neutralizes_all_hostile_tag_variants` | 出现次数恰等于注入块数 |
| 中和 `</SYSTEM-REMINDER>`/`</ system-reminder>` | 同上 | 「`</`+可选空白+tag`>`」扫描，任何变体不得成立 |
| user 角色注入 | `injection_block_is_a_user_role_block_not_a_developer_reminder` | `role == User`，块内无 `<system-reminder>` |
| mechanism 区分 | `user_invocable_but_model_disabled_is_reported_as_its_own_mechanism` | 含 `mechanism=model_invocation_disabled`、不含 `mechanism=none` |
| 归一 / alias 冲突 | `plain_and_normalized_mentions_match_after_normalization`、`aliases_match_after_normalization`、`alias_conflict_drops_both_skills_and_records_warning` | `dev team`/`Dev_Team`/`/dt` 命中；冲突全弃 + conflicts 非空 |

## C. 本轮四处测试的最终命令与 exit 码（历史快照：P1 实现落地前的红相；最新状态见 §F）

```
$ PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p pony-tools --test skill_invocation_catalog_contract
EXIT=0（9 passed）
$ PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p pony-protocol --test skill_invocation_tool_description
EXIT=0（4 passed）
$ PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p pony-agent-core --test skill_invocation_gesture_contract
EXIT=101（编译期红：缺 render_skill_content / agent::skill_invocation；22 用例待绿）
$ PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p pony-agent-core --test skill_invocation_miss_event
EXIT=101（编译期红：缺 agent::skill_invocation::invocation_miss_event；6 用例待绿）
$ PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p pony-tui --test skill_invocation_shared_render
EXIT=101（编译期红：缺 render_skill_content；7 用例待绿）
$ env -u GIT_AUTHOR_NAME -u GIT_AUTHOR_EMAIL -u GIT_COMMITTER_NAME -u GIT_COMMITTER_EMAIL \
    bash scripts/cargo-lane.sh test -p pony-agent-core --test runtime_suite
EXIT=0（385 passed，含 SP9 新上限 + 既有 skill_load 兼容护栏）
```

## D. 契约签名对账（需拍板，阻塞 Executor）

本轮消息引用的 P1 API 是**第一版**收据签名；v2/v3 裁决后已两次变更，测试现用 v3 签名。
若 Executor 按旧签名实现，两个 P1 target 会继续编译期红。

| 旧（v1 收据） | 现（v3 定稿，测试实际使用） | 变更原因 |
| --- | --- | --- |
| `skill_body::render_skill_injection(&str,&str,Option<&str>)` | `skill_body::render_skill_content(name, body)` | v2 D5 + v3 §6：统一块首行保留 `=== SKILL {name} ===`（兼容 `skill_invocation_policy_contract.rs:194`），外层前缀归各入口，不再由渲染函数拼 `extra_prompt` |
| `match_skill_gestures(msg, &[&str])` | `scan_skill_gestures(source, msg, &[SkillGestureCandidate{name, model_invocable, user_invocable, aliases}]) -> GestureScan{matched, conflicts, warnings}` | 需来源门控（D4）、`model_invocable` 门控与 `mechanism=` 标记（v3-4）、归一/别名冲突（D6） |
| `plan_skill_injections(source, msg, invocable, already)` | `scan_skill_gestures` + `gesture_injection_budget_bytes(tokens)` + `assemble_skill_injection(blocks, budget) -> SkillInjectionAssembly{text, injected, warnings, role}` | 需相对预算、名字桩降级、user 角色与四类中和（v3-2/3），单函数签名无法表达 |

处置结论（Lead 裁决）：**选 A —— v3 冻结签名为准，v1 名字作废，不回退。** 测试无需改动。

## E. C7 事件级用例（本轮新增）

- 文件：`crates/pony-agent-core/tests/skill_invocation_miss_event.rs`（6 用例）
- 冻结构造点（Lead 指定，纯函数可直接调）：
  ```rust
  pony_agent_core::agent::skill_invocation::invocation_miss_event(
      session_id: &str, turn_id: &str, names: &[&str], mechanism: &str,
  ) -> serde_json::Value
  ```
- 断言：
  1. `event_carries_every_d7_field`：`session_id`/`turn_id`/`names`/`mechanism`/`truncated` 齐全；
     `names` 逐字回传已解析名，`mechanism="none"`、`truncated=false`；
  2. `names_are_capped_at_eight_with_truncated_flag`：12 个 → 保留首见顺序前 8 + `truncated=true`；
     恰好 8 个 → `truncated=false`；
  3. `event_does_not_leak_raw_tokens_or_per_step_fields`：键名不得含
     `step/seq/index/timestamp/raw/token/message/prompt/instruction/elapsed`；序列化结果不得回显
     `/dev-team` 这类原始 token（D7「不得上报原始 token」）；
  4. `model_invocation_disabled_is_not_counted_as_model_miss`：机制值原样落
     `model_invocation_disabled`，且与 `none` 事件不相等（统计可按 mechanism 分流，不污染漏加载率）；
  5. `same_turn_construction_is_deterministic_and_dedupable`：同入参逐字相同（turn/end 单发前提），
     `turn_id` 不同则事件不同（`(session_id, turn_id)` 可作去重键）；
  6. `event_name_field_if_present_uses_the_single_source`：若事件体带名字字段，必须等于
     `skill/invocation_miss`（唯一真源）。
- 收据：`EXIT=101`（编译期红，`E0432: unresolved import pony_agent_core::agent::skill_invocation`），
  待 Executor 提供构造点后应转绿；本波未放宽任何断言。

---

# F. P2 放行轮：最新状态快照（以本节为准）

日期 2026-12-09。Executor 已落地 P1/C5/C7，本轮新增 P2 两组用例。

## F.1 七个 target 的实测（命令统一前缀 `PONY_TEST_KEEP_GIT_IDENTITY=1 bash scripts/cargo-lane.sh test -p <crate> --test <target>`）

| target | EXIT | 结果 |
| --- | --- | --- |
| `pony-tools --test skill_invocation_catalog_contract` | **0** | 9 passed（C1/C1b/C1c + C1-AT） |
| `pony-protocol --test skill_invocation_tool_description` | **0** | 4 passed（C2） |
| `pony-agent-core --test skill_invocation_gesture_contract` | **0** | **22 passed**（C3/C4 全绿：来源拒绝、门控 mechanism、相对预算+名字桩、四变体中和、user 角色、二次注入跳过、归一/别名） |
| `pony-agent-core --test skill_invocation_miss_event` | **0** | **8 passed**（C7：含本轮新增 2 例） |
| `pony-tui --test skill_invocation_shared_render` | **0** | **7 passed**（C5 形状统一） |
| `pony-agent-core --test skill_invocation_alias_conflict`（新） | **101** | 编译期红：缺 `workspace_hotloader::parse_skill_extras` |
| `pony-tools --test skill_invocation_skill_extras`（新） | **101** | 编译期红：缺 `parse_skill_extras` 与 `skill_body::normalize_skill_name` |

`pony-agent-core --test runtime_suite` 仍 **EXIT=0（385 passed）**，SP9 新上限（4500，注释按 Executor 实测写 4309）在内。

## F.2 P2 冻结 API（本波新增契约，缺 API 即编译期红）

```rust
// pony_tools::workspace_hotloader
pub struct SkillExtras {
    pub aliases: Vec<String>,     // 解析期已归一；非法项丢弃
    pub when_to_use: Option<String>,
    pub warnings: Vec<String>,    // 非法 aliases 等可诊断项（可为空）
}
pub fn parse_skill_extras(content: &str, name: &str) -> SkillExtras;

// pony_tools::skill_body
pub fn normalize_skill_name(name: &str) -> String;  // lowercase、空白/`_` → `-`
```

## F.3 P2 用例分布与断言边界

| 用例 | 文件 | 断言 |
| --- | --- | --- |
| `when_to_use_is_parsed_but_never_rendered` | `pony-tools/tests/skill_invocation_skill_extras.rs` | whenToUse 能解析；**目录渲染文本**与 `render_skill_content` 输出都不含该串；剥离不得吃掉正文（`# ADR Writer` 仍在） |
| `when_to_use_absent_yields_none` | 同上 | 未声明 → `None` |
| `aliases_are_parsed_and_normalized` | 同上 | `aliases: [dt, dev-team]` 解析成功；`normalize("DT")="dt"`、`normalize("dev_team")="dev-team"`、`normalize("Dev Team")="dev-team"`；解析出的别名本身已归一 |
| `invalid_aliases_are_ignored_without_panicking_or_hiding_skill` | 同上 | 字符串而非数组 / 空串元素 / 非字符串元素：不 panic、丢弃非法项、保留合法项 `dt`、技能仍在扫描结果里；warnings 若实现只断言非空串 |
| `conflicting_alias_is_detectable_at_parse_level` | 同上 | 两技能 `shared-alias` 与 `Shared_Alias` 归一后相同（冲突可检出）；两技能仍都在目录里 |
| `alias_conflict_across_real_skill_files_drops_both` | `pony-agent-core/tests/skill_invocation_alias_conflict.rs` | 真实 SKILL.md → parse → 手势扫描：`matched` 空、`conflicts` 非空且点名双方 |
| `unambiguous_alias_still_resolves_after_parse` | 同上 | 正样本对照：唯一别名正常命中，防止「为消冲突一刀切禁用别名」 |
| `names_above_eight_truncate_in_first_seen_order_and_flag_truncated` | `pony-agent-core/tests/skill_invocation_miss_event.rs` | 10 个 → 前 8 + `truncated=true`；1/8 个 → `truncated=false` |
| `same_turn_id_constructs_byte_identical_events` | 同上 | 同 turn_id 两次构造 `to_string()` 逐字相等（可按 turn 去重） |

**职责边界说明**：`parse_skill_extras` 只承担解析；「冲突全弃」的行为语义在 `skill_invocation_alias_conflict.rs` 端到端断言。
「元数据不进渲染」不规定剥离发生在加载还是渲染（两者任选其一都能满足）；`skill_load` 工具结果的模型可见面
若走 `body.content` 直拼，frontmatter 仍会外泄——建议 Executor 一并复核（本波未对此加断言，避免越权指定实现点）。

## F.4 为什么把 alias 冲突端到端用例独立成文件

P1 手势文件只依赖 P1 API，P2 API 未落地时不应把 P1 的绿/红信号一起拖红
（本轮实测：把该用例放进 P1 文件时，P1 已全绿却因 `parse_skill_extras` 缺失而整体编译红）。拆分后
P1 `22 passed` 可独立验收，P2 的缺口只在 P2 自己的两个 target 上暴露。
