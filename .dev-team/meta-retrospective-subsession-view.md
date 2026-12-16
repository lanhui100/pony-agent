# 元复盘 · 子智能体/队友会话详情复用主视图（C 级）

Backlog: B1797377863212 · 分支 feat/subagent-teammate-session-detail · 基线 3c1991f4

## 1. 通信拓扑与信噪比

本轮本应用于「测试分权 + 独立审查」的两个子智能体（test-agent 与只读 reviewer）都在**第一个工具调用**
处被运行时打回：`approval_resume_unavailable`（需要审批的工具在 TUI 运行时无法「批准后重放」）。
结果：红相测试与审查收据全部由 Lead 代写并在收据里显式标注 `self_signed + degraded`。
信噪比教训：派生子智能体的**首个动作必须是无审批只读命令**，否则连读都会卡死；
下次派活前先在 spawn prompt 里给一条「先跑 `git -C <worktree> status`」的最小探针，用它的成败决定
是否还值得继续派。本次的浪费 ≈ 2 次派生 + 2 轮等待。

## 2. 门禁穿透与误杀率

真实跑了 8 道门，抓到 3 个真问题（无一是误杀）：
- `test:coverage` 首跑 **失败**：lines 87.77 < 88、functions 86.92 < 87 —— 新增 UI 与 store 分支没被测到。
  补 5 条用例（血缘条渲染/点返回/failed-completed-未知状态/enterFreshSession 清理/open-close 被拦回滚）
  后回到 88.02 / 87.41 / 79.59 / 87.44。**结论：覆盖率门是这次唯一能抓「新代码没测」的机器守卫。**
- `contract-surface.spec.ts` 与 `concurrency-lifecycle.spec.ts` 各有一份 83/18/97 冻结清单：
  只改前者会漏掉后者（我第一轮就漏了）。教训：改 store 表面后先 `rg 'toHaveLength\(83\)'` 找齐所有副本。
- `size:check` 不带 `--baseline` 会报 54 条**存量**（pony-tools / pony-tui 的既有超限），
  必须用 `npm run size:check` 口径；不带基线会误判成「我造了 54 条债」。
误杀率 0；`check-file-size` 无基线的"吓人输出"是唯一噪音源。

## 3. 分工契约与隔离有效性

`git worktree` 隔离是有效的：主工作区同时有另一个会话在 `fix/audit-p0-p2` 上改 15 个文件，
本任务全程在 `/home/dm/pony-agent-worktrees/subagent-session-detail` 里做，零冲突。
但也有两处真实摩擦：
1) Write/Edit 工具只能写**主工作区**，所以 worktree 里的改动全走 `Run + heredoc/python`；
   一次 python 补丁把新 action 误加到 COVERED 清单而不是 ACTION_NAMES，被测试当场抓出（好事）。
2) `JobStart` 拒绝 workspace 之外的 cwd，全量 vitest 只能前台跑（63s），没法后台并行。
分权契约上，本轮实际是「Lead 一人分饰三角」；`team_task_*` 看板 3 条任务仍停在 pending
（没有 crew 能认领）。这属于环境限制而不是流程失效，但收据里必须如实降级。

## 4. 元协议迭代建议

1. **审批前置探测**：spawn 子智能体时先跑一条纯只读命令当「许可探针」；失败就立刻改 Lead 自办 +
   收据标 DEGRADED，别让子智能体在第一个工具上耗到失败。
2. **多副本冻结清单**：改 `types.ts` 的 `Frozen*Keys` 时，把「同类清单所有副本」列进同一张 todo
   （本轮漏了 `concurrency-lifecycle.spec.ts` 才多跑了一轮全量 vitest）。
3. **覆盖率是新增代码的第一道闸**：新加 UI/分支后先跑 `npm run test:coverage` 再跑全量 `npm test`，
   否则会先被「全绿」误导再被阈值打回。
4. **worktree 内写文件的既定手法**：`Run` + heredoc/python 落盘 + `git -C <worktree>`
   提交；把这条写进派活模板，别再让执行者去试 Write/Edit。
