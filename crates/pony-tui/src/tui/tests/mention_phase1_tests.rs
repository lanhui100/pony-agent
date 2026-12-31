//! Phase 1：`@` 文件引用能力单元测试与对抗边界测试。

use std::fs;
use std::path::PathBuf;

use crate::tui::mention::{
    FileEntry, MentionKind, MentionSpan, apply_file_mentions_to_prompt, collect_referenced_files,
    detect_mention_trigger, format_file_mention_literal, is_safe_workspace_rel_path,
    shift_spans_on_delete, shift_spans_on_insert, unescape_at_mentions,
    index::{WorkspaceFileIndex, fuzzy_rank_entries, scan_workspace_entries},
};
use crate::tui::state::TuiState;

fn make_temp_workspace(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pony_tui_mention_p1_{label}_{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&dir).expect("create temp workspace");
    dir
}

#[test]
fn trigger_detects_at_start_whitespace_and_punctuation_but_ignores_email_and_escaped() {
    // 1. 行首触发
    let t = detect_mention_trigger("@src", 4, &[]).expect("should trigger at start");
    assert_eq!(t.at_char, 0);
    assert_eq!(t.query, "src");

    // 2. 空格与中文标点后触发（CJK 字符偏移安全）
    let text = "请看（@main.rs";
    let cursor = text.chars().count();
    let t = detect_mention_trigger(text, cursor, &[]).expect("should trigger after CJK paren");
    assert_eq!(t.at_char, 3);
    assert_eq!(t.query, "main.rs");

    // 3. 邮箱不误触发
    assert!(detect_mention_trigger("联系 alice@example.com", 20, &[]).is_none());

    // 4. `\@` 转义不触发
    assert!(detect_mention_trigger(r"\@src/main.rs", 13, &[]).is_none());

    // 5. 斜杠命令前缀期间不触发
    assert!(detect_mention_trigger("/help@foo", 9, &[]).is_none());

    // 6. 已有 MentionSpan 内部不重复触发
    let existing = vec![MentionSpan {
        start_char: 0,
        end_char: 11,
        kind: MentionKind::File("src/main.rs".to_string()),
        literal: "@src/main.rs".to_string(),
    }];
    assert!(detect_mention_trigger("@src/main.rs", 6, &existing).is_none());
}

#[test]
fn scan_respects_gitignore_and_skips_target_and_git() {
    let ws = make_temp_workspace("gitignore");
    fs::create_dir_all(ws.join(".git")).unwrap();
    fs::write(ws.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(ws.join(".gitignore"), "ignored.log\nsecret_dir/\n").unwrap();
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(ws.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(ws.join("ignored.log"), "nope\n").unwrap();
    fs::create_dir_all(ws.join("secret_dir")).unwrap();
    fs::write(ws.join("secret_dir/key.txt"), "nope\n").unwrap();
    fs::create_dir_all(ws.join("target/debug")).unwrap();
    fs::write(ws.join("target/debug/bin"), "nope\n").unwrap();

    let entries = scan_workspace_entries(&ws, 100);
    let paths: Vec<&str> = entries.iter().map(|e| e.rel_path.as_str()).collect();
    assert!(paths.contains(&"src/main.rs"), "paths={paths:?}");
    assert!(paths.contains(&"src/"), "paths={paths:?}");
    assert!(!paths.iter().any(|p| p.contains("ignored.log")));
    assert!(!paths.iter().any(|p| p.contains("secret_dir")));
    assert!(!paths.iter().any(|p| p.contains("target")));
    assert!(!paths.iter().any(|p| p.starts_with(".git/")));

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn fuzzy_ranking_prefers_filename_match_over_deep_subsequence() {
    let entries = vec![
        FileEntry {
            rel_path: "a/b/c/d/input_helper.rs".to_string(),
            file_name: "input_helper.rs".to_string(),
            is_dir: false,
        },
        FileEntry {
            rel_path: "crates/pony-tui/src/tui/input.rs".to_string(),
            file_name: "input.rs".to_string(),
            is_dir: false,
        },
        FileEntry {
            rel_path: "docs/in_p_u_t_notes.md".to_string(),
            file_name: "in_p_u_t_notes.md".to_string(),
            is_dir: false,
        },
    ];
    let ranked = fuzzy_rank_entries(&entries, "input.rs", 10);
    assert_eq!(ranked[0].rel_path, "crates/pony-tui/src/tui/input.rs");
}

#[test]
fn literal_formatting_enforces_same_name_disambiguation_rules() {
    assert_eq!(format_file_mention_literal("docs/"), "@docs/");
    assert_eq!(format_file_mention_literal("Makefile"), "@./Makefile");
    assert_eq!(format_file_mention_literal("Cargo.toml"), "@Cargo.toml");
    assert_eq!(format_file_mention_literal("src/main.rs"), "@src/main.rs");
    assert_eq!(
        format_file_mention_literal("notes/my file.md"),
        "@\"notes/my file.md\""
    );
}

#[test]
fn state_accept_mention_updates_buffer_spans_and_cjk_offsets() {
    let mut state = TuiState::default();
    state.workspace_file_index.set_entries_for_test(vec![
        FileEntry {
            rel_path: "crates/pony-tui/src/tui/input.rs".to_string(),
            file_name: "input.rs".to_string(),
            is_dir: false,
        },
        FileEntry {
            rel_path: "README.md".to_string(),
            file_name: "README.md".to_string(),
            is_dir: false,
        },
    ]);

    for ch in "请审查 @inp".chars() {
        state.insert_char(ch);
    }
    assert!(state.mention_popup.is_active());
    assert_eq!(state.mention_popup.candidates.len(), 1);

    assert!(state.accept_active_mention());
    assert!(!state.mention_popup.is_active());
    assert_eq!(state.input_buffer, "请审查 @crates/pony-tui/src/tui/input.rs ");
    assert_eq!(state.mention_spans.len(), 1);
    assert_eq!(state.mention_spans[0].start_char, 4);
    assert_eq!(
        state.mention_spans[0].kind,
        MentionKind::File("crates/pony-tui/src/tui/input.rs".to_string())
    );

    // 按 Esc 抑制同一 `@` 触发点
    state.insert_char('@');
    assert!(state.mention_popup.is_active());
    assert!(state.dismiss_mention_popup());
    assert!(!state.mention_popup.is_active());
    state.insert_char('R');
    assert!(
        !state.mention_popup.is_active(),
        "dismissed trigger should stay suppressed while editing same @ token"
    );
}

#[test]
fn span_shift_and_invalidation_on_edit_and_delete() {
    let mut spans = vec![MentionSpan {
        start_char: 5,
        end_char: 15,
        kind: MentionKind::File("src/lib.rs".to_string()),
        literal: "@src/lib.rs".to_string(),
    }];
    shift_spans_on_insert(&mut spans, 2, 3);
    assert_eq!((spans[0].start_char, spans[0].end_char), (8, 18));

    // 删除左侧 2 字符 → 左移
    shift_spans_on_delete(&mut spans, 0, 2);
    assert_eq!((spans[0].start_char, spans[0].end_char), (6, 16));

    // 插入落在 span 内部 → 该 span 失效
    shift_spans_on_insert(&mut spans, 10, 1);
    assert!(spans.is_empty());
}

#[test]
fn prompt_injection_blocks_path_traversal_and_unescapes_escaped_at() {
    let ws = make_temp_workspace("prompt");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(ws.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();

    // 路径穿越被拒绝
    assert!(is_safe_workspace_rel_path(&ws, "../etc/passwd").is_none());
    assert!(is_safe_workspace_rel_path(&ws, "/etc/passwd").is_none());

    // 正常文件 + 转义 `\@`
    let spans = vec![MentionSpan {
        start_char: 0,
        end_char: 11,
        kind: MentionKind::File("src/lib.rs".to_string()),
        literal: "@src/lib.rs".to_string(),
    }];
    let (prompt, display) =
        apply_file_mentions_to_prompt(r"@src/lib.rs 与 \@literal", &spans, &ws);
    assert_eq!(display.as_deref(), Some("@src/lib.rs 与 @literal"));
    assert!(prompt.contains("<referenced_files>\n- src/lib.rs\n</referenced_files>"));
    assert_eq!(unescape_at_mentions(r"hello \@world"), "hello @world");

    // 无文件引用时保持原串与 None（字节等价）
    let (plain_prompt, plain_display) = apply_file_mentions_to_prompt("纯文本问题", &[], &ws);
    assert_eq!(plain_prompt, "纯文本问题");
    assert!(plain_display.is_none());

    // 手打存在文件也能被采集去重
    let files = collect_referenced_files("对比 @src/lib.rs 和 @src/lib.rs", &[], &ws);
    assert_eq!(files, vec!["src/lib.rs".to_string()]);

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn workspace_file_index_load_sync_populates_search() {
    let ws = make_temp_workspace("sync");
    fs::write(ws.join("Cargo.toml"), "[package]\n").unwrap();
    let idx = WorkspaceFileIndex::new(ws.clone());
    idx.load_sync();
    assert!(idx.contains_rel_path("Cargo.toml"));
    let hits = idx.search("cargo", 5);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].rel_path, "Cargo.toml");
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn rejects_dot_and_symlink_escape_paths_fail_closed() {
    let ws = make_temp_workspace("security");
    fs::write(ws.join("inside.txt"), "ok\n").unwrap();
    assert!(is_safe_workspace_rel_path(&ws, ".").is_none());
    assert!(is_safe_workspace_rel_path(&ws, "./.").is_none());
    assert!(is_safe_workspace_rel_path(&ws, "./").is_none());

    #[cfg(unix)]
    {
        let outside = make_temp_workspace("outside");
        let secret = outside.join("secret.txt");
        fs::write(&secret, "top-secret\n").unwrap();
        let link = ws.join("escape_link.txt");
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        assert!(
            is_safe_workspace_rel_path(&ws, "escape_link.txt").is_none(),
            "symlink escaping workspace root must be rejected"
        );
        let _ = fs::remove_dir_all(&outside);
    }
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn streaming_enter_pre_completes_active_mention_before_submit() {
    let mut state = TuiState::default();
    state.is_streaming = true;
    state.workspace_file_index.set_entries_for_test(vec![FileEntry {
        rel_path: "src/main.rs".to_string(),
        file_name: "main.rs".to_string(),
        is_dir: false,
    }]);
    for ch in "check @main".chars() {
        state.insert_char(ch);
    }
    assert!(state.mention_popup.is_active());
    assert_eq!(
        crate::tui::event_loop::resolve_streaming_enter_pre(&state),
        crate::tui::state::StreamingEnterPre::Complete
    );
}

#[test]
fn async_index_version_bump_refreshes_open_popup_candidates() {
    let mut state = TuiState::default();
    // Simulate cold index: open popup before entries arrive
    state.insert_char('@');
    assert!(state.mention_popup.is_active());
    assert!(state.mention_popup.candidates.is_empty());

    // Background thread finishes and bumps version
    state.workspace_file_index.set_entries_for_test(vec![FileEntry {
        rel_path: "README.md".to_string(),
        file_name: "README.md".to_string(),
        is_dir: false,
    }]);
    state.sync_mention_popup_if_index_updated();
    assert_eq!(state.mention_popup.candidates.len(), 1);
    assert_eq!(state.mention_popup.candidates[0].title, "README.md");
}

#[test]
fn collapsed_paste_does_not_trigger_mention_and_cursor_home_closes_popup() {
    let mut state = TuiState::default();
    state.workspace_file_index.set_entries_for_test(vec![FileEntry {
        rel_path: "Cargo.toml".to_string(),
        file_name: "Cargo.toml".to_string(),
        is_dir: false,
    }]);

    // Long multiline paste ending in @Car collapses into paste span; must not open popup inside paste
    let long_paste = format!("{} @Car", "line\n".repeat(12));
    state.insert_paste(&long_paste);
    assert!(!state.collapsed_pastes.is_empty());
    assert!(!state.mention_popup.is_active());

    // Normal @ trigger followed by cursor_line_home closes popup cleanly
    state.clear_input();
    for ch in "@Car".chars() {
        state.insert_char(ch);
    }
    assert!(state.mention_popup.is_active());
    state.cursor_line_home();
    assert!(!state.mention_popup.is_active());
}

#[test]
fn render_mention_popup_survives_narrow_and_short_terminals() {
    let mut state = TuiState::default();
    state.workspace_file_index.set_entries_for_test(vec![FileEntry {
        rel_path: "crates/pony-tui/src/tui/mention/render.rs".to_string(),
        file_name: "render.rs".to_string(),
        is_dir: false,
    }]);
    for ch in "@ren".chars() {
        state.insert_char(ch);
    }
    assert!(state.mention_popup.is_active());

    let backend = ratatui::backend::TestBackend::new(24, 10);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal
        .draw(|f| {
            crate::tui::render::ui(f, &mut state);
        })
        .expect("narrow terminal draw must not panic");
}
