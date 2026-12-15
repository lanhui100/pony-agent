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
