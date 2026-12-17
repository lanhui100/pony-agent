# Agent Note: Langfuse Trace 审计发现的 Failover 模型映射、Prompt Cache 断点、rm -rf 误拦截与 JobOutput 兜底修复

Status: implemented

## Problem

基于 Langfuse 最近 40 条真实 trace（38 条已结束，其中 14 条 `llm_failed` 占 36.8%）的逐节点审计，并在变基至 `main` (`586f14b5`，已合入 PR #284 会话级模型选择、PR #299–#302 Prefix-Fork 压缩与两段式 ToolResultPruner、PR #304 后台作业推送唤醒) 后复核，以下 5 处生产缺陷在 `main` 上仍未修复：

1. **[P0] Provider Failover 跨 Provider 透传主模型名导致备用通道秒败**：
   - 在 `b5720f0f` / `76c2da5c` / `f4412a51` / `43934deb` 中，主 provider `ponyllm` 耗尽或限流冷却短路后，换手到备用 provider `magpie` 时仍发送主请求的 `request.model`（`workbuddy/deepseek-v4.1-flash`），81ms 即返回 `magpie knows no model`。（PR #284 仅解决用户主动切模型，未改 failover 换手链路。）
2. **[P0/P1] Anthropic 生产路径 Prompt Cache 断点与外部 MCP 工具排序缺口**：
   - `crates/pony-provider/src/provider/mod.rs` 的 4 处 Anthropic 生产调用仍使用纯字符串 `anthropic_system_text`（0 个 `cache_control` 断点），`anthropic_tools_payload` 末尾工具也无断点；`wire_format.rs::surface_contract_views` 追加外部 MCP 工具时未排序，并发注册顺序变化会击穿前缀缓存。与 PR #300 的 Prefix-Fork 压缩互补。
3. **[P1] `Run` 工具安全规则将单文件 `rm -f` 误判为 `rm -rf`**：
   - `crates/pony-tools/src/tools/run.rs::is_rm_destructive_command` 对未分段的整条命令做扁平扫描且对长参数 `--xxx` 做 `contains('r')`，在 `c0de676f` 中误拦 `rm -f <file> && git merge --no-ff ...`，同时遗漏 `cd /tmp && rm -rf ...` 等链式命令。
4. **[P2 防御性兜底] `JobOutput` 传入正数 `timeoutMs` 但未传 `wait: true` 时 0ms 立即空返**：
   - PR #304 已在架构层面通过事件驱动结算与 `list_agents(wait_ms=...)` 解决后台作业推送唤醒问题；但 `crates/pony-tools/src/jobs.rs::job_output_scoped` 仍将 `should_wait` 固定默认为 `args.wait.unwrap_or(false)`，当模型误用 `JobOutput(timeoutMs=...)` 且省略 `wait` 时仍会 0ms 空返触发无效轮询。
5. **[P2 工具韧性] `lf-trace` 拉取大 trace（>400KB）时偶发 `IncompleteRead` 崩溃**：
   - `.agents/skills/langfuse-trace/bin/lf-trace` 未启用 `Accept-Encoding: gzip` 且未捕获 `http.client.IncompleteRead`。

## Decision

1. **Failover 模型重写**：在 `crates/pony-provider/src/provider/mod.rs::failover_decide_with_tools` 中构造 `hop_request`，当 `candidate.model.trim()` 非空时重写 `hop_request.model` 为候选 provider 自身的模型名；空白时保留原 `request.model`。
2. **Anthropic 生产缓存断点与外部工具稳定排序**：将 `provider/mod.rs` 的 4 处 Anthropic `system` 切换为 `anthropic_system_payload`，在 `anthropic_tools_payload` 末尾工具挂载 `ephemeral` `cache_control`，并在 `surface_contract_views` 中对 `external_views` 按 `name` 字典序稳定排序。
3. **`rm -rf` 分段与选项精确校验**：重构 `crates/pony-tools/src/tools/run.rs::is_rm_destructive_command` 复用 `split_shell_command_segments` 与 `extract_executable_command` 按子命令分段检查；短参数按字符判 `r`/`f`，长参数仅认 `--recursive`/`--force`，遇 `--` 结束选项解析。
4. **`JobOutput` 隐式阻塞等待兜底**：在 `crates/pony-tools/src/jobs.rs::job_output_scoped` 中改为 `args.wait.unwrap_or_else(|| args.timeout_ms.is_some_and(|ms| ms > 0))`，显式 `wait: false` 仍立即返回，未传 `timeout_ms` 时保持默认非阻塞。
5. **`lf-trace` 大响应韧性**：启用 `Accept-Encoding: gzip` 并对 `IncompleteRead` / `RemoteDisconnected` / `ConnectionResetError` 自动重试 3 次，失败时按 `EXIT_UNREACHABLE` 规范退出。

## Alternatives considered

1. **在 `resolve_failover_chain` 阶段强行要求所有备用 provider 拥有与主 provider 同名模型**。否决：不同网关/厂商的模型命名体系天然异构（如 `workbuddy/...` vs `magpie/...`），按每个候选已解析的 `candidate.model` 重写更符合真实多网关配置。
2. **直接把 `JobOutput` 的 `wait` 默认值改为 `true`**。否决：会破坏未传 `timeoutMs` 且期望立即非阻塞轮询的既有调用方；仅在显式传入正数 `timeout_ms` 时隐式开启等待兼顾兼容性与模型直觉。
3. **仅在 `is_rm_destructive_command` 中豁免 `rm -f` 前缀**。否决：无法阻止 `rm -f a && rm -rf /` 绕过，按子命令分段 + 严格短/长选项解析才能同时消除误报与漏报。

## Consequences

- 在最新 `main` (`586f14b5`) 基线上，上述 5 项修复与 PR #284 / #299–#302 / #304 无冲突互补。
- 已完成 `pony-provider`、`pony-tools`（`tools::tests::run` 及 `jobs` 阻塞/非阻塞/归属测试）与 `lf-trace` 语法验证。
- 原审计中“后台作业推送唤醒”与“Prefix-Fork 压缩 / 两段式 ToolResultPruner”两大架构缺口已由 `main`（PR #304、PR #299–#302）闭环，不再重复建设。
