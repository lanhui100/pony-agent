//! CLI 参数与配置子命令（`pony models` 等）的纯解析与执行核心。
//!
//! 归属库模块（`pony_agent_core::cli`）而非 `src/bin/cli.rs`：
//! 使验收测试（`tests/cli_acceptance.rs`）与 `bin/cli.rs` 通过公共库契约耦合，
//! 不再用 `#[path = "../src/bin/cli.rs"]` 触发 bin-as-module 死代码掩蔽。

pub mod acp_server;
pub mod entry;
pub mod format_text;
pub mod headless_json;
pub mod http_server;
pub mod invocation_mode;
pub mod node_cli;
pub mod node_hub_http;
pub mod plugin_cli;
pub mod pony_http_adapter;
pub mod program_name;
pub mod provider_preflight;
pub mod serve_cli;
pub mod web_auth;
pub mod web_cli;
pub mod web_fs;
pub mod web_hardening;
pub mod web_rpc;
pub mod web_rpc_domain;
pub mod web_rpc_stream;
pub mod web_static;
pub mod web_ws;

use pony_agent_core::agent::config::ProviderRegistryStore;
use pony_agent_core::agent::headless::{HeadlessOptions, OutputFormat, PermissionMode};
use pony_agent_core::agent::model_window::{
    list_context_windows, parse_context_window_input, set_context_window, ModelContextWindow,
};
use std::path::PathBuf;
use std::str::FromStr;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubCommand {
    Run,
    Init,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCommand {
    Clear,
    Compact,
    Mode(String),
    Help,
    Exit,
    Unknown(String),
}

impl SlashCommand {
    pub fn parse(input: &str) -> Option<Self> {
        let trimmed = input.trim();
        if !trimmed.starts_with('/') {
            return None;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or_default();
        let rest = parts.next().map(str::trim).unwrap_or_default();
        match cmd {
            "/clear" if rest.is_empty() => Some(Self::Clear),
            "/compact" if rest.is_empty() => Some(Self::Compact),
            "/mode" => Some(Self::Mode(rest.to_string())),
            "/help" if rest.is_empty() => Some(Self::Help),
            "/exit" | "/quit" if rest.is_empty() => Some(Self::Exit),
            _ => Some(Self::Unknown(trimmed.to_string())),
        }
    }
}

/// `--timeout` / `--timeout-secs` 上限（30d = 2,592,000s）。超出即用法错误（exit 2）：无上限的预算不可兑现。
pub const MAX_TIMEOUT_SECS: u64 = pony_protocol::execution_policy::MAX_HUMAN_DURATION_SECS;
/// `--max-tool-hops` CLI 上限（1000，位于核心 `pony_agent_core::agent::runtime::limits::MAX_ALLOWED_TOOL_HOPS_PER_TURN` (4096) 上限之内）。
pub const MAX_CLI_TOOL_HOPS: usize = 1_000;

#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI 参数结构体承载多个独立布尔开关与显式传参标记"
)]
pub struct CliArgs {
    pub subcommand: SubCommand,
    pub prompt: Option<String>,
    /// 显式指定的注册表 provider id（`--provider <id>`）；`None` 时按注册表默认或网关兜底解析。
    pub provider: Option<String>,
    pub model: String,
    /// 用户是否显式传入了 `-m`/`--model`（用于区分「覆盖注册表默认模型」与「未指定」）。
    pub model_explicit: bool,
    pub gateway_url: String,
    /// 用户是否显式传入了 `-g`/`--gateway`（显式网关覆盖优先于注册表默认选择）。
    pub gateway_explicit: bool,
    pub api_key: Option<String>,
    /// 用户是否显式传入了 `--key`/`--api-key`（显式密钥覆盖优先于注册表默认选择）。
    pub api_key_explicit: bool,
    pub workspace: PathBuf,
    pub continue_last: bool,
    pub resume_session_id: Option<String>,
    /// 契约 C1：输出形态（默认 `text`，与基线逐字节兼容）。
    pub output_format: OutputFormat,
    /// 契约 C3：结果封套落盘路径（`None` ⇒ 不落盘）。
    pub result_json_path: Option<PathBuf>,
    /// 契约 C4：审批档位（默认 `ReadOnly`，fail-closed）。
    pub permission_mode: PermissionMode,
    /// 用户是否**显式**给了 `--permission-mode`（裁定 B4：`text` 模式未显式给出时
    /// 传 `None` 以保持向后兼容；`jsonl`/`sse` 模式则始终使用解析出的档位）。
    pub permission_mode_explicit: bool,
    /// 契约 C5：有界执行预算（秒）；`None` ⇒ 无界。
    pub timeout_secs: Option<u64>,
    /// Wave 4a：`--non-interactive` 显式强制进入无头非交互模式。
    pub non_interactive: bool,
    /// Wave 4a：`--allowed-tools` 工具白名单（逗号分隔或重复传入）；`None` 表示不收窄白名单。
    pub allowed_tools: Option<Vec<pony_protocol::execution_policy::ToolSpecPattern>>,
    /// Wave 4a：`--disallowed-tools` 工具黑名单（逗号分隔或重复传入，优先生效）。
    pub disallowed_tools: Vec<pony_protocol::execution_policy::ToolSpecPattern>,
    /// Wave 4a：`--max-tool-hops` 单轮最大工具调用跳数上限（映射到 `ExecutionBudget.max_tool_hops`）。
    pub max_tool_hops: Option<usize>,
    /// Harness 模式显式覆盖（`--harness-mode standard|minimal` 或 `--minimal`）；`None` 沿用会话/全局设置。
    pub harness_mode: Option<pony_protocol::harness_mode::HarnessMode>,
    /// `-v` / `--verbose`：展开完整工具输出并将诊断日志输出到 stderr。
    pub verbose: bool,
    /// `-q` / `--quiet`：静默非错误诊断日志与启动横幅（抑制 stderr 过程噪声）。
    pub quiet: bool,
    /// `--no-persist`：使用内存态会话与图状态存储，不向 `~/.pony-agent/cli-state` 落盘，仍保留只读配置/技能。
    pub no_persist: bool,
    /// `-h` / `--help`：打印用法后以 Success(0) 退出。
    pub help_requested: bool,
}

impl Default for CliArgs {
    fn default() -> Self {
        // 网关 key 解析链（env > env 别名 > 遗留 ponyllm.toml）单源在 pony-provider：
        // 与 TUI 共用同一条链，避免两个 bin 同机同配置拿到不同的 key。
        let env_key = pony_agent_core::agent::config::gateway_api_key_from_env_or_legacy_config();

        let env_gateway = std::env::var("PONYLLM_GATEWAY_URL")
            .unwrap_or_else(|_| "http://10.42.0.67:8080".to_string());

        let current_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let canonical_workspace = std::fs::canonicalize(&current_dir).unwrap_or(current_dir);

        let headless_defaults = HeadlessOptions::default();
        Self {
            subcommand: SubCommand::Run,
            prompt: None,
            provider: None,
            model: "gemini-3.8-flash".to_string(),
            model_explicit: false,
            gateway_url: env_gateway,
            gateway_explicit: false,
            api_key: env_key,
            api_key_explicit: false,
            workspace: canonical_workspace,
            continue_last: false,
            resume_session_id: None,
            output_format: headless_defaults.output_format,
            result_json_path: headless_defaults.result_json_path,
            permission_mode: headless_defaults.permission_mode,
            permission_mode_explicit: false,
            timeout_secs: headless_defaults.timeout_secs,
            non_interactive: false,
            allowed_tools: None,
            disallowed_tools: Vec::new(),
            max_tool_hops: None,
            harness_mode: None,
            verbose: std::env::var("PONY_CLI_VERBOSE").ok().is_some_and(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            }),
            quiet: false,
            no_persist: false,
            help_requested: false,
        }
    }
}

pub fn parse_cli_args(args: &[String]) -> Result<CliArgs, String> {
    let mut config = CliArgs::default();
    let mut idx = 1;

    if idx < args.len() && args[idx] == "init" {
        config.subcommand = SubCommand::Init;
        idx += 1;
    }

    while idx < args.len() {
        match args[idx].as_str() {
            "-p" | "--prompt" => {
                idx += 1;
                if idx >= args.len() {
                    return Err("--prompt requires a value".to_string());
                }
                config.prompt = Some(args[idx].clone());
            }
            "--provider" => {
                idx += 1;
                if idx >= args.len() {
                    return Err("--provider requires a value".to_string());
                }
                let trimmed = args[idx].trim();
                if trimmed.is_empty() {
                    return Err("--provider requires a non-empty value".to_string());
                }
                config.provider = Some(trimmed.to_string());
            }
            "-m" | "--model" => {
                idx += 1;
                if idx >= args.len() {
                    return Err("--model requires a value".to_string());
                }
                config.model.clone_from(&args[idx]);
                config.model_explicit = true;
            }
            "-g" | "--gateway" => {
                idx += 1;
                if idx >= args.len() {
                    return Err("--gateway requires a value".to_string());
                }
                config.gateway_url.clone_from(&args[idx]);
                config.gateway_explicit = true;
            }
            "-w" | "--workspace" => {
                idx += 1;
                if idx >= args.len() {
                    return Err("--workspace requires a value".to_string());
                }
                let raw_path = PathBuf::from(&args[idx]);
                config.workspace = std::fs::canonicalize(&raw_path).unwrap_or(raw_path);
            }
            "-c" | "--continue" => {
                config.continue_last = true;
            }
            "-r" | "--resume" => {
                idx += 1;
                if idx >= args.len() {
                    return Err("--resume requires a session ID".to_string());
                }
                config.resume_session_id = Some(args[idx].clone());
            }
            "--key" | "--api-key" => {
                idx += 1;
                if idx >= args.len() {
                    return Err("--api-key requires a value".to_string());
                }
                config.api_key = Some(args[idx].clone());
                config.api_key_explicit = true;
            }
            // ---- wave-59 headless 交付形态参数（契约 C1/C3/C4/C5）----
            "--output-format" => {
                idx += 1;
                if idx >= args.len() {
                    return Err(
                        "--output-format requires a value (text|json|jsonl|sse)".to_string()
                    );
                }
                config.output_format = OutputFormat::from_str(&args[idx]).map_err(|err| {
                    format!("{err}（非法 --output-format 必须被拒绝，不得静默退化为 text）")
                })?;
            }
            "--result-json" => {
                idx += 1;
                if idx >= args.len() {
                    return Err("--result-json requires a path".to_string());
                }
                config.result_json_path = Some(PathBuf::from(&args[idx]));
            }
            "--permission-mode" | "--timeout" | "--timeout-secs" | "--non-interactive"
            | "--allowed-tools" | "--disallowed-tools" | "--max-tool-hops" => {
                parse_policy_and_budget_flag(args, &mut idx, &mut config)?;
            }
            "--harness-mode" => {
                idx += 1;
                if idx >= args.len() {
                    return Err("--harness-mode requires a value (standard|minimal)".to_string());
                }
                let raw = &args[idx];
                let parsed = pony_protocol::harness_mode::HarnessMode::parse_str(raw).ok_or_else(
                    || {
                        format!(
                            "invalid value `{raw}` for --harness-mode: expected `standard` or `minimal`"
                        )
                    },
                )?;
                config.harness_mode = Some(parsed);
            }
            "--minimal" => {
                config.harness_mode = Some(pony_protocol::harness_mode::HarnessMode::Minimal);
            }
            "-v" | "--verbose" => {
                config.verbose = true;
                config.quiet = false;
            }
            "-q" | "--quiet" => {
                config.quiet = true;
                config.verbose = false;
            }
            "--no-persist" => {
                config.no_persist = true;
            }
            "-h" | "--help" => {
                config.help_requested = true;
            }
            arg if arg.starts_with('-') => {
                return Err(format!("unknown argument: {arg}"));
            }
            arg => {
                if config.prompt.is_none() {
                    config.prompt = Some(arg.to_string());
                }
            }
        }
        idx += 1;
    }
    if config.provider.is_some() && (config.gateway_explicit || config.api_key_explicit) {
        return Err(
            "--provider cannot be combined with --gateway or --api-key (choose either registry provider or explicit gateway override)".to_string(),
        );
    }
    if config.no_persist && (config.continue_last || config.resume_session_id.is_some()) {
        return Err(
            "--no-persist 不能与 -c/--continue 或 -r/--resume 同时使用（内存态无历史会话可恢复）"
                .to_string(),
        );
    }

    Ok(config)
}

/// 取 `--flag <value>` 的值（缺失或后面又是另一个 flag ⇒ None）。
pub fn flag_value(args: &[String], flag: &str) -> Option<String> {
    let index = args.iter().position(|arg| arg == flag)?;
    let value = args.get(index + 1)?;
    if value.starts_with("--") {
        return None;
    }
    Some(value.clone())
}

/// `pony models` 的解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelsCommand {
    List {
        provider: Option<String>,
    },
    SetWindow {
        provider: String,
        model: String,
        /// `None` = 清除声明（恢复跟随能力预设）。
        window: Option<u32>,
    },
}

/// 解析 `pony models ...`：`Ok(None)` = 这不是 models 子命令。
///
/// 拆成纯函数是为了可测（入口只负责取 argv → 执行 → 打印 → 退出码），
/// 参数错误的文案与「缺哪个参数」也能被用例钉住。
pub fn parse_models_command(args: &[String]) -> Result<Option<ModelsCommand>, String> {
    if args.get(1).map(String::as_str) != Some("models") {
        return Ok(None);
    }
    match args.get(2).map(String::as_str) {
        Some("list") => Ok(Some(ModelsCommand::List {
            provider: flag_value(args, "--provider"),
        })),
        Some("set-window") => {
            let provider = flag_value(args, "--provider").ok_or("缺少 --provider")?;
            let model = flag_value(args, "--model").ok_or("缺少 --model")?;
            let raw = flag_value(args, "--window").ok_or("缺少 --window")?;
            let window = parse_context_window_input(&raw)?;
            Ok(Some(ModelsCommand::SetWindow {
                provider,
                model,
                window,
            }))
        }
        Some(other) => Err(format!("未知的 models 子命令：{other}")),
        None => Err("models 需要子命令（list | set-window）".to_string()),
    }
}

/// 单条模型的窗口报告：`declaredContextWindowTokens`（磁盘事实）与 `contextWindowTokens`
/// （生效值）必须并列，否则「这个数是不是我填的」在 CLI 上无从判断。不含任何密钥。
fn model_window_report(entry: &ModelContextWindow) -> serde_json::Value {
    serde_json::json!({
        "providerId": entry.provider_id,
        "providerName": entry.provider_name,
        "modelId": entry.model_id,
        "modelName": entry.model_name,
        "model": entry.model,
        "capabilityPreset": entry.preset,
        "declaredContextWindowTokens": entry.declared,
        "contextWindowTokens": entry.effective,
        "source": if entry.declared.is_some() { "declared" } else { "preset" },
    })
}

/// 执行解析后的命令，返回要打印的报告行（调用方负责输出）。
pub fn execute_models_command(
    store: &ProviderRegistryStore,
    command: &ModelsCommand,
) -> Result<Vec<serde_json::Value>, String> {
    match command {
        ModelsCommand::List { provider } => {
            let resolved_provider = provider.as_deref().map(|raw| {
                provider_preflight::resolve_provider_alias(&store.load_view(), raw)
                    .unwrap_or_else(|_| raw.to_string())
            });
            Ok(list_context_windows(store)
                .iter()
                .filter(|entry| {
                    resolved_provider
                        .as_deref()
                        .is_none_or(|wanted| entry.provider_id == wanted)
                })
                .map(model_window_report)
                .collect())
        }
        ModelsCommand::SetWindow {
            provider,
            model,
            window,
        } => {
            let resolved_provider =
                provider_preflight::resolve_provider_alias(&store.load_view(), provider)
                    .unwrap_or_else(|_| provider.clone());
            let entry = set_context_window(store, &resolved_provider, model, *window)?;
            Ok(vec![model_window_report(&entry)])
        }
    }
}

fn parse_policy_and_budget_flag(
    args: &[String],
    idx: &mut usize,
    config: &mut CliArgs,
) -> Result<(), String> {
    match args[*idx].as_str() {
        "--permission-mode" => {
            *idx += 1;
            if *idx >= args.len() {
                return Err(
                    "--permission-mode requires a value (read-only|deny|workspace-write|full-access)"
                        .to_string(),
                );
            }
            config.permission_mode = PermissionMode::from_str(&args[*idx])?;
            config.permission_mode_explicit = true;
        }
        "--timeout" => {
            *idx += 1;
            if *idx >= args.len() {
                return Err(
                    "--timeout requires a duration (e.g. 30s, 30m, 2h, 1d, 1h30m, or seconds)"
                        .to_string(),
                );
            }
            let raw = &args[*idx];
            let secs = pony_protocol::execution_policy::parse_human_duration_secs(raw)
                .map_err(|err| format!("invalid value `{raw}` for --timeout: {err}"))?;
            config.timeout_secs = Some(secs);
        }
        "--timeout-secs" => {
            *idx += 1;
            if *idx >= args.len() {
                return Err("--timeout-secs requires a whole number of seconds".to_string());
            }
            let raw = &args[*idx];
            let secs = raw.parse::<u64>().map_err(|_| {
                format!(
                    "invalid value `{raw}` for --timeout-secs: expected a whole number of seconds"
                )
            })?;
            // v5 B-ADV7：无上限的“有界”预算形同虚设（可填 u64::MAX 让 exit 7 永不发生）。
            if secs > MAX_TIMEOUT_SECS {
                return Err(format!(
                    "--timeout-secs {secs} 超出上限 {MAX_TIMEOUT_SECS}s（30d）；请给出真实可兑现的预算"
                ));
            }
            config.timeout_secs = Some(secs);
        }
        "--non-interactive" => {
            config.non_interactive = true;
        }
        "--allowed-tools" => {
            *idx += 1;
            if *idx >= args.len() {
                return Err(
                    "--allowed-tools requires a comma-separated list of tool names".to_string(),
                );
            }
            let parsed = parse_tool_spec_patterns("--allowed-tools", &args[*idx])?;
            config
                .allowed_tools
                .get_or_insert_with(Vec::new)
                .extend(parsed);
        }
        "--disallowed-tools" => {
            *idx += 1;
            if *idx >= args.len() {
                return Err(
                    "--disallowed-tools requires a comma-separated list of tool names".to_string(),
                );
            }
            let parsed = parse_tool_spec_patterns("--disallowed-tools", &args[*idx])?;
            config.disallowed_tools.extend(parsed);
        }
        "--max-tool-hops" => {
            *idx += 1;
            if *idx >= args.len() {
                return Err("--max-tool-hops requires a positive integer (1..=1000)".to_string());
            }
            let raw = &args[*idx];
            let hops = raw.parse::<usize>().map_err(|_| {
                format!(
                    "invalid value `{raw}` for --max-tool-hops: expected a positive integer (1..={MAX_CLI_TOOL_HOPS})"
                )
            })?;
            if hops == 0 || hops > MAX_CLI_TOOL_HOPS {
                return Err(format!(
                    "--max-tool-hops {hops} out of range: expected 1..={MAX_CLI_TOOL_HOPS}"
                ));
            }
            config.max_tool_hops = Some(hops);
        }
        _ => {}
    }
    Ok(())
}

fn parse_tool_spec_patterns(
    flag: &str,
    raw: &str,
) -> Result<Vec<pony_protocol::execution_policy::ToolSpecPattern>, String> {
    let mut items = Vec::new();
    for segment in raw.split(',') {
        let trimmed = segment.trim();
        if trimmed.is_empty() {
            return Err(format!(
                "{flag} contains an empty tool name in `{raw}`: pass comma-separated exact tool names"
            ));
        }
        if trimmed.contains('*') || trimmed.contains('?') {
            return Err(format!(
                "{flag} does not support wildcard/glob patterns (`{trimmed}`); pass exact tool names"
            ));
        }
        items.push(pony_protocol::execution_policy::ToolSpecPattern::tool_name(
            trimmed,
        ));
    }
    if items.is_empty() {
        return Err(format!("{flag} requires at least one non-empty tool name"));
    }
    Ok(items)
}

#[cfg(test)]
mod provider_flag_tests {
    use super::*;

    #[test]
    fn parse_cli_args_accepts_provider_and_tracks_explicit_overrides() {
        let args: Vec<String> = [
            "pony",
            "--provider",
            "anthropic",
            "-m",
            "claude-sonnet-4",
            "-p",
            "hi",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let parsed = parse_cli_args(&args).expect("parse should succeed");
        assert_eq!(parsed.provider.as_deref(), Some("anthropic"));
        assert_eq!(parsed.model, "claude-sonnet-4");
        assert!(parsed.model_explicit);
        assert!(!parsed.gateway_explicit);
        assert!(!parsed.api_key_explicit);
    }

    #[test]
    fn parse_cli_args_rejects_missing_provider_value() {
        let args: Vec<String> = ["pony", "--provider"]
            .into_iter()
            .map(String::from)
            .collect();
        let err = parse_cli_args(&args).expect_err("missing value must fail");
        assert!(err.contains("--provider"));
    }

    #[test]
    fn parse_cli_args_rejects_empty_or_whitespace_provider() {
        for bad in ["", "   "] {
            let args: Vec<String> = ["pony", "--provider", bad]
                .into_iter()
                .map(String::from)
                .collect();
            let err = parse_cli_args(&args).expect_err("empty/whitespace provider must fail");
            assert!(err.contains("non-empty"));
        }
    }

    #[test]
    fn parse_cli_args_rejects_provider_combined_with_gateway_or_api_key() {
        let args_gw: Vec<String> = [
            "pony",
            "--provider",
            "anthropic",
            "--gateway",
            "http://127.0.0.1:8080",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let err_gw = parse_cli_args(&args_gw).expect_err("--provider + --gateway must conflict");
        assert!(err_gw.contains("cannot be combined"));

        let args_key: Vec<String> = ["pony", "--provider", "anthropic", "--api-key", "sk-temp"]
            .into_iter()
            .map(String::from)
            .collect();
        let err_key = parse_cli_args(&args_key).expect_err("--provider + --api-key must conflict");
        assert!(err_key.contains("cannot be combined"));
    }
}

#[cfg(test)]
mod harness_mode_cli_tests {
    use super::*;
    use pony_protocol::harness_mode::HarnessMode;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parse_cli_args_supports_harness_mode_and_minimal_flag() {
        let default_args = parse_cli_args(&argv(&["pony"])).expect("default");
        assert_eq!(default_args.harness_mode, None);

        let minimal_flag = parse_cli_args(&argv(&["pony", "--minimal"])).expect("--minimal");
        assert_eq!(minimal_flag.harness_mode, Some(HarnessMode::Minimal));

        let explicit_std =
            parse_cli_args(&argv(&["pony", "--harness-mode", "standard"])).expect("standard");
        assert_eq!(explicit_std.harness_mode, Some(HarnessMode::Standard));

        let explicit_min =
            parse_cli_args(&argv(&["pony", "--harness-mode", "minimal"])).expect("minimal");
        assert_eq!(explicit_min.harness_mode, Some(HarnessMode::Minimal));

        let invalid = parse_cli_args(&argv(&["pony", "--harness-mode", "turbo"]));
        assert!(invalid.is_err());
    }

    #[test]
    fn slash_command_parses_mode_variants() {
        assert_eq!(
            SlashCommand::parse("/mode"),
            Some(SlashCommand::Mode(String::new()))
        );
        assert_eq!(
            SlashCommand::parse("/mode minimal"),
            Some(SlashCommand::Mode("minimal".to_string()))
        );
        assert_eq!(
            SlashCommand::parse("/mode   standard"),
            Some(SlashCommand::Mode("standard".to_string()))
        );
    }
}

#[cfg(test)]
mod json_quiet_no_persist_tests {
    use super::*;

    fn to_args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parse_cli_args_supports_json_quiet_and_no_persist() {
        let parsed = parse_cli_args(&to_args(&[
            "pony",
            "--output-format",
            "json",
            "--quiet",
            "--no-persist",
            "-p",
            "hello",
        ]))
        .expect("json + quiet + no-persist should parse");
        assert_eq!(parsed.output_format, OutputFormat::Json);
        assert!(parsed.quiet);
        assert!(!parsed.verbose);
        assert!(parsed.no_persist);
        assert_eq!(parsed.prompt.as_deref(), Some("hello"));
    }

    #[test]
    fn parse_cli_args_quiet_and_verbose_override_each_other_by_order() {
        let quiet_wins = parse_cli_args(&to_args(&["pony", "-v", "-q"])).expect("parse -v -q");
        assert!(quiet_wins.quiet);
        assert!(!quiet_wins.verbose);

        let verbose_wins = parse_cli_args(&to_args(&["pony", "-q", "-v"])).expect("parse -q -v");
        assert!(verbose_wins.verbose);
        assert!(!verbose_wins.quiet);
    }

    #[test]
    fn parse_cli_args_rejects_no_persist_combined_with_continue_or_resume() {
        let err_c = parse_cli_args(&to_args(&["pony", "--no-persist", "-c"]))
            .expect_err("--no-persist -c must fail closed");
        assert!(err_c.contains("--no-persist"));

        let err_r = parse_cli_args(&to_args(&["pony", "--no-persist", "-r", "sess-1"]))
            .expect_err("--no-persist -r must fail closed");
        assert!(err_r.contains("--no-persist"));
    }

    #[test]
    fn parse_cli_args_supports_human_readable_timeout_and_preserves_timeout_secs() {
        let p_min = parse_cli_args(&to_args(&["pony", "--timeout", "30m"])).expect("30m");
        assert_eq!(p_min.timeout_secs, Some(1_800));

        let p_combo = parse_cli_args(&to_args(&["pony", "--timeout", "1h30m"])).expect("1h30m");
        assert_eq!(p_combo.timeout_secs, Some(5_400));

        let p_day = parse_cli_args(&to_args(&["pony", "--timeout", "1d"])).expect("1d");
        assert_eq!(p_day.timeout_secs, Some(86_400));

        let p_bare = parse_cli_args(&to_args(&["pony", "--timeout", "45"])).expect("bare secs");
        assert_eq!(p_bare.timeout_secs, Some(45));

        let p_legacy =
            parse_cli_args(&to_args(&["pony", "--timeout-secs", "1800"])).expect("timeout-secs");
        assert_eq!(p_legacy.timeout_secs, Some(1_800));

        assert!(parse_cli_args(&to_args(&["pony", "--timeout", "0"])).is_err());
        assert!(parse_cli_args(&to_args(&["pony", "--timeout", "31d"])).is_err());
        assert!(parse_cli_args(&to_args(&["pony", "--timeout", "abc"])).is_err());
    }
}
