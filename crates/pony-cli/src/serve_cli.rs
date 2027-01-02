//! `pony serve` 子命令入口：启动生产级 HTTP/SSE 控制面服务。
//!
//! 用法：
//! `pony serve [--host 127.0.0.1] [--port 7878] [--token <secret>] [--workspace <dir>] [--data-dir <dir>]`

use crate::http_server::{HttpControlPlaneServer, HttpServerConfig};
use crate::web_auth::generate_launch_token;
use crate::web_cli::{
    format_startup_url_with_scheme, install_web_goal_event_observer,
    install_web_subagent_event_observer, is_ssh_session, open_browser_best_effort,
    resolve_web_static_source, validate_cors_origin, WebStaticSource,
};
use crate::web_static::WebStaticRoot;
use pony_agent_core::agent::control_plane::HostControlPlaneBuilder;
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::SessionStore;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI flag struct mirrors independent boolean CLI flags"
)]
pub struct ServeCliArgs {
    pub host: IpAddr,
    pub port: u16,
    pub bearer_token: Option<String>,
    pub workspace: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub web_enabled: bool,
    pub web_dir: Option<PathBuf>,
    pub no_open: bool,
    pub cors_origins: Vec<String>,
    pub trust_proxy_proto: bool,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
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
            web_enabled: false,
            web_dir: None,
            no_open: false,
            cors_origins: Vec::new(),
            trust_proxy_proto: false,
            tls_cert: None,
            tls_key: None,
            help_requested: false,
        }
    }
}

pub fn parse_serve_cli_args(args: &[String]) -> Result<ServeCliArgs, String> {
    parse_serve_cli_args_with_program(args, crate::program_name::program_label(""))
}

pub(crate) fn take_flag_value<'a>(
    args: &'a [String],
    idx: &mut usize,
    flag: &str,
    inline_val: Option<&'a str>,
) -> Result<&'a str, String> {
    if let Some(val) = inline_val {
        *idx += 1;
        return Ok(val);
    }
    let raw = args
        .get(*idx + 1)
        .ok_or_else(|| format!("missing value for {flag}"))?;
    if raw.starts_with('-') {
        return Err(format!("missing value for {flag} (got flag `{raw}`)"));
    }
    *idx += 2;
    Ok(raw.as_str())
}

/// 同 [`parse_serve_cli_args`]，但错误文案中的程序名标签按入口渲染（契约 C4）。
fn parse_serve_cli_args_with_program(
    args: &[String],
    program_name: &str,
) -> Result<ServeCliArgs, String> {
    let mut parsed = ServeCliArgs::default();
    let mut token_from_argv = false;
    let mut i = 0;
    while i < args.len() {
        let token = args[i].as_str();
        let (flag, inline_val) = match token.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (token, None),
        };
        match flag {
            "-h" | "--help" if inline_val.is_none() => {
                parsed.help_requested = true;
                return Ok(parsed);
            }
            "--host" => {
                let raw = take_flag_value(args, &mut i, "--host", inline_val)?;
                parsed.host = raw
                    .parse::<IpAddr>()
                    .map_err(|err| format!("invalid --host `{raw}`: {err}"))?;
            }
            "--port" => {
                let raw = take_flag_value(args, &mut i, "--port", inline_val)?;
                parsed.port = raw
                    .parse::<u16>()
                    .map_err(|err| format!("invalid --port `{raw}`: {err}"))?;
            }
            "--token" => {
                let raw = take_flag_value(args, &mut i, "--token", inline_val)?;
                let trimmed = raw.trim().to_string();
                if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
                    return Err("--token cannot be empty or contain control characters".to_string());
                }
                parsed.bearer_token = Some(trimmed);
                token_from_argv = true;
            }
            "--workspace" => {
                let raw = take_flag_value(args, &mut i, "--workspace", inline_val)?;
                if raw.trim().is_empty() {
                    return Err("--workspace cannot be empty".to_string());
                }
                parsed.workspace = Some(PathBuf::from(raw));
            }
            "--data-dir" => {
                let raw = take_flag_value(args, &mut i, "--data-dir", inline_val)?;
                if raw.trim().is_empty() {
                    return Err("--data-dir cannot be empty".to_string());
                }
                parsed.data_dir = Some(PathBuf::from(raw));
            }
            "--web" if inline_val.is_none() => {
                parsed.web_enabled = true;
                i += 1;
            }
            "--web-dir" => {
                let raw = take_flag_value(args, &mut i, "--web-dir", inline_val)?;
                if raw.trim().is_empty() {
                    return Err("--web-dir cannot be empty".to_string());
                }
                parsed.web_enabled = true;
                parsed.web_dir = Some(PathBuf::from(raw.trim()));
            }
            "--no-open" if inline_val.is_none() => {
                parsed.no_open = true;
                i += 1;
            }
            "--trust-proxy-proto" if inline_val.is_none() => {
                parsed.trust_proxy_proto = true;
                i += 1;
            }
            "--cors-origin" => {
                let raw = take_flag_value(args, &mut i, "--cors-origin", inline_val)?;
                let validated = validate_cors_origin(raw.trim())?;
                parsed.cors_origins.push(validated);
            }
            "--tls-cert" => {
                let raw = take_flag_value(args, &mut i, "--tls-cert", inline_val)?;
                if raw.trim().is_empty() {
                    return Err("--tls-cert cannot be empty".to_string());
                }
                parsed.tls_cert = Some(PathBuf::from(raw.trim()));
            }
            "--tls-key" => {
                let raw = take_flag_value(args, &mut i, "--tls-key", inline_val)?;
                if raw.trim().is_empty() {
                    return Err("--tls-key cannot be empty".to_string());
                }
                parsed.tls_key = Some(PathBuf::from(raw.trim()));
            }
            other => {
                return Err(format!(
                    "unknown flag for `{prog} serve`: `{other}`",
                    prog = crate::program_name::program_label(program_name)
                ));
            }
        }
    }
    if parsed.tls_cert.is_some() != parsed.tls_key.is_some() {
        return Err("--tls-cert and --tls-key must be provided together".to_string());
    }
    if token_from_argv {
        eprintln!(
            "[pony-serve] warning: passing --token via CLI exposes it in process listings; prefer PONY_SERVE_TOKEN"
        );
    } else if let Ok(env_val) = std::env::var("PONY_SERVE_TOKEN") {
        let trimmed = env_val.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            return Err("PONY_SERVE_TOKEN is set but empty or contains control characters".to_string());
        }
    }
    Ok(parsed)
}

fn print_serve_help(program_name: &str) {
    eprintln!(
        "Usage: {prog} serve [--host <ip>] [--port <port>] [--token <secret>] [--workspace <dir>] [--data-dir <dir>] [--web] [--web-dir <dir>] [--no-open] [--cors-origin <origin>] [--trust-proxy-proto] [--tls-cert <path> --tls-key <path>]\n\
         \n\
         Starts the Pony Agent HTTP/SSE control plane server.\n\
         Pass --web (or --web-dir <dir>) to also serve the desktop-equivalent Web UI.\n\
         Non-loopback bind addresses require --token or PONY_SERVE_TOKEN.",
        prog = crate::program_name::program_label(program_name)
    );
}

/// 若首参数为 `serve`，接管执行并返回退出码；否则返回 `None`。
///
/// `argv` 为含 `argv[0]` 的完整注入参数（契约 C3：不直读进程 argv）。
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

/// 校验 `--data-dir` 可创建且可写（而非普通文件或只读目录），避免静默降级为无持久化模式。
pub fn validate_writable_data_dir(dir: &std::path::Path) -> Result<(), String> {
    if dir.exists() && !dir.is_dir() {
        return Err("path exists and is not a directory".to_string());
    }
    std::fs::create_dir_all(dir).map_err(|err| format!("failed to create directory: {err}"))?;
    let probe = dir.join(format!(".pony-serve-write-probe-{}", uuid::Uuid::now_v7()));
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&probe)
        .map_err(|err| format!("directory is not writable: {err}"))?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

pub(crate) async fn wait_for_shutdown_signal() {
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
    let surface = if parsed.web_enabled { "web" } else { "http" };
    let _observability = crate::entry::install_host_observability(surface, crate::entry::HostLogTarget::Standard);

    let (resolved_web_dir, web_embedded) = if parsed.web_enabled {
        let source = match resolve_web_static_source(parsed.web_dir.as_deref()) {
            Ok(s) => s,
            Err(err) => {
                eprintln!("[pony-serve] web mode error: {err}");
                return 2;
            }
        };
        match source {
            WebStaticSource::Directory(dir) => {
                if let Err(err) = WebStaticRoot::resolve(&dir) {
                    eprintln!("[pony-serve] web mode error: {err}");
                    return 2;
                }
                (Some(dir), false)
            }
            WebStaticSource::Embedded => {
                if let Err(err) = WebStaticRoot::embedded() {
                    eprintln!("[pony-serve] web mode error: {err}");
                    return 2;
                }
                (None, true)
            }
        }
    } else {
        (None, false)
    };

    let effective_token = if parsed.web_enabled {
        Some(
            parsed
                .bearer_token
                .clone()
                .unwrap_or_else(generate_launch_token),
        )
    } else {
        parsed.bearer_token.clone()
    };

    let config = HttpServerConfig {
        bind_addr: SocketAddr::new(parsed.host, parsed.port),
        bearer_token: effective_token.clone(),
        fs_root: parsed.workspace.clone(),
        ..HttpServerConfig::loopback(parsed.port)
    }
    .with_web_dir(resolved_web_dir.clone())
    .with_web_embedded(web_embedded)
    .with_cors_origins(parsed.cors_origins.clone())
    .with_trust_proxy_proto(parsed.trust_proxy_proto)
    .with_tls_paths(parsed.tls_cert.clone(), parsed.tls_key.clone());
    if let Err(err) = config.validate() {
        eprintln!("[pony-serve] configuration rejected: {err}");
        return 2;
    }

    if let Some(dir) = parsed.data_dir.as_ref() {
        if let Err(err) = validate_writable_data_dir(dir) {
            eprintln!("[pony-serve] invalid --data-dir `{}`: {err}", dir.display());
            return 1;
        }
    }
    let store = resolve_session_store(&parsed);
    let mut builder = match AgentRuntimeBuilder::new()
        .session_store(store)
        .recipe(pony_agent_core::agent::recipes::Recipe::interactive_full())
    {
        Ok(b) => b,
        Err(err) => {
            eprintln!("[pony-serve] failed to assemble runtime recipe: {err}");
            return 1;
        }
    };
    let mcp_workspace = parsed.workspace.clone();
    if let Some(ws) = parsed.workspace {
        builder = builder.workspace_root(ws);
    }
    let plane = Arc::new(
        HostControlPlaneBuilder::new()
            .runtime(builder.build())
            .with_default_lease_persistence()
            .with_local_plugins()
            .with_mcp_sources(mcp_workspace)
            .build(),
    );
    install_web_goal_event_observer(Arc::clone(&plane));
    install_web_subagent_event_observer(&plane);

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

    let web_enabled = parsed.web_enabled;
    let no_open = parsed.no_open;
    let is_tls = parsed.tls_cert.is_some() && parsed.tls_key.is_some();
    let prog_label = crate::program_name::program_label(program_name).to_string();

    rt.block_on(async move {
        let handle = match HttpControlPlaneServer::bind(plane, config).await {
            Ok(h) => h,
            Err(err) => {
                eprintln!("[pony-serve] {err}");
                return 1;
            }
        };
        let local = handle.local_addr();
        let scheme = if is_tls { "https" } else { "http" };
        if web_enabled {
            let static_display = if web_embedded {
                "embedded".to_string()
            } else {
                resolved_web_dir
                    .as_ref()
                    .map(|d| d.display().to_string())
                    .unwrap_or_default()
            };
            eprintln!("[pony-serve] listening on {scheme}://{local} (web static={static_display})");
            if let Some(tok) = effective_token.as_deref() {
                let startup_url = format_startup_url_with_scheme(local, tok, is_tls);
                eprintln!("[pony-serve] open URL: {startup_url}");
                if !no_open && !is_ssh_session() {
                    open_browser_best_effort(&startup_url, &prog_label);
                }
            }
        } else {
            eprintln!("[pony-serve] listening on {scheme}://{local}");
        }
        wait_for_shutdown_signal().await;
        eprintln!("[pony-serve] shutting down gracefully...");
        handle.shutdown().await;
        0
    })
}
