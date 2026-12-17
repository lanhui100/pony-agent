# 契约矩阵：wave-p2 · TUI 非 TTY / doctor 文案重锚（B1797495326495 · v1）

> 真值源：本文件 + `.dev-team/state.json`。A 级依据：仅文案重锚 + 审计谓词同步（3 个文件 + 新增验收测试），
> 不新增公开接口/网络 IO/后台任务/锁/序列化格式；保留 P1 契约 C4/C5/C6/C7/C9 全部行为。
> 前置：P1 `B1797495316281` 已闭环（绿相 39cb7222，平台基线 e5000bf2，Join 收据 `.dev-team/review-join-p1.json`）。

## 1. 契约条目

| ID | 契约 | 验收方式 | 证据锚点 |
| :--- | :--- | :--- | :--- |
| **C-P2-1** | `pony` 无参非 TTY（stdin/stdout 非终端）启动提示：保留可识别诊断关键字 `不是交互式终端` 与 `TUI 无法启动`；引导改为 `pony -p "<提示>"` 非交互调用（并提示 `pony --help` 查看 CLI 用法）；提示中**不得**出现 `ponycli`（大小写不敏感）；退出码保持 1 | 子进程测试 `crates/pony-tui/tests/p2_hint_reanchor.rs`（stdin=/dev/null 启动 `env!("CARGO_BIN_EXE_pony")` 无参） | `crates/pony-tui/src/tui/runtime_bridge/bootstrap.rs:305-310` |
| **C-P2-2** | `pony --doctor` 在 stdin 非 TTY 时输出 `[fail] stdio: ...` 行：不得含 `ponycli`；改为引导 `pony -p "<提示>"`（并提示 `pony --help`）；退出码非 0 语义不变（`fail != 0 ⇒ 1`），其余 doctor 检查项与输出不变 | 子进程测试 `p2_hint_reanchor.rs`（`pony --doctor`，stdin=/dev/null，隔离 HOME/XDG/PONY_AGENT_DATA_DIR）：断言 `[fail] stdio` 行存在、无 `ponycli`、含 `pony -p`、exit 1 | `crates/pony-tui/src/tui/cli_commands.rs:186-199,300-303` |
| **C-P2-3** | TUI 侧用户可见文案不再引导 `ponycli`：`crates/pony-tui/src/tui/runtime_bridge/bootstrap.rs` 与 `crates/pony-tui/src/tui/cli_commands.rs` 中字符串字面量不再含 `ponycli`（注释允许，如 bootstrap.rs:31 的共用链说明） | `grep -nE '"[^"]*ponycli' crates/pony-tui/src/tui/runtime_bridge/bootstrap.rs crates/pony-tui/src/tui/cli_commands.rs` 命中 0 | 两文件 |
| **C-P2-4** | `tools/tui-audit/checks.py::check_non_tty` 的 `non_tty.tty_hint` 断言不再以 `ponycli` 为必要条件，改判新引导（`pony -p` 或 `pony --help` 或 `真实终端`），描述文字同步 | `grep -n "ponycli" tools/tui-audit/checks.py` 在 `check_non_tty` 区域命中 0；Lead 用 Python 冒烟调用 `check_non_tty` 断言新/旧输出判定 | `tools/tui-audit/checks.py:2118-2128` |
| **C-P2-5** | 兼容壳旧契约与 P1 行为不回退：`ponycli --help` 输出仍含 `Usage: ponycli`；`pony --help` 仍含 `--doctor`/`resume` 且不含 `ponycli`；`pony --bogus` 仍走 CLI exit 2；既有 P1 验收（C1–C47/C9）保持全绿 | `p2_hint_reanchor.rs` 相关断言 + 既有 `single_binary_entry` / `single_binary_entry_adversarial` / `entry_lib_contract` 全绿 | `crates/pony-tui/tests/single_binary_entry.rs`、`crates/pony-cli/tests/entry_lib_contract.rs` |
| **C-P2-6** | 工程门禁不退化：`npm run size:check`、`node scripts/check-crate-layering.mjs`、`node scripts/check-bin-test-imports.mjs`、`npm run rust:lint`（linux 分册，无新增/恶化）、`npm run cargo:check:release` 全部 exit 0；nextest `-p pony-cli -p pony-tui` 相对 P1 基线 1078 无新增失败 | Lead Join Barrier 收据 | `package.json`、`scripts/file-size-baseline.json`、`scripts/clippy-baseline-workspace.json` |

## 2. 写域（并发安全）

- **Test Agent（test-agent-p2）写**：`crates/pony-tui/tests/p2_hint_reanchor.rs`、`.dev-team/wave-p2-test-red-receipt.md`
- **Executor（executor-p2）写**：`crates/pony-tui/src/tui/runtime_bridge/bootstrap.rs`、`crates/pony-tui/src/tui/cli_commands.rs`、`tools/tui-audit/checks.py`、`.dev-team/wave-p2-executor-receipt.md`
- Lead 写：本契约、`.dev-team/state.json`、审查/收口收据；**禁止**改测试文件与业务代码。

## 3. 基线

- 回归基线（P1 收口态 `65bd8869`）：`nextest run --profile ci -p pony-cli -p pony-tui` = **1078 passed / 0 failed / exit 0**（见 `.dev-team/state.json.waves["wave-p1"].join_barrier`）；P2 验收后同命令应为 1078 + 新增 P2 用例数，且无新增失败。

## 4. NFR / 可观测性

- 不新增外部网络 IO/后台任务/锁/LLM 调用/UI 交互面（仅文案与审计谓词）。`docs/observability.yaml` 不改；收口跑 `audit-diff.sh --base <base>` 与 `check-declaration.sh`，WARN 必须列明。`nfr-baseline.json` 不变。
