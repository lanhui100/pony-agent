# W-B（L2 hop 边界重解析）· 交付收据

> 契约真源：`.dev-team/contract-matrix-model-selection-l2-l3.md` §2
> 分支：`feat/model-selection-l2-l3`　日期：2026-12-15

## 0. 一句话状态

**W-B 已落地并通过全部验收**（16 例 core 测试全绿，含 B1–B5；workspace 全量编译 exit 0；
lint 棘轮新增 0）。核心语义达成：一个 turn 内切模型，**下一次真实出站**就用新模型。

## 1. 与契约 §2.2 的一处**有意偏离**（必须记录）

契约原文写的是「`turn_stream.rs` 的 `loop {` 开头」。实现落在
**工具批执行结束之后、followup 请求构造之前**（`turn_stream.rs` 的 `1.5) hop 边界` 段）。

理由（这是 B1 从红转绿的唯一原因）：循环体的顺序是「换绑 → 执行工具 → 发 followup」。
用户切模型的动作发生在**工具执行期间**（那是 hop 窗口内唯一的确定性扩展点，测试也是这么注入的）。
若只在循环头换绑，本迭代的 followup 已经过了换绑点 ⇒ 仍用旧 provider 发出，
要等**下一轮迭代**才生效，用户感受是「切了还要再等一跳」。放在工具批之后、followup 之前，
才真正做到「下一次真实出站就换模型」。

`wb-test` 独立复现了同一结论（其收据 `.dev-team/wb-test-red-receipt.md` 记录：
「重解析晚了一整跳……日志里只有 rebind-skip、没有一次 rebind，hop_complete 也只有 1 次」）。

## 2. 实现要点

### 2.1 变量策略（避开了改函数签名）

`provider` 是 `handle_stream_tool_handle` 的函数参数（`&ProviderManager`），hop 循环内 11 处使用。
**没有**把它改成 `&mut`（会传染全部调用方）。

做法：
- turn 级存档 `turn_provider` / `turn_provider_meta`（未换绑时的基线句柄）；
- hop 级 `hop_provider: Option<ProviderManager>` / `hop_provider_meta` 槽位；
- 循环头绑定「工具执行段」的 provider（`hop_provider.as_ref().unwrap_or(turn_provider)`）；
- 换绑点之后**重新绑定**同名 `provider`（Rust 遮蔽），followup 段自然用新的。

第一版用「引用 + 遮蔽」写法撞上 `E0506: cannot assign because it is borrowed`
（循环头的引用活到了赋值点）。修正为**两段各自绑定**：工具段引用在换绑点前结束，
followup 段引用在换绑点后开始，赋值不与任何活引用打架。

### 2.2 重解析函数（`turn_prep.rs::rebind_provider_at_hop_boundary`）

按顺序做五件事，**全部在副本上算完再一次性提交**（事务性，不留「provider 换了、`request.model` 还是旧的」半状态）：

1. 显式入参优先：`TurnInput.provider_id/model_id` 任一为 `Some` ⇒ 整段跳过（B2/§1）。
2. 零开销：与 `applied` 相同 ⇒ 跳过（BA3）。
3. **可用性校验（B5/BA1 的关键）**：解析结果 `api_key.is_none()` 或 `base_url` 空白 ⇒
   判为不可用，记 `rebind-unusable` 日志、**保留旧 provider**、返回 `None`，不 panic、不中断 turn。
   判据只用结构性事实（有没有 key、有没有地址），不猜业务意图。
4. 转录重建判定（§2.4）：协议族变化 ⇒ 先用 `native_messages_from_provider_input` 降到族无关物化，
   再重建；同族但 model/native-flow 变化 ⇒ 也重建。
   跨族重建失败 ⇒ **不切换**（带旧族转录发新族请求必然 400，比「这次没生效」更难排查）。
5. 请求头三字段跟 provider 走：`request.model` / `temperature` / `max_output_tokens`。

### 2.3 退休机制（§2.5 B3）

挂点有两处，各有分工：
- **首跳**：`retire_matching_session_model_selection`（`tool_exec.rs`），
  用「解析出的身份 vs 实际在用的 provider」三元组比对，对不上就一个字节都不写。
- **每个 followup**：`retire_session_model_selection`（本次新增调用点），
  先读回 `registry.current()` 做等值判定——请求在飞时用户可能又切了一次，
  盲写会把新选择抹成旧值（表现是「切了没生效，而且再也切不过去」）。

## 3. 验证证据

| 命令 | exit | 关键输出 |
|---|---|---|
| `cargo-lane check -p pony-agent-core --all-targets` | 0 | Finished |
| `cargo-lane check --workspace --all-targets` | 0 | Finished（仅 1 条存量 warning） |
| `cargo-lane test -p pony-agent-core --lib model_selection` | 0 | **16 passed / 0 failed** |
| `npm run rust:lint` | 0 | 新增/恶化 **0** |

测试构成：原 C1–C7/A1–A4（11 例）+ W-B 新增 B1–B5（5 例，由独立 Test Agent 编写）。

## 4. 修复过程中的两处 clippy 新增（已改代码、未放宽基线）

- `clippy::allow_attributes` / `allow_attributes_without_reason`：原 `#[allow(clippy::too_many_arguments)]`
  改用 `#[expect(..., reason = ...)]` 后触发 `unfulfilled_lint_expectations`
  ⇒ 说明该 lint 在此处**本来就不触发**，直接删掉属性（不留无用的抑制）。
- `clippy::redundant_clone`：「不可用」分支的 `selection.clone()` 是该变量的最后一个使用点，
  改为直接 move。

## 5. 本波未做（如实记录，留给 W-C）

- **notice 消息**（UI 区分「已选」与「已生效」）：L3。
- **窗口收缩重裁剪**：L3。跨模型切换后新窗口更小时，`accumulated_messages` 可能超限 ⇒ 400。
- **思考强度降级登记**：L3。

## 6. 已知偏差与风险

1. **§2.2 插入点偏离**（见 §1）：已论证更优，且是 B1 能通过的前提。契约矩阵已同步标注。
2. **每 hop 一次 `ProviderManager::clone`**：换绑槽位用 owned 而非引用以避开借用冲突。
   该类型是配置快照（`#[derive(Clone)]`，无共享可变状态），开销远小于一次 HTTP 往返。
3. **B5 的判据是「结构性可用」，不是「网络可达」**：凭证/地址齐全但端点宕机仍会切换过去，
   由既有 failover 链路兜底。这是有意的分层，不是缺口。
