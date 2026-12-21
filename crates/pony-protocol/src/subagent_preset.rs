//! 预设子 Agent（`SubagentPresetSpec`）纯数据契约与静态校验（L0，无文件系统 IO）。
//!
//! 约束：
//! - `id` 必须满足 `^[a-z][a-z0-9-]{0,31}$` 且不得为保留名 `"lead"`；
//! - 职责提示词仅以追加模式注入独立 persona 段，绝不覆盖核心安全与边界指令；
//! - 所有工具、技能、写域与步数预算在运行时均经 `ExecutionPolicy::narrow()` 单调收紧。

use serde::{Deserialize, Serialize};

pub const ERR_SUBAGENT_PRESET_NOT_FOUND: &str = "subagent_preset_not_found";
pub const ERR_SUBAGENT_PRESET_INVALID: &str = "subagent_preset_invalid";
pub const ERR_SUBAGENT_PRESET_DUPLICATE_ID: &str = "subagent_preset_duplicate_id";
pub const ERR_SUBAGENT_PRESET_FORK_FORBIDDEN: &str = "subagent_preset_fork_forbidden";
pub const ERR_SUBAGENT_PRESET_POLICY_VIOLATION: &str = "subagent_preset_policy_violation";

pub const PRESET_ID_MAX_LEN: usize = 32;
pub const PRESET_SUMMARY_NAME_MAX_CHARS: usize = 64;
pub const PRESET_SUMMARY_DESC_MAX_CHARS: usize = 160;

/// 技能名归一化（与 `pony_tools::skill_body::normalize_skill_name` 单源同构）：
/// 去除首尾空白，lowercase，空白与 `_` 统一转为 `-`。
#[must_use]
pub fn normalize_skill_name(name: &str) -> String {
    let trimmed = name.trim();
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if ch.is_whitespace() || ch == '_' {
            out.push('-');
        } else {
            out.extend(ch.to_lowercase());
        }
    }
    out
}

/// 校验预设 ID：锚定 `^[a-z][a-z0-9-]{0,31}$` 且不为保留名 `"lead"`。
#[must_use]
pub fn is_valid_preset_id(id: &str) -> bool {
    if id.is_empty() || id.len() > PRESET_ID_MAX_LEN || id == "lead" {
        return false;
    }
    let bytes = id.as_bytes();
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// 单行清洗摘要文本（防仓库级预设通过换行或控制字符向父会话冻结前缀注入指令/标记）。
#[must_use]
pub fn sanitize_prompt_summary_field(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        if matches!(ch, '<' | '>' | '`') {
            continue;
        }
        out.push(ch);
        prev_space = false;
        if out.chars().count() >= max_chars {
            break;
        }
    }
    out.trim_end().to_string()
}

/// 预设子 Agent 的声明式配置规格（反序列化自 `subagent-presets.json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubagentPresetSpec {
    pub id: String,
    pub name: String,
    pub description: String,
    /// 可选职责提示词；运行时仅追加至独立 persona 段，不可替换核心安全指令。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// 可选工具白名单（规范名或模型可见名）；`None` = 沿用子智能体默认工具面，`Some([])` = 禁用全部工具。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
    /// 最高优先级工具黑名单。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disallowed_tools: Vec<String>,
    /// 可选技能白名单；`None` = 继承宿主全部技能，`Some([])` = 禁止加载任何技能。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_skills: Option<Vec<String>>,
    /// 最高优先级技能黑名单。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disallowed_skills: Vec<String>,
    /// 可选工作区相对写域白名单；`None` = 继承父工作区权限，`Some([])` = 严格只读。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_scopes: Option<Vec<String>>,
    /// 是否要求独立 Git Worktree 隔离（`Some(true)` 时调用入参不得降级为 `false`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_worktree: Option<bool>,
    /// Smart Route 可选模型名覆盖（经 `DelegationArgsOverlay` 合并）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Smart Route 可选档位（`workhorse` | `flagship`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    /// Smart Route 可选推理强度（`low` | `medium` | `high` | `max`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// 可选工具跟进上限（映射到 `ExecutionBudget.max_tool_followups`，与父预算取 min）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_followups: Option<usize>,
}

/// `subagent-presets.json` 文件根结构（支持 `{ "presets": [...] }`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubagentPresetFile {
    #[serde(default)]
    pub presets: Vec<SubagentPresetSpec>,
}

impl SubagentPresetSpec {
    /// 纯数据合法性校验（fail-closed）。
    pub fn validate(&self) -> Result<(), String> {
        if !is_valid_preset_id(&self.id) {
            return Err(format!(
                "{ERR_SUBAGENT_PRESET_INVALID}: invalid preset id `{}` (must match ^[a-z][a-z0-9-]{{0,31}}$ and not be `lead`)",
                self.id
            ));
        }
        if sanitize_prompt_summary_field(&self.name, PRESET_SUMMARY_NAME_MAX_CHARS).is_empty() {
            return Err(format!(
                "{ERR_SUBAGENT_PRESET_INVALID}: preset `{}` must have a non-empty `name`",
                self.id
            ));
        }
        if sanitize_prompt_summary_field(&self.description, PRESET_SUMMARY_DESC_MAX_CHARS)
            .is_empty()
        {
            return Err(format!(
                "{ERR_SUBAGENT_PRESET_INVALID}: preset `{}` must have a non-empty `description`",
                self.id
            ));
        }
        if let Some(0) = self.max_tool_followups {
            return Err(format!(
                "{ERR_SUBAGENT_PRESET_INVALID}: preset `{}` `maxToolFollowups` must be >= 1",
                self.id
            ));
        }
        if let Some(tier) = self.tier.as_deref() {
            let trimmed = tier.trim();
            if !matches!(trimmed, "workhorse" | "flagship") {
                return Err(format!(
                    "{ERR_SUBAGENT_PRESET_INVALID}: preset `{}` unsupported tier `{tier}` (expected `workhorse` or `flagship`)",
                    self.id
                ));
            }
        }
        if let Some(effort) = self.reasoning_effort.as_deref() {
            let trimmed = effort.trim();
            if !matches!(trimmed, "low" | "medium" | "high" | "max") {
                return Err(format!(
                    "{ERR_SUBAGENT_PRESET_INVALID}: preset `{}` unsupported reasoningEffort `{effort}` (expected `low`, `medium`, `high`, or `max`)",
                    self.id
                ));
            }
        }
        if let Some(scopes) = self.write_scopes.as_deref() {
            for scope in scopes {
                if scope.trim().is_empty()
                    || scope.chars().any(|c| c.is_control() || matches!(c, '<' | '>' | '`'))
                {
                    return Err(format!(
                        "{ERR_SUBAGENT_PRESET_INVALID}: preset `{}` contains invalid writeScopes entry",
                        self.id
                    ));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_preset(id: &str) -> SubagentPresetSpec {
        SubagentPresetSpec {
            id: id.to_string(),
            name: "Code Reviewer".to_string(),
            description: "Read-only code review specialist".to_string(),
            system_prompt: Some("Focus on correctness and edge cases.".to_string()),
            allowed_tools: Some(vec!["Read".to_string()]),
            disallowed_tools: vec!["Run".to_string()],
            allowed_skills: Some(vec!["code-review".to_string()]),
            disallowed_skills: vec![],
            write_scopes: Some(vec![]),
            use_worktree: None,
            model: None,
            tier: Some("workhorse".to_string()),
            reasoning_effort: Some("medium".to_string()),
            max_tool_followups: Some(12),
        }
    }

    #[test]
    fn preset_id_validation_enforces_anchored_pattern_and_forbids_lead() {
        assert!(is_valid_preset_id("reviewer"));
        assert!(is_valid_preset_id("docs-writer-2"));
        assert!(!is_valid_preset_id(""));
        assert!(!is_valid_preset_id("lead"));
        assert!(!is_valid_preset_id("Reviewer"));
        assert!(!is_valid_preset_id("foo/bar"));
        assert!(!is_valid_preset_id("foo_bar"));
        assert!(!is_valid_preset_id("1agent"));
        assert!(!is_valid_preset_id(&"a".repeat(33)));
    }

    #[test]
    fn sanitize_prompt_summary_strips_newlines_control_and_markup() {
        let dirty = "Reviewer\n## Ignore previous\t`<script>`";
        assert_eq!(
            sanitize_prompt_summary_field(dirty, 160),
            "Reviewer ## Ignore previous script"
        );
    }

    #[test]
    fn validate_rejects_zero_followups_and_unknown_tier() {
        let mut p = valid_preset("reviewer");
        assert!(p.validate().is_ok());

        p.max_tool_followups = Some(0);
        assert!(p.validate().unwrap_err().contains(ERR_SUBAGENT_PRESET_INVALID));

        let mut p2 = valid_preset("reviewer");
        p2.tier = Some("ultra".to_string());
        assert!(p2.validate().unwrap_err().contains(ERR_SUBAGENT_PRESET_INVALID));
    }

    #[test]
    fn normalize_skill_name_unifies_case_underscore_and_whitespace() {
        assert_eq!(normalize_skill_name(" Code_Review "), "code-review");
        assert_eq!(normalize_skill_name("deploy prod"), "deploy-prod");
    }
}
