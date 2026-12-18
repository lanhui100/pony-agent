# P1 绿相实施收据 · 单二进制 `pony` 入口（契约 v2 裁决版）

> 角色：Executor · 状态：实现与验收全部完成 · **未 git commit / push**（由 Lead 做绿相收口提交）。

## 1. 契约逐条落点（C1–C10）

| ID | 落点（文件 / 函数） |
| :--- | :--- |
| C1/C2 | `crates/pony-tui/src/tui/cli_commands.rs`：`EntryRoute` 三态 + `route_args(&[String]) -> EntryRoute`（首参精确匹配 8 个 TUI 动作 → `TuiAction(parse_cli_action(args))`；空 argv → `Tui`；其余 → `Cli`，含空串/`--`/未知旗标/位置参数/子命令） |
| C3 | `crates/pony-cli/src/entry/mod.rs`：`pub fn run(program_name: &str, args: &[String]) -> i32`（合成 `[program_name, ...args]`，全部早退返回码，`finish` drop obs 后返回码）；`entry/intercepts.rs`、`acp.rs`、`plugin_cli.rs`、`serve_cli.rs`、`node_cli.rs`、`acp_server.rs` 全部入口函数改为接收注入 `argv/args` 切片；`entry*` 无 `process::exit` / `std::env::args` / `global_allocator` |
| C4 | `crates/pony-cli/src/program_name.rs`：单一确定性渲染点 `render_program_name(template, program_name)`（`ponycli` 原样返回，`pony` 全量替换标签）；`entry/intercepts.rs` 的 `pl!` 宏包装所有 usage/help/错误/`[ponycli]` 前缀；`entry/mod.rs`（`bind_workspace_id`、`validate_and_print_startup_banner`）、`acp.rs`（含 `acp_usage_error` 消息体与 `print_acp_usage`）、`acp_server.rs`、`plugin_cli.rs`、`serve_cli.rs`、`node_cli.rs`、`provider_preflight.rs`（`format_missing_key_message_with_program`，旧签名保留为兼容包装）均沿调用链传 `program_name` |
| C5/C6 | `crates/pony-tui/src/main.rs`：`std::process::exit(pony_tui::run_main())`；`cli_commands.rs::run_main() -> i32` 中 `Tui`/`TuiAction` 路径保持原 `ObservabilityBootstrap::install()` 一次 + 原 match 语义，仅把 `process::exit` 改为返回退出码（Version/Help/UpdateHelp 0、Invalid 2、Doctor/Update 透传、TUI/resume 错误 1 并保留显式 `flush_on_exit`/`shutdown`） |
| C7 | `run_main`：`route_args(&args) == EntryRoute::Cli` → 直接 `return pony_cli::entry::run("pony", &args)`（不先装 TUI bootstrap）；`-p` 缺值 / `--bogus` 走 CLI 解析器返回 2 |
| C8 | 结构顺序：`run_main` 路由先于任何 observability；`entry::run` = 早期拦截（命中直接返回码、不装 obs）→ `TestRuntimeGuard` → `install_panic_hook` → `parse_cli_args` → `install_early_observability` 一次；`finish` 显式 `drop(observability)` 后返回码；BrokenPipe 改返回 `true` 布尔，由调用方返回 0（`emit_stdout_bytes/line`、acp JSONL/SSE/text sink） |
| C9 | `crates/pony-cli/src/main.rs` 16 行薄壳：仅 `#[global_allocator]` + `process::exit(pony_cli::entry::run("ponycli", &args))`；`crates/pony-cli/src/entry.rs` 空桩删除改为 `entry/{mod.rs,intercepts.rs}` |
| C10 | `scripts/clippy-baseline-workspace.json` 纯搬迁重基线（见 §2 论证）；`Cargo.lock` 同步（`+ "pony-cli"` 到 pony-tui 依赖）；所有门禁 exit 0 |
| C11 | 本机 nextest 相对基线 1054：1078 passed / 0 failed（+22 验收用例 +2 `program_name` 单测） |

## 2. 命令与退出码（全部走 lane / invoke-rust-target，无裸 cargo）

| 命令 | 退出码 | 关键输出摘要 |
| :--- | :--- | :--- |
| `bash scripts/cargo-lane.sh build -p pony-cli -p pony-tui` | 0 | `Finished dev profile ... in 5.06s`（最终态复跑 → 0） |
| `bash scripts/cargo-lane.sh test -p pony-tui --test single_binary_entry --no-fail-fast` | 0 | `test result: ok. 13 passed; 0 failed; 0 ignored` |
| `bash scripts/cargo-lane.sh test -p pony-tui --test single_binary_entry_adversarial --no-fail-fast` | 0 | `test result: ok. 8 passed; 0 failed; 0 ignored` |
| `bash scripts/cargo-lane.sh test -p pony-cli --test entry_lib_contract --no-fail-fast` | 0 | `test result: ok. 1 passed; 0 failed; 0 ignored` |
| `node scripts/invoke-rust-target.mjs test nextest run --profile ci -p pony-cli -p pony-tui --no-fail-fast` | 0 | `Summary [ 19.053s] 1078 tests run: 1078 passed, 0 skipped` |
| `npm run size:check` | 0 | `FILE-SIZE GATE: 0 new violation(s) / 54 over limit / 54 grandfathered` |
| `node scripts/check-crate-layering.mjs` | 0 | `[crate-layering] PASS（校验 11 个 workspace 成员，0 新增跨层违规）` |
| `node scripts/check-bin-test-imports.mjs` | 0 | `[PASS] bin-as-module 棘轮门禁通过：当前 0 文件/0 处` |
| `npm run rust:lint`（重基线后复跑） | 0 | `实测 2945 / 基线 2945　新增/恶化 0　可瘦身 0` + `PASS：无新增债` |
| `npm run cargo:check:release` | 0 | `Checking pony-cli / pony-tui ... Finished release profile` |
| `node scripts/invoke-rust-target.mjs check check --all-targets` | 0 | 工作区全 targets 编译通过 |
| C3 锚点：`grep -rn "process::exit" crates/pony-cli/src/entry*` | 1（0 命中） | — |
| C3 锚点：`grep -rn "std::env::args" crates/pony-cli/src/entry*` | 1（0 命中） | — |
| C9 锚点：`grep -rn "global_allocator" crates/pony-cli/src/entry*` | 1（0 命中） | — |
| C9 锚点：`wc -l crates/pony-cli/src/main.rs` | 0 | `16`（≤40） |

**clippy 重基线（仅纯搬迁）**：`git show 19fc45be:scripts/clippy-baseline-workspace.json` linux 分册 **3684 条 / 1358 键** → 重基线后 **2945 条 / 1216 键**（净减 739，无任何键上涨；新增 9 键均为旧 `crates/pony-cli/src/main.rs` 既有 lint 随搬迁换路径：`as_conversions`1、`assigning_clones`2、`cast_possible_truncation`1、`doc_lazy_continuation`1（旧 2）、`map_unwrap_or`7（旧 8）、`needless_raw_string_hashes`1、`redundant_clone`1、`redundant_closure_for_method_calls`1、`unnested_or_patterns`1）。**9 个 lint 名均已在旧基线存在**；另顺带修掉重基前 5 项新路径真实新增（`wildcard_imports`×2 → 改显式导入、`unreachable_pub` → `version_banner` 私有、`semicolon_if_nothing_returned`、`similar_names` → `full_argv`）。`--allow-growth` 仅用于这 9 个纯搬迁键。win32/darwin 分册未改（本机 linux）。

## 3. `git status` 改动文件清单

```
 M Cargo.lock
 M crates/pony-cli/src/acp.rs
 M crates/pony-cli/src/acp_server.rs
 D crates/pony-cli/src/entry.rs
 M crates/pony-cli/src/lib.rs
 M crates/pony-cli/src/main.rs
 M crates/pony-cli/src/node_cli.rs
 M crates/pony-cli/src/plugin_cli.rs
 M crates/pony-cli/src/provider_preflight.rs
 M crates/pony-cli/src/serve_cli.rs
 M crates/pony-tui/Cargo.toml
 M crates/pony-tui/src/main.rs
 M crates/pony-tui/src/tui/cli_commands.rs
 M scripts/clippy-baseline-workspace.json
?? crates/pony-cli/src/entry/   (mod.rs 1889 行 + intercepts.rs 1257 行)
?? crates/pony-cli/src/program_name.rs
?? .dev-team/wave-p1-executor-receipt.md
```

## 4. 偏差 / 未决项

- 内部 `.expect("standard ponycli recipe assembly must succeed")`（`entry/mod.rs`）未渲染：非正常用户可见文案、非测试断言面，保留原样。
- TUI 非 TTY 提示（`runtime_bridge/bootstrap.rs`）与 `--doctor` 提示中的 `ponycli` 字面量属 P2 文案重锚范围，本波未改（C5/C6 测试口径不受影响）。
- `invoke-rust-target.mjs` 按脚本 usage 需 `<slot> <cargo 子命令> ...`，故工作区全量检查实跑为 `check check --all-targets`（首次误传 `check --all-targets` 被 cargo 报 `unexpected argument`，已按 usage 重跑 exit 0）。
- clippy 基线只更新了本机 `platforms.linux`；若 CI 在 win32/darwin 跑 `rust:lint`，其分册仍保留旧 `main.rs` 路径键而缺少新 `entry/*` 键，需在对应平台跑一次 `npm run rust:lint:update -- --allow-growth` 或由 Lead 裁决平台口径。

## 5. 审查修复轮（FIX-1：C4 渲染误改用户数据）

- **根因**：`pl!` 与各模块 `render_program_name(&format!(...))` / 对运行期字符串整体替换 `ponycli`，会把用户入参或工具输出里的 `ponycli` 字面量一并改写为程序名。
- **修复**：
  - `program_name.rs`：新增 `program_label(&str) -> &str`（`pony` / `ponycli` 原样返回、空串回落 `ponycli`）；模板改用 `{prog}` 占位符由 `format!` 插入标签，**绝不对格式化结果做整串替换**；`render_program_name` 仅作兼容保留（生产调用点 0）。
  - `entry/intercepts.rs`：`pl!` 改为 `format!($fmt, ..., prog = program_label($pn))`（位置参数在前、命名参数在后）；47 处模板把 `ponycli` 标签改写为 `{prog}`，运行期数据只走格式参数。
  - `acp.rs` / `entry/mod.rs` / `provider_preflight.rs` / `plugin_cli.rs` / `serve_cli.rs` / `node_cli.rs` / `acp_server.rs`：全部模板改 `{prog}`；`acp_result_exit_code` 的 `result.output` 与各错误消息参数原样插入；`serve_cli` / `node_cli` 新增内部 `*_with_program`（公共 `parse_*` 保留旧签名并默认 `ponycli`，旧行为逐字节不变）。
  - `program_name.rs` 2 条单测改为断言模板占位渲染保留 `--format ponycli` 原文且确定性（用例总数不变）。
- **本轮改动文件**：`crates/pony-cli/src/{program_name.rs,acp.rs,acp_server.rs,plugin_cli.rs,serve_cli.rs,node_cli.rs,provider_preflight.rs}`、`crates/pony-cli/src/entry/{mod.rs,intercepts.rs}`（未动冻结测试与 win32/darwin 基线）。
- **复跑退出码**：build=0；`single_binary_entry`=0（13/13）；`single_binary_entry_adversarial`=0（8/8）；`entry_lib_contract`=0（1/1）；nextest ci=0（`Summary [ 22.290s] 1078 tests run: 1078 passed, 0 skipped`）；`size:check`=0；`rust:lint`=0（2945/2945，新增/恶化 0，未再动基线）；`cargo:check:release`=0；工作区 `check check --all-targets`=0；layering=0；bin-test-imports=0；C3/C9 锚点 grep 均 0 命中、`main.rs` 16 行。
- **手工冒烟**（隔离 `HOME`/`XDG_*`/`PONY_AGENT_DATA_DIR`，stdin=`/dev/null`）：
  - `./target/debug/pony sessions export s --format ponycli` → exit=2，stderr：`[pony] sessions export 缺 --out <path>（目录形态指向目录，tar 形态指向 .tar 文件）`
  - `./target/debug/pony sessions export s --out /tmp/nonexistent-out --format ponycli` → exit=2，stderr：`[pony] sessions export 不支持的 --format ponycli（可选 dir / tar）`（用户数据 `--format ponycli` 原样保留）
  - `./target/debug/ponycli sessions export s --out /tmp/nonexistent-out --format ponycli` → exit=2，stderr：`[ponycli] sessions export 不支持的 --format ponycli（可选 dir / tar）`（旧文案逐字节不变）
  - `./target/debug/pony node connect --bad-ponycli` → exit=2，stderr：`[pony-node] usage error: unknown flag for pony node connect: --bad-ponycli`；`ponycli` 同路径输出 `unknown flag for ponycli node connect: --bad-ponycli`（用户数据原样保留）
