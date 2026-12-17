# Agent Note: 退役 `ponycli` 兼容壳——`pony` 成为唯一可执行入口（P5）

Status: implemented

## Context

单二进制收敛（P1）保留 `ponycli` 作为内部自动化兼容壳：`pony-tui` 依赖 `pony-cli` 库，`ponycli`
是 16 行薄 bin（全局分配器 + `pony_cli::entry::run("ponycli", ...)`）。P2~P4 完成后，兼容壳仍是
第二份可执行产物：CI 审查（`pr-review.yml`）为了不拖入 TUI 依赖单独构建 `ponycli`，测试夹具
`pony_test_support::ponycli_bin()`、`CARGO_BIN_EXE_ponycli`、`install-cli.mjs` 默认双 bin、
审计/评测脚本与协议文案（`ponycli acp --list`）都还挂着旧名。继续保留意味着两条可执行路径与
两套文案持续漂移。P4 验收已通过（绿相 `08879235`，收口 `fe086cbd`），满足 P5 前置。

## Decision

1. **删除壳 bin**：`crates/pony-cli` 删除 `[[bin]] name="ponycli"`、`src/main.rs` 与失去唯一消费者的
   `mimalloc` 依赖，成为纯 lib crate；`pony_cli::entry::run` 保留给 `pony` 单二进制调用。
2. **测试夹具统一 `pony_bin()`**：`pony_test_support::ponycli_bin()` 更名为 `pony_bin()`（优先
   `PONY_BIN` → `target/{debug,release}/pony[.exe]` → 回退 `cargo build -p pony-tui --bin pony`），
   跨 crate 调用与 `CARGO_BIN_EXE_ponycli` 迁移到 `pony`；`pony-cli` 测试文件改名
   （`pony_version_test.rs`/`pony_e2e_regression_test.rs`）并同步期望输出 `Usage: pony`/`pony <ver>`。
3. **兼容壳测试退役**：删除 `single_binary_entry.rs` 的 `c9_ponycli_compat_shell_*`、`p2_hint_reanchor.rs`
   的 `ponycli --help` 兼容段；`program_name.rs` 默认回落 `pony`，删除 `LEGACY_PROGRAM_NAME` 与
   生产零调用的 `render_program_name`。保留「`pony` 可见文本不含 `ponycli`」与 P4 安装脚本
   「不创建 ponycli」负向防回归。
4. **CI 审查迁移**：`scripts/pr-review.mjs` 的解析器/旗标/环境变量改为 `resolvePonyBin` / `--pony-bin` /
   `PONY_BIN`；`.github/workflows/pr-review.yml` job id `ponycli-review` → `pony-review`（同步 needs、
   缓存 `pony-bin`），受信 base 构建 `cargo build -p pony-tui --bin pony` 并校验 `--version`。
5. **安装/构建/审计/评测迁移**：`package.json` `cli:build` 只 `--bin pony`，`cargo:check:release` 改
   `-p pony-tui --lib --bins`；`install-cli.mjs` 默认只装 `["pony"]`；`scripts/audit/*`、`tests/acceptance/wave59/`
   构建/使用 `pony`；`scripts/eval/runner.py` 默认 `pony`。
6. **协议与生成文档**：`crates/pony-protocol/src/tool_contract/schema.rs` 的 ACP agent 说明
   `ponycli acp --list` → `pony acp --list`；`scripts/gen-extension-points.mjs` 同步并重新生成
   `docs/architecture/extension-points.md`（`ext:check` 守门）。
7. **残留引用守门**：新增 `scripts/ponycli-retirement.spec.mjs`（Node 扫描器，支持 `--root` 夹具）+
   L2-AT 对抗套件 `scripts/ponycli-retirement-adversarial.spec.mjs`（20 用例（19 pass / 1 advisory））验证扫描器能抓出
   workflow/package/脚本/Cargo/schema/工作流引用回退与豁免滥用；两者接入 `verify` 与 `ponygo-governance.yml`。
   历史文档（`docs/audit/*`、旧 ADR、`docs/architecture/ponycli-composable-*`、`.meta`）保留原始字样不改。

## Alternatives considered

- **保留 `ponycli` 作为永久内部命令**：落选。两个 bin 带来两套构建、测试夹具与文案持续漂移；用户交付面
  只需要 `pony`。
- **硬链接/复制 `pony` 为 `ponycli`**：落选（P1 已否决）。`pony update` 替换其一后两入口版本永久分裂。
- **CI 审查继续单独构建 `--bin ponycli`（不迁 `pr-review`）**：落选。兼容壳退役后无此 bin；审查改用
  `pony` 单二进制，接受首次/缓存未命中时构建包含 TUI 依赖的代价（缓存 key 更名后首跑冷缓存）。
- **在 `pr-review.yml` 保留旧 job id 以规避必需检查变化**：落选。job id 仅在该 workflow 内部被
  `needs` 引用，`name: Pony Agent Review` 检查显示名保持不变，外部规则集视角不变。
- **一次性全局替换删除所有 `ponycli` 字样（含历史文档/负向断言）**：落选。历史决策与安装防回归
  负向断言需要保留字面量；改为精确豁免清单 + 活跃面扫描。

## Consequences

- 仓库只产出 `pony` 一个可执行文件（`cargo metadata` 无 `ponycli` bin）；`pony` 无参数 TUI、带参数/子命令 CLI。
- `pr-review.yml` 受信 base 构建面从 `pony-cli` 扩大到 `pony-tui`（含 TUI 依赖），缓存更名后首跑冷缓存，
  审查 job 首次耗时可能上升；后续如需可加缓存预热，不阻塞交付。
- 测试夹具统一 `pony_bin()`，`PONY_BIN` 环境变量可覆盖定位；`pony-cli` crate 测试需要 `pony` 已构建
  （助手回退自动构建）。
- 纪律事故记录：P5 红相阶段派生的 Test Agent 越权修改业务文件并自行 commit，Lead 已中断并将其实现
  回滚到冻结红相测试，由独立 Executor 重新实现与验证（越权候选补丁仅作参考并逐项核对）。
- 已知限制：`pr-review` job 重命名与构建变更未在真实 PR 上跑过（无 PR 事件），以 YAML 解析、
  `pr-review.spec.mjs`、actions-policy 自检为本地证据，合并后首个 PR 需人工确认审查 job 正常。
