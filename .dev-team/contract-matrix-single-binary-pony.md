# 契约矩阵：单二进制 `pony` 入口（wave single-binary-pony · P1 · v2 裁决版）

> 真值源：本文件 + `.dev-team/state.json`。P1 冻结后修改须走契约演进门禁（Lead 裁决 → Protocol 新版 → 类型检查 → Test Agent 迁移 → 重锚红相）。
> 设计依据：`docs/architecture/system-design.md`、`.agents/notes/implemented/architecture/2026-12-17-single-binary-pony-entry-and-staged-retirement.md`。
> v2（2026-12-17）：Phase 1 方案逆向对抗审查 r1/r2 均判 FAIL；Lead 逐条裁决如下并冻结本版（裁决收据 `.dev-team/review-plan.json`）。
> **v3（2026-12-17，实施后 L3 审查裁决）**：
> 1. **C4 措辞校正**：旧 CLI 的 `Argument Error` 路径本就无程序名前缀（`git show adb45b44:crates/pony-cli/src/main.rs:2427`），C4 的「含 `pony`（程序名语义）」只适用于**模板里存在旧标签 `ponycli` 的文案位置**；`pony --bogus` 仅要求不含 `ponycli` 且保留 CLI 错误语义（冻结测试不变）。
> 2. **C4 数据保护条款（必验）**：渲染只作用于**文案模板的标签位**，绝不改写用户输入或工具输出中出现的字面量 `ponycli`（反例：`pony sessions export s --format ponycli` 的错误文本必须保留 `--format ponycli`）。
> 3. **C10 平台分册口径**：linux 分册在本机 `rust:lint:update` 重基线；`win32` / `darwin` 分册必须由仓库 `lint-baseline-bootstrap` 工作流在对应平台生成（禁止手抄或套用 linux 口径，`.meta/lints/README.md:111-118`），Lead 下载 artifact 合入后复验。

## 0. 范围与阶段

- **本波冻结范围**：P1 `B1797495316281`（入口收敛：单二进制 `pony` 路由 + `pony-cli` 库入口 + `ponycli` 兼容壳保留）。
- **未冻结（后续任务，不在 P1 验收）**：P2 `B1797495326495` 文案重锚；P3 `B1797495326626` Windows 制品/`.exe`；P4 `B1797495326730` install 脚本与全平台更新；P5 `B1797495326833` 壳退役。

## 1. 契约条目（P1）

> 除 **C8** 显式标注「结构性不变量，靠 review + 冒烟」外，其余条目必须机器可验。

| ID | 契约 | 验收方式 | 证据锚点 |
| :--- | :--- | :--- | :--- |
| **C1** | `pony-tui` 导出纯函数 `pub fn route_args(args: &[String]) -> EntryRoute`；`EntryRoute` 含 `Tui`、`TuiAction(CliAction)`、`Cli` 三态；无副作用 | 独立集成测试 `crates/pony-tui/tests/single_binary_entry.rs` 的路由矩阵断言（`use pony_tui::{route_args, EntryRoute, CliAction}`） | `crates/pony-tui/src/tui/cli_commands.rs` |
| **C2** | 路由判定：空 argv → `Tui`；首参数 ∈ `{resume, update, --version, -V, --help, -h, --doctor, --demo-ask-user}` → `TuiAction(parse_cli_action(args))`（行为/文案/退出码逐字不变）；其余任何参数（含无头旗标、运维子命令、位置参数、空字符串、`--`、未知 `-` 旗标）→ `Cli` | 路由矩阵测试覆盖：上表每个首参数；`[""]`→`Cli`；`["--"]`→`Cli`；`["-p","hi"]`/`["--output-format","jsonl"]`/`["init"]`/`["serve"]`/`["sessions","backfill"]`/`["models","list"]`/`["acp","--list"]`/`["config","effective"]`/`["plugin","list"]`/`["node","connect"]`/`["hello"]`/`["--bogus"]`/`["-p"]`/`["--output-format"]` → `Cli`；`["resume","-x"]`/`["update","--bogus"]`/`["update","--pin"]` → `TuiAction(X)` 且 `X == parse_cli_action(args)` | `crates/pony-tui/src/tui/cli_commands.rs:34-91`、`crates/pony-cli/src/lib.rs:163-301`、`crates/pony-cli/src/main.rs:2358-2367` |
| **C3** | `pony-cli` 库新增 `pub mod entry`，导出 `pub fn run(program_name: &str, args: &[String]) -> i32`：`args` **不含 argv[0]**，实现内部合成完整 argv `[program_name, ...args]`；所有内部处理（含早期拦截子命令 `--version`/`sessions`/`config`/`models`/`acp`/`serve`/`acp-server`/`plugin`/`node`）必须消费**注入的 argv**，不得直读 `std::env::args()`；`pony_cli::entry` 模块树（含拆分的子模块）内**禁止** `std::process::exit`；所有早退路径（早期拦截、BrokenPipe、`reject_*_repl`、`finish` 等）改为返回退出码，并保持 `TestRuntimeGuard`/panic hook/observability guard 的既有顺序与 Drop 清理语义；退出码只在 bin 宿主 `main` 里 `process::exit` | `cargo check`/clippy；`grep -rn "process::exit" crates/pony-cli/src/entry*` 命中 0；`grep -rn "std::env::args" crates/pony-cli/src/entry*` 命中 0（入口实现不得直读进程 argv）；子进程行为测试 C5–C7/C9 | `crates/pony-cli/src/entry.rs`（或 `entry/` 模块树）、`crates/pony-cli/src/lib.rs`、`crates/pony-tui/src/main.rs` |
| **C4** | 用户可见 CLI 文本按 `program_name` 渲染（单一确定性渲染函数，可单测）：`"ponycli"` 时与改动前逐字节一致；`"pony"` 时把全部用户可见 `ponycli` 标签渲染为 `pony`——覆盖 `main.rs`/`lib.rs`/`acp.rs`/`plugin_cli.rs`/`serve_cli.rs`/`node_cli.rs`/`acp_server.rs`（含 `[ponycli]` stderr 前缀、usage/help/错误文案） | `ponycli` 既有测试全绿（`ponycli_version_test`、`ponycli_e2e_regression_test`、`wave4a_recipes...`、`cli_acceptance`）；`pony` 子进程测试断言 `pony --help`、`pony --bogus`、`pony sessions --help`、`pony acp --help`、`pony plugin --help`、`pony serve --help` 的可见输出含 `pony`（程序名语义）且不含 `ponycli` | `crates/pony-cli/src/{main,lib,acp,plugin_cli,serve_cli,node_cli,acp_server}.rs` 内所有 `ponycli` 字面量 |
| **C5** | `pony` 无参（非 TTY 可测）走 TUI 路径：退出行为与改动前一致（非 TTY 打印 TUI 错误并 exit 1），不进入 CLI | 子进程测试：stdin 非 TTY 运行 `pony`（无参）→ exit 1 且 stderr/stdout 含既有 TUI 非 TTY 提示；不出现 `Usage:` CLI 用法 | `crates/pony-tui/src/tui/runtime_bridge/bootstrap.rs:305-310` |
| **C6** | `pony` 既有 TUI 动作保持原契约：`pony --version` 输出 `pony <ver> · <os>-<arch>` + `binary:` 两行且 exit 0；`pony --help` 输出既有 TUI 帮助且 exit 0 | 子进程测试断言 stdout 前缀/关键字与 exit 0 | `crates/pony-tui/src/tui/cli_commands.rs:137-147` |
| **C7** | `pony` 带 CLI 参数走 CLI 解析：`pony -p`（缺值）或 `pony --bogus` → exit 2 且 stderr 为 CLI 用法错误（含 CLI `Argument Error`/`requires a value`/`unknown argument` 语义），**不得**走 TUI/打印 `TUI Error` | 子进程测试（stdin 非 TTY）断言 exit 2 + stderr 关键字 + stdout 不含 TUI 帮助 | `crates/pony-cli/src/lib.rs:163-301`、`crates/pony-cli/src/main.rs:2422-2430` |
| **C8** | 【结构不变量，靠 review + 冒烟】可观测性/运行时安装顺序：`pony` 无参/TUI 动作路径只安装 `ObservabilityBootstrap::install()` 一次；CLI 委托路径**不**预先安装 TUI bootstrap，由 `pony_cli::entry::run` 按既有 CLI 顺序处理（`run_early_intercept_subcommand` 命中的子命令不装 observability 直接返回；其余路径 `TestRuntimeGuard` → `install_panic_hook` → `parse_cli_args` → `install_early_observability` 一次）。`otel::init` 二次调用为 Err、`install_panic_hook` 非幂等，故顺序必须保持 | 代码结构审查（Lead + L3 审查，**靠 review**）+ 冒烟：`pony --version` 与 `pony sessions --help` 各跑一次 exit 0、无 panic；**不**宣称机器充分判定 | `crates/pony-tui/src/tui/cli_commands.rs:449-453`、`crates/pony-cli/src/main.rs:2412-2421`、`crates/pony-observability/src/otel/mod.rs:422-425`、`crates/pony-observability/src/ponysentry/mod.rs:286-292` |
| **C9** | `ponycli` 兼容壳保留：`crates/pony-cli/src/main.rs` 仅保留全局分配器声明（`#[global_allocator]` 只允许出现在 bin `main.rs`，`entry`/库模块不得声明）+ `process::exit(pony_cli::entry::run("ponycli", &args))` 薄壳；既有 `CARGO_BIN_EXE_ponycli` 测试面零改动全绿 | `cargo test -p pony-cli` 无新增失败；`wc -l crates/pony-cli/src/main.rs` ≤ 40 行；`grep -rn "global_allocator" crates/pony-cli/src/entry*` 命中 0 | `crates/pony-cli/src/main.rs`、`crates/pony-cli/tests/**` |
| **C10** | 工程门禁不退化：`npm run size:check`（新文件零基线必须满足 `maxFileLines=3000`/`maxFnLines=200`/`maxDepth=8`，不得靠加基线条目通过）、`node scripts/check-crate-layering.mjs`、`node scripts/check-bin-test-imports.mjs`、`cargo check --all-targets`（工作区）、`npm run rust:lint`（工作区棘轮；纯搬迁导致路径键变化须跑 `npm run rust:lint:update` 重基线且**零净增长**，并在收据说明纯搬迁）、`npm run cargo:check:release`（`--release --locked`，故 **`Cargo.lock` 必须同批更新并提交**）全部 exit 0 | Lead Join Barrier 收据 | `scripts/file-size-baseline.json:4-8`、`scripts/check-file-size.mjs`、`scripts/check-crate-layering.mjs`、`scripts/clippy-baseline-workspace.json`、`package.json:47` |
| **C11** | 回归基线：改动前存量测试基线已落盘 `.dev-team/regression-baseline-single-binary-pony.json`（`adb45b44` 上 `nextest` 1054 passed / 0 failed / exit 0）；改动后同命令对照「无新增失败」；偶发环境性失败必须单列 + 复跑确认 | 基线 JSON + 改动后测试收据 | `.dev-team/regression-baseline-single-binary-pony.json`、`.dev-team/state.json` |

## 2. 非目标与已知行为变化（登记，不视为回归）

- `pony --bogus` 等未知旗标：退出码仍 2，但提示从 TUI `未知参数` 切到 CLI usage 文案（C7 锚定新行为）。
- `pony "<positional>"`：由「TUI 静默忽略位置参数」变为「CLI 把位置参数当 prompt」（C2 锚定；属用户约定「带参数走 CLI」的直接推论）。**风险登记**：误敲 `pony hello` 会真实发起模型调用/落会话；P2 增补缓解（交互 TTY 下裸位置 prompt 需显式 `-p` 或明确确认），P1 不改路由规则。
- `pony` CLI 用法文本中的程序名显示为 `pony`（此前 CLI 入口只叫 `ponycli`）。
- Windows 制品、install 脚本、非 TTY 文案替换（P2）、壳退役（P5）不在本波验收范围。

## 3. 验证面声明与写域（同波可并行性）

- **Test Agent 写**：`crates/pony-tui/tests/single_binary_entry.rs`（主验收面：同时可 `env!("CARGO_BIN_EXE_pony")` 与 `pony_test_support::ponycli_bin()`）；可选 `crates/pony-cli/tests/entry_lib_contract.rs`（仅测 `pony_cli::entry` 库面 / 自身 `CARGO_BIN_EXE_ponycli`，**不** spawn `pony`——`CARGO_BIN_EXE_pony` 仅注入给 `pony-tui` 包测试）。
- **Executor 写**：`crates/pony-cli/src/**`（含 `entry` 模块树与薄壳 `main.rs`）、`crates/pony-cli/Cargo.toml`、`crates/pony-tui/src/**`、`crates/pony-tui/Cargo.toml`、`Cargo.lock`、`scripts/clippy-baseline-workspace.json`（仅纯搬迁重基线）。**禁止**改 `crates/pony-tui/tests/**`、`crates/pony-cli/tests/**`、`.dev-team/contract-matrix-*.md`、`scripts/file-size-baseline.json`。
- 共享注入点/上下文：两者都依赖 `pony`/`ponycli` 可执行文件与编译产物；红相锚定（测试提交）先于 Executor 编码，全库级门禁由 Lead Join Barrier 统一跑。
- 写域与 backlog `B1797495316281` 声明差异（`Cargo.lock`、`scripts/clippy-baseline-workspace.json`、`crates/pony-cli/tests`）以本节为准，已由 Lead 在 review-plan 裁决记录。

## 4. NFR 与可观测性适用性

- 本波不新增外部网络调用、长驻后台任务、锁/线程/IO 新面（仅入口调用链重组）；`.dev-team/nfr-baseline.json` 保持既有基准（`external_call_timeout_ms=3000` 等），由 Protocol Agent 跑 `dev-nfr-lint.py` 留收据。
- 可观测性：触及 CLI 启动入口（对外接口面），`docs/observability.yaml` 归属沿用既有 CLI/TUI 入口声明，本波**不**修改该文件（若实现期判断需改，提交信息必须携带 `[decl-change-approved]` 并过 `node scripts/observability/gate.mjs`）；收口跑 `observability-onboarding/scripts/audit-diff.sh --base <base>` 与 `check-declaration.sh`，WARN 必须在交付说明逐条列明。
