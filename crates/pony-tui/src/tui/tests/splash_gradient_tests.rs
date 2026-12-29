//! 原 `tui.rs` 内联测试模块 `mod splash_gradient_tests`（Step1 机械外移）。
//! 重构为「紧凑硬边像素矩阵 + 180° 中心对称 + 品牌纯色板 + 半块消缝渲染 + 零 stdin 读 + 尺寸阶梯」一组门禁。

use super::*;
use crate::tui::AVAILABLE_COMMANDS;

// ── 像素矩阵与色板契约 ─────────────────────────────────────────────────────

/// 两档精雕 2×2 象限像素掩码必须严格匹配声明维度（Rich 32×18 → 16×9 字符、Compact 28×16 → 14×8 字符），
/// 行数为偶数、横向子像素 = 列数 × 2，每行仅含 `'.'` 或 `'#'`。
#[test]
fn splash_pixel_grids_match_declared_dims_and_chars() {
    assert_eq!(RICH_COLS, 16);
    assert_eq!(RICH_SUB_COLS, 32);
    assert_eq!(RICH_ROWS, 18);
    assert_eq!(COMPACT_COLS, 14);
    assert_eq!(COMPACT_SUB_COLS, 28);
    assert_eq!(COMPACT_ROWS, 16);
    assert_eq!(RICH_SUB_COLS, RICH_COLS * 2);
    assert_eq!(COMPACT_SUB_COLS, COMPACT_COLS * 2);
    assert_eq!(RICH_ROWS % 2, 0);
    assert_eq!(COMPACT_ROWS % 2, 0);

    for (name, sub_cols, rows, grid) in [
        ("Rich", RICH_SUB_COLS, RICH_ROWS, &RICH_PIXEL_ART[..]),
        ("Compact", COMPACT_SUB_COLS, COMPACT_ROWS, &COMPACT_PIXEL_ART[..]),
    ] {
        assert_eq!(grid.len(), rows, "{name} 档像素行数不匹配");
        for (y, row) in grid.iter().enumerate() {
            assert_eq!(row.len(), sub_cols, "{name} 档第 {y} 行子像素列数不匹配");
            for (x, ch) in row.chars().enumerate() {
                assert!(
                    ch == '.' || ch == '#',
                    "{name} 档 ({x},{y}) 存在非法字符 {ch:?}"
                );
            }
        }
    }
}

/// 全图必须严格保持 180° 中心对称、字符网格宽高比贴合官方母版 0.895（误差 ≤ 3%）、
/// 具备错位双行中横梁，且中横梁上下与三角内缘间留有水平暗缝（不得糊成实心块）。
#[test]
fn splash_pixel_grids_are_symmetric_with_clear_horizontal_slit() {
    const MASTER_ASPECT: f64 = 0.895;
    for (name, cols, sub_cols, rows, grid) in [
        ("Rich", RICH_COLS, RICH_SUB_COLS, RICH_ROWS, &RICH_PIXEL_ART[..]),
        ("Compact", COMPACT_COLS, COMPACT_SUB_COLS, COMPACT_ROWS, &COMPACT_PIXEL_ART[..]),
    ] {
        let aspect = cols as f64 / rows as f64;
        assert!(
            ((aspect - MASTER_ASPECT) / MASTER_ASPECT).abs() <= 0.03,
            "{name} 档宽高比 {aspect:.3} 偏离母版 {MASTER_ASPECT:.3} 超过 3%"
        );

        // 全图 180° 中心对称：非空白轮廓完全镜像
        for y in 0..rows {
            for x in 0..sub_cols {
                let a = grid[y].as_bytes()[x] != b'.';
                let b = grid[rows - 1 - y].as_bytes()[sub_cols - 1 - x] != b'.';
                assert_eq!(a, b, "{name} 档 ({x},{y}) 破坏了 180° 旋转对称");
            }
        }

        // 中横梁双行（上行左起 sub_cols-1 列、下行右收 1..sub_cols）
        let mid_top = rows / 2 - 1;
        let mid_bot = rows / 2;
        assert!(
            grid[mid_top].as_bytes()[..sub_cols - 1].iter().all(|&b| b != b'.'),
            "{name} 档中横梁上行 y={mid_top} 必须连通"
        );
        assert!(
            grid[mid_bot].as_bytes()[1..].iter().all(|&b| b != b'.'),
            "{name} 档中横梁下行 y={mid_bot} 必须连通"
        );

        // 中横梁上下必须保留水平暗缝，防止与内三角粘连
        assert!(
            grid[mid_top - 1].as_bytes()[4..].iter().all(|&b| b == b'.'),
            "{name} 档中横梁上方 y={} 必须保留水平暗缝",
            mid_top - 1
        );
        assert!(
            grid[mid_bot + 1].as_bytes()[..sub_cols - 4].iter().all(|&b| b == b'.'),
            "{name} 档中横梁下方 y={} 必须保留水平暗缝",
            mid_bot + 1
        );
    }
}

/// 6 节点平滑品牌渐变与 256 色降级表必须高饱和、与画布色区分明显、平滑过渡无噪点跳变，
/// 且同时覆盖暖金与紫红双色系。
#[test]
fn splash_palette_keeps_vivid_warm_and_purple_brand_hues() {
    let canvas = [18u8, 16, 14];
    let mut has_warm = false;
    let mut has_purple = false;
    let mut prev: Option<[u8; 3]> = None;
    for t in (0..=1000).step_by(50) {
        let rgb = splash_gradient_rgb(t);
        let chroma = rgb.iter().max().unwrap() - rgb.iter().min().unwrap();
        assert!(
            chroma >= 80,
            "渐变 t={t} 彩度偏低 ({chroma})，不得出现灰雾色：{rgb:?}"
        );
        let delta: i32 = rgb
            .iter()
            .zip(canvas.iter())
            .map(|(a, b)| (*a as i32 - *b as i32).abs())
            .sum();
        assert!(delta >= 150, "渐变 t={t} 与画布过于接近：{rgb:?}");
        if let Some(p) = prev {
            let step_diff: i32 = rgb
                .iter()
                .zip(p.iter())
                .map(|(a, b)| (*a as i32 - *b as i32).abs())
                .sum();
            assert!(step_diff <= 60, "渐变步进存在跳变噪点 ({step_diff})");
        }
        prev = Some(rgb);
        if rgb[0] > rgb[2] && rgb[1] > rgb[2] {
            has_warm = true;
        }
        if rgb[2] > rgb[0] {
            has_purple = true;
        }
    }
    for &c256 in &SPLASH_INDEXED_256 {
        assert!(c256 >= 16, "256 色索引应落在扩展色盘：{c256}");
    }
    assert!(has_warm, "渐变必须包含暖金高光色系");
    assert!(has_purple, "渐变必须包含深紫收尾色系");
}

// ── 真彩门禁与纯半块消缝渲染（零 AA 灰边）────────────────────────────────

#[test]
fn splash_colorterm_truecolor_gate() {
    assert!(colorterm_supports_truecolor(Some("truecolor")));
    assert!(colorterm_supports_truecolor(Some("24bit")));
    assert!(colorterm_supports_truecolor(Some("TRUECOLOR")));
    assert!(!colorterm_supports_truecolor(Some("256")));
    assert!(!colorterm_supports_truecolor(Some("")));
    assert!(!colorterm_supports_truecolor(None));
}

/// 验证全量 16 种硬边 2×2 象限块渲染（零 AA 灰边）：
/// 1) 全空 → 无样式空格；2) 1~3 子像素 → 对应象限字形且只设纯色 `fg` 无 `bg`；
/// 3) 全亮近色 → `█` 实心块消缝无 `bg`；4) 全亮大色差 → `▀` 带 `fg`+`bg` 保留纵向渐变；
///    且真彩输出 `Color::Rgb`、非真彩输出 `Color::Indexed`。
#[test]
fn splash_quadrant_pixel_span_covers_hard_edges_and_gradient_without_aa() {
    use ratatui::style::Color;

    for truecolor in [true, false] {
        let empty = splash_quadrant_pixel_span([None, None, None, None], truecolor);
        assert_eq!(empty.content.as_ref(), " ");
        assert_eq!(empty.style, Style::default());

        for (cells, expected_glyph) in [
            ([Some(0), None, None, None], "▘"),
            ([None, Some(100), None, None], "▝"),
            ([None, None, Some(800), None], "▖"),
            ([None, None, None, Some(950)], "▗"),
            ([Some(200), None, Some(220), None], "▌"),
            ([None, Some(300), None, Some(320)], "▐"),
            ([Some(400), Some(420), None, None], "▀"),
            ([None, None, Some(500), Some(520)], "▄"),
            ([Some(100), Some(150), Some(200), None], "▛"),
            ([Some(100), Some(150), None, Some(200)], "▜"),
            ([Some(600), None, Some(650), Some(700)], "▙"),
            ([None, Some(600), Some(650), Some(700)], "▟"),
        ] {
            let span = splash_quadrant_pixel_span(cells, truecolor);
            assert_eq!(span.content.as_ref(), expected_glyph);
            assert!(span.style.bg.is_none(), "边缘象限格 {expected_glyph} 不得写死 bg");
            let fg = span.style.fg.expect("像素格必须带 fg");
            if truecolor {
                assert!(matches!(fg, Color::Rgb(_, _, _)));
            } else {
                assert!(matches!(fg, Color::Indexed(_)));
            }
        }

        let solid = splash_quadrant_pixel_span(
            [Some(500), Some(500), Some(510), Some(510)],
            truecolor,
        );
        assert_eq!(solid.content.as_ref(), "█", "上下近似色应合并为实心块消缝");
        assert!(solid.style.bg.is_none());

        let split = splash_quadrant_pixel_span(
            [Some(100), Some(100), Some(800), Some(800)],
            truecolor,
        );
        assert_eq!(split.content.as_ref(), "▀");
        assert!(split.style.fg.is_some() && split.style.bg.is_some());
    }
}

/// 源码级守卫：启动期不得引入任何终端能力查询（它会阻塞读 stdin 并关闭 raw mode）。
#[test]
fn splash_probe_never_reads_stdin() {
    let forbidden = ["from_query", "_stdio("].concat();
    for rel in ["/src/tui.rs", "/src/tui/splash.rs"] {
        let path = format!("{}{rel}", env!("CARGO_MANIFEST_DIR"));
        let source = std::fs::read_to_string(&path).expect("读取源码");
        assert!(
            !source.contains(&forbidden),
            "启动期品牌标必须保持零 stdin 读（{rel}）：`{forbidden}` 会吞用户按键并关闭 raw mode"
        );
    }
}

// ── 渲染栅格：行数 / 列宽不越界 ─────────────────────────────────────────────

/// 品牌画每档的字符行数必须 = 像素行/2；每行品牌格只使用全量 16 种硬边象限字形且格数 = 列数。
#[test]
fn splash_banner_grid_matches_tier() {
    let state = TuiState {
        model: "m".to_string(),
        current_provider_id: "p".to_string(),
        workspace: std::path::PathBuf::from("/w"),
        ..Default::default()
    };

    for tier in [SplashTier::Rich, SplashTier::Compact] {
        let cols = tier.cols();
        let rows = tier.rows();
        let lines = pony_banner_lines(&state, tier);
        assert_eq!(lines.len(), rows / 2, "字符行数必须 = 像素行/2");

        for (r, line) in lines.iter().enumerate() {
            // spans[0] 是前导空格，其后恰好 cols 个像素格，再接 3 列分隔与信息列。
            let cells = line
                .spans
                .iter()
                .skip(1)
                .take_while(|span| QUADRANT_CELLS.contains(&span.content.as_ref()))
                .count();
            assert_eq!(cells, cols, "第 {r} 行品牌格数必须 = 列数 {cols}");
            assert!(
                line.width() <= 1 + cols + 3 + 48,
                "第 {r} 行行宽越界: {}",
                line.width()
            );
        }
    }
}

#[test]
fn splash_long_workspace_path_does_not_downgrade_rich_tier() {
    let state = TuiState {
        model: "claude-opus-4-6-thinking-super-long-model-name".to_string(),
        current_provider_id: "antigravity-enterprise".to_string(),
        workspace: std::path::PathBuf::from(
        "/Users/developer/very/deeply/nested/workspace/directory/pony-agent-monorepo",
    ),
        ..Default::default()
    };
    let lines = splash_banner(&state, 80, 32).expect("80x32 应展示品牌画");
    assert_eq!(
        lines.len(),
        RICH_ROWS / 2,
        "长路径应优雅截断，不得把 Rich 档挤降档"
    );
    assert!(
        lines.iter().all(|l| l.width() <= 80),
        "截断后每行宽度不得超过终端宽度 80"
    );
}

#[test]
fn splash_compact_narrow_widths_never_overflow_and_tear_logo() {
    let state = TuiState {
        model: "claude-opus-4-6-thinking".to_string(),
        current_provider_id: "ponyllm".to_string(),
        workspace: std::path::PathBuf::from("/home/dev/pony-agent"),
        ..Default::default()
    };
    // 特别覆盖窄列边界：Compact 标题行省略版本号后必须严格不超宽、不折行撕裂字符画。
    for width in 20..=45 {
        if let Some(lines) = splash_banner(&state, width, 24) {
            for (idx, line) in lines.iter().enumerate() {
                assert!(
                    line.width() <= width,
                    "width={width} 第 {idx} 行溢出：{} > {width}",
                    line.width()
                );
            }
        }
    }
}

#[test]
fn splash_curated_commands_all_exist_in_available_commands() {
    for (cmd, _) in SPLASH_CURATED_COMMANDS {
        assert!(
            AVAILABLE_COMMANDS.iter().any(|(avail, _)| avail == cmd),
            "首页精选命令 `{cmd}` 必须存在于 AVAILABLE_COMMANDS 中"
        );
    }
}

#[test]
fn splash_workbench_renders_two_columns_and_recent_sessions() {
    let state = TuiState {
        session_id: "current-empty".to_string(),
        active_workspace_id: Some("ws-a".to_string()),
        session_list: vec![
        SessionItem {
            id: "current-empty".to_string(),
            title: "当前空会话不应出现".to_string(),
            updated_at: "刚刚".to_string(),
            turn_count: 0,
            workspace_id: Some("ws-a".to_string()),
            workspace_label: Some("pony-agent".to_string()),
            archived: false,
        },
        SessionItem {
            id: "sess-archived".to_string(),
            title: "已归档会话".to_string(),
            updated_at: "10:00".to_string(),
            turn_count: 2,
            workspace_id: Some("ws-a".to_string()),
            workspace_label: Some("pony-agent".to_string()),
            archived: true,
        },
        SessionItem {
            id: "sess-other".to_string(),
            title: "其他工作区超长标题验证截断与对齐边界对齐测试任务说明".to_string(),
            updated_at: "昨天".to_string(),
            turn_count: 3,
            workspace_id: Some("ws-b".to_string()),
            workspace_label: Some("other-repo".to_string()),
            archived: false,
        },
        SessionItem {
            id: "sess-local".to_string(),
            title: "优化 TUI 启动页清晰度".to_string(),
            updated_at: "06:30".to_string(),
            turn_count: 5,
            workspace_id: Some("ws-a".to_string()),
            workspace_label: Some("pony-agent".to_string()),
            archived: false,
        },
    ],
        ..Default::default()
    };

    let picked = splash_recent_sessions(&state, SPLASH_RECENT_LIMIT);
    assert_eq!(picked.len(), 2);
    assert_eq!(picked[0].id, "sess-other", "按最新顺序取前 N 条，排除当前空会话与已归档会话");
    assert_eq!(picked[1].id, "sess-local");

    let wide = splash_workbench_lines(&state, 100, SPLASH_RECENT_LIMIT);
    let hairline_w = 2 + 82;
    for (idx, line) in wide.iter().enumerate() {
        assert!(
            line.width() <= hairline_w,
            "宽屏第 {idx} 行超出工作台右缘：{} > {hairline_w}",
            line.width()
        );
    }
    let wide_text: String = wide
        .iter()
        .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(wide_text.contains("快速开始"));
    assert!(wide_text.contains("常用快捷键"));
    assert!(wide_text.contains("最近会话"));
    let recent_header_idx = wide
        .iter()
        .position(|l| l.spans.iter().any(|s| s.content.contains("最近会话")))
        .expect("应渲染最近会话标题行");
    let recent_header_gap: Vec<usize> = wide[recent_header_idx - 2..recent_header_idx]
        .iter()
        .map(|l| l.width())
        .collect();
    assert_eq!(
        recent_header_gap,
        vec![0, 0],
        "最近会话标题与上方快速开始/常用快捷键之间应留 2 行呼吸间距"
    );
    let local_row = wide
        .iter()
        .find(|l| l.spans.iter().any(|s| s.content.contains("优化 TUI 启动页清晰度")))
        .expect("应渲染当前工作区最近会话行");
    let local_row_text: String = local_row.spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(
        local_row_text.starts_with("  › 优化 TUI 启动页清晰度"),
        "摘要必须在左侧起始位置：{local_row_text:?}"
    );
    assert!(
        local_row_text.ends_with("pony-agent · 06:30"),
        "当前工作区与时间应右端对齐：{local_row_text:?}"
    );
    assert_eq!(
        local_row.width(),
        hairline_w,
        "最近会话行应严格右对齐到工作台右缘"
    );
    assert!(wide_text.contains("other-repo · 昨天"));
    assert!(!wide_text.contains("当前空会话不应出现"));
    assert!(wide_text.contains("键入 / 查看全部命令"));

    let narrow = splash_workbench_lines(&state, 56, 0);
    let narrow_text: String = narrow
        .iter()
        .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(narrow_text.contains("快速开始"));
    assert!(!narrow_text.contains("常用快捷键"), "窄屏应降级为单栏");
    assert!(!narrow_text.contains("最近会话"), "show_recent=false 时不展示最近会话");

    // 极窄宽度下最近会话行不得越界或 panic。
    let tiny = splash_workbench_lines(&state, 10, 2);
    assert!(
        !tiny.iter().any(|l| l.spans.iter().any(|s| s.content.contains("最近会话"))),
        "极窄终端（row_budget < 8）应跳过最近会话渲染"
    );
}

#[test]
fn splash_recent_sessions_takes_latest_five_and_supports_arrow_selection() {
    let mut state = TuiState {
        session_id: "current-empty".to_string(),
        active_workspace_id: Some("ws-a".to_string()),
        session_list: (1..=7)
        .map(|i| SessionItem {
            id: format!("sess-{i}"),
            title: format!("历史会话 {i}"),
            updated_at: format!("10:0{i}"),
            turn_count: i,
            workspace_id: Some(if i % 2 == 0 { "ws-b" } else { "ws-a" }.to_string()),
            workspace_label: if i == 3 {
                None
            } else {
                Some(if i % 2 == 0 { "repo-b" } else { "repo-a" }.to_string())
            },
            archived: false,
        })
        .collect(),
        ..Default::default()
    };

    // 1. 最多取最新的 5 个
    let picked = splash_recent_sessions(&state, SPLASH_RECENT_LIMIT);
    assert_eq!(SPLASH_RECENT_LIMIT, 5);
    assert_eq!(picked.len(), 5);
    assert_eq!(
        picked.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        vec!["sess-1", "sess-2", "sess-3", "sess-4", "sess-5"]
    );

    // 2. 充足视口高度下 build_empty_state_lines 渲染 5 条，且均含工作区名（缺失 label 时回退 workspace_id）
    let body = build_empty_state_lines(&state, 100, 40, 0);
    let body_text: String = body
        .iter()
        .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(body_text.contains("› 历史会话 1") && body_text.contains("repo-a · 10:01"));
    assert!(body_text.contains("› 历史会话 2") && body_text.contains("repo-b · 10:02"));
    assert!(body_text.contains("› 历史会话 3") && body_text.contains("ws-a · 10:03"));
    assert!(body_text.contains("› 历史会话 5") && body_text.contains("repo-a · 10:05"));
    assert!(!body_text.contains("历史会话 6"));

    // 3. 初始未选中，Down 选中首条，Up 选中末条，边界收敛且 Enter 能取到目标 session_id
    assert_eq!(state.splash_recent_selected, None);
    assert_eq!(selected_splash_recent_session_id(&state), None);

    assert!(move_splash_recent_selection(&mut state, 1));
    assert_eq!(state.splash_recent_selected, Some(0));
    assert_eq!(selected_splash_recent_session_id(&state).as_deref(), Some("sess-1"));

    assert!(move_splash_recent_selection(&mut state, 1));
    assert_eq!(state.splash_recent_selected, Some(1));
    assert_eq!(selected_splash_recent_session_id(&state).as_deref(), Some("sess-2"));

    // 选中行渲染高亮指示符 `▸ `
    let rendered = splash_workbench_lines(&state, 100, SPLASH_RECENT_LIMIT);
    let selected_rows: Vec<String> = rendered
        .iter()
        .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
        .filter(|line| line.contains("▸ "))
        .collect();
    assert_eq!(selected_rows.len(), 1);
    assert!(selected_rows[0].starts_with("  ▸ 历史会话 2"));
    assert!(selected_rows[0].ends_with("repo-b · 10:02"));

    // 输入字符自动清空选中态，避免误触 Enter 加载历史会话
    state.insert_char('a');
    assert_eq!(state.splash_recent_selected, None);
    assert_eq!(selected_splash_recent_session_id(&state), None);

    // 清空输入后按 Up 从末条（第 5 条）开始向上选择
    state.clear_input();
    assert!(move_splash_recent_selection(&mut state, -1));
    assert_eq!(state.splash_recent_selected, Some(4));
    assert_eq!(selected_splash_recent_session_id(&state).as_deref(), Some("sess-5"));
}

#[test]
fn splash_recent_row_caps_long_workspace_and_hides_it_on_narrow_width() {
    let state = TuiState {
        session_id: "current-empty".to_string(),
        session_list: vec![SessionItem {
            id: "sess-long-ws".to_string(),
            title: "这是一条用于验证摘要保底宽度的会话标题".to_string(),
            updated_at: "11-21 14:05".to_string(),
            turn_count: 1,
            workspace_id: Some("ws-long".to_string()),
            workspace_label: Some("very-long-workspace-name-exceeding-twenty-columns".to_string()),
            archived: false,
        }],
        ..Default::default()
    };

    // 宽屏：长 workspace 被上限截断（≤20 列），且与时间一起右对齐，不挤占摘要
    let wide = splash_workbench_lines(&state, 100, SPLASH_RECENT_LIMIT);
    let wide_row = wide
        .iter()
        .find(|l| l.spans.iter().any(|s| s.content.contains("这是一条用于验证摘要保底宽度")))
        .expect("宽屏应完整保留摘要主体");
    let wide_text: String = wide_row.spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(wide_text.starts_with("  › 这是一条用于验证摘要保底宽度的会话标题"));
    assert!(wide_text.ends_with(" · 11-21 14:05"));
    assert!(wide_text.contains("very-long-workspace"));
    assert!(wide_text.contains("… · 11-21 14:05"));
    assert_eq!(wide_row.width(), 2 + 82);

    // 窄屏（width=36 → section_w=32, row_budget=30）：优先隐藏 workspace，保留摘要 + 时间右对齐
    let narrow = splash_workbench_lines(&state, 36, SPLASH_RECENT_LIMIT);
    let narrow_row = narrow
        .iter()
        .find(|l| l.spans.iter().any(|s| s.content.contains("这是一条")))
        .expect("窄屏仍应保留最近会话行");
    let narrow_text: String = narrow_row.spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(!narrow_text.contains("very-long"), "窄屏应优先隐去 workspace：{narrow_text:?}");
    assert!(narrow_text.ends_with("11-21 14:05"), "窄屏时间仍应右端对齐：{narrow_text:?}");
    assert_eq!(narrow_row.width(), 2 + 32);
}

/// 初始化页「最近会话」与 `/resume` 同一可见性口径：子智能体 / 队友子会话一律不出现。
///
/// 回归锚点：队友会话现行 id 是 `team-{target}-{8hex}`（不是历史的 `teammate-*`），
/// 曾经因为 `classify_session_id` 只认 `teammate-` 而漏进初始化页。
#[test]
fn splash_recent_sessions_hides_subagent_and_teammate_sessions() {
    let state = TuiState {
        session_id: "pa_0190d0c0-0000-7000-8000-000000000000".to_string(),
        session_list: vec![
        SessionItem {
            id: "team-reviewer-1a2b3c4d".to_string(),
            title: "队友子会话不应出现".to_string(),
            updated_at: "12:00".to_string(),
            turn_count: 3,
            workspace_id: Some("ws-a".to_string()),
            workspace_label: Some("pony-agent".to_string()),
            archived: false,
        },
        SessionItem {
            id: "subagent-9f8e7d6c".to_string(),
            title: "子智能体会话不应出现".to_string(),
            updated_at: "11:00".to_string(),
            turn_count: 2,
            workspace_id: Some("ws-a".to_string()),
            workspace_label: Some("pony-agent".to_string()),
            archived: false,
        },
        SessionItem {
            id: "teammate-legacy-0000".to_string(),
            title: "历史队友会话不应出现".to_string(),
            updated_at: "10:00".to_string(),
            turn_count: 1,
            workspace_id: Some("ws-a".to_string()),
            workspace_label: Some("pony-agent".to_string()),
            archived: false,
        },
        SessionItem {
            id: "sess-main".to_string(),
            title: "主会话应出现".to_string(),
            updated_at: "09:00".to_string(),
            turn_count: 1,
            workspace_id: Some("ws-a".to_string()),
            workspace_label: Some("pony-agent".to_string()),
            archived: false,
        },
    ],
        ..Default::default()
    };

    let picked = splash_recent_sessions(&state, SPLASH_RECENT_LIMIT);
    assert_eq!(
        picked.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(),
        vec!["sess-main"],
        "初始化页最近会话只展示主会话"
    );
    assert_eq!(splash_recent_nav_count(&state), 1, "导航条数与可见条数同源");
}
