//! pony-cli: 独立运行的命令行 Agent 交互程序
//! 支持单轮与多轮交互、直接连接 polyllm/ponyllm 网关，并默认驱动 gemini-3.8-flash 模型与真实 Tool 调度。
//!
//! wave-59 / PA-164：本文件是**无头交付形态**（headless）的宿主接线层 ——
//! `--output-format` / `--result-json` / `--permission-mode` / `--timeout-secs`
//! 四个交付形态参数在这里解析、校验、落盘与映射为进程退出码。纯函数与 sink 在
//! `pony_agent_core::agent::headless`（契约真值源
//! `.dev-team/contract-matrix-wave59-headless.md` v4）。
//!
//! 分模式的硬约束（契约 C1 / 裁定 B4）：
//! - `text`（默认）：面向人类阅读的紧凑排版（非 TTY / `NO_COLOR` 自动去色，诊断日志默认仅落盘、`-v` 输出到 stderr）；
//!   `--permission-mode` 未显式给出时传 `None`（向后兼容）；
//! - `jsonl` / `sse`：**stdout 只承载结构化事件**，横幅/诊断一律改走 stderr；
//!   权限档位默认 `read_only`（fail-closed）。

use pony_agent_core::agent::config::{
    ProviderRegistryStore, ProviderSelectionResolver, ResolvedProviderSelection, UpstreamPolicy,
};
use pony_agent_core::agent::control_plane::{
    HostControlPlane, HostControlPlaneBuilder, StartTurnStreamCommand,
};
use pony_agent_core::agent::graph::GraphRunStore;
use pony_agent_core::agent::headless::{
    self, ExitCode, HeadlessOptions, HeadlessOutcome, OutputFormat, ResultEnvelope,
    ToolCallSummary, TurnStatus, UsageSummary, RESULT_ENVELOPE_SCHEMA,
};
use pony_agent_core::agent::runtime::{
    compact_outcome_message, AgentRuntimeBuilder, TurnInput, TurnStreamEvent,
};
use pony_agent_core::agent::session::{
    new_session_id, new_session_id_unless, FileSessionBackend, SessionStore,
};
use pony_agent_core::agent::turn_flow::TurnEventSink;
use pony_cli::format_text::{
    format_banner, format_session_line, format_tool_call, format_tool_result, format_turn_failed,
    format_turn_footer, RenderStyle, Verbosity,
};
use pony_cli::headless_json::{
    detect_early_flag, detect_early_output_format, detect_early_result_json_path,
    emit_early_json_failure, emit_json_and_reconcile_result_file,
    finalize_envelope_with_persist_result, select_console_output, should_suppress_stderr_chatter,
    write_result_envelope, NoisePreference, PersistenceMode,
};
use pony_cli::{
    execute_models_command, flag_value, parse_cli_args, parse_models_command, CliArgs,
    SlashCommand, SubCommand, MAX_TIMEOUT_SECS,
};
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ACP 宿主形态（`ponycli acp`）已抽成子模块（纯搬迁，行为逐字等价；见 `cli/acp.rs`）。
// 注：bin 的 crate root 不使用 `<file_stem>/` 目录规则，故显式 `#[path]`（文件仍按契约放 cli/acp.rs）。
mod acp;
use acp::run_acp_subcommand_if_requested;

/// 人类可读输出：`text` 模式写 stdout（与基线逐字节一致），`jsonl`/`sse` 模式改道
/// stderr —— 保证结构化模式下 stdout 只承载事件（契约 C1）。
macro_rules! human {
    ($format:expr, $($arg:tt)*) => {{
        match $format {
            OutputFormat::Text => println!($($arg)*),
            _ => eprintln!($($arg)*),
        }
    }};
}

/// 同 [`human!`]，但不换行（REPL 提示符等）。
macro_rules! human_inline {
    ($format:expr, $($arg:tt)*) => {{
        match $format {
            OutputFormat::Text => print!($($arg)*),
            _ => eprint!($($arg)*),
        }
    }};
}

/// 结构化 stdout 的进程级 "output-dead" 标记（v5 A-ADV：EPIPE/写失败置位后不再写、
/// 并在 stderr 留一行诊断，绝不静默截断）。
static OUTPUT_DEAD: AtomicBool = AtomicBool::new(false);

struct DynamicProviderResolver {
    gateway_url: String,
    gateway_explicit: bool,
    api_key: Option<String>,
    api_key_explicit: bool,
    model: String,
    /// PA-172 §3.5 W1 + B1795839268766：与 TUI 同源的注册表真值源（提供选路、上游策略与故障转移链）。
    registry: ProviderRegistryStore,
}

impl ProviderSelectionResolver for DynamicProviderResolver {
    fn resolve_provider_selection(
        &self,
        provider_id: Option<&str>,
        model_id: Option<&str>,
    ) -> ResolvedProviderSelection {
        // 与 TUI（turn_sink.rs）同口径：
        // 1) 显式指定 provider_id 且命中注册表 ⇒ 走注册表（含其 base_url/api_key/协议与 model_id）；
        // 2) 未指定 provider_id 且未显式通过 --gateway/--api-key 覆盖、注册表存在默认选中 provider ⇒ 走注册表；
        // 3) 否则回落单源网关兜底形状（`gateway_fallback_selection`）。
        let view = self.registry.load_view();
        let preserve_unlisted_model =
            |mut resolved: ResolvedProviderSelection, matched_provider_id: Option<&str>| {
                if let Some(explicit_model) = model_id.map(str::trim).filter(|m| !m.is_empty()) {
                    let provider = matched_provider_id
                        .and_then(|pid| view.providers.iter().find(|p| p.id == pid))
                        .or_else(|| {
                            view.selected_provider_id
                                .as_deref()
                                .and_then(|pid| view.providers.iter().find(|p| p.id == pid))
                        })
                        .or_else(|| view.providers.first());
                    let matched_registered = provider.is_some_and(|p| {
                        p.models.iter().any(|m| {
                            m.id == explicit_model
                                || m.model == explicit_model
                                || m.name == explicit_model
                        })
                    });
                    if !matched_registered {
                        resolved.model = explicit_model.to_string();
                    }
                }
                resolved
            };
        if let Some(pid) = provider_id {
            if view.providers.iter().any(|p| p.id == pid) {
                return preserve_unlisted_model(
                    self.registry.resolve_selection(Some(pid), model_id),
                    Some(pid),
                );
            }
        } else if !self.gateway_explicit
            && !self.api_key_explicit
            && view.selected_provider_id.is_some()
        {
            return preserve_unlisted_model(
                self.registry.resolve_selection(None, model_id),
                view.selected_provider_id.as_deref(),
            );
        }

        pony_agent_core::agent::config::gateway_fallback_selection(
            &self.gateway_url,
            self.api_key.clone(),
            model_id.unwrap_or(&self.model),
        )
    }

    /// PA-172 §3.5 W1（生产注入闭环，无头形态）：上游时限/重试策略必须由注册表真实提供。
    ///
    /// 不覆写 ⇒ trait 默认实现恒返回 [`UpstreamPolicy::default`]，CLI 出来的
    /// `ProviderManager` 永远拿默认值、用户的 `upstreamPolicy` 配置静默失效。
    fn upstream_policy(&self) -> UpstreamPolicy {
        self.registry.upstream_policy()
    }

    /// PA-172 §3.5 W1：换手候选链同样转发注册表 —— 不覆写 ⇒ 链恒空 ⇒
    /// 故障转移在 CLI 形态**永久不触发**（矩阵 W1 判据：两个 bin 都要命中）。
    fn resolve_failover_chain(
        &self,
        primary: &ResolvedProviderSelection,
    ) -> Vec<ResolvedProviderSelection> {
        self.registry.resolve_failover_chain(primary)
    }
}

/// 校验并将显式 `--provider <id|name>` 归一化为注册表中的规范 `provider.id`；
/// 支持完整 id、省略 `provider-` 前缀的短名或无歧义的展示名，未命中或歧义时 fail-closed。
fn resolve_explicit_provider(
    store: &ProviderRegistryStore,
    provider_input: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(raw) = provider_input else {
        return Ok(None);
    };
    let view = store.load_view();
    pony_cli::provider_preflight::resolve_provider_alias(&view, raw).map(Some)
}

enum StartupError {
    Usage(String),
    Config(String),
}

/// 将交互菜单选中的 provider / model 回填到 `CliArgs`，清除陈旧的 gateway/api_key/model 覆盖态。
fn apply_provider_choice(
    args: &mut CliArgs,
    choice: pony_cli::provider_preflight::ProviderChoice,
) {
    args.provider = Some(choice.provider_id);
    args.gateway_explicit = false;
    args.api_key = None;
    args.api_key_explicit = false;
    if let Some(model_id) = choice.model {
        args.model = model_id;
        args.model_explicit = true;
    } else {
        args.model_explicit = false;
    }
}

/// 启动前校验显式 `--provider`、`text` 模式下预检 API Key（交互终端可弹菜单切换 provider/model），
/// 再打印与实际选路一致的启动横幅。
fn validate_and_print_startup_banner(
    args: &mut CliArgs,
    format: OutputFormat,
    invocation_mode: pony_cli::invocation_mode::CliInvocationMode,
) -> Result<(), StartupError> {
    use pony_cli::provider_preflight::{
        configured_providers, format_gateway_missing_key_message, format_missing_key_message,
        has_api_key, prompt_provider_and_model_styled, PromptColor,
    };

    let startup_registry = ProviderRegistryStore::new();
    args.provider = resolve_explicit_provider(&startup_registry, args.provider.as_deref())
        .map_err(StartupError::Usage)?;

    let resolve_preview = |current_args: &CliArgs| {
        let preview_resolver = DynamicProviderResolver {
            gateway_url: current_args.gateway_url.clone(),
            gateway_explicit: current_args.gateway_explicit,
            api_key: current_args.api_key.clone(),
            api_key_explicit: current_args.api_key_explicit,
            model: current_args.model.clone(),
            registry: ProviderRegistryStore::new(),
        };
        preview_resolver.resolve_provider_selection(
            current_args.provider.as_deref(),
            if current_args.model_explicit {
                Some(current_args.model.as_str())
            } else {
                None
            },
        )
    };

    let mut preview = resolve_preview(args);
    // `--result-json` 必须落盘失败态封套，跳过早退交由 `run_single_turn` + `persist_turn_result` 统一处理。
    if format == OutputFormat::Text && args.result_json_path.is_none() && !has_api_key(&preview) {
        if args.gateway_explicit {
            return Err(StartupError::Config(format_gateway_missing_key_message(
                &args.gateway_url,
                &preview.model,
            )));
        }
        let view = startup_registry.load_view();
        let configured = configured_providers(&view);
        let allow_interactive =
            invocation_mode.allows_startup_provider_prompt(args.timeout_secs, !configured.is_empty());
        if allow_interactive {
            let stdin = io::stdin();
            let stderr = io::stderr();
            let mut reader = stdin.lock();
            let mut writer = stderr.lock();
            let prompt_color = if std::env::var_os("NO_COLOR").is_none() {
                PromptColor::Ansi
            } else {
                PromptColor::Plain
            };
            let choice = prompt_provider_and_model_styled(
                &preview,
                &configured,
                &mut reader,
                &mut writer,
                prompt_color,
            )
                .map_err(StartupError::Config)?;
            let Some(choice) = choice else {
                return Err(StartupError::Config("已取消：未选择可用 provider。".to_string()));
            };
            apply_provider_choice(args, choice);
            preview = resolve_preview(args);
            if !args.model_explicit {
                args.model.clone_from(&preview.model);
            }
            if !has_api_key(&preview) {
                return Err(StartupError::Config(format_missing_key_message(
                    &preview,
                    &configured,
                )));
            }
        } else {
            return Err(StartupError::Config(format_missing_key_message(
                &preview,
                &configured,
            )));
        }
    }

    let verbosity = if args.verbose {
        Verbosity::Verbose
    } else {
        Verbosity::Normal
    };
    if !should_suppress_stderr_chatter(format, noise_preference_of(args)) {
        let style = RenderStyle::detect(verbosity);
        human!(
            format,
            "{}",
            format_banner(
                &preview.model,
                &preview.requested_name,
                &args.workspace,
                style
            )
        );
        if args.verbose {
            let safe_url = pony_agent_core::agent::ponysentry::sanitize(&preview.base_url);
            human!(format, "Endpoint · {safe_url}");
        }
    }
    Ok(())
}

struct TerminalSink {
    is_streaming: Arc<AtomicBool>,
    style: RenderStyle,
    started_at: Instant,
    in_prose_block: AtomicBool,
    emitted_any_tool: AtomicBool,
    tool_count: AtomicUsize,
    rendered_activities: Mutex<HashMap<String, String>>,
}

impl TerminalSink {
    fn new(is_streaming: Arc<AtomicBool>, style: RenderStyle) -> Self {
        Self {
            is_streaming,
            style,
            started_at: Instant::now(),
            in_prose_block: AtomicBool::new(false),
            emitted_any_tool: AtomicBool::new(false),
            tool_count: AtomicUsize::new(0),
            rendered_activities: Mutex::new(HashMap::new()),
        }
    }

    fn flush_prose_line(&self) {
        if self.in_prose_block.swap(false, Ordering::SeqCst) {
            println!();
        }
    }
}

impl TurnEventSink for TerminalSink {
    fn emit(&self, name: &str, payload: TurnStreamEvent) {
        match name {
            "turn:delta" => {
                if let Some(text) = payload.text {
                    if !text.is_empty() {
                        if !self.in_prose_block.swap(true, Ordering::SeqCst)
                            && self.emitted_any_tool.load(Ordering::SeqCst)
                        {
                            println!();
                        }
                        print!("{text}");
                        let _ = io::stdout().flush();
                    }
                }
            }
            "turn:tool" => {
                if let Some(activities) = payload.tool_activities.as_ref() {
                    let mut seen = self
                        .rendered_activities
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let mut printed = false;
                    for act in activities {
                        let status_key = act.status.clone();
                        if seen.get(&act.id).is_some_and(|prev| prev == &status_key) {
                            continue;
                        }
                        let is_first_for_id = !seen.contains_key(&act.id);
                        seen.insert(act.id.clone(), status_key);

                        self.flush_prose_line();
                        let indent = usize::from(act.parent_activity_id.is_some());
                        if matches!(act.status.as_str(), "running" | "planned" | "pending") {
                            if indent == 0 && self.emitted_any_tool.swap(true, Ordering::SeqCst) {
                                println!();
                            }
                            if indent == 0 && is_first_for_id {
                                self.tool_count.fetch_add(1, Ordering::SeqCst);
                            }
                            println!(
                                "{}",
                                format_tool_call(
                                    &act.name,
                                    act.arguments_text.as_deref(),
                                    indent,
                                    self.style
                                )
                            );
                        } else {
                            if indent == 0 && is_first_for_id {
                                if self.emitted_any_tool.swap(true, Ordering::SeqCst) {
                                    println!();
                                }
                                self.tool_count.fetch_add(1, Ordering::SeqCst);
                            }
                            println!(
                                "{}",
                                format_tool_result(
                                    &act.name,
                                    &act.status,
                                    act.result_text.as_deref(),
                                    act.duration_seconds,
                                    indent,
                                    self.style,
                                )
                            );
                        }
                        printed = true;
                    }
                    if printed {
                        let _ = io::stdout().flush();
                    }
                }
            }
            "turn:tool_call" => {
                if let Some(act) = payload.tool_activities.as_ref().and_then(|a| a.last()) {
                    self.flush_prose_line();
                    if self.emitted_any_tool.swap(true, Ordering::SeqCst) {
                        println!();
                    }
                    self.tool_count.fetch_add(1, Ordering::SeqCst);
                    println!(
                        "{}",
                        format_tool_call(&act.name, act.arguments_text.as_deref(), 0, self.style)
                    );
                    let _ = io::stdout().flush();
                }
            }
            "turn:tool_result" => {
                if let Some(act) = payload.tool_activities.as_ref().and_then(|a| a.last()) {
                    self.flush_prose_line();
                    println!(
                        "{}",
                        format_tool_result(
                            &act.name,
                            &act.status,
                            act.result_text.as_deref(),
                            act.duration_seconds,
                            0,
                            self.style,
                        )
                    );
                    let _ = io::stdout().flush();
                }
            }
            "turn:completed" => {
                self.flush_prose_line();
                let elapsed_ms =
                    u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
                let duration_ms = payload.turn_duration_ms.unwrap_or(elapsed_ms);
                let tools = payload.tool_activities.as_ref().map_or_else(
                    || self.tool_count.load(Ordering::SeqCst),
                    |acts| {
                        acts.iter()
                            .filter(|a| a.parent_activity_id.is_none())
                            .count()
                    },
                );
                println!(
                    "\n{}",
                    format_turn_footer(
                        duration_ms,
                        tools,
                        payload.input_tokens.unwrap_or(0),
                        payload.output_tokens.unwrap_or(0),
                        self.style,
                    )
                );
                let _ = io::stdout().flush();
                self.is_streaming.store(false, Ordering::SeqCst);
            }
            "turn:failed" => {
                self.flush_prose_line();
                eprintln!(
                    "\n{}",
                    format_turn_failed(payload.error.as_deref(), self.style)
                );
                self.is_streaming.store(false, Ordering::SeqCst);
            }
            // 契约 C4/D2：`turn:suspended` 是**终态**（审批/ask 挂起，无头宿主无应答方）。
            "turn:suspended" | "turn:output_end" => {
                self.flush_prose_line();
                self.is_streaming.store(false, Ordering::SeqCst);
            }
            _ => {}
        }
    }
}

/// 结构化 sink 的两种形态（契约 C1）。
enum StructuredSink {
    Jsonl(headless::JsonlSink),
    Sse(headless::SseSink),
}

impl StructuredSink {
    fn emit(&self, name: &str, payload: TurnStreamEvent) {
        match self {
            StructuredSink::Jsonl(sink) => sink.emit(name, payload),
            StructuredSink::Sse(sink) => sink.emit(name, payload),
        }
    }

    /// 取走已缓冲的事件行/帧（一次性写入 stdout）。
    fn finish(&self) -> Vec<String> {
        match self {
            StructuredSink::Jsonl(sink) => sink.finish(),
            StructuredSink::Sse(sink) => sink.finish(),
        }
    }

    fn outcome(&self) -> Option<HeadlessOutcome> {
        match self {
            StructuredSink::Jsonl(sink) => sink.outcome(),
            StructuredSink::Sse(sink) => sink.outcome(),
        }
    }
}

/// 单轮执行的事实汇总（喂给 [`ResultEnvelope`] 与退出码映射）。
///
/// `failure_reason` 严格**透传 wire 原文**（v4 裁定 B3）：`turn:failed` 取
/// `payload.error`，`turn:suspended` / `turn:cancelled` 取 `payload.error`，缺失时
/// 回落 `payload.fallback_reason`（suspended 的 `control_outcome_pending` 落在这里）。
#[derive(Debug, Default)]
struct TurnFacts {
    outcome: Option<HeadlessOutcome>,
    failure_reason: Option<String>,
    final_text: String,
    streamed_text: String,
    input_tokens: u64,
    output_tokens: u64,
    tool_calls: Vec<ToolCallSummary>,
    session_id: Option<String>,
    turn_id: Option<String>,
    duration_ms: Option<u64>,
}

/// 无头 CLI 的 turn sink：`text` 模式行为与基线一致（[`TerminalSink`]），
/// `jsonl`/`sse` 模式经 [`headless::JsonlSink`] / [`headless::SseSink`] 产出事件；
/// 两种模式都并行记录 [`TurnFacts`]，供退出码与结果封套使用。
struct CliTurnSink {
    format: OutputFormat,
    terminal: TerminalSink,
    structured: Option<StructuredSink>,
    facts: Mutex<TurnFacts>,
}

impl CliTurnSink {
    fn new(format: OutputFormat, verbosity: Verbosity) -> Self {
        let structured = match format {
            OutputFormat::Text | OutputFormat::Json => None,
            OutputFormat::Jsonl => Some(StructuredSink::Jsonl(headless::JsonlSink::new())),
            OutputFormat::Sse => Some(StructuredSink::Sse(headless::SseSink::new())),
        };
        Self {
            format,
            terminal: TerminalSink::new(Arc::new(AtomicBool::new(true)), RenderStyle::detect(verbosity)),
            structured,
            facts: Mutex::new(TurnFacts::default()),
        }
    }

    fn facts(&self) -> std::sync::MutexGuard<'_, TurnFacts> {
        self.facts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 取走结构化事件（非结构化模式为空调度）。
    fn take_events(&self) -> Vec<String> {
        self.structured
            .as_ref()
            .map(StructuredSink::finish)
            .unwrap_or_default()
    }

    /// 已观测到的终态：sink 与 facts 双源，任一观测到即生效。
    fn observed_outcome(&self) -> Option<HeadlessOutcome> {
        self.facts()
            .outcome
            .or_else(|| self.structured.as_ref().and_then(StructuredSink::outcome))
    }
}

impl TurnEventSink for CliTurnSink {
    fn emit(&self, name: &str, payload: TurnStreamEvent) {
        // 1. 交付形态输出：text ⇒ 基线行为；jsonl/sse ⇒ 结构化事件（stdout 纯净）。
        match &self.structured {
            Some(structured) => structured.emit(name, payload.clone()),
            None if self.format == OutputFormat::Text => self.terminal.emit(name, payload.clone()),
            None => {}
        }

        // 2. 事实记录（两种模式同一口径）。
        let mut facts = self.facts();
        if facts.session_id.is_none() {
            facts.session_id = payload.session_id.clone();
        }
        if !payload.turn_id.is_empty() {
            facts.turn_id = Some(payload.turn_id.clone());
        }
        if facts.duration_ms.is_none() {
            facts.duration_ms = payload.turn_duration_ms;
        }
        match name {
            "turn:delta" => {
                if let Some(text) = payload.text.as_ref() {
                    facts.streamed_text.push_str(text);
                }
            }
            "turn:tool" => {
                if let Some(activities) = payload.tool_activities.as_ref() {
                    facts.tool_calls = activities
                        .iter()
                        .map(|activity| ToolCallSummary {
                            name: activity.name.clone(),
                            status: activity.status.clone(),
                        })
                        .collect();
                }
            }
            "turn:completed" => {
                facts.outcome = Some(HeadlessOutcome::Completed);
                if let Some(text) = payload.text.as_ref() {
                    facts.final_text = text.clone();
                }
                facts.input_tokens = payload.input_tokens.unwrap_or(0);
                facts.output_tokens = payload.output_tokens.unwrap_or(0);
                if let Some(activities) = payload.tool_activities.as_ref() {
                    facts.tool_calls = activities
                        .iter()
                        .map(|activity| ToolCallSummary {
                            name: activity.name.clone(),
                            status: activity.status.clone(),
                        })
                        .collect();
                }
            }
            "turn:failed" => {
                facts.outcome = Some(HeadlessOutcome::Failed);
                facts.failure_reason = payload
                    .error
                    .clone()
                    .or_else(|| payload.fallback_reason.clone());
            }
            "turn:suspended" => {
                facts.outcome = Some(HeadlessOutcome::Suspended);
                facts.failure_reason = payload
                    .error
                    .clone()
                    .or_else(|| payload.fallback_reason.clone());
            }
            "turn:cancelled" => {
                facts.outcome = Some(HeadlessOutcome::Cancelled);
                facts.failure_reason = payload
                    .error
                    .clone()
                    .or_else(|| payload.fallback_reason.clone());
            }
            _ => {}
        }
    }
}

/// 单轮执行的结果（退出码 + 封套 + 待写 stdout 的结构化事件）。
struct TurnExecution {
    exit_code: ExitCode,
    envelope: ResultEnvelope,
    events: Vec<String>,
}

/// 生效的 `tool_authorization_mode`（裁定 B4：分模式默认）。
///
/// * `text` 模式且用户未显式给 `--permission-mode` ⇒ `None`（与基线逐字节/逐行为兼容）；
/// * 其余情况 ⇒ 解析出的档位（默认 `read_only`，fail-closed）。
fn effective_authorization_mode(args: &CliArgs, options: &HeadlessOptions) -> Option<String> {
    let explicit_or_structured =
        args.permission_mode_explicit || options.output_format != OutputFormat::Text;
    if !explicit_or_structured {
        return None;
    }
    Some(
        options
            .permission_mode
            .tool_authorization_mode()
            .to_string(),
    )
}

/// 构造超时终止标记事件（宿主命名空间 `headless:timeout`）。
///
/// 语义边界：本标记只表达「宿主到点停止等待、事件流在此截断」；它**不**表示 worker
/// 线程已结束（不可抢占），也不表示 turn 失败（turn 可能仍在 provider 阻塞读上）。
fn host_timeout_marker(turn_id: &str, session_id: &str) -> Option<TurnStreamEvent> {
    serde_json::from_value(serde_json::json!({
        "turnId": turn_id,
        "sessionId": session_id,
        "kind": "headless:timeout",
        "phase": "timeout",
        "text": "host deadline exceeded: event stream truncated by headless CLI (worker not preemptible)",
        "error": "timeout",
    }))
    .ok()
}

/// 执行一轮 turn（有界），返回终态、退出码、结果封套与待写事件。
/// 把 `-w` 绑定成会话的 workspace 归属（r1-dim6 F1 修复）。
///
/// 根因：`run_single_turn` 此前恒传 `workspace_id: None`，会话不盖章 ⇒
/// `resolve_session_workspace_root` 回落注册表 `default`，宿主 `-w` 被覆盖
/// （重放实测 9/9 会话 env cwd = 注册表 default，而非臂 worktree）。
///
/// 语义与 TUI 启动路径同构（`tui.rs:6995-6999`）：先 `ensure_workspace_for_root`
/// 幂等登记 `-w` 指向的目录，再把返回的 `record.id` 作为 `TurnInput.workspace_id`
/// 的唯一来源。登记失败 ⇒ 返回 `None` 并保持旧行为（不 panic，不静默换根）。
fn bind_workspace_id(
    control_plane: &HostControlPlane,
    workspace: &std::path::Path,
) -> Option<String> {
    let root = workspace.display().to_string();
    match control_plane.ensure_workspace_for_root(&root) {
        Ok(record) => Some(record.id),
        Err(error) => {
            eprintln!("[ponycli] 工作区登记失败（沿用默认归属）：{error}");
            None
        }
    }
}

fn run_single_turn(
    control_plane: &Arc<HostControlPlane>,
    args: &CliArgs,
    options: &HeadlessOptions,
    session_id: &str,
    prompt: &str,
    workspace_id: Option<&str>,
) -> TurnExecution {
    let turn_id = format!("turn-{}", uuid::Uuid::new_v4());
    let verbosity = if args.verbose {
        Verbosity::Verbose
    } else {
        Verbosity::Normal
    };
    let sink = Arc::new(CliTurnSink::new(options.output_format, verbosity));
    let started = Instant::now();

    if !should_suppress_stderr_chatter(options.output_format, noise_preference_of(args))
        && (options.output_format != OutputFormat::Text || args.verbose)
    {
        eprintln!("[Pony Agent] Running turn...");
    }

    let authorization = effective_authorization_mode(args, options);

    let cmd = StartTurnStreamCommand {
        turn_id: turn_id.clone(),
        input: TurnInput {
            message: prompt.to_string(),
            display_message: None,
            provider_id: args.provider.clone(),
            model_id: if args.model_explicit {
                Some(args.model.clone())
            } else {
                None
            },
            reasoning_effort: None,
            workspace_mode: None,
            session_id: Some(session_id.to_string()),
            node_id: None,
            history: Vec::new(),
            images: Vec::new(),
            workspace_id: workspace_id.map(str::to_string),
            tool_authorization_mode: authorization,
            harness_mode: args.harness_mode,
        },
    };

    // C5：`start_turn_stream` 同步阻塞 ⇒ worker 线程跑整轮，调用线程带预算 join。
    let deadline = options.timeout_secs.map(Duration::from_secs);
    let worker_control_plane = Arc::clone(control_plane);
    let worker_sink = Arc::clone(&sink);
    let outcome = headless::run_with_deadline(deadline, move || {
        // runtime 上下文（tokio）在 worker 线程内建立。
        let _guard = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
        worker_control_plane.start_turn_stream(worker_sink.as_ref(), cmd);
    });

    let observed = sink.observed_outcome();

    let facts = {
        let guard = sink.facts();
        TurnFacts {
            outcome: guard.outcome,
            failure_reason: guard.failure_reason.clone(),
            final_text: guard.final_text.clone(),
            streamed_text: guard.streamed_text.clone(),
            input_tokens: guard.input_tokens,
            output_tokens: guard.output_tokens,
            tool_calls: guard.tool_calls.clone(),
            session_id: guard.session_id.clone(),
            turn_id: guard.turn_id.clone(),
            duration_ms: guard.duration_ms,
        }
    };

    // 终态判定（fail-closed）：worker 正常返回但**未观测到终态事件**时绝不记 Completed。
    let status = match outcome {
        HeadlessOutcome::Timeout => TurnStatus::Timeout,
        HeadlessOutcome::Failed => TurnStatus::Failed,
        HeadlessOutcome::Suspended => TurnStatus::Suspended,
        HeadlessOutcome::Cancelled => TurnStatus::Cancelled,
        HeadlessOutcome::Completed => match observed {
            Some(HeadlessOutcome::Completed) => TurnStatus::Completed,
            Some(HeadlessOutcome::Suspended) => TurnStatus::Suspended,
            Some(HeadlessOutcome::Cancelled) => TurnStatus::Cancelled,
            Some(HeadlessOutcome::Timeout) => TurnStatus::Timeout,
            Some(HeadlessOutcome::Failed) | None => TurnStatus::Failed,
        },
    };

    // 超时后事件流不得无声截断（v5 A-ADV「补终止标记」）：补一条**宿主命名空间**的
    // 终止标记（`headless:` 前缀，不冒充 runtime 的 `turn:*` 事件）。它只说明「本进程
    // 到点收工、流在此截断」，不宣称 turn 已结束（worker 不可抢占，见契约 B1）。
    if status == TurnStatus::Timeout
        && matches!(options.output_format, OutputFormat::Jsonl | OutputFormat::Sse)
    {
        if let Some(marker) = host_timeout_marker(&turn_id, session_id) {
            sink.emit("headless:timeout", marker);
        }
    }
    let events = sink.take_events();

    // 退出码：Failed 按失败原文分档（C2 穷举 match 落在 classify_failure 内），其余走冻结映射。
    let exit_code = match status {
        TurnStatus::Failed => {
            ExitCode::classify_failure(facts.failure_reason.as_deref().unwrap_or("turn:failed"))
        }
        other => headless::exit_code_for(other),
    };

    let final_text = if facts.final_text.is_empty() {
        facts.streamed_text
    } else {
        facts.final_text
    };
    let envelope = ResultEnvelope {
        schema: RESULT_ENVELOPE_SCHEMA.to_string(),
        session_id: facts
            .session_id
            .clone()
            .unwrap_or_else(|| session_id.to_string()),
        turn_id: facts.turn_id.clone().unwrap_or_else(|| turn_id.clone()),
        status,
        // 与进程退出码**同源**（同一变量），不做二次推导（契约 C3 ⟺ 不变量）。
        exit_code: exit_code.code(),
        final_text,
        usage: UsageSummary {
            input_tokens: facts.input_tokens,
            output_tokens: facts.output_tokens,
        },
        tool_calls: facts.tool_calls.clone(),
        duration_ms: facts
            .duration_ms
            .unwrap_or_else(|| started.elapsed().as_millis() as u64),
        failure_reason: facts.failure_reason.clone(),
    };

    TurnExecution {
        exit_code,
        envelope,
        events,
    }
}

/// 落盘结果封套并给出**最终进程退出码**（契约 C3）。
///
/// `--result-json` 未给 ⇒ 原样返回终态退出码。给了但写盘失败 ⇒ 封套这一交付承诺落空，
/// 按 fail-closed 升级为 [`ExitCode::Internal`]（不得把「承诺的产物没落盘」报成 Success）。
fn persist_turn_result(
    execution: &TurnExecution,
    options: &HeadlessOptions,
) -> (ResultEnvelope, ExitCode) {
    let Some(path) = options.result_json_path.as_deref() else {
        return (execution.envelope.clone(), execution.exit_code);
    };
    let result = write_result_envelope(path, &execution.envelope);
    if let Err(err) = &result {
        eprintln!("\x1b[31mResult Envelope Error:\x1b[0m {err}");
    }
    finalize_envelope_with_persist_result(&execution.envelope, execution.exit_code, result)
}

/// 把结构化事件一次性写到 stdout（C1：stdout 只承载事件）。
///
/// v5 A-ADV（EPIPE 不得静默）：写失败（典型为下游 `| head` 关闭管道）⇒ 置进程级
/// [`OUTPUT_DEAD`] 标记、**停止后续写出**、并在 stderr 留一行诊断 —— 调用方由此可区分
/// 「事件已全量投递」与「事件被下游截断」。写失败不改变终态退出码（契约 C2 仍按 turn 终态）。
fn flush_events(events: &[String]) {
    if events.is_empty() || OUTPUT_DEAD.load(Ordering::SeqCst) {
        return;
    }
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    for line in events {
        if let Err(err) = writeln!(handle, "{line}") {
            mark_output_dead(&err);
            return;
        }
    }
    if let Err(err) = handle.flush() {
        mark_output_dead(&err);
    }
}

/// 置 output-dead 标记并落一行 stderr 诊断（只报一次）。
fn mark_output_dead(err: &io::Error) {
    if OUTPUT_DEAD.swap(true, Ordering::SeqCst) {
        return;
    }
    eprintln!(
        "[pony-headless] WARN stdout 写入失败（{err}）：事件流已被下游截断，后续事件不再写出（退出码仍按 turn 终态）"
    );
}

const DEFAULT_AGENTS_MD: &str = r#"# AGENTS.md

Welcome to the project! This document outlines engineering conventions, instructions, and workflows for AI Agents.

## 1. Project Overview & Architecture
- Maintain high code quality, strict typing, and comprehensive test coverage.
- Keep components modular and single-responsibility.

## 2. Engineering Boundaries & Anti-Entropy
- **Read before write**: Always inspect existing code and context before making changes.
- **Minimal closure**: Confine modifications to the minimal necessary files; avoid unnecessary refactoring.
- **Physical proof**: Ground all validations in real machine receipts (Exit Code 0, compiler passes, test assertions).

## 3. Development Workflow & Commands
- **Build**: Define the primary project build command here.
- **Test**: Run all unit and integration tests before finishing tasks.
- **Lint/Check**: Ensure type checks and style checks pass.
"#;

fn handle_init(workspace: &std::path::Path, format: OutputFormat) -> Result<(), String> {
    let target = workspace.join("AGENTS.md");
    if target.exists() {
        human!(
            format,
            "\x1b[33mAGENTS.md already exists at {}\x1b[0m",
            target.display()
        );
        return Ok(());
    }
    std::fs::write(&target, DEFAULT_AGENTS_MD)
        .map_err(|e| format!("failed to write AGENTS.md: {e}"))?;
    human!(
        format,
        "\x1b[32m✔ Successfully created AGENTS.md at {}\x1b[0m",
        target.display()
    );
    Ok(())
}

struct SessionTracker {
    last_session_file: PathBuf,
}

impl SessionTracker {
    fn new(state_dir: &std::path::Path) -> Self {
        Self {
            last_session_file: state_dir.join("last_session_id.txt"),
        }
    }

    fn record(&self, session_id: &str) {
        let _ = std::fs::write(&self.last_session_file, session_id);
    }

    fn get_last(&self) -> Option<String> {
        std::fs::read_to_string(&self.last_session_file)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
}

/// CLI 会话 id：格式与桌面端 / TUI 一致（`pa_<uuidv7>`，真值源
/// [`pony_agent_core::agent::session::new_session_id`]）。
///
/// CLI 用独立的 `cli-sessions.json` 存储，键即 session id；生成前按已有会话键去重，
/// 避免历史格式（32 bit 随机段）那种「新会话覆盖旧会话」的键碰撞风险。
fn new_cli_session_id(control_plane: &HostControlPlane) -> String {
    let existing: HashSet<String> = control_plane
        .list_sessions()
        .into_iter()
        .map(|overview| overview.conversation_id)
        .collect();
    new_session_id_unless(|candidate| existing.contains(candidate)).unwrap_or_else(new_session_id)
}

fn build_control_plane(
    args: &CliArgs,
    invocation_mode: pony_cli::invocation_mode::CliInvocationMode,
) -> (HostControlPlane, PathBuf) {
    let state_dir = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".pony-agent")
        .join("cli-state");

    let resolver = DynamicProviderResolver {
        gateway_url: args.gateway_url.clone(),
        gateway_explicit: args.gateway_explicit,
        api_key: args.api_key.clone(),
        api_key_explicit: args.api_key_explicit,
        model: args.model.clone(),
        // 与 TUI 同一真值源（`~/.config/pony-agent/providers.json`）；只读转发，不写回。
        registry: ProviderRegistryStore::new(),
    };

    let (session_store, graph_store) = if args.no_persist {
        (SessionStore::memory_only_without_bootstrap(), GraphRunStore::new())
    } else {
        let _ = std::fs::create_dir_all(&state_dir);
        let session_path = state_dir.join("cli-sessions.json");
        let graph_path = state_dir.join("cli-graph.json");
        (
            SessionStore::with_backend(Box::new(FileSessionBackend::new(session_path))),
            GraphRunStore::persistent(graph_path),
        )
    };

    let (recipe, execution_policy) =
        pony_cli::invocation_mode::select_cli_recipe_and_policy(args, invocation_mode);
    let runtime_builder = AgentRuntimeBuilder::new()
        .session_store(session_store)
        .provider_resolver(Box::new(resolver))
        .workspace_root(args.workspace.clone())
        .recipe_with_policy(recipe, execution_policy)
        .expect("standard ponycli recipe assembly must succeed");

    let control_plane = HostControlPlaneBuilder::new()
        .runtime_builder(runtime_builder)
        .graph_run_store(graph_store)
        .with_local_plugins()
        .build();

    (control_plane, state_dir)
}

fn handle_repl_mode_command(
    format: OutputFormat,
    args: &mut CliArgs,
    session_id: &str,
    arg: &str,
) {
    let trimmed_arg = arg.trim();
    if trimmed_arg.is_empty() {
        let active = args
            .harness_mode
            .or_else(|| pony_agent_core::agent::harness_mode::session_harness_mode(session_id))
            .unwrap_or_else(|| {
                pony_agent_core::agent::app_settings::AppSettingsStore::new()
                    .load_view()
                    .harness_mode
            });
        human!(
            format,
            "Current harness mode: {} (usage: /mode minimal | /mode standard)",
            active.as_str()
        );
    } else if let Some(mode) = pony_protocol::harness_mode::HarnessMode::parse_str(trimmed_arg) {
        let exited_plan = if mode.is_minimal()
            && pony_agent_core::agent::plan_mode::is_active(session_id)
        {
            pony_agent_core::agent::plan_mode::set_active(
                session_id,
                pony_agent_core::agent::plan_mode::ModeToggle::Exit,
            );
            true
        } else {
            false
        };
        pony_agent_core::agent::harness_mode::set_session_harness_mode(session_id, mode);
        args.harness_mode = Some(mode);
        if exited_plan {
            human!(
                format,
                "\x1b[32m✔ Exited Plan mode and switched harness mode to: {}\x1b[0m",
                mode.as_str()
            );
        } else {
            human!(
                format,
                "\x1b[32m✔ Harness mode switched to: {}\x1b[0m",
                mode.as_str()
            );
        }
    } else {
        human!(
            format,
            "\x1b[31mInvalid harness mode `{trimmed_arg}` (expected: minimal | standard)\x1b[0m"
        );
    }
}

fn print_help(format: OutputFormat) {
    human!(format, "\x1b[1;33mCommands & Slash-commands:\x1b[0m");
    human!(
        format,
        "  /clear    Clear the current context and start a fresh session"
    );
    human!(
        format,
        "  /compact  Compact the current conversation history"
    );
    human!(format, "  /mode     Show or switch harness mode (/mode minimal | /mode standard)");
    human!(format, "  /help     Show this help message");
    human!(format, "  /exit     Exit the interactive session");
}

/// `-h` / `--help` 用法说明（裁定 B5：必须外显审批档位的已知局限，禁止静默）。
fn print_usage(format: OutputFormat) {
    human!(
        format,
        "\x1b[1;32m=== Pony Agent CLI (Claude-Code Style) ===\x1b[0m"
    );
    human!(format, "Usage: ponycli [init] [OPTIONS] [-p <prompt>]");
    human!(format, "");
    print_usage_core_section(format);
    print_usage_headless_section(format);
    print_usage_maintenance_section(format);
    print_usage_acp_section(format);
    print_usage_host_services_section(format);
    print_usage_exit_codes(format);
}

/// `print_usage` 的服务与插件子命令分域片段。
fn print_usage_host_services_section(format: OutputFormat) {
    human!(format, "Server, plugin & edge-node subcommands:");
    human!(
        format,
        "  ponycli serve [--host <ip>] [--port <port>] [--token <secret>] [--workspace <dir>] [--data-dir <dir>]"
    );
    human!(
        format,
        "  ponycli acp-server [--workspace <dir>] [--data-dir <dir>]"
    );
    human!(
        format,
        "  ponycli plugin <install|list|enable|disable|verify|remove> [args] [--registry-dir <dir>] [--json]"
    );
    human!(
        format,
        "  ponycli node connect --hub <http://host:port> [--node-id <id>] [--token <secret>]"
    );
    human!(format, "  Run `ponycli <subcommand> --help` for full options.");
    human!(format, "");
}

/// `print_usage` 的分域片段（纯拆分：输出逐字一致）。
fn print_usage_core_section(format: OutputFormat) {
    human!(format, "Core options:");
    human!(
        format,
        "  -p, --prompt <text>        Run a single turn with the given prompt"
    );
    human!(
        format,
        "      --provider <id|name>   Registry provider id or short name, e.g. openai (mutually exclusive with --gateway/--api-key)"
    );
    human!(
        format,
        "                             (Default uses registry selection; pass -g/--api-key to force gateway)"
    );
    human!(
        format,
        "  -m, --model <id>           Model id (default: gemini-3.8-flash)"
    );
    human!(
        format,
        "  -g, --gateway <url>        Provider gateway base url"
    );
    human!(
        format,
        "  -w, --workspace <path>     Workspace root (default: current dir)"
    );
    human!(
        format,
        "  -c, --continue             Continue the last session"
    );
    human!(
        format,
        "  -r, --resume <session-id>  Resume a specific session"
    );
    human!(
        format,
        "      --harness-mode <mode>  Harness mode: standard (default) | minimal"
    );
    human!(
        format,
        "      --minimal              Shorthand for --harness-mode minimal"
    );
    human!(
        format,
        "  -v, --verbose              Expand full tool output and print diagnostic logs to stderr"
    );
    human!(format, "      --key, --api-key <key> Provider API key");
    human!(format, "");
}

/// `print_usage` 的分域片段（纯拆分：输出逐字一致）。
fn print_usage_headless_section(format: OutputFormat) {
    human!(format, "Headless delivery form (wave-59 / PA-164):");
    human!(
        format,
        "  --output-format <fmt>      text | json | jsonl | sse (default: text)"
    );
    human!(format, "                             json: stdout emits a single final ResultEnvelope JSON (default quiet stderr)");
    human!(format, "                             jsonl/sse: stdout carries events only, diagnostics go to stderr");
    human!(format, "  -q, --quiet                Suppress non-error stderr diagnostics and startup banner");
    human!(format, "  --no-persist               Keep session & graph state in memory only (no writes to ~/.pony-agent/cli-state)");
    human!(format, "  --result-json <path>       Write the result envelope (pony.headless.result.v1) atomically");
    human!(
        format,
        "                             tmp `create_new` + 0600 + rename (no predictable temp name)"
    );
    human!(
        format,
        "  --permission-mode <mode>   Aliases: deny | read-only | read_only  → read_only"
    );
    human!(format, "                                        workspace-write | workspace_write → workspace_write");
    human!(
        format,
        "                                        full-access | full_access         → full_access"
    );
    human!(
        format,
        "                             Default is MODE-DEPENDENT:"
    );
    human!(format, "                               text           : workspace-write (headless_workspace_write, NonInteractive)");
    human!(
        format,
        "                               json/jsonl/sse : deny (read-only / headless_readonly) — fail-closed"
    );
    human!(format, "  --non-interactive          Force headless non-interactive mode (no REPL, prompts, or TTY pickers)");
    human!(format, "  --allowed-tools <csv>      Allowlist of exact tool names (comma-separated, repeatable; no wildcards)");
    human!(format, "  --disallowed-tools <csv>   Denylist of exact tool names (comma-separated, repeatable; no wildcards)");
    human!(format, "  --max-tool-hops <n>        Cap per-turn tool hops (1..=1000)");
    human!(format, "  --timeout-secs <n>         Bound the turn (0..=86400); expiry exits with code 7 (Timeout)");
    human!(format, "                             jsonl/sse: a `headless:timeout` marker line is emitted on expiry");
    human!(format, "  -h, --help                 Show this help");
    human!(format, "");
    human!(
        format,
        "Machine-readable modes (json / jsonl / sse) and --non-interactive require -p or piped stdin"
    );
    human!(format, "(without either, the CLI exits 2 Usage instead of entering interactive REPL).");
    human!(
        format,
        "Permission tiers are enforced via Recipe + ExecutionPolicy: read-only/deny (headless_readonly),"
    );
    human!(
        format,
        "workspace-write (headless_workspace_write), full-access (workspace write + external read)."
    );
    human!(format, "");
}

/// `print_usage` 的分域片段（纯拆分：输出逐字一致）。
fn print_usage_maintenance_section(format: OutputFormat) {
    human!(format, "Maintenance subcommands (ADR 0099):");
    human!(
        format,
        "  ponycli sessions backfill [--dry-run] [--db <path>]"
    );
    human!(
        format,
        "  ponycli sessions rebuild-index [--dry-run | --explain <session-id>] [--db <path>]"
    );
    human!(
        format,
        "                             --explain: per-field diff summary (counts + first 80 chars),"
    );
    human!(
        format,
        "                             prints `no difference` when the log fold matches the index"
    );
    human!(
        format,
        "  ponycli sessions export <session-id> --out <path> [--db <path>] [--format dir|tar]"
    );
    human!(
        format,
        "                             Bundle = manifest.json + events.jsonl + attachments/;"
    );
    human!(
        format,
        "                             `tar` is uncompressed ustar (single file, no zstd yet)"
    );
    human!(
        format,
        "  ponycli sessions migrate-logs [--dry-run] [--db <path>] [--force]"
    );
    human!(
        format,
        "                             Grandfather→log backfill (synthesized streams are"
    );
    human!(format, "                             tagged source.kind=migrated-from-blob; blob kept for rollback)");
    human!(
        format,
        "  ponycli sessions vacuum [--dry-run] [--db <path>]"
    );
    human!(
        format,
        "                             Reclaim freelist holes (auto_vacuum=FULL +"
    );
    human!(
        format,
        "                             VACUUM) and truncate WAL. Disk footprint only —"
    );
    human!(
        format,
        "                             holes do NOT slow startup (A/B: identical read bytes)."
    );
    human!(
        format,
        "                             Takes `<db>.lock`; exit 3 when held elsewhere"
    );
    human!(
        format,
        "  ponycli sessions import <path> [--db <path>] [--dry-run] [--force]"
    );
    human!(
        format,
        "                             Import writes ONLY the session log + attachments:"
    );
    human!(
        format,
        "                             SQLite index is rebuilt by `sessions rebuild-index`."
    );
    human!(
        format,
        "                             manifest is not self-hashed; the event stream is"
    );
    human!(
        format,
        "                             structurally re-validated (header/seq/eventCount)"
    );
    human!(
        format,
        "  ponycli config effective   One-line JSON: disk_policy vs effective_policy"
    );
    human!(
        format,
        "                             (+ clamped_fields, aggregate_budget_ms,"
    );
    human!(
        format,
        "                             per_attempt_effective_timeout_ms); no secrets"
    );
    human!(format, "  ponycli models list [--provider <id>]");
    human!(
        format,
        "                             One JSON line per model: declaredContextWindowTokens"
    );
    human!(
        format,
        "                             (disk truth) / contextWindowTokens (effective) / source"
    );
    human!(
        format,
        "  ponycli models set-window --provider <id> --model <id> --window <v>"
    );
    human!(
        format,
        "                             v = 200000 | 200K | 1M | clear ('clear' removes the"
    );
    human!(
        format,
        "                             declaration so the capability preset fills it again)."
    );
    human!(
        format,
        "                             Touches only that one key; siblings are untouched."
    );
    human!(format, "Sessions subcommand exit codes: 0 ok / 2 invalid bundle / 3 target exists or maintenance lock busy / 4 degraded");
    human!(format, "");
}

/// `print_usage` 的分域片段（纯拆分：输出逐字一致）。
fn print_usage_acp_section(format: OutputFormat) {
    human!(format, "ACP agent host mode (B151/P2):");
    human!(format, "  ponycli acp --list");
    human!(
        format,
        "  ponycli acp --agent <id> --list-sessions [--session-cursor <c>] [--session-limit <n>]"
    );
    human!(
        format,
        "  ponycli acp --agent <id> -p <text> [--output-format text|jsonl|sse]"
    );
    human!(
        format,
        "              [--workspace <dir>] [--timeout-secs <n>] [--resume <session-id>]"
    );
    human!(
        format,
        "  --agent     ACP agent id from acp-agents.json (opencode | antigravity | ...)"
    );
    human!(
        format,
        "  --list      Print configured agents as JSON lines ({{id,label,command,args,builtin}})"
    );
    human!(
        format,
        "  --list-sessions  List that agent's sessions as JSON lines (JSONL): one line per"
    );
    human!(
        format,
        "              session {{sessionId,cwd,title?,updatedAt?,additionalDirectories?}}, plus a"
    );
    human!(format, "              trailing {{\"nextCursor\"}} line when the agent returns one; empty list = exit 0,");
    human!(
        format,
        "              zero lines; -32601 = acp_method_not_supported on stderr + non-zero exit."
    );
    human!(
        format,
        "              Mutually exclusive with -p/--prompt (mix = usage error)."
    );
    human!(
        format,
        "  --session-cursor <c>  Pass-through cursor for --list-sessions"
    );
    human!(
        format,
        "  --session-limit <n>   Pass-through page size (>=1) for --list-sessions"
    );
    human!(
        format,
        "  --resume    Resume a session; unsupported agents fail closed with acp_unavailable"
    );
    human!(
        format,
        "  --output-format jsonl/sse: stdout = events only (no banner, no REPL)"
    );
    human!(
        format,
        "  --timeout-secs <n>  Bound the delegated turn (1..=86400); expiry = exit 7"
    );
    human!(
        format,
        "  Run `ponycli acp --help` for the full ACP section."
    );
    human!(format, "");
}

/// `print_usage` 的分域片段（纯拆分：输出逐字一致）。
fn print_usage_exit_codes(format: OutputFormat) {
    human!(
        format,
        "Exit codes: 0 success / 1 internal / 2 usage / 3 config / 4 provider-network"
    );
    human!(
        format,
        "            5 tool-failure / 6 permission-denied (incl. suspended) / 7 timeout"
    );
}


/// 解析本轮 CLI 会话标识（`--resume` > `--continue`（有上次则续）> 新建），并打印会话横幅。
fn resolve_cli_session_id(
    args: &CliArgs,
    format: OutputFormat,
    control_plane: &HostControlPlane,
    tracker: &SessionTracker,
) -> String {
    let suppress = should_suppress_stderr_chatter(format, noise_preference_of(args));
    let style = RenderStyle::detect(if args.verbose {
        Verbosity::Verbose
    } else {
        Verbosity::Normal
    });
    let session_id = if let Some(res) = &args.resume_session_id {
        if !suppress {
            human!(format, "{}\n", format_session_line(res, "resumed", style));
        }
        // C3.1 迁移必要条件（诊断面）：`--resume` 不新建会话、沿用请求的会话标识，必须留一条
        // **结构化**日志（json + trace_id；message 含 "session"），不再依赖裸 stderr 诊断。
        pony_agent_core::agent::otel::log::log_json_with_fields(
            "info",
            "acp resume: session 沿用请求的会话标识（不新建会话）",
            None,
            &[
                ("session_id", serde_json::json!(res)),
                ("resume", serde_json::json!(true)),
            ],
        );
        res.clone()
    } else if args.continue_last {
        if let Some(last) = tracker.get_last() {
            if !suppress {
                human!(format, "{}\n", format_session_line(&last, "continued", style));
            }
            last
        } else {
            let fresh = new_cli_session_id(control_plane);
            if !suppress {
                human!(format, "{}\n", format_session_line(&fresh, "new", style));
            }
            fresh
        }
    } else {
        let fresh = new_cli_session_id(control_plane);
        if !suppress {
            human!(format, "{}\n", format_session_line(&fresh, "new", style));
        }
        fresh
    };

    session_id
}

/// 可观测性引导（Wave-5 P0 修复：CLI/TUI 交付形态此前**完全没有** tracing 与 issue 引导）。
///
/// 契约：
/// - 装配 panic hook（崩溃上报 PonySentry）与 OTel provider（trace 导出）；
/// - 配置解析与 Tauri 侧**同一套语义**：settings 持久化 > 环境变量 > 内置公网默认端点；
/// - **上报门禁默认关闭**（`agentTraceReporting` 缺省 `false`），需用户在设置里显式开启
///   （写入 `~/.config/pony-agent/settings.json`）才会产生 span 与导出；关闭态零 span 零 egress；
/// - 失败只降级为 `log_json("warn", ...)`：绝不 panic、绝不阻塞启动（trace 不可用不阻断业务）。
/// 可观测性装配前置说明（路径规则不在此处）。
///
/// wave-59（契约 C1）：`jsonl`/`sse` 模式下 stdout 只承载事件，故本装配点先把 JSON
/// 日志的缺省输出目标改道 stderr（`otel::log::set_stderr_output`）——text 模式行为不变；
/// TUI 在自己的 stderr 成功重定向到运行日志后也调用同一开关（ADR 0063），Tauri 不调用。
///
/// 日志落盘路径取 `otel::log::bin_log_file_path()` 单源（轮转 512KiB / 降级 / 脱敏同样复用
/// `otel::log` 既有实现），本文件不再自持一份路径规则。
fn noise_preference_of(args: &CliArgs) -> NoisePreference {
    if args.quiet { NoisePreference::Quiet } else if args.verbose { NoisePreference::Verbose } else { NoisePreference::Default }
}
struct ObservabilityBootstrap;

impl ObservabilityBootstrap {
    fn install(
        output_format: OutputFormat,
        verbosity: Verbosity,
        noise: NoisePreference,
        persistence: PersistenceMode,
    ) -> Self {
        // Wave-5 P0-A：先装配日志落盘路径（512KiB 轮转 / 降级 / 脱敏），再决定控制台静默；
        // `--no-persist` 时跳过本地日志落盘，保持严格零磁盘写入。
        if persistence == PersistenceMode::Persist {
            if let Some(log_path) = pony_agent_core::agent::otel::log::bin_log_file_path() {
                pony_agent_core::agent::otel::log::set_log_file_path(log_path);
            }
        } else {
            pony_agent_core::agent::workspace_hotloader::disable_baseline_persistence();
        }
        // 契约 C1：结构化模式下 stdout 仅承载事件/终态 JSON、诊断日志走 stderr；
        // 显式 `-q`/`--quiet` 或 `--output-format json`（未显式 `-v`）时抑制 stderr 控制台输出。
        pony_agent_core::agent::otel::log::set_stderr_output(true);
        let console = select_console_output(output_format, verbosity, noise, persistence);
        pony_agent_core::agent::otel::log::set_console_output(console);
        // Wave-5 P0-B：仅 CLI/TUI 打开 core 侧 turn 失败上报（桌面端由前端 `TurnExecutionFailed`
        // 上报，保持关闭以避免重复 issue）。
        pony_agent_core::agent::ponysentry::enable_turn_failure_capture(true);

        // settings 优先（与 `src-tauri` 的 `load_app_settings` 等价的双路径同步）。
        let settings = pony_agent_core::agent::app_settings::AppSettingsStore::new().load_view();
        let force_trace_reporting = matches!(
            std::env::var("PONY_OTEL_FORCE_REPORT")
                .ok()
                .as_deref()
                .map(str::trim),
            Some("1" | "true" | "TRUE" | "yes" | "on")
        );
        pony_agent_core::agent::otel::set_agent_trace_reporting(
            settings.agent_trace_reporting || force_trace_reporting,
        );
        pony_agent_core::agent::cost::set_budget_usd(settings.cost_budget_usd);
        // Wave-7：用量治理策略（None ⇒ 默认：enforcement=false，软告警不阻断）。
        pony_agent_core::agent::usage_governance::set_policy(
            settings.usage_governance_policy.clone(),
        );

        let snapshot = settings.otel_settings_snapshot();
        pony_agent_core::agent::otel::set_client_surface("cli");
        if let Err(err) = pony_agent_core::agent::otel::init(
            pony_agent_core::agent::otel::OtelConfig::from_settings(Some(&snapshot)),
        ) {
            pony_agent_core::agent::otel::log::log_json(
                "warn",
                &format!("otel 装配失败，trace 上报已禁用：{err}"),
                None,
            );
        }
        // PonySentry 凭据分发（settings > env > 构建期 option_env! > 缺省）。
        // 无 token ⇒ fail-closed 零 egress；token 不进任何日志/Debug。
        // 历史缺口：CLI/TUI 只有构建期烧录通道，桌面端之外的形态一条 issue 都发不出去。
        let ponysentry_settings = settings.ponysentry_settings_snapshot();
        pony_agent_core::agent::ponysentry::init_from_settings(Some(&ponysentry_settings));
        Self
    }
}

impl Drop for ObservabilityBootstrap {
    /// 退出清理（正常 return / 主循环结束 / Ctrl-C 交由 TUI 循环返回后）：先有界 flush，
    /// 再有界 shutdown（各 1000ms，合计 ≤3000ms，幂等，不因网络悬挂卡死退出）。
    fn drop(&mut self) {
        // 先排空 issue 上报队列（有界 1500ms，避免 `--prompt` 这类「报错即退出」丢 issue），
        // 再有界 flush 未到调度周期的尾批 span（r2-dim1 F1），最后关闭 OTel provider。
        pony_agent_core::agent::ponysentry::flush();
        pony_agent_core::agent::otel::flush_on_exit("cli-drop");
        pony_agent_core::agent::otel::shutdown();
    }
}

/// 进程收口：先显式 drop 可观测性 guard（`std::process::exit` 会跳过 `Drop`，
/// 不显式 drop 就会丢 issue/span flush），再按终态退出码退出。
///
/// 契约 C2：终端 ExitCode 直接传给 `std::process::exit`，不得改写为 0。
fn finish(code: ExitCode, observability: ObservabilityBootstrap) -> ! {
    drop(observability);
    std::process::exit(code.code());
}

/// ADR 0099 阶段 0（E8 / I4）：孤儿会话回填维护入口。
///
/// `ponycli sessions backfill [--dry-run] [--db <path>]`
/// - 默认操作 `~/.local/share/PonyAgent/sessions.db`（`--db` 可指向副本）；
/// - `--dry-run` 只报告影响面（`backfilled` / `retired` / `checksum_mismatch`），**不写库**；
/// - 回填源只允许 `turn_events ∪ normalized_*`，绝不以 `sessions` 表为源。
fn run_sessions_backfill_if_requested() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("sessions")
        || args.get(2).map(String::as_str) != Some("backfill")
    {
        return None;
    }
    let dry_run = args.iter().any(|arg| arg == "--dry-run");
    let db_path = args
        .iter()
        .position(|arg| arg == "--db")
        .and_then(|index| args.get(index + 1))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(pony_agent_core::agent::sqlite_session::default_sqlite_path);
    // `--db` 只接受「已存在 + .db 后缀 + 会话库结构自检通过」的路径，拒绝任意路径注入。
    if let Err(error) = validate_backfill_db(&db_path) {
        eprintln!("[ponycli] sessions backfill 参数错误：{error}");
        return Some(2);
    }
    let backend = if dry_run {
        // 预演必须零写入：`mode=ro` + `query_only`，不建表、不迁移、不改 journal_mode。
        pony_agent_core::agent::sqlite_session::SqliteSessionBackend::new_read_only(db_path.clone())
    } else {
        pony_agent_core::agent::sqlite_session::SqliteSessionBackend::new_with_trace_mode(
            db_path.clone(),
            pony_agent_core::agent::session::SeparateTraceTableMode::WriteSeparate,
        )
    };
    let result = if dry_run {
        backend.backfill_orphan_sessions_dry_run()
    } else {
        backend.backfill_orphan_sessions()
    };
    match result {
        Ok(report) => {
            println!("db: {}", db_path.display());
            println!(
                "mode: {}",
                if dry_run {
                    "dry-run（只报告，不写库）"
                } else {
                    "apply（写回 blob 行）"
                }
            );
            println!(
                "backfilled({}): {:?}",
                report.backfilled.len(),
                report.backfilled
            );
            println!("retired({}): {:?}", report.retired.len(), report.retired);
            println!(
                "checksum_mismatch({}): {:?}",
                report.checksum_mismatch.len(),
                report.checksum_mismatch
            );
            Some(0)
        }
        Err(error) => {
            eprintln!("[ponycli] sessions backfill 失败：{error}");
            Some(1)
        }
    }
}

/// `ponycli sessions rebuild-index [--dry-run | --explain <session-id>] [--db <path>]`
///
/// ADR 0099 阶段 2：**从会话日志（真源）fold 出状态并重建 SQLite 索引**。
/// - 只覆盖「有日志文件」的会话；索引里有、日志里没有的会话**原封不动**（计入
///   `skipped_no_log`）——存量库的会话都还没有日志文件，误当成空会话会清空真实历史；
/// - 墓碑（`RemoveSession`）不重建：删除单调不可复活；
/// - `--dry-run` 只报告影响面（含 `mismatched` 双读差异），**不写库**；
/// - `--explain <session-id>`（阶段 3-D）：只读诊断，逐字段打印差异摘要
///   （`字段 | fold: … | index: …`，只有条数 + 首条前 80 字符，**不打印大字段全文**），
///   无差异打印 `no difference`；与 `--dry-run` **互斥**（explain 本身零写入）；
/// - `--db` 复用 `sessions backfill` 的同一条校验（不存在/非 .db/缺 sessions 表 ⇒ EXIT=2）。
fn run_sessions_rebuild_index_if_requested() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("sessions")
        || args.get(2).map(String::as_str) != Some("rebuild-index")
    {
        return None;
    }
    let dry_run = args.iter().any(|arg| arg == "--dry-run");
    let explain_target = flag_value(&args, "--explain");
    let db_path = args
        .iter()
        .position(|arg| arg == "--db")
        .and_then(|index| args.get(index + 1))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(pony_agent_core::agent::sqlite_session::default_sqlite_path);
    if let Err(error) = validate_backfill_db(&db_path) {
        eprintln!("[ponycli] sessions rebuild-index 参数错误：{error}");
        return Some(2);
    }
    // 阶段 3-D：`--explain <id>` 与 `--dry-run` 互斥（explain 只读诊断、本就零写入）。
    if explain_target.is_some() && dry_run {
        eprintln!("[ponycli] `--explain <session-id>` 与 `--dry-run` 互斥：explain 已是零写入诊断");
        return Some(2);
    }
    if let Some(session_id) = explain_target {
        let backend = pony_agent_core::agent::sqlite_session::SqliteSessionBackend::new_read_only(
            db_path.clone(),
        );
        let log_root = pony_agent_core::agent::session::session_log_root_for_db(&db_path);
        match backend.explain_session_parity(&session_id) {
            Ok(lines) => {
                println!("db: {}", db_path.display());
                println!("log-root: {}", log_root.display());
                println!("mode: explain（只读诊断，不写库）");
                println!("session: {session_id}");
                for line in &lines {
                    println!("{line}");
                }
                println!(
                    "note: 摘要只含条数与首条前 80 字符；比较口径与 rebuild-index 的 mismatched 同源"
                );
                return Some(0);
            }
            Err(error) => {
                eprintln!("[ponycli] sessions rebuild-index --explain 失败：{error}");
                return Some(1);
            }
        }
    }
    let backend = if dry_run {
        pony_agent_core::agent::sqlite_session::SqliteSessionBackend::new_read_only(db_path.clone())
    } else {
        pony_agent_core::agent::sqlite_session::SqliteSessionBackend::new_with_trace_mode(
            db_path.clone(),
            pony_agent_core::agent::session::SeparateTraceTableMode::WriteSeparate,
        )
    };
    let options = pony_agent_core::agent::session::RebuildOptions { dry_run };
    match pony_agent_core::agent::session::rebuild_index(&backend, options) {
        Ok(report) => {
            println!("db: {}", db_path.display());
            println!(
                "log-root: {}",
                pony_agent_core::agent::session::session_log_root_for_db(&db_path).display()
            );
            println!(
                "mode: {}",
                if dry_run {
                    "dry-run（只报告，不写索引）"
                } else {
                    "apply（用 fold 结果覆盖索引）"
                }
            );
            println!("summary: {}", report.summary_line(dry_run));
            println!("scanned: {}", report.scanned);
            println!("rebuilt({}): {:?}", report.rebuilt.len(), report.rebuilt);
            println!("skipped_no_log: {}", report.skipped_no_log);
            println!(
                "skipped_deleted({}): {:?}",
                report.skipped_deleted.len(),
                report.skipped_deleted
            );
            println!("failed({}): {:?}", report.failed.len(), report.failed);
            println!(
                "mismatched({}): {:?}",
                report.mismatched.len(),
                report.mismatched
            );
            Some(0)
        }
        Err(error) => {
            eprintln!("[ponycli] sessions rebuild-index 失败：{error}");
            Some(1)
        }
    }
}

/// 会话维护子命令的统一入口（`main` 里只留一行拦截，避免主函数继续膨胀）。
///
/// 顺序即优先级，互斥（命令行只能命中其中一个），返回值 = 进程退出码：
/// `backfill`（阶段 0）、`rebuild-index`（阶段 2-A）、`export` / `import`（阶段 3-A）、
/// `migrate-logs`（阶段 3-B）、`config effective`（PA-174 F3 生效策略观测）。
/// 参数里出现 `--help` / `-h` ⇒ 维护子命令必须让路（零写入、零副作用）。
///
/// 事故现场（2026-11-10）：维护子命令在常规参数解析之前拦截，因此 `ponycli sessions vacuum --help`
/// 曾**真的执行**了破坏性维护——实测把真实库 `~/.local/share/PonyAgent/sessions.db` 从 1144MB
/// VACUUM 到 743MB（`integrity_check=ok`、行数不变，但不是用户意图）。
fn is_help_request(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--help" || arg == "-h")
}

/// 维护子命令的统一入口。
///
/// **安全护栏（2026-11-10 事故现场）**：维护子命令在常规参数解析之前拦截，因此
/// `ponycli sessions vacuum --help` 曾经**真的执行**了破坏性维护（实测把真实库
/// `~/.local/share/PonyAgent/sessions.db` 从 1144MB VACUUM 到 743MB——数据完好，但不是用户意图）。
/// 现在任何 `--help` / `-h` 一律不进维护分支：交回常规解析器打印用法，零写入、零副作用。
fn run_maintenance_subcommand_if_requested() -> Option<i32> {
    let argv: Vec<String> = std::env::args().collect();
    if is_help_request(&argv) {
        // 维护命名空间下的 `--help` 明确打印用法（而不是把 `--db` 当成未知参数报错）。
        if matches!(
            argv.get(1).map(String::as_str),
            Some("sessions") | Some("config") | Some("models")
        ) {
            print_usage(OutputFormat::Text);
            return Some(0);
        }
        return None;
    }
    if let Some(code) = run_sessions_backfill_if_requested()
        .or_else(run_sessions_rebuild_index_if_requested)
        .or_else(run_sessions_export_if_requested)
        .or_else(run_sessions_import_if_requested)
        .or_else(run_sessions_migrate_logs_if_requested)
        .or_else(run_sessions_vacuum_if_requested)
        .or_else(run_config_effective_if_requested)
        // 模型配置面（窗口声明）：与 TUI `/models` 的 `w` 同一真源，定点写入不整份重写。
        .or_else(run_models_subcommand_if_requested)
    {
        return Some(code);
    }
    match argv.get(1).map(String::as_str) {
        Some("sessions") => {
            let sub = argv.get(2).map_or("<missing>", String::as_str);
            eprintln!(
                "[ponycli] sessions：未知或缺少子命令 `{sub}`（可用：backfill | rebuild-index | export | import | migrate-logs | vacuum）"
            );
            Some(2)
        }
        Some("config") => {
            let sub = argv.get(2).map_or("<missing>", String::as_str);
            eprintln!("[ponycli] config：未知或缺少子命令 `{sub}`（可用：effective）");
            Some(2)
        }
        _ => None,
    }
}

/// `ponycli config effective`：打印**生效策略**报告（单行 JSON 到 stdout，exit 0）。
///
/// PA-174 F3：`load_view()` 给磁盘原值（PA-173 D1 后越界值不再被改写），`upstream_policy()`
/// 给钳制后的生效值；二者一起由 `upstream_policy_report` 暴露，让「配置被钳制」这件事可见，
/// 而不是用户永远只看到自己填的零值。报告只含三个策略字段，**不含任何密钥**。
fn run_config_effective_if_requested() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("config")
        || args.get(2).map(String::as_str) != Some("effective")
    {
        return None;
    }
    let store = ProviderRegistryStore::new();
    let disk_policy = store.load_view().upstream_policy;
    let effective_policy = store.upstream_policy();
    let report =
        pony_agent_core::agent::config::upstream_policy_report(&disk_policy, &effective_policy);
    match serde_json::to_string(&report) {
        Ok(line) => {
            println!("{line}");
            Some(0)
        }
        Err(error) => {
            eprintln!("[ponycli] config effective 序列化失败：{error}");
            Some(1)
        }
    }
}

/// `ponycli models list [--provider <id>]`
/// `ponycli models set-window --provider <id> --model <id> --window <200K|1M|200000|clear>`
///
/// 与 TUI `/models` 面板的 `w` 共用同一真源 `agent::model_window`：**定点**改
/// `providers[].models[].capabilities.contextWindowTokens` 一个键，未声明的模型保持未声明
/// （不会被归一化补成 256000）。CLI 此前完全没有 provider/model 配置面，窗口只能手改文件
/// 或用桌面端（ADR 2026-11-14-model-declared-window-tui-entry）。
///
/// 输出：每行一个 JSON（`list` = 每个模型一行；`set-window` = 写入后的单条）。
///
/// 退出码：`0` 成功 / `2` 参数非法 / `3` 未命中模型或落盘失败。
fn run_models_subcommand_if_requested() -> Option<i32> {
    const USAGE: &str = "用法：ponycli models list [--provider <id>]\n      ponycli models set-window --provider <id> --model <id> --window <200K|1M|200000|clear>";

    let args: Vec<String> = std::env::args().collect();
    let command = match parse_models_command(&args) {
        Ok(Some(command)) => command,
        Ok(None) => return None,
        Err(error) => {
            eprintln!("[ponycli] models：{error}");
            eprintln!("{USAGE}");
            return Some(2);
        }
    };

    let store = ProviderRegistryStore::new();
    let reports = match execute_models_command(&store, &command) {
        Ok(reports) => reports,
        Err(error) => {
            eprintln!("[ponycli] models 失败：{error}");
            return Some(3);
        }
    };
    for report in reports {
        match serde_json::to_string(&report) {
            Ok(line) => emit_stdout_line(&line),
            Err(error) => {
                eprintln!("[ponycli] models 序列化失败：{error}");
                return Some(1);
            }
        }
    }
    Some(0)
}

/// `ponycli sessions migrate-logs [--dry-run] [--db <path>] [--force]`
///
/// ADR 0099 阶段 3-B（方案 A）：把**只有索引 blob、没有日志**的存量会话（grandfather）
/// 转正为日志真源 —— 从 blob 状态合成事件流，写临时目录、`fold` 回来**逐字段比对**，
/// 一致才原子发布到正式日志路径。
///
/// 三条用户可见承诺（帮助文本与输出都写明）：
/// - **迁移后保留 blob 作回滚面**（不删 `sessions` 行；出问题删日志目录即回到老读路径）；
/// - 合成日志已在 header 标记 `source.kind = "migrated-from-blob"`，**不是原始过程流**；
/// - 不一致的会话**不落盘、不改原数据**，只在报告里列出。
///
/// 退出码：`0` 全部成功或无事可做 / `2` 参数或库非法 / `5` 存在 mismatched 或 failed。
fn run_sessions_migrate_logs_if_requested() -> Option<i32> {
    use pony_agent_core::agent::session::{migrate_grandfathered_sessions, MigrateOptions};
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("sessions")
        || args.get(2).map(String::as_str) != Some("migrate-logs")
    {
        return None;
    }
    let dry_run = args.iter().any(|arg| arg == "--dry-run");
    let force = args.iter().any(|arg| arg == "--force");
    let db_path = flag_value(&args, "--db")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(pony_agent_core::agent::sqlite_session::default_sqlite_path);
    if let Err(error) = validate_backfill_db(&db_path) {
        eprintln!("[ponycli] sessions migrate-logs 参数错误：{error}");
        return Some(2);
    }
    // 预演必须零写入：`mode=ro` + `query_only`，不建表、不迁移、不改 journal_mode。
    let backend = if dry_run {
        pony_agent_core::agent::sqlite_session::SqliteSessionBackend::new_read_only(db_path.clone())
    } else {
        pony_agent_core::agent::sqlite_session::SqliteSessionBackend::new_with_trace_mode(
            db_path.clone(),
            pony_agent_core::agent::session::SeparateTraceTableMode::WriteSeparate,
        )
    };
    let log_root = pony_agent_core::agent::session::session_log_root_for_db(&db_path);
    match migrate_grandfathered_sessions(&backend, MigrateOptions { dry_run, force }) {
        Ok(report) => {
            println!("db: {}", db_path.display());
            println!("log-root: {}", log_root.display());
            println!(
                "mode: {}",
                if dry_run {
                    "dry-run（只合成+校验，零写入）"
                } else {
                    "apply（写合成日志；**保留 blob 作回滚面**）"
                }
            );
            println!("summary: {}", report.summary_line());
            println!("scanned: {}", report.scanned);
            println!("migrated({}): {:?}", report.migrated.len(), report.migrated);
            println!("skipped_has_log: {}", report.skipped_has_log);
            println!(
                "remigrated({}): {:?}",
                report.remigrated.len(),
                report.remigrated
            );
            println!("mismatched({}):", report.mismatched.len());
            for (session_id, reason) in &report.mismatched {
                println!("  - {session_id}: {reason}");
            }
            println!("failed({}):", report.failed.len());
            for (session_id, reason) in &report.failed {
                println!("  - {session_id}: {reason}");
            }
            println!(
                "note: 合成日志 header 标记 source.kind = \"migrated-from-blob\"（不是原始过程流）；blob 行保留作回滚面"
            );
            println!("note: 索引不受影响；这些会话此后「删掉索引行仍可读」由日志真源保证");
            Some(report.exit_code())
        }
        Err(error) => {
            eprintln!("[ponycli] sessions migrate-logs 失败：{error}");
            Some(1)
        }
    }
}

/// `ponycli sessions vacuum [--dry-run] [--db <path>]`
///
/// B046：会话库的**磁盘占用**回收（与启动性能无关，别拿「提速」当理由改它）：
/// `DELETE` 一行大 trace 会一次性释放整块页（实测 +1066 页 / 4.2MB），而库是
/// `auto_vacuum=OFF` ⇒ 这些页**永不复用**、文件只增不减（真实库 1.2GB 里 455MB 是空洞）。
/// 同一份快照 A/B 已证伪「空洞拖慢启动」：首帧前读盘字节完全一致（SQLite 扫表不碰 freelist）。
///
/// 本命令做两件事，**必须一起做**：
/// 1. `PRAGMA auto_vacuum=FULL` + `VACUUM`（只 VACUUM 不改模式 ⇒ 空洞会再涨回来；
///    INCREMENTAL 实测收不动，见 `reclaim_session_store_space` 的对照表）；
/// 2. `wal_checkpoint(TRUNCATE)` 把 `-wal` 归零（真实库曾积 431MB）。
///
/// `--dry-run`：只读探针，打印 `page_size / page_count / freelist / auto_vacuum / -wal`，
/// 对库文件零写入。非 dry-run 是**破坏性维护**：必须拿到 `<db>.lock`，抢不到即拒绝。
///
/// 退出码：`0` 成功 / `2` 参数或库非法 / `3` 维护锁被其他进程持有 / `1` 执行失败。
fn run_sessions_vacuum_if_requested() -> Option<i32> {
    use pony_agent_core::agent::sqlite_session::{
        inspect_session_store, reclaim_session_store_space,
    };
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("sessions")
        || args.get(2).map(String::as_str) != Some("vacuum")
    {
        return None;
    }
    let dry_run = args.iter().any(|arg| arg == "--dry-run");
    let db_path = flag_value(&args, "--db")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(pony_agent_core::agent::sqlite_session::default_sqlite_path);
    if let Err(error) = validate_backfill_db(&db_path) {
        eprintln!("[ponycli] sessions vacuum 参数错误：{error}");
        return Some(2);
    }
    println!("db: {}", db_path.display());
    if dry_run {
        return match inspect_session_store(&db_path) {
            Ok(footprint) => {
                println!("mode: dry-run（只读探针，零写入）");
                println!("footprint: {}", footprint.summary_line());
                println!(
                    "reclaimable: {}MB（freelist {} 页）",
                    footprint.freelist_bytes() / (1024 * 1024),
                    footprint.freelist_pages
                );
                println!(
                    "note: auto_vacuum={} —— {}",
                    footprint.auto_vacuum,
                    if footprint.auto_vacuum == 1 {
                        "已是 FULL（删除即回收），apply 只做一次 VACUUM 收掉既有空洞"
                    } else {
                        "apply 会切到 `auto_vacuum=FULL` 并整库 VACUUM（约 2 倍临时空间）"
                    }
                );
                Some(0)
            }
            Err(error) => {
                eprintln!("[ponycli] sessions vacuum --dry-run 失败：{error}");
                Some(1)
            }
        };
    }
    match reclaim_session_store_space(&db_path) {
        Ok(report) => {
            println!(
                "mode: apply（{}）",
                if report.switched_to_full {
                    "auto_vacuum=FULL + VACUUM（**模式已切换：此后删除自己回收空间，不再留洞**）"
                } else {
                    "已是 FULL，只做一次 VACUUM 收掉既有空洞"
                }
            );
            println!(
                "before: {}MB freelist={} 页",
                report.db_bytes_before / (1024 * 1024),
                report.freelist_pages_before
            );
            println!(
                "after:  {}MB freelist={} 页",
                report.db_bytes_after / (1024 * 1024),
                report.freelist_pages_after
            );
            println!(
                "auto_vacuum: {} → {}（page_size={}KB elapsed={}ms）",
                report.auto_vacuum_before,
                report.auto_vacuum_after,
                report.page_size_bytes / 1024,
                report.elapsed_ms
            );
            println!("summary: {}", report.summary_line());
            Some(0)
        }
        Err(error) => {
            if error.starts_with("maintenance_lock_busy") {
                eprintln!("[ponycli] sessions vacuum 拒绝执行：{error}");
                return Some(3);
            }
            eprintln!("[ponycli] sessions vacuum 失败：{error}");
            Some(1)
        }
    }
}

/// `ponycli sessions export <session-id> --out <path> [--db <path>] [--format dir|tar]`
///
/// ADR 0099 阶段 3-A（D5 传输格式的第一块）：把会话日志导出成**目录包**
/// （`manifest.json` + `events.jsonl` + `attachments/`）或**单文件包**（最小 ustar `.tar`，
/// 不压缩；压缩形态需要新增依赖，留作后续 ADR）。
///
/// 退出码：`0` 全成功 / `2` 参数或校验失败（会话不存在、目标已存在）/ `4` 包已产出但
/// 附件降级（附件实体缺失等，报告逐条列出）/ `1` IO 失败。
fn run_sessions_export_if_requested() -> Option<i32> {
    use pony_agent_core::agent::session::{export_session, session_log_root_for_db, BundleFormat};
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("sessions")
        || args.get(2).map(String::as_str) != Some("export")
    {
        return None;
    }
    let Some(session_id) = args.get(3).filter(|arg| !arg.starts_with("--")).cloned() else {
        eprintln!("[ponycli] sessions export 用法：ponycli sessions export <session-id> --out <path> [--db <path>] [--format dir|tar]");
        return Some(2);
    };
    let Some(out_raw) = flag_value(&args, "--out") else {
        eprintln!("[ponycli] sessions export 缺 `--out <path>`（目录形态指向目录，tar 形态指向 .tar 文件）");
        return Some(2);
    };
    if out_raw == "-" {
        eprintln!("[ponycli] sessions export 暂不支持 `--out -`（stdout 字节流）：请指定文件路径；单文件形态用 `--format tar`");
        return Some(2);
    }
    let format_raw = flag_value(&args, "--format").unwrap_or_else(|| "dir".to_string());
    let Some(format) = BundleFormat::parse(&format_raw) else {
        eprintln!(
            "[ponycli] sessions export 不支持的 `--format {format_raw}`（可选 `dir` / `tar`）"
        );
        return Some(2);
    };
    let db_path = flag_value(&args, "--db")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(pony_agent_core::agent::sqlite_session::default_sqlite_path);
    let log_root = session_log_root_for_db(&db_path);
    let out_path = std::path::PathBuf::from(&out_raw);
    let attachment_source = db_path.is_file().then_some(db_path.as_path());
    match export_session(
        &log_root,
        &session_id,
        &out_path,
        format,
        env!("CARGO_PKG_VERSION"),
        attachment_source,
    ) {
        Ok(report) => {
            println!("db: {}", db_path.display());
            println!("log-root: {}", log_root.display());
            println!("session: {}", report.session_id);
            println!("cwd: {}", report.cwd);
            println!("out: {}", report.out.display());
            println!("format: {}", report.format_label);
            println!("events: {}", report.event_count);
            println!("lastSeq: {:?}", report.last_seq);
            println!(
                "attachments({}): {:?}",
                report.attachments.len(),
                report.attachments
            );
            println!("bytes: {}", report.total_bytes);
            println!("files({}): {:?}", report.files.len(), report.files);
            if report.warnings.is_empty() {
                println!("warnings: 0");
            } else {
                println!("warnings({}):", report.warnings.len());
                for warning in &report.warnings {
                    println!("  - {warning}");
                }
                println!("注意：附件降级（EXIT=4）——事件已完整入包，附件缺失/不可读项见上表");
            }
            Some(report.exit_code())
        }
        Err(error) => {
            eprintln!(
                "[ponycli] sessions export 失败（EXIT={}）：{error}",
                error.exit_code()
            );
            Some(error.exit_code())
        }
    }
}

/// `ponycli sessions import <path> [--db <path>] [--dry-run] [--force]`
///
/// ADR 0099 阶段 3-A：把会话包导入日志根（`<db 目录>/session-logs/`）。
///
/// **只落日志文件与附件，不写 SQLite 索引** —— 索引是派生视图，导入后请运行
/// `ponycli sessions rebuild-index` 补齐（这正是「索引可删可建」的兑现路径）。
///
/// 退出码：`0` 全成功 / `2` 包校验失败（manifest/format/version/sha256/header/seq，
/// **零落盘**）/ `3` 目标会话已存在且未加 `--force` / `4` 事件导入成功但附件降级 /
/// `1` IO 失败。
fn run_sessions_import_if_requested() -> Option<i32> {
    use pony_agent_core::agent::session::{import_bundle, session_log_root_for_db, ImportOptions};
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("sessions")
        || args.get(2).map(String::as_str) != Some("import")
    {
        return None;
    }
    let Some(bundle_path) = args.get(3).filter(|arg| !arg.starts_with("--")).cloned() else {
        eprintln!("[ponycli] sessions import 用法：ponycli sessions import <path> [--db <path>] [--dry-run] [--force]");
        return Some(2);
    };
    let db_path = flag_value(&args, "--db")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(pony_agent_core::agent::sqlite_session::default_sqlite_path);
    let log_root = session_log_root_for_db(&db_path);
    let options = ImportOptions {
        dry_run: args.iter().any(|arg| arg == "--dry-run"),
        force: args.iter().any(|arg| arg == "--force"),
    };
    match import_bundle(&log_root, std::path::Path::new(&bundle_path), options) {
        Ok(report) => {
            println!("db: {}", db_path.display());
            println!("log-root: {}", log_root.display());
            println!("session: {}", report.session_id);
            println!("cwd: {}", report.cwd);
            println!("target: {}", report.target_dir.display());
            println!(
                "mode: {}",
                if report.dry_run {
                    "dry-run（只校验，零写入）"
                } else {
                    "apply（写日志与附件）"
                }
            );
            println!("events: {}", report.event_count);
            println!("lastSeq: {:?}", report.last_seq);
            println!(
                "attachments({}): {:?}",
                report.attachments.len(),
                report.attachments
            );
            if let Some(backup) = &report.backup {
                println!("backup: {}", backup.display());
            }
            if report.warnings.is_empty() {
                println!("warnings: 0");
            } else {
                println!("warnings({}):", report.warnings.len());
                for warning in &report.warnings {
                    println!("  - {warning}");
                }
                println!("注意：附件降级（EXIT=4）——事件已完整导入，附件缺失/损坏项见上表");
            }
            println!(
                "note: manifest 不参与 sha256 自校验，故导入时对事件流做了结构性校验兜底（header/seq/eventCount）"
            );
            if !report.dry_run {
                println!(
                    "note: 导入只落日志与附件，**不写 SQLite 索引**；请运行 `ponycli sessions rebuild-index` 补齐索引"
                );
            }
            Some(report.exit_code())
        }
        Err(error) => {
            eprintln!(
                "[ponycli] sessions import 失败（EXIT={}）：{error}",
                error.exit_code()
            );
            Some(error.exit_code())
        }
    }
}

/// ADR 0099 阶段 0（E8）：回填目标的路径/结构自检。
///
/// 拒绝：不存在、非普通文件、非 `.db` 后缀、缺 `sessions` 表（不是 PonyAgent 会话库）。
/// 自检本身用**只读**连接，不产生任何写入。
fn validate_backfill_db(path: &std::path::Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("数据库不存在：{}", path.display()));
    }
    if !path.is_file() {
        return Err(format!("不是普通文件：{}", path.display()));
    }
    let is_db_suffix = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.eq_ignore_ascii_case("db"))
        .unwrap_or(false);
    if !is_db_suffix {
        return Err(format!("拒绝非 .db 文件（防路径注入）：{}", path.display()));
    }
    pony_agent_core::agent::verify_session_db_readable(path)
}

/// `ponycli --version` / `-V` 的唯一输出行。
///
/// 版本真源是 workspace 的 `CARGO_PKG_VERSION`（与 `pony` 同一 workspace、同一 `Cargo.toml`），
/// 与 `package.json` / `tauri.conf.json` / `.version.json` 的一致性由 `npm run version:check`
/// 门禁机械保证——因此这里**不再**写任何版本字面量。
pub fn version_banner() -> String {
    format!("ponycli {}", env!("CARGO_PKG_VERSION"))
}

/// B261：`--version` / `-V` 必须像维护与 ACP 子命令一样在常规解析之前拦截，
/// 否则会被 `parse_cli_args` 当成非法参数并落到 Usage(2)，表现为「没有版本输出」。
fn run_version_flag_if_requested() -> Option<i32> {
    let first = std::env::args().nth(1)?;
    if first != "--version" && first != "-V" {
        return None;
    }
    println!("{}", version_banner());
    Some(ExitCode::Success.code())
}

/// 全局分配器：替代 glibc malloc（只在可执行入口声明，B1795831358054）。
///
/// 长驻多线程进程里 glibc 会为每个线程分配独立 malloc arena 且跨线程 free 的内存无法归还 OS；
/// mimalloc 用线程本地堆并按阈值主动 purge，会话空闲后能把内存还给系统。
#[cfg(not(test))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn run_early_intercept_subcommand() -> Option<i32> {
    // `--version` 与维护/宿主子命令均在常规参数解析与 observability 装配之前拦截。
    run_version_flag_if_requested()
        .or_else(run_maintenance_subcommand_if_requested)
        .or_else(run_acp_subcommand_if_requested)
        .or_else(pony_cli::serve_cli::run_serve_subcommand_if_requested)
        .or_else(pony_cli::acp_server::run_acp_server_subcommand_if_requested)
        .or_else(pony_cli::plugin_cli::run_plugin_subcommand_if_requested)
        .or_else(pony_cli::node_cli::run_node_subcommand_if_requested)
}

/// v5 B-BLOCKING-2：json/jsonl/sse 是机读模式，不接受交互式 REPL，缺失输入时一律退 `Usage(2)`。
fn reject_machine_readable_repl(format: OutputFormat, result_json_path: Option<&Path>, observability: ObservabilityBootstrap) -> ! {
    let label = match format {
        OutputFormat::Json => "json",
        OutputFormat::Jsonl => "jsonl",
        OutputFormat::Sse => "sse",
        OutputFormat::Text => unreachable!("text 模式不会进入本分支"),
    };
    let msg = format!("--output-format {label} 是机读模式，不接受交互式 REPL；请用 -p <prompt> 或通过 stdin 管道传入输入（Usage，exit 2）");
    let exit_code = emit_early_json_failure(format, ExitCode::Usage, &msg, result_json_path, &OUTPUT_DEAD, mark_output_dead);
    eprintln!("[pony-headless] {msg}");
    finish(exit_code, observability);
}

fn reject_non_interactive_repl(format: OutputFormat, result_json_path: Option<&Path>, observability: ObservabilityBootstrap) -> ! {
    let msg = "--non-interactive requires -p <prompt> or piped stdin; interactive REPL is disabled (Usage, exit 2)";
    let exit_code = emit_early_json_failure(format, ExitCode::Usage, msg, result_json_path, &OUTPUT_DEAD, mark_output_dead);
    eprintln!("[pony-headless] {msg}");
    finish(exit_code, observability);
}

fn install_early_observability(
    raw_args: &[String],
    parsed: &Result<CliArgs, String>,
) -> (OutputFormat, ObservabilityBootstrap) {
    let early_format = parsed.as_ref().map_or_else(|_| detect_early_output_format(raw_args), |a| a.output_format);
    let early_verbosity = if parsed.as_ref().is_ok_and(|a| a.verbose) { Verbosity::Verbose } else { Verbosity::Normal };
    let early_noise = if parsed.as_ref().map_or_else(|_| detect_early_flag(raw_args, &["-q", "--quiet"]), |a| a.quiet) {
        NoisePreference::Quiet
    } else if early_verbosity.is_verbose() {
        NoisePreference::Verbose
    } else {
        NoisePreference::Default
    };
    let early_persist = if parsed.as_ref().map_or_else(|_| detect_early_flag(raw_args, &["--no-persist"]), |a| a.no_persist) {
        PersistenceMode::NoPersist
    } else {
        PersistenceMode::Persist
    };
    let obs = ObservabilityBootstrap::install(early_format, early_verbosity, early_noise, early_persist);
    (early_format, obs)
}

fn main() {
    if let Some(code) = run_early_intercept_subcommand() {
        std::process::exit(code);
    }
    let _runtime_guard = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
    // 尽早装配 panic hook（崩溃上报），随后解析参数以决定是否需把诊断日志改道 stderr。
    pony_agent_core::agent::ponysentry::install_panic_hook();
    let raw_args: Vec<String> = std::env::args().collect();
    let parsed = parse_cli_args(&raw_args);
    let (early_format, observability) = install_early_observability(&raw_args, &parsed);
    let mut args = match parsed {
        Ok(a) => a,
        Err(err) => {
            let early_rj = detect_early_result_json_path(&raw_args);
            let exit_code = emit_early_json_failure(early_format, ExitCode::Usage, &err, early_rj.as_deref(), &OUTPUT_DEAD, mark_output_dead);
            eprintln!("\x1b[31mArgument Error:\x1b[0m {err}");
            finish(exit_code, observability);
        }
    };

    if args.help_requested {
        print_usage(args.output_format);
        finish(ExitCode::Success, observability);
    }

    if args.subcommand == SubCommand::Init {
        if let Err(e) = handle_init(&args.workspace, args.output_format) {
            eprintln!("\x1b[31mInit Error:\x1b[0m {e}");
            finish(ExitCode::Internal, observability);
        }
        finish(ExitCode::Success, observability);
    }

    let options = HeadlessOptions {
        output_format: args.output_format,
        result_json_path: args.result_json_path.clone(),
        permission_mode: args.permission_mode,
        timeout_secs: args.timeout_secs,
    };
    let format = options.output_format;

    let invocation_mode = pony_cli::invocation_mode::CliInvocationMode::detect_from_process(&args, args.non_interactive);
    if let Err(err) = validate_and_print_startup_banner(&mut args, format, invocation_mode) {
        match err {
            StartupError::Usage(msg) => {
                let exit_code = emit_early_json_failure(format, ExitCode::Usage, &msg, args.result_json_path.as_deref(), &OUTPUT_DEAD, mark_output_dead);
                eprintln!("\x1b[31mError:\x1b[0m {msg}");
                finish(exit_code, observability);
            }
            StartupError::Config(msg) => {
                let exit_code = emit_early_json_failure(format, ExitCode::Config, &msg, args.result_json_path.as_deref(), &OUTPUT_DEAD, mark_output_dead);
                eprintln!("\x1b[31m✘\x1b[0m {msg}");
                finish(exit_code, observability);
            }
        }
    }

    let (control_plane, state_dir) = build_control_plane(&args, invocation_mode);
    let control_plane = Arc::new(control_plane);
    // r1-dim6 F1：把 `-w` 登记为 workspace 并作为会话归属的唯一来源（与 TUI 同构）。
    let bound_workspace_id = bind_workspace_id(&control_plane, &args.workspace);
    let tracker = SessionTracker::new(&state_dir);

    let mut session_id = resolve_cli_session_id(&args, format, &control_plane, &tracker);

    if !args.no_persist {
        tracker.record(&session_id);
    }

    let piped_input = pony_cli::invocation_mode::CliInvocationMode::should_read_piped_stdin(&args)
        .then(pony_cli::invocation_mode::read_stdin_if_piped)
        .flatten();
    let final_prompt = pony_cli::invocation_mode::compose_final_prompt(&args, piped_input);

    if let Some(prompt) = final_prompt {
        // 单发（无头）路径：退出码＝终态映射（契约 C2）。
        let execution = run_single_turn(
            &control_plane,
            &args,
            &options,
            &session_id,
            &prompt,
            bound_workspace_id.as_deref(),
        );
        let (final_envelope, mut exit_code) = persist_turn_result(&execution, &options);
        if format == OutputFormat::Json {
            exit_code = emit_json_and_reconcile_result_file(
                &final_envelope, exit_code, options.result_json_path.as_deref(), &OUTPUT_DEAD, mark_output_dead,
            );
        } else {
            flush_events(&execution.events);
        }
        finish(exit_code, observability);
    }

    if format != OutputFormat::Text {
        reject_machine_readable_repl(format, options.result_json_path.as_deref(), observability);
    }
    if args.non_interactive {
        reject_non_interactive_repl(format, options.result_json_path.as_deref(), observability);
    }

    human!(
        format,
        "\nType your message below (or '/help' for options, '/exit' to quit):"
    );
    let cli_harness_mode = args.harness_mode;
    let stdin = io::stdin();
    let mut reader = stdin.lock();

    loop {
        human_inline!(format, "\n\x1b[1;35mUser > \x1b[0m");
        let _ = io::stdout().flush();

        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(cmd) = SlashCommand::parse(trimmed) {
            match cmd {
                SlashCommand::Exit => {
                    human!(format, "Goodbye!");
                    break;
                }
                SlashCommand::Help => {
                    print_help(format);
                    continue;
                }
                SlashCommand::Clear => {
                    session_id = new_cli_session_id(&control_plane);
                    args.harness_mode = cli_harness_mode;
                    if !args.no_persist {
                        tracker.record(&session_id);
                    }
                    human!(
                        format,
                        "\x1b[32m✔ Context cleared. Switched to new session: {}\x1b[0m",
                        session_id
                    );
                    continue;
                }
                SlashCommand::Compact => {
                    // main 侧契约 C-4：`/compact` 走控制面真实压缩（C-2/C-1），
                    // 不再用「发一条请总结对话的提示词」伪装压缩。
                    // 文案复用 core 纯函数（审查 F4），TUI/CLI 同一套措辞。
                    let result = control_plane.compact_session(Some(session_id.as_str()), true);
                    let color = match &result {
                        Ok(outcome) if outcome.compacted => "\x1b[32m",
                        Ok(_) => "\x1b[33m",
                        Err(_) => "\x1b[31m",
                    };
                    human!(format, "{color}{}\x1b[0m", compact_outcome_message(&result));
                    continue;
                }
                SlashCommand::Mode(arg) => {
                    handle_repl_mode_command(format, &mut args, &session_id, &arg);
                    continue;
                }
                SlashCommand::Unknown(u) => {
                    human!(
                        format,
                        "\x1b[31mUnknown command: {}\x1b[0m (type /help for available commands)",
                        u
                    );
                    continue;
                }
            }
        }

        let execution = run_single_turn(
            &control_plane,
            &args,
            &options,
            &session_id,
            trimmed,
            bound_workspace_id.as_deref(),
        );
        flush_events(&execution.events);
        let _ = persist_turn_result(&execution, &options);
        // 交互式多轮：单轮失败不终止 REPL（退出码沿用基线语义 = 0）。
    }

    finish(ExitCode::Success, observability);
}

#[cfg(test)]
mod workspace_binding_tests {
    use super::*;

    /// r1-dim6 F1 回归：`-w` 必须被登记成 workspace，且返回的 id 解析出的 root
    /// 就是 `-w` 本身 —— 而不是注册表 `default`（缺陷形态：会话不盖章 ⇒ 回落 default，
    /// 重放 9/9 会话的 env cwd 落在 `/home/dm/pony_agent`）。
    #[test]
    fn bind_workspace_id_maps_workspace_root_to_its_own_record() {
        let _guard = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
        let raw = std::env::temp_dir().join(format!("ponycli-ws-bind-{}", std::process::id()));
        std::fs::create_dir_all(&raw).expect("temp workspace");
        let root = std::fs::canonicalize(&raw).unwrap_or(raw);

        let runtime = AgentRuntimeBuilder::new()
            .session_store(SessionStore::with_backend(Box::new(
                FileSessionBackend::new(root.join("cli-sessions.json")),
            )))
            .workspace_root(root.clone())
            .build();
        let control_plane = HostControlPlaneBuilder::new().runtime(runtime).build();

        let bound = bind_workspace_id(&control_plane, &root)
            .expect("`-w` 必须能登记为 workspace（失败即 F1 未修复）");

        let resolved = control_plane
            .list_workspaces()
            .into_iter()
            .find(|record| record.id == bound)
            .map(|record| record.root_path)
            .expect("绑定 id 必须命中注册表记录");
        assert_eq!(
            std::fs::canonicalize(&resolved).unwrap_or_else(|_| PathBuf::from(&resolved)),
            root,
            "绑定 id 解析出的 root 必须是 `-w` 本身，不得是注册表 default"
        );

        // 幂等：同一 root 再绑定一次必须得到同一个 id（不新增记录）。
        let again = bind_workspace_id(&control_plane, &root).expect("重复绑定必须成功");
        assert_eq!(again, bound, "同一 root 的绑定必须幂等");

        std::fs::remove_dir_all(&root).ok();
    }
}

/// 维护子命令的 `--help` 护栏（B046 事故现场回归）。
#[cfg(test)]
mod maintenance_help_guard_tests {
    use super::*;

    fn argv(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn help_flags_never_enter_maintenance_subcommands() {
        // 任一形态的 `--help` / `-h` 都必须让维护分支让路（否则会真的执行 VACUUM / rebuild）。
        for raw in [
            vec!["ponycli", "sessions", "vacuum", "--help"],
            vec!["ponycli", "sessions", "vacuum", "-h"],
            vec!["ponycli", "--help", "sessions", "vacuum"],
            vec!["ponycli", "sessions", "rebuild-index", "--db", "x.db", "-h"],
        ] {
            assert!(
                is_help_request(&argv(&raw)),
                "{raw:?} 必须被判定为 help 请求（不得进入维护分支）"
            );
        }
    }

    #[test]
    fn normal_invocations_are_not_treated_as_help() {
        for raw in [
            vec!["ponycli", "sessions", "vacuum", "--dry-run"],
            vec!["ponycli", "sessions", "vacuum", "--db", "x.db"],
            vec!["ponycli", "sessions", "rebuild-index"],
        ] {
            assert!(
                !is_help_request(&argv(&raw)),
                "{raw:?} 不是 help 请求，必须正常进入维护分支"
            );
        }
    }
}

/// B184：面向 stdout 的输出统一收口（EPIPE **方案②**：不恢复 SIGPIPE 默认处置）。
///
/// 缘由：Rust 默认忽略 SIGPIPE，`ponycli ... | head -1` 提前关闭管道后 `println!` 会触发
/// `ErrorKind::BrokenPipe` 并从 print 宏 panic（实测 exit 101）。方案②比「恢复 SIG_DFL」
/// 更可控：BrokenPipe ⇒ 安静 `exit(0)`（下游截断是正常用法，不是错误）；其余 IO 错误照旧在
/// stderr 上报，不吞。覆盖输出点：`models list` / `acp --list` / `acp` 的 JSONL/SSE/text 事件。
fn emit_stdout_bytes(bytes: &[u8]) {
    use std::io::Write;
    let result = {
        let mut stdout = io::stdout().lock();
        stdout.write_all(bytes).and_then(|()| stdout.flush())
    };
    match result {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => std::process::exit(0),
        Err(error) => eprintln!("[ponycli] stdout 写入失败：{error}"),
    }
}

fn emit_stdout_line(line: &str) {
    let mut payload = String::with_capacity(line.len() + 1);
    payload.push_str(line);
    payload.push('\n');
    emit_stdout_bytes(payload.as_bytes());
}

#[cfg(test)]
mod dynamic_provider_resolver_tests {
    #[test]
    fn apply_provider_choice_clears_stale_overrides_and_sets_model_id() {
        let mut args = super::parse_cli_args(&[
            "ponycli".to_string(),
            "-g".to_string(),
            "http://127.0.0.1:8080".to_string(),
            "--api-key".to_string(),
            "stale-key".to_string(),
            "-m".to_string(),
            "gpt-4.1-mini".to_string(),
        ])
        .unwrap();
        super::apply_provider_choice(
            &mut args,
            pony_cli::provider_preflight::ProviderChoice {
                provider_id: "provider-deepseek".to_string(),
                model: None,
            },
        );
        assert_eq!(args.provider.as_deref(), Some("provider-deepseek"));
        assert!(!args.gateway_explicit);
        assert!(!args.api_key_explicit);
        assert!(args.api_key.is_none());
        assert!(!args.model_explicit);

        super::apply_provider_choice(
            &mut args,
            pony_cli::provider_preflight::ProviderChoice {
                provider_id: "provider-deepseek".to_string(),
                model: Some("m-deepseek-reasoner".to_string()),
            },
        );
        assert!(args.model_explicit);
        assert_eq!(args.model, "m-deepseek-reasoner");
    }

    use super::*;
    use pony_agent_core::agent::config::ProviderRegistryStore;

    fn test_registry_store(tag: &str) -> (ProviderRegistryStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "pony-cli-resolver-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("providers.json");
        let store = ProviderRegistryStore::with_path(path);
        (store, dir)
    }

    fn seed_custom_provider(store: &ProviderRegistryStore) {
        let mut view = store.load_view();
        let mut custom = view
            .providers
            .first()
            .cloned()
            .expect("default registry should have at least one provider template");
        custom.id = "custom-reg".to_string();
        custom.name = "Custom Registry Provider".to_string();
        custom.base_url = "https://registry.example.com/v1".to_string();
        custom.api_key_value = "reg-secret-key".to_string();
        custom.api_key_present = true;
        if let Some(first_model) = custom.models.first_mut() {
            first_model.id = "reg-model-1".to_string();
            first_model.name = "Reg Model 1".to_string();
            first_model.model = "reg-model-1".to_string();
        }
        custom.selected_model_id = Some("reg-model-1".to_string());
        view.providers.push(custom);
        view.selected_provider_id = Some("custom-reg".to_string());
        store
            .save_view_without_env_sync(view)
            .expect("seed registry view");
    }

    #[test]
    fn explicit_provider_id_resolves_from_registry_instead_of_gateway() {
        let (store, dir) = test_registry_store("explicit");
        seed_custom_provider(&store);
        let resolver = DynamicProviderResolver {
            gateway_url: "http://127.0.0.1:9999".to_string(),
            gateway_explicit: false,
            api_key: Some("gw-key".to_string()),
            api_key_explicit: false,
            model: "gw-model".to_string(),
            registry: store,
        };
        let resolved = resolver.resolve_provider_selection(Some("custom-reg"), None);
        assert_eq!(resolved.requested_name, "Custom Registry Provider");
        assert_eq!(resolved.base_url, "https://registry.example.com/v1");
        assert_ne!(resolved.api_key.as_deref(), Some("gw-key"));
        assert_eq!(resolved.model, "reg-model-1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_selection_uses_registry_when_gateway_not_explicitly_overridden() {
        let (store, dir) = test_registry_store("default-reg");
        seed_custom_provider(&store);
        let resolver = DynamicProviderResolver {
            gateway_url: "http://127.0.0.1:9999".to_string(),
            gateway_explicit: false,
            api_key: Some("gw-key".to_string()),
            api_key_explicit: false,
            model: "gw-model".to_string(),
            registry: store,
        };
        let resolved = resolver.resolve_provider_selection(None, None);
        assert_eq!(resolved.requested_name, "Custom Registry Provider");
        assert_eq!(resolved.base_url, "https://registry.example.com/v1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_gateway_override_takes_precedence_when_provider_not_specified() {
        let (store, dir) = test_registry_store("explicit-gw");
        seed_custom_provider(&store);
        let resolver = DynamicProviderResolver {
            gateway_url: "http://127.0.0.1:9999".to_string(),
            gateway_explicit: true,
            api_key: Some("gw-key".to_string()),
            api_key_explicit: false,
            model: "gw-model".to_string(),
            registry: store,
        };
        let resolved = resolver.resolve_provider_selection(None, Some("override-model"));
        assert_eq!(resolved.requested_name, "ponyllm");
        assert_eq!(resolved.base_url, "http://127.0.0.1:9999/v1");
        assert_eq!(resolved.model, "override-model");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_api_key_override_alone_takes_precedence_over_registry_default() {
        let (store, dir) = test_registry_store("explicit-key");
        seed_custom_provider(&store);
        let resolver = DynamicProviderResolver {
            gateway_url: "http://127.0.0.1:9999".to_string(),
            gateway_explicit: false,
            api_key: Some("explicit-gw-key".to_string()),
            api_key_explicit: true,
            model: "gw-model".to_string(),
            registry: store,
        };
        let resolved = resolver.resolve_provider_selection(None, None);
        assert_eq!(resolved.requested_name, "ponyllm");
        assert_eq!(resolved.base_url, "http://127.0.0.1:9999/v1");
        assert_eq!(resolved.api_key.as_deref(), Some("explicit-gw-key"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_unregistered_model_is_preserved_in_registry_mode() {
        let (store, dir) = test_registry_store("explicit-model");
        seed_custom_provider(&store);
        let resolver = DynamicProviderResolver {
            gateway_url: "http://127.0.0.1:9999".to_string(),
            gateway_explicit: false,
            api_key: None,
            api_key_explicit: false,
            model: "gw-model".to_string(),
            registry: store,
        };
        let resolved = resolver.resolve_provider_selection(Some("custom-reg"), Some("unlisted-model-v2"));
        assert_eq!(resolved.requested_name, "Custom Registry Provider");
        assert_eq!(resolved.base_url, "https://registry.example.com/v1");
        assert_eq!(resolved.model, "unlisted-model-v2");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn registered_model_alias_preserves_mapped_upstream_model_name() {
        let (store, dir) = test_registry_store("alias-model");
        seed_custom_provider(&store);
        let mut view = store.load_view();
        if let Some(provider) = view.providers.iter_mut().find(|p| p.id == "custom-reg") {
            if let Some(first_model) = provider.models.first_mut() {
                first_model.id = "sonnet-4".to_string();
                first_model.name = "Claude Sonnet 4".to_string();
                first_model.model = "claude-sonnet-4-20250514".to_string();
            }
        }
        store
            .save_view_without_env_sync(view)
            .expect("save aliased model");
        let resolver = DynamicProviderResolver {
            gateway_url: "http://127.0.0.1:9999".to_string(),
            gateway_explicit: false,
            api_key: None,
            api_key_explicit: false,
            model: "gw-model".to_string(),
            registry: store,
        };
        let by_id = resolver.resolve_provider_selection(Some("custom-reg"), Some("sonnet-4"));
        assert_eq!(by_id.model, "claude-sonnet-4-20250514");
        let by_name =
            resolver.resolve_provider_selection(Some("custom-reg"), Some("Claude Sonnet 4"));
        assert_eq!(by_name.model, "claude-sonnet-4-20250514");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_explicit_provider_rejects_unknown_id_fail_closed() {
        let (store, dir) = test_registry_store("validate-unknown");
        seed_custom_provider(&store);
        assert!(resolve_explicit_provider(&store, None).is_ok());
        assert!(resolve_explicit_provider(&store, Some("custom-reg")).is_ok());
        let err = resolve_explicit_provider(&store, Some("nonexistent-provider"))
            .expect_err("unknown provider must fail closed");
        assert!(err.contains("nonexistent-provider"));
        assert!(err.contains("custom-reg"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_mode_discards_intermediate_events_and_enforces_read_only_default() {
        let sink = CliTurnSink::new(OutputFormat::Json, Verbosity::Normal);
        let delta: TurnStreamEvent = serde_json::from_value(serde_json::json!({
            "turnId": "t-1",
            "sessionId": "s-1",
            "kind": "turn:delta",
            "text": "partial "
        }))
        .expect("delta event");
        let done: TurnStreamEvent = serde_json::from_value(serde_json::json!({
            "turnId": "t-1",
            "sessionId": "s-1",
            "kind": "turn:completed",
            "text": "final answer"
        }))
        .expect("completed event");
        sink.emit("turn:delta", delta);
        sink.emit("turn:completed", done);

        assert!(sink.take_events().is_empty(), "json mode must discard intermediate stream events");
        assert_eq!(sink.observed_outcome(), Some(HeadlessOutcome::Completed));
        assert_eq!(sink.facts().final_text, "final answer");

        let args = CliArgs {
            output_format: OutputFormat::Json,
            ..CliArgs::default()
        };
        let opts = HeadlessOptions {
            output_format: OutputFormat::Json,
            ..HeadlessOptions::default()
        };
        assert_eq!(
            effective_authorization_mode(&args, &opts).as_deref(),
            Some("read_only"),
            "json mode must default to fail-closed read_only"
        );
    }
}
