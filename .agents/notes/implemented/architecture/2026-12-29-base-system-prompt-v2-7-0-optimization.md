# System Prompt v2.7.0 稳定层收敛与冻结契约修订

Status: implemented

- **Date**: 2026-12-29
- **Branch**: `feat/base-system-prompt-optimization`
- **Scope**: `.dev-team/contracts/system-prompt-v2.md`, `crates/pony-tools`, `crates/pony-agent-core`

## Context

`system-prompt-v2.md` 在 v2.6.0 冻结后，稳定层基座提示词达到 `4309B`（逼近 `4500B` 护栏），Lead 团队策略段达到 `4610B`，同时存在四处结构性漂移与缺口：

1. **F-pattern 输出原则段冗余**：9 条子项存在重复约束与低信噪比铺陈，拉高每轮稳定前缀 token 成本。
2. **技能条款门控分裂**：`Skill catalog boundary` 与 `No duplicate loading` 仍硬编码在模板字面量中，需在 `render_line_with` 中维护字面量特判，未纳入 `prompt_contract::GUIDELINES` 统一按工具可见性门控。
3. **队友会话缺少稳定通用协作段**：Lead 侧 `TEAM_POLICY_TEMPLATE` 偏冗长（`4610B`），而挂载 `TeammateCollaborationModule` 的队友会话缺乏零动态字段的通用协作策略段，不利于跨队友共享 KV-Cache。
4. **`HarnessMode::Minimal` 覆盖宿主固定提示词**：当宿主显式配置 `immutable_system_prompt` 时，Minimal 模式及 Prefix-Fork 压缩路径未优先保留该固定提示词；同时 `TurnCapabilitySnapshot` 需要以 `immutable_system_prompt: Option<Arc<str>>` 为单一真源对外提供 `has_immutable_system_prompt()` 查询，避免与冗余布尔字段漂移。

## Decision

经 Lead 解冻 `.dev-team/contracts/system-prompt-v2.md` 并同步修订至 `v2.7.0`（随后重新标记为 **FROZEN**），实施五项收敛：

1. **收紧 F-pattern 输出段（BASE `4309B → 3874B`，护栏维持 `4500B`）**：将 9 条输出子项合并为 5 条高信噪比条款（`Conclusion first & concise`、`Decision text under 2 lines`、`Final answer under 5 lines`、`No restating`、`Code clarity & Stricter wins`），完整保留 SP1–SP10 与 ST1 结构锚点。
2. **技能条款迁入 `GUIDELINES` 统一声明式门控**：将 `Skill catalog boundary` 与 `No duplicate loading` 改为 `{{guideline:skill_catalog_boundary}}` / `{{guideline:skill_no_duplicate_loading}}` 占位符，由 `skill_load` 工具在 `prompt_contract::GUIDELINES` 注册，移除 `render_line_with` 字面量特判；同步更新 `skill_invocation_catalog_contract.rs` 区分模板占位符校验与渲染后三条强制语义校验。
3. **Lead 侧 `TEAM_POLICY_TEMPLATE` 瘦身（`4610B → 3057B`）**：压缩重复叙述，保留 ST2 全部 10 条结构锚点与运行期不变量，并同步冻结 `tests/fixtures/team_policy_prompt.txt`（ST3）。
4. **新增队友通用协作策略段 `TEAMMATE_POLICY_TEMPLATE`**：零动态字段、跨队友共享 KV-Cache，接入 `render_orchestration_policy_for` 队友分支并纳入 PT1–PT6 与 ST4 机械门禁。
5. **修复 `HarnessMode::Minimal` 下 `immutable_system_prompt` 优先级**：在 `TurnCapabilitySnapshot` 中以 `immutable_system_prompt: Option<Arc<str>>` 作为单一真源（提供 `has_immutable_system_prompt(&self) -> bool`），并在 Minimal 主路径与 Prefix-Fork 压缩路径优先保留宿主固定的 `immutable_system_prompt`。

## Alternatives considered

- **保持 v2.6.0 冻结原文不变，仅放宽 BASE 字节护栏（例如 `4500B → 5500B`）**：拒绝。放宽护栏无法解决 F-pattern 冗余与技能条款特判漂移，且会永久增加每次会话首轮与未命中缓存时的 token 开销。
- **在 `TurnCapabilitySnapshot` 中同时保留 `immutable_system_prompt: Option<Arc<str>>` 与 `has_immutable_system_prompt: bool` 两个存储字段**：拒绝。双字段允许构造 `None + true` 或 `Some(...) + false` 的矛盾状态；改为单一 `Option<Arc<str>>` 字段加 `has_immutable_system_prompt(&self) -> bool` 方法可从类型层杜绝漂移。
- **在运行时为每个队友动态拼装含成员名/任务的协作段**：拒绝。动态字段会破坏跨队友共享的稳定前缀 KV-Cache 命中率；零动态字段的 `TEAMMATE_POLICY_TEMPLATE` 既能提供完整协作纪律，又能保持跨队友前缀完全一致。

## Verification

- `npm run adr:check`（ADR 格式与索引门禁）
- `npm run size:check`（文件体积棘轮）
- `cargo test -p pony-tools` 与 `cargo test -p pony-agent-core`（覆盖 PT1–PT6、SP1–SP10、ST1–ST4、`skill_invocation_catalog_contract` 与 `wave3_capability_snapshot`）
