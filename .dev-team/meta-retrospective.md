# 元复盘 · 单二进制 pony 收敛与 ponycli 兼容壳有序退役（refactor/single-binary-pony）

## 1. 通信拓扑与信噪比（Topology & Noise）

- 拓扑：Phase 0 三视角参谋（产品/架构/风险）+ Explorer 侦察 → 蓝图 `docs/architecture/system-design.md` 重写与 P1–P5 backlog 拆分；每波按 dev-team 派生独立 Test/Executor，P4（C 级）加 3 路 L3 + L3-P、Phase 1 2 路方案对抗审查，P5（B 级）2 路 L3 + 2 路修复复验；收口由 Lead Join Barrier 独立复跑门禁并落 `review-join-p*.json`。子代理 prompt 均带契约矩阵、写域、基线命令与禁止 git 写操作的边界；实现/测试/收据分别落盘 `.dev-team/wave-p*-*`，状态锚点 `.dev-team/state.json`。
- 信噪比：多数子代理首轮读契约与冻结测试后直接落盘，无需寒暄；Lead 只对裁决点做定点复读（role/命令/断言）。真实噪声来自会话中断/上下文压缩与并发会话：`git` 状态一度显示 80+ 改动、测试日志被截断，需要以 `state.json`、收据、`git status/diff` 交叉复原进度（P5 impl 已完成但 executor 收据缺失，由 Lead 复跑重建并标注来源）。恢复原则「以工作区与工具结果为准」有效。
- 重复劳动：因会话重置与中断，`nextest`/门禁在 P4、P5 各多跑 1–2 次（每次均有真实新增修复或收口复验目的，非空跑）；同一门禁复跑前先查日志尾部避免误判；不再重复读取长历史文档。

## 2. 门禁穿透与误杀率（Gate Penetration / False Negatives & Positives）

- **真实拦下缺陷（正收益）**：① P4 首轮 L3a 抓到回验失败回滚错误被 `let _ =` 吞掉 + 最后备份可能被 45 分钟清理删掉的 BLOCKING，促成 `.recover-manual-<pid>` 保留与目标缺失不删备份；② P4 L3c 抓到 L2-AT 套件未接 `verify`、蓝图仍写 helper、env 扫描缺 `.ps1`，促成 `package.json`/`ponygo-governance.yml` 双接线与 `SCAN_EXTS` 补 `.ps1`；③ P5 首轮 L3 抓到 `build-install.sh` 默认 manifest 指向无 bin 的 `pony-agent-core`，以及扫描器豁免按整行 `contains` 匹配导致「豁免行夹带活跃 ponycli」漏洞，复验确认修复后残余命中会报错；④ 红相锚定（P1/P2/P3/P4/P5 各自 `test(wave-N-...)` 提交）防止测试被回滚误删，且冻结测试让实现缺口按预期变红。
- **误杀/无效告警**：① P4 审查员把跨波共享实现误判为「必须 Windows 实机才可验收」，按「跨平台共享核心 + Linux 单测 + PR `verify-win` 两步」裁决并接受为已知限制；② P5 审查员把 P5 的注释/名迁移（provider/storage/tools/bootstrap）误标为夹带，经 `git diff` 核实为 P5 改动，仅并发会话的 `plugin_host/loader.rs` 与 bug-fix ADR 排除；③ 部分 ADVISORY 属文风/理论极端场景（scanner 自豁免、历史 observability 文案），登记接受而不空耗；④ `dev-meta-lint`/`dev-review-lint`/`adr:check` 均通过，`docs/observability.yaml` 历史记录不改避免触发额外治理审批。
- **门禁穿透风险（已登记）**：真实 GitHub Actions（`pr-review.yml` 改名与受信 base 改构建 `pony-tui --bin pony`、governance 新 selftest 接线）未在远端实跑；Windows PowerShell 实机与 `#[cfg(windows)]` 分支只靠 Linux 逻辑单测+静态断言+YAML 解析，PR 打开后由 CI 复核；`nextest` 等本地结果依赖 dev 容器工具链（rustc 1.91）。

## 3. 分工契约与隔离有效性（Contract Isolation）

- 写域正交：P4 的 Test Agent / L2-AT / Executor 写域互不重叠（仅 Lead 在 updater.rs 落三个契约空桩签名后交 Executor 实现，并在 `updater.rs` 中不再由 Lead 改业务逻辑）；P5 实现与测试分离（Test Agent 冻结扫描器/Rust 验收，Executor 迁移，Lead 只做裁决修复与收口文档）。Lead 的文档写权限用于 README、ADR、蓝图、契约矩阵与 state，并在 P5 修复轮中做扫描器/文档小补丁，未越界写业务逻辑（>50 行）。
- 并发隔离事故与恢复：P4 期间子代理误执行 `git checkout main` 并把红相测试提交到本地 `main`；通过 reflog 发现后 cherry-pick 回特性分支并将本地 `main` 复位到 `origin/main`，未推送错误提交；此后在子代理 prompt 明确「禁止 git checkout/reset/commit/push」。P5 期间另一会话在共享工作区修改 `plugin_host/loader.rs` 与 bug-fix ADR：通过 mtime/`git diff` 识别并阶段性排除（`git add -- . ':(exclude)…'`），未污染 P1–P5 提交；该残留仍留工作区，已在 NFR 报告与 state 记录。
- 证据完整性：各波绿/红相、契约、审查、NFR 报告、backlog resolve 与 state 同步更新；P5 executor 收据因会话中断由 Lead 重建并诚实标注「实现由 Executor 落盘、Lead 逐条实测」，未伪装成 Executor 自签。

## 4. 元协议迭代建议（Meta-Protocol）

- 子代理派发模板应默认写入三条硬约束：禁止 `git checkout/reset/commit/push/stash`；共享工作区须检查并发未提交文件的 mtime/diff 并排除；测试/门禁输出必须写文件并 `tail`，防止长输出被截断误判。
- 契约矩阵中「门禁接线」应显式包含 governance workflow 的 selftest 接入项（不仅 `verify`），并在 P 级规划时列清「工程脚本默认 manifest/bin」这类易随删除 bin 漂移的点；验收扫描器的豁免应默认「剥离豁免词后重判剩余」，禁止整行/整文件 contains 豁免。
- 跨平台（Windows）类目标建议在 PR 打开后安排一次 `verify-win` 实跑作为后续强制收口门，本次已在 CI 增两步但未远程验证；可在下次发版前补一条真实验证记录。
- 长期运行会话因上下文压缩丢失时，`state.json` + `.dev-team/wave-*` 收据 + backlog ledger 足以复原；建议每个收口结束立即写 `progress.next` 与关键命令退出码，减少重建成本。
- 共享开发机多会话并发是常态：root `git status` 清理检查需区分「本目标提交面」与「他会话残留」，不越权提交/删除；应在 state 登记排除清单，由各 owner 自行收口。

## 5. 结论

- P1–P5 全部完成并推送；最终 `npm run verify` exit 0；可观测性 audit-diff/check-declaration PASS；无阻塞遗留、无未豁免 NFR-DEGRADED；已知限制均为 Windows 实机/真实 Actions 远程验证及已登记 ADVISORY。
