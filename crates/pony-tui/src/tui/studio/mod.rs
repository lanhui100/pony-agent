//! 工坊模式（Studio Mode）：多智能体双栏视图的状态机、高密像素头像引擎与渲染子系统。
//!
//! 设计契约：
//! - 全局 `Ctrl+L` 在「消息流模式（Stream）」与「工坊模式（Studio）」之间切换；
//! - 终端宽度 `< STUDIO_MIN_WIDTH`（100 列）时自动回退为消息流模式；
//! - 身份标识统一为 `主理`（Lead）/ `搭档`（Teammate）/ `外援`（Subagent）；
//! - 配色零蓝色，全屏仅高密真彩像素头像（现代终端 16×16 整数倍最近邻预放大至 96×96 原生像素 +
//!   通用终端 6×6 半块真彩回退，统一 6×3 正方形槽位）与告警文案承载语义色。

pub mod avatar;
pub mod avatar_native;
pub mod interaction;
pub mod model;
pub mod render;
pub mod state;

pub use self::avatar::{
    AVATAR_COLS, AVATAR_PIXEL_HEIGHT, AVATAR_PIXEL_WIDTH, AVATAR_ROWS, AvatarSpriteKind,
    AvatarTone, render_avatar_lines, sprite_for_agent, tone_for_agent,
};
pub use self::avatar_native::{
    NATIVE_AVATAR_COLS, NATIVE_AVATAR_ROWS, NATIVE_AVATAR_SIZE, NATIVE_AVATAR_UPSCALE,
    NATIVE_RENDER_SIZE, NativeAvatarPlacement, NativeGraphicsProtocol, clear_native_avatars,
    flush_native_avatars,
};
pub use self::state::{
    AgentRoleKind, AgentVisualState, MentionPickerState, STUDIO_AVATAR_TICK_MS, STUDIO_MIN_HEIGHT,
    STUDIO_MIN_WIDTH, StudioFocus, StudioState, ViewMode,
};
