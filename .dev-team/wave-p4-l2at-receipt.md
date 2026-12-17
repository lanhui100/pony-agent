# wave-p4 L2-AT 对抗破坏测试收据（Red 相）

- 执行者角色：L2-AT Subagent（对抗破坏测试）
- 分支 / HEAD：`refactor/single-binary-pony` / `f9058837`（未 commit，未改业务代码）
- 日期 / 环境：2026-12-17，Linux x86_64（dev 开发服务器），bash 5.2 + curl/file:// + sha256sum
- 写域（仅这两个文件）：
  - `scripts/install-script-adversarial.spec.sh`（新建）
  - `.dev-team/wave-p4-l2at-receipt.md`（本收据）
- 契约真值源：`.dev-team/contract-matrix-wave-p4-install-and-windows-update.md`（C-P4-4/5/6/7 修订 + v2 §5）

## 1. 降级标注（强制）

`[L2-AT DEGRADED: 无新增运行时注入面(无新增常驻HTTP服务/线程/锁（CI 夹具含一次性本地 python http.server）)；对抗面=恶意清单/路径/哈希/脚本静态]`

说明：本轮新增物为一次性命令行安装脚本（`install.sh`/`install.ps1`），无新增常驻 HTTP 服务、无线程、无锁、无新增网络监听面；因此不构造超时注入/并发竞态/真实浏览器 E2E，对抗面聚焦：恶意/畸形清单、路径穿越、哈希/尺寸校验、脚本静态安全不变量与契约接线。

## 2. 对抗用例清单（确定性夹具，全部 mktemp + trap 清理）

- A. 恶意/畸形清单注入（24 个独立夹具，期望全部 fail-closed 非零退出且不破坏既有 `pony`、无残留/越界文件、无 `ponycli`）：
  1. 重复平台键（platforms 内两个 `"linux-x86_64"` 对象，合法 JSON 重复键）
  2. 缺 `sha256`
  3. 缺 `size`
  4. 缺 `asset`
  5. `sha256` 太短（63 位）
  6. `sha256` 太长（65 位）
  7. `sha256` 非 hex（64 位含 `g`）
  8. `size` 为负数（`-1`）
  9. `size` 为 `0`
  10. `size` 科学计数法（`1e9`）
  11. `size` 非十进制（JSON 字符串 `"12abc"`）
  12. `version` 非 `X.Y.Z`（`0.1`）
  13. `version` 带 v 前缀（`v0.1.211`）
  14. `version` 路径穿越（`../../x`）
  15. 截断 JSON（去掉末尾 `}`）
  16. HTML 错误页（404）
  17. asset 路径穿越 `../evil`
  18. asset 绝对路径 `/tmp/evil`（另断言 `/tmp/evil` 未被创建/改写）
  19. asset 嵌套穿越 `<asset>/../../evil`
  20. asset 含换行（JSON 转义 `\n`）
  21. asset 含引号（JSON 转义 `\"`）
  22. 声明 size 偏大（实际 100，声明 101；sha 用实际 payload）
  23. 声明 size 偏小（实际 100，声明 99；sha 用实际 payload）
  24. 清单 platforms 无当前平台（仅 `linux-aarch64`，请求 `linux-x86_64`；额外断言输出含明确原因）

- B. 合法但对抗输入（3 个独立夹具，期望安装成功、内容一致、可执行、安装目录仅 `pony`）：
  1. manifest `sha256` 大写 hex（运行时计算后 `tr a-f A-F`，覆盖大小写归一化）
  2. `PONY_INSTALL_DIR` 含空格（`<sandbox>/my pony bin`）
  3. 极小 payload（1 字节，size 匹配 1）——按契约 A8 `size=0` 属恶意畸形需拒绝，故“空 payload”以 `size: 0` 拒绝用例覆盖，正向极小用 1 字节覆盖

- C. `install.ps1` 静态对抗断言（16 条，缺失文件直接报红）：
  - 存在；全 ASCII；不含 `Invoke-Expression`/`iex` 调用；不含 `SkipCertificateCheck` / `ServerCertificateValidationCallback`；不含 `ponycli.exe` 的 Copy/Move/Install 目标；含 `Get-FileHash`、`SHA256`、`windows-x86_64`、`pony.exe`、`Invoke-PonyPosixTwin -Name 'install'`、`-WindowsOnly`、`if ($PSScriptRoot)` 守卫、PATH 更新（`OpenSubKey`/`SetEnvironmentVariable`）、`SmartScreen` 提示；不含 `$env:TEMP` 与系统临时目录 API（`GetTempPath`/`GetTempFileName`）作为下载临时路径。

- D. 契约/脚本静态对抗（7 条）：
  - `install.sh` 存在；`sh -n` POSIX 语法通过；不含 `eval`；不含 `read` 命令（不读 stdin）；默认 URL 精确为 `https://github.com/lanhui100/pony-agent/releases/latest/download/pony-cli-latest.json`；
  - `package.json` 登记 `install-script:selftest` 且 `verify` 含该入口。

- 夹具自检（3 条，红相即可验证夹具非错误）：确定性 payload/sha256/size 工具可用；大写 sha 与原始不同；`/tmp/evil` 未被越界创建/改写。

## 3. 红相执行记录

命令：`bash scripts/install-script-adversarial.spec.sh`

- 退出码：`1`（预期红相，非 0）
- 摘要：`install-script-adversarial.spec: PASSED=3 FAILED=32`（红相实际展开 35 条断言；实现落盘后完整展开 135 条断言）
- 3 条 PASS 均为夹具/不变式自检：
  - 夹具自检：确定性 payload/sha256/size 工具可用（version=0.1.211）
  - `asset-absolute：/tmp/evil 未被创建/改写`
  - 夹具自检：大写 sha256 与原始不同（真实覆盖大小写归一化）
- 32 条 FAIL 全部指向**实现缺失/契约未接线**，无夹具错误：
  - 24 条恶意清单用例：`scripts/install.sh 缺失（实现未落盘，无法执行对抗用例）`
  - 1 条缺失平台明确原因断言：`scripts/install.sh 缺失`
  - 3 条正向对抗用例：`scripts/install.sh 缺失`
  - 1 条：`install.ps1：存在（实现未落盘）`
  - 1 条：`install.sh：存在（实现未落盘）`
  - 2 条：`package.json：缺少 install-script:selftest 脚本登记` / `verify 未包含 install-script:selftest`
- 脚本自身语法检查：`bash -n scripts/install-script-adversarial.spec.sh` 通过（夹具可解析、可运行）
- 敏感信息门禁：`node scripts/check-secrets.mjs --all` 通过（0 leaks）；脚本不写裸 64 位 hex 常量，所有 sha256 运行时计算。
- 清理：全部夹具位于 `mktemp -d` 沙箱，`TRAP EXIT` + `rm -rf` 回收；未在工作区留下过程产物。
- 未改动 `scripts/install.sh`、`scripts/install.ps1`、业务代码、其他测试或 `package.json`；未 git commit。

## 4. 绿相验收判据（实现落盘后）

复跑 `bash scripts/install-script-adversarial.spec.sh` 必须 exit 0，且摘要应为 `PASSED=135 FAILED=0`（24 条恶意清单 × 4 条子断言 + 1 条缺失平台原因断言 + 3 条正向 × 4 条断言 + 1 大小写夹具自检 + 1 夹具自检 + 1 `/tmp/evil` 越界断言 + 16 ps1 静态 + 5 sh 静态 + 2 package 接线）。任何一条恶意注入未拒绝、既有 `pony` 被破坏、/tmp/evil 被写入、正向合法输入被误杀或 ps1 静态安全不变量缺失，均判红。
