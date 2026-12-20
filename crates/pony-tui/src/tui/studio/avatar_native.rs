//! 现代终端 `24×24` 精绘原生真彩像素精灵引擎（Kitty Graphics / iTerm2 Inline Images）。
//!
//! 设计契约：
//! - 零新增第三方 crate 依赖：Kitty 走原始 RGBA (`f=32,s=24,v=24`)，iTerm2 内置极简无压缩
//!   PNG 编码器（CRC-32 + Adler-32 + stored DEFLATE），复用已有的 `base64` crate；
//! - 紧凑高精尺寸：在终端中仅占 **`4×2` 字符格**（居中于 `CARD_HEIGHT = 4` 卡片左侧），
//!   源画布升级为 `24×24` 并自动生成 1px 深色轮廓描边与 4 阶光影；
//! - 细腻多帧微动效：`Busy` 态 4 帧循环驱动眼神左右微看、轻眨眼与两侧小手微挥，
//!   `NeedsYou` 态右手招手 + 右上角 `!` 呼吸提示，`Idle` / `Error` 保持静默；
//! - 自动环境探测：在 Ghostty / Kitty / `WezTerm` 启用 Kitty 协议，在 iTerm2 启用 OSC 1337，
//!   在 tmux / GNU screen / macOS Terminal / 通用 SSH 等环境自动回退为 [`super::avatar`] 的
//!   `4×2` 紧凑四分块大头贴；亦支持通过 `PONY_TUI_AVATAR_PROTOCOL` 显式覆写；
//! - 与 DEC 2026 同步输出（`draw_synchronized_with_post`）协同，切出工坊或退出时零残留。

use std::io;

use base64::Engine as _;
use ratatui::layout::Rect;
use ratatui::style::Color;

use crate::tui::studio::avatar::{AvatarSpriteKind, AvatarTone, PixelPalette, palette_for};
use crate::tui::studio::state::AgentVisualState;
use crate::tui::theme;

/// 原生像素精灵边长（24×24 正方形真彩像素，含 1px 深色轮廓描边）。
pub const NATIVE_AVATAR_SIZE: usize = 24;
/// 原生精灵在终端中占用的显示列数（4×2 呈 1:1 正方形，居中于 4 行卡片左侧）。
pub const NATIVE_AVATAR_COLS: u16 = 4;
/// 原生精灵在终端中占用的显示行数。
pub const NATIVE_AVATAR_ROWS: u16 = 2;

/// 终端原生图形协议类型。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum NativeGraphicsProtocol {
    /// 不启用原生图形协议，走通用 `4×2` 紧凑四分块字符渲染。
    #[default]
    None,
    /// Kitty Graphics Protocol（Ghostty / Kitty / `WezTerm`）。
    Kitty,
    /// iTerm2 Inline Images Protocol（OSC 1337）。
    ITerm2,
}

impl NativeGraphicsProtocol {
    /// 从当前进程环境变量自动探测可用的原生图形协议。
    #[must_use]
    pub fn detect_from_env() -> Self {
        let override_val = std::env::var("PONY_TUI_AVATAR_PROTOCOL").ok();
        let tmux = std::env::var("TMUX").ok();
        let sty = std::env::var("STY").ok();
        let kitty_win = std::env::var("KITTY_WINDOW_ID").ok();
        let term_program = std::env::var("TERM_PROGRAM").ok();
        let term = std::env::var("TERM").ok();
        let iterm_session = std::env::var("ITERM_SESSION_ID").ok();
        Self::detect_from_vars(
            override_val.as_deref(),
            tmux.as_deref(),
            sty.as_deref(),
            kitty_win.as_deref(),
            term_program.as_deref(),
            term.as_deref(),
            iterm_session.as_deref(),
        )
    }

    /// 纯函数探测逻辑（便于单测覆盖全部终端组合）。
    #[must_use]
    pub fn detect_from_vars(
        override_val: Option<&str>,
        tmux: Option<&str>,
        sty: Option<&str>,
        kitty_window_id: Option<&str>,
        term_program: Option<&str>,
        term: Option<&str>,
        iterm_session_id: Option<&str>,
    ) -> Self {
        if let Some(raw) = override_val.map(str::trim).filter(|s| !s.is_empty()) {
            match raw.to_ascii_lowercase().as_str() {
                "kitty" => return Self::Kitty,
                "iterm2" | "iterm" => return Self::ITerm2,
                "quadrant" | "off" | "none" | "fallback" => return Self::None,
                _ => {}
            }
        }

        // 多路复用器（tmux / screen）默认回退通用四分块，避免 passthrough 关闭或分屏错位。
        let in_multiplexer = tmux.is_some_and(|v| !v.is_empty()) || sty.is_some_and(|v| !v.is_empty());
        if in_multiplexer {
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
            set_px(grid, 6, 2, c3);
            set_px(grid, 11, 1, c3);
            set_px(grid, 12, 1, c3);
            set_px(grid, 17, 2, c3);
            fill_row(grid, 3, 6, 8, c2);
            fill_row(grid, 3, 10, 14, c3);
            fill_row(grid, 3, 16, 18, c2);
            fill_row(grid, 4, 6, 18, c2);
            set_px(grid, 8, 4, c1);
            set_px(grid, 15, 4, c1);
            fill_row(grid, 5, 6, 18, c1);
            set_px(grid, 11, 5, theme::AVATAR_IVORY);
            set_px(grid, 12, 5, c3);
            fill_row(grid, 6, 6, 18, c2);
        }
        AvatarSpriteKind::Antenna => {
            fill_row(grid, 2, 10, 14, pal.accent);
            fill_row(grid, 3, 10, 14, pal.accent);
            set_px(grid, 11, 2, theme::AVATAR_IVORY);
            fill_row(grid, 4, 11, 13, pal.dark);
            fill_row(grid, 5, 11, 13, pal.dark);
            fill_row(grid, 6, 10, 14, pal.light);
        }
        AvatarSpriteKind::TwinEar => {
            fill_row(grid, 3, 5, 7, pal.light);
            fill_row(grid, 3, 17, 19, pal.light);
            fill_row(grid, 4, 5, 8, pal.light);
            set_px(grid, 6, 4, pal.dark);
            fill_row(grid, 4, 16, 19, pal.light);
            set_px(grid, 17, 4, pal.dark);
            fill_row(grid, 5, 5, 9, pal.mid);
            set_px(grid, 5, 5, pal.light);
            set_px(grid, 6, 5, pal.dark);
            set_px(grid, 7, 5, pal.dark);
            fill_row(grid, 5, 15, 19, pal.mid);
            set_px(grid, 18, 5, pal.light);
            set_px(grid, 16, 5, pal.dark);
            set_px(grid, 17, 5, pal.dark);
            fill_row(grid, 6, 5, 19, pal.light);
        }
        AvatarSpriteKind::Dome => {
            fill_row(grid, 4, 9, 15, pal.light);
            fill_row(grid, 5, 7, 17, pal.light);
            fill_row(grid, 6, 6, 18, pal.mid);
            fill_row(grid, 5, 9, 12, theme::AVATAR_IVORY);
            set_px(grid, 8, 6, theme::AVATAR_IVORY);
        }
        AvatarSpriteKind::Visor => {
            fill_row(grid, 4, 8, 16, pal.light);
            fill_row(grid, 5, 6, 18, pal.light);
            fill_row(grid, 6, 5, 19, pal.mid);
            fill_row(grid, 7, 4, 20, pal.dark);
            for y in 10..15 {
                set_px(grid, 3, y, pal.dark);
                set_px(grid, 20, y, pal.dark);
                if y == 11 || y == 12 {
                    set_px(grid, 3, y, pal.accent);
                    set_px(grid, 20, y, pal.accent);
                }
            }
        }
        AvatarSpriteKind::Square => {
            fill_row(grid, 6, 5, 19, pal.light);
            fill_row(grid, 7, 4, 20, pal.light);
            fill_row(grid, 7, 6, 18, pal.mid);
            set_px(grid, 3, 11, pal.dark);
            set_px(grid, 3, 12, pal.light);
            set_px(grid, 20, 11, pal.dark);
            set_px(grid, 20, 12, pal.dark);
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
        for y in 10..15 {
            fill_row(grid, y, 5, 19, theme::AVATAR_PUPIL);
        }
        match state {
            AgentVisualState::Idle => {
                fill_row(grid, 12, 8, 16, pal.dark);
            }
            AgentVisualState::Error => {
                for d in 0..3 {
                    set_px(grid, 7 + d, 11 + d, pal.light);
                    set_px(grid, 9 - d, 11 + d, pal.light);
                    set_px(grid, 14 + d, 11 + d, pal.light);
                    set_px(grid, 16 - d, 11 + d, pal.light);
                }
            }
            AgentVisualState::Busy => match busy_phase {
                1 => {
                    // 护目镜光斑轻微右移
                    set_px(grid, 8, 11, theme::AVATAR_IVORY);
                    set_px(grid, 9, 11, pal.light);
                    fill_row(grid, 12, 10, 12, pal.light);
                    fill_row(grid, 12, 14, 16, pal.light);
                    set_px(grid, 17, 11, theme::AVATAR_IVORY);
                }
                2 => {
                    // 护目镜横向微闪扫描线
                    fill_row(grid, 12, 7, 17, pal.light);
                    set_px(grid, 11, 12, theme::AVATAR_IVORY);
                    set_px(grid, 12, 12, theme::AVATAR_IVORY);
                }
                3 => {
                    // 护目镜光斑轻微左移
                    set_px(grid, 6, 11, theme::AVATAR_IVORY);
                    fill_row(grid, 12, 8, 10, pal.light);
                    fill_row(grid, 12, 12, 14, pal.light);
                    set_px(grid, 15, 11, theme::AVATAR_IVORY);
                }
                _ => {
                    set_px(grid, 7, 11, theme::AVATAR_IVORY);
                    set_px(grid, 8, 11, pal.light);
                    set_px(grid, 7, 12, pal.light);
                    fill_row(grid, 12, 9, 11, pal.light);
                    fill_row(grid, 12, 13, 15, pal.light);
                    set_px(grid, 16, 11, theme::AVATAR_IVORY);
                }
            },
            AgentVisualState::NeedsYou => {
                set_px(grid, 7, 11, theme::AVATAR_IVORY);
                set_px(grid, 8, 11, pal.light);
                fill_row(grid, 12, 9, 11, pal.light);
                fill_row(grid, 12, 13, 15, pal.light);
                set_px(grid, 16, 11, theme::AVATAR_IVORY);
            }
        }
        return;
    }

    match state {
        AgentVisualState::Idle => {
            fill_row(grid, 12, 7, 10, theme::AVATAR_PUPIL);
            fill_row(grid, 12, 14, 17, theme::AVATAR_PUPIL);
            set_px(grid, 8, 13, pal.dark);
            set_px(grid, 15, 13, pal.dark);
        }
        AgentVisualState::Error => {
            for ox in [7usize, 14] {
                set_px(grid, ox, 10, theme::AVATAR_PUPIL);
                set_px(grid, ox + 2, 10, theme::AVATAR_PUPIL);
                set_px(grid, ox + 1, 11, theme::AVATAR_PUPIL);
                set_px(grid, ox, 12, theme::AVATAR_PUPIL);
                set_px(grid, ox + 2, 12, theme::AVATAR_PUPIL);
            }
            fill_row(grid, 14, 10, 14, theme::AVATAR_PUPIL);
        }
        AgentVisualState::Busy if busy_phase == 2 => {
            // 第 2 帧轻眨眼
            fill_row(grid, 12, 7, 10, theme::AVATAR_PUPIL);
            fill_row(grid, 12, 14, 17, theme::AVATAR_PUPIL);
            set_px(grid, 11, 14, pal.dark);
            set_px(grid, 12, 14, pal.dark);
            set_px(grid, 6, 13, blush);
            set_px(grid, 17, 13, blush);
        }
        AgentVisualState::Busy | AgentVisualState::NeedsYou => {
            // 眼神微动：phase 1 右偏 1px，phase 3 左偏 1px，其余居中
            let (left_ox, right_ox) = if state == AgentVisualState::Busy {
                match busy_phase {
                    1 => (8usize, 15usize),
                    3 => (6usize, 13usize),
                    _ => (7usize, 14usize),
                }
            } else {
                (7usize, 14usize)
            };
            for ox in [left_ox, right_ox] {
                for y in 10..=13 {
                    fill_row(grid, y, ox, ox + 3, theme::AVATAR_PUPIL);
                }
                set_px(grid, ox, 10, theme::AVATAR_IVORY);
                set_px(grid, ox + 1, 10, theme::AVATAR_IVORY);
                set_px(grid, ox, 11, theme::AVATAR_IVORY);
                set_px(grid, ox + 2, 13, pal.dark);
            }
            set_px(grid, 11, 14, pal.dark);
            set_px(grid, 12, 14, pal.dark);
            set_px(grid, 6, 13, blush);
            set_px(grid, 17, 13, blush);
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
                // 右手微抬轻挥
                set_px(grid, 19, 17, pal.light);
                set_px(grid, 20, 16, pal.light);
                set_px(grid, 20, 17, pal.mid);
                // 左手自然垂放
                set_px(grid, 5, 18, pal.dark);
            }
            3 => {
                // 左手微抬轻挥
                set_px(grid, 4, 17, pal.light);
                set_px(grid, 3, 16, pal.light);
                set_px(grid, 3, 17, pal.mid);
                // 右手自然垂放
                set_px(grid, 18, 18, pal.dark);
            }
            _ => {
                // 双手自然垂放于躯干两侧
                set_px(grid, 5, 18, pal.dark);
                set_px(grid, 18, 18, pal.dark);
            }
        },
        AgentVisualState::NeedsYou => {
            // 右手轻举招手吸引注意
            let lift = usize::from(warn_alt);
            let hand_y = 16usize.saturating_sub(lift);
            set_px(grid, 19, hand_y + 1, pal.mid);
            set_px(grid, 20, hand_y, pal.light);
            set_px(grid, 20, hand_y + 1, pal.mid);
        }
        AgentVisualState::Idle | AgentVisualState::Error => {}
    }
}

/// 构建 `24×24` 精绘原生像素画布（透明背景为 `None`，自动带 1px 深色轮廓描边）。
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

    // 1. 圆润 Chibi 头部（y=7..=16）+ 紧凑小躯干与小脚（y=17..=20）
    fill_row(&mut grid, 7, 6, 18, pal.light);
    fill_row(&mut grid, 8, 5, 19, pal.light);
    fill_row(&mut grid, 8, 7, 17, pal.mid);
    for y in 9..15 {
        fill_row(&mut grid, y, 4, 20, pal.mid);
        set_px(&mut grid, 4, y, pal.light);
        if y < 12 {
            set_px(&mut grid, 5, y, pal.light);
        }
        set_px(&mut grid, 19, y, pal.dark);
    }
    fill_row(&mut grid, 15, 5, 19, pal.mid);
    set_px(&mut grid, 5, 15, pal.dark);
    set_px(&mut grid, 18, 15, pal.dark);
    fill_row(&mut grid, 16, 6, 18, pal.dark);

    // 紧凑小躯干与小脚
    fill_row(&mut grid, 17, 7, 17, pal.dark);
    fill_row(&mut grid, 18, 6, 18, pal.mid);
    set_px(&mut grid, 6, 18, pal.dark);
    set_px(&mut grid, 17, 18, pal.dark);
    fill_row(&mut grid, 19, 6, 18, pal.dark);
    fill_row(&mut grid, 20, 7, 10, pal.dark);
    fill_row(&mut grid, 20, 14, 17, pal.dark);

    // 2. 头饰
    apply_native_headgear(&mut grid, sprite, pal, state);

    // 3. 眼部微动效
    draw_native_eyes(&mut grid, sprite, pal, state, busy_phase);

    // 4. 两侧小手微动效
    draw_native_hands(&mut grid, pal, state, frame);

    // 5. 自动 1px 深色轮廓描边
    let mut out = apply_outline(&grid, outline_color_for(pal.dark));

    // 6. 描边外状态微点缀（Busy 右下角小星芒呼吸 / NeedsYou 右上角 `!`）
    if state == AgentVisualState::Busy && (busy_phase == 0 || busy_phase == 2) {
        set_px(&mut out, 21, 20, pal.accent);
        set_px(&mut out, 20, 21, pal.accent);
        set_px(&mut out, 21, 21, theme::AVATAR_IVORY);
        set_px(&mut out, 22, 21, pal.accent);
        set_px(&mut out, 21, 22, pal.accent);
    } else if state == AgentVisualState::NeedsYou {
        let (c_left, c_right) = if warn_alt {
            (theme::AVATAR_IVORY, theme::AVATAR_AMBER_3)
        } else {
            (theme::AVATAR_AMBER_3, theme::AVATAR_AMBER_2)
        };
        for y in 1..=4 {
            set_px(&mut out, 21, y, c_left);
            set_px(&mut out, 22, y, c_right);
        }
        set_px(&mut out, 21, 6, c_left);
        set_px(&mut out, 22, 6, c_right);
    }

    out
}

fn color_to_rgba(color: Option<Color>) -> [u8; 4] {
    match color {
        Some(Color::Rgb(r, g, b)) => [r, g, b, 255],
        _ => [0, 0, 0, 0],
    }
}

/// 将 `24×24` 像素画布编码为原始 32 位 RGBA 字节（共 `2304` 字节）。
#[must_use]
pub fn build_native_rgba(
    sprite: AvatarSpriteKind,
    tone: AvatarTone,
    state: AgentVisualState,
    frame: u8,
) -> [u8; NATIVE_AVATAR_SIZE * NATIVE_AVATAR_SIZE * 4] {
    let grid = build_native_grid(sprite, tone, state, frame);
    let mut out = [0u8; NATIVE_AVATAR_SIZE * NATIVE_AVATAR_SIZE * 4];
    for (y, row) in grid.iter().enumerate() {
        for (x, &cell) in row.iter().enumerate() {
            let off = (y * NATIVE_AVATAR_SIZE + x) * 4;
            let rgba = color_to_rgba(cell);
            out[off..off + 4].copy_from_slice(&rgba);
        }
    }
    out
}

/// 生成删除全部 Kitty 图形放置的静默指令（`q=2` 禁止终端回包污染输入流）。
#[must_use]
pub const fn kitty_clear_sequence() -> &'static [u8] {
    b"\x1b_Ga=d,d=A,q=2\x1b\\"
}

/// 编码单个 Kitty Graphics Protocol 放置序列（原始 RGBA，单块传输无需分片）。
#[must_use]
pub fn encode_kitty_placement(p: &NativeAvatarPlacement) -> String {
    let rgba = build_native_rgba(p.sprite, p.tone, p.state, p.frame);
    let payload = base64::engine::general_purpose::STANDARD.encode(rgba);
    let row = p.rect.y.saturating_add(1);
    let col = p.rect.x.saturating_add(1);
    format!(
        "\x1b[{row};{col}H\x1b_Ga=T,f=32,s={NATIVE_AVATAR_SIZE},v={NATIVE_AVATAR_SIZE},c={},r={},C=1,q=2;{payload}\x1b\\",
        p.rect.width, p.rect.height
    )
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

/// 零依赖无压缩 PNG 编码器（RFC 2083 + RFC 1950 stored DEFLATE block，专供 `24×24` RGBA）。
#[must_use]
pub fn encode_rgba_png(rgba: &[u8; NATIVE_AVATAR_SIZE * NATIVE_AVATAR_SIZE * 4]) -> Vec<u8> {
    let stride = NATIVE_AVATAR_SIZE * 4;
    let mut raw = Vec::with_capacity(NATIVE_AVATAR_SIZE * (stride + 1));
    for y in 0..NATIVE_AVATAR_SIZE {
        raw.push(0); // filter type 0 (None)
        let start = y * stride;
        raw.extend_from_slice(&rgba[start..start + stride]);
    }

    // Stored zlib block (2328 bytes < 65535)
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
    let dim = u32::try_from(NATIVE_AVATAR_SIZE).unwrap_or(24).to_be_bytes();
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

/// 编码单个 iTerm2 Inline Images（OSC 1337）放置序列。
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
    fn protocol_detection_handles_modern_multiplexer_and_overrides() {
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(None, None, None, None, Some("ghostty"), None, None),
            NativeGraphicsProtocol::Kitty
        );
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(None, None, None, Some("1"), None, None, None),
            NativeGraphicsProtocol::Kitty
        );
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(None, None, None, None, Some("WezTerm"), None, None),
            NativeGraphicsProtocol::Kitty
        );
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(None, None, None, None, Some("iTerm.app"), None, None),
            NativeGraphicsProtocol::ITerm2
        );
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(None, Some("/tmp/tmux-1000/default"), None, None, Some("ghostty"), None, None),
            NativeGraphicsProtocol::None
        );
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(None, None, None, None, Some("Apple_Terminal"), Some("xterm-256color"), None),
            NativeGraphicsProtocol::None
        );
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(Some("quadrant"), None, None, Some("1"), Some("ghostty"), None, None),
            NativeGraphicsProtocol::None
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
                            "原生 24×24 造型 {:?} 与 {:?} 在 {:?} 状态第 {frame} 帧撞图",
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
    fn native_png_encoder_produces_valid_png_chunks() {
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
        assert!(first_out.contains("a=T,f=32,s=24,v=24,c=4,r=2,C=1,q=2;"));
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
