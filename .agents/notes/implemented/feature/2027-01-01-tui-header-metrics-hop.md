# Agent Note: TUI header 指标改为末次模型调用（hop）口径（去 token 段 / 缓存一位小数 / 上下文进度条）

Status: implemented

## Problem

2027-01-01 现场实验的 K1 曾把「TUI 缓存 97% vs 日志 99.3%/99.5%」判为口径差异（会话累计
`Σ命中 / Σ输入` vs 单次调用），并保留会话累计不改。用户随后明确否决该展示口径：header
应当展示**每一次模型调用（hop）接口返回的单次读数**，而不是会话累计；同时给出头部状态栏
三条调整：

1. 去除「输入/输出 token」数值段（`↑in ↓out`）；
2. 缓存改为**每次接口返回的缓存命中**，显示一位小数，计算仅作兜底；
3. 上下文改为**每次模型调用 hop 返回的输入 / 模型上下文窗口**，显示进度条 + 百分比；
   其余（速度、首 token 等）不变。

会话累计口径本身没有计算错误（复算 live 会话 `Σhit/Σinput = 97.58%`，与 UI 一致；拉低累计的
是一条 `session_summary_changed` 前缀失效调用，单条 miss 26.2 万 token），但「会话累计」
与用户想看的「本次调用」语义不同，展示面应以用户口径为准。

## Decision

1. **移除 Tokens 指标段**：`crates/pony-tui/src/tui/render/metrics.rs::metrics_segments` 不再产出
   `↑in ↓out` 段，`MetricsKind::Tokens` 一并删除（让位优先级变为 Cache → Context → Speed → FirstToken）。
   会话累计台账 `SessionUsageLedger` 保留（其它消费者仍用），只是不再上 header。
2. **缓存段 = 末次 hop 接口返回口径，一位小数，官方字段优先、计算兜底**：
   - 主路径：`TurnMetricsSnapshot::cache_hit_ratio`（core 由末条 per-call 记录的官方
     `cache_hit_input_tokens / context_input_tokens` 同源算出，TUI 不重算）；
   - 兜底路径（快照缺席：旧事件 / `/resume` 恢复）：用**同一 hop** 的命中 / 输入经 core
     `format_ratio_percent_tenths(hits, input)` 计算（`hits > input` ⇒ `None`，fail-closed 不 clamp）；
   - 快照在但无值 ⇒ 不展示（未知 ≠ 0%）；
   - 新增核心格式化真值 `format_unit_fraction_percent_tenths(ratio)` / `format_ratio_percent_tenths(n, d)`
     （`crates/pony-protocol/src/metrics_snapshot.rs`）：一位小数四舍五入，部分命中四舍五入会到
     `100.0` 时向下取整到 `99.9`（延续 ADR `2026-11-12-metrics-percent-honesty` 的「部分命中不得显示满命中」）。
   - 为恢复会话（`/resume` 无本轮快照）新增 `TuiState::last_cache_hit_tokens: Option<u64>`
     （`session_live_view` 镜像、`reset_session_scope` 清空、`apply_turn_usage` 同步），
     hydrate 侧由新增 `last_cache_hit_input_tokens(&SessionSnapshot)`（与 `last_context_input_tokens`
     同一条记录同源、同压缩失效语义）回填。
3. **上下文段 = hop 返回输入 / 模型上下文窗口（进度条 + 百分比）**：
   - 输入优先 `snapshot.context_input_tokens.or(input_tokens)` → `last_context_tokens` → `total_input_tokens`；
   - 窗口优先 `snapshot.context_window_tokens` → 调用方解析的注册表真实窗口；比例一律由 core
     `context_ratio_for_window` 算出（fail-closed：越界 / 缺窗口 ⇒ `None`）；
   - 不再把 B116 投影账本（`context_surface`）作为 header 分子；账本本体与其它消费保留；
   - 渲染 `上下文 <12 格条> <百分比>`：条由 `hop_context_bar` 生成（`▬` 已占用实心块约 1/3 格高 / `⋯` 未占用虚点，均垂直居中、不顶满行高，向下取整 ⇒ 部分占用绝不满格），
     百分比仍走 `format_unit_fraction_percent`（诚实整数舍入，部分占用不得显示 100%）。
## Alternatives considered

- **保持会话累计（`Σ命中/Σ输入`）展示**：用户明确要求「我就是要单次模型 hop 的值」；累计把
  早期低命中调用与一次性前缀失效成本混进来，与「这一次调用缓存命中如何」不同义 → 落选。
- **缓存保留整数百分比（沿用旧 `format_unit_fraction_percent`）**：用户明确要求「显示一位小数点」；
  旧 ADR 曾以「43.0% 噪声」否决固定一位小数，本次按用户口径覆盖缓存段 → 落选。
- **部分命中仍用两位小数回落（`99.96`）**：会破坏「一位小数点」的字面要求；改为向下取整到 `99.9`，
  在保持一位小数的同时仍绝不高报满命中 → 落选。
- **header 继续吃 B116 投影（`projected_tokens`）**：用户要求上下文取「每次模型调用 hop 返回的输入」；
  投影是下一跳预估、不是接口返回值 → 落选（账本保留，不影响其它消费）。
- **直接读 snapshot 不做任何兜底**：`/resume` 历史会话与旧事件无快照，整段会消失；改为同一 hop
  的单次计算兜底，并保留「未知不伪造」闸门 → 落选。
- **改 `TuiState::total_cache_hit_tokens` 语义为「末次调用」**：该字段有既有跨轮累计契约（台账/测试），
  改语义会连锁破坏；新增 `Option<u64>` 字段表达「末次 hop 命中 / 未上报」更小且可区分 0 与未知 → 落选。
- **把缓存兜底分母继续用 `total_input_tokens`**：恢复会话时该值已是末次调用输入、而缓存命中字段是 Σ，
  混量纲；统一用 `hop_input_tokens`（与上下文段同一个数）→ 落选。

## Consequences

- header 指标簇文本变为 `缓存 x.x% · 上下文 <bar> y% · t/s · 首token`；宽度不足时整段让位顺序
  Cache → Context → Speed → FirstToken，带 `… ` 自描述。
- 回归面：`tui_metrics_dual_caliber.rs`（重写为 hop 口径 12 例）、`tui_metrics_snapshot.rs`（C1–C3）、
  `tui_header_metrics_overflow.rs`、`tui_dialog_wave39.rs`（A5/A7/A8/A10/A12/A13）、
  `tui_token_context_wave41.rs`（A4/A5）；
  core `percent_format_tests` 新增一位小数用例；`pony-storage` 新增 `last_cache_hit_input_pairs_with_last_settled_call`。
- 会话累计与桌面端 `HomeSidebar.vue` 口径不变（仅 TUI header 展示面切换）；B116 投影账本不动。
- 「缓存按单次 hop 显示」与旧 ADR `2026-11-12-metrics-percent-honesty` 的 `缓存 x%` 口径描述冲突，
  该处展示口径以本条为准（诚实性总原则仍沿用）。
- 已登记 backlog 批次 `20270101T021000Z-tui-header-hop`。其中 B1798741311419 记录的
  「`tui_task_visibility.rs` 审批选项断言因 K3 改中文而失效」经核查**不成立**：真值渲染文案本就是
  `AllowOnce (允许一次)`（`permission_panel.rs:107` / `render/panels.rs:785`），该断言仍有效，
  故本 PR 不修改 `tui_task_visibility.rs`（中文断言清理属另一分支 `fix/collab-modes-hitl-followups`）。
