//! 交互修复六项验收：Shift+Enter 换行、Ctrl+U 清空、模型优选/默认持久化、
//! 用户块去竖线、输入框可鼠标选择、宽字符选区精确。
//!
//! 手法与 `tui_render_layout.rs` 一致：把 `src/bin/tui.rs` 以模块方式编进测试进程，
//! 直接驱动渲染与纯函数，断言**真实行为**而不是字符串常量。

use pony_tui as tui;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pony_agent_core::agent::config::ProviderRegistryStore;
use ratatui::backend::TestBackend;
use ratatui::style::Modifier;
use ratatui::Terminal;

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn screen(state: &mut tui::TuiState, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|f| tui::ui(f, state)).unwrap();
    terminal.backend().buffer().clone()
}

/// 还原一行真实的终端文本：宽字符右半格是渲染占位空格，复制/搜索时必须跳过，
/// 否则 CJK 会被读成「复 制 要 干 净」。
fn row_text(buf: &ratatui::buffer::Buffer, y: u16) -> String {
    let mut out = String::new();
    let mut skip = 0usize;
    for x in 0..buf.area.width {
        if skip > 0 {
            skip -= 1;
            continue;
        }
        let symbol = buf[(x, y)].symbol();
        let width = tui::str_width(symbol).max(1);
        if width > 1 {
            skip = width - 1;
        }
        out.push_str(symbol);
    }
    out
}

fn line_texts(buf: &ratatui::buffer::Buffer) -> Vec<String> {
    (0..buf.area.height).map(|y| row_text(buf, y)).collect()
}

fn model(id: &str, name: &str) -> tui::ModelItem {
    tui::ModelItem::new(id, name)
}

// ── #1 Shift+Enter 换行（而非发送）────────────────────────────────────────────

#[test]
fn shift_enter_inserts_newline_and_plain_enter_submits() {
    assert_eq!(
        tui::composer_enter_action(&key(KeyCode::Enter, KeyModifiers::SHIFT)),
        tui::ComposerEnterAction::Newline,
        "Shift+Enter 必须是换行"
    );
    assert_eq!(
        tui::composer_enter_action(&key(KeyCode::Enter, KeyModifiers::NONE)),
        tui::ComposerEnterAction::Submit,
        "裸 Enter 必须仍然是发送"
    );
    assert_eq!(
        tui::composer_control_action(&key(KeyCode::Char('j'), KeyModifiers::CONTROL)),
        Some(tui::ComposerControlAction::InsertNewline),
        "Ctrl+J 与 Shift+Enter 同语义"
    );
}

#[test]
fn keyboard_enhancement_push_is_not_gated_by_terminal_probe() {
    // 回归：旧实现依赖 `supports_keyboard_enhancement()` 阻塞探测，tmux/VS Code 内终端被误判为
    // 不支持 ⇒ 标志从未 push ⇒ Shift+Enter 被降级成裸 Enter（＝发送）。
    for term in [
        "xterm-256color",
        "tmux-256color",
        "screen-256color",
        "alacritty",
        "wezterm",
    ] {
        assert!(
            tui::keyboard_enhancement_should_push_for(Some(term)),
            "{term} 必须 push 键盘增强标志"
        );
    }
    assert!(!tui::keyboard_enhancement_should_push_for(Some("dumb")));
    assert!(!tui::keyboard_enhancement_should_push_for(Some("DUMB")));
    assert!(!tui::keyboard_enhancement_should_push_for(None));
}

// ── #2 Ctrl+U 清空整个输入框（流式期也生效）───────────────────────────────────

#[test]
fn ctrl_u_clears_whole_composer_even_mid_stream() {
    let mut state = tui::TuiState::default();
    state.input_buffer = "草稿 hello world".to_string();
    state.input_cursor = 4;
    state.is_streaming = true;

    let ctrl_u = key(KeyCode::Char('u'), KeyModifiers::CONTROL);
    assert_eq!(
        tui::composer_control_action(&ctrl_u),
        Some(tui::ComposerControlAction::ClearInput)
    );
    // 回归护栏：流式守卫不得吞掉输入框编辑类快捷键。
    assert!(
        !tui::should_skip_while_streaming(&ctrl_u),
        "流式中 Ctrl+U 必须放行"
    );
    // 契约演进（`tui-streaming-input` C1，2026-11-06 Lead 裁决）：旧断言
    // 「流式中普通字符被 `should_skip_while_streaming` 丢弃（避免污染草稿）」作废；
    // 新真值 = `streaming_key_disposition == Forward`（事件循环改由该裁决面决定透传）。
    // 真值源：`.dev-team/contract-matrix-tui-streaming-input.md` §2 权威符号表 / §4 A1、A6。
    assert_eq!(
        tui::streaming_key_disposition(&key(KeyCode::Char('x'), KeyModifiers::NONE), false),
        tui::StreamingKeyDisposition::Forward,
        "C1：流式中可打印字符必须 Forward 到输入框（旧断言『流式中丢弃』已作废）"
    );

    // 复刻主循环顺序：流式守卫 → 应用动作。
    if !(state.is_streaming && tui::should_skip_while_streaming(&ctrl_u)) {
        let action = tui::composer_control_action(&ctrl_u).expect("Ctrl+U 必须有动作");
        state.apply_composer_control(action);
    }
    assert!(state.input_buffer.is_empty(), "Ctrl+U 必须清空整个输入框");
    assert_eq!(state.input_cursor, 0);
}

// ── #4 用户消息前无竖线（复制干净）────────────────────────────────────────────

#[test]
fn user_message_copy_text_is_free_of_track_bar() {
    let mut state = tui::TuiState::default();
    state.add_user_message("复制要干净");
    let buf = screen(&mut state, 100, 26);
    let user_row = (0..buf.area.height)
        .find(|y| row_text(&buf, *y).contains("复制要干净"))
        .expect("用户轮未渲染");
    let text = row_text(&buf, user_row);
    assert!(!text.contains('▌'), "用户轮不得再有行首竖线: {text:?}");

    // 复制路径取的是 rendered_lines_text（OSC52），这里直接断言它同样干净。
    state.ensure_full_text();
    let copy_text = state.rendered_lines_text.join("\n");
    assert!(
        !copy_text.contains('▌'),
        "复制文本不得带竖线: {copy_text:?}"
    );
    assert!(
        copy_text.contains("复制要干净"),
        "复制文本丢失正文: {copy_text:?}"
    );
}

// ── #5 输入框内文本可鼠标选择复制 ─────────────────────────────────────────────

#[test]
fn composer_text_is_mouse_selectable_and_extracts_exact_run() {
    let mut state = tui::TuiState::default();
    state.input_buffer = "hello world".to_string();
    state.input_cursor = 11;
    let _ = screen(&mut state, 100, 26);
    let rect = state.last_input_rect.expect("输入框文本区矩形必须记录");
    assert_eq!(
        state.last_input_lines.first().map(String::as_str),
        Some("hello world"),
        "输入框纯文本快照必须与缓冲一致"
    );

    // 点在 'w'（正文区第 6 个显示列）。
    let anchor = tui::selection_point_at(&state, rect.x + 6, rect.y).expect("输入框必须可命中");
    assert!(
        anchor.line >= tui::INPUT_LINE_BASE,
        "输入框选区必须落在 INPUT_LINE_BASE 坐标空间: {anchor:?}"
    );
    assert_eq!(anchor.col, 6, "列号必须按显示列计");

    let head = tui::TextCoord {
        line: anchor.line,
        col: anchor.col + 4,
    };
    let copied = tui::extract_selection_across(
        &state.rendered_lines_text,
        &state.last_input_lines,
        anchor,
        head,
    );
    assert_eq!(copied, "world", "输入框选区复制内容必须精确");
}

// ── #6 宽字符 / 端点 / 偏移的选区精度 ────────────────────────────────────────

#[test]
fn cjk_selection_maps_display_columns_not_char_indexes() {
    let lines = vec!["中文abc".to_string()];
    let coord = |col: usize| tui::TextCoord { line: 0, col };

    // 「文」占显示列 2..=3；点在右半格也整字选中（旧实现每 char 只 +1 列 ⇒ 左漂）。
    assert_eq!(
        tui::extract_selected_by_display_cols(&lines, coord(2), coord(3)),
        "文"
    );
    assert_eq!(
        tui::extract_selected_by_display_cols(&lines, coord(0), coord(3)),
        "中文"
    );
    // 'a' 在显示列 4：选区止于列 3 时不得把它带上。
    assert_eq!(
        tui::extract_selected_by_display_cols(&lines, coord(4), coord(4)),
        "a"
    );
    // 端点反序（从右往左拖）结果必须一致。
    assert_eq!(
        tui::extract_selected_by_display_cols(&lines, coord(3), coord(2)),
        "文"
    );
}

#[test]
fn mouse_hit_test_and_highlight_agree_on_cjk_columns() {
    let mut state = tui::TuiState::default();
    state.add_user_message("中文测试");
    let mut buf = screen(&mut state, 100, 26);
    let chat = state.last_chat_rect.expect("正文矩形必须记录");
    let row = (0..buf.area.height)
        .find(|y| row_text(&buf, *y).contains("中文测试"))
        .expect("用户轮未渲染");

    // 用户块左侧留白 2 列（RAIL）：正文首字「中」从显示列 2 起、占 2 列。
    let anchor = tui::selection_point_at(&state, chat.x + 2, row).expect("正文必须可命中");
    assert_eq!(anchor.col, 2, "命中列必须与渲染列一致（含留白）");

    // 精确性核心：点在「中」的右半格（chat.x+3）必须归约到该字起点列 2，
    // 而不是落到下一个字「文」的起点列 4 —— 否则选区边界会切在字中间。
    let right_half = tui::selection_point_at(&state, chat.x + 3, row).expect("右半格必须可命中");
    assert_eq!(right_half.col, 2, "宽字符右半格必须吸附到字形起点");
    let next_lead = tui::selection_point_at(&state, chat.x + 4, row).expect("下一字必须可命中");
    assert_eq!(next_lead.col, 4, "下一个字形起点列不得漂移");

    // 真实拖拽形态：从「中」内部拖到「文」首列 ⇒ 整字语义只含「中文」。
    state.mouse_selection.anchor = Some(right_half);
    state.mouse_selection.head = Some(next_lead);
    state.mouse_selection.active = true;
    buf = screen(&mut state, 100, 26);

    let reversed = |x: u16| buf[(x, row)].modifier.contains(Modifier::REVERSED);
    assert!(reversed(chat.x + 2), "选中字「中」必须高亮");
    assert!(reversed(chat.x + 4), "选中字「文」必须高亮");
    assert!(
        !reversed(chat.x + 6),
        "选区止于「文」，第三个字不得被带上: {:?}",
        row_text(&buf, row)
    );

    state.ensure_full_text();
    let copied = tui::extract_selection_across(
        &state.rendered_lines_text,
        &state.last_input_lines,
        right_half,
        next_lead,
    );
    assert_eq!(copied, "中文", "高亮范围与复制范围必须一致");
}

// ── #3 模型面板：Ctrl+D 默认 / Ctrl+F 优选 / 优选栏前置 ──────────────────────

fn seed_test_registry(path: &std::path::Path) -> ProviderRegistryStore {
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    let json = r#"{
  "providers": [
    {
      "id": "provider-test",
      "name": "TestProvider",
      "protocol": "openai-completions",
      "base_url": "https://example.invalid/v1",
      "api_key_env_var": "TEST_API_KEY",
      "models": [
        { "id": "alpha", "name": "Model Alpha", "model": "alpha", "temperature": 0.2, "maxOutputTokens": 4096 },
        { "id": "beta", "name": "Model Beta", "model": "beta", "temperature": 0.2, "maxOutputTokens": 4096 }
      ],
      "selected_model_id": "alpha"
    }
  ],
  "selected_provider_id": "provider-test"
}"#;
    std::fs::write(path, json).expect("write test providers.json");
    ProviderRegistryStore::with_path(path)
}

#[test]
fn model_panel_shortcuts_persist_default_and_preferred_to_disk() {
    let dir = std::env::temp_dir().join(format!("pony-six-fixes-{}", std::process::id()));
    let path = dir.join("providers.json");
    let store = seed_test_registry(&path);

    let mut state = tui::TuiState::default();
    state.current_provider_id = "provider-test".to_string();
    state.model_list = vec![model("alpha", "Model Alpha"), model("beta", "Model Beta")];
    state.selected_model_index = 1;

    // Ctrl+D：设默认 + 落盘 providers.json + 同步 state
    assert!(tui::apply_model_panel_shortcut(
        &mut state,
        &key(KeyCode::Char('d'), KeyModifiers::CONTROL),
        &store
    ));
    assert_eq!(store.load_view().active_default_model_id(), Some("beta"));
    assert_eq!(state.default_model_id.as_deref(), Some("beta"));
    assert_eq!(state.model, "beta", "设为默认同时应切换当前模型");

    // Ctrl+F：切换优选 + 落盘 providers.json；再按一次取消（幂等对）
    assert!(tui::apply_model_panel_shortcut(
        &mut state,
        &key(KeyCode::Char('f'), KeyModifiers::CONTROL),
        &store
    ));
    assert_eq!(store.load_view().preferred_model_ids, vec!["beta".to_string()]);
    assert!(state.preferred_model_ids.iter().any(|id| id == "beta"));
    assert!(tui::apply_model_panel_shortcut(
        &mut state,
        &key(KeyCode::Char('f'), KeyModifiers::CONTROL),
        &store
    ));
    assert!(store.load_view().preferred_model_ids.is_empty());
    store.validate_disk_file().expect("providers.json must pass strict validation");

    // 裸 d / f 不是面板快捷键（不能被吞掉）。
    assert!(!tui::apply_model_panel_shortcut(
        &mut state,
        &key(KeyCode::Char('d'), KeyModifiers::NONE),
        &store
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn model_panel_lists_preferred_section_before_full_list() {
    let mut state = tui::TuiState::default();
    state.add_user_message("x");
    state.mode = tui::InteractionMode::SelectingModel;
    state.model_list = vec![model("alpha", "Model Alpha"), model("beta", "Model Beta")];
    state.preferred_model_ids = vec!["beta".to_string()];
    state.default_model_id = Some("alpha".to_string());

    let buf = screen(&mut state, 120, 40);
    let lines = line_texts(&buf);
    let pref_idx = lines
        .iter()
        .position(|line| line.contains("优选"))
        .expect("面板缺少「优选」栏");
    let all_idx = lines
        .iter()
        .position(|line| line.contains("全部模型"))
        .expect("面板缺少「全部模型」栏");
    let beta_idx = lines
        .iter()
        .position(|line| line.contains("Model Beta"))
        .expect("优选模型未出现在面板");

    assert!(pref_idx < all_idx, "「优选」栏必须排在模型列表之前");
    assert!(
        beta_idx > pref_idx && beta_idx < all_idx,
        "优选模型必须落在「优选」栏内（pref={pref_idx}, beta={beta_idx}, all={all_idx}）"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.contains("Model Alpha") && line.contains("默认")),
        "Ctrl+D 设定的默认模型必须有「默认」徽标: {lines:?}"
    );
}

// ── ADR 0100：优选行参与统一导航 + 优选/全部模型之间 1 行间距 ─────────────────

#[test]
fn model_panel_preferred_rows_are_navigable_and_selectable() {
    let mut state = tui::TuiState::default();
    state.model_list = vec![model("alpha", "Model Alpha"), model("beta", "Model Beta")];
    state.preferred_model_ids = vec!["beta".to_string()];
    state.mode = tui::InteractionMode::SelectingModel;

    // ↑ 能进入优选行，↵ 确认优选模型（回归：旧实现优选行仅展示、不可选中）。
    // 统一索引空间：0 = 优选行 beta，1 = 全部模型 alpha，2 = 全部模型 beta。
    state.selected_model_index = 1;
    state.prev_model();
    assert_eq!(state.selected_model_index, 0);
    state.prev_model(); // 到顶不越界
    assert_eq!(state.selected_model_index, 0);
    state.select_current_model();
    assert_eq!(state.model, "beta", "优选行回车必须切换到该优选模型");
    assert_eq!(state.mode, tui::InteractionMode::Normal);

    // 全部模型栏偏移映射：索引 1 命中 alpha。
    state.mode = tui::InteractionMode::SelectingModel;
    state.selected_model_index = 1;
    state.select_current_model();
    assert_eq!(state.model, "alpha");

    // 底边界含全部模型栏的重复行：索引 2 到底不越界，回车仍命中 beta。
    state.mode = tui::InteractionMode::SelectingModel;
    state.selected_model_index = 2;
    state.next_model();
    assert_eq!(state.selected_model_index, 2);
    state.select_current_model();
    assert_eq!(state.model, "beta");
}

#[test]
fn model_panel_preferred_row_highlight_follows_selection() {
    let mut state = tui::TuiState::default();
    state.add_user_message("x");
    state.mode = tui::InteractionMode::SelectingModel;
    state.model_list = vec![model("alpha", "Model Alpha"), model("beta", "Model Beta")];
    state.preferred_model_ids = vec!["beta".to_string()];
    state.selected_model_index = 0; // 优选行 beta

    let buf = screen(&mut state, 120, 40);
    let lines = line_texts(&buf);
    let pref_idx = lines
        .iter()
        .position(|line| line.contains("优选"))
        .expect("面板缺少「优选」栏");
    let all_idx = lines
        .iter()
        .position(|line| line.contains("全部模型"))
        .expect("面板缺少「全部模型」栏");
    let beta_rows: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.contains("Model Beta"))
        .map(|(idx, _)| idx)
        .collect();
    assert_eq!(beta_rows.len(), 2, "同一模型在两栏各出现一次");
    assert!(
        beta_rows[0] > pref_idx && beta_rows[0] < all_idx,
        "首个 beta 行必须落在优选栏内"
    );
    // 选中态行首有 ▏ 强调竖条（list_row 契约）：优选行高亮、全部模型重复行不高亮。
    assert!(
        lines[beta_rows[0]].contains('▏'),
        "选中的优选行必须高亮: {:?}",
        lines[beta_rows[0]]
    );
    assert!(
        !lines[beta_rows[1]].contains('▏'),
        "全部模型栏的重复行不得同时高亮: {:?}",
        lines[beta_rows[1]]
    );
}

#[test]
fn model_panel_preferred_and_full_list_have_one_blank_row_between() {
    let mut state = tui::TuiState::default();
    state.add_user_message("x");
    state.mode = tui::InteractionMode::SelectingModel;
    state.model_list = vec![model("alpha", "Model Alpha"), model("beta", "Model Beta")];
    state.preferred_model_ids = vec!["beta".to_string()];

    let buf = screen(&mut state, 120, 40);
    let lines = line_texts(&buf);
    let beta_idx = lines
        .iter()
        .position(|line| line.contains("Model Beta"))
        .expect("优选模型未出现在面板");
    assert!(
        lines[beta_idx + 1].replace('│', "").trim().is_empty(),
        "优选栏与全部模型之间必须有 1 行间距: {:?}",
        lines[beta_idx + 1]
    );
    assert!(
        lines[beta_idx + 2].contains("全部模型"),
        "间距之后必须紧跟「全部模型」栏: {:?}",
        lines[beta_idx + 2]
    );
}

#[test]
fn model_panel_ctrl_f_reanchors_selection_to_same_model() {
    let dir = std::env::temp_dir().join(format!("pony-model-panel-reanchor-{}", std::process::id()));
    let path = dir.join("providers.json");
    let store = seed_test_registry(&path);

    let mut state = tui::TuiState::default();
    state.model_list = vec![model("alpha", "Model Alpha"), model("beta", "Model Beta")];
    state.selected_model_index = 1; // 无优选时命中全部模型栏 beta

    // Ctrl+F 加入优选：优选栏 +1 行平移索引空间，选中必须重锚回同一模型（优选行 0）。
    assert!(tui::apply_model_panel_shortcut(
        &mut state,
        &key(KeyCode::Char('f'), KeyModifiers::CONTROL),
        &store
    ));
    assert_eq!(state.selected_model_index, 0);
    state.select_current_model();
    assert_eq!(state.model, "beta", "重锚后回车必须仍命中同一模型");

    // 再按一次移出优选：回到全部模型栏索引 1，身份仍不漂移。
    state.mode = tui::InteractionMode::SelectingModel;
    assert!(tui::apply_model_panel_shortcut(
        &mut state,
        &key(KeyCode::Char('f'), KeyModifiers::CONTROL),
        &store
    ));
    assert_eq!(state.selected_model_index, 1);
    state.select_current_model();
    assert_eq!(state.model, "beta", "移出优选后回车必须仍命中同一模型");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn model_panel_ctrl_p_toggles_delegation_pool_and_renders_tier_badge() {
    let path = std::env::temp_dir().join(format!(
        "pony_tui_delegation_pool_test_{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let store = seed_test_registry(&path);

    let mut state = tui::TuiState::default();
    state.current_provider_id = "provider-openai".to_string();
    let mut light_model = model("gpt-mini", "GPT Mini");
    light_model.tier = Some(pony_agent_core::agent::delegation::ModelTier::Workhorse);
    state.model_list = vec![light_model];
    state.mode = tui::InteractionMode::SelectingModel;
    state.selected_model_index = 0;

    // Ctrl+P 加入智选池，使用限定名 provider/model 落盘
    assert!(tui::apply_model_panel_shortcut(
        &mut state,
        &key(KeyCode::Char('p'), KeyModifiers::CONTROL),
        &store,
    ));
    assert_eq!(
        state.delegation_pool,
        vec!["provider-openai/gpt-mini".to_string()]
    );
    assert_eq!(
        store.load_view().delegation_pool,
        vec!["provider-openai/gpt-mini".to_string()]
    );

    // 渲染应同时展示等级徽标「主力」和「智选」徽标
    let buf = screen(&mut state, 120, 40);
    let rendered = line_texts(&buf).join("\n");
    assert!(rendered.contains("主力"), "模型面板应展示分层等级徽标");
    assert!(rendered.contains("智选"), "模型面板应展示智选徽标");

    // 模拟外部同时存在裸名与限定名，再次 Ctrl+P 移出时两类条目应一并清理
    store
        .set_delegation_pool(vec![
            "gpt-mini".to_string(),
            "provider-openai/gpt-mini".to_string(),
        ])
        .expect("seed aliases");
    state.delegation_pool = store.load_view().delegation_pool;
    assert!(tui::apply_model_panel_shortcut(
        &mut state,
        &key(KeyCode::Char('p'), KeyModifiers::CONTROL),
        &store,
    ));
    assert!(state.delegation_pool.is_empty());
    assert!(store.load_view().delegation_pool.is_empty());

    // 空列表时 Ctrl+P 仍应消费按键而不崩溃
    state.model_list.clear();
    assert!(tui::apply_model_panel_shortcut(
        &mut state,
        &key(KeyCode::Char('p'), KeyModifiers::CONTROL),
        &store,
    ));
    let _ = std::fs::remove_file(&path);
}


#[test]
fn smart_route_view_ctrl_d_sets_target_provider_default_and_enter_updates_window() {
    let path = std::env::temp_dir().join(format!(
        "pony-tui-smart-route-cross-provider-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    std::fs::write(
        &path,
        r#"{
          "selected_provider_id": "prov-a",
          "delegation_pool": ["prov-a/shared-id", "prov-b/shared-id"],
          "providers": [
            {
              "id": "prov-a",
              "name": "Provider A",
              "protocol": "openai-responses",
              "base_url": "https://a.example.com/v1",
              "api_key_env_var": "TEST_API_KEY_A",
              "selected_model_id": "shared-id",
              "models": [
                {
                  "id": "shared-id",
                  "name": "Shared A",
                  "model": "gpt-4.1-mini",
                  "temperature": 0.7,
                  "maxOutputTokens": 16000,
                  "capabilities": { "contextWindowTokens": 128000 }
                }
              ]
            },
            {
              "id": "prov-b",
              "name": "Provider B",
              "protocol": "openai-responses",
              "base_url": "https://b.example.com/v1",
              "api_key_env_var": "TEST_API_KEY_B",
              "selected_model_id": "shared-id",
              "models": [
                {
                  "id": "shared-id",
                  "name": "Shared B",
                  "model": "gpt-5.4",
                  "temperature": 0.7,
                  "maxOutputTokens": 16000,
                  "capabilities": { "contextWindowTokens": 400000 }
                }
              ]
            }
          ]
        }"#,
    )
    .expect("seed two providers");
    let store = ProviderRegistryStore::with_path(path.clone());
    let view = store.load_view();

    let mut state = tui::TuiState::default();
    state.current_provider_id = "prov-a".to_string();
    state.model = "shared-id".to_string();
    state.context_window_tokens = 128_000;
    tui::sync_model_preferences_from_view(&mut state, &view);
    state.model_list = tui::model_items_for_provider(&store, "prov-a");
    state.smart_route_items = tui::smart_route_model_items(&store);
    state.mode = tui::InteractionMode::SelectingModel;
    state.model_panel_filter = tui::ModelPanelFilter::SmartRoute;

    // SmartRoute 按旗舰(prov-b/gpt-5.4) -> 主力(prov-a/gpt-4.1-mini) 排序，索引 0 为 prov-b
    assert_eq!(state.smart_route_items.len(), 2);
    assert_eq!(state.smart_route_items[0].provider_id, "prov-b");
    state.selected_model_index = 0;

    // Ctrl+D 必须把 prov-b 设为默认提供商，而不是写错到 prov-a
    assert!(tui::apply_model_panel_shortcut(
        &mut state,
        &key(KeyCode::Char('d'), KeyModifiers::CONTROL),
        &store,
    ));
    let after = store.load_view();
    assert_eq!(after.selected_provider_id.as_deref(), Some("prov-b"));
    assert_eq!(state.current_provider_id, "prov-b");
    assert_eq!(state.default_provider_id.as_deref(), Some("prov-b"));
    assert_eq!(state.context_window_tokens, 400_000);

    // 切回索引 1 (prov-a) 按 Enter 切换模型应同步更新 provider 与 context_window_tokens
    state.selected_model_index = 1;
    let picked = state.select_current_model();
    assert!(picked.is_some());
    assert_eq!(state.current_provider_id, "prov-a");
    assert_eq!(state.context_window_tokens, 128_000);

    // 空智选视图下 Enter 应返回 None，不触发伪造切换消息
    state.smart_route_items.clear();
    state.mode = tui::InteractionMode::SelectingModel;
    state.model_panel_filter = tui::ModelPanelFilter::SmartRoute;
    state.selected_model_index = 0;
    assert!(state.select_current_model().is_none());
    assert_eq!(
        state.mode,
        tui::InteractionMode::SelectingModel,
        "空视图按 Enter 不得关闭模型选择面板"
    );

    let _ = std::fs::remove_file(&path);
}

#[test]
fn preferred_view_ctrl_f_removing_last_item_clamps_selected_index() {
    let path = std::env::temp_dir().join(format!(
        "pony-tui-preferred-clamp-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let store = seed_test_registry(&path);
    store.toggle_preferred_model("gpt-4o").expect("prefer 1");
    store.toggle_preferred_model("gpt-mini").expect("prefer 2");
    let view = store.load_view();

    let mut state = tui::TuiState::default();
    state.current_provider_id = "provider-openai".to_string();
    tui::sync_model_preferences_from_view(&mut state, &view);
    state.model_list = vec![model("gpt-4o", "GPT-4o"), model("gpt-mini", "GPT Mini")];
    state.mode = tui::InteractionMode::SelectingModel;
    state.model_panel_filter = tui::ModelPanelFilter::Preferred;
    state.selected_model_index = 1; // 选中末尾项 gpt-mini

    // 在 Preferred 视图移出末尾项，索引应自动钳位到 0（剩余唯一项）而不是停在越界索引 1
    assert!(tui::apply_model_panel_shortcut(
        &mut state,
        &key(KeyCode::Char('f'), KeyModifiers::CONTROL),
        &store,
    ));
    assert_eq!(tui::model_panel_len(&state), 1);
    assert_eq!(state.selected_model_index, 0);
    assert_eq!(
        tui::model_panel_item_at(&state, state.selected_model_index)
            .map(|m| m.id)
            .as_deref(),
        Some("gpt-4o")
    );

    // 继续移出最后一项，索引归零
    assert!(tui::apply_model_panel_shortcut(
        &mut state,
        &key(KeyCode::Char('f'), KeyModifiers::CONTROL),
        &store,
    ));
    assert_eq!(tui::model_panel_len(&state), 0);
    assert_eq!(state.selected_model_index, 0);

    let _ = std::fs::remove_file(&path);
}


#[test]
fn apply_models_discovered_does_not_clone_template_tier_or_note() {
    let path = std::env::temp_dir().join(format!(
        "pony-tui-discover-no-clone-tier-note-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let store = seed_test_registry(&path);
    let mut view = store.load_view();
    let provider = view
        .providers
        .iter_mut()
        .find(|p| p.id == "provider-test")
        .expect("provider-test");
    provider.models[0].tier = Some(pony_agent_core::agent::delegation::ModelTier::Workhorse);
    provider.models[0].note = Some("前端样式强，响应快".to_string());

    tui::apply_models_discovered(
        &mut view,
        "provider-test",
        &["alpha".to_string(), "newly-discovered-model".to_string()],
    )
    .expect("apply discovered models");

    let provider = view
        .providers
        .iter()
        .find(|p| p.id == "provider-test")
        .expect("provider-test");
    let existing = provider.models.iter().find(|m| m.id == "alpha").expect("alpha");
    assert_eq!(
        existing.tier,
        Some(pony_agent_core::agent::delegation::ModelTier::Workhorse),
        "已登记模型的 tier 必须保留"
    );
    assert_eq!(
        existing.note.as_deref(),
        Some("前端样式强，响应快"),
        "已登记模型的 note 必须保留"
    );

    let newly = provider
        .models
        .iter()
        .find(|m| m.id == "newly-discovered-model")
        .expect("newly-discovered-model");
    assert_eq!(newly.tier, None, "新发现模型不得继承模板的 tier");
    assert_eq!(newly.note, None, "新发现模型不得继承模板的 note");

    let _ = std::fs::remove_file(&path);
}

#[test]
fn model_panel_ctrl_t_does_not_cycle_tier_or_write_disk() {
    let path = std::env::temp_dir().join(format!(
        "pony-tui-ctrl-t-guard-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let store = seed_test_registry(&path);
    let before_raw = std::fs::read_to_string(&path).expect("read before");

    let mut state = tui::TuiState::default();
    state.current_provider_id = "provider-test".to_string();
    state.model_list = tui::model_items_for_provider(&store, "provider-test");
    state.mode = tui::InteractionMode::SelectingModel;
    state.selected_model_index = 0;

    // Ctrl+T 不应被 apply_model_panel_shortcut 消费，也不应修改磁盘 providers.json 的 tier
    assert!(!tui::apply_model_panel_shortcut(
        &mut state,
        &key(KeyCode::Char('t'), KeyModifiers::CONTROL),
        &store,
    ));
    let after_raw = std::fs::read_to_string(&path).expect("read after");
    assert_eq!(before_raw, after_raw, "Ctrl+T 不得写盘修改 providers.json");
    assert_eq!(
        store.load_view().providers[0].models[0].tier,
        None,
        "Ctrl+T 不得修改模型 declared_tier"
    );

    let _ = std::fs::remove_file(&path);
}

#[test]
fn tab_view_switch_preserves_selected_model_anchor() {
    // 两个 provider 暴露同名 model id：锚点必须按 (provider_id, id) 复合键保持身份，
    // 否则切到 All / Preferred 会漂移到列表里另一个 provider 的同名模型（空洞测试防线）。
    let mut state = tui::TuiState::default();
    state.current_provider_id = "prov-a".to_string();
    let mut item_a = model("shared-model", "Model A");
    item_a.provider_id = "prov-a".to_string();
    let mut item_b = model("shared-model", "Model B");
    item_b.provider_id = "prov-b".to_string();
    // All/Preferred 列表里 prov-b 在前（若退化为仅按 id 匹配会漂到 prov-b）
    state.model_list = vec![item_b.clone(), item_a.clone()];
    state.smart_route_items = vec![item_b, item_a];
    state.preferred_model_ids = vec!["shared-model".to_string()];
    state.model_panel_filter = tui::ModelPanelFilter::SmartRoute;
    // SmartRoute 视图下标 1 = Model A (prov-a)
    state.selected_model_index = 1;

    state.cycle_model_panel_filter();
    assert_eq!(state.model_panel_filter, tui::ModelPanelFilter::All);
    let current = tui::model_panel_item_at(&state, state.selected_model_index)
        .expect("切换视图后仍应有选中项");
    assert_eq!(current.id, "shared-model");
    assert_eq!(current.provider_id, "prov-a", "All 视图重锚必须保留 provider 身份");

    state.cycle_model_panel_filter();
    assert_eq!(state.model_panel_filter, tui::ModelPanelFilter::Preferred);
    let current = tui::model_panel_item_at(&state, state.selected_model_index)
        .expect("切到 Preferred 后仍应有选中项");
    assert_eq!(current.provider_id, "prov-a", "Preferred 视图重锚必须保留 provider 身份");

    state.cycle_model_panel_filter();
    assert_eq!(state.model_panel_filter, tui::ModelPanelFilter::SmartRoute);
    let current = tui::model_panel_item_at(&state, state.selected_model_index)
        .expect("切回 SmartRoute 后仍应有选中项");
    assert_eq!(current.provider_id, "prov-a");
    assert_eq!(current.id, "shared-model");
}


#[test]
fn model_panel_ctrl_p_bypasses_global_permission_shortcut_and_toggles_smart_route() {
    assert!(
        !tui::should_handle_global_permission_shortcut(
            &tui::InteractionMode::SelectingModel,
            KeyCode::Char('p'),
            KeyModifiers::CONTROL,
            false,
        ),
        "模型面板内 Ctrl+P 不得被全局权限切换快捷键拦截"
    );
    assert!(
        tui::should_handle_global_permission_shortcut(
            &tui::InteractionMode::Normal,
            KeyCode::Char('p'),
            KeyModifiers::CONTROL,
            false,
        ),
        "Normal 模式下 Ctrl+P 仍应触发权限模式轮转"
    );
    // 任务抽屉是非模态覆盖层（mode 仍为 Normal）：BackTab 归抽屉切页签，不得被全局分支吞掉。
    assert!(
        !tui::should_handle_global_permission_shortcut(
            &tui::InteractionMode::Normal,
            KeyCode::BackTab,
            KeyModifiers::NONE,
            true,
        ),
        "任务抽屉打开时 BackTab 必须留给抽屉切页签（PrevTab），不得触发协作模式轮转"
    );
    assert!(
        tui::should_handle_global_permission_shortcut(
            &tui::InteractionMode::Normal,
            KeyCode::BackTab,
            KeyModifiers::NONE,
            false,
        ),
        "抽屉关闭时 Normal 模式下 BackTab 仍应触发协作模式轮转"
    );

    let path = std::env::temp_dir().join(format!(
        "pony-tui-ctrl-p-smart-route-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let store = seed_test_registry(&path);

    let mut state = tui::TuiState::default();
    state.current_provider_id = "provider-test".to_string();
    state.model_list = tui::model_items_for_provider(&store, "provider-test");
    state.mode = tui::InteractionMode::SelectingModel;
    state.selected_model_index = 0;

    // 按 Ctrl+P 加入智选，状态提示与智选列表同步更新
    assert!(tui::apply_model_panel_shortcut(
        &mut state,
        &key(KeyCode::Char('p'), KeyModifiers::CONTROL),
        &store,
    ));
    assert!(
        state.status_text.contains("已加入智选"),
        "应提示已加入智选，实际：{:?}",
        state.status_text
    );
    assert!(
        state
            .delegation_pool
            .iter()
            .any(|id| id == "provider-test/alpha"),
        "delegation_pool 应包含 provider-test/alpha：{:?}",
        state.delegation_pool
    );
    assert_eq!(state.smart_route_items.len(), 1);

    // 渲染模型面板帧，列表行必须出现「智选」徽章
    let backend = ratatui::backend::TestBackend::new(100, 26);
    let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
    terminal
        .draw(|frame| tui::ui(frame, &mut state))
        .expect("draw");
    let buf = terminal.backend().buffer();
    let mut lines: Vec<String> = Vec::new();
    for y in 0..buf.area.height {
        let mut line = String::new();
        for x in 0..buf.area.width {
            let sym = buf[(x, y)].symbol();
            if sym != " " {
                line.push_str(sym);
            }
        }
        lines.push(line);
    }
    assert!(
        lines.iter().any(|l| l.contains("ModelAlpha") && l.contains("智选")),
        "Model Alpha 列表行应渲染「智选」标识：{lines:#?}"
    );

    let _ = std::fs::remove_file(&path);
}
