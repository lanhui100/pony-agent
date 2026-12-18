# wave-p4 Executor 收据（executor-p4 · branch refactor/single-binary-pony）

- 日期：2026-12-17；未 git commit/push；未改任何冻结测试、README、ADR、state、docs。
- 写域变更：`crates/pony-agent-core/src/agent/updater.rs`、`crates/pony-tui/src/tui/cli_commands.rs`、
  `scripts/install.sh`（新建，chmod +x）、`scripts/install.ps1`（新建，纯 ASCII）、
  `scripts/check-ps1-portability.sh`（仅 WINDOWS_ONLY 白名单 + 理由注释）、
  `package.json`（仅新增 install-script:selftest 接入 verify）、`.github/workflows/ci.yml`（verify-win 增 2 步）、
  `.dev-team/wave-p4-executor-receipt.md`（本文件）。

## 契约落点

- **C-P4-1/2**：实现 `install_via_two_step_rename`（同目录 `<exe>.new-<pid>` copy → 旧件 rename `<exe>.prev-<pid>` → 新件 rename 目标；失败回滚旧件并清临时件；成功尝试删 prev 失败忽略；目标缺失直接 temp→target）；实现 `rollback_install_from_backup`（现目标 → `<exe>.trash-<pid>`，再 backup→target；失败 trash 改回并返回错；成功删 trash）；实现 `cleanup_stale_update_files`（严格 `^<exe>\.(old|prev|new|trash)-[0-9]+$` + 精确 `<exe>.part`，`symlink_metadata` 不跟链接/不碰目录/锁/无关件，先恢复最新 `.prev/.old` 备份再删 45min 陈旧件，恢复失败不删任何备份）；rename 冲突有界重试 3 次×50ms；`install_atomically` 非 Windows 原单次 rename 不变、Windows cfg 分支改为调用 `install_via_two_step_rename`；`run_self_update_async` 删除 `if cfg!(windows)` 短路，持锁后调用 `cleanup_stale_update_files`，回验失败统一走 `rollback_install_from_backup`。
- **C-P4-3**：`UpdateError::UnsupportedPlatform` 文案改为通用平台缺失说明（保留 detail，列已发布三平台并注明 macOS 暂未发布，清除「Windows 请改用桌面端安装包/桌面端安装包/仅 Linux」）；`current_platform` 注释去掉「windows 刻意不发布」；`update_help_string` 平台行改为「已发布 linux-x86_64 / linux-aarch64 / windows-x86_64（macOS 暂未发布）；Windows 支持自更新（替换运行中的 pony.exe，首次首跑可能有 SmartScreen 提示…）」。
- **C-P4-4**：`scripts/install.sh` 纯 POSIX sh（`#!/bin/sh`、`set -eu`、英文 ASCII），不读 stdin；默认 https URL 精确；默认 https curl 带 `--proto '=https' --proto-redir '=https' --max-redirs 5 --max-time 300`，显式 `PONY_MANIFEST_URL` 允许 http/file 夹具；wget 回退仅默认 https；纯 awk 严格解析 pretty 多行清单（schema/version/asset/sha256/size、重复键/缺键/多值/HTML/截断均拒）；平台映射 Linux x86_64/aarch64，Darwin/macOS/其它 fail-closed；asset 精确匹配 `pony-tui_<ver>_<platform>`；安装目录内 mktemp + trap EXIT/INT/TERM 清理；校验字节数 + sha256（sha256sum/shasum/openssl，大小写归一）；chmod 755 + mv -f 原子安装为 `pony`；不创建 ponycli。
- **C-P4-5**：`scripts/install.ps1` ASCII-only、`$ErrorActionPreference='Stop'`；`if ($PSScriptRoot)` 内 dot-source dispatcher + `Invoke-PonyPosixTwin -Name 'install' -WindowsOnly`；三环境变量（默认 manifest URL、默认 `%LOCALAPPDATA%\Programs\pony`、默认 windows-x86_64/拒绝非 x64 架构）；`Invoke-WebRequest -UseBasicParsing` + TLS1.2；asset 精确名与路径安全校验；下载到安装目录 `.pony-install-<pid>.exe`；`Get-FileHash -Algorithm SHA256` + 字节数校验，失败删临时件并 `throw`；目标存在 `[System.IO.File]::Replace`、否则 `Move`；注册表 `CurrentUser.OpenSubKey('Environment',$true)` 保留原类型/去重/清空段更新用户 PATH；输出版本路径 + SmartScreen 提示；不创建 ponycli。
- **C-P4-6/7**：`WINDOWS_ONLY="install"`（注释含 ADR `2026-12-17-windows-cli-self-update-and-install-scripts`）；`package.json` 增 `"install-script:selftest": "bash scripts/install-script.spec.sh"` 并紧随 `install-cli:selftest` 接入 `verify`。
- **C-P4-9/10**：`ci.yml` verify-win 在 Core Windows 测试段后增两步（均 `if: needs.changes.outputs.needs_rust != 'false'`）：(a) nextest `updater_replace_suite`（pwsh 查 `$LASTEXITCODE`）；(b) PowerShell 本地夹具冒烟 `install.ps1`（临时目录 + python http.server 随机端口 + 假 windows-x86_64 资产 + 三 env 变量，断言 pony.exe 存在/sha 一致/无 ponycli.exe，finally 停 server 清目录）。未新增 workflow 事件/权限。

## 实测命令与退出码

| 命令 | 退出码 | 结果摘要 |
| :--- | :--- | :--- |
| `bash scripts/install-script.spec.sh` | 0 | PASS（T1–T10 全绿） |
| `bash scripts/install-script-adversarial.spec.sh` | 0 | PASSED=135 FAILED=0（24 恶意清单 + 3 正向对抗 + ps1 静态 + 脚本静态） |
| `bash scripts/cargo-lane.sh test -p pony-agent-core --test updater_replace_suite --no-fail-fast` | 0 | 10 passed / 0 failed |
| `bash scripts/cargo-lane.sh test -p pony-agent-core --lib updater --no-fail-fast` | 0 | 17 passed / 0 failed（既有全绿） |
| `bash scripts/cargo-lane.sh test -p pony-tui --test p4_update_help_contract --no-fail-fast` | 0 | 1 passed |
| `bash scripts/cargo-lane.sh test -p pony-tui --test p4_install_docs_contract --no-fail-fast` | 101 | 3 passed / 1 failed：`readme_one_line_install_heading_promises_linux_only`（README 需含 `#` 标题且含 Linux；当前 README 仅 `## 安装 pony` + 粗体「Linux 一行安装」） |
| `bash scripts/cargo-lane.sh test -p pony-tui --lib cli_self_update --no-fail-fast` | 0 | 19 passed / 0 failed |
| `bash scripts/cargo-lane.sh build -p pony-cli -p pony-tui` | 0 | dev 构建完成 |
| `node scripts/invoke-rust-target.mjs test nextest run --profile ci -p pony-cli -p pony-tui --no-fail-fast` | 100 | 1086 run：1085 passed / 1 failed（唯一失败同上 README 标题断言；基线 1081 + 新增 5 全过） |
| `npm run portable:ps1` / `portable:ps1:selftest` | 0 / 0 | 6 个 .ps1 全登记（5 个 POSIX 落点）；P1–P7 PASS |
| `node scripts/install-cli.spec.mjs` | 0 | install-cli 自检通过（未改 install-cli.mjs） |
| `python3 -c "import yaml; yaml.safe_load(...ci.yml)"` | 0 | YAML_OK |
| `npm run size:check` | 0 | 0 new violation（54 grandfathered） |
| `npm run rust:lint` | 0 | 2945 / 基线 2945，新增/恶化 0（首跑新增 1 个 `map_unwrap_or` 已改 `map_or_else` 消除，未改基线） |
| `npm run cargo:check:release` | 0 | release 面 `--locked -p pony-tui -p pony-cli --lib --bins` 通过 |
| `bash -n scripts/install.sh` 等 4 脚本 | 0 | 语法均 OK（含两份冻结 spec） |
| `node scripts/check-secrets.mjs --all` | 0 | 0 leaks |
| `npm run env:check` | 1 | 预期待 Lead：`docs/contracts/env-vars.json` 未登记 `PONY_INSTALL_DIR`/`PONY_INSTALL_PLATFORM`/`PONY_MANIFEST_URL`（及既有测试 `PONY_BIN`）；按契约 C-P4-10 由 Lead 补录后复跑 |

## 已知限制 / 偏差（无隐藏）

- **Windows 限制**：Linux dev 服务器无法编译/执行 `cfg(windows)` 分支与 PowerShell；本次 Windows 共享逻辑集中到跨平台 `install_via_two_step_rename`/`rollback_install_from_backup`/`cleanup_stale_update_files` 已由 Linux 集成测试覆盖，`#[cfg(windows)]` 仅剩委派调用；`install.ps1` 与 ci.yml 两步仅经静态断言与 YAML 解析，最终以 PR `verify-win` 实跑为证据（不宣称本机实测）。
- **阻塞项（非本写域）**：`p4_install_docs_contract` / nextest 唯一失败是 Lead 写域的 `README.md` 缺 `#` 标题且含 Linux；按「禁止改 README/冻结测试」未改动，请 Lead 在 README 安装段补一个含 Linux 的 `#`/`##` 标题（且不写 macOS 承诺）。`env:check` 待 Lead 更新 `docs/contracts/env-vars.json`。

## §审查修复轮（L3 FAIL 后 Lead 裁决必修项）

- **FIX-1（L3a，updater.rs）**：
  - 回验失败路径不再吞回滚错误：`rollback_install_from_backup` 成功保持原回验错误文案；失败时把 `backup_path` 尽量改名为 `<exe>.recover-manual-<pid>`（不在 cleanup 正则内），返回新的 `UpdateError::Io`，消息含原回验错误详情、回滚失败原因与保留的旧二进制备份路径（若改名失败则写 `.old-<pid>`），明确「旧版本未恢复」，不谎称已恢复。
  - `install_atomically` 失败分支删除 backup 前判断 `install_path.exists()`，目标缺失时保留备份。
  - `install_via_two_step_rename` temp→target 失败且 prev 回滚也失败时，错误消息追加 prev 备份路径与回滚原因（保留原错误类别）。
  - `rollback_install_from_backup` 平台分离：非 Windows 直接原子 rename 覆盖；Windows 保留 `target→.trash-<pid>` 两步，backup→target 失败恢复 trash 失败时错误含 trash 路径。
  - `cleanup_stale_update_files` 恢复候选仅取常规文件（`file_type().is_file()`），符号链接不作为恢复源/不 rename；恢复失败不删任何备份语义保持。冻结 `updater_replace_suite` 10 条仍全绿。
- **FIX-2（L3c）**：`package.json` 增 `"install-script-adversarial:selftest": "bash scripts/install-script-adversarial.spec.sh"`，`verify` 中紧随 `install-script:selftest` 接入 `npm run install-script-adversarial:selftest`；`env:check`、`verify:gate:selftest` 均不受影响（见下表）。
- **FIX-3（L3b/L3-P）**：
  - `install.sh`：manifest 临时件改为 `mktemp "$install_dir/.pony-manifest.XXXXXX"`（同安装目录，trap 清理；安装目录在 manifest 下载前创建）；wget 回退加 `--https-only --max-redirect=5 --timeout=300`（本机 GNU Wget 1.21.4 实测支持该组合）；`PONY_MANIFEST_URL` 强制含 `://` 且 `manifest_dir` 形态有效（`https://?*`/`http://?*`/`file:///*`），`https://host`、空 host、relative file URL 均 fail-closed 且不建目录（手工负样本 3 例均 exit 1 且目录未创建）。
  - `install.ps1`：根路径保护（`C:\` 不再被 TrimEnd 成 `C:`，`Get-NormalizedDirPath` 同时用于 PATH 去重）；版本正则改 `^[0-9]+\.[0-9]+\.[0-9]+\z`（sha/URL 正则亦用 `\z`）；两处 `Invoke-WebRequest` 均加 `-TimeoutSec 300`；下载→校验→替换包在 `try/finally`，失败/异常必删 `.pony-install-<pid>.exe`（成功时临时件已被 Replace/Move 消费）；注册表 PATH 更新成功后同步当前会话 `$env:Path`（不含安装目录则前置）；仍 ASCII-only 且保留门禁字面量。
  - `.github/workflows/ci.yml` 冒烟步：开头加 `Set-ExecutionPolicy -Scope Process -ExecutionPolicy Bypass -Force`；调用前重置并在 `& ./scripts/install.ps1` 后检查 `if ($LASTEXITCODE -ne 0) { throw ... }`；finally 仍停 python server 并清临时目录；未改其它 job/事件。
- **修复轮验证（真实退出码）**：`bash scripts/install-script.spec.sh` 0；`bash scripts/install-script-adversarial.spec.sh` 0（PASSED=135/FAILED=0）；`bash scripts/cargo-lane.sh test -p pony-agent-core --test updater_replace_suite --no-fail-fast` 0（10 passed）；`... --lib updater ...` 0（17 passed）；`... -p pony-tui --test p4_update_help_contract --test p4_install_docs_contract ...` 0（1+4 passed，README 已由 Lead 修正）；`... -p pony-tui --lib cli_self_update ...` 0（19 passed）；nextest `p4_update_help_contract` 0（1 passed）；`bash scripts/check-ps1-portability.sh` 0（6 个 ps1 全登记）；`bash scripts/check-ps1-portability.spec.sh` 0（P1–P7 PASS）；`npm run size:check` 0（0 new）；`npm run rust:lint` 0（2945/2945，新增 0；首跑 +1 `needless_pass_by_value` 已改借用参数后复跑通过）；`npm run cargo:check:release` 0；`npm run verify:gate:selftest` 0（14/14）；`npm run env:check` 0（115 变量/0 未登记）；YAML `safe_load` 0（YAML_OK）；`bash -n scripts/install.sh` / `sh -n` 0。
- **限制不变**：Windows 实机与 PowerShell 运行仍以 PR `verify-win` 为最终证据（本机只做跨平台单测 + ps1 静态断言 + YAML 校验）；未 git commit/push。
