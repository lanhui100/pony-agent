//! 后台作业控制面命令（list / output / kill）。
//!
//! 全部走 `*_scoped(..., Some(session_id))` 路径，严守契约 B012 跨会话隔离：
//! `session_id` 为空或纯空白时一律 fail-closed（列表返回空数组，详情/终止返回错误）。

#![expect(clippy::needless_pass_by_value, reason = "Tauri command 参数反序列化要求按值传入")]

use pony_agent_core::agent::jobs::{
    JobKillArgs, JobListArgs, JobOutputArgs, job_kill_scoped, job_list_scoped, job_output_scoped,
};
use serde_json::Value;

#[tauri::command]
pub(crate) fn job_list(session_id: String) -> Result<Value, String> {
    let sid = session_id.trim();
    if sid.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    let res = job_list_scoped(JobListArgs {}, Some(sid))?;
    serde_json::to_value(res.jobs).map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn job_output(
    session_id: String,
    job_id: String,
    offset: Option<usize>,
) -> Result<Value, String> {
    let sid = session_id.trim();
    if sid.is_empty() {
        return Err("job_not_owned: missing session_id".to_string());
    }
    let jid = job_id.trim();
    if jid.is_empty() {
        return Err("job_id is required".to_string());
    }
    let res = job_output_scoped(
        JobOutputArgs {
            job_id: jid.to_string(),
            wait: Some(false),
            timeout_ms: None,
            offset,
        },
        Some(sid),
    )?;
    serde_json::to_value(res).map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn job_kill(
    session_id: String,
    job_id: String,
    reason: Option<String>,
) -> Result<Value, String> {
    let sid = session_id.trim();
    if sid.is_empty() {
        return Err("job_not_owned: missing session_id".to_string());
    }
    let jid = job_id.trim();
    if jid.is_empty() {
        return Err("job_id is required".to_string());
    }
    let res = job_kill_scoped(
        JobKillArgs {
            job_id: jid.to_string(),
            reason,
        },
        Some(sid),
    )?;
    serde_json::to_value(res).map_err(|e| e.to_string())
}
