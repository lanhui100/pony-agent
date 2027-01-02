//! `pony acp` 宿主形态（B151/B161/B176/B178/B183/B184/B185）—— 从 `bin/cli.rs` **纯搬迁**。
//!
//! 目的：把 ACP-only 逻辑收进子模块，压回 `cli.rs` 的文件/函数规模门。行为与搬迁前逐字等价。
//!
//! 根模块（`bin/cli.rs`）保留：`mod acp;`、`use acp::run_acp_subcommand_if_requested;`（`main`
//! 的既有拦截行不改），以及共享的 stdout 收口 helper（`emit_stdout_line`：`models list` 也在用）。

use super::intercepts::{emit_stdout_bytes, emit_stdout_line};
use super::{
    headless, Duration, ExitCode, OutputFormat, Path, PathBuf, TurnEventSink,
    TurnStreamEvent, MAX_TIMEOUT_SECS,
};
use crate::program_name::program_label;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};

// ───────────────────── B151/P2：ACP 宿主形态（`pony acp`） ─────────────────────

/// `pony acp` 的冻结参数面（Lead 2026-11-14 冻结，不得夹带其它 flag）。
struct AcpCliArgs {
    agent: Option<String>,
    list: bool,
    doctor: bool,
    /// B185：`--list-sessions`（列**该 agent 的会话**；与 `--list` 的 agent 清单语义严格区分）。
    list_sessions: bool,
    /// B185：`--list-sessions` 的分页游标（原样透传给 `session/list`）。
    session_cursor: Option<String>,
    /// B185：`--list-sessions` 的页大小（原样透传；0 为用法错误）。
    session_limit: Option<u32>,
    prompt: Option<String>,
    output_format: OutputFormat,
    workspace: Option<PathBuf>,
    timeout: Option<Duration>,
    resume: Option<String>,
}

/// `acp` 子命令拦截：入口只留一行（与 sessions/config 同一做法）。
///
/// `argv` 为含 argv[0] 的完整注入参数（契约 C3：不直读进程 argv）。
pub(crate) fn run_acp_subcommand_if_requested(
    argv: &[String],
    program_name: &str,
) -> Option<i32> {
    if argv.get(1).map(String::as_str) != Some("acp") {
        return None;
    }
    Some(run_acp_client_mode(&argv[2..], program_name))
}

/// 早期日志改道（L3-P 复审）：在 `parse_acp_cli_args` **之前**探测输出格式，非 text 即把
/// `agent::otel::log` 的缺省输出目标改到 stderr（幂等；text 模式逐字不变）。
///
/// 为什么预解析而非复用正式解析结果：`parse_acp_cli_args` 自身会向 stdout 打印 `--help` /
/// 用法错误，等它返回时污染已经发生。本函数**只**探测 `--output-format <fmt>` 的相邻值
/// （正式解析器只支持该形态），非法/缺省一律按 `text` 处理——判定真源仍在 `parse_acp_cli_args`，
/// 非法值照旧由它以既有口径报错，本函数绝不提前判错、绝不改变退出码。
fn acp_early_log_redirection(args: &[String]) {
    let mut detected = OutputFormat::Text;
    for (index, arg) in args.iter().enumerate() {
        if arg == "--output-format" {
            if let Some(value) = args.get(index + 1) {
                if let Ok(format) = OutputFormat::from_str(value) {
                    detected = format;
                }
            }
            break;
        }
    }
    if detected != OutputFormat::Text {
        pony_agent_core::agent::otel::log::set_stderr_output(true);
    }
}

/// `pony acp [--agent <id>] [--list] [--doctor] [-p|--prompt <text>] [--output-format jsonl|sse]
///              [--workspace <dir>] [--timeout-secs <n>] [--resume <session-id>]`
///
/// 失败一律「非 0 + stderr 带真源错误码」，绝不 panic、绝不在 stdin 上等输入（无 REPL）。
fn run_acp_client_mode(args: &[String], program_name: &str) -> i32 {
    // L3-P（wave-59 契约 C1）：`pony acp` 由 `main` 在本文件**之前**拦截，从未经过
    // `ObservabilityBootstrap` 的日志改道 ⇒ `jsonl/sse` 下 JSON 诊断会混入 stdout。
    // 必须在**任何** stdout 输出之前改道：包括 `--help` / 用法错误这类 parse 期输出。
    acp_early_log_redirection(args);
    pony_agent_core::agent::otel::set_client_surface("acp");

    let parsed = match parse_acp_cli_args(args, program_name) {
        Ok(parsed) => parsed,
        Err(code) => return code,
    };

    // 0) B185：`--list`（agent 清单）与 `--list-sessions`（会话清单）语义不同，不得混用。
    if parsed.list && parsed.list_sessions {
        return acp_usage_error(program_name, 
            "--list 与 --list-sessions 互斥（前者列 agent 清单，后者列某 agent 的会话）",
        );
    }
    if parsed.doctor && (parsed.list || parsed.list_sessions || parsed.prompt.is_some()) {
        return acp_usage_error(
            program_name,
            "--doctor 与 --list / --list-sessions / --prompt 互斥",
        );
    }

    if parsed.output_format == OutputFormat::Json {
        return acp_usage_error(
            program_name,
            &format!(
                "`{prog} acp` 暂不支持 `--output-format json`（请改用 `text` 或 `jsonl`）",
                prog = program_label(program_name)
            ),
        );
    }

    // 1) `--list`：内置 + 用户清单逐行 JSON（缺文件回落内置默认）。
    if parsed.list {
        return acp_list_agents(program_name);
    }

    // 1.5) `--doctor`：只读体检所有已配置外部 ACP agent 的本机可用性与版本。
    if parsed.doctor {
        return acp_doctor_agents(program_name);
    }

    let _observability = crate::entry::install_host_observability(
        "acp",
        if parsed.output_format == OutputFormat::Text { crate::entry::HostLogTarget::Standard } else { crate::entry::HostLogTarget::StderrOnly },
    );

    // 2) 非 `--list` / `--doctor` 必须显式 --agent（不静默进入默认流程）。
    let Some(agent_id) = parsed.agent.clone() else {
        return acp_usage_error(
            program_name,
            "acp 模式必须显式给出 --agent <id>（--list / --doctor 除外）",
        );
    };
    let spec = match pony_agent_core::acp::config::resolve_agent(&agent_id) {
        Ok(spec) => spec,
        Err(error) => {
            // 保留清单层的真源错误码（`acp_config_agent_not_found` 等），不塌缩成通用错误。
            eprintln!(
                "[{prog}] {}: {error}",
                error.code(),
                prog = program_label(program_name)
            );
            return ExitCode::Config.code();
        }
    };
    let workspace = match acp_workspace(parsed.workspace.as_deref()) {
        Ok(workspace) => workspace,
        Err(message) => {
            eprintln!(
                "[{prog}] acp_unavailable: {message}",
                prog = program_label(program_name)
            );
            return ExitCode::Usage.code();
        }
    };

    // 2.5) B185 `--list-sessions`：只列会话，与单轮 `-p` 互斥（择一：**拒绝并给用法错误**）。
    if parsed.list_sessions {
        if parsed.prompt.is_some() {
            return acp_usage_error(program_name, 
                "--list-sessions 与 -p/--prompt 互斥（择一：列会话 或 跑一轮；不得混用）",
            );
        }
        if parsed.resume.is_some() {
            eprintln!(
                "[{prog}] 提示：--list-sessions 只列会话，忽略 --resume。",
                prog = program_label(program_name)
            );
        }
        return acp_list_sessions(
            &spec,
            &workspace,
            parsed.session_cursor.as_deref(),
            parsed.session_limit,
            program_name,
        );
    }

    // 3) 单轮：无 `-p/--prompt` ⇒ 用法错误（本模式无 REPL，绝不在 stdin 上等输入）。
    let Some(prompt) = parsed.prompt.clone() else {
        return acp_usage_error(program_name, "acp 模式需要 -p/--prompt <text>（本模式无 REPL）");
    };

    // 4) `--resume` ⇒ `session/load` 接续既有会话（**跳过 `session/new`**，绝不静默新建）；
    //    不支持（loadSession=false 或 -32601）⇒ `Unsupported` ⇒ stderr `acp_unavailable` + 非 0。
    let mut session = match parsed.resume.clone() {
        Some(session_id) => match pony_agent_core::acp::session::AcpAgentSession::spawn_for_cli_resume(
            &spec,
            &workspace,
            &session_id,
            &[],
        ) {
            Ok(session) => session,
            Err(error) => return acp_resume_error(&spec, &session_id, error, program_name),
        },
        None => match pony_agent_core::acp::session::AcpAgentSession::spawn_for_cli(&spec, &workspace)
        {
            Ok(session) => session,
            Err(error) => return acp_session_error(error, program_name),
        },
    };
    // 整轮预算：`--timeout-secs` 是用户显式预算；缺省用 `acp` 层**单一真源**
    // `ACP_DEFAULT_TURN_BUDGET`（与 `acp_delegate` 的 ToolExecutionPolicy 默认同源），
    // **不得**回落到 transport 的 5s 单请求硬顶——否则 slow agent（>5s）会被误判成
    // acp_timeout/exit 7。
    let budget = parsed
        .timeout
        .unwrap_or(pony_agent_core::acp::ACP_DEFAULT_TURN_BUDGET);
    session.set_turn_budget(budget);
    eprintln!(
        "[{prog}] acp: agent={} session={} turn_budget={:?}",
        spec.id,
        session.session_id(),
        budget,
        prog = program_label(program_name)
    );
    let code = run_acp_single_turn(&session, prompt, parsed.output_format, program_name);
    session.close();
    code
}


/// `pony acp` 的参数解析（逐字等价于搬迁前）：`Err(退出码)` = 已打印用法/帮助。
fn parse_acp_cli_args(args: &[String], program_name: &str) -> Result<AcpCliArgs, i32> {
    let mut parsed = AcpCliArgs {
        agent: None,
        list: false,
        doctor: false,
        list_sessions: false,
        session_cursor: None,
        session_limit: None,
        prompt: None,
        output_format: OutputFormat::Text,
        workspace: None,
        timeout: None,
        resume: None,
    };
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "-h" | "--help" => {
                print_acp_usage(program_name);
                return Err(ExitCode::Success.code());
            }
            "--list" => parsed.list = true,
            "--doctor" => parsed.doctor = true,
            "--list-sessions" => parsed.list_sessions = true,
            "--session-cursor" => match next_value(args, &mut idx) {
                Ok(value) => parsed.session_cursor = Some(value),
                Err(message) => return Err(acp_usage_error(program_name, &message)),
            },
            "--session-limit" => {
                let value = match next_value(args, &mut idx) {
                    Ok(value) => value,
                    Err(message) => return Err(acp_usage_error(program_name, &message)),
                };
                match value.parse::<u32>() {
                    Ok(0) => {
                        return Err(acp_usage_error(program_name, 
                            "--session-limit 必须是 ≥1 的整数（0 不是合法页大小）",
                        ))
                    }
                    Ok(limit) => parsed.session_limit = Some(limit),
                    Err(_) => {
                        return Err(acp_usage_error(program_name, &format!(
                            "--session-limit 需要 ≥1 的整数，实际 `{value}`"
                        )))
                    }
                }
            }
            "--agent" => match next_value(args, &mut idx) {
                Ok(value) => parsed.agent = Some(value),
                Err(message) => return Err(acp_usage_error(program_name, &message)),
            },
            "-p" | "--prompt" => match next_value(args, &mut idx) {
                Ok(value) => parsed.prompt = Some(value),
                Err(message) => return Err(acp_usage_error(program_name, &message)),
            },
            "--output-format" => {
                let value = match next_value(args, &mut idx) {
                    Ok(value) => value,
                    Err(message) => return Err(acp_usage_error(program_name, &message)),
                };
                parsed.output_format = match OutputFormat::from_str(&value) {
                    Ok(OutputFormat::Json) => {
                        return Err(acp_usage_error(
                            program_name,
                            &format!(
                                "{prog} acp 暂不支持 --output-format json（acp 模式只接受 text|jsonl|sse，不得静默退化）",
                                prog = program_label(program_name)
                            ),
                        ))
                    }
                    Ok(format) => format,
                    Err(error) => {
                        return Err(acp_usage_error(program_name, &format!(
                            "{error}（acp 模式只接受 text|jsonl|sse，不得静默退化）"
                        )))
                    }
                };
            }
            "--workspace" => match next_value(args, &mut idx) {
                Ok(value) => parsed.workspace = Some(PathBuf::from(value)),
                Err(message) => return Err(acp_usage_error(program_name, &message)),
            },
            "--timeout" => {
                let value = match next_value(args, &mut idx) {
                    Ok(value) => value,
                    Err(message) => return Err(acp_usage_error(program_name, &message)),
                };
                match pony_protocol::execution_policy::parse_human_duration_secs(&value) {
                    Ok(secs) => parsed.timeout = Some(Duration::from_secs(secs)),
                    Err(err) => {
                        return Err(acp_usage_error(
                            program_name,
                            &format!("--timeout 参数非法：{err}"),
                        ))
                    }
                }
            }
            "--timeout-secs" => {
                let value = match next_value(args, &mut idx) {
                    Ok(value) => value,
                    Err(message) => return Err(acp_usage_error(program_name, &message)),
                };
                match value.parse::<u64>() {
                    // ADVISORY#6：0 不是合法预算（会立即超时）；显式拒绝为用法错误，绝不静默。
                    Ok(0) => {
                        return Err(acp_usage_error(program_name, 
                            "--timeout-secs 必须 ≥ 1（0 不是合法预算；缺省预算请省略该参数）",
                        ))
                    }
                    Ok(secs) if secs <= MAX_TIMEOUT_SECS => {
                        parsed.timeout = Some(Duration::from_secs(secs));
                    }
                    Ok(secs) => {
                        let msg = format!(
                            "--timeout-secs {secs} 超出上限 {MAX_TIMEOUT_SECS}（无上限的预算不可兑现）"
                        );
                        return Err(acp_usage_error(program_name, &msg));
                    }
                    Err(_) => {
                        let msg = format!(
                            "--timeout-secs 需要 0..={MAX_TIMEOUT_SECS} 的整数，实际 `{value}`"
                        );
                        return Err(acp_usage_error(program_name, &msg));
                    }
                }
            }
            "--resume" => match next_value(args, &mut idx) {
                Ok(value) => parsed.resume = Some(value),
                Err(message) => return Err(acp_usage_error(program_name, &message)),
            },
            other => return Err(acp_usage_error(program_name, &format!("acp 子命令不接受参数 `{other}`"))),
        }
        idx += 1;
    }
    Ok(parsed)
}

/// 单轮执行：按输出形态选 sink 并跑一轮 prompt（jsonl/sse 只上行事件行；text 人类可读）。
fn run_acp_single_turn(
    session: &pony_agent_core::acp::session::AcpAgentSession,
    prompt: String,
    output_format: OutputFormat,
    program_name: &str,
) -> i32 {
    let blocks = vec![pony_agent_core::acp::protocol::ContentBlock::Text { text: prompt }];
    match output_format {
        OutputFormat::Jsonl => {
            let sink = headless::JsonlSink::new();
            let code = acp_run_prompt(session, blocks, &sink, program_name);
            for line in sink.finish() {
                if emit_stdout_line(&line, program_name) {
                    return ExitCode::Success.code();
                }
            }
            code
        }
        OutputFormat::Sse => {
            let sink = headless::SseSink::new();
            let code = acp_run_prompt(session, blocks, &sink, program_name);
            for frame in sink.finish() {
                if emit_stdout_line(&frame, program_name) {
                    return ExitCode::Success.code();
                }
            }
            code
        }
        OutputFormat::Text => {
            let sink = AcpTextSink {
                program_name,
                broken_pipe: AtomicBool::new(false),
            };
            let code = acp_run_prompt(session, blocks, &sink, program_name);
            if sink.broken_pipe.load(Ordering::Relaxed) {
                ExitCode::Success.code()
            } else {
                code
            }
        }
        OutputFormat::Json => {
            eprintln!(
                "参数错误：{prog} acp 暂不支持 --output-format json（acp 模式只接受 text|jsonl|sse）",
                prog = program_label(program_name)
            );
            2
        }
    }
}

/// 取下一个参数值（缺失即用法错误，绝不把下一个 flag 当值）。
fn next_value(args: &[String], idx: &mut usize) -> Result<String, String> {
    let value = args
        .get(*idx + 1)
        .ok_or_else(|| format!("参数 `{}` 缺少取值", args[*idx]))?;
    *idx += 1;
    Ok(value.clone())
}


/// B185 契约：`--list-sessions` 的 JSONL 输出面（**冻结**；执行链路 B185-E 接线）。
///
/// 输出契约（stdout，JSONL；不打印 banner）：
/// - 每会话**一行**：`{"sessionId":..., "cwd":..., "title"?:..., "updatedAt"?:...,
///   "additionalDirectories"?:[...]}`（可选字段缺省时**不出现在该行**，不写 null）；
/// - 若 `session/list` 响应带 `nextCursor`，**额外一行**：`{"nextCursor":"..."}`；
/// - 空列表 ⇒ Exit 0 且**零行**（不打印 `[]`）；
/// - `-32601` ⇒ stderr 输出 `acp_method_not_supported` 前缀 + **非 0** 退出（不静默空列表）；
/// - 绝不调用 `session/new`（只 connect + `session/list`）。
///
/// 当前为契约桩：`AcpAgentSession::connect_for_cli` 在本批是签名空桩，执行链路由 B185-E 接线；
/// 此处显式返回非 0，绝不 panic，也绝不伪造会话行。
/// B185：`pony acp --list-sessions` 的 CLI 接线（JSONL 格式化在 `acp/session.rs`，单一真源）。
///
/// 契约：不建会话（`connect_for_cli` 只 initialize）；stdout 只有 JSONL；空列表 Exit 0 零行；
/// `-32601` ⇒ stderr `acp_method_not_supported` + Exit 3 且 stdout 零行。
fn acp_list_sessions(
    spec: &pony_agent_core::acp::config::AcpAgentSpec,
    workspace: &Path,
    cursor: Option<&str>,
    limit: Option<u32>,
    program_name: &str,
) -> i32 {
    use pony_agent_core::acp::protocol::ListSessionsRequest;
    let mut session =
        match pony_agent_core::acp::session::AcpAgentSession::connect_for_cli(spec, workspace, &[]) {
            Ok(session) => session,
            Err(error) => return acp_session_error(error, program_name),
        };
    let request = ListSessionsRequest {
        cwd: Some(workspace.to_string_lossy().into_owned()),
        cursor: cursor.map(str::to_string),
        limit,
        meta: None,
    };
    let lines = match session.list_sessions_jsonl(request) {
        Ok(lines) => lines,
        Err(error) => {
            // 错误发生在任何输出之前 ⇒ stdout 零行；Unsupported 由 acp_session_error 打
            // `acp_method_not_supported` + Exit 3。
            session.close();
            return acp_session_error(error, program_name);
        }
    };
    for line in lines {
        if emit_stdout_line(&line, program_name) {
            break;
        }
    }
    session.close();
    ExitCode::Success.code()
}

fn acp_usage_error(program_name: &str, message: &str) -> i32 {
    eprintln!("\x1b[31mArgument Error:\x1b[0m {message}");
    eprintln!(
        "用法：{prog} acp [--agent <id>] [--list] [--doctor] [--list-sessions [--session-cursor <c>] [--session-limit <n>]] [-p|--prompt <text>] [--output-format jsonl|sse] [--workspace <dir>] [--timeout <duration>] [--timeout-secs <n>] [--resume <session-id>]",
        prog = program_label(program_name)
    );
    ExitCode::Usage.code()
}

/// `--list`：逐行 JSON `{id,label,command,args,builtin}`（缺文件回落到内置两条默认）。
fn acp_list_agents(program_name: &str) -> i32 {
    let agents = match pony_agent_core::acp::config::load_agents() {
        Ok(agents) => agents,
        Err(error) => {
            eprintln!(
                "[{prog}] {}: {error}",
                error.code(),
                prog = program_label(program_name)
            );
            return ExitCode::Config.code();
        }
    };
    for agent in agents {
        let builtin = pony_agent_core::acp::config::is_builtin_agent(&agent);
        let line = serde_json::json!({
            "id": agent.id,
            "label": agent.label,
            "command": agent.command,
            "args": agent.args,
            "builtin": builtin,
        });
        match serde_json::to_string(&line) {
            Ok(text) => {
                if emit_stdout_line(&text, program_name) {
                    return ExitCode::Success.code();
                }
            }
            Err(error) => {
                eprintln!(
                    "[{prog}] acp_unavailable: --list 序列化失败：{error}",
                    prog = program_label(program_name)
                );
                return ExitCode::Internal.code();
            }
        }
    }
    ExitCode::Success.code()
}

/// `--doctor`：逐条 JSON 输出已配置外部 ACP agent 的本机可用性与版本（只读体检）。
fn acp_doctor_agents(program_name: &str) -> i32 {
    let reports = match pony_agent_core::acp::host::probe_agents() {
        Ok(reports) => reports,
        Err(error) => {
            eprintln!(
                "[{prog}] {}: {error}",
                error.code(),
                prog = program_label(program_name)
            );
            return ExitCode::Config.code();
        }
    };
    for report in reports {
        match serde_json::to_string(&report) {
            Ok(text) => {
                if emit_stdout_line(&text, program_name) {
                    return ExitCode::Success.code();
                }
            }
            Err(error) => {
                eprintln!(
                    "[{prog}] acp_unavailable: --doctor 序列化失败：{error}",
                    prog = program_label(program_name)
                );
                return ExitCode::Internal.code();
            }
        }
    }
    ExitCode::Success.code()
}

/// 工作目录：缺省当前目录；必须绝对路径 + 存在 + 是目录（canonicalize 后交给 ACP）。
fn acp_workspace(explicit: Option<&Path>) -> Result<PathBuf, String> {
    let candidate = match explicit {
        Some(path) => path.to_path_buf(),
        None => std::env::current_dir()
            .map_err(|error| format!("无法获取当前工作目录（{error}），请显式传 --workspace"))?,
    };
    if !candidate.is_absolute() {
        return Err(format!(
            "--workspace 必须是绝对路径，实际 `{}`。",
            candidate.display()
        ));
    }
    let canonical = std::fs::canonicalize(&candidate)
        .map_err(|error| format!("--workspace `{}` 不可用（{error}）。", candidate.display()))?;
    if !canonical.is_dir() {
        return Err(format!("--workspace `{}` 不是目录。", canonical.display()));
    }
    Ok(canonical)
}

/// B184：`--resume` 失败面映射（**绝不静默新建**）。
///
/// `Unsupported`（agent 不支持 load / `-32601` / `loadSession=false`）⇒ stderr `acp_unavailable`
/// 文案 + 既有「配置/不支持」退出码档（`ExitCode::Config`）；其余传输层错误走
/// [`acp_session_error`] 的既有分档。
fn acp_resume_error(
    spec: &pony_agent_core::acp::config::AcpAgentSpec,
    session_id: &str,
    error: pony_agent_core::acp::transport::AcpTransportError,
    program_name: &str,
) -> i32 {
    use pony_agent_core::acp::transport::AcpTransportError;
    if let AcpTransportError::Unsupported(message) = &error {
        eprintln!(
            "[{prog}] acp_unavailable: agent `{}` 无法恢复会话 `{session_id}`（{message}）；不静默新建会话。",
            spec.id,
            prog = program_label(program_name)
        );
        return ExitCode::Config.code();
    }
    acp_session_error(error, program_name)
}

fn acp_run_prompt<S: TurnEventSink>(
    session: &pony_agent_core::acp::session::AcpAgentSession,
    blocks: Vec<pony_agent_core::acp::protocol::ContentBlock>,
    sink: &S,
    program_name: &str,
) -> i32 {
    // 预算（`--timeout-secs` → `session.set_turn_budget`）与取消（宿主令牌 / `cancel()`）统一由
    // session 裁决；CLI 侧不再自建 `recv_timeout + cancel` 兜底（双份预算会与 session 抢发
    // session/cancel）。超预算由 session 归约为 `acp_timeout`，退出码见 `acp_result_exit_code`。
    acp_result_exit_code(&session.prompt(blocks, sink), program_name)
}

/// 归约 → 进程退出码（`ok` = 0；`aborted` = 6；其余 = 5 ToolFailure）。
fn acp_result_exit_code(result: &pony_agent_core::agent::tools::ToolResult, program_name: &str) -> i32 {
    match result.status.as_str() {
        "ok" => ExitCode::Success.code(),
        "aborted" => {
            eprintln!(
                "[{prog}] {}: {}",
                result.status,
                result.output,
                prog = program_label(program_name)
            );
            ExitCode::PermissionDenied.code()
        }
        _ => {
            eprintln!(
                "[{prog}] {}: {}",
                result.status,
                result.output,
                prog = program_label(program_name)
            );
            // 退出码契约：`acp_timeout`（传输层/整轮预算超时）属于 timeout 档 = 7，
            // 不得塌进通用 tool-failure(5)——否则 usage 文档「expiry = exit 7」与实现不符。
            if acp_result_error_code(result).as_deref() == Some("acp_timeout") {
                ExitCode::Timeout.code()
            } else {
                ExitCode::ToolFailure.code()
            }
        }
    }
}

/// 从归约后的 `ToolResult.output`（JSON 封套）取 `error.code`；解析失败回退文本匹配。
///
/// 只读产物、不构造第二套错误码：`error.code` 由 `acp::session` 按 §3.2.9 分源写入。
fn acp_result_error_code(result: &pony_agent_core::agent::tools::ToolResult) -> Option<String> {
    match serde_json::from_str::<serde_json::Value>(&result.output) {
        Ok(value) => value
            .get("error")
            .and_then(|error| error.get("code"))
            .and_then(|code| code.as_str())
            .map(str::to_string),
        Err(_) => {
            if result.output.contains("\"acp_timeout\"") {
                Some("acp_timeout".to_string())
            } else {
                None
            }
        }
    }
}

/// 传输/会话层错误 → 退出码（保留 `acp_*` 错误码来源，不塌缩）。
fn acp_session_error(
    error: pony_agent_core::acp::transport::AcpTransportError,
    program_name: &str,
) -> i32 {
    use pony_agent_core::acp::transport::AcpTransportError;
    eprintln!(
        "[{prog}] {}: {error}",
        error.code(),
        prog = program_label(program_name)
    );
    match error {
        AcpTransportError::Spawn(_) | AcpTransportError::Initialize(_) => ExitCode::Config.code(),
        AcpTransportError::AuthRequired(_) => ExitCode::PermissionDenied.code(),
        AcpTransportError::Timeout(_) => ExitCode::Timeout.code(),
        AcpTransportError::Protocol(_) => ExitCode::Internal.code(),
        AcpTransportError::Agent(_)
        | AcpTransportError::Refused(_)
        | AcpTransportError::Unavailable(_)
        | AcpTransportError::RateLimited { .. }
        | AcpTransportError::QuotaExceeded { .. } => ExitCode::ToolFailure.code(),
        AcpTransportError::Unsupported(message) => {
            eprintln!(
                "[{prog}] acp_method_not_supported: {message}",
                prog = program_label(program_name)
            );
            ExitCode::Config.code()
        }
    }
}

/// text 模式的 ACP sink：正文走 stdout，思考/工具活动走 stderr（stdout 只留人类可读正文）。
struct AcpTextSink<'a> {
    program_name: &'a str,
    broken_pipe: AtomicBool,
}

impl TurnEventSink for AcpTextSink<'_> {
    fn emit(&self, name: &str, payload: TurnStreamEvent) {
        match name {
            "turn:delta" => {
                if let Some(text) = payload.text.as_deref() {
                    // text 模式同样收口：BrokenPipe ⇒ 记为优雅退出（B184），由调用方返回 0。
                    if emit_stdout_bytes(text.as_bytes(), self.program_name) {
                        self.broken_pipe.store(true, Ordering::Relaxed);
                    }
                }
                if let Some(reasoning) = payload.reasoning_content.as_deref() {
                    eprintln!("\x1b[2m[thinking] {reasoning}\x1b[0m");
                }
            }
            "turn:tool" => {
                if let Some(activities) = payload.tool_activities.as_ref() {
                    for activity in activities {
                        eprintln!(
                            "\x1b[36m[tool]\x1b[0m {} :: {} ({})",
                            activity.id, activity.description, activity.status
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

/// `pony acp --help` 的用法段（冻结拼写：`--agent` / `--list` / `--resume` 等）。
fn print_acp_usage(program_name: &str) {
    println!("\x1b[1;32m=== Pony Agent CLI — ACP agent host mode ===\x1b[0m");
    println!(
        "Usage: {prog} acp [OPTIONS]",
        prog = program_label(program_name)
    );
    println!();
    println!("Options:");
    println!("  --agent <id>               ACP agent id from the acp-agents.json list (opencode | antigravity | ...)");
    println!("                             required unless --list or --doctor is given (no REPL in this mode)");
    println!("  --list                     Print every configured ACP agent as one JSON object per line");
    println!("                             {{id,label,command,args,builtin}}; exit 0");
    println!("  --doctor                   Probe configured ACP agents for local availability and version as JSONL");
    println!("                             (mutually exclusive with --list / --list-sessions / --prompt); exit 0");
    println!("  -p, --prompt <text>        Run a single delegated turn with the given prompt");
    println!("  --output-format <fmt>      text | jsonl | sse (default: text; jsonl/sse: stdout = events only)");
    println!("  --workspace <dir>          Absolute workspace root for session/new (default: current dir)");
    println!("  --timeout <duration>       Bound the delegated turn (e.g. 30s, 30m, 2h, 1d, 1h30m; max 30d); expiry exits with code 7");
    println!("  --timeout-secs <n>         Alias for --timeout in whole seconds (1..=2592000); expiry exits with code 7");
    println!("  --resume <session-id>      Resume an existing ACP session; unsupported agents fail");
    println!("                             closed with acp_unavailable (never silently starts a new session)");
    println!("  --list-sessions            List this agent's sessions as JSONL (one JSON object per line)");
    println!("                             [--session-cursor <c>] [--session-limit <n>] paging passthrough;");
    println!("                             trailing \"nextCursor\" line when paged; unsupported agent ⇒");
    println!("                             acp_method_not_supported (exit 3); mutually exclusive with -p / --list");
    println!("  -h, --help                 Show this help");
    println!();
    println!("Config discovery: $XDG_CONFIG_HOME/pony-agent/acp-agents.json (missing ⇒ builtin defaults).");
}
