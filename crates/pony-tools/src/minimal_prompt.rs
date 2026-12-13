//! 极简模式（`HarnessMode::Minimal`）的系统提示词与精简易变上下文渲染。
//!
//! 设计原则（综合 DeepSeek Harness `minimal`、Pi Agent 与 Microsoft Freehand）：
//! 1. 首句保留 `"You are Pony Agent"` 前缀，兼容 `prompt_layers_are_ordered()` 层序不变量。
//! 2. 零硬编码工作流、零 Team/Plan/Goal/Todo/Skill 目录注入，将解题规划与工具选择权归还给前沿模型。
//! 3. 易变上下文仅输出最小环境事实（`cwd`/`platform`/`shell`/`git`）与可选单行只读状态 Meter。

use pony_protocol::harness_mode::VisionInputSupport;

/// 极简模式稳定系统提示词（纯文本，82 词 / ~115 tokens）。
pub const MINIMAL_BASE_PROMPT: &str = "\
You are Pony Agent, a helpful software engineering assistant.

You operate in a direct tool loop with a minimal set of tools:
- Run: execute shell commands (use it for search like rg/find/ls, git, builds, tests, and scripts).
- Read: read files or line ranges.
- Edit: apply targeted edits to existing files.
- Write: create or overwrite files.

Approach tasks autonomously: inspect before changing, verify your work with real commands/tests, and keep responses concise and concrete. Show exact file paths when discussing code changes.";

/// 视觉模型启用极简模式时的稳定系统提示词（仅追加 `ViewImage` 一行说明）。
pub const MINIMAL_BASE_PROMPT_WITH_VISION: &str = "\
You are Pony Agent, a helpful software engineering assistant.

You operate in a direct tool loop with a minimal set of tools:
- Run: execute shell commands (use it for search like rg/find/ls, git, builds, tests, and scripts).
- Read: read files or line ranges.
- Edit: apply targeted edits to existing files.
- Write: create or overwrite files.
- ViewImage: inspect image files when visual context is needed.

Approach tasks autonomously: inspect before changing, verify your work with real commands/tests, and keep responses concise and concrete. Show exact file paths when discussing code changes.";

/// 按模型视觉能力返回极简模式稳定系统提示词。
pub const fn minimal_base_prompt(vision: VisionInputSupport) -> &'static str {
    match vision {
        VisionInputSupport::Supported => MINIMAL_BASE_PROMPT_WITH_VISION,
        VisionInputSupport::Unsupported => MINIMAL_BASE_PROMPT,
    }
}

/// 极简模式易变上下文渲染输入（仅包含最小环境事实与可选单行状态 Meter）。
#[derive(Clone, Debug, Default)]
pub struct MinimalVolatileContextInput<'a> {
    pub cwd: Option<&'a str>,
    pub platform: Option<&'a str>,
    pub shell: Option<&'a str>,
    pub git_branch: Option<&'a str>,
    pub meter_line: Option<&'a str>,
    pub image_note: Option<&'a str>,
}

/// 渲染极简模式的易变正文段（不含截断提示，由 `VolatileNotes` 按视图追加）。
pub fn build_minimal_volatile_body(input: &MinimalVolatileContextInput<'_>) -> Vec<String> {
    let mut body = Vec::new();
    let mut env_parts = Vec::new();
    if let Some(cwd) = input.cwd.map(str::trim).filter(|s| !s.is_empty()) {
        env_parts.push(format!("cwd={cwd}"));
    }
    if let Some(platform) = input.platform.map(str::trim).filter(|s| !s.is_empty()) {
        env_parts.push(format!("platform={platform}"));
    }
    if let Some(shell) = input.shell.map(str::trim).filter(|s| !s.is_empty()) {
        env_parts.push(format!("shell={shell}"));
    }
    if let Some(branch) = input.git_branch.map(str::trim).filter(|s| !s.is_empty()) {
        env_parts.push(format!("git_branch={branch}"));
    }
    if !env_parts.is_empty() {
        body.push(format!("Environment: {}", env_parts.join(", ")));
    }
    if let Some(image_note) = input.image_note.map(str::trim).filter(|s| !s.is_empty()) {
        body.push(image_note.to_string());
    }
    if let Some(meter) = input.meter_line.map(str::trim).filter(|s| !s.is_empty()) {
        body.push(meter.to_string());
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_prompt_preserves_pony_agent_identity_prefix() {
        assert!(
            minimal_base_prompt(VisionInputSupport::Unsupported).starts_with("You are Pony Agent")
        );
        assert!(
            minimal_base_prompt(VisionInputSupport::Supported).starts_with("You are Pony Agent")
        );
        assert!(!minimal_base_prompt(VisionInputSupport::Unsupported).contains("ViewImage"));
        assert!(minimal_base_prompt(VisionInputSupport::Supported).contains("ViewImage"));
    }

    #[test]
    fn minimal_volatile_body_is_compact_and_ordered() {
        let body = build_minimal_volatile_body(&MinimalVolatileContextInput {
            cwd: Some("/work/repo"),
            platform: Some("linux"),
            shell: Some("bash"),
            git_branch: Some("main"),
            meter_line: Some("[meter] turn 2 | context 1200/128000 tokens"),
            image_note: None,
        });
        assert_eq!(body.len(), 2);
        assert_eq!(
            body[0],
            "Environment: cwd=/work/repo, platform=linux, shell=bash, git_branch=main"
        );
        assert_eq!(body[1], "[meter] turn 2 | context 1200/128000 tokens");
    }
}
