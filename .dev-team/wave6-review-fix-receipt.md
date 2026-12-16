# Wave-6 审查修复收据（session-model-selection 批次）

> 角色：review-fixer。分支 `feat/session-model-selection`（未切换、未 commit、未 push）。
> 上游判定：独立审查 `VERDICT: BLOCK`（5 项）。
> 本收据逐条对照任务 1-6，每条附机器证据（命令 + exit code + 关键输出）。
> 未改任何测试文件；未派生 subagent/teammate；未 git commit/push。

---

## 任务 1（CRITICAL）｜`reasoning_effort` 被静默丢弃 —— 已修

### 改了什么

`crates/pony-agent-core/src/agent/runtime/tool_exec.rs` `resolve_provider_for_session`：
会话级分支的第三个实参由 `selection.reasoning_effort`（整体替换）改为
`reasoning_effort.or(selection.reasoning_effort)`（显式优先、会话级只补缺）。
同时把该函数文档改写为「身份三维整体沿用入参」→「**身份**二维整体沿用入参，
**强度是独立维度**」，并删掉错误前提「`explicit == false` ⇒ 入参必为 `None`」。

### `.or()` 方向怎么确定的（不靠读文档，靠机器证据）

审查任务书自身有一处方向自相矛盾（先写 `selection.reasoning_effort.or(reasoning_effort)`，
后又写「正确写法应是 `reasoning_effort.or(...)`」）。故用**可执行实验**定方向：

```
$ cd /tmp && rustc -O orcheck.rs -o orcheck && ./orcheck
explicit.or(session)   = Some("explicit-high")
session.or(explicit)   = Some("session-low")
explicit.or(None)      = Some("explicit-high")
None.or(session)       = Some("session-low")
exit=0
```

- `Option::or` 语义 = 「左边有值取左边」。
- 目标语义 = 显式 `TurnInput.reasoning_effort` 恒优先，缺失才回落会话级。
- 因此左操作数必须是**显式入参**：`reasoning_effort.or(selection.reasoning_effort)`。
- 反方向 `session.or(explicit)` 实测返回 `session-low` —— 正是要消灭的「会话级残留
  覆盖用户显式指定」，故排除。

### 为什么这个前提原本是错的（保留在代码注释里）

`TurnInput.reasoning_effort`（`runtime/types.rs:84`）与 `provider_id`/`model_id` 是并列
独立字段；桌面端 `src/stores/runtime/orchestration.ts` 就是
`providerId: selectedProvider?.id ?? null` + `reasoningEffort: currentReasoningEffort ?? null`
两条互不依赖的赋值 ⇒ 「只设强度、不带模型」是合法输入，此时 `explicit == false` 且
`reasoning_effort == Some(..)`，旧代码会把它丢掉。

---

## 任务 2（MAJOR）｜per-call 归因「假真值」——**前提被代码证据推翻，未扩写域**

### 结论：failover 后记录的不是假真值；既不需要 A，也不需要 B，更不需要记 `None`

审查假设「换手到候选 provider 后，实际用的是 `candidate.model`」。逐条核代码后**不成立**：

| 证据 | 命令 / 位置 | 结果 |
|---|---|---|
| 全部 wire body 的 `"model"` 只读 `request.model` | `grep -rn '"model": request.model' crates/pony-provider/src/` | **10 处**（openai completions / responses / anthropic 全覆盖） |
| 没有任何一处覆写 body 里的 model | `grep -rn 'body\["model"\] *=' crates/pony-provider/src/ \| grep -v assert \| wc -l` | **0** |
| 候选 hop 收到的是**同一个 `request` 对象**（不重建） | `crates/pony-provider/src/provider/mod.rs:568,573` `hop_manager.decide_with_tools_single_hop(request, tools)` | 传的是原 `&ProviderRequest` |
| `candidate.model` 的唯一使用点 | `grep -rn 'candidate\.model' crates/pony-provider/src/` | 仅 `mod.rs:527` 的**日志字段** `provider_failover_skipped_cooldown`，从不进 wire |
| `ProviderManager::new(candidate)` 只换 `config` | `mod.rs:104-114` | 不改 request |

⇒ 换手改变的是 **endpoint / 凭证 / policy**，**不改变 wire 上的 model 字符串**。
调用点记的 `provider.model()` 与 `request.model` 同源（`context.rs:349` 等 6 处
`model: provider.model().to_string()` 构造请求），因此记录值就是**上游真实收到的模型**。

### 为什么不选 A / B

- **A（给 `ProviderDecision` 增「实际使用模型」字段）**：要先证明问题存在才能加字段。
  上表证明 wire model 恒等于主 provider model ⇒ 新字段只会**永远等于**既有值，
  是纯冗余的公开类型扩张（且要动 `crates/pony-provider/src/`，已超本任务写域）。
- **B（复用 `provider_source`）**：`ProviderDecision.provider_source` 是
  `"provider_decision"` / `"provider_followup_sync"` 这类**代码路径标签**，不含 model，
  推不出实际模型 ⇒ 不可行。

### 我实际做的（在本任务写域内，收口为「更严格的不变量 + 防假真值守卫」）

1. `stream_support.rs` `build_provider_call_cache_record` 的 `provider_model` 参数注释
   从「调用点必须传实际生效的模型（描述性）」改为**可复核的不变量**：写明上面 4 条证据
   （10 处只读 `request.model`、0 处覆写、候选复用一个 request、`candidate.model` 只进日志），
   让下一个人不必重跑这轮推理。
2. 新增 `normalize_provider_model`：`None` / 空白 ⇒ `None`（键缺席）。
   依据契约 C5「禁止空串占位」——空串是**看起来有值**的假真值，比 `None` 更坏；
   在单点收敛比要求 6 个调用点各自判空更难漏。这一条是真正的「防假真值」改动。

**取舍写进收据（任务书要求）**：我选择「用证据否定问题 + 收紧不变量与守卫」，
而不是「给 `ProviderDecision` 加冗余字段」或「一律记 `None`」。
理由：前者扩公开类型面解决一个不存在的问题；后者会把**已知的真值**丢掉，
反而降低归因能力（`C5` 测试 `c5_every_call_records_the_model_actually_used` 也会红）。

---

## 任务 3（MAJOR）｜ADR 与契约「文档说做了、代码没做」—— 已修

### 事实核对（先证明真不存在）

```
$ grep -rn "set_session_model_selection" src-tauri/ src/ crates/ docs/
（无输出）
```

`src/stores/providers.ts` 的 `selectModel`（1075-1092 行）实际只做：改
`provider.selectedModelId` / `registry.selectedProviderId` / `syncReasoningEffortFromCurrentModel()`
/ `scheduleRegistryPersist()` —— **零 invoke 调用**（`grep -rn "invoke(" src/stores/providers.ts`
无输出），且 `src-tauri/` 里**没有任何 `#[tauri::command]`** 可供复用。

### 文档修正点

`ADR .agents/notes/implemented/architecture/2026-12-15-session-model-selection-two-state.md`

1. 原「桌面端 `set_session_model_selection` IPC 是 fail-soft：失败不阻断选择，只记日志」
   → 改为**如实写明本批次未实现、下移 L2**，并给出三条结构性理由：
   目标仓无既有同类命令可复用、前端无独立消费者、`selectModel` 改的是**用户级偏好**
   语义本就正确；并显式记下「此前表述是文档先于实现的错误声明」，判定证据是 `grep` 零命中。
2. `Non-Goals` 段新增一条同名条目，绑定「随 L2 一起做」。
3. `L4` 段补 `provider_model` 的取值真值性说明（与任务 2 同一份证据），
   避免 ADR 与代码注释两处口径再次漂移。

`.dev-team/contract-matrix-session-model-selection.md`

4. §2 签名清单里 `src/stores/providers.ts` 那行 → 追加
   **`DEVIATION: 下移 L2`**，并写明「本批次该 IPC 不存在（grep 零命中）+ 不追加无消费者 IPC 面」。
5. §3 断言面 `C8`（桌面 fail-soft）同样标注 **`DEVIATION: 下移 L2`**，并说明
   「无断言对象，W2 未写该用例符合预期」——避免留一条永远绿不起来的假断言。

**没有**为了对齐文档而发明 IPC 命令。

---

## 任务 4（MAJOR）｜`docs/observability.yaml` 归属登记 —— 已补

### 改了什么

在 `docs/observability.yaml` 的 `note` 段落末尾追加本批次归属登记
（`【归属登记（2026-12-15）｜会话级模型选择两态 + per-call 模型归因…】`），四维逐条交代：

- **(1) 变更面**：枚举出 `provider_model` additive 字段（`serde(default, skip_serializing_if)`）、
  `PrefixMutationReason::ModelSelectionChanged`、`pony-protocol/src/model_selection.rs` 纯值域、
  `SessionModelSelectionRegistry` 进程内注册表（不落盘、无新 schema）、6 个记录构造点、TUI `save_view`。
- **(2) 真值性辩护**：把任务 2 的 4 条代码证据写进登记，明确「换手后记录的仍是真实发出值，
  不是假真值 ⇒ 不需要给 `ProviderDecision` 加字段」。
- **(3) 无新增取证面**：不新增日志事件名 / span / metric / enforcement_point；
  拒绝路径那条 `tracing::warn!(target: "model_selection")` 走既有 tracing 落点。
- **(4) 行为门**：列协议 8 例 / core 11 例 / TUI 2 例的文件与覆盖点，并注明提交信息须带
  `[decl-change-approved]`。

判定为 **N-A 的维度只有 metrics / logs**，且给了**结构性理由**（桌面/TUI/CLI 随进程启停，
无稳定可达的 `/metrics`，也不产生节点侧 fluentd 采集路径）——与文档既有维度声明同源，
不是为让门禁变绿而伪造。

### 验收（两条都 exit 0）

```
$ ~/.agents/skills/observability-onboarding/scripts/audit-diff.sh --decl-approved
[info] 声明变更已显式批准（--decl-approved 或 [decl-change-approved]）
[OK] audit-diff: 无越界实现、收口点完整
AUDIT_EXIT=0
```

注：不带 `--decl-approved` 时该脚本 exit 2 是**设计如此**（D1 规则：声明变更须显式批准，
防同一次提交削弱规则集自证清白）。本收据记录的是「内容合规」的判定，
批准动作由提交信息 `[decl-change-approved]` 承担。

```
$ ~/.agents/skills/observability-onboarding/scripts/check-declaration.sh .
  [PASS] metrics / tracing / logs / issues 四维
结论: PASS (exit=0)
DECL_EXIT=0
```

**过程中一次自伤已修正并留证**：首次插入时误把末尾已有的 TUI 字形归属登记覆盖掉。
发现方式：`grep -c "TUI 否定态字形收敛为单一"` 由 1 变 0。恢复后复核
`git diff --numstat docs/observability.yaml` = **`54  0`**（只增不减，零删除），
`grep -c "归属登记"` = 78（原名 77 条 + 本批次 1 条）。

---

## 任务 5（MINOR）｜`trim()` 判空却落原值 + 静默 return —— 已修

### 改了什么（`crates/pony-agent-core/src/agent/model_selection.rs`）

1. **删 `has_complete_identity`，改 `normalize_identity`**：判定与落值**同源**——
   校验通过后返回的是 `trim` 后的值（解构消费入参），不再出现
   「`"  p-a  "` 通过校验但注册表精确比较失配」。
   旧行为的实际后果写在注释里：`resolve_provider_selection` 按 `id` 全等匹配 ⇒ 带空白必然
   找不到 provider ⇒ 静默回落默认项，用户选择凭空消失且无任何线索。
2. **非法写入补告警**：新增 `warn_rejected_write`，`tracing::warn!(target: "model_selection")`
   记 `entry`（`set_pending`/`record_used`）+ `reason`（`empty session_id` / `incomplete identity`）
   + 身份形状（`provider_id_len` / `model_id_len`）。只记长度不记内容——拒绝原因已足以定位
   A1 类注入，不必把模型标识写进日志。
   `session_id` 空、身份空、纯空白、制表/换行四条拒绝路径均已覆盖。
3. **实施中撞到一条新增 clippy 债并已修**（不加基线、不放宽断言）：
   首版把 `normalize_identity` 写成借用，导致 `set_pending`/`record_used` 的
   `ModelSelection` 值参数「传值却未消费」→ `clippy::needless_pass_by_value` 新增 2。
   改成解构消费后仍剩 1（`normalize_identity` 本身传值未消费）。
   最终正解：`normalize_identity` 解构 `ModelSelection` 后再 `trim().to_string()`，
   形状信息在消费**之前**用 `IdentityShape::of(&selection)` 取出（`Copy`），拒绝分支即可留痕。

---

## 任务 6｜账本收口 —— 已完成

```
$ node scripts/backlog.mjs resolve B1797324014360 --evidence "L1+L4 交付：…；审查 5 项修复落地…；门禁 test 11 例 / check --workspace --all-targets / version:check / adr:check / backlog lint 全 exit 0"
[backlog] B1797324014360 已闭环（批次 20261215T094932Z-tui-8317）
[backlog] 租约已释放（原持有者 @me）
RESOLVE_EXIT=0
```

落盘证据：`backlog/log/20261215T094932Z-tui-8317.jsonl` 第 5 行 `{"kind":"resolve",...}`。

---

## 全部门禁（最后一轮，全部 exit 0）

| # | 命令 | exit | 关键输出 |
|---|---|---|---|
| G1 | `bash scripts/cargo-lane.sh test -p pony-agent-core --lib model_selection` | **0** | `test result: ok. 11 passed; 0 failed` |
| G2 | `bash scripts/cargo-lane.sh check --workspace --all-targets` | **0** | `Finished dev profile`（仅 1 条**既有** test 文件 dead_code warning，与本批次无关） |
| G3 | `npm run version:check` | **0** | `PASSED: All version files are synchronized.` |
| G4 | `npm run adr:check` | **0** | `verify-note: 全部通过` + 归档封印 121 条一致 |
| G5 | `node scripts/backlog.mjs lint` | **0** | `PASS（活跃 2 / 已闭环 387 / 批次 134 活跃 + 3 归档）` |
| G6 | `npm run rust:lint`（clippy 棘轮） | **0** | `新增/恶化 0` / `PASS`（首轮曾因我的改动 +2，已改代码消除而非改基线） |
| G7 | `audit-diff.sh --decl-approved` | **0** | `[OK] 无越界实现、收口点完整` |
| G8 | `check-declaration.sh .` | **0** | 四维 PASS |
| G9 | `cargo-lane test -p pony-protocol --test model_selection` | **0** | `8 passed; 0 failed` |
| G10 | `cargo-lane test -p pony-tui --test tui_suite model_selection_persistence` | **0** | `2 passed; 0 failed` |

### 已知非本批次问题（如实记录，不顺手改）

- `cargo fmt --check -p pony-agent-core` 报多处差异，**含 HEAD 版本已存在的**
  `tool_exec.rs` / `stream_support.rs` / `conformance.rs`（用 `git show HEAD:...` + `rustfmt --check`
  复核过 HEAD 版本同样报差异）。本仓无 fmt 门禁（`package.json` 无对应 script），
  属存量口径，未纳入本次改动范围。
- `check --workspace --all-targets` 的 `skill_invocation_alias_conflict.rs` dead_code warning 是存量。

---

## 写域合规

实际写入（全部落在授权写域内）：

| 文件 | 改动 |
|---|---|
| `crates/pony-agent-core/src/agent/runtime/tool_exec.rs` | +47 / -1（任务 1） |
| `crates/pony-agent-core/src/agent/runtime/stream_support.rs` | 任务 2：注释收紧 + `normalize_provider_model` 守卫 |
| `crates/pony-agent-core/src/agent/model_selection.rs` | 任务 5：`normalize_identity` + `IdentityShape` + `warn_rejected_write` |
| `.agents/notes/implemented/architecture/2026-12-15-session-model-selection-two-state.md` | 任务 3 |
| `.dev-team/contract-matrix-session-model-selection.md` | 任务 3（两处 DEVIATION） |
| `docs/observability.yaml` | 任务 4（+54 / -0） |
| `backlog/log/20261215T094932Z-tui-8317.jsonl` | 任务 6（工具追加） |
| `.dev-team/wave6-review-fix-receipt.md` | 本收据 |

**未触碰**：任何测试文件、`crates/pony-provider/src/`、`crates/pony-protocol/src/`、
`src/`、`src-tauri/`。未 git commit / push / 切分支。
