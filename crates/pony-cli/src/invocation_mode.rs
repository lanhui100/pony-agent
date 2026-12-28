//! Wave 1b：`pony` 启动期终端交互模式（`CliInvocationMode`）与运行时宿主交互（`HostInteraction`）解耦。
//!
//! 严格区分两个正交维度：
//! 1. **启动期终端交互模式（`CliInvocationMode`）**：
//!    - `Headless`：满足 `-p`、`--output-format != text`、`--non-interactive`、`CI=true`、
//!      `!stdin.is_terminal()` 或 `!stderr.is_terminal()` 任一条件即进入；
//!    - `InteractiveRepl`：纯 `text` 且双端 TTY 且未触发上述无头条件；
//!    - `Server`：`pony serve` / `pony acp-server`。
//! 2. **运行时宿主交互能力（`HostInteraction`）**：
//!    - `Server` ⇒ `HostInteraction::Interactive`（HTTP SSE / ACP Server 具备宿主审批控制面）；
//!    - `Headless` / `InteractiveRepl` ⇒ `HostInteraction::NonInteractive`（本地 CLI 无图形/协议审批弹窗，
//!      防止工具进入不可恢复的 `ApprovalRequired` / `WaitingHost` 挂起）。

use std::io::IsTerminal;

use pony_agent_core::agent::headless::OutputFormat;
use pony_protocol::execution_policy::{
    ExecutionBudget, ExecutionPolicy, HostInteraction, PermissionProfile,
};

use crate::CliArgs;

/// `pony` 启动期终端交互模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliInvocationMode {
    /// 非交互单发 / 机读 / CI / 非 TTY 调用。
    Headless,
    /// 双端 TTY 的本地交互式文本 REPL。
    InteractiveRepl,
    /// 常驻服务模式（`pony serve` / `pony acp-server`）。
    Server,
}

/// 纯函数判定上下文，便于单元测试无副作用覆盖全部矩阵。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(clippy::struct_excessive_bools, reason = "CLI mode classification input carries orthogonal boolean flags")]
pub struct InvocationContext {
    pub has_prompt: bool,
    pub output_format: OutputFormat,
    pub non_interactive_flag: bool,
    pub stdin_is_terminal: bool,
    pub stderr_is_terminal: bool,
    pub ci_env: bool,
}

impl CliInvocationMode {
    /// 根据终端、参数与环境变量判定启动期模式。
    #[must_use]
    pub const fn detect(ctx: InvocationContext) -> Self {
        if ctx.has_prompt
            || !matches!(ctx.output_format, OutputFormat::Text)
            || ctx.non_interactive_flag
            || ctx.ci_env
            || !ctx.stdin_is_terminal
            || !ctx.stderr_is_terminal
        {
            Self::Headless
        } else {
            Self::InteractiveRepl
        }
    }

    /// 从当前进程环境与解析后的 CLI 参数检测模式。
    #[must_use]
    #[expect(clippy::fn_params_excessive_bools, reason = "explicit boolean policy/flag parameter")]
    pub fn detect_from_process(args: &CliArgs, non_interactive_flag: bool) -> Self {
        Self::detect(InvocationContext {
            has_prompt: args.prompt.is_some(),
            output_format: args.output_format,
            non_interactive_flag,
            stdin_is_terminal: std::io::stdin().is_terminal(),
            stderr_is_terminal: std::io::stderr().is_terminal(),
            ci_env: is_ci_env(),
        })
    }

    /// 启动期交互式 provider 选择菜单**仅在 `InteractiveRepl` 下允许**（修复 PTY + `-p` 缺 Key 卡死）。
    #[must_use]
    #[expect(clippy::fn_params_excessive_bools, reason = "explicit boolean policy/flag parameter")]
    pub const fn allows_startup_provider_prompt(
        self,
        timeout_secs: Option<u64>,
        has_configured_providers: bool,
    ) -> bool {
        matches!(self, Self::InteractiveRepl)
            && timeout_secs.is_none()
            && has_configured_providers
    }

    /// 是否允许读取 piped stdin 作为输入（修复 `-p` + 未关闭 pipe 读到 EOF 死锁）。
    #[must_use]
    pub const fn should_read_piped_stdin(args: &CliArgs) -> bool {
        args.prompt.is_none()
    }

    /// 映射到运行时 `HostInteraction` 契约。
    #[must_use]
    pub const fn host_interaction(self) -> HostInteraction {
        match self {
            Self::Server => HostInteraction::Interactive,
            Self::Headless | Self::InteractiveRepl => HostInteraction::NonInteractive,
        }
    }
}

/// 读取标准 `CI` 环境变量（`true` / `1` / `yes`，忽略大小写与首尾空白）。
#[must_use]
pub fn is_ci_env() -> bool {
    std::env::var("CI").ok().is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "yes"
        )
    })
}

/// Wave 4a：按 `CliInvocationMode` 与 `--permission-mode` 三档映射表选择标准 `Recipe` 与 `ExecutionPolicy`。
///
/// - `Server` ⇒ `Recipe::interactive_full()`（`HostInteraction::Interactive`）；
/// - `Headless` / `InteractiveRepl` ⇒ `HostInteraction::NonInteractive`：
///   - `ReadOnly`（`read-only` / `read_only` / `deny`，以及 `json`/`jsonl`/`sse` 默认）⇒ `Recipe::headless_readonly()`；
///   - `WorkspaceWrite`（`workspace-write` / `workspace_write`，以及 `text` 默认）⇒ `Recipe::headless_workspace_write()`；
///   - `FullAccess`（`full-access` / `full_access`）⇒ `Recipe::headless_workspace_write()` 并覆写 `profile = PermissionProfile::FullAccess`（放开 `allows_external_read()`）。
#[must_use]
pub fn select_cli_recipe_and_policy(
    args: &CliArgs,
    mode: CliInvocationMode,
) -> (pony_agent_core::agent::recipes::Recipe, ExecutionPolicy) {
    let profile = if args.permission_mode_explicit || args.output_format != OutputFormat::Text {
        args.permission_mode
    } else {
        PermissionProfile::WorkspaceWrite
    };

    let recipe = match mode {
        CliInvocationMode::Server => pony_agent_core::agent::recipes::Recipe::interactive_full(),
        CliInvocationMode::Headless | CliInvocationMode::InteractiveRepl => match profile {
            PermissionProfile::ReadOnly => {
                pony_agent_core::agent::recipes::Recipe::headless_readonly()
            }
            PermissionProfile::WorkspaceWrite | PermissionProfile::FullAccess => {
                pony_agent_core::agent::recipes::Recipe::headless_workspace_write()
            }
        },
    };

    let policy = ExecutionPolicy {
        interaction: mode.host_interaction(),
        profile,
        allowed_tools: args.allowed_tools.clone(),
        disallowed_tools: args.disallowed_tools.clone(),
        allowed_skills: None,
        disallowed_skills: Vec::new(),
        allow_global_skill_symlink_escape: recipe.base_policy.allow_global_skill_symlink_escape,
        budget: ExecutionBudget {
            max_tool_hops: args.max_tool_hops,
            timeout_secs: args.timeout_secs,
            ..ExecutionBudget::default()
        },
    };

    (recipe, policy)
}

/// 根据 CLI 参数与调用模式构造运行时 `ExecutionPolicy`（委托至 [`select_cli_recipe_and_policy`]）。
#[must_use]
pub fn build_cli_execution_policy(args: &CliArgs, mode: CliInvocationMode) -> ExecutionPolicy {
    select_cli_recipe_and_policy(args, mode).1
}

/// 读取非终端 stdin 管道内容（仅在 `CliInvocationMode::should_read_piped_stdin(args)` 为 `true` 时调用）。
#[must_use]
pub fn read_stdin_if_piped() -> Option<String> {
    use std::io::Read;
    if !std::io::stdin().is_terminal() {
        let mut buffer = String::new();
        if std::io::stdin().read_to_string(&mut buffer).is_ok() && !buffer.trim().is_empty() {
            return Some(buffer);
        }
    }
    None
}

/// 组装本轮输入：`-p` 存在时直接使用 `-p`（不阻塞读 stdin），否则消费管道文本。
#[must_use]
pub fn compose_final_prompt(args: &CliArgs, piped_input: Option<String>) -> Option<String> {
    match (args.prompt.clone(), piped_input) {
        (Some(p), Some(pipe)) => Some(format!(
            "Context piped from stdin:\n```\n{}\n```\n\nPrompt:\n{}",
            pipe.trim(),
            p
        )),
        (None, Some(pipe)) => Some(format!(
            "Context piped from stdin:\n```\n{}\n```",
            pipe.trim()
        )),
        (Some(p), None) => Some(p),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_cli_args;

    fn base_tty_ctx() -> InvocationContext {
        InvocationContext {
            has_prompt: false,
            output_format: OutputFormat::Text,
            non_interactive_flag: false,
            stdin_is_terminal: true,
            stderr_is_terminal: true,
            ci_env: false,
        }
    }

    #[test]
    fn detect_interactive_repl_only_when_pure_text_dual_tty_without_headless_triggers() {
        let mode = CliInvocationMode::detect(base_tty_ctx());
        assert_eq!(mode, CliInvocationMode::InteractiveRepl);
        assert!(mode.allows_startup_provider_prompt(None, true));
        assert!(!mode.allows_startup_provider_prompt(Some(30), true));
        assert!(!mode.allows_startup_provider_prompt(None, false));
        assert_eq!(mode.host_interaction(), HostInteraction::NonInteractive);
    }

    #[test]
    fn detect_headless_on_prompt_even_under_dual_tty() {
        let mut ctx = base_tty_ctx();
        ctx.has_prompt = true;
        let mode = CliInvocationMode::detect(ctx);
        assert_eq!(mode, CliInvocationMode::Headless);
        assert!(!mode.allows_startup_provider_prompt(None, true));
        assert_eq!(mode.host_interaction(), HostInteraction::NonInteractive);
    }

    #[test]
    fn detect_headless_on_machine_readable_ci_non_interactive_or_non_tty() {
        for mutate in [
            |c: &mut InvocationContext| c.output_format = OutputFormat::Jsonl,
            |c: &mut InvocationContext| c.non_interactive_flag = true,
            |c: &mut InvocationContext| c.ci_env = true,
            |c: &mut InvocationContext| c.stdin_is_terminal = false,
            |c: &mut InvocationContext| c.stderr_is_terminal = false,
        ] {
            let mut ctx = base_tty_ctx();
            mutate(&mut ctx);
            let mode = CliInvocationMode::detect(ctx);
            assert_eq!(mode, CliInvocationMode::Headless);
            assert!(!mode.allows_startup_provider_prompt(None, true));
        }
    }

    #[test]
    fn server_mode_maps_to_interactive_host_interaction() {
        assert_eq!(
            CliInvocationMode::Server.host_interaction(),
            HostInteraction::Interactive
        );
        assert!(!CliInvocationMode::Server.allows_startup_provider_prompt(None, true));
    }

    #[test]
    fn should_read_piped_stdin_is_false_when_prompt_is_present() {
        let with_prompt = parse_cli_args(&[
            "pony".to_string(),
            "-p".to_string(),
            "hello".to_string(),
        ])
        .unwrap();
        assert!(!CliInvocationMode::should_read_piped_stdin(&with_prompt));

        let without_prompt = parse_cli_args(&["pony".to_string()]).unwrap();
        assert!(CliInvocationMode::should_read_piped_stdin(&without_prompt));
    }

    #[test]
    fn build_cli_execution_policy_preserves_text_compat_and_fail_closed_structured_modes() {
        let text_default = parse_cli_args(&[
            "pony".to_string(),
            "-p".to_string(),
            "hello".to_string(),
        ])
        .unwrap();
        let p_text = build_cli_execution_policy(&text_default, CliInvocationMode::Headless);
        assert_eq!(p_text.interaction, HostInteraction::NonInteractive);
        assert_eq!(p_text.profile, PermissionProfile::WorkspaceWrite);

        let jsonl_default = parse_cli_args(&[
            "pony".to_string(),
            "--output-format".to_string(),
            "jsonl".to_string(),
            "-p".to_string(),
            "review".to_string(),
        ])
        .unwrap();
        let p_jsonl = build_cli_execution_policy(&jsonl_default, CliInvocationMode::Headless);
        assert_eq!(p_jsonl.interaction, HostInteraction::NonInteractive);
        assert_eq!(p_jsonl.profile, PermissionProfile::ReadOnly);

        let explicit_full = parse_cli_args(&[
            "pony".to_string(),
            "--permission-mode".to_string(),
            "full-access".to_string(),
            "-p".to_string(),
            "run".to_string(),
        ])
        .unwrap();
        let p_full = build_cli_execution_policy(&explicit_full, CliInvocationMode::Headless);
        assert_eq!(p_full.interaction, HostInteraction::NonInteractive);
        assert_eq!(p_full.profile, PermissionProfile::FullAccess);
    }
}
