//! 模态面板与浮层渲染（Settings/Model/Resume/Permission/Ask/Plan/TaskBoard/AgentRoster）。

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};

use crate::tui::{
    CARET, GLYPH_BLOCKED, GLYPH_CHECK, KeyCode, KeyModifiers, ModelItem, ProviderRegistryStore,
    PermissionChoice, PermissionMode, RAIL, TuiState, TuiTaskStatus, ask_pulse_glyph, blank,
    ellipsize_width, faint, format_context_window, model_panel_index_of_qualified,
    model_panel_item_at,
    pad_display, resume_list, session_tail, str_width, theme, truncate_chars, truncate_width,
};

pub(crate) fn draw_panel(f: &mut Frame<'_>, area: Rect, title: &str, hint: &str) -> Rect {
    // 底图可能含有跨越面板边界的 CJK 宽字符：只用 Clear(area) 时，
    // 被覆盖的「半个宽字符」会在下次重绘时反覆盖边框。向外扩 1 格清底，
    // 让边界两侧都回到干净画布，再绘制面板。
    let screen = f.area();
    // 只在水平方向外扩：宽字符只会跨列，不会跨行；纵向外扩会误清 header 发丝线/输入区上沿。
    let left = area.x.saturating_sub(1).max(screen.x);
    let right = area
        .x
        .saturating_add(area.width)
        .saturating_add(1)
        .min(screen.x.saturating_add(screen.width));
    let clear_area = Rect {
        x: left,
        y: area.y,
        width: right.saturating_sub(left),
        height: area.height,
    };
    // 注意：仅用带背景色的 Block 只会改 style、不清 symbol，必须先 Clear 再铺画布色。
    f.render_widget(ratatui::widgets::Clear, clear_area);
    f.render_widget(
        Block::default().style(Style::default().bg(theme::CANVAS)),
        clear_area,
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::HAIRLINE))
        .style(Style::default().bg(theme::SURFACE));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let title_w = str_width(title) + 2;
    let hint_w = str_width(hint);
    let gap = (usize::from(inner.width))
        .saturating_sub(title_w + hint_w + 3)
        .max(1);
    let head = Line::from(vec![
        Span::styled(
            format!("  {title}"),
            Style::default().fg(theme::INK).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" ".repeat(gap)),
        Span::styled(hint.to_string(), faint()),
        Span::raw("  "),
    ]);
    let divider = Line::from(Span::styled(
        "─".repeat(usize::from(inner.width)),
        Style::default().fg(theme::HAIRLINE).bg(theme::SURFACE),
    ));
    let head_area = Rect {
        x: inner.x,
        y: inner.y,
        width: inner.width,
        height: inner.height.min(2),
    };
    f.render_widget(
        Paragraph::new(vec![head, divider]).style(Style::default().bg(theme::SURFACE)),
        head_area,
    );

    Rect {
        x: inner.x,
        y: inner.y.saturating_add(2),
        width: inner.width,
        height: inner.height.saturating_sub(2),
    }
}




/// 家目录绝对路径快照（`$HOME` 优先，Windows 退回 `$USERPROFILE`），已去掉尾部路径分隔符。
fn model_original_name(item: &ModelItem) -> String {
    if item.name.trim().is_empty() || item.name == item.id {
        item.id.clone()
    } else {
        item.name.clone()
    }
}

pub(crate) fn model_display_name(item: &ModelItem) -> String {
    if let Some(alias) = item
        .alias
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        alias.to_string()
    } else {
        model_original_name(item)
    }
}

fn item_provider_id<'a>(state: &'a TuiState, item: &'a ModelItem) -> &'a str {
    let item_pid = item.provider_id.trim();
    if item_pid.is_empty() {
        state.current_provider_id.trim()
    } else {
        item_pid
    }
}

fn delegation_pool_qualified_id(provider_id: &str, item_id: &str) -> String {
    // 严格遵守无盘渲染纪律：仅读取内存态 provider_id，绝不在渲染热路径读盘。
    let trimmed = provider_id.trim();
    if trimmed.is_empty() || item_id.starts_with(&format!("{trimmed}/")) {
        item_id.to_string()
    } else {
        format!("{trimmed}/{item_id}")
    }
}

pub(crate) fn is_item_in_delegation_pool(state: &TuiState, item: &ModelItem) -> bool {
    let pid = item_provider_id(state, item);
    crate::is_model_item_in_delegation_pool(state, pid, &item.id, &item.model)
}

fn format_model_tier_badge(tier: super::super::ModelTier) -> &'static str {
    match tier {
        super::super::ModelTier::Light => "轻量",
        super::super::ModelTier::Standard => "标准",
        super::super::ModelTier::Advanced => "高阶",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PoolMembership {
    InPool,
    Outside,
}

fn tier_badge_text(
    item: &ModelItem,
    membership: PoolMembership,
) -> Option<(String, ratatui::style::Color)> {
    match item.tier {
        Some(super::super::ModelTier::Advanced) => {
            let label = if item.declared_tier.is_some() {
                "高阶".to_string()
            } else {
                "高阶·推断".to_string()
            };
            Some((label, theme::EMPHASIS))
        }
        Some(super::super::ModelTier::Standard) => {
            let label = if item.declared_tier.is_some() {
                "标准".to_string()
            } else {
                "标准·推断".to_string()
            };
            Some((label, theme::SUCCESS))
        }
        Some(super::super::ModelTier::Light) => {
            let label = if item.declared_tier.is_some() {
                "轻量".to_string()
            } else {
                "轻量·推断".to_string()
            };
            Some((label, theme::INK_SOFT))
        }
        None if membership == PoolMembership::InPool => Some(("未分级".to_string(), theme::WARN)),
        None => None,
    }
}

/// 模型面板彩色列表行：把「智选」和「能力等级」独立着色，避免淹没在暗灰尾注里。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ModelRowRenderOpts {
    pub(crate) selected: bool,
    pub(crate) show_provider: bool,
}

pub(crate) fn model_list_row(
    opts: ModelRowRenderOpts,
    state: &TuiState,
    item: &ModelItem,
    width: usize,
) -> Line<'static> {
    let bg = if opts.selected {
        theme::SURFACE_SEL
    } else {
        theme::SURFACE
    };
    let bar = if opts.selected { "▏" } else { " " };
    let left_style = if opts.selected {
        Style::default()
            .fg(theme::INK)
            .bg(bg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme::INK_SOFT).bg(bg)
    };
    let muted_style = Style::default().fg(theme::MUTED).bg(bg);
    let faint_style = Style::default().fg(theme::FAINT).bg(bg);

    let in_pool = is_item_in_delegation_pool(state, item);
    let mut badge_segments: Vec<(String, Style)> = Vec::new();
    if in_pool {
        badge_segments.push((
            "智选".to_string(),
            Style::default()
                .fg(theme::ACCENT)
                .bg(bg)
                .add_modifier(Modifier::BOLD),
        ));
    }
    let membership = if in_pool { PoolMembership::InPool } else { PoolMembership::Outside };
    if let Some((tier_text, color)) = tier_badge_text(item, membership) {
        badge_segments.push((tier_text, Style::default().fg(color).bg(bg)));
    }
    let item_pid = item_provider_id(state, item);
    let is_default_provider = state.default_provider_id.is_none()
        || item_pid.is_empty()
        || state.default_provider_id.as_deref() == Some(item_pid);
    if is_default_provider && state.default_model_id.as_deref() == Some(item.id.as_str()) {
        badge_segments.push(("默认".to_string(), muted_style));
    }
    if crate::is_model_preferred(state, &item.id) {
        badge_segments.push(("优选".to_string(), muted_style));
    }
    if item.id == state.model
        && (item.provider_id.trim().is_empty() || item.provider_id == state.current_provider_id)
    {
        badge_segments.push(("当前".to_string(), muted_style));
    }
    if let Some(window) = item.context_window_tokens {
        let label = format_context_window(window);
        let text = if item.declared_context_window.is_some() {
            label
        } else {
            format!("{label}·预设")
        };
        badge_segments.push((text, faint_style));
    }

    let mut right_spans: Vec<Span<'static>> = Vec::new();
    let mut right_w: usize = 0;
    let max_right_w = width.saturating_sub(14);
    for (idx, (text, style)) in badge_segments.into_iter().enumerate() {
        let sep = if idx == 0 { "" } else { " · " };
        let piece_w = str_width(sep) + str_width(&text);
        if right_w + piece_w > max_right_w {
            break;
        }
        if !sep.is_empty() {
            right_spans.push(Span::styled(sep.to_string(), faint_style));
        }
        right_spans.push(Span::styled(text, style));
        right_w += piece_w;
    }

    let mut left_label = {
        let orig = model_original_name(item);
        match item
            .alias
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            Some(alias) if alias != orig => format!("{alias} ({orig})"),
            Some(alias) => alias.to_string(),
            None => orig,
        }
    };
    if opts.show_provider && !item.provider_name.trim().is_empty() {
        left_label = format!("{} [{}]", left_label, item.provider_name);
    }
    if let Some(note) = item.note.as_deref().filter(|s| !s.trim().is_empty()) {
        left_label = format!("{left_label} — {note}");
    }

    let left_w = width.saturating_sub(3 + right_w);
    let left_txt = pad_display(&truncate_width(&left_label, left_w), left_w);
    let used = 2 + left_w + right_w;

    let mut spans = vec![
        Span::styled(
            bar,
            if opts.selected {
                Style::default().fg(theme::ACCENT).bg(bg)
            } else {
                Style::default().bg(bg)
            },
        ),
        Span::styled(format!(" {left_txt}"), left_style),
    ];
    spans.extend(right_spans);
    spans.push(Span::styled(
        " ".repeat(width.saturating_sub(used)),
        Style::default().bg(bg),
    ));
    Line::from(spans)
}

/// 「优选」栏条目：按当前 provider 的模型顺序过滤已优选 id（保持稳定顺序便于对位）。
pub(crate) fn model_preferred_items(state: &TuiState) -> Vec<ModelItem> {
    state
        .model_list
        .iter()
        .filter(|item| crate::is_model_preferred(state, &item.id))
        .cloned()
        .collect()
}

/// 模型面板的 Ctrl+D（设默认）/ Ctrl+F（切换优选）：写盘 + 同步到 `state`。
///
/// 抽成函数（store 由调用方注入）是为了让「快捷键 → 持久化 → 面板状态」这条链路
/// 能被测试直接驱动，而不是只能靠手敲终端验证。
pub fn apply_model_panel_shortcut(
    state: &mut TuiState,
    key: &crossterm::event::KeyEvent,
    store: &ProviderRegistryStore,
) -> bool {
    if !key.modifiers.contains(KeyModifiers::CONTROL) {
        return false;
    }
    let is_set_default = matches!(key.code, KeyCode::Char('d' | 'D'));
    let is_toggle_preferred = matches!(key.code, KeyCode::Char('f' | 'F'));
    let is_toggle_pool = matches!(key.code, KeyCode::Char('p' | 'P'));
    if !is_set_default && !is_toggle_preferred && !is_toggle_pool {
        return false;
    }
    // 列表为空时仍然消费该按键，避免掉进通用分支产生意外输入。
    let Some(item) = model_panel_item_at(state, state.selected_model_index) else {
        return true;
    };
    if is_set_default {
        let target_pid = item_provider_id(state, &item).to_string();
        let provider_id = (!target_pid.is_empty()).then_some(target_pid.as_str());
        match store.set_default_model(provider_id, &item.id) {
            Ok(view) => {
                let switched_provider =
                    !target_pid.is_empty() && target_pid != state.current_provider_id;
                if switched_provider {
                    state.current_provider_id.clone_from(&target_pid);
                }
                crate::sync_model_preferences_from_view(state, &view);
                if switched_provider {
                    state.model_list =
                        crate::tui::model_window_editor::model_items_for_provider(store, &target_pid);
                    state.smart_route_items =
                        crate::tui::model_window_editor::smart_route_model_items(store);
                }
                state.model.clone_from(&item.id);
                if let Some(tokens) = item.context_window_tokens {
                    state.context_window_tokens = tokens;
                }
                if let Some(index) = model_panel_index_of_qualified(state, &target_pid, &item.id) {
                    state.selected_model_index = index;
                }
                state.status_text = format!("默认模型已设为 {}", model_display_name(&item));
            }
            Err(error) => state.status_text = format!("保存默认模型失败：{error}"),
        }
        return true;
    }
    if is_toggle_pool {
        apply_model_panel_pool_toggle(state, &item, store);
        return true;
    }
    let target_pid = item_provider_id(state, &item).to_string();
    match store.toggle_preferred_model(&item.id) {
        Ok((view, now_preferred)) => {
            crate::sync_model_preferences_from_view(state, &view);
            // 优选栏行数 ±1 或「仅看优选」移出条目后会改变总行数：重锚或钳位防越界。
            let total = crate::model_panel_len(state);
            state.selected_model_index =
                model_panel_index_of_qualified(state, &target_pid, &item.id).unwrap_or_else(|| {
                    if total == 0 {
                        0
                    } else {
                        state.selected_model_index.min(total - 1)
                    }
                });
            state.status_text = if now_preferred {
                format!("已加入优选：{}", model_display_name(&item))
            } else {
                format!("已移出优选：{}", model_display_name(&item))
            };
        }
        Err(error) => state.status_text = format!("保存优选出错：{error}"),
    }
    true
}


fn apply_model_panel_pool_toggle(
    state: &mut TuiState,
    item: &ModelItem,
    store: &ProviderRegistryStore,
) {
    let pid = item_provider_id(state, item).to_string();
    let qualified = delegation_pool_qualified_id(&pid, &item.id);
    let mut aliases = crate::delegation_pool_aliases(&pid, &item.id, &item.model);
    let pname = item.provider_name.trim();
    if !pname.is_empty() {
        aliases.push(format!("{pname}/{}", item.id.trim()));
        if !item.model.trim().is_empty() && item.model.trim() != item.id.trim() {
            aliases.push(format!("{pname}/{}", item.model.trim()));
        }
    }
    let currently_in_pool = is_item_in_delegation_pool(state, item);
    let result = if currently_in_pool {
        let latest = store.load_view();
        let next: Vec<String> = latest
            .delegation_pool
            .into_iter()
            .filter(|entry| !aliases.iter().any(|a| a == entry.trim()))
            .collect();
        store.set_delegation_pool(next).map(|view| (view, false))
    } else {
        store.toggle_delegation_pool_model(&qualified)
    };
    match result {
        Ok((view, now_in_pool)) => {
            crate::sync_model_preferences_from_view(state, &view);
            state.smart_route_items =
                crate::tui::model_window_editor::smart_route_model_items(store);
            let total = crate::model_panel_len(state);
            state.selected_model_index =
                model_panel_index_of_qualified(state, &pid, &item.id).unwrap_or_else(|| {
                    if total == 0 {
                        0
                    } else {
                        state.selected_model_index.min(total - 1)
                    }
                });
            state.status_text = if now_in_pool {
                format!("已加入智选：{}", model_display_name(item))
            } else {
                format!("已移出智选：{}", model_display_name(item))
            };
        }
        Err(error) => state.status_text = format!("保存智选出错：{error}"),
    }
}

/// 模型面板 `t` 键快速循环切换当前高亮模型的等级：自动（清除声明）→ 轻量 → 标准 → 高阶 → 自动。
pub fn apply_model_panel_tier_cycle(
    state: &mut TuiState,
    store: &ProviderRegistryStore,
) -> bool {
    let Some(item) = model_panel_item_at(state, state.selected_model_index) else {
        return true;
    };
    let target_provider_id = item_provider_id(state, &item).to_string();
    if target_provider_id.is_empty() {
        state.status_text = "未识别当前提供商，无法设置模型等级".to_string();
        return true;
    }
    let next_tier = match item.declared_tier {
        None => Some(super::super::ModelTier::Light),
        Some(super::super::ModelTier::Light) => Some(super::super::ModelTier::Standard),
        Some(super::super::ModelTier::Standard) => Some(super::super::ModelTier::Advanced),
        Some(super::super::ModelTier::Advanced) => None,
    };
    let patch = pony_agent_core::agent::model_window::ModelCapabilitiesPatch {
        tier: Some(next_tier),
        ..Default::default()
    };
    match pony_agent_core::agent::model_window::update_model_capabilities(
        store,
        &target_provider_id,
        &item.id,
        &patch,
    ) {
        Ok(updated) => {
            let list_pid = if state.current_provider_id.trim().is_empty() {
                target_provider_id.clone()
            } else {
                state.current_provider_id.clone()
            };
            state.model_list =
                crate::tui::model_window_editor::model_items_for_provider(store, &list_pid);
            state.smart_route_items =
                crate::tui::model_window_editor::smart_route_model_items(store);
            if let Some(index) =
                model_panel_index_of_qualified(state, &target_provider_id, &item.id)
            {
                state.selected_model_index = index;
            }
            let name = model_display_name(&item);
            state.status_text = match updated.declared_tier {
                Some(tier) => format!("模型等级已设为 {}：{name}", format_model_tier_badge(tier)),
                None => match updated.effective_tier {
                    Some(inferred) => format!(
                        "模型等级已恢复自动（推断：{}）：{name}",
                        format_model_tier_badge(inferred)
                    ),
                    None => format!("模型等级已清除：{name}"),
                },
            };
        }
        Err(error) => state.status_text = format!("保存模型等级出错：{error}"),
    }
    true
}

/// 列表行（`bar + 左列 + 右列 + padding`，总宽精确等于 `width`）。
///
/// 实现委托 [`list_row_marked`]（空标记）：宽度公式只有一处，避免两套口径各自漂移。
#[expect(clippy::fn_params_excessive_bools, reason = "列表行选中态渲染保持布尔参数")]
pub(crate) fn list_row(selected: bool, left: &str, right: &str, width: usize) -> Line<'static> {
    list_row_marked(selected, Span::raw(""), left, right, width)
}

/// 带前置标记的列表行：[`list_row`] 的底层实现，把前置标记拆成独立 span 以便单独着色（勾选恒灰）。
///
/// `mark` 自带的前导/尾随空格按原样计入宽度；[`list_row`] 传空标记时公式退化为同一口径
/// （`left_w = width - 3 - right_w`、`used = 2 + left_w + right_w`）。
#[expect(clippy::fn_params_excessive_bools, reason = "列表行选中态渲染保持布尔参数")]
pub(crate) fn list_row_marked(
    selected: bool,
    mark: Span<'static>,
    left: &str,
    right: &str,
    width: usize,
) -> Line<'static> {
    let bg = if selected {
        theme::SURFACE_SEL
    } else {
        theme::SURFACE
    };
    let bar = if selected { "▏" } else { " " };
    let left_style = if selected {
        Style::default()
            .fg(theme::INK)
            .bg(bg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme::INK_SOFT).bg(bg)
    };
    let right_style = Style::default().fg(theme::MUTED).bg(bg);
    let mark = Span::styled(mark.content, mark.style.bg(bg));
    let mark_w = str_width(mark.content.as_ref());

    let right_txt = ellipsize_width(right, width.saturating_sub(8));
    let right_w = str_width(&right_txt);
    let left_w = width.saturating_sub(3 + mark_w + right_w);
    let left_txt = pad_display(&truncate_width(left, left_w), left_w);
    let used = 2 + mark_w + left_w + right_w;
    Line::from(vec![
        Span::styled(
            bar,
            if selected {
                Style::default().fg(theme::ACCENT).bg(bg)
            } else {
                Style::default().bg(bg)
            },
        ),
        mark,
        Span::styled(format!(" {left_txt}"), left_style),
        Span::styled(right_txt, right_style),
        Span::styled(" ".repeat(width.saturating_sub(used)), Style::default().bg(bg)),
    ])
}

/// `/resume` 行渲染的两个视图位（选中 / 归档）。
///
/// 用结构体而不是两个 `bool` 入参：本仓 `clippy::fn_params_excessive_bools` 阈值为 0，
/// 任何 bool 入参都算命中（`.meta/lints` 棘轮门）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ResumeRowFlags {
    pub(crate) selected: bool,
    pub(crate) archived: bool,
}

/// `/resume` 面板的一行：选择条 + 左列 + 间隔 + 右列，整行精确铺满 `width`（背景填到行尾）。
///
/// 为什么不复用 [`list_row`]（Lead 裁决 R2）：它自带「右列 ≤ `width - 8`」的独立预算，并用
/// **不补省略号**的 `truncate_width` 收口左列 —— 那会对 C1 已算好的两列文本二次截断、吃掉
/// `…` 语义。这里左右列文本由 [`resume_list::resume_row_parts`] 按同一宽度预算产出，
/// 渲染层**不重新截断**，只负责配色、选中条与背景填充；归档行只加 dim，
/// **不追加任何右列后缀**（保住 C1 的右列 token 白名单）。
pub(crate) fn resume_row_line(
    flags: ResumeRowFlags,
    parts: &resume_list::ResumeRowParts,
    width: usize,
) -> Line<'static> {
    let selected = flags.selected;
    let archived = flags.archived;
    let bg = if selected {
        theme::SURFACE_SEL
    } else {
        theme::SURFACE
    };
    let left_style = if selected {
        Style::default()
            .fg(theme::INK)
            .bg(bg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme::INK_SOFT).bg(bg)
    };
    let right_style = Style::default().fg(theme::MUTED).bg(bg);
    let left_w = str_width(&parts.left);
    let right_w = str_width(&parts.right);
    // 行结构固定为「选择条(1) + 呼吸位(1) + 左列 + 间隔(gap) + 右列」：文本预算已在
    // `resume_row_parts` 里按 `width - 2` 收口，故这里的 pad 只用来铺满背景色。
    let gap = usize::from(right_w > 0);
    let pad = width.saturating_sub(2 + left_w + gap + right_w);
    let mut spans = vec![
        Span::styled(
            if selected { "▏" } else { " " },
            if selected {
                Style::default().fg(theme::ACCENT).bg(bg)
            } else {
                Style::default().bg(bg)
            },
        ),
        Span::styled(" ".to_string(), Style::default().bg(bg)),
        Span::styled(parts.left.clone(), left_style),
        Span::styled(" ".repeat(pad + gap), Style::default().bg(bg)),
    ];
    if right_w > 0 {
        spans.push(Span::styled(parts.right.clone(), right_style));
    }
    let mut line = Line::from(spans);
    if archived {
        for span in &mut line.spans {
            span.style = span.style.add_modifier(Modifier::DIM);
        }
    }
    line
}

/// 面板滚动窗口：保证选中项始终可见，并尽量让选中项居中。
pub(crate) fn panel_window(total: usize, selected: usize, visible: usize) -> (usize, usize) {
    if total <= visible {
        return (0, total);
    }
    let start = selected
        .saturating_sub(visible / 2)
        .min(total.saturating_sub(visible));
    (start, start + visible)
}

pub(crate) fn fill(f: &mut Frame<'_>, area: Rect, color: ratatui::style::Color) {
    f.render_widget(Block::default().style(Style::default().bg(color)), area);
}

/// 输入框行在鼠标选区坐标空间中的行号基址。
///
pub(crate) fn render_settings_panel(f: &mut Frame<'_>, state: &TuiState) {
    let rows = state.settings_rows();
    let total = rows.len().max(1);
    let area = f.area();
    let pw = 72u16.min(area.width.saturating_sub(4)).max(20);
    let ph = (u16::try_from(total).unwrap_or(u16::MAX).saturating_add(4))
        .min(area.height.saturating_sub(2))
        .max(6);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(pw)) / 2,
        y: area.y + (area.height.saturating_sub(ph)) / 2,
        width: pw,
        height: ph,
    };
    let body = draw_panel(f, rect, "设置", "↑↓ 选择 · Space/Enter 切换 · Esc 关闭");
    let inner_w = usize::from(body.width);
    let selected = state.settings_selected_index.min(total.saturating_sub(1));
    let mut lines: Vec<Line<'static>> = Vec::new();
    for (idx, (key, label, enabled, desc)) in rows.iter().enumerate() {
        let mark = if *key == "default_permission_mode" {
            match state.permission_mode {
                PermissionMode::ReadOnly => "[只读]",
                PermissionMode::WorkspaceWrite => "[工作区]",
                PermissionMode::FullAccess => "[全开]",
            }
        } else if *enabled {
            "[开]"
        } else {
            "[关]"
        };
        // 名称优先：先按名称实际宽度锁定左列，再让说明只用剩余预算。
        // 若把完整说明先塞进右侧（`list_row` 只按 width-8 截断），长说明会把左列压到
        // 「隐藏」两个字，契约 C7 的「名称 + 说明」同时可见即失效。
        let left = format!("{mark} {label}");
        let left_min = str_width(&left).min(inner_w.saturating_sub(8));
        let right = ellipsize_width(desc, inner_w.saturating_sub(3 + left_min));
        lines.push(list_row(idx == selected, &left, &right, inner_w));
    }
    f.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme::SURFACE)),
        body,
    );
}


pub(crate) fn render_pending_empty_state(f: &mut Frame<'_>, title: &str, body: &str, hint: &str) {
    let area = f.area();
    let pw = 72u16.min(area.width.saturating_sub(4)).max(20);
    let ph = 8u16.min(area.height.saturating_sub(2)).max(6);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(pw)) / 2,
        y: area.y + (area.height.saturating_sub(ph)) / 2,
        width: pw,
        height: ph,
    };
    let inner = draw_panel(f, rect, title, hint);
    f.render_widget(
        Paragraph::new(vec![
            blank(),
            Line::from(Span::styled(format!("  {body}"), faint())),
        ])
        .style(Style::default().bg(theme::SURFACE)),
        inner,
    );
}

pub fn render_permission_dialog_stub(f: &mut Frame<'_>, state: &TuiState) {
    let Some(perm) = state.permission_state.as_ref() else {
            render_pending_empty_state(
                f,
                "权限审批请求 (Permission Request)",
                "当前没有待审批的工具调用",
                "Esc 返回",
            );
            return;
    };
    let area = f.area();
    let pw = 76u16.min(area.width.saturating_sub(4)).max(20);
    let ph = 14u16.min(area.height.saturating_sub(2)).max(6);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(pw)) / 2,
        y: area.y + (area.height.saturating_sub(ph)) / 2,
        width: pw,
        height: ph,
    };
    let body = draw_panel(
        f,
        rect,
        "权限审批请求 (Permission Request)",
        "Enter 确认 · Tab 切换 · Esc 拒绝",
    );
    let inner_w = usize::from(body.width);

    let mut lines: Vec<Line<'static>> = Vec::new();

    // 1. 工具与描述
    let tool_line = Line::from(vec![
        Span::styled("  工具: ", Style::default().fg(theme::MUTED)),
        Span::styled(
            truncate_chars(&perm.request.tool_name, inner_w.saturating_sub(10)),
            Style::default().fg(theme::ACCENT).add_modifier(Modifier::BOLD),
        ),
    ]);
    lines.push(tool_line);

    let desc_line = Line::from(vec![
        Span::styled("  说明: ", Style::default().fg(theme::MUTED)),
        Span::styled(
            truncate_chars(&perm.request.description, inner_w.saturating_sub(10)),
            Style::default().fg(theme::INK),
        ),
    ]);
    lines.push(desc_line);

    // 2. 命令或路径
    if let Some(ref cmd) = perm.request.command_or_path {
        let cmd_line = Line::from(vec![
            Span::styled("  目标: ", Style::default().fg(theme::MUTED)),
            Span::styled(
                truncate_chars(cmd, inner_w.saturating_sub(10)),
                Style::default().fg(theme::INK_SOFT),
            ),
        ]);
        lines.push(cmd_line);
    }
    lines.push(blank());

    // 3. 审批选项列表
    let choices = &perm.choices;
    for (idx, choice) in choices.iter().enumerate() {
        let selected = idx == perm.selected_choice_index;
        let session_desc = if perm.request.approval_path.is_some() {
            "本会话内放行工作区外读取"
        } else {
            "本会话内放行该工具"
        };
        let (label, desc) = match choice {
            PermissionChoice::AllowOnce => ("AllowOnce (允许一次)", "仅允许当前单次工具执行"),
            PermissionChoice::AllowSession => ("AllowSession (本会话允许)", session_desc),
            PermissionChoice::Deny => ("Deny (拒绝执行)", "拦截并取消本次工具调用"),
        };
        let row = list_row(selected, label, desc, inner_w);
        lines.push(row);
    }

    f.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme::SURFACE)),
        body,
    );
}

// ADR 0117「Ask 面板」：多选语义 + 版式（上下内边距 / 问题独占一行 / 选项折行）。
pub(crate) fn render_ask_band_hint(f: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let pulse = ask_pulse_glyph(state.spinner_tick);
    let line = Line::from(vec![
        Span::raw(" ".repeat(RAIL)),
        Span::styled(
            pulse,
            Style::default()
                .fg(theme::ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled("›", Style::default().fg(theme::ACCENT)),
        Span::raw(" "),
        Span::styled("等待你的选择…", Style::default().fg(theme::MUTED)),
    ]);
    f.render_widget(
        Paragraph::new(vec![line, blank()]).style(Style::default().bg(theme::SURFACE)),
        area,
    );
}

pub fn render_ask_user_dialog_stub(f: &mut Frame<'_>, state: &TuiState) {
    let Some(ask) = state.ask_user_state.as_ref() else {
            render_pending_empty_state(
                f,
                "用户输入确认 (Ask User)",
                "当前没有待回答的提问",
                "Esc 返回",
            );
            return;
    };
    let area = f.area();
    let pw = 76u16.min(area.width.saturating_sub(4)).max(20);
    let ph = 16u16.min(area.height.saturating_sub(2)).max(6);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(pw)) / 2,
        y: area.y + (area.height.saturating_sub(ph)) / 2,
        width: pw,
        height: ph,
    };
    let body = draw_panel(
        f,
        rect,
        "用户输入确认 (Ask User)",
        "Space 勾选 · Enter 提交 · Esc 取消",
    );
    let inner_w = usize::from(body.width);

    let mut lines: Vec<Line<'static>> = Vec::new();

    if let Some(q) = ask.current_question() {
        if let Some(ref header) = q.header {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  [{}]", truncate_chars(header, inner_w.saturating_sub(8))),
                    Style::default().fg(theme::ACCENT).add_modifier(Modifier::BOLD),
                ),
            ]));
        }
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {}", q.question),
                Style::default().fg(theme::INK).add_modifier(Modifier::BOLD),
            ),
        ]));
        lines.push(blank());

        // 渲染候选项
        for (idx, opt) in q.options.iter().enumerate() {
            let is_focused = idx == ask.selected_option_index;
            let check_mark = if q.multi_select {
                if ask.multi_selected_indices.contains(&idx) {
                    "[x] "
                } else {
                    "[ ] "
                }
            } else if is_focused {
                "(●) "
            } else {
                "(○) "
            };

            let left = format!("  {}{}", check_mark, opt.label);
            let right = opt.description.as_deref().unwrap_or("");
            lines.push(list_row(is_focused, &left, right, inner_w));
        }

        // 自定义输入项
        let custom_idx = q.options.len();
        let is_custom_focused = ask.selected_option_index == custom_idx;
        let caret = if is_custom_focused && state.spinner_tick.is_multiple_of(2) {
            CARET
        } else {
            ""
        };
        let custom_label = if ask.custom_input.is_empty() {
            if is_custom_focused {
                format!("  ✎ 自定义输入{caret}")
            } else {
                "  ✎ 自定义输入...".to_string()
            }
        } else if is_custom_focused {
            format!("  ✎ {}{caret}", ask.custom_input)
        } else {
            format!("  ✎ {}", ask.custom_input)
        };
        lines.push(list_row(
            is_custom_focused,
            &custom_label,
            if is_custom_focused { "直接键入文本" } else { "" },
            inner_w,
        ));
    } else {
        lines.push(Line::from(Span::styled("  无等待确认的问题", faint())));
    }

    f.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme::SURFACE)),
        body,
    );
}

/// Plan 模式覆盖层（P2）：自适应尺寸 + CJK 感知自动折行 + 可滚动全文阅读。
///
/// 消除旧实现 80×18 硬编码与 `.take(12)` 截断；保留 C19 契约（仅消费导航键与 Esc，
/// 不阻塞普通输入），并在标题/状态区标明当前可视行范围与滚动状态。
pub fn render_plan_panel_stub(f: &mut Frame<'_>, state: &TuiState) {
    let area = f.area();
    if area.width == 0 || area.height == 0 {
        state.plan_panel_max_scroll.set(0);
        return;
    }
    let max_w = if area.width > 24 {
        area.width.saturating_sub(4)
    } else {
        area.width
    }
    .min(116);
    let max_h = if area.height > 8 {
        area.height.saturating_sub(2)
    } else {
        area.height
    };
    let pw = u16::try_from((u32::from(area.width) * 86) / 100)
        .unwrap_or(max_w)
        .clamp(24u16.min(max_w), max_w);
    let ph = u16::try_from((u32::from(area.height) * 84) / 100)
        .unwrap_or(max_h)
        .clamp(8u16.min(max_h), max_h);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(pw)) / 2,
        y: area.y + (area.height.saturating_sub(ph)) / 2,
        width: pw,
        height: ph,
    };
    let footer = if state
        .plan_state
        .as_ref()
        .is_some_and(|p| p.active && !p.plan_approved && p.plan.as_deref().is_some_and(|s| !s.trim().is_empty()))
    {
        "↑↓/PgUp/PgDn 滚动 · /approve 批准执行 · /plan off 退出 · Esc 关闭"
    } else {
        "↑↓/PgUp/PgDn 滚动 · /plan off 退出 · Esc 关闭"
    };
    let body = draw_panel(f, rect, "Plan 模式 · 方案全文", footer);
    let inner_w = usize::from(body.width);
    let inner_h = usize::from(body.height);
    let mut lines: Vec<Line<'static>> = Vec::new();

    let Some(plan) = state.plan_state.as_ref() else {
        state.plan_panel_max_scroll.set(0);
        lines.push(Line::from(Span::styled(
            "  当前会话未启用 Plan 模式",
            Style::default().fg(theme::INK),
        )));
        lines.push(blank());
        lines.push(Line::from(Span::styled(
            "  /plan 进入：先调研出方案，批准后才解锁写/执行",
            faint(),
        )));
        f.render_widget(
            Paragraph::new(lines).style(Style::default().bg(theme::SURFACE)),
            body,
        );
        return;
    };

    let (state_label, state_style) = if plan.plan_approved {
        ("已批准（只读回看）", Style::default().fg(theme::ACCENT))
    } else if plan.active {
        ("规划中 · 写/执行已锁定", Style::default().fg(theme::WARN))
    } else {
        ("未激活", Style::default().fg(theme::MUTED))
    };

    let content_w = inner_w.saturating_sub(4).max(8);
    let plan_text = plan.plan.as_deref().map_or("", str::trim);
    if plan_text.is_empty() {
        state.plan_panel_max_scroll.set(0);
        lines.push(Line::from(vec![
            Span::styled("  状态：", faint()),
            Span::styled(state_label, state_style.add_modifier(Modifier::BOLD)),
        ]));
        lines.push(blank());
        lines.push(Line::from(Span::styled(
            "  模型尚未提交方案（ExitPlanMode 后出现在这里）",
            faint(),
        )));
        f.render_widget(
            Paragraph::new(lines).style(Style::default().bg(theme::SURFACE)),
            body,
        );
        return;
    }

    let wrapped = crate::tui::wrap_plan_markdown_lines(plan_text, content_w);
    let total_lines = wrapped.len();
    // 头部固定占 2 行（状态与滚动进度 + 空行），其余全部留给方案正文
    let header_rows = 2usize;
    let viewport_rows = inner_h.saturating_sub(header_rows).max(1);
    let max_scroll = total_lines.saturating_sub(viewport_rows);
    state.plan_panel_max_scroll.set(max_scroll);
    let scroll = state.plan_panel_scroll.min(max_scroll);
    let end_line = (scroll + viewport_rows).min(total_lines);

    let mut status_spans = vec![
        Span::styled("  状态：", faint()),
        Span::styled(state_label, state_style.add_modifier(Modifier::BOLD)),
        Span::styled(
            format!("   第 {}-{}/{} 行", scroll + 1, end_line.max(1), total_lines),
            faint(),
        ),
    ];
    if total_lines > viewport_rows {
        status_spans.push(Span::styled("  (可滚动)", faint()));
    }
    lines.push(Line::from(status_spans));
    lines.push(blank());

    for raw in wrapped.into_iter().skip(scroll).take(viewport_rows) {
        let trimmed = raw.trim_start();
        let style = if trimmed.starts_with('#') {
            Style::default()
                .fg(theme::INK)
                .add_modifier(Modifier::BOLD)
        } else if trimmed.starts_with("```") {
            Style::default().fg(theme::ACCENT)
        } else {
            Style::default().fg(theme::INK_SOFT)
        };
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(raw, style),
        ]));
    }

    f.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme::SURFACE)),
        body,
    );
}

/// W3：`/tasks`（及 Ctrl+T）的 Team 共享任务看板。
///
/// 每行：`<状态符号> <subject> · <GLYPH_BLOCKED>n · 写域n`，右列 `@owner`；状态符号
/// Completed `GLYPH_CHECK` / InProgress `●` / Pending `○` / Blocked `GLYPH_CROSS`（`✘`）。
/// 只展示状态符号与标题，不展示内部 task_id（`TuiTask.id` 仅用于内部排障）。
pub fn render_task_board_stub(f: &mut Frame<'_>, state: &TuiState) {
    let Some(board) = state.task_board_state.as_ref() else {
            render_pending_empty_state(
                f,
                "Team 共享任务看板",
                "当前没有任务；Agent 调用 team_task_create 后会实时汇总到这里",
                "Tab 折叠/展开 · Esc 退出",
            );
            return;
    };
    let area = f.area();
    let pw = 84u16.min(area.width.saturating_sub(4)).max(20);
    let ph = 20u16.min(area.height.saturating_sub(2)).max(6);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(pw)) / 2,
        y: area.y + (area.height.saturating_sub(ph)) / 2,
        width: pw,
        height: ph,
    };
    let body = draw_panel(
        f,
        rect,
        "Team 共享任务看板",
        "Tab 折叠/展开 · ↑↓ 浏览 · Esc 退出",
    );
    let inner_w = usize::from(body.width);

    let mut lines: Vec<Line<'static>> = Vec::new();

    // 统计各状态数量
    let total = board.tasks.len();
    let completed_count = board.tasks.iter().filter(|t| t.status == TuiTaskStatus::Completed).count();
    let in_progress_count = board.tasks.iter().filter(|t| t.status == TuiTaskStatus::InProgress).count();
    let pending_count = board.tasks.iter().filter(|t| t.status == TuiTaskStatus::Pending).count();
    let _blocked_count = board.tasks.iter().filter(|t| t.status == TuiTaskStatus::Blocked).count();

    // 汇总状态头
    let summary_text = format!(
        "  任务进度: {completed_count}/{total} · 已完成: {completed_count} · 进行中: {in_progress_count} · 待办: {pending_count}"
    );
    lines.push(Line::from(vec![
        Span::styled(
            summary_text,
            Style::default().fg(theme::INK).add_modifier(Modifier::BOLD),
        ),
    ]));
    lines.push(blank());

    if board.tasks.is_empty() {
        lines.push(Line::from(Span::styled("  暂无共享任务", faint())));
    } else {
        // 渲染任务条目
        let max_visible_items = usize::from(ph.saturating_sub(6));
        let selected = board.selected_index.min(total.saturating_sub(1));
        let (start, end) = panel_window(total, selected, max_visible_items.max(1));

        let completed_ids = crate::tui::task_center::completed_task_ids(&board.tasks);
        for (idx, task) in board.tasks.iter().enumerate().take(end).skip(start) {
            let is_focused = idx == selected;
            let status_mark = match task.status {
                TuiTaskStatus::Completed => GLYPH_CHECK,
                TuiTaskStatus::InProgress => "●",
                TuiTaskStatus::Pending => "○",
                TuiTaskStatus::Blocked => GLYPH_BLOCKED,
            };

            let owner_str = task.owner.as_deref().unwrap_or("unassigned");
            // W3：TeamTaskItem 的 blocked_by / write_scopes 也进面板（未解阻塞数 + 写域数），
            // 与抽屉 Tasks 页签及底栏摘要保持同口径（已完成任务或依赖已完结不再显示阻塞计数）。
            let unresolved = crate::tui::task_center::unresolved_blocker_count(task, &completed_ids);
            let blocked_suffix = if unresolved == 0 {
                String::new()
            } else {
                format!(" · {GLYPH_BLOCKED}{unresolved}")
            };
            let scopes_suffix = if task.write_scopes.is_empty() {
                String::new()
            } else {
                format!(" · 写域{}", task.write_scopes.len())
            };
            // 只展示状态符号与标题，不展示内部 task_id（uuid 对使用者是纯噪音）。
            // 勾选标记恒灰（`theme::CHECK`），其余状态符号随整行文字色。
            let mark_style = if task.status == TuiTaskStatus::Completed {
                Style::default().fg(theme::CHECK)
            } else if is_focused {
                Style::default()
                    .fg(theme::INK)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme::INK_SOFT)
            };
            let left = format!("{}{}{}", task.subject, blocked_suffix, scopes_suffix);
            let right = format!("@{owner_str}");
            lines.push(list_row_marked(
                is_focused,
                // 三个前导空格 + 标记：与旧版 `"  {mark} {subject}"` 单 span 的列位逐字一致。
                Span::styled(format!("   {status_mark}"), mark_style),
                &left,
                &right,
                inner_w,
            ));
        }

        if total > end {
            lines.push(Line::from(Span::styled(
                format!("  ... 另有 {} 个任务项未展开", total - end),
                faint(),
            )));
        }
    }

    f.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme::SURFACE)),
        body,
    );
}

/// W3：`/agents` Team 角色与状态面板。
///
/// 每行：`NAME · ROLE · STATUS · 待处理 N · 会话 xxxx`；`driving` 用 `●` 标记后台驱动中。
/// 空表（无 teammate）→ 明确的「当前没有 teammate」空状态，绝不整屏空白。
pub fn render_agent_roster_panel(f: &mut Frame<'_>, state: &TuiState) {
    let Some(roster) = state.agent_roster_state.as_ref() else {
            render_pending_empty_state(
                f,
                "Team 角色与状态 (/agents)",
                "当前没有 teammate",
                "使用 spawn_teammate 派生队友后，此处显示真实名册 · Esc 关闭",
            );
            return;
    };
    let area = f.area();
    let pw = 84u16.min(area.width.saturating_sub(4)).max(20);
    let ph = 20u16.min(area.height.saturating_sub(2)).max(6);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(pw)) / 2,
        y: area.y + (area.height.saturating_sub(ph)) / 2,
        width: pw,
        height: ph,
    };
    let body = draw_panel(
        f,
        rect,
        "Team 角色与状态 (/agents)",
        "↑↓ 选择 · Enter 进入队友会话 · Ctrl+↑ 返回主会话 · Ctrl+←/→ 切换 · Esc 关闭",
    );
    let inner_w = usize::from(body.width);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let total = roster.entries.len();
    let driving_count = roster.entries.iter().filter(|entry| entry.driving).count();
    let pending_total: usize = roster.entries.iter().map(|entry| entry.pending_inbox).sum();
    lines.push(Line::from(vec![Span::styled(
        format!(
            "  队友 {total} · 驱动中 {driving_count} · 待处理消息 {pending_total}"
        ),
        Style::default().fg(theme::INK).add_modifier(Modifier::BOLD),
    )]));
    lines.push(blank());

    if total == 0 {
        lines.push(Line::from(Span::styled("  当前没有 teammate", faint())));
    } else {
        let max_visible_items = usize::from(ph.saturating_sub(6));
        let selected = roster.selected.min(total.saturating_sub(1));
        let (start, end) = panel_window(total, selected, max_visible_items.max(1));

        for (idx, entry) in roster.entries.iter().enumerate().take(end).skip(start) {
            let is_focused = idx == selected;
            let drive_mark = if entry.driving { "●" } else { "○" };
            let left = format!(
                "  {} {} · {} · {} · 待处理 {}",
                drive_mark, entry.name, entry.role, entry.status, entry.pending_inbox
            );
            let right = match entry.session_id.as_deref() {
                Some(session_id) => format!("会话 {}", session_tail(session_id)),
                None => "无会话".to_string(),
            };
            lines.push(list_row(is_focused, &left, &right, inner_w));
        }

        if total > end {
            lines.push(Line::from(Span::styled(
                format!("  ... 另有 {} 个队友未展开", total - end),
                faint(),
            )));
        }

        // 选中项详情：target + 完整会话 id（尾号之外的定位信息）。
        if let Some(entry) = roster.entries.get(selected) {
            lines.push(blank());
            let session_detail = entry
                .session_id
                .as_deref()
                .map_or_else(|| "尚无独立会话（未成功运行）".to_string(), |session_id| format!("会话 {session_id}"));
            lines.push(Line::from(Span::styled(
                format!(
                    "  target={} · 待处理消息 {} · {}",
                    entry.target, entry.pending_inbox, session_detail
                ),
                faint(),
            )));
        }
    }

    f.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme::SURFACE)),
        body,
    );
}
