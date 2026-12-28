//! 工坊模式（Studio Mode）：多智能体双栏视图的状态机、纯 LED 点阵头像引擎与渲染子系统。
//!
//! 设计契约：
//! - 全局 `Ctrl+L` 在「消息流模式（Stream）」与「工坊模式（Studio）」之间切换；
//! - 终端宽度 `< STUDIO_MIN_WIDTH`（100 列）时自动回退为消息流模式；
//! - 身份标识统一为 `主管`（Lead）/ `搭档`（Teammate）/ `外援`（Subagent）；
//! - 配色零蓝色，全屏仅 12×12 Braille 纯 LED 点阵头像（全终端统一 `6×3` 槽位，零原生图片协议依赖）
//!   与告警文案承载语义色。

pub mod avatar;
pub mod interaction;
pub mod model;
pub mod render;
pub mod state;

pub use self::avatar::{
    AVATAR_COLS, AVATAR_PIXEL_HEIGHT, AVATAR_PIXEL_WIDTH, AVATAR_ROWS, AvatarSpriteKind,
    AvatarTone, LedMatrix, build_avatar_matrix, render_avatar_lines, sprite_for_agent,
    tone_for_agent,
};
pub use self::state::{
    AgentRoleKind, AgentVisualState, MentionPickerState, STUDIO_AVATAR_TICK_MS, STUDIO_MIN_HEIGHT,
    STUDIO_MIN_WIDTH, StudioFocus, StudioState, ViewMode,
};
