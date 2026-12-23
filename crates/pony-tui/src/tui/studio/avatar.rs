//! 12×12 Braille 盲文纯 LED 点阵头像引擎（全终端统一渲染）。
//!
//! 终端每个字符格使用 Unicode Braille 盲文块（`U+2800..=U+28FF`）切分为 `2×4` 共 8 个独立点阵灯珠：
//! - 画布尺寸为 **12×12 逻辑灯珠**（占用 **6 列 × 3 行** 字符格，与 4 行卡片内 3 行文字完全齐平）；
//! - 100% 纯文本字符渲染，零图片协议依赖、零半块接缝，在 Ghostty / Kitty / iTerm2 / WezTerm /
//!   Windows Terminal / macOS Terminal / VS Code / tmux / SSH 下呈现完全一致的视觉效果；
//! - 采用「方案 A · 脉冲波谱（Pulse & Equalizer）」纯 LED 动效：
//!   - `Busy`：6 列频谱柱 4 帧起伏 + 峰值浮标，按行梯度着色（顶行高亮、中行主色、底行暗阶），
//!     6 套个体频谱轮廓错峰律动；
//!   - `NeedsYou`：琥珀色居中大叹号 `!` + 两侧脉冲括号 `[ ]` 2 帧呼吸；
//!   - `Error`：珊瑚红粗体 `×` + 四角故障针脚（静态 0 重绘）；
//!   - `Idle`：低饱和灰阶满宽平稳基线 + 居中菱形待机节点（静态 0 重绘）；
//! - 所有颜色均来自 [`crate::tui::theme`]（零蓝色）。

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use crate::tui::studio::state::{AgentRoleKind, AgentVisualState};
use crate::tui::theme;

/// 头像逻辑点阵宽度（列，Braille 每字符格水平 2 点：`6 × 2 = 12`）。
pub const AVATAR_PIXEL_WIDTH: usize = 12;
/// 头像逻辑点阵高度（行，Braille 每字符格垂直 4 点：`3 × 4 = 12`）。
pub const AVATAR_PIXEL_HEIGHT: usize = 12;
/// 头像在终端中占用的显示列数（与 `1:2` 字符格配对成 `6×3` 近似 `1:1` 正方形）。
pub const AVATAR_COLS: usize = AVATAR_PIXEL_WIDTH / 2;
/// 头像在终端中占用的显示行数（与 4 行卡片内 3 行文本齐平）。
pub const AVATAR_ROWS: usize = AVATAR_PIXEL_HEIGHT / 4;

/// 6 套独立 LED 频谱轮廓，用于在多智能体并发忙碌时错峰律动并区分个体。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AvatarSpriteKind {
    /// 主管专属居中主峰波谱。
    Crown,
    /// 双峰对称波谱。
    Antenna,
    /// 两侧高耸波谱。
    TwinEar,
    /// 平滑拱形波谱。
    Dome,
    /// 扫描行波谱。
    Visor,
    /// 阶梯律动波谱。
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
    /// 翡翠绿（主管默认）。
    Jade,
    /// 青苔橄榄绿。
    Moss,
    /// 暖梅玫瑰灰。
    Mauve,
}

const NON_LEAD_TONES: [AvatarTone; 3] = [AvatarTone::Jade, AvatarTone::Moss, AvatarTone::Mauve];

/// 稳定 FNV-1a 32 位哈希：跨进程、跨平台确定性分配个体频谱轮廓与主色调。
fn stable_hash(input: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in input.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// 按身份与个体键确定性映射 LED 频谱轮廓（主管固定 `Crown`）。
#[must_use]
pub fn sprite_for_agent(role: AgentRoleKind, agent_key: &str) -> AvatarSpriteKind {
    if role == AgentRoleKind::Lead {
        return AvatarSpriteKind::Crown;
    }
    let len = u32::try_from(NON_LEAD_SPRITES.len()).unwrap_or(1);
    let idx = usize::try_from(stable_hash(agent_key) % len).unwrap_or(0);
    NON_LEAD_SPRITES[idx]
}

/// 按身份与个体键确定性映射忙碌态主色调（主管固定翡翠绿）。
#[must_use]
pub fn tone_for_agent(role: AgentRoleKind, agent_key: &str) -> AvatarTone {
    if role == AgentRoleKind::Lead {
        return AvatarTone::Jade;
    }
    let len = u32::try_from(NON_LEAD_TONES.len()).unwrap_or(1);
    let idx = usize::try_from((stable_hash(agent_key) >> 8) % len).unwrap_or(0);
    NON_LEAD_TONES[idx]
}

/// 3 阶 LED 调色板 + 点睛高亮色。
#[derive(Debug, Clone, Copy)]
pub(crate) struct LedPalette {
    pub(crate) dark: Color,
    pub(crate) mid: Color,
    pub(crate) light: Color,
    pub(crate) ivory: Color,
}

pub(crate) fn palette_for(tone: AvatarTone, state: AgentVisualState) -> LedPalette {
    match state {
        AgentVisualState::NeedsYou => LedPalette {
            dark: theme::AVATAR_AMBER_1,
            mid: theme::AVATAR_AMBER_2,
            light: theme::AVATAR_AMBER_3,
            ivory: theme::AVATAR_IVORY,
        },
        AgentVisualState::Error => LedPalette {
            dark: theme::AVATAR_CORAL_1,
            mid: theme::AVATAR_CORAL_2,
            light: theme::AVATAR_CORAL_3,
            ivory: theme::AVATAR_IVORY,
        },
        AgentVisualState::Idle => LedPalette {
            dark: theme::AVATAR_IDLE_1,
            mid: theme::AVATAR_IDLE_2,
            light: theme::AVATAR_IDLE_3,
            ivory: theme::AVATAR_IDLE_3,
        },
        AgentVisualState::Busy => match tone {
            AvatarTone::Jade => LedPalette {
                dark: theme::AVATAR_JADE_1,
                mid: theme::AVATAR_JADE_2,
                light: theme::AVATAR_JADE_3,
                ivory: theme::AVATAR_IVORY,
            },
            AvatarTone::Moss => LedPalette {
                dark: theme::AVATAR_MOSS_1,
                mid: theme::AVATAR_MOSS_2,
                light: theme::AVATAR_MOSS_3,
                ivory: theme::AVATAR_IVORY,
            },
            AvatarTone::Mauve => LedPalette {
                dark: theme::AVATAR_MAUVE_1,
                mid: theme::AVATAR_MAUVE_2,
                light: theme::AVATAR_MAUVE_3,
                ivory: theme::AVATAR_IVORY,
            },
        },
    }
}

/// 12×12 逻辑 LED 灯珠矩阵与 `3×6` 字符格前景色表（严格对齐 Braille 单格单前景约束）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedMatrix {
    pub dots: [[bool; AVATAR_PIXEL_WIDTH]; AVATAR_PIXEL_HEIGHT],
    pub cell_colors: [[Color; AVATAR_COLS]; AVATAR_ROWS],
}

impl LedMatrix {
    fn new(default_fg: Color) -> Self {
        Self {
            dots: [[false; AVATAR_PIXEL_WIDTH]; AVATAR_PIXEL_HEIGHT],
            cell_colors: [[default_fg; AVATAR_COLS]; AVATAR_ROWS],
        }
    }

    fn set_dot(&mut self, x: usize, y: usize) {
        if x < AVATAR_PIXEL_WIDTH && y < AVATAR_PIXEL_HEIGHT {
            self.dots[y][x] = true;
        }
    }

    fn set_cell_color(&mut self, cx: usize, cy: usize, color: Color) {
        if cx < AVATAR_COLS && cy < AVATAR_ROWS {
            self.cell_colors[cy][cx] = color;
        }
    }
}

/// 6 套个体频谱柱 4 帧高度表（每列取值 `1..=11`，严格保证任意两套轮廓在同帧下两两不同）。
const fn equalizer_heights(sprite: AvatarSpriteKind, phase: usize) -> [usize; AVATAR_COLS] {
    let table: [[usize; AVATAR_COLS]; 4] = match sprite {
        AvatarSpriteKind::Crown => [
            [4, 8, 11, 7, 9, 5],
            [7, 11, 8, 10, 6, 8],
            [10, 7, 5, 11, 8, 6],
            [6, 9, 10, 6, 11, 9],
        ],
        AvatarSpriteKind::Antenna => [
            [9, 5, 8, 11, 5, 8],
            [6, 9, 11, 7, 9, 5],
            [8, 11, 6, 8, 11, 7],
            [11, 7, 9, 5, 8, 10],
        ],
        AvatarSpriteKind::TwinEar => [
            [11, 6, 4, 5, 7, 10],
            [8, 10, 6, 4, 11, 7],
            [5, 8, 10, 9, 6, 11],
            [10, 5, 7, 11, 9, 6],
        ],
        AvatarSpriteKind::Dome => [
            [5, 9, 10, 10, 8, 4],
            [8, 10, 7, 9, 11, 6],
            [6, 8, 11, 8, 7, 9],
            [9, 11, 8, 6, 10, 7],
        ],
        AvatarSpriteKind::Visor => [
            [3, 5, 7, 9, 11, 8],
            [5, 7, 9, 11, 8, 4],
            [7, 9, 11, 8, 4, 6],
            [9, 11, 8, 4, 6, 10],
        ],
        AvatarSpriteKind::Square => [
            [8, 8, 5, 5, 10, 10],
            [5, 10, 10, 6, 6, 9],
            [10, 6, 6, 9, 9, 5],
            [6, 9, 9, 11, 7, 7],
        ],
    };
    table[phase % 4]
}

fn fill_busy_equalizer(
    matrix: &mut LedMatrix,
    sprite: AvatarSpriteKind,
    pal: LedPalette,
    frame: u8,
) {
    let phase = usize::from(frame % 4);
    let heights = equalizer_heights(sprite, phase);
    for (cx, &h) in heights.iter().enumerate() {
        let x0 = cx * 2;
        for row_from_bottom in 0..h.min(AVATAR_PIXEL_HEIGHT) {
            let y = AVATAR_PIXEL_HEIGHT - 1 - row_from_bottom;
            matrix.set_dot(x0, y);
            if row_from_bottom + 1 < h || h >= 9 {
                matrix.set_dot(x0 + 1, y);
            }
        }
        // 顶部峰值浮标（留 1px 气隙）
        if h + 2 <= AVATAR_PIXEL_HEIGHT && (cx + phase).is_multiple_of(2) {
            let peak_y = AVATAR_PIXEL_HEIGHT - 2 - h;
            matrix.set_dot(x0, peak_y);
            matrix.set_dot(x0 + 1, peak_y);
        }
        // 按行梯度着色：顶行高亮、中行主色、底行暗阶
        let top_color = if h >= 9 { pal.light } else { pal.ivory };
        matrix.set_cell_color(cx, 0, top_color);
        matrix.set_cell_color(cx, 1, pal.mid);
        matrix.set_cell_color(cx, 2, pal.dark);
    }
}

fn fill_needs_you_pulse(matrix: &mut LedMatrix, pal: LedPalette, frame: u8) {
    let outer_phase = (frame % 2) == 1;
    let base_fg = if outer_phase { pal.mid } else { pal.dark };
    *matrix = LedMatrix::new(base_fg);

    // 居中 2px 粗体 `!`
    for y in 2..7 {
        matrix.set_dot(5, y);
        matrix.set_dot(6, y);
    }
    for y in 8..10 {
        matrix.set_dot(5, y);
        matrix.set_dot(6, y);
    }
    let mark_color = if outer_phase { pal.ivory } else { pal.light };
    for cy in 0..AVATAR_ROWS {
        matrix.set_cell_color(2, cy, mark_color);
        matrix.set_cell_color(3, cy, mark_color);
    }

    // 两侧脉冲括号 `[ ]` 交替呼吸
    if outer_phase {
        for y in 2..10 {
            matrix.set_dot(1, y);
            matrix.set_dot(10, y);
        }
        for x in [1, 2, 9, 10] {
            matrix.set_dot(x, 1);
            matrix.set_dot(x, 10);
        }
        for cy in 0..AVATAR_ROWS {
            matrix.set_cell_color(0, cy, pal.mid);
            matrix.set_cell_color(5, cy, pal.mid);
        }
    } else {
        for y in 4..8 {
            matrix.set_dot(2, y);
            matrix.set_dot(9, y);
        }
        for cy in 0..AVATAR_ROWS {
            matrix.set_cell_color(1, cy, pal.dark);
            matrix.set_cell_color(4, cy, pal.dark);
        }
    }
}

fn fill_error_cross(matrix: &mut LedMatrix, pal: LedPalette) {
    *matrix = LedMatrix::new(pal.mid);
    for i in 2..10 {
        matrix.set_dot(i, i);
        matrix.set_dot(11 - i, i);
        if i < 9 {
            matrix.set_dot(i + 1, i);
            matrix.set_dot(10 - i, i);
        }
    }
    // 四角故障针脚
    for (x, y) in [(0, 0), (11, 0), (0, 11), (11, 11)] {
        matrix.set_dot(x, y);
    }
    for cy in [0, 2] {
        matrix.set_cell_color(0, cy, pal.dark);
        matrix.set_cell_color(5, cy, pal.dark);
    }
    matrix.set_cell_color(2, 1, pal.light);
    matrix.set_cell_color(3, 1, pal.light);
}

fn fill_idle_baseline(matrix: &mut LedMatrix, pal: LedPalette) {
    *matrix = LedMatrix::new(pal.dark);
    // 满宽 2px 水平待机基线，消除两端缺口与孤立散点
    for x in 0..AVATAR_PIXEL_WIDTH {
        matrix.set_dot(x, 5);
        matrix.set_dot(x, 6);
    }
    // 居中 4×4 实心菱形待机节点
    for x in 4..=7 {
        matrix.set_dot(x, 4);
        matrix.set_dot(x, 7);
    }
    for x in 5..=6 {
        matrix.set_dot(x, 3);
        matrix.set_dot(x, 8);
    }
    for cx in [2, 3] {
        matrix.set_cell_color(cx, 0, pal.mid);
        matrix.set_cell_color(cx, 1, pal.light);
        matrix.set_cell_color(cx, 2, pal.mid);
    }
}

/// 构建 `12×12` 纯 LED 点阵矩阵（纯函数，便于单测逐灯珠校验）。
#[must_use]
pub fn build_avatar_matrix(
    sprite: AvatarSpriteKind,
    tone: AvatarTone,
    state: AgentVisualState,
    frame: u8,
) -> LedMatrix {
    let pal = palette_for(tone, state);
    let mut matrix = LedMatrix::new(pal.dark);
    match state {
        AgentVisualState::Busy => fill_busy_equalizer(&mut matrix, sprite, pal, frame),
        AgentVisualState::NeedsYou => fill_needs_you_pulse(&mut matrix, pal, frame),
        AgentVisualState::Error => fill_error_cross(&mut matrix, pal),
        AgentVisualState::Idle => fill_idle_baseline(&mut matrix, pal),
    }
    matrix
}

/// 将 `2×4` 逻辑灯珠无损编码为单个 Unicode Braille 字符（全暗时返回空格以避免空白盲文差异）。
#[must_use]
fn encode_braille_cell(dots: &[[bool; AVATAR_PIXEL_WIDTH]; AVATAR_PIXEL_HEIGHT], cx: usize, cy: usize) -> char {
    const BIT_MAP: [(usize, usize, u32); 8] = [
        (0, 0, 0x01),
        (0, 1, 0x02),
        (0, 2, 0x04),
        (1, 0, 0x08),
        (1, 1, 0x10),
        (1, 2, 0x20),
        (0, 3, 0x40),
        (1, 3, 0x80),
    ];
    let x0 = cx * 2;
    let y0 = cy * 4;
    let mut mask = 0u32;
    for (dx, dy, bit) in BIT_MAP {
        if dots[y0 + dy][x0 + dx] {
            mask |= bit;
        }
    }
    if mask == 0 {
        ' '
    } else {
        char::from_u32(0x2800 + mask).unwrap_or(' ')
    }
}

/// 将 12×12 纯 LED 点阵矩阵编码为 3 行 × 6 列 Braille 真彩 `Line`。
#[must_use]
pub fn render_avatar_lines(
    sprite: AvatarSpriteKind,
    tone: AvatarTone,
    state: AgentVisualState,
    frame: u8,
    card_bg: Color,
) -> [Line<'static>; AVATAR_ROWS] {
    let matrix = build_avatar_matrix(sprite, tone, state, frame);
    std::array::from_fn(|cy| {
        let spans: Vec<Span<'static>> = (0..AVATAR_COLS)
            .map(|cx| {
                let ch = encode_braille_cell(&matrix.dots, cx, cy);
                let fg = matrix.cell_colors[cy][cx];
                Span::styled(ch.to_string(), Style::default().fg(fg).bg(card_bg))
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
    fn all_six_sprites_are_pairwise_distinct_in_busy_state() {
        for frame in 0u8..4 {
            let grids: Vec<LedMatrix> = ALL_SPRITES
                .iter()
                .map(|&s| build_avatar_matrix(s, AvatarTone::Jade, AgentVisualState::Busy, frame))
                .collect();
            for i in 0..grids.len() {
                for j in (i + 1)..grids.len() {
                    assert_ne!(
                        grids[i], grids[j],
                        "频谱轮廓 {:?} 与 {:?} 在 Busy 第 {frame} 帧撞图",
                        ALL_SPRITES[i], ALL_SPRITES[j]
                    );
                }
            }
        }
    }

    #[test]
    fn render_avatar_always_produces_3_rows_by_6_columns_of_braille_or_space() {
        assert_eq!(AVATAR_ROWS, 3);
        assert_eq!(AVATAR_COLS, 6);
        assert_eq!(AVATAR_PIXEL_WIDTH, 12);
        assert_eq!(AVATAR_PIXEL_HEIGHT, 12);
        for sprite in ALL_SPRITES {
            for state in [
                AgentVisualState::NeedsYou,
                AgentVisualState::Busy,
                AgentVisualState::Error,
                AgentVisualState::Idle,
            ] {
                let lines = render_avatar_lines(sprite, AvatarTone::Jade, state, 0, theme::SURFACE);
                assert_eq!(lines.len(), AVATAR_ROWS);
                let mut lit_cells = 0usize;
                for line in &lines {
                    assert_eq!(line.spans.len(), AVATAR_COLS);
                    for span in &line.spans {
                        let mut chars = span.content.chars();
                        let ch = chars.next().expect("每格恰好 1 个字符");
                        assert!(chars.next().is_none(), "每格只能包含单字符");
                        let is_braille = ('\u{2801}'..='\u{28FF}').contains(&ch);
                        assert!(
                            ch == ' ' || is_braille,
                            "仅允许空格或非空 Braille 点阵字符，实际: {ch:?}"
                        );
                        if is_braille {
                            lit_cells += 1;
                        }
                    }
                }
                assert!(lit_cells >= 4, "{state:?} 状态应至少点亮 4 个 Braille 字符格");
            }
        }
    }

    #[test]
    fn encode_braille_cell_maps_all_eight_dots_correctly() {
        let mut dots = [[false; AVATAR_PIXEL_WIDTH]; AVATAR_PIXEL_HEIGHT];
        assert_eq!(encode_braille_cell(&dots, 0, 0), ' ');
        dots[0][0] = true;
        assert_eq!(encode_braille_cell(&dots, 0, 0), '\u{2801}');
        for row in dots.iter_mut().take(4) {
            for cell in row.iter_mut().take(2) {
                *cell = true;
            }
        }
        assert_eq!(encode_braille_cell(&dots, 0, 0), '\u{28FF}');
    }

    #[test]
    fn idle_and_error_are_strictly_static_while_busy_and_needs_you_animate() {
        let idle_0 = build_avatar_matrix(
            AvatarSpriteKind::TwinEar,
            AvatarTone::Moss,
            AgentVisualState::Idle,
            0,
        );
        let idle_1 = build_avatar_matrix(
            AvatarSpriteKind::TwinEar,
            AvatarTone::Moss,
            AgentVisualState::Idle,
            1,
        );
        assert_eq!(idle_0, idle_1, "空闲态必须零动效");

        let err_0 = build_avatar_matrix(
            AvatarSpriteKind::TwinEar,
            AvatarTone::Moss,
            AgentVisualState::Error,
            0,
        );
        let err_1 = build_avatar_matrix(
            AvatarSpriteKind::TwinEar,
            AvatarTone::Moss,
            AgentVisualState::Error,
            1,
        );
        assert_eq!(err_0, err_1, "异常态必须静默不闪烁");

        let busy_frames: Vec<LedMatrix> = (0u8..4)
            .map(|f| {
                build_avatar_matrix(
                    AvatarSpriteKind::Crown,
                    AvatarTone::Jade,
                    AgentVisualState::Busy,
                    f,
                )
            })
            .collect();
        assert_ne!(busy_frames[0], busy_frames[1], "忙碌态第 0/1 帧应有波谱律动");
        assert_ne!(busy_frames[1], busy_frames[2], "忙碌态第 1/2 帧应有波谱律动");
        assert_ne!(busy_frames[2], busy_frames[3], "忙碌态第 2/3 帧应有波谱律动");

        let warn_0 = build_avatar_matrix(
            AvatarSpriteKind::Antenna,
            AvatarTone::Jade,
            AgentVisualState::NeedsYou,
            0,
        );
        let warn_1 = build_avatar_matrix(
            AvatarSpriteKind::Antenna,
            AvatarTone::Jade,
            AgentVisualState::NeedsYou,
            1,
        );
        assert_ne!(warn_0, warn_1, "待拍板态应有脉冲括号呼吸动效");
    }

    #[test]
    fn idle_flatline_diamond_is_symmetric_and_gap_free() {
        let matrix = build_avatar_matrix(
            AvatarSpriteKind::Crown,
            AvatarTone::Jade,
            AgentVisualState::Idle,
            0,
        );
        // 满宽 2px 水平基线无缺口
        for x in 0..AVATAR_PIXEL_WIDTH {
            assert!(matrix.dots[5][x], "基线上沿 x={x} 应点亮");
            assert!(matrix.dots[6][x], "基线下沿 x={x} 应点亮");
        }
        // 左右与上下严格对称
        for y in 0..AVATAR_PIXEL_HEIGHT {
            for x in 0..AVATAR_PIXEL_WIDTH {
                assert_eq!(
                    matrix.dots[y][x],
                    matrix.dots[y][AVATAR_PIXEL_WIDTH - 1 - x],
                    "空闲态点阵应左右对称 ({x}, {y})"
                );
                assert_eq!(
                    matrix.dots[y][x],
                    matrix.dots[AVATAR_PIXEL_HEIGHT - 1 - y][x],
                    "空闲态点阵应上下对称 ({x}, {y})"
                );
            }
        }
        // 盲文编码精确匹配平稳基线菱形
        let lines = render_avatar_lines(
            AvatarSpriteKind::Crown,
            AvatarTone::Jade,
            AgentVisualState::Idle,
            0,
            theme::SURFACE,
        );
        let rendered: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(rendered, vec!["  ⢀⡀  ", "⠶⠶⣿⣿⠶⠶", "  ⠈⠁  "]);

        // 色彩层级：两侧暗阶导轨、上下菱形尖端中阶、中心菱形核高亮
        assert_eq!(matrix.cell_colors[1][0], theme::AVATAR_IDLE_1);
        assert_eq!(matrix.cell_colors[1][5], theme::AVATAR_IDLE_1);
        assert_eq!(matrix.cell_colors[0][2], theme::AVATAR_IDLE_2);
        assert_eq!(matrix.cell_colors[2][3], theme::AVATAR_IDLE_2);
        assert_eq!(matrix.cell_colors[1][2], theme::AVATAR_IDLE_3);
        assert_eq!(matrix.cell_colors[1][3], theme::AVATAR_IDLE_3);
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
