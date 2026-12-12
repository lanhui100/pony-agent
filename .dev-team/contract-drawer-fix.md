# 契约冻结：Ctrl+T 抽屉勾选字形 + 历史会话页签回填（2026-12-12）

> 本文件是 Lead 冻结的**唯一契约真值**。Executor 与 Test Agent 都必须逐条对齐；任何偏离先在群里提出，
> 不得单方面改口径。

## 问题 1：完成态勾选在终端回落为彩色/紫色 Emoji

根因（已核实）：`✓`(U+2713) 本身是 Emoji 候选码位（`Emoji=Yes`，默认 text presentation），
一旦终端/字体回落到彩色 emoji 字体（Windows Terminal 的 Segoe UI Emoji、macOS 的 Apple Color Emoji），
会无视 ANSI 前景色直接画彩色/紫色字形。`⏸`(U+23F8)、`⛔`(U+26D4) 更严重：`Emoji_Presentation=Yes`，
**必然**走彩色字形。

### 契约 1.1：唯一完成标记常量

`crates/pony-tui/src/tui/text.rs` 新增：

```rust
/// 完成态勾选标记：`✓` + VS15（U+FE0E）强制文本呈现。
pub const GLYPH_CHECK: &str = "✓\u{fe0e}";
/// 暂停标记（替代 `⏸` U+23F8，Emoji_Presentation=Yes）。
pub const GLYPH_PAUSED: &str = "‖";
/// 未解阻塞计数前缀（替代 `⛔` U+26D4，Emoji_Presentation=Yes）。
pub const GLYPH_BLOCKED: &str = "✕";
```

规则：
- 渲染层**禁止**再出现裸 `"✓"` 字面量，一律引用 `text::GLYPH_CHECK`；
- 面板渲染路径**禁止**出现 `⏸` / `⛔` / `✔` / `✅`；
- `render_text::GLYPH_DONE` 改为等于 `text::GLYPH_CHECK`（保持既有符号名可用）。

### 契约 1.2：宽度必须把变体选择符算 0 宽

`text::char_width` 必须对 U+FE00..=U+FE0F（变体选择符）与 U+200D（ZWJ）返回 `0`。
判据：`str_width(GLYPH_CHECK) == 1`、`char_width('\u{fe0e}') == 0`。
理由：ratatui 0.29 内部用 unicode-width 0.2（已把 FE0E 判 0 宽），本仓 `str_width` 若不改会
与 ratatui 差 1 列，折行与右对齐会逐行错位。

### 契约 1.3：`clean_tool_name_display` 兼容

`text::clean_tool_name_display` 的 `trim_start_matches` 链必须同时剥掉 `\u{fe0e}`，
避免历史工具名清洗后残留零宽字符。

## 问题 2：历史会话加载后 Agents / Tasks / Jobs 页签为空

根因（已核实）：`agent_roster_state` / `subagent_runs` / `acp_delegates` / `todos_state` /
`task_board_state` / `jobs_state` 全部来自**进程内内存表**（`orchestration::TEAM_STATE`、
`pony-storage::todo` 的 `TODO_STORE`、作业注册表），进程重启或 `pony resume` 后必然为空；
只有 goal 写进了 sidecar JSON，所以「只有 goals 还在」。

### 契约 2.1：历史快照的唯一来源

新增模块 `crates/pony-tui/src/tui/session_history.rs`：

```rust
pub(crate) struct SessionHistorySnapshot {
    pub todos: Vec<TuiTask>,
    pub team_tasks: Vec<TuiTask>,
    pub subagents: Vec<SubagentViewRow>,
    pub acp: Vec<AcpDelegateRow>,
    pub jobs: Vec<JobViewRow>,
}

impl SessionHistorySnapshot {
    pub fn is_empty(&self) -> bool;
}

/// 从已持久化的会话 trace 重建只读历史视图。
pub(crate) fn from_traces(traces: &[TurnTraceRecord]) -> SessionHistorySnapshot;
```

数据源**只允许**是 `SessionSnapshot::turn_trace_history[].tool_activities[]`（已落库，含
`arguments_text` / `result_text`），不得新增磁盘 schema、不得读内存注册表。

解析口径（工具名比较用 `canonical_tool_name` 优先，回落 `name`，全部忽略大小写）：

| 工具 | 取值字段 | 产出 |
|---|---|---|
| `todo_write` / `todowrite` | `arguments_text` 的 `todos[]`（`content`/`status`） | `todos`（**整表替换**，后写覆盖前写） |
| `team_task_create` | `result_text` 的 `result`（`task_id`/`subject`/`status`/`owner`/`blocked_by`/`write_scopes`） | `team_tasks` 按 `task_id` upsert |
| `team_task_update` | `result_text` 的 `result` | `team_tasks` 按 `task_id` upsert（覆盖 status/owner） |
| `subagent` | `arguments_text.description` + `result_text`（`ok`/`result.status`/`error.message`） | `subagents` |
| `acp_delegate` | `arguments_text.agent`/`description` + `result_text.sessionId` | `acp` |
| `job_start` | `arguments_text.command`/`args`/`description` + `result_text.result.job_id` | `jobs` |

容错（fail-soft，禁止 panic）：
- JSON 解析失败 / 字段缺失 / 类型不符 ⇒ 该条跳过，**不得**凭空造行；
- `status == "planned"` 的 activity 一律跳过（未真正执行）；
- 未知工具名一律忽略；
- 同一 `job_id` / `task_id` 重复出现 ⇒ upsert 去重（后者覆盖）。

### 契约 2.2：接线与生命周期

- `TuiState` 新增字段 `pub history_snapshot: Option<SessionHistorySnapshot>`（`Default` 为 `None`）。
- `runtime_bridge::session_ops::hydrate_state_from_session` 末尾：
  `state.history_snapshot = Some(session_history::from_traces(&session_snapshot.turn_trace_history));`
  （`/resume`、队友/子会话切换、`pony resume` 启动三条路径都经本函数，只改这一处。）
- `TuiState::reset_session_scope`（`/clear` 与切会话共用）必须 `self.history_snapshot = None;`。
- 500ms 常驻刷新（`status_bar::sync_task_glance` / `projection::sync_drawer_live_sources`）
  **不得**触碰 `history_snapshot` —— 这是「回填后不会被刷回空」的唯一保证。

### 契约 2.3：渲染口径（历史只在 live 为空时兜底，绝不与 live 并列重复）

- `task_center::tasks_rows`：live（`todos_state` + `task_board_state`）**都空**且快照非空时，
  首行标题 `本会话历史（只读）`，随后渲染快照 todos 与 team_tasks。
- `task_center::agents_rows`：live 三源（roster 非 lead / subagent_runs / acp_delegates）**都空**
  且快照有 subagents 或 acp 时，分区标题 `子智能体（历史）` / `ACP 委派（历史）`，
  行**不可选中**（`pick_index` 不递增、不渲染键位提示）。
- Jobs 页签：`jobs_state` 为空（`None` 或 `jobs.is_empty()`）且快照 `jobs` 非空时，
  渲染统计行 + 历史作业行（同样不可选中）+ 提示 `历史作业不可打开详情（进程已结束）`。
- `selectable_count` 维持只看 live，**不得**把历史行算进可选范围。

## 问题 3：桌面端打开 job 详情，内容区是浅色

根因（已核实）：`src/components/jobs/JobDetailDrawer.vue` 自 #231 起整屏硬编码**深色终端外壳**
（`bg-zinc-950` / `border-zinc-800` / `text-zinc-100`，共 56 处 zinc/emerald/amber/rose 类），
而桌面主界面（`HomeWorkspace` / `JobsPanel` 的 `bg-[#fbf8f3]`、`text-stone-700`）是**浅色暖白**。
打开作业详情等于在浅色应用里砸下一块全屏黑底，与「内容部分使用浅色实现」的预期相反。

### 契约 3.1：作业详情跟随应用浅色主题

- 外壳：`bg-[#fbf8f3]`（与 `JobsPanel` 列表卡同一底色）、边框 `border-stone-200/80`、主文字 `text-stone-800`。
- 次级面（header / 命令条 / 搜索条 / footer）：`bg-[#faf6ef]`，分隔线 `border-stone-200/70`。
- 正文视口：`bg-white`、`text-stone-800`；行号 `text-stone-400`；空态/加载文案 `text-stone-400`。
- 语义色改为浅底可读档：成功 `text-emerald-600`、失败 `text-rose-600`、等待 `text-amber-600`、
  中性 `text-stone-500`；不得出现 `*-300/400` 这类仅深底可读的浅色前景。
- 遮罩保留 `bg-black/45`；抽屉阴影改 `shadow-xl`。
- 搜索命中 `<mark>` 改 `bg-amber-200/80 text-stone-900`；行高亮 `bg-amber-100/70`。

### 契约 3.2：SGR 输出配色同源改浅

`src/lib/jobOutputSanitizer.ts` 的 `FG_CLASS_MAP` / `BG_CLASS_MAP` 是**唯一**输出配色真值，
必须整体改到浅底可读档（`text-rose-600` / `text-emerald-600` / `text-amber-600` / `text-sky-600` /
`text-fuchsia-600` / `text-cyan-600` / `text-stone-500` / `text-stone-800`；背景档改 `bg-*-100`）。
TUI 侧 `job_output_sanitizer.rs` / `job_detail.rs` 的颜色映射**不动**（TUI 是深底，两者分属不同渲染面）。

### 契约 3.3：测试同步（既有断言不得删除，只允许改期望值）

`tests/JobDetailDrawer.spec.ts`：
- `renders unified dark shell style...` 用例名与 `bg-zinc-950` 断言改为浅色口径
  （用例名改 `renders unified light shell style...`，断言 `bg-[#fbf8f3]`）；
- `parseJobOutputAnsiLines` 的类名期望同步改浅色档；
- 其余（折行/宽屏/跟随/复制/终止）断言逐条保留，不得因改样式而删减覆盖面。

## 门禁与证据

- 编译：`bash scripts/cargo-lane.sh check -p pony-tui --lib`
- 单测：`bash scripts/cargo-lane.sh test -p pony-tui --lib`
- lint：`npm run rust:lint:tui`（新增代码不得让棘轮恶化）
- 新测试文件：`crates/pony-tui/src/tui/tests/drawer_history_and_glyph_tests.rs`（Test Agent 独占）
