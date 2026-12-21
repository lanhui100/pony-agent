# Agent Note: 预设子智能体（Subagent Presets）契约与全链路单调收紧隔离

Status: implemented

## Problem

在多智能体协作场景下，Lead 每次调用 `subagent` 或 `spawn_teammate` 都需要手工在单次提示词与参数中重复拼装角色职责、工具白/黑名单、技能范围与写作用域，既容易漏配导致越权，也无法沉淀跨会话复用的稳定角色定义。同时，如果允许预设角色与调用期参数或 `context=fork` 任意混用，或仅靠提示词软约束技能与路径，会出现四类安全与一致性风险：

1. 调用方传入更宽的 `write_scopes` / `allowed_tools` 或 `use_worktree=false` 反向放宽预设边界；
2. 恶意或损坏的仓库 `.pony/subagent-presets.json` 通过重复 ID 静默覆盖全局预设、注入 prompt 分隔符（换行、控制字符、`<`/`>`/`` ` ``）污染 Lead 摘要，或绕过 `read_file` / `search_text` 直接读取禁用技能的 `SKILL.md`；
3. `context="fork"` 继承父会话轨迹的同时混用预设人格与收缩边界，破坏前缀与角色隔离不变量；
4. `resume_subagent_id` 或 teammate 后续驱动未绑定原始 `preset_id`，导致跨轮恢复时丢失预设约束或被静默切换到其他预设。

## Decision

分阶段在 `pony-protocol`、`pony-storage`、`pony-tools` 与 `pony-agent-core` 落地预设子智能体（`SubagentPresetSpec`）全链路机制：

1. **Phase 1（纯值契约与底层工具硬拦截）**：
   - 新增 `crates/pony-protocol/src/subagent_preset.rs`：定义 `SubagentPresetSpec`（`#[serde(rename_all = "camelCase", deny_unknown_fields)]`）、`SubagentPresetFile`、统一错误码常量（`ERR_SUBAGENT_PRESET_NOT_FOUND` / `INVALID` / `DUPLICATE_ID` / `FORK_FORBIDDEN` / `POLICY_VIOLATION`）、ID 锚定校验（禁止 `lead`）、技能名归一化、摘要字段消毒以及 `write_scopes` 字符集校验；
   - 在 `crates/pony-protocol/src/execution_policy.rs` 扩展 `allowed_skills` / `disallowed_skills` 与单调收紧 `narrow` / `is_skill_allowed`；
   - 新增 `crates/pony-tools/src/write_scope_match.rs` 实现 `write_scopes` 确定性交集（不相交退化为 `Some([])` 只读）；在 `crates/pony-tools/src/path_permission.rs`、`tools/misc.rs`、`tools/paths.rs`、`tools/workspace.rs` 对 `skill_load`、`read_file` 及 `search_text` 全链路执行技能策略强拦截（同时校验目录名与 `SKILL.md` frontmatter `name`）。
2. **Phase 2（加载、单调合并、持久化绑定与上下文隔离）**：
   - 在 `crates/pony-protocol/src/tool_contract/schema.rs` 为 `TOOL_SUBAGENT` 与 `TOOL_SPAWN_TEAMMATE` 新增可选 `preset` 参数（明确与 `context=fork` 互斥）并同步更新 `tool_surface_singularity` 黄金哈希；
   - 在 `crates/pony-protocol/src/turn_event.rs` 新增可忽略事件 `TurnEvent::SubagentPresetBound { turn_id, preset_id }`，并在 `crates/pony-storage/src/session/store.rs` 提供 `record_subagent_preset_bound` / `bound_subagent_preset_id`；
   - 新增 `crates/pony-agent-core/src/agent/subagent_preset.rs`：实现 `~/.config/pony-agent/subagent-presets.json` 与 `<workspace>/.pony/subagent-presets.json` 的 fail-closed 加载（跨源重复 ID 直接报错，禁止静默覆盖）、基于 `SubagentCallMode<'a>`（`Fresh | Fork | Resume { bound_preset_id }`）的互斥与续跑绑定校验、基于 `PresetCallOverlay` 与 `ExecutionPolicy::narrow` 的严格单调收紧合并、消毒后的 Lead 预设摘要注入、子智能体 `=== SUBAGENT PRESET PERSONA ===` 注入以及不污染 `GLOBAL_HOTLOADER` 的技能目录后过滤；
   - 在 `crates/pony-agent-core/src/agent/orchestration.rs`、`subagent_runtime.rs`、`context.rs`、`runtime/builder.rs`、`runtime/turn_prep.rs` 与 `capabilities/snapshot.rs` 完成端到端接线。

## Alternatives considered

- **允许仓库 `.pony/subagent-presets.json` 同名 ID 静默覆盖全局 `~/.config/pony-agent/subagent-presets.json`**：克隆不受信任仓库时可能劫持用户常用预设名并注入隐蔽指令，改为跨源重复 ID 严格 fail-closed（`ERR_SUBAGENT_PRESET_DUPLICATE_ID`）。
- **允许 `context="fork"` 与 `preset` 叠加使用**：fork 模式依赖父会话原样前缀与工具轨迹，叠加预设人格与收缩边界会导致模型看到互相冲突的系统角色与历史工具调用，改为在 `subagent` 与 `spawn_teammate` 入口统一硬阻断（`ERR_SUBAGENT_PRESET_FORK_FORBIDDEN`）。
- **在 `subagent_preset.rs` 中手写扁平工具名交集或修改全局 `GLOBAL_HOTLOADER` 过滤技能**：扁平字符串交集容易在产品别名（如 `Read`）与底层原语之间产生语义漂移，修改全局热加载缓存则会污染主会话与其他子智能体；改为分别委托 `ExecutionPolicy::narrow` 与按快照做技能目录后过滤。
- **仅在 `skill_load` 拦截禁用技能而不拦截 `read_file` / `search_text`**：子智能体可通过读文件或全文检索直接窃取受限技能的 `SKILL.md` 正文，因此将 `enforce_skill_read_policy` 下沉至 `pony-tools` 的读/搜公共边界。

## Verification

- `npm run adr:check`、`npm run size:check`、`npm run layering:check`、`npm run backlog:gate`、`npm run secrets:check:all`；
- `cargo test -p pony-protocol`、`cargo test -p pony-tools --test subagent_preset_phase1_contract`、`cargo test -p pony-agent-core --test subagent_preset_phase2_contract`、`cargo test -p pony-agent-core --lib subagent_preset`、`cargo test -p pony-agent-core --lib orchestration::tests`、`cargo test -p pony-agent-core --lib subagent_fork`、`cargo test -p pony-agent-core --test tools_stop_suite t1_builtin_surface_identity_is_frozen`；
- `CLIPPY_CONF_DIR=.meta/lints cargo clippy` 改动文件 0 warning / 0 error，以及 `pony-cli` 本地编译与配置冒烟校验。
