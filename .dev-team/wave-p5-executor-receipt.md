# wave-p5 Executor 收据（B1797495326833 · 退役 ponycli 兼容壳）

- 分支：`refactor/single-binary-pony`，红相锚点 `9ab85b18`（契约 `e0cef517`）。
- 说明：实现改动由 Executor 落盘在未提交工作区；会话中断后由 Lead 于 2026-12-18 重建本收据并逐条实测复跑（所有记录均为当前工作区真实退出码）。
- 写域/并发隔离：工作区同时存在另一会话的未提交改动（`crates/pony-tools/src/plugin_host/loader.rs`、`.agents/notes/implemented/bug-fix/2026-12-18-plugin-sidecar-terminate-kill-minus-one.md`），**不属于本波、未纳入 P5 提交**；本收据只覆盖 P5 契约文件。

## 契约落点（C-P5-1..9）

- **C-P5-1**：`crates/pony-cli/Cargo.toml` 删除 `[[bin]] ponycli` 与唯一消费者 `mimalloc`；删除 `crates/pony-cli/src/main.rs`；crate 纯 lib（`lib.rs`/`entry` 保留）。`cargo metadata --no-deps` 无名为 `ponycli` 的 bin（由 `scripts/ponycli-retirement.spec.mjs` 硬规则断言）。
- **C-P5-2**：`pony_test_support::ponycli_bin()` → `pony_bin()`（`PONY_BIN` → `target/{debug,release}/pony[.exe]` → 回退构建 `-p pony-tui --bin pony`）；`crates/pony-agent-core/tests/**` 12 处调用迁移；`crates/pony-cli/tests/cli_suite/pony_version_test.rs` 与 `pony_e2e_regression_test.rs` 替换原 `ponycli_*` 测试并改走 `pony_bin()`，期望输出改 `pony <ver>`/`Usage: pony ...`；`wave1b_invocation_mode_contract.rs`/`wave4a_recipes_and_cli_flags_contract.rs`/`p2_a_http_sse_server.rs`/`p2_b_acp_server.rs` 同步。
- **C-P5-3**：删除 `single_binary_entry.rs` 的 `c9_ponycli_compat_shell_keeps_legacy_version_and_help_contract` 与 `p2_hint_reanchor.rs` 的 `ponycli --help` 兼容段；`program_name.rs` 去掉 `LEGACY_PROGRAM_NAME`/`render_program_name`，空 program_name 回落 `pony`；保留「`pony` 可见输出不含 ponycli」负向断言与 P4 安装脚本不创建 ponycli 断言；`plugin_cli.rs` 去掉 `LEGACY_PROGRAM_NAME` 引用。
- **C-P5-4**：`scripts/pr-review.mjs` 迁移为 `resolvePonyBin`/`buildPonyArgs`/`--pony-bin`/`PONY_BIN`（不再接受 `PONYCLI_BIN`/`--ponycli-bin`），日志文案改 `pony`；`.github/workflows/pr-review.yml` job `ponycli-review` → `pony-review`、缓存 `pony-bin`、受信 base 构建 `-p pony-tui --bin pony` 并传 `--pony-bin`；`scripts/pr-review.spec.mjs` 同步。未新增事件/权限。
- **C-P5-5**：`package.json` `cli:build` 仅 `--bin pony`、`cargo:check:release` 改 `-p pony-tui --lib --bins`；`scripts/install-cli.mjs` 默认 `["pony"]`（spec 同步单 bin 断言）；`scripts/audit/{build-install,replay,selftest}.sh`、`scripts/eval/runner.py`+`runner.spec.py`、`tests/acceptance/wave59/headless-cli-e2e.sh`、`scripts/cross-target-status.sh`、`scripts/cli-platforms.mjs`、`scripts/ci-scope.mjs`、`scripts/pre-push-check.spec.mjs`、`tests/invoke-rust-target-slots.spec.ts` 迁移。
- **C-P5-6**：`crates/pony-protocol/src/tool_contract/schema.rs` 描述改 `pony acp --list`；`scripts/gen-extension-points.mjs` 同步并重生成 `docs/architecture/extension-points.md`；`acp_proxy_autowire.rs` 文案/真实 `--list` 断言更新；`crates/*/README.md`、`scripts/eval/README.md` 更新。
- **C-P5-7**：`docs/contracts/env-vars.json` 更新（`PONY_BIN` 样本/`PONY_CLI_VERBOSE` 去掉已删测试/不引入 `PONYCLI_BIN`）；`ci.yml` Windows filter 跟随改名的 e2e 测试；注释清理。`npm run env:check` exit 0。
- **C-P5-8**：新增 ADR `.agents/notes/implemented/architecture/2026-12-17-retire-ponycli-compat-shell.md`（Status implemented + Decision/Alternatives/Consequences）；更新旧单二进制 ADR 与 `docs/architecture/system-design.md`（G1/G4/P5 已执行/图/阶段表）；`dev-docs-lint.py` PASS。
- **C-P5-9**：冻结测试 `scripts/ponycli-retirement.spec.mjs`（后补 governance selftest 豁免与按行豁免逻辑，0 违规）、`scripts/ponycli-retirement-adversarial.spec.mjs`（19 pass/0 fail/1 advisory）、`crates/pony-tui/tests/p5_ponycli_retired.rs`（12 passed）；`package.json` 增两条 selftest 并接入 `verify`；Lead 将其接入 `.github/workflows/ponygo-governance.yml`（紧随 `install-script-adversarial:selftest`）。

## 验证命令与实测退出码（2026-12-18 Lead 复跑）

| 命令 | 退出码 | 摘要 |
| :--- | ---: | :--- |
| `node scripts/ponycli-retirement.spec.mjs` | 0 | PASS（0 违规） |
| `node scripts/ponycli-retirement-adversarial.spec.mjs` | 0 | tests=20 pass=19 fail=0 skip=0 advisory=1；`[L2-AT DEGRADED: 无新增运行时注入面(纯删除/迁移+静态扫描)]` |
| `node --test scripts/pr-review.spec.mjs` | 0 | 全部通过（0 failed） |
| `node scripts/install-cli.spec.mjs` | 0 | PASS（单 bin 默认） |
| `bash scripts/audit/selftest.sh` | 0 | pass=49 fail=0 |
| `npm run eval:selftest` | 0 | PASS（runner.spec） |
| `npm run review:pr:selftest` | 0 | PASS |
| `npm run env:check` | 0 | 115 发现 / 116 登记 / 0 未登记 |
| `npm run ext:check` | 0 | 生成物一致 |
| `npm run contract:cli` | 0 | 发布平台 linux-x86_64 / linux-aarch64 / windows-x86_64 |
| `npm run contract:check` / `size:check` / `adr:check` / `version:check` | 0 | 全通过 |
| `npm run portable:ps1` | 0 | 6 个 ps1 登记一致 |
| `npm run secrets:check:all` / `root:allowlist:check` / `verify:gate:selftest` / `actions:policy:selftest` / `ci:win-guard:check` | 0 | 全通过 |
| `bash scripts/cargo-lane.sh test -p pony-tui --test p5_ponycli_retired --no-fail-fast` | 0 | 12 passed |
| `bash scripts/cargo-lane.sh test -p pony-cli --lib --no-fail-fast` | 0 | 47 passed |
| `node scripts/invoke-rust-target.mjs test nextest run --profile ci -p pony-cli -p pony-tui --no-fail-fast` | 0 | **1102 run / 1102 passed / 0 skipped**（19 binaries） |
| `node scripts/invoke-rust-target.mjs test nextest run --profile ci -p pony-agent-core --test acp_suite --test session_storage_suite --no-fail-fast` | 0 | **333 run / 333 passed / 4 skipped** |
| `npm run rust:lint` | 0 | 2945/2945，新增/恶化 0，可瘦身 0 |
| `npm run cargo:check:release` | 0 | release 面通过（`-p pony-tui --lib --bins`） |
| `bash scripts/cargo-lane.sh check --workspace --all-targets --exclude pony-agent` | 0 | 全工作区编译检查通过（1 条既有 test target warning） |
| YAML parse（ci/pr-review/ponygo-governance） | 0 | YAML_OK |
| `audit-diff.sh --base fe086cbd` | 0 | `[OK] 无越界实现、收口点完整`（10 变更文件/2844 新增；扫描时点） |
| `check-declaration.sh --project /home/dm/pony-agent` | 0 | 四维 PASS（metrics/tracing/logs/issues） |
| `dev-docs-lint.py docs/architecture/system-design.md` | 0 | System Blueprint PASS |

## 已知限制 / 说明

- `pony-tui` 依赖 `pony-cli` 库；删除 `ponycli` bin 后 `cargo:check:release` 改为 `-p pony-tui --lib --bins`，release CI 脚本（`.github/workflows/release.yml`）未引用 ponycli，无需同步。
- `pr-review.yml` 受信 base 构建从轻量 `pony-cli` 改为 `pony-tui`（编译面含 TUI 依赖），缓存 key 已更名会使下一次 PR 审查首跑冷编译变慢；属可接受 trade-off（ADR 已登记）。
- 未在本波验证真实 GitHub Actions 远程运行；`pr-review`/governance workflow 只做 YAML 解析与脚本级单测；PR 打开后由 CI 实际复核。
- 未提交任何改动；并发会话的 `loader.rs` 与 bug-fix ADR 未纳入本收据/P5 提交。
