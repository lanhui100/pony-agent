# wave-p5 Test Agent 红相收据（B1797495326833 · 退役 ponycli 兼容壳）

写域（仅落盘这 3 个文件，无 git 写操作）：
- `scripts/ponycli-retirement.spec.mjs`（Node ESM 扫描器：零外部依赖、仅 `node:*`、`--root` 夹具模式、内置 `EXEMPTIONS` + `PONYCLI_RETIREMENT_EXEMPTIONS` 追加、豁免滥用/陈旧豁免双 fail-closed、硬规则 a–i）
- `crates/pony-tui/tests/p5_ponycli_retired.rs`（12 条独立 `#[test]`：`pony --version/--help` 输出无 ponycli + 10 条静态契约）
- `.dev-team/wave-p5-test-red-receipt.md`（本文件）

## 命令与退出码（红相预期非零）

| 命令 | 退出码 | 结果摘要 |
| :--- | :--- | :--- |
| `node scripts/ponycli-retirement.spec.mjs` | 1 | FAIL：417 条违规（扫描面 396 行 + 硬规则 20 条 + 陈旧豁免 1 条）；覆盖 workflows/pr-review、crates/**、scripts/**、package.json、env-vars.json、README/扩展点表 |
| `node scripts/ponycli-retirement-adversarial.spec.mjs` | 1 | tests=20 pass=17 fail=2 skip=0 advisory=1（扫描器已不再 SKIP；C1.x/C2.x/C3.x/C4.1/C5.1-3 全 PASS） |
| `bash scripts/cargo-lane.sh test -p pony-tui --test p5_ponycli_retired --no-fail-fast` | 101 | 编译通过；2 passed / 10 failed（断言红，非编译错） |

## Rust 验收测试失败摘要（10 failed）
- C-P5-1：`crates/pony-cli/Cargo.toml` 仍含 `[[bin]]`/`ponycli`；`src/main.rs` 仍存在
- C-P5-5：`package.json` `cli:build` 仍含 `--bin ponycli`、`cargo:check:release` 仍含 `-p pony-cli ... --bins`；`install-cli.mjs` 默认 bins `["pony","ponycli"]`
- C-P5-4：`pr-review.mjs` 仍含 ponycli；`pr-review.yml` 仍含 ponycli
- C-P5-6：`schema.rs` 缺 `pony acp --list`（仍为 `ponycli acp --list`）；`gen-extension-points.mjs`/`extension-points.md` 仍含 ponycli
- C-P5-2：`pony-test-support` 缺 `pub fn pony_bin(`，仍含 `ponycli_bin`/`CARGO_BIN_EXE_ponycli`
- C-P5-3：`program_name.rs` 仍含 `LEGACY_PROGRAM_NAME`/`render_program_name`；`single_binary_entry.rs` 仍含 `c9_ponycli_compat_shell`
- 已通过（2 passed）：`pony --version` / `pony --help` exit 0 且输出不含 ponycli

## 扫描器硬规则红相（20 条 + 陈旧 1 条）
a/pony-cli bin 与 main.rs、b/package.json 两脚本、c/pr-review.mjs、d/两条 workflow、
e/install-cli 默认 bins、f/schema+扩展点、g/pony_bin、h/`verify` 未接 `ponycli-retirement:selftest`、
i/`cargo metadata` 仍含 `pony-cli:ponycli` bin；陈旧豁免=package.json selftest 行尚未接线。

## 对抗套件剩余缺口（未改对抗套件，如实登记）
- FAIL C5.4/C5.5：`package.json` 缺 `ponycli-retirement:selftest` 且 `verify` 未引用——属 Executor/Lead 接线义务（写域外），接线后扫描器内置豁免 `package.json` 该行即命中，陈旧豁免同步消失。
- ADVISORY C3.5：`"pony" + "cli"` 字符串拼接规避未命中（契约列为 ADVISORY，不计失败）。
- 其余对抗项全绿：C1.1–C1.7 残留抓取、C2.1 豁免滥用 fail-closed、C2.2 陈旧豁免 fail-closed、C3.1–C3.4 大小写/.exe 绕过、C4.1 合法输入不误杀、C5.1–C5.3 扫描器静态不变量。

## 备注
- 无 git commit / 分支 / reset；过程输出仅落 `/tmp/p5-*.out`。
- Executor 完成迁移后预期：三条命令转全绿（扫描器 exit 0 且打印 `[ponycli-retirement] PASS`，Rust 12/12 通过，对抗 20/20 通过）。
