//! 现代终端 `16×16`（整数倍最近邻预放大至 `96×96`）原生真彩像素精灵引擎（Kitty / iTerm2 / Sixel）。
//!
//! 设计契约：
//! - 零新增第三方 crate 依赖：
//!   - Kitty 走分片原始 RGBA（`f=32,s=96,v=96`，遵循 4096 字节 `m=1`/`m=0` 分片规范）；
//!   - iTerm2 内置极简无压缩 PNG 编码器（CRC-32 + Adler-32 + stored DEFLATE），复用 `base64`；
//!   - Sixel 内置零依赖透明底编码器（`P2=1` + RLE），因 `6×` 放大恰好对齐 6 行 Sixel 条带，编码极速且紧凑；
//! - 整数倍最近邻预放大：`16×16` 逻辑像素按 `6×` 最近邻放大为 `96×96` 物理像素再传输，彻底消除
//!   Retina / HiDPI 终端默认双线性插值导致的像素画边缘发糊；
//! - 统一正方形槽位：在终端中占 **`6×3` 字符格**（与 4 行卡片内 3 行文本齐平，在 `1:2` 等宽字体下呈 `1:1` 正方形）；
//! - 细腻多帧微动效：`Busy` 态 4 帧循环驱动眼神左右微看、轻眨眼与两侧小手微挥，
//!   `NeedsYou` 态右手招手 + 右上角 `!` 呼吸提示，`Idle` / `Error` 保持静默；
//! - 自动环境探测：Ghostty / Kitty / `WezTerm` 启用 Kitty，iTerm2 启用 OSC 1337，
//!   foot / Windows Terminal / mlterm / mintty / contour 启用 Sixel，tmux / screen / macOS Terminal / 通用 SSH
//!   自动回退为 [`super::avatar`] 的 `6×6` 半块真彩头像；亦支持 `PONY_TUI_AVATAR_PROTOCOL` 显式覆写；
//! - 与 DEC 2026 同步输出（`draw_synchronized_with_post`）协同，切出工坊或退出时零残留。

use std::fmt::Write as _;
use std::io;

use base64::Engine as _;
use ratatui::layout::Rect;
use ratatui::style::Color;

use crate::tui::studio::avatar::{AvatarSpriteKind, AvatarTone, PixelPalette, palette_for};
use crate::tui::studio::state::AgentVisualState;
use crate::tui::theme;

/// 原生像素精灵逻辑边长（16×16 正方形真彩像素，含 1px 柔和深色轮廓描边）。
pub const NATIVE_AVATAR_SIZE: usize = 16;
/// 整数倍最近邻预放大倍率（与 6 行 Sixel 条带天然对齐，避免 HiDPI 终端双线性模糊）。
pub const NATIVE_AVATAR_UPSCALE: usize = 6;
/// 预放大后实际传输的物理像素边长（`16 × 6 = 96`）。
pub const NATIVE_RENDER_SIZE: usize = NATIVE_AVATAR_SIZE * NATIVE_AVATAR_UPSCALE;
/// 原生精灵在终端中占用的显示列数（`6×3` 呈 `1:1` 正方形，与 4 行卡片 3 行文字齐平）。
pub const NATIVE_AVATAR_COLS: u16 = 6;
/// 原生精灵在终端中占用的显示行数。
pub const NATIVE_AVATAR_ROWS: u16 = 3;

/// Kitty Graphics Protocol 单分片最大 base64 长度（协议要求 ≤ 4096 且为 4 的倍数）。
const KITTY_CHUNK_SIZE: usize = 4096;

/// 终端原生图形协议类型。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum NativeGraphicsProtocol {
    /// 不启用原生图形协议，走通用 `6×3` 半块真彩字符渲染。
    #[default]
    None,
    /// Kitty Graphics Protocol（Ghostty / Kitty / `WezTerm`）。
    Kitty,
    /// iTerm2 Inline Images Protocol（OSC 1337）。
    ITerm2,
    /// Sixel Graphics（Windows Terminal / foot / mlterm / mintty / contour）。
    Sixel,
}

impl NativeGraphicsProtocol {
    /// 从当前进程环境变量自动探测可用的原生图形协议。
    #[must_use]
    pub fn detect_from_env() -> Self {
        let override_val = std::env::var("PONY_TUI_AVATAR_PROTOCOL").ok();
        let multiplexer = std::env::var("TMUX")
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var("STY").ok().filter(|v| !v.is_empty()));
        let kitty_win = std::env::var("KITTY_WINDOW_ID").ok();
        let term_program = std::env::var("TERM_PROGRAM").ok();
        let term = std::env::var("TERM").ok();
        let iterm_session = std::env::var("ITERM_SESSION_ID").ok();
        let wt_session = std::env::var("WT_SESSION").ok();
        Self::detect_from_vars(
            override_val.as_deref(),
            multiplexer.as_deref(),
            kitty_win.as_deref(),
            term_program.as_deref(),
            term.as_deref(),
            iterm_session.as_deref(),
            wt_session.as_deref(),
        )
    }

    /// 纯函数探测逻辑（便于单测覆盖全部终端组合）。
    #[must_use]
    pub fn detect_from_vars(
        override_val: Option<&str>,
        multiplexer: Option<&str>,
        kitty_window_id: Option<&str>,
        term_program: Option<&str>,
        term: Option<&str>,
        iterm_session_id: Option<&str>,
        wt_session: Option<&str>,
    ) -> Self {
        if let Some(raw) = override_val.map(str::trim).filter(|s| !s.is_empty()) {
            match raw.to_ascii_lowercase().as_str() {
                "kitty" => return Self::Kitty,
                "iterm2" | "iterm" => return Self::ITerm2,
                "sixel" => return Self::Sixel,
                "halfblock" | "quadrant" | "off" | "none" | "fallback" => return Self::None,
                _ => {}
            }
        }

        // 多路复用器（tmux / screen）默认回退通用半块真彩，避免 passthrough 关闭或分屏错位。
        if multiplexer.is_some_and(|v| !v.is_empty()) {
            return Self::None;
        }

        if kitty_window_id.is_some_and(|v| !v.is_empty()) {
            return Self::Kitty;
        }

        let tp = term_program.unwrap_or("").to_ascii_lowercase();
        let t = term.unwrap_or("").to_ascii_lowercase();
        if tp == "ghostty"
            || tp == "wezterm"
            || tp == "kitty"
            || t.contains("xterm-kitty")
            || t.contains("xterm-ghostty")
        {
            return Self::Kitty;
        }

        if tp == "iterm.app" || iterm_session_id.is_some_and(|v| !v.is_empty()) {
            return Self::ITerm2;
        }

        if wt_session.is_some_and(|v| !v.is_empty())
            || tp == "mintty"
            || tp == "contour"
            || t.starts_with("foot")
            || t.starts_with("mlterm")
            || t.starts_with("contour")
        {
            return Self::Sixel;
        }

        Self::None
    }

    #[must_use]
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// 单张智能体卡片在当帧记录的原生像素头像放置描述。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeAvatarPlacement {
    pub rect: Rect,
    pub sprite: AvatarSpriteKind,
    pub tone: AvatarTone,
    pub state: AgentVisualState,
    pub frame: u8,
}

type NativeGrid = [[Option<Color>; NATIVE_AVATAR_SIZE]; NATIVE_AVATAR_SIZE];

fn set_px(grid: &mut NativeGrid, x: usize, y: usize, color: Color) {
    if x < NATIVE_AVATAR_SIZE && y < NATIVE_AVATAR_SIZE {
        grid[y][x] = Some(color);
    }
}

fn fill_row(grid: &mut NativeGrid, y: usize, x0: usize, x1_excl: usize, color: Color) {
    for x in x0..x1_excl.min(NATIVE_AVATAR_SIZE) {
        set_px(grid, x, y, color);
    }
}

/// 由主色暗阶派生柔和 1px 深描边色（压暗约 44%，零纯黑生硬感）。
fn outline_color_for(dark: Color) -> Color {
    match dark {
        Color::Rgb(r, g, b) => Color::Rgb(
            u8::try_from((u16::from(r) * 44) / 100).unwrap_or(20),
            u8::try_from((u16::from(g) * 44) / 100).unwrap_or(20),
            u8::try_from((u16::from(b) * 44) / 100).unwrap_or(20),
        ),
        _ => theme::AVATAR_PUPIL,
    }
}

/// 由中阶与高光阶混色得到柔和腮红/颊影色。
fn blush_color_for(mid: Color, light: Color) -> Color {
    match (mid, light) {
        (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) => Color::Rgb(
            u8::try_from((u16::from(r1) * 6 + u16::from(r2) * 4) / 10).unwrap_or(r1),
            u8::try_from((u16::from(g1) * 6 + u16::from(g2) * 4) / 10).unwrap_or(g1),
            u8::try_from((u16::from(b1) * 6 + u16::from(b2) * 4) / 10).unwrap_or(b1),
        ),
        _ => mid,
    }
}

/// 4-连通 1px 深色轮廓描边，保留圆角像素画柔和过渡。
fn apply_outline(grid: &NativeGrid, outline: Color) -> NativeGrid {
    let mut out = *grid;
    for y in 0..NATIVE_AVATAR_SIZE {
        for x in 0..NATIVE_AVATAR_SIZE {
            if grid[y][x].is_some() {
                continue;
            }
            let touches_body = (x > 0 && grid[y][x - 1].is_some())
                || (x + 1 < NATIVE_AVATAR_SIZE && grid[y][x + 1].is_some())
                || (y > 0 && grid[y - 1][x].is_some())
                || (y + 1 < NATIVE_AVATAR_SIZE && grid[y + 1][x].is_some());
            if touches_body {
                out[y][x] = Some(outline);
            }
        }
    }
    out
}

fn apply_native_headgear(
    grid: &mut NativeGrid,
    sprite: AvatarSpriteKind,
    pal: PixelPalette,
    state: AgentVisualState,
) {
    match sprite {
        AvatarSpriteKind::Crown => {
            let (c1, c2, c3) = if state == AgentVisualState::Busy {
                (
                    theme::AVATAR_AMBER_1,
                    theme::AVATAR_AMBER_2,
                    theme::AVATAR_AMBER_3,
                )
            } else {
                (pal.dark, pal.mid, pal.light)
            };
            set_px(grid, 4, 1, c3);
            set_px(grid, 7, 1, c3);
            set_px(grid, 8, 1, c3);
            set_px(grid, 11, 1, c3);
            fill_row(grid, 2, 4, 12, c2);
            set_px(grid, 6, 2, c1);
            set_px(grid, 9, 2, c1);
            fill_row(grid, 3, 4, 12, c1);
            set_px(grid, 7, 3, theme::AVATAR_IVORY);
            set_px(grid, 8, 3, c3);
        }
        AvatarSpriteKind::Antenna => {
            fill_row(grid, 1, 7, 9, pal.accent);
            set_px(grid, 7, 1, theme::AVATAR_IVORY);
            fill_row(grid, 2, 7, 9, pal.accent);
            fill_row(grid, 3, 7, 9, pal.dark);
        }
        AvatarSpriteKind::TwinEar => {
            fill_row(grid, 2, 4, 6, pal.light);
            fill_row(grid, 2, 10, 12, pal.light);
            fill_row(grid, 3, 4, 7, pal.mid);
            set_px(grid, 4, 3, pal.light);
            set_px(grid, 5, 3, pal.dark);
            fill_row(grid, 3, 9, 12, pal.mid);
            set_px(grid, 11, 3, pal.light);
            set_px(grid, 10, 3, pal.dark);
        }
        AvatarSpriteKind::Dome => {
            fill_row(grid, 2, 6, 10, pal.light);
            fill_row(grid, 3, 4, 12, pal.light);
            set_px(grid, 6, 2, theme::AVATAR_IVORY);
            set_px(grid, 5, 3, theme::AVATAR_IVORY);
        }
        AvatarSpriteKind::Visor => {
            fill_row(grid, 2, 5, 11, pal.light);
            fill_row(grid, 3, 4, 12, pal.mid);
            fill_row(grid, 4, 3, 13, pal.dark);
            set_px(grid, 2, 7, pal.accent);
            set_px(grid, 2, 8, pal.dark);
            set_px(grid, 13, 7, pal.accent);
            set_px(grid, 13, 8, pal.dark);
        }
        AvatarSpriteKind::Square => {
            fill_row(grid, 3, 3, 13, pal.light);
            fill_row(grid, 4, 3, 13, pal.mid);
            set_px(grid, 3, 4, pal.light);
            set_px(grid, 12, 4, pal.dark);
            set_px(grid, 2, 7, pal.light);
            set_px(grid, 2, 8, pal.dark);
            set_px(grid, 13, 7, pal.dark);
            set_px(grid, 13, 8, pal.dark);
        }
    }
}

fn draw_native_eyes(
    grid: &mut NativeGrid,
    sprite: AvatarSpriteKind,
    pal: PixelPalette,
    state: AgentVisualState,
    busy_phase: u8,
) {
    let blush = blush_color_for(pal.mid, pal.light);
    if sprite == AvatarSpriteKind::Visor {
        for y in 6..=9 {
            fill_row(grid, y, 3, 13, theme::AVATAR_PUPIL);
        }
        match state {
            AgentVisualState::Idle => {
                fill_row(grid, 7, 5, 11, pal.dark);
            }
            AgentVisualState::Error => {
                set_px(grid, 4, 6, pal.light);
                set_px(grid, 6, 6, pal.light);
                set_px(grid, 5, 7, pal.light);
                set_px(grid, 4, 8, pal.light);
                set_px(grid, 6, 8, pal.light);
                set_px(grid, 9, 6, pal.light);
                set_px(grid, 11, 6, pal.light);
                set_px(grid, 10, 7, pal.light);
                set_px(grid, 9, 8, pal.light);
                set_px(grid, 11, 8, pal.light);
            }
            AgentVisualState::Busy => match busy_phase {
                1 => {
                    set_px(grid, 5, 7, theme::AVATAR_IVORY);
                    fill_row(grid, 7, 6, 8, pal.light);
                    fill_row(grid, 7, 10, 12, pal.light);
                    set_px(grid, 11, 7, theme::AVATAR_IVORY);
                }
                2 => {
                    fill_row(grid, 7, 4, 12, pal.light);
                    set_px(grid, 7, 7, theme::AVATAR_IVORY);
                    set_px(grid, 8, 7, theme::AVATAR_IVORY);
                }
                3 => {
                    set_px(grid, 4, 7, theme::AVATAR_IVORY);
                    fill_row(grid, 7, 5, 7, pal.light);
                    fill_row(grid, 7, 9, 11, pal.light);
                    set_px(grid, 10, 7, theme::AVATAR_IVORY);
                }
                _ => {
                    set_px(grid, 4, 7, theme::AVATAR_IVORY);
                    fill_row(grid, 7, 5, 7, pal.light);
                    fill_row(grid, 7, 9, 11, pal.light);
                    set_px(grid, 11, 7, theme::AVATAR_IVORY);
                }
            },
            AgentVisualState::NeedsYou => {
                set_px(grid, 4, 7, theme::AVATAR_IVORY);
                fill_row(grid, 7, 5, 7, pal.light);
                fill_row(grid, 7, 9, 11, pal.light);
                set_px(grid, 11, 7, theme::AVATAR_IVORY);
            }
        }
        return;
    }

    match state {
        AgentVisualState::Idle => {
            fill_row(grid, 7, 5, 7, theme::AVATAR_PUPIL);
            fill_row(grid, 7, 9, 11, theme::AVATAR_PUPIL);
            set_px(grid, 7, 9, pal.dark);
            set_px(grid, 8, 9, pal.dark);
        }
        AgentVisualState::Error => {
            for ox in [4usize, 9] {
                set_px(grid, ox, 6, theme::AVATAR_PUPIL);
                set_px(grid, ox + 2, 6, theme::AVATAR_PUPIL);
                set_px(grid, ox + 1, 7, theme::AVATAR_PUPIL);
                set_px(grid, ox, 8, theme::AVATAR_PUPIL);
                set_px(grid, ox + 2, 8, theme::AVATAR_PUPIL);
            }
            fill_row(grid, 9, 6, 10, theme::AVATAR_PUPIL);
        }
        AgentVisualState::Busy if busy_phase == 2 => {
            // 第 2 帧轻眨眼
            fill_row(grid, 7, 5, 7, theme::AVATAR_PUPIL);
            fill_row(grid, 7, 9, 11, theme::AVATAR_PUPIL);
            set_px(grid, 7, 9, pal.dark);
            set_px(grid, 8, 9, pal.dark);
            set_px(grid, 4, 9, blush);
            set_px(grid, 11, 9, blush);
        }
        AgentVisualState::Busy | AgentVisualState::NeedsYou => {
            // 眼神微动：phase 1 右偏 1px，phase 3 左偏 1px，其余居中
            let (left_ox, right_ox) = if state == AgentVisualState::Busy {
                match busy_phase {
                    1 => (6usize, 10usize),
                    3 => (4usize, 8usize),
                    _ => (5usize, 9usize),
                }
            } else {
                (5usize, 9usize)
            };
            for ox in [left_ox, right_ox] {
                for y in 6..=8 {
                    fill_row(grid, y, ox, ox + 2, theme::AVATAR_PUPIL);
                }
                set_px(grid, ox, 6, theme::AVATAR_IVORY);
            }
            set_px(grid, 7, 9, pal.dark);
            set_px(grid, 8, 9, pal.dark);
            set_px(grid, 4, 9, blush);
            set_px(grid, 11, 9, blush);
        }
    }
}

/// 绘制两侧小手微动效（Busy 交替轻抬挥手；NeedsYou 右手举起招手）。
fn draw_native_hands(
    grid: &mut NativeGrid,
    pal: PixelPalette,
    state: AgentVisualState,
    frame: u8,
) {
    let busy_phase = frame % 4;
    let warn_alt = frame % 2 == 1;
    match state {
        AgentVisualState::Busy => match busy_phase {
            1 => {
                set_px(grid, 13, 11, pal.light);
                set_px(grid, 13, 12, pal.mid);
                set_px(grid, 4, 12, pal.dark);
            }
            3 => {
                set_px(grid, 2, 11, pal.light);
                set_px(grid, 2, 12, pal.mid);
                set_px(grid, 11, 12, pal.dark);
            }
            _ => {
                set_px(grid, 4, 12, pal.dark);
                set_px(grid, 11, 12, pal.dark);
            }
        },
        AgentVisualState::NeedsYou => {
            let hand_y = if warn_alt { 10 } else { 11 };
            set_px(grid, 13, hand_y, pal.light);
            set_px(grid, 13, hand_y + 1, pal.mid);
        }
        AgentVisualState::Idle | AgentVisualState::Error => {}
    }
}

/// 构建 `16×16` 精绘原生像素画布（透明背景为 `None`，自动带 1px 深色轮廓描边）。
#[must_use]
pub(crate) fn build_native_grid(
    sprite: AvatarSpriteKind,
    tone: AvatarTone,
    state: AgentVisualState,
    frame: u8,
) -> NativeGrid {
    let pal = palette_for(tone, state);
    let busy_phase = if state == AgentVisualState::Busy {
        frame % 4
    } else {
        0
    };
    let warn_alt = state == AgentVisualState::NeedsYou && (frame % 2 == 1);

    let mut grid: NativeGrid = [[None; NATIVE_AVATAR_SIZE]; NATIVE_AVATAR_SIZE];

    // 1. 圆润大头 Chibi 剪影（y=4..=11）+ 紧凑小躯干与双脚（y=12..=13）
    fill_row(&mut grid, 4, 4, 12, pal.light);
    for y in 5..=10 {
        fill_row(&mut grid, y, 3, 13, pal.mid);
        set_px(&mut grid, 3, y, pal.light);
        set_px(&mut grid, 12, y, pal.dark);
    }
    fill_row(&mut grid, 11, 4, 12, pal.dark);

    // 紧凑小躯干与小脚
    fill_row(&mut grid, 12, 5, 11, pal.mid);
    set_px(&mut grid, 5, 12, pal.dark);
    set_px(&mut grid, 10, 12, pal.dark);
    fill_row(&mut grid, 13, 5, 7, pal.dark);
    fill_row(&mut grid, 13, 9, 11, pal.dark);

    // 2. 头饰
    apply_native_headgear(&mut grid, sprite, pal, state);

    // 3. 眼部微动效
    draw_native_eyes(&mut grid, sprite, pal, state, busy_phase);

    // 4. 两侧小手微动效
    draw_native_hands(&mut grid, pal, state, frame);

    // 5. 自动 1px 深色轮廓描边
    let mut out = apply_outline(&grid, outline_color_for(pal.dark));

    // 6. 描边外状态微点缀（Busy 右下角星芒呼吸 / NeedsYou 右上角 `!`）
    if state == AgentVisualState::Busy && (busy_phase == 0 || busy_phase == 2) {
        set_px(&mut out, 14, 13, pal.accent);
        set_px(&mut out, 13, 14, pal.accent);
        set_px(&mut out, 14, 14, theme::AVATAR_IVORY);
        set_px(&mut out, 15, 14, pal.accent);
        set_px(&mut out, 14, 15, pal.accent);
    } else if state == AgentVisualState::NeedsYou {
        let mark_c = if warn_alt {
            theme::AVATAR_IVORY
        } else {
            theme::AVATAR_AMBER_3
        };
        for y in 1..=3 {
            set_px(&mut out, 14, y, mark_c);
        }
        set_px(&mut out, 14, 5, mark_c);
    }

    out
}

fn color_to_rgba(color: Option<Color>) -> [u8; 4] {
    match color {
        Some(Color::Rgb(r, g, b)) => [r, g, b, 255],
        _ => [0, 0, 0, 0],
    }
}

/// 将 `16×16` 像素画布按 `NATIVE_AVATAR_UPSCALE`（6×）最近邻整数倍放大并编码为
/// `96×96` 原始 32 位 RGBA 字节（共 `36,864` 字节），保证像素边缘在 HiDPI 屏幕上绝对锐利。
#[must_use]
pub fn build_native_rgba(
    sprite: AvatarSpriteKind,
    tone: AvatarTone,
    state: AgentVisualState,
    frame: u8,
) -> Vec<u8> {
    let grid = build_native_grid(sprite, tone, state, frame);
    let mut out = vec![0u8; NATIVE_RENDER_SIZE * NATIVE_RENDER_SIZE * 4];
    for (sy, row) in grid.iter().enumerate() {
        for (sx, &cell) in row.iter().enumerate() {
            let rgba = color_to_rgba(cell);
            let base_y = sy * NATIVE_AVATAR_UPSCALE;
            let base_x = sx * NATIVE_AVATAR_UPSCALE;
            for dy in 0..NATIVE_AVATAR_UPSCALE {
                let row_off = (base_y + dy) * NATIVE_RENDER_SIZE;
                for dx in 0..NATIVE_AVATAR_UPSCALE {
                    let off = (row_off + base_x + dx) * 4;
                    out[off..off + 4].copy_from_slice(&rgba);
                }
            }
        }
    }
    out
}

/// 生成删除全部 Kitty 图形放置的静默指令（`q=2` 禁止终端回包污染输入流）。
#[must_use]
pub const fn kitty_clear_sequence() -> &'static [u8] {
    b"\x1b_Ga=d,d=A,q=2\x1b\\"
}

/// 编码单个 Kitty Graphics Protocol 放置序列（96×96 原始 RGBA，严格按 4096 字节分片）。
#[must_use]
pub fn encode_kitty_placement(p: &NativeAvatarPlacement) -> String {
    let rgba = build_native_rgba(p.sprite, p.tone, p.state, p.frame);
    let payload = base64::engine::general_purpose::STANDARD.encode(rgba);
    let row = p.rect.y.saturating_add(1);
    let col = p.rect.x.saturating_add(1);

    let chunks: Vec<&str> = payload
        .as_bytes()
        .chunks(KITTY_CHUNK_SIZE)
        .map(|c| std::str::from_utf8(c).unwrap_or(""))
        .collect();
    let total = chunks.len();
    let mut out = String::with_capacity(payload.len() + total * 32 + 64);
    let _ = write!(out, "\x1b[{row};{col}H");
    for (idx, chunk) in chunks.iter().enumerate() {
        let more = u8::from(idx + 1 < total);
        if idx == 0 {
            let _ = write!(
                out,
                "\x1b_Ga=T,f=32,s={NATIVE_RENDER_SIZE},v={NATIVE_RENDER_SIZE},c={},r={},C=1,q=2,m={more};{chunk}\x1b\\",
                p.rect.width, p.rect.height
            );
        } else {
            let _ = write!(out, "\x1b_Gm={more};{chunk}\x1b\\");
        }
    }
    out
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xffff_ffff;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn adler32(bytes: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65_521;
    let mut s1: u32 = 1;
    let mut s2: u32 = 0;
    for &b in bytes {
        s1 = (s1 + u32::from(b)) % MOD_ADLER;
        s2 = (s2 + s1) % MOD_ADLER;
    }
    (s2 << 16) | s1
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) {
    let len = u32::try_from(data.len()).unwrap_or(0);
    out.extend_from_slice(&len.to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);
    let crc = crc32(&out[crc_start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// 零依赖无压缩 PNG 编码器（RFC 2083 + RFC 1950 stored DEFLATE block，专供 `96×96` RGBA）。
#[must_use]
pub fn encode_rgba_png(rgba: &[u8]) -> Vec<u8> {
    let stride = NATIVE_RENDER_SIZE * 4;
    let mut raw = Vec::with_capacity(NATIVE_RENDER_SIZE * (stride + 1));
    for y in 0..NATIVE_RENDER_SIZE {
        raw.push(0); // filter type 0 (None)
        let start = y * stride;
        let end = (start + stride).min(rgba.len());
        raw.extend_from_slice(&rgba[start..end]);
    }

    // Stored zlib block (96 * 385 = 36,960 bytes < 65,535，单块直出)
    let raw_len = u16::try_from(raw.len()).unwrap_or(0);
    let mut zlib = Vec::with_capacity(2 + 5 + raw.len() + 4);
    zlib.extend_from_slice(&[0x78, 0x01]); // CMF=8, FLG=1 (valid FCHECK)
    zlib.push(0x01); // BFINAL=1, BTYPE=00 (stored)
    zlib.extend_from_slice(&raw_len.to_le_bytes());
    zlib.extend_from_slice(&(!raw_len).to_le_bytes());
    zlib.extend_from_slice(&raw);
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(64 + zlib.len());
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");

    let mut ihdr = [0u8; 13];
    let dim = u32::try_from(NATIVE_RENDER_SIZE).unwrap_or(96).to_be_bytes();
    ihdr[0..4].copy_from_slice(&dim);
    ihdr[4..8].copy_from_slice(&dim);
    ihdr[8] = 8; // bit depth
    ihdr[9] = 6; // color type: RGBA
    ihdr[10] = 0; // compression
    ihdr[11] = 0; // filter
    ihdr[12] = 0; // interlace
    push_png_chunk(&mut png, *b"IHDR", &ihdr);
    push_png_chunk(&mut png, *b"IDAT", &zlib);
    push_png_chunk(&mut png, *b"IEND", &[]);
    png
}

/// 编码单个 iTerm2 Inline Images（OSC 1337）放置序列（96×96 最近邻 PNG）。
#[must_use]
pub fn encode_iterm2_placement(p: &NativeAvatarPlacement) -> String {
    let rgba = build_native_rgba(p.sprite, p.tone, p.state, p.frame);
    let png = encode_rgba_png(&rgba);
    let payload = base64::engine::general_purpose::STANDARD.encode(png);
    let row = p.rect.y.saturating_add(1);
    let col = p.rect.x.saturating_add(1);
    format!(
        "\x1b[{row};{col}H\x1b]1337;File=inline=1;width={};height={};preserveAspectRatio=1:{payload}\x07",
        p.rect.width, p.rect.height
    )
}

fn push_sixel_rle(out: &mut String, ch: char, count: usize) {
    if count == 0 {
        return;
    }
    if count >= 4 {
        let _ = write!(out, "!{count}{ch}");
    } else {
        for _ in 0..count {
            out.push(ch);
        }
    }
}

/// 编码单个 Sixel Graphics（DCS `P0;1q` 透明背景）放置序列。
///
/// 因 `NATIVE_AVATAR_UPSCALE = 6` 与 Sixel 单条带 6 行精确对齐，每逻辑行直接映射为 1 条
/// 全高 Sixel 条带（`~` = `0x3F + 63`），兼顾无损最近邻锐利边缘与极低字节开销。
#[must_use]
pub fn encode_sixel_placement(p: &NativeAvatarPlacement) -> String {
    let grid = build_native_grid(p.sprite, p.tone, p.state, p.frame);
    let mut palette: Vec<(u8, u8, u8)> = Vec::new();
    for row in &grid {
        for &cell in row {
            if let Some(Color::Rgb(r, g, b)) = cell {
                if !palette.contains(&(r, g, b)) {
                    palette.push((r, g, b));
                }
            }
        }
    }

    let row = p.rect.y.saturating_add(1);
    let col = p.rect.x.saturating_add(1);
    let mut out = String::with_capacity(1024);
    let _ = write!(
        out,
        "\x1b[{row};{col}H\x1bP0;1q\"1;1;{NATIVE_RENDER_SIZE};{NATIVE_RENDER_SIZE}"
    );

    for (idx, &(r, g, b)) in palette.iter().enumerate() {
        let rp = (u16::from(r) * 100) / 255;
        let gp = (u16::from(g) * 100) / 255;
        let bp = (u16::from(b) * 100) / 255;
        let _ = write!(out, "#{};2;{rp};{gp};{bp}", idx + 1);
    }

    for (band_idx, grid_row) in grid.iter().enumerate() {
        if band_idx > 0 {
            out.push('-');
        }
        let mut first_color_in_band = true;
        for (color_idx, &(pr, pg, pb)) in palette.iter().enumerate() {
            let target = Some(Color::Rgb(pr, pg, pb));
            let Some(last_x) = grid_row.iter().rposition(|&c| c == target) else {
                continue;
            };
            if !first_color_in_band {
                out.push('$');
            }
            first_color_in_band = false;
            let _ = write!(out, "#{}", color_idx + 1);

            let mut run_char = '\0';
            let mut run_len = 0usize;
            for &cell in &grid_row[..=last_x] {
                let ch = if cell == target { '~' } else { '?' };
                if ch == run_char {
                    run_len += NATIVE_AVATAR_UPSCALE;
                } else {
                    push_sixel_rle(&mut out, run_char, run_len);
                    run_char = ch;
                    run_len = NATIVE_AVATAR_UPSCALE;
                }
            }
            push_sixel_rle(&mut out, run_char, run_len);
        }
    }

    out.push_str("\x1b\\");
    out
}

/// 将当帧收集到的原生头像放置增量同步至终端后端（应在 DEC 2026 同步帧内调用）。
///
/// - 若协议未启用或放置列表与上一帧完全一致，零写入直接返回 `Ok(false)`；
/// - 使用 `DECSC/DECRC`（`\x1b7` / `\x1b8`）保护终端光标位置，不影响输入框光标。
///
/// # Errors
/// 写入或刷新终端输出流失败时返回 I/O 错误。
pub fn flush_native_avatars<W: io::Write>(
    writer: &mut W,
    protocol: NativeGraphicsProtocol,
    pending: &[NativeAvatarPlacement],
    last: &mut Vec<NativeAvatarPlacement>,
) -> io::Result<bool> {
    if !protocol.is_enabled() {
        last.clear();
        return Ok(false);
    }
    if pending == last.as_slice() {
        return Ok(false);
    }

    writer.write_all(b"\x1b7")?;
    match protocol {
        NativeGraphicsProtocol::Kitty => {
            writer.write_all(kitty_clear_sequence())?;
            for p in pending {
                writer.write_all(encode_kitty_placement(p).as_bytes())?;
            }
        }
        NativeGraphicsProtocol::ITerm2 => {
            for p in pending {
                writer.write_all(encode_iterm2_placement(p).as_bytes())?;
            }
        }
        NativeGraphicsProtocol::Sixel => {
            for p in pending {
                writer.write_all(encode_sixel_placement(p).as_bytes())?;
            }
        }
        NativeGraphicsProtocol::None => {}
    }
    writer.write_all(b"\x1b8")?;
    writer.flush()?;

    last.clear();
    last.extend_from_slice(pending);
    Ok(true)
}

/// 退出 TUI 时清理残留的 Kitty 图像放置。
///
/// # Errors
/// 写入或刷新终端输出流失败时返回 I/O 错误。
pub fn clear_native_avatars<W: io::Write>(
    writer: &mut W,
    protocol: NativeGraphicsProtocol,
    last: &mut Vec<NativeAvatarPlacement>,
) -> io::Result<()> {
    if protocol == NativeGraphicsProtocol::Kitty && !last.is_empty() {
        writer.write_all(kitty_clear_sequence())?;
        writer.flush()?;
    }
    last.clear();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_SPRITES: [AvatarSpriteKind; 6] = [
        AvatarSpriteKind::Crown,
        AvatarSpriteKind::Antenna,
        AvatarSpriteKind::TwinEar,
        AvatarSpriteKind::Dome,
        AvatarSpriteKind::Visor,
        AvatarSpriteKind::Square,
    ];

    #[test]
    fn protocol_detection_handles_modern_sixel_multiplexer_and_overrides() {
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(None, None, None, Some("ghostty"), None, None, None),
            NativeGraphicsProtocol::Kitty
        );
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(None, None, Some("1"), None, None, None, None),
            NativeGraphicsProtocol::Kitty
        );
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(None, None, None, Some("WezTerm"), None, None, None),
            NativeGraphicsProtocol::Kitty
        );
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(None, None, None, Some("iTerm.app"), None, None, None),
            NativeGraphicsProtocol::ITerm2
        );
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(None, None, None, None, Some("foot"), None, None),
            NativeGraphicsProtocol::Sixel
        );
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(None, None, None, None, Some("xterm-256color"), None, Some("wt-1")),
            NativeGraphicsProtocol::Sixel
        );
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(None, Some("/tmp/tmux-1000/default"), None, Some("ghostty"), None, None, None),
            NativeGraphicsProtocol::None
        );
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(None, None, None, Some("Apple_Terminal"), Some("xterm-256color"), None, None),
            NativeGraphicsProtocol::None
        );
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(Some("halfblock"), None, Some("1"), Some("ghostty"), None, None, None),
            NativeGraphicsProtocol::None
        );
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(Some("sixel"), Some("1"), None, None, None, None, None),
            NativeGraphicsProtocol::Sixel
        );
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(Some("kitty"), Some("1"), None, None, None, None, None),
            NativeGraphicsProtocol::Kitty
        );
    }

    #[test]
    fn all_six_native_sprites_are_pairwise_distinct_in_every_state() {
        for state in [
            AgentVisualState::NeedsYou,
            AgentVisualState::Busy,
            AgentVisualState::Error,
            AgentVisualState::Idle,
        ] {
            for frame in 0u8..4 {
                let grids: Vec<NativeGrid> = ALL_SPRITES
                    .iter()
                    .map(|&s| build_native_grid(s, AvatarTone::Jade, state, frame))
                    .collect();
                for i in 0..grids.len() {
                    for j in (i + 1)..grids.len() {
                        assert_ne!(
                            grids[i], grids[j],
                            "原生 16×16 造型 {:?} 与 {:?} 在 {:?} 状态第 {frame} 帧撞图",
                            ALL_SPRITES[i], ALL_SPRITES[j], state
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn busy_and_needs_you_animate_eyes_and_hands_while_idle_error_stay_static() {
        let busy_frames: Vec<NativeGrid> = (0u8..4)
            .map(|f| build_native_grid(AvatarSpriteKind::Crown, AvatarTone::Jade, AgentVisualState::Busy, f))
            .collect();
        for i in 0..4 {
            for j in (i + 1)..4 {
                assert_ne!(busy_frames[i], busy_frames[j], "Busy 第 {i} 帧与第 {j} 帧应存在微动效差异");
            }
        }

        let warn_0 = build_native_grid(AvatarSpriteKind::Visor, AvatarTone::Mauve, AgentVisualState::NeedsYou, 0);
        let warn_1 = build_native_grid(AvatarSpriteKind::Visor, AvatarTone::Mauve, AgentVisualState::NeedsYou, 1);
        assert_ne!(warn_0, warn_1, "NeedsYou 应有招手与感叹号呼吸动效");

        assert_eq!(
            build_native_grid(AvatarSpriteKind::Dome, AvatarTone::Moss, AgentVisualState::Idle, 0),
            build_native_grid(AvatarSpriteKind::Dome, AvatarTone::Moss, AgentVisualState::Idle, 1),
            "Idle 应保持静默"
        );
        assert_eq!(
            build_native_grid(AvatarSpriteKind::Square, AvatarTone::Moss, AgentVisualState::Error, 0),
            build_native_grid(AvatarSpriteKind::Square, AvatarTone::Moss, AgentVisualState::Error, 1),
            "Error 应保持静默"
        );
    }

    #[test]
    fn native_rgba_upscales_nearest_neighbor_cleanly_to_96x96() {
        let grid = build_native_grid(
            AvatarSpriteKind::Crown,
            AvatarTone::Jade,
            AgentVisualState::Busy,
            0,
        );
        let rgba = build_native_rgba(
            AvatarSpriteKind::Crown,
            AvatarTone::Jade,
            AgentVisualState::Busy,
            0,
        );
        assert_eq!(rgba.len(), NATIVE_RENDER_SIZE * NATIVE_RENDER_SIZE * 4);
        // 抽样验证 6×6 最近邻块内全部像素完全一致（无双线性混色）
        for (sy, row) in grid.iter().enumerate() {
            for (sx, &cell) in row.iter().enumerate() {
                let expected = color_to_rgba(cell);
                for dy in 0..NATIVE_AVATAR_UPSCALE {
                    for dx in 0..NATIVE_AVATAR_UPSCALE {
                        let off = ((sy * NATIVE_AVATAR_UPSCALE + dy) * NATIVE_RENDER_SIZE
                            + sx * NATIVE_AVATAR_UPSCALE
                            + dx)
                            * 4;
                        assert_eq!(&rgba[off..off + 4], &expected);
                    }
                }
            }
        }
    }

    #[test]
    fn native_png_encoder_produces_valid_96x96_png_chunks() {
        let rgba = build_native_rgba(
            AvatarSpriteKind::Crown,
            AvatarTone::Jade,
            AgentVisualState::Busy,
            0,
        );
        let png = encode_rgba_png(&rgba);
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.windows(4).any(|w| w == b"IHDR"));
        assert!(png.windows(4).any(|w| w == b"IDAT"));
        assert!(png.ends_with(&[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82]));
    }

    #[test]
    fn sixel_encoder_produces_valid_transparent_96x96_sequence() {
        let placement = NativeAvatarPlacement {
            rect: Rect::new(4, 3, NATIVE_AVATAR_COLS, NATIVE_AVATAR_ROWS),
            sprite: AvatarSpriteKind::Crown,
            tone: AvatarTone::Jade,
            state: AgentVisualState::Busy,
            frame: 0,
        };
        let sixel = encode_sixel_placement(&placement);
        assert!(sixel.starts_with("\x1b[4;5H\x1bP0;1q\"1;1;96;96"));
        assert!(sixel.contains("#1;2;"));
        assert!(sixel.ends_with("\x1b\\"));
    }

    #[test]
    fn flush_native_avatars_is_incremental_and_clears_on_exit() {
        let placement = NativeAvatarPlacement {
            rect: Rect::new(4, 3, NATIVE_AVATAR_COLS, NATIVE_AVATAR_ROWS),
            sprite: AvatarSpriteKind::Crown,
            tone: AvatarTone::Jade,
            state: AgentVisualState::Busy,
            frame: 0,
        };
        let mut sink = Vec::new();
        let mut last = Vec::new();

        let wrote = flush_native_avatars(&mut sink, NativeGraphicsProtocol::Kitty, &[placement], &mut last)
            .expect("flush first frame");
        assert!(wrote);
        let first_out = String::from_utf8(sink.clone()).expect("utf8");
        assert!(first_out.starts_with("\x1b7"));
        assert!(first_out.contains("\x1b_Ga=d,d=A,q=2\x1b\\"));
        assert!(first_out.contains("a=T,f=32,s=96,v=96,c=6,r=3,C=1,q=2,m=1;"));
        assert!(first_out.contains("\x1b_Gm=0;"));
        assert!(first_out.ends_with("\x1b8"));

        sink.clear();
        let wrote_again = flush_native_avatars(&mut sink, NativeGraphicsProtocol::Kitty, &[placement], &mut last)
            .expect("flush unchanged");
        assert!(!wrote_again);
        assert!(sink.is_empty());

        let cleared = flush_native_avatars(&mut sink, NativeGraphicsProtocol::Kitty, &[], &mut last)
            .expect("flush empty");
        assert!(cleared);
        assert!(last.is_empty());
        let clear_out = String::from_utf8(sink).expect("utf8");
        assert!(clear_out.contains("\x1b_Ga=d,d=A,q=2\x1b\\"));
    }
}
