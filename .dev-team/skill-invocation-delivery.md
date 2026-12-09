# 交付说明：点名技能即加载（skill-invocation-routing）

- 分支：`feat/skill-invocation-routing`（基线 `a9a94e5d`）
- 目标：把「用户点名技能 → 模型加载正文」从概率性提示升级为确定性链路，对齐 deepseek-harness 语义
- 账本：`B1796819716073`（本缺陷）、`B1796819716190`（lane 脚本 env -u 缺陷）
- 决策：`.agents/notes/implemented/feature/2026-12-09-skill-invocation-gesture-routing.md`
- 设计：`.dev-team/design-skill-invocation.md`（v3，两轮对抗审查 + 实现级审查后定稿）

## 1. 交付内容

| 波次 | 内容 | 关键落点 |
|---|---|---|
| P0 | 基础系统提示新增三条技能调用契约（点名/明显匹配→动手前必须加载；清单只名字与摘要；已注入不重复加载）；`skill_load` 描述改强制句式；技能目录 header 缩为一句短指引并用 `{{tool:skill_load}}` 渲染 | `system_prompt_template.rs`、`schema.rs`、`workspace_hotloader.rs` |
| P1 | runtime 手势：user 消息空白边界 `/<kebab>` 命中 `model_invocable` 技能 → 尾部 user 角色块注入正文；来源拒绝 `team-*`/`subagent-*`/结算通知；相对预算 `min(64KiB, input_budget×10%)`；每轮 ≤3 技能；预算不足降级名字桩；标签中和；幂等；跳过已注入文本与续轮 | `agent/skill_invocation.rs`（新）、`turn_prep.rs` |
| P1 | 统一渲染 `render_skill_content`：首行 `=== SKILL {name} ===` + `<skill_content>`/`<skill_instructions>`，frontmatter 在唯一出口剥离；三处（skill_load 结果 / 手势 / TUI `/skill:`）共用 | `skill_body.rs`、`tools/misc.rs`、`slash_dispatch.rs` |
| P2 | 名称归一（lowercase、空白/`_`→`-`）与 `aliases` 解析、冲突全弃；`whenToUse` 仅元数据；`invocation_miss_event` 构造点 + 三个成功终态站点单发（按 session+turn 去重）；warnings 落 `tracing::warn` | `workspace_hotloader.rs`、`skill_invocation.rs`、`turn_stream.rs`、`turn_sync.rs` |

## 2. 门禁收据（退出码为准）

| 门 | 命令 | 结果 |
|---|---|---|
| 回归基线（改前） | `cargo-lane test -p pony-protocol -p pony-tools -p pony-agent-core -p pony-tui --lib` | exit 0，1546 passed |
| P0 契约（目录/BASE） | `-p pony-tools --test skill_invocation_catalog_contract` | exit 0，9 passed |
| P0 契约（工具描述） | `-p pony-protocol --test skill_invocation_tool_description` | exit 0，4 passed |
| P1 手势 | `-p pony-agent-core --test skill_invocation_gesture_contract` | exit 0，22 passed |
| P1 共享渲染 | `-p pony-tui --test skill_invocation_shared_render` | exit 0，7 passed |
| P2 元数据 | `-p pony-tools --test skill_invocation_skill_extras` | exit 0，5 passed |
| P2 别名冲突 | `-p pony-agent-core --test skill_invocation_alias_conflict` | exit 0，2 passed |
| P2 事件 | `-p pony-agent-core --test skill_invocation_miss_event` | exit 0，8 passed |
| 运行时套件 | `-p pony-agent-core --test runtime_suite`（干净环境） | exit 0，385 passed |
| 提示词契约 PT1–PT6 | `-p pony-agent-core --test tools_stop_suite` | 414 passed / 1 failed，唯一红 `wave62_tool_cancel::c2` 已用 stash 基线对照证明为主干既有红 |
| 编译 | `npm run cargo:check:shared` | exit 0 |
| clippy 棘轮 | `npm run rust:lint` | 首轮 exit 1（6 条新增），修复后 exit 0（见 §5） |
| 决策记录 | `npm run adr:check` | exit 0 |
| 账本 | `backlog lint` / `doctor` | exit 0 |
| 版本同步 | `npm run version:check` | exit 0 |
| 可观测变更门 | `audit-diff.sh --base origin/main` | exit 0 |
| 可观测声明门 | `check-declaration.sh .` | exit 0（PASS） |

## 3. 契约演进

- 系统提示词冻结契约升 **v2.6.0**：BASE 新增 3 行，533→4309 字节（实测），SP9 护栏 3900→4500。`.dev-team/contracts/system-prompt-v2.md` 的 §2 全文、§6 字节行与 SP9 阈值同步；PT5 绿。
- 契约矩阵 `.dev-team/contract-matrix-skill-invocation.md` 9 组 49 条，旧符号标「已作废」保留审计痕迹。
- NFR 基准 schemaVersion 3（相对预算、名字桩、user 角色、事件字段）。

## 4. 写域审计（git diff --name-only vs 任务 write_scopes）

变更 18 个已跟踪文件 + 9 个新文件。逐项归属：
- P0：`workspace_hotloader.rs`、`tool_contract/schema.rs`、`system_prompt_template.rs`（Lead 授权追加）
- P1/P2：`agent/skill_invocation.rs`（新）、`turn_prep.rs`、`turn_stream.rs`、`turn_sync.rs`、`turn_flow.rs`、`orchestration.rs`、`context.rs`、`mod.rs`、`skill_body.rs`、`tools/misc.rs`、`slash_dispatch.rs`（后 6 处为红相/安全修复所需，Lead 逐项追认）
- 测试：`crates/*/tests/` 下 6 个新文件 + `runtime_suite/system_prompt_contract.rs`（SP9 阈值，Lead 裁决）
- 文档/账本：ADR、backlog 批次日志、`docs/observability.yaml`（reviewed_at）、`.dev-team/*`
- 越界：无

## 5. 已知局限与后续

1. **注入块在 TUI 会话流可见**：pony 没有 `source.kind=skill-invocation` 标记，注入的 user 角色正文会像用户输入一样显示。dsh 用 source 标记让 UI 折叠。已在 ADR 记为已知局限，后续单独做投影层折叠。
2. **结算通知伪造面已收窄但非零**：本轮用 `SUBAGENT_SETTLEMENT_HEADER` 同源常量 + 会话前缀判定；若未来新增其他「模型可控文本进入 user 轮」的通道，需同步登记到唯一判定点。
3. **`wave62_tool_cancel::c2` 主干既有红**：与本 diff 无关（基线 stash 对照 exit 101），未修，建议单独入账。
4. **`scripts/cargo-lane.sh` env -u 缺陷**：agent-team 注入 `GIT_AUTHOR_*` 时拼出非法 `env -u`，已入账 `B1796819716190`；本轮所有测试命令用 `PONY_TEST_KEEP_GIT_IDENTITY=1` 或 `env -u GIT_*` 绕过。
5. **可观测声明未新增收口点**：`docs/observability.yaml` 的 `enforcement_points` 是固定键集合（schema 不允许自定义键），技能注入/渲染的唯一面只能靠测试与 ADR 约束；已在 ADR 说明，未伪造声明。
6. **前端未涉及**：本波只改 Rust 核心与提示词，`npm test` / 覆盖率门无增量信息，未跑。

## 6. 不可逆面

无 DB schema、无迁移、无序列化字段编号、无 Loki/Prometheus label 值域变更。新增的 `skill/invocation_miss`、`skill/gesture_truncated`、`skill/alias_conflict` 只进本地事件流与 tracing 日志，不上送外部系统。
