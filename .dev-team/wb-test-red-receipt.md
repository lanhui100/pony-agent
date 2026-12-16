# W-B（L2 hop 边界重解析）· Test-B 红相收据

- 批次：`model-selection-l2-l3` / 波次 **W-B**
- 角色：Test-B（只写测试，**未改任何生产代码**）
- 分支：`feat/model-selection-l2-l3`（未切分支、未 commit、未 push、未派生子代理）
- 写域：`crates/pony-agent-core/src/agent/model_selection/tests.rs`（追加，未改动已有 11 例）、`.dev-team/`
- 测试命令：`bash scripts/cargo-lane.sh test -p pony-agent-core --lib model_selection`
- 采集时间：2026-12-15 23:2x（本机 lane，`test-threads=4`，含 cgroup 护栏）

## 0. 结论速览

| ID | 测试函数 | 红相形态 | 判定 |
|---|---|---|---|
| B1 | `b1_hop_boundary_selection_change_switches_next_hop_model` | **断言失败** | 🔴 真实缺陷 |
| B2 | `b2_unchanged_selection_keeps_next_hop_on_same_model_and_endpoint` | 已绿 | ✅ 零变更锁成立 |
| B3 | `b3_unwired_registry_is_fully_skipped` | 已绿 | ✅ 未接线跳过成立 |
| B4 | `b4_record_used_retires_to_last_used_selection` | **断言失败** | 🔴 真实缺陷（部分面不可判别，见 §4） |
| B5 | `b5_failed_rebind_falls_back_to_previous_provider_without_breaking_turn` | **断言失败（turn 走 failed）** | 🔴 真实缺陷 |

合计：13 passed / 3 failed / 0 ignored（原有 11 例全绿，新增 5 例中 2 绿 3 红）。

**重要前提**：W-B 生产实现**已经在树上**（`turn_prep.rs::rebind_provider_at_hop_boundary`、
`turn_stream.rs` 循环头插入点、`retire_session_model_selection`）。所以这三条红
**不是「实现未落地」的预期红，而是实现落地后仍然失败的真实缺陷**。

---

## 1. B1 · hop 边界变化未在「下一跳」生效（滞后一跳）

**红相输出**

```
---- agent::model_selection::tests::b1_hop_boundary_selection_change_switches_next_hop_model stdout ----
thread '...b1_hop_boundary_selection_change_switches_next_hop_model' panicked at
  crates/pony-agent-core/src/agent/model_selection/tests.rs:1086:5:
  left: "m-a"
 right: "m-b"
```

**断言原文**：hop1 出站 `model` 必须是 `m-a`（前提），hop2 出站 `model` 必须是 `m-b`。
实际两跳都是 `m-a`。

**根因（读码定位，非猜测）**

契约 §2.2 指定插入点是 `turn_stream.rs` 的 `loop {` 开头，实现照此落地：

```
turn_stream.rs:712  loop {
turn_stream.rs:716      if let Some(rebound) = self.rebind_provider_at_hop_boundary(...)
```

但 `handle_stream_tool_turn` 的循环体结构是：

```
循环头 rebind  →  执行本批工具  →  发 followup 请求（= 用户眼中的「下一跳」）
```

工具执行（用户切模型的时刻）发生在 rebind **之后**，而同一轮迭代的 followup
请求发生在 rebind 之后、**不再经过 rebind**。于是：

- 迭代 1：rebind 看到 pending=`m-a`（= 当前）⇒ skip；工具执行时写入 `m-b`；
  followup 用 `m-a` 发出 → **这就是 hop2，用的是旧模型**。
- 迭代 2：rebind 才看到 `m-b` ⇒ 重绑 —— 但此时已经没有下一次请求了。

即实现的重解析**晚了一整跳**，正好是契约 §2.5 B1 要求「下一跳生效」的反面。
`turn:model-selection-rebind` 日志在本用例里一次都没出现（只有 `-skip`），
`turn:hop_complete` 只有 1 次，印证 followup 从未用新 provider 发出。

**修法方向（给 Executor-B，我未改代码）**：重解析必须发生在
「工具执行之后、followup 请求之前」，而不是（或不仅是）循环头。最小改动是在
followup 派发前、`prior_batches` 已闭合的位置再调一次同一函数；
或把 rebind 移到「批执行完成 → followup 之前」这一段。

---

## 2. B2 · selection 未变化时零变更（已绿，说明为什么本来就会绿）

**输出**：`ok`

**为什么本来就会绿**：本用例 registry 里写的是与首跳实际使用完全一致的选择
（`m-same`），rebind 的「resolves-to-current」分支必然命中
（日志实测出现 `rebind-skip reason=resolves-to-current`），因此 provider 不被替换。
这条锁的是**防过度修复**：若 Executor 为修 B1 而改成「每跳无条件重绑」，
这条会因端点/模型漂移或额外重建而红。它当前绿是**正确的绿**，不是假绿。

**观测面说明（照任务书要求写明）**：`ProviderManager` 的重建次数在公开 API 上
无读口，因此本条不断言次数，而是断言出站证据——两跳同模型 + 两跳都到达同一回环
服务（端点未变）。不断言「resolver 被调用几次」：turn 级本来就有多处解析点
（`prepare_turn`、`resolve_governed_turn_context`），次数不是重建的可靠代理。

---

## 3. B3 · registry 未接线 ⇒ 完全跳过（已绿）

**输出**：`ok`

**为什么本来就会绿**：`rebind_provider_at_hop_boundary` 第一段就是
`let registry = self.model_selection.as_ref()?;` —— 未接线时整段直接返回 `None`。
这是既有代码的短路，不需要 B1 修复就成立。断言面为「两跳都用解析器默认模型
`m-registry-default`」+ `turn:completed`，覆盖了「未接线不得阻断多跳 turn」。

---

## 4. B4 · record_used 退休语义（红，但覆盖面需如实标注）

**红相输出**

```
---- agent::model_selection::tests::b4_record_used_retires_to_last_used_selection stdout ----
thread '...b4_record_used_retires_to_last_used_selection' panicked at
  crates/pony-agent-core/src/agent/model_selection/tests.rs:1247:5:
  left: Some("m-b")
 right: Some("m-a")
```

**含义**：turn 结束后 `registry.current()` = `m-b`（pending 值），
而本轮**最后真实出站**的模型是 `m-a`。二者不等 ⇒ 退休没有按「真实使用」记账。

**根因**：`retire_session_model_selection` 的调用点是
`turn_stream.rs:1139`，判据是 `hop_applied_selection`。而该槽位只在
**rebind 成功**时被赋值（`turn_prep.rs` 的 `*applied = Some(selection)`）。
本用例里 rebind 因 B1 的滞后只走到 skip 分支，`hop_applied_selection` 为 `None`
⇒ 退休整段被跳过。所以 B4 的红**主要继承自 B1**。

### ⚠️ 本条无法真断言的部分（如实说明）

任务书要求的「内部 pending 已清空」**在本波写域内不可真断言**：

- 两态状态只经 `current()`（= `pending ?? last_used`）对外可见；
- `fold_pending` 与 `fold_retired` 在「pending 非空」时对 `current()` 的影响恒等；
- 加 `#[cfg(test)]` 读口只能读到被断言逻辑自身污染的状态，且任务书禁止改生产 API。

因此本条改断言**定义性后果**：`current()` 必须等于「最后真实出站模型」（取值来自
出站请求体，不取自 registry 自述）。

**这条能抓住**：退休完全缺失 / 记错值（只要 pending 最终值 ≠ 最后出站模型）。
**这条抓不住**：pending 最终值恰好等于最后出站模型时，「已退休」与「pending 残留」
不可区分。这类缺陷只能靠 review 调用点存在性（`retire_session_model_selection`
是否被 hop 循环真实调用），不是本用例的覆盖 —— 已在测试文档注释里同样标注。

---

## 5. B5 · 重解析失败 fail-soft（红：失败把整轮拖挂）

**红相输出**

```
---- agent::model_selection::tests::b5_failed_rebind_falls_back_to_previous_provider_without_breaking_turn stdout ----
thread '...b5_failed_rebind_falls_back_to_previous_provider_without_breaking_turn' panicked at
  crates/pony-agent-core/src/agent/model_selection/tests.rs:1341:5:
  B5: 重解析失败不得中断 turn（未观察到 turn:completed）
```

**伴随日志（关键证据）**

```
[wb-test] 未知 provider Some("p-ghost")/Some("m-ghost") 解析为不可用 selection（模拟凭证缺失）
[pony-runtime] turn:model-selection-rebind provider=p-a->p-ghost model=m-a->m-ghost
               protocol=openai-completions->openai-completions family_changed=false transcript_rebuilt=true
[pony-provider] followup:error provider p-ghost missing API key; please save a key in the model configuration page (field: MODEL_SELECTION_TEST_KEY).
emit turn:failed ... turn=turn-wb-b5 phase=Some("failed")
```

**根因**：`rebind_provider_at_hop_boundary` 只把「跨协议族且转录重建失败」
当作失败（`family_changed` 才 `return None` 保留旧 provider）。**解析出不可用的
selection（缺凭证 / 空 endpoint）完全不在失败判定里**：它被当成成功重绑返回，
于是后续请求带着坏 provider 发出 → provider 层报 missing API key → turn failed。

这正是契约 §2.5 B5 / §2.6 BA1 要防的：「新 provider 解析失败（如凭证缺失）⇒
保留旧 provider 继续，记 warn，turn 不中断」。实现缺的是**可用性校验**
（`api_key` 为 `None` 且 auth 需要 key / `base_url` 为空 ⇒ 视为解析失败）。

**这条为什么必须造两次工具 hop**：契约插入点在 `loop {` 开头，首跳 decision 在
进入循环之前，所以 rebind 最早只在**第二次**迭代生效。只造一次工具调用时
循环只跑一轮、rebind 没机会尝试 —— 那样写出的 B5 是假绿（证明「没尝试」而非
「尝试失败后回退」）。本用例用两条不同参数的 `workspace_list_files` 制造 3 次出站，
把这条真正逼到 rebind 路径上（日志里确有 `rebind provider=p-a->p-ghost` 为证）。

---

## 6. 契约待澄清 / 实现必须满足但契约没写清的点

1. **插入点位置与「下一跳」定义冲突（最重要）**。§2.2 写「`loop {` 开头」，
   §2.5 B1 要求「hop1 结束后写 pending ⇒ hop2 请求体已是新模型」。但 hop 循环的
   `loop` 开头在**工具执行之前**，同迭代的 followup 才是「下一跳请求」。
   按字面落 §2.2 必然违反 §2.5 B1（B1 实测就是滞后一跳）。
   **建议**：把 §2.2 改成「每批工具执行完成之后、followup 请求发出之前」，
   或明确要求两处都调（循环头 + followup 前），并说明幂等由 `applied` 槽位保证。

2. **「解析失败」的判据未定义**。契约 §2.5 B5 只说「如凭证缺失」，但
   `ProviderSelectionResolver::resolve_provider_selection` 返回的是**非 Result 的
   值**，未知 id 会被 `resolve_selection` 静默回落到默认 provider。因此
   「解析失败」在实践中只能靠**解析结果的可用性**判定（`api_key.is_none()` 且
   `base_url` 空/无效）。契约需要写清这个判据，否则 Executor 只能猜，
   B5 就会像现在这样「以为成功、实际发出坏请求」。

3. **`record_used` 的可观测性缺口**。契约 §2.5 B3 要求断言「pending 清空」，
   但公开 API 不暴露两态内部字段，该断言在现有 API 下不可写。要么契约降级为
   「断言 current() 等于真实使用值」，要么明确授权加一个 `#[cfg(test)]` 只读探针。

4. **`hop_applied_selection` 的赋值面**。当前只有「重绑成功」才写该槽位，
   导致「解析回同一身份（skip）」这条路径永不退休 —— 与契约 §2.1 流程图
   「请求发出 → record_used」不符。需要明确：skip 分支是否也算「本 hop 已生效、
   应退休」。按 §2.1 语义，只要请求真的发出去了就该退休。

---

## 7. 复跑方式

```bash
# 全量 5 条（含原有 11 例）
bash scripts/cargo-lane.sh test -p pony-agent-core --lib model_selection

# 单条
bash scripts/cargo-lane.sh test -p pony-agent-core --lib b1_hop_boundary
bash scripts/cargo-lane.sh test -p pony-agent-core --lib b4_record_used
bash scripts/cargo-lane.sh test -p pony-agent-core --lib b5_failed_rebind
```

## 8. 纪律自查

- ✅ 未改任何生产代码（`turn_stream.rs` / `turn_prep.rs` / `tool_exec.rs` / `model_selection.rs` 零改动）
- ✅ 未改动既有 11 例
- ✅ 未 commit / 未 push / 未切分支 / 未派生 subagent
- ✅ 每条断言都落在真实出站请求体上，无 `assert!(true)`、无 `#[ignore]`、无空循环
- ✅ 每条测试文档注释与函数名以契约 ID 开头（`b1_`…`b5_`），AAA 结构
- ⚠️ B4 的「pending 清空」面不可真断言，已在测试注释与本收据 §4 如实标注
