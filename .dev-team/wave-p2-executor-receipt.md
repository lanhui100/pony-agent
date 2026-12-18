# wave-p2 执行收据（Executor · P2 文案重锚）

- 契约：`.dev-team/contract-matrix-wave-p2-pony-hint-reanchor.md`（C-P2-1..C-P2-6）
- 改动文件（仅写域内 4 个，未 commit/push）：
  - `crates/pony-tui/src/tui/runtime_bridge/bootstrap.rs`（1 行字符串）
  - `crates/pony-tui/src/tui/cli_commands.rs`（1 行字符串）
  - `tools/tui-audit/checks.py`（`check_non_tty` 的 `non_tty.tty_hint` 谓词 + 描述 + 证据取样）
  - `.dev-team/wave-p2-executor-receipt.md`（本文件）
- 未改：`p2_hint_reanchor.rs`、`bootstrap.rs:496`（`run_tui_demo_ask`）、其余业务文件、测试/账本。

## 契约落点

- **C-P2-1** `bootstrap.rs:307`：保留 `pony TUI: stdin/stdout 不是交互式终端，TUI 无法启动。` 与 `std::process::exit(1)`；后半句改为 `请在真实终端中运行 \`pony\`，或使用 \`pony -p "<提示>"\` 进行非交互调用（\`pony --help\` 查看 CLI 用法）。`（含 `pony -p` / `pony --help`，不含 `ponycli`）。
- **C-P2-2** `cli_commands.rs:197`：`[fail] stdio: stdin 非交互终端（TUI 需要 TTY；请用 \`pony -p "<提示>"\` 非交互调用，\`pony --help\` 查看 CLI 用法）`；其余 doctor 检查项与 `i32::from(fail != 0)` 未动。
- **C-P2-3** `grep -nE '"[^"]*ponycli' crates/pony-tui/src/tui/runtime_bridge/bootstrap.rs crates/pony-tui/src/tui/cli_commands.rs` → 0 命中（exit 1）；`bootstrap.rs:31` 注释保留未动（注释允许）。
- **C-P2-4** `checks.py:2123-2139`：`non_tty.tty_hint` 描述改为 `diagnostic points the user at a real terminal / \`pony -p\` or \`pony --help\``；谓词 `("pony -p" in out) or ("pony --help" in out) or ("真实终端" in out)`；证据行取样改为先扫 `pony -p`/`pony --help`，再以 `真实终端` 兜底。`check_non_tty` 内 `ponycli` 命中 0（awk 段 grep exit 1）。
- **C-P2-5/C-P2-6**：既有兼容壳与门禁全绿（见下）。

## 实际命令与退出码（全部真实执行）

| 命令 | 退出码 | 结果 |
| :--- | :--- | :--- |
| `bash scripts/cargo-lane.sh build -p pony-cli -p pony-tui` | 0 | `Finished dev profile in 3.70s` |
| `bash scripts/cargo-lane.sh test -p pony-tui --test p2_hint_reanchor --no-fail-fast` | 0 | `3 passed; 0 failed; 0 ignored` |
| `bash scripts/cargo-lane.sh test -p pony-tui --test single_binary_entry --no-fail-fast` | 0 | `13 passed; 0 failed; 0 ignored` |
| `bash scripts/cargo-lane.sh test -p pony-tui --test single_binary_entry_adversarial --no-fail-fast` | 0 | `8 passed; 0 failed; 0 ignored` |
| `bash scripts/cargo-lane.sh test -p pony-cli --test entry_lib_contract --no-fail-fast` | 0 | `1 passed; 0 failed; 0 ignored` |
| `node scripts/invoke-rust-target.mjs test nextest run --profile ci -p pony-cli -p pony-tui --no-fail-fast` | 0 | `Summary [18.857s] 1081 tests run: 1081 passed, 0 skipped`（相对 1078 +3） |
| `npm run size:check` | 0 | `0 new violation(s) / 54 over limit / 54 grandfathered` |
| `node scripts/check-crate-layering.mjs` | 0 | `[crate-layering] PASS（11 成员，0 新增跨层违规）` |
| `node scripts/check-bin-test-imports.mjs` | 0 | `[PASS] bin-as-module 棘轮门禁通过：0 文件/0 处` |
| `npm run rust:lint` | 0 | `实测 2945 / 基线 2945 新增/恶化 0` |
| `npm run cargo:check:release` | 0 | `Finished release profile in 4.26s` |

## Python 冒烟（`check_non_tty`，临时脚本 `/tmp/p2_smoke.py`，已删）

调用方式：`importlib` 加载 `tools/tui-audit/checks.py`，临时目录写 `meta.json`/`extra.json`/`non_tty.txt` 构造 `Ctx` + `Checks`，跑 `checks.check_non_tty(c, ctx)` 取 `non_tty.tty_hint`（exit 0，输出 `SMOKE_PASS`）：

- 旧输出含 `真实终端` + `ponycli`：`tty_hint_ok=true`（兼容旧存档输出），证据取真实终端行。
- 新输出（`pony -p` / `pony --help` + `真实终端`）：`tty_hint_ok=true`，证据优先取新引导行。
- 仅 `ponycli`、不含 `真实终端`/新关键字：`tty_hint_ok=false`（旧必要条件不再生效）。
- 仅 `pony -p`（无 `真实终端`）：`tty_hint_ok=true`。

## 偏差与备注

- 无代码偏差。首次四条测试命令用 `sh` 的 `PIPESTATUS` 写法触发 `Bad substitution`（exit 2，测试本身已 ok），随后改用 `bash -o pipefail` 复跑取得上表真实退出码；未改测试/基线。
- 未执行 `git commit` / `git push`。
