//! `ponycli serve` 子命令入口：启动生产级 HTTP/SSE 控制面服务。
//!
//! 用法：
//! `ponycli serve [--host 127.0.0.1] [--port 7878] [--token <secret>] [--workspace <dir>] [--data-dir <dir>]`

use crate::http_server::{HttpControlPlaneServer, HttpServerConfig};
use pony_agent_core::agent::control_plane::HostControlPlaneBuilder;
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::SessionStore;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct ServeCliArgs {
    pub host: IpAddr,
    pub port: u16,
    pub bearer_token: Option<String>,
    pub workspace: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub help_requested: bool,
}

impl Default for ServeCliArgs {
    fn default() -> Self {
        Self {
            host: IpAddr::from([127, 0, 0, 1]),
            port: 7878,
            bearer_token: std::env::var("PONY_SERVE_TOKEN")
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty()),
            workspace: None,
            data_dir: None,
            help_requested: false,
        }
    }
}

pub fn parse_serve_cli_args(args: &[String]) -> Result<ServeCliArgs, String> {
    parse_serve_cli_args_with_program(args, crate::program_name::LEGACY_PROGRAM_NAME)
}

/// 同 [`parse_serve_cli_args`]，但错误文案中的程序名标签按入口渲染（契约 C4）。
fn parse_serve_cli_args_with_program(
    args: &[String],
    program_name: &str,
) -> Result<ServeCliArgs, String> {
    let mut parsed = ServeCliArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                parsed.help_requested = true;
                return Ok(parsed);
            }
            "--host" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value for --host".to_string())?;
                parsed.host = raw
                    .parse::<IpAddr>()
                    .map_err(|err| format!("invalid --host `{raw}`: {err}"))?;
                i += 2;
            }
            "--port" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value for --port".to_string())?;
                parsed.port = raw
                    .parse::<u16>()
                    .map_err(|err| format!("invalid --port `{raw}`: {err}"))?;
                i += 2;
            }
            "--token" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value for --token".to_string())?;
                let trimmed = raw.trim().to_string();
                if trimmed.is_empty() {
                    return Err("--token cannot be empty".to_string());
                }
                parsed.bearer_token = Some(trimmed);
                i += 2;
            }
            "--workspace" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value for --workspace".to_string())?;
                parsed.workspace = Some(PathBuf::from(raw));
                i += 2;
            }
            "--data-dir" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value for --data-dir".to_string())?;
                parsed.data_dir = Some(PathBuf::from(raw));
                i += 2;
            }
            other => {
                return Err(format!(
                    "unknown flag for `{prog} serve`: `{other}`",
                    prog = crate::program_name::program_label(program_name)
                ));
            }
        }
    }
    Ok(parsed)
}

fn print_serve_help(program_name: &str) {
    eprintln!(
        "Usage: {prog} serve [--host <ip>] [--port <port>] [--token <secret>] [--workspace <dir>] [--data-dir <dir>]\n\
         \n\
         Starts the Pony Agent HTTP/SSE control plane server.\n\
         Non-loopback bind addresses require --token or PONY_SERVE_TOKEN.",
        prog = crate::program_name::program_label(program_name)
    );
}

/// 若首参数为 `serve`，接管执行并返回退出码；否则返回 `None`。
///
/// `argv` 为含 argv[0] 的完整注入参数（契约 C3：不直读进程 argv）。
#[must_use]
pub fn run_serve_subcommand_if_requested(argv: &[String], program_name: &str) -> Option<i32> {
    if argv.get(1).map(String::as_str) != Some("serve") {
        return None;
    }
    Some(run_serve_mode(&argv[2..], program_name))
}

/// 按 `--data-dir` 以稀疏懒装载打开 SQLite 会话库（仅装载轻量索引 + 同库 `pending_asks` 持久化存储，避免大库全量 OOM）。
#[must_use]
pub fn resolve_session_store(parsed: &ServeCliArgs) -> SessionStore {
    match parsed.data_dir.as_ref() {
        Some(dir) => SessionStore::open_lazy_at(&dir.join("serve-sessions.db")),
        None => SessionStore::open_lazy(),
    }
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn run_serve_mode(args: &[String], program_name: &str) -> i32 {
    let parsed = match parse_serve_cli_args_with_program(args, program_name) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("[pony-serve] usage error: {err}");
            print_serve_help(program_name);
            return 2;
        }
    };
    if parsed.help_requested {
        print_serve_help(program_name);
        return 0;
    }

    let config = HttpServerConfig {
        bind_addr: SocketAddr::new(parsed.host, parsed.port),
        bearer_token: parsed.bearer_token.clone(),
        ..HttpServerConfig::loopback(parsed.port)
    };
    if let Err(err) = config.validate() {
        eprintln!("[pony-serve] configuration rejected: {err}");
        return 2;
    }

    let store = resolve_session_store(&parsed);
    let mut builder = AgentRuntimeBuilder::new()
        .session_store(store)
        .recipe(pony_agent_core::agent::recipes::Recipe::interactive_full())
        .expect("interactive_full recipe assembly must succeed");
    if let Some(ws) = parsed.workspace {
        builder = builder.workspace_root(ws);
    }
    let plane = Arc::new(HostControlPlaneBuilder::new().runtime(builder.build()).with_local_plugins().build());

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("[pony-serve] failed to initialize tokio runtime: {err}");
            return 1;
        }
    };

    rt.block_on(async move {
        let handle = match HttpControlPlaneServer::bind(plane, config).await {
            Ok(h) => h,
            Err(err) => {
                eprintln!("[pony-serve] {err}");
                return 1;
            }
        };
        eprintln!("[pony-serve] listening on http://{}", handle.local_addr());
        wait_for_shutdown_signal().await;
        eprintln!("[pony-serve] shutting down gracefully...");
        handle.shutdown().await;
        0
    })
}
