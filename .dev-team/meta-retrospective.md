# 元复盘 · TUI 工坊模式（Studio）输入框无法正常输入信息（tui-studio-composer-input）

## 1. 通信拓扑与信噪比（Topology & Noise）

- 拓扑：Lead 只读侦察（初始根因定位）→ Protocol Agent 冻结契约矩阵（`.dev-team/contract-matrix-studio-composer-input.md`）与 NFR 基准 → 独立 Test Agent 写红相验收测试（7 用例，黑盒 TestBackend）→ Lead 锚定红相提交 c1ffcc9a → Executor 在 `crates/pony-tui/src/tui/studio/render.rs` 的 `render_studio_composer` 做最小修复 → Lead Join Barrier 复跑全量测试/体积/clippy → 独立 L3 subagent 复核 → 收口。
- 信噪比：子代理交付均为可直接核验的文件与摘要（路径 + 退出码 + 通过数），无寒暄；Lead 对关键断言做过定点复核（`render_text.rs:345` 的字符索引注释、红相日志的失败摘要）。过程中一度出现 Test Agent 按契约重写测试（5→7 用例）与 Executor 修复并发，导致红相日志被覆盖，由 Lead 用修复前源码临时复跑重新取得 1 passed/6 failed (exit 101) 的物理红相并恢复修复版。
- 重复劳动：因为共享工作区同时存在另一会话的未提交改动（`event_loop/host_events.rs`、`render/metrics.rs`、`studio/model.rs`），所有 git 暂存均按 hunk 拆分，只提交本方 3 个文件；未发生跨会话串改。全量 `cargo test -p pony-tui` 复跑 2 次（均为门禁确认目的）。

## 2. 门禁穿透与误杀率（Gate Penetration / False Negatives & Positives）

- 红相真实拦截：7 用例在修复前 1 passed / 6 failed（exit 101），CJK 输入不可见、混排截断、软折行只显 3 行、光标列断言失败；修复后 7 passed / 0 failed（exit 0）——红→绿可归因。
- 独立 L3 审查 PASS + 2 条 ADVISORY（state 账本在提交时未更新、测试文件为 Test Agent 重写后随修复提交）；方案对抗审查 PASS + 4 条 ADVISORY（契约 80x24 示例低于 STUDIO_MIN_WIDTH=100、C2(b) 宽度与算术示例偏差、NFR 文本同；实际测试已用 120x32 修正）。
- 未误杀：修复面仅 `render_studio_composer` 18 行（9 insertions/9 deletions），未改 `layout_input` 语义；全量 `cargo test -p pony-tui` 全绿（509 lib + 529 integration + 其余套件，0 failed），`check-file-size` 0 new violation，clippy-baseline PASS（2937/2945，0 new）。

## 3. 分工契约与隔离有效性（Contract Isolation）

- 写域正交：Protocol Agent 仅 `.dev-team/contract-matrix-studio-composer-input.md` + `.dev-team/nfr-baseline-studio-composer-input.json`；Test Agent 仅 `crates/pony-tui/tests/studio_composer_input_contract.rs` + `.dev-team/red-phase-studio-composer-input.log`；Executor 仅 `crates/pony-tui/src/tui/studio/render.rs`。Lead 只写 `.dev-team/` 规划产物与提交（唯一 git 写主）。
- 共享工作区隔离：另一并发会话正在改 `studio/model.rs` 等 4 个文件（未提交）。Lead 用 `git diff` 的 hunk 头区分归属，用 `git apply --cached` 仅暂存本方 `render_studio_composer` 的 3 个 hunk（18 行），测试/状态文件定向 `git add`，提交前 `git diff --cached --stat` 物理复核（3 文件）。未 `git add .`。
- 证据完整性：红相日志 `.dev-team/red-phase-studio-composer-input.log`（复跑版）、`.dev-team/review-l3-studio-composer-input.json`（dev-review-lint exit 0）、`.dev-team/review-plan-studio-composer-input.json`（exit 0）、`.dev-team/state-studio-composer-input.json` 齐备。

## 4. 元协议迭代建议（Meta-Protocol）

- 红相日志必须由 Lead 在锚定后立即快照留档（`cp` 到日期戳），避免 Test Agent 后续重写/重跑覆盖；测试 Agent 重写后须由 Lead 重新确认红相并重新锚定。
- 契约矩阵里的示例尺寸必须写入前先按 `studio::is_active_for_size` 的门槛（≥100×12）机械校验，避免 80x24 这种不可达示例（本轮 4 条 ADVISORY 全源于此）。
- 并发工作区的 hunk 归属拆分可用「按 diff hunk 头文本过滤 + git apply --cached」的标准脚本化流程（本轮手工完成），建议沉淀成脚本。
- 共享工作区下 `git stash --keep-index` 会连别会话改动一起 stash，禁止使用；改用 hunk 级暂存 + 提交前 `git diff --cached --stat` 机器收据。

## 5. 结论

- 任务达成：studio composer 的字符/字节索引混用已修复（`render_studio_composer` 统一 `Vec<char>` 字符索引），红转绿，全量测试/体积/clippy 门禁通过，独立 L3 审查 PASS。无阻塞遗留。
