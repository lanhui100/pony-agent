use std::fs;
use std::path::PathBuf;

use pony_agent_core::agent::control_plane::HostControlPlaneBuilder;

fn read_src_file(relative_path: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative_path);
    fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()))
}

fn extract_fn_block<'a>(source: &'a str, fn_marker: &str) -> &'a str {
    let start = source
        .find(fn_marker)
        .unwrap_or_else(|| panic!("expected to find `{fn_marker}` in source"));
    let tail = &source[start..];
    let body_rel = tail
        .find('{')
        .unwrap_or_else(|| panic!("expected opening brace for `{fn_marker}`"));
    let mut depth = 0usize;
    let mut end = tail.len();
    for (idx, ch) in tail[body_rel..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end = body_rel + idx + 1;
                    break;
                }
            }
            _ => {}
        }
    }
    &tail[..end]
}

#[test]
fn host_control_plane_builder_supports_host_approval_resume_flag() {
    let _plane = HostControlPlaneBuilder::desktop()
        .with_host_approval_resume()
        .build();
}

#[test]
fn lib_rs_enables_host_approval_resume_and_registers_approval_commands() {
    let lib_rs = read_src_file("src/lib.rs");

    assert!(
        lib_rs.contains("HostControlPlaneBuilder::desktop()")
            && lib_rs.contains(".with_host_approval_resume()"),
        "src-tauri/src/lib.rs must configure HostControlPlaneBuilder::desktop().with_host_approval_resume()"
    );

    let handler_start = lib_rs
        .find("tauri::generate_handler![")
        .expect("src-tauri/src/lib.rs must contain tauri::generate_handler![");
    let handler_tail = &lib_rs[handler_start..];
    let handler_end = handler_tail
        .find(']')
        .expect("expected closing `]` for tauri::generate_handler![");
    let handler_block = &handler_tail[..handler_end];

    for cmd in [
        "ask::control_list_pending_approvals",
        "ask::control_approve_request",
        "ask::control_cancel_approval_request",
    ] {
        assert!(
            handler_block.contains(cmd),
            "tauri::generate_handler![...] in src-tauri/src/lib.rs must register `{cmd}`"
        );
    }
}

#[test]
fn turn_rs_graph_resume_ask_launches_continuation_turn_and_returns_metadata() {
    let turn_rs = read_src_file("src/commands/turn.rs");
    let fn_block = extract_fn_block(&turn_rs, "fn graph_resume_ask");

    assert!(
        fn_block.contains("should_launch_ask_resume_turn"),
        "graph_resume_ask in src-tauri/src/commands/turn.rs must guard idempotent no-op results via `should_launch_ask_resume_turn`"
    );
    assert!(
        fn_block.contains("launch_ask_resume_turn"),
        "graph_resume_ask in src-tauri/src/commands/turn.rs must call `launch_ask_resume_turn`"
    );
    assert!(
        fn_block.contains("resumeTurnId"),
        "graph_resume_ask in src-tauri/src/commands/turn.rs must include `resumeTurnId` in its JSON response"
    );
    assert!(
        fn_block.contains("resumeTriggered"),
        "graph_resume_ask in src-tauri/src/commands/turn.rs must include `resumeTriggered` in its JSON response"
    );
    assert!(
        turn_rs.contains("fn idempotent_already_landed_and_session_injection_do_not_launch_resume_turn")
            && turn_rs.contains("\"landed\": \"resume\""),
        "src-tauri/src/commands/turn.rs must unit-test both no-op (`resumed: false` / `already_landed` / `session_injection`) and real resume (`resumed: true, landed: \"resume\"`)"
    );
}

#[test]
fn ask_rs_defines_approval_commands_and_launches_approval_resume_turn() {
    let ask_rs = read_src_file("src/commands/ask.rs");

    assert!(
        ask_rs.contains("fn control_list_pending_approvals"),
        "src-tauri/src/commands/ask.rs must define `control_list_pending_approvals`"
    );
    assert!(
        ask_rs.contains("fn control_cancel_approval_request"),
        "src-tauri/src/commands/ask.rs must define `control_cancel_approval_request`"
    );

    let approve_block = extract_fn_block(&ask_rs, "fn control_approve_request");
    assert!(
        approve_block.contains("launch_approval_resume_turn"),
        "control_approve_request in src-tauri/src/commands/ask.rs must call `launch_approval_resume_turn`"
    );
}
