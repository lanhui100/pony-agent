//! 6×6 半块字符（`▀`）逐像素真彩头像引擎。
//!
//! 终端每个字符格用 `▀`（U+2580 Upper Half Block）垂直切分为 2 个独立像素：
//! - `fg` = 上半像素颜色
//! - `bg` = 下半像素颜色
//!
//! 因此 **6 列 × 3 行字符** 即可无串色渲染 **6×6 独立真彩像素画布**，比 8×8 更紧凑精致，
//! 兼容 SSH / tmux / macOS / Windows 通用终端，零图片协议依赖。所有颜色均来自
//! [`crate::tui::theme`]（零蓝色）。

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use crate::tui::studio::state::{AgentRoleKind, AgentVisualState};
use crate::tui::theme;

/// 头像逻辑像素宽度（列）。
pub const AVATAR_PIXEL_WIDTH: usize = 6;
/// 头像逻辑像素高度（行，必须为偶数以便两两合成半块字符）。
pub const AVATAR_PIXEL_HEIGHT: usize = 6;
/// 头像在终端中占用的显示列数。
pub const AVATAR_COLS: usize = AVATAR_PIXEL_WIDTH;
/// 头像在终端中占用的显示行数（每行 2 像素）。
pub const AVATAR_ROWS: usize = AVATAR_PIXEL_HEIGHT / 2;

/// 6 套同一几何家族的 6×6 像素剪影，用于区分个体。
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

/// 3 阶像素调色板 + 点睛色。
#[derive(Debug, Clone, Copy)]
struct PixelPalette {
    dark: Color,
    mid: Color,
    light: Color,
    accent: Color,
}

fn palette_for(tone: AvatarTone, state: AgentVisualState) -> PixelPalette {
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

type PixelGrid = [[Option<Color>; AVATAR_PIXEL_WIDTH]; AVATAR_PIXEL_HEIGHT];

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

/// 在躯干绘制完成后叠加头饰与顶轮廓削角，确保 6 套造型在 6×6 画布全状态下均可清晰分辨。
fn apply_headgear(
    grid: &mut PixelGrid,
    sprite: AvatarSpriteKind,
    pal: PixelPalette,
    state: AgentVisualState,
    body_y: usize,
) {
    let top = body_y.saturating_sub(1);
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
            set_px(grid, 1, top, crown_c);
            set_px(grid, 2, top, tip_c);
            set_px(grid, 4, top, crown_c);
            fill_row(grid, body_y, 1, 5, crown_c);
        }
        AvatarSpriteKind::Antenna => {
            set_px(grid, 2, top, pal.accent);
            set_px(grid, 3, top, pal.accent);
            set_px(grid, 2, body_y, pal.dark);
        }
        AvatarSpriteKind::TwinEar => {
            set_px(grid, 0, top, pal.light);
            set_px(grid, 5, top, pal.light);
            set_px(grid, 0, body_y, pal.dark);
            set_px(grid, 5, body_y, pal.dark);
        }
        AvatarSpriteKind::Dome => {
            // 顶部圆拱 + 两侧削角，与 Square 形成明显圆润轮廓差异。
            fill_row(grid, top, 2, 4, pal.light);
            clear_px(grid, 1, body_y);
            clear_px(grid, 4, body_y);
        }
        AvatarSpriteKind::Visor => {
            // 顶缘压暗形成宽额帽檐，配合眼部护目镜特征在全状态保真。
            fill_row(grid, body_y, 1, 5, pal.dark);
            fill_row(grid, body_y, 2, 4, pal.light);
        }
        AvatarSpriteKind::Square => {
            // 经典平顶方框，保留 `body_y` 完整 `1..5` 高光顶缘。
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
    let eye_y = body_y + 1;
    if sprite == AvatarSpriteKind::Visor {
        // 护目镜横带覆盖 x=1..5，保留外框明暗对比。
        fill_row(grid, eye_y, 1, 5, theme::AVATAR_PUPIL);
        match state {
            AgentVisualState::Idle => {
                set_px(grid, 2, eye_y, pal.dark);
                set_px(grid, 3, eye_y, pal.dark);
            }
            AgentVisualState::Error => {
                set_px(grid, 1, eye_y, pal.light);
                set_px(grid, 4, eye_y, pal.light);
            }
            AgentVisualState::Busy | AgentVisualState::NeedsYou => {
                if blink {
                    fill_row(grid, eye_y, 1, 5, pal.light);
                } else {
                    set_px(grid, 1, eye_y, pal.light);
                    set_px(grid, 2, eye_y, pal.light);
                    set_px(grid, 4, eye_y, theme::AVATAR_IVORY);
                }
            }
        }
        return;
    }

    match state {
        AgentVisualState::Idle => {
            set_px(grid, 1, eye_y, theme::AVATAR_PUPIL);
            set_px(grid, 2, eye_y, theme::AVATAR_PUPIL);
            set_px(grid, 3, eye_y, theme::AVATAR_PUPIL);
            set_px(grid, 4, eye_y, theme::AVATAR_PUPIL);
        }
        AgentVisualState::Error => {
            set_px(grid, 1, eye_y, theme::AVATAR_PUPIL);
            set_px(grid, 4, eye_y, theme::AVATAR_PUPIL);
            set_px(grid, 2, eye_y + 1, theme::AVATAR_PUPIL);
            set_px(grid, 3, eye_y + 1, theme::AVATAR_PUPIL);
        }
        AgentVisualState::Busy | AgentVisualState::NeedsYou => {
            if blink {
                set_px(grid, 1, eye_y, theme::AVATAR_PUPIL);
                set_px(grid, 4, eye_y, theme::AVATAR_PUPIL);
            } else {
                set_px(grid, 1, eye_y, theme::AVATAR_IVORY);
                set_px(grid, 4, eye_y, theme::AVATAR_IVORY);
                set_px(grid, 2, eye_y, theme::AVATAR_PUPIL);
                set_px(grid, 3, eye_y, theme::AVATAR_PUPIL);
            }
        }
    }
}

/// 构建 6×6 逻辑像素矩阵（纯函数，便于单测逐像素校验）。
///
/// 纵向布局：`hop=0` 时 `body_y = 2`，躯干占 `y = 2..=4`，脚部落在 `y = 5`；
/// `Busy` 奇数帧 `hop = 1`，整体轻跳 1px 至 `body_y = 1`、`foot_y = 4`。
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

    // 1. 躯干 3 阶着色（x=1..5，3 行高：顶高光 / 中主体 / 底阴影）
    let body_y = 2usize.saturating_sub(hop);
    fill_row(&mut grid, body_y, 1, 5, pal.light);
    fill_row(&mut grid, body_y + 1, 1, 5, pal.mid);
    fill_row(&mut grid, body_y + 2, 1, 5, pal.dark);

    // 2. 头饰与顶轮廓削角
    apply_headgear(&mut grid, sprite, pal, state, body_y);

    // 3. 眼部表情
    draw_eyes(&mut grid, sprite, pal, state, blink, body_y);

    // 4. 双脚
    let foot_y = (body_y + 3).min(AVATAR_PIXEL_HEIGHT - 1);
    set_px(&mut grid, 1, foot_y, pal.dark);
    set_px(&mut grid, 4, foot_y, pal.dark);

    // 5. 动态点缀：Busy 右下角微闪点 / NeedsYou 右上角呼吸 `!`
    if state == AgentVisualState::Busy && active_phase {
        set_px(&mut grid, 5, 5, pal.accent);
    } else if state == AgentVisualState::NeedsYou {
        let mark_c = if active_phase {
            theme::AVATAR_IVORY
        } else {
            theme::AVATAR_AMBER_3
        };
        set_px(&mut grid, 5, 0, mark_c);
        set_px(&mut grid, 5, 1, mark_c);
    }

    grid
}

/// 将 6×6 像素矩阵编码为 3 行 × 6 列 `▀` 半块真彩 `Line`。
#[must_use]
pub fn render_avatar_lines(
    sprite: AvatarSpriteKind,
    tone: AvatarTone,
    state: AgentVisualState,
    frame: u8,
    card_bg: Color,
) -> [Line<'static>; AVATAR_ROWS] {
    let grid = build_avatar_grid(sprite, tone, state, frame);
    std::array::from_fn(|row_pair| {
        let top_y = row_pair * 2;
        let bot_y = top_y + 1;
        let spans: Vec<Span<'static>> = (0..AVATAR_PIXEL_WIDTH)
            .map(|x| {
                let fg = grid[top_y][x].unwrap_or(card_bg);
                let bg = grid[bot_y][x].unwrap_or(card_bg);
                Span::styled("▀", Style::default().fg(fg).bg(bg))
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
    fn render_avatar_always_produces_3_rows_by_6_columns() {
        assert_eq!(AVATAR_ROWS, 3);
        assert_eq!(AVATAR_COLS, 6);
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
