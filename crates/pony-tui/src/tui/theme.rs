//! Design tokens（原 `tui.rs` 内联 `mod theme`，机械外移，内容零改动）。
//! 单一真值源：所有颜色只在此定义，禁止在渲染层写死 `Color::Rgb`。

use ratatui::style::Color;

pub const CANVAS: Color = Color::Rgb(18, 16, 14);
pub const SURFACE: Color = Color::Rgb(27, 25, 22);
pub const SURFACE_SEL: Color = Color::Rgb(40, 37, 32);
/// 代码块材质底色：加强深沉温暖的陶土黑底，对比鲜明同时与整套陶土暖黑画布自然呼应。
pub const CODE_FILL: Color = Color::Rgb(36, 25, 22);
/// 子会话底栏低饱和胶囊底色：按语义态轻微着色，与主会话纯画布底栏形成清晰区隔而不刺眼。
pub const SUB_PILL_BG: Color = Color::Rgb(46, 32, 26);
pub const SUB_PILL_WARN_BG: Color = Color::Rgb(46, 40, 26);
pub const SUB_PILL_DANGER_BG: Color = Color::Rgb(48, 30, 30);
pub const INK: Color = Color::Rgb(232, 229, 224);
pub const INK_SOFT: Color = Color::Rgb(203, 200, 195);
pub const MUTED: Color = Color::Rgb(162, 155, 146);
pub const FAINT: Color = Color::Rgb(124, 118, 110);
/// wave-39 v3 R10：指标行专用，比 FAINT 再暗一档（终端无法改字号，以低对比度表达「更小更弱」）。
pub const GHOST: Color = Color::Rgb(104, 98, 90);
pub const HAIRLINE: Color = Color::Rgb(52, 47, 41);
/// 强调色：更深沉醒目的陶土色（深赤陶色 Terracotta，温暖有质感）。
pub const ACCENT: Color = Color::Rgb(214, 114, 80);
/// 角色竖条等「结构性强调」用次级陶土色。
pub const ACCENT_DIM: Color = Color::Rgb(180, 92, 62);
/// 强化强调色：行内 **强调** 专用，明艳饱满的陶土砖红色，凸显视觉重点。
pub const EMPHASIS: Color = Color::Rgb(232, 128, 92);
/// 明亮陶土色（Bright Terracotta）：提问标题、重点问题专用，温润明亮且醒目。
pub const TERRACOTTA_BRIGHT: Color = Color::Rgb(242, 142, 102);
pub const SUCCESS: Color = Color::Rgb(140, 172, 137);
pub const DANGER: Color = Color::Rgb(199, 130, 125);
pub const WARN: Color = Color::Rgb(199, 176, 126);
/// 勾选/完成标记的**唯一**颜色：一律灰，不参与强调色与语义色。
///
/// 完成是弱化信息——面板里的勾选如果跟着 ACCENT/SUCCESS 变彩，会在整屏陶土暖灰里
/// 变成突兀的彩色噪点。
///
/// **唯一完成标记是 [`crate::tui::GLYPH_CHECK`]**（`✓` + VS15 U+FE0E，强制文本
/// 呈现）。渲染层禁止再出现裸 `✓` / `✔` / `✅` / `⛔` / `⏸`：这些码位或被终端回落到
/// 彩色 emoji 字体（`✔` U+2714、`✓` U+2713 为 Emoji 候选），或是 `Emoji_Presentation=Yes`
/// （`✅` U+2705、`⛔` U+26D4、`⏸` U+23F8），会**无视 ANSI 前景色**画出彩色/紫色字形。
/// 暂停与所有「否定」态（阻塞/失败/终止）分别走 [`crate::tui::GLYPH_PAUSED`] /
/// [`crate::tui::GLYPH_CROSS`]。
pub const CHECK: Color = MUTED;

// ── VS Code Dark+ / Modern 经典语法配色 ──
pub const VSCODE_KEYWORD: Color = Color::Rgb(197, 134, 192);   // 紫色 (fn, let, pub, return, if, match)
pub const VSCODE_CONTROL: Color = Color::Rgb(224, 108, 117);   // 控流深粉
pub const VSCODE_STRING: Color = Color::Rgb(206, 145, 120);    // 橙粉色 "string"
pub const VSCODE_COMMENT: Color = Color::Rgb(106, 153, 85);    // 橄榄绿 // comment
pub const VSCODE_TYPE: Color = Color::Rgb(78, 201, 176);       // 青碧色 Option, Result, Vec, String
pub const VSCODE_NUMBER: Color = Color::Rgb(181, 206, 168);    // 淡青绿 123, 0.42
pub const VSCODE_VARIABLE: Color = Color::Rgb(156, 220, 254);  // 天蓝色 self, args, variables
pub const VSCODE_ATTR: Color = Color::Rgb(86, 156, 214);       // 鲜亮蓝 #[], @decorator

// ── 工坊模式（Studio）与 8×8 半块像素头像调色板（零蓝色） ──
pub const STUDIO_PROG_TRACK: Color = Color::Rgb(44, 41, 36);
pub const STUDIO_PROG_FILL: Color = Color::Rgb(178, 174, 166);
pub const STUDIO_BADGE_BG: Color = Color::Rgb(42, 39, 34);
pub const AVATAR_JADE_1: Color = Color::Rgb(46, 134, 98);
pub const AVATAR_JADE_2: Color = Color::Rgb(79, 192, 146);
pub const AVATAR_JADE_3: Color = Color::Rgb(142, 224, 188);
pub const AVATAR_MOSS_1: Color = Color::Rgb(96, 130, 62);
pub const AVATAR_MOSS_2: Color = Color::Rgb(140, 184, 94);
pub const AVATAR_MOSS_3: Color = Color::Rgb(186, 217, 152);
pub const AVATAR_MAUVE_1: Color = Color::Rgb(126, 86, 102);
pub const AVATAR_MAUVE_2: Color = Color::Rgb(176, 128, 146);
pub const AVATAR_MAUVE_3: Color = Color::Rgb(214, 174, 188);
pub const AVATAR_AMBER_1: Color = Color::Rgb(176, 118, 32);
pub const AVATAR_AMBER_2: Color = Color::Rgb(228, 172, 78);
pub const AVATAR_AMBER_3: Color = Color::Rgb(245, 214, 146);
pub const AVATAR_CORAL_1: Color = Color::Rgb(166, 72, 70);
pub const AVATAR_CORAL_2: Color = Color::Rgb(214, 118, 116);
pub const AVATAR_CORAL_3: Color = Color::Rgb(236, 172, 170);
pub const AVATAR_IDLE_1: Color = Color::Rgb(74, 72, 68);
pub const AVATAR_IDLE_2: Color = Color::Rgb(112, 108, 102);
pub const AVATAR_IDLE_3: Color = Color::Rgb(148, 143, 136);
pub const AVATAR_IVORY: Color = Color::Rgb(240, 236, 226);
pub const AVATAR_PUPIL: Color = Color::Rgb(24, 22, 20);
