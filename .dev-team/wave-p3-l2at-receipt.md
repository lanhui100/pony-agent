# wave-p3 L2-AT 对抗破坏测试收据（B1797495326626 · C-P3-6）

[L2-AT DEGRADED: 无新增IO面]
- P3 为发布脚本/契约测试面：无 HTTP/线程/定时器/锁注入面；对抗面为 workflow 文本篡改、缺失平台、畸形资产名/清单输入。
- 无 sleep / 无网络 / 无随机；临时目录用 mkdtempSync + afterEach rmSync 回收。

## 交付物
- `tests/cli-release-contract-adversarial.spec.ts`（14 用例，仅 import 现有导出）
- `.dev-team/wave-p3-l2at-receipt.md`（本收据）

## 红相执行（实现前基线）
- 命令：`npx vitest run tests/cli-release-contract-adversarial.spec.ts`
- 退出码：1
- 结果：14 tests | 8 failed | 6 passed（Test Files 1 failed）

### 失败用例（均为契约断言缺失，无语法/夹具/导出错误）
1. 正例对照：含 windows-x86_64 条目的 release.yml 在临时仓通过门禁 — 真值源尚未包含 windows-x86_64，problems 非空
2. 变异 A：删除 windows-x86_64 矩阵条目 ⇒ 门禁必须红 — 当前门禁返回 ok=true（真值源只要求 linux）
3. 缺 windows-x86_64（仅 linux-x86_64 + linux-aarch64）⇒ throw /必需平台/ — 当前未 throw
4. 只给 windows-x86_64（缺 linux-x86_64）⇒ throw /必需平台/ — 当前抛「未登记的平台」而非「必需平台」
5. windows 资产名必须以 .exe 结尾 — 当前无 .exe
6. platformFromAssetName 带 .exe 反解 — 当前返回 null
7. 合法 windows .exe 目录扫描收录 — 当前抛「未登记的资产」
8. 版本尾空格 / v 前缀 ⇒ throw — 当前 parseCliVersion trim/前缀宽容放行

### 红相已通过的对抗护栏（6）
- 变异 B（runner=ubuntu-latest）/ 变异 C（required=false）/ 变异 D（platform=windows-arm64）当前因矩阵漂移/NOT_PUBLISHED/未登记而红
- 大写 `.EXE` 与无 `.exe` 旧式 windows 资产名均抛 `/未登记的资产/`（fail-closed）
- windows 条目资产名缺 `.exe` 抛 `/资产名漂移|未登记/`（绿相预期精确为「资产名漂移」）

## 绿相预期
- 实现 C-P3-1..5 后全部 14 用例应转绿；重点确认：必需平台缺失统一抛「必需平台」、runner/required 漂移由 checkCliReleaseContract 检出、版本严格校验（拒绝尾空格/v 前缀）。
- 未 git commit。
