# 元复盘 · audit-p0-p2（fix/audit-p0-p2 @ 391eeddd + integrate/model-selection-l2-l3-on-main @ b0d22188）

## 1. 通信拓扑与信噪比（Topology & Noise）

- 本轮拓扑：Lead 直接承接用户指令 → 先建契约矩阵与任务板（T1–T4）→ Wave-1 并行派发 `executor-ci`（T1）与 `executor-rust`（T2），写域完全正交（`.github/scripts` vs `crates/`+`src/stores`），无写域冲突；Wave-2 原计划 `executor-ui`（T3）后因上游配额耗尽由 Lead 补位；Wave-3 集成合并（T4）因 `feat/model-selection-l2-l3` 被并发会话移入独立 worktree，改为在集成分支 `integrate/model-selection-l2-l3-on-main` 上完成，避免争抢他人索引/未提交改动。
- 信噪比：子代理首轮读取契约与任务板，无寒暄；收据统一放 `.dev-team/`。重复动作：对 `workflow`/`pr-review.mjs` 与 Rust/TS diff 各有一次 Lead 复核读取（裁决性抽验，非无新信息重复）；`cargo-lane test` 因 C12 回退、夹具路径、测试夹具缺 preferred 各重跑一次（均由真实失败驱动，归因明确）。
- Token 水位：T1/T2 各一轮长上下文；Lead 收尾补齐 T3/T4 + 门禁输出，未做无关全仓扫描。

## 2. 门禁穿透与误杀率（Gate Penetration / False Negatives & Positives）

- **门禁真实拦住了缺陷（正收益）**：T2 尝试按审计建议改 `active_default_model_selector` 回落首个 provider，既有两条测试（`explicit_model_in_pool_never_escapes_to_forbidden_provider`、`default_branch_inherits_host_or_falls_back_to_global_default`）立刻转红，暴露该「一致性优化」会破坏无显式默认时禁止逃逸智选池白名单的安全不变量；Lead 裁决否决 C12 并 `git checkout -- validation.rs` 回退，写进契约矩阵与 ADR。这是「测试守卫拦下错误优化」的实证。
- **被测试抓住的实现瑕疵**：TS 夹具读取在 vitest jsdom 下 `import.meta.url` 非 file scheme（改 `process.cwd()` 路径）；TUI 锚点测试夹具未设 preferred 导致 Preferred 视图为空（修夹具后通过）；集成分支 `ProviderModelConfig` 新增 `note` 字段导致两处测试构造缺字段（衍生补齐）。
- **假绿/穿透风险**：① 独立 Test Agent 与 L3 对抗审查因上游 429 限流未能执行，本轮审查收据如实标 `DEGRADED + self_signed=true`，未伪造独立证据；② 真实 GitHub Actions 的 `pull_request_target` + 双子目录 checkout + 本地 `git fetch` 路径仅做本地双仓模拟，尚未在远端实跑；③ ruleset 的 required checks 未自动添加 `Pony Agent Review`（属外部设置，ADR 给出命令）。上述三项须在 CI/人工补位。
- **误杀**：无；`audit-diff` 与 `check-declaration` 均 exit 0。

## 3. 分工契约与隔离有效性（Contract Isolation）

- 正交写域有效：T1 与 T2 并行期间 `git status` 显示各自文件互不重叠，没有覆盖/冲突。T4 的同名冲突（`backlog/log/20261215T135524Z-provider-2ffb.jsonl` add/add）根因正是历史两会话共用同一批次文件，本轮按「main 行 + 分支 dedup 行」合并并改用自己的新批次 `20261215T233549Z-general-53de`，避免再撞。
- 并发会话隔离：`feat/model-selection-l2-l3` 已被另一会话迁到 worktree `/home/dm/pony-agent-worktrees/model-selection-l2-l3` 且带未提交改动；本轮未触碰该 worktree/索引，而是在主工作区建 `integrate/model-selection-l2-l3-on-main` 完成合并与语义移植（含 `select_current_model` 会话级落盘移植），供其吸收。
- 信息下发边界：契约矩阵一次性提供 C1–C19 验收断言；T1/T2 未读彼此全文（仅共享契约）；Lead 对两个子代理产出均以 `git diff`+真实测试复核，未以自述放行。
- 角色覆盖缺口：Protocol Agent 未单列（由 Lead 契约矩阵替代），Reviewer/L3-P/L2-AT 未实际执行（配额）；建议后续在配额恢复后对 `.github/workflows/pr-review.yml` 做一次真 Actions 冒烟 PR。

## 4. 元协议迭代建议（Self-Evolving Protocol）

1. **上游配额熔断应作为一等团队事件记录**：`spawn_teammate` 返回 `delivery_state=driving` 不代表成功，首个 turn 仍可能 429 秒退。建议 `spawn_teammate`/`send_message` 失败结算时自动写 `.dev-team/quota-degraded.log`，Phase 5 据此判定「Lead 补位」并强制 `attestation.degraded=true`（本轮人工补记）。
2. **并发分支迁移感知**：派发 T4（「切回某分支」）前应先检查 `git worktree list` 是否已占用该分支；本轮靠报错发现。建议在 Lead 开波前校验步骤固化为脚本断言，并在任务板加 `branch_owner` 字段。
3. **契约改进应强制先跑不变量测试**：本轮 C12 说明审计建议不能直接当契约；建议 Protocol/Lead 写契约时标注「若该改动使既有安全测试转红即否决」，并在开波前由基线测试清单核对。
4. **独立验证不可省但可分级**：配额不足时允许 Lead 补位但必须 `verdict=DEGRADED + self_signed` 并在交付说明点名待复核面（本轮已执行）；建议 `dev-meta-lint.py` 将「存在 DEGRADED 自签收据时交付报告必须含未验证残留项」纳入机械检查。
5. **跨端契约夹具优先**：Smart-Route 的 Rust/TS 双端规则，本轮以 `tests/fixtures/smart-route-parity.json` 单真源收口；建议把该模式写进项目测试规范，凡「Rust↔TS 镜像逻辑」必须有共享夹具而非各自断言。
