//! `ponycli serve` 子命令入口：启动生产级 HTTP/SSE 控制面服务。
//!
//! 用法：
//! `ponycli serve [--host 127.0.0.1] [--port 7878] [--token <secret>] [--workspace <dir>] [--data-dir <dir>]`

use crate::http_server::{HttpControlPlaneServer, HttpServerConfig};
use pony_agent_core::agent::control_plane::HostControlPlaneBuilder;
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::{FileSessionBackend, SessionStore};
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
                return Err(format!("unknown flag for `ponycli serve`: `{other}`"));
            }
        }
    }
    Ok(parsed)
}

fn print_serve_help() {
    eprintln!(
        "Usage: ponycli serve [--host <ip>] [--port <port>] [--token <secret>] [--workspace <dir>] [--data-dir <dir>]\n\
         \n\
         Starts the Pony Agent HTTP/SSE control plane server.\n\
         Non-loopback bind addresses require --token or PONY_SERVE_TOKEN."
    );
}

/// 若首参数为 `serve`，接管执行并返回退出码；否则返回 `None`。
#[must_use]
pub fn run_serve_subcommand_if_requested() -> Option<i32> {
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(String::as_str) != Some("serve") {
        return None;
    }
    Some(run_serve_mode(&argv[2..]))
}

fn resolve_session_store(parsed: &ServeCliArgs) -> SessionStore {
    let base_dir = parsed
        .data_dir
        .clone()
        .or_else(|| dirs::data_local_dir().map(|d| d.join("pony-agent").join("serve")))
        .unwrap_or_else(|| std::env::temp_dir().join("pony-agent-serve"));
    if std::fs::create_dir_all(&base_dir).is_ok() {
        let session_path = base_dir.join("serve-sessions.json");
        SessionStore::with_backend(Box::new(FileSessionBackend::new(session_path)))
    } else {
        SessionStore::memory_only()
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

fn run_serve_mode(args: &[String]) -> i32 {
    let parsed = match parse_serve_cli_args(args) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("[pony-serve] usage error: {err}");
            print_serve_help();
            return 2;
        }
    };
    if parsed.help_requested {
        print_serve_help();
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
    let mut builder = AgentRuntimeBuilder::new().session_store(store);
    if let Some(ws) = parsed.workspace {
        builder = builder.workspace_root(ws);
    }
    let plane = Arc::new(HostControlPlaneBuilder::new().runtime(builder.build()).build());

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
