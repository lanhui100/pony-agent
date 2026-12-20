//! 16×8 四分块字符（`▘▝▖▗▚▞▛▜▙▟▀▄▌▐█`）逐格高密像素头像引擎（路线 1B：全终端通用版）。
//!
//! 终端每个字符格用 Unicode 1.1 标准 Block Elements（U+2580..U+259F）切分为 `2×2` 共 4 个子像素：
//! - 每格支持 2 种独立真彩（`fg` + `bg`），精灵设计按 `2×2` 格边界对齐以消除串色；
//! - 画布尺寸为 **16×10 逻辑像素**（占用 **8 列 × 5 行** 字符格，与 `CARD_HEIGHT = 5` 完全契合），
//!   常规帧精灵落在 `y = 1..=8`（有效高度 8px），顶部与底部各保留 1px（半行）透明留白，
//!   既保持卡片呼吸感，又将细节密度相对原 `6×6` 提升近 3 倍；
//! - 100% 兼容 SSH / tmux / macOS Terminal / Windows Terminal，零图片协议依赖；
//! - 在支持 Kitty / iTerm2 图形协议的现代终端中，会由 [`super::avatar_native`] 自动升级为
//!   `16×16` 原生真彩像素精灵，本模块作为零降级成本的通用回退层。
//! - 所有颜色均来自 [`crate::tui::theme`]（零蓝色）。

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use crate::tui::studio::state::{AgentRoleKind, AgentVisualState};
use crate::tui::theme;

/// 头像逻辑像素宽度（列，必须为偶数以便两两合成四分块字符）。
pub const AVATAR_PIXEL_WIDTH: usize = 16;
/// 头像逻辑像素高度（行，必须为偶数；上下各留 1px 透明半行边距，有效精灵高 8px）。
pub const AVATAR_PIXEL_HEIGHT: usize = 10;
/// 头像在终端中占用的显示列数（每列 2 子像素）。
pub const AVATAR_COLS: usize = AVATAR_PIXEL_WIDTH / 2;
/// 头像在终端中占用的显示行数（每行 2 子像素，占满 5 行卡片并以透明边留白）。
pub const AVATAR_ROWS: usize = AVATAR_PIXEL_HEIGHT / 2;

/// Unicode 1.1 标准四分块查找表：bit0=左上(TL), bit1=右上(TR), bit2=左下(BL), bit3=右下(BR)。
const QUADRANT_CHARS: [&str; 16] = [
    " ", "▘", "▝", "▀", "▖", "▌", "▞", "▛", "▗", "▚", "▐", "▜", "▄", "▙", "▟", "█",
];

/// 6 套同一几何家族的像素剪影，用于区分个体。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AvatarSpriteKind {
    /// 主理专属皇冠款。
    Crown,
    /// 单天线款。
    Antenna,
    /// 双耳款。
    TwinEar,
    /// 圆顶款。
    Dome,
    /// 宽护目镜款。
    Visor,
    /// 经典方顶款。
    Square,
}

const NON_LEAD_SPRITES: [AvatarSpriteKind; 5] = [
    AvatarSpriteKind::Antenna,
    AvatarSpriteKind::TwinEar,
    AvatarSpriteKind::Dome,
    AvatarSpriteKind::Visor,
    AvatarSpriteKind::Square,
];

/// 正常忙碌态使用的 3 套非蓝莫兰迪 3 阶主色调。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AvatarTone {
    /// 翡翠绿（主理默认）。
    Jade,
    /// 青苔橄榄绿。
    Moss,
    /// 暖梅玫瑰灰。
    Mauve,
}

const NON_LEAD_TONES: [AvatarTone; 3] = [AvatarTone::Jade, AvatarTone::Moss, AvatarTone::Mauve];

/// 稳定 FNV-1a 32 位哈希：跨进程、跨平台确定性分配个体造型与主色调。
fn stable_hash(input: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in input.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// 按身份与个体键确定性映射像素造型（主理固定皇冠款）。
#[must_use]
pub fn sprite_for_agent(role: AgentRoleKind, agent_key: &str) -> AvatarSpriteKind {
    if role == AgentRoleKind::Lead {
        return AvatarSpriteKind::Crown;
    }
    let len = u32::try_from(NON_LEAD_SPRITES.len()).unwrap_or(1);
    let idx = usize::try_from(stable_hash(agent_key) % len).unwrap_or(0);
    NON_LEAD_SPRITES[idx]
}

/// 按身份与个体键确定性映射忙碌态主色调（主理固定翡翠绿）。
#[must_use]
pub fn tone_for_agent(role: AgentRoleKind, agent_key: &str) -> AvatarTone {
    if role == AgentRoleKind::Lead {
        return AvatarTone::Jade;
    }
    let len = u32::try_from(NON_LEAD_TONES.len()).unwrap_or(1);
    let idx = usize::try_from((stable_hash(agent_key) >> 8) % len).unwrap_or(0);
    NON_LEAD_TONES[idx]
}

/// 3 阶像素调色板 + 点睛色（四分块与原生 16×16 精灵共用单一真值源）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct PixelPalette {
    pub(crate) dark: Color,
    pub(crate) mid: Color,
    pub(crate) light: Color,
    pub(crate) accent: Color,
}

pub(crate) fn palette_for(tone: AvatarTone, state: AgentVisualState) -> PixelPalette {
    match state {
        AgentVisualState::NeedsYou => PixelPalette {
            dark: theme::AVATAR_AMBER_1,
            mid: theme::AVATAR_AMBER_2,
            light: theme::AVATAR_AMBER_3,
            accent: theme::AVATAR_IVORY,
        },
        AgentVisualState::Error => PixelPalette {
            dark: theme::AVATAR_CORAL_1,
            mid: theme::AVATAR_CORAL_2,
            light: theme::AVATAR_CORAL_3,
            accent: theme::AVATAR_CORAL_3,
        },
        AgentVisualState::Idle => PixelPalette {
            dark: theme::AVATAR_IDLE_1,
            mid: theme::AVATAR_IDLE_2,
            light: theme::AVATAR_IDLE_3,
            accent: theme::AVATAR_IDLE_3,
        },
        AgentVisualState::Busy => match tone {
            AvatarTone::Jade => PixelPalette {
                dark: theme::AVATAR_JADE_1,
                mid: theme::AVATAR_JADE_2,
                light: theme::AVATAR_JADE_3,
                accent: theme::AVATAR_AMBER_2,
            },
            AvatarTone::Moss => PixelPalette {
                dark: theme::AVATAR_MOSS_1,
                mid: theme::AVATAR_MOSS_2,
                light: theme::AVATAR_MOSS_3,
                accent: theme::AVATAR_AMBER_3,
            },
            AvatarTone::Mauve => PixelPalette {
                dark: theme::AVATAR_MAUVE_1,
                mid: theme::AVATAR_MAUVE_2,
                light: theme::AVATAR_MAUVE_3,
                accent: theme::AVATAR_AMBER_3,
            },
        },
    }
}

pub type PixelGrid = [[Option<Color>; AVATAR_PIXEL_WIDTH]; AVATAR_PIXEL_HEIGHT];

fn set_px(grid: &mut PixelGrid, x: usize, y: usize, color: Color) {
    if x < AVATAR_PIXEL_WIDTH && y < AVATAR_PIXEL_HEIGHT {
        grid[y][x] = Some(color);
    }
}

fn clear_px(grid: &mut PixelGrid, x: usize, y: usize) {
    if x < AVATAR_PIXEL_WIDTH && y < AVATAR_PIXEL_HEIGHT {
        grid[y][x] = None;
    }
}

fn fill_row(grid: &mut PixelGrid, y: usize, x0: usize, x1_excl: usize, color: Color) {
    for x in x0..x1_excl.min(AVATAR_PIXEL_WIDTH) {
        set_px(grid, x, y, color);
    }
}

/// 在躯干绘制完成后叠加头饰与顶轮廓削角，确保 6 套造型在 16×10 画布全状态下均可清晰分辨。
fn apply_headgear(
    grid: &mut PixelGrid,
    sprite: AvatarSpriteKind,
    pal: PixelPalette,
    state: AgentVisualState,
    body_y: usize,
) {
    let top_1 = body_y.saturating_sub(1);
    let top_2 = body_y.saturating_sub(2);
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
            // 三尖皇冠：顶尖落在 top_2，冠座落在 top_1
            set_px(grid, 3, top_2, crown_c);
            set_px(grid, 7, top_2, tip_c);
            set_px(grid, 8, top_2, tip_c);
            set_px(grid, 12, top_2, crown_c);
            fill_row(grid, top_1, 3, 13, crown_c);
            // 躯干顶缘略收圆角
            clear_px(grid, 2, body_y);
            clear_px(grid, 13, body_y);
        }
        AvatarSpriteKind::Antenna => {
            // 居中天线球 + 细杆 + 圆润肩角
            set_px(grid, 7, top_2, pal.accent);
            set_px(grid, 8, top_2, pal.accent);
            set_px(grid, 7, top_1, pal.dark);
            set_px(grid, 8, top_1, pal.dark);
            clear_px(grid, 2, body_y);
            clear_px(grid, 13, body_y);
        }
        AvatarSpriteKind::TwinEar => {
            // 左右尖耳 + 中部平缓额头
            set_px(grid, 1, top_2, pal.light);
            set_px(grid, 14, top_2, pal.light);
            fill_row(grid, top_1, 1, 3, pal.light);
            fill_row(grid, top_1, 13, 15, pal.light);
            fill_row(grid, top_1, 4, 12, pal.light);
            set_px(grid, 1, body_y, pal.dark);
            set_px(grid, 14, body_y, pal.dark);
        }
        AvatarSpriteKind::Dome => {
            // 顶部圆拱 + 两侧渐进削角，与 Square 形成明显圆润差异
            fill_row(grid, top_1, 5, 11, pal.light);
            clear_px(grid, 2, body_y);
            clear_px(grid, 3, body_y);
            clear_px(grid, 12, body_y);
            clear_px(grid, 13, body_y);
        }
        AvatarSpriteKind::Visor => {
            // 顶部头盔弧顶 + 压暗宽额帽檐
            fill_row(grid, top_1, 4, 12, pal.light);
            fill_row(grid, body_y, 2, 14, pal.dark);
        }
        AvatarSpriteKind::Square => {
            // 经典平顶方框 + 两侧耳钉
            set_px(grid, 1, body_y + 1, pal.dark);
            set_px(grid, 14, body_y + 1, pal.dark);
        }
    }
}

#[expect(clippy::fn_params_excessive_bools, reason = "内部渲染辅助：单布尔眨眼态开关")]
fn draw_eyes(
    grid: &mut PixelGrid,
    sprite: AvatarSpriteKind,
    pal: PixelPalette,
    state: AgentVisualState,
    blink: bool,
    body_y: usize,
) {
    let eye_top = body_y + 1;
    let eye_bot = body_y + 2;
    if sprite == AvatarSpriteKind::Visor {
        // 宽护目镜横带覆盖 x=2..14、两行高，保留外框明暗对比
        fill_row(grid, eye_top, 2, 14, theme::AVATAR_PUPIL);
        fill_row(grid, eye_bot, 2, 14, theme::AVATAR_PUPIL);
        match state {
            AgentVisualState::Idle => {
                fill_row(grid, eye_top, 5, 11, pal.dark);
            }
            AgentVisualState::Error => {
                fill_row(grid, eye_top, 3, 6, pal.light);
                fill_row(grid, eye_top, 10, 13, pal.light);
            }
            AgentVisualState::Busy | AgentVisualState::NeedsYou => {
                if blink {
                    fill_row(grid, eye_top, 3, 13, pal.light);
                } else {
                    fill_row(grid, eye_top, 4, 7, pal.light);
                    set_px(grid, 11, eye_top, theme::AVATAR_IVORY);
                }
            }
        }
        return;
    }

    // 眼部对齐到 2×2 字符格边界（x=4..6 与 x=10..12），确保零串色
    match state {
        AgentVisualState::Idle => {
            fill_row(grid, eye_bot, 4, 6, theme::AVATAR_PUPIL);
            fill_row(grid, eye_bot, 10, 12, theme::AVATAR_PUPIL);
        }
        AgentVisualState::Error => {
            set_px(grid, 4, eye_top, theme::AVATAR_PUPIL);
            set_px(grid, 5, eye_bot, theme::AVATAR_PUPIL);
            set_px(grid, 11, eye_top, theme::AVATAR_PUPIL);
            set_px(grid, 10, eye_bot, theme::AVATAR_PUPIL);
            fill_row(grid, eye_bot + 1, 6, 10, theme::AVATAR_PUPIL);
        }
        AgentVisualState::Busy | AgentVisualState::NeedsYou => {
            if blink {
                fill_row(grid, eye_bot, 4, 6, theme::AVATAR_PUPIL);
                fill_row(grid, eye_bot, 10, 12, theme::AVATAR_PUPIL);
            } else {
                fill_row(grid, eye_top, 4, 6, theme::AVATAR_IVORY);
                fill_row(grid, eye_bot, 4, 6, theme::AVATAR_PUPIL);
                fill_row(grid, eye_top, 10, 12, theme::AVATAR_IVORY);
                fill_row(grid, eye_bot, 10, 12, theme::AVATAR_PUPIL);
            }
        }
    }
}

/// 构建 16×10 逻辑像素矩阵（纯函数，便于单测逐像素校验）。
///
/// 纵向布局：`hop = 0` 时 `body_y = 3`，头饰占 `y = 1..=2`，躯干占 `y = 3..=7`，
/// 脚部落在 `y = 8`，`y = 0` 与 `y = 9` 保持透明（半行呼吸留白）；
/// `Busy` 奇数帧 `hop = 1`，整体轻跳 1px 至 `body_y = 2`、`foot_y = 7`。
#[must_use]
pub fn build_avatar_grid(
    sprite: AvatarSpriteKind,
    tone: AvatarTone,
    state: AgentVisualState,
    frame: u8,
) -> PixelGrid {
    let pal = palette_for(tone, state);
    let active_phase = state.animates_avatar() && (frame % 2 == 1);
    let hop = usize::from(state == AgentVisualState::Busy && active_phase);
    let blink = state == AgentVisualState::Busy && active_phase;

    let mut grid: PixelGrid = [[None; AVATAR_PIXEL_WIDTH]; AVATAR_PIXEL_HEIGHT];

    // 1. 躯干 3 阶着色（5 行高：顶高光 / 2 行中主体 / 2 行底阴影）
    let body_y = 3usize.saturating_sub(hop);
    fill_row(&mut grid, body_y, 2, 14, pal.light);
    fill_row(&mut grid, body_y + 1, 2, 14, pal.mid);
    fill_row(&mut grid, body_y + 2, 2, 14, pal.mid);
    fill_row(&mut grid, body_y + 3, 2, 14, pal.dark);
    fill_row(&mut grid, body_y + 4, 3, 13, pal.dark);

    // 2. 头饰与顶轮廓削角
    apply_headgear(&mut grid, sprite, pal, state, body_y);

    // 3. 眼部表情
    draw_eyes(&mut grid, sprite, pal, state, blink, body_y);

    // 4. 双脚（对齐 2×2 格边界 x=4..6, x=10..12）
    let foot_y = (body_y + 5).min(AVATAR_PIXEL_HEIGHT - 1);
    fill_row(&mut grid, foot_y, 4, 6, pal.dark);
    fill_row(&mut grid, foot_y, 10, 12, pal.dark);

    // 5. 动态点缀：Busy 右下角微闪点 / NeedsYou 右上角呼吸 `!`
    if state == AgentVisualState::Busy && active_phase {
        set_px(&mut grid, 15, 8, pal.accent);
    } else if state == AgentVisualState::NeedsYou {
        let mark_c = if active_phase {
            theme::AVATAR_IVORY
        } else {
            theme::AVATAR_AMBER_3
        };
        set_px(&mut grid, 15, 1, mark_c);
        set_px(&mut grid, 15, 2, mark_c);
        set_px(&mut grid, 15, 4, mark_c);
    }

    grid
}

fn color_dist_sq(a: Color, b: Color) -> u32 {
    match (a, b) {
        (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) => {
            let dr = i32::from(r1) - i32::from(r2);
            let dg = i32::from(g1) - i32::from(g2);
            let db = i32::from(b1) - i32::from(b2);
            u32::try_from(dr * dr + dg * dg + db * db).unwrap_or(u32::MAX)
        }
        _ => u32::from(a != b),
    }
}

/// 将单个 `2×2` 子像素块编码为 `(四分块字符, fg, bg)`。
///
/// - 1 色或 2 色块完全无损映射；
/// - 若出现 3–4 色，按频次优先保留 2 个代表色并将其余子像素归入欧氏距离更近的颜色。
fn encode_quadrant_cell(
    pts: [Color; 4],
    card_bg: Color,
) -> (&'static str, Color, Color) {
    let mut uniq = [card_bg; 4];
    let mut counts = [0u8; 4];
    let mut uniq_len = 0usize;

    for c in pts {
        if let Some(pos) = uniq[..uniq_len].iter().position(|&u| u == c) {
            counts[pos] += 1;
        } else {
            uniq[uniq_len] = c;
            counts[uniq_len] = 1;
            uniq_len += 1;
        }
    }

    if uniq_len == 1 {
        let c = uniq[0];
        return (" ", c, c);
    }

    let (bg_c, fg_c) = if uniq_len == 2 {
        if uniq[0] == card_bg {
            (uniq[0], uniq[1])
        } else if uniq[1] == card_bg {
            (uniq[1], uniq[0])
        } else if counts[0] >= counts[1] {
            (uniq[0], uniq[1])
        } else {
            (uniq[1], uniq[0])
        }
    } else {
        // 3–4 色时取频次最高的两种色（同频优先保留非 card_bg 色）
        let mut order: Vec<usize> = (0..uniq_len).collect();
        order.sort_by(|&a, &b| {
            counts[b]
                .cmp(&counts[a])
                .then_with(|| (uniq[a] == card_bg).cmp(&(uniq[b] == card_bg)))
        });
        let c0 = uniq[order[0]];
        let c1 = uniq[order[1]];
        if c0 == card_bg {
            (c0, c1)
        } else if c1 == card_bg {
            (c1, c0)
        } else {
            (c0, c1)
        }
    };

    let mut mask = 0usize;
    for (bit, &c) in pts.iter().enumerate() {
        let pick_fg = if c == fg_c {
            true
        } else if c == bg_c {
            false
        } else {
            color_dist_sq(c, fg_c) <= color_dist_sq(c, bg_c)
        };
        if pick_fg {
            mask |= 1 << bit;
        }
    }

    (QUADRANT_CHARS[mask], fg_c, bg_c)
}

/// 将 16×10 像素矩阵编码为 5 行 × 8 列四分块真彩 `Line`。
#[must_use]
pub fn render_avatar_lines(
    sprite: AvatarSpriteKind,
    tone: AvatarTone,
    state: AgentVisualState,
    frame: u8,
    card_bg: Color,
) -> [Line<'static>; AVATAR_ROWS] {
    let grid = build_avatar_grid(sprite, tone, state, frame);
    std::array::from_fn(|row_idx| {
        let top_y = row_idx * 2;
        let bot_y = top_y + 1;
        let spans: Vec<Span<'static>> = (0..AVATAR_COLS)
            .map(|col_idx| {
                let left_x = col_idx * 2;
                let right_x = left_x + 1;
                let pts = [
                    grid[top_y][left_x].unwrap_or(card_bg),
                    grid[top_y][right_x].unwrap_or(card_bg),
                    grid[bot_y][left_x].unwrap_or(card_bg),
                    grid[bot_y][right_x].unwrap_or(card_bg),
                ];
                let (glyph, fg, bg) = encode_quadrant_cell(pts, card_bg);
                Span::styled(glyph, Style::default().fg(fg).bg(bg))
            })
            .collect();
        Line::from(spans)
    })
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
    fn lead_always_gets_crown_and_jade() {
        assert_eq!(
            sprite_for_agent(AgentRoleKind::Lead, "lead-1"),
            AvatarSpriteKind::Crown
        );
        assert_eq!(
            tone_for_agent(AgentRoleKind::Lead, "lead-1"),
            AvatarTone::Jade
        );
    }

    #[test]
    fn all_six_sprites_are_pairwise_distinct_in_every_state() {
        for state in [
            AgentVisualState::NeedsYou,
            AgentVisualState::Busy,
            AgentVisualState::Error,
            AgentVisualState::Idle,
        ] {
            for frame in [0u8, 1u8] {
                let grids: Vec<PixelGrid> = ALL_SPRITES
                    .iter()
                    .map(|&s| build_avatar_grid(s, AvatarTone::Jade, state, frame))
                    .collect();
                for i in 0..grids.len() {
                    for j in (i + 1)..grids.len() {
                        assert_ne!(
                            grids[i], grids[j],
                            "造型 {:?} 与 {:?} 在 {:?} 状态第 {frame} 帧撞图",
                            ALL_SPRITES[i], ALL_SPRITES[j], state
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn render_avatar_always_produces_5_rows_by_8_columns() {
        assert_eq!(AVATAR_ROWS, 5);
        assert_eq!(AVATAR_COLS, 8);
        for sprite in ALL_SPRITES {
            for state in [
                AgentVisualState::NeedsYou,
                AgentVisualState::Busy,
                AgentVisualState::Error,
                AgentVisualState::Idle,
            ] {
                let lines = render_avatar_lines(sprite, AvatarTone::Jade, state, 0, theme::SURFACE);
                assert_eq!(lines.len(), AVATAR_ROWS);
                for line in &lines {
                    assert_eq!(line.spans.len(), AVATAR_COLS);
                }
            }
        }
    }

    #[test]
    fn encode_quadrant_cell_maps_exact_two_color_masks() {
        let bg = theme::SURFACE;
        let fg = theme::AVATAR_JADE_2;
        assert_eq!(encode_quadrant_cell([bg, bg, bg, bg], bg), (" ", bg, bg));
        assert_eq!(encode_quadrant_cell([fg, bg, bg, bg], bg), ("▘", fg, bg));
        assert_eq!(encode_quadrant_cell([bg, fg, bg, bg], bg), ("▝", fg, bg));
        assert_eq!(encode_quadrant_cell([fg, fg, bg, bg], bg), ("▀", fg, bg));
        assert_eq!(encode_quadrant_cell([bg, bg, fg, fg], bg), ("▄", fg, bg));
        assert_eq!(encode_quadrant_cell([fg, bg, bg, fg], bg), ("▚", fg, bg));
        assert_eq!(encode_quadrant_cell([bg, fg, fg, bg], bg), ("▞", fg, bg));
        assert_eq!(encode_quadrant_cell([fg, fg, fg, fg], bg), (" ", fg, fg));
    }

    #[test]
    fn idle_and_error_are_strictly_static_while_busy_and_needs_you_animate() {
        let idle_0 = build_avatar_grid(
            AvatarSpriteKind::TwinEar,
            AvatarTone::Moss,
            AgentVisualState::Idle,
            0,
        );
        let idle_1 = build_avatar_grid(
            AvatarSpriteKind::TwinEar,
            AvatarTone::Moss,
            AgentVisualState::Idle,
            1,
        );
        assert_eq!(idle_0, idle_1, "空闲态必须零动效");

        let err_0 = build_avatar_grid(
            AvatarSpriteKind::TwinEar,
            AvatarTone::Moss,
            AgentVisualState::Error,
            0,
        );
        let err_1 = build_avatar_grid(
            AvatarSpriteKind::TwinEar,
            AvatarTone::Moss,
            AgentVisualState::Error,
            1,
        );
        assert_eq!(err_0, err_1, "异常态必须静默不闪烁");

        let busy_0 = build_avatar_grid(
            AvatarSpriteKind::TwinEar,
            AvatarTone::Moss,
            AgentVisualState::Busy,
            0,
        );
        let busy_1 = build_avatar_grid(
            AvatarSpriteKind::TwinEar,
            AvatarTone::Moss,
            AgentVisualState::Busy,
            1,
        );
        assert_ne!(busy_0, busy_1, "忙碌态应有帧间微动效");

        let warn_0 = build_avatar_grid(
            AvatarSpriteKind::Antenna,
            AvatarTone::Jade,
            AgentVisualState::NeedsYou,
            0,
        );
        let warn_1 = build_avatar_grid(
            AvatarSpriteKind::Antenna,
            AvatarTone::Jade,
            AgentVisualState::NeedsYou,
            1,
        );
        assert_ne!(warn_0, warn_1, "待拍板态应有呼吸提示动效");
    }

    #[test]
    fn zero_blue_palette_invariant() {
        let colors = [
            theme::STUDIO_PROG_TRACK,
            theme::STUDIO_PROG_FILL,
            theme::STUDIO_BADGE_BG,
            theme::AVATAR_JADE_1,
            theme::AVATAR_JADE_2,
            theme::AVATAR_JADE_3,
            theme::AVATAR_MOSS_1,
            theme::AVATAR_MOSS_2,
            theme::AVATAR_MOSS_3,
            theme::AVATAR_MAUVE_1,
            theme::AVATAR_MAUVE_2,
            theme::AVATAR_MAUVE_3,
            theme::AVATAR_AMBER_1,
            theme::AVATAR_AMBER_2,
            theme::AVATAR_AMBER_3,
            theme::AVATAR_CORAL_1,
            theme::AVATAR_CORAL_2,
            theme::AVATAR_CORAL_3,
            theme::AVATAR_IDLE_1,
            theme::AVATAR_IDLE_2,
            theme::AVATAR_IDLE_3,
            theme::AVATAR_IVORY,
            theme::AVATAR_PUPIL,
        ];
        for c in colors {
            if let Color::Rgb(r, g, b) = c {
                assert!(
                    b <= r.max(g).saturating_add(6),
                    "检测到偏蓝色调 token: Rgb({r}, {g}, {b})"
                );
            }
        }
    }
}
