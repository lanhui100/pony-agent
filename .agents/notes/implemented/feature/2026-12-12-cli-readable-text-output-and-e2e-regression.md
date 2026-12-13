# Agent Note: ponycli text 模式人类可读排版、默认日志静默与 E2E 回归沉淀

Status: implemented

## Problem

`ponycli` 在默认 `text` 模式下存在三类体验与回归保障缺口：

1. **屏幕输出难以阅读**：启动横幅与会话行冗长，`turn:tool` 事件把原始 `Debug` 序列化和 JSON 参数直接倾倒在单行中，多行工具结果无缩进、无折叠且缺少空行分隔，导致终端满屏字符堆积。
2. **内部 JSON 诊断日志刷屏**：`otel::log` 默认同时写控制台与文件，导致人类交互模式下正文与结构化 JSON 诊断日志混杂在同一屏幕上。
3. **CLI 回归面未沉淀为离线测试**：`sessions`/`config` 维护子命令、`plugin`/`acp`/`serve`/`node` 宿主子命令、Wave-59 无头 `jsonl` 纯 stdout 与退出码契约此前缺少集中的端到端回归套件。

## Decision

在不破坏 Wave-59 无头契约（`jsonl`/`sse` 纯 stdout、退出码 `0..7`、`--result-json` 原子 `0600` 写入）的前提下，分三处落地：

1. **独立排版模块（`crates/pony-cli/src/format_text.rs`）**：
   - 新增语义枚举 `Verbosity::{Normal, Verbose}` 与 `RenderStyle::detect(verbosity)`，依据 TTY 与 `NO_COLOR` 自动决定是否输出 ANSI 色码，非 TTY / `NO_COLOR` 零 ANSI 残留；
   - 提供紧凑启动横幅、完整会话 ID 行（不截断）、带缩进与参数摘要/结果折叠的工具块（默认展示前 3 行，`-v`/`--verbose` 或 `PONY_CLI_VERBOSE=1` 展开全部）、紧凑完成页脚与失败提示；
   - 所有外部文本（工具名、参数、结果、状态、错误、verbose 端点）均经过 `ponysentry::sanitize` 与 `strip_terminal_escapes` 清洗，防止凭据泄露与终端控制序列注入；非成功白名单状态按 fail-closed 渲染异常图标。
2. **默认控制台日志静默并保留落盘（`crates/pony-observability/src/otel/log.rs` & `crates/pony-cli/src/main.rs`）**：
   - 在 `otel::log` 新增语义枚举 `ConsoleOutput::{Enabled, Suppressed}` 与 `set_console_output`，`text` 模式默认先装配落盘路径再设为 `Suppressed`（文件 sink 未就绪时自动降级到 stderr，避免诊断丢失）；`jsonl`/`sse` 与 `-v`/`--verbose` 保持 `Enabled` 并走 stderr。
   - 抽取 `run_early_intercept_subcommand()` 保持 `main()` 符合仓库 `size:check` 函数行数门禁；`TerminalSink` 维护 `rendered_activities` 去重与 `running | planned | pending` 分流，正确缩进嵌套子工具。
3. **E2E 回归套件沉淀（`crates/pony-cli/tests/cli_suite/ponycli_e2e_regression_test.rs`）**：
   - 新增 6 个离线集成用例，覆盖 `--help` 子命令面、`sessions`/`config` 帮助与 fail-closed、`plugin` 生命周期与防篡改、`acp`/`serve`/`node` 校验守卫、`jsonl` 纯 stdout + `--result-json` 封套 + 退出码、以及 `text` 模式可读输出与 JSON 日志静默；全链路隔离在 `/tmp`，不污染真实用户目录。

## Alternatives considered

- **在 `main.rs` 内联格式化逻辑与裸 `bool` 开关**：落选。会使 `main.rs` 逼近 `size:check` 阈值且触发 `clippy::fn_params_excessive_bools` / 难以单测；独立 `format_text.rs` 模块加 `Verbosity` / `ConsoleOutput` 枚举更清晰且可直接写单元契约测试。
- **在 `text` 模式彻底关闭 `otel::log`（连同落盘一起关闭）**：落选。用户反馈问题时仍需 `~/.pony-agent/logs` 下的脱敏诊断日志排障；仅抑制控制台输出并保留 512KiB 轮转落盘（无文件 sink 时降级 stderr）兼顾可读性与可观测性。
- **直接复用 TUI 的 `ratatui` 渲染引擎**：落选。`ponycli` 需要同时服务管道重定向、CI 脚本与普通终端，引入全屏 TUI 会破坏线性 stdout 流与 `NO_COLOR` 兼容。

## Consequences

- `ponycli` 默认 `text` 输出显著精简、层级清晰且对非 TTY / 管道输出零 ANSI 污染；`-v` / `--verbose` 可一键恢复完整工具输出与 stderr 诊断日志。
- Wave-59 无头契约与维护子命令行为零回归，由 `cli_suite` 18 条集成用例与 22 条单测持续兜底。
- 经两路对抗审核 3 轮验证，`pony-observability`（`otel::log::tests` 连续 3 轮 6/6）、`pony-cli`（12 lib + 10 bin + 18 `cli_suite`）、`size:check`、`placeholder:check`、`contract:bin-imports` 及两个 Clippy 基线门禁全部通过。
