# P1 NFR 达标报告 · 单二进制 `pony` 入口（wave single-binary-pony）

> 基准真值源：`.dev-team/nfr-baseline.json`；审查：L3-P（生产就绪）六问基准映射；日期：2026-12-17。
> 契约：`.dev-team/contract-matrix-single-binary-pony.md`（v3）；收据：`.dev-team/review-join-p1.json`。

## 结论

P1 只做入口调用链重组（`pony` 单二进制路由 + `pony_cli::entry` 库入口 + `ponycli` 薄壳），
**未新增外部网络调用、超时预算、重试、锁/并发面、后台任务或工具面**；NFR 基准全部 N-A/PASS。

| 基准字段 | 证据 | 结论 |
| :--- | :--- | :--- |
| `external_call_timeout_ms=3000` + 3 条 LLM 异常 | `pony-agent-core/**` 未改；`acp.rs` 预算常量未改；`serve_cli.rs`/`node_cli.rs` 超时未改 | PASS (N-A) |
| `retry {max_attempts:10, backoff:500, cap:8000}` | 改动面 0 处 retry/attempt/backoff 实现；核心 not in diff | PASS (N-A) |
| `concurrency_lock {mutex, 2000ms}` | `program_name` 为纯参数传递 + 纯函数渲染（`program_name.rs:15-21`）；entry 无 OnceLock/LazyLock/static mut；无新增锁 | PASS (N-A) |
| `logging {json, trace_id:true, trace_id_required:true}` | TUI 路径 `cli_commands.rs:461-469` 先路由、CLI 分支不装 TUI bootstrap；`entry/mod.rs:1352-1363` 保持 early-intercept → TestRuntimeGuard → panic hook → parse → install_early_observability 一次；`finish` 显式 drop obs | PASS |
| `resource_release` | `process::exit` 仅在两 bin `main.rs`；BrokenPipe 返回 bool/返回码；`drop(observability)` 先于返回；无 `mem::forget/ManuallyDrop` | PASS |
| `team_tool_surface_exact_count=39` / `acp` 超时字段 | 工具注册面与 ACP 协议/超时字段未改（仅参数与用法文案渲染） | PASS (N-A) |
| `[L2-AT DEGRADED: 无新增IO面]` | entry 仅分发既有子命令并返回码，无新增 HTTP/socket/thread/lock | 成立 (PASS) |

## 门禁与冒烟收据（Lead Join Barrier，2026-12-17）

- 验收：`single_binary_entry` 13/13、`single_binary_entry_adversarial` 8/8、`entry_lib_contract` 1/1（均 exit 0）
- 回归：`nextest ci -p pony-cli -p pony-tui` → 1078 tests run / 1078 passed / 0 skipped（基线 1054 无新增失败）
- 门禁：`size:check` / `check-crate-layering` / `check-bin-test-imports` / `rust:lint`（linux 2945=2945；win32/darwin 分册由 bootstrap run 50025719112 合入）/ `cargo:check:release --locked` / `check --all-targets` / `contract:cli` / `version:check` / `root:allowlist` / `backlog:gate` / `adr:check` 全部 exit 0
- 可观测性：`audit-diff.sh --base d9acc837` exit 0（无越界）；`check-declaration.sh` PASS（exit 0）
- C3/C9 机器锚点：`entry*` 内 `process::exit` 0 / `std::env::args` 0 / `global_allocator` 0；`pony-cli/src/main.rs` 16 行（≤40）
- 数据保护冒烟：`pony sessions export s --out /tmp/x --format ponycli` 输出保留 `--format ponycli`；`pony node connect --bad-ponycli` 保留 `--bad-ponycli`；`ponycli` 同路径文案逐字节一致
- 交付提交：红相 `7d2a981c` → 绿相 `39cb7222` → 平台基线 `e5000bf2`
