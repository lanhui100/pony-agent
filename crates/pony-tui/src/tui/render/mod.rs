//! TUI 渲染子系统入口（Wave B：从 `tui.rs` 外移）。

use crate::ModelPanelFilter;
use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};

use crate::tui::{
    AddingProviderStep, CARET, InteractionMode, REASONING_EFFORT_OPTIONS, TuiState,
    blank, blank_rail, calculate_scroll_offset, clamp_render_scroll, faint,
    goal_panel, hairline, inline_ask_height, inline_queue_height, ink, layout_input,
    agent_running_frame, mode_status_icon, model_window_editor, muted, pad_display, permission_panel,
    push_prefixed, render_ask_inline, render_inline_queue, resume_list, rewind,
    build_empty_state_lines, shortcuts, str_width, task_center, theme, truncate_width,
    apply_selection_highlight,
};

pub mod composer;
pub mod messages;
pub mod metrics;
pub mod panels;

pub use self::composer::*;
pub use self::messages::*;
pub use self::metrics::*;
pub use self::panels::*;

const GUTTER: u16 = 3;

/// 消息轨道：左侧 2 列承载角色/工具字形，所有正文从轨道之后起排。
/// 这样用户正文、助手正文、工具文本共享同一条文本基线。
pub(crate) const RAIL: usize = 2;

/// 契约 C8（`.dev-team/contract-matrix-thinking-bottom-gap.md`）：消息区下缘与 Composer 色带
/// 之间**恒定保留**的空白行数（阅读呼吸，防止最后一行正文/状态行贴住输入框）。
///
/// 修订 R5（2026-11-06 用户实测）：1 行偏挤 ⇒ 2 行。所有几何推导（`chat_h` 的扣除、Ask 覆盖层
/// 的下缘补偿、`show_banner` 的阈值补偿）都必须继续引用本常量，禁止在别处写死 1/2。
pub const CHAT_BOTTOM_GAP: u16 = 2;

/// 任务抽屉下缘与输入框色带之间的**固定呼吸行**（CANVAS 空白）。
///
/// 抽屉内容最后一行直接贴住输入区顶部时会与输入框视觉粘连（读起来像输入框的标题）；
/// 恒留 1 行空白后，抽屉与 Composer 是两个清晰的视觉层。
pub const DRAWER_INPUT_GAP: u16 = 1;


/// 输入区**最大显示行数**（含底部 1 行呼吸留白）。
///
/// 口径：输入框最多占 8 行；正文可视行 = `MAX_COMPOSER_ROWS - 1` 时开始出现呼吸行，
pub fn ui(f: &mut Frame<'_>, state: &mut TuiState) {
    const MAX_CONTENT_WIDTH: u16 = 120;
    const BOTS_MAX_CONTENT_WIDTH: u16 = 168;
    const HEADER_BRAND: &str = "PONY";
    let area = f.area();
    fill(f, area, theme::CANVAS);
    // 滚动条命中几何每帧先清空：只有本帧真的画了滚动条才会由 `render_scrollbar` 回写。
    // 否则面板态 / 不溢出态会残留上一帧的列矩形，鼠标点击最右列就会落到不存在的轨道上。
    state.last_scrollbar_rect = None;
    state.last_drawer_hit_map = None;
    state.last_drawer_height = None;

    // 极小终端降级：不 panic，也不输出半截布局，只给一句可读提示。
    if area.width < 24 || area.height < 10 {
        let lines = vec![
            Line::from(Span::styled("终端窗口过小", muted())),
            blank(),
            Line::from(Span::styled("请调整到至少 24 × 10", faint())),
        ];
        f.render_widget(
            Paragraph::new(lines)
                .alignment(Alignment::Center)
                .style(Style::default().bg(theme::CANVAS)),
            area,
        );
        return;
    }

    // 超宽终端下消息流限制正文行宽（约 120 列），Bots 双栏模式放宽至 168 列以释放 6:4 主理阅读区与右栏双列网格：
    let bots_wide = state.bots.is_active_for_size(area.width, area.height)
        && state.mode == InteractionMode::Normal
        && state.task_center.is_none();
    let max_width = if bots_wide {
        BOTS_MAX_CONTENT_WIDTH
    } else {
        MAX_CONTENT_WIDTH
    };
    let content_w = area.width.saturating_sub(GUTTER * 2).min(max_width);
    let content = Rect {
        x: area.x + area.width.saturating_sub(content_w) / 2,
        y: area.y,
        width: content_w,
        height: area.height,
    };

    // ── Header：一行、无底色带、无徽章 ─────────────────────────────────────
    // 品牌锚点统一大写；工作区只显示 `~/<文件夹名称>`（全屏仅此一处，ADR 0078）；
    // 右槽是最新数值指标（token / 缓存 / 上下文 / 速度 / 首 token），无值时留空。
    let mut ws_name = workspace_header_label_with_home(&state.workspace, state.home_dir.as_deref());
    // 2027-01-02：工作区标签后紧贴 `:<当前分支>`（无分支时不追加任何字节，旧输出逐字节不变）。
    // `left_w` 由 `ws_name` 派生，三档宽度布局天然把分支宽度计入左侧；MINIMAL 后缀位于分支之后。
    if let Some(branch) = state.git_branch.as_deref() {
        ws_name.push(':');
        ws_name.push_str(branch);
    }
    if state.effective_harness_mode().is_minimal() {
        ws_name.push_str("  ·  MINIMAL");
    }
    let right_meta = header_metrics_text(state);
    let left_w = HEADER_BRAND.len() + 5 + str_width(&ws_name);
    let right_w = str_width(&right_meta);
    let pad = usize::from(content.width);
    let header_line = if pad > left_w + right_w {
        Line::from(vec![
            Span::styled(
                HEADER_BRAND,
                Style::default().fg(theme::ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::styled("  ·  ", faint()),
            Span::styled(ws_name, muted()),
            Span::raw(" ".repeat(pad - left_w - right_w)),
            Span::styled(right_meta, faint()),
        ])
    } else if pad > left_w + 12 {
        // 中等宽度：保留右侧指标簇，整段让位而不是整块丢弃
        // （让位从最左开始，右端速度 / 首 token 最后退出；见 `header_metrics_text_within`）。
        let meta = header_metrics_text_within(state, pad - left_w - 1);
        let gap = pad.saturating_sub(left_w + str_width(&meta));
        Line::from(vec![
            Span::styled(
                HEADER_BRAND,
                Style::default().fg(theme::ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::styled("  ·  ", faint()),
            Span::styled(ws_name, muted()),
            Span::raw(" ".repeat(gap)),
            Span::styled(meta, faint()),
        ])
    } else {
        Line::from(vec![
            Span::styled(
                HEADER_BRAND,
                Style::default().fg(theme::ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::styled("  ·  ", faint()),
            Span::styled(ws_name, muted()),
        ])
    };
    let header_rect = Rect { height: 1, ..content };
    f.render_widget(Paragraph::new(header_line), header_rect);

    // ── 发丝线 + 呼吸留白 ─────────────────────────────────────────────────
    let rule_rect = Rect { y: content.y + 1, height: 1, ..content };
    f.render_widget(Paragraph::new(hairline(usize::from(content.width))), rule_rect);

    state.bots.last_frame_rendered_bots = false;
    // Bots 模式（Bots）：复用统一 Header 与 Hairline，宽屏（≥100 列）且无模态打断时渲染双栏视图。
    if state.bots.is_active_for_size(area.width, area.height)
        && state.mode == InteractionMode::Normal
        && state.task_center.is_none()
    {
        crate::tui::bots::render::render_bots_body(f, content, state);
        return;
    }

    // ── 底部区块尺寸：色带（1 行顶部内边距 + 输入区）+ 紧贴的指标行 ──────────
    let composer_text_width = usize::from(content.width.saturating_sub(3).max(1));
    let composer_display = composer::composer_display_text(state);
    let visual_lines = layout_input(&composer_display, composer_text_width).len();
    // wave-39 v3 R9：正文 + 1 行呼吸（单行输入 = 2 行）；色带 = input_h + 顶部内边距。
    // wave-39 v4 R13：删除独立 CANVAS 间距行，input_h 末行即色带内呼吸行 → 间距视觉 2 行收为 1 行。
    // wave-41：发送时 Composer 高度平滑衰减收拢，正文平滑展开，底部平稳下移。
    // `MAX_COMPOSER_ROWS`：输入框最多 8 行（含呼吸行），超出后正文窗口跟随光标。
    let target_input_h = composer_input_height(visual_lines);
    let input_h = if let Some(anim_h) = state.anim_composer_h {
        if anim_h > target_input_h {
            let next_h = anim_h.saturating_sub(1);
            state.anim_composer_h = if next_h > target_input_h { Some(next_h) } else { None };
            anim_h
        } else {
            state.anim_composer_h = None;
            target_input_h
        }
    } else {
        target_input_h
    };
    // 子会话身份与快捷键已收敛至底部状态条左槽（替代主会话任务摘要），不再在输入框色带内堆叠独立徽标行。
    let band_h = input_h + 1;
    // 底色基座 = 色带 + 状态条。自下而上：状态条 → 输入框色带 → 打断层 → 任务抽屉 → 正文。
    let bottom_h = input_h + 2;
    let bottom_top = area.y.saturating_add(area.height).saturating_sub(bottom_h);
    let chat_top = content.y + 3; // header + rule + 1 行呼吸
    let ask_inline_h = inline_ask_height(state, usize::from(content.width));
    // B194：排队面板与 Ask 同构；二者同时在场时让位给 Ask（计数仍在状态条）。
    let queue_inline_h = if ask_inline_h > 0 {
        0
    } else {
        inline_queue_height(state, usize::from(content.width))
    };
    // 权限审批：与 Ask / 排队同构的底部内联打断层（不再是居中弹窗）。
    let permission_inline_h = permission_panel::inline_permission_height(
        state,
        bottom_top.saturating_sub(chat_top),
    );
    // 打断层占位：贴基座上缘，永不越过 header。
    let blocker_h = ask_inline_h
        .max(queue_inline_h)
        .max(permission_inline_h)
        .min(bottom_top.saturating_sub(chat_top));
    // 打断层下缘 = 基座上缘（它自己就是贴基座的那一段）；抽屉再叠在打断层之上。
    let inline_bottom = bottom_top;
    // 抽屉锚点：关闭时**不扣**打断层高度（否则 Ask/Queue 会经由 chat_rect 改变消息几何，
    // 破坏契约 C8 与既有 O2 用例）；只有抽屉真的打开时才叠到打断层之上。
    //
    // 抽屉与输入框色带之间恒定留 `DRAWER_INPUT_GAP` 行 CANVAS 空白：抽屉内容行直接贴住
    // 输入框顶部色带时，最后一行与输入区视觉粘连、读起来像输入框的标题（2026-11-25 UX 反馈）。
    let drawer_bottom = if state.task_center.is_some() {
        inline_bottom
            .saturating_sub(blocker_h)
            .saturating_sub(DRAWER_INPUT_GAP)
            .max(chat_top)
    } else {
        inline_bottom
    };
    // 任务抽屉：高度按内容自适应（折行后行数）、上限为可用正文区的 2/3。抽屉参与底部几何，
    // 正文区随之缩短 ⇒ 最新消息始终在抽屉上方可见（无需滚动锚点补偿）。
    let drawer_h = task_center::height_for_width(
        state,
        drawer_bottom.saturating_sub(chat_top),
        usize::from(content.width),
    );
    let drawer_rect = Rect {
        x: content.x,
        y: drawer_bottom.saturating_sub(drawer_h),
        width: content.width,
        height: drawer_h,
    };
    // 行焦点滚动可见性判定需要「最近一帧抽屉真实高度」；关闭时清空，避免陈旧值参与折算。
    state.last_drawer_height = if drawer_h > 0 { Some(drawer_h) } else { None };
    let chat_bottom = drawer_rect.y;
    // 契约 C8（`.dev-team/contract-matrix-thinking-bottom-gap.md`）：消息区下缘与
    // Composer 色带之间恒定保留 `CHAT_BOTTOM_GAP` 行空白（抽屉在场时即与抽屉之间）。
    let chat_h = chat_bottom
        .saturating_sub(chat_top)
        .saturating_sub(CHAT_BOTTOM_GAP);
    let chat_rect = Rect {
        x: content.x,
        y: chat_top,
        width: content.width,
        height: chat_h.max(1),
    };
    // 打断层是覆盖层而非布局项：下缘贴 `inline_bottom`（有抽屉时即抽屉顶），不得越过 header。
    let ask_rect = if ask_inline_h > 0 {
        let ask_y = chat_rect.y.max(inline_bottom.saturating_sub(ask_inline_h));
        Rect {
            x: content.x,
            y: ask_y,
            width: content.width,
            height: inline_bottom.saturating_sub(ask_y).min(ask_inline_h),
        }
    } else {
        Rect::default()
    };
    let queue_rect = if queue_inline_h > 0 {
        let queue_y = chat_rect.y.max(inline_bottom.saturating_sub(queue_inline_h));
        Rect {
            x: content.x,
            y: queue_y,
            width: content.width,
            height: inline_bottom.saturating_sub(queue_y).min(queue_inline_h),
        }
    } else {
        Rect::default()
    };
    // 权限审批内联面板：与 Ask / 排队同一位置口径（下缘贴 `inline_bottom`）。
    let permission_rect = if permission_inline_h > 0 {
        let perm_y = chat_rect.y.max(inline_bottom.saturating_sub(permission_inline_h));
        Rect {
            x: content.x,
            y: perm_y,
            width: content.width,
            height: inline_bottom.saturating_sub(perm_y).min(permission_inline_h),
        }
    } else {
        Rect::default()
    };
    state.last_chat_rect = Some(chat_rect);

    // ── 会话正文：轨道标记 + 单色正文 + 分层工具行 ─────────────────────────
    let width = usize::from(chat_rect.width);
    // 契约（修订11 步骤3）：正文行来自布局缓存，按可见窗口切片后渲染；
    // `body_lines` 仅承载「空态引导」（行数很少，无需虚拟化），
    // `trailing_status_lines` 承载正文末尾的流式状态行。
    let mut body_lines: Vec<Line<'static>> = Vec::new();
    let mut trailing_status_lines: Vec<Line<'static>> = Vec::new();
    let rail_blank = || blank_rail(Style::default());

    // 契约 F-I：命令匹配每帧只算一次（空态引导 / 斜杠菜单 / 补全共用同一结果）。
    let frame_matching_commands = state.matching_commands();

    if state.messages.is_empty() {
        let visible_recent = crate::tui::splash::splash_recent_visible_count_for_viewport(
            state,
            width,
            chat_h,
            frame_matching_commands.len(),
        );
        state.splash_recent_visible_count = visible_recent;
        if visible_recent == 0 {
            state.splash_recent_selected = None;
        } else if let Some(idx) = state.splash_recent_selected {
            state.splash_recent_selected = Some(idx.min(visible_recent - 1));
        }
        body_lines = build_empty_state_lines(state, width, chat_h, frame_matching_commands.len());
    } else {
        state.splash_recent_visible_count = 0;
        state.splash_recent_selected = None;
        // 契约（修订11 步骤2）：命中缓存时只重算最后一条；脏则全量重建。
        // 步骤3：正文行不再整体拷进临时缓冲 —— 渲染时按可见窗口从缓存切片。
        state.ensure_render_cache(width, state.spinner_tick);

        // 进行中的一行极简状态（不打断阅读节奏，紧凑规整，不晃动）
        // wave-60 §C9：stopping 是用户此刻唯一关心的进行中态 ⇒ 即便正处于工具执行也保留该行，
        // 否则「正在停止…」在工具执行期不可见（终态由 turn:cancelled 驱动，见 apply_stop_terminal）。
        // 本轮 C10 → 对齐 dsh RunningStatus：**整个运行期恒显**（含工具执行期与非折叠态），
        // 门只在 `should_render_running_status` 一处定义，杜绝「候选算得出、渲染点却不画」。
        if should_render_running_status(state) {
            let need_blank = state
                .render_cache
                .cache_lines
                .iter()
                .rev()
                .find(|block| !block.is_empty())
                .and_then(|block| block.last())
                .is_some_and(|line| {
                    !line.spans.is_empty()
                        && !line.spans.iter().all(|span| span.content.trim().is_empty())
                });
            if need_blank {
                trailing_status_lines.push(blank());
            }
            // 状态行唯一刷新点：受 min-dwell 约束（工具态不再一闪而过），折叠态下
            // 生成/思考期携带轮内工具活动（「刚做了什么」是折叠后唯一的过程信息）。
            let elapsed = elapsed_label(state);
            let budget = width
                .saturating_sub(RAIL + 2)
                .saturating_sub(str_width(&elapsed));
            let (word, style) = status_line_now(state, budget);
            // B218：文本合成单点（门已由 `should_render_running_status` 判为开，故恒 `Some`；
            // 防御性回落保证「算不出文案」也不会整行消失）。
            // B231：只拼「状态词 + 耗时」——状态行不追加「上游 / 首字节 / 已静默」等工程附注。
            let text = compose_running_status_text(state, &word, &elapsed).unwrap_or(word);
            let icon = running_status_icon(state, &text);
            let prefix = vec![Span::styled(
                format!("{icon} "),
                Style::default().fg(theme::ACCENT_DIM),
            )];
            push_prefixed(
                &mut trailing_status_lines,
                prefix,
                rail_blank(),
                Line::from(Span::styled(text, style)),
                width.saturating_sub(RAIL),
            );
        }
    }

    // 精确滚动：总行数 = 布局缓存行数 + 正文末尾的流式状态行（空态用自身的引导行）。
    let visible = usize::from(chat_rect.height);
    let cache_total = if state.messages.is_empty() {
        0
    } else {
        state.render_cache.stats.total_lines
    };
    let total = if state.messages.is_empty() {
        body_lines.len()
    } else {
        cache_total + trailing_status_lines.len()
    };
    // 契约 C8/C9（`.dev-team/contract-matrix-thinking-bottom-gap.md`）：间距行必须是
    // 「最后一条内容行之后的第一行」。各消息块自带的尾部空行（如用户块的 SURFACE 下内边距）
    // 不参与滚动锚定，否则贴底时视口末行落在空白内边距上，内容与间距行之间会凭空多出 1 行空白。
    let trailing_blanks = {
        let is_blank_line =
            |line: &Line<'static>| line.spans.iter().all(|span| span.content.trim().is_empty());
        let mut count = 0usize;
        let mut tail_has_content = false;
        for line in trailing_status_lines.iter().rev() {
            if is_blank_line(line) {
                count += 1;
            } else {
                tail_has_content = true;
                break;
            }
        }
        if !tail_has_content {
            'blocks: for block in state.render_cache.cache_lines.iter().rev() {
                for line in block.iter().rev() {
                    if is_blank_line(line) {
                        count += 1;
                    } else {
                        break 'blocks;
                    }
                }
            }
        }
        count
    };
    let scroll_total = total.saturating_sub(trailing_blanks);
    let max_offset = scroll_total.saturating_sub(visible);
    // 契约 F-H：max_scroll_offset 以 u32 承载（>65535 视觉行不再回绕跳顶）。
    state.max_scroll_offset = calculate_scroll_offset(scroll_total, visible);
    // usize → u32 的统一饱和口径（仅在 >4G 视觉行的不可能场景触发）。
    let to_u32 = |value: usize| u32::try_from(value).unwrap_or(u32::MAX);

    let effective_offset: u32 = if state.auto_scroll {
        let current = usize::try_from(state.scroll_offset).unwrap_or(0);
        if current < max_offset {
            let diff = max_offset - current;
            // 阻尼平滑跟随：新消息涌入或状态下移时，以阻尼步长平滑推进行，消除画面撕裂
            let step = if diff > 6 {
                3
            } else if diff > 2 {
                2
            } else {
                1
            };
            let next = to_u32((current + step).min(max_offset));
            state.scroll_offset = next;
            next
        } else {
            let clamped = to_u32(current.min(max_offset));
            state.scroll_offset = clamped;
            clamped
        }
    } else {
        let clamped = to_u32((usize::try_from(state.scroll_offset).unwrap_or(0)).min(max_offset));
        state.scroll_offset = clamped;
        clamped
    };
    state.effective_scroll_offset = effective_offset;

    // 契约（修订11 步骤3）：只把窗口 `[start, start + visible)` 喂给 Paragraph，scroll 归零。
    // 空态引导行很少，仍整份渲染（保留原有滚动语义），因此这里分两条路径。
    let window_start = (usize::try_from(effective_offset).unwrap_or(0)).min(max_offset);
    let (mut render_lines, render_scroll, first_line_index) = if state.messages.is_empty() {
        (
            body_lines,
            clamp_render_scroll(effective_offset),
            0usize,
        )
    } else {
        let window_end = (window_start + visible).min(scroll_total);
        let mut window = collect_window_lines(&state.render_cache.cache_lines, window_start, window_end);
        // 末尾流式状态行（逻辑行号从 `cache_total` 起）。
        if window_end > cache_total {
            let from = window_start.saturating_sub(cache_total);
            if from < trailing_status_lines.len() {
                window.extend(trailing_status_lines[from..].iter().cloned());
            }
        }
        (window, 0u16, window_start)
    };
    // 鼠标选区高亮：绝对行号 → 当前窗口行号（窗口只是全量行的一段）。
    let selection_range = state.mouse_selection.normalized_range();
    apply_selection_highlight(&mut render_lines, first_line_index, selection_range);
    f.render_widget(
        Paragraph::new(render_lines)
            .style(Style::default().bg(theme::CANVAS))
            .scroll((render_scroll, 0)),
        chat_rect,
    );

    // 契约 C2/C3：右侧滚动条只覆盖消息区。全屏模态面板会整体清场（见下方 Clear），
    // 故只在消息区真实可见的模式下绘制；面板本身是居中矩形，不依赖该列。
    if matches!(
        state.mode,
        InteractionMode::Normal | InteractionMode::PlanMode
    ) {
        render_scrollbar(f, chat_rect, state);
    }

    // 其他浮层仍先清场；Ask 仅覆盖自身矩形，未遮挡的历史消息保持原样。
    if !matches!(
        state.mode,
        InteractionMode::Normal
            | InteractionMode::AskUserQuestion
            | InteractionMode::PermissionApproval
    ) {
        f.render_widget(ratatui::widgets::Clear, chat_rect);
        f.render_widget(
            Block::default().style(Style::default().bg(theme::CANVAS)),
            chat_rect,
        );
    }

    // ── 权限审批覆盖层（底部内联）：下缘贴 `inline_bottom`，不遮正文 ──────────
    if permission_rect.height > 0 {
        f.render_widget(ratatui::widgets::Clear, permission_rect);
        permission_panel::render_permission_inline(f, permission_rect, state);
    }

    // ── Ask 覆盖层：下缘贴 Composer 上缘，消息几何不随面板开关变化 ──────────
    if ask_rect.height > 0 {
        // 仅清自己的覆盖矩形：既抹掉底层字形/宽字符占位，又不影响未遮挡历史。
        f.render_widget(ratatui::widgets::Clear, ask_rect);
        render_ask_inline(f, ask_rect, state);
    }

    // ── 排队面板覆盖层（B194）：正文逐条可见，Alt+S 立即发送 ────────────────
    if queue_rect.height > 0 {
        f.render_widget(ratatui::widgets::Clear, queue_rect);
        render_inline_queue(f, queue_rect, state);
    }

    // ── Composer：整宽表面色带 = 1 行顶部内边距 + 输入区；指标行紧贴其下 ──────
    // 色带与内容列严格同宽：与 header 发丝线共用同一条左右基准。
    let band_x = content.x;
    let band_w = content.width;
    let band = Rect {
        x: band_x,
        y: bottom_top,
        width: band_w,
        height: band_h,
    };
    // 普通态渲染输入区；Ask 态保留色带与指标行，只把输入区换成「等待选择」提示，
    // 让问答面板成为信息流底部的一段，而不是遮罩式弹窗。
    if matches!(
        state.mode,
        InteractionMode::Normal
            | InteractionMode::AskUserQuestion
            | InteractionMode::PermissionApproval
    ) {
        fill(f, band, theme::SURFACE);
        // wave-39 v4 R13：色带末行是呼吸行（整行空白）。v4 起它同时是「输入正文 → 指标行」之间
        // 唯一的 1 行视觉间距；底色按色带 content 宽铺设，左右沟槽列保持 CANVAS。
        let breathing_rect = Rect {
            x: content.x,
            y: bottom_top.saturating_add(band_h).saturating_sub(1),
            width: content.width,
            height: 1,
        };
        f.render_widget(
            Block::default().style(Style::default().bg(theme::SURFACE)),
            breathing_rect,
        );
        if visual_lines > usize::from(MAX_COMPOSER_ROWS) && state.mode == InteractionMode::Normal {
            let badge = format!("共 {visual_lines} 行 · ↑↓ 滚动编辑 ");
            let badge_w = str_width(&badge);
            let pad_w = usize::from(content.width).saturating_sub(badge_w);
            let top_pad_rect = Rect {
                x: content.x,
                y: bottom_top,
                width: content.width,
                height: 1,
            };
            f.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(" ".repeat(pad_w), Style::default().bg(theme::SURFACE)),
                    Span::styled(
                        truncate_width(&badge, usize::from(content.width)),
                        Style::default().fg(theme::GHOST).bg(theme::SURFACE),
                    ),
                ]))
                .style(Style::default().bg(theme::SURFACE)),
                top_pad_rect,
            );
        }

        let input_rect = Rect {
            x: content.x,
            y: bottom_top.saturating_add(1),
            width: content.width,
            height: input_h,
        };
        if state.mode == InteractionMode::AskUserQuestion {
            render_ask_band_hint(f, input_rect, state);
        } else {
            render_input(f, input_rect, state);
        }

        // wave-39 v4 R13：状态行紧贴色带下方（删除 v3 独立 CANVAS 间距行）；
        // 状态行不在色带内：整行 GHOST 前景 + CANVAS 背景，绝不写出内容列。
        let status_rect = Rect {
            x: content.x,
            y: bottom_top.saturating_add(band_h),
            width: content.width,
            height: 1,
        };
        f.render_widget(
            Paragraph::new(status_line(state, usize::from(content.width)))
                .style(Style::default().bg(theme::CANVAS).fg(theme::GHOST)),
            status_rect,
        );
    }

    // ── 任务抽屉（非模态）：正文区已为其让位，最新消息始终在抽屉上方可见 ────
    if drawer_rect.height > 0 {
        state.last_drawer_hit_map = task_center::render_with_hit_map(f, drawer_rect, state);
    } else {
        state.last_drawer_hit_map = None;
    }

    // ── 斜杠命令面板：浮于输入区之上，两条发丝线夹一段浅表面 ──────────────
    let match_cmds = &frame_matching_commands;
    if !match_cmds.is_empty() && state.mode == InteractionMode::Normal {
        // 契约 C-6：行数上限随命令表与窗口可用行数自适应，不再硬编码 8。
        // 菜单浮于输入带上方（上下发丝线各 1 + 与输入区呼吸 1），底边不得越过聊天区顶边，
        // 故可用行数由 `band.y - chat_rect.y` 派生（预留 4 行）；窗口不足才截断，最少 3 行。
        let available_rows = usize::from(
            band.y.saturating_sub(chat_rect.y.saturating_add(4)),
        );
        let rows = u16::try_from(match_cmds.len().min(available_rows.max(3))).unwrap_or(u16::MAX);
        let menu_h = rows + 2;
        let selected = state
            .selected_command_index
            .min(match_cmds.len().saturating_sub(1));
        let (window_start, window_end) = panel_window(match_cmds.len(), selected, usize::from(rows));
        let desc_w = match_cmds
            .iter()
            .take(window_end)
            .skip(window_start)
            .map(|(_, d)| str_width(d))
            .max()
            .unwrap_or(0);
        // 几何：竖条 1 + 空格 1 + 命令列 12 + 描述 + 右侧留白 2
        let need_w = u16::try_from(16usize + desc_w + 2).unwrap_or(u16::MAX);
        // 契约 F-A：窄终端（24–33 列）下 `clamp(28, content.width.min(64))` 会 min > max
        // 直接 panic（core cmp.rs:1092 min <= max）。先派生安全区间：max_w 至少 1（极端列宽
        // 也不越界），min_w 取 28 但永不超过 max_w ⇒ min_w <= max_w 恒成立，结果必落在 [1, max_w]。
        // 纵向不足时仍由下方 `menu_rect.y > chat_rect.y` 守卫整体跳过（不渲染残缺菜单）。
        let max_w = content.width.clamp(1, 64);
        let min_w = 28.min(max_w);
        let menu_w = need_w.clamp(min_w, max_w);
        let menu_y = band.y.saturating_sub(menu_h + 1); // 与输入区留一行呼吸
        let menu_rect = Rect {
            x: content.x,
            y: menu_y,
            width: menu_w,
            height: menu_h,
        };
        if menu_rect.y > chat_rect.y {
            f.render_widget(ratatui::widgets::Clear, menu_rect);
            let block = Block::default()
                .borders(Borders::TOP | Borders::BOTTOM)
                .border_type(BorderType::Plain)
                .border_style(Style::default().fg(theme::HAIRLINE))
                .style(Style::default().bg(theme::SURFACE));
            let inner = block.inner(menu_rect);
            f.render_widget(block, menu_rect);

            let inner_w = usize::from(inner.width);
            let mut menu_lines: Vec<Line<'static>> = Vec::new();
            for (idx, (cmd, desc)) in match_cmds
                .iter()
                .enumerate()
                .take(window_end)
                .skip(window_start)
            {
                let is_sel = idx == selected;
                let bg = if is_sel { theme::SURFACE_SEL } else { theme::SURFACE };
                let cmd_col = pad_display(cmd, 11);
                let used = 2 + str_width(&cmd_col) + str_width(desc);
                let mut spans = vec![
                    Span::styled(
                        if is_sel { "▏" } else { " " },
                        if is_sel {
                            Style::default().fg(theme::ACCENT).bg(bg)
                        } else {
                            Style::default().bg(bg)
                        },
                    ),
                    Span::styled(
                        format!(" {cmd_col}"),
                        if is_sel {
                            Style::default()
                                .fg(theme::INK)
                                .bg(bg)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(theme::INK_SOFT).bg(bg)
                        },
                    ),
                    Span::styled(
                        (*desc).to_string(),
                        if is_sel {
                            Style::default().fg(theme::INK_SOFT).bg(bg)
                        } else {
                            Style::default().fg(theme::MUTED).bg(bg)
                        },
                    ),
                    Span::styled(
                        " ".repeat(inner_w.saturating_sub(used)),
                        Style::default().bg(bg),
                    ),
                ];
                spans.retain(|s| !s.content.is_empty());
                menu_lines.push(Line::from(spans));
            }
            f.render_widget(
                Paragraph::new(menu_lines).style(Style::default().bg(theme::SURFACE)),
                inner,
            );
        }
    }

    if match_cmds.is_empty() && state.mode == InteractionMode::Normal && state.mention_popup.is_active() {
        state.sync_mention_popup_if_index_updated();
        let load_state = if state.workspace_file_index.is_loading() {
            crate::tui::mention::render::IndexLoadState::Loading
        } else {
            crate::tui::mention::render::IndexLoadState::Ready
        };
        crate::tui::mention::render::render_mention_popup(f, band, chat_rect, content, &state.mention_popup, load_state);
    }

    // ── 模态面板（会话 / 提供商 / 模型 / 新增提供商）──────────────────────
    let max_rows = usize::from(area.height.saturating_sub(8).max(3));
    let panel_rect = |w: u16, h: u16| -> Rect {
        let pw = w.min(area.width.saturating_sub(4)).max(20);
        let ph = h.min(area.height.saturating_sub(2)).max(6);
        Rect {
            x: area.x + (area.width.saturating_sub(pw)) / 2,
            y: area.y + (area.height.saturating_sub(ph)) / 2,
            width: pw,
            height: ph,
        }
    };

    if state.mode == InteractionMode::SelectingSession {
        // 契约 C3：N = **可见行数**（`session_list` 已经过 C2 过滤），不是数据面总数。
        let total = state.session_list.len();
        let shown = total.min(10.min(max_rows)).max(1);
        let selected = state
            .selected_session_index
            .min(total.saturating_sub(1));
        let (start, end) = panel_window(total, selected, shown);
        // 裁决 R8：`a` 打开归档显示时标题追加 `· 含归档`（归档行本身只 dim，不加右列后缀）。
        // 契约 C3/R11：作用域标记（`本区` / `全部区`）**始终**出现，`w` 切换后立即生效。
        // 全程用 `format!` 拼接（`push_str(&format!(..))` 触 `clippy::format_push_string`）。
        let shown_suffix = if total > shown {
            format!("（{}/{}）", selected + 1, total)
        } else {
            String::new()
        };
        let archived_suffix = if state.show_archived_sessions {
            " · 含归档"
        } else {
            ""
        };
        let scope_suffix = if state.show_all_workspace_sessions {
            " · 全部区"
        } else {
            " · 本区"
        };
        let title = format!("会话 · 共 {total} 条{archived_suffix}{scope_suffix}{shown_suffix}");
        // 面板宽 `min(96, 终端宽 - 4)`：`panel_rect` 自带 `min(area.width - 4)` 与 20 列下限。
        let rect = panel_rect(96, u16::try_from(shown).unwrap_or(u16::MAX).saturating_add(4));
        // A3：面板内宽 < 70 时用短 hint —— 长 hint 与标题同排会把分隔行挤掉（80 列终端可复现）。
        // 契约 C6/R11：`w` 的提示随当前作用域给出下一步动作（本区 → 全部区 / 全部区 → 仅本区）。
        let scope_hint = if state.show_all_workspace_sessions {
            "w 仅本区"
        } else {
            "w 全部区"
        };
        let hint = if usize::from(rect.width).saturating_sub(2) < 70 {
            "↑↓ ↵ esc".to_string()
        } else {
            format!("↑↓ 选择 · ↵ 确认 · a 显示归档 · {scope_hint} · d 归档 · u 取消归档 · Esc 取消")
        };
        let body = draw_panel(f, rect, &title, &hint);
        // 裁决 R1：行宽一律用**面板内层正文宽度** `body.width`，绝不用面板外宽。
        // 行结构里固定预留 2 列（选择条 + 呼吸位），故纯函数的 width = `body.width - 2`，
        // 使 `resume_row_line` 的整行宽度精确等于 `body.width`（不越界、不二次截断）。
        let inner_w = usize::from(body.width);
        let row_width = inner_w.saturating_sub(2);
        let current_workspace_id = state.active_workspace_id.clone();
        let current_session_id = state.session_id.clone();
        let mut lines_out: Vec<Line<'static>> = Vec::new();
        if state.session_list.is_empty() {
            // 契约 C3：空态首段固定带两个数据面计数；本区视图存在跨区行时明示「按 w」；
            // 有归档被隐藏时明示「按 a 显示」（`h` 已限定在当前作用域内，不撒谎）。
            let mut counts = format!(
                "当前工作区 {} 条 · 全部 {} 条",
                state.session_data_current_workspace, state.session_data_total
            );
            if !state.show_all_workspace_sessions
                && state.session_data_total > state.session_data_current_workspace
            {
                counts.push_str(" · 按 w 查看全部工作区");
            }
            let empty = if state.session_hidden_archived > 0 {
                format!(
                    "  暂无历史会话（{counts}）（归档 {} 条已隐藏 · 按 a 显示）",
                    state.session_hidden_archived
                )
            } else {
                format!("  暂无历史会话（{counts}）")
            };
            lines_out.push(Line::from(Span::styled(empty, faint())));
        } else {
            for (idx, item) in state.session_list.iter().enumerate().take(end).skip(start) {
                let selected_row = idx == selected;
                // 契约 C1：行文本（跨区前缀 / 时间 / 当前 / 截断）只由纯函数决定；
                // 短 id 已删除（2026-12-06），选中态由 `resume_row_line` 的选择条表达。
                let parts = resume_list::resume_row_parts(
                    &resume_list::ResumeRowInput {
                        title: &item.title,
                        workspace_id: item.workspace_id.as_deref(),
                        workspace_label: item.workspace_label.as_deref(),
                        updated_at: &item.updated_at,
                        is_active: item.id == current_session_id,
                        current_workspace_id: current_workspace_id.as_deref(),
                    },
                    row_width,
                );
                // 裁决 R8：归档行只在 `a` 显示时出现（C2），渲染只加 dim，不加右列后缀。
                lines_out.push(resume_row_line(
                    ResumeRowFlags {
                        selected: selected_row,
                        archived: item.archived,
                    },
                    &parts,
                    inner_w,
                ));
            }
        }
        f.render_widget(
            Paragraph::new(lines_out).style(Style::default().bg(theme::SURFACE)),
            body,
        );
    }

    // ADR 0113「撤回」：与其它选择器同层的居中覆盖层（轮次 → 范围两段式）。
    if state.mode == InteractionMode::Rewind {
        rewind::render(f, area, state, max_rows);
    }

    if state.mode == InteractionMode::SelectingProvider {
        let total = state.provider_list.len();
        let shown = total.min(10.min(max_rows)).max(1);
        let selected = state
            .selected_provider_index
            .min(total.saturating_sub(1));
        let (start, end) = panel_window(total, selected, shown);
        let title = if total > shown {
            format!("提供商 · {}/{}", selected + 1, total)
        } else {
            "提供商".to_string()
        };
        let rect = panel_rect(84, u16::try_from(shown).unwrap_or(u16::MAX).saturating_add(4));
        let body = draw_panel(f, rect, &title, "↑↓ 选择 · ↵ 选模型 · a 新增 · d 删除 · Esc 取消");
        let inner_w = usize::from(body.width);
        let mut lines_out: Vec<Line<'static>> = Vec::new();
        if state.provider_list.is_empty() {
            lines_out.push(Line::from(Span::styled(
                "  尚未配置，按 a 新增",
                faint(),
            )));
        } else {
            for (idx, item) in state.provider_list.iter().enumerate().take(end).skip(start) {
                let selected_row = idx == selected;
                let active = item.id == state.current_provider_id;
                let right = if active {
                    format!("{} · 当前", item.protocol)
                } else {
                    item.protocol.clone()
                };
                lines_out.push(list_row(selected_row, &item.name, &right, inner_w));
            }
        }
        f.render_widget(
            Paragraph::new(lines_out).style(Style::default().bg(theme::SURFACE)),
            body,
        );
    }

    if state.mode == InteractionMode::SelectingModel {
        render_model_selector_panel(f, state, max_rows, &panel_rect);
    }

    if state.mode == InteractionMode::SelectingReasoningEffort {
        let total = REASONING_EFFORT_OPTIONS.len();
        let shown = total.min(10.min(max_rows)).max(1);
        let selected = state
            .selected_reasoning_effort_index
            .min(total.saturating_sub(1));
        let (start, end) = panel_window(total, selected, shown);
        let title = "思考强度 (Reasoning Effort)".to_string();
        let rect = panel_rect(76, u16::try_from(shown).unwrap_or(u16::MAX).saturating_add(4));
        let body = draw_panel(f, rect, &title, "↑↓ 选择 · ↵ 确认 · Esc 取消");
        let inner_w = usize::from(body.width);
        let mut lines_out: Vec<Line<'static>> = Vec::new();
        for (idx, (opt_eff, name, desc)) in REASONING_EFFORT_OPTIONS.iter().enumerate().take(end).skip(start) {
            let selected_row = idx == selected;
            let active = opt_eff == &state.reasoning_effort;
            let right = if active {
                format!("{desc} · 当前")
            } else {
                (*desc).to_string()
            };
            lines_out.push(list_row(selected_row, name, &right, inner_w));
        }
        f.render_widget(
            Paragraph::new(lines_out).style(Style::default().bg(theme::SURFACE)),
            body,
        );
    }

    if state.mode == InteractionMode::AddingProvider {
        let rect = panel_rect(64, 9);
        let body = draw_panel(f, rect, "新增提供商", "回车 下一步 · Esc 取消");
        let inner_w = usize::from(body.width);
        let (step, prompt) = match state.add_provider_step {
            AddingProviderStep::Name => ("1 / 3  name", "Provider 名称"),
            AddingProviderStep::BaseUrl => ("2 / 3  base url", "Base URL（http:// 或 https://）"),
            AddingProviderStep::ApiKey => ("3 / 3  api key", "API Key（本地服务可留空）"),
            AddingProviderStep::Commit => ("saving", "正在保存…"),
        };
        let mut rows: Vec<Line<'static>> = Vec::new();
        rows.push(Line::from(vec![
            Span::styled(format!("  {step:<18}"), faint()),
            Span::styled(prompt.to_string(), muted()),
        ]));
        // 已填字段作为上下文回显：分步表单不要求用户记住上一步输入。
        match state.add_provider_step {
            AddingProviderStep::Name => {}
            AddingProviderStep::BaseUrl => {
                rows.push(Line::from(Span::styled(
                    truncate_width(&format!("  {}", state.add_provider_form.name), inner_w),
                    faint(),
                )));
            }
            AddingProviderStep::ApiKey | AddingProviderStep::Commit => {
                let ctx = format!(
                    "  {}  ·  {}",
                    state.add_provider_form.name, state.add_provider_form.base_url
                );
                rows.push(Line::from(Span::styled(
                    truncate_width(&ctx, inner_w),
                    faint(),
                )));
            }
        }
        let value = if state.add_provider_step == AddingProviderStep::ApiKey && !state.input_buffer.is_empty()
        {
            "•".repeat(state.input_buffer.chars().count())
        } else {
            state.input_buffer.clone()
        };
        let caret = if state.spinner_tick.is_multiple_of(2) { CARET } else { "" };
        rows.push(Line::from(vec![
            Span::styled("  › ", Style::default().fg(theme::ACCENT)),
            Span::styled(value, ink()),
            Span::styled(caret, Style::default().fg(theme::ACCENT)),
        ]));
        if !state.status_text.is_empty()
            && (state.status_text.contains("错误") || state.status_text.contains("不能"))
        {
            rows.push(Line::from(Span::styled(
                truncate_width(&format!("  {}", state.status_text), inner_w),
                Style::default().fg(theme::DANGER),
            )));
        }
        f.render_widget(
            Paragraph::new(rows).style(Style::default().bg(theme::SURFACE)),
            body,
        );
    }

    // ── 进阶交互组件渲染空桩（由 Executor 在阶段 3 完善实际 UI） ──
    if state.mode == InteractionMode::PlanMode {
        render_plan_panel_stub(f, state);
    }
    if state.mode == InteractionMode::TaskBoard {
        render_task_board_stub(f, state);
    }
    if state.mode == InteractionMode::AgentRoster {
        render_agent_roster_panel(f, state);
    }
    // 契约 C6/C7：`/settings` 显示偏好面板。
    if state.mode == InteractionMode::Settings {
        render_settings_panel(f, state);
    }
    if state.mode == InteractionMode::GoalDetail {
        goal_panel::render(f, area, state);
    }
    if state.mode == InteractionMode::JobDetail {
        crate::tui::jobs_panel::render_detail(f, area, state);
    }
    if state.mode == InteractionMode::ShortcutsHelp {
        shortcuts::render(f, area);
    }
    // `/models` 面板之上的窗口编辑器（模态；`None` 时不画）。
    if state.mode == InteractionMode::EditingModelWindow {
        model_window_editor::render(f, state);
    }
}

fn running_status_icon(state: &TuiState, text: &str) -> &'static str {
    if text.starts_with("等待响应") {
        agent_running_frame(state.spinner_tick)
    } else {
        mode_status_icon(&state.runtime_mode, state.spinner_tick)
    }
}

const MODEL_PANEL_SHORTCUT_HINT: &str =
    " ↑↓ · ↵ 确认 · Tab 切视图 · t 等级 · ⌃P 智选 · ⌃D 默认 · ⌃F 优选 · e 编辑 · r 刷新 · Esc";

fn render_model_selector_panel(
    f: &mut Frame<'_>,
    state: &TuiState,
    max_rows: usize,
    panel_rect: &dyn Fn(u16, u16) -> Rect,
) {
        let filter = state.model_panel_filter;
        let preferred_items = model_preferred_items(state);
        let pref_count = preferred_items.len();
        let total = crate::model_panel_len(state);
        let selected = state.selected_model_index.min(total.saturating_sub(1));

        let tab_bar = model_selector_tab_bar(filter, pref_count, state.smart_route_items.len());

        let list_len = match filter {
            ModelPanelFilter::All => state.model_list.len(),
            ModelPanelFilter::Preferred => pref_count,
            ModelPanelFilter::SmartRoute => state.smart_route_items.len(),
        };
        let shown = list_len.min(12.min(max_rows.saturating_sub(4))).max(1);
        let extra_rows = match filter {
            ModelPanelFilter::All if !preferred_items.is_empty() => preferred_items.len() + 7,
            _ => 4,
        };
        let rect = panel_rect(
            96,
            u16::try_from(shown + extra_rows)
                .unwrap_or(u16::MAX)
                .saturating_add(4),
        );
        let body = draw_panel(f, rect, "模型", "");
        let inner_w = usize::from(body.width);
        let mut lines_out: Vec<Line<'static>> = vec![tab_bar, Line::from("")];

        match filter {
            ModelPanelFilter::All => {
                let (start, end) = panel_window(
                    state.model_list.len(),
                    selected.saturating_sub(pref_count),
                    shown,
                );
                if !preferred_items.is_empty() {
                    lines_out.push(Line::from(Span::styled(" 优选", faint())));
                    for (idx, item) in preferred_items.iter().enumerate() {
                        lines_out.push(panels::model_list_row(
                            panels::ModelRowRenderOpts {
                                selected: idx == selected,
                                show_provider: false,
                            },
                            state,
                            item,
                            inner_w,
                        ));
                    }
                    lines_out.push(Line::from(""));
                    lines_out.push(Line::from(Span::styled(" 全部模型", faint())));
                }
                if state.model_list.is_empty() {
                    lines_out.push(Line::from(Span::styled(
                        "  当前提供商没有可用模型",
                        faint(),
                    )));
                } else {
                    for (idx, item) in state.model_list.iter().enumerate().take(end).skip(start) {
                        lines_out.push(panels::model_list_row(
                            panels::ModelRowRenderOpts {
                                selected: pref_count + idx == selected,
                                show_provider: false,
                            },
                            state,
                            item,
                            inner_w,
                        ));
                    }
                }
            }
            ModelPanelFilter::Preferred => {
                let (start, end) = panel_window(pref_count, selected, shown);
                if preferred_items.is_empty() {
                    lines_out.push(Line::from(Span::styled(
                        "  暂无优选模型（在全部视图按 Ctrl+F 加入）",
                        faint(),
                    )));
                } else {
                    for (idx, item) in preferred_items.iter().enumerate().take(end).skip(start) {
                        lines_out.push(panels::model_list_row(
                            panels::ModelRowRenderOpts {
                                selected: idx == selected,
                                show_provider: false,
                            },
                            state,
                            item,
                            inner_w,
                        ));
                    }
                }
            }
            ModelPanelFilter::SmartRoute => {
                let (start, end) = panel_window(state.smart_route_items.len(), selected, shown);
                if state.smart_route_items.is_empty() {
                    lines_out.push(Line::from(Span::styled(
                        "  尚未配置智选模型（在全部视图按 Ctrl+P 加入，支持跨提供商组合）",
                        faint(),
                    )));
                } else {
                    for (idx, item) in state
                        .smart_route_items
                        .iter()
                        .enumerate()
                        .take(end)
                        .skip(start)
                    {
                        lines_out.push(panels::model_list_row(
                            panels::ModelRowRenderOpts {
                                selected: idx == selected,
                                show_provider: true,
                            },
                            state,
                            item,
                            inner_w,
                        ));
                    }
                }
            }
        }
        if body.height >= 2 {
            let content_area = Rect {
                x: body.x,
                y: body.y,
                width: body.width,
                height: body.height.saturating_sub(1),
            };
            let footer_area = Rect {
                x: body.x,
                y: body.y.saturating_add(body.height.saturating_sub(1)),
                width: body.width,
                height: 1,
            };
            f.render_widget(
                Paragraph::new(lines_out).style(Style::default().bg(theme::SURFACE)),
                content_area,
            );
            let footer = Line::from(Span::styled(
                truncate_width(MODEL_PANEL_SHORTCUT_HINT, inner_w),
                faint(),
            ));
            f.render_widget(
                Paragraph::new(vec![footer]).style(Style::default().bg(theme::SURFACE)),
                footer_area,
            );
        } else {
            f.render_widget(
                Paragraph::new(lines_out).style(Style::default().bg(theme::SURFACE)),
                body,
            );
        }
}

fn model_selector_tab_bar(
    filter: ModelPanelFilter,
    pref_count: usize,
    smart_count: usize,
) -> Line<'static> {
    let active_tab_style = Style::default()
        .fg(theme::ACCENT)
        .add_modifier(Modifier::BOLD);
    Line::from(vec![
        Span::raw(" "),
        Span::styled(
            if filter == ModelPanelFilter::All {
                "[全部]"
            } else {
                " 全部 "
            },
            if filter == ModelPanelFilter::All {
                active_tab_style
            } else {
                faint()
            },
        ),
        Span::raw("  "),
        Span::styled(
            if filter == ModelPanelFilter::Preferred {
                format!("[优选 {pref_count}]")
            } else {
                format!(" 优选 {pref_count} ")
            },
            if filter == ModelPanelFilter::Preferred {
                active_tab_style
            } else {
                faint()
            },
        ),
        Span::raw("  "),
        Span::styled(
            if filter == ModelPanelFilter::SmartRoute {
                format!("[智选 {smart_count}]")
            } else {
                format!(" 智选 {smart_count} ")
            },
            if filter == ModelPanelFilter::SmartRoute {
                active_tab_style
            } else {
                faint()
            },
        ),
    ])
}
