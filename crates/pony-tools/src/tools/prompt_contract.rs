//! 提示词 ↔ 工具注册表契约面：工具名真源、工具自注册的用法条款、稳定层渲染器。
//!
//! 稳定层提示词（`crate::system_prompt_template`）的模板里**不出现任何工具专名**，只有占位符：
//! - `{{tool:<primitive>}}` —— 渲染时从 `tools::names` 取模型可见名（名称/曝光的唯一真源）；
//! - `{{guideline:<key>}}` —— 渲染时取本模块 [`GUIDELINES`] 里工具自注册的用法条款。
//!
//! 这样改工具名、降曝光面、删工具都只改工具注册表一处；提示词侧要么自动跟随，要么整条消失。
//! `tests/prompt_tool_consistency.rs`（PT1–PT6）双向校验本模块、提示词文本与冻结契约文档。
//!
//! 为什么清单放在本模块而非 `agent/context.rs`：后者已顶到 `size:check` 的存量基线（3003 行），
//! 净增任何行都是新违规；按 `implemented/process/2026-11-12-file-size-gate-module-split-not-baseline-bump.md`
//! 的先例拆模块，不抬基线。

use std::collections::BTreeSet;
use std::sync::OnceLock;

use super::names::{model_visible_tool_name_opt, tool_exposure_for_name};
use super::{ToolExposure, canonical_tool_name};

/// 一条「由工具 owns 的提示词用法条款」。
///
/// `primitive` 是稳定 primitive 名（工具注册表的键），`text` 里的 `{{tool}}` 在渲染时替换为
/// 该 primitive 的**模型可见名**。该工具不在模型可见面时，含此条款的整行提示词被删除。
#[derive(Debug)]
pub struct ToolGuideline {
    /// 模板槽位键（`{{guideline:<key>}}`）。
    pub key: &'static str,
    /// owns 这条条款的工具 primitive 名。
    pub primitive: &'static str,
    /// 条款正文（不含行首项目符号前缀），允许 `{{tool}}` 占位。
    pub text: &'static str,
}

/// 工具自注册的提示词条款表：模板只放槽位，正文归工具侧。
pub const GUIDELINES: &[ToolGuideline] = &[
    ToolGuideline {
        key: "todo_task_planning",
        primitive: "todo_write",
        text: "For multi-step work, track steps with `{{tool}}` and keep statuses current (one in-progress at a time; mark completed only after verification; skip trivial single-step tasks).",
    },
    ToolGuideline {
        key: "goal_anchoring",
        primitive: "create_goal",
        text: "For multi-step, iterative, or long-running tasks, proactively anchor the session goal with `{{tool}}` even if the user did not say \"goal\". Skip for trivial single-turn questions.",
    },
    ToolGuideline {
        key: "goal_lifecycle",
        primitive: "update_goal",
        text: "Only mark complete via `{{tool}}` when the objective is actually achieved. Pause and resume require direct human intent. Mark blocked only when the same concrete blocker persists across at least 3 consecutive rounds.",
    },
    ToolGuideline {
        key: "plan_mode_scope",
        primitive: "plan_control",
        text: "Plan mode: `{{tool}}` gates a plan for approval, never a task list; steps stay in Todo.",
    },
    ToolGuideline {
        key: "skill_catalog_boundary",
        primitive: "skill_load",
        text: "the catalog lists names and summaries only; never act on a skill whose body has not been loaded.",
    },
    ToolGuideline {
        key: "skill_no_duplicate_loading",
        primitive: "skill_load",
        text: "if the skill body was already injected this turn (skill gesture or `/skill:`), do not reload it.",
    },
];

/// 提示词里**看起来像工具名、但不是工具**的 token 白名单（PT4 反扫的豁免表）。
///
/// PT4 对提示词做工具名反扫，用的是形状启发式（长度 ≥5 且含下划线或内部大写）。
/// 该启发式必然命中少量非工具 token；把它们显式登记在这里，比放宽启发式更安全：
/// 新增一个「像工具名却解析不到」的 token 会让门禁变红，逼维护者确认它到底是
/// 拼写错误、被删工具，还是普通散文——fail-closed，而不是静默放过。
pub fn prompt_non_tool_tokens() -> &'static [&'static str] {
    &[
        // 团队策略段里的文件版本冲突错误码（tools::workspace 的返回值），不是工具。
        "cas_conflict",
        // 团队策略段里的共享任务表字段名（team_task_update 的入参），不是工具。
        "expected_revision",
        // BASE 段里作为示例出现的类名（`搜索 TokenManager 类`），不是工具。
        "TokenManager",
        // 团队策略段里 list_agents 的可选入参名（`wait_ms`），是字段不是工具。
        "wait_ms",
        // 团队策略段里 TeammateMember 的读时快照字段名，是字段不是工具。
        "is_driving",
        // 团队策略段里 TeammateMember 的上轮失败文本字段名，是字段不是工具。
        "last_error",
        // 团队策略段里 SpawnTeammateResult 的派发阶段字段名，是字段不是工具。
        "delivery_state",
        // 团队策略段里 delivery_state 的取值（未投递任何消息），是枚举值不是工具。
        "not_started",
        // 团队策略段里 spawn_teammate / subagent 的可选入参名（写域白名单），是字段不是工具。
        "write_scopes",
        // 团队策略段里 spawn_teammate / subagent 的可选入参名（工具白名单），是字段不是工具。
        "allowed_tools",
        // 团队策略段里 subagent 后台协作条款的入参/字段名，是字段不是工具。
        "run_in_background",
        "subagent_id",
        "timeout_ms",
    ]
}

/// 提示词里**按名字引用**的模型可见工具（由模板占位符 + 条款表派生，无人工清单）。
///
/// `tests/prompt_tool_consistency.rs` 做双向机械校验：
/// 登记项必须存在于工具注册表（PT1）且曝光面为 `ModelVisible`（PT2），
/// 且必须真的出现在提示词文本里（PT3）；反向地，提示词中出现的长工具名必须已登记（PT4）。
pub fn prompt_tool_references() -> &'static [&'static str] {
    static REFERENCES: OnceLock<Vec<&'static str>> = OnceLock::new();
    REFERENCES
        .get_or_init(|| {
            let mut names: Vec<&'static str> = Vec::new();
            for guideline in GUIDELINES {
                if is_model_visible(guideline.primitive) {
                    names.push(resolve_model_name(guideline.primitive));
                }
            }
            for template in [
                crate::system_prompt_template::base_prompt_template(),
                crate::system_prompt_template::team_policy_template(),
                crate::system_prompt_template::teammate_policy_template(),
            ] {
                for primitive in tool_placeholders(template) {
                    names.push(resolve_model_name(primitive));
                }
            }
            names.sort_unstable();
            names.dedup();
            names
        })
        .as_slice()
}

/// 渲染一份稳定层模板：按行处理占位符，条款所属工具不可见时整行删除。
///
/// 逐行删除而不是整段替换，是为了保留模板的项目符号与行结构：
/// `  * Task planning: {{guideline:todo_task_planning}}` 在工具缺席时整行消失，
/// 而不是留下一个空项目符号。
/// 判断工具 primitive 是否处于 `ModelVisible` 曝光面（渲染与引用派生共用同一真源）。
fn is_model_visible(primitive: &str) -> bool {
    tool_exposure_for_name(primitive) == ToolExposure::ModelVisible
}

/// 悬空父标题三态机：区分「原本就没有 `  * ` 子项」与「见过子项但全部被过滤」。
///
/// 模板语法约定：仅支持一级 `  * ` 子项；原本不含子项的 `- ...:` 行（含位于 EOF 的情况）必须原样保留，
/// 仅在确实见过子项且所有子项均因工具不可见被删除时，才连同父标题一并丢弃。
enum PendingHeader {
    NoChildYet(String),
    AllChildrenDropped(String),
    Emitted,
}

pub fn render_system_prompt(template: &str) -> String {
    render_system_prompt_with_mode(template, is_model_visible, true)
}

/// Wave 3：实例级模板渲染器（以 `active_primitives` 为唯一可见性真源）。
///
/// 与全局 `render_system_prompt` 的差异：
/// - `{{guideline:<key>}}` 与 `{{tool:<primitive>}}` 统一按 `active_primitives`（支持 dotted/canonical 归一）判定可见性；
/// - 遇到未装配的 primitive 绝不 panic，整行静默剔除；
/// - 悬空父标题（`- ...:` 或 `=== ... ===` 段头）在其下子项全部被剔除时一并丢弃；
/// - 若整段渲染后为空白，返回 `None` 供调用方整段跳过。
#[must_use]
pub fn render_system_prompt_for(
    template: &str,
    active_primitives: &BTreeSet<String>,
) -> Option<String> {
    let is_active = |primitive: &str| {
        if !is_model_visible(primitive) {
            return false;
        }
        if active_primitives.contains(primitive) {
            return true;
        }
        canonical_tool_name(primitive).is_some_and(|canon| active_primitives.contains(canon))
    };
    let rendered = render_system_prompt_with_mode(template, is_active, false);
    if rendered.trim().is_empty() {
        None
    } else {
        Some(rendered)
    }
}

#[cfg(test)]
fn render_system_prompt_with(template: &str, visible: impl Fn(&str) -> bool) -> String {
    render_system_prompt_with_mode(template, visible, true)
}

fn is_section_banner(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("=== ") && trimmed.ends_with(" ===")
}

#[expect(clippy::fn_params_excessive_bools, reason = "strict lookup mode boolean switch")]
fn render_system_prompt_with_mode(
    template: &str,
    visible: impl Fn(&str) -> bool,
    strict_tool_lookup: bool,
) -> String {
    let mut out_lines: Vec<String> = Vec::new();
    let mut pending_header: Option<PendingHeader> = None;
    let mut pending_banner: Option<PendingHeader> = None;
    let mut pending_banner_blanks: Vec<String> = Vec::new();

    let flush_banner = |out: &mut Vec<String>,
                        banner: &mut Option<PendingHeader>,
                        blanks: &mut Vec<String>| {
        if let Some(PendingHeader::NoChildYet(b) | PendingHeader::AllChildrenDropped(b)) =
            banner.take()
        {
            out.push(b);
            out.append(blanks);
            *banner = Some(PendingHeader::Emitted);
        }
    };
    let mark_banner_child_dropped = |banner: &mut Option<PendingHeader>, blanks: &mut Vec<String>| {
        if let Some(PendingHeader::NoChildYet(b)) = banner.take() {
            *banner = Some(PendingHeader::AllChildrenDropped(b));
        }
        if matches!(banner, Some(PendingHeader::AllChildrenDropped(_))) {
            blanks.clear();
        }
    };

    for line in template.split_inclusive('\n') {
        let is_child = line.starts_with("  * ");
        if let Some(state) = pending_header.take() {
            if is_child {
                match render_line_with(line, &visible, strict_tool_lookup) {
                    Some(text) => {
                        flush_banner(&mut out_lines, &mut pending_banner, &mut pending_banner_blanks);
                        match state {
                            PendingHeader::NoChildYet(h) | PendingHeader::AllChildrenDropped(h) => {
                                out_lines.push(h);
                            }
                            PendingHeader::Emitted => {}
                        }
                        out_lines.push(text);
                        pending_header = Some(PendingHeader::Emitted);
                    }
                    None => {
                        pending_header = Some(match state {
                            PendingHeader::NoChildYet(h) => PendingHeader::AllChildrenDropped(h),
                            other => other,
                        });
                    }
                }
                continue;
            }
            match state {
                PendingHeader::NoChildYet(h) => {
                    flush_banner(&mut out_lines, &mut pending_banner, &mut pending_banner_blanks);
                    out_lines.push(h);
                }
                PendingHeader::AllChildrenDropped(_) => {
                    mark_banner_child_dropped(&mut pending_banner, &mut pending_banner_blanks);
                }
                PendingHeader::Emitted => {}
            }
        }
        if is_section_banner(line) {
            if let Some(PendingHeader::NoChildYet(b)) = pending_banner.take() {
                out_lines.push(b);
                out_lines.append(&mut pending_banner_blanks);
            } else {
                pending_banner_blanks.clear();
            }
            pending_banner = Some(PendingHeader::NoChildYet(line.to_string()));
            continue;
        }
        let Some(text) = render_line_with(line, &visible, strict_tool_lookup) else {
            mark_banner_child_dropped(&mut pending_banner, &mut pending_banner_blanks);
            continue;
        };
        if text.starts_with("- ") && text.trim_end().ends_with(':') {
            pending_header = Some(PendingHeader::NoChildYet(text));
        } else if text.trim().is_empty()
            && matches!(
                pending_banner,
                Some(PendingHeader::NoChildYet(_) | PendingHeader::AllChildrenDropped(_))
            )
        {
            pending_banner_blanks.push(text);
        } else {
            if !text.trim().is_empty() {
                flush_banner(&mut out_lines, &mut pending_banner, &mut pending_banner_blanks);
            }
            out_lines.push(text);
        }
    }
    match pending_header {
        Some(PendingHeader::NoChildYet(h)) => {
            flush_banner(&mut out_lines, &mut pending_banner, &mut pending_banner_blanks);
            out_lines.push(h);
        }
        Some(PendingHeader::AllChildrenDropped(_)) => {
            mark_banner_child_dropped(&mut pending_banner, &mut pending_banner_blanks);
        }
        Some(PendingHeader::Emitted) | None => {}
    }
    if let Some(PendingHeader::NoChildYet(b)) = pending_banner {
        out_lines.push(b);
        out_lines.append(&mut pending_banner_blanks);
    }
    out_lines.concat()
}

/// 渲染单行；`None` 表示该行依赖的条款或工具不在模型可见面，整行删除。
#[expect(clippy::fn_params_excessive_bools, reason = "strict lookup mode boolean switch")]
fn render_line_with(
    line: &str,
    visible: &impl Fn(&str) -> bool,
    strict_tool_lookup: bool,
) -> Option<String> {
    let mut rendered = line.to_string();
    // 1. 条款槽位：整行绑定唯一工具，工具不可见即整行删除。
    while let Some(key) = placeholder_value(&rendered, "guideline:") {
        let guideline = match GUIDELINES.iter().find(|entry| entry.key == key) {
            Some(entry) => entry,
            None if strict_tool_lookup => panic!(
                "提示词模板引用了未注册的工具条款 `{key}`：槽位必须在 tools::prompt_contract::GUIDELINES 里登记"
            ),
            None => return None,
        };
        if !visible(guideline.primitive) {
            return None;
        }
        let name = if strict_tool_lookup {
            resolve_model_name(guideline.primitive)
        } else {
            model_visible_tool_name_opt(guideline.primitive)?
        };
        let body = guideline.text.replace("{{tool}}", name);
        rendered = rendered.replace(&format!("{{{{guideline:{key}}}}}"), &body);
    }
    // 2. 工具名占位符：全局模式严格校验已注册；实例模式按 visible 判定，未装配静默丢弃整行不 panic。
    while let Some(primitive) = placeholder_value(&rendered, "tool:") {
        let name = if strict_tool_lookup {
            resolve_model_name(primitive)
        } else {
            if !visible(primitive) {
                return None;
            }
            model_visible_tool_name_opt(primitive)?
        };
        rendered = rendered.replace(&format!("{{{{tool:{primitive}}}}}"), name);
    }
    if rendered.contains("{{") {
        assert!(!strict_tool_lookup, "提示词模板渲染后仍残留占位符，说明模板语法写错：{rendered}");
        return None;
    }
    Some(rendered)
}

/// 取出第一个 `<prefix><value>}}` 占位符的 value。
fn placeholder_value<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let start = text.find(&format!("{{{{{prefix}"))? + prefix.len() + 2;
    let end = text[start..].find("}}")? + start;
    Some(&text[start..end])
}

/// 扫描模板里全部 `{{tool:<primitive>}}` 占位符的 primitive 名。
fn tool_placeholders(template: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut rest = template;
    while let Some(index) = rest.find("{{tool:") {
        let after = &rest[index + "{{tool:".len()..];
        let Some(end) = after.find("}}") else { break };
        found.push(&after[..end]);
        rest = &after[end + 2..];
    }
    found
}

/// primitive 名 → 模型可见名；未注册直接炸（提示词模板与工具表失配属开发期错误）。
fn resolve_model_name(primitive: &str) -> &'static str {
    model_visible_tool_name_opt(primitive).unwrap_or_else(|| {
        panic!(
            "提示词引用了工具注册表中不存在的 primitive `{primitive}`：\
             提示词只能点名已注册工具（改名/删除后必须同步模板或条款表，canonical 名 = {:?}）",
            canonical_tool_name(primitive)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_parent_header_only_when_all_children_are_filtered() {
        let tpl = "- Keep me.
- Goal & planning policy:
  * A: {{guideline:goal_anchoring}}
  * B: {{guideline:goal_lifecycle}}
- After.
";
        let rendered = render_system_prompt_with(tpl, |_| false);
        assert_eq!(rendered, "- Keep me.
- After.
");
    }

    #[test]
    fn keeps_parent_header_once_when_some_children_remain() {
        let tpl = "- Goal & planning policy:
  * A: {{guideline:goal_anchoring}}
  * B: {{guideline:goal_lifecycle}}
";
        let rendered = render_system_prompt_with(tpl, |p| p == "update_goal");
        assert_eq!(rendered.matches("- Goal & planning policy:").count(), 1);
        assert!(!rendered.contains("create_goal"));
        assert!(rendered.contains("update_goal"));
    }

    #[test]
    fn preserves_standalone_colon_bullet_without_children() {
        let tpl = "- Standalone note:
- Next bullet.
";
        assert_eq!(render_system_prompt_with(tpl, |_| true), tpl);
    }

    #[test]
    fn preserves_trailing_colon_bullet_at_eof() {
        assert_eq!(render_system_prompt_with("- Trailing:
", |_| true), "- Trailing:
");
        assert_eq!(render_system_prompt_with("- Trailing:", |_| true), "- Trailing:");
    }

    #[test]
    fn expands_multiple_tool_placeholders_on_single_line() {
        let tpl = "- Prefer {{tool:workspace.gather_context}}/{{tool:workspace.edit_file}}/{{tool:workspace.write_file}} over shell commands.
";
        assert_eq!(
            render_system_prompt(tpl),
            "- Prefer Read/Edit/Write over shell commands.
"
        );
    }

    #[test]
    fn prompt_tool_references_are_deduped_and_model_visible() {
        let refs = prompt_tool_references();
        let mut deduped = refs.to_vec();
        deduped.sort_unstable();
        deduped.dedup();
        assert_eq!(refs, deduped.as_slice());
        for name in refs {
            assert!(is_model_visible(name), "{name} should be ModelVisible");
        }
    }

    #[test]
    fn render_system_prompt_for_drops_unmounted_tools_and_dangling_headers_without_panic() {
        let active: BTreeSet<String> = ["workspace_read_file", "workspace_gather_context"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let rendered = render_system_prompt_for(
            crate::system_prompt_template::BASE_PROMPT_TEMPLATE,
            &active,
        )
        .expect("base prompt retains non-tool lines");
        assert!(!rendered.contains("TodoWrite"));
        assert!(!rendered.contains("ExitPlanMode"));
        assert!(!rendered.contains("create_goal"));
        assert!(!rendered.contains("update_goal"));
        assert!(!rendered.contains("skill_load"));
        assert!(!rendered.contains("Skill catalog boundary"));
        assert!(!rendered.contains("No duplicate loading"));
        assert!(!rendered.contains("- Goal & planning policy:"));
        assert!(!rendered.contains("{{"));

        // Unknown / unmounted primitive never panics in instance mode.
        let unknown_tpl = "- Use {{tool:nonexistent_primitive_xyz}}.
";
        assert!(render_system_prompt_for(unknown_tpl, &active).is_none());

        // Dangling === ... === banner is dropped when its body is filtered out.
        let catalog_tpl = concat!(
            "=== AVAILABLE REUSABLE SKILLS ===
",
            "清单只列名字与摘要；本轮要用某技能，先调用 `{{tool:skill_load}}` 取正文，不得凭摘要执行。
",
        );
        assert!(render_system_prompt_for(catalog_tpl, &active).is_none());

        let mut with_skill = active;
        with_skill.insert("skill_load".to_string());
        let rendered_catalog =
            render_system_prompt_for(catalog_tpl, &with_skill).expect("catalog rendered");
        assert!(rendered_catalog.contains("=== AVAILABLE REUSABLE SKILLS ==="));
        assert!(rendered_catalog.contains("skill_load"));
    }

    #[test]
    fn render_orchestration_policy_for_gates_full_team_vs_readonly_subagent() {
        let mut readonly_subagent: BTreeSet<String> = BTreeSet::new();
        readonly_subagent.insert("subagent".to_string());
        let ro_policy = crate::system_prompt_template::render_orchestration_policy_for(
            &readonly_subagent,
            true,
        )
        .expect("readonly subagent gets standalone prompt");
        assert!(ro_policy.contains("Read-only subagent delegation is available"));
        assert!(ro_policy.contains("subagent"));
        assert!(!ro_policy.contains("Agent Teams is available"));

        let empty: BTreeSet<String> = BTreeSet::new();
        assert!(
            crate::system_prompt_template::render_orchestration_policy_for(&empty, true).is_none()
        );
        assert!(
            crate::system_prompt_template::render_orchestration_policy_for(
                &readonly_subagent,
                false
            )
            .is_none()
        );
    }

    #[test]
    fn render_system_prompt_for_drops_banner_with_only_dropped_nested_header_and_never_panics_on_malformed() {
        let template = concat!(
            "=== Empty Banner ===\n",
            "\n",
            "- Dropped Parent:\n",
            "  * Child: {{tool:todo_write}}\n",
            "=== Kept Banner ===\n",
            "\n",
            "- Kept line\n",
            "- Unknown guideline: {{guideline:nonexistent_key}}\n",
            "- Unclosed placeholder: {{tool:broken\n",
        );
        let active = BTreeSet::new();
        let rendered = render_system_prompt_for(template, &active).expect("kept banner remains");
        assert!(!rendered.contains("Empty Banner"));
        assert!(!rendered.contains("Dropped Parent"));
        assert!(!rendered.contains("Unknown guideline"));
        assert!(!rendered.contains("Unclosed placeholder"));
        assert_eq!(rendered, "=== Kept Banner ===\n\n- Kept line\n");
    }

    #[test]
    fn render_orchestration_policy_for_gates_teammate_collaboration_and_prunes_unmounted_tools() {
        let mut teammate: BTreeSet<String> = [
            "list_agents",
            "send_message",
            "drain_inbox",
            "team_task_list",
            "team_task_get",
            "team_task_update",
            "workspace_gather_context",
            "workspace_edit_file",
            "workspace_write_file",
            "workspace_run_command",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let full_teammate = crate::system_prompt_template::render_orchestration_policy_for(
            &teammate,
            true,
        )
        .expect("teammate session gets TEAMMATE_POLICY_TEMPLATE");
        assert!(full_teammate.starts_with("You are a teammate in an Agent Team"));
        assert!(full_teammate.contains("Read/Edit/Write"));
        assert!(full_teammate.contains("team_task_list"));
        assert!(full_teammate.contains("send_message"));
        assert!(!full_teammate.contains("Agent Teams is available"));
        assert!(!full_teammate.contains("{{"));

        // Teammate with Read/Edit/Write but WITHOUT Run must still preserve cas_conflict guidance.
        teammate.remove("workspace_run_command");
        let no_run_teammate = crate::system_prompt_template::render_orchestration_policy_for(
            &teammate,
            true,
        )
        .expect("no-Run teammate still gets edit/CAS guidance");
        assert!(no_run_teammate.contains("cas_conflict"));
        assert!(no_run_teammate.contains("Read/Edit/Write"));
        assert!(!no_run_teammate.contains("version guard"));

        // Narrowed read-only teammate drops write/CAS header & children cleanly while keeping collaboration guidance.
        teammate.remove("workspace_edit_file");
        teammate.remove("workspace_write_file");
        let ro_teammate = crate::system_prompt_template::render_orchestration_policy_for(
            &teammate,
            true,
        )
        .expect("read-only teammate still gets collaboration policy");
        assert!(ro_teammate.starts_with("You are a teammate in an Agent Team"));
        assert!(!ro_teammate.contains("cas_conflict"));
        assert!(ro_teammate.contains("team_task_list"));
        assert!(ro_teammate.contains("send_message"));

        // When subagent engine is not wired, no orchestration policy is injected.
        assert!(
            crate::system_prompt_template::render_orchestration_policy_for(&teammate, false)
                .is_none()
        );
    }
}
