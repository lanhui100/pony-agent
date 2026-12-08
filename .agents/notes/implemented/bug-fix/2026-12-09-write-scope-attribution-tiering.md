# Agent Note: 写域后置校验按归因可信度分流（隔离硬失败 / 共享告警）

Status: implemented

## Problem

回合后置写域校验（`crates/pony-agent-core/src/agent/subagent_runtime.rs` 的
`finalize_subagent_ok` → `detect_git_write_scope_violations_excluding_peers`）用「回合前后的
`git status` 快照差集」判定越界。这个判据隐含一个前提：**差集里的每个路径都归因于本子智能体**。
该前提只在子智能体独占工作区时成立。

共享工作区下它不成立：宿主会话与并发队友的改动会混进同一个差集，无法区分「谁写的」。实证来自
TUI 会话 `pa_01a2564b-7d84-7b30-b1c1-ae3e79e1261f`（「审核Agent Team能力与风险」）——两个 teammate
（scout / verifier）的 `last_error` 逐字为：

```
write_scope_violation: subagent modified files outside allowed write_scopes [".dev-team/audit-agent-team/**"]:
  [".agents/notes/implemented/process/2026-12-08-version-sync-crate-registry-guard.md",
   ".github/workflows/ponygo-governance.yml",
   "backlog/log/20261208T153954Z-core-d8a7.jsonl",
   "package.json",
   "scripts/check-version-sync.spec.mjs"]
```

这些路径**全是宿主会话**（同分支的 version-sync 工作）在 teammate turn 期间改的，与 teammate 的写域
无关，却让两个 teammate 都被判 `write_scope_violation` 硬失败。连带后果：Lead 只能自己
`claim(owner=lead) + complete` 补完任务，任务板 owner 失真（真实生产者被抹掉）；第三个任务干脆
绕回一次性 `subagent`，团队编排的「派出去—收回来」闭环在真实调用里是断的。

`peer_write_scopes_for_session` 的 peer 豁免只覆盖**其他队友**，不覆盖**宿主**；且它读 4~5 张表非原子
（`orchestration/write_scope.rs`），可能漏豁免而误报。

前序决策已修好匹配语义（`**` 通配单源收口），但没动归因这一层：
[`.agents/notes/implemented/bug-fix/2026-12-09-agent-team-authz-fail-closed-and-write-scope-single-source.md`](2026-12-09-agent-team-authz-fail-closed-and-write-scope-single-source.md)
在其「已知遗留」中把本条列为待定。

## Decision

后置校验按**归因可信度**分流，不再用单一硬失败覆盖两种情形：

1. **隔离 worktree**（`ctx.worktree_lease.is_some()`，即 `use_worktree`）：`post_check_root` 是本子智能体
   独占的 worktree，diff 只可能来自它 ⇒ 归因确定，维持**硬失败**（`write_scope_violation`，fail-closed，
   且 `should_requeue_on_drive_error` 对该错误不重放）。

2. **共享工作区**（无 worktree 租约）：归因不可证 ⇒ **降级为告警**。违例路径列表拼进子智能体的
   `final_text`（`[write-scope warning | shared workspace, attribution unverified: …]`），turn 正常收口、
   结果正常回传。真正的硬边界由**工具级实时拦截**（`crates/pony-tools/src/tools/paths.rs` 的
   `enforce_allowed_write_scopes`）承担——那里路径确定、归因确定，语义与后置校验同源
   （`crates/pony-tools/src/write_scope_match.rs`）。

配套收敛：`finalize_subagent_ok` 里 peer 写域的合并条件从 `if ctx.worktree_lease.is_none()` 提为
`let isolated = …; if !isolated`，与分流判据复用同一个布尔量，避免「隔离时仍去读 peer 表」的多余锁。

分流判据本身抽为模块级纯函数 `classify_write_scope_violation(isolated_worktree) ->
WriteScopeViolationDisposition`（`HardFailure` / `Warning`）与
`format_shared_workspace_scope_warning(scopes, violations)`。原因：`FinalizeSubagentCtx` 是私有结构，
处置策略此前只能靠端到端复现验证；抽出后分级一旦被改回「一律硬失败」，单测直接判红。

## Alternatives considered

- **保持后置硬失败，只扩展 peer 豁免去覆盖宿主写域**。落选：宿主的写域没有登记（宿主不是 teammate，
  不在 `teammate_write_scopes` 表里），无从构造豁免集；即便登记，共享工作区里仍有未登记的第三方改动
  （CI 产物、其他工具），豁免集永远补不全——这是在**归因不确定的地方试图提高归因精度**，方向错了。

- **共享工作区下用「工具实际写过的路径集合」替代 git 差集**。落选本波次：它要求工具层把每次写操作
  的规范化相对路径回传到 turn 上下文，跨 `pony-tools` / `pony-agent-core` 的线缆，且 `run_command`
  这类「绕过工具级拦截」的路径会被漏掉（现有 `phase2_git_write_scope_guard_detects_run_command_bypass`
  正是靠 git 差集抓住的）。留作后续波次：若共享工作区的告警噪声不可接受，再做「git 差集 ∩ 工具写集合」
  的双向收紧。

- **后置校验整体改为 advisory（对齐 dsh 把 `writeScopes` 定义为建议性前缀 + 重叠告警）**。落选：隔离
  worktree 下归因是确定的，白扔掉这层硬门会让 `use_worktree` 场景失去「跑偏即拦」的能力。按归因可信度
  分流比整体降级更贴合实际——确定的地方硬，不确定的地方诚实。

- **共享工作区下也硬失败，但把违例归因给宿主（改 `should_requeue_on_drive_error` / 结算通知）**。落选：
  归因给谁仍然不可证，只是把误杀对象从 teammate 换成宿主；且宿主没有写域约束，改写它的结算语义会牵动
  桌面端与 TUI 的通知面。

## Consequences

- **正向**：共享工作区下 teammate 不再因宿主/无关并发改动被误杀，「派出去—收回来」闭环恢复；隔离
  worktree 场景的硬门一行未削弱。
- **可见性不丢**：共享工作区的疑似越界路径仍逐条出现在子智能体回传文本里，Lead 与人都能看到，只是
  不再据此中止 turn。
- **兼容**：`detect_git_write_scope_violations*` 两个 pub 函数的判定语义**未变**（仍返回违例路径列表），
  改动只在 `finalize_subagent_ok` 的处置层；`run_command` 绕过检测、peer 豁免等既有测试面不受影响。
- **验证**：`cargo-lane test -p pony-agent-core --lib` 540 passed / 0 failed；
  `test -p pony-agent-core --test subagent_boundary_controls_test` 15 passed / 0 failed（含新增
  `p0_trailing_recursive_wildcard_scope_is_honored_by_post_turn_detection` 与
  `p0_shared_workspace_violation_downgrades_to_warning_but_isolated_stays_hard_failure`）；
  `test -p pony-agent-core --test runtime_suite team -- --test-threads=1` 52 passed / 0 failed；
  `cargo-lane check -p pony-agent-core -p pony-tools -p pony-tui -p pony-cli --all-targets` exit 0。
- **测试纪律**：在 Agent Team 编排环境内跑测试必须
  `env -u GIT_AUTHOR_NAME -u GIT_AUTHOR_EMAIL -u GIT_COMMITTER_NAME -u GIT_COMMITTER_EMAIL`。
- **已知遗留**：任务级 `write_scopes` 仍只是元数据（不参与强制）；`MAX_TEAM_MEMBERS=16` 无移除 API；
  桌面端仍无 settlement 自动回传。
