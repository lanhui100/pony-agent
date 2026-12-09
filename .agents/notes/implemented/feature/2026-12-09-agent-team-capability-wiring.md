# Agent Note: Agent Team 能力接线补齐（team_task_get / reopen / reassign / git 身份隔离）

Status: implemented

## Problem

审计报告 `.dev-team/audit-agent-team/OPTIMIZATION-PLAN.md` 的 P2 段列了七项「能力接线与体验」缺口。
本条收口其中三项，它们各自是一条独立的**回程票缺失**或**纪律依赖人**：

1. **单条任务读不到**（P2-2）。库层 `team_task_get` 早就存在（`orchestration.rs`），但工具面路由表
   只有 create / update / list 三项 —— 模型想确认某条任务的最新 `revision` 与 `blocked_by`，
   只能把整块看板 `team_task_list` 拉进上下文。`team_task_get` 同时不过滤 `deleted`、
   不做宿主会话隔离，直接接线会把两个已知缺陷一起带到模型面。

2. **两条回程票不存在**（P2-3）。任务状态机里 `completed` 是终态、`owner` 只能由 `claim` 设置：
   - 任务被判「完成」后验收不通过 ⇒ 只能 `delete` 再重建，**任务 id 与历史依赖链全部丢失**；
   - 队友 `failed` / `interrupted` 后任务仍挂在它名下 ⇒ 其他人 `claim` 会撞 `task is owned by`，
     Lead 只能先 `release` 再让对方 `claim`，**两次 CAS 之间可能被抢**。
   审计会话里「Lead 自己 `claim(owner=lead)` 把任务补完」的现象，正是这条缺口的直接后果。

3. **测试纪律依赖人记**（P2-7）。Agent Team 会给每个 teammate 设
   `GIT_AUTHOR_NAME=teammate:<target>`，该变量被继承进测试子进程，而
   `teammate_git_identity_test` 断言提交身份等于测试自设的 `Test` ⇒ 假红。
   审计会话的唯一红项就是这个，靠人记 `env -u GIT_AUTHOR_NAME …` 是纪律不是机制。

## Decision

### 1. `team_task_get` 接入模型可见面（`B1796779…`）

新增工具 `team_task_get(task_id)`，与 TUI 同口径 fail-closed：

- **授权**：调用者身份未确证（`team-*` 形态却无成员登记）⇒ 拒绝，与 `team_task_list` 一致。
- **宿主隔离**：走新增的 `team_task_get_for_session(args, host)`，任务归属登记表里查不到、
  或归属其他宿主会话 ⇒ 一律按「不存在」拒绝。**不区分**「无归属登记」与「属于别的会话」，
  两者回同一个错误，避免存在性泄露。
- **deleted 语义**：已删除任务按「不存在」拒绝，与 `team_task_list_for_session` 的过滤口径
  一致 —— 否则 `get` 会成为绕过 `delete` 终态的后门。
- **无宿主上下文** ⇒ 拒绝（与 `team_task_list_for_session` 空宿主回落全量的口径不同：
  读单条没有「本会话」可谈，宁可拒绝）。

登记同步七处：`tool_ids.rs` 常量、`names.rs` 五处（归一化 / 别名 / 并发安全 / 模型可见名 /
`ToolKind::Read`）、`tools/mod.rs` 分发表、`schema.rs` 参数 schema 与
`tool_exposure_for_name`（漏了最后这处工具会落 `Internal`，模型面看不到 ——
由 `characterization_product_surface_*` 特征化测试判红后补上）。

### 2. `reopen` / `reassign`（Lead only）

`TeamTaskAction` 扩两项，状态机各加一个分支：

- **`Reopen`**（`completed → pending`）：**仅 Lead**。回退他人已交付的工作会绕过验收，
  属编排权而非执行权。回退时**清空 owner** —— 否则任务仍挂原生产者名下，没人能重新 claim，
  等于没回退。
- **`Reassign`**（`in_progress` 改 owner）：**仅 Lead**。改派等于替别人交出任务。
  目标**必须是已登记成员**（`map_is_registered_member`），否则任务挂到不存在的名字上，
  又卡死一次 —— 这是「owner 卡死」的另一种形态，不能用它换掉原来那种。

两者都不改 `delete` 的终态地位：删除仍是不可逆的，reopen 只覆盖 `completed`。

### 3. `cargo-lane` 默认清除 git 身份

`scripts/cargo-lane.sh` 在 test 子命令下对四个变量
（`GIT_AUTHOR_NAME` / `GIT_AUTHOR_EMAIL` / `GIT_COMMITTER_NAME` / `GIT_COMMITTER_EMAIL`）
按「已设置才清」注入 `env -u NAME`。

- **用 `-u` 而不是 `NAME=`**：`env` 的 `-u` 才是真正的取消设置；置空串 git 仍会读到变量。
- **只清已设置的**：不污染「本来就没有这些变量」的正常场景，护栏标识
  `git-identity(scrubbed)` 与提示只在真的清过时才出现。
- **逃生门**：`PONY_TEST_KEEP_GIT_IDENTITY=1` 关掉，用于验证泄漏场景本身。

## Alternatives considered

- **`team_task_get` 复用 `team_task_list_for_session` 再按 id 过滤**。落选：那要把整张任务表
  物化进调用方再线性找一条，比直接按 key 取慢且多持锁一次；且 `deleted` 语义会在调用方
  各写一遍，必然漂移。
- **`reopen` 允许任务 owner 自己回退**。落选：owner 回退自己刚交付的任务，等于绕过 Lead 的
  验收环节；`complete` 已由 `authorize_task` 放行 owner，`reopen` 必须比它更严，否则
  「完成」这个信号不再可信。
- **`reassign` 不校验目标成员是否存在**。落选：那样 `owner` 会指向名字表外的字符串，
  后续 `claim` 的 `owner` 校验无人能通过 —— 用一种卡死换另一种卡死。
- **git 身份隔离做成 `npm run` 包装脚本而非改 lane**。落选：lane 是所有并发构建/测试的
  统一入口（AGENTS.md 强制），包装脚本会被「直接敲 cargo-lane」绕过；纪律要落在必经之路上。
- **给 `reopen` / `reassign` 也在共享工作区做写域校验**。落选：任务级 `write_scopes` 至今是
  纯元数据，其定性是 P2-4 的独立决策，不在本条范围。

## Consequences

- **正向**：模型可按 id 读单条任务；两条回程票补齐，验收不通过可 reopen、卡死 owner 可 reassign；
  测试不再因 teammate 身份继承而假红。
- **可见面变化**：模型可见工具 39 → 40、内建 primitive 46 → 47。特征化测试
  `contract_view_tests` 的四处基线同步更新（它们正是防止工具面静默漂移的门）。
- **兼容**：`reopen` / `reassign` 是向后兼容扩展（既有五项动作语义未变）；
  `team_task_get` 是新增工具，不改任何既有工具签名。
- **验证**：`cargo-lane test -p pony-agent-core --lib` 544 passed / 0 failed（含 4 条新状态机用例：
  reopen 回退并清 owner / reopen 拒非 completed / 两动作仅 Lead / reassign 换 owner 并拒未登记成员与
  非 in_progress）；`test -p pony-tools --lib` 532 passed / 0 failed；
  `check -p core -p tools -p tui -p cli -p agent --all-targets` exit 0；
  `bash scripts/cargo-lane.spec.sh` PASS（既有护栏未退化）。
- **测试纪律**：lane 现在默认清 git 身份，`env -u GIT_AUTHOR_NAME …` 不再需要手写；
  `PONY_TEST_KEEP_GIT_IDENTITY=1` 可保留旧行为。
- **已知遗留**：任务级 `write_scopes` 仍只是元数据（P2-4 待定）；`MAX_TEAM_MEMBERS=16` 无移除 API；
  桌面端结算需前端按节奏拉取（无自动推送）；`wait_agent` 仍耦合在 `list_agents(wait_ms)` 上。
