# Agent Note: TUI @ 文件引用与 Bots/Team 模式下 @ 队员冲突消歧

Status: implemented

## Problem

TUI（`crates/pony-tui`）输入框原先仅支持以 `/` 开头的斜杠命令补全，尚不支持 `@` 符号触发工作区文件引用。用户在终端会话中描述代码改动或审查范围时，只能手工拼写相对路径，容易出错且交互效率低。

与此同时，仓库已经具备 Agent Team 多智能体协作能力（`spawn_teammate` / `send_message_in_workspace_for_host` / `/agents` 花名册，单会话上限 16 名队友，目标名经 `normalize_target` 归一化），并在看板中使用 `@owner` 标识队友。在 bots / 多队友模式下，用户也会在输入框中使用 `@队员` 来定向发送消息或委派任务，并且高频出现组合语句（例如 `@reviewer 帮我审查 @crates/pony-tui/src/tui/input.rs`）。若 `@文件` 与 `@队员` 共享同一触发符 `@` 而不做前置架构隔离，将在补全浮层展示、同名实体（如队友 `docs` 与目录 `docs/`）消歧以及提交时的消息路由阶段产生严重冲突。

## Decision

在 `crates/pony-tui` 中落地统一的 `@` 提及子系统，并将全部核心逻辑内聚在独立模块 `crates/pony-tui/src/tui/mention/`（`mod.rs`、`index.rs`、`render.rs`、`state_ops.rs`、`resolve.rs`）中，保持主事件循环与大函数满足仓库行数门禁：

1. **统一补全浮层与工作区 `@文件` 索引（Phase 1）**
   - 在 `crates/pony-tui/Cargo.toml` 复用工作区既有的 `ignore = "0.4"`，以当前会话工作区 `TuiState.workspace` 为根在后台线程异步构建遵循 `.gitignore` 的工作区文件索引（跳过 `.git`、`target`、`node_modules`、`.DS_Store`，硬上限 20,000 条，30 秒 TTL 刷新；切换会话工作区时同步 `reset_root` 并清空浮层，绝不阻塞 TUI 主循环与帧节拍）。
   - 触发检测与结构化区间：仅在行首或空白/标点边界触发（排除邮箱 `a@b.com`、奇数反斜杠转义 `\@`、斜杠命令前缀以及与 `collapsed_pastes` 重叠的区间）；补全确认后写入 `MentionSpan { start_char, end_char, kind, literal }`，与 `collapsed_pastes` 同步维护插入/删除时的字符偏移（CJK 安全），并在输入框内对文件与队友提及分别高亮渲染。
   - 键位与流式安全：在 `event_loop` 中为活跃 `@` 浮层接入 `↑`/`↓`/`Tab`/`Enter`/`Esc` 拦截，包含 `streaming` 态按 `Enter` 优先确认补全而非提交半截 `@query`；后台索引完成后按版本递增自动刷新已打开浮层的候选列表。
   - 路径安全与提示词注入：所有文件引用均经 `is_safe_workspace_rel_path` fail-closed 校验（拒绝 `..`、绝对路径、`.`/`./.` 及符号链接逃逸）；提交时默认采用**路径引用模式**，将反转义 `\@` 后的原文展示在实时气泡中，仅当存在有效文件引用时将紧凑的 `<referenced_files>` 规范路径清单附于模型提示词末尾（同时在 `TurnInput.display_message` 保留干净原文，且同步支持 `/skill:<name>` 额外提示词中的偏移平移与文件引用）。

2. **Bots/Team 模式 `@队员` 分组补全、四层消歧与组合路由（Phase 2）**
   - 分组补全浮层：实时读取当前宿主会话的活跃队友名册（复用 `effective_host_session_id` + `agent_roster_state_for_session`，自动排除伪成员 `lead`）。无活跃队友时自动退化为纯 `Files` 视图；存在活跃队友时 `Team / Bots` 置顶、`Files` 在下。输入 `@bot:` 仅搜队友（且不触发文件索引、空态显示无匹配队友）；输入 `@file:` 或包含 `/`、`\`、`.` 时立即收敛为纯文件。
   - 四层确定性消歧契约（`crates/pony-tui/src/tui/mention/resolve.rs`）：
     1. 显式前缀优先：`@bot:<name>` 强制判为队友，`@file:<path>` 强制判为文件；
     2. 补全态零歧义：经浮层选中的条目在写入 `MentionSpan` 时即锁定 `MentionKind::Teammate` 或 `MentionKind::File`，提交时直接消费（且仍经活跃名册与路径安全二次校验）；
     3. 手打/粘贴兜底：双引号包裹路径 `@"..."` 或含 `/`、`\`、`.` 的非 `bot:` token 一律判为文件并终止行首连续路由区；位于消息开头的连续 `@<target>`（支持空格及 `,`/`，`/`、`/`;`/`；` 分隔）且经 `normalize_target` 命中当前活跃队友名册的裸名判为路由目标；非行首裸 `@<name>` 绝不劫持路由；
     4. 同名硬冲突互斥：目录补全强制追加尾斜杠（`@docs/`），根目录无后缀文件补 `./`（`@./Makefile`），含空格路径加双引号（`@"a b.txt"`），队友保持裸名（`@docs`），从文本字面即永久互斥。
   - 宿主隔离组合路由：解析结果拆分为 `route_targets` 与 `file_refs`。非斜杠命令且 `route_targets` 非空（且 `host_sid` 非空）时，`format_teammate_routed_body` 在未反转义的 `raw_input` 上剥离行首路由目标与分隔标点（避免误剥转义的 `\@target`，仅含路由目标时回退保留原文本不发空消息），反转义并附 `<referenced_files>`，经带宿主会话 fail-closed 隔离的 `send_message_in_workspace_for_host(..., Some(&ctx.state.workspace), Some(&host_sid))` 投递给对应队友，在主视图给出清晰系统回执并清理挂起上下文与队列飞闩。

## Alternatives considered

- **双触发符分离（`@` 仅用于队员，`#` 用于文件，类似 VS Code Copilot Chat）**：实现与解析最简单，但违背终端 Coding Agent 用户（Claude Code / Cursor / Codex）已形成的 `@文件` 肌肉记忆，且 `#` 在 Markdown 标题、PR/Issue 编号（`#326`）与 Rust 属性宏（`#[derive(...)]`）中误触发频次高，故不采用。
- **全量强制命名空间前缀（要求每次输入 `@file:` 或 `@bot:`）**：字面完全自描述但高频输入击键成本过高，只作为显式覆盖语法保留，不作为默认入口。
- **提交时直接将 `@文件` 全文内联进用户消息**：易导致大文件/多文件撑爆上下文窗口并引起 KV-cache 抖动，且模型已具备按需 `Read` 能力，故默认仅注入规范路径清单，保留后续按需扩展能力。

## Consequences

- **收益**：单会话与多智能体 Team/Bots 模式下共享统一 `@` 触发与补全体验；通过四层确定性消歧与字面互斥消除同名文件/目录与队友冲突；跨会话路由在名册查询与投递两层均执行宿主会话 fail-closed 隔离。
- **大仓库索引边界**：工作区超过 20,000 条目时截断索引，依靠 `.gitignore` 过滤与后台线程异步扫描保证 TUI 主循环零卡顿，手打有效路径仍可在提交时经 `is_safe_workspace_rel_path` 兜底识别。
- **维护约束**：`input_buffer` 的编辑原语需持续与 `collapsed_pastes` 及 `mention_spans` 保持字符偏移同步；新增逻辑集中于 `crates/pony-tui/src/tui/mention/`，由 `mention_phase1_tests`（13 例）与 `mention_phase2_disambiguation_tests`（10 例）及仓库 `size:check` / `check-crate-layering` 门禁守护。

## 补记：与既有 `bots::interaction` 子系统的统一
- 提交路由：`handle_normal_enter` 统一调用 `slash_dispatch::dispatch_teammate_mention_route_for_state`（经 `state.with_team_registry(...)` 作用域与 `MessageDeliveryMode::Steer` 投递），取代旧 `bots::interaction::try_dispatch_teammate_mention` 的抢先消费，保证 Bots 模式下单/多目标 `@队友` 与 `@文件` 组合均可附带 `<referenced_files>`。
- 补全状态隔离：Bots 双栏视图激活期间禁用隐藏的 `mention_popup`，并在 `bots::interaction::apply_mention_completion` 完成补全后同步维护 `mention_spans` 与清空 `mention_popup`，杜绝 `@re` → Tab → Enter 的陈旧 trigger 二次替换。
