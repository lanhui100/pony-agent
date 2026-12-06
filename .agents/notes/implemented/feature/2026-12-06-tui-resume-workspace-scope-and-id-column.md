# Agent Note: TUI `/resume` 默认只看当前工作区 + 删除精简 id

Status: implemented

## Problem

`/resume` 面板（`crates/pony-tui/src/tui/resume_list.rs` + `render/mod.rs`）有两处与用户心智不合：

1. **精简 id 是假 affordance**：选中行右列显示 `<时间> · <短id>`（`session_id` 按 `-` 末段取前 8 char）。
   但 `pony resume <id>` 与 `/archive <id>` 都是**完整 id 精确匹配**
   （`pony-storage/src/session/startup_meta.rs::resolve_from_meta_rows`：显式 id 原样接受、只查存在性，
   无前缀匹配）。短 id 抄进命令必然恢复失败——它看起来能抄，实际不能。
2. **列表混列所有工作区的会话**：当前目录的会话与桌面/其它目录的会话同列，只靠 `<label> · ` 前缀区分。
   用户诉求是「`/resume` 应该先是这个项目的会话」。原 ADR
   [`2026-11-21-tui-resume-list-and-archive.md`](2026-11-21-tui-resume-list-and-archive.md) 把
   「按当前工作区硬过滤」列为否决项，理由有二：跨区恢复本就允许（过滤后「看不到就打不开」），
   以及早年 `workspace_id=None` 的会话会整批消失。

复核后发现原否决理由成立但**不完整**，且硬过滤还有第三处更硬的坑：

- 恢复跨区会话后 `hydrate_state_from_session` → `resolve_resumed_workspace_binding` 会把
  `active_workspace_id` 改成目标会话归属，而 TUI **没有切换工作区的命令**。硬过滤下，用户一旦
  resume 了别的目录的会话，列表就再也看不到原目录会话，只能退出重开——死角比原 ADR 估计的更大。
- `workspace_id = None` 与 `Some("default")` 在旧计数里用 `as_deref()` 原值比较，永远不等；
  任何按工作区的过滤若不先归一化，都会把这批老会话整批吞掉。

## Decision

### 1. 右列只留时间 + `当前`，删除精简 id（契约 C1）

`ResumeRowInput` 不再承载 `session_id` / `archived` / `is_selected`：id 不进行文本（完整 id 的可发现出口
= 退出提示 `pony resume <id>` 与归档回执），归档态由渲染层 dim 表达，选中态由选择条表达。
右列 token 白名单 = `{updated_at, 当前}`，由 T1 的 token 白名单断言机械守住。

### 2. 新增 C7 工作区作用域纯函数，默认只看本区，`w` 切全部区

- `resume_list::workspace_scope_matches(session_ws, current_ws, registered_ids, show_all)`：
  `show_all || normalize(session_ws) == normalize(current_ws)`。
- `normalize` 逐字照 protocol 真源 `normalize_session_workspace_id`：`"default"` 或已注册 ⇒ 原样；
  `None` / 空白 / 未注册死 id ⇒ `"default"`；**不 trim**（真源也不 trim）。镜像不打印告警以守纯度铁律，
  两处一致性由 `resume_workspace_scope_tests::scope_matches_protocol_normalization_verbatim` 对拍锚定。
- 可见性谓词加 `in_workspace_scope` 参数：`is_main && !continuation_only && in_scope && (show_archived || !archived)`。
- 面板内 `w` 切换作用域（`show_all_workspace_sessions`，默认 `false`），切换后 `refresh_session_selector`
  重新取数并复位选中；`/resume` 打开与面板关闭时复位。
- 标题恒带作用域标记：`会话 · 共 N 条 · 本区` / `· 全部区`（与 `· 含归档` 可叠加）。
- 空态在本区有跨区行时追加 `按 w 查看全部工作区`——用一个按键消掉「看不到就打不开」。
- 计数口径：`cur` 恒为归一后归属本区的行数（不随 `w` 漂移）；`h`（被归档隐藏的行数）限定在**当前作用域内**，
  避免本区视图提示「按 a 显示」却仍看不到（那些归档行在别的区）。

## Alternatives considered

- **按当前工作区硬过滤、不提供开关**（用户最初的方案）：否决。除原 ADR 的两条理由外，还有第三处死锁——
  恢复跨区会话会把 `active_workspace_id` 改走，而 TUI 无切换命令，原目录会话从此不可达。默认本区 + `w` 切全量
  同时满足「默认干净」与「不漏路」。
- **保留全量列表 + 跨区前缀**（原 ADR 现状）：否决为默认视图。前缀只是「提示」，不解决当前项目被别的目录淹没；
  作为 `w` 之后的次要视图保留（前缀逻辑未改，C1/C2 仍生效）。
- **右列改显示完整 id 代替短 id**：否决。`pa_` + UUIDv7 = 39 char，会把标题宽度挤到不可读；且 id 的复制出口
  已在退出提示与归档回执，面板内不需要第二处。
- **在 TUI 新增 `/workspace` 切换命令**：超范围。切工作区会连带工具根、权限根与 goal 作用域，属于独立决策；
  本次只用 `w` 解决「看得见」。
- **给 `SessionItem` 增作用域字段**：否决。作用域是**视图态**（`w` 可切），不是数据面事实；
  放进 item 会让「同一行在不同视图下有两个身份」。裁决 R3（不给 `SessionItem` 增字段）继续有效。

## Consequences

- 收益：`/resume` 默认只呈现本项目会话；右列不再有抄了会失败的假 id；老会话（`workspace_id=None`）与
  死 id 会话不再被误判跨区；跨区能力保留在 `w` 之后且空态有明确指引。
- 代价：面板多一个状态位与一个键位；契约 C1/C2/C3/C6 改写、新增 C7 与 T9；冻结验收测试 T1/T3/T4 同步改写
  （红相由「旧断言对新实现失败」证明）。
- 守护：`.dev-team/contract-matrix-tui-resume-archive.md`（C1~C7 / T1~T9）+ `tui_resume_archive_acceptance.rs` +
  `tui_resume_archive_adversarial.rs` + `resume_workspace_scope_tests.rs`（protocol 对拍）。
- 未动：`/resume` 的 Enter 语义（仍是 `switch_session_scope`）、C4 跨区提示、C5 归档三态、桌面端侧栏口径。
