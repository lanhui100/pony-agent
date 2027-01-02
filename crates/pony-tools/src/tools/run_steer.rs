//! 运行中轮内插队（mid-turn steer）触发的 `run_command` 立即转后台作业逻辑。
//! 从 `run.rs` 拆出以保持 `run_command` 函数行数符合门禁基线。

use crate::jobs::{register_promoted_with_description, PromotedJobSpec};
use crate::process::ProcessManager;
use crate::tools::exec::{aborted_result, json_string, ToolResult};
use crate::tools::TOOL_WORKSPACE_RUN_COMMAND;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(super) struct SteerPromoteInput<'a> {
    pub process_manager: &'a ProcessManager,
    pub display_cwd: String,
    pub cwd: &'a Path,
    pub command: &'a str,
    pub timeout_ms: u64,
    pub session_id: &'a str,
    pub handle: &'a str,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub cancellation: Option<Arc<pony_protocol::budget::CancellationToken>>,
    pub owner: Option<String>,
    pub batch_script_path: Option<PathBuf>,
    pub job_description: Option<String>,
    pub duration_ms: u64,
}

pub(super) fn promote_run_by_steer(input: SteerPromoteInput<'_>) -> ToolResult {
    let SteerPromoteInput {
        process_manager,
        display_cwd,
        cwd,
        command,
        timeout_ms,
        session_id,
        handle,
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
        cancellation,
        owner,
        batch_script_path,
        job_description,
        duration_ms,
    } = input;
    let disarm = process_manager.disarm_kill_after(session_id, handle);
    match disarm {
        Ok(()) => match register_promoted_with_description(PromotedJobSpec {
            manager: process_manager.clone(),
            session_id: session_id.to_string(),
            handle: handle.to_string(),
            command_line: command.to_string(),
            first_stdout: stdout.clone(),
            first_stderr: stderr.clone(),
            stdout_truncated,
            stderr_truncated,
            cancel: cancellation,
            owner,
            cleanup_script: batch_script_path.clone(),
            description: job_description,
        }) {
            Ok(job_id) => ToolResult {
                tool_name: TOOL_WORKSPACE_RUN_COMMAND.to_string(),
                status: "ok".to_string(),
                output: json_string(json!({
                    "ok": true,
                    "cwd": display_cwd,
                    "absoluteCwd": cwd.display().to_string(),
                    "command": command,
                    "delegateTool": "run_shell",
                    "timeoutMs": timeout_ms,
                    "timedOut": false,
                    "promoted": true,
                    "promotedBySteer": true,
                    "jobId": job_id,
                    "exitCode": Value::Null,
                    "stdout": stdout,
                    "stderr": stderr,
                    "stdoutTruncated": stdout_truncated,
                    "stderrTruncated": stderr_truncated,
                    "error": Value::Null,
                    "summary": {
                        "text": format!(
                            "用户发送了新消息，命令已在 {display_cwd} 立刻转为后台作业（jobId={job_id}）继续运行：请结合用户新消息判断：若新方向不再需要该命令或会与它修改同一批文件产生冲突，请立即调用 `job_kill` 终止；若为补充说明，可继续观察或用 `job_output` 续读结果（不要重复执行同一命令）。"
                        )
                    },
                    "permission": {
                        "requiresApproval": false,
                        "permissionScope": "workspace.execute",
                        "hostMediated": false,
                        "permissionProfile": "builtin",
                        "approvalMode": "none",
                        "decisionSource": "runtime"
                    }
                })),
                duration_ms,
                images: Vec::new(),
            },
            Err(error) => {
                pony_observability::otel::log::log_json_with_fields(
                    "warn",
                    "run_command steer promote register failed; falling back to cancel",
                    None,
                    &[
                        ("session_id", json!(session_id)),
                        ("handle", json!(handle)),
                        ("error", json!(error)),
                    ],
                );
                let _ = process_manager.cancel(session_id, handle);
                let _ = process_manager.kill_if_exists(session_id, handle);
                if let Some(script) = batch_script_path.as_deref() {
                    let _ = fs::remove_file(script);
                }
                aborted_result(
                    TOOL_WORKSPACE_RUN_COMMAND,
                    "tool_cancelled",
                    "用户发送了新消息，转后台失败，已终止命令进程。".to_string(),
                )
            }
        },
        Err(error) => {
            pony_observability::otel::log::log_json_with_fields(
                "warn",
                "run_command steer promote disarm failed; falling back to cancel",
                None,
                &[
                    ("session_id", json!(session_id)),
                    ("handle", json!(handle)),
                    ("error", json!(error)),
                ],
            );
            let _ = process_manager.cancel(session_id, handle);
            let _ = process_manager.kill_if_exists(session_id, handle);
            if let Some(script) = batch_script_path.as_deref() {
                let _ = fs::remove_file(script);
            }
            aborted_result(
                TOOL_WORKSPACE_RUN_COMMAND,
                "tool_cancelled",
                "用户发送了新消息，转后台撤防失败，已终止命令进程。".to_string(),
            )
        }
    }
}
