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
use crate::format_text::{
    format_banner, format_session_line, format_tool_call, format_tool_result, format_turn_failed,
    format_turn_footer, RenderStyle, Verbosity,
};
use crate::headless_json::{
    detect_early_flag, detect_early_output_format, detect_early_result_json_path,
    emit_early_json_failure, emit_json_and_reconcile_result_file,
    finalize_envelope_with_persist_result, select_console_output, should_suppress_stderr_chatter,
    write_result_envelope, NoisePreference, PersistenceMode,
};
use crate::{
    execute_models_command, flag_value, parse_cli_args, parse_models_command, CliArgs,
    SlashCommand, SubCommand, MAX_TIMEOUT_SECS,
};
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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

// 早期拦截子命令 / 帮助与用法文案（从原 main.rs 迁出，纯搬迁）。
mod intercepts;
// ACP 宿主形态（`pony acp`）：文件仍在 crate 根 `acp.rs`，显式 `#[path]` 指回。
#[path = "../acp.rs"]
mod acp;
use acp::run_acp_subcommand_if_requested;
use self::intercepts::{
    print_help, print_usage, run_maintenance_subcommand_if_requested,
    run_version_flag_if_requested,
};
use crate::program_name::program_label;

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
    crate::provider_preflight::resolve_provider_alias(&view, raw).map(Some)
}

enum StartupError {
    Usage(String),
    Config(String),
}

/// 将交互菜单选中的 provider / model 回填到 `CliArgs`，清除陈旧的 gateway/api_key/model 覆盖态。
fn apply_provider_choice(
    args: &mut CliArgs,
    choice: crate::provider_preflight::ProviderChoice,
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
    invocation_mode: crate::invocation_mode::CliInvocationMode,
    program_name: &str,
) -> Result<(), StartupError> {
    use crate::provider_preflight::{
        configured_providers, format_gateway_missing_key_message,
        format_missing_key_message_with_program, has_api_key, prompt_provider_and_model_styled,
        PromptColor,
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
                return Err(StartupError::Config(format_missing_key_message_with_program(
                    &preview,
                    &configured,
                    program_name,
                )));
            }
        } else {
            return Err(StartupError::Config(format_missing_key_message_with_program(
                &preview,
                &configured,
                program_name,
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
    degraded_reason: Option<String>,
    final_text: String,
    streamed_text: String,
    input_tokens: u64,
    output_tokens: u64,
    cache_hit_input_tokens: Option<u64>,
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
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
            facts.session_id.clone_from(&payload.session_id);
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
                    facts.final_text.clone_from(text);
                }
                facts.input_tokens = payload.input_tokens.unwrap_or(0);
                facts.output_tokens = payload.output_tokens.unwrap_or(0);
                facts.cache_hit_input_tokens = payload.cache_hit_input_tokens;
                if let Some(reason) = payload
                    .fallback_reason
                    .as_deref()
                    .and_then(pony_agent_core::agent::otel::sanitize_degraded_reason)
                {
                    facts.degraded_reason = Some(reason);
                }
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
    program_name: &str,
) -> Option<String> {
    let root = workspace.display().to_string();
    match control_plane.ensure_workspace_for_root(&root) {
        Ok(record) => Some(record.id),
        Err(error) => {
            eprintln!(
                "[{prog}] 工作区登记失败（沿用默认归属）：{error}",
                prog = program_label(program_name)
            );
            None
        }
    }
}

#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
#[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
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
            degraded_reason: guard.degraded_reason.clone(),
            final_text: guard.final_text.clone(),
            streamed_text: guard.streamed_text.clone(),
            input_tokens: guard.input_tokens,
            output_tokens: guard.output_tokens,
            cache_hit_input_tokens: guard.cache_hit_input_tokens,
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
    if status == TurnStatus::Timeout {
        let effective_turn_id = facts.turn_id.as_deref().unwrap_or(&turn_id);
        let effective_session_id = facts.session_id.as_deref().unwrap_or(session_id);
        if !pony_agent_core::agent::otel::record_host_timeout(
            effective_turn_id,
            effective_session_id,
        ) {
            eprintln!(
                "[Pony Agent] headless timeout trace anchor unavailable for turn {effective_turn_id}"
            );
        }
        if matches!(options.output_format, OutputFormat::Jsonl | OutputFormat::Sse) {
            if let Some(marker) = host_timeout_marker(&turn_id, session_id) {
                sink.emit("headless:timeout", marker);
            }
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
    let effective_harness_mode = args
        .harness_mode
        .or_else(|| pony_agent_core::agent::harness_mode::session_harness_mode(session_id))
        .unwrap_or_else(|| {
            pony_agent_core::agent::app_settings::AppSettingsStore::new()
                .load_view()
                .harness_mode
        });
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
            cache_hit_input_tokens: facts.cache_hit_input_tokens,
        },
        tool_calls: facts.tool_calls.clone(),
        duration_ms: facts
            .duration_ms
            .unwrap_or_else(|| started.elapsed().as_millis() as u64),
        failure_reason: if status == TurnStatus::Timeout {
            facts.failure_reason.or_else(|| Some("timeout".to_string()))
        } else {
            facts.failure_reason
        },
        degraded_reason: if status == TurnStatus::Completed {
            facts.degraded_reason
        } else {
            None
        },
        harness_mode: Some(effective_harness_mode.as_str().to_string()),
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

const DEFAULT_AGENTS_MD: &str = r"# AGENTS.md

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
";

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
    invocation_mode: crate::invocation_mode::CliInvocationMode,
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
        crate::invocation_mode::select_cli_recipe_and_policy(args, invocation_mode);
    let runtime_builder = AgentRuntimeBuilder::new()
        .session_store(session_store)
        .provider_resolver(Box::new(resolver))
        .workspace_root(args.workspace.clone())
        .recipe_with_policy(recipe, execution_policy)
        .expect("standard pony recipe assembly must succeed");

    let control_plane = HostControlPlaneBuilder::new()
        .runtime_builder(runtime_builder)
        .graph_run_store(graph_store)
        .with_local_plugins()
        .with_mcp_sources(Some(args.workspace.clone()))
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
///   可观测性装配前置说明（路径规则不在此处）。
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
#[derive(Debug)]
pub struct ObservabilityBootstrap;

impl ObservabilityBootstrap {
    fn install(
        output_format: OutputFormat,
        verbosity: Verbosity,
        noise: NoisePreference,
        persistence: PersistenceMode,
    ) -> Self {
        Self::install_with_surface(output_format, verbosity, noise, persistence, "cli")
    }

    fn install_with_surface(
        output_format: OutputFormat,
        verbosity: Verbosity,
        noise: NoisePreference,
        persistence: PersistenceMode,
        surface: &str,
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
        pony_agent_core::agent::otel::set_client_surface(surface);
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

/// 宿主子命令（`acp` / `acp-server` / `serve` / `web`）的日志输出目标，决定
/// `install_host_observability` 装配的控制台日志口径：
/// - `StderrOnly`：诊断日志保持开启（`OutputFormat::Jsonl` + `NoisePreference::Default`
///   ⇒ `ConsoleOutput::Enabled`），配合 `set_stderr_output(true)` 一律走 stderr，
///   stdout 仅承载 JSON-RPC/JSONL/SSE 协议流而不被污染；
/// - `Standard`：按 text 口径抑制控制台诊断输出（`ConsoleOutput::Suppressed`），诊断落盘兜底。
///
/// 早拦截宿主子命令用它装配可观测性（OTel + PonySentry），并返回 RAII 守卫
/// （Drop 时执行有界 flush + shutdown）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostLogTarget {
    StderrOnly,
    Standard,
}

pub fn install_host_observability(surface: &str, log_target: HostLogTarget) -> ObservabilityBootstrap {
    // 控制台日志口径完全由 `log_target` 决定，行为契约见 [`HostLogTarget`]。
    pony_agent_core::agent::ponysentry::install_panic_hook();
    let format = match log_target {
        HostLogTarget::StderrOnly => OutputFormat::Jsonl,
        HostLogTarget::Standard => OutputFormat::Text,
    };
    ObservabilityBootstrap::install_with_surface(
        format,
        Verbosity::Normal,
        NoisePreference::Default,
        PersistenceMode::Persist,
        surface,
    )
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

/// 进程收口：先显式 drop 可观测性 guard（宿主随后以退出码退出进程，不跑 `Drop`，
/// 不显式 drop 就会丢 issue/span flush），再返回终态退出码。
///
/// 契约 C2：终端 ExitCode 原样返回，不得改写为 0。
fn finish(code: ExitCode, observability: ObservabilityBootstrap) -> i32 {
    drop(observability);
    code.code()
}

fn run_early_intercept_subcommand(argv: &[String], program_name: &str) -> Option<i32> {
    // `--version` 与维护/宿主子命令均在常规参数解析与 observability 装配之前拦截。
    run_version_flag_if_requested(argv, program_name)
        .or_else(|| run_maintenance_subcommand_if_requested(argv, program_name))
        .or_else(|| run_acp_subcommand_if_requested(argv, program_name))
        .or_else(|| crate::serve_cli::run_serve_subcommand_if_requested(argv, program_name))
        .or_else(|| crate::web_cli::run_web_subcommand_if_requested(argv, program_name))
        .or_else(|| crate::acp_server::run_acp_server_subcommand_if_requested(argv, program_name))
        .or_else(|| crate::plugin_cli::run_plugin_subcommand_if_requested(argv, program_name))
        .or_else(|| crate::node_cli::run_node_subcommand_if_requested(argv, program_name))
}

/// v5 B-BLOCKING-2：json/jsonl/sse 是机读模式，不接受交互式 REPL，缺失输入时一律退 `Usage(2)`。
fn reject_machine_readable_repl(format: OutputFormat, result_json_path: Option<&Path>, observability: ObservabilityBootstrap) -> i32 {
    let label = match format {
        OutputFormat::Json => "json",
        OutputFormat::Jsonl => "jsonl",
        OutputFormat::Sse => "sse",
        OutputFormat::Text => unreachable!("text 模式不会进入本分支"),
    };
    let msg = format!("--output-format {label} 是机读模式，不接受交互式 REPL；请用 -p <prompt> 或通过 stdin 管道传入输入（Usage，exit 2）");
    let exit_code = emit_early_json_failure(format, ExitCode::Usage, &msg, result_json_path, &OUTPUT_DEAD, mark_output_dead);
    eprintln!("[pony-headless] {msg}");
    finish(exit_code, observability)
}

fn reject_non_interactive_repl(format: OutputFormat, result_json_path: Option<&Path>, observability: ObservabilityBootstrap) -> i32 {
    let msg = "--non-interactive requires -p <prompt> or piped stdin; interactive REPL is disabled (Usage, exit 2)";
    let exit_code = emit_early_json_failure(format, ExitCode::Usage, msg, result_json_path, &OUTPUT_DEAD, mark_output_dead);
    eprintln!("[pony-headless] {msg}");
    finish(exit_code, observability)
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

/// `pony-cli` 库入口（契约矩阵 C3/C8）：由单二进制 `pony` 宿主调用。
///
/// `args` **不含 `argv[0]`**；内部合成完整 argv `[program_name, ...args]` 后走既有解析/拦截链。
/// 本函数不终止进程，全部早退路径（早期拦截、BrokenPipe、reject、单轮、REPL 等）一律返回退出码，
/// 由宿主 bin 在 `main` 里退出。
pub fn run(program_name: &str, args: &[String]) -> i32 {
    let mut full_argv: Vec<String> = Vec::with_capacity(args.len() + 1);
    full_argv.push(program_name.to_string());
    full_argv.extend(args.iter().cloned());
    if let Some(code) = run_early_intercept_subcommand(&full_argv, program_name) {
        return code;
    }
    let _runtime_guard = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
    // 尽早装配 panic hook（崩溃上报），随后解析参数以决定是否需把诊断日志改道 stderr。
    pony_agent_core::agent::ponysentry::install_panic_hook();
    let parsed = parse_cli_args(&full_argv);
    let (early_format, observability) = install_early_observability(&full_argv, &parsed);
    let mut args = match parsed {
        Ok(a) => a,
        Err(err) => {
            let early_rj = detect_early_result_json_path(&full_argv);
            let exit_code = emit_early_json_failure(early_format, ExitCode::Usage, &err, early_rj.as_deref(), &OUTPUT_DEAD, mark_output_dead);
            eprintln!("\x1b[31mArgument Error:\x1b[0m {err}");
            return finish(exit_code, observability);
        }
    };

    if args.help_requested {
        print_usage(args.output_format, program_name);
        return finish(ExitCode::Success, observability);
    }

    if args.subcommand == SubCommand::Init {
        if let Err(e) = handle_init(&args.workspace, args.output_format) {
            eprintln!("\x1b[31mInit Error:\x1b[0m {e}");
            return finish(ExitCode::Internal, observability);
        }
        return finish(ExitCode::Success, observability);
    }

    let options = HeadlessOptions {
        output_format: args.output_format,
        result_json_path: args.result_json_path.clone(),
        permission_mode: args.permission_mode,
        timeout_secs: args.timeout_secs,
    };
    let format = options.output_format;

    let invocation_mode = crate::invocation_mode::CliInvocationMode::detect_from_process(&args, args.non_interactive);
    if let Err(err) = validate_and_print_startup_banner(&mut args, format, invocation_mode, program_name) {
        match err {
            StartupError::Usage(msg) => {
                let exit_code = emit_early_json_failure(format, ExitCode::Usage, &msg, args.result_json_path.as_deref(), &OUTPUT_DEAD, mark_output_dead);
                eprintln!("\x1b[31mError:\x1b[0m {msg}");
                return finish(exit_code, observability);
            }
            StartupError::Config(msg) => {
                let exit_code = emit_early_json_failure(format, ExitCode::Config, &msg, args.result_json_path.as_deref(), &OUTPUT_DEAD, mark_output_dead);
                eprintln!("\x1b[31m✘\x1b[0m {msg}");
                return finish(exit_code, observability);
            }
        }
    }

    let (control_plane, state_dir) = build_control_plane(&args, invocation_mode);
    let control_plane = Arc::new(control_plane);
    // r1-dim6 F1：把 `-w` 登记为 workspace 并作为会话归属的唯一来源（与 TUI 同构）。
    let bound_workspace_id = bind_workspace_id(&control_plane, &args.workspace, program_name);
    let tracker = SessionTracker::new(&state_dir);

    let mut session_id = resolve_cli_session_id(&args, format, &control_plane, &tracker);

    if !args.no_persist {
        tracker.record(&session_id);
    }

    let piped_input = crate::invocation_mode::CliInvocationMode::should_read_piped_stdin(&args)
        .then(crate::invocation_mode::read_stdin_if_piped)
        .flatten();
    let final_prompt = crate::invocation_mode::compose_final_prompt(&args, piped_input);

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
        return finish(exit_code, observability);
    }

    if format != OutputFormat::Text {
        return reject_machine_readable_repl(format, options.result_json_path.as_deref(), observability);
    }
    if args.non_interactive {
        return reject_non_interactive_repl(format, options.result_json_path.as_deref(), observability);
    }

    session_id = std::mem::take(&mut session_id);
    run_repl(ReplSession {
        format,
        args,
        options,
        plane: ReplPlane {
            control_plane,
            bound_workspace_id,
            session_id,
            tracker,
        },
        observability,
    })
}

/// 交互式 REPL 的运行时上下文（拆出自 `run` 以满足单函数行数门禁）。
struct ReplPlane {
    control_plane: Arc<HostControlPlane>,
    bound_workspace_id: Option<String>,
    session_id: String,
    tracker: SessionTracker,
}

struct ReplSession {
    format: OutputFormat,
    args: CliArgs,
    options: HeadlessOptions,
    plane: ReplPlane,
    observability: ObservabilityBootstrap,
}

fn run_repl(mut session: ReplSession) -> i32 {
    let format = session.format;
    human!(
        format,
        "\nType your message below (or '/help' for options, '/exit' to quit):"
    );
    let cli_harness_mode = session.args.harness_mode;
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
                    session.plane.session_id = new_cli_session_id(&session.plane.control_plane);
                    session.args.harness_mode = cli_harness_mode;
                    if !session.args.no_persist {
                        session.plane.tracker.record(&session.plane.session_id);
                    }
                    human!(
                        format,
                        "\x1b[32m✔ Context cleared. Switched to new session: {}\x1b[0m",
                        session.plane.session_id
                    );
                    continue;
                }
                SlashCommand::Compact => {
                    // main 侧契约 C-4：`/compact` 走控制面真实压缩（C-2/C-1），
                    // 不再用「发一条请总结对话的提示词」伪装压缩。
                    // 文案复用 core 纯函数（审查 F4），TUI/CLI 同一套措辞。
                    let result = session
                        .plane
                        .control_plane
                        .compact_session(Some(session.plane.session_id.as_str()), true);
                    let color = match &result {
                        Ok(outcome) if outcome.compacted => "\x1b[32m",
                        Ok(_) => "\x1b[33m",
                        Err(_) => "\x1b[31m",
                    };
                    human!(format, "{color}{}\x1b[0m", compact_outcome_message(&result));
                    continue;
                }
                SlashCommand::Mode(arg) => {
                    handle_repl_mode_command(
                        format,
                        &mut session.args,
                        &session.plane.session_id,
                        &arg,
                    );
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
            &session.plane.control_plane,
            &session.args,
            &session.options,
            &session.plane.session_id,
            trimmed,
            session.plane.bound_workspace_id.as_deref(),
        );
        flush_events(&execution.events);
        let _ = persist_turn_result(&execution, &session.options);
        // 交互式多轮：单轮失败不终止 REPL（退出码沿用基线语义 = 0）。
    }

    finish(ExitCode::Success, session.observability)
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
        let raw = std::env::temp_dir().join(format!("pony-ws-bind-{}", std::process::id()));
        std::fs::create_dir_all(&raw).expect("temp workspace");
        let root = std::fs::canonicalize(&raw).unwrap_or(raw);

        let runtime = AgentRuntimeBuilder::new()
            .session_store(SessionStore::with_backend(Box::new(
                FileSessionBackend::new(root.join("cli-sessions.json")),
            )))
            .workspace_root(root.clone())
            .build();
        let control_plane = HostControlPlaneBuilder::new().runtime(runtime).build();

        let bound = bind_workspace_id(&control_plane, &root, "pony")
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
        let again = bind_workspace_id(&control_plane, &root, "pony").expect("重复绑定必须成功");
        assert_eq!(again, bound, "同一 root 的绑定必须幂等");

        std::fs::remove_dir_all(&root).ok();
    }
}

#[cfg(test)]
mod dynamic_provider_resolver_tests {
    #[test]
    fn apply_provider_choice_clears_stale_overrides_and_sets_model_id() {
        let mut args = super::parse_cli_args(&[
            "pony".to_string(),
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
            crate::provider_preflight::ProviderChoice {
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
            crate::provider_preflight::ProviderChoice {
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
