# wave-p2 红相验收收据（p2_hint_reanchor）

- 测试文件：`crates/pony-tui/tests/p2_hint_reanchor.rs`（新建）
- 覆盖契约：C-P2-1（`c_p2_1_pony_non_tty_hint_reanchored`）、C-P2-2（`c_p2_2_pony_doctor_non_tty_hint_reanchored`）、C-P2-5（`c_p2_5_legacy_contracts_not_regressed`）
- 隔离夹具：`env!(\"CARGO_BIN_EXE_pony\")`、`stdin(Stdio::null())`、`env_clear` + 最小环境（系统 PATH / HOME / XDG_CONFIG_HOME / XDG_DATA_HOME / PONY_AGENT_DATA_DIR 指向自建唯一临时目录 / TERM=dumb），Drop 时 `remove_dir_all` 清理。

## 实际命令与退出码（红相，实现未改）

1. `bash scripts/cargo-lane.sh build -p pony-cli -p pony-tui` → **exit 0**（编译通过，无夹具编译错误）
2. `bash scripts/cargo-lane.sh test -p pony-tui --test p2_hint_reanchor --no-fail-fast` → **exit 101**
   - `test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out`

## 失败用例摘要（均为文案缺失，非测试夹具错误）

- `c_p2_1_pony_non_tty_hint_reanchored`：FAILED — exit=1 通过，但输出仅 `pony TUI: stdin/stdout 不是交互式终端，TUI 无法启动。…或使用 \`ponycli\`（非交互 CLI 入口）。`，缺 `pony -p` / `pony --help`，且含 `ponycli`。
- `c_p2_2_pony_doctor_non_tty_hint_reanchored`：FAILED — exit=1 通过、`[fail] stdio` 行存在，但该行为 `[fail] stdio: stdin 非交互终端（TUI 需要 TTY；CLI 场景可用 ponycli）`，缺 `pony -p` 且含 `ponycli`。
- `c_p2_5_legacy_contracts_not_regressed`：PASSED — 旧契约（`pony --help` / `ponycli --help` / `pony --bogus`）符合预期绿。

## 无假测试声明

三个用例均为真实子进程执行 + 退出码/合并输出断言，无 `#[ignore]`、无恒真断言、无 sleep 竞态；临时目录 Drop 清理，运行后无 `/tmp/pony-p2-*` 残留。

## 遗留

- 待 executor-p2 落地文案重锚后复跑：预期 3 passed / exit 0（绿相复验由 Lead/回归门禁完成）。
- 未修改其他文件、未 git commit。
