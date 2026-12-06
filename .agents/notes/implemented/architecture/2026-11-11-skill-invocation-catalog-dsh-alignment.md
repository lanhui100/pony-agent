# Agent Note: 技能调用策略四象限、目录预算保真与配置化发现（对齐 dsh）

Status: implemented

## Problem

在 `pa-issue-triage` 等跨仓库技能的实战调用中，pony-agent 存在三类根因缺口（承接 [2026-11-11-skill-root-discovery-scope.md](../bug-fix/2026-11-11-skill-root-discovery-scope.md)）：

1. **发现根仅靠环境变量**：跨仓库调用技能需设置 `PONY_AGENT_SKILL_DIRS` 且仅新会话生效，缺乏持久化的 `settings.json` 配置面。
2. **目录预算静默裁剪（「可载而不可知」）**：清单段受 64 条 / 16 KiB 预算约束，93+ 技能规模下低优先级技能被折叠隐藏，模型无法在目录中得知其存在。
3. **调用策略无闸门与布尔解析 fail-open**：frontmatter 的 `user-invocable` 仅解析不消费，缺少 `disable-model-invocation` 策略模型与人类侧 `/skill:<name>` 手势；且原布尔解析区分大小写，`disable-model-invocation: True` 会静默退化为 `false`。

## Decision

对齐 dsh（deepseek-harness）的技能调用与目录语义，生产代码已落地四项机制（契约测试见 `crates/pony-agent-core/tests/runtime_suite/skill_invocation_policy_contract.rs`）：

1. **双面调用策略四象限**：
   - `workspace_hotloader` 的 `SkillFrontmatter` 解析 `disable-model-invocation` 与 `user-invocable` 并映射到 `HotloadedSkill.{model_invocable, user_invocable, disable_model_invocation}`。
   - 渲染侧仅列 `model_invocable` 技能，被排除项输出 `omitted skill:<name> (model_invocation_disabled)`；加载侧 `skill_load` 对 `model_invocable=false` 返回结构化错误 `skill_not_available_for_model_invocation`；TUI 侧提供 `/skill:<name>` 斜杠手势按 `user_invocable` 放行，作为 `disable-model-invocation` 技能的显式人类入口。
2. **目录预算保真**：
   - 将目录 description 截断收紧至 500 字符，采用全行 / 最短行两级渲染保证预算内尽量保留技能 name 行，且已以短行渲染的技能不再重复计入 `omitted skill:<name> (budget)`。
3. **配置化技能根发现**：
   - 新增 `settings.json` 的 `skillDirs` 配置项，与 `PONY_AGENT_SKILL_DIRS` 共用同一合并解析入口（配置优先、按首次出现去重），无需环境变量即可跨仓库持久可见。
4. **frontmatter 布尔解析防 fail-open**：
   - 引入大小写不敏感的 `parse_frontmatter_bool`（接受 `true/yes/on/1` 与 `false/no/off/0`），堵住 `True` 等大小写绕过策略闸门的漏洞。

原提案中其余两项扩展经 `B1795831359205` 正式裁决否决（不纳入本决策）：
- 技能根 Watchdog 200ms 热刷新（B074）→ 已迁入 [rejected/architecture/2026-11-12-watchdog-design.md](../../rejected/architecture/2026-11-12-watchdog-design.md)（维持既有每轮重扫 + `build_session_delta_notice`）。
- 严格 kebab-case 技能名硬门禁（B079）→ 已迁入 [rejected/architecture/2026-11-12-kebab-case-decision.md](../../rejected/architecture/2026-11-12-kebab-case-decision.md)（避免破坏冻结的 `wave58_singleton_isolation` R3 安全转义契约）。

## Alternatives considered

- **仅扩大 `PONY_AGENT_SKILL_DIRS` 环境变量枚举**：落选。无法提供持久化配置面，也无法解决人/模型双面调用策略与目录预算裁剪问题。
- **取消目录预算、照抄 dsh 全量注入**：落选。pony 目录注入属于每轮 semistable 前缀（F1-3 基线），全量注入在 100+ 技能规模下会推高 token 成本并与既有 wave-58 预算契约冲突。
- **通过 MCP skills 能力桥收编本地技能**：落选。本地技能的信任根、分层 rank 与已冻结的 `skill_load` / `tool_surface_singularity` 契约存在语义鸿沟，改造成本过高。
- **直接采用 camelCase 键名（`modelInvocable`/`userInvocable`）**：落选。与既有 kebab-case frontmatter 契约（`user-invocable`、`allowed-tools`）及 dsh 拒绝旧 camelCase 键的规范冲突。

## Consequences

- 模型面与人类面共享同一调用策略真值，既防止 `disable-model-invocation` 技能被模型误调，又保证人类可通过 `/skill:<name>` 确定性触发。
- `settings.json` 的 `skillDirs` 使跨仓库技能发现持久化，不再依赖临时环境变量；布尔解析不再因大小写出现 fail-open。
- 随 B074/B079 明确转入 `rejected/` 并清理占位测试，本 ADR 正式收口迁入 `implemented/`，不再滞留 `proposed/`。
