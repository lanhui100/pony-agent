# wave-p4 Test Agent 红相收据（f9058837 · branch refactor/single-binary-pony）

- 日期：2026-12-17；测试文件：
  - `scripts/install-script.spec.sh`（bash，T1–T10）
  - `crates/pony-agent-core/tests/updater_replace_suite.rs`（10 个用例）
  - `crates/pony-tui/tests/p4_update_help_contract.rs`（1 个用例）
  - `crates/pony-tui/tests/p4_install_docs_contract.rs`（4 个用例）

## 红相命令与实际退出码

| 命令 | 退出码 | 结果摘要 |
| :--- | :--- | :--- |
| `bash scripts/install-script.spec.sh` | **1** | 2 PASS / 27 FAIL：`scripts/install.sh` 缺失（T1/T2/T3/T4/T5/T6/T7/T10 失败，exit 127）、`scripts/install.ps1` 缺失（T8 失败）、`package.json` 未登记 `install-script:selftest` 且 `verify` 未接线（T9 失败）；仅既有 ps1 portability 门禁两项 PASS |
| `bash scripts/cargo-lane.sh test -p pony-agent-core --test updater_replace_suite --no-fail-fast` | **101** | 编译通过；10 用例 1 passed / 9 failed：7 个触发空桩 `unimplemented!` panic（`install_via_two_step_rename` / `rollback_install_from_backup` / `cleanup_stale_update_files`），2 个为断言失败（`UnsupportedPlatform::user_message` 仍含「Windows 请改用桌面端安装包」、`updater.rs` 仍含「自更新仅在 Linux/macOS 支持」）；`install_atomically` 既有行为 1 个通过 |
| `bash scripts/cargo-lane.sh test -p pony-tui --test p4_update_help_contract --no-fail-fast` | **101** | 编译通过；1 failed：`pony update --help` 输出缺少 `linux-aarch64`/`windows-x86_64`/`SmartScreen`，仍显示「当前仅发布 linux-x86_64…桌面端安装包」旧文案 |
| `bash scripts/cargo-lane.sh test -p pony-tui --test p4_install_docs_contract --no-fail-fast` | **101** | 编译通过；4 failed：README 缺「安装 pony」标题/精确两行安装命令/Linux 一行标题，且 `scripts/install.sh`、`scripts/install.ps1` 不存在 |

## 夹具自检（排除夹具自身错误）

- `bash -n scripts/install-script.spec.sh` → `SYNTAX_OK`；夹具实际运行到断言阶段，失败均明确指向缺失脚本/旧文案/未接线，而非语法或临时目录构造错误。
- `grep -En '[0-9a-fA-F]{64}'` 四个测试文件 → 无字面量 64 位 hex（sha256 运行时计算）。
- 新增测试文件经 `node scripts/check-file-size.mjs --root crates/pony-agent-core/tests --root crates/pony-tui/tests` 检查：输出 7 条均为既有其它测试文件违规，本波新增文件无超限项。

## 说明

- 红相符合预期：失败根因 = 实现（updater 三函数/空桩）/ 文案（update help、UnsupportedPlatform）/ 文件（install.sh、install.ps1、README 安装段、package.json 接线）尚未落盘。
- 未修改业务代码/契约/其它文件，未 git commit。
