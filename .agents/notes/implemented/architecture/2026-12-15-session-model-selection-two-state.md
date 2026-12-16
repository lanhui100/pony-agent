# Agent Note: 会话级模型选择（pending/last_used 两态）与 per-call 模型归因

Status: implemented

## Problem

会话运行中切换模型时，界面会显示「已切换模型」的系统消息，但轮次内仍然继续使用旧模型。
用户无法判断「已选」与「已生效」的差别，也无法从 trace 里看出某一跳到底用了哪个模型。

根因是三处结构性缺失（不是某个函数漏调用）：

1. **真相源错位**：模型选择只存在于 `TurnInput.provider_id` / `model_id` 这一轮次入参里。
   `prepare_turn` 在轮次入口调一次 `resolve_provider(input)`，把 selection 焊死进
   `ProviderManager`，此后整个轮次（含全部工具 followup）复用同一个不可变引用
   （`turn_stream.rs` 的 `handle_stream_tool_turn(provider: &ProviderManager, ...)`）。
2. **没有会话级状态**：`HostControlPlane` 里没有任何「这个会话当前想用哪个模型」的槽位。
   桌面端 `selectModel` 只改 `providers.json`；TUI 的 `select_current_model` 更弱——只改内存
   `self.model`，**连 `save_view` 都没调**，切了等于没切，重启回退。
3. **per-call 归因缺失**：`ProviderCallCacheRecord` 有 token、延迟、重试、状态码，
   唯独**没有模型字段**。所以「这一跳用的哪个模型」在数据上不可回答。

对标 `deepseek-harness`：它的模型选择是**会话级持久事实**（`model/selection` 事件），
投影成 `{ lastUsed, pending }` 两态，每个 step 开头 `agent.model.current()` 重读一次，
step 内冻结。官方文档把这个契约写死为 "applies at the next step"。

## Decision

分两批次推进，本 ADR 记录第一批次（L1 + L4）。

**L1：把选择真相源上移到会话级，建立两态状态机。**

新增 `ModelSelection { provider_id, model_id, reasoning_effort }` 与
`ModelSelectionState { last_used, pending }`（`crates/pony-protocol/src/model_selection.rs`），
以及三个纯折叠函数：

- `fold_pending(state, sel)`：选择即写入 pending，last_used 保留；
- `fold_retired(state, used)`：请求真正发出后把 pending 退休进 last_used；
- `current_selection(state)`：`pending ?? last_used ?? None`。

解析优先级（单一真源，见契约矩阵 §1）：

```
显式 TurnInput.provider_id/model_id
  ?? registry.pending(session)
  ?? registry.last_used(session)
  ?? provider registry 默认选中项（既有兜底，零变更）
```

显式分支必须与今天**逐字等价**：13 个既有 `ProviderSelectionResolver` 实现零改动。

进程内注册表 `SessionModelSelectionRegistry`（`RwLock<HashMap<String, ModelSelectionState>>`）
挂在 `HostControlPlane` 上，与 `SessionPolicyRegistry` 同构。

**不落盘**：落盘仍是 `providers.json` 的 `selected_model_id`（用户级偏好）。两态状态机活在
进程内，因为它的唯一消费者是 L2 的 hop 边界重解析；本批次只交付**读路径与状态容器**，
避免「先落盘再改语义」造成的二次迁移。

**本批次未交付「写入点」——必须如实记录（2026-12-15 二轮审查纠正）**：

- `SessionModelSelectionRegistry` 的 `set_pending` / `record_used` 目前**零生产调用方**
  （仅 `model_selection/tests.rs` 内测试调用）。`model_selection_registry()` getter 同样零生产调用方。
- 因此 `resolve_provider_for_session` 的会话级分支在生产中**恒为 `None`**，永远走显式/默认路径。
  这条分支是 L2 的挂载点，不是本批次生效的运行时行为。
- **两个用户痛点的实际修复走的是既有路径，与注册表无关**：
  TUI 走 `state.rs` 的 `save_view` 落盘 → 下一轮 `turn_sink.rs` 显式传 `model_id`；
  桌面走 `providers.ts` 落盘 → `orchestration.ts` 显式传 `modelId`。
- 结论：本批次的真实价值 = ①TUI 落盘缺陷修复 ②per-call 模型归因 ③两态状态容器与读路径就位。
  **不是**「会话级切换已生效」——那要等 L2 把写入点接上（TUI `build_turn_input` 目前恒传
  `Some(provider_id)/Some(model_id)`，会话级分支在用户路径上不可达）。

**L4：可观测性。**

- `ProviderCallCacheRecord.provider_model: Option<String>`——per-call 归因。
  键缺席 = 未知，禁止空串占位。
  口径核对（2026-12-15 审查后复核）：`provider_model` 记的是**上游 wire 上真实发出的
  model id**。全仓 10 处请求体只读 `request.model`，**0 处** `body["model"] =` 覆写；
  换手候选 provider 收到的是**同一个 `request` 对象**（`failover_decide_with_tools`
  把原 request 直接交给 `hop_manager.decide_with_tools_single_hop`），`candidate.model`
  只进日志、从不进 wire。所以 `request.model`（即调用点的 `provider.model()`）在换手场景下
  仍是真值，不需要在 `ProviderDecision` 上加「实际使用模型」字段。
- `PrefixMutationReason::ModelSelectionChanged`——标记缓存前缀因换模型而作废。
- `src/types/runtime.ts` 同步 `providerModel` 镜像。

**顺带修复**：TUI `select_current_model` 补 `save_view` 落盘。

## Consequences

**正面**

- 「已选」与「已生效」在数据上第一次可区分，UI 与 trace 都能回答「这一跳用了哪个模型」。
- TUI 切模型不再静默失效（现状是真缺陷，不是设计取舍）。
- L2（hop 边界重解析）拿到地基：只需在每跳开头读 `current_selection` 并重解析 provider，
  不需要再设计状态模型。

**代价与约束**

- 两态状态机是进程内状态：进程重启后 pending 丢失，回落到 `providers.json` 的选中项。
  这在 L2 之前无用户可见影响（因为 L2 之前没有消费者）。
- **桌面端会话级 IPC `set_session_model_selection` 本批次未实现（下移 L2）。**
  事实核对：`grep -rn "set_session_model_selection" src-tauri/ src/` **零命中**，
  该命令不存在，`src/stores/providers.ts` 的 `selectModel` 只做本地注册表写入 +
  `scheduleRegistryPersist()` 落盘，**没有**任何 IPC 调用。
  不下沉的原因：本批次目标仓 `src-tauri/` 里既无同类会话级命令可复用（无
  `#[tauri::command]` 的模型选择入口），前端也没有任何消费者需要「会话级选择」——
  `selectModel` 改的是**用户级偏好**（`providers.json` 的 `selected_model_id`），
  语义正确且已生效。为一个没有消费者的命令发明 IPC 面，只会多一个无人调用、
  无人测试、随 L2 语义变更而要重写的接口。
  故本批次**如实不做**，等 L2（hop 边界重解析）真正产生「会话级选择」消费者时，
  由 L2 的 ADR 定义该 IPC 的形状与 fail-soft 契约。
  此前本文「桌面端 IPC 是 fail-soft」的表述是**文档先于实现的错误声明**，
  已在此更正（`grep` 零命中是判定证据）。
  理由：选择本身已经落盘到 `providers.json`，会话级状态只是加速路径。
- `provider_model` 是 additive 字段，旧记录反序列化缺省 `None`，旧消费者不读即行为不变。

**明确不做（Non-Goals，下一批次）**

- **桌面端会话级 IPC `set_session_model_selection`**：本批次无既有命令可复用、无独立消费者，
  随 L2 一起做（理由见上「代价与约束」）。`src/stores/providers.ts` 的 `selectModel`
  本批次维持「只改用户级偏好并落盘」，不追加 IPC 调用。
- **L2**：hop 边界重解析。真正的「下一跳生效」。
- **L3**：跨模型连续性——notice 消息、窗口收缩强制压缩、思考强度降级登记。

L2 的真实风险被低估：跨协议族切换时 `native_messages` 不兼容
（`requires_provider_native_tool_flow()` 判 `is_openai_family() && supports_reasoning`），
需要走 `native_messages_from_provider_input` 重建；窗口收缩可能导致下一跳直接 400；
换模型必然 cache miss。这些都需要独立设计与独立 ADR。

## Alternatives considered

**A. 只在 hop 边界重解析，不建会话级状态（纯 L2 先行）**

runtime 每跳去读 `providers.json`。否决：那是个跨线程共享文件，语义上比轮次快照更糟——
每跳一次磁盘 IO，且多个会话并发时读到的是同一个全局选中项，无法表达「会话 A 用 X、会话 B 用 Y」。
dsh 用会话日志事件做真相源正是为了避免这一点。

**B. 直接落盘两态状态（把 pending/last_used 写进会话日志）**

更接近 dsh 的形态。否决（本批次）：落盘意味着线格式变更、迁移、跨端同步三件事一起做，
而 L2 才是它的消费者。在消费者出现前落盘，等于为一个未验证的设计付迁移成本。
若 L2 落地后确认需要跨进程恢复，再按会话日志事件的形式补落盘。

**C. 只做 L4（可观测性），不做 L1**

最小改动，能立刻回答「这一跳用了哪个模型」。否决：不解决用户实际痛点（切了不生效），
且 L4 的价值依赖 L1 提供的「期望模型」对照——只有 per-call 实际模型而没有期望模型，
无法判定「该换没换」。

**D. 把模型选择做成 `ExecutionControlRegistry` 的控制位（仿 steer）**

否决：steer 是**轮内瞬态指令**（消费即清空），模型选择是**会话级持久偏好**（跨轮存活）。
语义不同，混进同一注册表会让两类状态的生命周期纠缠。

**E. 在 `TurnInput` 上加 `model_selection_revision` 之类的版本号，靠版本比对触发重解析**

否决：需要写入方与读取方共同维护版本，且版本号本身也是轮次入参——绕了一圈仍然把状态
放在轮次里，只是加了一个间接层。

---

## W-A 补充章节：写入点接线（2026-12-15，第二阶段第一波）

### 为什么必须单独做这一波

第一批次交付后审查确认：`set_pending` / `record_used` **零生产调用方**，会话级分支恒为 `None`。
状态容器写了没人读、读了没人写，等于空转。W-A 的唯一目标就是把这个空容器变成活链路。

### 决策

1. **TUI 写入点**：`select_current_model` 在 `save_view` **成功之后**才 `set_pending`
   （`persisted` 布尔门控）。理由：落盘是用户的持久化意图，registry 是本进程的即时意图；
   落盘失败时写 registry 会造成「重启后回退但本次生效」的不一致。
2. **桌面写入点**：新增 Tauri 命令 `set_session_model_selection`，前端 `selectModel` 在落盘后
   fail-soft 调用。空串/空白三元组 fail-closed 拒绝，不写半有效状态。
3. **`build_turn_input` 的判定逻辑**（本波最关键的设计点）：不是无条件改传 `None`，而是比对
   「registry 当前记录」与「界面选中值」：
   - **一致** ⇒ 逐字保持既有行为（传 `Some(provider_id)/Some(model_id)`），零行为漂移；
   - **分歧** ⇒ 传 `(None, None)`，把决定权交给会话级解析（`pending ?? last_used ?? 默认`）。
   这样做的收益：在 registry 为空、会话无记录、或两者本就一致时，行为与改造前**完全相同**，
   不会因为引入 registry 而改变任何既有路径。
4. **注入点唯一**：`run_tui` 拿到控制面后调 `attach_model_selection_registry`。
   未注入时所有写入点是 no-op（`Option::None` 短路），不会 panic。

### Alternatives considered

- **无条件在 `build_turn_input` 传 `None`**：
  拒绝。这会让**所有**既有用户路径都改走会话级解析，而 registry 在用户从未切换过模型时是空的，
  等于把「显式传参」这条久经考验的路径整体换掉。风险远大于收益，且违反最小改动原则。
- **让 TUI 直接持有 `HostControlPlane` 引用**：
  拒绝。TUI 只需要「写一个 selection」这一个能力，持有整个控制面会把控制面的生命周期、
  线程安全与测试替身复杂度传染给 UI 层，属于过度耦合。只注入 registry 句柄即可。
- **桌面端 IPC 由前端直连数据库/文件**：
  拒绝。违反「Rust 核心与前端渲染职责分离」宪章条款，前端不得直接操作持久化面。
- **落盘失败时也写 registry**：
  拒绝。会造成「本次会话生效、重启后失效」的静默不一致，比不生效更难排查。
- **不加 `attach_model_selection_registry` 注入点，让测试手动注入**：
  拒绝（这正是第一波差点犯的错）。测试手动注入只能证明「注入后会写」，
  证明不了「生产路径会注入」。`bootstrap.rs` 那一行缺失时，所有测试仍会绿——典型的假绿。

### 本波未做的事（如实记录）

- 会话级 selection 的**退休**（`record_used` 清空 `pending`）留给 W-B：
  它必须与「请求真正发出」这个事件绑定，本波还没有 hop 边界可挂。
- 跨协议族 native transcript 重建：属 W-B。
- L3 的三项连续性保障（notice / 窗口收缩 / 强度降级）：属 W-C。

---

## W-B 补充章节：hop 边界重解析（2026-12-15，第二阶段第二波）

### 决策

1. **插入点偏离契约字面**：契约 §2.2 写「`loop {` 开头」，实现落在**工具批结束后、followup 请求前**。
   循环体顺序是「换绑 → 执行工具 → 发 followup」，而用户切模型发生在工具执行期间。
   只在循环头换绑 ⇒ 本迭代 followup 已过换绑点，要等下一轮迭代才生效，用户感受是「切了还得再等一跳」。
   这个偏离是 B1 从红转绿的唯一原因，`wb-test` 独立复现了同一诊断。
2. **不改 `handle_stream_tool_turn` 的 `provider: &ProviderManager` 签名**（明确 Non-Goal）：
   改用「turn 级存档 + hop 级槽位 + 两段各自遮蔽」——工具段引用在换绑点前结束、
   followup 段引用在换绑点后开始，赋值不与活引用打架。
3. **重解析事务性**：请求头、累积转录、已生效记账全在副本上算完再一次性提交。
   绝不留「provider 换了、`request.model` 还是旧的」半状态——那正是本波要修的洞。
4. **可用性校验用结构性事实**（有无 key、有无 base_url），不猜业务意图、不探测网络。
   凭证齐全但端点宕机仍会切过去，由既有 failover 链兜底——分层，不是缺口。
5. **退休双挂点**：首跳用身份三元组比对；每个 followup 先读回 `registry.current()` 做等值判定。
   后者防的是「请求在飞时用户又切了一次，盲退把新选择抹成旧值」。

### Alternatives considered

- **把 `provider` 参数改成 `&mut ProviderManager`**：
  拒绝。会传染全部调用方与循环内 11 处使用点，且 `&mut` 会与闭包捕获冲突
  （`decide_sync` / `stream_initial_decision` 都借用 provider）。遮蔽方案改动面限于函数体内。
- **在循环头重绑 + 循环尾再重绑（两处都放）**：
  拒绝。循环头那次在本迭代必然看不到「工具执行期间」写入的新选择，是纯空转；
  留着只会让「哪一处真正生效」变得难判断。
- **跨协议族时不做转录重建，直接换**：
  拒绝。旧族 native transcript 的块形状（Anthropic `tool_use` / OpenAI `tool_calls`）
  在新族里非法 ⇒ 必然 400 或静默丢工具往返。跨族重建失败时选择「不切换」而不是「带病切换」。
- **把 `ProviderManager` 换成 `Arc` 以避免每 hop clone**：
  拒绝。为省一次配置快照拷贝而改公开类型的线程模型，收益远小于风险；
  一次 clone 的开销远低于一次 HTTP 往返。
- **B5 用「发一个探测请求」判可用性**：
  拒绝。会在重解析路径上引入网络 IO，把一次本地判定变成可能超时的远程调用，
  且与「hop 边界是纯本地决策」的设计冲突。

### 本波未做（留给 W-C）

notice 消息、窗口收缩重裁剪、思考强度降级登记——三者都是「切换成功之后」的连续性问题。

---

## W-C 补充章节：跨模型连续性（2026-12-15，第二阶段第三波）

### 决策

1. **窗口收缩要裁两个面，不能只裁 native 转录**。`ProviderRequest` 里历史有两条并行载体：
   `input`（role/content 物化）与 `native_messages`（族无关转录）。只裁后者时，
   出站请求体仍带着按旧大窗口累积的 `input` ⇒ 换到小窗口模型必 400。
   两个面分别复用 `context::truncate_history_messages` 与
   `tool_pruner::prune_older_tool_results_in_place`，**不新造裁剪算法**。
2. **强度降级不是改请求头，而是判定 + 登记**。`ProviderRequest` 上根本没有强度字段
   （它只有 model/input/images/native_messages/observation/temperature/max_output_tokens）；
   强度是 provider 自身 config 的一部分（`selection().reasoning_effort`）。
   所以这里做的是「判定换过去之后强度是否还成立」并把
   `PrefixMutationReason::ModelSelectionChanged` 写进
   `observation.prefix_mutation_reasons`——机器可判的归因字段，不是只有人看的日志。
3. **notice 复用既有 emit 出口**：`emit_stream_event_with_step` + 既有 `kind` 约定，
   不新增协议类型、不改 `TurnEventSink` trait。只在真的换绑成功时发，
   零行为变更路径必须静默（由反向测试锁住）。
4. **裁剪必须在 `*planning_request = next_request` 之前**：赋值会 move 掉
   `next_request`（实测 `E0382`）。

### Alternatives considered

- **只裁 `native_messages`（第一版做法）**：
  拒绝。C1 测试立刻红：超限历史走的是 `request.input`，只裁转录等于没裁。
  这是本波唯一的真缺陷，由测试先红发现。
- **在 turn_prep 里复制一份 history 裁剪逻辑**：
  拒绝。`truncate_history_messages` 已实现「从尾部往前装 + 按 turn 边界收口」，
  复制会造出第二份预算口径。只把可见性从 `fn` 提升为 `pub(crate) fn`，逻辑逐字未动。
- **用 `context_window::truncate_native_messages` 处理 native 面**：
  拒绝。它是 `pub(super)`（模块内可见），跨模块不可用；为它再放宽一层可见性，
  收益不抵风险。pruner 同样保留尾部保护窗口、同样保证工具往返配对。
- **强度降级改成往请求里塞一个「已降级」标记字段**：
  拒绝。`ProviderRequest` 是 wire 面结构，加字段等于改序列化契约；
  而这件事的消费者是缓存归因（`prefix_mutation_reasons`）与 trace，不是上游。
- **notice 新建一个协议事件类型**：
  拒绝。`TurnStreamEvent` 是通用结构，`kind` 就是为这种分类存在的；
  新增类型会同时改 trait 与所有实现，越界。
- **窗口收缩时直接丢弃全部历史（保底不 400）**：
  拒绝。丢光历史等于让新模型失忆，比 400 更糟——用户会得到答非所问的结果
  且没有任何报错。裁剪必须保留尽可能多的尾部上下文。

### 本波未做

无。L3 三项（notice / 窗口收缩 / 强度降级）均已交付并测试。

## 审核修复章节：PR 284 三条 P1（2026-12-16，第四阶段）

`Pony Agent Review` 在 2026-12-16T00:49 给出 CHANGES_REQUESTED，列了三条 P1。三条都是
**真缺陷**（不是风格问题），且都被同一类测试盲区掩盖：既有用例一律用
`turn_input(SESSION_A, None)` 驱动，而生产路径（TUI `build_turn_input`、桌面
`orchestration.ts`）**恒带显式身份**。下面按「缺陷 → 修法 → 反向证据」记录。

### P1-1 `explicit-turn-input-blocks-session-selection`

**缺陷**：`rebind_provider_at_hop_boundary` 开头 `if input.provider_id.is_some()
|| input.model_id.is_some() { return None }`，两个 retire 函数同款早退。生产路径恒传界面
当前选择 ⇒ 用户在一个 turn 中途切模型，下一跳永远仍用旧模型，`pending` 也永不退休。
ADR 主场景（「界面已切换、轮次内仍用旧模型」）在生产里依然复现。

**修法**：显式身份**不是整轮否决，而是「起点快照否决」**。`prepare_turn` 在
`resolve_provider` 之前拍一张 `turn_start_selection` 快照放进 `PreparedTurn`；hop 边界只在
「当前 `registry.current` 与这张快照**不等**」时才让位给会话级选择：

```
显式身份存在 && current == turn_start  ⇒ 显式优先（契约 §1 / B2 逐字保持）
显式身份存在 && current != turn_start  ⇒ 本轮中途被改写，让位（下一跳生效）
无显式身份                              ⇒ 让位（本来就该参与解析）
```

退休侧同步去掉早退：`retire_session_model_selection` / `retire_matching_session_model_selection`
不再看 `input.provider_id/model_id`，防误退改由「调用点只在响应到手后调用」+
「`registry.current == 本次用掉的选择` 等值判定」承担——两者都是结构性事实，
不依赖对显式身份的猜测。

**反向证据**：`p1_explicit_turn_input_still_honors_mid_turn_switch`（生产形状 + 中途切换
⇒ hop2 出站 model == 新模型，且 `last_used` == 新模型、`pending` 清空）与
`p1_explicit_turn_input_still_wins_over_preexisting_pending`（起点前的 pending 仍被显式压住）。
回退本修复后前者红、后者仍绿——证明两条锁的是不同行为，不是同一件事的两种写法。

### P1-2 `retire-marks-unused-selection-last-used`

**缺陷**：`*applied = Some(selection)` 同时承担「防重复解析」与「可退休」两种语义。跳过分支
（③ 解析回当前身份 / ③b 目标不可用 / ③c 跨族重建失败）也写它，随后
`hop_rebind.retire_applied` 把**从未发出过请求**的选择写进 `last_used` 并清空 `pending`，
两态不变量被破坏。

**修法**：把两种语义拆成两个字段，收进 `HopRebindBook`：
`applied`（真换绑成功 ⇒ 可退休）与 `skipped`（解析过但不切 ⇒ 只防重复解析）。
`retire_applied` 只读 `applied`。防重复解析改成 `applied == sel || skipped == sel`。

**反向证据**：`p1_unusable_rebind_target_is_not_retired_as_last_used`——pending 指向缺凭证
provider 时，`last_used` 不得变成该不可用选择、`pending` 必须原样保留。回退本修复即红。

### P1-3 `retrim-overwritten-by-transcript-rebuild`

**缺陷**：顺序是「先用未裁剪的 `next_request` 重建转录 → 再 retrim → 最后
`*accumulated_messages = rebuilt`」。最后一步用「基于未裁剪 input 物化出的转录」覆盖了
retrim 结果；而 `openai_messages_with_tool_result` 在 accumulated 非空时直接采用它，
**跳过** `request.input` 的裁剪 ⇒ 第 2 个及以后的 hop 边界收缩窗口后，小窗口模型仍收到
超限历史。

**修法**：顺序改成「**先**裁 `request.input` → 再重建转录 → **最后**裁重建结果」：

```
shrunk_window_budget()        // 判据：input_budget_tokens 严格变小
trim_request_input_for_window()   // 面 1，早于重建
rebuild_followup_messages_for_batches()  // 以已裁剪的 request 为基线
*accumulated_messages = rebuilt
prune_accumulated_for_window()    // 面 2，晚于重建
```

顺带修正面 1 的保留位：原实现只保「最后一条（本轮用户消息）」，会把 system/指令前缀
一起当历史丢掉——模型失去全部行为约束。现在保留位 = 稳定系统前缀 + 当前用户消息，
与 `build_layered_turn_context` 自己的裁剪口径同源。

**反向证据**：`p1_second_hop_boundary_shrink_also_trims_outbound_request`——三跳
（宽 → 中 → 窄），断言 hop3 不含最早历史、整份 token ≤ 窄窗口、最近历史仍在、不 400。
必须三跳：P1-3 只在 `prior_batches` 非空的那个边界暴露。回退本修复即红。

### 同批修的非阻断项

- **同步路径 `run_turn` 首跳退休**：原同步路径既无 hop 重绑也无退休 ⇒ pending 永驻。
  补上首跳 `retire_matching_session_model_selection`。**hop 重绑仍只在流式路径**：
  桌面（`start_graph_run_stream`）与 TUI 都走流式入口，同步 `run_turn` 当前无前端调用方，
  不为它复制一套重绑。
- **`clear_session` 接线**：会话删除时清掉两态状态（原零生产调用方 ⇒ 按 session_id 无界
  增长、id 复用会读到上一会话的选择）。
- **TUI 偏离比较不含 `reasoning_effort`**：**不改**。强度是独立维度，
  `TurnInput.reasoning_effort` 本身就会被 `resolve_provider_for_session` 采纳
  （`reasoning_effort.or(selection.reasoning_effort)`），不需要借道会话级分支；
  把它并进「偏离」判定反而会让「只改强度」误触发一次 provider 重解析。
- **入参长度约束**：`set_session_model_selection` 的三字段长度上限**未加**。
  注册表已按 `session_id` 分桶且会话删除时清理，超长 id 的风险面是「内存占用」，
  与既有 `SessionPolicyRegistry` 同构、同口径；单独给这一条加限制会造成两个注册表
  不一致的入参契约。

### Alternatives considered

- **把两个 retire 函数改成「只在无显式身份时退休」，并让生产路径不传显式身份**
  （审查给的另一条可选路）：拒绝。那会把「界面当前选择」这个事实从 `TurnInput` 上抹掉，
  首跳解析、per-call 归因、子代理继承全都依赖它；改一个字段的语义去绕开一个分支判断，
  代价远大于收益。
- **`turn_start_selection` 改存在 `AgentRuntime` 上而不是 `PreparedTurn` 上**：
  拒绝。它是**轮次级**事实，放 runtime 会让并发 turn 互相覆盖；放 `PreparedTurn` 天然
  随轮次生命周期，且溢出自救重跑 `prepare_turn` 时会自动刷新成新起点（正是想要的语义）。
- **跳过记账与退休候选共用一个 `Option`，靠额外 bool 区分**：拒绝。两个 `Option` 字段
  在类型上就表达了「这是两种事实」，比一个 `Option + bool` 更难写错。
- **窗口收缩改成「先重建、再对重建结果裁一次」**（审查给的另一种顺序）：等价可行，
  但那条路要在裁剪后重新估算并可能二次重建；「先裁 input 再重建」只重建一次，
  且裁剪口径与 `build_layered_turn_context` 完全同源。
- **同步路径也复制一套 hop 重绑**：拒绝。零调用方的路径上复制 200 行重绑逻辑，
  等于给未来留下两份必然漂移的实现。范围边界写进本节，需要时再补。

## 合并 main 后的交点缺陷：hop 边界压缩把已裁剪的请求重新撑破（2026-12-16，第五阶段）

### 问题

本分支与 main 合并（main 已含 #302「hop-boundary pre-step compaction」）后，三条 W-C
窗口收缩用例由绿转红，其中 `c1_shrinking_window_trims_history_and_turn_still_succeeds`
的直接现象是「期望 2 次真实出站、实际 3 次」，而第 3 次的响应是 400。

线上日志给出了根因：

```
turn:hop-prestep-failed session=session-model-selection-a
  err=provider 返回错误状态：400 Bad Request
  响应正文：{"error":{"code":"context_length_exceeded",
    "message":"This model's maximum context length is 32768 tokens.
               However, your messages resulted in 42196 tokens."}}
```

两个改动各自都是对的，错在**执行顺序与数据面不一致**：

1. 本波换绑（`rebind_provider_at_hop_boundary`）在窗口收缩时已经把**这一跳要发出去的**
   请求面裁进新预算（面 1 `request.input` + 面 2 native 转录），所以 followup 请求本身是安全的；
2. #302 的 `prepare_hop_boundary_compaction` 在换绑**之后**运行，它读的是**会话快照全量历史**
   （`snapshot.history` / `provider_native_transcript`），完全看不到第 1 步那份裁剪结果；
3. 于是它判断「超阈值、该压缩」，拿 42196 tokens 的历史去请求压缩——而压缩请求本身仍受
   新模型 32768 的小窗口约束，直接被 400 拒掉。压缩失败后 turn 继续用未压缩状态走 followup，
   于是多出一次失败出站。

这不是「测试过时」，是**真实的线上缺陷**：用户在 turn 中途切到小窗口模型，会先吃一次
无意义的 400，日志里表现为 `hop-prestep-failed`，很容易被误读成「压缩功能坏了」。

### Decision

`HopRebindBook` 新增 `shrunk_this_hop` 标记，换绑成功且窗口收缩时置位；
`turn_stream.rs` 的 hop 边界压缩门控读该标记（`HopRebindSlot::window_shrunk_this_hop()`），
**本跳跳过压缩**，并留一行 `turn:hop-prestep-skipped-shrunk-window` 日志。

语义边界刻意收窄：只抑制「同一跳、窗口刚收缩过」这一次压缩。换绑没发生、或换了模型但
窗口没缩小时该标记为 `false`，`prepare_hop_boundary_compaction` 的行为逐字不变——#302 的
既有语义（含 `replace_generation` 门控、`prestep_attempted_generation` 防重复）完全保留。

为什么「跳过」是安全的：换绑的裁剪已经保证**这一跳真正发出去的请求**落在新窗口内（面 1 +
面 2 覆盖 `openai_messages_with_tool_result` 在 accumulated 非空时采用的那条 wire 路径）。
压缩在这里的唯一价值是「省 token」，而它当前的输入面注定失败；等下一跳（窗口不再收缩）
压缩会照常按 #302 的规则运行。

### 验证

- 修复后 `model_selection` 28 例全绿（修复前 25 passed / 3 failed）；
- **回退负样本**：把门控改成 `if false && …` 后，恰好这 3 条转红
  （`c1_shrinking_window_…`、`p1_3_second_boundary_shrink_…`、
  `p1_second_hop_boundary_shrink_also_trims_outbound_request`），其余 25 条仍绿
  ⇒ 证明这 3 条真的由该修复转绿，不是假绿；
- core lib 全量 640 例、pony-tui lib 421 例全绿；
- `cargo check --workspace --all-targets` exit 0。

### Alternatives considered

- **让 `prepare_hop_boundary_compaction` 改读 `accumulated_messages`（即换绑裁好的那份）**：
  拒绝。它需要的是**会话级**压缩（改写 `snapshot.history` 与 `display_history` 双投影），
  入参天然是全量快照；把它改成读某一跳的 wire 面，等于把「会话压缩」降级成「这一跳临时瘦身」，
  会让 #302 的双投影与 `replace_generation` 语义一起失真。这是修错层。
- **把换绑挪到压缩之后**：拒绝。换绑必须在「下一跳请求发出前」生效（契约 §2.1），
  而压缩也要在发请求前完成；两者都在这个窗口里，挪顺序只是把 400 换个位置出现
  （压缩会按**旧**大窗口判断「不需要压缩」，然后 followup 用未裁剪历史撞小窗口）。
- **换绑时顺手把会话快照也裁掉**：拒绝。会话历史是持久事实（用户可见的 UI 时间线），
  换模型不该销毁历史；那是压缩该做的事，不是切换模型的副作用。
- **压缩失败时重试一次（用裁剪后的面）**：拒绝。多一次必然失败的请求只是把 400 变成
  两个 400；根因是「输入面选错了」，不是「重试不够」。
- **只改测试期望（接受 3 次出站）**：拒绝。第 3 次是 400 失败请求，把它写进期望等于
  把线上缺陷固化成契约——这正是「测试服从实现」的反模式。
