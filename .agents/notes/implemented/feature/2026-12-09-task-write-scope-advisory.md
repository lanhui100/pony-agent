# Agent Note: 任务级 write_scopes 定性为 advisory + 重叠告警

Status: implemented

## Problem

任务级 `write_scopes`（`TeamTaskItem.write_scopes`）在契约上被两处描述得像硬边界，代码里却**从不
参与任何校验**：

- `team_task_create` 的 schema 描述写「该任务预期的写操作作用域」，
  `team_task_list` 的工具描述写「列出…任务的归属人、**写域**及流转状态」——模型很容易读成
  「写域外的路径会被拦住」。
- 实际行为：它只在创建/编辑时归一化后存进任务行；`team_task_update_as` 的 `Claim` 分支只校验
  状态、归属、依赖就绪，**完全不看** `write_scopes`；工具级实时拦截
  （`enforce_allowed_write_scopes`）用的是派生时传给 `spawn_teammate` / `subagent` 的那份，与任务
  无关。

`orchestration.rs` 的 `normalize_write_scopes` 注释写着「重叠仅作运行期诊断，不是锁」，但**重叠诊断
从未实现**。于是这条字段处于最坏状态：读起来像承诺，实际上既不拦也不提示。真正强制的写边界只有
派生参数那一份。

## Decision

定性为 **advisory + overlap warning**，不再宣称是硬边界。三处落地：

1. **重叠判定单源**：`pony-tools/src/write_scope_match.rs` 新增纯函数
   `write_scopes_overlap(a, b)`，复用 `normalize_write_scope` 的归一化与匹配语义（任一方是另一方的
   路径前缀即重叠；`src` 与 `src/agent` 重叠，`src` 与 `srcs` 不重叠；非法条目跳过）。放在该模块是为了
   与硬边界判定同源——否则告警与真实拦截面会各算各的。

2. **告警而非错误**：`orchestration.rs` 新增
   `task_write_scope_overlap_warnings(scopes, exclude_task_id) -> Vec<String>`，只与仍在办
   （`pending` / `in_progress`）的任务比较（已完成/已删除不再是并发写风险），返回按字典序稳定的
   告警文本。`team_task_create` / `team_task_update` 的工具响应新增
   `write_scope_overlap_warnings` 字段，**不改动 `result` 的形状、不影响 `ok`**。

3. **契约措辞对齐**：任务创建 schema 的 `write_scopes` 描述改为明写「仅协调元数据（advisory）：
   不拦截任何写入，也不参与 claim 校验；重叠只会在响应里产生告警。要真正强制写边界，请在
   spawn_teammate / subagent 上传 write_scopes」。

**未改**：`TeamTaskItem` / `TeamTaskCreateArgs` / `team_task_create_as` / `team_task_update_as` 的
签名与返回类型一律不动（公共契约）。重叠**绝不拦写**——用例钉住这一点。

## Alternatives considered

- **真正接入强制**（claim 时把任务写域合入工具级拦截集）。落选：任务写域由 Lead 在创建时填写，
  队友可能因实际需要修改范围，强制会让「任务板上写域」与「派生时写域」两套边界冲突，且任务可被
  Lead 随时编辑（`Edit` 动作），边界会在 turn 中途漂移。硬边界应只由派生参数这一处承担。

- **保持纯元数据、不加重叠告警，只改 schema 措辞**。落选：审计计划 P2-4 明确要求
  「advisory + **overlap warning**」，且 `normalize_write_scopes` 的注释早就承诺了重叠诊断——
  兑现它比删掉注释诚实。

- **在 `team_task_create_as` 里直接 `Err` 返回重叠**。落选：那正是「advisory」要避免的拦写行为，
  与决策矛盾。

- **告警直接写进 `TeamTaskItem`（加字段）**。落选：会改公共序列化结构，桌面端/TUI/前端全要跟着改；
  作为响应里的独立字段更轻，且不污染任务数据本身。

## Consequences

- **正向**：任务级写域的语义从「读起来像硬边界、实际啥都不做」变为「明确是 advisory 且真的会提示」。
  重叠告警与硬边界同源，不会出现「告警说重叠、拦截却不重叠」的漂移。
- **兼容**：无签名/返回类型变更；新增响应字段对既有消费者是加字段（前端忽略即可）。重叠**不拦写**，
  既有创建/编辑流程行为不变。
- **验证**：`cargo-lane test -p pony-tools --lib write_scope_match` 11 passed（新增 3 条重叠用例）；
  `test -p pony-agent-core --lib task_write_scope_overlap` 1 passed（钉住「重叠只告警、创建仍成功」）；
  `cargo-lane check -p pony-protocol -p pony-tools -p pony-agent-core --all-targets` exit 0。
- **已知遗留**：重叠告警只在创建/更新任务的响应里给出，看板列表（`team_task_list`）不逐条附告警；
  若后续需要看板级重叠视图，可复用同一纯函数。
