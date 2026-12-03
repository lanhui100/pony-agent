//! 初始化页品牌标与空态工作台（原 `tui.rs` 内联实现，机械外移）。
//! 四件事：轮廓与配色数据（`splash_coverage.rs` 生成物：覆盖率表 + 母版真色表）、
//! 锐化覆盖率抗锯齿、终端图形协议判定（纯环境判定，**不触碰 stdin**）、
//! 空态双栏引导与最近会话预览。全部无状态、可独立单测。

use super::*;

#[path = "splash_coverage.rs"]
mod splash_coverage;

/// 画布底色（必须等于 `theme::CANVAS`；既是 AA 合成的底色，也是位图底色）。
const SPLASH_CANVAS_RGB: [u8; 3] = [18, 16, 14];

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
    ("Ctrl+O", "展开/折叠思考过程"),
    ("Esc", "中断当前运行"),
];

/// 宽屏双栏引导的最小内容宽度（列）。
const SPLASH_TWO_COL_MIN_WIDTH: usize = 76;

/// 真彩门禁：`COLORTERM` 含 `truecolor` / `24bit` 才启用 alpha 抗锯齿（纯函数、零 I/O）。
fn colorterm_supports_truecolor(raw: Option<&str>) -> bool {
    raw.map(|value| {
        let value = value.to_ascii_lowercase();
        value.contains("truecolor") || value.contains("24bit")
    })
    .unwrap_or(false)
}

/// 读取进程 `COLORTERM` 判定 AA 是否可用（只读环境变量，不触碰 stdio）。
fn splash_truecolor_enabled() -> bool {
    colorterm_supports_truecolor(std::env::var("COLORTERM").ok().as_deref())
}

/// 覆盖率 → 绘制色：真彩把母版真色 `ink` 按 `cov` 经收紧的 smoothstep 锐化后向画布色混合
/// （≤12% 低覆盖率灰雾归画布、≥88% 实心区保满色，让深色底上的折带轮廓与内部镂空更利落）；
/// 非真彩退化为硬阈值（≥50% 才上色），保证不劣于旧版。
fn splash_composite_color(ink: [u8; 3], cov: u8, truecolor: bool) -> [u8; 3] {
    if !truecolor {
        return if cov >= 128 { ink } else { SPLASH_CANVAS_RGB };
    }
    let a = f32::from(cov) / 255.0;
    let t = ((a - 0.12) / 0.76).clamp(0.0, 1.0);
    let eff = t * t * (3.0 - 2.0 * t);
    let mix = |c: u8, base: u8| -> u8 {
        (f32::from(base) + (f32::from(c) - f32::from(base)) * eff).round() as u8
    };
    [
        mix(ink[0], SPLASH_CANVAS_RGB[0]),
        mix(ink[1], SPLASH_CANVAS_RGB[1]),
        mix(ink[2], SPLASH_CANVAS_RGB[2]),
    ]
}

/// 2×2 象限块字形表（位序：bit0=左上, bit1=右上, bit2=左下, bit3=右下）。
/// 取 0..8 八种互补去重后的划分，全部位于 Unicode 1.0–3.2 Block Elements（U+2580..U+259F），
/// 在 herdr、PowerShell SSH（Windows Terminal / conhost）及主流等宽字体下均原生支持。
const QUADRANT_GLYPHS: [&str; 8] = [" ", "▘", "▝", "▀", "▖", "▌", "▞", "▛"];

/// 将单个终端字符格内的 2×2 子像素 `[TL, TR, BL, BR]` 求解为最小 RGB 平方误差的象限块 Span。
fn splash_quadrant_span(cells: [[u8; 3]; 4]) -> Span<'static> {
    if cells.iter().all(|&rgb| rgb == SPLASH_CANVAS_RGB) {
        return Span::raw(" ");
    }
    let avg = |mask: usize, want: bool| -> [u8; 3] {
        let mut sum = [0u32; 3];
        let mut count = 0u32;
        for (i, rgb) in cells.iter().enumerate() {
            if (((mask >> i) & 1) == 1) == want {
                sum[0] += u32::from(rgb[0]);
                sum[1] += u32::from(rgb[1]);
                sum[2] += u32::from(rgb[2]);
                count += 1;
            }
        }
        if count == 0 {
            return SPLASH_CANVAS_RGB;
        }
        [
            u8::try_from((sum[0] + count / 2) / count).unwrap_or(0),
            u8::try_from((sum[1] + count / 2) / count).unwrap_or(0),
            u8::try_from((sum[2] + count / 2) / count).unwrap_or(0),
        ]
    };

    let mut best_err = u64::MAX;
    let mut best_mask = 0usize;
    let mut best_fore = SPLASH_CANVAS_RGB;
    let mut best_back = SPLASH_CANVAS_RGB;

    for mask in 0..QUADRANT_GLYPHS.len() {
        let fore = if mask == 0 {
            avg(0, false)
        } else {
            avg(mask, true)
        };
        let back = avg(mask, false);
        let mut err = 0u64;
        for (i, rgb) in cells.iter().enumerate() {
            let target = if ((mask >> i) & 1) == 1 { fore } else { back };
            for ch in 0..3 {
                let diff = u64::from(rgb[ch].abs_diff(target[ch]));
                err += diff * diff;
            }
        }
        if err < best_err {
            best_err = err;
            best_mask = mask;
            best_fore = fore;
            best_back = back;
        }
    }

    if best_mask == 0 {
        if best_back == SPLASH_CANVAS_RGB {
            Span::raw(" ")
        } else {
            Span::styled(
                " ",
                Style::default().bg(ratatui::style::Color::Rgb(
                    best_back[0], best_back[1], best_back[2],
                )),
            )
        }
    } else {
        Span::styled(
            QUADRANT_GLYPHS[best_mask],
            Style::default()
                .fg(ratatui::style::Color::Rgb(
                    best_fore[0], best_fore[1], best_fore[2],
                ))
                .bg(ratatui::style::Color::Rgb(
                    best_back[0], best_back[1], best_back[2],
                )),
        )
    }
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
            SplashTier::Rich => splash_coverage::RICH_COLS,
            SplashTier::Compact => splash_coverage::COMPACT_COLS,
        }
    }
    fn sub_cols(self) -> usize {
        match self {
            SplashTier::Rich => splash_coverage::RICH_SUB_COLS,
            SplashTier::Compact => splash_coverage::COMPACT_SUB_COLS,
        }
    }
    fn rows(self) -> usize {
        match self {
            SplashTier::Rich => splash_coverage::RICH_ROWS,
            SplashTier::Compact => splash_coverage::COMPACT_ROWS,
        }
    }
    fn coverage(self) -> &'static [u8] {
        match self {
            SplashTier::Rich => &splash_coverage::RICH_COVERAGE,
            SplashTier::Compact => &splash_coverage::COMPACT_COVERAGE,
        }
    }
    /// 每个子像素的母版真色（RGB 三连字节，行优先，与 `coverage()` 同序）。
    fn master_rgb(self) -> &'static [u8] {
        match self {
            SplashTier::Rich => &splash_coverage::RICH_RGB,
            SplashTier::Compact => &splash_coverage::COMPACT_RGB,
        }
    }
}

/// 图形协议品牌标的字符占位（与 Rich 档字符画同尺寸：RICH_COLS 列 × RICH_ROWS/2 行）。
pub const SPLASH_IMAGE_COLS: u16 = splash_coverage::RICH_COLS as u16;
pub const SPLASH_IMAGE_ROWS: u16 = (splash_coverage::RICH_ROWS / 2) as u16;
/// 品牌标高分辨率直出位图（由 `scripts/generate-splash-logo.py` 生成，画布底色不透明，
/// 用以完整覆盖其下方的字符画占位）。
pub const SPLASH_LOGO_PNG: &[u8] = include_bytes!("../../assets/splash-logo.png");

/// 初始化页品牌标的位图路径：sixel / kitty / iTerm2 / halfblocks 四种协议都走同一张位图。
/// halfblocks 是纯 Rust 的 24bit 前后景半块渲染，与 kitty/sixel 共享同一像素源，
/// 因此在没有图形协议的普通终端里也能拿到母版真色观感（ADR 0098）。
pub fn init_splash_image() -> Option<SplashImage> {
    let mut picker = splash_picker()?;
    // 透明像素按画布底色合成，位图矩形与周围 Canvas 无缝衔接。
    picker.set_background_color(image::Rgba([
        SPLASH_CANVAS_RGB[0],
        SPLASH_CANVAS_RGB[1],
        SPLASH_CANVAS_RGB[2],
        255,
    ]));
    let image = image::load_from_memory(SPLASH_LOGO_PNG).ok()?;
    Some(SplashImage {
        protocol: picker.new_resize_protocol(image),
        picker,
        cols: SPLASH_IMAGE_COLS,
        rows: SPLASH_IMAGE_ROWS,
    })
}

/// 启动期图形协议判定的输入快照：只含环境变量与终端拓扑，**不触碰 stdin**。
///
/// 缺陷背景：`ratatui-image` 的 stdio 能力查询会另起线程对 stdin 做
/// 阻塞 `read`（1s 超时后线程不回收、继续吃后续按键），并自行调用 `disable_raw_mode()`
/// 把上层刚建立的 raw mode 关掉。结果是「启动期敲的字被吞」+「事件循环被降级到行缓冲」。
/// 品牌标是装饰性内容，不值得拿输入可靠性去换，因此这里改为纯环境判定（零 I/O）；
/// 回归守卫见 `splash_gradient_tests::splash_probe_never_reads_stdin`。
#[derive(Debug, Default, Clone)]
pub struct SplashEnv {
    pub term: Option<String>,
    pub term_program: Option<String>,
    pub lc_terminal: Option<String>,
    pub kitty_window_id: Option<String>,
    /// 命中的复用器 / pty 代理层环境变量名（见 [`terminal_multiplexer`]）。
    pub multiplexer: Option<String>,
}

impl SplashEnv {
    /// 读取真实进程环境（纯读取，无 I/O 副作用、不会消费任何输入）。
    pub fn from_process() -> Self {
        fn get(key: &str) -> Option<String> {
            std::env::var(key)
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        }
        Self {
            term: get("TERM"),
            term_program: get("TERM_PROGRAM"),
            lc_terminal: get("LC_TERMINAL"),
            kitty_window_id: get("KITTY_WINDOW_ID"),
            multiplexer: terminal_multiplexer(),
        }
    }
}

/// **唯一决策点**：启动期品牌标走哪种图形协议；`None` ⇒ 回退自绘字符画（fail-closed）。
///
/// 判定顺序即风险排序：kitty 的 APC 序列在不支持的终端上会被静默忽略（最坏情况只是
/// 保留下方字符画），而 sixel 一旦误判会往屏幕喷像素乱码，因此 kitty 优先命中、
/// sixel 只认明确声明支持的终端。
pub fn splash_protocol_for_env(env: &SplashEnv) -> Option<ProtocolType> {
    // 复用器 / pty 代理层的图形直通依赖额外开关（如 tmux 的 allow-passthrough）且探测易误判；
    // 用户可用 PONY_TUI_SPLASH_IMAGE_PROTOCOL=kitty|sixel|iterm2 显式强制开启。
    if env.multiplexer.is_some() {
        return None;
    }
    let lower = |value: &Option<String>| value.as_deref().unwrap_or_default().to_ascii_lowercase();
    let term = lower(&env.term);
    let term_program = lower(&env.term_program);
    let lc_terminal = lower(&env.lc_terminal);

    let kitty = env.kitty_window_id.is_some()
        || term.contains("kitty")
        // Ghostty 与 WezTerm 均实现 kitty 图形协议（不兼容时 APC 被忽略，风险可控）。
        || term_program.contains("ghostty")
        || term_program.contains("wezterm");
    if kitty {
        return Some(ProtocolType::Kitty);
    }
    if term_program.contains("iterm") || lc_terminal.contains("iterm") {
        return Some(ProtocolType::Iterm2);
    }
    let sixel = term.contains("sixel")
        || ["foot", "contour", "mlterm", "yaft", "mintty"]
            .iter()
            .any(|name| term.contains(name));
    if sixel {
        return Some(ProtocolType::Sixel);
    }
    None
}

/// `PONY_TUI_SPLASH_IMAGE_PROTOCOL` 的纯映射（零 I/O，可独立单测）：
/// `Some(Some(protocol))` 强制协议；`Some(None)` 关闭位图路径；`None` 回落环境判定。
/// 注意 `halfblocks` 是**强制半块位图协议**（母版真色渲染），不是关闭位图。
fn splash_protocol_override(raw: Option<&str>) -> Option<Option<ProtocolType>> {
    match raw {
        Some("off") => Some(None),
        Some("halfblocks") => Some(Some(ProtocolType::Halfblocks)),
        Some("kitty") => Some(Some(ProtocolType::Kitty)),
        Some("sixel") => Some(Some(ProtocolType::Sixel)),
        Some("iterm2") => Some(Some(ProtocolType::Iterm2)),
        _ => None,
    }
}

fn splash_picker() -> Option<Picker> {
    // auto（默认）走上面的无 I/O 环境判定；其余见 `splash_protocol_override`。
    let override_protocol =
        splash_protocol_override(std::env::var("PONY_TUI_SPLASH_IMAGE_PROTOCOL").ok().as_deref());
    let protocol = match override_protocol {
        Some(protocol) => protocol?,
        None => splash_protocol_for_env(&SplashEnv::from_process())?,
    };
    Some(splash_picker_for_protocol(protocol))
}

/// 由协议 + 字符格像素尺寸构造 picker：不查询终端，拿不到回包也不会吞输入。
fn splash_picker_for_protocol(protocol: ProtocolType) -> Picker {
    let mut picker = Picker::from_fontsize(splash_font_px_for_protocol(protocol));
    picker.set_protocol_type(protocol);
    picker
}

/// 协议感知的字符格默认像素尺寸：
/// Kitty / iTerm2 多运行在 Retina / HiDPI 屏，当终端不上报 `TIOCGWINSZ` 像素时，
/// 回落 `(16, 32)` 避免图片被预压缩到 1x 再由终端拉大发糊；Sixel / Halfblocks 保持 `(8, 16)`。
fn default_font_px_for_protocol(protocol: ProtocolType) -> (u16, u16) {
    match protocol {
        ProtocolType::Kitty | ProtocolType::Iterm2 => (16, 32),
        ProtocolType::Sixel | ProtocolType::Halfblocks => (8, 16),
    }
}

/// 字符格像素尺寸：env 覆盖 > `TIOCGWINSZ` 像素字段 > 协议感知默认值。
fn splash_font_px_for_protocol(protocol: ProtocolType) -> (u16, u16) {
    let from_env = std::env::var("PONY_TUI_SPLASH_FONT_PX").ok().and_then(|raw| {
        let (width, height) = raw.split_once('x')?;
        Some((width.trim().parse().ok()?, height.trim().parse().ok()?))
    });
    from_env
        .or_else(tty_cell_pixel_size)
        .unwrap_or_else(|| default_font_px_for_protocol(protocol))
}

/// 从终端窗口尺寸反推字符格像素大小（纯 ioctl，不读输入）。
/// 多数终端不上报 `ws_xpixel/ws_ypixel`，此时返回 `None` 由调用方回落默认值。
#[cfg(unix)]
fn tty_cell_pixel_size() -> Option<(u16, u16)> {
    use std::os::unix::io::AsRawFd;
    let stdout = std::io::stdout();
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::ioctl(stdout.as_raw_fd(), libc::TIOCGWINSZ, &mut size) };
    if rc != 0 {
        return None;
    }
    if size.ws_xpixel == 0 || size.ws_ypixel == 0 || size.ws_col == 0 || size.ws_row == 0 {
        return None;
    }
    let cell = (size.ws_xpixel / size.ws_col, size.ws_ypixel / size.ws_row);
    (cell.0 > 0 && cell.1 > 0).then_some(cell)
}

#[cfg(not(unix))]
fn tty_cell_pixel_size() -> Option<(u16, u16)> {
    None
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
fn pony_banner_lines(state: &TuiState, tier: SplashTier, draw_logo: bool) -> Vec<Line<'static>> {
    pony_banner_lines_within(state, tier, draw_logo, usize::MAX)
}

/// 彩色 init 头部品牌画：轮廓与配色都来自官方母版的派生表（见 `splash_coverage.rs`）——
/// 覆盖率表给每个子像素的抗锯齿权重，真色表给母版在该子像素的平均 RGB。每格固定写半块字符
/// `▀`，上半格取 `fg`、下半格取 `bg`，两者都是 `mix(CANVAS, master_rgb, eff_cov)`。
/// 右侧对齐品牌控制台信息列，并按 `max_width` 优雅截断模型名与工作区路径，
/// 防止长路径触发降档把图形协议位图挤掉。
fn pony_banner_lines_within(
    state: &TuiState,
    tier: SplashTier,
    draw_logo: bool,
    max_width: usize,
) -> Vec<Line<'static>> {
    let cols = tier.cols();
    let sub_cols = tier.sub_cols();
    let rows = tier.rows();
    let coverage = tier.coverage();
    let master_rgb = tier.master_rgb();
    let line_count = rows / 2;
    let truecolor = splash_truecolor_enabled();

    // 母版真色 + 覆盖率合成：2×2 象限子像素边缘按覆盖率向画布色渐隐。
    let subpixel_rgb = |sx: usize, sy: usize| -> [u8; 3] {
        let idx = sy * sub_cols + sx;
        let cov = coverage.get(idx).copied().unwrap_or(0);
        let base = idx * 3;
        match (
            master_rgb.get(base),
            master_rgb.get(base + 1),
            master_rgb.get(base + 2),
        ) {
            (Some(&r), Some(&g), Some(&b)) => splash_composite_color([r, g, b], cov, truecolor),
            _ => SPLASH_CANVAS_RGB,
        }
    };

    // 右侧信息列可用宽度预算（左侧 1 空格 + logo 列 + 4 列间隔）。
    let prefix_w = 1 + cols + 4;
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
    let (model_text, provider_text) = if model_budget > provider_w + 4 {
        (
            ellipsize_width(&state.model, model_budget - provider_w),
            provider_tag,
        )
    } else {
        (ellipsize_width(&state.model, model_budget), String::new())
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
    // 信息列垂直居中于品牌画的字符行（4 行信息）。
    let info_top = line_count.saturating_sub(info.len()) / 2;
    for line in 0..line_count {
        let (top, bottom) = (line * 2, line * 2 + 1);
        let mut spans: Vec<Span<'static>> = vec![Span::raw(" ")];
        if draw_logo {
            for x in 0..cols {
                let sx = x * 2;
                let quad = [
                    subpixel_rgb(sx, top),
                    subpixel_rgb(sx + 1, top),
                    subpixel_rgb(sx, bottom),
                    subpixel_rgb(sx + 1, bottom),
                ];
                spans.push(splash_quadrant_span(quad));
            }
        } else {
            // 图形协议路径：品牌标矩形由位图覆盖，这里只铺占位空白保持信息列对齐。
            spans.push(Span::raw(" ".repeat(cols)));
        }
        if info_budget >= 18 {
            if let Some(info_line) = line.checked_sub(info_top).and_then(|i| info.get(i)) {
                spans.push(Span::raw("    "));
                spans.extend(info_line.spans.clone());
            }
        }
        out.push(Line::from(spans));
    }
    out
}

/// 空态品牌画选档（`None` = 终端太矮，隐藏品牌画）：
/// 高度阶梯 → 宽度降档 → 位图仅在 Rich 档且宽度足够时铺。
///
/// 尺寸阶梯（`avail` 已把底部呼吸行加回）：
///   富余 ≥ 28 行 → Rich（22 列 × 12 行，44×24 象限子像素）
///   紧凑 ≥ 24 行 → Compact（14 列 × 8 行，28×16 象限子像素）
///   更矮 → 隐藏品牌画，只留紧凑标题 + 工作台引导。
pub fn splash_banner(
    state: &TuiState,
    width: usize,
    chat_h: u16,
) -> Option<(Vec<Line<'static>>, bool)> {
    // C8 修订（L3-B F4）：`chat_h` 已扣除底部呼吸行，阈值判定要把它加回来，
    // 否则空态可用高度凭空少 1 行，height=31/35 时品牌画会比改动前消失一格。
    let avail = chat_h as usize + CHAT_BOTTOM_GAP as usize;
    const SPLASH_RICH_MIN_LINES: usize = 28;
    const SPLASH_COMPACT_MIN_LINES: usize = 24;
    if avail < SPLASH_COMPACT_MIN_LINES {
        return None;
    }
    let mut tier = if avail >= SPLASH_RICH_MIN_LINES {
        SplashTier::Rich
    } else {
        SplashTier::Compact
    };
    // 先按占位版量宽：宽度不足先降一档（Rich → Compact）。
    // 右侧信息列已按 `width` 自动截断，因此只有终端本身过窄时才降档，不再被长路径误伤。
    let fits = |lines: &[Line<'static>]| lines.iter().all(|line| line.width() <= width);
    if tier == SplashTier::Rich
        && (width < SplashTier::Rich.cols() + 28
            || !fits(&pony_banner_lines_within(state, tier, false, width)))
    {
        tier = SplashTier::Compact;
    }
    let placeholder = pony_banner_lines_within(state, tier, false, width);
    let banner_fits = fits(&placeholder);
    let use_image = state.splash_image.is_some() && banner_fits && tier == SplashTier::Rich;
    let lines = if use_image {
        placeholder
    } else {
        pony_banner_lines_within(state, tier, true, width)
    };
    Some((lines, use_image))
}

/// 空态初始页「最近会话」默认最大展示条数。
pub const SPLASH_RECENT_LIMIT: usize = 5;

/// 挑选空态页「最近会话」预览条目（最多 `limit` 条）：
/// 过滤已归档与当前空会话，严格按 `session_list` 最新顺序取前 `limit` 条。
pub fn splash_recent_sessions(state: &TuiState, limit: usize) -> Vec<&SessionItem> {
    if limit == 0 || state.session_list.is_empty() {
        return Vec::new();
    }
    state
        .session_list
        .iter()
        .filter(|item| !item.archived && item.id != state.session_id)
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

/// 组装空态初始化页正文行，返回 `(居中留白后的正文行, 图形协议位图起始行)`。
/// 独立出 `render::ui` 以保持渲染入口紧凑。
pub fn build_empty_state_lines(
    state: &TuiState,
    width: usize,
    chat_h: u16,
    matching_commands_len: usize,
) -> (Vec<Line<'static>>, Option<usize>) {
    let mut splash: Vec<Line<'static>> = Vec::new();
    let banner = splash_banner(state, width, chat_h);
    let show_banner = banner.is_some();
    let mut banner_draw_logo = true;
    if let Some((banner_lines, use_image)) = banner {
        banner_draw_logo = !use_image;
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
        let recent_limit = if available >= 3 {
            (available - 2).min(SPLASH_RECENT_LIMIT)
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
    let splash_banner_line = (show_banner && !banner_draw_logo).then_some(top_pad + 1);
    for line in splash {
        push_wrapped(&mut body_lines, line, width);
    }
    (body_lines, splash_banner_line)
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
        Some((banner_lines, _)) => banner_lines.len() + 2,
        None => 2,
    };
    let base_rows = splash_workbench_lines(state, width, 0).len();
    let available = usize::from(chat_h).saturating_sub(banner_rows + base_rows);
    let recent_limit = if available >= 3 {
        (available - 2).min(SPLASH_RECENT_LIMIT)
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
