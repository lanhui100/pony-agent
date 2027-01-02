//! Wave 2 M3：独立 `GitReadExtensionsModule`（仅通过 `ToolBinding::RecipeExtension` 挂载）。
//!
//! 仅在 `headless_readonly` / `readonly_auditor` 配方挂载，为无头只读审查/审计提供安全、无 shell
//! 的只读 Git 扩展能力（`GitLog`、`GitShow`、`GitStatus`、`GitRevParse`、`GitMergeBase`）。
//!
//! 安全不变量（§3.2）：
//! 1. **无 shell 直调**：直接使用 `Command::new("git").args(...)`，不经过 `sh -c`；
//! 2. **禁止危险全局/子命令标志**：拦截 `--output`、`--ext-diff`、`-c`、`--config`、
//!    `--exec-path`、`--git-dir`、`--work-tree`、`--upload-pack`、`--receive-pack`（含 `=value` 与 `-cfoo` 形态）；
//! 3. **禁止 `-` 前缀 ref 注入**：所有 ref/rev 参数拒绝以 `-` 开头；
//! 4. **路径隔离**：所有路径参数拒绝 `..` 穿越与 `-` 前缀，并统一在 `--` 之后传递；
//! 5. **环境净化**：清理 `GIT_EXTERNAL_DIFF`、`GIT_PAGER`、`GIT_CONFIG_PARAMETERS`、`GIT_CONFIG_COUNT`，
//!    并置 `GIT_TERMINAL_PROMPT=0`、`GIT_PAGER=cat`；
//! 6. **Dynamic 身份契约**：`source = ToolDescriptorSource::Dynamic`、`descriptor_id = "dynamic:git_read:<subcmd>"`、
//!    `handler_provenance.source_id = "recipe-extension:git-read"`（严禁冒充 `builtin-tools`）。

use std::collections::BTreeSet;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pony_protocol::tool_contract::{
    ToolDescriptor, ToolDescriptorSource, ToolDisplayMetadata, ToolExecutionPolicy, ToolExposure,
    ToolHandlerProvenance, ToolIdentity, ToolKind, ToolPermissionDeclaration, ToolPermissionScope,
};
use serde_json::{json, Value};

use crate::tool_runtime::{PrimitiveToolHandler, PrimitiveToolHandlerRequest};

use super::{AssemblyContext, CapabilityCategory, CapabilityModule, ToolBinding};

/// 扩展来源标识（显式非 `builtin-tools`）。
pub const GIT_READ_EXT_SOURCE_ID: &str = "recipe-extension:git-read";
/// 输出截断上限（64 KiB），防止大 diff / log 撑爆上下文与进程内存。
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// stderr 截断上限（8 KiB）。
const MAX_STDERR_BYTES: usize = 8 * 1024;
/// 只读 git 子进程硬超时（与 descriptor `default_timeout_ms` 对齐）。
const GIT_READ_TIMEOUT: Duration = Duration::from_secs(15);

/// 被禁止出现在任何参数中的危险 git 标志（防写盘、外部 diff 执行、配置覆写、跨仓库逃逸）。
const FORBIDDEN_FLAGS: &[&str] = &[
    "--output",
    "--ext-diff",
    "-c",
    "--config",
    "--exec-path",
    "--git-dir",
    "--work-tree",
    "--upload-pack",
    "--receive-pack",
    "--textconv",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GitReadSubcommand {
    Log,
    Show,
    Status,
    RevParse,
    MergeBase,
}

impl GitReadSubcommand {
    const fn descriptor_id(self) -> &'static str {
        match self {
            Self::Log => "dynamic:git_read:log",
            Self::Show => "dynamic:git_read:show",
            Self::Status => "dynamic:git_read:status",
            Self::RevParse => "dynamic:git_read:rev_parse",
            Self::MergeBase => "dynamic:git_read:merge_base",
        }
    }

    const fn model_name(self) -> &'static str {
        match self {
            Self::Log => "GitLog",
            Self::Show => "GitShow",
            Self::Status => "GitStatus",
            Self::RevParse => "GitRevParse",
            Self::MergeBase => "GitMergeBase",
        }
    }

    const fn primitive_name(self) -> &'static str {
        match self {
            Self::Log => "git_read_log",
            Self::Show => "git_read_show",
            Self::Status => "git_read_status",
            Self::RevParse => "git_read_rev_parse",
            Self::MergeBase => "git_read_merge_base",
        }
    }

    const fn display_name_zh(self) -> &'static str {
        match self {
            Self::Log => "Git 日志（只读）",
            Self::Show => "Git 对象查看（只读）",
            Self::Status => "Git 状态（只读）",
            Self::RevParse => "Git 引用解析（只读）",
            Self::MergeBase => "Git 共同祖先（只读）",
        }
    }

    const fn description(self) -> &'static str {
        match self {
            Self::Log => "Inspect read-only git commit history in the current repository.",
            Self::Show => "Inspect a specific git commit or file revision in read-only mode.",
            Self::Status => "Inspect read-only git working tree status (--porcelain=v1).",
            Self::RevParse => "Resolve a git revision/ref to its canonical object SHA.",
            Self::MergeBase => "Compute the best common ancestor commit between two git refs.",
        }
    }

    fn input_schema(self) -> Value {
        let description_prop = json!({
            "type": "string",
            "description": "Optional brief description of this read-only git inspection for display."
        });
        match self {
            Self::Log => json!({
                "type": "object",
                "properties": {
                    "description": description_prop,
                    "rev": { "type": "string", "description": "Optional revision or range (e.g. HEAD or main..HEAD). Must not start with '-'." },
                    "max_count": { "type": "integer", "minimum": 1, "maximum": 200, "description": "Maximum number of commits to return (default 20, max 200)." },
                    "path": { "type": "string", "description": "Optional repository-relative path filter." }
                },
                "additionalProperties": false
            }),
            Self::Show => json!({
                "type": "object",
                "properties": {
                    "description": description_prop,
                    "rev": { "type": "string", "description": "Revision or object spec (e.g. HEAD or HEAD:path/to/file). Must not start with '-'." },
                    "stat_only": { "type": "boolean", "description": "If true, show commit summary and diffstat only." },
                    "path": { "type": "string", "description": "Optional repository-relative path filter." }
                },
                "required": ["rev"],
                "additionalProperties": false
            }),
            Self::Status => json!({
                "type": "object",
                "properties": {
                    "description": description_prop,
                    "path": { "type": "string", "description": "Optional repository-relative path filter." }
                },
                "additionalProperties": false
            }),
            Self::RevParse => json!({
                "type": "object",
                "properties": {
                    "description": description_prop,
                    "rev": { "type": "string", "description": "Git revision/ref to resolve (e.g. HEAD, main). Must not start with '-'." }
                },
                "required": ["rev"],
                "additionalProperties": false
            }),
            Self::MergeBase => json!({
                "type": "object",
                "properties": {
                    "description": description_prop,
                    "base": { "type": "string", "description": "First git ref (must not start with '-')." },
                    "head": { "type": "string", "description": "Second git ref (must not start with '-')." }
                },
                "required": ["base", "head"],
                "additionalProperties": false
            }),
        }
    }

    fn descriptor(self) -> ToolDescriptor {
        let mut scopes = BTreeSet::new();
        scopes.insert(ToolPermissionScope::WorkspaceRead);
        ToolDescriptor {
            identity: ToolIdentity {
                descriptor_id: self.descriptor_id().to_string(),
                model_name: self.model_name().to_string(),
                canonical_name: self.primitive_name().to_string(),
                primitive_name: self.primitive_name().to_string(),
                source: ToolDescriptorSource::Dynamic,
            },
            aliases: vec![self.model_name().to_string(), self.primitive_name().to_string()],
            description: self.description().to_string(),
            input_schema: self.input_schema(),
            kind: ToolKind::Read,
            exposure: ToolExposure::ModelVisible,
            permission_declaration: ToolPermissionDeclaration {
                scopes,
                requires_approval: false,
                host_mediated: false,
                approval_mode: None,
            },
            execution_policy: ToolExecutionPolicy {
                concurrent_safe: true,
                cancellable: true,
                default_timeout_ms: 15_000,
                result_budget_bytes: MAX_OUTPUT_BYTES,
            },
            display_metadata: ToolDisplayMetadata {
                display_name_zh: Some(self.display_name_zh().to_string()),
            },
            handler_provenance: ToolHandlerProvenance {
                handler_kind: "recipe_extension".to_string(),
                source_id: GIT_READ_EXT_SOURCE_ID.to_string(),
            },
            source_revision: "git-read-ext-v1".to_string(),
            composed_descriptor_ids: Vec::new(),
        }
    }
}

/// 校验单个 token 不得包含被禁止的 git 危险标志。
pub fn validate_no_forbidden_git_flag(token: &str) -> Result<(), String> {
    let trimmed = token.trim();
    for flag in FORBIDDEN_FLAGS {
        if trimmed == *flag
            || trimmed.starts_with(&format!("{flag}="))
            || (*flag == "-c" && trimmed.starts_with("-c") && trimmed.len() > 2)
        {
            return Err(format!("forbidden git flag `{trimmed}` is not allowed"));
        }
    }
    Ok(())
}

/// 校验 ref/revision 参数：非空、不得以 `-` 开头、不得含 NUL 或危险标志。
pub fn validate_git_ref(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("git ref cannot be empty".to_string());
    }
    if trimmed.contains('\0') {
        return Err("git ref cannot contain NUL byte".to_string());
    }
    validate_no_forbidden_git_flag(trimmed)?;
    if trimmed.starts_with('-') {
        return Err(format!(
            "git ref `{trimmed}` must not start with `-` (option injection blocked)"
        ));
    }
    Ok(trimmed.to_string())
}

/// 校验仓库内相对路径过滤参数：不得以 `-` 开头、不得含 `..` 父目录穿越或绝对路径。
pub fn validate_git_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("git path cannot be empty".to_string());
    }
    if trimmed.contains('\0') {
        return Err("git path cannot contain NUL byte".to_string());
    }
    validate_no_forbidden_git_flag(trimmed)?;
    if trimmed.starts_with('-') {
        return Err(format!(
            "git path `{trimmed}` must not start with `-` (option injection blocked)"
        ));
    }
    if trimmed.starts_with(':') {
        return Err(format!(
            "git path `{trimmed}` must not use git pathspec magic (`:` prefix blocked)"
        ));
    }
    let path = std::path::Path::new(trimmed);
    if path.is_absolute() {
        return Err(format!("git path `{trimmed}` must be repository-relative"));
    }
    for comp in path.components() {
        if matches!(comp, std::path::Component::ParentDir) {
            return Err(format!(
                "git path `{trimmed}` must not contain parent directory traversal (`..`)"
            ));
        }
    }
    Ok(trimmed.to_string())
}

/// 为指定只读子命令构造经严格校验的参数列表（纯函数，便于安全单测）。
fn build_safe_git_args(subcommand: GitReadSubcommand, args: &Value) -> Result<Vec<String>, String> {
    // 禁止任何非展示用的顶层字符串参数夹带危险标志；`description` 仅用于 UI/日志展示，绝不进入 git argv。
    if let Some(obj) = args.as_object() {
        for (key, value) in obj {
            if key == "description" {
                continue;
            }
            if let Some(s) = value.as_str() {
                validate_no_forbidden_git_flag(s)?;
            }
        }
    }

    let mut cmd_args = vec![
        "--no-pager".to_string(),
        "-c".to_string(),
        "core.fsmonitor=false".to_string(),
        "-c".to_string(),
        "core.pager=cat".to_string(),
        "-c".to_string(),
        "diff.external=".to_string(),
        "-c".to_string(),
        "protocol.ext.allow=never".to_string(),
    ];
    match subcommand {
        GitReadSubcommand::Log => {
            let max_count = args
                .get("max_count")
                .and_then(Value::as_u64)
                .unwrap_or(20)
                .clamp(1, 200);
            cmd_args.push("log".to_string());
            cmd_args.push("--no-ext-diff".to_string());
            cmd_args.push("--no-show-signature".to_string());
            cmd_args.push("--no-textconv".to_string());
            cmd_args.push(format!("--max-count={max_count}"));
            cmd_args.push("--oneline".to_string());
            if let Some(rev) = args.get("rev").and_then(Value::as_str) {
                cmd_args.push(validate_git_ref(rev)?);
            }
            if let Some(path) = args.get("path").and_then(Value::as_str) {
                cmd_args.push("--".to_string());
                cmd_args.push(validate_git_path(path)?);
            }
        }
        GitReadSubcommand::Show => {
            let rev = args
                .get("rev")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing required argument `rev`".to_string())?;
            let stat_only = args
                .get("stat_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            cmd_args.push("show".to_string());
            cmd_args.push("--no-ext-diff".to_string());
            cmd_args.push("--no-show-signature".to_string());
            cmd_args.push("--no-textconv".to_string());
            if stat_only {
                cmd_args.push("--stat".to_string());
            }
            cmd_args.push(validate_git_ref(rev)?);
            if let Some(path) = args.get("path").and_then(Value::as_str) {
                cmd_args.push("--".to_string());
                cmd_args.push(validate_git_path(path)?);
            }
        }
        GitReadSubcommand::Status => {
            cmd_args.push("status".to_string());
            cmd_args.push("--porcelain=v1".to_string());
            cmd_args.push("--untracked-files=normal".to_string());
            if let Some(path) = args.get("path").and_then(Value::as_str) {
                cmd_args.push("--".to_string());
                cmd_args.push(validate_git_path(path)?);
            }
        }
        GitReadSubcommand::RevParse => {
            let rev = args
                .get("rev")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing required argument `rev`".to_string())?;
            cmd_args.push("rev-parse".to_string());
            cmd_args.push("--verify".to_string());
            cmd_args.push(validate_git_ref(rev)?);
        }
        GitReadSubcommand::MergeBase => {
            let base = args
                .get("base")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing required argument `base`".to_string())?;
            let head = args
                .get("head")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing required argument `head`".to_string())?;
            cmd_args.push("merge-base".to_string());
            cmd_args.push(validate_git_ref(base)?);
            cmd_args.push(validate_git_ref(head)?);
        }
    }
    Ok(cmd_args)
}

struct GitReadExtensionHandler {
    subcommand: GitReadSubcommand,
}

impl PrimitiveToolHandler for GitReadExtensionHandler {
    fn execute(&self, request: &PrimitiveToolHandlerRequest) -> Result<Value, String> {
        let argv = build_safe_git_args(self.subcommand, &request.arguments)?;
        let cwd = request
            .workspace_root
            .as_deref()
            .map(PathBuf::from)
            .or_else(crate::workspace::compute_default_workspace_root)
            .unwrap_or_else(|| PathBuf::from("."));

        let mut cmd = Command::new("git");
        #[cfg(windows)]
        crate::process::hide_console_window(&mut cmd);
        cmd.args(&argv)
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_PAGER", "cat")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        for var in [
            "GIT_EXTERNAL_DIFF",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_COUNT",
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_EXEC_PATH",
            "GIT_CONFIG",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_SYSTEM",
            "GIT_ASKPASS",
            "SSH_ASKPASS",
            "PAGER",
        ] {
            cmd.env_remove(var);
        }
        let null_device = if cfg!(windows) { "NUL" } else { "/dev/null" };
        cmd.env("GIT_CONFIG_GLOBAL", null_device)
            .env("GIT_CONFIG_SYSTEM", null_device)
            .env("GIT_OPTIONAL_LOCKS", "0");
        if let Some(parent) = cwd.parent() {
            cmd.env("GIT_CEILING_DIRECTORIES", parent);
        }

        let mut child = cmd
            .spawn()
            .map_err(|err| format!("git_exec_failed: failed to spawn git: {err}"))?;

        let child_stdout = child.stdout.take();
        let child_stderr = child.stderr.take();

        let stdout_handle = std::thread::spawn(move || -> (Vec<u8>, bool) {
            let Some(mut reader) = child_stdout else {
                return (Vec::new(), false);
            };
            let mut buf = Vec::new();
            let limit = u64::try_from(MAX_OUTPUT_BYTES + 1).unwrap_or(u64::MAX);
            let _ = reader.by_ref().take(limit).read_to_end(&mut buf);
            let truncated = buf.len() > MAX_OUTPUT_BYTES;
            if truncated {
                buf.truncate(MAX_OUTPUT_BYTES);
                let _ = std::io::copy(&mut reader, &mut std::io::sink());
            }
            (buf, truncated)
        });
        let stderr_handle = std::thread::spawn(move || -> Vec<u8> {
            let Some(mut reader) = child_stderr else {
                return Vec::new();
            };
            let mut buf = Vec::new();
            let limit = u64::try_from(MAX_STDERR_BYTES + 1).unwrap_or(u64::MAX);
            let _ = reader.by_ref().take(limit).read_to_end(&mut buf);
            if buf.len() > MAX_STDERR_BYTES {
                buf.truncate(MAX_STDERR_BYTES);
                let _ = std::io::copy(&mut reader, &mut std::io::sink());
            }
            buf
        });

        let deadline = Instant::now() + GIT_READ_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = stdout_handle.join();
                        let _ = stderr_handle.join();
                        return Err(format!(
                            "git_read_timeout: git `{}` exceeded {}s timeout",
                            self.subcommand.primitive_name(),
                            GIT_READ_TIMEOUT.as_secs()
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("git_exec_failed: failed waiting on git: {err}"));
                }
            }
        };

        let (stdout_bytes, mut truncated) = stdout_handle.join().unwrap_or_default();
        let stderr_bytes = stderr_handle.join().unwrap_or_default();
        let mut stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
        let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
        if stdout.len() > MAX_OUTPUT_BYTES {
            let mut cut = MAX_OUTPUT_BYTES;
            while cut > 0 && !stdout.is_char_boundary(cut) {
                cut -= 1;
            }
            stdout.truncate(cut);
            truncated = true;
        }

        if !status.success() && !truncated {
            return Err(format!(
                "git_read_error: git exited with {}: {}",
                status.code().unwrap_or(-1),
                stderr.trim()
            ));
        }

        Ok(json!({
            "subcommand": self.subcommand.primitive_name(),
            "output": stdout,
            "truncated": truncated,
        }))
    }
}

/// 独立只读 Git 扩展能力模块（仅通过 `RecipeExtension` 挂载，不进入 47 项内建冻结表）。
#[derive(Debug)]
pub struct GitReadExtensionsModule;

impl CapabilityModule for GitReadExtensionsModule {
    fn id(&self) -> &'static str {
        "git_read_extensions"
    }

    fn category(&self) -> CapabilityCategory {
        CapabilityCategory::ReadOnly
    }

    fn register(&self, ctx: &mut AssemblyContext<'_>) {
        for subcommand in [
            GitReadSubcommand::Log,
            GitReadSubcommand::Show,
            GitReadSubcommand::Status,
            GitReadSubcommand::RevParse,
            GitReadSubcommand::MergeBase,
        ] {
            ctx.assembler.register(ToolBinding::RecipeExtension {
                descriptor: Box::new(subcommand.descriptor()),
                handler: Arc::new(GitReadExtensionHandler { subcommand }),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_read_extensions_blocks_flag_and_option_injection() {
        assert!(build_safe_git_args(
            GitReadSubcommand::Show,
            &json!({"rev": "--output=/tmp/pwned"})
        )
        .is_err());
        assert!(build_safe_git_args(
            GitReadSubcommand::Log,
            &json!({"rev": "--ext-diff"})
        )
        .is_err());
        assert!(build_safe_git_args(
            GitReadSubcommand::Log,
            &json!({"rev": "-ccore.pager=sh"})
        )
        .is_err());
        assert!(build_safe_git_args(
            GitReadSubcommand::RevParse,
            &json!({"rev": "--git-dir=/etc"})
        )
        .is_err());
        assert!(build_safe_git_args(
            GitReadSubcommand::MergeBase,
            &json!({"base": "HEAD", "head": "-n"})
        )
        .is_err());
        assert!(build_safe_git_args(
            GitReadSubcommand::Status,
            &json!({"path": "../outside"})
        )
        .is_err());
        assert!(build_safe_git_args(
            GitReadSubcommand::Status,
            &json!({"path": "-uall"})
        )
        .is_err());
    }

    #[test]
    fn git_read_extensions_inserts_double_dash_before_paths() {
        let args = build_safe_git_args(
            GitReadSubcommand::Show,
            &json!({"rev": "HEAD", "path": "crates/pony-tools/src/lib.rs"}),
        )
        .unwrap();
        let dd_idx = args.iter().position(|a| a == "--").expect("must contain --");
        assert_eq!(args[dd_idx + 1], "crates/pony-tools/src/lib.rs");
    }

    #[test]
    fn git_read_extensions_accepts_optional_description_without_passing_to_git() {
        let cases = [
            (
                GitReadSubcommand::Log,
                json!({"description": "查看提交历史（含 --config / -c 文案不得误拦）", "rev": "HEAD"}),
            ),
            (
                GitReadSubcommand::Show,
                json!({"description": "查看变更文件内容", "rev": "HEAD", "stat_only": true}),
            ),
            (
                GitReadSubcommand::Status,
                json!({"description": "查看工作区状态"}),
            ),
            (
                GitReadSubcommand::RevParse,
                json!({"description": "解析 HEAD", "rev": "HEAD"}),
            ),
            (
                GitReadSubcommand::MergeBase,
                json!({"description": "计算共同祖先", "base": "HEAD", "head": "HEAD"}),
            ),
        ];

        for (subcommand, payload) in cases {
            let schema = subcommand.input_schema();
            assert_eq!(schema["additionalProperties"], json!(false));
            assert!(
                schema["properties"]["description"].is_object(),
                "{:?} schema must declare optional `description`",
                subcommand
            );
            if let Some(required) = schema.get("required").and_then(Value::as_array) {
                assert!(
                    !required.iter().any(|v| v == "description"),
                    "{:?} must keep `description` optional",
                    subcommand
                );
            }

            let argv = build_safe_git_args(subcommand, &payload)
                .unwrap_or_else(|e| panic!("{:?} failed with description: {e}", subcommand));
            let desc = payload["description"].as_str().unwrap();
            assert!(
                !argv.iter().any(|arg| arg.contains(desc)),
                "description must never be forwarded into git argv: {argv:?}"
            );
        }
    }
}
