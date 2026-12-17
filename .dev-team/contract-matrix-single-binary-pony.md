# 契约矩阵：单二进制 `pony` 入口（wave single-binary-pony · P1）

> 真值源：本文件 + `.dev-team/state.json`。P1 冻结后修改须走契约演进门禁（Lead 裁决 → Protocol 新版 → 类型检查 → Test Agent 迁移 → 重锚红相）。
> 设计依据：`docs/architecture/system-design.md`、`.agents/notes/implemented/architecture/2026-12-17-single-binary-pony-entry-and-staged-retirement.md`。

## 0. 范围与阶段

- **本波冻结范围**：P1 `B1797495316281`（入口收敛：单二进制 `pony` 路由 + `pony-cli` 库入口 + `ponycli` 兼容壳保留）。
- **未冻结（后续任务，不在 P1 验收）**：P2 `B1797495326495` 文案重锚；P3 `B1797495326626` Windows 制品/`.exe`；P4 `B1797495326730` install 脚本与全平台更新；P5 `B1797495326833` 壳退役。

## 1. 契约条目（P1，全部必须机器可验）

| ID | 契约 | 验收方式 | 证据锚点 |
| :--- | :--- | :--- | :--- |
| **C1** | `pony-tui` 导出纯函数 `pub fn route_args(args: &[String]) -> EntryRoute`；`EntryRoute` 含 `Tui`、`TuiAction(CliAction)`、`Cli` 三态；无副作用 | 独立集成测试 `crates/pony-tui/tests/single_binary_entry.rs` 的路由矩阵断言 | `crates/pony-tui/src/tui/cli_commands.rs` |
| **C2** | 路由判定：空 argv → `Tui`；首参数 ∈ `{resume, update, --version, -V, --help, -h, --doctor, --demo-ask-user}` → `TuiAction(parse_cli_action(args))`（行为/文案/退出码逐字不变）；其余任何非空 argv → `Cli`（含无头旗标、运维子命令、`--bogus` 未知旗标、位置 prompt） | 路由矩阵测试覆盖上表每个首参数 + `["-p","hi"]`/`["--output-format","jsonl"]`/`["init"]`/`["serve"]`/`["sessions","backfill"]`/`["models","list"]`/`["acp","--list"]`/`["config","effective"]`/`["plugin","list"]`/`["node","connect"]`/`["hello"]`/`["--bogus"]` → `Cli` | `cli_commands.rs:34-91`、`crates/pony-cli/src/lib.rs:163-301`、`main.rs:2358-2367` |
| **C3** | `pony-cli` 库新增 `pub mod entry`，导出 `pub fn run(program_name: &str, args: &[String]) -> i32`；**不调用** `std::process::exit`；返回退出码由 bin 宿主退出 | `cargo check`/clippy + 壳与 `pony` 行为测试；`grep` 断言 `entry.rs` 内无 `process::exit`（由 Lead Join Barrier 抽查） | `crates/pony-cli/src/entry.rs`（新）、`crates/pony-cli/src/lib.rs` |
| **C4** | 用户可见 CLI 文本按 `program_name` 渲染：`"ponycli"` 时输出与改动前逐字节一致；`"pony"` 时将用法/版本/横幅/子命令提示里的 `ponycli` 标签渲染为 `pony` | `ponycli` 既有测试全绿（`ponycli_version_test`、`ponycli_e2e_regression_test`、`wave4a_recipes...`）；`pony` 子进程测试断言 `pony sessions --help`（或等价维护子命令 help）输出含 `pony` 且不含 `ponycli` | `crates/pony-cli/src/{main,lib}.rs` 内所有 `ponycli` 字面量 |
| **C5** | `pony` 无参（非 TTY 可测）走 TUI 路径：退出行为与改动前一致（非 TTY 打印 TUI 错误并 exit 1），不进入 CLI | 子进程测试：stdin 非 TTY 运行 `pony`（无参）→ exit 1 且 stderr/stdout 含既有 TUI 非 TTY 提示；不出现 `Usage:` CLI 用法 | `crates/pony-tui/src/tui/runtime_bridge/bootstrap.rs:305-310` |
| **C6** | `pony` 既有 TUI 动作保持原契约：`pony --version` 输出 `pony <ver> · <os>-<arch>` + `binary:` 两行且 exit 0；`pony --help` 输出既有 TUI 帮助且 exit 0 | 子进程测试断言 stdout 前缀/关键字与 exit 0 | `crates/pony-tui/src/tui/cli_commands.rs:120-141` |
| **C7** | `pony` 带 CLI 参数走 CLI 解析：`pony -p`（缺值）或 `pony --bogus` → exit 2 且 stderr 为 CLI 用法错误（含 `Usage: pony` 或 CLI `Argument Error`），**不得**走 TUI/打印 `TUI Error` | 子进程测试（stdin 非 TTY）断言 exit 2 + stderr 关键字 + stdout 不含 TUI 帮助 | `crates/pony-cli/src/lib.rs:163-301`、`main.rs:2422-2430` |
| **C8** | 可观测性单点：`pony` 路由在安装 `ObservabilityBootstrap` 之前完成；CLI 委托路径只走 CLI 的 `install_early_observability`，TUI/TUI 动作路径只走 `ObservabilityBootstrap::install()` 一次 | 代码结构审查（Lead + L3 审查）+ 冒烟：`pony --version` 与 `pony sessions --help` 各跑一次，stderr 无重复初始化/panic；登记在验收报告 | `cli_commands.rs:434`、`crates/pony-cli/src/main.rs:2421` |
| **C9** | `ponycli` 兼容壳保留：`crates/pony-cli/src/main.rs` 仅保留全局分配器 + 薄调用 `pony_cli::entry::run("ponycli", args)`；既有 `CARGO_BIN_EXE_ponycli` 测试面零改动全绿 | `cargo test -p pony-cli` 全绿；`wc -l crates/pony-cli/src/main.rs` ≤ 40 行 | `crates/pony-cli/src/main.rs`、`crates/pony-cli/tests/**` |
| **C10** | 工程门禁不退化：`npm run size:check`、`node scripts/check-crate-layering.mjs`、`node scripts/check-bin-test-imports.mjs`、`cargo check --all-targets`（工作区）、`npm run rust:lint`（工作区棘轮）全部 exit 0；`crates/pony-cli/src/entry.rs` ≤ 3000 行（必要时拆模块） | Lead Join Barrier 收据 | `scripts/file-size-baseline.json:5`、`scripts/check-crate-layering.mjs`、`scripts/check-bin-test-imports.mjs` |
| **C11** | 回归基线：改动前存量测试基线（`pony-cli` + `pony-tui` nextest）与改动后逐项对照「基线绿 → 现绿」，无新增失败 | `.dev-team/regression-baseline-single-binary-pony.json` + 改动后测试收据 | Lead 基线作业 |

## 2. 非目标与已知行为变化（登记，不视为回归）

- `pony --bogus` 等未知旗标：退出码仍 2，但提示从 TUI `未知参数` 切到 CLI usage 文案（C7 锚定新行为）。
- `pony "positional"`：由「TUI 静默忽略位置参数」变为「CLI 把位置参数当 prompt」（C2 锚定）。
- `pony CLI 用法文本中的程序名显示为 `pony`（此前 CLI 入口只叫 `ponycli`）。
- Windows 制品、install 脚本、非 TTY 文案替换（P2）、壳退役（P5）不在本波验收范围。

## 3. 验证面声明（同波可并行性）

- Test Agent 写 `crates/pony-tui/tests/single_binary_entry.rs`（独立集成测试目标）与可选 `crates/pony-cli/tests/entry_contract.rs`；Executor 只改 `crates/pony-cli/src/**`、`crates/pony-tui/src/**`、两 crate 的 `Cargo.toml`、以及 `crates/pony-cli/src/main.rs`；写域正交。
- 共享注入点/上下文：两者都依赖 `pony`/`ponycli` 可执行文件与编译产物；红相锚定（测试提交）先于 Executor 编码，编译收据由 Lead Join Barrier 统一跑全库级门禁。

## 4. NFR 适用性

- 本波不新增外部网络调用、长驻后台任务、锁/线程/IO 新面（仅入口调用链重组）；`.dev-team/nfr-baseline.json` 保持既有基准（`external_call_timeout_ms=3000` 等），由 Protocol Agent 跑 `dev-nfr-lint.py` 留收据。
- 可观测性：触及 CLI 启动入口（对外接口面），`docs/observability.yaml` 归属沿用既有 CLI/TUI 入口声明；收口跑 `observability-onboarding/scripts/audit-diff.sh` 与 `check-declaration.sh`，WARN 必须在交付说明列明。
