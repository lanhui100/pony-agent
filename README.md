# Pony Agent

这是一个以 `Pony Agent` 为名的新项目根目录，内置 `Tauri + Rust` 智能体重构骨架，并保留 `hermes/` 作为参考实现。

## 目标

- 保留现有 Python Hermes 作为参考实现
- 用 Rust 重写智能体核心运行时
- 用 Tauri 提供桌面端壳层与前端桥接
- 参考 LangChain / LangGraph 的编排思路，以及 Claude 类产品的交互体验

## 目录

- `src/`：前端界面
- `src-tauri/`：Tauri 配置与 Rust 核心

## 安装 pony

单二进制 `pony`：不带参数进入交互 TUI，带参数/子命令进入 CLI（无头模式等）；本安装方式**不会**创建 `ponycli`（旧版仓库内部兼容名，已于 P5 退役）。以下 `main` 分支链接在变更合入主干后生效。

### Linux 一行安装

（安装到 `~/.local/bin/pony`；可用 `PONY_INSTALL_DIR` 覆盖目录）：

```bash
curl -fsSL https://raw.githubusercontent.com/lanhui100/pony-agent/main/scripts/install.sh | bash
```

### Windows 安装

（PowerShell，安装到 `%LOCALAPPDATA%\Programs\pony\pony.exe` 并写入用户 PATH；可用 `PONY_INSTALL_DIR` 覆盖目录）：

```powershell
irm https://raw.githubusercontent.com/lanhui100/pony-agent/main/scripts/install.ps1 | iex
```

macOS CLI 制品当前暂未发布（运行安装脚本会 fail-closed 提示）。

**给 Agent 的一句话安装**（可直接复制给编码 Agent）：

```text
请安装 pony CLI（单二进制，无参数进入 TUI、带参数走 CLI）：Linux 执行 `curl -fsSL https://raw.githubusercontent.com/lanhui100/pony-agent/main/scripts/install.sh | bash`；Windows PowerShell 执行 `irm https://raw.githubusercontent.com/lanhui100/pony-agent/main/scripts/install.ps1 | iex`。安装完成后运行 `pony --version` 验证。
```

- 验证与升级：`pony --version`、`pony --help`、`pony update`（Windows 自更新替换运行中的 `pony.exe`，旧文件由下一次 `pony update` 按 45 分钟陈旧阈值清理；升级后首次启动可能出现 SmartScreen 提示）。
- 若安装目录还不在 PATH：Linux 执行 `export PATH="$HOME/.local/bin:$PATH"`（并写入 shell rc）；Windows 重新打开终端即可（安装脚本已写入用户 PATH 并同步当前会话）。
- Windows 未签名提示：当前 `pony.exe` 未做代码签名，首次运行会出现 SmartScreen 提示，选择「更多信息 → 仍要运行」；安装脚本不会创建 `ponycli`。
- 本仓开发（桌面端 / 前端）安装步骤见下方「安装建议」。

## 开发前提

根据 Tauri v2 官方文档，Windows 开发至少需要：

- Rust / rustup（MSVC toolchain）
- Microsoft C++ Build Tools
- WebView2 Runtime

参考文档：

- [Tauri Create Project](https://v2.tauri.app/start/create-project/)
- [Tauri Prerequisites](https://v2.tauri.app/start/prerequisites/)

当前仓库已经在本机完成过 `cargo test` 与前端单测验证，但新环境仍需先确认以下依赖齐全。

## 安装建议

先安装 Rust 和 Tauri 前置依赖，再在本目录执行：

```powershell
npm install
npm run tauri dev
```

## 当前实现进度提示

当前项目已经完成 `turn lifecycle / recovery / hooks / session control` 这一批主线收口，尤其是：

- `PA-042`：history-control audit surface 与 summary-first explainability
- `PA-043`：run-control audit surface 与 summary-first explainability

如果要快速理解这批实现，建议优先阅读：

- [Session Control Plane 与 Audit Surface 架构基线](docs/architecture/session-control-plane-and-audit-surface.md)
- [PA-042 canonical spec](openspec/specs/session-control-audit-surface-and-history-evidence-summary/spec.md)
- [PA-043 canonical spec](openspec/specs/run-control-audit-surface-and-summary-first-explainability/spec.md)

## Rust 构建缓存约定

为避免 Windows 下 Rust/Tauri 编译缓存膨胀，不要再手工创建 `src-tauri/target-codex-*` 这类一次性目录。

统一使用项目内的固定缓存槽位：

```powershell
npm run cargo:check:shared
npm run cargo:test:shared
npm run cargo:test:exact -- --lib some_test_name -- --exact
npm run cargo:test:exact:b -- --lib some_other_test -- --exact
```

约定说明：

- `cargo:check:shared` 复用 `target-check`
- `cargo:test:shared` 复用 `target-test`
- `cargo:test:exact` / `:b` / `:c` 分别复用 `target-test-exact-a/b/c`
- 做完大轮验证后，可执行 `npm run clean:tauri:light`
- 如果磁盘再次吃紧，可执行 `npm run clean:tauri:deep`

## Git 对象库维护

如果 `.git` 目录异常膨胀，通常不是正常提交历史变大，而是临时构建产物或超大文件曾被 `git add` 进对象库，后来虽然撤回了工作区变更，但 Git 垃圾对象仍然留在 `.git/objects/`。

日常建议：

- 不要手工 `git add` `src-tauri/target*`、`target*`、`.tmp/`、`.codex-logs/`、`tmp-*.png`、`tmp-*.log`
- 先用 `npm run git:diagnose:objects` 看 loose objects 和 pack 体积
- 常规维护可执行 `npm run git:gc`
- 若确认只是历史遗留垃圾对象导致膨胀，可执行 `npm run git:gc:deep`
