//! 现代终端 `16×16` 原生真彩像素精灵引擎（路线 3：Kitty Graphics / iTerm2 Inline Images）。
//!
//! 设计契约：
//! - 零新增第三方 crate 依赖：Kitty 走原始 RGBA (`f=32,s=16,v=16`)，iTerm2 内置极简无压缩
//!   PNG 编码器（CRC-32 + Adler-32 + stored DEFLATE），复用已有的 `base64` crate；
//! - 自动环境探测：在 Ghostty / Kitty / `WezTerm` 启用 Kitty 协议，在 iTerm2 启用 OSC 1337，
//!   在 tmux / GNU screen / macOS Terminal / 通用 SSH 等环境自动回退为 [`super::avatar`] 的
//!   `16×8` 四分块方案；亦支持通过 `PONY_TUI_AVATAR_PROTOCOL`（`auto|kitty|iterm2|quadrant|off`）显式覆写；
//! - 与 DEC 2026 同步输出（`draw_synchronized_with_post`）协同：在单帧内先绘制 TUI 文本缓冲，
//!   再原子写入原生像素覆盖层，并用 `DECSC/DECRC`（`\x1b7` / `\x1b8`）保护光标位置；
//! - 零残留契约：切出工坊模式、弹出模态层、终端缩窄或退出 TUI 时，自动清理已放置的 Kitty 图像。

use std::io;

use base64::Engine as _;
use ratatui::layout::Rect;
use ratatui::style::Color;

use crate::tui::studio::avatar::{AvatarSpriteKind, AvatarTone, PixelPalette, palette_for};
use crate::tui::studio::state::AgentVisualState;
use crate::tui::theme;

/// 原生像素精灵边长（16×16 正方形真彩像素）。
pub const NATIVE_AVATAR_SIZE: usize = 16;
/// 原生精灵在终端中占用的显示列数（居中于 `8×5` 头像槽内，6×3 呈 1:1 正方形）。
pub const NATIVE_AVATAR_COLS: u16 = 6;
/// 原生精灵在终端中占用的显示行数。
pub const NATIVE_AVATAR_ROWS: u16 = 3;

/// 终端原生图形协议类型。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum NativeGraphicsProtocol {
    /// 不启用原生图形协议，走通用 `16×8` 四分块字符渲染。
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

fn apply_native_headgear(
    grid: &mut NativeGrid,
    sprite: AvatarSpriteKind,
    pal: PixelPalette,
    state: AgentVisualState,
    body_y: usize,
) {
    let top_1 = body_y.saturating_sub(1);
    let top_2 = body_y.saturating_sub(2);
    let top_3 = body_y.saturating_sub(3);
    match sprite {
        AvatarSpriteKind::Crown => {
            let crown_c = if state == AgentVisualState::Busy {
                theme::AVATAR_AMBER_2
            } else {
                pal.light
            };
            let tip_c = if state == AgentVisualState::Busy {
                theme::AVATAR_AMBER_3
            } else {
                pal.light
            };
            set_px(grid, 4, top_3, crown_c);
            set_px(grid, 8, top_3, tip_c);
            set_px(grid, 12, top_3, crown_c);
            fill_row(grid, top_2, 4, 6, crown_c);
            fill_row(grid, top_2, 7, 10, tip_c);
            fill_row(grid, top_2, 11, 13, crown_c);
            fill_row(grid, top_1, 4, 13, crown_c);
        }
        AvatarSpriteKind::Antenna => {
            fill_row(grid, top_3, 7, 9, pal.accent);
            fill_row(grid, top_2, 7, 9, pal.accent);
            fill_row(grid, top_1, 7, 9, pal.dark);
        }
        AvatarSpriteKind::TwinEar => {
            fill_row(grid, top_3, 2, 4, pal.light);
            fill_row(grid, top_3, 12, 14, pal.light);
            fill_row(grid, top_2, 2, 5, pal.light);
            fill_row(grid, top_2, 11, 14, pal.light);
            set_px(grid, 2, top_1, pal.light);
            set_px(grid, 3, top_1, pal.mid);
            fill_row(grid, top_1, 4, 6, pal.light);
            fill_row(grid, top_1, 10, 12, pal.light);
            set_px(grid, 12, top_1, pal.mid);
            set_px(grid, 13, top_1, pal.light);
            set_px(grid, 2, body_y, pal.dark);
            set_px(grid, 13, body_y, pal.dark);
        }
        AvatarSpriteKind::Dome => {
            fill_row(grid, top_2, 5, 11, pal.light);
            fill_row(grid, top_1, 4, 12, pal.light);
            fill_row(grid, top_1, 5, 11, pal.mid);
        }
        AvatarSpriteKind::Visor => {
            fill_row(grid, top_2, 4, 12, pal.light);
            fill_row(grid, top_1, 3, 13, pal.light);
            fill_row(grid, top_1, 5, 11, pal.mid);
            fill_row(grid, body_y, 2, 14, pal.dark);
        }
        AvatarSpriteKind::Square => {
            fill_row(grid, top_1, 2, 14, pal.light);
            fill_row(grid, body_y, 2, 14, pal.light);
            // 两侧机器人耳钉
            set_px(grid, 1, body_y + 2, pal.dark);
            set_px(grid, 1, body_y + 3, pal.dark);
            set_px(grid, 14, body_y + 2, pal.dark);
            set_px(grid, 14, body_y + 3, pal.dark);
        }
    }
}

#[expect(clippy::fn_params_excessive_bools, reason = "内部渲染辅助：单布尔眨眼态开关")]
fn draw_native_eyes(
    grid: &mut NativeGrid,
    sprite: AvatarSpriteKind,
    pal: PixelPalette,
    state: AgentVisualState,
    blink: bool,
    body_y: usize,
) {
    if sprite == AvatarSpriteKind::Visor {
        // 4px 高的宽护目镜面罩
        for y in (body_y + 1)..=(body_y + 4) {
            fill_row(grid, y, 3, 13, theme::AVATAR_PUPIL);
            set_px(grid, 2, y, pal.dark);
            set_px(grid, 13, y, pal.dark);
        }
        match state {
            AgentVisualState::Idle => {
                fill_row(grid, body_y + 2, 5, 11, pal.dark);
            }
            AgentVisualState::Error => {
                fill_row(grid, body_y + 2, 4, 6, pal.light);
                fill_row(grid, body_y + 2, 10, 12, pal.light);
                fill_row(grid, body_y + 3, 5, 7, pal.light);
                fill_row(grid, body_y + 3, 9, 11, pal.light);
            }
            AgentVisualState::Busy | AgentVisualState::NeedsYou => {
                if blink {
                    fill_row(grid, body_y + 2, 4, 12, pal.light);
                } else {
                    fill_row(grid, body_y + 2, 4, 6, pal.light);
                    fill_row(grid, body_y + 3, 4, 6, pal.light);
                    set_px(grid, 10, body_y + 2, theme::AVATAR_IVORY);
                }
            }
        }
        return;
    }

    let eye_y = body_y + 2;
    match state {
        AgentVisualState::Idle => {
            fill_row(grid, eye_y + 1, 5, 7, theme::AVATAR_PUPIL);
            fill_row(grid, eye_y + 1, 9, 11, theme::AVATAR_PUPIL);
        }
        AgentVisualState::Error => {
            set_px(grid, 5, eye_y, theme::AVATAR_PUPIL);
            set_px(grid, 6, eye_y + 1, theme::AVATAR_PUPIL);
            set_px(grid, 6, eye_y, theme::AVATAR_PUPIL);
            set_px(grid, 5, eye_y + 1, theme::AVATAR_PUPIL);
            set_px(grid, 9, eye_y, theme::AVATAR_PUPIL);
            set_px(grid, 10, eye_y + 1, theme::AVATAR_PUPIL);
            set_px(grid, 10, eye_y, theme::AVATAR_PUPIL);
            set_px(grid, 9, eye_y + 1, theme::AVATAR_PUPIL);
            fill_row(grid, eye_y + 3, 6, 10, theme::AVATAR_PUPIL);
        }
        AgentVisualState::Busy | AgentVisualState::NeedsYou => {
            if blink {
                fill_row(grid, eye_y + 1, 5, 7, theme::AVATAR_PUPIL);
                fill_row(grid, eye_y + 1, 9, 11, theme::AVATAR_PUPIL);
            } else {
                // 2×3 灵动像素眼（顶行高光眼白 + 侧瞳孔 + 下瞳孔）
                fill_row(grid, eye_y, 5, 7, theme::AVATAR_IVORY);
                set_px(grid, 5, eye_y + 1, theme::AVATAR_IVORY);
                set_px(grid, 6, eye_y + 1, theme::AVATAR_PUPIL);
                fill_row(grid, eye_y + 2, 5, 7, theme::AVATAR_PUPIL);

                fill_row(grid, eye_y, 9, 11, theme::AVATAR_IVORY);
                set_px(grid, 9, eye_y + 1, theme::AVATAR_IVORY);
                set_px(grid, 10, eye_y + 1, theme::AVATAR_PUPIL);
                fill_row(grid, eye_y + 2, 9, 11, theme::AVATAR_PUPIL);
            }
        }
    }
}

/// 构建 `16×16` 原生像素画布（透明背景为 `None`）。
#[must_use]
pub(crate) fn build_native_grid(
    sprite: AvatarSpriteKind,
    tone: AvatarTone,
    state: AgentVisualState,
    frame: u8,
) -> NativeGrid {
    let pal = palette_for(tone, state);
    let active_phase = state.animates_avatar() && (frame % 2 == 1);
    let hop = usize::from(state == AgentVisualState::Busy && active_phase);
    let blink = state == AgentVisualState::Busy && active_phase;

    let mut grid: NativeGrid = [[None; NATIVE_AVATAR_SIZE]; NATIVE_AVATAR_SIZE];

    // 1. 圆角 3 阶躯干（body_y = 4 - hop，躯干高 9px，双脚高 2px）
    let body_y = 4usize.saturating_sub(hop);
    fill_row(&mut grid, body_y, 3, 13, pal.light);
    fill_row(&mut grid, body_y + 1, 2, 14, pal.light);
    fill_row(&mut grid, body_y + 1, 4, 12, pal.mid);
    for dy in 2..=5 {
        fill_row(&mut grid, body_y + dy, 2, 14, pal.mid);
        set_px(&mut grid, 2, body_y + dy, pal.light);
        set_px(&mut grid, 13, body_y + dy, pal.light);
    }
    fill_row(&mut grid, body_y + 6, 2, 14, pal.mid);
    set_px(&mut grid, 2, body_y + 6, pal.dark);
    set_px(&mut grid, 13, body_y + 6, pal.dark);
    fill_row(&mut grid, body_y + 7, 2, 14, pal.dark);
    set_px(&mut grid, 4, body_y + 7, pal.mid);
    set_px(&mut grid, 11, body_y + 7, pal.mid);
    fill_row(&mut grid, body_y + 8, 3, 13, pal.dark);

    // 2. 头饰
    apply_native_headgear(&mut grid, sprite, pal, state, body_y);

    // 3. 眼部表情
    draw_native_eyes(&mut grid, sprite, pal, state, blink, body_y);

    // 4. 双脚
    let foot_y = (body_y + 9).min(NATIVE_AVATAR_SIZE - 2);
    fill_row(&mut grid, foot_y, 4, 7, pal.dark);
    fill_row(&mut grid, foot_y, 9, 12, pal.dark);
    fill_row(&mut grid, foot_y + 1, 4, 7, pal.dark);
    fill_row(&mut grid, foot_y + 1, 9, 12, pal.dark);

    // 5. 动态点缀：Busy 右下角星芒 / NeedsYou 右上角呼吸 `!`
    if state == AgentVisualState::Busy && active_phase {
        set_px(&mut grid, 14, 13, pal.accent);
        set_px(&mut grid, 15, 14, pal.accent);
    } else if state == AgentVisualState::NeedsYou {
        let mark_c = if active_phase {
            theme::AVATAR_IVORY
        } else {
            theme::AVATAR_AMBER_3
        };
        fill_row(&mut grid, 0, 14, 16, mark_c);
        fill_row(&mut grid, 1, 14, 16, mark_c);
        fill_row(&mut grid, 2, 14, 16, mark_c);
        fill_row(&mut grid, 4, 14, 16, mark_c);
    }

    grid
}

fn color_to_rgba(color: Option<Color>) -> [u8; 4] {
    match color {
        Some(Color::Rgb(r, g, b)) => [r, g, b, 255],
        _ => [0, 0, 0, 0],
    }
}

/// 将 `16×16` 像素画布编码为原始 32 位 RGBA 字节（共 `1024` 字节）。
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

/// 零依赖无压缩 PNG 编码器（RFC 2083 + RFC 1950 stored DEFLATE block，专供 `16×16` RGBA）。
#[must_use]
pub fn encode_rgba_png_16x16(rgba: &[u8; NATIVE_AVATAR_SIZE * NATIVE_AVATAR_SIZE * 4]) -> Vec<u8> {
    let stride = NATIVE_AVATAR_SIZE * 4;
    let mut raw = Vec::with_capacity(NATIVE_AVATAR_SIZE * (stride + 1));
    for y in 0..NATIVE_AVATAR_SIZE {
        raw.push(0); // filter type 0 (None)
        let start = y * stride;
        raw.extend_from_slice(&rgba[start..start + stride]);
    }

    // Stored zlib block (1040 bytes < 65535)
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
    let dim = u32::try_from(NATIVE_AVATAR_SIZE).unwrap_or(16).to_be_bytes();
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
    let png = encode_rgba_png_16x16(&rgba);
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
        // tmux 下默认安全回退为通用四分块
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(None, Some("/tmp/tmux-1000/default"), None, None, Some("ghostty"), None, None),
            NativeGraphicsProtocol::None
        );
        // macOS Terminal.app 自动回退
        assert_eq!(
            NativeGraphicsProtocol::detect_from_vars(None, None, None, None, Some("Apple_Terminal"), Some("xterm-256color"), None),
            NativeGraphicsProtocol::None
        );
        // 显式环境变量覆写优先级最高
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
            for frame in [0u8, 1u8] {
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
    fn native_png_encoder_produces_valid_png_chunks() {
        let rgba = build_native_rgba(
            AvatarSpriteKind::Crown,
            AvatarTone::Jade,
            AgentVisualState::Busy,
            0,
        );
        let png = encode_rgba_png_16x16(&rgba);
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

        // 首次绘制：发送清屏 + 放置序列并包裹光标保存/恢复
        let wrote = flush_native_avatars(&mut sink, NativeGraphicsProtocol::Kitty, &[placement], &mut last)
            .expect("flush first frame");
        assert!(wrote);
        let first_out = String::from_utf8(sink.clone()).expect("utf8");
        assert!(first_out.starts_with("\x1b7"));
        assert!(first_out.contains("\x1b_Ga=d,d=A,q=2\x1b\\"));
        assert!(first_out.contains("a=T,f=32,s=16,v=16,c=6,r=3,C=1,q=2;"));
        assert!(first_out.ends_with("\x1b8"));

        // 相同帧：零写入
        sink.clear();
        let wrote_again = flush_native_avatars(&mut sink, NativeGraphicsProtocol::Kitty, &[placement], &mut last)
            .expect("flush unchanged");
        assert!(!wrote_again);
        assert!(sink.is_empty());

        // 切出工坊模式（pending 为空）：自动发送清屏指令清除残留
        let cleared = flush_native_avatars(&mut sink, NativeGraphicsProtocol::Kitty, &[], &mut last)
            .expect("flush empty");
        assert!(cleared);
        assert!(last.is_empty());
        let clear_out = String::from_utf8(sink).expect("utf8");
        assert!(clear_out.contains("\x1b_Ga=d,d=A,q=2\x1b\\"));
    }
}
