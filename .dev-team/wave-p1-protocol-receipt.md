# P1 Protocol 收据 · 单二进制 `pony` 入口契约冻结

> 角色：Protocol Agent（协议特派员）。职责：只冻结空桩/接口/契约，不写任何业务实现逻辑。
> 契约真值源：`.dev-team/contract-matrix-single-binary-pony.md`（C1/C2/C3）。

## 1. 改动文件清单（严格限于写域）

| 文件 | 改动 |
| :--- | :--- |
| `crates/pony-tui/src/tui/cli_commands.rs` | `CliAction` 补 `#[derive(Debug, Clone, PartialEq, Eq)]`（原仅 `Debug`）；新增 `EntryRoute` 三态枚举（`Tui` / `TuiAction(CliAction)` / `Cli`）+ `pub fn route_args(args: &[String]) -> EntryRoute` 空桩。既有 `parse_cli_action` / `run_main` 逻辑零改动。 |
| `crates/pony-cli/src/entry.rs` | 新建。仅含契约签名 `pub fn run(program_name: &str, args: &[String]) -> i32` 空桩（体为 `unimplemented!(...)`），共 12 行。 |
| `crates/pony-cli/src/lib.rs` | 仅新增 `pub mod entry;`（插入既有 `pub mod` 声明列表，按字母序）。 |

未触碰其他任何文件；未 `git commit`（按分工由 Lead 做物理冻结提交）。

## 2. 编译检查

命令（强制走 lane 包装，禁止裸 cargo）：

```
bash scripts/cargo-lane.sh check -p pony-cli -p pony-tui
```

- 首轮：编译通过，但 `pony-tui` 报 `warning: unused variable: args`（`cli_commands.rs:106`）；另外该轮外层 shell 片段用了 `${PIPESTATUS[0]}`，在 `/bin/sh`（dash）下报 `Bad substitution` 导致外层 exit 2（与 cargo 本身无关）。
- 处置：`route_args` 内补 `let _ = args;`（与 `entry.rs` 的 `let _ = (program_name, args);` 同风格），保持签名参数名逐字不变并消除告警。
- 复跑（最终状态）：**exit 0**，无 warning；日志尾行：
  `Checking pony-cli v0.1.184 ... / Finished dev profile [unoptimized] target(s) in 0.80s`

## 3. NFR 基线校验

```
python3 /home/dm/.agents/skills/dev-team/scripts/dev-nfr-lint.py .dev-team/nfr-baseline.json
```

输出：`[PASS] dev-nfr-lint 校验通过: .dev-team/nfr-baseline.json`
退出码：**0**。`.dev-team/nfr-baseline.json` 未改动（本波不新增外部调用/后台任务/锁面）。

## 4. 空桩纯度说明

- `route_args` 与 `pony_cli::entry::run` 函数体均只有参数丢弃（`let _ = ...;`）+ `unimplemented!(...)`，无任何业务逻辑、常量分支或 IO。
- `dev-stub-lint.py` 为 Python AST 工具，**对 Rust 文件结构性不适用**，故本收据以「编译通过 + 空桩体仅 `unimplemented!`」为纯度证据。
- C3 抽查锚点 `grep -c "process::exit" crates/pony-cli/src/entry.rs` → **0**（文档注释亦刻意不出现该字面量，避免误命中）。
- 契约 C1/C2 的实现（路由矩阵判定）留给 Executor；本提交仅为红相测试可编译的签名骨架。
