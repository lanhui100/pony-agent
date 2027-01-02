//! 无头单对象 JSON 输出（`--output-format json`）、`--quiet` 降噪与早期参数预探测辅助模块。
//!
//! 从 `main.rs` 拆出以保持二进制入口文件低于 3000 行阈值，并让核心判定逻辑直接可单测。

use pony_agent_core::agent::headless::{
    ExitCode, OutputFormat, ResultEnvelope, TurnStatus, UsageSummary, RESULT_ENVELOPE_SCHEMA,
};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::path::Path;
use std::str::FromStr;

/// stderr 噪声偏好（语义枚举，避免 bool 参数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoisePreference {
    Default,
    Quiet,
    Verbose,
}

/// 持久化策略（语义枚举，避免 bool 参数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistenceMode {
    Persist,
    NoPersist,
}

/// 是否抑制 stderr 过程性噪声（启动横幅、`Session ·` 行、`Running turn...`、OTel 控制台日志）：
/// 显式 `-q`/`--quiet`，或在 `--output-format json` 下未显式开启 `-v`/`--verbose` 时默认静默。
pub fn should_suppress_stderr_chatter(format: OutputFormat, noise: NoisePreference) -> bool {
    match noise {
        NoisePreference::Quiet => true,
        NoisePreference::Verbose => false,
        NoisePreference::Default => format == OutputFormat::Json,
    }
}

/// 根据输出格式、详细级别、噪声偏好与持久化策略选择 OTel 控制台日志模式：
/// `SuppressedStrict` 仅在显式静默（`-q`/`--quiet` 或 `--output-format json` 默认静默）且 `--no-persist` 时启用；
/// 纯 `text + --no-persist`（未静默）保持 `Suppressed`，无文件 sink 时仍可将 `warn`/`error` 回落到 stderr。
pub fn select_console_output(
    format: OutputFormat,
    verbosity: crate::format_text::Verbosity,
    noise: NoisePreference,
    persistence: PersistenceMode,
) -> pony_agent_core::agent::otel::log::ConsoleOutput {
    use pony_agent_core::agent::otel::log::ConsoleOutput;
    let suppress = should_suppress_stderr_chatter(format, noise);
    if !suppress && (format != OutputFormat::Text || verbosity.is_verbose()) {
        ConsoleOutput::Enabled
    } else if suppress && persistence == PersistenceMode::NoPersist {
        ConsoleOutput::SuppressedStrict
    } else {
        ConsoleOutput::Suppressed
    }
}

/// 轻量预探测原始命令行是否显式指定了 `--output-format <val>`（按最后一次有效取值生效）。
///
/// 用于 `parse_cli_args` 失败（Argument Error）时的早退路径，确保显式请求 `--output-format json`
/// 的调用方在参数错误退出 `Usage(2)` 时仍能在 stdout 收到唯一一行合法 `ResultEnvelope`。
pub fn detect_early_output_format(raw_args: &[String]) -> OutputFormat {
    let mut detected = OutputFormat::Text;
    let mut idx = 1;
    while idx < raw_args.len() {
        if raw_args[idx] == "--output-format" {
            if let Some(value) = raw_args.get(idx + 1) {
                if let Ok(fmt) = OutputFormat::from_str(value) {
                    detected = fmt;
                }
                idx += 1;
            }
        }
        idx += 1;
    }
    detected
}

/// 轻量预探测原始命令行是否包含指定无值开关（例如 `--no-persist`、`-q`/`--quiet`）。
pub fn detect_early_flag(raw_args: &[String], flags: &[&str]) -> bool {
    raw_args
        .iter()
        .skip(1)
        .any(|arg| flags.iter().any(|flag| arg == flag))
}

/// 轻量预探测原始命令行是否显式指定了 `--result-json <path>`（按最后一次取值生效），
/// 供 `parse_cli_args` 失败时的早退路径同样落盘结果封套。
pub fn detect_early_result_json_path(raw_args: &[String]) -> Option<std::path::PathBuf> {
    let mut detected = None;
    let mut idx = 1;
    while idx < raw_args.len() {
        if raw_args[idx] == "--result-json" {
            if let Some(value) = raw_args.get(idx + 1) {
                if !value.trim().is_empty() {
                    detected = Some(std::path::PathBuf::from(value));
                }
                idx += 1;
            }
        }
        idx += 1;
    }
    detected
}

/// 构造早期失败（Usage / Config / Argument Error / REPL 拒绝）的结构化 `ResultEnvelope`。
pub fn build_early_failure_envelope(code: ExitCode, reason: &str) -> ResultEnvelope {
    ResultEnvelope {
        schema: RESULT_ENVELOPE_SCHEMA.to_string(),
        session_id: String::new(),
        turn_id: String::new(),
        status: TurnStatus::Failed,
        exit_code: code.code(),
        final_text: String::new(),
        usage: UsageSummary {
            input_tokens: 0,
            output_tokens: 0,
            cache_hit_input_tokens: None,
        },
        tool_calls: Vec::new(),
        duration_ms: 0,
        failure_reason: Some(reason.to_string()),
        harness_mode: None,
        degraded_reason: None,
    }
}

/// 在 `--result-json` 落盘后定稿最终 `(ResultEnvelope, ExitCode)`，确保 stdout JSON 与进程退出码严格同源。
///
/// 若 `--result-json` 写盘失败（`Err(err)`），按 fail-closed 升级为 `ExitCode::Internal (1)`，
/// 并同步把封套的 `status` 置为 `Failed`、`exit_code` 置为 `1`、`failure_reason` 写入落盘错误。
pub fn finalize_envelope_with_persist_result(
    envelope: &ResultEnvelope,
    exit_code: ExitCode,
    persist_result: Result<(), String>,
) -> (ResultEnvelope, ExitCode) {
    match persist_result {
        Ok(()) => (envelope.clone(), exit_code),
        Err(err) => {
            let mut failed = envelope.clone();
            failed.status = TurnStatus::Failed;
            failed.exit_code = ExitCode::Internal.code();
            failed.failure_reason = Some(match failed.failure_reason.take() {
                Some(prev) if !prev.trim().is_empty() => format!("{prev}; {err}"),
                _ => err,
            });
            (failed, ExitCode::Internal)
        }
    }
}

/// 原子写结果封套（C3：tmp + rename，父目录按需创建，0600 权限，create_new 拒绝跟随符号链接）。
pub fn write_result_envelope(path: &Path, envelope: &ResultEnvelope) -> Result<(), String> {
    let payload =
        serde_json::to_string_pretty(envelope).map_err(|err| format!("封套序列化失败: {err}"))?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("无法创建结果目录 `{}`: {err}", parent.display()))?;
        }
    }
    let file_name = path.file_name().map_or_else(
        || "pony-headless-result.json".to_string(),
        |name| name.to_string_lossy().to_string(),
    );
    let nonce = format!("{}-{}", std::process::id(), uuid::Uuid::new_v4().simple());
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp-{nonce}"));

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp_path).map_err(|err| {
        format!(
            "创建临时封套 `{}` 失败（create_new，拒绝覆盖/跟随符号链接）: {err}",
            tmp_path.display()
        )
    })?;
    let write_result = file
        .write_all(payload.as_bytes())
        .and_then(|()| file.flush());
    drop(file);
    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("写入临时封套 `{}` 失败: {err}", tmp_path.display()));
    }
    std::fs::rename(&tmp_path, path).map_err(|err| {
        let _ = std::fs::remove_file(&tmp_path);
        format!("封套原子重命名到 `{}` 失败: {err}", path.display())
    })
}

/// `--output-format json` 终态单对象输出：向 stdout 写出唯一一行 `ResultEnvelope` JSON。
///
/// 在 `json` 模式下封套是唯一交付物，任何序列化或 stdout 写入/刷新失败（含 EPIPE/ENOSPC）
/// 均返回 `Err`，由调用方 fail-closed 升级进程退出码为 `ExitCode::Internal (1)`。
pub fn emit_json_envelope(
    envelope: &ResultEnvelope,
    output_dead: &AtomicBool,
    on_write_err: fn(&io::Error),
) -> Result<(), String> {
    if output_dead.load(Ordering::SeqCst) {
        return Err("stdout 已关闭".to_string());
    }
    let payload = match serde_json::to_string(envelope) {
        Ok(json) => json,
        Err(err) => {
            eprintln!("[pony-headless] ResultEnvelope 序列化失败：{err}");
            return Err(format!("ResultEnvelope 序列化失败: {err}"));
        }
    };
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    if let Err(err) = writeln!(handle, "{payload}") {
        on_write_err(&err);
        return Err(format!("stdout 写入失败: {err}"));
    }
    if let Err(err) = handle.flush() {
        on_write_err(&err);
        return Err(format!("stdout 刷新失败: {err}"));
    }
    Ok(())
}

/// 在 `json` 模式下写出 stdout 封套并与 `--result-json` 保持严格同源：
/// 若 stdout 写失败，则重建 `Failed/Internal(1)` 封套并原子回写 `--result-json`（回写亦失败时移除旧文件，
/// 杜绝残留 `completed/0`），确保进程退出码与落盘封套一致。
pub fn emit_json_and_reconcile_result_file(
    envelope: &ResultEnvelope,
    exit_code: ExitCode,
    result_json_path: Option<&Path>,
    output_dead: &AtomicBool,
    on_write_err: fn(&io::Error),
) -> ExitCode {
    match emit_json_envelope(envelope, output_dead, on_write_err) {
        Ok(()) => exit_code,
        Err(err) => {
            let (failed_env, failed_code) =
                finalize_envelope_with_persist_result(envelope, exit_code, Err(err));
            if let Some(path) = result_json_path {
                if write_result_envelope(path, &failed_env).is_err() {
                    let _ = std::fs::remove_file(path);
                }
            }
            failed_code
        }
    }
}

/// 早期失败（Usage/Config/Argument Error/REPL 拒绝）统一收口：
/// 若同时配置了 `--result-json` 则先落盘并按 fail-closed 定稿，随后在 `json` 模式下写出 stdout 封套
/// 并与 `--result-json` 保持严格同源（任一路径写失败均升级为 `ExitCode::Internal (1)`）。
pub fn emit_early_json_failure(
    format: OutputFormat,
    code: ExitCode,
    reason: &str,
    result_json_path: Option<&Path>,
    output_dead: &AtomicBool,
    on_write_err: fn(&io::Error),
) -> ExitCode {
    if format != OutputFormat::Json && result_json_path.is_none() {
        return code;
    }
    let initial = build_early_failure_envelope(code, reason);
    let persist_res = result_json_path.map_or(Ok(()), |path| {
        let res = write_result_envelope(path, &initial);
        if let Err(ref err) = res {
            eprintln!("[pony-headless] 写入 --result-json 失败（fail-closed）：{err}");
        }
        res
    });
    let (final_env, final_code) = finalize_envelope_with_persist_result(&initial, code, persist_res);
    if format != OutputFormat::Json {
        return final_code;
    }
    emit_json_and_reconcile_result_file(
        &final_env,
        final_code,
        result_json_path,
        output_dead,
        on_write_err,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn select_console_output_matrix() {
        use crate::format_text::Verbosity;
        use pony_agent_core::agent::otel::log::ConsoleOutput;

        // Text + Default + NoPersist must stay Suppressed (so warn/error still fall back to stderr)
        assert_eq!(
            select_console_output(OutputFormat::Text, Verbosity::Normal, NoisePreference::Default, PersistenceMode::NoPersist),
            ConsoleOutput::Suppressed
        );
        // Text + Quiet + NoPersist -> SuppressedStrict
        assert_eq!(
            select_console_output(OutputFormat::Text, Verbosity::Normal, NoisePreference::Quiet, PersistenceMode::NoPersist),
            ConsoleOutput::SuppressedStrict
        );
        // Json + Default + NoPersist -> SuppressedStrict
        assert_eq!(
            select_console_output(OutputFormat::Json, Verbosity::Normal, NoisePreference::Default, PersistenceMode::NoPersist),
            ConsoleOutput::SuppressedStrict
        );
        // Json + Verbose + NoPersist -> Enabled
        assert_eq!(
            select_console_output(OutputFormat::Json, Verbosity::Verbose, NoisePreference::Verbose, PersistenceMode::NoPersist),
            ConsoleOutput::Enabled
        );
    }

    #[test]
    fn suppress_chatter_matrix() {
        assert!(should_suppress_stderr_chatter(OutputFormat::Json, NoisePreference::Default));
        assert!(!should_suppress_stderr_chatter(OutputFormat::Json, NoisePreference::Verbose));
        assert!(should_suppress_stderr_chatter(OutputFormat::Json, NoisePreference::Quiet));
        assert!(should_suppress_stderr_chatter(OutputFormat::Jsonl, NoisePreference::Quiet));
        assert!(!should_suppress_stderr_chatter(OutputFormat::Jsonl, NoisePreference::Default));
        assert!(!should_suppress_stderr_chatter(OutputFormat::Text, NoisePreference::Default));
        assert!(should_suppress_stderr_chatter(OutputFormat::Text, NoisePreference::Quiet));
    }

    #[test]
    fn detect_early_output_format_finds_json_even_with_invalid_other_flags() {
        let raw = args(&["pony", "--output-format", "json", "--no-persist", "-c"]);
        assert_eq!(detect_early_output_format(&raw), OutputFormat::Json);
        assert!(detect_early_flag(&raw, &["--no-persist"]));
        assert!(!detect_early_flag(&raw, &["-q", "--quiet"]));
    }

    #[test]
    fn finalize_envelope_escalates_on_result_json_write_failure() {
        let ok_env = ResultEnvelope {
            schema: RESULT_ENVELOPE_SCHEMA.to_string(),
            session_id: "s-1".to_string(),
            turn_id: "t-1".to_string(),
            status: TurnStatus::Completed,
            exit_code: 0,
            final_text: "ok".to_string(),
            usage: UsageSummary {
                input_tokens: 1,
                output_tokens: 2,
                cache_hit_input_tokens: None,
            },
            tool_calls: Vec::new(),
            duration_ms: 10,
            failure_reason: None,
            harness_mode: None,
            degraded_reason: None,
        };
        let (final_env, final_code) = finalize_envelope_with_persist_result(
            &ok_env,
            ExitCode::Success,
            Err("permission denied".to_string()),
        );
        assert_eq!(final_code, ExitCode::Internal);
        assert_eq!(final_env.status, TurnStatus::Failed);
        assert_eq!(final_env.exit_code, ExitCode::Internal.code());
        assert!(final_env
            .failure_reason
            .as_deref()
            .is_some_and(|r| r.contains("permission denied")));
    }
}
