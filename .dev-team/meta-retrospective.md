# 元复盘 · 历史会话队友/子智能体回填（history-agents-backfill）

> 上一波（tools/hooks 审核修复）的复盘正文保留在 git 历史（提交 `099dea8b`）；本文件按既有惯例
> 记录当前波次。

## 1. 通信拓扑与信噪比（Topology & Noise）

- 拓扑：Lead 只读侦察（含实测 `~/.local/share/PonyAgent/sessions.db` 809 个会话的 `spawn_teammate` /
  `subagent` 落库分布：仅队友 29、仅子代理 17、两者都有 16）→ 冻结契约
  `.dev-team/contract-history-agents-backfill.md`（契约 1 core 解析器 / 2 TUI / 3 桌面端 / 4 验收 + 写域表）→
  Protocol Agent 落空桩与签名 → Test Agent 三套红相 + 存档 `.dev-team/history-agents-red.log` →
  Lead `git commit 1c6830ec` 红相锚定 → Executor-Rust 与 Executor-Desktop **并行**绿相（写域正交：
  crates/** vs src-tauri+src/**）→ Lead Join Barrier 逐文件复核 + 独立复跑全部门禁 → ADR/账本/提交 `f058e8e5`。
- 信噪比：所有队友交付均为「文件清单 + 命令 exit code + 关键断言行」，无寒暄；Lead 对每份 diff 逐段读过，
  未采信自述（core 3 测试、TUI 4 测试、前端 6 测试均由 Lead 亲自复跑）。
- 重复劳动：前端全量 `npm test` 只跑一次（196 文件 / 1793 passed）；Rust 定点测试跑了两轮
  （绿相后一轮、size 修复后一轮），第二轮是门禁确认目的。

## 2. 门禁穿透与误杀率（Gate Penetration / False Negatives & Positives）

- 红相真实拦截：三套测试在空桩状态下全部失败且失败点即契约点（core 断言 `left: []` vs 期望
  `["protocol-agent","test-agent","subagent-ok","call_fail_1","antigravity"]`；TUI 4 条失败；前端 4/6 失败），
  修复后全绿，红→绿可归因到具体文件。
- `size:check` 抓出新增超限：Test Agent 的 `real_shape_traces` 262 行（阈值 200）。处置：让 Test Agent
  做**纯机械拆分**（断言/夹具/注释逐字不变，只提取 3 个分组函数），违规归零（0 new violation）。
- `rust:lint` 棘轮：`npm run rust:lint` PASS（2903/2945，新增 0）。注意：裸
  `cargo clippy -- -D warnings` 会在既有 `pony-protocol` 存量上判红（13 条），说明仓内口径必须走
  `npm run rust:lint` 基线门而非全树 `-D warnings`——这是本轮识别到的口径陷阱。
- 桌面端同步命令阻塞主线程：Executor-Desktop 按契约实现为同步 Tauri 命令，但底层
  `load_session_runtime_view` 同步读 SQLite + hydrate；Lead 复核时改为 `async` + `BlockingHelper::spawn`
  （ADR-0032 口径），并复跑 `tauri_command_surface`（3 passed）与 `check -p pony-agent --all-targets`（exit 0）。
- 误杀：`backlog-gate` 一度判红（`B1797419400001 in_progress 缺租约锁`）——实为本地残留空
  `backlog/.locks/` 目录触发的假红；移除空目录后 PASS。属门禁对「本地运行时目录存在与否」敏感，
  非本轮引入。
- 最终门禁：core `history_agents` 3 passed、TUI `history_agents` 4 passed、`drawer_history` 16 passed、
  `pony-tui --lib` 543 passed、`pony-agent-core --lib` 688 passed、前端全量 196 文件 1793 passed、
  `vue-tsc --noEmit` exit 0、`rust:lint` PASS、`size:check` 0 new、`placeholder:check` PASS、
  `version:check` / `adr:check` / `backlog-gate` PASS、`audit-diff` OK、`check-declaration` PASS、
  `contract:test-evidence` pass。

## 3. 分工契约与隔离有效性（Contract Isolation）

- 写域正交：Protocol（空桩+类型+签名 7 文件）→ Test（3 测试文件 + 2 处 mod 注册行）→
  Executor-Rust（core 解析器 / session_history / task_center / studio model 4 文件）与
  Executor-Desktop（tauri 命令 / team store / 团队面板 / 侧栏 4 文件）**零交集**，两路并行无冲突。
- 隔离缺口 1：Executor-Desktop 首次派生后连续 4 次 `Edit` 因未先 `Read` 拿 `content_hash` 被 CAS 拒绝
  （`fs_not_observed`）而熔断，**零改动产出**。处置：重新派发时把「每改一文件必须先 Read 并带
  expectedHash」写进初始 prompt，一次通过。教训：写型任务派发模板应内置 Read-before-write 纪律。
- 隔离缺口 2：Lead 首次 `backlog record` 复用了工作区当前批次（属他人 `core` 面，文件
  `20261220T154214Z-core-16ea.jsonl`），已撤回该行并 `batch new --surface tui` 重新登记到
  `20261221T061741Z-tui-c496.jsonl`。教训：v3 账本写前必须显式确认批次归属（`batch show`）。
- 证据完整性：契约文件、红相日志、ADR、账本批次、测试收据齐备。
- L3 独立对抗审查（Subagent 挂载，fresh context，收据 `.dev-team/review-join-history-agents.json`，
  `dev-review-lint.py --head f058e8e5` exit 0）：**verdict=PASS，无 BLOCKING，2 条 ADVISORY**。
  破坏性探针有效：把 core 的 `"spawnteammate"` 分支改成 `"__disabled"` 后 `history_agents` 测试红
  （exit 101），恢复后绿（exit 0，3 passed）——证明红相有鉴别力。
  - ADVISORY-1（已修）：`ensureHistoryAgents` 在 `await` 前就占用幂等位且 catch 不复位，一次瞬时失败
    会让该会话后续轮询**永久不再重试**。修法：catch 内回退 `historyAgentsSessionId = null`（只让成功占位），
    复跑前端 spec 6 passed + `vue-tsc` exit 0。
  - ADVISORY-2（登记不修）：TUI 测试里 `selectable_count`/`agent_picks` 在 live 全空夹具下恒为 0，
    该断言对「历史行被误分可选槽位」的回归无鉴别力。属测试强度问题（非行为缺陷），已登记为后续补强项。

## 4. 元协议迭代建议（Meta-Protocol）

1. **写型 teammate 派发模板内置 Read-before-write**：本轮唯一一次派生失败（`fs_not_observed` 熔断）
   完全可预防。建议 spawn prompt 模板默认包含「改文件前先 Read，带 expectedHash 改；CAS 冲突重新 Read」。
2. **`cargo clippy -D warnings` 与仓内 `rust:lint` 口径分离要显式告知队友**：派发 Rust 任务时应直接
   写「验证用 `npm run rust:lint`，不要裸跑 `cargo clippy -- -D warnings`（存量会判红）」，避免队友在
   存量债上反复打转。
3. **契约应显式声明 Tauri 命令的 async 要求**：本轮契约 3 只写了「新增命令」，没写「必须 async +
   `BlockingHelper`」，导致 Executor 产出同步命令、由 Lead 收口时返工。建议契约模板对「新增 Tauri 命令」
   增加一条硬性口径（读盘/读库一律 async 卸载）。
4. **账本批次归属前置校验**：`backlog record` 默认复用 `.state/batch` 会静默写进他人批次。建议在
   `record` 前打印批次 surface 与最近提交作者，或在 CLI 增加 `--require-surface` 硬校验。
5. **本波缺 L3 独立审查的处置**：建议在契约里对 bug-fix 级别定义「何时可省略 L3」的判据
   （例如：变更面 <10 文件且无并发/安全面 + 全部为纯读投影），避免「省略」变成默认。
