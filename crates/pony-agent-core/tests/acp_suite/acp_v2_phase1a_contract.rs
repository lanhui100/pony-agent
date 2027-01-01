use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pony_agent_core::acp::client::PermissionHandler;
use pony_agent_core::acp::config::{builtin_agent_specs, AcpAgentSpec, BUILTIN_AGENTS};
use pony_agent_core::acp::host::{
    probe_agents, run_delegation_with_permission, DelegateRequest, DiscardingSink,
    ACP_DELEGATE_INVALID_ID,
};
use pony_agent_core::acp::probe::{probe_agent, probe_all_agents};
use pony_agent_core::acp::protocol::{
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
};
use pony_agent_core::acp::transport::classify_jsonrpc_error;
use serde_json::{json, Value};

#[cfg(unix)]
struct TempScript {
    path: PathBuf,
}

#[cfg(unix)]
impl TempScript {
    fn new(name: &str, body: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "pony-acp-p1a-{}-{}-{}.sh",
            name,
            std::process::id(),
            nanos
        ));

        fs::write(&path, body).expect("write temp script");
        let mut perms = fs::metadata(&path).expect("stat temp script").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).expect("chmod temp script");

        Self { path }
    }

    fn command(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }
}

#[cfg(unix)]
impl Drop for TempScript {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn make_spec(id: &str, command: &str, args: &[&str]) -> AcpAgentSpec {
    serde_json::from_value(json!({
        "id": id,
        "label": id,
        "command": command,
        "args": args,
    }))
    .expect("construct AcpAgentSpec via JSON")
}

#[derive(Debug)]
struct StubPermissionHandler;

impl PermissionHandler for StubPermissionHandler {
    fn decide(&self, _request: &RequestPermissionRequest) -> RequestPermissionResponse {
        RequestPermissionResponse {
            outcome: RequestPermissionOutcome::Cancelled,
        }
    }
}

#[test]
fn p1a_01_builtin_agents_expanded_and_opencode_env() {
    let expected: &[(&str, &str, &[&str])] = &[
        ("opencode", "opencode", &["acp"]),
        ("antigravity", "agy", &["acp"]),
        ("gemini", "gemini", &["--acp"]),
        ("cursor", "cursor-agent", &["acp"]),
        ("deepseek-harness", "dsh", &["--profile", "acp"]),
        (
            "claude-acp",
            "npx",
            &["-y", "@agentclientprotocol/claude-agent-acp"],
        ),
        (
            "codex-acp",
            "npx",
            &["-y", "@agentclientprotocol/codex-acp"],
        ),
    ];

    assert_eq!(BUILTIN_AGENTS.len(), 7, "BUILTIN_AGENTS must have 7 entries");

    let specs = builtin_agent_specs();
    assert_eq!(specs.len(), 7, "builtin_agent_specs() must have 7 entries");

    for (expected_id, expected_cmd, expected_args) in expected {
        let spec = specs
            .iter()
            .find(|s| s.id == *expected_id)
            .unwrap_or_else(|| panic!("missing builtin agent spec: {expected_id}"));
        assert_eq!(
            spec.command, *expected_cmd,
            "unexpected command for {expected_id}"
        );
        let actual_args: Vec<&str> = spec.args.iter().map(|a| a.as_str()).collect();
        assert_eq!(
            actual_args.as_slice(),
            *expected_args,
            "unexpected args for {expected_id}"
        );
        assert_eq!(
            spec.protocol, None,
            "builtin agent spec {expected_id} must have protocol == None"
        );
    }

    let opencode = specs
        .iter()
        .find(|s| s.id == "opencode")
        .expect("opencode spec must exist");
    let has_env = opencode
        .env
        .iter()
        .any(|e| e.name == "OPENCODE_ENABLE_QUESTION_TOOL" && e.value == "false");
    assert!(
        has_env,
        "opencode env must contain OPENCODE_ENABLE_QUESTION_TOOL=false, got: {:?}",
        opencode.env
    );
}

#[test]
fn p1a_02_spec_protocol_field_is_additive_and_backward_compatible() {
    let legacy_json = json!({
        "id": "legacy-agent",
        "label": "legacy-agent",
        "command": "legacy-bin",
        "args": ["acp"]
    });
    let legacy_spec: AcpAgentSpec =
        serde_json::from_value(legacy_json).expect("legacy JSON without protocol must deserialize");
    assert_eq!(legacy_spec.protocol, None);

    let serialized_legacy: Value =
        serde_json::to_value(&legacy_spec).expect("serialize legacy spec");
    assert!(
        serialized_legacy.get("protocol").is_none(),
        "protocol: None must be omitted when serialized (skip_serializing_if)"
    );

    let acp_json = json!({
        "id": "acp-agent",
        "label": "acp-agent",
        "command": "acp-bin",
        "args": ["--acp"],
        "protocol": "acp"
    });
    let acp_spec: AcpAgentSpec =
        serde_json::from_value(acp_json).expect("JSON with protocol=acp must deserialize");
    assert_eq!(acp_spec.protocol.as_deref(), Some("acp"));

    let roundtrip: Value = serde_json::to_value(&acp_spec).expect("serialize acp spec");
    assert_eq!(
        roundtrip.get("protocol").and_then(Value::as_str),
        Some("acp")
    );
}

#[test]
fn p1a_03_probe_agent_missing_command_is_unavailable() {
    let spec = make_spec(
        "missing-test",
        "pony-definitely-nonexistent-acp-bin-99999",
        &["acp"],
    );
    let report = probe_agent(&spec);

    assert!(!report.available);
    assert!(report.resolved_path.is_none());
    assert!(report.version.is_none());
    assert_eq!(report.reason.as_deref(), Some("command_not_found"));
}

#[cfg(unix)]
#[test]
fn p1a_04_probe_agent_real_executable_captures_path_and_version() {
    let script = TempScript::new("version", "#!/bin/sh\necho \"fake-agent 1.2.3\"\n");
    let spec = make_spec("fake-ok", &script.command(), &["acp"]);

    let report = probe_agent(&spec);

    assert!(report.available);
    assert!(report.resolved_path.is_some());
    assert_eq!(report.version.as_deref(), Some("fake-agent 1.2.3"));
    assert!(report.reason.is_none());
}

#[cfg(unix)]
#[test]
fn p1a_05_probe_agent_version_timeout_keeps_available_without_hanging() {
    let script = TempScript::new("timeout", "#!/bin/sh\nsleep 5\n");
    let spec = make_spec("fake-slow", &script.command(), &["acp"]);

    let start = Instant::now();
    let report = probe_agent(&spec);
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_millis(3500),
        "probe_agent hung past timeout budget: {elapsed:?}"
    );
    assert!(report.available);
    assert!(report.version.is_none());
}

#[test]
fn p1a_06_classify_jsonrpc_error_rate_limit_and_quota() {
    let retry_camel = json!({"retryAfterMs": 45000});
    let err_rate_limit =
        classify_jsonrpc_error(Some(-32029), "Too many requests", Some(&retry_camel));
    assert_eq!(err_rate_limit.code(), "acp_rate_limited");
    assert_eq!(err_rate_limit.retry_after_ms(), Some(45000));

    let retry_snake = json!({"retry_after_ms": 120000});
    let err_quota =
        classify_jsonrpc_error(Some(-32005), "Monthly quota exceeded", Some(&retry_snake));
    assert_eq!(err_quota.code(), "acp_quota_exceeded");
    assert_eq!(err_quota.retry_after_ms(), Some(120000));

    let err_method = classify_jsonrpc_error(Some(-32601), "Method not found", None);
    assert_eq!(err_method.code(), "acp_method_not_supported");

    let err_auth = classify_jsonrpc_error(Some(-32000), "Login required", None);
    assert_eq!(err_auth.code(), "acp_auth_required");

    let err_random = classify_jsonrpc_error(Some(-32099), "Random failure", None);
    assert_eq!(err_random.code(), "acp_agent_error");
    assert_eq!(err_random.retry_after_ms(), None);
}

#[test]
fn p1a_07_host_probe_agents_returns_all_configured_entries() {
    let expected_specs = builtin_agent_specs();
    let expected_ids: Vec<&str> = expected_specs.iter().map(|s| s.id.as_str()).collect();

    let reports = probe_all_agents(&expected_specs);
    assert_eq!(
        reports.len(),
        expected_specs.len(),
        "probe_all_agents() count must match builtin_agent_specs().len()"
    );

    let actual_ids: Vec<&str> = reports.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(
        actual_ids, expected_ids,
        "probe_all_agents() ids must match builtin_agent_specs() 1-to-1"
    );

    let live_reports = probe_agents().expect("probe_agents must succeed");
    assert!(
        !live_reports.is_empty(),
        "probe_agents() must return at least one entry"
    );
}

#[test]
fn p1a_08_host_run_delegation_with_permission_accepts_custom_handler() {
    let handler: Arc<dyn PermissionHandler> = Arc::new(StubPermissionHandler);
    let request = DelegateRequest {
        delegation_id: String::new(),
        ..Default::default()
    };
    let sink = DiscardingSink;

    let result = run_delegation_with_permission(request, &sink, Some(handler));
    assert_eq!(result.status, "error");
    assert!(
        result.output.contains(ACP_DELEGATE_INVALID_ID),
        "expected output to contain {ACP_DELEGATE_INVALID_ID}, got: {}",
        result.output
    );
}

#[test]
fn p1a_09_rate_limit_429_with_limit_reached_text_not_misclassified_as_quota() {
    let data = serde_json::json!({ "retryAfterMs": 2000 });
    let err = classify_jsonrpc_error(
        Some(429),
        "Rate limit reached for requests. Limit: 500, Used: 500",
        Some(&data),
    );
    assert_eq!(err.code(), "acp_rate_limited");
    assert_eq!(err.retry_after_ms(), Some(2000));
    assert!(
        matches!(
            err,
            pony_acp::transport::AcpTransportError::RateLimited {
                retry_after_ms: Some(2000),
                ..
            }
        ),
        "expected RateLimited with retry_after_ms=Some(2000), got: {err:?}"
    );

    let quota_err = classify_jsonrpc_error(
        Some(-32001),
        "You exceeded your current quota, please check your billing details",
        None,
    );
    assert_eq!(quota_err.code(), "acp_quota_exceeded");
    assert!(matches!(
        quota_err,
        pony_acp::transport::AcpTransportError::QuotaExceeded { .. }
    ));
}
