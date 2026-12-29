//! 初始化页品牌标与空态工作台（原 `tui.rs` 内联实现，机械外移）。
//! 四件事：数学精雕 2×2 象限几何掩码与 24-bit 平滑品牌渐变、全量 16 种硬边象限块与消缝渲染（零 AA 灰边、零 stdin 探测）、
//! 尺寸自适应阶梯（Rich 16×9 / Compact 14×8）、空态双栏引导与最近会话预览。全部无状态、可独立单测。

use super::{Span, Style, PermissionMode, theme, TuiState, Line, str_width, ellipsize_width, workspace_header_label_with_home, Modifier, CHAT_BOTTOM_GAP, SessionItem, is_main_session_id, ink_soft, muted, faint, blank, pad_display, push_wrapped};

/// 空态首页精选的新会话高频命令（全部校验自 `AVAILABLE_COMMANDS`，确保零漂移）。
const SPLASH_CURATED_COMMANDS: &[(&str, &str)] = &[
    ("/resume", "恢复历史会话"),
    ("/models", "切换当前活跃模型"),
    ("/provider", "管理模型提供商"),
    ("/plan", "进入 Plan 规划模式"),
    ("/help", "查看命令与快捷键"),
];

/// 空态首页右侧常用快捷键列表（宽屏双栏展示）。
const SPLASH_SHORTCUTS: &[(&str, &str)] = &[
    ("/", "打开斜杠命令菜单"),
    ("Ctrl+M", "快速切换模型"),
    ("Ctrl+T", "打开任务抽屉"),
    ("Ctrl+O", "显示/隐藏 Agent 过程"),
    ("Esc", "中断当前运行"),
];

/// 宽屏双栏引导的最小内容宽度（列）。
const SPLASH_TWO_COL_MIN_WIDTH: usize = 76;

/// 真彩门禁：`COLORTERM` 含 `truecolor` / `24bit` 才启用 alpha 抗锯齿（纯函数、零 I/O）。
fn colorterm_supports_truecolor(raw: Option<&str>) -> bool {
    raw.is_some_and(|value| {
        let value = value.to_ascii_lowercase();
        value.contains("truecolor") || value.contains("24bit")
    })
}

/// 读取进程 `COLORTERM` 判定 AA 是否可用（只读环境变量，不触碰 stdio）。
fn splash_truecolor_enabled() -> bool {
    colorterm_supports_truecolor(std::env::var("COLORTERM").ok().as_deref())
}

/// 6 节点品牌平滑渐变停点（`t_milli ∈ 0..=1000` → 24-bit RGB）：
/// 暖杏金高光 → 亮珊瑚橙 → 炽红玫红 → 洋红紫 → 深莓紫 → 靛蓝紫，彻底消除杂色噪点。
const SPLASH_GRADIENT_STOPS: [(u32, [u8; 3]); 6] = [
    (0, [248, 188, 118]),
    (240, [242, 124, 80]),
    (460, [226, 54, 90]),
    (680, [176, 28, 120]),
    (860, [124, 38, 148]),
    (1000, [86, 58, 174]),
];

/// 非真彩终端降级使用的 10 阶 xterm-256 近似色表（与品牌渐变同轨迹）。
const SPLASH_INDEXED_256: [u8; 10] = [215, 209, 203, 197, 198, 162, 127, 91, 92, 62];

/// 全亮格消缝合并阈值：上下半格 RGB 曼哈顿色差 ≤ 18 时合并为单色实心块 `█`。
const SPLASH_SEAM_MERGE_MANHATTAN: u16 = 18;

/// Rich 档精雕几何 2×2 象限掩码：16 列 × 9 字符行（32×18 子像素，宽高比 0.889，贴合母版 0.895）。
/// 180° 严格中心对称，恒定 3px 笔直斜边 + 2px 匀称暗槽与对称内三角。
const RICH_COLS: usize = 16;
#[cfg(test)]
const RICH_SUB_COLS: usize = RICH_COLS * 2;
const RICH_ROWS: usize = 18;
const RICH_PIXEL_ART: [&str; RICH_ROWS] = [
    "........####....................",
    ".......######...................",
    "......###..###..................",
    ".....###....###.................",
    "....###..##..###................",
    "...###..####..###...............",
    "..###..###########..............",
    ".###............................",
    "###############################.",
    ".###############################",
    "............................###.",
    "..............###########..###..",
    "...............###..####..###...",
    "................###..##..###....",
    ".................###....###.....",
    "..................###..###......",
    "...................######.......",
    "....................####........",
];

/// Compact 档精雕几何 2×2 象限掩码：14 列 × 8 字符行（28×16 子像素，宽高比 0.875，贴合母版 0.895）。
const COMPACT_COLS: usize = 14;
#[cfg(test)]
const COMPACT_SUB_COLS: usize = COMPACT_COLS * 2;
const COMPACT_ROWS: usize = 16;
const COMPACT_PIXEL_ART: [&str; COMPACT_ROWS] = [
    ".......####.................",
    "......######................",
    ".....###..###...............",
    "....###....###..............",
    "...###..##..###.............",
    "..###..#########............",
    ".###........................",
    "###########################.",
    ".###########################",
    "........................###.",
    "............#########..###..",
    ".............###..##..###...",
    "..............###....###....",
    "...............###..###.....",
    "................######......",
    ".................####.......",
];

fn splash_gradient_rgb(t_milli: u32) -> [u8; 3] {
    let clamped_t = t_milli.min(1000);
    for pair in SPLASH_GRADIENT_STOPS.windows(2) {
        if let &[(start_t, start_rgb), (end_t, end_rgb)] = pair {
            if clamped_t <= end_t {
                let span = i32::try_from(end_t.saturating_sub(start_t))
                    .unwrap_or(1)
                    .max(1);
                let offset = i32::try_from(clamped_t.saturating_sub(start_t))
                    .unwrap_or(0)
                    .clamp(0, span);
                let interp = |from: u8, to: u8| -> u8 {
                    let v = (i32::from(from) * (span - offset)
                        + i32::from(to) * offset
                        + span / 2)
                        / span;
                    u8::try_from(v.clamp(0, 255)).unwrap_or(0)
                };
                return [
                    interp(start_rgb[0], end_rgb[0]),
                    interp(start_rgb[1], end_rgb[1]),
                    interp(start_rgb[2], end_rgb[2]),
                ];
            }
        }
    }
    SPLASH_GRADIENT_STOPS
        .last()
        .map_or([86, 58, 174], |&(_, rgb)| rgb)
}

fn splash_gradient_indexed(t_milli: u32) -> u8 {
    let idx = usize::try_from((t_milli.min(1000) * 9 + 500) / 1000).unwrap_or(0);
    SPLASH_INDEXED_256
        .get(idx)
        .copied()
        .unwrap_or(SPLASH_INDEXED_256[0])
}

#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
fn splash_gradient_color(t_milli: u32, truecolor: bool) -> ratatui::style::Color {
    if truecolor {
        let rgb = splash_gradient_rgb(t_milli);
        ratatui::style::Color::Rgb(rgb[0], rgb[1], rgb[2])
    } else {
        ratatui::style::Color::Indexed(splash_gradient_indexed(t_milli))
    }
}

fn splash_gradient_t_milli(sx: usize, sy: usize, sub_cols: usize, rows: usize) -> u32 {
    let col_pos = u32::try_from(sx).unwrap_or(0);
    let row_pos = u32::try_from(sy).unwrap_or(0);
    let max_col = u32::try_from(sub_cols.saturating_sub(1)).unwrap_or(1).max(1);
    let max_row = u32::try_from(rows.saturating_sub(1)).unwrap_or(1).max(1);
    let raw = col_pos * 550 / max_col + row_pos * 450 / max_row;
    raw.saturating_sub(140).min(720) * 1000 / 720
}

fn splash_pixel_t_at(rows: &[&str], sx: usize, sy: usize, sub_cols: usize) -> Option<u32> {
    let byte = rows.get(sy)?.as_bytes().get(sx).copied()?;
    if byte == b'#' {
        Some(splash_gradient_t_milli(sx, sy, sub_cols, rows.len()))
    } else {
        None
    }
}

/// 全量 16 种硬边 2×2 象限字形表（位序：bit0=TL, bit1=TR, bit2=BL, bit3=BR）。
const QUADRANT_CELLS: [&str; 16] = [
    " ", "▘", "▝", "▀", "▖", "▌", "▞", "▛",
    "▗", "▚", "▐", "▜", "▄", "▙", "▟", "█",
];

/// 硬边 2×2 象限像素单元渲染（`[TL, TR, BL, BR]`，零 AA 灰雾）：
/// - 全空：` `（无样式，透出画布底色）
/// - 全亮（`0b1111`）：上下色差微小或 256 色同索引时合并为 `█` 消缝；否则 `▀` 指定 `fg`/`bg`
/// - 边缘格（1~3 子像素亮）：选对应象限字形，仅设纯色 `fg`、不写死 `bg`（空子像素透底）
#[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
fn splash_quadrant_pixel_span(cells: [Option<u32>; 4], truecolor: bool) -> Span<'static> {
    let mut mask = 0usize;
    let mut sum_t = 0u32;
    let mut count = 0u32;
    for (idx, cell) in cells.iter().enumerate() {
        if let Some(t_milli) = cell {
            mask |= 1usize << idx;
            sum_t += *t_milli;
            count += 1;
        }
    }
    if mask == 0 {
        return Span::raw(" ");
    }
    if let [Some(tl), Some(tr), Some(bl), Some(br)] = cells {
        let upper_t = u32::midpoint(tl, tr);
        let lower_t = u32::midpoint(bl, br);
        let merge_solid = if truecolor {
            let upper_rgb = splash_gradient_rgb(upper_t);
            let lower_rgb = splash_gradient_rgb(lower_t);
            let diff = u16::from(upper_rgb[0].abs_diff(lower_rgb[0]))
                + u16::from(upper_rgb[1].abs_diff(lower_rgb[1]))
                + u16::from(upper_rgb[2].abs_diff(lower_rgb[2]));
            diff <= SPLASH_SEAM_MERGE_MANHATTAN
        } else {
            splash_gradient_indexed(upper_t) == splash_gradient_indexed(lower_t)
        };
        if merge_solid {
            let mid_t = u32::midpoint(upper_t, lower_t);
            return Span::styled(
                "█",
                Style::default().fg(splash_gradient_color(mid_t, truecolor)),
            );
        }
        return Span::styled(
            "▀",
            Style::default()
                .fg(splash_gradient_color(upper_t, truecolor))
                .bg(splash_gradient_color(lower_t, truecolor)),
        );
    }
    let avg_t = sum_t / count.max(1);
    let glyph = QUADRANT_CELLS.get(mask).copied().unwrap_or(" ");
    Span::styled(
        glyph,
        Style::default().fg(splash_gradient_color(avg_t, truecolor)),
    )
}

/// 品牌标字符栅格档位：尺寸阶梯随可用高度自适应（富余 Rich / 紧凑 Compact / 更矮隐藏）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SplashTier {
    Rich,
    Compact,
}

impl SplashTier {
    fn cols(self) -> usize {
        match self {
            SplashTier::Rich => RICH_COLS,
            SplashTier::Compact => COMPACT_COLS,
        }
    }

    fn rows(self) -> usize {
        match self {
            SplashTier::Rich => RICH_ROWS,
            SplashTier::Compact => COMPACT_ROWS,
        }
    }

    fn grid(self) -> &'static [&'static str] {
        match self {
            SplashTier::Rich => &RICH_PIXEL_ART,
            SplashTier::Compact => &COMPACT_PIXEL_ART,
        }
    }
}

fn permission_mode_short_label(mode: PermissionMode) -> (&'static str, Style) {
    match mode {
        PermissionMode::ReadOnly => ("只读", Style::default().fg(theme::WARN)),
        PermissionMode::WorkspaceWrite => ("工作区写入", Style::default().fg(theme::INK_SOFT)),
        PermissionMode::FullAccess => ("完全访问", Style::default().fg(theme::DANGER)),
    }
}

/// 彩色 init 头部品牌画（不限宽度版本，供单测调用）。
#[cfg(test)]
fn pony_banner_lines(state: &TuiState, tier: SplashTier) -> Vec<Line<'static>> {
    pony_banner_lines_within(state, tier, usize::MAX)
}

/// 彩色 init 头部品牌画：紧凑硬边 2×2 象限像素徽标 + 右侧 4 行品牌控制台信息列。
/// 使用全量 16 种象限字形（零半透明 AA 灰边），右侧按 `max_width` 优雅截断模型名与工作区路径。
fn pony_banner_lines_within(
    state: &TuiState,
    tier: SplashTier,
    max_width: usize,
) -> Vec<Line<'static>> {
    let cols = tier.cols();
    let sub_cols = cols * 2;
    let rows = tier.rows();
    let grid = tier.grid();
    let line_count = rows / 2;
    let truecolor = splash_truecolor_enabled();

    // 右侧信息列可用宽度预算（左侧 1 空格 + logo 列 + 3 列间隔）。
    let prefix_w = 1 + cols + 3;
    let info_budget = if max_width == usize::MAX {
        48
    } else {
        max_width.saturating_sub(prefix_w)
    };

    let version_tag = format!(" · v{}", env!("CARGO_PKG_VERSION"));
    let provider_tag = if state.current_provider_id.trim().is_empty() {
        String::new()
    } else {
        format!(" ({})", state.current_provider_id)
    };
    let model_label = "模型 · ";
    let model_budget = info_budget.saturating_sub(str_width(model_label));
    let provider_w = str_width(&provider_tag);
    let display_model = state.resolve_model_display_label(&state.model);
    let (model_text, provider_text) = if model_budget > provider_w + 4 {
        (
            ellipsize_width(&display_model, model_budget - provider_w),
            provider_tag,
        )
    } else {
        (ellipsize_width(&display_model, model_budget), String::new())
    };

    let (perm_text, perm_style) = permission_mode_short_label(state.permission_mode);
    let ws_short = workspace_header_label_with_home(&state.workspace, state.home_dir.as_deref());
    let mode_prefix = "模式 · ";
    let sep = "  ·  ";
    let ws_budget = info_budget.saturating_sub(
        str_width(mode_prefix) + str_width(perm_text) + str_width(sep),
    );
    let ws_shown = ellipsize_width(&ws_short, ws_budget);

    let mut mode_spans = vec![
        Span::styled(mode_prefix, Style::default().fg(theme::MUTED)),
        Span::styled(perm_text, perm_style),
    ];
    if !ws_shown.is_empty() && ws_budget >= 4 {
        mode_spans.push(Span::styled(sep, Style::default().fg(theme::GHOST)));
        mode_spans.push(Span::styled(ws_shown, Style::default().fg(theme::MUTED)));
    }

    let mut title_spans = vec![
        Span::styled(
            "Pony",
            Style::default()
                .fg(theme::TERRACOTTA_BRIGHT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            " Agent",
            Style::default()
                .fg(theme::INK)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if info_budget >= str_width("Pony Agent") + str_width(&version_tag) {
        title_spans.push(Span::styled(version_tag, Style::default().fg(theme::FAINT)));
    }

    let info = [
        Line::from(title_spans),
        Line::from(Span::styled(
            ellipsize_width("终端里的自主智能体", info_budget),
            Style::default().fg(theme::MUTED),
        )),
        Line::from(vec![
            Span::styled(model_label, Style::default().fg(theme::MUTED)),
            Span::styled(
                model_text,
                Style::default().fg(theme::INK).add_modifier(Modifier::BOLD),
            ),
            Span::styled(provider_text, Style::default().fg(theme::GHOST)),
        ]),
        Line::from(mode_spans),
    ];

    let mut out: Vec<Line<'static>> = Vec::new();
    // 信息列垂直居中于品牌画的字符行（4 行信息；Rich 9 行与 Compact 8 行均为 info_top=2）。
    let info_top = line_count.saturating_sub(info.len()) / 2;
    for line in 0..line_count {
        let (top_y, bottom_y) = (line * 2, line * 2 + 1);
        let mut spans: Vec<Span<'static>> = vec![Span::raw(" ")];
        for x in 0..cols {
            let sx = x * 2;
            let quad = [
                splash_pixel_t_at(grid, sx, top_y, sub_cols),
                splash_pixel_t_at(grid, sx + 1, top_y, sub_cols),
                splash_pixel_t_at(grid, sx, bottom_y, sub_cols),
                splash_pixel_t_at(grid, sx + 1, bottom_y, sub_cols),
            ];
            spans.push(splash_quadrant_pixel_span(quad, truecolor));
        }
        if info_budget >= 18 {
            if let Some(info_line) = line.checked_sub(info_top).and_then(|i| info.get(i)) {
                spans.push(Span::raw("   "));
                spans.extend(info_line.spans.clone());
            }
        }
        out.push(Line::from(spans));
    }
    out
}

/// 空态品牌画选档（`None` = 终端太矮，隐藏品牌画）：
/// 高度阶梯 → 宽度降档，全终端统一走紧凑硬边像素徽标。
///
/// 尺寸阶梯（`avail` 已把底部呼吸行加回）：
///   富余 ≥ 26 行 → Rich（16 列 × 9 字符行，32×18 硬边象限子像素）
///   紧凑 ≥ 22 行 → Compact（14 列 × 8 字符行，28×16 硬边象限子像素）
///   更矮 → 隐藏品牌画，只留紧凑标题 + 工作台引导。
#[expect(clippy::items_after_statements, reason = "局部常量/辅助项紧邻使用点定义以保持上下文集中")]
#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
pub fn splash_banner(
    state: &TuiState,
    width: usize,
    chat_h: u16,
) -> Option<Vec<Line<'static>>> {
    let avail = chat_h as usize + CHAT_BOTTOM_GAP as usize;
    const SPLASH_RICH_MIN_LINES: usize = 26;
    const SPLASH_COMPACT_MIN_LINES: usize = 22;
    if avail < SPLASH_COMPACT_MIN_LINES {
        return None;
    }
    let mut tier = if avail >= SPLASH_RICH_MIN_LINES {
        SplashTier::Rich
    } else {
        SplashTier::Compact
    };
    let fits = |lines: &[Line<'static>]| lines.iter().all(|line| line.width() <= width);
    if tier == SplashTier::Rich
        && (width < SplashTier::Rich.cols() + 28
            || !fits(&pony_banner_lines_within(state, tier, width)))
    {
        tier = SplashTier::Compact;
    }
    Some(pony_banner_lines_within(state, tier, width))
}

/// 空态初始页「最近会话」默认最大展示条数。
pub const SPLASH_RECENT_LIMIT: usize = 5;

/// 空态「最近会话」区在上方列表之外固定占用的行数（呼吸空行 + 标题行），
/// 供可见条数预算与渲染口径共用，避免渲染加行后预算失配。
const SPLASH_RECENT_SECTION_RESERVED_ROWS: usize = 3;

/// 挑选空态页「最近会话」预览条目（最多 `limit` 条）：
/// 过滤已归档、当前会话，以及子智能体/队友子会话，严格按 `session_list` 最新顺序取前 `limit` 条。
///
/// 子会话过滤与 `/resume` 的 C2 可见性同一口径（[`is_main_session_id`]）：初始化页只应
/// 展示用户自己的主会话，`subagent-*` / `team-*` / `teammate-*` 一律不出现。
pub fn splash_recent_sessions(state: &TuiState, limit: usize) -> Vec<&SessionItem> {
    if limit == 0 || state.session_list.is_empty() {
        return Vec::new();
    }
    state
        .session_list
        .iter()
        .filter(|item| {
            !item.archived && item.id != state.session_id && is_main_session_id(&item.id)
        })
        .take(limit)
        .collect()
}

/// 空态「最近会话」当前可导航的条数（优先服从最近一帧实际可见条数，未渲染前退回上限）。
pub fn splash_recent_nav_count(state: &TuiState) -> usize {
    let cap = if state.splash_recent_visible_count > 0 {
        state.splash_recent_visible_count.min(SPLASH_RECENT_LIMIT)
    } else {
        SPLASH_RECENT_LIMIT
    };
    splash_recent_sessions(state, cap).len()
}

/// 在空态「最近会话」列表中上下移动选中项（`delta < 0` 向上、`delta > 0` 向下）。
/// 返回 `true` 表示本次按键被列表消费；无可选项时清空选中并返回 `false`。
pub fn move_splash_recent_selection(state: &mut TuiState, delta: isize) -> bool {
    let count = splash_recent_nav_count(state);
    if count == 0 {
        state.splash_recent_selected = None;
        return false;
    }
    let next = match (state.splash_recent_selected, delta.cmp(&0)) {
        (None, std::cmp::Ordering::Less) => count - 1,
        (None, std::cmp::Ordering::Greater | std::cmp::Ordering::Equal) => 0,
        (Some(idx), std::cmp::Ordering::Greater) => (idx + 1).min(count - 1),
        (Some(idx), std::cmp::Ordering::Less) => idx.saturating_sub(1),
        (Some(idx), std::cmp::Ordering::Equal) => idx.min(count - 1),
    };
    state.splash_recent_selected = Some(next);
    true
}

/// 读取空态「最近会话」当前高亮条目对应的 `session_id`（仅在空态 + 空输入 + 已选中时返回）。
pub fn selected_splash_recent_session_id(state: &TuiState) -> Option<String> {
    if !state.messages.is_empty() || !state.input_buffer.is_empty() {
        return None;
    }
    let idx = state.splash_recent_selected?;
    let cap = if state.splash_recent_visible_count > 0 {
        state.splash_recent_visible_count.min(SPLASH_RECENT_LIMIT)
    } else {
        SPLASH_RECENT_LIMIT
    };
    let recent = splash_recent_sessions(state, cap);
    recent.get(idx).map(|item| item.id.clone())
}

/// 单条空态最近会话的所属工作区标签（优先 `workspace_label`，空白回落 `workspace_id`）。
fn splash_session_workspace_label(item: &SessionItem) -> Option<&str> {
    item.workspace_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            item.workspace_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
}

/// 空态「最近会话」单行的选中态（避免函数签名出现裸 `bool` 触发 clippy 棘轮门）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum RecentRowSelection {
    Normal,
    Selected,
}

/// 渲染单条空态「最近会话」行：左侧纯会话摘要，右侧 `<workspace> · <updated_at>` 右对齐。
/// 宽度不足时优先保底摘要（≥20 列）并截断或隐去 workspace，避免长工作区名挤占摘要。
fn splash_recent_row_line(
    item: &SessionItem,
    row_budget: usize,
    selection: RecentRowSelection,
) -> Line<'static> {
    const MIN_TITLE_WIDTH: usize = 20;
    const MAX_WS_WIDTH: usize = 20;
    const MIN_WS_WIDTH: usize = 4;
    const META_SEP: &str = " · ";
    const META_SEP_W: usize = 3;

    let time_text = ellipsize_width(&item.updated_at, row_budget.saturating_sub(2));
    let time_w = str_width(&time_text);

    let ws_cap = (row_budget / 4).min(MAX_WS_WIDTH);
    let ws_avail = row_budget.saturating_sub(MIN_TITLE_WIDTH + 2 + META_SEP_W + time_w);
    let ws_budget = ws_avail.min(ws_cap);
    let ws_text = splash_session_workspace_label(item)
        .filter(|_| ws_budget >= MIN_WS_WIDTH)
        .map(|ws| ellipsize_width(ws, ws_budget))
        .filter(|ws| !ws.is_empty());

    let (min_gap, right_w) = match &ws_text {
        Some(ws) => (2, str_width(ws) + META_SEP_W + time_w),
        None => (1, time_w),
    };
    let title_budget = row_budget.saturating_sub(right_w + min_gap);
    let title_text = ellipsize_width(&item.title, title_budget);
    let used = str_width(&title_text) + right_w;
    let gap = row_budget.saturating_sub(used).max(min_gap);

    let (ptr, ptr_style, title_style, gap_style, ws_style, sep_style, time_style) = match selection {
        RecentRowSelection::Selected => (
            "▸ ",
            Style::default()
                .fg(theme::ACCENT)
                .bg(theme::SURFACE_SEL)
                .add_modifier(Modifier::BOLD),
            Style::default()
                .fg(theme::INK)
                .bg(theme::SURFACE_SEL)
                .add_modifier(Modifier::BOLD),
            Style::default().bg(theme::SURFACE_SEL),
            Style::default().fg(theme::INK_SOFT).bg(theme::SURFACE_SEL),
            Style::default().fg(theme::MUTED).bg(theme::SURFACE_SEL),
            Style::default().fg(theme::MUTED).bg(theme::SURFACE_SEL),
        ),
        RecentRowSelection::Normal => (
            "› ",
            Style::default().fg(theme::ACCENT_DIM),
            ink_soft(),
            Style::default(),
            muted(),
            faint(),
            faint(),
        ),
    };

    let mut spans = vec![
        Span::raw("  "),
        Span::styled(ptr, ptr_style),
        Span::styled(title_text, title_style),
        Span::styled(" ".repeat(gap), gap_style),
    ];
    if let Some(ws) = ws_text {
        spans.push(Span::styled(ws, ws_style));
        spans.push(Span::styled(META_SEP, sep_style));
    }
    spans.push(Span::styled(time_text, time_style));
    Line::from(spans)
}

/// 空态工作台引导区：发丝分隔线 + 宽屏双栏（精选命令 + 常用快捷键）/ 窄屏单栏 + 可选最近会话预览。
pub fn splash_workbench_lines(
    state: &TuiState,
    width: usize,
    recent_limit: usize,
) -> Vec<Line<'static>> {
    let section_w = width.saturating_sub(4).min(82);
    let mut lines: Vec<Line<'static>> = Vec::new();

    if section_w >= 16 {
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled("─".repeat(section_w), Style::default().fg(theme::HAIRLINE)),
        ]));
        lines.push(blank());
    }

    if width >= SPLASH_TWO_COL_MIN_WIDTH {
        // 宽屏双栏：左栏「快速开始」（42 列） + 4 列呼吸 + 右栏「常用快捷键」
        let left_col_w = 42usize;
        let right_col_w = section_w.saturating_sub(left_col_w + 4);
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                pad_display("快速开始", left_col_w),
                Style::default()
                    .fg(theme::INK_SOFT)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("    "),
            Span::styled(
                ellipsize_width("常用快捷键", right_col_w),
                Style::default()
                    .fg(theme::INK_SOFT)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));

        let row_count = SPLASH_CURATED_COMMANDS.len().max(SPLASH_SHORTCUTS.len());
        for idx in 0..row_count {
            let mut spans: Vec<Span<'static>> = vec![Span::raw("  ")];
            if let Some((cmd, desc)) = SPLASH_CURATED_COMMANDS.get(idx) {
                let cmd_col = pad_display(cmd, 11);
                let desc_budget = left_col_w.saturating_sub(11);
                let desc_col = pad_display(&ellipsize_width(desc, desc_budget), desc_budget);
                spans.push(Span::styled(cmd_col, Style::default().fg(theme::ACCENT)));
                spans.push(Span::styled(desc_col, muted()));
            } else {
                spans.push(Span::raw(" ".repeat(left_col_w)));
            }

            if let Some((key, desc)) = SPLASH_SHORTCUTS.get(idx) {
                spans.push(Span::raw("    "));
                let key_col = pad_display(key, 9);
                let desc_budget = right_col_w.saturating_sub(9);
                let desc_text = ellipsize_width(desc, desc_budget);
                spans.push(Span::styled(key_col, Style::default().fg(theme::INK)));
                spans.push(Span::styled(desc_text, muted()));
            }
            lines.push(Line::from(spans));
        }
    } else {
        // 窄屏单栏：紧凑命令列表，避免折行错位。
        lines.push(Line::from(Span::styled(
            "  快速开始",
            Style::default()
                .fg(theme::INK_SOFT)
                .add_modifier(Modifier::BOLD),
        )));
        let desc_budget = width.saturating_sub(2 + 11);
        for (cmd, desc) in SPLASH_CURATED_COMMANDS {
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(pad_display(cmd, 11), Style::default().fg(theme::ACCENT)),
                Span::styled(ellipsize_width(desc, desc_budget), muted()),
            ]));
        }
    }

    // 最近会话预览（仅当有本地历史会话且宽高允许时展示，最多 `recent_limit` 条）。
    let row_budget = section_w.saturating_sub(2);
    if recent_limit > 0 && row_budget >= 8 {
        let recent = splash_recent_sessions(state, recent_limit);
        if !recent.is_empty() {
            // 与上方「快速开始 / 常用快捷键」拉开呼吸间距，避免两块内容糊在一起。
            lines.push(blank());
            lines.push(blank());
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    "最近会话",
                    Style::default()
                        .fg(theme::INK_SOFT)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("  ·  ↑↓ 选择 · Enter 加载", faint()),
            ]));
            for (idx, item) in recent.iter().enumerate() {
                let selection = if state.splash_recent_selected == Some(idx) {
                    RecentRowSelection::Selected
                } else {
                    RecentRowSelection::Normal
                };
                lines.push(splash_recent_row_line(item, row_budget, selection));
            }
        }
    }

    lines.push(blank());
    lines.push(Line::from(Span::styled("  键入 / 查看全部命令", faint())));
    lines
}

/// 组装空态初始化页正文行（居中留白后返回）。
/// 独立出 `render::ui` 以保持渲染入口紧凑。
pub fn build_empty_state_lines(
    state: &TuiState,
    width: usize,
    chat_h: u16,
    matching_commands_len: usize,
) -> Vec<Line<'static>> {
    let mut splash: Vec<Line<'static>> = Vec::new();
    if let Some(banner_lines) = splash_banner(state, width, chat_h) {
        splash.push(blank());
        splash.extend(banner_lines);
        splash.push(blank());
    } else {
        splash.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(
                "Pony",
                Style::default()
                    .fg(theme::TERRACOTTA_BRIGHT)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                " Agent",
                Style::default()
                    .fg(theme::INK)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("  ·  终端里的自主智能体", Style::default().fg(theme::MUTED)),
        ]));
        splash.push(blank());
    }
    if matching_commands_len == 0 {
        let base_without_recent = splash_workbench_lines(state, width, 0);
        let available = usize::from(chat_h).saturating_sub(splash.len() + base_without_recent.len());
        let recent_limit = if available > SPLASH_RECENT_SECTION_RESERVED_ROWS {
            (available - SPLASH_RECENT_SECTION_RESERVED_ROWS).min(SPLASH_RECENT_LIMIT)
        } else {
            0
        };
        let workbench = if recent_limit > 0 {
            splash_workbench_lines(state, width, recent_limit)
        } else {
            base_without_recent
        };
        splash.extend(workbench);
    }
    let top_pad = (usize::from(chat_h)).saturating_sub(splash.len()) / 3;
    let mut body_lines: Vec<Line<'static>> = Vec::new();
    for _ in 0..top_pad {
        body_lines.push(blank());
    }
    for line in splash {
        push_wrapped(&mut body_lines, line, width);
    }
    body_lines
}


/// 计算当前空态视口下实际展示的「最近会话」条数（与 `build_empty_state_lines` 口径同源）。
pub(crate) fn splash_recent_visible_count_for_viewport(
    state: &TuiState,
    width: usize,
    chat_h: u16,
    matching_commands_len: usize,
) -> usize {
    if !state.messages.is_empty() || matching_commands_len > 0 {
        return 0;
    }
    let section_w = width.saturating_sub(4).min(82);
    if section_w.saturating_sub(2) < 8 {
        return 0;
    }
    let banner_rows = match splash_banner(state, width, chat_h) {
        Some(banner_lines) => banner_lines.len() + 2,
        None => 2,
    };
    let base_rows = splash_workbench_lines(state, width, 0).len();
    let available = usize::from(chat_h).saturating_sub(banner_rows + base_rows);
    let recent_limit = if available > SPLASH_RECENT_SECTION_RESERVED_ROWS {
        (available - SPLASH_RECENT_SECTION_RESERVED_ROWS).min(SPLASH_RECENT_LIMIT)
    } else {
        0
    };
    splash_recent_sessions(state, recent_limit).len()
}

pub fn ascii_logo() -> Vec<Line<'static>> {
    // 保留独立可测的引导块接口（兼容既有调用方）；空态渲染主路径见 `splash_workbench_lines`。
    let mut lines = vec![
        Line::from(Span::styled("  描述一个任务开始，或输入命令：", ink_soft())),
        blank(),
    ];
    for (cmd, desc) in SPLASH_CURATED_COMMANDS.iter().take(4) {
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(pad_display(cmd, 11), Style::default().fg(theme::ACCENT)),
            Span::styled((*desc).to_string(), muted()),
        ]));
    }
    lines.push(blank());
    lines.push(Line::from(Span::styled("  键入 / 查看全部命令", faint())));
    lines
}

#[cfg(test)]
#[path = "tests/splash_gradient_tests.rs"]
mod splash_gradient_tests;
