# P1 · L2-AT 对抗破坏收据（single-binary-pony）

- 角色：L2-AT 对抗破坏测试者（只写 `crates/pony-tui/tests/single_binary_entry_adversarial.rs` + 本收据）
- 契约锚点：`.dev-team/contract-matrix-single-binary-pony.md` C1/C2/C4/C5/C7（空桩阶段，`route_args` 为 `unimplemented!`）
- 降级声明：`[L2-AT DEGRADED: 无新增IO面]` P1 仅入口参数路由/启动分发重组，无新增 HTTP/线程/lock 面，标准 L2-AT 的「超时/延迟/竞态注入」不适用，未伪造。

## 用例清单（8 个 `#[test]`，3 类确定性对抗）

1. 畸形/极端 argv 穿透（`route_args` 确定返回、不 panic、首参数分类）
   - `adv_route_extreme_length_and_unicode_argv_are_cli`：8KiB `a`/`--a×8192`、emoji、CJK、控制字符（NUL/BEL/ESC/BS/DEL）、BOM 前缀、全角空格、`resume\0`、4096 个反斜杠 → 全 `Cli`
   - `adv_route_flag_shapes_equals_spaces_and_duplicates_are_cli`：`--output-format=jsonl` / `= jsonl` / 含空格 / 重复旗标 `["-p","a","-p","b"]` / `["--"]` 后接位置参数 / `-p=` / `-pa`
   - `adv_route_empty_and_dash_only_argv_classification`：`[]`→`Tui`；`[""]` / `["--"]` / `["-"]` / `["--","resume"]` / `["--","--version"]` → `Cli`
2. 子命令伪装/边界混淆（首参数精确匹配集合，其余 `Cli`；TUI 动作按不变量断言）
   - `adv_route_subcommand_lookalikes_are_cli`：`["updatee"]` / `["sessions","--help"]` / `["acp"]` / `["acp","--list"]` / `["init"]` / `["update "]` / `["--doctorx"]` 等 → `Cli`
   - `adv_route_tui_action_heads_follow_parse_cli_action_invariant`：`["update"]`、`["update","--bogus"]`、`["resume","-x"]`、`["resume","--","id"]`、`["--version","extra"]`、`["--help","--doctor"]`、重复旗标 → `route_args(args) == EntryRoute::TuiAction(parse_cli_action(args))`
   - `adv_route_head_classification_is_case_sensitive`：`["UPDATE"]` / `["--VERSION"]` / `["Resume"]` / `["-v"]` → `Cli`
3. 进程级安全边界（`env!("CARGO_BIN_EXE_pony")`，stdin=null 非 TTY，`env_clear` + 临时 HOME/XDG，无凭据 → 不触网；30s 轮询预算防 hang）
   - `adv_process_cli_routed_malformed_args_exit_2_without_tui_error`：`["--bogus"]`、`["-p"]`、`["--output-format"]`、`["--output-format","bogus-fmt"]`、4KiB `--aaa…` → exit 2、stderr 含 `Argument Error` + CLI 语义关键字、不含 `TUI Error`、stdout 不含 TUI 用法
   - `adv_process_positional_arg_never_enters_tui_path`：`["hello"]` → 不 hang、exit ∈ 0..=7、输出不含 `TUI Error`/`TUI 无法启动`/TUI 用法/`ponycli`

## 红相执行记录

- 实际命令：`bash scripts/cargo-lane.sh test -p pony-tui --test single_binary_entry_adversarial --no-fail-fast`
- 退出码：**101**（lane 包装，无裸 cargo；日志落 `/tmp` 已清理）
- 结果摘要：`test result: FAILED. 0 passed; 8 failed; 0 ignored; 0 filtered out; finished in 0.08s`
- 失败用例（8/8，全部预期红）：
  - 6 个路由矩阵用例：`panicked at crates/pony-tui/src/tui/cli_commands.rs:108:5: not implemented: route_args 契约空桩：由 Executor 按契约矩阵 C2 实现`
  - `adv_process_cli_routed_malformed_args_exit_2_without_tui_error`：panic 于 C7 断言 —— stderr 实为 TUI 文案 `pony: 未知参数 --bogus\n用法: pony [--version | …`，缺 CLI `Argument Error` 语义
  - `adv_process_positional_arg_never_enters_tui_path`：当前 `["hello"]` 仍进 TUI（stderr `pony TUI: stdin/stdout 不是交互式终端，TUI 无法启动。…使用 ponycli…`），撞 C2/C7（进 TUI）与 C4（可见文案出现 `ponycli`）
- 格式：`rustfmt --edition 2021 --check crates/pony-tui/tests/single_binary_entry_adversarial.rs` → exit 0
- 写域：仅新建本测试文件与本收据；未改业务代码/其他测试，未 git commit，临时日志已删除。
