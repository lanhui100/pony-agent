# Agent Note: kebab-case 技能名称校验裁决与非 ASCII 技能名处理（B079）

Status: rejected — 生产代码零实现且与已冻结契约 `wave58_singleton_isolation` R3 正面冲突；经人工拍板转拒绝并移除恒真占位测试

## Proposal

背景：原提案（`backlog:B079`）拟在 `crates/pony-tools/src/workspace_hotloader.rs` 引入严格的 kebab-case 技能名称校验（`^[a-z0-9]+(?:-[a-z0-9]+)*$`），在模型自动调用侧拦截非 kebab-case 名称并输出 `omitted skill:<name> (invalid_name)`，同时为人类侧保留 `/skill:<name>` 与非 ASCII 目录名映射。

落地核查发现：生产代码中从未实现该门禁，原记录曾误置于 `implemented/`，唯一关联测试 `wave2_b079_kebab_case.rs` 仅为 `assert!(true);` 占位断言。且强制拦截会破坏已冻结的 `wave58_singleton_isolation` R3 契约（「不可信技能文本必须转义保留，不得整体丢弃」）。经 `B1795831359205` 人工裁决，正式否决本提案并删除占位测试文件，清零占位测试豁免基线。

## Alternatives considered

- **补齐实现并修改冻结用例 `wave58_singleton_isolation` R3**：需走 TEST-DEFECT 流程修改既有安全转义契约，收益不足以承担回归风险，故落选。
- **在模型侧与人类侧维护两套名称解析与映射表**：引入额外复杂度与歧义面，实际多语言/非 kebab-case 技能名在当前转义保留语义下已可正常工作，故落选。
- **保留原 `implemented/` 假闭环记录与 `assert!(true)` 占位测试**：严重破坏 ADR 作为单一架构真源的可信度，故落选。

## 复活条件

仅当未来出现明确需要按严格标识符规范导出技能（例如跨协议工具名直接映射且不允许转义）的强需求，并同步完成 R3 安全转义契约修订评审时，再单独立项重提。
