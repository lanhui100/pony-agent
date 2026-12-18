# L2-AT 对抗测试收据 · wave-p5（退役 `ponycli` 兼容壳）

- 执行时间：2026-12-17
- 分支 / HEAD：`refactor/single-binary-pony` · `e0cef517`
- 角色：L2-AT 对抗测试者（写域：`scripts/ponycli-retirement-adversarial.spec.mjs`、本收据）
- 运行命令：`node scripts/ponycli-retirement-adversarial.spec.mjs`
- 实际退出码：**1**（`tests=18 pass=0 fail=2 skip=16 advisory=0`）
- 标注：`[L2-AT DEGRADED: 无新增运行时注入面(纯删除/迁移+静态扫描)；对抗面=残留引用/豁免滥用/大小写别名/误杀]`

## 1. 被测扫描器状态（决定本轮结论的关键事实）

- 被测扫描器文件 `scripts/ponycli-retirement.spec.mjs`（--root <dir>）：**运行时不存盘（`ls` 报 No such file or directory）**。
  - 已等待约 9 分钟（2 分钟 + 5 分钟两轮轮询），并行 Agent（test-agent-p5）尚未落盘。
  - 因此全部 16 条扫描器依赖用例按契约报 **SKIP**（未造违规文件、未在真实仓库写任何东西；fixture 全部在 `mktemp -d`（`os.tmpdir()/ponycli-l2at-*`）内生成，结束后已清理，`ls -d /tmp/ponycli-l2at-*` 计数 0）。
- 非扫描器依赖的接线义务用例（C5.4/C5.5）按当前仓库事实判 **FAIL**：`package.json` 既无 `ponycli-retirement:selftest`，`verify` 也未引用它（Executor 接线义务，红相阶段预期失败）。

## 2. 用例清单与逐条结果

| ID | 对抗面 | 结果 | 说明 |
| :--- | :--- | :--- | :--- |
| C1.1 | 残留：`crates/pony-cli/Cargo.toml` 含 `[[bin]] name = "ponycli"` | SKIP | 扫描器未落盘 |
| C1.2 | 残留：`.github/workflows/x.yml` 含 `cargo build -p pony-cli --bin ponycli` | SKIP | 同上 |
| C1.3 | 残留：`scripts/pr-review.mjs` 含 `PONYCLI_BIN` 与 `--ponycli-bin` | SKIP | 同上 |
| C1.4 | 残留：`package.json` 的 `cli:build` 含 `--bin ponycli` | SKIP | 同上 |
| C1.5 | 残留：`schema.rs` 含 `ponycli acp --list` | SKIP | 同上 |
| C1.6 | 残留：`scripts/install-cli.mjs` 默认 `["pony","ponycli"]` | SKIP | 同上 |
| C1.7 | 残留：`crates/pony-test-support/src/lib.rs` 含 `ponycli_bin` | SKIP | 同上 |
| C2.1 | 豁免滥用（活跃文件 `scripts/pr-review.mjs` 进豁免清单仍含 `ponycli`）→ 必须 exit 1 | SKIP | 扫描器未落盘；落盘后若扫描器不支持覆写豁免清单 → 将判 FAIL（契约缺口） |
| C2.2 | 陈旧豁免（豁免条目指向无命中文件）→ 必须 exit 1 并报陈旧豁免 | SKIP | 同上 |
| C3.1 | 大小写：`PonyCli` 混合大小写 | SKIP | 扫描器未落盘 |
| C3.2 | 大小写：`PONYCLI` 全大写 | SKIP | 扫描器未落盘 |
| C3.3 | 别名：`cargo build -p pony-cli --bin ponycli` | SKIP | 扫描器未落盘 |
| C3.4 | 绕过：`ponycli.exe` 后缀 | SKIP | 扫描器未落盘 |
| C3.5 | 字符串拼接 `"pony" + "cli"`（ADVISORY，不计失败） | SKIP | 扫描器未落盘；落盘后无论放过与否均记 ADVISORY |
| C4.1 | 合法输入不误杀（`docs/architecture/legacy.md` 含 ponycli + `scripts/install-script.spec.sh` 负向断言豁免）→ exit 0 | SKIP | 扫描器未落盘 |
| C5.1 | 扫描器零外部依赖（import 仅 `node:` 前缀） | SKIP | 扫描器未落盘 |
| C5.2 | 扫描器无 `eval` / `new Function` | SKIP | 扫描器未落盘 |
| C5.3 | 扫描器无网络调用（fetch/http/https/net/dns） | SKIP | 扫描器未落盘 |
| C5.4 | `package.json` 存在 `ponycli-retirement:selftest` 指向扫描器 | **FAIL** | 当前值 `undefined`（Executor 接线义务） |
| C5.5 | `package.json` 的 `verify` 引用 `npm run ponycli-retirement:selftest` | **FAIL** | `verify` 未引用（Executor 接线义务） |

## 3. 契约缺口 / 待 Executor 与 Lead 复核项

1. **扫描器文件缺失**：`scripts/ponycli-retirement.spec.mjs` 尚未落盘，16 条扫描器对抗用例本次全部未获物理验收；需 Lead 在 test-agent-p5 落盘后复跑 `node scripts/ponycli-retirement-adversarial.spec.mjs`。
2. **C-P5-9 要求的 fail-closed 语义（豁免滥用 / 陈旧豁免）**：对抗套件已实现自适应探测（识别扫描器源码中的 allowlist 文件 / `--allowlist` 类旗标 / 环境变量入口）并注入恶意/陈旧豁免条目。若扫描器落盘后不提供可覆写的豁免清单入口，或对整文件豁免放任活跃文件、或对未命中的陈旧豁免静默 exit 0，C2.1 / C2.2 将如实判 FAIL——需 Executor 实现「豁免最小 + 活跃文件不得整文件豁免 + 陈旧豁免报错 exit 1」。契约依据：C-P5-9(a)「对允许清单…做精确文件+行豁免并断言豁免最小」与「豁免清单夹带活跃文件（fail-closed）」。
3. **大小写/别名（C3.1–C3.4）**：扫描器需对 `ponycli` 做大小写不敏感匹配（至少命中 `PonyCli`/`PONYCLI`），且覆盖 `ponycli.exe` 与 `-p pony-cli --bin ponycli` 组合；否则按 FAIL 报红。字符串拼接（C3.5）按契约记为 ADVISORY，不算失败。
4. **接线义务（C5.4/C5.5）**：`package.json` 需新增 `ponycli-retirement:selftest` 并把 `npm run ponycli-retirement:selftest` 纳入 `verify`（以及与 `ponygo-governance.yml` 的接线由 Lead 完成）。

## 4. 环境清理

- 全部合成 fixture 位于 `os.tmpdir()/ponycli-l2at-*`，每个用例 `finally` 中 `fs.rmSync(recursive, force)` 清理；复跑后残留计数 0。
- 未执行任何 git 写操作；未修改被测扫描器、业务代码或其他测试。
