# Prompt Cache 命中率排查：Pony Agent vs DeepSeek Harness (dsh) 源码对照分析

- **排查日期**：2026-12-13
- **对应待办**：`B1797122413219`
- **DeepSeek Harness (dsh) 基线**：`https://github.com/deepseek-ai/deepseek-harness.git` @ `bb6cdc38265d7e445b9ae6e18ff025cc918a9b87`（`2026-12-12 18:18:00 +0800`，`dsh-0.3.0-rc.1`）
- **Pony Agent 基线**：`/home/spark/pony-agent` @ `b55906c8`（`main` 基线）

---

## 一、执行摘要

Pony Agent 已具备较好的**单会话首段 System 前缀稳定性**（`WorkspaceHotloader` 使用 `BTreeMap` 且冻结会话基线，工作区使用默认 `serde_json` 不开启 `preserve_order` 保证 JSON 键序确定性，且 `context_cache_red_contract.rs` 守住了 `System..=User_1` 的字节一致）。

但对照 `deepseek-harness`（下称 DSH）源码逐层审计后，发现 **5 组结构性根因** 会系统性击穿跨轮次、跨调用与跨会话的 Prompt Cache，其中 **3 组为 P0 级（单条即可导致历史段或整包缓存命中率归零）**：

| 优先级 | 根因 | 影响范围 | 实证位置（Pony） | DSH 对照做法 |
| :--- | :--- | :--- | :--- | :--- |
| **P0** | 尾部 `<system-reminder>` 与技能手势注入**发送了但未落盘到 `provider_native_transcript`** | Turn 2 在 `User_1` 后第 1 条消息即字节分叉，**整段多轮历史 100% miss** | `crates/pony-agent-core/src/agent/context.rs:641-646`, `turn_prompt_content.rs:96-105`, `runtime/tool_recovery.rs:531-541`, `runtime/trace_timeline.rs:59-85` | `runtime-context.ts:37-93`, `agent.ts:433-460`：所有注入按 `deepEqualJson` 仅在变化时追加并**原样落盘**为 `user/message` |
| **P0** | 工具结果双套裁剪预算（`PROVIDER_FOLLOWUP` vs `TRANSCRIPT`）且**每次加载历史无条件就地重写**；外加轮内软裁剪与 Anthropic 不裁剪/回退 `request.input` | 任意工具输出 `>8,192` 字符在 Turn N 发送形态与 Turn N+1 回放形态不一致，**命中率在工具结果处断崖归零** | `crates/pony-provider/src/provider/wire_format.rs:1207-1212, 1229-1255`, `crates/pony-protocol/src/tool_pruner.rs:26-37`, `crates/pony-agent-core/src/agent/context_window.rs:384-397`, `runtime/tool_recovery.rs:619-640` | `compaction-basic/src/index.ts:333, 372-380`：仅在 `totalTokens >= thresholdTokens` 或溢出时触发一次性裁剪 |
| **P0** | Anthropic 生产路径 **0 个 `cache_control` 断点**（`anthropic_system_payload` 仅测试辅助函数调用） | Anthropic 后端 **Prompt Cache 实际未启用** | `crates/pony-provider/src/provider/wire_format.rs:296-309, 601-629, 649-705, 1347-1382, 1609-1625`, `crates/pony-provider/src/provider/mod.rs:1400, 1620, 1729, 2425` | `llm-pi-ai/src/adapter.ts:166`, `catalog.ts:144, 306, 512, 529`：`cacheRetention` + `cacheControlFormat: 'offer'` + `supportsToolCacheControl` |
| **P1** | `Session label: graph=... / session=...` 放在 `semistable` 系统头最前 + `memory` 作为 `system` 插在对话历史之前 + `delegation_pool` 每次读盘注入 | 阻断跨会话/父子 Agent 共享前缀；记忆或委派池变动即击穿全量历史缓存 | `crates/pony-agent-core/src/agent/context.rs:470, 636-640, 963-966`, `turn_prompt_content.rs:87-90`, `orchestration/delegation_bridge.rs:238-244` | `llm-deepseek/src/adapter.ts:159`, `llm-pi-ai/src/adapter.ts:282, 526`, `agent-instructions/src/index.ts:75-92`：会话 ID 走 HTTP Header / `prompt_cache_key`，增量指令/记忆追加到尾部 |
| **P1/P2** | OpenAI（首轮 + 3 处 follow-up）/ Responses 缺 `prompt_cache_key`；外部 MCP 工具未排序；400 条硬滑窗与已知/未知窗口每轮滑窗截断；`minimal_mode` `volatile` 中 `meter_line` 逐轮变化 | 路由粘性弱、多 MCP 抖动、长对话滑窗每轮失效、精简模式尾部提醒无法去重 | `crates/pony-provider/src/provider/mod.rs:1286, 1493, 1579, 2275-2342`, `crates/pony-provider/src/provider/responses_api.rs:839-866`, `wire_format.rs:216-255`, `context.rs:97, 487-559, 779-783`, `context_window.rs:50-53, 389`, `minimal_mode.rs:132-160` | `llm-pi-ai/src/adapter.ts:282, 526` 固定传 `sessionId` 作 `prompt_cache_key`；无每轮滑窗 |

---

## 二、六维度源码级对照分析

### 维度 1：System Prompt 结构与动态字段隔离

- **Pony 现状**：
  - `crates/pony-agent-core/src/agent/context.rs:963-966` 在 `semistable` 段头部写入 `Session label: graph=<id> / session=<id>`，位于 `AGENTS.md` 与 Skills 清单之前。同一工作区下不同会话、主会话与子智能体（Subagent）之间无法复用该段及其后全部前缀。
  - `crates/pony-agent-core/src/agent/context.rs:636-640` 与 `crates/pony-agent-core/src/agent/turn_prompt_content.rs:87-90` 将 `memory` 作为 `role=system` 消息置于 `conversation_carry_messages`（对话历史）之前。一旦记忆摘要刷新，历史段前缀立即全部失效。
  - `crates/pony-agent-core/src/agent/context.rs:470` 与 `crates/pony-agent-core/src/agent/orchestration/delegation_bridge.rs:238-244` 每轮从磁盘重新加载 `delegation_pool` 配置并拼入系统上下文；若配置或冷却状态变更，会在会话中途抖动 `semistable` 前缀。
  - `crates/pony-agent-core/src/agent/minimal_mode.rs:132-160` 已将 `meter_line` 放入 `volatile` 段（未污染 `semistable`），但因其中包含逐轮递变的计数/进度文本，后续做尾部 `<system-reminder>` 内容去重时会每轮必变而无法短路。
  - **正向点**：`WorkspaceHotloader`（`crates/pony-tools/src/workspace_hotloader.rs`）使用 `BTreeMap` 枚举工作区文件并冻结单会话基线，工作区文件扫描本身无顺序抖动。
- **DSH 做法**：
  - 会话标识不写进 System Prompt，而是作为带外路由键：DeepSeek 适配器通过 HTTP 头 `x-deepseek-harness-session-id` 传递（`packages/providers/llm-deepseek/src/adapter.ts:159`），OpenAI/Pi-AI 适配器映射为 `prompt_cache_key`（`packages/providers/llm-pi-ai/src/adapter.ts:282, 526`）。
  - 动态指令/记忆变更通过增量事件追加在对话尾部（`packages/plugins/agent-instructions/src/index.ts:75-92`），不回改前缀。

### 维度 2：多轮历史序列化与尾部 `<system-reminder>` 持久化（P0 核心失血点）

- **Pony 现状**：
  - 每次发请求时，`crates/pony-agent-core/src/agent/context.rs:641-646`、`turn_prompt_content.rs:96-105`、`crates/pony-agent-core/src/agent/runtime/turn_prep.rs:152-157` 与 `skill_invocation.rs:592-599` 会在当前 `User_N` 之后附加一条 `role=user` 的 `<system-reminder>`（或技能手势正文）。
  - 但当 Turn N 结束落盘 `provider_native_transcript` 时（`crates/pony-agent-core/src/agent/runtime/tool_recovery.rs:531-541`、`crates/pony-agent-core/src/agent/runtime/trace_timeline.rs:59-85`），仅持久化 `User_N` 与 `Assistant_N` / `Tool_N`，**这条实际发给模型的尾部 `<system-reminder>` 被丢弃**。
  - 于是：
    - Turn 1 实际发送：`[System..., User_1, <system-reminder>_1]`
    - Turn 2 实际发送：`[System..., User_1, Assistant_1, User_2, <system-reminder>_2]`
  - 在模型侧 KV Cache 比对时，Turn 2 在 `User_1` 之后的第 1 条消息（`Assistant_1` vs `<system-reminder>_1`）立即字节分叉——**此前已缓存的 `Assistant_1` 及之后全部多轮历史 0% 命中**。
  - 既有契约测试 `crates/pony-agent-core/tests/runtime_suite/context_cache_red_contract.rs:155-189` 仅断言了 `&req2.native_messages[..=u1_pos] == prefix1`（只检查到 `User_1` 为止），因此未能拦截该退化。
- **DSH 做法**：
  - `packages/core/agent-loop/src/runtime-context.ts:37-93` 与 `packages/core/agent-loop/src/agent.ts:433-460` 对运行时上下文做 `deepEqualJson` 比较：无变化时不注入；有变化时作为普通 `user/message` 写入会话日志并**永久保留在后续轮次历史中**，保证 Turn N 发出的完整字节前缀严格是 Turn N+1 的真前缀。

### 维度 3：Tool Definitions 顺序与序列化确定性

- **Pony 现状**：
  - **正向点**：工作区 `Cargo.toml` 使用默认 `serde_json`（未启用 `preserve_order`），内部 `Map` 为 `BTreeMap`，JSON Object 键序天然确定。
  - **缺口**：`crates/pony-provider/src/provider/wire_format.rs:216-220, 252-255` 在拼接内置工具与外部 MCP 工具（`external_views`）时，外部工具视图未做按名称字典序排序；当多个 MCP server 并发注册完成顺序变化时，会直接导致 `tools` 数组顺序漂移，击穿整包缓存（多数供应商将 `tools` 纳入前缀最顶端）。
- **DSH 做法**：工具注册表按稳定名称排序后再序列化，且不在轮次间动态插删已注册工具。

### 维度 4：Tool Result 裁剪与历史压缩时机（P0 核心失血点）

- **Pony 现状**：
  - 同一份工具输出在 OpenAI 路径下存在两套不同预算与不同文本模板，按字符长度分两段触发分叉：
    1. **轮内续调（in-turn follow-up）**：`crates/pony-provider/src/provider/wire_format.rs:1229-1255` 使用 `PruneBudget::PROVIDER_FOLLOWUP`（`12_000 / 4_500 / 2_500`，JSON 包装，`crates/pony-protocol/src/tool_pruner.rs:33-37`）。
    2. **跨轮回放（transcript load）**：`crates/pony-agent-core/src/agent/context_window.rs:384-397` 每次加载历史都无条件调用 `prune_native_messages_in_place`，使用 `PruneBudget::TRANSCRIPT`（`8_192 / 4_096 / 1_024`，`PRUNE_MARKER` 纯文本，`crates/pony-protocol/src/tool_pruner.rs:26-30`）。
  - 具体分叉区间：
    - `8,193..=12,000` 字符：Turn N 轮内以**原始全文**发送，但 Turn N+1 回放时被就地重写为 8k `PRUNE_MARKER` 版。
    - `>12,000` 字符：Turn N 轮内以 12k JSON 包装版发送，原始全文落盘，Turn N+1 回放时又被重写为 8k `PRUNE_MARKER` 版。
    - **Anthropic 差异**：`wire_format.rs:1207-1212` 在轮内 follow-up 对 Anthropic 工具结果不做裁剪（发送原始全文），且若 `native_messages` 为空或格式不匹配，`wire_format.rs:650-660` 与 `provider/mod.rs:416-431` 会回退到 `request.input` 拼接形态，进一步放大跨轮差异。
  - **轮内与跨轮多处滑动裁剪**：
    - `crates/pony-agent-core/src/agent/runtime/tool_recovery.rs:619-640`（`maybe_soft_trim_accumulated_followup_messages`）会在轮内累积工具结果超限时中途重写已发送的早期工具消息。
    - `crates/pony-agent-core/src/agent/context.rs:97, 779-783` 与 `context_window.rs:50-53, 389` 存在 **400 条消息硬滑窗上限**；当会话超过 400 条或**已知窗口用量超过 80%** 以及 `context_window_tokens()` 返回 `None` 时（`context.rs:487-504, 539-559`），都会退化为每轮滑窗丢弃最早消息，导致滑窗生效后每轮前缀头部移动、缓存每轮失效。
- **DSH 做法**：
  - `packages/compaction/compaction-basic/src/index.ts:333, 372-380` 平时保持历史原样不动，仅当 `totalTokens >= thresholdTokens` 或服务端返回上下文溢出时才执行一次显式 compaction，使两次 compaction 之间的所有轮次保持 100% 前缀稳定。

### 维度 5：Provider 侧 Cache 显式参数与断点（P0/P1）

- **Anthropic（P0）**：
  - `crates/pony-provider/src/provider/wire_format.rs:601-617` 虽然实现了带 `cache_control: {"type": "ephemeral"}` 的 `anthropic_system_payload`，但该函数**仅被测试辅助函数 `build_anthropic_test_request_payload`（`wire_format.rs:619-629`）调用**（注意：`context_cache_red_contract.rs` 中既有 `red_test_anthropic_system_request_injects_cache_control` 测的是该测试辅助函数而非生产 `provider/mod.rs`，形成了“测试全绿但生产 0 断点”的假阳性）。
  - 生产路径 4 处调用（`crates/pony-provider/src/provider/mod.rs:1400, 1620, 1729, 2425`）全部调用纯字符串 `anthropic_system_text`；同时 `anthropic_tools_payload`（`wire_format.rs:296-309`）、`anthropic_conversation_messages`（`wire_format.rs:649-705`）、`anthropic_messages_with_tool_result`（`wire_format.rs:1347-1382`）与 `anthropic_followup_messages_for_tool_results`（`wire_format.rs:1609-1625`）均未挂载任何 `cache_control` 断点。
  - **DSH 对照**：`packages/providers/llm-pi-ai/src/adapter.ts:166` 与 `catalog.ts:144, 306, 512, 529` 统一通过 `cacheRetention`、`cacheControlFormat: 'offer'` 与 `supportsToolCacheControl` 在 system、最后一个 tool 与对话历史末尾稳定放置断点。
- **OpenAI / Responses API（P1）**：
  - `crates/pony-provider/src/provider/mod.rs:2275-2342`（首轮请求）以及 **3 处 OpenAI follow-up 请求构造点**（`provider/mod.rs:1286, 1493, 1579`）与 `crates/pony-provider/src/provider/responses_api.rs:839-866` 均未传 `prompt_cache_key`（无法将同一会话固定路由到同一 KV Cache 分片）。
  - **DSH 对照**：`packages/providers/llm-pi-ai/src/adapter.ts:282, 526` 传入 `sessionId` 作为 `prompt_cache_key`。

### 维度 6：可观测性与防回归自检

- **现状缺口**：
  - 既有 `context_cache_red_contract.rs` 仅校验 `..=u1_pos`，覆盖不到 `User_1` 之后尾部 `<system-reminder>` 未落盘导致的 Turn 2 前缀分叉、双套工具裁剪预算分叉以及跨会话 `Session label` 分叉；同时 `red_test_anthropic_system_request_injects_cache_control` 仅测测试 helper，未覆盖生产路径。
- **本次已落地机械自检（正向契约，不锁定缺陷）**：
  - 在 `crates/pony-agent-core/tests/runtime_suite/context_cache_red_contract.rs` 中：
    1. **常绿正向不变量** `prompt_cache_persisted_tail_reminder_preserves_full_turn1_prefix`：验证当 Turn 1 完整消息（含尾部 `<system-reminder>`）落盘进入 `provider_native_transcript` 时，`req1.native_messages` 100% 成为 `req2.native_messages` 的逐字节真前缀。
    2. **Wave 1 正向红基线（`#[ignore]`）** `red_wave1_tool_result_over_8192_stays_stable_between_followup_and_transcript_prune`：直接调用真实生产函数 `pony_protocol::tool_pruner::prune_native_messages_in_place` 与 `PruneBudget`，约束 `>8,192` 字符工具结果在轮内与跨轮回放形态一致（Wave 1 落地后去掉 `#[ignore]` 即转绿）。
    3. **Wave 3 正向红基线（`#[ignore]`）** `red_wave3_cross_session_same_workspace_shares_prefix_up_to_user1`：约束同工作区不同 `session_id` 在 `User_1` 之前共享完整系统前缀（Wave 3 外置 `Session label` 后去掉 `#[ignore]` 即转绿）。

---

## 三、按投入产出比（ROI）排序的优化改造方案

建议按以下 4 个小步 PR 顺序推进，每步均可通过 `cache_read_tokens / input_tokens` 与机械前缀自检独立验证：

1. **Wave 1（最高 ROI，P0）：统一工具结果裁剪时机 + 落盘尾部 `<system-reminder>`**
   - 将 `PruneBudget::PROVIDER_FOLLOWUP` 与 `PruneBudget::TRANSCRIPT` 合并为单一落盘形态（工具结果入库时即按统一预算落盘，加载历史不再就地二次改写；同步对齐 Anthropic 路径并移除轮内回改历史消息的软裁剪）。
   - 对尾部 `<system-reminder>` 引入 DSH 同款 `deepEqualJson` / 内容哈希去重：无变化不发；有变化则随 Turn N 原样落盘进 `provider_native_transcript`，使 Turn 1 的完整 `[System + User_1 + Reminder_1]` 成为 Turn 2 的严格真前缀。
   - **预期收益**：多轮长对话（尤其是高频工具调用）在 DeepSeek / OpenAI 自动前缀缓存下的 `cache_read_tokens` 命中率从接近 0% 恢复到 70%~90%+。

2. **Wave 2（高 ROI，P0）：打通 Anthropic 生产路径 `cache_control` 断点**
   - 将 `crates/pony-provider/src/provider/mod.rs:1400, 1620, 1729, 2425` 切换至 `anthropic_system_payload`（启用 `ephemeral` 断点），并在 `anthropic_tools_payload` 最后一个工具定义以及 `anthropic_conversation_messages` / `anthropic_messages_with_tool_result` / `anthropic_followup_messages_for_tool_results` 历史末尾追加 `cache_control` 断点（上限 4 个），同时将 `red_test_anthropic_system_request_injects_cache_control` 升级为覆盖生产路径。
   - **预期收益**：Anthropic 后端从 0 命中直接启用完整三级缓存（Tools + System + History）。

3. **Wave 3（中 ROI，P1）：会话 ID 外置 + `prompt_cache_key` + `memory` / `delegation_pool` 稳定化**
   - 从 `semistable` 头部移除 `Session label: graph=... / session=...`（改走请求头 / `prompt_cache_key` 或尾部瞬态区）。
   - 在 OpenAI Chat Completions（首轮 + 3 处 follow-up）与 Responses API 请求体透传稳定的 `prompt_cache_key: session_id`。
   - 将动态更新的 `memory` 从历史前移至尾部增量或仅在会话启动时冻结注入；`delegation_pool` 按会话快照冻结，避免中途读盘抖动前缀。
   - **预期收益**：跨会话、父子 Agent、以及多副本推理集群下的前缀共享与路由命中显著提升。

4. **Wave 4（低成本防抖，P2）：外部 MCP 工具排序 + 一次性 compaction 替代每轮滑窗 + `minimal_mode` 稳定化**
   - `crates/pony-provider/src/provider/wire_format.rs:216-255` 对 `external_views` 按 `name` 稳定排序。
   - 以一次性显式 compaction 替代 400 条硬滑窗、已知窗口 `>80%` 滑窗与未知窗口每轮丢弃最早消息的滑窗（`context.rs:97, 487-559, 779-783`、`context_window.rs:50-53, 389`）。
   - 稳定化 `minimal_mode.rs:132-160` 中 `volatile` 段的 `meter_line`（仅在阈值跨档时更新，配合尾部去重短路）。
