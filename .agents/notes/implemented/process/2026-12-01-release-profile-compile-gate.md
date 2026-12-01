# Agent Note: release 面编译门——CI 用 release 口径独立编译一次 CLI 面

Status: implemented

## Problem

2026-12-01 本地按 `npm run cli:build` 装机时发现：`main`（`b5eb901f`，#147）的 `crates/pony-tui`
**release 目标编译失败**，而 CI 全绿。

破窗形状是 `cfg` 门控与再导出不同步：`runtime_bridge/bootstrap.rs` 的
`audit_ask_bootstrap_enabled` 保留 `#[cfg(debug_assertions)]`，拆分时 `runtime_bridge/mod.rs` 的
`pub use` 漏了同款门控，而 `tui.rs` 又用 `pub use self::runtime_bridge::*` 通配外抛。

```
error[E0432]: unresolved import `self::bootstrap::audit_ask_bootstrap_enabled`
note: found an item that was configured out  --> bootstrap.rs:112 #[cfg(debug_assertions)]
```

后果不是「少一个功能」而是**装不出新二进制**：`pony` / `ponycli` 的发布与本地安装都走 release
构建，破窗期间 `npm run cli:build` 100% 失败（PR #148 修复）。

根因在门禁面的口径而非代码：CI 的 Rust 编译检查只有 debug 口径——
`verify` 的 `npm run cargo:check:shared` 与 `core-platform-check` 的 `cargo check` 都不带
`--release`，`cfg(debug_assertions)` 在 debug 下恒真，这条路径**结构上不可能被发现**。release
口径此前只存在于 `release.yml`（发版时才跑，且要等 tag），PR 阶段零执行点。

由此产生的判断错误值得记录：debug 绿 ≠ 能发版。凡是「只在 `--release` / 只在 `cfg(not(...))`
分支里成立」的代码，此前没有任何 PR 期机械看守点。

## Decision

1. **新增独立 CI job `release-check`**（`.github/workflows/ci.yml`，`runs-on: ubuntu-latest`，
   `needs: changes`，`if: needs.changes.outputs.needs_rust == 'true'`），只做一件事：
   release 口径编译一次**可发布面**。

   ```
   RUSTFLAGS=-D warnings node scripts/invoke-rust-target.mjs release check \
     --release --locked -p pony-tui -p pony-cli --lib --bins
   ```

   三点口径理由：
   - `-D warnings` 与 `release.yml` 的 `build-cli` 逐字对齐（同一 `RUSTFLAGS`），否则「发版时
     warning 变 error」仍然是发版才炸；
   - `--locked` 同上（锁文件漂移在 PR 期暴露，而不是 tag 后）；
   - `--lib --bins` 覆盖库与两个可执行入口——破窗本身就在 lib 的 `pub use`，而报错现场在 bin。

2. **范围只取 CLI 面（`pony-tui` + `pony-cli`），不取 `--workspace`**。测得全 workspace
   `--release --lib` 冷编是 CLI 面的 2 倍（4m59s vs 2m36s，4 核口径），而 `src-tauri` 的 release
   面已由 `release.yml` 的 `build-and-release` 覆盖、且它不进用户安装链路。选「装不出来的那一段」
   而不是「全都要」。

3. **独立 job 而不是塞进 `verify`**：`verify` 在 `windows-latest`、串行 12–32min，追加一步会把
   release 编译串到关键路径上；独立 ubuntu job 与 `verify` 并行，**墙钟增量为 0**（实测
   PR #148 的 `verify` 12m14s，本 job 冷编远低于它）。代价是每 PR 多烧约 1 runner 分钟
   （`needs_rust` 门已挡住纯文档/账本 PR）。

   并把 `release-check` 加入 main 的 `required_status_checks`（与 `verify` / `governance` 并列）：
   门禁若不是必过，等于「红了也能合」。**`if` 必须挂在步骤上而不是 job 上**——job 级 `if` 会让
   纯文档 PR 上该检查整体消失，必过语义随之落空（这正是 `verify` 采用「job 恒在、步骤按
   `needs_rust` 跳过」的原因，ADR `2026-11-20-ci-scope-split`）。跳过时本 job 只跑
   checkout + setup-node，约 10s。

4. **不进 `npm run verify`**：`verify` 是本机全量自检，加一条 2m36s 的 release 编译会让日常自检
   翻倍；本门禁的合入口是 CI。本机需要时用新增入口 `npm run cargo:check:release`（单点实现，
   与 CI step 同一条命令，不复制口径）。

5. **可复现的成本与判定收据**（2026-12-01，本机 16 核用 `taskset -c 0-3` 模拟 GitHub 4 核
   ubuntu runner，空的独立 target 目录）：

   | 场景 | workspace `--release --lib` | CLI 面（tui+cli, lib+bins） |
   |---|---|---|
   | 冷缓存（首跑 / 依赖变更） | 4m59s | **2m36s** |
   | 热缓存 · 只改 `pony-tui` | — | **3.4s** |
   | 热缓存 · 改 `pony-agent-core` | — | **11.5s** |

   缓存槽位沿用 `target`（`release` slot），由 `Swatinem/rust-cache` 以
   `prefix-key: v0-rust-release-check` 单独缓存，不与 `target-check` 的 debug 缓存互染
   （release 产物实测 345MB，远低于 `artifacts-budget.json` 的 `target` 64G 预算）。

   负样本收据（本门禁存在的证明，已实测）：把 PR #148 的那行 `#[cfg(debug_assertions)]`
   重新删掉后执行本命令 → `error[E0432] … exit=101`；恢复后 → `exit=0`。

## Alternatives considered

- **方案 A（采纳）：独立 ubuntu job + release 口径 `cargo check`（限 CLI 面）**。墙钟零增量，
  口径与发版构建逐字对齐，负样本可复现；范围按「用户装不装得上」而不是「仓库里有什么」划线。
- **方案 B：把 release 编译追加进 `verify`（Windows）**。落选：`verify` 已是 12–32min 的关键
  路径，Windows 上 release 编译比 Linux 更慢且需要 Windows 侧的 release 缓存槽位；同样的信号
  串行化后变成每 PR 的硬等待。
- **方案 C：`cargo check --release --workspace --lib`（全仓）**。落选：4m59s 是 CLI 面的近 2 倍，
  多出来的主要是 `src-tauri`（已在 `release.yml` 的 `build-and-release` 有执行点）；用 2 倍成本
  看守一段已有着落的编译面不划算。若将来 Tauri 侧也出现「debug 绿、release 红」的破窗，再按同款
  口径扩到 `-p pony-agent`，不需要推翻本决策。
- **方案 D：改用 `cargo build --release` 而不是 `cargo check`**。落选：本门禁要的是「能不能编过」
  这个二值信号，`check` 不做 codegen/链接，成本约为 `build` 的一半；链接期问题已有 `release.yml`
  与本地 `cli:build` 兜底，重复付出全量链接成本买不到新增覆盖面。
- **方案 E：加一条静态脚本 grep `cfg(debug_assertions)` 与 `pub use` 的配对关系**。落选：此类
  跨文件语义配对没有可靠的文本判据（通配再导出、宏展开、`cfg_attr` 组合都能绕过），误报/漏报
  双向都不可控；编译器本身就是这条判据的唯一权威，直接让它跑 release 目标最省。

## Consequences

- PR 期新增一条机械承诺：**任何让 release 目标编不过的改动在 PR 上就红**，不再等到 tag 或本地
  装机才发现。破窗类别（`cfg(debug_assertions)` / `cfg(feature)` 门控与再导出、import、`pub use`
  不同步）从此有执行点。
- 新增门禁命令入口 `npm run cargo:check:release`（`package.json`），CI step 与本机命令同源，
  不复制参数口径。
- `AGENTS.md` §3 门禁速查同步登记该入口与本 job 的成本/位置，避免「门禁存在但没人知道在哪跑」。
- 已知边界（诚实条款）：本 job 在 `ubuntu-latest` 单平台跑，不看 Windows / macOS 的 release
  目标；`cfg(windows)` 专属分支的 release 破窗仍只由 `release.yml` 覆盖。这是「零墙钟增量」换来
  的显式取舍，不是遗漏——扩到平台矩阵会把本 job 变成第二个 `verify`。
- 机器门禁：`.github/workflows/ci.yml` 的 `release-check` job；本机复现
  `npm run cargo:check:release`（正/负样本收据见 Decision 5）。
