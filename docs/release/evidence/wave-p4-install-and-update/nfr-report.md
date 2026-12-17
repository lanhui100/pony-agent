# wave-p4 NFR 达标报告（一键安装 + Windows 自更新，B1797495326730）

- 绿相：`08879235`；契约矩阵：`.dev-team/contract-matrix-wave-p4-install-and-windows-update.md`（v1+v2 §5+v3 §6）。
- L3 审查收据：`.dev-team/review-join-p4.json`（4 路：a/b/c + L3-P；a/c 首轮 FAIL → FIX 轮 + Lead 裁决 → 复验 PASS/解除）。
- 基线：`.dev-team/nfr-baseline.json`（未修改；`dev-nfr-lint.py` PASS exit 0）。

## 1. L3-P 六问对照（NFR 基准映射）

| 基准字段 | P4 证据 | 判定 |
| :--- | :--- | :--- |
| `external_call_timeout_ms=3000` + 3 条例外 | P4 未改 provider/LLM；updater 下载预算 300s 既有例外保留（`updater.rs`）；安装脚本为一次性用户 CLI（结构性 N/A），已补显式上限：install.sh curl `--max-time 300` / wget `--timeout=300 --https-only --max-redirect=5`，install.ps1 `Invoke-WebRequest -TimeoutSec 300` | PASS（N/A 结构性 + 显式超时） |
| `retry` | updater 控制面 2 次/500ms 与下载无重试保持；rename 有界重试 ≤3×50ms；安装脚本无超限重试 | PASS |
| `concurrency_lock` | `UpdateLock` 语义不变；`cleanup_stale_update_files` 持锁后调用、45min 阈值与锁陈旧阈值 2700s 对齐；安装脚本用同目录唯一临时名 + 原子替换，无半成品 | PASS |
| `logging`（json/trace_id） | CLI/updater 输出面不变（stderr phase 日志/终端文案）；无 token/凭据输出 | PASS（N/A 结构性，与既有 CLI 豁免一致） |
| `resource_release` | 失败清 temp/part；回验子进程 10s 超时回收（Unix killpg）；install.sh trap EXIT/INT/TERM；install.ps1 try/finally 删临时件 + finally 停 CI 夹具 server；恢复失败不删备份 | PASS |
| `team_tool_surface_exact_count=39` / ACP 字段 | 未触碰 `crates/pony-tools`、`crates/pony-acp` | PASS（未受影响） |
| `[L2-AT DEGRADED: 无新增运行时注入面]` | 无新增常驻 HTTP 服务/线程/锁（CI 夹具含一次性本地 python http.server）；对抗面=恶意清单/路径穿越/哈希/脚本静态（135 断言 PASS） | PASS（降级合理） |

## 2. Join Barrier 门禁（绿相 `08879235` 上实测 exit 0）

`install-script.spec`、`install-script-adversarial.spec`（135/135）、`install-script:selftest`、`install-script-adversarial:selftest`、
`updater_replace_suite` 10/10、`updater_recovery_suite` 7/7、`updater` lib 17/17、`p4_update_help_contract` 1/1、
`p4_install_docs_contract` 4/4、`cli_self_update` 19/19、nextest `-p pony-cli -p pony-tui` 1091/1091、
`contract:cli`、`adr:check`、`version:check`、`portable:ps1` + selftest、`env:check` + selftest、`size:check`、
`root:allowlist:check`、`secrets:check:all`、`verify:gate:selftest`、`actions:policy:selftest`、`ci:win-guard:check`、
`rust:lint`（2945/2945，新增/恶化 0）、`cargo:check:release`、YAML 解析、`dev-docs-lint`（system-design.md）。

可观测性：`audit-diff.sh --base 800c636d` → `[OK] audit-diff: 无越界实现、收口点完整`；`docs/observability.yaml` 不新增声明面
（结构性 N-A：安装脚本为一次性命令行工具，非常驻进程，不伪造 metrics/tracing；updater 既有出网面声明不变）。

## 3. 已知限制（不宣称已满足，需 PR `verify-win` 复核）

- Linux dev 服务器无法编译/执行 `#[cfg(windows)]` 分支与 PowerShell 实机：Windows 行为以 PR `verify-win` 新增两步
  （`updater_replace_suite` 实跑 + `install.ps1` 本地 HTTP 夹具冒烟）为最终证据。
- Windows 未签名 exe 首跑 SmartScreen 提示已知（README/安装输出已提示）。
- 接受登记的 ADVISORY 见 `.dev-team/review-join-p4.json` findings（7 条，不阻塞）。
