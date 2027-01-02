//! Phase 1B Acceptance Contract Tests:
//! Subagent & Agent Teams unified integration with external ACP agents.
//!
//! Isolated integration test binary (initializes process-global `XDG_CONFIG_HOME`
//! exactly once via `OnceLock`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pony_agent_core::agent::orchestration::{
    drain_inbox, interrupt_agent, list_agents, send_message_in_workspace,
    spawn_teammate_in_workspace, subagent_in_workspace_with_cancellation, InterruptAgentArgs,
    ReadInboxArgs, SendMessageArgs, SpawnTeammateArgs, SubagentArgs, TeammateStatus,
};
use pony_agent_core::agent::orchestration_registry::{with_team_registry, TeamRegistry};
use pony_agent_core::agent::tools::{ToolCall, ToolExecutionContext, ToolExecutor, ToolRouter};
use pony_protocol::tool_contract::builtin_tools;
use serde_json::{json, Value};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);
static HARNESS: OnceLock<TestHarness> = OnceLock::new();

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pony_phase1b_{prefix}_{}_{nanos}_{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct TestHarness {
    _root: TempDir,
    log_path: PathBuf,
}

const FAKE_ACP_AGENT_PY: &str = r#"#!/usr/bin/env python3
import json
import os
import sys
import threading

def parse_args(argv):
    name = "fake-phase1b"
    log_path = None
    no_load = False
    slow = False
    i = 1
    while i < len(argv):
        arg = argv[i]
        if arg == "--name" and i + 1 < len(argv):
            name = argv[i + 1]
            i += 2
        elif arg == "--log" and i + 1 < len(argv):
            log_path = argv[i + 1]
            i += 2
        elif arg == "--no-load":
            no_load = True
            i += 1
        elif arg == "--slow":
            slow = True
            i += 1
        else:
            i += 1
    return name, log_path, no_load, slow

def extract_prompt_text(params):
    prompt = params.get("prompt")
    if isinstance(prompt, str):
        return prompt
    if isinstance(prompt, list):
        parts = []
        for item in prompt:
            if isinstance(item, dict):
                if isinstance(item.get("text"), str):
                    parts.append(item["text"])
                elif isinstance(item.get("content"), str):
                    parts.append(item["content"])
        return "\n".join(parts)
    return ""

def main():
    name, log_path, no_load, slow = parse_args(sys.argv)
    write_lock = threading.Lock()
    log_lock = threading.Lock()
    cancel_event = threading.Event()
    session_counter = [0]
    current_session = ["ext-sess-1"]

    def log_event(msg):
        if not log_path:
            return
        entry = {
            "agent": name,
            "pid": os.getpid(),
            "cwd": os.getcwd(),
            "msg": msg,
        }
        with log_lock:
            with open(log_path, "a", encoding="utf-8") as f:
                f.write(json.dumps(entry) + "\n")
                f.flush()

    def send(obj):
        line = json.dumps(obj) + "\n"
        with write_lock:
            sys.stdout.write(line)
            sys.stdout.flush()

    def send_chunk(sid, text):
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {
                        "type": "text",
                        "text": text,
                    },
                },
            },
        })

    def handle_prompt(req_id, params):
        sid = params.get("sessionId") or current_session[0]
        prompt_text = extract_prompt_text(params)
        if slow:
            cancelled = cancel_event.wait(timeout=30.0)
            if cancelled:
                send({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {"stopReason": "cancelled"},
                })
            else:
                send_chunk(sid, f"[{name}] slow-completed: {prompt_text}")
                send({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {"stopReason": "end_turn"},
                })
            return

        reply = f"[{name}] ok session={sid} prompt={prompt_text}"
        send_chunk(sid, reply)
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"stopReason": "end_turn"},
        })

    active_workers = []

    for raw in sys.stdin:
        raw = raw.strip()
        if not raw:
            continue
        try:
            msg = json.loads(raw)
        except json.JSONDecodeError:
            continue

        log_event(msg)
        method = msg.get("method")
        req_id = msg.get("id")
        params = msg.get("params") or {}

        if method == "initialize":
            if req_id is not None:
                send({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "protocolVersion": 1,
                        "agentCapabilities": {},
                    },
                })
        elif method == "session/new":
            session_counter[0] += 1
            sid = f"ext-sess-{os.getpid()}-{session_counter[0]}"
            current_session[0] = sid
            if req_id is not None:
                send({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {"sessionId": sid},
                })
        elif method == "session/load":
            if no_load:
                if req_id is not None:
                    send({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {
                            "code": -32601,
                            "message": "method not found",
                        },
                    })
            else:
                sid = params.get("sessionId") or current_session[0]
                current_session[0] = sid
                if req_id is not None:
                    send({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {},
                    })
        elif method == "session/cancel":
            cancel_event.set()
        elif method == "session/prompt":
            cancel_event.clear()
            if slow:
                t = threading.Thread(target=handle_prompt, args=(req_id, params), daemon=True)
                active_workers.append(t)
                t.start()
            else:
                handle_prompt(req_id, params)
        else:
            if req_id is not None:
                send({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {
                        "code": -32601,
                        "message": f"unsupported method: {method}",
                    },
                })

    for t in active_workers:
        t.join(timeout=2.0)

if __name__ == "__main__":
    main()
"#;

fn harness() -> &'static TestHarness {
    HARNESS.get_or_init(|| {
        let root = TempDir::new("xdg");
        let xdg_config = root.path().join("config");
        let pony_cfg_dir = xdg_config.join("pony-agent");
        fs::create_dir_all(&pony_cfg_dir).expect("create pony-agent config dir");

        let script_path = root.path().join("fake_acp_agent.py");
        fs::write(&script_path, FAKE_ACP_AGENT_PY).expect("write fake acp agent script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&script_path).expect("stat script").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script_path, perms).expect("chmod script");
        }

        let log_path = root.path().join("acp_calls.jsonl");
        let script_str = script_path.to_string_lossy().to_string();
        let log_str = log_path.to_string_lossy().to_string();

        let python_cmd = if std::env::consts::OS == "windows" {
            "python"
        } else {
            "python3"
        };
        let acp_config = json!([
            {
                "id": "fake-phase1b",
                "label": "Fake Phase 1B",
                "command": python_cmd,
                "args": [&script_str, "--name", "fake-phase1b", "--log", &log_str]
            },
            {
                "id": "fake-phase1b-noload",
                "label": "Fake Phase 1B No-Load",
                "command": python_cmd,
                "args": [&script_str, "--name", "fake-phase1b-noload", "--log", &log_str, "--no-load"]
            },
            {
                "id": "fake-phase1b-slow",
                "label": "Fake Phase 1B Slow",
                "command": python_cmd,
                "args": [&script_str, "--name", "fake-phase1b-slow", "--log", &log_str, "--slow"]
            }
        ]);

        let cfg_file = pony_cfg_dir.join("acp-agents.json");
        fs::write(
            &cfg_file,
            serde_json::to_string_pretty(&acp_config).expect("serialize acp-agents.json"),
        )
        .expect("write acp-agents.json");

        std::env::set_var("XDG_CONFIG_HOME", &xdg_config);

        TestHarness {
            _root: root,
            log_path,
        }
    })
}

static HARNESS_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_test_harness() -> std::sync::MutexGuard<'static, ()> {
    let guard = HARNESS_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let h = harness();
    let _ = fs::write(&h.log_path, "");
    guard
}

fn read_log_entries() -> Vec<Value> {
    let path = &harness().log_path;
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };
    content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

fn init_git_repo(prefix: &str) -> TempDir {
    let repo = TempDir::new(prefix);
    let run_git = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(repo.path())
            .status()
            .expect("run git");
        assert!(status.success(), "git {:?} failed", args);
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "phase1b-test@example.com"]);
    run_git(&["config", "user.name", "Phase1B Test"]);
    fs::write(repo.path().join("README.md"), "phase1b test repo\n").expect("write README");
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "initial commit"]);
    repo
}

fn canonical_str(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_string()
}

fn make_subagent_args(prompt: &str, external_agent: Option<String>) -> SubagentArgs {
    SubagentArgs {
        prompt: prompt.to_string(),
        description: "phase1b contract subagent".to_string(),
        run_in_background: Some(false),
        fork_from: None,
        resume_subagent_id: None,
        fork_context: None,
        provider_id: None,
        model_id: None,
        write_scopes: None,
        allowed_tools: None,
        use_worktree: None,
        timeout: None,
        timeout_ms: Some(15_000),
        model: None,
        tier: None,
        required_capabilities: None,
        reasoning_effort: None,
        preset: None,
        external_agent,
        name: None,
        role: None,
    }
}

fn make_spawn_teammate_args(
    name: &str,
    prompt: &str,
    external_agent: Option<String>,
    use_worktree: Option<bool>,
) -> SpawnTeammateArgs {
    SpawnTeammateArgs {
        name: name.to_string(),
        role: Some("worker".to_string()),
        description: "phase1b contract teammate".to_string(),
        prompt: prompt.to_string(),
        context: None,
        timeout: Some("30s".to_string()),
        provider_id: None,
        model_id: None,
        write_scopes: None,
        allowed_tools: None,
        use_worktree,
        model: None,
        tier: None,
        required_capabilities: None,
        reasoning_effort: None,
        preset: None,
        external_agent,
    }
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, desc: &str, mut predicate: F) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out after {:?} waiting for: {desc}", timeout);
}

fn extract_prompt_from_log_entry(entry: &Value) -> String {
    let prompt = &entry["msg"]["params"]["prompt"];
    if let Some(s) = prompt.as_str() {
        return s.to_string();
    }
    if let Some(arr) = prompt.as_array() {
        return arr
            .iter()
            .filter_map(|item| {
                item.get("text")
                    .and_then(|v| v.as_str())
                    .or_else(|| item.get("content").and_then(|v| v.as_str()))
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    String::new()
}

// ---------------------------------------------------------------------------
// 1. Tool Schema Contract
// ---------------------------------------------------------------------------

#[test]
fn contract_builtin_tool_schemas_expose_phase1b_fields() {
    let tools = builtin_tools();

    let find_props = |tool_name: &str| -> Value {
        let tool = tools
            .iter()
            .find(|t| t.name == tool_name)
            .unwrap_or_else(|| panic!("missing builtin tool: {tool_name}"));
        tool.input_schema["properties"].clone()
    };

    let acp_props = find_props("acp_delegate");
    assert_eq!(acp_props["resumeSessionId"]["type"].as_str(), Some("string"));
    assert_eq!(acp_props["useWorktree"]["type"].as_str(), Some("boolean"));
    assert_eq!(acp_props["additionalDirectories"]["type"].as_str(), Some("array"));
    assert_eq!(
        acp_props["additionalDirectories"]["items"]["type"].as_str(),
        Some("string")
    );

    let subagent_props = find_props("subagent");
    assert_eq!(subagent_props["external_agent"]["type"].as_str(), Some("string"));

    let spawn_props = find_props("spawn_teammate");
    assert_eq!(spawn_props["external_agent"]["type"].as_str(), Some("string"));
}

// ---------------------------------------------------------------------------
// 2. `acp_delegate` Tool Extensions
// ---------------------------------------------------------------------------

#[test]
fn contract_acp_delegate_worktree_additional_dirs_resume_and_validation() {
    let _guard = lock_test_harness();
    let repo = init_git_repo("acp_delegate_repo");
    let extra = TempDir::new("acp_delegate_extra");
    let router = ToolRouter::with_workspace_root(repo.path().to_path_buf());
    let ctx = ToolExecutionContext {
        workspace_root: Some(repo.path().to_path_buf()),
        session_id: Some("sess-phase1b-delegate".to_string()),
        ..Default::default()
    };

    // 2a. Fail-fast validation: blank resumeSessionId
    let invalid_call = ToolCall {
        call_id: Some("call-invalid-resume".to_string()),
        name: "acp_delegate".to_string(),
        arguments: json!({
            "agent": "fake-phase1b",
            "prompt": "should fail fast",
            "resumeSessionId": "   "
        }),
        plan: None,
    };
    let invalid_res = router.execute_with_context(&invalid_call, &ctx);
    assert_eq!(invalid_res.status, "error", "blank resumeSessionId must error");
    let invalid_json: Value =
        serde_json::from_str(&invalid_res.output).expect("error output json");
    assert_eq!(
        invalid_json["error"]["code"].as_str(),
        Some("invalid_arguments"),
        "blank resumeSessionId must return invalid_arguments, got: {invalid_json}"
    );

    // 2b. useWorktree: true + additionalDirectories: [extra_dir]
    let marker_new = format!("delegate-wt-{}", TEMP_SEQ.fetch_add(1, Ordering::Relaxed));
    let log_before = read_log_entries().len();
    let wt_call = ToolCall {
        call_id: Some("call-delegate-wt".to_string()),
        name: "acp_delegate".to_string(),
        arguments: json!({
            "agent": "fake-phase1b",
            "prompt": marker_new,
            "useWorktree": true,
            "additionalDirectories": [extra.path().to_string_lossy().to_string()]
        }),
        plan: None,
    };
    let wt_res = router.execute_with_context(&wt_call, &ctx);
    assert_eq!(
        wt_res.status, "ok",
        "acp_delegate with worktree & additionalDirectories should succeed, got: {}",
        wt_res.output
    );

    let data: Value = serde_json::from_str(&wt_res.output).expect("ok output json");
    let ext_sid = data["externalSessionId"]
        .as_str()
        .expect("output.externalSessionId must be string");
    assert!(!ext_sid.trim().is_empty(), "externalSessionId must be non-empty");
    assert_eq!(
        data["sessionId"].as_str(),
        Some(ext_sid),
        "externalSessionId must match sessionId"
    );

    let wt_path_str = data["worktreePath"]
        .as_str()
        .expect("output.worktreePath must be present when useWorktree=true");
    let wt_path = Path::new(wt_path_str);
    assert!(wt_path.is_dir(), "worktreePath must point to an existing directory");
    assert_ne!(
        canonical_str(wt_path),
        canonical_str(repo.path()),
        "worktreePath must differ from primary workspace_root"
    );

    let entries = read_log_entries();
    let new_entries = &entries[log_before..];
    let session_new = new_entries
        .iter()
        .find(|e| e["agent"] == "fake-phase1b" && e["msg"]["method"] == "session/new")
        .expect("fake-phase1b must receive session/new");

    let cwd_seen = session_new["cwd"].as_str().unwrap_or("");
    assert_eq!(
        canonical_str(Path::new(cwd_seen)),
        canonical_str(wt_path),
        "external ACP agent must run inside the created worktree"
    );

    let extra_canon = canonical_str(extra.path());
    let add_dirs = session_new["msg"]["params"]["additionalDirectories"]
        .as_array()
        .expect("session/new params.additionalDirectories must be array");
    let saw_extra = add_dirs.iter().any(|v| {
        v.as_str()
            .map(|s| canonical_str(Path::new(s)) == extra_canon)
            .unwrap_or(false)
    });
    assert!(
        saw_extra,
        "session/new params.additionalDirectories must contain canonicalized extra dir ({extra_canon}), got: {add_dirs:?}"
    );

    // 2c. resumeSessionId: "<prev_id>"
    let prev_id = "prev-contract-sess-42";
    let marker_resume = format!("delegate-resume-{}", TEMP_SEQ.fetch_add(1, Ordering::Relaxed));
    let log_before_resume = read_log_entries().len();
    let resume_call = ToolCall {
        call_id: Some("call-delegate-resume".to_string()),
        name: "acp_delegate".to_string(),
        arguments: json!({
            "agent": "fake-phase1b",
            "prompt": marker_resume,
            "resumeSessionId": prev_id
        }),
        plan: None,
    };
    let resume_res = router.execute_with_context(&resume_call, &ctx);
    assert_eq!(
        resume_res.status, "ok",
        "acp_delegate with resumeSessionId should succeed, got: {}",
        resume_res.output
    );
    let resume_data: Value = serde_json::from_str(&resume_res.output).expect("resume output json");
    assert_eq!(
        resume_data["externalSessionId"].as_str(),
        Some(prev_id),
        "returned externalSessionId must equal requested resumeSessionId"
    );
    assert_eq!(
        resume_data["sessionId"].as_str(),
        Some(prev_id),
        "returned sessionId must match externalSessionId"
    );

    let entries_after = read_log_entries();
    let resume_entries = &entries_after[log_before_resume..];
    let saw_load = resume_entries.iter().any(|e| {
        e["agent"] == "fake-phase1b"
            && e["msg"]["method"] == "session/load"
            && e["msg"]["params"]["sessionId"].as_str() == Some(prev_id)
    });
    assert!(
        saw_load,
        "fake-phase1b must receive session/load with params.sessionId == {prev_id}"
    );
}

// ---------------------------------------------------------------------------
// 3. `SubagentArgs.external_agent` Contract
// ---------------------------------------------------------------------------

#[test]
fn contract_subagent_external_agent_mutual_exclusion_and_sync_routing() {
    let _guard = lock_test_harness();
    let ws = TempDir::new("subagent_ext");

    let conflict_cases: [(&str, fn(&mut SubagentArgs)); 4] = [
        ("provider_id", |a| a.provider_id = Some("openai".into())),
        ("model_id", |a| a.model_id = Some("gpt-5".into())),
        ("model", |a| a.model = Some("gpt-5".into())),
        ("tier", |a| a.tier = Some("workhorse".into())),
    ];

    for (label, mutate) in conflict_cases {
        let mut args = make_subagent_args("should conflict", Some("fake-phase1b".into()));
        mutate(&mut args);
        let err = subagent_in_workspace_with_cancellation(
            args,
            Some(ws.path()),
            None,
            None,
            None,
            None,
        )
        .expect_err(&format!("external_agent + {label} must fail"));
        assert!(
            err.contains("invalid_arguments") || err.contains("external_agent"),
            "error for {label} should mention invalid_arguments or external_agent, got: {err}"
        );
    }

    // Normal sync routing without HostTurnEngine
    let registry = Arc::new(TeamRegistry::new());
    with_team_registry(registry, || {
        let args = make_subagent_args("hello external subagent", Some("fake-phase1b".into()));
        let res = subagent_in_workspace_with_cancellation(
            args,
            Some(ws.path()),
            None,
            None,
            None,
            None,
        )
        .expect("external subagent should succeed without HostTurnEngine");
        assert_eq!(res.status, "completed");
        assert_eq!(res.resolved_model.as_deref(), Some("acp:fake-phase1b"));
        let output = res.output.unwrap_or_default();
        assert!(
            output.contains("[fake-phase1b] ok") && output.contains("hello external subagent"),
            "unexpected subagent output: {output}"
        );
    });
}

// ---------------------------------------------------------------------------
// 4. `SpawnTeammateArgs.external_agent` & Host-Driven Agent Teams Lifecycle
// ---------------------------------------------------------------------------

#[test]
fn contract_spawn_teammate_external_agent_mutual_exclusion() {
    let _ = harness();
    let ws = TempDir::new("teammate_mutex");

    let registry = Arc::new(TeamRegistry::new());
    with_team_registry(registry, || {
        let mut args = make_spawn_teammate_args(
            "conflict-worker",
            "should fail",
            Some("fake-phase1b".into()),
            None,
        );
        args.provider_id = Some("openai".into());
        let err = spawn_teammate_in_workspace(args, Some(ws.path()))
            .expect_err("external_agent + provider_id must fail");
        assert!(
            err.contains("invalid_arguments") || err.contains("external_agent"),
            "unexpected error: {err}"
        );

        let roster = list_agents().expect("list_agents");
        assert!(
            !roster.agents.iter().any(|m| m.target == "conflict-worker"),
            "conflicting teammate must not be registered in roster"
        );
    });
}

#[test]
fn contract_external_teammate_turn1_turn2_resume_and_worktree_reuse() {
    let _guard = lock_test_harness();
    let repo = init_git_repo("ext_teammate_repo");
    let registry = Arc::new(TeamRegistry::new());

    with_team_registry(registry, || {
        let log_before = read_log_entries().len();

        // Turn 1: spawn external teammate with use_worktree = true
        let args = make_spawn_teammate_args(
            "alex",
            "turn1-payload-alpha",
            Some("fake-phase1b".into()),
            Some(true),
        );
        let spawned =
            spawn_teammate_in_workspace(args, Some(repo.path())).expect("spawn external teammate");
        assert_eq!(spawned.member.target, "alex");

        // Wait for Turn 1 completion (status == Inactive & Lead inbox receives reply)
        let mut turn1_reply = String::new();
        wait_until(Duration::from_secs(15), "turn 1 completion", || {
            let drained = drain_inbox(ReadInboxArgs {
                target: "lead".to_string(),
            })
            .expect("drain lead inbox");
            for m in drained.messages {
                if m.content.contains("turn1-payload-alpha") {
                    turn1_reply = m.content;
                }
            }
            if turn1_reply.is_empty() {
                return false;
            }
            list_agents()
                .ok()
                .and_then(|r| r.agents.into_iter().find(|m| m.target == "alex"))
                .is_some_and(|m| m.status == TeammateStatus::Inactive && !m.is_driving)
        });
        assert!(
            turn1_reply.contains("[fake-phase1b] ok"),
            "Lead inbox must receive external teammate turn 1 reply, got: {turn1_reply}"
        );

        let repo_prefix = canonical_str(repo.path());
        let entries_after_t1 = read_log_entries();
        let t1_new = entries_after_t1[log_before..]
            .iter()
            .find(|e| {
                e["agent"] == "fake-phase1b"
                    && e["msg"]["method"] == "session/new"
                    && canonical_str(Path::new(e["cwd"].as_str().unwrap_or("")))
                        .starts_with(&repo_prefix)
            })
            .expect("turn 1 must invoke session/new");
        let t1_cwd = canonical_str(Path::new(t1_new["cwd"].as_str().unwrap_or("")));
        assert_ne!(
            t1_cwd,
            repo_prefix,
            "teammate with use_worktree=true must run in isolated worktree"
        );

        // Turn 2: send_message to same teammate -> must attempt session/load & reuse worktree
        let log_before_t2 = entries_after_t1.len();
        send_message_in_workspace(
            SendMessageArgs {
                target: "alex".to_string(),
                message: "turn2-payload-beta".to_string(),
                mode: None,
            },
            Some(repo.path()),
        )
        .expect("send turn 2 message");

        let mut turn2_reply = String::new();
        wait_until(Duration::from_secs(15), "turn 2 completion", || {
            let drained = drain_inbox(ReadInboxArgs {
                target: "lead".to_string(),
            })
            .expect("drain lead inbox");
            for m in drained.messages {
                if m.content.contains("turn2-payload-beta") {
                    turn2_reply = m.content;
                }
            }
            if turn2_reply.is_empty() {
                return false;
            }
            list_agents()
                .ok()
                .and_then(|r| r.agents.into_iter().find(|m| m.target == "alex"))
                .is_some_and(|m| m.status == TeammateStatus::Inactive && !m.is_driving)
        });

        let entries_after_t2 = read_log_entries();
        let t2_slice = &entries_after_t2[log_before_t2..];
        let t2_load = t2_slice
            .iter()
            .find(|e| {
                e["agent"] == "fake-phase1b"
                    && e["msg"]["method"] == "session/load"
                    && canonical_str(Path::new(e["cwd"].as_str().unwrap_or("")))
                        .starts_with(&repo_prefix)
            })
            .expect("turn 2 must invoke session/load to resume external session");
        let t2_cwd = canonical_str(Path::new(t2_load["cwd"].as_str().unwrap_or("")));
        assert_eq!(
            t2_cwd, t1_cwd,
            "turn 2 must reuse the exact same worktree directory"
        );
    });
}

#[test]
fn contract_external_teammate_load_unsupported_falls_back_cleanly() {
    let _guard = lock_test_harness();
    let ws = TempDir::new("ext_teammate_noload");
    let registry = Arc::new(TeamRegistry::new());

    with_team_registry(registry, || {
        let args = make_spawn_teammate_args(
            "sam",
            "noload-turn1-secret",
            Some("fake-phase1b-noload".into()),
            Some(false),
        );
        spawn_teammate_in_workspace(args, Some(ws.path())).expect("spawn noload teammate");

        wait_until(Duration::from_secs(15), "noload turn 1 completion", || {
            let drained = drain_inbox(ReadInboxArgs {
                target: "lead".to_string(),
            })
            .expect("drain lead");
            let got = drained
                .messages
                .iter()
                .any(|m| m.content.contains("noload-turn1-secret"));
            got && list_agents()
                .ok()
                .and_then(|r| r.agents.into_iter().find(|m| m.target == "sam"))
                .is_some_and(|m| m.status == TeammateStatus::Inactive && !m.is_driving)
        });

        let log_before_t2 = read_log_entries().len();
        send_message_in_workspace(
            SendMessageArgs {
                target: "sam".to_string(),
                message: "noload-turn2-followup".to_string(),
                mode: None,
            },
            Some(ws.path()),
        )
        .expect("send turn 2");

        let mut t2_reply = String::new();
        wait_until(Duration::from_secs(15), "noload turn 2 fallback completion", || {
            let drained = drain_inbox(ReadInboxArgs {
                target: "lead".to_string(),
            })
            .expect("drain lead");
            for m in drained.messages {
                if m.content.contains("noload-turn2-followup") {
                    t2_reply = m.content;
                }
            }
            !t2_reply.is_empty()
                && list_agents()
                    .ok()
                    .and_then(|r| r.agents.into_iter().find(|m| m.target == "sam"))
                    .is_some_and(|m| m.status == TeammateStatus::Inactive && !m.is_driving)
        });

        let entries = read_log_entries();
        let t2_prompts: Vec<String> = entries[log_before_t2..]
            .iter()
            .filter(|e| e["agent"] == "fake-phase1b-noload" && e["msg"]["method"] == "session/prompt")
            .map(extract_prompt_from_log_entry)
            .collect();
        assert!(
            t2_prompts.iter().any(|p| p.contains("noload-turn2-followup")),
            "turn 2 fallback must still send prompt after -32601 load error, got: {t2_prompts:?}"
        );
    });
}

#[test]
fn contract_external_teammate_interrupt_cancels_in_flight_turn() {
    let _guard = lock_test_harness();
    let ws = TempDir::new("ext_teammate_slow");
    let registry = Arc::new(TeamRegistry::new());

    with_team_registry(registry, || {
        let log_before = read_log_entries().len();
        let args = make_spawn_teammate_args(
            "slowbot",
            "please wait forever",
            Some("fake-phase1b-slow".into()),
            Some(false),
        );
        spawn_teammate_in_workspace(args, Some(ws.path())).expect("spawn slow teammate");

        // Wait until fake-phase1b-slow actually receives session/prompt
        wait_until(Duration::from_secs(10), "slow agent prompt in flight", || {
            read_log_entries()[log_before..]
                .iter()
                .any(|e| e["agent"] == "fake-phase1b-slow" && e["msg"]["method"] == "session/prompt")
        });

        let start = Instant::now();
        let res = interrupt_agent(InterruptAgentArgs {
            target: "slowbot".to_string(),
            reason: None,
        })
        .expect("interrupt_agent");
        assert!(res.success, "interrupt_agent must report success");

        wait_until(Duration::from_secs(10), "slow teammate interrupted", || {
            list_agents()
                .ok()
                .and_then(|r| r.agents.into_iter().find(|m| m.target == "slowbot"))
                .is_some_and(|m| m.status == TeammateStatus::Interrupted && !m.is_driving)
        });

        assert!(
            start.elapsed() < Duration::from_secs(10),
            "interrupt must cancel external agent promptly without waiting 30s"
        );
    });
}
