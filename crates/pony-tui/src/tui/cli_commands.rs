//! 非交互 CLI 入口、参数解析、`--doctor` 诊断与 `update` 子命令（Wave D：从 `tui.rs` 外移）。

use std::fmt::Write as _;
use std::io::IsTerminal as _;
use std::path::PathBuf;

use crate::tui::{is_newer_semver, run_tui, run_tui_demo_ask};

/// wave-34：非交互 CLI 入口。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliAction {
    RunTui,
    /// `pony resume [<session-id>]`：恢复指定会话；`None` = 恢复最近一次会话。
    ResumeTui(Option<String>),
    Version,
    Help,
    Doctor,
    /// `pony update [--check] [--force] [--pin <ver>] [--json] [--verbose]`（wave-67 CLI 自更新）。
    ///
    /// `check` = 只检查不安装；`force` = 允许降级/同版本重装；`pin` = 指定版本；
    /// `json` = stdout 只输出一行 JSON 收据；`verbose` = 实时输出各阶段诊断日志。
    Update {
        check: bool,
        force: bool,
        pin: Option<String>,
        json: bool,
        verbose: bool,
    },
    /// `pony update --help`：打印自更新子命令的说明后退出（0）。
    UpdateHelp,
    DemoAskUser,
    Invalid(String),
}

pub fn parse_cli_action(args: &[String]) -> CliAction {
    let Some(first) = args.first() else {
        return CliAction::RunTui;
    };
    match first.as_str() {
        "resume" => match args.get(1) {
            None => CliAction::ResumeTui(None),
            // 第二个位置参数必须是会话 id；`-` 开头说明用户把别的选项拼错了，直接报错，
            // 避免把 `pony resume --foo` 当成「恢复名为 --foo 的会话」。
            Some(id) if id.starts_with('-') => CliAction::Invalid(id.clone()),
            Some(id) => CliAction::ResumeTui(Some(id.clone())),
        },
        // `pony update`：自更新子命令。未知选项与 `--pin` 缺值一律走 Invalid（退出码 2），
        // 且在消息里自带本子命令的取值口径，避免用户只看到通用 usage 无从下手。
        "update" => {
            let mut check = false;
            let mut force = false;
            let mut json = false;
            let mut verbose = false;
            let mut pin: Option<String> = None;
            let mut rest = args.iter().skip(1);
            while let Some(flag) = rest.next() {
                match flag.as_str() {
                    // 子命令级帮助：不进 TUI、不触发下载，直接给本子命令的口径与退出码。
                    "--help" | "-h" => return CliAction::UpdateHelp,
                    "--check" => check = true,
                    "--force" => force = true,
                    "--json" => json = true,
                    "--verbose" | "-v" => verbose = true,
                    "--pin" => match rest.next() {
                        Some(version) if !version.is_empty() && !version.starts_with('-') => {
                            pin = Some(version.clone());
                        }
                        _ => {
                            return CliAction::Invalid(
                                "--pin（缺少版本号，用法 pony update --pin <ver>）".to_string(),
                            )
                        }
                    },
                    other => {
                        return CliAction::Invalid(format!(
                            "{other}（pony update 仅支持 --check / --force / --pin <ver> / --json / --verbose）"
                        ))
                    }
                }
            }
            CliAction::Update {
                check,
                force,
                pin,
                json,
                verbose,
            }
        }
        "--version" | "-V" => CliAction::Version,
        "--help" | "-h" => CliAction::Help,
        "--doctor" => CliAction::Doctor,
        "--demo-ask-user" => CliAction::DemoAskUser,
        a if a.starts_with('-') => CliAction::Invalid(a.to_string()),
        _ => CliAction::RunTui,
    }
}

/// 入口路由结果（纯契约面，见 `.dev-team/contract-matrix-single-binary-pony.md` C1/C2）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryRoute {
    /// 无参数：进入交互 TUI。
    Tui,
    /// 首参数命中既有 TUI 动作集合：走既有 TUI 动作分发。
    TuiAction(CliAction),
    /// 其余任何非空参数：委托 `pony_cli::entry::run`。
    Cli,
}

/// 入口路由纯函数（契约 C2）。
///
/// 判定只按**首参数精确匹配**（大小写敏感、不允许前缀/夹带空白）：
/// - 空 argv → [`EntryRoute::Tui`]；
/// - 首参数 ∈ `{resume, update, --version, -V, --help, -h, --doctor, --demo-ask-user}`
///   → [`EntryRoute::TuiAction`]，动作由 [`parse_cli_action`] 给出（既有行为逐字不变）；
/// - 其余任何参数（含空串、`--`、未知 `-` 旗标、位置参数、子命令）→ [`EntryRoute::Cli`]。
pub fn route_args(args: &[String]) -> EntryRoute {
    let Some(first) = args.first() else {
        return EntryRoute::Tui;
    };
    match first.as_str() {
        "resume" | "update" | "--version" | "-V" | "--help" | "-h" | "--doctor"
        | "--demo-ask-user" => EntryRoute::TuiAction(parse_cli_action(args)),
        _ => EntryRoute::Cli,
    }
}

/// `pony resume [<id>]` 的解析结果。
#[derive(Debug)]
pub struct ResumeTarget {
    pub session_id: String,
    /// 该会话是否已有持久化记录（否则只是「沿用这个 id 开新会话」）。
    pub existed: bool,
}

/// `pony resume [<id>]` 的目标解析：`None` 取最近会话；显式 id 一律接受。
///
/// 为什么显式 id 不做「必须存在」校验：退出提示里的 id 是复制粘贴来的，若用户当前会话
/// 还没产生任何轮次（未落库），严格校验会让提示变成假承诺。这里改为「存在就恢复历史、
/// 不存在就以该 id 开新会话」，并在 TUI 内给出可见说明。
fn resolve_resume_target(requested: Option<&str>) -> Result<ResumeTarget, String> {
    // P1 启动提速：这里只做**一次廉价 meta 查询**（单条只读 SELECT），不做整库装载。
    // 全量装载（日志 fold / 索引投影补全 / 自愈）留给控制面的唯一一次 `SessionStore::new()`；
    // 否则进 TUI 前会把同一份库完整读两遍（生产库 1.2GB 时这是启动卡顿主因）。
    let (session_id, existed) =
        pony_agent_core::agent::session::resolve_resume_target(requested)?;
    Ok(ResumeTarget { session_id, existed })
}
// W3b：主会话 id 判定统一走 `pony_agent_core::agent::session::is_main_session_id`
// （队友/子代理会话只经 `/agents` 进入，不混入 `/resume` 默认列表）。



fn cli_version_string() -> String {
    let exe = std::env::current_exe()
        .map_or_else(|_| "<unknown>".to_string(), |p| p.display().to_string());
    format!(
        "pony {} · {}-{}\nbinary: {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        exe
    )
}

fn cli_help_string() -> String {
    format!(
        "pony {} — 交互式 TUI Agent\n\n\
用法: pony [选项]\n       pony resume [<session-id>]   恢复会话（缺省 = 最近一次）\n       pony update [选项]          升级本机 pony 二进制到最新 CLI 版本（详见 `pony update --help`）\n\n\
选项:\n  --version, -V   显示版本与二进制路径后退出\n  --help, -h      显示本帮助后退出\n  --doctor        终端环境自检（TTY/颜色/尺寸/locale/日志目录/PATH 冲突）\n\n\
退出 TUI 后会打印 `pony resume <session-id>`，复制即可以同一会话继续。\n\n\
交互键位:\n  Enter           发送输入\n  Shift+Enter     输入内换行（Alt+Enter / Ctrl+J 同为换行）\n  /               命令前缀（/help /clear /quit /exit 等）\n  Esc             清空输入 / 中断弹窗\n  Ctrl-C          退出 TUI\n  F2              切换鼠标捕获（默认开；关闭后可用鼠标选择文本）\n  ↑ / ↓           历史翻页\n  PageUp/PageDown 消息滚动\n",
        env!("CARGO_PKG_VERSION")
    )
}

/// `pony update --help` 的说明（取值口径、退出码与全部 PONY_UPDATE_* 环境变量）。
fn update_help_string() -> String {
    format!(
        "pony update {} — 把本机 pony 二进制升级到最新 CLI 版本\n\n\
用法: pony update [选项]\n\n\
选项:\n  --check                只检查是否有更新，不下载、不安装\n  --force                允许降级 / 同版本重装（默认拒绝降级）；版本相同但本机内容与官方件不同时，也要给 --force 才会覆盖\n  --pin <版本>           指定目标 CLI 版本（core 版本线，如 0.1.157；降级需同时给 --force）\n  --json                 stdout 只输出一行 JSON 收据（日志一律走 stderr）\n  --verbose, -v          实时显示各阶段诊断日志（默认静默，仅出错时输出 debug 轨迹）\n  --help, -h             显示本帮助后退出\n\n\
退出码: 0 成功（含「已是最新」）· 1 校验失败（sha256 / 回验 / 回验超时）· 2 用法错误（含拒绝降级）\n        3 网络 / HTTP / 清单 / 无可用平台资产 · 4 安装失败（目标不可写 / 并发锁 / rename 失败）\n\n\
环境变量（非法值一律回退默认）:\n  PONY_UPDATE_MIRROR_BASE            首选镜像基址，默认 https://s3.ponyjob.top/pony-agent（设 off 禁用镜像）\n  PONY_UPDATE_API_BASE               兜底 GitHub API 基址，默认 https://api.github.com\n  PONY_UPDATE_REPO                   默认 lanhui100/pony-agent\n  PONY_UPDATE_MANIFEST_URL           指定清单地址（镜像/测试；http 需同时设 ALLOW_INSECURE）\n  PONY_UPDATE_ALLOW_INSECURE=1       仅与本地 MANIFEST_URL/MIRROR_BASE 同时设置时放开 http/localhost\n  PONY_UPDATE_DOWNLOAD_BUDGET_SECS   制品下载预算，默认 300，范围 1..=1800\n  PONY_UPDATE_INSTALL_PATH           指定安装目标（测试/CI 用；默认当前可执行文件）\n\n\
完整性: 强制校验清单 sha256 与字节数，失败不触碰现有二进制；安装后跑新二进制 --version 回验（10s 超时即回滚）。\n\
平台: 已发布 linux-x86_64 / linux-aarch64 / windows-x86_64（macOS 暂未发布）；Windows 支持自更新（替换运行中的 pony.exe，首次首跑可能有 SmartScreen 提示，选择「更多信息→仍要运行」）。",
        env!("CARGO_PKG_VERSION")
    )
}

fn run_doctor() -> i32 {
    let mut fail = 0usize;

    // a) TTY：stdin 必须是 TTY（TUI 读取键盘）；stdout 允许被重定向（便于把报告存档/管道断言）。
    let in_tty = std::io::stdin().is_terminal();
    let out_tty = std::io::stdout().is_terminal();
    match (in_tty, out_tty) {
        (true, true) => println!("[ok] stdio: stdin=TTY stdout=TTY · 交互终端就绪"),
        (true, false) => println!("[warn] stdio: stdout 已重定向 · 报告可正常输出，TUI 内仍使用真实终端"),
        (false, _) => {
            fail += 1;
            println!("[fail] stdio: stdin 非交互终端（TUI 需要 TTY；请用 `pony -p \"<提示>\"` 非交互调用，`pony --help` 查看 CLI 用法）");
        }
    }

    // b) 颜色环境
    let term = std::env::var("TERM").unwrap_or_default();
    let colorterm = std::env::var("COLORTERM").unwrap_or_default();
    let nocolor = std::env::var("NO_COLOR").unwrap_or_default();
    if term.is_empty() {
        println!("[warn] TERM: <unset> · 真彩色可能降级");
    } else {
        println!("[ok] TERM: {term}");
    }
    if colorterm.contains("truecolor") || colorterm.contains("24bit") {
        println!("[ok] COLORTERM: {colorterm} · 真彩色可用");
    } else {
        let shown = if colorterm.is_empty() { "<unset>" } else { &colorterm };
        println!("[warn] COLORTERM: {shown} · 未启用 truecolor");
    }
    if nocolor.is_empty() {
        println!("[ok] NO_COLOR: <unset> · 颜色输出未被禁用");
    } else {
        println!("[warn] NO_COLOR: {nocolor} · 颜色输出被禁用");
    }

    // c) 终端尺寸
    match crossterm::terminal::size() {
        Ok((w, h)) if w >= 8 && h >= 24 => println!("[ok] size: {w}x{h} · ≥24 行 × 8 列"),
        Ok((w, h)) => {
            fail += 1;
            println!("[fail] size: {w}x{h} · 低于最低要求 24 行 × 8 列，界面将错乱");
        }
        Err(e) => {
            fail += 1;
            println!("[fail] size: <n/a> · 无法读取终端尺寸: {e}");
        }
    }

    // d) locale UTF-8
    let mut utf8_ok = false;
    let mut seen = String::new();
    for v in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Ok(val) = std::env::var(v) {
            if !val.is_empty() {
                let _ = write!(seen, "{v}={val} ");
                let lower = val.to_lowercase();
                if lower.contains("utf-8") || lower.contains("utf8") {
                    utf8_ok = true;
                }
            }
        }
    }
    let seen = seen.trim().to_string();
    if utf8_ok {
        println!("[ok] locale: {seen} · UTF-8 就绪");
    } else if seen.is_empty() {
        println!("[warn] locale: <unset> · LC_ALL/LC_CTYPE/LANG 未设置，中文/CJK 可能错位");
    } else {
        println!("[warn] locale: {seen} · 非 UTF-8 locale，中文/CJK 可能错位");
    }

    // e) tui-logs 可写
    let log_dir = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".pony-agent")
        .join("tui-logs");
    if std::fs::create_dir_all(&log_dir).is_ok() {
        let probe = log_dir.join(".doctor-probe");
        match std::fs::write(&probe, b"ok") {
            Ok(()) => {
                let _ = std::fs::remove_file(&probe);
                println!("[ok] tui-logs: {} · 可写", log_dir.display());
            }
            Err(e) => {
                fail += 1;
                println!("[fail] tui-logs: {} · 不可写: {e}", log_dir.display());
            }
        }
    } else {
        fail += 1;
        println!("[fail] tui-logs: {} · 无法创建目录", log_dir.display());
    }

    // f) PATH 冲突：按 canonicalize 去重（同一 realpath 只列一条），且仅列「与当前 exe 不同」者。
    let exe_self = std::env::current_exe().ok().and_then(|p| std::fs::canonicalize(p).ok());
    let mut conflicts: Vec<PathBuf> = Vec::new();
    let mut seen_canon: Vec<PathBuf> = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join("pony");
            if !cand.is_file() {
                continue;
            }
            let canon = std::fs::canonicalize(&cand).unwrap_or_else(|_| cand.clone());
            if Some(&canon) == exe_self.as_ref() || seen_canon.contains(&canon) {
                continue;
            }
            seen_canon.push(canon);
            conflicts.push(cand);
        }
    }
    if conflicts.is_empty() {
        println!("[ok] PATH: 无 pony 冲突");
    } else {
        let list = conflicts.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(" ");
        println!("[warn] PATH: {list} · PATH 冲突：SSH 下可能调到其它 pony 二进制");
    }

    i32::from(fail != 0)
}

/// 可观测性引导（Wave-5 P0 修复：CLI/TUI 交付形态此前**完全没有** tracing 与 issue 引导）。
///
/// 契约：
/// - 装配 panic hook（崩溃上报 PonySentry）与 OTel provider（trace 导出）；
/// - 配置解析与 Tauri 侧**同一套语义**：settings 持久化 > 环境变量 > 内置公网默认端点；
/// - **上报门禁默认关闭**（`agentTraceReporting` 缺省 `false`），需用户在设置里显式开启
///   （写入 `~/.config/pony-agent/settings.json`）才会产生 span 与导出；关闭态零 span 零 egress；
/// - 失败只降级为 `log_json("warn", ...)`：绝不 panic、绝不阻塞启动（trace 不可用不阻断业务）。
///
/// 日志落盘路径取 `otel::log::bin_log_file_path()` 单源（轮转 512KiB / 降级 / 脱敏同样复用
/// `otel::log` 既有实现），本文件不再自持一份路径规则。
pub(crate) struct ObservabilityBootstrap;

impl ObservabilityBootstrap {
    fn install() -> Self {
        pony_agent_core::agent::ponysentry::install_panic_hook();
        // Wave-5 P0-A：日志落盘（复用 otel::log 的 512KiB 轮转 / 降级 / 脱敏实现，不另写一套）。
        if let Some(log_path) = pony_agent_core::agent::otel::log::bin_log_file_path() {
            pony_agent_core::agent::otel::log::set_log_file_path(log_path);
        }
        // Wave-5 P0-B：仅 CLI/TUI 打开 core 侧 turn 失败上报（桌面端由前端 `TurnExecutionFailed`
        // 上报，保持关闭以避免重复 issue）。
        pony_agent_core::agent::ponysentry::enable_turn_failure_capture(true);

        // settings 优先（与 `src-tauri` 的 `load_app_settings` 等价的双路径同步）。
        let settings = pony_agent_core::agent::app_settings::AppSettingsStore::new().load_view();
        pony_agent_core::agent::otel::set_agent_trace_reporting(settings.agent_trace_reporting);
        pony_agent_core::agent::cost::set_budget_usd(settings.cost_budget_usd);
        // Wave-7：用量治理策略（None ⇒ 默认：enforcement=false，软告警不阻断）。
        pony_agent_core::agent::usage_governance::set_policy(
            settings.usage_governance_policy.clone(),
        );

        let snapshot = settings.otel_settings_snapshot();
        pony_agent_core::agent::otel::set_client_surface("tui");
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
        pony_agent_core::agent::otel::flush_on_exit("tui-drop");
        pony_agent_core::agent::otel::shutdown();
    }
}

/// `pony update` 的执行入口（wave-67 协议空桩，实现由 Executor 按契约矩阵 C2 填充）。
///
/// 语义：发现 → 下载 → 校验 sha256 → 原子安装 → 回验（新二进制 `--version` 必须等于
/// 清单版本）；`check` 只检查不安装、`force` 允许降级/重装、`pin` 指定版本、`json` 时
/// stdout 只输出一行 JSON 收据。
///
/// 返回进程退出码：0 成功（含「已是最新」）/ 1 校验失败 / 2 用法错误 / 3 网络·HTTP·清单失败 /
/// 4 安装失败。
///
/// 成功收据的渲染单点：三种状态（已安装 / 同号但内容不一致 / 已是最新或发现新版）只在这里
/// 出文案，`run_update_action` 只负责打印 —— 否则「同号不同内容」这条新判定无法被用例断言。
#[expect(clippy::fn_params_excessive_bools, reason = "保持自更新输出格式参数")]
pub(crate) fn format_update_outcome(
    outcome: &pony_agent_core::agent::updater::UpdateOutcome,
    json: bool,
) -> String {
    use pony_agent_core::agent::updater::{
        format_release_notes_summary, DEFAULT_MAX_SUMMARY_ITEMS, DEFAULT_UPDATE_REPO,
    };

    if json {
        // `--json`：stdout 只出一行收据（阶段日志一律走 stderr）。
        let mut receipt = serde_json::json!({
            "ok": true,
            "previous": outcome.previous_version,
            "latest": outcome.latest_version,
            "updated": outcome.updated,
            "content_mismatch": outcome.content_mismatch,
            "path": outcome.install_path.display().to_string(),
            "sha256": outcome.sha256,
        });
        if let Some(notes) = outcome.release_notes.as_deref() {
            receipt["release_notes"] = serde_json::Value::String(notes.to_string());
        }
        return receipt.to_string();
    }
    let notes_suffix = outcome
        .release_notes
        .as_deref()
        .and_then(|raw| {
            format_release_notes_summary(
                raw,
                &outcome.previous_version,
                &outcome.latest_version,
                DEFAULT_UPDATE_REPO,
                DEFAULT_MAX_SUMMARY_ITEMS,
            )
        })
        .map_or_else(String::new, |summary| format!("\n\n{summary}"));

    if outcome.updated {
        let short_sha: String = outcome.sha256.chars().take(12).collect();
        return format!(
            "已更新 pony: v{} → v{}，sha256={short_sha}…，路径 {}{notes_suffix}",
            outcome.previous_version,
            outcome.latest_version,
            outcome.install_path.display()
        );
    }
    if outcome.content_mismatch {
        // 版本同号 ≠ 同一份二进制：本地构建/补丁版、被手工替换过的二进制都同号。
        // 这里既不能报「已是最新」（谎报），也不自动覆盖（毁用户本机定制件）。
        return format!(
            "本机 v{} 与官方发布件内容不一致（本地构建/补丁版，或被替换过）：{}\n未自动覆盖；如需覆盖为官方发布件：pony update --force",
            outcome.latest_version,
            outcome.install_path.display()
        );
    }
    if is_newer_semver(&outcome.latest_version, &outcome.previous_version) {
        return format!(
            "发现新版本 v{}（当前 v{}），运行 pony update 安装{notes_suffix}",
            outcome.latest_version, outcome.previous_version
        );
    }
    format!("当前已是最新版本（v{}）", outcome.latest_version)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpdateOutputFormat {
    Human,
    Json,
}

#[cfg(test)]
#[expect(clippy::fn_params_excessive_bools, reason = "保持自更新 CLI 选项参数")]
pub(crate) fn run_update_action(check: bool, force: bool, pin: Option<String>, json: bool) -> i32 {
    use pony_agent_core::agent::updater::UpdateOptions;

    run_update_action_with_options(
        &UpdateOptions {
            check,
            force,
            pin,
            verbose: false,
        },
        if json {
            UpdateOutputFormat::Json
        } else {
            UpdateOutputFormat::Human
        },
    )
}

pub(crate) fn run_update_action_with_options(
    options: &pony_agent_core::agent::updater::UpdateOptions,
    format: UpdateOutputFormat,
) -> i32 {
    use super::update_progress::{ProgressMode, TerminalUpdateProgress};
    use pony_agent_core::agent::updater::run_self_update_with_progress;

    let json = format == UpdateOutputFormat::Json;
    let mode = TerminalUpdateProgress::detect_stderr_mode(if json || options.verbose {
        ProgressMode::Silent
    } else {
        ProgressMode::Tty
    });
    let mut progress = TerminalUpdateProgress::for_stderr(mode);
    let result = run_self_update_with_progress(options, |event| progress.on_event(&event));
    progress.finish();
    match result {
        Ok(outcome) => {
            println!("{}", format_update_outcome(&outcome, json));
            0
        }
        Err(error) => {
            // 所有错误面统一走 `UpdateError` 的文案与退出码（契约 C2：1/2/3/4）。
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": false,
                        "error": {
                            "code": error.code(),
                            "message": error.user_message(),
                        },
                        "exit_code": error.exit_code(),
                    })
                );
            } else {
                eprintln!("pony update 失败：{}", error.user_message());
            }
            error.exit_code()
        }
    }
}

pub fn run_main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // 契约 C8：路由必须先于任何可观测性安装。CLI 委托路径不预先装 TUI bootstrap，
    // 由 `pony_cli::entry::run` 按既有 CLI 顺序处理（早期拦截子命令不装 observability）。
    if route_args(&args) == EntryRoute::Cli {
        return pony_cli::entry::run("pony", &args);
    }
    let action = parse_cli_action(&args);
    match action {
        CliAction::Version => {
            println!("{}", cli_version_string());
            return 0;
        }
        CliAction::Help => {
            println!("{}", cli_help_string());
            return 0;
        }
        CliAction::UpdateHelp => {
            println!("{}", update_help_string());
            return 0;
        }
        _ => {}
    }
    // Wave-5 P0：可观测性引导（panic hook + OTel provider；失败只降级 warn，不阻塞启动）。
    let _observability = ObservabilityBootstrap::install();
    // ADR 0107 §5 P1 取代 ADR 0106 的「单实例 fail-closed」：
    // 日常写不再抢 `<db>.lock`，多进程由 SQLite WAL 串行化，第二实例**正常可用**；
    // `<db>.lock` 现只服务破坏性维护（rebuild / migrate）。因此启动预检退役——若仍保留，
    // 它会在「另一个进程正在 rebuild」时误拒绝用户启动 TUI。
    // 退出提示的真实性（只承诺已落库会话）仍由 `persistence_status::session_persistence_evidence`
    // 在退出路径上保证。
    match action {
        CliAction::Version | CliAction::Help | CliAction::UpdateHelp => 0,
        CliAction::Doctor => run_doctor(),
        CliAction::Update {
            check,
            force,
            pin,
            json,
            verbose,
        } => run_update_action_with_options(
            &pony_agent_core::agent::updater::UpdateOptions {
                check,
                force,
                pin,
                verbose,
            },
            if json {
                UpdateOutputFormat::Json
            } else {
                UpdateOutputFormat::Human
            },
        ),
        CliAction::DemoAskUser => {
            let _guard = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
            if let Err(e) = run_tui_demo_ask() {
                eprintln!("TUI Error: {e}");
                // 返回前显式有界 flush + shutdown，保证末批 span 不丢。
                pony_agent_core::agent::otel::flush_on_exit("tui-error-exit");
                pony_agent_core::agent::otel::shutdown();
                return 1;
            }
            0
        }
        CliAction::ResumeTui(requested) => {
            // 目标解析必须在进入 raw mode 之前完成：空库/无参场景的错误要可见，而不是空屏。
            let resume_target = match resolve_resume_target(requested.as_deref()) {
                Ok(target) => target,
                Err(message) => {
                    eprintln!("pony resume: {message}");
                    return 2;
                }
            };
            let _guard = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
            if let Err(e) = run_tui(Some(resume_target)) {
                eprintln!("TUI Error: {e}");
                // 返回前显式有界 flush + shutdown，保证末批 span 不丢。
                pony_agent_core::agent::otel::flush_on_exit("tui-resume-error");
                pony_agent_core::agent::otel::shutdown();
                return 1;
            }
            0
        }
        CliAction::Invalid(arg) => {
            eprintln!(
                "pony: 未知参数 {arg}\n用法: pony [--version | --help | --doctor | resume [<session-id>] | update [--check] [--force] [--pin <ver>] [--json]]"
            );
            2
        }
        CliAction::RunTui => {
            let _guard = pony_agent_core::agent::runtime_helper::TestRuntimeGuard::new();
            if let Err(e) = run_tui(None) {
                eprintln!("TUI Error: {e}");
                // 返回前显式有界 flush + shutdown，保证末批 span 不丢。
                pony_agent_core::agent::otel::flush_on_exit("tui-error-exit");
                pony_agent_core::agent::otel::shutdown();
                return 1;
            }
            0
        }
    }
}
