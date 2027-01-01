//! `/models` 面板模型编辑器（`e`）的验收测试。
//!
//! 覆盖用户可见承诺（ADR 2026-11-14-model-declared-window-tui-entry）：
//! 1. **逐模型声明**：改一个模型的窗口不会动到别的模型，也不会把「未声明」固化成默认值；
//! 2. **来源可见**：面板徽标区分「声明」与「预设补缺」，编辑器回显当前生效值与来源；
//! 3. **完整能力编辑**：↑/↓ 与 Tab/Shift+Tab 在 6 行字段间切换，←/→ 负责行内快选/切换项/温度步进，
//!    Space 切换开关，数字键直接手输，未改动布尔能力时不固化 `capabilityPreset=custom`；
//! 4. **失败不静默**：解析错误 / 未命中模型留在面板里显示，不关面板、不落盘。
//!
//! 全部用**真实** `ProviderRegistryStore`（临时目录）+ 真实渲染驱动，不 mock 成功。

use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;
use ratatui::Terminal;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn screen(state: &mut TuiState, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal.draw(|f| ui(f, state)).expect("draw");
    terminal.backend().buffer().clone()
}

/// 与 `tui_six_fixes_acceptance` 同口径的取字：宽字符右半格是占位空格，必须跳过。
fn row_text(buf: &ratatui::buffer::Buffer, y: u16) -> String {
    let mut out = String::new();
    let mut skip = 0usize;
    for x in 0..buf.area.width {
        if skip > 0 {
            skip -= 1;
            continue;
        }
        let symbol = buf[(x, y)].symbol();
        let width = str_width(symbol).max(1);
        if width > 1 {
            skip = width - 1;
        }
        out.push_str(symbol);
    }
    out
}

fn all_text(buf: &ratatui::buffer::Buffer) -> String {
    (0..buf.area.height)
        .map(|y| row_text(buf, y))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 夹具：一个 provider、两个模型（`model-declared` 显式 200000；`model-undeclared` 没有
/// `capabilities` 段 ⇒ 未声明 ⇒ 生效值来自预设补缺）。返回 (注册表路径, provider id)。
fn fixture(tag: &str) -> (std::path::PathBuf, String) {
    let root = std::env::temp_dir().join(format!(
        "pony-tui-window-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&root).expect("create temp root");
    let path = root.join("providers.json");
    let raw = serde_json::json!({
        "providers": [{
            "id": "provider-demo",
            "name": "Demo",
            "protocol": "openai-completions",
            "base_url": "https://example.test/v1",
            "api_key_env_var": "DEMO_API_KEY",
            "models": [
                {
                    "id": "model-declared",
                    "name": "Declared 200K",
                    "model": "declared-200k",
                    "temperature": 0.2,
                    "maxOutputTokens": 64000,
                    "capabilityPreset": "open-ai-chat",
                    "capabilities": { "contextWindowTokens": 200000 }
                },
                {
                    "id": "model-undeclared",
                    "name": "Undeclared",
                    "model": "undeclared-1m",
                    "temperature": 0.2,
                    "maxOutputTokens": 64000,
                    "capabilityPreset": "open-ai-chat"
                }
            ],
            "selected_model_id": "model-declared"
        }],
        "selected_provider_id": "provider-demo"
    });
    std::fs::write(&path, serde_json::to_string_pretty(&raw).unwrap()).expect("write fixture");
    (path, "provider-demo".to_string())
}

/// 打开 `/models` 面板并把高亮锚到指定模型。
fn open_panel(state: &mut TuiState, provider_id: &str, model_id: &str) {
    state.current_provider_id = provider_id.to_string();
    let store = state.registry_store();
    let items = model_items_for_provider(&store, provider_id);
    state.open_model_selector(items);
    state.selected_model_index =
        model_panel_index_of(state, model_id).expect("模型必须在面板索引空间内");
}

fn registry_json(state: &TuiState) -> serde_json::Value {
    let path = state.provider_registry_path.clone().expect("temp registry");
    serde_json::from_str(&std::fs::read_to_string(path).expect("read registry"))
        .expect("parse registry")
}

#[test]
fn editor_mode_is_modal_so_enter_cannot_leak_into_composer() {
    assert!(
        queue::is_modal_mode(&InteractionMode::EditingModelWindow),
        "窗口编辑器必须被判为模态：否则排队消息回灌的 Enter 会被当成「保存窗口」"
    );
}

#[test]
fn open_prefills_declared_value_and_reports_source() {
    let (path, provider_id) = fixture("prefill");
    let mut state = TuiState {
        provider_registry_path: Some(path),
        ..Default::default()
    };
    open_panel(&mut state, &provider_id, "model-declared");

    state.open_model_window_editor().expect("open editor");

    assert_eq!(state.mode, InteractionMode::EditingModelWindow);
    let edit = state.model_window_edit.as_ref().expect("edit state");
    assert_eq!(edit.buffer, "200000", "已声明模型应预填声明值");
    assert_eq!(edit.declared, Some(200_000));
    assert_eq!(edit.effective, Some(200_000));
    assert_eq!(edit.effective_label(), "200K（声明）");
    assert_eq!(edit.max_output_buffer, "64000");
}

#[test]
fn open_leaves_buffer_blank_when_window_inherited_from_preset() {
    let (path, provider_id) = fixture("blank");
    let mut state = TuiState {
        provider_registry_path: Some(path),
        ..Default::default()
    };
    open_panel(&mut state, &provider_id, "model-undeclared");

    state.open_model_window_editor().expect("open editor");

    let edit = state.model_window_edit.as_ref().expect("edit state");
    assert!(
        edit.buffer.is_empty(),
        "未声明窗口不能预填默认值，否则回车就把「跟随预设」变成了「声明 1000000」"
    );
    assert_eq!(edit.declared, None);
    assert_eq!(
        edit.effective,
        Some(pony_agent_core::agent::config::DEFAULT_CONTEXT_WINDOW_TOKENS)
    );
    assert!(edit.effective_label().ends_with("（预设）"));
}

#[test]
fn commit_writes_only_the_edited_model_and_keeps_siblings_intact() {
    let (path, provider_id) = fixture("commit");
    let mut state = TuiState {
        provider_registry_path: Some(path),
        model: "model-undeclared".to_string(),
        ..Default::default()
    };
    open_panel(&mut state, &provider_id, "model-undeclared");
    state.open_model_window_editor().expect("open editor");
    state.handle_model_window_editor_key(&key(KeyCode::Down));

    for ch in "200K".chars() {
        state.handle_model_window_editor_key(&key(KeyCode::Char(ch)));
    }
    assert!(state.handle_model_window_editor_key(&key(KeyCode::Enter)));

    // 编辑器关闭并回到模型面板（不是裸 Normal：面板仍开着）。
    assert_eq!(state.mode, InteractionMode::SelectingModel);
    assert!(state.model_window_edit.is_none());

    let raw = registry_json(&state);
    assert_eq!(
        raw["providers"][0]["models"][1]["capabilities"]["contextWindowTokens"],
        serde_json::json!(200_000),
        "200K 必须按十进制口径落成 200000"
    );
    assert_eq!(
        raw["providers"][0]["models"][0]["capabilities"]["contextWindowTokens"],
        serde_json::json!(200_000),
        "另一个模型的声明值不得被顺带改写"
    );
    // 在用的模型 ⇒ 右上角上下文分母就地更新，不必等下一轮重读注册表。
    assert_eq!(state.context_window_tokens, 200_000);
    // 面板行也立刻反映新值。
    let row = state
        .model_list
        .iter()
        .find(|item| item.id == "model-undeclared")
        .expect("panel row");
    assert_eq!(row.context_window_tokens, Some(200_000));
    assert_eq!(row.declared_context_window, Some(200_000));
}

#[test]
fn clearing_declaration_restores_preset_inheritance_on_disk() {
    let (path, provider_id) = fixture("clear");
    let mut state = TuiState {
        provider_registry_path: Some(path),
        ..Default::default()
    };
    open_panel(&mut state, &provider_id, "model-declared");
    state.open_model_window_editor().expect("open editor");
    state.handle_model_window_editor_key(&key(KeyCode::Down));

    // Delete 清空缓冲 = 恢复跟随预设。
    state.handle_model_window_editor_key(&key(KeyCode::Delete));
    assert!(state.handle_model_window_editor_key(&key(KeyCode::Enter)));

    let raw = registry_json(&state);
    assert!(
        raw["providers"][0]["models"][0]["capabilities"]
            .get("contextWindowTokens")
            .is_none(),
        "清除声明必须删键，不能写 0 或写预设默认值"
    );
    let row = state
        .model_list
        .iter()
        .find(|item| item.id == "model-declared")
        .expect("panel row");
    assert_eq!(row.declared_context_window, None);
    assert_eq!(
        row.context_window_tokens,
        Some(pony_agent_core::agent::config::DEFAULT_CONTEXT_WINDOW_TOKENS)
    );
}

#[test]
fn out_of_range_input_keeps_editor_open_with_error_and_writes_nothing() {
    let (path, provider_id) = fixture("invalid");
    let mut state = TuiState {
        provider_registry_path: Some(path.clone()),
        ..Default::default()
    };
    open_panel(&mut state, &provider_id, "model-declared");
    state.open_model_window_editor().expect("open editor");
    let before = std::fs::read_to_string(&path).expect("read before");

    state.handle_model_window_editor_key(&key(KeyCode::Down));
    state.handle_model_window_editor_key(&key(KeyCode::Delete));
    // 9900 万 token：超过上限，必须拒绝而不是写进去。
    for ch in "99M".chars() {
        state.handle_model_window_editor_key(&key(KeyCode::Char(ch)));
    }
    state.handle_model_window_editor_key(&key(KeyCode::Enter));

    assert_eq!(
        state.mode,
        InteractionMode::EditingModelWindow,
        "失败必须留在编辑器里，不能关面板假装成功"
    );
    let edit = state.model_window_edit.as_ref().expect("edit state");
    assert!(
        edit.error.as_deref().unwrap_or_default().contains("过大"),
        "错误原因必须落在面板上：{:?}",
        edit.error
    );
    assert_eq!(std::fs::read_to_string(&path).expect("read after"), before);
}

#[test]
fn esc_discards_edits_without_touching_disk() {
    let (path, provider_id) = fixture("cancel");
    let mut state = TuiState {
        provider_registry_path: Some(path.clone()),
        ..Default::default()
    };
    open_panel(&mut state, &provider_id, "model-declared");
    state.open_model_window_editor().expect("open editor");
    let before = std::fs::read_to_string(&path).expect("read before");

    state.handle_model_window_editor_key(&key(KeyCode::Delete));
    state.handle_model_window_editor_key(&key(KeyCode::Char('1')));
    state.handle_model_window_editor_key(&key(KeyCode::Esc));

    assert_eq!(state.mode, InteractionMode::SelectingModel);
    assert!(state.model_window_edit.is_none());
    assert_eq!(std::fs::read_to_string(&path).expect("read after"), before);
}

#[test]
fn typing_rejects_characters_that_cannot_be_part_of_a_window() {
    let (path, provider_id) = fixture("chars");
    let mut state = TuiState {
        provider_registry_path: Some(path),
        ..Default::default()
    };
    open_panel(&mut state, &provider_id, "model-undeclared");
    state.open_model_window_editor().expect("open editor");
    state.handle_model_window_editor_key(&key(KeyCode::Down));

    for ch in ['2', 'x', '中', '0', '/'] {
        state.handle_model_window_editor_key(&key(KeyCode::Char(ch)));
    }
    assert_eq!(
        state.model_window_edit.as_ref().expect("edit").buffer,
        "20",
        "只有窗口表达式允许的字符能进缓冲"
    );
}

#[test]
fn model_panel_shows_window_and_its_source() {
    let (path, provider_id) = fixture("render-panel");
    let mut state = TuiState {
        provider_registry_path: Some(path),
        ..Default::default()
    };
    open_panel(&mut state, &provider_id, "model-declared");

    let text = all_text(&screen(&mut state, 100, 30));
    assert!(text.contains("Declared 200K"), "{text}");
    // 声明值裸写；预设补缺加后缀——两者绝不能在界面上长得一样。
    assert!(text.contains("200K"), "已声明窗口应显示声明值：{text}");
    assert!(
        text.contains("1M·预设"),
        "预设补缺窗口必须标注来源：{text}"
    );
    assert!(text.contains("e 编辑"), "面板底栏必须给出入口提示：{text}");
}

#[test]
fn editor_panel_render_makes_the_choice_explicit() {
    let (path, provider_id) = fixture("render-editor");
    let mut state = TuiState {
        provider_registry_path: Some(path),
        ..Default::default()
    };
    open_panel(&mut state, &provider_id, "model-undeclared");
    state.open_model_window_editor().expect("open editor");

    let text = all_text(&screen(&mut state, 100, 30));
    assert!(text.contains("模型编辑"), "{text}");
    assert!(text.contains("模型别名"), "{text}");
    assert!(text.contains("上下文窗口"), "{text}");
    assert!(text.contains("Undeclared"), "{text}");
    // 空缓冲时必须直接写出「后果」：跟随预设以及它当前解析成什么。
    assert!(text.contains("跟随预设（1M）"), "{text}");
    // 常用规格与所有 6 行可编辑字段必须同屏可见。
    for preset in ["256K", "512K", "1M"] {
        assert!(text.contains(preset), "缺少规格 {preset}：{text}");
    }
    for preset in ["32K", "64K", "128K", "256K", "512K"] {
        assert!(text.contains(preset), "缺少最大输出规格 {preset}：{text}");
    }
    for removed_preset in [" 4K ", " 8K ", " 16K ", "[4K]", "[8K]", "[16K]"] {
        assert!(
            !text.contains(removed_preset),
            "最大输出不应再展示旧规格 `{removed_preset}`：{text}"
        );
    }
    for label in ["多模态输入", "多模态输出", "最大输出", "能力等级", "简短备注"] {
        assert!(text.contains(label), "缺少字段 {label}：{text}");
    }
    for removed in ["核心能力", "采样温度"] {
        assert!(!text.contains(removed), "不应再展示已移除字段 {removed}：{text}");
    }
    assert!(text.contains("图片"), "{text}");
    assert!(text.contains("↵ 保存"), "{text}");
}

#[test]
fn right_arrow_fills_common_preset_and_commit_writes_it() {
    let (path, provider_id) = fixture("preset");
    let mut state = TuiState {
        provider_registry_path: Some(path),
        ..Default::default()
    };
    open_panel(&mut state, &provider_id, "model-undeclared");
    state.open_model_window_editor().expect("open editor");
    state.handle_model_window_editor_key(&key(KeyCode::Down));

    // 未声明 ⇒ 跟随预设 1M（档位表末项）；→ 从末项回绕到首项 256K（下限档位）。
    state.handle_model_window_editor_key(&key(KeyCode::Right));
    assert_eq!(
        state.model_window_edit.as_ref().expect("edit").buffer,
        "256K",
        "常用规格必须能一键填入"
    );
    assert!(state.handle_model_window_editor_key(&key(KeyCode::Enter)));

    let raw = registry_json(&state);
    assert_eq!(
        raw["providers"][0]["models"][1]["capabilities"]["contextWindowTokens"],
        serde_json::json!(256_000),
        "256K 必须按十进制口径落成 256000"
    );
}

#[test]
fn modality_toggles_switch_to_custom_and_persist() {
    let (path, provider_id) = fixture("inputs");
    let mut state = TuiState {
        provider_registry_path: Some(path),
        ..Default::default()
    };
    open_panel(&mut state, &provider_id, "model-undeclared");
    state.open_model_window_editor().expect("open editor");

    // tab × 2（别名 → 上下文窗口 → 多模态输入）；默认高亮「图片」，空格关掉；→ 到「视频」，空格打开。
    state.handle_model_window_editor_key(&key(KeyCode::Tab));
    state.handle_model_window_editor_key(&key(KeyCode::Tab));
    state.handle_model_window_editor_key(&key(KeyCode::Char(' ')));
    state.handle_model_window_editor_key(&key(KeyCode::Right));
    state.handle_model_window_editor_key(&key(KeyCode::Char(' ')));

    let edit = state.model_window_edit.as_ref().expect("edit");
    assert!(!edit.inputs.image, "图片应被关掉");
    assert!(edit.inputs.video, "视频应被打开");
    assert!(!edit.inputs.audio);

    assert!(state.handle_model_window_editor_key(&key(KeyCode::Enter)));

    let raw = registry_json(&state);
    let model = &raw["providers"][0]["models"][1];
    // 预设分支会忽略声明布尔值 ⇒ 必须切 custom 才能让勾选生效。
    assert_eq!(model["capabilityPreset"], serde_json::json!("custom"));
    let capabilities = &model["capabilities"];
    assert_eq!(capabilities["supportsImageInput"], serde_json::json!(false));
    assert_eq!(capabilities["supportsVideoInput"], serde_json::json!(true));
    assert_eq!(capabilities["supportsAudioInput"], serde_json::json!(false));
    // 未动窗口 ⇒ 不写窗口键（继续跟随 preset/custom 的默认 1M）。
    assert!(
        capabilities.get("contextWindowTokens").is_none(),
        "只改模态不得顺带声明窗口：{capabilities:?}"
    );
}

#[test]
fn up_down_and_tab_navigate_all_seven_rows_without_changing_window_preset() {
    let (path, provider_id) = fixture("nav-six-rows");
    let mut state = TuiState {
        provider_registry_path: Some(path),
        ..Default::default()
    };
    open_panel(&mut state, &provider_id, "model-undeclared");
    state.open_model_window_editor().expect("open editor");

    // 初始焦点在模型别名；↓ 切到上下文窗口，再 ↓ 切到多模态输入且不改写上下文窗口缓冲。
    assert_eq!(
        state.model_window_edit.as_ref().expect("edit").focus,
        model_window_editor::CapabilityFocus::Alias
    );
    state.handle_model_window_editor_key(&key(KeyCode::Down));
    assert_eq!(
        state.model_window_edit.as_ref().expect("edit").focus,
        model_window_editor::CapabilityFocus::Window
    );
    state.handle_model_window_editor_key(&key(KeyCode::Down));
    let edit = state.model_window_edit.as_ref().expect("edit");
    assert!(
        edit.buffer.is_empty(),
        "↓ 不得再绑在上下文预设循环上：{:?}",
        edit.buffer
    );
    assert_eq!(edit.focus, model_window_editor::CapabilityFocus::Inputs);

    // 继续 ↓ 遍历剩余 5 行并回绕到模型别名。
    for expected in [
        model_window_editor::CapabilityFocus::Outputs,
        model_window_editor::CapabilityFocus::MaxOutput,
        model_window_editor::CapabilityFocus::Tier,
        model_window_editor::CapabilityFocus::Note,
        model_window_editor::CapabilityFocus::Alias,
    ] {
        state.handle_model_window_editor_key(&key(KeyCode::Down));
        assert_eq!(
            state.model_window_edit.as_ref().expect("edit").focus,
            expected
        );
    }

    // ↑ 与 Shift+Tab (BackTab) 反向回绕到简短备注、能力等级。
    state.handle_model_window_editor_key(&key(KeyCode::Up));
    assert_eq!(
        state.model_window_edit.as_ref().expect("edit").focus,
        model_window_editor::CapabilityFocus::Note
    );
    state.handle_model_window_editor_key(&key(KeyCode::BackTab));
    assert_eq!(
        state.model_window_edit.as_ref().expect("edit").focus,
        model_window_editor::CapabilityFocus::Tier
    );
}

#[test]
fn output_capabilities_toggle_and_persist_preserving_core() {
    let (path, provider_id) = fixture("core-output");
    let mut state = TuiState {
        provider_registry_path: Some(path),
        ..Default::default()
    };
    open_panel(&mut state, &provider_id, "model-undeclared");
    state.open_model_window_editor().expect("open editor");

    // ↓ × 3 到多模态输出（别名 → 窗口 → 输入 → 输出）：空格打开「图片」，← 回绕到「音频」并打开。
    state.handle_model_window_editor_key(&key(KeyCode::Down));
    state.handle_model_window_editor_key(&key(KeyCode::Down));
    state.handle_model_window_editor_key(&key(KeyCode::Down));
    state.handle_model_window_editor_key(&key(KeyCode::Char(' ')));
    state.handle_model_window_editor_key(&key(KeyCode::Left));
    state.handle_model_window_editor_key(&key(KeyCode::Char(' ')));

    assert!(state.handle_model_window_editor_key(&key(KeyCode::Enter)));

    let raw = registry_json(&state);
    let model = &raw["providers"][0]["models"][1];
    assert_eq!(model["capabilityPreset"], serde_json::json!("custom"));
    let caps = &model["capabilities"];
    assert_eq!(caps["supportsTools"], serde_json::json!(true));
    assert_eq!(caps["supportsStreaming"], serde_json::json!(true));
    assert_eq!(caps["supportsReasoning"], serde_json::json!(false));
    assert_eq!(caps["supportsImageOutput"], serde_json::json!(true));
    assert_eq!(caps["supportsVideoOutput"], serde_json::json!(false));
    assert_eq!(caps["supportsAudioOutput"], serde_json::json!(true));
    assert!(caps.get("contextWindowTokens").is_none());
}

#[test]
fn max_output_edit_without_freezing_custom_preset_or_touching_temperature() {
    let (path, provider_id) = fixture("max-output-temp");
    let mut state = TuiState {
        provider_registry_path: Some(path),
        ..Default::default()
    };
    open_panel(&mut state, &provider_id, "model-declared");
    state.open_model_window_editor().expect("open editor");

    // 切到最大输出（↑ × 3，越过 备注/等级）：原值 64000 → 按 → 快选到 128K。
    for _ in 0..3 {
        state.handle_model_window_editor_key(&key(KeyCode::Up));
    }
    // 原值 64000 → 按 → 依次经过 128K → 256K → 512K → 回绕 32K → 64K → 128K
    for expected in ["128K", "256K", "512K", "32K", "64K", "128K"] {
        state.handle_model_window_editor_key(&key(KeyCode::Right));
        assert_eq!(
            state
                .model_window_edit
                .as_ref()
                .expect("edit")
                .max_output_buffer,
            expected
        );
    }

    assert!(state.handle_model_window_editor_key(&key(KeyCode::Enter)));

    let raw = registry_json(&state);
    let model = &raw["providers"][0]["models"][0];
    assert_eq!(
        model["capabilityPreset"],
        serde_json::json!("open-ai-chat"),
        "只改最大输出时不得把 capabilityPreset 固化为 custom"
    );
    assert_eq!(model["maxOutputTokens"], serde_json::json!(128_000));
    assert_eq!(model["temperature"], serde_json::json!(0.2));
}

#[test]
fn render_moves_focus_chevron_across_all_seven_editable_rows() {
    let (path, provider_id) = fixture("render-focus");
    let mut state = TuiState {
        provider_registry_path: Some(path),
        ..Default::default()
    };
    open_panel(&mut state, &provider_id, "model-undeclared");
    state.open_model_window_editor().expect("open editor");

    let expected_labels = [
        "› 模型别名",
        "› 上下文窗口",
        "› 多模态输入",
        "› 多模态输出",
        "› 最大输出",
        "› 能力等级",
        "› 简短备注",
    ];
    for expected in expected_labels {
        let text = all_text(&screen(&mut state, 100, 30));
        assert!(text.contains(expected), "当前焦点应高亮 `{expected}`：{text}");
        for other in expected_labels {
            if other != expected {
                assert!(
                    !text.contains(other),
                    "非焦点行 `{other}` 不应同时带 `› `：{text}"
                );
            }
        }
        state.handle_model_window_editor_key(&key(KeyCode::Down));
    }
}


#[test]
fn tier_and_note_edit_and_persist_in_capability_editor() {
    let (path, provider_id) = fixture("tier-note-tui");
    let mut state = TuiState {
        provider_registry_path: Some(path),
        ..Default::default()
    };
    open_panel(&mut state, &provider_id, "model-declared");
    state.open_model_window_editor().expect("open editor");

    // ↑ × 2 到能力等级，按 → 选「主力」，再按 → 选「旗舰」
    state.handle_model_window_editor_key(&key(KeyCode::Up));
    state.handle_model_window_editor_key(&key(KeyCode::Up));
    state.handle_model_window_editor_key(&key(KeyCode::Right));
    assert_eq!(
        state.model_window_edit.as_ref().expect("edit").declared_tier,
        Some(ModelTier::Workhorse)
    );
    state.handle_model_window_editor_key(&key(KeyCode::Right));
    assert_eq!(
        state.model_window_edit.as_ref().expect("edit").declared_tier,
        Some(ModelTier::Flagship)
    );

    // ↓ 到简短备注，输入中文备注
    state.handle_model_window_editor_key(&key(KeyCode::Down));
    for ch in "编码快、单测稳".chars() {
        state.handle_model_window_editor_key(&key(KeyCode::Char(ch)));
    }
    assert!(state.handle_model_window_editor_key(&key(KeyCode::Enter)));

    let raw = registry_json(&state);
    let model = &raw["providers"][0]["models"][0];
    assert_eq!(model["tier"], serde_json::json!("flagship"));
    assert_eq!(model["note"], serde_json::json!("编码快、单测稳"));

    // 模型列表行不得展示简短备注
    let panel_text = all_text(&screen(&mut state, 120, 30));
    assert!(
        !panel_text.contains("编码快、单测稳"),
        "模型列表不应显示简短备注：{panel_text}"
    );
}


#[test]
fn model_panel_title_omits_tab_and_counts_and_renders_faint_shortcuts_at_bottom() {
    let (path, provider_id) = fixture("panel-layout-clean");
    let mut state = TuiState {
        provider_registry_path: Some(path),
        ..Default::default()
    };
    open_panel(&mut state, &provider_id, "model-declared");

    let buf = screen(&mut state, 100, 30);
    let mut panel_rows: Vec<String> = Vec::new();
    for y in 0..buf.area.height {
        let mut row = String::new();
        let mut x = 0u16;
        while x < buf.area.width {
            let sym = buf[(x, y)].symbol();
            row.push_str(sym);
            let w = crate::tui::str_width(sym).max(1) as u16;
            x = x.saturating_add(w);
        }
        if row.contains('│') || row.contains('╭') || row.contains('╰') {
            panel_rows.push(row);
        }
    }
    assert!(panel_rows.len() >= 5, "模型面板应渲染完整边框：{panel_rows:?}");
    let title_row = &panel_rows[1];
    assert!(title_row.contains("模型"), "标题栏应包含「模型」：{title_row}");
    for forbidden in ["全部", "仅看优选", "智选", "优选", "1/", "e 编辑", "w 能力", "Esc"] {
        assert!(
            !title_row.contains(forbidden),
            "顶部标题栏不应包含重复 tab/计数或快捷键 `{forbidden}`：{title_row}"
        );
    }

    // 底部倒数第二行（紧贴下边框之上）应承载弱显示的快捷键行
    let footer_row = &panel_rows[panel_rows.len() - 2];
    assert!(
        footer_row.contains("e 编辑") && footer_row.contains("Tab 切视图") && footer_row.contains("Esc"),
        "快捷键必须显示在模型面板最底部一行：{footer_row}"
    );
    assert!(!footer_row.contains("w 能力"), "旧文案 w 能力不应再出现：{footer_row}");
}

#[test]
fn model_alias_persists_and_applies_to_status_bar_splash_and_agents_with_fallback() {
    let (path, provider_id) = fixture("alias-display");
    let mut state = TuiState {
        provider_registry_path: Some(path),
        current_provider_id: provider_id.clone(),
        model: "model-declared".to_string(),
        ..Default::default()
    };
    open_panel(&mut state, &provider_id, "model-declared");
    state.open_model_window_editor().expect("open editor");

    // 初始焦点就在「模型别名」，直接输入别名并保存
    for ch in "主力小马".chars() {
        state.handle_model_window_editor_key(&key(KeyCode::Char(ch)));
    }
    assert!(state.handle_model_window_editor_key(&key(KeyCode::Enter)));

    let raw = registry_json(&state);
    assert_eq!(raw["providers"][0]["models"][0]["alias"], serde_json::json!("主力小马"));

    // 1. 状态栏（输入框右下方）：优先显示别名，未设别名的模型兜底显示模型名称
    assert_eq!(state.resolve_model_display_label("model-declared"), "主力小马");
    assert_eq!(state.resolve_model_display_label("model-undeclared"), "Undeclared");
    let status = crate::tui::status_bar::status_line(&state, 100).to_string();
    assert!(status.contains("主力小马"), "输入框右下方状态栏应优先显示别名：{status}");

    // 2. 模型面板列表行：同时展示别名与原名
    let panel_text = all_text(&screen(&mut state, 100, 30));
    assert!(panel_text.contains("主力小马"), "模型面板应展示别名：{panel_text}");

    // 3. 子智能体 / 队友抽屉：有别名显示别名，无别名回退原名称
    state.cancel_model_selector();
    state.agent_roster_state = Some(crate::AgentRosterState::new(vec![crate::AgentRosterEntry {
        target: "dev-1".to_string(),
        name: "小李".to_string(),
        role: "研发".to_string(),
        status: "running".to_string(),
        pending_inbox: 0,
        driving: true,
        session_id: Some("team-dev-1".to_string()),
        model: Some("model-declared".to_string()),
        started_at_ms: Some(1_000),
        finished_at_ms: None,
        last_error: None,
    }]));
    state.subagent_runs = vec![
        crate::SubagentViewRow {
            session_id: "subagent-1".to_string(),
            description: "代码审查".to_string(),
            status: pony_agent_core::agent::orchestration::SubagentRunStatus::Running,
            started_at_ms: 1_000,
            finished_at_ms: None,
            error: None,
            model: Some("model-declared".to_string()),
        },
        crate::SubagentViewRow {
            session_id: "subagent-2".to_string(),
            description: "日志检索".to_string(),
            status: pony_agent_core::agent::orchestration::SubagentRunStatus::Completed,
            started_at_ms: 2_000,
            finished_at_ms: Some(3_000),
            error: None,
            model: Some("model-undeclared".to_string()),
        },
    ];
    state.task_center = Some(crate::TaskCenterState {
        tab: crate::TaskCenterTab::Agents,
        selected_index: 0,
        scroll: 0,
    });
    let drawer_text = all_text(&screen(&mut state, 100, 30));
    assert!(
        drawer_text.contains("小李（研发） 主力小马"),
        "队友后方应优先显示模型别名：{drawer_text}"
    );
    assert!(
        drawer_text.contains("代码审查 主力小马"),
        "子智能体后方应优先显示模型别名：{drawer_text}"
    );
    assert!(
        drawer_text.contains("日志检索 Undeclared"),
        "未配置别名的子智能体应以模型名称兜底：{drawer_text}"
    );

    // 4. 启动页（Splash）应优先展示别名
    state.task_center = None;
    let splash_text = all_text(&screen(&mut state, 100, 30));
    assert!(
        splash_text.contains("主力小马"),
        "启动页模型位置应优先显示别名：{splash_text}"
    );

    // 5. 历史子智能体分区同样优先显示别名，未设别名回退原名
    state.agent_roster_state = None;
    state.subagent_runs.clear();
    state.history_snapshot = Some(crate::SessionHistorySnapshot {
        subagents: vec![
            crate::SubagentViewRow {
                session_id: "subagent-hist-1".to_string(),
                description: "历史审查".to_string(),
                status: pony_agent_core::agent::orchestration::SubagentRunStatus::Completed,
                started_at_ms: 1_000,
                finished_at_ms: Some(2_000),
                error: None,
                model: Some("model-declared".to_string()),
            },
            crate::SubagentViewRow {
                session_id: "subagent-hist-2".to_string(),
                description: "历史检索".to_string(),
                status: pony_agent_core::agent::orchestration::SubagentRunStatus::Completed,
                started_at_ms: 2_000,
                finished_at_ms: Some(3_000),
                error: None,
                model: Some("model-undeclared".to_string()),
            },
        ],
        ..Default::default()
    });
    state.task_center = Some(crate::TaskCenterState {
        tab: crate::TaskCenterTab::Agents,
        selected_index: 0,
        scroll: 0,
    });
    let hist_text = all_text(&screen(&mut state, 100, 30));
    assert!(hist_text.contains("历史审查 主力小马"), "历史子智能体应显示别名：{hist_text}");
    assert!(hist_text.contains("历史检索 Undeclared"), "历史子智能体未设别名应兜底模型名称：{hist_text}");

    // 6. 在 TUI 编辑器中清空别名并保存后，缓存立即清理并回退模型名称
    state.task_center = None;
    open_panel(&mut state, &provider_id, "model-declared");
    state.open_model_window_editor().expect("reopen editor");
    state.handle_model_window_editor_key(&key(KeyCode::Delete));
    assert!(state.handle_model_window_editor_key(&key(KeyCode::Enter)));
    let raw_after_clear = registry_json(&state);
    assert!(raw_after_clear["providers"][0]["models"][0].get("alias").is_none());
    assert_eq!(state.resolve_model_display_label("model-declared"), "Declared 200K");
    let status_after_clear = crate::tui::status_bar::status_line(&state, 100).to_string();
    assert!(status_after_clear.contains("Declared 200K"), "清空别名后状态栏应回退模型名称：{status_after_clear}");
}

#[test]
fn cross_provider_same_model_alias_does_not_leak_and_discovery_preserves_alias() {
    let dir = std::env::temp_dir().join(format!(
        "pony-alias-isolation-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("providers.json");
    let body = serde_json::json!({
        "providers": [
            {
                "id": "provider-a",
                "name": "ProviderA",
                "protocol": "openai-completions",
                "base_url": "https://a.invalid/v1",
                "api_key_env_var": "A_KEY",
                "selected_model_id": "gpt-4",
                "models": [
                    {
                        "id": "gpt-4",
                        "name": "GPT-4 A",
                        "model": "gpt-4",
                        "alias": "A主力",
                        "temperature": 0.2,
                        "maxOutputTokens": 64000,
                        "capabilityPreset": "open-ai-chat"
                    }
                ]
            },
            {
                "id": "provider-b",
                "name": "ProviderB",
                "protocol": "openai-completions",
                "base_url": "https://b.invalid/v1",
                "api_key_env_var": "B_KEY",
                "selected_model_id": "gpt-4",
                "models": [
                    {
                        "id": "gpt-4",
                        "name": "GPT-4 B",
                        "model": "gpt-4",
                        "temperature": 0.2,
                        "maxOutputTokens": 64000,
                        "capabilityPreset": "open-ai-chat"
                    }
                ]
            }
        ],
        "selected_provider_id": "provider-b"
    });
    std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap()).expect("write");

    let store = ProviderRegistryStore::with_path(&path);
    let mut view = store.load_view();
    let mut state = TuiState {
        provider_registry_path: Some(path),
        current_provider_id: "provider-b".to_string(),
        model: "gpt-4".to_string(),
        ..Default::default()
    };
    crate::sync_model_preferences_from_view(&mut state, &view);

    // 当前提供商 provider-b 下的 gpt-4 未设别名：不得串用 provider-a 的「A主力」，显示自身模型名称
    assert_eq!(state.resolve_model_display_label("gpt-4"), "GPT-4 B");
    assert_eq!(state.resolve_model_display_label("provider-b/gpt-4"), "GPT-4 B");
    assert_eq!(state.resolve_model_display_label("provider-a/gpt-4"), "A主力");

    // 模型发现刷新：已有模型保留 alias，新发现模型不得继承模板 alias
    crate::tui::runtime_bridge::apply_models_discovered(
        &mut view,
        "provider-a",
        &["gpt-4".to_string(), "gpt-4-new".to_string()],
    )
    .expect("apply discovery");
    let prov_a = view.providers.iter().find(|p| p.id == "provider-a").unwrap();
    assert_eq!(prov_a.models[0].alias.as_deref(), Some("A主力"));
    assert_eq!(prov_a.models[1].alias, None);
}

#[test]
fn uuid_model_id_displays_model_name_or_alias_in_status_bar() {
    let dir = std::env::temp_dir().join(format!(
        "pony-uuid-model-label-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("providers.json");
    let uuid_id = "model-b0b9df36-c809-4d5f-a33e-6597ddf39b9a";
    let uuid_id_internal_name = "model-11111111-2222-3333-4444-555555555555";
    let body = serde_json::json!({
        "providers": [
            {
                "id": "provider-win",
                "name": "WinGateway",
                "protocol": "openai-completions",
                "base_url": "https://win.invalid/v1",
                "api_key_env_var": "WIN_KEY",
                "selected_model_id": uuid_id,
                "models": [
                    {
                        "id": uuid_id,
                        "name": "workbuddy/deepseek-v4.1-flash",
                        "model": "workbuddy/deepseek-v4.1-flash",
                        "temperature": 0.2,
                        "maxOutputTokens": 64000,
                        "capabilityPreset": "open-ai-chat"
                    },
                    {
                        "id": uuid_id_internal_name,
                        "name": uuid_id_internal_name,
                        "model": "workbuddy/glm-5.3-flash",
                        "temperature": 0.2,
                        "maxOutputTokens": 64000,
                        "capabilityPreset": "open-ai-chat"
                    }
                ]
            }
        ],
        "selected_provider_id": "provider-win"
    });
    std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap()).expect("write");

    let store = ProviderRegistryStore::with_path(&path);
    let view = store.load_view();
    let mut state = TuiState {
        provider_registry_path: Some(path),
        current_provider_id: "provider-win".to_string(),
        model: uuid_id.to_string(),
        ..Default::default()
    };
    crate::sync_model_preferences_from_view(&mut state, &view);

    // 1. 无别名时，UUID 模型 ID 必须解析为模型名称，不得在输入框底栏裸露 UUID
    assert_eq!(
        state.resolve_model_display_label(uuid_id),
        "workbuddy/deepseek-v4.1-flash"
    );
    let status = crate::tui::status_bar::status_line(&state, 120).to_string();
    assert!(
        status.contains("workbuddy/deepseek-v4.1-flash") && !status.contains(uuid_id),
        "输入框底部状态栏应显示模型名称而非内部 UUID：{status}"
    );

    // 2. name 字段本身也是内部 UUID 时，继续回退到上游 model 名
    assert_eq!(
        state.resolve_model_display_label(uuid_id_internal_name),
        "workbuddy/glm-5.3-flash"
    );

    // 3. 设置别名后，优先显示别名；清空别名后回到模型名称（而非 UUID）
    open_panel(&mut state, "provider-win", uuid_id);
    state.open_model_window_editor().expect("open editor");
    for ch in "主力Flash".chars() {
        state.handle_model_window_editor_key(&key(KeyCode::Char(ch)));
    }
    assert!(state.handle_model_window_editor_key(&key(KeyCode::Enter)));
    assert_eq!(state.resolve_model_display_label(uuid_id), "主力Flash");
    let status_alias = crate::tui::status_bar::status_line(&state, 120).to_string();
    assert!(
        status_alias.contains("主力Flash") && !status_alias.contains(uuid_id),
        "设置别名后输入框底栏应优先显示别名：{status_alias}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn internal_model_id_detection_and_edge_cases() {
    use crate::tui::model_panel::{is_internal_model_id, resolve_item_display_label};

    // 正例：小写/大写/混合大小写 UUID、时间戳+6位hex、slug-default
    assert!(is_internal_model_id("model-b0b9df36-c809-4d5f-a33e-6597ddf39b9a"));
    assert!(is_internal_model_id("MODEL-B0B9DF36-C809-4D5F-A33E-6597DDF39B9A"));
    assert!(is_internal_model_id("Model-b0b9df36-c809-4d5f-a33e-6597ddf39b9a"));
    assert!(is_internal_model_id("model-1700000000-a1b2c3"));
    assert!(is_internal_model_id("Model-openai-Default"));

    // 反例：普通模型名、不完整 hex、多字节 UTF-8
    assert!(!is_internal_model_id("model-custom-pro"));
    assert!(!is_internal_model_id("model-1234567890123"));
    assert!(!is_internal_model_id("model-123-12345"));
    assert!(!is_internal_model_id("workbuddy/deepseek-v4.1-flash"));
    assert!(!is_internal_model_id("模型-默认"));

    // 多级斜杠模型名与内部 name 回退
    assert_eq!(
        resolve_item_display_label(
            "Model-b0b9df36-c809-4d5f-a33e-6597ddf39b9a",
            "Model-b0b9df36-c809-4d5f-a33e-6597ddf39b9a",
            "workbuddy/org/deepseek-v4.1-flash",
            None
        )
        .as_deref(),
        Some("workbuddy/org/deepseek-v4.1-flash")
    );

    // 同提供商下共享 upstream 时，后者不得覆盖前者已有别名/展示名
    let dir = std::env::temp_dir().join(format!(
        "pony-shared-upstream-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("providers.json");
    let body = serde_json::json!({
        "providers": [
            {
                "id": "provider-shared",
                "name": "Shared",
                "protocol": "openai-completions",
                "base_url": "https://shared.invalid/v1",
                "api_key_env_var": "SHARED_KEY",
                "selected_model_id": "model-a",
                "models": [
                    {
                        "id": "model-a",
                        "name": "Primary Flash",
                        "model": "workbuddy/org/deepseek-v4.1-flash",
                        "alias": "主力",
                        "temperature": 0.2,
                        "maxOutputTokens": 64000,
                        "capabilityPreset": "open-ai-chat"
                    }
                ]
            }
        ],
        "selected_provider_id": "provider-shared"
    });
    std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap()).expect("write");
    let mut view = ProviderRegistryStore::with_path(&path).load_view();
    let mut model_b = view.providers[0].models[0].clone();
    model_b.id = "model-b".into();
    model_b.name = "Backup Flash".into();
    model_b.alias = None;
    view.providers[0].models.push(model_b);
    let mut state = TuiState {
        current_provider_id: "provider-shared".into(),
        ..Default::default()
    };
    crate::sync_model_preferences_from_view(&mut state, &view);
    assert_eq!(state.resolve_model_display_label("model-a"), "主力");
    assert_eq!(state.resolve_model_display_label("model-b"), "Backup Flash");
    assert_eq!(
        state.resolve_model_display_label("workbuddy/org/deepseek-v4.1-flash"),
        "主力"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn internal_model_id_matches_desktop_workspace_composer_regex() {
    use crate::tui::model_panel::is_internal_model_id;

    // 机械对账门禁（Rust 侧）：从桌面端 WorkspaceComposer.vue 提取 INTERNAL_MODEL_NAME_PATTERN 正则字面量
    // （对纯格式/空白调整不敏感），并与前端 `tests/internal-model-id-parity.spec.ts` 构成双端对账；
    // 若任一端变更模式而未同步，对应 CI 面将直接失败。
    let vue_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../src/components/chat/WorkspaceComposer.vue");
    let vue_src = std::fs::read_to_string(&vue_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", vue_path.display()));
    let after_decl = vue_src
        .split_once("INTERNAL_MODEL_NAME_PATTERN")
        .and_then(|(_, rest)| rest.split_once('='))
        .map(|(_, rhs)| rhs.trim_start())
        .expect("INTERNAL_MODEL_NAME_PATTERN assignment must exist in WorkspaceComposer.vue");
    let regex_literal = after_decl
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .trim_end_matches(';');
    let expected_regex = r"/^model-(?:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|\d+-[0-9a-f]{6}|[a-z0-9-]+-default)$/i";
    assert_eq!(
        regex_literal, expected_regex,
        "桌面端 INTERNAL_MODEL_NAME_PATTERN 正则字面量已变更，请同步更新 Rust `is_internal_model_id` 与双端对账测试"
    );

    // 共享行为样本向量（与 tests/internal-model-id-parity.spec.ts 保持一致）
    let vectors = [
        ("model-b0b9df36-c809-4d5f-a33e-6597ddf39b9a", true),
        ("MODEL-B0B9DF36-C809-4D5F-A33E-6597DDF39B9A", true),
        ("Model-b0b9df36-c809-4d5f-a33e-6597ddf39b9a", true),
        ("model-1700000000-a1b2c3", true),
        ("Model-openai-Default", true),
        ("model-custom-pro", false),
        ("model-1234567890123", false),
        ("model-123-12345", false),
        ("workbuddy/deepseek-v4.1-flash", false),
        ("模型-默认", false),
    ];
    for (sample, expected) in vectors {
        assert_eq!(
            is_internal_model_id(sample),
            expected,
            "is_internal_model_id vector mismatch for {sample}"
        );
    }
}

#[test]
fn shared_upstream_reverse_direction_keeps_first_write_wins() {
    // 双向共享 upstream 先写胜出：反向场景（首个无别名 name、次个有 alias）亦保持先写胜出
    let dir = std::env::temp_dir().join(format!(
        "pony-shared-upstream-rev-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("providers.json");
    let body = serde_json::json!({
        "providers": [
            {
                "id": "provider-rev",
                "name": "Rev",
                "protocol": "openai-completions",
                "base_url": "https://rev.invalid/v1",
                "api_key_env_var": "REV_KEY",
                "selected_model_id": "model-first",
                "models": [
                    {
                        "id": "model-first",
                        "name": "First Plain",
                        "model": "workbuddy/org/shared-upstream",
                        "temperature": 0.2,
                        "maxOutputTokens": 64000,
                        "capabilityPreset": "open-ai-chat"
                    }
                ]
            }
        ],
        "selected_provider_id": "provider-rev"
    });
    std::fs::write(&path, serde_json::to_string_pretty(&body).unwrap()).expect("write");
    let mut view = ProviderRegistryStore::with_path(&path).load_view();
    let mut second = view.providers[0].models[0].clone();
    second.id = "model-second".into();
    second.name = "Second Named".into();
    second.alias = Some("后序别名".into());
    view.providers[0].models.push(second);

    let mut state = TuiState {
        current_provider_id: "provider-rev".into(),
        ..Default::default()
    };
    crate::sync_model_preferences_from_view(&mut state, &view);
    assert_eq!(state.resolve_model_display_label("model-first"), "First Plain");
    assert_eq!(state.resolve_model_display_label("model-second"), "后序别名");
    assert_eq!(
        state.resolve_model_display_label("workbuddy/org/shared-upstream"),
        "First Plain"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
