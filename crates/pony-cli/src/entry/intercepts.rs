//! CLI 入口的早期拦截子命令、帮助/用法文案与 stdout 收口（`entry` 子模块，纯搬迁）。

use super::{
    execute_models_command, flag_value, parse_models_command, ExitCode, OutputFormat,
    ProviderRegistryStore,
};
use pony_agent_core::agent::config::ProviderSelectionResolver;
use std::io;

/// 用户可见文案模板渲染宏（契约 C4）：模板中的程序名标签写作 `{prog}`，由 `format!`
/// 在渲染时插入 [`crate::program_name::program_label`]；运行期数据只经格式参数原样插入，
/// 绝不对格式化结果做整串替换（避免误改用户输入 / 工具输出里的程序名字面量）。
macro_rules! pl {
    ($program_name:expr, $fmt:literal) => {
        format!($fmt, prog = crate::program_name::program_label($program_name))
    };
    ($program_name:expr, $fmt:literal, $($arg:tt)+) => {
        format!(
            $fmt,
            $($arg)+,
            prog = crate::program_name::program_label($program_name)
        )
    };
}

pub(super) fn print_help(format: OutputFormat) {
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
pub(super) fn print_usage(format: OutputFormat, program_name: &str) {
    human!(
        format,
        "\x1b[1;32m=== Pony Agent CLI (Claude-Code Style) ===\x1b[0m"
    );
    human!(
        format,
        "{}",
        pl!(program_name, "Usage: {prog} [init] [OPTIONS] [-p <prompt>]")
    );
    human!(format, "");
    print_usage_core_section(format);
    print_usage_headless_section(format);
    print_usage_maintenance_section(format, program_name);
    print_usage_acp_section(format, program_name);
    print_usage_host_services_section(format, program_name);
    print_usage_exit_codes(format);
}

/// `print_usage` 的服务与插件子命令分域片段。
fn print_usage_host_services_section(format: OutputFormat, program_name: &str) {
    human!(format, "Server, plugin & edge-node subcommands:");
    human!(
        format,
        "{}",
        pl!(program_name, "  {prog} serve [--host <ip>] [--port <port>] [--token <secret>] [--workspace <dir>] [--data-dir <dir>] [--web] [--web-dir <dir>]")
    );
    human!(
        format,
        "{}",
        pl!(program_name, "  {prog} web [--host <ip>] [--port <port>] [--token <secret>] [--web-dir <dir>] [--workspace <dir>] [--data-dir <dir>] [--no-open]")
    );
    human!(
        format,
        "{}",
        pl!(program_name, "  {prog} acp-server [--workspace <dir>] [--data-dir <dir>]")
    );
    human!(
        format,
        "{}",
        pl!(program_name, "  {prog} plugin <install|list|enable|disable|verify|remove> [args] [--registry-dir <dir>] [--json]")
    );
    human!(
        format,
        "{}",
        pl!(program_name, "  {prog} node connect --hub <http://host:port> [--node-id <id>] [--token <secret>]")
    );
    human!(
        format,
        "{}",
        pl!(program_name, "  Run `{prog} <subcommand> --help` for full options.")
    );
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
    human!(format, "  --timeout <duration>       Bound the turn (e.g. 30s, 30m, 2h, 1d, 1h30m; max 30d); expiry exits with code 7 (Timeout)");
    human!(format, "  --timeout-secs <n>         Alias for --timeout in whole seconds (0..=2592000); expiry exits with code 7 (Timeout)");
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
fn print_usage_maintenance_section(format: OutputFormat, program_name: &str) {
    human!(format, "Maintenance subcommands (ADR 0099):");
    human!(
        format,
        "{}",
        pl!(program_name, "  {prog} sessions backfill [--dry-run] [--db <path>]")
    );
    human!(
        format,
        "{}",
        pl!(program_name, "  {prog} sessions rebuild-index [--dry-run | --explain <session-id>] [--db <path>]")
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
        "{}",
        pl!(program_name, "  {prog} sessions export <session-id> --out <path> [--db <path>] [--format dir|tar]")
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
        "{}",
        pl!(program_name, "  {prog} sessions migrate-logs [--dry-run] [--db <path>] [--force]")
    );
    human!(
        format,
        "                             Grandfather→log backfill (synthesized streams are"
    );
    human!(format, "                             tagged source.kind=migrated-from-blob; blob kept for rollback)");
    human!(
        format,
        "{}",
        pl!(program_name, "  {prog} sessions vacuum [--dry-run] [--db <path>]")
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
        "{}",
        pl!(program_name, "  {prog} sessions import <path> [--db <path>] [--dry-run] [--force]")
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
        "{}",
        pl!(program_name, "  {prog} config effective   One-line JSON: disk_policy vs effective_policy")
    );
    human!(
        format,
        "                             (+ clamped_fields, aggregate_budget_ms,"
    );
    human!(
        format,
        "                             per_attempt_effective_timeout_ms); no secrets"
    );
    human!(
        format,
        "{}",
        pl!(program_name, "  {prog} models list [--provider <id>]")
    );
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
        "{}",
        pl!(program_name, "  {prog} models set-window --provider <id> --model <id> --window <v>")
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
fn print_usage_acp_section(format: OutputFormat, program_name: &str) {
    human!(format, "ACP agent host mode (B151/P2):");
    human!(
        format,
        "{}",
        pl!(program_name, "  {prog} acp --list")
    );
    human!(
        format,
        "{}",
        pl!(program_name, "  {prog} acp --agent <id> --list-sessions [--session-cursor <c>] [--session-limit <n>]")
    );
    human!(
        format,
        "{}",
        pl!(program_name, "  {prog} acp --agent <id> -p <text> [--output-format text|jsonl|sse]")
    );
    human!(
        format,
        "              [--workspace <dir>] [--timeout <duration>] [--timeout-secs <n>] [--resume <session-id>]"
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
        "  --timeout <duration>  Bound the delegated turn (e.g. 30s, 30m, 2h, 1d; max 30d); expiry = exit 7"
    );
    human!(
        format,
        "  --timeout-secs <n>    Alias for --timeout in whole seconds (1..=2592000); expiry = exit 7"
    );
    human!(
        format,
        "{}",
        pl!(program_name, "  Run `{prog} acp --help` for the full ACP section.")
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

/// ADR 0099 阶段 0（E8 / I4）：孤儿会话回填维护入口。
///
/// `pony sessions backfill [--dry-run] [--db <path>]`
/// - 默认操作 `~/.local/share/PonyAgent/sessions.db`（`--db` 可指向副本）；
/// - `--dry-run` 只报告影响面（`backfilled` / `retired` / `checksum_mismatch`），**不写库**；
/// - 回填源只允许 `turn_events ∪ normalized_*`，绝不以 `sessions` 表为源。
fn run_sessions_backfill_if_requested(args: &[String], program_name: &str) -> Option<i32> {
    if args.get(1).map(String::as_str) != Some("sessions")
        || args.get(2).map(String::as_str) != Some("backfill")
    {
        return None;
    }
    let dry_run = args.iter().any(|arg| arg == "--dry-run");
    let db_path = args
        .iter()
        .position(|arg| arg == "--db")
        .and_then(|index| args.get(index + 1)).map_or_else(pony_agent_core::agent::sqlite_session::default_sqlite_path, std::path::PathBuf::from);
    // `--db` 只接受「已存在 + .db 后缀 + 会话库结构自检通过」的路径，拒绝任意路径注入。
    if let Err(error) = validate_backfill_db(&db_path) {
        eprintln!(
            "{}",
            pl!(program_name, "[{prog}] sessions backfill 参数错误：{error}")
        );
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
            eprintln!(
                "{}",
                pl!(program_name, "[{prog}] sessions backfill 失败：{error}")
            );
            Some(1)
        }
    }
}

/// `pony sessions rebuild-index [--dry-run | --explain <session-id>] [--db <path>]`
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
fn run_sessions_rebuild_index_if_requested(args: &[String], program_name: &str) -> Option<i32> {
    if args.get(1).map(String::as_str) != Some("sessions")
        || args.get(2).map(String::as_str) != Some("rebuild-index")
    {
        return None;
    }
    let dry_run = args.iter().any(|arg| arg == "--dry-run");
    let explain_target = flag_value(args, "--explain");
    let db_path = args
        .iter()
        .position(|arg| arg == "--db")
        .and_then(|index| args.get(index + 1)).map_or_else(pony_agent_core::agent::sqlite_session::default_sqlite_path, std::path::PathBuf::from);
    if let Err(error) = validate_backfill_db(&db_path) {
        eprintln!(
            "{}",
            pl!(program_name, "[{prog}] sessions rebuild-index 参数错误：{error}")
        );
        return Some(2);
    }
    // 阶段 3-D：`--explain <id>` 与 `--dry-run` 互斥（explain 只读诊断、本就零写入）。
    if explain_target.is_some() && dry_run {
        eprintln!(
            "{}",
            pl!(program_name, "[{prog}] `--explain <session-id>` 与 `--dry-run` 互斥：explain 已是零写入诊断")
        );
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
                eprintln!(
                    "{}",
                    pl!(program_name, "[{prog}] sessions rebuild-index --explain 失败：{error}")
                );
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
            eprintln!(
                "{}",
                pl!(program_name, "[{prog}] sessions rebuild-index 失败：{error}")
            );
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
/// 事故现场（2026-11-10）：维护子命令在常规参数解析之前拦截，因此 `pony sessions vacuum --help`
/// 曾**真的执行**了破坏性维护——实测把真实库 `~/.local/share/PonyAgent/sessions.db` 从 1144MB
/// VACUUM 到 743MB（`integrity_check=ok`、行数不变，但不是用户意图）。
fn is_help_request(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--help" || arg == "-h")
}

/// 维护子命令的统一入口。
///
/// **安全护栏（2026-11-10 事故现场）**：维护子命令在常规参数解析之前拦截，因此
/// `pony sessions vacuum --help` 曾经**真的执行**了破坏性维护（实测把真实库
/// `~/.local/share/PonyAgent/sessions.db` 从 1144MB VACUUM 到 743MB——数据完好，但不是用户意图）。
/// 现在任何 `--help` / `-h` 一律不进维护分支：交回常规解析器打印用法，零写入、零副作用。
pub(super) fn run_maintenance_subcommand_if_requested(argv: &[String], program_name: &str) -> Option<i32> {
    if is_help_request(argv) {
        // 维护命名空间下的 `--help` 明确打印用法（而不是把 `--db` 当成未知参数报错）。
        if matches!(
            argv.get(1).map(String::as_str),
            Some("sessions" | "config" | "models")
        ) {
            print_usage(OutputFormat::Text, program_name);
            return Some(0);
        }
        return None;
    }
    if let Some(code) = run_sessions_backfill_if_requested(argv, program_name)
        .or_else(|| run_sessions_rebuild_index_if_requested(argv, program_name))
        .or_else(|| run_sessions_export_if_requested(argv, program_name))
        .or_else(|| run_sessions_import_if_requested(argv, program_name))
        .or_else(|| run_sessions_migrate_logs_if_requested(argv, program_name))
        .or_else(|| run_sessions_vacuum_if_requested(argv, program_name))
        .or_else(|| run_config_effective_if_requested(argv, program_name))
        // 模型配置面（窗口声明）：与 TUI `/models` 的 `w` 同一真源，定点写入不整份重写。
        .or_else(|| run_models_subcommand_if_requested(argv, program_name))
    {
        return Some(code);
    }
    match argv.get(1).map(String::as_str) {
        Some("sessions") => {
            let sub = argv.get(2).map_or("<missing>", String::as_str);
            eprintln!(
                "{}",
                pl!(program_name, "[{prog}] sessions：未知或缺少子命令 `{sub}`（可用：backfill | rebuild-index | export | import | migrate-logs | vacuum）")
            );
            Some(2)
        }
        Some("config") => {
            let sub = argv.get(2).map_or("<missing>", String::as_str);
            eprintln!(
                "{}",
                pl!(program_name, "[{prog}] config：未知或缺少子命令 `{sub}`（可用：effective）")
            );
            Some(2)
        }
        _ => None,
    }
}

/// `pony config effective`：打印**生效策略**报告（单行 JSON 到 stdout，exit 0）。
///
/// PA-174 F3：`load_view()` 给磁盘原值（PA-173 D1 后越界值不再被改写），`upstream_policy()`
/// 给钳制后的生效值；二者一起由 `upstream_policy_report` 暴露，让「配置被钳制」这件事可见，
/// 而不是用户永远只看到自己填的零值。报告只含三个策略字段，**不含任何密钥**。
fn run_config_effective_if_requested(args: &[String], program_name: &str) -> Option<i32> {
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
            eprintln!(
                "{}",
                pl!(program_name, "[{prog}] config effective 序列化失败：{error}")
            );
            Some(1)
        }
    }
}

/// `pony models list [--provider <id>]`
/// `pony models set-window --provider <id> --model <id> --window <200K|1M|200000|clear>`
///
/// 与 TUI `/models` 面板的 `w` 共用同一真源 `agent::model_window`：**定点**改
/// `providers[].models[].capabilities.contextWindowTokens` 一个键，未声明的模型保持未声明
/// （不会被归一化补成 256000）。CLI 此前完全没有 provider/model 配置面，窗口只能手改文件
/// 或用桌面端（ADR 2026-11-14-model-declared-window-tui-entry）。
///
/// 输出：每行一个 JSON（`list` = 每个模型一行；`set-window` = 写入后的单条）。
///
/// 退出码：`0` 成功 / `2` 参数非法 / `3` 未命中模型或落盘失败。
fn run_models_subcommand_if_requested(args: &[String], program_name: &str) -> Option<i32> {
    let usage = pl!(
        program_name,
        "用法：{prog} models list [--provider <id>]\n      {prog} models set-window --provider <id> --model <id> --window <200K|1M|200000|clear>"
    );

    let command = match parse_models_command(args) {
        Ok(Some(command)) => command,
        Ok(None) => return None,
        Err(error) => {
            eprintln!(
                "{}",
                pl!(program_name, "[{prog}] models：{error}")
            );
            eprintln!("{usage}");
            return Some(2);
        }
    };

    let store = ProviderRegistryStore::new();
    let reports = match execute_models_command(&store, &command) {
        Ok(reports) => reports,
        Err(error) => {
            eprintln!(
                "{}",
                pl!(program_name, "[{prog}] models 失败：{error}")
            );
            return Some(3);
        }
    };
    for report in reports {
        match serde_json::to_string(&report) {
            Ok(line) => {
                if emit_stdout_line(&line, program_name) {
                    return Some(0);
                }
            }
            Err(error) => {
                eprintln!(
                    "{}",
                    pl!(program_name, "[{prog}] models 序列化失败：{error}")
                );
                return Some(1);
            }
        }
    }
    Some(0)
}

/// `pony sessions migrate-logs [--dry-run] [--db <path>] [--force]`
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
fn run_sessions_migrate_logs_if_requested(args: &[String], program_name: &str) -> Option<i32> {
    use pony_agent_core::agent::session::{migrate_grandfathered_sessions, MigrateOptions};
    if args.get(1).map(String::as_str) != Some("sessions")
        || args.get(2).map(String::as_str) != Some("migrate-logs")
    {
        return None;
    }
    let dry_run = args.iter().any(|arg| arg == "--dry-run");
    let force = args.iter().any(|arg| arg == "--force");
    let db_path = flag_value(args, "--db").map_or_else(pony_agent_core::agent::sqlite_session::default_sqlite_path, std::path::PathBuf::from);
    if let Err(error) = validate_backfill_db(&db_path) {
        eprintln!(
            "{}",
            pl!(program_name, "[{prog}] sessions migrate-logs 参数错误：{error}")
        );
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
            eprintln!(
                "{}",
                pl!(program_name, "[{prog}] sessions migrate-logs 失败：{error}")
            );
            Some(1)
        }
    }
}

/// `pony sessions vacuum [--dry-run] [--db <path>]`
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
fn run_sessions_vacuum_if_requested(args: &[String], program_name: &str) -> Option<i32> {
    use pony_agent_core::agent::sqlite_session::{
        inspect_session_store, reclaim_session_store_space,
    };
    if args.get(1).map(String::as_str) != Some("sessions")
        || args.get(2).map(String::as_str) != Some("vacuum")
    {
        return None;
    }
    let dry_run = args.iter().any(|arg| arg == "--dry-run");
    let db_path = flag_value(args, "--db").map_or_else(pony_agent_core::agent::sqlite_session::default_sqlite_path, std::path::PathBuf::from);
    if let Err(error) = validate_backfill_db(&db_path) {
        eprintln!(
            "{}",
            pl!(program_name, "[{prog}] sessions vacuum 参数错误：{error}")
        );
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
                eprintln!(
                    "{}",
                    pl!(program_name, "[{prog}] sessions vacuum --dry-run 失败：{error}")
                );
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
                eprintln!(
                    "{}",
                    pl!(program_name, "[{prog}] sessions vacuum 拒绝执行：{error}")
                );
                return Some(3);
            }
            eprintln!(
                "{}",
                pl!(program_name, "[{prog}] sessions vacuum 失败：{error}")
            );
            Some(1)
        }
    }
}

/// `pony sessions export <session-id> --out <path> [--db <path>] [--format dir|tar]`
///
/// ADR 0099 阶段 3-A（D5 传输格式的第一块）：把会话日志导出成**目录包**
/// （`manifest.json` + `events.jsonl` + `attachments/`）或**单文件包**（最小 ustar `.tar`，
/// 不压缩；压缩形态需要新增依赖，留作后续 ADR）。
///
/// 退出码：`0` 全成功 / `2` 参数或校验失败（会话不存在、目标已存在）/ `4` 包已产出但
/// 附件降级（附件实体缺失等，报告逐条列出）/ `1` IO 失败。
fn run_sessions_export_if_requested(args: &[String], program_name: &str) -> Option<i32> {
    use pony_agent_core::agent::session::{export_session, session_log_root_for_db, BundleFormat};
    if args.get(1).map(String::as_str) != Some("sessions")
        || args.get(2).map(String::as_str) != Some("export")
    {
        return None;
    }
    let Some(session_id) = args.get(3).filter(|arg| !arg.starts_with("--")).cloned() else {
        eprintln!(
            "{}",
            pl!(program_name, "[{prog}] sessions export 用法：{prog} sessions export <session-id> --out <path> [--db <path>] [--format dir|tar]")
        );
        return Some(2);
    };
    let Some(out_raw) = flag_value(args, "--out") else {
        eprintln!(
            "{}",
            pl!(program_name, "[{prog}] sessions export 缺 `--out <path>`（目录形态指向目录，tar 形态指向 .tar 文件）")
        );
        return Some(2);
    };
    if out_raw == "-" {
        eprintln!(
            "{}",
            pl!(program_name, "[{prog}] sessions export 暂不支持 `--out -`（stdout 字节流）：请指定文件路径；单文件形态用 `--format tar`")
        );
        return Some(2);
    }
    let format_raw = flag_value(args, "--format").unwrap_or_else(|| "dir".to_string());
    let Some(format) = BundleFormat::parse(&format_raw) else {
        eprintln!(
            "{}",
            pl!(program_name, "[{prog}] sessions export 不支持的 `--format {format_raw}`（可选 `dir` / `tar`）")
        );
        return Some(2);
    };
    let db_path = flag_value(args, "--db").map_or_else(pony_agent_core::agent::sqlite_session::default_sqlite_path, std::path::PathBuf::from);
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
                "{}",
                pl!(program_name, "[{prog}] sessions export 失败（EXIT={}）：{error}",
                error.exit_code())
            );
            Some(error.exit_code())
        }
    }
}

/// `pony sessions import <path> [--db <path>] [--dry-run] [--force]`
///
/// ADR 0099 阶段 3-A：把会话包导入日志根（`<db 目录>/session-logs/`）。
///
/// **只落日志文件与附件，不写 SQLite 索引** —— 索引是派生视图，导入后请运行
/// `pony sessions rebuild-index` 补齐（这正是「索引可删可建」的兑现路径）。
///
/// 退出码：`0` 全成功 / `2` 包校验失败（manifest/format/version/sha256/header/seq，
/// **零落盘**）/ `3` 目标会话已存在且未加 `--force` / `4` 事件导入成功但附件降级 /
/// `1` IO 失败。
fn run_sessions_import_if_requested(args: &[String], program_name: &str) -> Option<i32> {
    use pony_agent_core::agent::session::{import_bundle, session_log_root_for_db, ImportOptions};
    if args.get(1).map(String::as_str) != Some("sessions")
        || args.get(2).map(String::as_str) != Some("import")
    {
        return None;
    }
    let Some(bundle_path) = args.get(3).filter(|arg| !arg.starts_with("--")).cloned() else {
        eprintln!(
            "{}",
            pl!(program_name, "[{prog}] sessions import 用法：{prog} sessions import <path> [--db <path>] [--dry-run] [--force]")
        );
        return Some(2);
    };
    let db_path = flag_value(args, "--db").map_or_else(pony_agent_core::agent::sqlite_session::default_sqlite_path, std::path::PathBuf::from);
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
                    "{}",
                    pl!(program_name, "note: 导入只落日志与附件，**不写 SQLite 索引**；请运行 `{prog} sessions rebuild-index` 补齐索引")
                );
            }
            Some(report.exit_code())
        }
        Err(error) => {
            eprintln!(
                "{}",
                pl!(program_name, "[{prog}] sessions import 失败（EXIT={}）：{error}",
                error.exit_code())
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
        .is_some_and(|extension| extension.eq_ignore_ascii_case("db"));
    if !is_db_suffix {
        return Err(format!("拒绝非 .db 文件（防路径注入）：{}", path.display()));
    }
    pony_agent_core::agent::verify_session_db_readable(path)
}

/// `pony --version` / `-V` 的唯一输出行。
///
/// 版本真源是 workspace 的 `CARGO_PKG_VERSION`（与 `pony` 同一 workspace、同一 `Cargo.toml`），
/// 与 `package.json` / `tauri.conf.json` / `.version.json` 的一致性由 `npm run version:check`
/// 门禁机械保证——因此这里**不再**写任何版本字面量。
fn version_banner(program_name: &str) -> String {
    pl!(program_name, "{prog} {}", env!("CARGO_PKG_VERSION"))
}

/// B261：`--version` / `-V` 必须像维护与 ACP 子命令一样在常规解析之前拦截，
/// 否则会被 `parse_cli_args` 当成非法参数并落到 Usage(2)，表现为「没有版本输出」。
pub(super) fn run_version_flag_if_requested(args: &[String], program_name: &str) -> Option<i32> {
    let first = args.get(1)?;
    if first != "--version" && first != "-V" {
        return None;
    }
    println!("{}", version_banner(program_name));
    Some(ExitCode::Success.code())
}

/// B184：面向 stdout 的输出统一收口（EPIPE **方案②**：不恢复 SIGPIPE 默认处置）。
///
/// 缘由：Rust 默认忽略 SIGPIPE，`pony ... | head -1` 提前关闭管道后 `println!` 会触发
/// `ErrorKind::BrokenPipe` 并从 print 宏 panic（实测 exit 101）。方案②比「恢复 SIG_DFL」
/// 更可控：BrokenPipe ⇒ 返回 `true`，由调用方以退出码 0 优雅收尾（下游截断是正常用法，
/// 不是错误）；其余 IO 错误照旧在 stderr 上报，不吞。覆盖输出点：`models list` /
/// `acp --list` / `acp` 的 JSONL/SSE/text 事件。
pub(super) fn emit_stdout_bytes(bytes: &[u8], program_name: &str) -> bool {
    use std::io::Write;
    let result = {
        let mut stdout = io::stdout().lock();
        stdout.write_all(bytes).and_then(|()| stdout.flush())
    };
    match result {
        Ok(()) => false,
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => true,
        Err(error) => {
            eprintln!(
                "{}",
                pl!(program_name, "[{prog}] stdout 写入失败：{error}")
            );
            false
        }
    }
}

pub(super) fn emit_stdout_line(line: &str, program_name: &str) -> bool {
    let mut payload = String::with_capacity(line.len() + 1);
    payload.push_str(line);
    payload.push('\n');
    emit_stdout_bytes(payload.as_bytes(), program_name)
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
            vec!["pony", "sessions", "vacuum", "--help"],
            vec!["pony", "sessions", "vacuum", "-h"],
            vec!["pony", "--help", "sessions", "vacuum"],
            vec!["pony", "sessions", "rebuild-index", "--db", "x.db", "-h"],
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
            vec!["pony", "sessions", "vacuum", "--dry-run"],
            vec!["pony", "sessions", "vacuum", "--db", "x.db"],
            vec!["pony", "sessions", "rebuild-index"],
        ] {
            assert!(
                !is_help_request(&argv(&raw)),
                "{raw:?} 不是 help 请求，必须正常进入维护分支"
            );
        }
    }
}
