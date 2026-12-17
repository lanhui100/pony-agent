# Agent Note: Windows CLI 自更新（运行中 exe 两段式替换）与一键安装脚本

Status: implemented

## Problem

`pony update` 在 `updater.rs` 用两处 `#[cfg(windows)]`/`if cfg!(windows)` 短路把 Windows 直接判
`UnsupportedPlatform`（「Windows 运行中的 exe 无法被替换」），而 P3 已把 `windows-x86_64` 纳入发布
矩阵（`pony-tui_<ver>_windows-x86_64.exe`）。结果是 Windows 用户能下载到制品却永远无法自更新，且
`pony update --help` / 错误文案仍写「当前仅发布 linux-x86_64；Windows 用桌面端安装包」。同时仓库
没有面向最终用户的一键安装入口（`scripts/install-cli.mjs` 只是本地构建安装器，且默认复制
`pony` + `ponycli`），README 也没有一行安装命令与给 Agent 的一句话安装文本。

## Decision

1. **Windows 自更新改为「两段式替换」**：Windows 允许 **rename** 正在运行的 exe，只是不允许覆盖/删除。
   `install_via_two_step_rename(downloaded, target)` 走：下载件 copy 到同目录 `<exe>.new-<pid>` →
   旧目标 rename 到 `<exe>.prev-<pid>`（目标不存在则跳过）→ 新件 rename 到目标；失败回滚旧件并清理临时件；
   成功后尝试删除 `.prev-<pid>`（运行中的旧映像删不掉，失败留给后续清理）。非 Windows 保持既有单次
   原子 rename 不变；`install_atomically` 的 Windows 分支委托该函数。
2. **崩溃恢复与清理边界**：`cleanup_stale_update_files(target)` 在拿 `UpdateLock` 后调用：
   - **先恢复再清理**：若目标缺失而 `.prev-<digits>`/`.old-<digits>` 存在，先把 mtime 最新的一份
     rename 回目标（失败则一个备份都不删），避免「目标已改名、新件还没换上」的断电窗口丢二进制。
   - 只删精确匹配 `^<exe>\.(old|prev|new|trash)-[0-9]+$` 与 `<exe>.part` 的常规文件（`symlink_metadata`
     不跟符号链接），且 mtime 早于 45 分钟（与既有 `UpdateLock` 陈旧阈值 2700s 对齐），不碰目标、
     `<exe>.update.lock` 与无关文件。
   - **回滚失败不丢最后备份**：回验失败且回滚也失败时不再吞错——错误消息写明「旧版本未恢复」、原回验原因、回滚原因与保留路径，并把备份改名为 `<exe>.recover-manual-<pid>`（不在清理正则内，不会被 45 分钟清理误删）；`install_atomically` 失败时若目标已缺失则保留 `.old` 备份；恢复候选只取常规文件（符号链接/目录不作为恢复源），恢复失败不删任何备份。
   - `rollback_install_from_backup(backup, target)`：Windows 先把现目标 rename 到 `<exe>.trash-<digits>`
     （避免 remove 造成的目标缺失窗口），再把 backup rename 回目标；失败恢复 trash。`run_self_update_async`
     的回验失败回滚统一走该函数。rename 加有界重试（≤3 次、50ms），缓解 Defender/索引器瞬时占用。
3. **文案与 help**：删除两处 Windows 短路；`UnsupportedPlatform` 的 `user_message()` 去掉「Windows
   请改用桌面端安装包」改为通用平台缺失/清单确认说明；`pony update --help` 平台行改为
   「已发布 linux-x86_64 / linux-aarch64 / windows-x86_64（macOS 暂未发布）；Windows 支持自更新
   （替换运行中的 pony.exe，首次可能 SmartScreen 提示）」。`ponycli` 兼容壳行为不变。
4. **一键安装脚本**：
   - `scripts/install.sh`（POSIX sh，ASCII）：`PONY_MANIFEST_URL`（默认 GitHub latest release 的
     `pony-cli-latest.json`，显式覆盖时允许 http/file 夹具）、`PONY_INSTALL_DIR`（默认 `~/.local/bin`）、
     `PONY_INSTALL_PLATFORM`（测试/CI 覆盖；否则 `uname` 检测 Linux x86_64 / aarch64，Darwin 等 fail-closed）；
     纯 sed/awk 解析 pretty 清单（version/sha256/size 严格校验，大写 hex 归一），asset 名校验禁路径穿越，
     sha256+字节数校验通过后 chmod 755 + 原子 mv；`trap` 清理临时件、不读 stdin；**不创建 ponycli**。
   - `scripts/install.ps1`（PowerShell，ASCII-only）：`if ($PSScriptRoot)` 守卫下 dot-source
     `lib/posix-dispatch.ps1` 并 `Invoke-PonyPosixTwin -Name 'install' -WindowsOnly`（`irm | iex` 时
     `$PSScriptRoot` 为空仅跳过转派，继续安装）；默认装到 `%LOCALAPPDATA%\Programs\pony\pony.exe`，
     `Get-FileHash SHA256`+长度校验、同目录临时 `.exe` 用 `File.Replace`/`Move` 原子替换、幂等写用户 PATH
     （Registry 保留 ExpandString）、失败 `throw`（不在 `irm|iex` 下关窗）、提示 SmartScreen；不创建 ponycli。
   - `scripts/check-ps1-portability.sh` 的 `WINDOWS_ONLY` 白名单登记 `install`（理由：Windows 原生安装器
     依赖注册表 PATH/`File.Replace`，POSIX 落点由独立 `install.sh` 承担，不是可转派的同一脚本；属显式登记的
     Windows-only 缺口，非默认选项）。
5. **门禁与 CI**：`package.json` 增 `install-script:selftest` 并接入 `verify`；`scripts/install-script.spec.sh`
   与 L2-AT `scripts/install-script-adversarial.spec.sh` 覆盖夹具/恶意清单/静态不变量；
   `.github/workflows/ci.yml` verify-win 增 `updater_replace_suite` 实跑（真实 Windows 编译并运行两段式/
   回滚/清理）与 `install.ps1` 本地 HTTP 夹具冒烟；`.github/workflows/ponygo-governance.yml` 接入
   `install-script:selftest` 与 `install-script-adversarial:selftest`（与 `install-cli:selftest` 同处）；
   新增 `crates/pony-agent-core/tests/updater_recovery_suite.rs` 覆盖崩溃恢复/符号链接/只读目录/
   `recover-manual` 保护等 7 条；`scripts/check-env-registry.mjs` 扫描面补 `.ps1`，
   `docs/contracts/env-vars.json` 登记 `PONY_MANIFEST_URL`/`PONY_INSTALL_DIR`/`PONY_INSTALL_PLATFORM`/
   `PONY_FORCE_POSIX_DISPATCH`/`PONY_BIN`。
6. **README**：新增「安装 pony」段（Linux `curl … install.sh | bash`、Windows `irm … install.ps1 | iex`、
   给 Agent 的一句话、单二进制/不创建 ponycli/`pony update`/SmartScreen 提示）。macOS 暂未发布不承诺。

## Alternatives considered

- **Windows 独立 helper 进程（退出后替换）**：落选。需要额外 exe/脚本与退出等待协议、引号/权限/杀软面更大；
  Windows 允许 rename 运行中映像，两段式同目录 rename 已足够且可在进程内完成回验与回滚。
- **`MoveFileEx(MOVEFILE_DELAY_UNTIL_REBOOT)` 延迟替换**：落选。要重启才生效，用户会以为更新成功但仍是旧版本。
- **先 `remove_file(target)` 再 rename 新件**：落选。删除运行中 exe 在 Windows 直接失败（拒绝访问），且制造目标缺失窗口。
- **`install.sh` 用 node/jq/python 解析清单**：落选。目标用户机器上不保证有这些运行时；纯 POSIX sed/awk 足够解析
  本仓 `build-cli-manifest` 的固定 pretty 形态，并用严格字段/重复键校验 fail-closed。
- **`install.ps1` 做成 `install.sh` 的 POSIX 转派**：落选。Windows 安装面（注册表用户 PATH、`File.Replace`、
  SmartScreen 提示）是平台原生能力，`irm | iex` 场景没有 `$PSScriptRoot`；改用 `-WindowsOnly` 白名单显式登记。
- **让 `install-cli.mjs` 同时充当公开安装器**：落选。它是本地构建安装器（无网络/无清单/sha 校验/默认装两个 bin），
  保留至 P5 处理 ponycli 退役。

## Consequences

- Windows 用户可用 `pony update` 自更新（旧 `.prev-<pid>` 在进程退出后由下次 `pony update` 的清理按
  45 分钟阈值删除）；`pony update --help`/README 不再宣称 Windows 用桌面端安装包。
- 已知限制：**Linux dev 服务器无法编译/运行 `#[cfg(windows)]` 与 PowerShell 实机路径**；本波以跨平台共享
  实现 + Linux 单测 + 静态/门禁覆盖逻辑，Windows 行为以 PR `verify-win`（新增 updater_replace_suite 实跑与
  install.ps1 本地夹具冒烟）为最终证据；若 PR CI 暴露 Windows 差异需按实机结果修订。
- Windows 制品未签名：SmartScreen 首次提示已知，README 与安装输出均提示；不宣称免警告。
- `verify` 新增 `install-script:selftest`（bash 夹具，零外网依赖）；verify-win 新增 Python 本地 HTTP 夹具步骤。
- 旧记录 [2026-11-07-cli-self-update](../feature/2026-11-07-cli-self-update.md) 决定 6 中「Windows 明确报
  UnsupportedPlatform」已被本条修订（该文同步加指向本条的说明）。
