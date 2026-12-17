# wave-p5 NFR 达标报告（退役 ponycli 兼容壳，B1797495326833）

- 绿相：`58e6dfcc`；红相锚点：`9ab85b18`；契约：`.dev-team/contract-matrix-wave-p5-ponycli-retirement.md`。
- 审查收据：`.dev-team/review-join-p5.json`（B 级 2 路 L3：a/b 首轮均 FAIL → FIX 轮 → 2 路复验均 PASS；无 L3-P/L2-AT 运行时面，静态对抗 20 用例 pass=19 fail=0 advisory=1）。
- 基线：`.dev-team/nfr-baseline.json` 未修改，`dev-nfr-lint.py` PASS。

## 1. NFR 映射

| 基准字段 | P5 证据 | 判定 |
| :--- | :--- | :--- |
| `external_call_timeout_ms=3000` | 未改 provider/LLM/updater 网络面；`pr-review.yml` 缓存/受信 base 构建逻辑保持；无新增网络调用面 | PASS（未受影响） |
| `retry` | 无新增重试；`pr-review.spec.mjs` 保持 0 failed | PASS |
| `concurrency_lock` | 无新增锁/进程组；删除 ponycli bin 后测试夹具 `pony_bin()` 仍由 `Pony BIN`/target/回退构建解析 | PASS |
| `logging` | 无新增日志/trace 面；CLI 入口不变 | PASS（N/A 结构性） |
| `resource_release` | 删除 bin 与 main.rs 减少进程入口；无新增子进程/临时件；CI 审查构建脚本路径校验未放宽 | PASS |
| `team_tool_surface_exact_count=39` / ACP 超时字段 | 仅改 `tool_contract/schema.rs` 描述文案 `ponycli acp --list` → `pony acp --list`，工具清单与超时字段未变 | PASS |
| `[L2-AT DEGRADED]` | 无新增运行时注入面（纯删除/迁移 + 静态扫描）；对抗套件 20 用例（19 pass / 0 fail / 1 advisory）覆盖残留引用/豁免滥用/大小写别名/误杀 | PASS（降级合理） |
| 可观测性 | `audit-diff.sh --base fe086cbd` → `[OK] 无越界实现、收口点完整`；`check-declaration.sh --project` → PASS（四维）；`docs/observability.yaml` 历史归属登记不改（记录当时事实）；声明面未新增 | PASS |

## 2. Join Barrier 门禁（绿相 `58e6dfcc` 上实测 exit 0）

`ponycli-retirement.spec.mjs`、`ponycli-retirement-adversarial.spec.mjs`（19/0/1）、`pr-review.spec.mjs`、`install-cli.spec.mjs`、
`audit/selftest.sh`（49/49）、`eval:selftest`、`review:pr:selftest`、`env:check`、`ext:check`、`contract:cli`、`contract:check`、
`size:check`、`adr:check`、`version:check`、`portable:ps1`、`secrets:check:all`、`root:allowlist:check`、
`verify:gate:selftest`、`actions:policy:selftest`、`ci:win-guard:check`；
Rust：`p5_ponycli_retired` 12 passed、`pony-cli` lib 47 passed、`program_name` 2 passed、`p4_install_docs_contract` 4 passed、
nextest `-p pony-cli -p pony-tui` **1102/1102 passed**（19 binaries）、`pony-agent-core` acp_suite+session_storage_suite **333/333 passed（4 skipped）**、
`pony-test-support` lib、`rust:lint` 2945/2945（新增 0）、`cargo:check:release`、workspace check（exclude pony-agent）；
`dev-docs-lint`（system-design）PASS；YAML 解析（ci/pr-review/ponygo-governance）OK。

## 3. 已知限制 / 接受 ADVISORY

- 真实 GitHub Actions 远程运行未在本机验证：`pr-review.yml`/`ponygo-governance.yml` 仅做 YAML 解析 + 脚本单测 + 本地门禁，PR 打开后由 CI 实跑复核。
- `pr-review.yml` 受信 base 构建改为 `pony-tui --bin pony`（编译面含 TUI 依赖），缓存 key 更名后首次 PR 审查冷编译变慢（ADR 已登记）。
- 接受 ADVISORY（登记于 `review-join-p5.json` findings）：scanner 自豁免/测试文件行内残余理论空间（生产面由硬规则 a/g/i 与 cargo metadata 封住）；`pr-review.spec.mjs` 未动态覆盖 `PONY_BIN` 环境回退；`docs/observability.yaml` 历史归属文案保留；`p5_ponycli_retired.rs` 多用静态断言。
- 工作区并发隔离：另一会话的 `crates/pony-tools/src/plugin_host/loader.rs` 与 `.agents/notes/implemented/bug-fix/2026-12-18-plugin-sidecar-terminate-kill-minus-one.md` 未被纳入 P5 绿相/收口提交。
