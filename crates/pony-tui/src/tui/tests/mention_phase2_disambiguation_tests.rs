//! Phase 2 测试：Bots/Team 模式下 `@队员` 与 `@文件` 分组补全、四层消歧与跨会话隔离。

use std::fs;
use std::path::PathBuf;

use pony_agent_core::agent::orchestration::{
    SendMessageArgs, SpawnTeammateArgs, send_message_in_workspace_for_host,
    set_teammate_host_session, spawn_teammate,
};

use crate::tui::mention::{
    FileEntry, MentionGroup, MentionKind, MentionSpan, TeammateCandidateInfo, WorkspaceFileIndex,
    build_grouped_candidates, format_teammate_routed_body, resolve_submission_mentions,
};
use crate::tui::state::{CollapsedPasteSpan, TuiState};

fn make_temp_workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pony-tui-mention-p2-{tag}-{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(dir.join("src")).expect("create src");
    fs::create_dir_all(dir.join("docs")).expect("create docs");
    fs::create_dir_all(dir.join("space dir")).expect("create space dir");
    fs::write(dir.join("src/main.rs"), "fn main() {}\n").expect("write main.rs");
    fs::write(dir.join("docs/guide.md"), "# guide\n").expect("write guide.md");
    fs::write(dir.join("space dir/note.txt"), "hello\n").expect("write note.txt");
    fs::write(dir.join("Makefile"), "all:\n\techo ok\n").expect("write Makefile");
    fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n").expect("write Cargo.toml");
    dir
}

fn sample_teammates() -> Vec<TeammateCandidateInfo> {
    vec![
        TeammateCandidateInfo {
            target: "lead".to_string(),
            role: "lead".to_string(),
            status: "Idle".to_string(),
        },
        TeammateCandidateInfo {
            target: "reviewer".to_string(),
            role: "code-review".to_string(),
            status: "Idle".to_string(),
        },
        TeammateCandidateInfo {
            target: "docs".to_string(),
            role: "writer".to_string(),
            status: "Running".to_string(),
        },
    ]
}

fn sample_file_index(ws: &PathBuf) -> WorkspaceFileIndex {
    let idx = WorkspaceFileIndex::new(ws.clone());
    idx.set_entries_for_test(vec![
        FileEntry {
            rel_path: "Cargo.toml".to_string(),
            file_name: "Cargo.toml".to_string(),
            is_dir: false,
        },
        FileEntry {
            rel_path: "Makefile".to_string(),
            file_name: "Makefile".to_string(),
            is_dir: false,
        },
        FileEntry {
            rel_path: "docs/".to_string(),
            file_name: "docs".to_string(),
            is_dir: true,
        },
        FileEntry {
            rel_path: "docs/guide.md".to_string(),
            file_name: "guide.md".to_string(),
            is_dir: false,
        },
        FileEntry {
            rel_path: "src/main.rs".to_string(),
            file_name: "main.rs".to_string(),
            is_dir: false,
        },
    ]);
    idx
}

#[test]
fn grouped_candidates_put_teammates_first_and_degrade_when_empty() {
    let ws = make_temp_workspace("grouped");
    let idx = sample_file_index(&ws);
    let candidates = build_grouped_candidates("", &sample_teammates(), &idx);

    assert!(candidates.len() >= 4);
    assert_eq!(candidates[0].group, MentionGroup::Teammate);
    assert_eq!(candidates[1].group, MentionGroup::Teammate);
    assert!(
        candidates
            .iter()
            .all(|c| c.kind != MentionKind::Teammate("lead".to_string())),
        "pseudo-member lead must never appear in teammate candidates"
    );
    assert!(
        candidates[2..]
            .iter()
            .all(|c| c.group == MentionGroup::File),
        "all file candidates must follow teammate group"
    );

    // 无活跃队友时自动退化为纯 Files 视图
    let files_only = build_grouped_candidates("", &[], &idx);
    assert!(!files_only.is_empty());
    assert!(files_only.iter().all(|c| c.group == MentionGroup::File));

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn explicit_prefix_and_path_shape_narrow_candidates() {
    let ws = make_temp_workspace("narrow");
    let idx = sample_file_index(&ws);
    let teammates = sample_teammates();

    let bot_only = build_grouped_candidates("bot:rev", &teammates, &idx);
    assert_eq!(bot_only.len(), 1);
    assert_eq!(
        bot_only[0].kind,
        MentionKind::Teammate("reviewer".to_string())
    );

    let file_only = build_grouped_candidates("file:doc", &teammates, &idx);
    assert!(!file_only.is_empty());
    assert!(file_only.iter().all(|c| c.group == MentionGroup::File));

    let slash_only = build_grouped_candidates("docs/", &teammates, &idx);
    assert!(!slash_only.is_empty());
    assert!(slash_only.iter().all(|c| c.group == MentionGroup::File));

    let backslash_only = build_grouped_candidates(r"src\main", &teammates, &idx);
    assert!(!backslash_only.is_empty());
    assert!(backslash_only.iter().all(|c| c.group == MentionGroup::File));

    let dot_only = build_grouped_candidates("Cargo.", &teammates, &idx);
    assert!(!dot_only.is_empty());
    assert!(dot_only.iter().all(|c| c.group == MentionGroup::File));

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn disambiguation_layer1_explicit_prefixes_and_safety_filters() {
    let ws = make_temp_workspace("layer1");
    let active = vec!["docs".to_string()];

    let resolved = resolve_submission_mentions("@bot:docs 帮我看 @file:docs", &[], &active, &ws);
    assert_eq!(resolved.route_targets, vec!["docs".to_string()]);
    assert_eq!(resolved.file_refs, vec!["docs/".to_string()]);
    assert_eq!(
        resolved.prompt,
        "@bot:docs 帮我看 @file:docs\n\n<referenced_files>\n- docs/\n</referenced_files>"
    );

    // 伪成员 lead、不存在目标、路径穿越一律被拒绝
    let bad = resolve_submission_mentions(
        "@bot:lead @bot:ghost 看看 @file:../Cargo.toml",
        &[],
        &active,
        &ws,
    );
    assert!(bad.route_targets.is_empty());
    assert!(bad.file_refs.is_empty());

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn disambiguation_layer2_structured_spans_prevent_hijack_and_filter_stale() {
    let ws = make_temp_workspace("layer2");
    let active = vec!["docs".to_string()];

    // 行首通过浮层选中了目录 `docs/`，即便存在同名队友 `docs` 也绝不劫持为路由
    let dir_span = MentionSpan {
        start_char: 0,
        end_char: 6,
        kind: MentionKind::File("docs/".to_string()),
        literal: "@docs/".to_string(),
    };
    let resolved_dir =
        resolve_submission_mentions("@docs/ 里有什么文档", &[dir_span], &active, &ws);
    assert!(resolved_dir.route_targets.is_empty());
    assert_eq!(resolved_dir.file_refs, vec!["docs/".to_string()]);

    // 句中通过浮层选中了队友 `docs`，依然确定性路由并附带文件引用
    let tm_span = MentionSpan {
        start_char: 2,
        end_char: 7,
        kind: MentionKind::Teammate("docs".to_string()),
        literal: "@docs".to_string(),
    };
    let resolved_tm =
        resolve_submission_mentions("请 @docs 审阅 @src/main.rs", &[tm_span], &active, &ws);
    assert_eq!(resolved_tm.route_targets, vec!["docs".to_string()]);
    assert_eq!(resolved_tm.file_refs, vec!["src/main.rs".to_string()]);

    // 过期队友 span 与路径穿越文件 span 均不得通过
    let stale_spans = vec![
        MentionSpan {
            start_char: 0,
            end_char: 6,
            kind: MentionKind::Teammate("ghost".to_string()),
            literal: "@ghost".to_string(),
        },
        MentionSpan {
            start_char: 7,
            end_char: 20,
            kind: MentionKind::File("../Cargo.toml".to_string()),
            literal: "@../Cargo.toml".to_string(),
        },
    ];
    let resolved_stale =
        resolve_submission_mentions("@ghost @../Cargo.toml", &stale_spans, &active, &ws);
    assert!(resolved_stale.route_targets.is_empty());
    assert!(resolved_stale.file_refs.is_empty());

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn disambiguation_layer3_leading_zone_paths_quotes_and_boundaries() {
    let ws = make_temp_workspace("layer3");
    let active = vec![
        "reviewer".to_string(),
        "tester".to_string(),
        "docs".to_string(),
    ];

    // 组合路由 + 文件引用
    let combined = resolve_submission_mentions(
        "@reviewer @tester 联合检查 @src/main.rs",
        &[],
        &active,
        &ws,
    );
    assert_eq!(
        combined.route_targets,
        vec!["reviewer".to_string(), "tester".to_string()]
    );
    assert_eq!(combined.file_refs, vec!["src/main.rs".to_string()]);

    // 路径 token 会截断行首连续路由区，后续裸 `@tester` 不再进入 route_targets
    let cut = resolve_submission_mentions("@reviewer @docs/ @tester 帮我看", &[], &active, &ws);
    assert_eq!(cut.route_targets, vec!["reviewer".to_string()]);
    assert_eq!(cut.file_refs, vec!["docs/".to_string()]);

    // 引号包裹路径与反斜杠路径一律判为文件
    let quoted_and_bs = resolve_submission_mentions(
        "@\"space dir/note.txt\" 和 @src\\main.rs",
        &[],
        &active,
        &ws,
    );
    assert!(quoted_and_bs.route_targets.is_empty());
    assert_eq!(
        quoted_and_bs.file_refs,
        vec!["space dir/note.txt".to_string(), "src/main.rs".to_string()]
    );

    // 非行首裸 `@reviewer` 不劫持路由；非行首同名目录 `@docs` 归为文件引用；邮箱 `a@docs` 忽略
    let mid = resolve_submission_mentions(
        "帮我解释 @reviewer 的职责，参考 @docs 以及联系 a@docs",
        &[],
        &active,
        &ws,
    );
    assert!(mid.route_targets.is_empty());
    assert_eq!(mid.file_refs, vec!["docs/".to_string()]);

    // 路径形态 `@docs/` 与 `@./Makefile` 在行首也一律判为文件
    let slash = resolve_submission_mentions("@docs/ 帮我总结", &[], &active, &ws);
    assert!(slash.route_targets.is_empty());
    assert_eq!(slash.file_refs, vec!["docs/".to_string()]);

    let dot_slash = resolve_submission_mentions("@./Makefile 看看目标", &[], &active, &ws);
    assert!(dot_slash.route_targets.is_empty());
    assert_eq!(dot_slash.file_refs, vec!["Makefile".to_string()]);

    // 转义 `\@reviewer` 不路由，但仍提取文件引用并反转义气泡文本
    let escaped =
        resolve_submission_mentions(r"\@reviewer 帮我看 @src/main.rs", &[], &active, &ws);
    assert!(escaped.route_targets.is_empty());
    assert_eq!(escaped.file_refs, vec!["src/main.rs".to_string()]);
    assert_eq!(escaped.bubble_text, "@reviewer 帮我看 @src/main.rs");

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn disambiguation_layer4_popup_accept_inserts_collision_free_literals() {
    let ws = make_temp_workspace("layer4");
    let mut state = TuiState::default();
    state.workspace = ws.clone();
    state.startup_workspace_path = ws.clone();
    state.workspace_file_index = sample_file_index(&ws);
    state.mention_popup.teammates_override = Some(sample_teammates());

    // 1. 选中队友 `docs` -> 插入裸 `@docs `
    state.set_input("@bot:doc");
    state.refresh_mention_popup();
    assert!(state.accept_active_mention());
    assert_eq!(state.input_buffer, "@docs ");
    assert_eq!(
        state.mention_spans[0].kind,
        MentionKind::Teammate("docs".to_string())
    );

    // 2. 选中目录 `docs/` -> 插入带尾斜杠 `@docs/ `
    state.clear_input();
    state.set_input("@file:docs");
    state.refresh_mention_popup();
    let dir_idx = state
        .mention_popup
        .candidates
        .iter()
        .position(|c| c.kind == MentionKind::File("docs/".to_string()))
        .expect("docs/ candidate");
    state.mention_popup.selected_index = dir_idx;
    assert!(state.accept_active_mention());
    assert_eq!(state.input_buffer, "@docs/ ");
    assert_eq!(
        state.mention_spans[0].kind,
        MentionKind::File("docs/".to_string())
    );

    // 3. 选中根目录无后缀文件 `Makefile` -> 插入 `@./Makefile `
    state.clear_input();
    state.set_input("@Make");
    state.refresh_mention_popup();
    assert!(state.accept_active_mention());
    assert_eq!(state.input_buffer, "@./Makefile ");
    assert_eq!(
        state.mention_spans[0].kind,
        MentionKind::File("Makefile".to_string())
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn format_teammate_routed_body_strips_leading_targets_and_preserves_escaped_at() {
    let ws = make_temp_workspace("fmt-body");
    let active = vec!["reviewer".to_string(), "tester".to_string()];

    // 逗号 + 中文冒号分隔
    let r1 = resolve_submission_mentions(
        "@bot:reviewer, @tester：帮我看 @src/main.rs",
        &[],
        &active,
        &ws,
    );
    assert_eq!(
        r1.route_targets,
        vec!["reviewer".to_string(), "tester".to_string()]
    );
    assert_eq!(
        format_teammate_routed_body(&r1),
        "帮我看 @src/main.rs\n\n<referenced_files>\n- src/main.rs\n</referenced_files>"
    );

    // 中文顿号 `、` 分隔多目标，不得残留 `、@tester`
    let r_enum = resolve_submission_mentions("@reviewer、@tester 看看 @src/main.rs", &[], &active, &ws);
    assert_eq!(
        r_enum.route_targets,
        vec!["reviewer".to_string(), "tester".to_string()]
    );
    assert_eq!(
        format_teammate_routed_body(&r_enum),
        "看看 @src/main.rs\n\n<referenced_files>\n- src/main.rs\n</referenced_files>"
    );

    // 行首转义 `\@reviewer` 绝不被误剥离
    let r_escaped = resolve_submission_mentions(
        r"\@reviewer 请转告 @bot:reviewer 看下",
        &[],
        &active,
        &ws,
    );
    assert_eq!(r_escaped.route_targets, vec!["reviewer".to_string()]);
    assert_eq!(
        format_teammate_routed_body(&r_escaped),
        "@reviewer 请转告 @bot:reviewer 看下"
    );

    // 仅含路由目标时兜底保留原文本，不发送空消息
    let r2 = resolve_submission_mentions("@reviewer", &[], &active, &ws);
    assert_eq!(format_teammate_routed_body(&r2), "@reviewer");

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn collapsed_paste_partial_overlap_suppresses_mention_popup() {
    let ws = make_temp_workspace("paste-overlap");
    let mut state = TuiState::default();
    state.workspace = ws.clone();
    state.startup_workspace_path = ws.clone();
    state.workspace_file_index = sample_file_index(&ws);
    state.set_input("@ab[paste]");
    state.collapsed_pastes.push(CollapsedPasteSpan {
        start_char: 3,
        end_char: 10,
        display_label: "[paste]".to_string(),
    });
    state.input_cursor = 10;
    state.refresh_mention_popup();
    assert!(
        !state.mention_popup.is_active(),
        "popup must stay closed when trigger range overlaps a collapsed paste span"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn cross_session_teammate_routing_is_fail_closed() {
    let ws = make_temp_workspace("cross-session");
    let suffix = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let tm_name = format!("rev-{suffix}");
    let host_a = format!("host-a-{suffix}");
    let host_b = format!("host-b-{suffix}");

    let spawn_args: SpawnTeammateArgs = serde_json::from_value(serde_json::json!({
        "name": tm_name,
        "role": "code-review",
        "description": "mention phase2 isolation test",
        "prompt": "idle test teammate"
    }))
    .expect("deserialize SpawnTeammateArgs");
    let _ = spawn_teammate(spawn_args).expect("spawn teammate");
    set_teammate_host_session(&tm_name, &host_a);

    // 同宿主会话路由成功
    let ok = send_message_in_workspace_for_host(
        SendMessageArgs {
            target: tm_name.clone(),
            message: "请审查 src/main.rs".to_string(),
            mode: None,
        },
        Some(&ws),
        Some(&host_a),
    );
    assert!(ok.is_ok(), "same-host teammate route should succeed: {ok:?}");

    // 跨宿主会话路由必须 fail-closed 拒绝
    let denied_other = send_message_in_workspace_for_host(
        SendMessageArgs {
            target: tm_name.clone(),
            message: "跨会话越权消息".to_string(),
            mode: None,
        },
        Some(&ws),
        Some(&host_b),
    );
    assert!(
        denied_other.is_err(),
        "cross-session teammate route must fail closed"
    );

    // 缺失宿主会话（None）同样必须 fail-closed 拒绝
    let denied_none = send_message_in_workspace_for_host(
        SendMessageArgs {
            target: tm_name,
            message: "无宿主会话消息".to_string(),
            mode: None,
        },
        Some(&ws),
        None,
    );
    assert!(
        denied_none.is_err(),
        "missing caller host session must fail closed"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn global_review_regressions_backslash_parity_provider_clear_and_span_skip() {
    let ws = make_temp_workspace("global-reg");

    // 1. 连续反斜杠奇偶性反转义与扫描一致
    assert_eq!(crate::tui::mention::unescape_at_mentions(r"\\@foo"), r"\\@foo");
    assert_eq!(crate::tui::mention::unescape_at_mentions(r"\@foo"), "@foo");
    assert_eq!(crate::tui::mention::unescape_at_mentions(r"\\\@foo"), r"\\@foo");

    // 2. collect_referenced_files 必须跳过已被 Teammate MentionSpan 覆盖的同名目录
    let tm_span = MentionSpan {
        start_char: 0,
        end_char: 5,
        kind: MentionKind::Teammate("docs".to_string()),
        literal: "@docs".to_string(),
    };
    let files = crate::tui::mention::collect_referenced_files("@docs 看看 @src/main.rs", &[tm_span], &ws);
    assert_eq!(files, vec!["src/main.rs".to_string()]);

    // 3. start_add_provider / cancel_add_provider 必须清理 mention_spans 与 mention_popup
    let mut state = TuiState::default();
    state.workspace = ws.clone();
    state.workspace_file_index = sample_file_index(&ws);
    state.set_input("@src");
    state.refresh_mention_popup();
    assert!(state.mention_popup.is_active());
    state.mention_spans.push(MentionSpan {
        start_char: 0,
        end_char: 4,
        kind: MentionKind::File("src/main.rs".to_string()),
        literal: "@src".to_string(),
    });
    state.start_add_provider();
    assert!(state.mention_spans.is_empty());
    assert!(!state.mention_popup.is_active());

    state.set_input("@src");
    state.refresh_mention_popup();
    state.mention_spans.push(MentionSpan {
        start_char: 0,
        end_char: 4,
        kind: MentionKind::File("src/main.rs".to_string()),
        literal: "@src".to_string(),
    });
    state.cancel_add_provider();
    assert!(state.mention_spans.is_empty());
    assert!(!state.mention_popup.is_active());

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn teammate_mention_route_delivers_referenced_files_and_multi_targets_in_bots_mode() {
    use pony_agent_core::agent::orchestration::{
        MessageDeliveryMode, SpawnTeammateArgs, set_teammate_host_session, spawn_teammate,
    };
    use pony_agent_core::agent::orchestration_registry::TeamRegistry;
    use std::sync::Arc;

    let ws = make_temp_workspace("bots-route-reg");
    let target_file = ws.join("crates/pony-tui/src/tui/input.rs");
    fs::create_dir_all(target_file.parent().unwrap()).expect("create nested dir");
    fs::write(&target_file, "pub fn input() {}\n").expect("write target file");

    let registry = Arc::new(TeamRegistry::new());
    let host_sid = "host-bots-route-reg";

    let mut state = TuiState::default();
    state.workspace = ws.clone();
    state.session_id = host_sid.to_string();
    state.bots.mode = crate::tui::bots::state::ViewMode::Bots;
    state.attach_team_registry(Arc::clone(&registry));

    state.with_team_registry(|| {
        for (name, role) in [("reviewer", "code-review"), ("docs", "writer")] {
            let spawn_args: SpawnTeammateArgs = serde_json::from_value(serde_json::json!({
                "name": name,
                "role": role,
                "description": "bots route regression teammate",
                "prompt": "idle"
            }))
            .expect("deserialize SpawnTeammateArgs");
            let _ = spawn_teammate(spawn_args).expect("spawn teammate");
            set_teammate_host_session(name, host_sid);
        }
    });
    state.refresh_agent_roster();

    // 1. 验证精确传给 send_message_in_workspace_for_host 的载荷（单目标 + 文件引用）
    let mut captured = Vec::new();
    let input1 = "@reviewer 帮我审查 @crates/pony-tui/src/tui/input.rs";
    assert!(
        crate::tui::event_loop::slash_dispatch::dispatch_teammate_mention_route_with_sender(
            &mut state,
            input1,
            &[],
            |_st, args, sid| {
                captured.push((args.target, args.message, args.mode, sid.to_string()));
                Ok(())
            },
        ),
        "single-target Bots teammate mention with file must route"
    );
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].0, "reviewer");
    assert_eq!(captured[0].2, Some(MessageDeliveryMode::Steer));
    assert_eq!(captured[0].3, host_sid);
    assert!(captured[0].1.contains("帮我审查"));
    assert!(
        !captured[0].1.starts_with("@reviewer"),
        "leading @reviewer must be stripped: {}",
        captured[0].1
    );
    assert!(
        captured[0].1.contains("<referenced_files>")
            && captured[0].1.contains("crates/pony-tui/src/tui/input.rs"),
        "routed message must include <referenced_files>: {}",
        captured[0].1
    );

    // 2. 验证多目标 + 文件引用载荷（所有前置目标均被剥离，每个目标都收到含 <referenced_files> 的消息）
    captured.clear();
    let input2 = "@reviewer, @docs 核对 @crates/pony-tui/src/tui/input.rs";
    assert!(
        crate::tui::event_loop::slash_dispatch::dispatch_teammate_mention_route_with_sender(
            &mut state,
            input2,
            &[],
            |_st, args, sid| {
                captured.push((args.target, args.message, args.mode, sid.to_string()));
                Ok(())
            },
        ),
        "multi-target Bots teammate mention with file must route"
    );
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0].0, "reviewer");
    assert_eq!(captured[1].0, "docs");
    for (target, body, mode, sid) in &captured {
        assert_eq!(*mode, Some(MessageDeliveryMode::Steer));
        assert_eq!(sid, host_sid);
        assert!(
            !body.starts_with("@reviewer") && !body.starts_with("@docs"),
            "all leading targets must be stripped for {target}: {body}"
        );
        assert!(
            body.contains("<referenced_files>")
                && body.contains("crates/pony-tui/src/tui/input.rs"),
            "multi-target message for {target} must include <referenced_files>: {body}"
        );
    }

    // 3. 验证真实 TeamRegistry 端到端投递回执无失败且标注文件引用数
    assert!(
        crate::tui::event_loop::slash_dispatch::dispatch_teammate_mention_route_for_state(
            &mut state,
            input2,
            &[],
        ),
        "real TeamRegistry delivery should succeed"
    );
    let last_sys = state
        .messages
        .last()
        .map(|m| m.content.as_str())
        .unwrap_or("");
    assert!(
        last_sys.contains("@reviewer")
            && last_sys.contains("@docs")
            && last_sys.contains("附 1 个文件引用")
            && !last_sys.contains("投递失败"),
        "unexpected system delivery receipt: {last_sys}"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn bots_mention_completion_state_prevents_stale_double_replacement() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use crate::tui::protocol::{AgentRosterEntry, AgentRosterState};

    let mut state = TuiState::default();
    state.bots.mode = crate::tui::bots::state::ViewMode::Bots;
    state.agent_roster_state = Some(AgentRosterState::new(vec![AgentRosterEntry {
        target: "reviewer".into(),
        name: "reviewer".into(),
        role: "code-review".into(),
        status: "idle".into(),
        pending_inbox: 0,
        driving: false,
        session_id: Some("sess-rev".into()),
        model: None,
        started_at_ms: None,
        finished_at_ms: None,
        last_error: None,
    }]));

    // 1. Bots 视图下输入 @re 并同步旧 picker：新 mention_popup 必须保持禁用，不留陈旧 trigger
    for ch in "@re".chars() {
        state.insert_char(ch);
        crate::tui::bots::interaction::sync_mention_picker(&mut state);
    }
    assert!(
        state.bots.mention_picker.is_some(),
        "legacy Bots mention picker should be active for @re"
    );
    assert!(
        !state.mention_popup.is_active(),
        "hidden mention_popup must stay disabled in Bots view"
    );

    // 2. 按 Tab 由 Bots picker 补全为 `@reviewer `，并同步写入 MentionSpan、清空 mention_popup
    let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
    let cp = pony_agent_core::agent::control_plane::HostControlPlane::new();
    assert!(
        crate::tui::bots::interaction::handle_bots_normal_key(&mut state, &cp, &tab, 120, 40),
        "Tab should be consumed by Bots mention picker"
    );
    assert_eq!(state.input_buffer, "@reviewer ");
    assert!(state.bots.mention_picker.is_none());
    assert!(!state.mention_popup.is_active());
    assert_eq!(state.mention_spans.len(), 1);
    assert_eq!(state.mention_spans[0].literal, "@reviewer");

    // 3. 随后按 Enter（顶部调用 accept_active_mention）：不得二次替换成 `@reviewer viewer `
    assert!(
        !state.accept_active_mention(),
        "accept_active_mention must be a no-op after Bots picker completion"
    );
    assert_eq!(state.input_buffer, "@reviewer ");
    assert!(
        !state.input_buffer.contains("@reviewer viewer"),
        "must never produce duplicated `@reviewer viewer`: {}",
        state.input_buffer
    );
}

#[test]
fn p1_trim_input_shifts_mention_spans_preserving_referenced_files_and_restore() {
    let ws = make_temp_workspace("p1-trim-shift");
    let raw = "\n  @src/main.rs hi  ";
    let at_pos = raw.chars().position(|c| c == '@').expect("at sign present");
    let literal = "@src/main.rs";
    let raw_span = MentionSpan {
        start_char: at_pos,
        end_char: at_pos + literal.chars().count(),
        kind: MentionKind::File("src/main.rs".to_string()),
        literal: literal.to_string(),
    };

    let (trimmed, shifted) =
        crate::tui::event_loop::slash_dispatch::trim_input_and_shift_mentions(raw, &[raw_span]);
    assert_eq!(trimmed, "@src/main.rs hi");
    assert_eq!(shifted.len(), 1);
    assert_eq!(shifted[0].start_char, 0);
    assert_eq!(shifted[0].end_char, literal.chars().count());

    let (prompt, _) = crate::tui::mention::apply_file_mentions_to_prompt(&trimmed, &shifted, &ws);
    assert!(
        prompt.contains("<referenced_files>") && prompt.contains("src/main.rs"),
        "leading newline/whitespace must not drop <referenced_files>: {prompt}"
    );

    // 验证非队友流式 steer 载荷同样解析文件引用与 \@ 反转义
    let raw_steer = "\n@src/main.rs 解释并保留 \\@literal";
    let steer_at = raw_steer.chars().position(|c| c == '@').expect("at sign present");
    let steer_span = MentionSpan {
        start_char: steer_at,
        end_char: steer_at + literal.chars().count(),
        kind: MentionKind::File("src/main.rs".to_string()),
        literal: literal.to_string(),
    };
    let (steer_trimmed, steer_shifted) =
        crate::tui::event_loop::slash_dispatch::trim_input_and_shift_mentions(
            raw_steer,
            &[steer_span],
        );
    let (steer_prompt, steer_bubble) = crate::tui::event_loop::build_streaming_steer_payload(
        &steer_trimmed,
        &steer_shifted,
        &ws,
    );
    assert!(
        steer_prompt.contains("<referenced_files>") && steer_prompt.contains("src/main.rs"),
        "streaming non-teammate steer must include <referenced_files>: {steer_prompt}"
    );
    assert!(
        steer_bubble.contains("@literal") && !steer_bubble.contains("\\@literal"),
        "streaming steer bubble must unescape \\@: {steer_bubble}"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn p1_streaming_submit_uses_unified_teammate_mention_route_with_spans_and_files() {
    use pony_agent_core::agent::orchestration::{
        MessageDeliveryMode, SpawnTeammateArgs, set_teammate_host_session, spawn_teammate,
    };
    use pony_agent_core::agent::orchestration_registry::TeamRegistry;
    use std::sync::Arc;

    let ws = make_temp_workspace("p1-stream-route");
    let registry = Arc::new(TeamRegistry::new());
    let host_sid = "host-p1-stream-route";

    let mut state = TuiState::default();
    state.workspace = ws.clone();
    state.session_id = host_sid.to_string();
    state.is_streaming = true;
    state.attach_team_registry(Arc::clone(&registry));

    state.with_team_registry(|| {
        let spawn_args: SpawnTeammateArgs = serde_json::from_value(serde_json::json!({
            "name": "reviewer",
            "role": "code-review",
            "description": "streaming mention test",
            "prompt": "idle"
        }))
        .expect("deserialize SpawnTeammateArgs");
        let _ = spawn_teammate(spawn_args).expect("spawn teammate");
        set_teammate_host_session("reviewer", host_sid);
    });
    state.refresh_agent_roster();

    // 模拟流式期间带前导换行 + @bot: 前缀 + 文件引用的输入
    state.set_input("\n@bot:reviewer 审查 @src/main.rs");
    let (trimmed, shifted) = crate::tui::event_loop::slash_dispatch::trim_input_and_shift_mentions(
        &state.input_buffer,
        &state.mention_spans,
    );
    let mut captured = Vec::new();
    assert!(
        crate::tui::event_loop::slash_dispatch::dispatch_teammate_mention_route_with_sender(
            &mut state,
            &trimmed,
            &shifted,
            |_st, args, sid| {
                captured.push((args.target, args.message, args.mode, sid.to_string()));
                Ok(())
            },
        ),
        "streaming submit must route @bot:reviewer with <referenced_files>"
    );
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].0, "reviewer");
    assert_eq!(captured[0].2, Some(MessageDeliveryMode::Steer));
    assert!(
        captured[0].1.contains("<referenced_files>") && captured[0].1.contains("src/main.rs"),
        "streaming route body must carry <referenced_files>: {}",
        captured[0].1
    );
    assert!(
        state.input_buffer.is_empty(),
        "input_buffer must be cleared after streaming route succeeds"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn p1_esc_during_streaming_does_not_preempt_double_esc_stop_sequence() {
    let mut state = TuiState::default();
    state.is_streaming = true;
    state.workspace_file_index.set_entries_for_test(vec![FileEntry {
        rel_path: "src/main.rs".to_string(),
        file_name: "main.rs".to_string(),
        is_dir: false,
    }]);
    for ch in "@main".chars() {
        state.insert_char(ch);
    }
    assert!(state.mention_popup.is_active());

    let mut stop_seq = crate::tui::StopSequenceState::new(crate::tui::STOP_SEQUENCE_MS);
    let mut gen = 0u64;
    let mut last_turn = None;
    let identity = crate::tui::next_stop_identity(&mut gen, &mut last_turn, "sess-1", Some("turn-1"));

    // 第 1 次 Esc：不消费给浮层（直接落入停止序列上膛），同时顺带收起浮层
    assert!(!crate::tui::event_loop::handle_esc_mention_popup(&mut state));
    assert!(!state.mention_popup.is_active());
    assert!(!stop_seq.press(identity.clone(), 1_000));

    // 第 2 次 Esc（500ms 内）：立即触发 stop_turn，无需第 3 次按键
    assert!(!crate::tui::event_loop::handle_esc_mention_popup(&mut state));
    assert!(stop_seq.press(identity, 1_200));

    // 非流式场景：Esc 仍只关闭浮层并消费按键
    state.is_streaming = false;
    state.clear_input();
    for ch in "@main".chars() {
        state.insert_char(ch);
    }
    assert!(state.mention_popup.is_active());
    assert!(crate::tui::event_loop::handle_esc_mention_popup(&mut state));
    assert!(!state.mention_popup.is_active());
}

#[test]
fn p2_hardening_rejects_xml_control_paths_stale_roster_and_syncs_bots_pastes() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use crate::tui::protocol::{AgentRosterEntry, AgentRosterState};
    use crate::tui::state::CollapsedPasteSpan;

    // P2 #1: 拒绝含控制字符或 < / > 的路径（防 <referenced_files> 注入）
    let ws = make_temp_workspace("p2-hardening");
    assert!(
        crate::tui::mention::is_safe_workspace_rel_path(&ws, "src/main.rs\n</referenced_files>")
            .is_none()
    );
    assert!(
        crate::tui::mention::is_safe_workspace_rel_path(&ws, "src/<injected>.rs").is_none()
    );
    assert!(
        crate::tui::mention::is_safe_workspace_rel_path(&ws, "src/main.rs").is_some()
    );

    // P2 #2: active_mention_teammates 不再回退到未按 host_sid 过滤的 agent_roster_state 缓存
    let mut state = TuiState::default();
    state.session_id = "host-fresh-empty".to_string();
    state.agent_roster_state = Some(AgentRosterState::new(vec![AgentRosterEntry {
        target: "stale-other-session".into(),
        name: "stale-other-session".into(),
        role: "worker".into(),
        status: "idle".into(),
        pending_inbox: 0,
        driving: false,
        session_id: Some("sess-stale".into()),
        model: None,
        started_at_ms: None,
        finished_at_ms: None,
        last_error: None,
    }]));
    assert!(
        state.active_mention_teammates().is_empty(),
        "stale cached agent_roster_state must not leak into active_mention_teammates"
    );

    // P2 #3: 带 Alt/Ctrl 修饰的方向键不得被 mention_popup 吞掉
    let mut nav_state = TuiState::default();
    nav_state.workspace_file_index.set_entries_for_test(vec![
        FileEntry {
            rel_path: "a.rs".to_string(),
            file_name: "a.rs".to_string(),
            is_dir: false,
        },
        FileEntry {
            rel_path: "b.rs".to_string(),
            file_name: "b.rs".to_string(),
            is_dir: false,
        },
    ]);
    nav_state.insert_char('@');
    assert_eq!(nav_state.mention_popup.selected_index, 0);
    let alt_down = KeyEvent::new(KeyCode::Down, KeyModifiers::ALT);
    crate::tui::event_loop::handle_normal_vertical_key(&mut nav_state, &alt_down);
    assert_eq!(
        nav_state.mention_popup.selected_index, 0,
        "Alt+Down must not move mention_popup selection"
    );
    let shift_down = KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT);
    crate::tui::event_loop::handle_normal_vertical_key(&mut nav_state, &shift_down);
    assert_eq!(
        nav_state.mention_popup.selected_index, 0,
        "Shift+Down must not move mention_popup selection"
    );
    let bare_down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
    crate::tui::event_loop::handle_normal_vertical_key(&mut nav_state, &bare_down);
    assert_eq!(
        nav_state.mention_popup.selected_index, 1,
        "bare Down must move mention_popup selection"
    );

    // P2 #4: Bots apply_mention_completion 同步平移右侧 collapsed_pastes 偏移
    let mut bots_state = TuiState::default();
    bots_state.bots.mode = crate::tui::bots::state::ViewMode::Bots;
    bots_state.agent_roster_state = Some(AgentRosterState::new(vec![AgentRosterEntry {
        target: "reviewer".into(),
        name: "reviewer".into(),
        role: "code-review".into(),
        status: "idle".into(),
        pending_inbox: 0,
        driving: false,
        session_id: Some("sess-rev".into()),
        model: None,
        started_at_ms: None,
        finished_at_ms: None,
        last_error: None,
    }]));
    bots_state.input_buffer = "@re [PASTED]".to_string();
    bots_state.input_cursor = 3; // 光标位于 `@re` 末尾
    bots_state.collapsed_pastes.push(CollapsedPasteSpan {
        start_char: 4,
        end_char: 12,
        display_label: "[PASTED]".to_string(),
    });
    crate::tui::bots::interaction::sync_mention_picker(&mut bots_state);
    let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
    let cp = pony_agent_core::agent::control_plane::HostControlPlane::new();
    assert!(crate::tui::bots::interaction::handle_bots_normal_key(
        &mut bots_state,
        &cp,
        &tab,
        120,
        40,
    ));
    // `@re` (3 chars) -> `@reviewer ` (10 chars), delta = +7
    assert_eq!(bots_state.input_buffer, "@reviewer  [PASTED]");
    assert_eq!(bots_state.collapsed_pastes.len(), 1);
    assert_eq!(bots_state.collapsed_pastes[0].start_char, 11);
    assert_eq!(bots_state.collapsed_pastes[0].end_char, 19);

    let _ = fs::remove_dir_all(&ws);
}
