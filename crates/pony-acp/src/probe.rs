use std::env;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::AcpAgentSpec;
use crate::process_tree::ProcessTree;
#[cfg(unix)]
use crate::transport::kill_process_group;
use crate::transport::reap_child_and_tree;
use pony_tools::plugin_host::capability::apply_child_env;

/// `--version` 探测的默认超时预算。
pub const PROBE_VERSION_TIMEOUT: Duration = Duration::from_millis(1500);

const PROBE_POLL_INTERVAL: Duration = Duration::from_millis(20);
const MAX_VERSION_READ_BYTES: u64 = 4096;
const MAX_VERSION_LINE_BYTES: usize = 128;
const REASON_COMMAND_NOT_FOUND: &str = "command_not_found";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpAgentProbeResult {
    pub id: String,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// 探测单个 ACP agent 命令是否可执行，并在预算内尝试读取 `--version`。
pub fn probe_agent(spec: &AcpAgentSpec) -> AcpAgentProbeResult {
    let command = spec.command.trim();
    if command.is_empty() {
        return not_found_result(&spec.id);
    }

    let Some(resolved) = resolve_executable(command) else {
        return not_found_result(&spec.id);
    };

    let version = probe_version(&resolved, PROBE_VERSION_TIMEOUT);
    AcpAgentProbeResult {
        id: spec.id.clone(),
        available: true,
        resolved_path: Some(resolved.to_string_lossy().into_owned()),
        version,
        reason: None,
    }
}

/// 按输入顺序探测全部 ACP agent。
pub fn probe_all_agents(specs: &[AcpAgentSpec]) -> Vec<AcpAgentProbeResult> {
    specs.iter().map(probe_agent).collect()
}

fn not_found_result(id: &str) -> AcpAgentProbeResult {
    AcpAgentProbeResult {
        id: id.to_string(),
        available: false,
        resolved_path: None,
        version: None,
        reason: Some(REASON_COMMAND_NOT_FOUND.to_string()),
    }
}

fn resolve_executable(command: &str) -> Option<PathBuf> {
    let path = Path::new(command);
    if path.is_absolute() || path.components().count() > 1 {
        return is_executable_file(path).then(|| path.to_path_buf());
    }

    let path_var = env::var_os("PATH")?;
    #[cfg(windows)]
    let extensions = windows_pathext();

    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(command);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }

        #[cfg(windows)]
        if candidate.extension().is_none() {
            for ext in &extensions {
                let with_ext = dir.join(format!("{command}{ext}"));
                if is_executable_file(&with_ext) {
                    return Some(with_ext);
                }
            }
        }
    }

    None
}

#[cfg(windows)]
fn windows_pathext() -> Vec<String> {
    let raw = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
    raw.split(';')
        .map(str::trim)
        .filter(|ext| !ext.is_empty())
        .map(|ext| {
            if ext.starts_with('.') {
                ext.to_string()
            } else {
                format!(".{ext}")
            }
        })
        .collect()
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }

    #[cfg(not(unix))]
    {
        true
    }
}

fn probe_version(executable: &Path, timeout: Duration) -> Option<String> {
    let mut command = Command::new(executable);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // 复用统一子进程 env 白名单，防止 `--version` 探测泄露宿主 API key / SSH_AUTH_SOCK 等敏感环境变量。
    apply_child_env(&mut command, &[]);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_SUSPENDED: u32 = 0x0000_0004;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
    }

    let mut child = command.spawn().ok()?;
    let Ok(mut tree) = ProcessTree::contain(&child) else {
        #[cfg(unix)]
        kill_process_group(child.id());
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };

    // 管道在子进程退出前就由独立线程消费，避免孙进程继承写端导致主线程在 read_to_end 上无限阻塞。
    let stdout_rx = child.stdout.take().map(spawn_bounded_reader);
    let stderr_rx = child.stderr.take().map(spawn_bounded_reader);

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    reap_child_and_tree(child, tree);
                    return None;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                thread::sleep(remaining.min(PROBE_POLL_INTERVAL));
            }
            Err(_) => {
                reap_child_and_tree(child, tree);
                return None;
            }
        }
    };

    // 直接子进程退出后同样收口整棵进程树，防止后台孙进程（如 `sh -c '(sleep 30)& exit 0'`）残留或占住管道写端。
    #[cfg(unix)]
    kill_process_group(child.id());
    tree.terminate();
    tree.close();

    let stdout = stdout_rx
        .and_then(|rx| recv_before_deadline(&rx, deadline))
        .unwrap_or_default();
    let stderr = stderr_rx
        .and_then(|rx| recv_before_deadline(&rx, deadline))
        .unwrap_or_default();

    let version = first_non_empty_line(&stdout).or_else(|| first_non_empty_line(&stderr));
    if status.success() || version.is_some() {
        version
    } else {
        None
    }
}

fn spawn_bounded_reader<R: Read + Send + 'static>(stream: R) -> mpsc::Receiver<Option<String>> {
    let (tx, rx) = mpsc::channel();
    let _ = thread::Builder::new()
        .name("pony-acp-probe-pipe".to_string())
        .spawn(move || {
            let _ = tx.send(read_bounded_utf8(stream));
        });
    rx
}

fn recv_before_deadline(rx: &mpsc::Receiver<Option<String>>, deadline: Instant) -> Option<String> {
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .min(Duration::from_millis(250));
    rx.recv_timeout(remaining).ok().flatten()
}

fn read_bounded_utf8(stream: impl Read) -> Option<String> {
    let mut buffer = Vec::new();
    stream
        .take(MAX_VERSION_READ_BYTES)
        .read_to_end(&mut buffer)
        .ok()?;
    Some(String::from_utf8_lossy(&buffer).into_owned())
}

fn first_non_empty_line(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    Some(truncate_utf8(line, MAX_VERSION_LINE_BYTES).to_string())
}

fn truncate_utf8(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }

    let mut end = 0;
    for (idx, ch) in value.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    &value[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AcpCapabilitiesHint;

    fn test_spec(id: &str, command: &str) -> AcpAgentSpec {
        AcpAgentSpec {
            id: id.to_string(),
            label: id.to_string(),
            command: command.to_string(),
            args: Vec::new(),
            env: Vec::new(),
            default_cwd: None,
            capabilities_hint: AcpCapabilitiesHint::default(),
            mcp_servers: None,
            inherit_proxy_env: true,
            protocol: None,
        }
    }

    #[test]
    fn probe_agent_blank_command_is_not_found() {
        let result = probe_agent(&test_spec("blank", "   "));
        assert!(!result.available);
        assert_eq!(result.resolved_path, None);
        assert_eq!(result.version, None);
        assert_eq!(result.reason.as_deref(), Some(REASON_COMMAND_NOT_FOUND));
    }

    #[test]
    fn probe_agent_missing_command_is_not_found() {
        let result = probe_agent(&test_spec(
            "missing",
            "definitely-not-a-real-pony-acp-binary-9f8e7d",
        ));
        assert!(!result.available);
        assert_eq!(result.resolved_path, None);
        assert_eq!(result.version, None);
        assert_eq!(result.reason.as_deref(), Some(REASON_COMMAND_NOT_FOUND));
    }

    #[test]
    fn probe_all_agents_preserves_order() {
        let specs = vec![
            test_spec("first", ""),
            test_spec("second", "definitely-not-a-real-pony-acp-binary-1a2b3c"),
        ];
        let results = probe_all_agents(&specs);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].id, "first");
        assert_eq!(results[1].id, "second");
        assert!(!results[0].available);
        assert!(!results[1].available);
    }

    #[test]
    fn first_non_empty_line_trims_and_truncates_utf8() {
        assert_eq!(
            first_non_empty_line("\n  \n  tool 1.2.3  \nsecond\n"),
            Some("tool 1.2.3".to_string())
        );

        let long = "版".repeat(100);
        let truncated = first_non_empty_line(&long).expect("non-empty line");
        assert!(truncated.len() <= MAX_VERSION_LINE_BYTES);
        assert!(truncated.is_char_boundary(truncated.len()));
    }

    #[cfg(unix)]
    #[test]
    fn probe_agent_reaps_grandchild_holding_pipe_within_budget() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "pony_acp_probe_grandchild_{}_{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let pid_file = dir.join("grandchild.pid");
        let script = dir.join("leaky_probe.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n( sleep 30 ) &\necho $! > \"{}\"\necho \"leaky-tool 1.0.0\"\nexit 0\n",
                pid_file.display()
            ),
        )
        .expect("write wrapper script");
        let mut perms = std::fs::metadata(&script)
            .expect("stat script")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).expect("chmod script");

        let started = Instant::now();
        let report = probe_agent(&test_spec("leaky", &script.to_string_lossy()));
        let elapsed = started.elapsed();

        assert!(
            elapsed <= Duration::from_millis(1500),
            "probe_agent must finish within budget even when grandchild inherits pipe, took {elapsed:?}"
        );
        assert!(report.available);

        if let Ok(pid_raw) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = pid_raw.trim().parse::<i32>() {
                thread::sleep(Duration::from_millis(50));
                // SAFETY: kill(pid, 0) 仅探测进程是否存在，不发送实际信号。
                let alive = unsafe { libc::kill(pid, 0) } == 0;
                assert!(
                    !alive,
                    "grandchild process {pid} must be reaped after probe completes"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
