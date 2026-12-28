# tools / hooks 系统审核（2026-12-20）

审核方式：4 路只读并行（hooks 全链路 / 调度与权限治理 / 工具实现与进程子系统 / 能力桥-MCP-插件），
Lead 对每条做二次复核并标注「已确认 / 条件性 / 未接线」。未修改任何业务代码。

复现证据（机器收据）：
- `bash scripts/cargo-lane.sh test -p pony-tools --lib hook_commands` → 12 passed / 0 failed
- `bash scripts/cargo-lane.sh test -p pony-agent-core --lib -- agent::runtime::tests::` → 188 passed / 0 failed

结论：现有单测全绿，但**默认配置命中的那条 hook 路径恰好是坏的**，且多个「安全边界」只存在于未接线的代码里。

---

## P0 正确性 / 安全

### P0-1 hook 的 `deny` 决策在回合级点位被静默忽略（默认配置即命中）
- 证据：`crates/pony-agent-core/src/agent/runtime/ingress_mediation.rs:127-131`（`Ok` 分支只 `records.push(...)`，不判 `blocked`/`Deny`）
- 对照：同逻辑的自由函数 `runtime/turn_runner.rs:51-58` **有**正确判断，但该函数全仓零调用点（死代码）。
- 影响：`tool_call_start` / `tool_call_end` / `model_call_start` / `checkpoint_persist_end` / `turn_finalize_end` 五个点位拿到的 `Deny` 只记 trace，工具照常执行。而 schema 的缺省 `hookPoints` 正是 `[tool_call_start, tool_call_end]`（`docs/contracts/hooks.v1.schema.json:44`）——**用户按文档写一个守卫脚本，默认就是空转**。
- 测试缺口：`wave30_hook_commands_test.rs:562`（t3）只断言执行器返回 `blocked=true`，没有任何用例断言「deny 后工具未执行」。
- 修法：`Ok` 分支补 `blocked || matches!(structured_result, Deny(_))` 并写入 `fail_turn_error`；顺手删掉 `turn_runner.rs` 的重复实现（见 P2-2）。

### P0-2 hook 正常退出路径无界 `join`，超时语义失效
- 证据：`crates/pony-tools/src/hook_commands.rs:486-488`（`stdout_reader.join()` / `stderr_reader.join()` 无截止时间）
- 触发：`sh -c 'sleep 100 &'`（或 Windows 下派生孙进程）——直接子进程立即退出，`try_wait()` 跳出循环，随后 `join()` 等后台进程释放管道；5s 超时与 SIGKILL 分支永远走不到。
- 影响：单条 hook 可永久卡死整个 turn，与文件头 `hook_commands.rs:12`「绝不悬挂回合」直接矛盾；默认 `onFailure=fail_turn` 下即回合挂死。
- 修法：正常退出路径改用已有的 `join_reader_until(deadline)`（`:643`），共用同一绝对截止时间，超时后对进程组补 SIGKILL。
- 备注：`.tmp/harness-audit/tools-security.md` TS-02 已记录，本次复核**仍未修**。

### P0-3 复合工具批内：pending 之前「已允许」的兄弟仍会启动
- 证据：`crates/pony-tools/src/child_dispatch.rs:179-181`（Pass 1 置 `first_pending` + `suspended=true`）、`:235-237`（Pass 2 把所有 Allow 推进 `launch`，不比较与 `first_pending` 的位置）、`:255-262`（线程内直接 `invoke_child_shared`，不读 `suspended`）
- 影响：`workspace_batch([允许项, 需审批项])` 会在审批挂起后仍执行允许项，结果取决于 `calls` 排列顺序；违背设计 Decision 2「未启动兄弟一律 not_started」。
- 修法：`first_pending.is_some()` 时，`index < first_pending` 的 Allow 项也返回 `not_started`；补一条「pending 在末位」的负样本。

### P0-4 子调用的处理器错误坍缩为 `handler_error`，结构化错误码丢失
- 证据：`crates/pony-tools/src/dispatcher.rs:2215-2217`（`DispatchError::new("handler_error", message)`）
- 对照：父路径 `dispatcher.rs:1515` 与复合路径 `dispatcher_composites.rs:445-447` 都用 `handler_failure(message)`。
- 影响：`workspace_batch` 内子 `Run` 的非零退出（`non_zero_exit`）、取消（`aborted`）、`path_outside_workspace` 等分源 code 全丢，原 JSON 被塞进 message 二次编码——与 ADR `.agents/notes/implemented/bug-fix/2026-12-06-run-tool-error-diagnostics-and-failure-gate.md` 的口径冲突。
- 修法：一行改成 `handler_failure(message).into_outcome(&request.descriptor_id)`。

### P0-5 子派遣链路不观测 turn 取消令牌
- 证据：`crates/pony-tools/src/child_dispatch.rs:454-462`（`check_budget_gates` 只查 `ctx.cancellation`）；`crates/pony-tools/src/dispatcher.rs:2233`（`persist_pending(..., &|| false)`）
- 影响：用户 Stop 发生在顶层 Allow 判定之后（如 batch 执行到一半）时，子调用继续读写；子 Ask 仍以 `&|| false` 固化永久 pending。
- 修法：`check_budget_gates` 增加 turn 令牌参数（与 `dispatcher.rs:1239-1243` 的并集判定同源），`persist_pending` 传真实闭包。

### P0-6 Windows `job_kill` 不终止 Job Object，孙进程存活
- 证据：`crates/pony-tools/src/jobs.rs:345-347`（`#[allow(dead_code)] job: Option<OwnedHandle>`）、`:698-701`（只 `child.kill()`）、`:1022-1026`（`AssignProcessToJobObject` 返回值被忽略，且未 `CREATE_SUSPENDED`）
- 影响：违背文件头 `jobs.rs:9`「Windows: Job Object kill-on-close」；kill 后孙进程继续占端口/CPU，直到 64 条历史淘汰或进程退出。`#[allow(dead_code)]` 掩盖了「从未使用」。
- 修法：kill 路径复用 `process/windows_job.rs` 的 `Job::terminate(1)`，assign 失败 fail-closed，去掉 dead_code 逃逸。
- 备注：`.tmp/harness-audit/tools-security.md` TS-01 已记录，仍未修。

---

## P1 契约与语义漏洞

| # | 结论 | 证据 | 修法 |
|---|---|---|---|
| 1 | 19 个 `TurnHookPoint` 中 7 个生产零调用点（`TurnPrepareStart/End`、`ContextBuildStart/End`、`ModelResponseEnd`、`CheckpointPersistStart`、`TurnFinalizeStart`） | 全仓 grep 仅测试/`build_observe_hook_trace_record` 命中 | 补 dispatch，或加载期拒绝这些点位并收窄 schema |
| 2 | 流式 followup 的 `ModelCallStart` 只取 `.trace_records`，丢弃 `fail_turn_error` 且 trace 不入持久账本 | `turn_stream.rs:821-823`（对照 `:2016`、`:2263` 已正确处理） | 解构 outcome 后按同一 sentinel 处理 |
| 3 | `ToolRule` 首条命中即 `break`，后置 `Deny` 被前序 `Allow`/`Ask` 遮蔽 | `governed_executor.rs:571-576` | 全扫后按 `Deny > Ask > Allow` 归约 |
| 4 | `path_gate_decision` 在未挂 `authorize_store` 时直接 `?` 返回 None（fail-open） | `governed_executor.rs:735`；`new()` 默认 `None`（`:263`） | 缺 store 时 fail-closed；生产装配已是 Some，属装配巧合 |
| 5 | `onFailure=degrade` 与 `ignore` 运行时完全等价 | `ingress_mediation.rs:142-163`（只判 `FailTurn`） | 定义 Degrade 语义，或解析层先收窄枚举 |
| 6 | capability/skill 的 `fail_turn` 被降级成普通工具错误结果，回合不失败 | `tool_exec.rs:346-352`、`:431-437` | `fail_turn_error` 上抛走 turn 失败收口 |
| 7 | hook 的 cwd/配置路径锚定进程 cwd，而非会话 workspace_root | `hook_commands.rs:273-278`、`:692-697`；全仓无任何 `PONY_WORKSPACE_ROOT` 写入点 | 由 runtime 注入 `workspace_root`，不再依赖环境变量 |
| 8 | 配置钩子硬编码 `Guard + [Allow,Deny]`，模块注释宣称的 `observe` 必然报错；`Transform/SideEffect` 不可配 | `hook_commands.rs:783-791` vs `:555-570` | 配置面加可选 `class`，或修正文档与 schema |
| 9 | `timeoutMs` schema 上限 5000，解析层不 clamp | `docs/contracts/hooks.v1.schema.json:34` vs `hook_commands.rs:236-240` | 解析期 clamp 并留痕 |
| 10 | 插件 sidecar 启动绕过统一环境入口，原始代理 userinfo 直传第三方插件 | `plugin_host/loader.rs:123-128` vs `capability.rs:3-4`、`:141-151`（`child_env` 会剥凭据） | 改用 `apply_child_env` |
| 11 | `view_image` / `read_document` 的策略 flag 在二次解析处被硬编码 `true` 覆盖 | `image_artifact.rs:104`、`document_conversion.rs:103` | 单次解析并透传 flag |
| 12 | MCP 握手预算表达式恒等于请求超时，20s 下限永不生效 | `mcp_config.rs:733`（`timeout.max(DEFAULT.min(timeout))`） | 改为 `timeout.max(DEFAULT_CONNECT_TIMEOUT)` |
| 13 | MCP server 的 `tools/list` 名称/描述/schema 无任何长度上限，直接进系统提示词 | `mcp_client.rs:570-585` | 设硬上限并按 fail-closed 跳过越界工具 |
| 14 | `apply_patch` 修改分支只校验 `old_rel`，`new_rel` 可为绝对路径 → 任意路径写；新建分支父目录 `canonicalize` 失败回退未归一路径，可经符号链接逃逸 | `patch.rs:199-206` / `:267-271` / `:280-281`；`:161-165` + `:285-288` | `new_rel` 同口径校验；逐级解析已存在祖先 |
| 15 | `Find`/`GitDiff`/`lsp_*` 把 `cwd` 当工作区锚点（`cwd=None` 才用会话 root） | `tools/misc.rs:333-338`、`:366-371`；`git_search.rs:66-71`；`lsp.rs:396-403` | 忽略模型 cwd 或走 `classify_workspace_path` |
| 16 | `terminal_open` 完全不清洗环境变量，`terminal_send` 可 `env` 读出宿主 API Key | `terminal.rs:421-431`（只 `command.env` 叠加） | spawn 前走 `apply_sensitive_env_sanitization` |
| 17 | `terminal_open` 并发上限检查在 spawn 之后，超限返回 Err 时已 spawn 的子进程未 kill | `terminal.rs:500-534` spawn vs `:539-549` 检查 | 先占位再 spawn，或 Err 前 kill+wait |
| 18 | Promoted 作业 `kill_internal` 吞掉 `manager.cancel` 的 Err，仍写 `killed` 并发结算通知 | `jobs.rs:647-659` | 检查结果，失败保留 `running` 并如实上报 |
| 19 | `release_promoted_entry` 最多 20 次重试完整终止阶梯，最坏阻塞 >100s | `jobs.rs:500-509` + `process.rs:534-538` | 只回收一次，失败留待补刀字段 |
| 20 | 生产装配恒为 `HostApprovedUnsandboxedBackend`（`NativeSandboxBackend::detect()` 恒 `Unavailable`），且 `unbounded_output_and_deadline: true` 关掉字节/期限上限 | `sandbox.rs:186-189`；`governed_executor.rs:1085-1097` | 属已声明的取舍，但需产品决策：`run_command` 实际无沙箱、无输出上限 |

---

## P2 可优化

| # | 结论 | 证据 |
|---|---|---|
| 1 | hook 审计缓冲为全局 `Mutex<Vec>` + `remove(0)`（O(n)），且无 span/metric，重启即丢 | `hook_commands.rs:82`、`:107-108` |
| 2 | `turn_runner.rs` 三个自由函数（`dispatch_hook_trace_records`/`dispatch_capability_mediation_hooks`/`dispatch_planner_hooks`）与活方法分叉，正确实现躺在死代码里 | `turn_runner.rs:38`、`:117`、`:212` |
| 3 | hook 执行无任何可观测性归属（`docs/observability.yaml` 1822 行仅 1 处提及 hook，且非归属声明） | `docs/observability.yaml:1447` |
| 4 | hook 输出 `read_to_end` 无字节上限，5s 内可打爆内存 | `hook_commands.rs:618-623`（TS-04 已记录） |
| 5 | `dispatcher.rs` 多处 `expect` 遇锁毒化直接 panic | `dispatcher.rs:959`、`:1920`、`:1953`、`:1973` |
| 6 | `final_args_digest` 用 64 位 FNV-1a，可构造碰撞 | `dispatcher.rs:2456-2463` |
| 7 | 非法工具规则正则静默不匹配（Deny 规则失效即放行） | `app_settings.rs:40-45` |
| 8 | 设置写入非原子、损坏静默回退全默认 | `app_settings.rs:302`、`:282`、`:320` |
| 9 | MCP server 串行连接，N 个冷启动 server 线性累加启动延迟 | `mcp_config.rs:1055-1069` |
| 10 | 契约漂移：`mcp-config.v1.schema.json` 的 `cwd` 不生效、`url` 未禁；`skill-manifest` 的 `name` 必填与「回退目录名」矛盾；`plugin.v1` 的 capabilities/工具必填/hookPoints 枚举多处与实现不一致 | `mcp_config.rs:548`、`:696`；`workspace_hotloader.rs:2781`；`plugin_host/manifest.rs:77`、`:50`、`:176` |
| 11 | 测试缺口：jobs/terminal/patch/process_range 的上述路径均无单测；`tools/tests/mod.rs` 仅 4 个模块 | `tools/tests/mod.rs:30-33` |
| 12 | 单文件规模：`workspace_hotloader.rs` 4141 行（`file-size-exempt` 到 2026-12-31）、`dispatcher.rs` 2707、`dispatcher_composites.rs` 2969、`governed_executor.rs` 2256 | 到期前需拆分 |

---

## 已存在文档记录（避免重复立项）

- `.tmp/harness-audit/tools-security.md` TS-01/TS-02/TS-04：job kill、hook join、hook 输出上限 —— 本次复核确认仍未修。
- `.tmp/harness-audit/gap-analysis.md` G-16：hooks 需 `PONY_HOOKS_ENABLE=1` 且无 `/hooks` 管理面（用户级配置不可发现）。
- `docs/audit/agent-core-gap-matrix.md` A07 / P1-5：命令钩子执行器从「Noop」补齐的原始动因。
- `docs/audit/raw/pony-agent.md:66`：child dispatch「pending 后未启动兄弟一律 not_started」的契约表述（P0-3 违例对象）。

## 建议修复顺序

1. P0-1 + P0-2（hook 守卫真阻断 + 不挂死）—— 这两条决定 hooks 系统是否可用。
2. P0-3 + P0-4 + P0-5（复合工具批语义与错误码一致性）—— 同一处代码，一并改。
3. P1-7 + P1-9 + P1-8（hook 配置面自洽：cwd 锚点、timeout clamp、class）。
4. P1-3 + P1-4（权限规则归约与 fail-open 装配缝）。
5. 其余按模块排期；P1-20 需产品决策后再定。
