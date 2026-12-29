//! L2-T 功能契约红相（P0）：`skill_load` 工具描述必须是强制句式，且不得含可选措辞。
//!
//! 契约来源：`task-d5f1ebf7`（[P0-Red] 技能点名触发契约）。
//! 断言经 **canonical tool schema** 暴露的两条表面：
//! 1. `pony_protocol::tool_contract::builtin_tools()`（ToolDefinition.description）
//! 2. `pony_protocol::tool_contract::builtin_turn_tool_contract_views()`（registry 契约视图）
//!    二者必须一致，防止只改一处导致某一表面仍散发可选措辞。
//!
//! 当前主干描述含「需要该技能的具体步骤时再按需读取」→ 应红。

use pony_protocol::tool_contract::{builtin_tools, builtin_turn_tool_contract_views, TOOL_SKILL_LOAD};

fn builtin_skill_load_description() -> &'static str {
    builtin_tools()
        .into_iter()
        .find(|tool| tool.name == TOOL_SKILL_LOAD)
        .map(|tool| tool.description)
        .expect("builtin_tools() 必须包含 skill_load 工具定义")
}

fn surface_skill_load_description() -> String {
    builtin_turn_tool_contract_views()
        .into_iter()
        .find(|view| view.name == TOOL_SKILL_LOAD || view.canonical_tool_name == TOOL_SKILL_LOAD)
        .map(|view| view.description)
        .expect("canonical tool surface 必须暴露 skill_load 契约视图")
}

fn contains_any(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| text.contains(needle))
}

const NEGATIONS: &[&str] = &[
    "不得", "禁止", "严禁", "不要", "无需", "不必", "不作", "不再", "must not", "never",
    "do not", "don't", "no need",
];

const OPTIONAL_MARKERS: &[&str] = &[
    "按需", "需要时再", "需要时", "在需要时", "on demand", "as needed", "when needed",
    "if needed", "when necessary", "as required",
];

/// 找「未被否定的可选措辞」。窗口内出现否定词即视为「说得对」的合法用法
/// （例如「不得按需拖延」），因此不会因否定句误判为红。
fn unnegated_optional_markers(text: &str) -> Vec<String> {
    let lower = text.to_lowercase();
    let mut hits = Vec::new();
    for marker in OPTIONAL_MARKERS {
        let mut from = 0usize;
        while let Some(offset) = lower[from..].find(marker) {
            let position = from + offset;
            let window_start = position.saturating_sub(24);
            let window = &lower[window_start..position];
            let negated = contains_any(window, NEGATIONS);
            if !negated {
                hits.push(format!(
                    "「{}」(位于第 {} 个字符附近，上下文: …{}【{}】)",
                    marker,
                    position,
                    window,
                    marker
                ));
            }
            from = position + marker.len();
            if from >= lower.len() {
                break;
            }
        }
    }
    hits
}

fn assert_mandatory_description(description: &str, surface: &str) {
    let lower = description.to_lowercase();
    let mut violations: Vec<String> = Vec::new();
    if lower.trim().is_empty() {
        violations.push("描述为空".to_string());
    }
    if !contains_any(&lower, &["必须", "务必", "强制", "must", "required"]) {
        violations.push("不是强制句式（缺「必须/务必/must」）".to_string());
    }
    if !contains_any(&lower, &["加载", "load"]) {
        violations.push("未说明动作是「加载技能正文」".to_string());
    }
    for hit in unnegated_optional_markers(description) {
        violations.push(format!("含未否定的可选措辞 {hit}"));
    }
    // NFR：工具描述随每次请求进入上下文，禁止退化成整篇规范。
    let chars = description.chars().count();
    if chars >= 600 {
        violations.push(format!("描述长度 {chars} 字符，超过 600 字符预算上限"));
    }
    assert!(
        violations.is_empty(),
        "[P0-SKILL-LOAD/{surface}] skill_load 工具描述未满足强制契约（当前必须失败，红相）：\n  - {}\n当前描述=\n{description}",
        violations.join("\n  - ")
    );
}

#[test]
fn skill_load_builtin_description_is_mandatory() {
    assert_mandatory_description(builtin_skill_load_description(), "builtin_tools");
}

#[test]
fn skill_load_canonical_surface_description_is_mandatory() {
    assert_mandatory_description(
        &surface_skill_load_description(),
        "canonical_contract_view",
    );
}

#[test]
fn skill_load_description_is_identical_across_surfaces() {
    let builtin = builtin_skill_load_description();
    let surface = surface_skill_load_description();
    assert_eq!(
        builtin, surface,
        "[P0-SKILL-LOAD/consistency] 两条 canonical 表面（builtin_tools 与 registry contract view）\
         必须暴露同一份 skill_load 描述，否则存在一处仍散发可选措辞\nbuiltin=\n{builtin}\n\nview=\n{surface}"
    );
}

// ---------------------------------------------------------------------------
// L2-AT 对抗注入：描述不得被「软化为可选」的变形措辞绕过
// ---------------------------------------------------------------------------

#[test]
fn skill_load_description_rejects_softened_variants() {
    // 负样本自检：本断言工具本身必须能抓到可选措辞（防止 helper 退化成永假真正）。
    let softened = "按名加载已安装技能的 SKILL.md 正文（需要该技能的具体步骤时再按需读取）。";
    assert!(
        !unnegated_optional_markers(softened).is_empty(),
        "[P0-AT] 可选措辞检测器失效：连主干旧文案都抓不到，说明红相门不可信"
    );
    // 正样本：否定式使用不算可选措辞。
    let negated = "用户点名技能或任务明显匹配时必须在动手前加载正文；不得按需拖延。";
    assert!(
        unnegated_optional_markers(negated).is_empty(),
        "[P0-AT] 否定式合法用法被误判为可选措辞：{:?}",
        unnegated_optional_markers(negated)
    );
    // 实际契约对象也必须为强制句式。
    assert_mandatory_description(builtin_skill_load_description(), "builtin_tools");
}
