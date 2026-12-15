# W-C 红相锚定收据（L3 跨模型连续性）

- 批次：`model-selection-l2-l3` / W-C · Test-C
- 分支：`feat/model-selection-l2-l3`
- 写域：`crates/pony-agent-core/src/agent/model_selection/tests.rs`、`.dev-team/`
- 契约真源：`.dev-team/contract-matrix-model-selection-l2-l3.md` §3
- ADR：`.agents/notes/implemented/architecture/2026-12-15-session-model-selection-two-state.md`

## 0. 重要前提：执行者在同一工作区并发落地了实现

本波不是「先写红相、等实现」的干净时序。我写测试期间，W-C 执行者已在同一工作区
（同一文件系统、同一分支）提交了实现 `bf30ab6c feat(core): W-C L3 跨模型连续性`。
因此本收据记录的是**红相形态的演变**，而不是单一时刻的快照。

净效果（见 §3）：C1、C3 都经历过「真红 → 绿」，红相成因明确；C2 从我落笔起就是绿
（实现先到）。这一点必须如实说，不能包装成「三条都成功转绿」。

## 1. 交付清单（4 例，追加在已有 16 例之后，零删除）

`git diff --numstat` 对 `tests.rs`：`+81 / -0`（含全部 W-C 夹具与 4 条用例）。

| 函数名 | 契约 ID | 断言数 | 观测面 |
|---|---|---|---|
| `c1_shrinking_window_trims_history_and_turn_still_succeeds` | C1 / C2 / CA1 | 9 | 出站请求体 + 回环 400 计数 |
| `c1_window_loopback_rejects_over_window_requests` | （C1 守卫） | 5 | 拒收器正负样本 |
| `c2_switch_emits_notice_naming_the_new_model` | C4 | 2 | 事件 sink 非正文文本 |
| `c2_unchanged_selection_emits_no_notice_and_no_model_selection_changed_reason` | C5 | 3 | 事件 sink 文本 + 观察块 |
| `c3_switching_to_non_reasoning_provider_drops_effort_and_records_model_selection_changed` | C3 | 6 | 出站请求体 + 日志文件 + 事件 |

> 注：任务书要求 C1–C3 三条，实际交付 5 个测试函数——C2 拆了正/反两向（任务书明确要求
> 「反向断言：未换绑的 turn 里没有 notice」），C1 另配一条**观测面自检**（见 §4 第 1 条）。

## 2. 逐条红相形态

### C1 `c1_shrinking_window_trims_history_and_turn_still_succeeds`

**第一版（实现未落地时）：断言失败**

```
thread '...c1_shrinking_window_trims_history_and_turn_still_succeeds' panicked at
  crates/pony-agent-core/src/agent/model_selection/tests.rs:1629:5:
C1: 切到 2048 窗口后，hop2 出站请求体仍带着最早那条历史 ⇒ 没有按新窗口裁剪
  （不裁剪只是「这次恰好没 400」，不是本契约要的连续性保障）
test result: FAILED. 18 passed; 2 failed
```

红相成因：hop 边界重解析只换 provider/请求头，**没有按新窗口重裁历史**，
hop2 把 hop1 的整份 40 条历史原样带上。这正是契约 §3.1「窗口收缩」要修的那件事。

**第二版（实现落地后仍红）：断言失败**

实现落地后我改写了观测面（见 §4 第 2 条），C1 再次真红：

```
thread '...c1_shrinking_window_trims_history_and_turn_still_succeeds' panicked at
  crates/pony-agent-core/src/agent/model_selection/tests.rs:1840:5
```

（该次红相落在「hop2 请求体整体 token ≤ 新窗口」这条更严的断言上；执行者随后补齐
`request.input` 面裁剪——`turn_prep.rs` 新增 `context::truncate_history_messages` 调用，
提交信息原话「两个面都要裁」。）

**当前形态：绿**（`test result: ok. 21 passed`）。红→绿成因可对账：实现补了 input 面裁剪。

### C2 `c2_switch_emits_notice_naming_the_new_model`

**从我落笔起即绿**：执行者的 notice 实现（`turn:model_selection_applied`）先于我的测试到位。
如实记录：**本条没有观察到红相**，因此它作为「新功能锁」的证据强度低于 C1/C3，
它证明的是「当前实现确实发 notice 且文案含新模型」，不证明「曾经缺失会被抓住」。
反向用例（C5）同理，起的是**回归锁**作用。

### C2 反向 `c2_unchanged_selection_emits_no_notice_...`

**绿**（自始）。作用：锁「零行为变更路径静默」，防后续把 notice 写成每轮都播报。

### C3 `c3_switching_to_non_reasoning_provider_drops_effort_and_records_model_selection_changed`

**第一版（实现未落地时）：断言失败**

```
thread '...c3_switching_to_non_reasoning_provider_drops_effort_and_records_model_selection_changed'
  panicked at crates/pony-agent-core/src/agent/model_selection/tests.rs:1861:5:
C3: 换 provider（强度不兼容而降级）必须登记 PrefixMutationReason::ModelSelectionChanged
  （契约 §3.1/§3.2 C3），实际携带该原因的事件 = []
test result: FAILED. 18 passed; 2 failed
```

红相成因：wire 层降级**已经成立**（hop2 请求体无 `reasoning_effort`，因为强度由新
provider 的 selection 决定），但「降级并**登记**」这半句没有任何痕迹——事件里
`prefix_mutation_reasons` 不含 `ModelSelectionChanged`。

**第二版：我修掉了自己的一处过严断言**（见 §4 第 3 条），改为「日志 **或** 事件任一成立」。

**当前形态：绿**。证据来自日志侧：

```
[pony-runtime] turn:model-selection-reasoning-downgraded provider=p-wc model=m-plain
  from=Some(Max) to=None reason=new-model-lacks-reasoning reason_code=ModelSelectionChanged
```

## 3. 红相总账

| 用例 | 首跑 | 修观测面后 | 实现落地后 | 备注 |
|---|---|---|---|---|
| C1 | 红（未裁剪） | 红（token 超窗口） | 绿 | 两次真红，成因不同 |
| C1 守卫 | — | — | 绿 | 新增，见 §4.1 |
| C2 正向 | 绿 | 绿 | 绿 | 实现先到，无红相 |
| C2 反向 | 绿 | 绿 | 绿 | 回归锁 |
| C3 | 红（未登记） | 红 | 绿 | 日志侧登记补齐后转绿 |

当前：`bash scripts/cargo-lane.sh test -p pony-agent-core --lib model_selection`
→ `test result: ok. 21 passed; 0 failed; 0 ignored`（exit 0）。

## 4. 三处必须说明的断言取舍（含最难断言的一条）

### 4.1 最难断言：C1 的「不 400」

**问题**：`WbTurnLoopback` 恒返回 200。若直接用它，「切到小窗口不 400」这条断言
**恒真**——无论实现有没有裁剪都绿。这是最典型的假绿陷阱。

**处置**：新写 `WcWindowLoopback`，按真实上游语义工作：读请求体自己的 `model` → 查窗口
→ 用与实现同源的 `estimate_native_message_tokens` 估算 `messages` → 超窗口即返
`400 context_length_exceeded`（与 OpenAI 报文同形）。

**但仍不够**：如果拒收器本身写坏了（窗口查表恒返回 128k），「没被拒过」照样恒真。
故另配 `c1_window_loopback_rejects_over_window_requests` 做正负样本：
超窗口必 400、窗口内必 200、拒收记录里 `tokens > window` 必须成立。这条守卫让
C1 的主断言从「可能恒真」变成「有反证支撑」。

### 4.2 C1 的窗口取值：2048 → 32768

初版用 `2048`。实测本仓 system 前缀（AGENTS.md + 域画像 + 会话标签）本身就约 6k token
⇒ 任何请求都装不下 2048 窗口，用例会永远红且不可转绿（不是实现缺陷，是构造不可满足）。
改为 `32_768`：大于 system 前缀（约 6k），小于 system + 200 条历史（约 40k），两侧余量
都在 4 倍以上，不随文档长度漂移而 flaky。这是**构造修正**，不是放宽断言。

### 4.3 C3 的「登记」：事件 → 日志或事件

我最初只断言「事件观察块含 `ModelSelectionChanged`」。这条过严：契约 §3.1 的落点写的是
「`PrefixMutationReason::ModelSelectionChanged` + 结构化日志」，§3.2 C3 写的是
「日志/事件里有记录」——**日志侧成立即满足契约**。当前实现正是走日志，事件面没有载体。
只断言事件会把一条合规实现判红（假红）。

改法：加 `WcLogCapture`（把 `set_log_file_path` 指向临时文件、`ConsoleOutput::Suppressed`、
退出恢复），同时读日志与事件，任一含 `model-selection-reasoning-downgraded` +
`ModelSelectionChanged` 即通过。**没有放宽到「只要不失败」**：两侧都读不到仍然判红。

## 5. 防假绿清单（每条都写进测试，不是只写在收据里）

1. C1 前置：hop1 请求体必须真的带上最早那条历史，且历史 token 估算 > 新窗口。
2. C1 核心：hop2 不得再带最早那条历史 + messages 条数严格小于 hop1。
3. C1 核心：**hop2 整份请求体 token ≤ 新窗口**（契约 §3.2 C1 原文口径）。
4. C1 防过度裁剪：hop2 必须**保留**最近一条历史（`wc-c1-history-199`）——否则「全删光」
   也能满足上面所有断言，而它会毁掉跨模型连续性。
5. C1 观测面自检：拒收器正负样本（见 §4.1）。
6. C2 正向排除 `turn:delta` / `turn:output_end`：模型在回答里复述模型名不算 notice。
7. C2 反向同时锁「无 notice」与「无 ModelSelectionChanged」。
8. C3 前置：hop1 必须真的发出 `reasoning_effort: "max"`（否则「hop2 没有」无意义）。

无 `assert!(true)`、无空循环、无 `#[ignore]`、无「只断言不 panic」。

## 6. 实现必须满足但契约没写清的点（交 Lead 裁决）

1. **C1 的裁剪落点没说清「裁哪些面」。** 契约 §3.1 落点写的是
   `context_window.rs` 的 `truncate_native_messages` / `trim_turn_history_to_turn_boundary`，
   但 hop 边界的累积态有**两个载体**：`ProviderRequest.input`（文本历史）与
   `accumulated_messages`（native 往返）。只裁后者时，`input` 仍带着全量历史 ⇒ 我第一版
   的测试就抓到这种情况。实现最终两个面都裁了，但契约没写「必须两个面」。
   **建议**：把「窗口收缩时必须同时约束 `input` 与 `native_messages`」写进契约，否则下一次
   改这条分支的人会重犯。

2. **「token 估算 ≤ 新窗口」按哪个预算算？** 契约说「≤ 新窗口」，但实现里的预算是
   `context::input_budget_tokens`（= 窗口 − 输出预留 − 安全边距）。两者相差最多约 4k。
   我的断言按**窗口**（更宽），因此实现按预算裁时也必然通过。若将来有人把断言改成按预算，
   语义会更严但会与契约字面不一致。**建议**：契约明确「窗口」还是「输入预算」。

3. **notice 的通道与事件名未定。** §3.1 只说「复用既有 system notice 通道」，§3.2 C4 只说
   「内容含新模型标识」。实现选了新事件名 `turn:model_selection_applied` + `kind=model_selection_applied`。
   我的断言刻意只锁「非正文通道里有文本提到新模型」，不锁事件名——避免把事件名这种
   未定的实现细节写成契约。**建议**：若该事件名要成为 UI 消费契约，需在契约里钉死并配前端接线。

4. **强度降级的「登记」载体未定。** 契约同时提到「日志」与「事件」，实现只落了日志。
   若后续要求可被 UI / trace 消费（而不仅是排障），需要落到 `prefix_mutation_reasons`
   并随事件下发。**建议**：明确「日志即可」还是「必须进事件」，二者对下游能力要求不同。

5. **CA2（窗口为 `None`）无对应测试。** 任务书只要求 C1–C3，故本波未覆盖。若需覆盖，
   建议单独一条（未知窗口时的保守策略），不在 C1 里混。

## 7. 复跑命令

```bash
bash scripts/cargo-lane.sh test -p pony-agent-core --lib model_selection
# 当前：test result: ok. 21 passed; 0 failed; 0 ignored; 0 measured
```
