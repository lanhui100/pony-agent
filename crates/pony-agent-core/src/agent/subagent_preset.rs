//! 预设子智能体（Subagent Presets）加载、单调收紧合并、Lead 摘要与子侧提示词过滤。
//!
//! 集中承载 Phase 2 全部预设逻辑，避免向高水位文件（`context.rs` / `orchestration.rs` /
//! `subagent_runtime.rs`）引入体量膨胀或锁扩散。

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use pony_protocol::execution_policy::{ExecutionPolicy, ToolSpecPattern};
use pony_protocol::subagent_preset::{
    is_valid_preset_id, sanitize_prompt_summary_field, SubagentPresetFile, SubagentPresetSpec,
    ERR_SUBAGENT_PRESET_DUPLICATE_ID, ERR_SUBAGENT_PRESET_FORK_FORBIDDEN,
    ERR_SUBAGENT_PRESET_INVALID, ERR_SUBAGENT_PRESET_NOT_FOUND,
    ERR_SUBAGENT_PRESET_POLICY_VIOLATION,
};

/// 仓库级预设配置文件相对路径。
pub const REPO_PRESETS_REL_PATH: &str = ".pony/subagent-presets.json";
/// 全局预设配置文件名（位于 `$CONFIG_DIR/pony-agent/` 下）。
pub const GLOBAL_PRESETS_FILE_NAME: &str = "subagent-presets.json";

/// 默认全局预设配置文件路径（`~/.config/pony-agent/subagent-presets.json` 等平台等价路径）。
#[must_use]
pub fn default_global_presets_path() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("pony-agent").join(GLOBAL_PRESETS_FILE_NAME))
}

/// 仓库级预设配置文件路径（`<workspace>/.pony/subagent-presets.json`）。
#[must_use]
pub fn repo_presets_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(REPO_PRESETS_REL_PATH)
}

fn load_single_preset_file(
    path: &Path,
    source_label: &str,
) -> Result<Vec<SubagentPresetSpec>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = std::fs::read_to_string(path).map_err(|err| {
        format!(
            "{ERR_SUBAGENT_PRESET_INVALID}: 读取{source_label}预设文件 `{}` 失败：{err}",
            path.display()
        )
    })?;
    let parsed: SubagentPresetFile = serde_json::from_str(&raw).map_err(|err| {
        format!(
            "{ERR_SUBAGENT_PRESET_INVALID}: 解析{source_label}预设文件 `{}` 失败：{err}",
            path.display()
        )
    })?;
    for spec in &parsed.presets {
        spec.validate().map_err(|err| {
            format!(
                "{ERR_SUBAGENT_PRESET_INVALID}: {source_label}预设文件 `{}` 校验失败：{err}",
                path.display()
            )
        })?;
    }
    Ok(parsed.presets)
}

/// 从全局路径与仓库路径加载并合并预设（strict fail-closed）。
///
/// 契约：
/// - 任一存在的文件 JSON 非法或字段校验失败 → 立即返回 `Err(subagent_preset_invalid: ...)`；
/// - 文件内或全局与仓库之间出现同名 `id` → 立即返回 `Err(subagent_preset_duplicate_id: ...)`，
///   严禁仓库配置静默覆盖或劫持全局预设；
/// - 结果按 `id` 字典序稳定排列，保障提示词摘要的字节级确定性。
pub fn load_presets_from_paths(
    global_path: Option<&Path>,
    repo_path: Option<&Path>,
) -> Result<Vec<SubagentPresetSpec>, String> {
    let mut by_id: BTreeMap<String, SubagentPresetSpec> = BTreeMap::new();
    let sources: [(&str, Option<&Path>); 2] = [("全局", global_path), ("仓库", repo_path)];
    for (label, path_opt) in sources {
        let Some(path) = path_opt else {
            continue;
        };
        let specs = load_single_preset_file(path, label)?;
        for spec in specs {
            if by_id.contains_key(&spec.id) {
                return Err(format!(
                    "{ERR_SUBAGENT_PRESET_DUPLICATE_ID}: 检测到重复的预设 ID `{}`（来源：{label}配置 `{}`），拒绝静默覆盖",
                    spec.id,
                    path.display()
                ));
            }
            by_id.insert(spec.id.clone(), spec);
        }
    }
    Ok(by_id.into_values().collect())
}

/// 加载当前工作区可见的全部预设（全局 + 仓库）。
pub fn load_presets_for_workspace(
    workspace_root: Option<&Path>,
) -> Result<Vec<SubagentPresetSpec>, String> {
    let global = default_global_presets_path();
    let repo = workspace_root.map(repo_presets_path);
    load_presets_from_paths(global.as_deref(), repo.as_deref())
}

/// 按 ID 查找预设（fail-closed：非法 ID、配置损坏、重复 ID 或未命中均返回结构化 `Err`）。
pub fn resolve_preset(
    workspace_root: Option<&Path>,
    preset_id: &str,
) -> Result<SubagentPresetSpec, String> {
    let id = preset_id.trim();
    if !is_valid_preset_id(id) {
        return Err(format!("{ERR_SUBAGENT_PRESET_NOT_FOUND}: 非法预设 ID `{id}`"));
    }
    let presets = load_presets_for_workspace(workspace_root)?;
    presets
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| format!("{ERR_SUBAGENT_PRESET_NOT_FOUND}: 未找到预设 `{id}`"))
}

/// 单次 `subagent` / `spawn_teammate` 调用传入的可选覆盖参数。
#[derive(Debug, Clone, Default)]
pub struct PresetCallOverlay {
    pub write_scopes: Option<Vec<String>>,
    pub use_worktree: Option<bool>,
    pub allowed_tools: Option<Vec<String>>,
    pub model: Option<String>,
    pub tier: Option<String>,
    pub reasoning_effort: Option<String>,
    pub max_tool_followups: Option<usize>,
}

/// 预设与调用参数单调收紧合并后的有效参数视图。
#[derive(Debug, Clone)]
pub struct MergedPresetOverlay {
    pub write_scopes: Option<Vec<String>>,
    pub use_worktree: bool,
    pub allowed_tools: Option<Vec<String>>,
    pub denied_tools: Vec<String>,
    pub model: Option<String>,
    pub tier: Option<String>,
    pub reasoning_effort: Option<String>,
    pub max_tool_followups: Option<usize>,
}

/// 工具名归一化（供 `denied_tools` 去重）。
fn canonical_tool_key(raw: &str) -> String {
    let trimmed = raw.trim();
    crate::agent::tools::canonical_tool_name(trimmed)
        .map_or_else(|| trimmed.to_ascii_lowercase(), str::to_string)
}

/// 复用 `ExecutionPolicy::narrow` 的 `ToolSpecPattern` 收紧语义计算工具白名单交集，
/// 确保产品别名（如 `Read`）绝不会被放宽覆盖底层原语。
fn narrow_allowed_tools_via_policy(
    preset_tools: &[String],
    call_tools: &[String],
) -> Vec<String> {
    let mut p_policy = ExecutionPolicy::interactive_default();
    p_policy.allowed_tools = Some(
        preset_tools
            .iter()
            .map(ToolSpecPattern::tool_name)
            .collect(),
    );
    let mut c_policy = ExecutionPolicy::interactive_default();
    c_policy.allowed_tools = Some(
        call_tools
            .iter()
            .map(ToolSpecPattern::tool_name)
            .collect(),
    );
    p_policy
        .narrow(&c_policy)
        .allowed_tools
        .unwrap_or_default()
        .into_iter()
        .map(|pat| pat.as_str().to_string())
        .collect()
}

/// 将预设边界与单次调用覆盖参数做**严格单调收紧**合并：
/// - `write_scopes`：交集（不相交退化为 `Some([])` 严格只读）；
/// - `use_worktree`：预设为 `true` 时不可被调用方 `false` 降级；
/// - `allowed_tools`：两者均存在时委托 `ExecutionPolicy::narrow` 求交（不相交退化为 `Some([])`）；
/// - `disallowed_tools`：与默认子智能体禁表取并集；
/// - `max_tool_followups`：两者均存在时取较小值；
/// - `model` / `tier` / `reasoning_effort`：调用方显式指定优先，否则回落预设默认值。
pub fn merge_preset_with_call(
    preset: Option<&SubagentPresetSpec>,
    default_denied_tools: Vec<String>,
    call: PresetCallOverlay,
) -> Result<MergedPresetOverlay, String> {
    let Some(preset) = preset else {
        if let Some(scopes) = &call.write_scopes {
            for raw in scopes {
                if pony_tools::write_scope_match::normalize_write_scope(raw)?.is_none() {
                    return Err(format!("invalid write scope `{raw}`: must be a valid workspace-relative path"));
                }
            }
        }
        return Ok(MergedPresetOverlay {
            write_scopes: call.write_scopes,
            use_worktree: call.use_worktree.unwrap_or(false),
            allowed_tools: call.allowed_tools,
            denied_tools: default_denied_tools,
            model: call.model,
            tier: call.tier,
            reasoning_effort: call.reasoning_effort,
            max_tool_followups: call.max_tool_followups,
        });
    };

    let write_scopes = pony_tools::write_scope_match::intersect_write_scopes(
        preset.write_scopes.as_deref(),
        call.write_scopes.as_deref(),
    )?;

    let use_worktree = preset.use_worktree.unwrap_or(false) || call.use_worktree.unwrap_or(false);

    let allowed_tools = match (&preset.allowed_tools, call.allowed_tools) {
        (Some(p_tools), Some(c_tools)) => Some(narrow_allowed_tools_via_policy(p_tools, &c_tools)),
        (Some(p_tools), None) => Some(p_tools.clone()),
        (None, Some(c_tools)) => Some(c_tools),
        (None, None) => None,
    };

    let mut denied_tools = default_denied_tools;
    let mut denied_seen: HashSet<String> =
        denied_tools.iter().map(|t| canonical_tool_key(t)).collect();
    for tool in &preset.disallowed_tools {
        let key = canonical_tool_key(tool);
        if denied_seen.insert(key) {
            denied_tools.push(tool.clone());
        }
    }

    let max_tool_followups = match (preset.max_tool_followups, call.max_tool_followups) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    Ok(MergedPresetOverlay {
        write_scopes,
        use_worktree,
        allowed_tools,
        denied_tools,
        model: call.model.or_else(|| preset.model.clone()),
        tier: call.tier.or_else(|| preset.tier.clone()),
        reasoning_effort: call.reasoning_effort.or_else(|| preset.reasoning_effort.clone()),
        max_tool_followups,
    })
}

/// 子智能体/队友上下文调用模式（消除不可能状态并避免布尔标志参数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentCallMode<'a> {
    Fresh,
    Fork,
    Resume { bound_preset_id: Option<&'a str> },
}

/// 校验并解析 `subagent` / `spawn_teammate` 调用的有效预设（含 `fork` 互斥与 `resume` 绑定一致性校验）。
pub fn resolve_subagent_call_preset(
    workspace_root: Option<&Path>,
    requested_preset: Option<&str>,
    mode: SubagentCallMode<'_>,
) -> Result<Option<SubagentPresetSpec>, String> {
    let req_id = requested_preset.map(str::trim).filter(|s| !s.is_empty());
    match mode {
        SubagentCallMode::Fork => {
            if req_id.is_some() {
                return Err(format!(
                    "{ERR_SUBAGENT_PRESET_FORK_FORBIDDEN}: `preset` 与 `fork_from`/`fork_context`/`context=fork` 互斥（预设会改变子智能体职责与工具/技能边界，无法复用父会话前缀缓存）"
                ));
            }
            Ok(None)
        }
        SubagentCallMode::Resume { bound_preset_id } => match (bound_preset_id, req_id) {
            (Some(bound), Some(req)) if bound != req => Err(format!(
                "{ERR_SUBAGENT_PRESET_POLICY_VIOLATION}: 目标子会话已绑定预设 `{bound}`，拒绝以不同预设 `{req}` 续跑"
            )),
            (Some(bound), _) => resolve_preset(workspace_root, bound).map(Some),
            (None, Some(req)) => Err(format!(
                "{ERR_SUBAGENT_PRESET_POLICY_VIOLATION}: 目标子会话创建时未绑定预设，拒绝续跑时临时附加预设 `{req}`"
            )),
            (None, None) => Ok(None),
        },
        SubagentCallMode::Fresh => match req_id {
            Some(id) => resolve_preset(workspace_root, id).map(Some),
            None => Ok(None),
        },
    }
}

/// 将预设的 `system_prompt` 包装为独立的追加式角色块（永不替换基座安全规则）。
#[must_use]
pub fn format_preset_persona_prompt(preset: &SubagentPresetSpec) -> Option<String> {
    let body = preset.system_prompt.as_deref()?.trim();
    if body.is_empty() {
        return None;
    }
    let safe_name = sanitize_prompt_summary_field(&preset.name, 64);
    Some(format!(
        "=== SUBAGENT PRESET PERSONA ===\nPreset: {} ({})\n\n{}",
        preset.id, safe_name, body
    ))
}

/// 渲染 Lead 可见的预设摘要清单（所有自由文本含 `write_scopes` 均经消毒，防提示词注入）。
#[must_use]
pub fn render_lead_presets_summary_from_specs(presets: &[SubagentPresetSpec]) -> Option<String> {
    if presets.is_empty() {
        return None;
    }
    let mut lines = vec![
        "=== AVAILABLE SUBAGENT PRESETS ===".to_string(),
        "Pass `preset: \"<id>\"` to `subagent` or `spawn_teammate` to run a pre-configured specialist:"
            .to_string(),
    ];
    for preset in presets {
        let name = sanitize_prompt_summary_field(&preset.name, 64);
        let desc = sanitize_prompt_summary_field(&preset.description, 160);
        let scope_hint = match preset.write_scopes.as_deref() {
            Some([]) => "read-only".to_string(),
            Some(scopes) => {
                let safe_scopes: Vec<String> = scopes
                    .iter()
                    .map(|s| sanitize_prompt_summary_field(s, 64))
                    .filter(|s| !s.is_empty())
                    .collect();
                if safe_scopes.is_empty() {
                    "read-only".to_string()
                } else {
                    format!("write: {}", safe_scopes.join(", "))
                }
            }
            None => "workspace-default".to_string(),
        };
        lines.push(format!("- `{}` ({name}): {desc} [{scope_hint}]", preset.id));
    }
    Some(lines.join("\n"))
}

/// 将预设摘要并入 Lead 的 `delegation_pool` 冻结槽位（零修改 `session_prefix_freeze.rs`）。
///
/// 仅在根会话（`current_subagent_depth() == 0`）追加；子智能体自身不加载 Lead 预设清单。
#[must_use]
pub fn augment_lead_delegation_pool(
    existing_pool: Option<String>,
    workspace_root: &Path,
) -> Option<String> {
    if crate::agent::subagent_runtime::current_subagent_depth() > 0 {
        return existing_pool;
    }
    let summary = match load_presets_for_workspace(Some(workspace_root)) {
        Ok(specs) => render_lead_presets_summary_from_specs(&specs),
        Err(err) => {
            tracing::warn!(
                workspace_root = %workspace_root.display(),
                error = %err,
                "failed to load subagent presets for lead prompt summary"
            );
            None
        }
    };
    match (existing_pool, summary) {
        (Some(mut pool), Some(sum)) => {
            if !pool.ends_with('\n') {
                pool.push('\n');
            }
            pool.push('\n');
            pool.push_str(&sum);
            Some(pool)
        }
        (None, Some(sum)) => Some(sum),
        (existing, None) => existing,
    }
}

/// 对已渲染的 `=== AVAILABLE REUSABLE SKILLS ===` 清单做子会话级后置过滤，
/// 绝不污染全局 `WorkspaceHotloader` 缓存。
#[must_use]
pub fn filter_rendered_skill_catalog(
    rendered: &str,
    policy: Option<&ExecutionPolicy>,
) -> String {
    const HEADER: &str = "=== AVAILABLE REUSABLE SKILLS ===";
    let Some(policy) = policy.filter(|p| p.has_skill_restrictions()) else {
        return rendered.to_string();
    };
    let Some(header_pos) = rendered.rfind(HEADER) else {
        return rendered.to_string();
    };
    let (before, section) = rendered.split_at(header_pos);
    let mut out_lines: Vec<&str> = Vec::new();
    let mut kept_any_skill = false;
    let mut saw_skill_line = false;
    for line in section.lines() {
        if let Some(rest) = line.strip_prefix("- `") {
            if let Some(end_tick) = rest.find('`') {
                saw_skill_line = true;
                let skill_name = &rest[..end_tick];
                if policy.is_skill_allowed(skill_name) {
                    kept_any_skill = true;
                    out_lines.push(line);
                }
                continue;
            }
        }
        out_lines.push(line);
    }
    let mut result = String::with_capacity(rendered.len());
    result.push_str(before);
    result.push_str(&out_lines.join("\n"));
    if saw_skill_line && !kept_any_skill {
        result.push_str("\n(No reusable skills permitted under current execution policy.)");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pony-preset-core-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn duplicate_preset_id_between_global_and_repo_fails_closed() {
        let dir = temp_dir("dup");
        let global = dir.join("global.json");
        let repo = dir.join("repo.json");
        let payload = r#"{"presets":[{"id":"reviewer","name":"Rev","description":"Reviews code"}]}"#;
        std::fs::write(&global, payload).unwrap();
        std::fs::write(&repo, payload).unwrap();
        let err = load_presets_from_paths(Some(&global), Some(&repo)).unwrap_err();
        assert!(err.contains(ERR_SUBAGENT_PRESET_DUPLICATE_ID), "got: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_json_fails_closed() {
        let dir = temp_dir("badjson");
        let repo = dir.join("repo.json");
        std::fs::write(&repo, "{ not json").unwrap();
        let err = load_presets_from_paths(None, Some(&repo)).unwrap_err();
        assert!(err.contains(ERR_SUBAGENT_PRESET_INVALID), "got: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_preset_with_call_narrows_write_scopes_tools_and_worktree() {
        let preset = SubagentPresetSpec {
            id: "frontend".to_string(),
            name: "Frontend".to_string(),
            description: "UI specialist".to_string(),
            system_prompt: Some("Stay in src/ui".to_string()),
            allowed_tools: Some(vec!["Read".to_string(), "Edit".to_string()]),
            disallowed_tools: vec!["Run".to_string()],
            allowed_skills: Some(vec!["react-best-practices".to_string()]),
            disallowed_skills: vec!["deploy-prod".to_string()],
            write_scopes: Some(vec!["src/ui/**".to_string()]),
            use_worktree: Some(true),
            model: Some("claude-sonnet".to_string()),
            tier: Some("workhorse".to_string()),
            reasoning_effort: Some("medium".to_string()),
            max_tool_followups: Some(12),
        };
        let merged = merge_preset_with_call(
            Some(&preset),
            vec!["subagent".to_string()],
            PresetCallOverlay {
                write_scopes: Some(vec!["src/**".to_string()]),
                use_worktree: Some(false),
                allowed_tools: Some(vec!["Edit".to_string(), "Write".to_string()]),
                max_tool_followups: Some(50),
                ..PresetCallOverlay::default()
            },
        )
        .expect("merge should succeed");
        assert!(merged.use_worktree, "preset use_worktree=true must not be downgraded");
        assert_eq!(merged.write_scopes, Some(vec!["src/ui".to_string()]));
        assert_eq!(merged.allowed_tools, Some(vec!["Edit".to_string()]));
        assert_eq!(merged.max_tool_followups, Some(12));
        assert!(merged.denied_tools.iter().any(|t| t == "Run"));
    }

    #[test]
    fn filter_rendered_skill_catalog_removes_disallowed_skills_without_touching_others() {
        let rendered = "Constitution text.\n\n=== AVAILABLE REUSABLE SKILLS ===\n- `code-review` [project]: review code\n- `deploy-prod` [project]: deploy prod\n";
        let mut policy = ExecutionPolicy::interactive_default();
        policy.allowed_skills = Some(vec!["code-review".to_string()]);
        let filtered = filter_rendered_skill_catalog(rendered, Some(&policy));
        assert!(filtered.contains("code-review"));
        assert!(!filtered.contains("deploy-prod"));
        assert!(filtered.contains("Constitution text."));
    }

    #[test]
    fn filter_rendered_skill_catalog_uses_last_header_when_constitution_quotes_title() {
        let rendered = "Constitution note: do not alter === AVAILABLE REUSABLE SKILLS === manually.\n- `not-a-skill`: example bullet in AGENTS.md\n\n=== AVAILABLE REUSABLE SKILLS ===\n- `allowed-skill` [project]: allowed\n- `blocked-skill` [project]: blocked\n";
        let mut policy = ExecutionPolicy::interactive_default();
        policy.allowed_skills = Some(vec!["allowed-skill".to_string()]);
        let filtered = filter_rendered_skill_catalog(rendered, Some(&policy));
        assert!(filtered.contains("- `not-a-skill`: example bullet in AGENTS.md"));
        assert!(filtered.contains("- `allowed-skill` [project]: allowed"));
        assert!(!filtered.contains("- `blocked-skill`"));
    }

}
