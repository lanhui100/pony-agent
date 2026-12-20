# Agent Note: tools/hooks 审核缺陷修复（守卫阻断、超时有界、子派遣语义与路径/环境边界）

Status: implemented

## Problem

2026-12-20 四路只读审核（`docs/audit/tools-hooks-audit-2026-12-20.md`）在 tools/hooks 系统发现 5 个 P0 与多个 P1：

1. **P0-1 hook `deny` 决策在回合级点位被静默忽略**：`runtime/ingress_mediation.rs` 的方法版 `dispatch_hook_trace_records` 在 `Ok` 分支只记 trace，不判 `blocked`/`Deny`；带正确判断的自由函数 `turn_runner.rs` 全仓零调用。schema 缺省 `hookPoints=[tool_call_start, tool_call_end]` 恰是坏路径，守卫钩子默认即空转。
2. **P0-2 hook 正常退出路径无界 `join`**：直接子进程退出后对 stdout/stderr 读线程做无界 `join()`；孙进程持有管道时超时与 SIGKILL 分支永远走不到，单条 hook 可永久卡死 turn。
3. **P0-3/4/5 复合工具子派遣**：pending 之前的 Allow 兄弟仍被 launch；子调用处理器错误坍缩为 `handler_error` 丢结构化 code；子派遣不观测 turn 取消令牌且 `persist_pending` 传 `&|| false`。
4. **P0-6 Windows `job_kill` 不终止 Job Object**：`#[allow(dead_code)] job` 从未使用，kill 只杀直系子进程；`AssignProcessToJobObject` 返回值被忽略。
5. **P1**：ToolRule 首条命中即 `break` 使后置 Deny 失效；缺 `authorize_store` 时路径门禁 fail-open；hook 配置面硬编码 Guard（`observe` 必报错）、`timeoutMs` 无上限、cwd 锚定进程 cwd、输出读取无上限、审计缓冲 `Vec` + `remove(0)`；`apply_patch` 缺 `new_rel`/符号链接校验；`terminal_open` 不清洗环境且超限在 spawn 之后；插件 sidecar 绕过统一环境封装；非法 ToolRule 正则静默不匹配。

## Decision

按 `.dev-team/contract-matrix-tools-hooks-fix.md` 的 C1–C25 契约，以独立 Test Agent 红相 + 三路 Executor 绿相修复：

- **hooks 分发**：`dispatch_hook_trace_records` 的 `Ok` 分支补 `blocked || Deny` 判定并设 `fail_turn_error`；删除 `turn_runner.rs` 三个零调用的分叉自由函数（保留 `should_cancel_turn`）；`Degrade` 失败摘要带 `degraded` 标记与 `Ignore` 区分；流式 followup 的 `ModelCallStart` 保留并处理 `fail_turn_error`。
- **hook 执行器**：正常退出路径用 `join_reader_until(deadline)` 有界等待，超预算后补 SIGKILL 进程组；`read_all` 按 stdout 256KiB / stderr 64KiB 截断并标 `truncated`；`timeoutMs` 解析期 clamp 到 5000；`RawHookSpec` 支持可选 `class`（缺省 guard，observe 类接受 `Observe` 决策）；`CommandHookExecutor` 构造期快照 workspace root 并提供 `with_workspace_root` 注入；审计缓冲改 `VecDeque`。schema 同步 `class` 字段。
- **子派遣/治理**：`dispatch_many` 对 pending 之前的 Allow 兄弟返回 `not_started` 并补 `emit_child_record`；子调用错误改走 `handler_failure`；`is_child_cancelled` 并集 turn 令牌进闸门与 `persist_pending`；`match_tool_rules` 全扫后按 `Deny > Ask > Allow` 归约；缺 `authorize_store` 时用空 store 分类 fail-closed；`ToolRuleMatcher::validate()` 在保存期拒绝非法/超长正则。
- **进程/终端/patch/插件**：Windows 分支在 kill/timeout 路径调 `TerminateJobObject` 并 drop 句柄，assign 失败 fail-closed（`CREATE_SUSPENDED` + 校验返回值 + kill/reap）；`terminal_open` spawn 前调 `apply_sensitive_env_sanitization` 且并发上限先占位；`apply_patch` 对 `new_rel` 同口径校验、新建分支逐级解析祖先；`plugin_host/loader.rs` 改用统一环境封装剥离代理 userinfo。

## Alternatives considered

1. **只放宽 schema/文档，不修运行时 deny 判定** —— 否决：默认配置命中的就是坏路径，「配了等于没配」是最坏的用户预期违背；修运行时判定是唯一诚实解。
2. **保留 `turn_runner.rs` 自由函数并让调用点切过去** —— 否决：活路径是 `AgentRuntime` 方法版；保留两份实现必然再次分叉。改方法版并删重复实现，单真源。
3. **hook 超时不调 `join_reader_until`，直接 `kill` 直接子进程** —— 否决：Unix 下 `sh -c` 派生的孙进程持有管道写端，不杀进程组仍会挂死；用已有 `kill_process_tree`（Unix 进程组 SIGKILL）与有界 drain 组合。
4. **`timeoutMs` 超上限时拒绝整份配置** —— 否决：存量配置可能写了更大值，拒绝会让「旧配置零改动可用」的既定契约失效；clamp 到 schema 上限并在文档说明是破坏面最小解。
5. **缺 `authorize_store` 时直接全局拒绝所有文件读** —— 否决：会让未挂 store 的单元测试与直调路径全部误伤；用空 `AuthorizeStore` 重新分类，保留工作区/受控 tmp 读、只拒绝外部读（fail-closed）。
6. **`apply_patch`/`terminal`/`lsp` 先接线到模型工具面再修** —— 否决：接线是产品决策，且会扩大本次安全敏感改动面；先修公共 API 契约，接线另案。
7. **P1-20（生产沙箱恒 `HostApprovedUnsandboxed`、`unbounded_output_and_deadline: true`）一并改** —— 否决：属产品安全姿态取舍，需显式决策，不在本波夹带。

## Verification

- 红相：`crates/pony-tools/tests/{hooks_audit_fix_test,dispatch_governance_audit_fix_test,process_patch_plugin_audit_fix_test}.rs` + `crates/pony-agent-core/tests/tools_stop_suite/hooks_audit_fix_test.rs`，共 25 条，红相冻结于 `1222c852`（tag `wave-1-hooks-audit-red`），红相 21 失败 / 3 通过（Windows-only 跳过分支）。
- 绿相：25/25 通过；回归 `pony-tools --lib` 560、`tools_stop_suite` 427、`runtime_suite` 401、`pony-agent-core --lib` 685 全绿；`npm run rust:lint` 0 新增；`size:check` 0 new violation；`placeholder:check` PASS；`contract:check` 通过。
