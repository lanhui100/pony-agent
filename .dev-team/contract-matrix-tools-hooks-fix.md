# 契约矩阵 — tools/hooks 审核缺陷修复（fix/tools-hooks-audit）

基线：`main@775bf918`；依据：`docs/audit/tools-hooks-audit-2026-12-20.md`
分级：**C 级**（跨 crate + 安全敏感 + 命中 blast-keywords：`lock`/`thread`/`Command::new`/`fs`/`unsafe`）
Non-Goals（不做）：不重构 `dispatcher.rs`/`workspace_hotloader.rs` 的文件规模；不改变生产沙箱姿态（P1-20 需产品决策）；不接线未暴露的 `apply_patch`/`lsp_*`/`terminal_*` 到模型工具面。

## 波次与正交写域

| 波次 | Lane | 写域（write_scopes） | 覆盖条目 |
|---|---|---|---|
| W1 | A | `crates/pony-agent-core/src/agent/runtime/ingress_mediation.rs`、`turn_runner.rs`、`turn_stream.rs`、`tool_exec.rs` | P0-1、P1-2、P1-5、P2-2 |
| W1 | B | `crates/pony-tools/src/hook_commands.rs`、`crates/pony-agent-core/src/agent/runtime/mod.rs`、`builder.rs`、`docs/contracts/hooks.v1.schema.json` | P0-2、P1-7、P1-8、P1-9、P2-1、P2-3、P2-4 |
| W2 | C | `crates/pony-tools/src/child_dispatch.rs`、`dispatcher.rs`、`dispatcher_composites.rs` | P0-3、P0-4、P0-5、P2-5、P2-6 |
| W2 | D | `crates/pony-tools/src/governed_executor.rs`、`app_settings.rs` | P1-3、P1-4、P2-7 |
| W3 | E | `crates/pony-tools/src/jobs.rs`、`terminal.rs` | P0-6、P1-16、P1-17、P1-18、P1-19 |
| W3 | F | `crates/pony-tools/src/patch.rs`、`plugin_host/loader.rs` | P1-14、P1-10 |

测试写域（Test Agent 独占，Executor 只读）：`crates/pony-tools/tests/**`、`crates/pony-agent-core/tests/tools_stop_suite/**`。

## 逐条验收契约（黑盒、可机器判定）

### W1-A
| ID | 契约 | 判定 |
|---|---|---|
| C1 | 回合级 hook 点位（`tool_call_start`/`tool_call_end`/`model_call_start`/`checkpoint_persist_end`/`turn_finalize_end`）收到 `Deny` 时，`HookDispatchOutcome.fail_turn_error` 必须为 `Some` | 单测：注册返回 Deny 的 executor + 在 `tool_call_start` 注册 descriptor，断言 `fail_turn_error.is_some()` 且 trace 含该 hook |
| C2 | `Deny` 后工具不得执行：`start_turn_stream` 在 `tool_call_start` 被 deny 时，provider 侧不收到工具结果回灌、turn 终态为 failed | 集成测试：MockHttpServer 记录请求体，断言 turn 终止且 `turn:failed` 事件带 hook 证据 |
| C3 | `onFailure=degrade` 的失败 trace 必须与 `ignore` 可区分（summary 带 `degraded` 标记），且不终止回合 | 单测：同一 FailingHookExecutor，两种策略下 trace summary 不同、`fail_turn_error` 均为 None |
| C4 | 流式 followup 的 `ModelCallStart` 钩子 `fail_turn` 必须终止回合 | 单测/集成：followup 跳收到 fail_turn 后不发起第二次 provider 请求 |
| C5 | `turn_runner.rs` 中与活方法分叉的重复分发实现不得保留（删除或委托），且 `cargo check` 无 dead_code 告警新增 | `grep` + clippy 基线不涨 |

### W1-B
| ID | 契约 | 判定 |
|---|---|---|
| C6 | hook 正常退出但孙进程持有管道时，`execute` 必须在 `timeoutMs + 有界 drain` 内返回，不得永久阻塞 | 单测：`sh -c 'sleep 100 &'`，断言 `elapsed < 2s` 且返回 Ok/Err（非挂死） |
| C7 | hook 输出超过上限（stdout 256KiB / stderr 64KiB）时截断并标记 `truncated`，不无限增长 | 单测：`yes` 或大输出脚本，断言进程内存侧读取量受限（通过返回体长度断言） |
| C8 | `timeoutMs` 超过 5000 时按 5000 生效（与 schema 上限一致） | 单测：`timeoutMs=60000` 配置解析后 `effective_timeout() == 5s` |
| C9 | 配置可声明 `class`（缺省 `guard`）；`observe` 类 hook 返回 `{"decision":"observe"}` 必须成功而非报错 | 单测：`class:"observe"` + observe 输出 → Ok，`result_kind == Observe` |
| C10 | hook 的 cwd 基准为会话 workspace_root（注入后），非进程 cwd | 单测：注入 root=/tmp/x，相对 cwd 解析落在 /tmp/x 内 |
| C11 | 审计缓冲使用 `VecDeque` 且容量上限 256 保持不变 | 代码审查 + 既有审计用例全绿 |
| C12 | schema 与实现一致：`class` 字段、`timeoutMs` 上限、`hookPoint` 枚举 | conformance `golden_hooks_config_forms_match_contract_schema` 全绿 |

### W2-C
| ID | 契约 | 判定 |
|---|---|---|
| C13 | `dispatch_many` 中 pending 之前的已允许兄弟必须返回 `not_started` | 单测：`[Allow, ApprovalRequired]` 断言第 1 项 `started == false` |
| C14 | 子调用处理器错误保留结构化 code（`non_zero_exit`/`aborted`/`path_outside_workspace`） | 单测：子 `Run` 非零退出，断言 outcome 的 error.code 为 `non_zero_exit` |
| C15 | turn 取消令牌已 cancel 时，子调用返回 `Cancelled`；子 pending 不被固化 | 单测：cancel 后 dispatch_many，断言全部 cancelled 且无 pending 落盘 |

### W2-D
| ID | 契约 | 判定 |
|---|---|---|
| C16 | `ToolRule` 归约按 `Deny > Ask > Allow`，与规则书写顺序无关 | 单测：`[Allow(Run), Deny(Run)]` 判 Deny；`[Ask, Deny]` 判 Deny |
| C17 | `GovernedPolicyEvaluator` 未挂 `authorize_store` 时，工作区外文件读 fail-closed（`ApprovalRequired`/`Deny`），不得落回 Allow | 单测：`new(vec![])` 无 store，读 `/etc/passwd` 断言非 Allow |
| C18 | 非法 `ToolRule` 正则必须在加载期报错，不得静默不匹配 | 单测：`ToolRuleMatcher` 编译非法正则返回 Err |

### W3-E
| ID | 契约 | 判定 |
|---|---|---|
| C19 | Windows：`job_kill` 必须终止整个 Job（`TerminateJobObject` 或 take+drop 走 kill-on-close），孙进程不残留 | 单测（`#[cfg(windows)]`）：spawn 派生孙进程后 kill，断言孙进程消失 |
| C20 | `AssignProcessToJobObject` 失败必须 fail-closed（kill+reap+Err），不得静默继续 | 单测（`#[cfg(windows)]`）：注入失败断言 Err |
| C21 | `terminal_open` 子进程环境必须清洗敏感变量（provider key / `*_API_KEY` / `SSH_AUTH_SOCK`） | 单测：set 假 key 后 open，读 `env` 输出断言不含 |
| C22 | `terminal_open` 超过并发上限返回 Err 前必须 kill+wait 已 spawn 的子进程 | 单测：占满上限后再 open，断言无新进程残留 |

### W3-F
| ID | 契约 | 判定 |
|---|---|---|
| C23 | `apply_patch` 修改分支的 `new_rel` 必须与 `old_rel` 同口径校验（canonical + starts_with），绝对路径/符号链接逃逸被拒绝 | 单测：`+++ /tmp/x` 断言 Err 且目标文件未被写 |
| C24 | `apply_patch` 新建分支父目录不存在时，必须逐级解析最近已存在祖先做 canonical 校验，符号链接逃逸被拒绝 | 单测：`ws/link -> /outside`，新建 `link/a/b.txt` 断言 Err |
| C25 | 插件 sidecar 启动必须走统一环境封装（`apply_child_env`/`child_env`），代理 userinfo 被剥离 | 单测：`HTTP_PROXY=http://u:p@h` 时子进程环境不含 `u:p` |

## 熔断与预算
- 构建/测试一律 `bash scripts/cargo-lane.sh`（8 job、全局 flock、nice 5）；重活只由 Lead 走 `--heavy` 独跑。
- 同一用例连续失败 3 次 → 熔断，落 `.dev-team/circuit-breaker-*.json`，定向回滚自身 scope。
- 禁 `git reset --hard` / `git clean -fd`。

## 明确延期（本波不修，登记 backlog）
- P1-5 中「capability/skill 的 fail_turn 上抛回合失败」：需改 `execute_registered_tool_call_with_context` 返回签名并波及 4 处调用点，超单 lane 50 行，另案。
- P1-12/P1-13（MCP 预算表达式、工具描述上限）、P1-11（image/document 策略 flag）、P1-15（cwd 锚点，当前被 `additionalProperties:false` 挡住，模型不可达）、P1-20（沙箱姿态，需产品决策）。
- P2-8/P2-9/P2-10（设置原子写、MCP 串行连接、契约漂移清扫）。
