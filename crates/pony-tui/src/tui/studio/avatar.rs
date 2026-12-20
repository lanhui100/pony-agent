//! 8×4 四分块字符（`▘▝▖▗▚▞▛▜▙▟▀▄▌▐█`）紧凑大头贴像素头像引擎（全终端通用回退版）。
//!
//! 终端每个字符格用 Unicode 1.1 标准 Block Elements（U+2580..U+259F）切分为 `2×2` 共 4 个子像素：
//! - 每格支持 2 种独立真彩（`fg` + `bg`）；
//! - 画布尺寸为 **8×4 逻辑像素**（占用 **4 列 × 2 行** 字符格，居中于 `CARD_HEIGHT = 4` 卡片内），
//!   与现代终端 `24×24` 原生头像保持完全一致的 `4×2` 槽位尺寸；
//! - 支持 4 帧微动效（`Busy` 眼神偏移/眨眼/小手微动，`NeedsYou` 右上角 `!` 呼吸闪烁）；
//! - 100% 兼容 SSH / tmux / macOS Terminal / Windows Terminal，零图片协议依赖；
//! - 所有颜色均来自 [`crate::tui::theme`]（零蓝色）。

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use crate::tui::studio::state::{AgentRoleKind, AgentVisualState};
use crate::tui::theme;

/// 头像逻辑像素宽度（列，必须为偶数以便两两合成四分块字符）。
pub const AVATAR_PIXEL_WIDTH: usize = 8;
/// 头像逻辑像素高度（行，必须为偶数）。
pub const AVATAR_PIXEL_HEIGHT: usize = 4;
/// 头像在终端中占用的显示列数（每列 2 子像素）。
pub const AVATAR_COLS: usize = AVATAR_PIXEL_WIDTH / 2;
/// 头像在终端中占用的显示行数（每行 2 子像素，居中于 4 行卡片正中）。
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

/// 3 阶像素调色板 + 点睛色（四分块与原生 24×24 精灵共用单一真值源）。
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

fn fill_row(grid: &mut PixelGrid, y: usize, x0: usize, x1_excl: usize, color: Color) {
    for x in x0..x1_excl.min(AVATAR_PIXEL_WIDTH) {
        set_px(grid, x, y, color);
    }
}

/// 构建 `8×4` 紧凑大头贴逻辑像素矩阵（纯函数，便于单测逐像素校验）。
///
/// 布局：`y = 0` 头饰，`y = 1..=3` 大头剪影与眼神；
/// `Busy` 4 帧循环驱动眨眼与侧边小手微动；`NeedsYou` 2 帧呼吸 `!`。
#[must_use]
pub fn build_avatar_grid(
    sprite: AvatarSpriteKind,
    tone: AvatarTone,
    state: AgentVisualState,
    frame: u8,
) -> PixelGrid {
    let pal = palette_for(tone, state);
    let busy_phase = if state == AgentVisualState::Busy {
        frame % 4
    } else {
        0
    };
    let warn_alt = state == AgentVisualState::NeedsYou && (frame % 2 == 1);

    let mut grid: PixelGrid = [[None; AVATAR_PIXEL_WIDTH]; AVATAR_PIXEL_HEIGHT];

    // 1. 圆润大头底形（x=1..7, y=1..=3）
    fill_row(&mut grid, 1, 1, 7, pal.light);
    fill_row(&mut grid, 2, 1, 7, pal.mid);
    fill_row(&mut grid, 3, 1, 7, pal.dark);

    // 2. 6 套可明确区分的头饰与轮廓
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
            set_px(&mut grid, 1, 0, crown_c);
            set_px(&mut grid, 3, 0, tip_c);
            set_px(&mut grid, 4, 0, tip_c);
            set_px(&mut grid, 6, 0, crown_c);
        }
        AvatarSpriteKind::Antenna => {
            set_px(&mut grid, 3, 0, pal.accent);
            set_px(&mut grid, 4, 0, pal.accent);
        }
        AvatarSpriteKind::TwinEar => {
            set_px(&mut grid, 1, 0, pal.light);
            set_px(&mut grid, 6, 0, pal.light);
        }
        AvatarSpriteKind::Dome => {
            fill_row(&mut grid, 0, 2, 6, pal.light);
            grid[1][1] = None;
            grid[1][6] = None;
        }
        AvatarSpriteKind::Visor => {
            fill_row(&mut grid, 0, 2, 6, pal.light);
            fill_row(&mut grid, 1, 1, 7, pal.dark);
        }
        AvatarSpriteKind::Square => {
            fill_row(&mut grid, 0, 1, 7, pal.light);
            set_px(&mut grid, 0, 2, pal.dark);
            set_px(&mut grid, 7, 2, pal.dark);
        }
    }

    // 3. 眼部表情与微动效
    if sprite == AvatarSpriteKind::Visor {
        fill_row(&mut grid, 2, 1, 7, theme::AVATAR_PUPIL);
        match state {
            AgentVisualState::Idle => {
                fill_row(&mut grid, 2, 3, 5, pal.dark);
            }
            AgentVisualState::Error => {
                set_px(&mut grid, 2, 2, pal.light);
                set_px(&mut grid, 5, 2, pal.light);
            }
            AgentVisualState::Busy => match busy_phase {
                1 => {
                    set_px(&mut grid, 3, 2, pal.light);
                    set_px(&mut grid, 6, 2, theme::AVATAR_IVORY);
                }
                2 => {
                    fill_row(&mut grid, 2, 2, 6, pal.light);
                }
                3 => {
                    set_px(&mut grid, 1, 2, theme::AVATAR_IVORY);
                    set_px(&mut grid, 4, 2, pal.light);
                }
                _ => {
                    set_px(&mut grid, 2, 2, pal.light);
                    set_px(&mut grid, 5, 2, theme::AVATAR_IVORY);
                }
            },
            AgentVisualState::NeedsYou => {
                set_px(&mut grid, 2, 2, pal.light);
                set_px(&mut grid, 5, 2, theme::AVATAR_IVORY);
            }
        }
    } else {
        match state {
            AgentVisualState::Idle => {
                set_px(&mut grid, 2, 2, theme::AVATAR_PUPIL);
                set_px(&mut grid, 5, 2, theme::AVATAR_PUPIL);
            }
            AgentVisualState::Error => {
                set_px(&mut grid, 2, 1, theme::AVATAR_PUPIL);
                set_px(&mut grid, 5, 1, theme::AVATAR_PUPIL);
                set_px(&mut grid, 3, 2, theme::AVATAR_PUPIL);
                set_px(&mut grid, 4, 2, theme::AVATAR_PUPIL);
            }
            AgentVisualState::Busy => match busy_phase {
                1 => {
                    // 眼神右偏 + 右小手微抬
                    set_px(&mut grid, 3, 2, theme::AVATAR_PUPIL);
                    set_px(&mut grid, 6, 2, theme::AVATAR_PUPIL);
                    set_px(&mut grid, 7, 3, pal.accent);
                }
                2 => {
                    // 轻眨眼
                    set_px(&mut grid, 2, 2, theme::AVATAR_PUPIL);
                    set_px(&mut grid, 5, 2, theme::AVATAR_PUPIL);
                }
                3 => {
                    // 眼神左偏 + 左小手微抬
                    set_px(&mut grid, 1, 2, theme::AVATAR_PUPIL);
                    set_px(&mut grid, 4, 2, theme::AVATAR_PUPIL);
                    set_px(&mut grid, 0, 3, pal.accent);
                }
                _ => {
                    set_px(&mut grid, 2, 1, theme::AVATAR_IVORY);
                    set_px(&mut grid, 5, 1, theme::AVATAR_IVORY);
                    set_px(&mut grid, 2, 2, theme::AVATAR_PUPIL);
                    set_px(&mut grid, 5, 2, theme::AVATAR_PUPIL);
                }
            },
            AgentVisualState::NeedsYou => {
                set_px(&mut grid, 2, 1, theme::AVATAR_IVORY);
                set_px(&mut grid, 5, 1, theme::AVATAR_IVORY);
                set_px(&mut grid, 2, 2, theme::AVATAR_PUPIL);
                set_px(&mut grid, 5, 2, theme::AVATAR_PUPIL);
            }
        }
    }

    // 4. NeedsYou 右上角呼吸 `!`
    if state == AgentVisualState::NeedsYou {
        let mark_c = if warn_alt {
            theme::AVATAR_IVORY
        } else {
            theme::AVATAR_AMBER_3
        };
        set_px(&mut grid, 7, 0, mark_c);
        set_px(&mut grid, 7, 1, mark_c);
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
fn encode_quadrant_cell(pts: [Color; 4], card_bg: Color) -> (&'static str, Color, Color) {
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

/// 将 8×4 像素矩阵编码为 2 行 × 4 列四分块真彩 `Line`。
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
            for frame in 0u8..4 {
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
    fn render_avatar_always_produces_2_rows_by_4_columns() {
        assert_eq!(AVATAR_ROWS, 2);
        assert_eq!(AVATAR_COLS, 4);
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

        let busy_frames: Vec<PixelGrid> = (0u8..4)
            .map(|f| build_avatar_grid(AvatarSpriteKind::TwinEar, AvatarTone::Moss, AgentVisualState::Busy, f))
            .collect();
        assert_ne!(busy_frames[0], busy_frames[1], "忙碌态第 0/1 帧应有微动效");
        assert_ne!(busy_frames[1], busy_frames[2], "忙碌态第 1/2 帧应有微动效");
        assert_ne!(busy_frames[2], busy_frames[3], "忙碌态第 2/3 帧应有微动效");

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
