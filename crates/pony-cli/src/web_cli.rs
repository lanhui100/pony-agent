//! `pony web` 命令行入口与浏览器自动打开辅助。
//!
//! 相比 `pony serve`（纯 headless JSON/SSE 控制面守护进程），`pony web` 面向交互式本地/远程桌面使用：
//! - 默认绑定 `127.0.0.1:8787`；
//! - 自动托管构建好的前端静态目录（`dist/`，可通过 `--web-dir` 覆写）；
//! - 自动生成 256-bit Launch Token（或读取 `--token` / `PONY_SERVE_TOKEN`）；
//! - 打印带 `#token=<launch_token>` 的可点击访问 URL，并在非 SSH 环境下自动拉起默认浏览器（`--no-open` 可关闭）。

use crate::http_server::{HttpControlPlaneServer, HttpServerConfig};
use crate::serve_cli::{
    resolve_session_store, validate_writable_data_dir, wait_for_shutdown_signal, ServeCliArgs,
};
use pony_agent_core::agent::control_plane::HostControlPlaneBuilder;
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use std::net::IpAddr;

const DEFAULT_SERVE_HOST: &str = "127.0.0.1";
const DEFAULT_SERVE_PORT: u16 = 8787;
use crate::web_auth::generate_launch_token;
use crate::web_static::WebStaticRoot;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// `pony web` 解析后的配置。
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI flag struct mirrors independent boolean CLI flags"
)]
pub struct WebCliArgs {
    pub host: String,
    pub port: u16,
    pub token: Option<String>,
    pub token_from_cli: bool,
    pub web_dir: Option<PathBuf>,
    pub no_open: bool,
    pub cors_origins: Vec<String>,
    pub trust_proxy_proto: bool,
    pub workspace_dir: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub help_requested: bool,
}

impl Default for WebCliArgs {
    fn default() -> Self {
        Self {
            host: DEFAULT_SERVE_HOST.to_string(),
            port: DEFAULT_SERVE_PORT,
            token: None,
            token_from_cli: false,
            web_dir: None,
            no_open: false,
            cors_origins: Vec::new(),
            trust_proxy_proto: false,
            workspace_dir: None,
            data_dir: None,
            tls_cert: None,
            tls_key: None,
            help_requested: false,
        }
    }
}

/// 解析 `pony web` 参数。
pub fn parse_web_cli_args(args: &[String]) -> Result<WebCliArgs, String> {
    parse_web_cli_args_with_program(args, "pony")
}

/// 解析 `pony web` 参数（支持自定义程序名）。
pub fn parse_web_cli_args_with_program(
    args: &[String],
    program: &str,
) -> Result<WebCliArgs, String> {
    let mut parsed = WebCliArgs::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let (flag, inline_val) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (arg, None),
        };
        match flag {
            "-h" | "--help" => {
                parsed.help_requested = true;
                return Ok(parsed);
            }
            "--no-open" => {
                parsed.no_open = true;
                i += 1;
            }
            "--trust-proxy-proto" => {
                parsed.trust_proxy_proto = true;
                i += 1;
            }
            "--host" => {
                let val = take_value(args, &mut i, inline_val, "--host")?;
                if val.trim().is_empty() {
                    return Err("--host requires a non-empty IP address".to_string());
                }
                parsed.host = val.trim().to_string();
            }
            "--port" => {
                let val = take_value(args, &mut i, inline_val, "--port")?;
                let port: u16 = val
                    .trim()
                    .parse()
                    .map_err(|_| format!("invalid --port value: '{val}' (expected 0..=65535)"))?;
                parsed.port = port;
            }
            "--token" => {
                let val = take_value(args, &mut i, inline_val, "--token")?;
                if val.trim().is_empty() {
                    return Err("--token requires a non-empty value".to_string());
                }
                parsed.token = Some(val.trim().to_string());
                parsed.token_from_cli = true;
            }
            "--web-dir" => {
                let val = take_value(args, &mut i, inline_val, "--web-dir")?;
                if val.trim().is_empty() {
                    return Err("--web-dir requires a non-empty path".to_string());
                }
                parsed.web_dir = Some(PathBuf::from(val.trim()));
            }
            "--workspace" | "-C" => {
                let val = take_value(args, &mut i, inline_val, flag)?;
                if val.trim().is_empty() {
                    return Err(format!("{flag} requires a non-empty directory path"));
                }
                parsed.workspace_dir = Some(PathBuf::from(val.trim()));
            }
            "--data-dir" => {
                let val = take_value(args, &mut i, inline_val, "--data-dir")?;
                if val.trim().is_empty() {
                    return Err("--data-dir requires a non-empty directory path".to_string());
                }
                parsed.data_dir = Some(PathBuf::from(val.trim()));
            }
            "--cors-origin" => {
                let val = take_value(args, &mut i, inline_val, "--cors-origin")?;
                let origin = validate_cors_origin(val.trim())?;
                parsed.cors_origins.push(origin);
            }
            "--tls-cert" => {
                let val = take_value(args, &mut i, inline_val, "--tls-cert")?;
                if val.trim().is_empty() {
                    return Err("--tls-cert requires a non-empty file path".to_string());
                }
                parsed.tls_cert = Some(PathBuf::from(val.trim()));
            }
            "--tls-key" => {
                let val = take_value(args, &mut i, inline_val, "--tls-key")?;
                if val.trim().is_empty() {
                    return Err("--tls-key requires a non-empty file path".to_string());
                }
                parsed.tls_key = Some(PathBuf::from(val.trim()));
            }
            other => {
                return Err(format!(
                    "unknown argument for `{program} web`: {other} (run `{program} web --help` for usage)"
                ));
            }
        }
    }

    if parsed.token.is_none() {
        if let Ok(env_token) = std::env::var("PONY_SERVE_TOKEN") {
            let trimmed = env_token.trim().to_string();
            if trimmed.is_empty() {
                return Err("PONY_SERVE_TOKEN is set but empty".to_string());
            }
            parsed.token = Some(trimmed);
        }
    }
    if parsed.token_from_cli {
        eprintln!(
            "[{program}-web] warning: --token on command line may be visible in process list; prefer PONY_SERVE_TOKEN or auto-generated token"
        );
    }

    match (&parsed.tls_cert, &parsed.tls_key) {
        (Some(_), None) => return Err("--tls-cert requires --tls-key".to_string()),
        (None, Some(_)) => return Err("--tls-key requires --tls-cert".to_string()),
        _ => {}
    }
    Ok(parsed)
}

pub(crate) fn validate_cors_origin(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.contains('*') || raw.chars().any(char::is_control) {
        return Err(format!(
            "invalid --cors-origin '{raw}': must be an explicit http(s):// origin without wildcards"
        ));
    }
    let parsed = url::Url::parse(raw).map_err(|_| {
        format!("invalid --cors-origin '{raw}': must be a valid http(s):// origin URL")
    })?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(format!(
            "invalid --cors-origin '{raw}': scheme must be http or https"
        ));
    }
    if parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || (parsed.path() != "/" && !parsed.path().is_empty())
    {
        return Err(format!(
            "invalid --cors-origin '{raw}': origin must not contain userinfo, path, query, or fragment"
        ));
    }
    Ok(raw.trim_end_matches('/').to_string())
}

fn take_value<'a>(
    args: &'a [String],
    idx: &mut usize,
    inline: Option<&'a str>,
    flag: &str,
) -> Result<&'a str, String> {
    if let Some(val) = inline {
        *idx += 1;
        Ok(val)
    } else {
        *idx += 1;
        let val = args
            .get(*idx)
            .ok_or_else(|| format!("{flag} requires a value"))?;
        *idx += 1;
        Ok(val.as_str())
    }
}

/// 探测是否处于 SSH 远程会话（SSH 下默认跳过本机弹窗打开浏览器）。
#[must_use]
pub fn is_ssh_session() -> bool {
    std::env::var_os("SSH_CONNECTION").is_some()
        || std::env::var_os("SSH_TTY").is_some()
        || std::env::var_os("SSH_CLIENT").is_some()
}

/// 生成启动访问 URL（使用 `#token=` fragment，避免经 HTTP 请求头或代理日志泄露）。
#[must_use]
pub fn format_startup_url(addr: SocketAddr, launch_token: &str) -> String {
    format_startup_url_with_scheme(addr, launch_token, false)
}

/// 生成带协议方案（`http` / `https`）的启动访问 URL。
#[must_use]
#[expect(clippy::fn_params_excessive_bools, reason = "explicit TLS scheme flag")]
pub fn format_startup_url_with_scheme(
    addr: SocketAddr,
    launch_token: &str,
    is_tls: bool,
) -> String {
    let scheme = if is_tls { "https" } else { "http" };
    let host_str = match addr.ip() {
        std::net::IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_string(),
        std::net::IpAddr::V6(ip) if ip.is_unspecified() => "[::1]".to_string(),
        std::net::IpAddr::V6(ip) => format!("[{ip}]"),
        std::net::IpAddr::V4(ip) => ip.to_string(),
    };
    format!(
        "{scheme}://{host_str}:{}/#token={launch_token}",
        addr.port()
    )
}

/// 跨平台尽力打开默认浏览器（失败时仅打印提示，不中断服务）。
pub fn open_browser_best_effort(url: &str, program: &str) {
    #[cfg(target_os = "macos")]
    let spawn_res = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let spawn_res = std::process::Command::new("cmd")
        .args(["/C", "start", "", url])
        .spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let spawn_res = std::process::Command::new("xdg-open").arg(url).spawn();

    if let Err(err) = spawn_res {
        eprintln!(
            "[{program}-web] could not launch browser automatically ({err}); open the URL manually."
        );
    }
}

/// 前端静态资源来源：本地目录或编译期内嵌产物。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebStaticSource {
    Directory(PathBuf),
    Embedded,
}

/// 解析前端静态资源来源（依次检查 `--web-dir`、`PONY_WEB_DIR`、可执行文件旁 `dist`、编译期内嵌产物、当前目录 `./dist`）。
pub fn resolve_web_static_source(explicit: Option<&Path>) -> Result<WebStaticSource, String> {
    if let Some(dir) = explicit {
        return Ok(WebStaticSource::Directory(dir.to_path_buf()));
    }
    if let Ok(env_dir) = std::env::var("PONY_WEB_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return Ok(WebStaticSource::Directory(PathBuf::from(trimmed)));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let sibling = parent.join("dist");
            if sibling.join("index.html").is_file() {
                return Ok(WebStaticSource::Directory(sibling));
            }
        }
    }
    if WebStaticRoot::has_embedded_assets() {
        return Ok(WebStaticSource::Embedded);
    }
    let cwd_dist = PathBuf::from("dist");
    if cwd_dist.join("index.html").is_file() {
        return Ok(WebStaticSource::Directory(cwd_dist));
    }
    Err(
        "could not locate frontend dist/ directory (missing index.html) and no embedded frontend assets are bundled; run `npm run build` or pass --web-dir <path>"
            .to_string(),
    )
}

/// 解析默认前端构建产物目录（依次检查 `--web-dir`、`PONY_WEB_DIR`、当前目录 `./dist`、可执行文件旁 `dist`）。
pub fn resolve_web_static_dir(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(dir) = explicit {
        return Ok(dir.to_path_buf());
    }
    if let Ok(env_dir) = std::env::var("PONY_WEB_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    let cwd_dist = PathBuf::from("dist");
    if cwd_dist.join("index.html").is_file() {
        return Ok(cwd_dist);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let sibling = parent.join("dist");
            if sibling.join("index.html").is_file() {
                return Ok(sibling);
            }
        }
    }
    Err(
        "could not locate frontend dist/ directory (missing index.html); run `npm run build` or pass --web-dir <path>"
            .to_string(),
    )
}

/// 若命令为 `pony web ...`，直接执行并返回退出码；否则返回 `None`。
#[must_use]
pub fn run_web_subcommand_if_requested(argv: &[String], program_name: &str) -> Option<i32> {
    if argv.get(1).map(String::as_str) != Some("web") {
        return None;
    }
    Some(run_web_mode(&argv[2..], program_name))
}

/// 启动 `pony web` 同源 HTTP + SPA 服务，阻塞直到收到 `SIGINT`/`SIGTERM`。
pub fn run_web_mode(args: &[String], program: &str) -> i32 {
    let parsed = match parse_web_cli_args_with_program(args, program) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("[{program}-web] error: {err}");
            return 2;
        }
    };
    if parsed.help_requested {
        print_web_help(program);
        return 0;
    }
    let _observability = crate::entry::install_host_observability("web", crate::entry::HostLogTarget::Standard);

    let Ok(host_ip) = parsed.host.parse::<IpAddr>() else {
        eprintln!(
            "[{program}-web] error: invalid --host IP address '{}'",
            parsed.host
        );
        return 2;
    };
    let bind_addr = SocketAddr::new(host_ip, parsed.port);
    let launch_token = parsed.token.unwrap_or_else(generate_launch_token);

    let web_source = match resolve_web_static_source(parsed.web_dir.as_deref()) {
        Ok(source) => source,
        Err(err) => {
            eprintln!("[{program}-web] error: {err}");
            return 2;
        }
    };
    let (web_dir, web_embedded, web_static_display) = match &web_source {
        WebStaticSource::Directory(dir) => {
            if let Err(err) = WebStaticRoot::resolve(dir) {
                eprintln!("[{program}-web] error: {err}");
                return 2;
            }
            (Some(dir.clone()), false, dir.display().to_string())
        }
        WebStaticSource::Embedded => {
            if let Err(err) = WebStaticRoot::embedded() {
                eprintln!("[{program}-web] error: {err}");
                return 2;
            }
            (None, true, "embedded".to_string())
        }
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("[{program}-web] failed to start tokio runtime: {err}");
            return 1;
        }
    };

    runtime.block_on(async move {
        let resolved_data_dir = resolve_web_data_dir(parsed.data_dir.as_deref());
        if let Some(dir) = resolved_data_dir.as_ref() {
            if let Err(err) = validate_writable_data_dir(dir) {
                eprintln!("[{program}-web] invalid --data-dir `{}`: {err}", dir.display());
                return 1;
            }
        }
        let serve_shim = ServeCliArgs {
            data_dir: resolved_data_dir,
            ..ServeCliArgs::default()
        };
        let store = resolve_session_store(&serve_shim);
        let mut builder = match AgentRuntimeBuilder::new()
            .session_store(store)
            .recipe(pony_agent_core::agent::recipes::Recipe::interactive_full())
        {
            Ok(b) => b,
            Err(err) => {
                eprintln!("[{program}-web] failed to initialize runtime recipe: {err}");
                return 1;
            }
        };
        let mcp_workspace = parsed.workspace_dir.clone();
        if let Some(ws) = parsed.workspace_dir.clone() {
            builder = builder.workspace_root(ws);
        }
        let control_plane = std::sync::Arc::new(
            HostControlPlaneBuilder::new()
                .runtime(builder.build())
                .with_default_lease_persistence()
                .with_local_plugins()
                .with_mcp_sources(mcp_workspace)
                .build(),
        );
        install_web_goal_event_observer(std::sync::Arc::clone(&control_plane));
        install_web_subagent_event_observer(&control_plane);
        let cfg = HttpServerConfig {
            bind_addr,
            ..HttpServerConfig::loopback(parsed.port)
        }
        .with_bearer_token(Some(launch_token.clone()))
        .with_web_dir(web_dir)
        .with_web_embedded(web_embedded)
        .with_fs_root(parsed.workspace_dir.clone())
        .with_cors_origins(parsed.cors_origins)
        .with_trust_proxy_proto(parsed.trust_proxy_proto)
        .with_tls_paths(parsed.tls_cert.clone(), parsed.tls_key.clone());

        let handle = match HttpControlPlaneServer::bind(control_plane, cfg).await {
            Ok(h) => h,
            Err(err) => {
                eprintln!("[{program}-web] failed to bind HTTP server: {err}");
                return 1;
            }
        };

        let local = handle.local_addr();
        let is_tls = parsed.tls_cert.is_some() && parsed.tls_key.is_some();
        let scheme = if is_tls { "https" } else { "http" };
        let startup_url = format_startup_url_with_scheme(local, &launch_token, is_tls);
        eprintln!("[{program}-web] listening on {scheme}://{local} (static={web_static_display})");
        if !local.ip().is_loopback() && !is_tls {
            eprintln!(
                "[{program}-web] warning: bound to non-loopback address over plain HTTP; place behind HTTPS/TLS reverse proxy or Tailscale/SSH tunnel"
            );
        }
        eprintln!("[{program}-web] open URL: {startup_url}");

        if !parsed.no_open && !is_ssh_session() {
            open_browser_best_effort(&startup_url, program);
        } else if !parsed.no_open && is_ssh_session() {
            eprintln!("[{program}-web] SSH session detected; skipping auto browser launch.");
        }

        wait_for_shutdown_signal().await;
        eprintln!("[{program}-web] shutdown signal received, draining connections...");
        handle.shutdown().await;
        eprintln!("[{program}-web] stopped cleanly.");
        0
    })
}

/// 解析 `pony web` 的会话持久化目录：仅使用显式 `--data-dir`，不回退到 `--workspace`（避免把 `serve-sessions.db` 写入用户代码仓库）。
#[must_use]
pub fn resolve_web_data_dir(data_dir: Option<&Path>) -> Option<PathBuf> {
    data_dir.map(Path::to_path_buf)
}

/// 注册子智能体流式事件观察者，使子智能体/队友会话增量通过同一条事件总线推向 Web SSE/WS（对齐桌面端 `src-tauri/src/lib.rs`）。
pub fn install_web_subagent_event_observer(
    plane: &std::sync::Arc<pony_agent_core::agent::control_plane::HostControlPlane>,
) {
    let sink = std::sync::Arc::new(crate::web_rpc_stream::WebTurnEventSink::new(
        std::sync::Arc::clone(plane),
        String::new(),
    ));
    plane.with_team_registry(|| {
        pony_agent_core::agent::subagent_runtime::set_subagent_event_observer(sink);
    });
}

pub(crate) fn install_web_goal_event_observer(
    plane: std::sync::Arc<pony_agent_core::agent::control_plane::HostControlPlane>,
) {
    use pony_agent_core::agent::goal::{install_goal_event_observer, GoalEvent};
    use pony_protocol::attention::EventAttentionTier;
    use serde_json::json;

    install_goal_event_observer(std::sync::Arc::new(move |event: &GoalEvent| match event {
        GoalEvent::Changed { goal } => {
            let payload = json!({
                "goalId": goal.id,
                "sessionId": goal.session_id,
                "phase": goal.phase,
                "activation": goal.activation,
                "revision": goal.revision,
                "roundsStarted": goal.rounds_started,
                "maxGoalRounds": goal.max_goal_rounds,
            });
            plane.event_bus().publish_control_event(
                &goal.session_id,
                "goal://changed",
                &format!("goal:{}:r{}", goal.id, goal.revision),
                EventAttentionTier::Milestone,
                &payload,
            );
        }
        GoalEvent::RoundStarted { goal } => {
            let payload = json!({
                "goalId": goal.id,
                "round": goal.rounds_started,
                "maxRounds": goal.max_goal_rounds,
                "status": "started",
            });
            plane.event_bus().publish_control_event(
                &goal.session_id,
                "goal://round",
                &format!("goal:{}:round-{}", goal.id, goal.rounds_started),
                EventAttentionTier::Milestone,
                &payload,
            );
        }
        GoalEvent::Cleared {
            session_id,
            goal_id,
        } => {
            let payload = json!({
                "sessionId": session_id,
                "goalId": goal_id,
            });
            plane.event_bus().publish_control_event(
                session_id,
                "goal://cleared",
                &format!("goal:{}:cleared", goal_id.as_deref().unwrap_or("none")),
                EventAttentionTier::Milestone,
                &payload,
            );
        }
        GoalEvent::RoundsStopped {
            session_id,
            goal_id,
            reason_code,
            visible_line,
            rounds_started,
            max_rounds,
            consecutive_failures,
        } => {
            let payload = json!({
                "sessionId": session_id,
                "goalId": goal_id,
                "reason": reason_code,
                "visibleLine": visible_line,
                "roundsStarted": rounds_started,
                "maxRounds": max_rounds,
                "consecutiveFailures": consecutive_failures,
            });
            plane.event_bus().publish_control_event(
                session_id,
                "goal://rounds_stopped",
                &format!("goal:{goal_id}:stopped-{rounds_started}-{consecutive_failures}"),
                EventAttentionTier::Decision,
                &payload,
            );
        }
    }));
}

fn print_web_help(program: &str) {
    println!(
        "\
{program} web — Start the Pony Agent Web UI + HTTP/SSE server

USAGE:
    {program} web [OPTIONS]

OPTIONS:
    --host <IP>              Bind address (default: {DEFAULT_SERVE_HOST})
    --port <PORT>            TCP port (default: {DEFAULT_SERVE_PORT})
    --token <TOKEN>          Override auto-generated launch token (or set PONY_SERVE_TOKEN)
    --web-dir <DIR>          Path to built frontend dist/ directory (or set PONY_WEB_DIR)
    --workspace, -C <DIR>    Working directory for agent sessions (default: current directory)
    --data-dir <DIR>         Override persistent data directory for session storage
    --no-open                Do not automatically open the browser on startup
    --cors-origin <ORIGIN>   Allow an explicit CORS origin (repeatable; wildcards rejected)
    --trust-proxy-proto      Trust X-Forwarded-Proto: https from loopback reverse proxy
  --tls-cert <PATH>          PEM certificate chain for native HTTPS/TLS (requires --tls-key)
  --tls-key <PATH>           PEM private key for native HTTPS/TLS (requires --tls-cert)
    -h, --help               Print this help message"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_web_cli_args_accepts_all_flags() {
        let args: Vec<String> = [
            "--host",
            "0.0.0.0",
            "--port=9090",
            "--web-dir",
            "/tmp/dist",
            "--no-open",
            "--cors-origin",
            "https://web.example.com/",
            "--trust-proxy-proto",
            "-C",
            "/tmp/work",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        let parsed = parse_web_cli_args(&args).unwrap();
        assert_eq!(parsed.host, "0.0.0.0");
        assert_eq!(parsed.port, 9090);
        assert_eq!(parsed.web_dir, Some(PathBuf::from("/tmp/dist")));
        assert!(parsed.no_open);
        assert_eq!(parsed.cors_origins, vec!["https://web.example.com"]);
        assert!(parsed.trust_proxy_proto);
        assert_eq!(parsed.workspace_dir, Some(PathBuf::from("/tmp/work")));
    }

    #[test]
    fn parse_web_cli_args_rejects_invalid_cors_origin() {
        for bad in [
            "*",
            "https://*",
            "https://",
            "http://example.com/subpath",
            "ftp://example.com",
        ] {
            let args = vec!["--cors-origin".to_string(), bad.to_string()];
            assert!(
                parse_web_cli_args(&args).is_err(),
                "expected error for {bad}"
            );
        }
    }

    #[test]
    fn parse_web_cli_args_help_returns_immediately() {
        let args = vec!["--help".to_string()];
        let parsed = parse_web_cli_args(&args).unwrap();
        assert!(parsed.help_requested);
    }

    #[test]
    fn ssh_detection_and_startup_url_work() {
        let addr: SocketAddr = "0.0.0.0:8787".parse().unwrap();
        let url = format_startup_url(addr, "deadbeef");
        assert_eq!(url, "http://127.0.0.1:8787/#token=deadbeef");
    }

    #[test]
    fn parse_web_cli_args_handles_tls_flags_xor_and_https_url() {
        let ok = parse_web_cli_args(&[
            "--tls-cert".to_string(),
            "/tmp/cert.pem".to_string(),
            "--tls-key=/tmp/key.pem".to_string(),
        ])
        .expect("paired tls flags should succeed");
        assert_eq!(ok.tls_cert, Some(PathBuf::from("/tmp/cert.pem")));
        assert_eq!(ok.tls_key, Some(PathBuf::from("/tmp/key.pem")));

        assert!(parse_web_cli_args(&["--tls-cert".to_string(), "/tmp/c.pem".to_string()]).is_err());
        assert!(parse_web_cli_args(&["--tls-key".to_string(), "/tmp/k.pem".to_string()]).is_err());
        assert!(parse_web_cli_args(&["--tls-cert=".to_string()]).is_err());

        let addr: SocketAddr = "0.0.0.0:8443".parse().unwrap();
        assert_eq!(
            format_startup_url_with_scheme(addr, "tok", true),
            "https://127.0.0.1:8443/#token=tok"
        );
    }
}
