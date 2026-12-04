# Agent Note: TUI 启动页 Logo 重构为紧凑硬边像素徽标

Status: implemented

相关前序记录：
- [2026-11-08-tui-splash-logo-coverage-resample.md](2026-11-08-tui-splash-logo-coverage-resample.md)（已被本记录取代）
- [2026-11-08-tui-splash-master-truecolor-bitmap.md](2026-11-08-tui-splash-master-truecolor-bitmap.md)（已被本记录取代）
- [2026-11-09-tui-splash-logo-scale-third.md](2026-11-09-tui-splash-logo-scale-third.md)（已被本记录取代）

方案参考：[docs/design/tui-splash-logo.md](../../../docs/design/tui-splash-logo.md)。

## Problem

既有启动页品牌标采用「高分辨率平滑母版连续面积重采样 + 向画布色 alpha 抗锯齿混色 + 2×2 象限块字符近似 + 图形协议终端叠盖 704×768 位图」路线，存在三个相互强化的体验问题：

1. **视觉占用过大**：Rich 档占用 22 列 × 12 字符行（Compact 14 列 × 8 行），而右侧品牌与会话信息仅 4 行，高度达到信息区的 3 倍，挤压了首屏「最近会话」列表的可见空间。
2. **边缘发糊而非像素风格**：由细线条母版做连续降采样并经 `splash_composite_color` 混色后产生大量低覆盖率暗淡过渡灰块；2×2 象限块对 4 子像素做双色平均且在部分等宽字体下留缝，整体发虚，缺乏现代终端 CLI（如 Antigravity CLI）的硬边像素徽标锐利感。
3. **双路径割裂与额外依赖**：支持 Kitty/Sixel/iTerm2 的终端会叠盖平滑缩放的高分辨率 PNG 位图，与字符终端路径观感不一，且为此在 `crates/pony-tui/Cargo.toml` 长期携带 `ratatui-image` 与 `image` 两个依赖及 150KB+ 内嵌 PNG 资产。

## Decision

1. **切换为数学精雕的紧凑硬边 2×2 象限掩码与 24-bit 平滑渐变（全终端统一）**：在 `crates/pony-tui/src/tui/splash.rs` 内联定义两档 180° 中心对称精雕二值掩码（恒定 3px 等斜率笔直斜边 + 2px 匀称暗槽与内三角）与 6 节点无级品牌渐变（暖杏金→亮珊瑚橙→炽红玫红→洋红紫→深莓紫→靛蓝紫，零量化噪点；非真彩降级 10 阶 xterm-256）：
   - **Rich 档**：`RICH_PIXEL_ART` 32×18 子像素（渲染为 **16 列 × 9 字符行**，宽高比 `0.889`，误差 `-0.7%`，左侧 1 列留白 + 3 列间隔后接 4 行信息列）。
   - **Compact 档**：`COMPACT_PIXEL_ART` 28×16 子像素（渲染为 **14 列 × 8 字符行**，宽高比 `0.875`，误差 `-2.2%`）。
   - 高度阶梯阈值：`SPLASH_RICH_MIN_LINES = 26`、`SPLASH_COMPACT_MIN_LINES = 22`，Rich 档宽度阈值 `cols + 28`（44 列）。
2. **全量 16 种硬边 2×2 象限块渲染与消缝合并（零 AA 灰边）**：`splash_quadrant_pixel_span` 使用标准 Block Elements 象限字形表（`QUADRANT_CELLS` 16 项）——全空输出空格；1~3 个子像素亮仅设纯色 `fg`、不写死背景色（透明透出画布底色，彻底消除旧版 #171 的半透明灰雾）；4 子像素全亮时，若上下曼哈顿色差 ≤ 18（或 256 色同索引）合并为单色实心块 `█` 消除等宽字体水平细缝，否则输出 `▀` 指定 `fg`/`bg` 保留渐变。真彩终端输出 `Color::Rgb`，非真彩终端输出 `Color::Indexed`。
3. **移除图形协议位图路径与生成链路**：删除 `crates/pony-tui/src/tui/splash_coverage.rs`、`crates/pony-tui/assets/splash-logo.png` 与 `scripts/generate-splash-logo.py`；从 `crates/pony-tui/Cargo.toml` 卸载 `ratatui-image` 与 `image` 依赖；从 `crates/pony-tui/src/tui/state.rs`、`crates/pony-tui/src/tui/runtime_bridge/bootstrap.rs`、`crates/pony-tui/src/tui/render/mod.rs` 与 `crates/pony-tui/src/tui.rs` 移除 `SplashImage`、`init_splash_image`、`StatefulImage` 位图叠加及环境探测路径。继续保留 `splash_probe_never_reads_stdin` 守卫，确保启动期绝对零 stdin 读。
4. **验证收口**：`crates/pony-tui/src/tui/tests/splash_gradient_tests.rs` 校验几何掩码维度、180° 对称性、母版宽高比误差（≤ 3%）、暗缝镂空完整性、6 节点平滑渐变彩度/平滑性/双色系分布、全量 16 种硬边象限块与消缝合并（无 AA 灰边）、真彩门禁及各宽度不溢出；配合 `tui_startup_input_guard` 与 `cargo:check:release` 收口。

## Alternatives considered

- **方案 B（母版自动硬像素化，12~14 列 × 6~7 行）**：保留 `scripts/generate-splash-logo.py` 与母版自动派生，仅关闭 AA 混色改为硬阈值。由于母版折带线条较细，在低像素栅格下硬阈值会导致斜边断线或吞掉双三角内部 1px 镂空，历次调参已证明无法自动兼顾紧凑尺寸与负形清晰度，故落选。
- **方案 C（极简迷你徽标，约 8 列 × 4 行）**：高度与右侧 4 行元信息严格等高，但 8×8 像素网格不足以同时表达双三角轮廓、1px 镂空与水平暗缝，图形易退化为模糊色块，品牌辨识度不足，故落选。
- **保留图形协议位图叠加**：即使改为像素化 PNG，Kitty/Sixel 协议缩放、tmux 透传差异及 `ratatui-image` 字体像素猜测（`TIOCGWINSZ` 回退）仍会造成不同终端尺寸/清晰度割裂；统一纯半块渲染可在全部终端获得像素级一致的锐利输出，故不再保留位图叠加。

## Consequences

- **收益**：启动页 Logo 高度由 12 字符行缩减至 9 字符行（Rich）/ 8 字符行（Compact），在严格保持母版 60° 双三角比例（误差 ≤ 2.2%）与 2px 饱满折带的同时释放 3 行首屏空间；彻底消除边缘灰雾与象限块缝隙；跨终端（Kitty、WezTerm、Ghostty、Windows Terminal、tmux、SSH）观感完全一致；`pony-tui` 卸载 `ratatui-image` 与 `image` 两个依赖并移除 150KB+ 二进制 PNG 资源。
- **代价**：像素矩阵改为在 `crates/pony-tui/src/tui/splash.rs` 内手工维护，若未来品牌标形状改版需同步更新 `RICH_PIXEL_ART` / `COMPACT_PIXEL_ART`。
- **恢复条件**：仅当未来 TUI 需要展示非启动页品牌标的通用用户图片/媒体预览时，才重新评估引入 `ratatui-image` / `image` 依赖与零 I/O 协议判定。
