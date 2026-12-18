# 项目级 NFR 达标报告（单二进制 `pony` 收敛 + ponycli 兼容壳退役）

- 分支：`refactor/single-binary-pony`（已推送到 origin）；阶段：P1–P5 全绿收口（P1 `39cb7222`、P2 `7d6e8236`、P3 `ad420a99`、P4 `08879235`/`fe086cbd`、P5 `58e6dfcc`/`29293997`）。
- 目标复盘：`.dev-team/meta-retrospective.md`；阶段契约：`.dev-team/contract-matrix-{single-binary-pony,wave-p2-pony-hint-reanchor,wave-p3-windows-cli-release,wave-p4-install-and-windows-update,wave-p5-ponycli-retirement}.md`。
- NFR 基线：`.dev-team/nfr-baseline.json`（未改；`dev-nfr-lint.py` PASS）；各波 NFR 报告见 `docs/release/evidence/wave-*/nfr-report.md`（P1/P4/P5 落盘）。

## 1. 最终交付状态

- 单一公开可执行文件 `pony`：无参数进入 TUI，带参数/子命令进入 CLI（无头模式等）；`crates/pony-cli` 为纯 lib 入口库。
- `ponycli` 兼容壳已按阶段退役：P1 保留薄壳 → P2/P3/P4 文案/制品/安装面收口 → P5 删除 `[[bin]] ponycli` 与 `src/main.rs`，CI 审查（`pr-review.yml`/`scripts/pr-review.mjs`）、测试夹具（`pony_test_support::pony_bin()`）、`install-cli.mjs`、审计/评测/验收脚本、协议描述与扩展点表全部迁移到 `pony`，并有静态扫描器 + 对抗套件 + 扫描硬规则看守残留引用/豁免滥用。
- 全平台发布与自更新：发布矩阵含 `linux-x86_64` / `linux-aarch64` / `windows-x86_64`（Windows 资产命名 `.exe`）；`pony update` 在 Windows 采用运行中 exe 两段式 rename 替换 + trash 回滚 + 45 分钟陈旧清理先恢复后清理 + 回滚失败保留 `recover-manual` 备份；`scripts/install.sh`（Linux，POSIX sh）与 `scripts/install.ps1`（Windows，ASCII-only）提供一行安装（读 `pony-cli-latest.json`、sha256+size 校验、原子安装、不创建 `ponycli`）；README 含两条一行安装与给 Agent 的一句话、SmartScreen 提示；`docs/architecture/system-design.md` 与 ADR 同步（`2026-12-17-single-binary-pony-entry-and-staged-retirement`、`2026-12-17-windows-cli-artifact-and-exe-asset-naming`、`2026-12-17-windows-cli-self-update-and-install-scripts`、`2026-12-17-retire-ponycli-compat-shell`）。

## 2. 最终门禁与 NFR 证据

- **全量 `npm run verify` = exit 0**（最终树实测；包含 version/adr/backlog/secrets/placeholder/root-allowlist/contract(ts/cli/bin-imports)/size/lock-scope/rust:lint+覆盖率+tauri、portable:ps1、cargo:check:shared、env、layering、ext、frontend layering、eval、review:pr，以及 `test:coverage`、`test:ui-guard:from-coverage`、`build`、`install-cli`/`install-script`×2/`ponycli-retirement`×2 selftest）。
- Rust：`nextest --profile ci -p pony-cli -p pony-tui` 1102/1102 passed（19 binaries）；`pony-agent-core` `acp_suite`+`session_storage_suite` 333/333 passed（4 skipped）；`updater_replace_suite` 10、`updater_recovery_suite` 7、`p5_ponycli_retired` 12、`updater` lib 17、`cli_self_update` 19、`p4_*` contract 测试全 passed；`rust:lint` 2945/2945（新增/恶化 0）；`cargo:check:release` exit 0；workspace check（exclude pony-agent）exit 0。
- 脚本/对抗：`install-script.spec.sh` PASS；`install-script-adversarial.spec.sh` 135/135 PASS；`ponycli-retirement.spec.mjs` PASS；`ponycli-retirement-adversarial.spec.mjs` 19 pass/0 fail/1 advisory；`pr-review.spec.mjs`、`install-cli.spec.mjs`、`audit/selftest.sh` 49/49、`eval:selftest`、`contract:cli`、`portable:ps1`+selftest、`env:check`、`ext:check`、`actions:policy:selftest`、`ci:win-guard:check` 全 exit 0。
- 可观测性：`audit-diff.sh --base fe086cbd` → `[OK] 无越界实现、收口点完整`；`check-declaration.sh --project /home/dm/pony-agent` → 四维 PASS；`docs/observability.yaml` 未新增声明面，历史归属登记保留（见下）。
- 文档：`dev-docs-lint.py docs/architecture/system-design.md` PASS；`npm run adr:check` PASS（含新 3 条 ADR + 旧 ADR 修订指向）；YAML 解析（ci/pr-review/ponygo-governance）OK。
- 审查：P1 3 路 L3 + L3-P、P2 1 路、P3 2 路、P4 3 路 L3 + L3-P（2 路首轮 FAIL→修复复验 PASS）、P5 2 路 L3（首轮均 FAIL→修复复验 PASS）；收据 `.dev-team/review-join-p{1..5}.json` 全部通过 `dev-review-lint.py`。

## 3. 已知限制与接受的风险（不宣称已消除）

- **Windows 实机/CI 未在本地验证**：`#[cfg(windows)]` 分支与 PowerShell 脚本仅经 Linux 跨平台共享实现测试 + 静态断言 + YAML 解析；`verify-win` 新增 `updater_replace_suite` 实跑与 `install.ps1` 本地 HTTP 夹具冒烟（P4），真实 GitHub Actions 远程行为需 PR 打开后由 CI 实跑复核（`pr-review.yml` 改名与 `pr-review` 受信 base 构建改 `pony-tui --bin pony` 后首跑冷编译变慢，已在 ADR 登记）。
- **接受 ADVISORY**（细节见各 `review-join-p*.json`）：P4 回滚失败错误分类统一 Io/小说案瑕疵、首次安装回验失败未清理新件、`pr-review.spec.mjs` 未动态覆盖 `PONY_BIN`、扫描器自豁免/测试面残余理论夹带（生产面由硬规则 a/g/i 与 cargo metadata 封住）、`docs/observability.yaml` 历史归属登记保留、P5 Rust 验收静态断言为主等。无未豁免的 NFR 降级欠账。
- **并发工作区残留**：另一会话的 `crates/pony-tools/src/plugin_host/loader.rs` 与 `.agents/notes/implemented/bug-fix/2026-12-18-plugin-sidecar-terminate-kill-minus-one.md` 在收口时仍为未提交改动，**未纳入本目标任何提交**；本目标提交面（P1–P5 + 最终收口文档）已全部提交并推送。
- 历史文档/归档（`.agents/notes/archived`、`docs/audit`、旧 ADR 等）保留 `ponycli` 字样作为历史事实记录。
