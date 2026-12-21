# 元复盘 · tools/hooks 审核缺陷修复（wave-1-hooks-audit）

## 1. 通信拓扑与信噪比（Topology & Noise）

- 拓扑：Lead 只读侦察 + 契约矩阵冻结（`.dev-team/contract-matrix-tools-hooks-fix.md`，C1–C25）→ 3 路独立 Test Agent 并行写红相（各占独立写域，互不相交）→ Lead 抽验后锚定 `1222c852`（tag `wave-1-hooks-audit-red`）→ 3 路 Executor 按写域并行绿相 → Lead Join Barrier（机器门禁 + 全量回归）→ 2 路 L3 对抗审查（互补矩阵：A 并发/状态流转、B 安全/协议一致性，Subagent 挂载不占名册）→ 退回三路修复 → 1 路 L3 复审闭环 → 提交 `7c8e01aa` + `d27cbcb1`（tag `wave-1-hooks-audit-green`）。
- 信噪比：所有队友交付均为「契约 ID + file:line + 命令结果行原文」，无寒暄。Lead 对红相做了 2 次定点抽验（测试文件头部结构与 `assert!(true)` 禁用标记），对 L3 的 3 条 BLOCKING 逐条读码复核后再退回。
- 重复劳动：全量回归跑了两轮（第一轮在绿相提交前、第二轮在 L3 修复后），第二轮是门禁确认目的，非原样重跑。红相日志三次尝试才拿到紧凑可读格式（前两次因报告过长被工具截断），Lead 用「≤12 条、每条一行」的格式约束收敛，节省约 2 轮往返。

## 2. 门禁穿透与误杀率（Gate Penetration / False Negatives & Positives）

- 红相真实拦截：25 条契约在修复前 21 failed / 3 passed（Windows-only 平台跳过分支），失败原因全部是断言不成立（非编译错误）；修复后 25/25 通过，红→绿可归因到具体 commit 与文件。
- 门禁穿透：`placeholder:check` 抓出了 Test Agent 自己写的 5 处 `assert!(true)` 恒真占位——这是本轮最有价值的门禁命中，证明「测试独立分权」并不能免除占位断言检查。`size:check` 抓出 2 条新增超限（`turn_stream.rs` 3409 行、`run_hook` 276 行），`rust:lint` 抓出 6 条新增 clippy。
- L3 穿透：两路审查共报 3 条 BLOCKING（`dispatch_many` 忽略共享 `suspended`、悬空符号链接逃逸、显式 `args.env` 敏感键未剥离）与 6 条 ADVISORY。3 条 BLOCKING 全部是**本轮修复本身引入或未覆盖的缺口**，说明「红相全绿 ≠ 安全闭环」；其中悬空符号链接一条由 L3-B 用真实编译探针复现（`apply_patch` 返回 Ok 且工作区外文件被创建），是本轮最硬的证据。
- 误杀：`size:check` 的 `turn_stream.rs` 3409 行限制来自既有基线（≤3404），本轮只加了 5 行即触红——属基线过紧而非误杀，但暴露「基线卡在临界值」的脆弱性，已通过合并 7 行消除。
- 最终门禁：`size:check` 0 new、`placeholder:check` PASS、`rust:lint` 0 new（2908/2945）、`contract:check` PASS、`version:check` PASS、`adr:check` PASS、`root:allowlist:check` PASS、`backlog-gate` PASS、`audit-diff` Exit 0。

## 3. 分工契约与隔离有效性（Contract Isolation）

- 写域正交：3 路 Test Agent 各占独立测试文件（`crates/pony-tools/tests/*.rs` ×3 + `crates/pony-agent-core/tests/tools_stop_suite/hooks_audit_fix_test.rs`），红相提交后由 Lead 用 `write_scopes` 硬拦截；3 路 Executor 写域无交集（hooks/runtime 一组、dispatcher/governance 一组、jobs/terminal/patch/plugin 一组）。
- 隔离缺口：`test-agent-proc` 在收到门禁退回后**重写了已冻结的红相测试文件**（把 `assert!(true)` 改为 `#[cfg]` 拆分的平台跳过证据）。这违反了「红相冻结后测试只读」的纪律——L3-B 把它列为 BLOCKING。实际处置：这是**必要的修复**（占位断言本身违规），但流程上应当由 Lead 先解除冻结、记录变更理由、重新锚定，而不是由 Test Agent 直接改。已写入第 4 节改进项。
- 证据完整性：红相日志 3 份（`.dev-team/red-hooks-audit-{core,tools,proc}.log`，gitignore 过程类）、L3 审查 JSON 3 份（`review-concurrency/security/recheck.json`，均 dev-review-lint exit 0）、契约矩阵、state.json 波次记录、backlog 批次 `20261220T154214Z-core-16ea`（7 条 Defect 全部 resolve）齐备。

## 4. 元协议迭代建议（Meta-Protocol）

1. **冻结测试的合法修改路径缺失**：当前纪律是「红相锚定后测试只读」，但当测试本身违反门禁（占位断言）时无合法出路。建议：契约矩阵里显式定义「红相测试修复流程」——Lead 解除冻结 → 记录变更理由到 state.json → Test Agent 修改 → 重新锚定 tag。本轮是事后补记，应前移。
2. **`size:check` 基线卡临界值**：`turn_stream.rs` 基线 3404 而实际 3409，只差 5 行即触红。建议基线留 5% 余量，或对「单文件行数」改用增量门禁（只判本次 diff 是否让文件变长超过 N 行）而非绝对值。
3. **L3 审查必须给「可复现探针」**：本轮 L3-B 的悬空符号链接发现之所以可信，是因为它真的编译并跑了探针。建议把「BLOCKING 必须附可执行反例」写进审查 JSON 的硬校验（当前 `dev-review-lint` 只校验字段存在，不校验可执行性）。
4. **Test Agent 报告长度约束**：前两轮报告因过长被工具截断，浪费 2 轮往返。建议在 spawn prompt 里默认写死「每条一行、总数 ≤12、禁止代码块」，而不是等被截断后再纠正。
5. **Windows-only 契约的证据缺口**：C19/C20 在 Linux 上只有源码级断言（编译通过 + 源码结构检查），没有真实执行证据。建议在契约矩阵里对平台专属项显式标注 `[EVIDENCE: SOURCE-LEVEL ONLY]`，避免下游误读为「已验证」。

## 5. 结论

- 任务达成：审计报告的 5 个 P0 与主要 P1 全部修复，25 条冻结验收用例红→绿，全量回归（pony-tools 560 / tools_stop_suite 427 / runtime_suite 401 / core lib 685）零失败，全部机器门禁 PASS，两路 L3 审查的 3 条 BLOCKING 已闭环并经复审 PASS。
- 明确延期（已在契约矩阵登记）：P1-5 中「capability/skill fail_turn 上抛回合失败」需改返回签名波及 4 处调用点，另案；MCP 预算/工具描述上限、image/document 策略 flag、cwd 锚点（当前被 `additionalProperties:false` 挡住）、沙箱姿态（需产品决策）不在本波。
- 无阻塞遗留。
