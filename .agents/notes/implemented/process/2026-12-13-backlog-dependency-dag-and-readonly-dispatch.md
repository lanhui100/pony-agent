# Agent Note: backlog 账本纳入依赖边——`depends_on` / `write_scopes` 字段 + 只读 `dispatch` 波次计划

Status: implemented

## Problem

用户希望「一句话启动待办自动处理」，但当前链路在三个位置断开：

1. **账本没有依赖概念**：`scripts/backlog.mjs` 的任务行只有 `category` / `priority` / `surface`，
   `validateTask` 对未知字段直接判错。两个任务谁先谁后只能靠人选，无法机械判定，也无法在
   `lint` 阶段发现环。
2. **编排规则有，执行器没有**：`dev-team` skill 已把 DAG 校验（无环、无悬空引用、可达源、
   并发写域不交集、切片闭合）与波次生成写成提示词规则，但没有任何脚本承载；ready set 筛选、
   并发度计算每轮都要 Lead 人肉重算，同一份拓扑在两处各写一遍就会漂移。
3. **worktree 容易被误当默认**：仓库已有「并发才建 worktree」的 git 契约
   （`AGENTS.md` §4.1）与产物预算约束（约 78G，禁止多槽位长驻），但「一句话启动」的场景里
   一旦默认拉起 worktree，隔离成本会稳定超过并行收益。

## Decision

1. **任务行新增两个可选字段**（`TOP_KEYS` 放行，不破坏老批次）：
   - `depends_on: ["B..."]`：前序任务 ID 列表；语义是「这些任务全部 `done` 后才可开工」。
     `done` 是终态，依赖边因此不会因状态回退失效。
   - `write_scopes: ["path/**"]`：计划写域（仓内相对路径），仅作调度参考；
     与 `in_progress` 必填的 `touched_paths`（实际触碰）严格区分，二者互不替代。
2. **写入面只扩到 `record` / `annotate`**：`record --depends-on a,b --write-scopes x,y`；
   `annotate --depends-on` 用于修正错误边（依赖必须能被改，否则只能新开任务掩盖旧边）。
   字段类型在 `validateTask` 机械校验（ID 形状、自引用、非空字符串、去重、拒 `..` 段）。
   写入前成环预检用**可达性判定**（每个新前序沿现有边能否回到本任务），不用「跑全图后按
   环字符串过滤」——后者在全图已有别的环时会把新环节点提前染黑而漏报。
3. **`lintV3` 增加三条 DAG 校验**（跨行、fold 后判定）：自引用、悬空引用（指向不存在的 ID）、
   依赖环（DFS）。**不**在静态账本里校验 `write_scopes` 交集——路径字符串是计划值，
   交集判定属开波期语义，放进 `lint` 会误红合法串行任务。
4. **新增 `backlog dispatch`，只读**：`fold` → 取本面 `todo` → 按依赖链分层成波（同面 `todo`
   之间的依赖也算满足，故 A→B→C 一次就排成三波，不必等 `done` 重跑）→ 每波内按
   `--max-parallel`（默认 1）与 `write_scopes` 冲突继续切分 → 输出波次计划 JSON；
   依赖落在计划面之外（在飞 / 跨面 / 悬空）的任务进 `blocked` 并写 `waiting_on`。
   **不 spawn、不建 worktree、不写账本**：派发属 Lead / `dev-team` 的职责，
   `backlog.mjs` 保持「判定真源 + 账本」单一角色。
   `--isolation shared|branch|worktree` 仅回显在计划里作为建议，默认 `shared`。
5. **单一真相源**：账本的 `depends_on` 是声明，执行侧看板 `blocked_by` 由 Lead 从计划派生，
   波次状态落 `.dev-team/state.json`；禁止在账本与看板各自维护一份手工 DAG。

## Alternatives considered

- **让 `dispatch --apply` 直接派生子代理**：落选。`backlog.mjs` 是纯 Node 账本，没有 agent 运行时；
  把 spawn 塞进来会让「账本」与「调度器」两个角色耦合，且绕过 Lead 的授权与预算裁决。
- **把依赖只写进 `dev-team` 看板（`team_task_create.blocked_by`），账本不动**：落选。
  看板是会话内临时态，账本是跨会话持久事实；依赖只存活看板，等于每次新会话重新手工铺一遍拓扑。
- **在 `lint` 里校验写域交集与 `closure_scope`**：落选。这两项依赖「本轮并发集合」，
  账本静态视图无法确定谁与谁同波；强行校验会把合法串行队列判红。
- **默认拉起 worktree 并行**：落选。同 crate 多模块共享 `target/`，`cargo-lane.sh` 已用全局
  flock 串行化构建，worktree 不增吞吐；且与产物预算、git 契约（并发才建）双重冲突。
- **用 `priority` 当偏序**：落选。P0–P3 是调度偏好，不是因果约束；把偏好当依赖会在
  「低优先级但必须先做」的任务上产生错误的可开工判断。

## Consequences

- 老批次零改动：两个字段可选，`fold` 原样透传，`validateTask` 仅在字段出现时校验。
- `backlog-gate` 增加正样本（合法新字段放行）与负样本（自引用 / 悬空 / 环），
  门禁口径仍为 `lint + doctor + verify-archive`。
- `dispatch` 是只读命令，可安全地放进任何上下文（含只读会话）作为「下一步做什么」的机器答案。
- 与 `dev-team` 的边界更清晰：账本给「可开工集合与顺序」，`dev-team` 给「谁来做、怎么隔离、
  何时合并」。两处不再各写一份 DAG。
- 回归面：`tests/backlog-cli.spec.ts` 新增调度面用例（字段形状、依赖图、波次分组、写域边界、
  只读性）；`backlog-gate.spec.sh` 扩为 P1–P5 + N1–N12 + H。
- 已知遗留：`dispatch` 不估算工期、不做资源熔断；并发上限仍需人给（默认 1）。
- 已知遗留（跨仓）：全局 `pg-backlog` skill 的日常操作清单尚未列 `dispatch`，
  需另提交同步（该技能位于 `~/.agents/skills/`，不在本仓 PR 覆盖范围）。
