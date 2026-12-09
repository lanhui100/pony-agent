# 元复盘 · `skill-invocation-routing`（点名技能即加载）

> 范围：2026-12-09 单会话交付，B 级（跨 3 crate + 提示词契约 + runtime 注入 + 测试面，含安全边界）。
> 名册峰值 4 常驻（Lead / Protocol / Test / Executor）+ 4 子代理（Gate-1 架构、Gate-1 安全、Gate-2 复核、实现级审查）。
> 审查收据：`.dev-team/review-plan-v1.json`（Gate-1 FAIL 原始记录）、`.dev-team/review-plan.json`（两轮裁决后 PASS 放行）、`.dev-team/review-code-p0p1.json`（实现级 FAIL + 处置）。

## 1. 通信拓扑与信噪比

**事实**：三个 teammate 全程按「命令 + exit code + 文件 + 未决项」回报，没有过程性吹捧。Lead 侧共 drain 约 20 条 inbox，其中 4 条被 provider 压缩（`provider_followup_size_guard`，head/tail 截断），两次导致 Lead 只看到半截结论（protocol 的 F-1..F-6 与 exec 的 P1 收口各一次）。

**重复命令率**：`runtime_suite` 全量跑了 4 次（exec P0/P1/P2 + test SP9），每次约 3 分钟；`cargo-lane` 冷编复用后每次 0.4s 起。真正昂贵的重复是 `rust:lint`（exec 修完 1 次 + Lead 复验 1 次），属「独立收据 vs 重复计算」的取舍，保留。

**Token 效率**：最划算的一笔是实现级审查（1 个只读 subagent、约 40 分钟）抓出结算通知伪造 BLOCKING —— 这条在设计与实现两侧都没被发现，只靠"读代码 + 找可达路径"才暴露。最不划算的是 Gate-1 第一轮同时派 2 路（架构 + 安全），两路结论高度重叠（都在 64KiB 预算与门控上），本可先 1 路扫全再定向复核。

**事故**：Lead 早期用 `ls .dev-team` 一次打屏 300+ 历史文件（约 15KB），与上一波复盘记录的同类失误重复，属**未吸取历史教训**。

## 2. 门禁穿透与误杀率

**true positive（真实拦截）**：

1. Gate-1 架构面抓出「三条强制语义放技能目录 header，而目录在 window<32768 时整段不渲染」——这条如果放过，交付会在小窗口会话里完全失效，测试却全绿。
2. Gate-1 安全面抓出「注入进 developer `system-reminder` 可被 SKILL.md 正文闭合」——`wrap_system_reminder` 只 trim+拼接不转义，属真实提示词注入面。
3. Gate-1 第二轮抓出「64 KiB 绝对上限在 32k 窗口占输入预算 71%，会触发历史清空且溢出自救无法收缩」。
4. Gate-2 实现级审查抓出「结算通知由模型撰写 description，落成 user 消息后可伪造手势」——只在阅读 `orchestration.rs` 的派发链路时才可见。
5. clippy 棘轮首轮 6 条新增（`fn_params_excessive_bools` 等），全部直改清零，没有抬基线。

**false positive（误杀/假红）**：

1. `tools_stop_suite` 的 `wave62_tool_cancel::c2` 一度被判为本波回归；exec 用**限定路径 stash → 基线复跑 → 立即 pop** 证明是主干既有红（`git stash list` 空、`git status` 回到改动态）。
2. `teammate_git_identity_test::host_session_injects_no_identity` 是**环境假红**：进程带 `GIT_AUTHOR_NAME=teammate:exec-core` 时该用例必红；反过来加 `PONY_TEST_KEEP_GIT_IDENTITY=1` 又会制造这条假红，正确解法是 `env -u GIT_AUTHOR_NAME …` 清理。
3. 两条 ADVISORY（`/dev-team，` 不命中、中和漏 CDATA）首轮被审为"可后续"，Lead 判断它们直接影响中文用户命中率与注入面，当轮就修了——属于审查分级偏松。

**流程穿透（自省）**：

1. **Gate-1 时序**：P0 已在实施后才完成 Gate-1 审查（`review-plan.json` 是在 P0 绿之后落的）。补救是 P1/P2 全部按 v3 重做，但时序属流程违约，本波未做「无 PASS 收据禁止任何 src 写入」的机械阻断。
2. **L2-P 写域缺口**：Protocol Agent 认领了 P0-Doc 任务，但 `write_scopes` 未包含 `.dev-team/contracts/system-prompt-v2.md`，被 `write_scope_denied` 卡住后释放任务；最终由 Lead 代执行机械同步。契约唯一编写方的形式被打破。
3. **`scripts/cargo-lane.sh` 缺陷**：agent-team 注入 `GIT_AUTHOR_*` 时拼出非法 `env -u`（exit 127），所有 teammate 都靠 `PONY_TEST_KEEP_GIT_IDENTITY=1` 绕过，已入账 `B1796819716190`。

## 3. 分工契约与隔离有效性

**写域纪律**：声明写域与实际 diff 的比对无静默越界；3 次扩展全部**事前报备 + Lead 追认**（`tools/misc.rs`、`tui/slash_dispatch.rs`、`turn_stream.rs`+`turn_sync.rs`+`turn_flow.rs`+`orchestration.rs`）。这是本波最健康的一面：Executor 没有偷改测试，也没有在写域外做顺手重构。

**测试独立分权有效**：Test Agent 先写红相（P1 阶段是**编译期红**：`E0432` 缺 `render_skill_content` 与 `agent::skill_invocation`），Executor 实现后才转绿；并且 Test Agent 用"仓外参考实现跑同一组断言 1 passed"证明断言不是永红。这比"写完代码再补测试"强一个量级。

**隔离不足**：

1. `.dev-team/` 是共享目录，Protocol 与 Test 的 `write_scopes` 交叉（看板告警 2 次），实际靠"各自只碰自己的文件名"避免冲突，属人肉约定。
2 . 契约文档（`contracts/system-prompt-v2.md`）、提示词字节断言（`context.rs:2832`）、SP9 阈值（`tests/.../system_prompt_contract.rs`）、冻结文档（`.dev-team/contracts/*`）四处必须同一次改动同步，本轮分散在 3 个角色，Lead 手工对齐了 2 小时。

## 4. 元协议迭代建议（对 dev-team skill 本体）

1. **Gate-1 机械阻断**：把「`review-plan.json` 存在且 `verdict==PASS` 且 `dev-review-lint` exit 0」做成写前硬门（例如一个 pre-write hook 或 lane 包装），而不是只写在 SKILL 文字里。本波的时序穿透就是没有这条机械门。
2. **write_scopes 支持文件级 + 目录级混合声明**，并给 `.dev-team/` 定义子命名空间约定（`<task-slug>/*.md`），避免"共享目录靠人肉避让"。
3. **任务创建时强制校验 write_scopes 覆盖产出物**：Protocol Agent 被卡在 `contracts/system-prompt-v2.md` 就是任务描述与写域不一致；建议 `team_task_create` 增加"产出物路径必须落在某个 write_scope 内"的自检。
4. **teammate 回报统一结构化摘要**（JSON：`{task, commands:[{cmd,exit}], files, blockers}`）：本轮 4 次 inbox 被压缩丢失细节，Lead 只能靠再问一遍补全，直接吃 token。
5. **实现级审查应固定为「设计审查之后的第三关」**：本波最贵的两个 bug（结算通知伪造、标点终止集）都只在这一关发现；SKILL 目前只要求"方案对抗 + 阶段 Reviewer"，没有规定必须审实现 diff。
6. **审查分级要给"用户命中率"维度**：`/dev-team，` 这类中文标点场景被首轮判为 ADVISORY，但它直接决定中文用户能不能触发——建议在 rubric 里把"影响真实用户输入形态"列为至少 P1。
7. **subagent 输出需要完整落盘**：`list_agents` 只回 `output_preview`（约 800 字），审查 JSON 的 findings 全量拿不回来；建议 subagent 支持写结果文件（本轮靠 Lead 从 preview 重建 `review-code-p0p1.json`）。
