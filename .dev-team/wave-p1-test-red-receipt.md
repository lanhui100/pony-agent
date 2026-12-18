# P1 红相收据 · 单二进制 `pony` 入口（契约 v2 裁决版）

日期：2026-12-17 · 阶段：红相（未做 git commit，由 Lead 锚定提交）· 被测基线：`19fc45be`（空桩 `route_args` / `pony_cli::entry::run` 均 `unimplemented!`）

## 1. 测试文件与契约覆盖

| 文件 | 契约 ID | 用例数 |
| :--- | :--- | :--- |
| `crates/pony-tui/tests/single_binary_entry.rs`（新建） | C1 / C2 / C4 / C5 / C6 / C7 / C9 | 13 |
| `crates/pony-cli/tests/entry_lib_contract.rs`（新建，库面） | C3 | 1 |

- C1/C2：`use pony_tui::{route_args, EntryRoute, CliAction}` + `parse_cli_action` 路由矩阵（TUI 动作首参数 13 组、CLI 首参数 16 组、非法组合 3 组、同输入两次确定性）。
- C3：库面签名 `fn(&str, &[String]) -> i32` + 注入 `["--bogus"]` 返回 2（测「返回退出码而非 `process::exit`」与「不直读 `env::args()`」）。
- C4：`pony --help`、`pony sessions/acp/plugin/serve --help`、`pony --bogus`/`pony -p` 可见输出不含 `ponycli`（大小写不敏感）。
- C5/C6/C7/C9：`stdin=null` 非 TTY 子进程，断言退出码与真实输出关键字（`不是交互式终端`、` · `、`binary:`、`Usage: pony `、`unknown argument`、`requires a value`、`Argument Error`、`TUI Error` 禁止、`ponycli <semver>`、`Usage: ponycli `）。
- 未覆盖/外部承担：C8（结构性不变量，靠 review + 冒烟）、C10/C11（Lead Join Barrier 门禁与全量回归）。

## 2. 实际命令与退出码（全部走 lane，`max_jobs_per_lane=8`，禁裸 cargo）

| 命令 | 退出码 | 结果 |
| :--- | :--- | :--- |
| `bash scripts/cargo-lane.sh build -p pony-cli --bin ponycli` | 0 | 重建 `ponycli`（原二进制 mtime 11:02 早于 `main.rs` 13:39，属过期件） |
| `bash scripts/cargo-lane.sh test -p pony-tui --test single_binary_entry --no-run` | 0 | 编译通过（`Finished test profile in 1.26s`，无夹具/编译错误） |
| `bash scripts/cargo-lane.sh test -p pony-tui --test single_binary_entry --no-fail-fast` | **101** | `13 tests: 5 passed; 8 failed; 0 ignored` |
| `bash scripts/cargo-lane.sh test -p pony-cli --test entry_lib_contract --no-fail-fast` | **101** | `1 test: 0 passed; 1 failed; 0 ignored` |

## 3. 红相失败用例摘要（RED = 实现缺失，非编译/夹具错误）

pony-tui（8 failed）：
- `c1_route_args_contract_surface_and_empty_argv_is_tui` / `c1_route_args_is_deterministic_for_repeated_calls` / `c2_cli_first_args_route_to_cli_branch` / `c2_tui_action_first_args_delegate_to_parse_cli_action` / `c2_tui_action_spot_checks_keep_existing_semantics`：`panicked at cli_commands.rs:108: not implemented: route_args 契约空桩`。
- `c4_pony_cli_subcommand_help_renders_pony_usage_and_no_legacy_name`：`["sessions","--help"]` 退出 1（落入 TUI 非 TTY 分支），期望 0 + `Usage: pony `。
- `c7_pony_unknown_flag_uses_cli_parser_and_exits_two`：实际输出 `pony: 未知参数 --bogus`（旧 TUI 文案），缺 `unknown argument` / `Argument Error`。
- `c7_pony_missing_prompt_value_uses_cli_parser_and_exits_two`：实际输出 `pony: 未知参数 -p`（旧 TUI 文案），缺 `requires a value` / `Argument Error`。

pony-cli（1 failed）：
- `c3_entry_run_returns_usage_exit_code_for_unknown_argument`：`panicked at entry.rs:11: not implemented: pony_cli::entry::run 契约空桩`。

## 4. 空桩下已绿用例（预期已绿，非假绿；实现后必须继续绿）

- `c5_pony_no_args_non_tty_enters_tui_path_and_exits_one`（无参 => TUI 是既有行为）；
- `c6_pony_version_prints_two_line_tui_banner_and_exits_zero`、`c6_pony_help_prints_existing_tui_help_and_exits_zero`（既有 TUI 契约）；
- `c4_pony_help_renders_pony_program_name_and_no_legacy_name`（`--help` 按 C2 属 TUI 动作，既有 TUI 帮助本就称 `pony` 且无 `ponycli`）；
- `c9_ponycli_compat_shell_keeps_legacy_version_and_help_contract`（旧契约，红相未改 `main.rs`；且已先用 lane 重建 `ponycli` 防测到过期件）。

## 5. 无假测试声明

零 `#[ignore]`、零 skip、零恒真断言；每条用例均对真实返回值/退出码/输出文本断言；无 `sleep`；子进程 `stdin(Stdio::null())` 确定性非 TTY。`route_args` 的「无副作用」由 `&[String]` 不可变签名在编译期保证，测试以「同输入两次相等」的可测面覆盖。

## 6. 发现与遗留

1. `pony --help` 在 C2 路由为 `TuiAction(Help)`（TUI 帮助），与 C4「含 `Usage: pony`」不同形：C4 对 `--help` 只断言 `含 pony 程序名语义 + 不含 ponycli`，`Usage: pony ...` 断言放在 `sessions/acp/plugin/serve --help`（CLI 渲染面）。
2. `pony --bogus` 的 CLI 错误行 `Argument Error: unknown argument: --bogus` 不含字面 `pony`，故 C7 只断言错误语义 + 不含 `ponycli`/`TUI Error`，不强制含 `pony`。
3. `pony_test_support::ponycli_bin()` 复用 `<target>/<profile>/ponycli`，`cargo test -p pony-tui` **不**重编 `ponycli` bin：Executor 改完 `pony-cli` 源后必须同批重建（`bash scripts/cargo-lane.sh build -p pony-cli --bin ponycli`，或 `-p pony-cli -p pony-tui` / `--workspace` 同跑），否则 C9 测到旧二进制会假绿。
4. C9 版本号用 semver 形态校验（不写死 `CARGO_PKG_VERSION`），避免 `pony-tui`/`pony-cli` 未来单边 bump 造成跨 crate 断测。
