# Agent Note: Ctrl+T 抽屉三缺陷——勾选字形彩色化、历史会话三页签空、作业详情内容区深底

Status: implemented

## Problem

用户实测 Ctrl+T 任务抽屉（`crates/pony-tui/src/tui/task_center.rs` 与相关渲染模块）报三件事，
根因互不相干，各自有代码/数据证据：

1. **完成态勾选又变彩色/紫色**。上一轮（`2026-12-09-tui-agents-tab-direct-session-and-muted-check.md`）
   只把颜色钉到 `theme::CHECK`（灰），但那不是真因：`✓`(U+2713) 是 Emoji 候选码位
   （`Emoji=Yes`，默认 text presentation），只要终端把该码位交给彩色 emoji 字体
   （Windows Terminal 的 Segoe UI Emoji、macOS 的 Apple Color Emoji），就会**无视 ANSI 前景色**
   画彩色字形。面板里还有两个更硬的雷：`⏸`(U+23F8)、`⛔`(U+26D4) 的 `Emoji_Presentation=Yes`，
   加 VS15 都不保证降级，等于必然彩色。
2. **历史会话加载后 Agents / Tasks / Jobs 三页签全空，只有 Goal 还在**。三块数据源分别是
   `orchestration::TEAM_STATE`（进程内全局 static 名册 + 子代理运行表）、`pony-storage::todo`
   的 `TODO_STORE`、作业注册表——**全是进程内内存表**，进程重启或 `pony resume` 之后必然为空；
   只有 goal 走 sidecar JSON，所以「只有 goals 还在」是结构性结果，不是某处投影写漏了。
   已核实落库侧完全够用：`session_turn_traces` 有 2193 条、`normalized_tool_activities` 72933 条，
   且 `argumentsText` / `resultText` 100% 齐全。
3. **作业详情覆盖层正文区是深底**。桌面端 `src/components/jobs/JobDetailDrawer.vue` 此前整套
   用 `zinc-950 / zinc-900` 深色终端风，而应用主界面是暖白浅色；用户明确要求内容区改浅色实现。

## Decision

### 1) 完成标记 = `✓` + VS15，宽度把变体选择符算 0

- `crates/pony-tui/src/tui/text.rs` 新增唯一常量：`GLYPH_CHECK = "✓\u{fe0e}"`、
  `GLYPH_PAUSED = "‖"`（替代 U+23F8）、`GLYPH_BLOCKED = "✕"`（替代 U+26D4）。
  面板渲染路径（`task_center` / `jobs_panel` / `job_detail` / `status_bar` / `render/panels` /
  `render_text` / `model_window_editor`）一律引用常量，禁止再出现裸 `✓` / `✔` / `✅` / `⛔` / `⏸`。
- `text::char_width` 对 U+FE00..=U+FE0F（变体选择符）与 U+200D（ZWJ）返回 `0`。
  理由：ratatui 0.29 内部用 unicode-width 0.2（已判 FE0E 为 0 宽），本仓若判 1 就会与 ratatui
  差 1 列，折行与右对齐逐行错位。`snap_col_to_glyph_start` 同步跳过零宽字形，否则带 VS15 的
  勾选会让鼠标命中列整体右偏一列。
- `text::clean_tool_name_display` 的 `trim_start_matches` 链同时剥掉 `\u{fe0e}`，避免历史工具名
  清洗后串首残留零宽字符。

### 2) 历史三个页签从已落库 turn trace 重建只读快照

- 新增 `crates/pony-tui/src/tui/session_history.rs`：`SessionHistorySnapshot`
  （`todos` / `team_tasks` / `subagents` / `acp` / `jobs`）+ `from_traces(&[TurnTraceRecord])`。
  数据源**只允许**是 `SessionSnapshot::turn_trace_history[].tool_activities[]`：不新增磁盘 schema、
  不读内存注册表。解析口径：`todo_write` 整表替换；`team_task_create/update` 按 `task_id` upsert；
  `subagent` / `acp_delegate` / `job_start` 按各自 id upsert；`status == "planned"` 跳过；
  JSON 解析失败或字段不符一律跳过该条（fail-soft，绝不凭空造行、绝不 panic）。
- `TuiState::history_snapshot: Option<SessionHistorySnapshot>` 只在
  `runtime_bridge::session_ops::hydrate_state_from_session` 末尾写一次（`/resume`、队友/子会话切换、
  `pony resume` 启动三条路径都经此函数），`reset_session_scope`（`/clear` 与切会话共用）置 `None`。
  500ms 常驻刷新（`status_bar::sync_task_glance` / `projection::sync_drawer_live_sources`）
  **不得**触碰本字段——这是「回填后不会被刷回空」的唯一保证。
- 渲染口径：历史只在 live 为空时兜底，绝不与 live 并列（同一实体两个时态并列会让用户分不清
  「现在」）。历史行一律不可选中，`selectable_count` 维持只看 live；Jobs 历史行额外带
  「历史作业不可打开详情（进程已结束）」提示。历史作业状态恒 `Completed`，时长不显示（不编造时刻）。

### 3) 作业详情覆盖层改浅底深字

- TUI 侧（`job_detail.rs`）保持陶土暖黑画布内的 `SURFACE` 弹窗，只做字形对齐（完成徽标走
  `GLYPH_CHECK`）；用户要求的「浅色」针对桌面端抽屉。
- 桌面端 `JobDetailDrawer.vue` 外壳由 `zinc-950/zinc-900` 改暖白（`#fbf8f3` 外壳、`#faf6ef`
  header/footer、正文 `bg-white`），文字统一 `stone-800/600/500`，语义色由 `*-300/400`
  （仅深底可读）提升到 `*-600`（浅底可读），SGR 背景由 `*-900/60` 改 `*-100`。
  `src/lib/jobOutputSanitizer.ts` 的 `FG_CLASS_MAP` / `BG_CLASS_MAP` 与组件同源改档，
  两侧不再各写一份色板。

## Alternatives considered

- **给 `✓` 换个纯文本字形（如 `√` U+221A）**：能回避 emoji 字体，但破坏了跨面板既有视觉语法
  （`✓ ● ○ ✕`），且用户认知里勾就是勾；VS15 是 Unicode 里唯一可机械表达的「按文本呈现」请求，
  代价最小。故保留 `✓` + VS15，仅对 `Emoji_Presentation=Yes` 的 `⏸`/`⛔` 换字形（它们加 VS15 也不保证降级）。
- **给 `char_width` 打补丁只特判 FE0E**：漏 ZWJ 与 FE00..=FE0D 的同族零宽码位，后续 emoji 序列
  （家庭/肤色修饰）仍会差列；按区间判更稳。
- **历史回填改读磁盘会话库直查**：需要在 TUI 侧引入 storage 依赖与新的查询面，属于「新增架构边界」；
  而 `turn_trace_history` 已在 hydrate 时随 `SessionSnapshot` 一并加载，零新增 IO，故选它。
- **历史与 live 并列渲染**：会出同一条任务两行（一行不可交互），用户无法判断哪行是「现在」；
  故选「live 全空才兜底」。
- **桌面端抽屉改成 `dark:` 双主题**：用户只要求浅色，双主题要维护两套色板与两套测试断言，
  成本高于收益；若将来需要深色模式再引入，见 Consequences 的复活条件。
- **历史作业行允许打开详情**：进程已结束，`job_output` 注册表里没有句柄，打开只会得到空窗口并
  误导用户以为「输出丢了」；故显式提示不可打开。

## Consequences

- 面板内所有完成标记在任何终端字体回落下都只能是灰色文本字形；`✓` 的显示宽度恒为 1 列，
  折行/右对齐/鼠标命中不再因变体选择符错位。
- 历史会话（`pony resume` / 切会话）的 Tasks、Agents、Jobs 三页签能看到本会话历史实体，
  且是只读的：不可选中、不可进入、不可打开作业详情；圈选与键位提示都不把历史行算进可选范围。
- 桌面端作业详情抽屉与主界面同为暖白浅色，SGR 输出的前景/背景色在同档色板内可读。
- 已知局限：历史快照无时间戳，故历史作业/子智能体不显示时长（宁可空着也不显示假数字）。
- 复活条件（深色主题）：若后续引入全局深色模式（`prefers-color-scheme: dark` 或设置项），
  再为 `JobDetailDrawer` 增加 `dark:` 变体并同步 `jobOutputSanitizer` 的双档色板——届时两档色板
  必须由同一份映射表派生，禁止再出现组件与 sanitizer 各写一份。
