# Agent Note: 单二进制 `pony` 入口（TUI + CLI 归一）与 `ponycli` 兼容壳分期退役

Status: implemented

## Problem

仓库现有两个面向终端用户的二进制入口：`pony`（`crates/pony-tui`，交互 TUI）与 `ponycli`
（`crates/pony-cli`，无头/运维 CLI）。两者同源同一 core 版本线，却各自拥有参数解析、用法文案、
版本横幅与分发路径，带来四类结构性问题：

1. **一次安装/更新覆盖不全**：`pony update` 只原子替换当前可执行文件，`ponycli` 不会随更新同步，
   两入口在同一台机器上可以长期版本漂移（`scripts/install-cli.mjs` 的漂移告警即该症状的补丁）。
2. **分发面重复**：发布矩阵为 `pony` 单独产出 `pony-tui_<ver>_<platform>`，Windows 平台被整体
   登记为「不发布」；若要像 codex/claude 一样让 CLI/TUI 在 Windows 可用，每个入口都要铺一遍制品、
   自更新与安装路径。
3. **用户入口不统一**：新用户需要知道「聊天用 pony、脚本用 ponycli」，非 TTY 错误与帮助文案也把
   用户来回引导；而同类产品（codex / claude）都以单一可执行文件承载无参 TUI + 带参 CLI。
4. **兼容面已固化在自动化中**：`ponycli` 被 CI 审查门禁（`.github/workflows/pr-review.yml`）、
   `scripts/pr-review.mjs`、审计/回放脚本与 27 处测试夹具当固定二进制名调用，直接改名/删除会
   阻断整个审查闭环。

## Decision

收敛为单二进制 `pony`，按 P1~P5 分期落地，先保行为兼容、再退役壳：

1. **入口落点（方案 A）**：`crates/pony-tui` 新增单向依赖 `pony-cli` 库；`pony` bin 仍在
   `pony-tui`，保留两端既有 `CARGO_BIN_EXE_pony` / `CARGO_BIN_EXE_ponycli` 测试与缓存前缀。
2. **路由契约（`pony`）**：`route_args(&[String]) -> EntryRoute` 纯函数决定：
   - 无参数 → TUI（沿用既有 `run_tui`）；
   - 首参数属既有 TUI 动作集合 `{resume, update, --version, -V, --help, -h, --doctor, --demo-ask-user}`
     → `TuiAction(parse_cli_action(args))`，行为/文案/退出码逐字不变；
   - 其余任何非空参数（含无头旗标、运维子命令、位置 prompt）→ `Cli`，委托 `pony_cli::entry::run`。
3. **CLI 库入口**：把 `crates/pony-cli/src/main.rs` 的入口逻辑下沉为
   `pony_cli::entry::run(program_name: &str, args: &[String]) -> i32`（绝不内部 `process::exit`，
   返回退出码）；所有用户可见用法/版本/横幅字符串按 `program_name` 渲染（`"pony"` / `"ponycli"`）。
4. **兼容壳**：`ponycli` 保留为薄 bin（仅保留全局分配器声明 + 调同一入口），输出与旧版逐字节一致，
   不做硬链接/复制（避免 `pony update` 覆盖后两入口漂移）。
5. **可观测性单点**：`pony` 先做路由判定；TUI/TUI 动作路径安装一次 `ObservabilityBootstrap`，
   CLI 委托路径不再先装 TUI bootstrap，交由 CLI 入口的 `install_early_observability` 单点安装。
6. **后续阶段（同批立项、依赖推进）**：P2 文案与测试重锚（非 TTY 提示转向 `pony -p`）；
   P3 发布矩阵纳入 `windows-x86_64` 与 `.exe` 资产命名；P4 `install.sh`/`install.ps1`、README
   一行安装 + Agent 一句话、`pony update` 覆盖全平台（Windows 退出后替换策略）；
   P5 在 P1~P4 验收通过后迁移 CI/审查/测试夹具/审计脚本并删除 `ponycli` 壳。

## Alternatives considered

- **方案 B：`pony-cli` 依赖 `pony-tui` 库，把 `pony` bin 迁到 `pony-cli`**：落选。会把
  ratatui/crossterm 拖进 pr-review 的 `cargo build -p pony-cli --bin ponycli` 路径，拉高审查门禁
  构建成本，并且 `pony-tui` 侧 `CARGO_BIN_EXE_pony` 测试面要整体迁移。
- **新建 `pony-entry` crate 作为 bin 宿主**：落选。需同步改分层注册表、clippy 基线、release.yml
  包名与两套测试夹具；收益只是依赖图更干净，代价大于方案 A。
- **把 `ponycli` 做成 `pony` 的硬链接或安装时复制两份**：落选。`pony update` 同目录 rename
  覆盖会留下旧 inode/旧副本，两入口永久漂移（既有 install-cli 漂移告警的根因）。
- **一步到位删除 `ponycli` 并同批改完所有 CI/脚本/测试**：落选。`pr-review.yml` 与
  `scripts/pr-review.mjs` 以固定名 `ponycli` 缓存并驱动审查门禁，同批切换失败即阻断全仓 PR
  合并；分期「先兼容壳、验后退役」把风险切成可回滚的小步。
- **把运维子命令（serve/acp-server/sessions/...）改名为独立命名空间并隐藏**：本阶段落选。
  先保持 CLI 参数面原样透传，仅把公开入口统一为 `pony`；是否隐藏/归入 `pony admin` 留待
  P2 之后按使用反馈决定，避免引入额外行为变更。

## Consequences

- 用户只需记住 `pony`：无参 TUI、带参 CLI；后续 Windows 制品、一行安装与 `pony update`
  都只面对一个可执行文件，消除双入口漂移。
- `ponycli` 在 P1~P4 期间继续可用且输出不变，CI 与外部脚本零改动；P5 迁移完成后删除。
- 需盯住的回归点：`pony` 与 `ponycli` 的 `--version`/`--help` 两条既有契约在 P1 保持原样
  （P2 再统一文案口径）；`crates/pony-cli/src/main.rs` 现 2972 行贴近 3000 行文件上限，
  入口下沉后须拆模块并过 `npm run size:check`；`pony --bogus` 等未知旗标改走 CLI 解析器后
  退出码仍为 2，但提示文案切换到 CLI usage（属已登记行为变化，由 P1 验收测试锚定）。
- 本决策不产生新的外部网络 IO 或后台任务；`docs/observability.yaml` 四维归属沿用既有
  CLI/TUI 入口声明，P4 新增安装脚本与 Windows 更新面时再行登记。

## P5 执行记录（2026-12-17）

P5（B1797495326833）已执行：`ponycli` 兼容壳删除（`[[bin]] ponycli`/`src/main.rs`），CI 审查、安装、审计、评测与测试夹具迁移到 `pony`，残留引用由 `scripts/ponycli-retirement.spec.mjs` 守门。详见
[退役 ponycli 兼容壳](2026-12-17-retire-ponycli-compat-shell.md)。
