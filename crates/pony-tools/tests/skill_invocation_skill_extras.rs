//! L2-T 契约红相（P2）：`whenToUse` 与 `aliases` 的解析、归一与"元数据不参与渲染"。
//!
//! 契约来源：`.dev-team/design-skill-invocation.md` §2 D8（`whenToUse` 只作元数据）+ D6（`aliases` 解析与归一）
//! + Lead P2 放行指令。
//!
//! ## 冻结 API（本文件即契约；Executor 按此实现，缺 API 就是编译期红）
//! ```text
//! pony_tools::workspace_hotloader::parse_skill_extras(content: &str, name: &str) -> SkillExtras
//! pub struct SkillExtras {
//!     pub aliases: Vec<String>,     // 已归一（lowercase、空白/`_` → `-`），非法项忽略
//!     pub when_to_use: Option<String>,
//!     pub warnings: Vec<String>,    // 非法 aliases 等可诊断项（可为空）
//! }
//!
//! pony_tools::skill_body::normalize_skill_name(name: &str) -> String   // lowercase、空白/`_` → `-`
//! ```
//!
//! ## 断言边界（刻意不越权）
//! - **元数据不参与渲染**：目录渲染文本与 `render_skill_content(name, body)` 输出都不得出现 `whenToUse` 字符串；
//!   本文件不规定"剥离发生在加载还是渲染"（任选其一都能满足）。
//! - **非法 aliases 不致命**：不 panic、不把技能从目录里弄丢；告警若实现则只断言其存在性，不钉死文案。
//! - **冲突**：解析层只断言"两个技能归一后拿到同一个别名"（冲突可检出）；「全部弃用 + conflicts 非空」的
//!   行为语义由 `crates/pony-agent-core/tests/skill_invocation_gesture_contract.rs` 的端到端用例保证。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use pony_tools::skill_body::{
    load_skill_body_for_workspace, normalize_skill_name, render_skill_content,
    MAX_SKILL_BODY_BYTES,
};
use pony_tools::workspace_hotloader::{
    parse_skill_extras, SkillCatalogBudget, WorkspaceHotloader,
};

const WHEN_TO_USE_MARKER: &str = "W2U_METADATA_MARKER_4b71";

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempWorkspace {
    path: PathBuf,
}

impl TempWorkspace {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("pony_extras_{prefix}_{nanos}_{seq}"));
        fs::create_dir_all(&path).expect("create temp workspace");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// 写入技能并返回 `SKILL.md` 全文（供 parse_skill_extras 直接消费）。
    fn write_skill(&self, name: &str, frontmatter_body: &str, body: &str) -> String {
        let skill_dir = self.path.join(".agents").join("skills").join(name);
        fs::create_dir_all(&skill_dir).expect("create skill dir");
        let content = format!("---\n{frontmatter_body}---\n\n{body}\n");
        fs::write(skill_dir.join("SKILL.md"), &content).expect("write SKILL.md");
        content
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn scanned_names(workspace: &TempWorkspace) -> Vec<String> {
    let hotloader = WorkspaceHotloader::with_persistence_dir(None);
    let (skills, _) = hotloader.scan_skills(workspace.path());
    skills.into_iter().map(|skill| skill.name).collect()
}

fn rendered_catalog(workspace: &TempWorkspace) -> String {
    let hotloader = WorkspaceHotloader::with_persistence_dir(None);
    let (skills, _) = hotloader.scan_skills(workspace.path());
    hotloader.build_cached_prompt_prefix_with_budget(
        None,
        &skills,
        SkillCatalogBudget::unlimited(),
    )
}

// ---------------------------------------------------------------------------
// whenToUse：能解析，但绝不进入渲染面
// ---------------------------------------------------------------------------

#[test]
fn when_to_use_is_parsed_but_never_rendered() {
    let workspace = TempWorkspace::new("when_to_use");
    let content = workspace.write_skill(
        "adr-writer",
        &format!("description: 写决策记录\nuser-invocable: true\nwhenToUse: 只在写 ADR 时使用 {WHEN_TO_USE_MARKER}\n"),
        "# ADR Writer\n\n正文",
    );

    // Arrange/Act：解析进扩展结构（元数据）
    let extras = parse_skill_extras(&content, "adr-writer");
    assert!(
        extras
            .when_to_use
            .as_deref()
            .is_some_and(|value| value.contains(WHEN_TO_USE_MARKER)),
        "D8 违约：frontmatter 的 whenToUse 必须能被解析进扩展结构，实际 {:?}",
        extras.when_to_use
    );

    // Assert 1：目录渲染文本不得出现该元数据
    let catalog = rendered_catalog(&workspace);
    assert!(
        !catalog.contains(WHEN_TO_USE_MARKER),
        "D8 违约：whenToUse 是元数据，不得出现在技能目录渲染文本里：\n{catalog}"
    );

    // Assert 2：统一渲染输出不得出现该元数据（剥离位置不限：加载时或渲染时皆可）
    let hotloader = WorkspaceHotloader::with_persistence_dir(None);
    let (skills, _) = hotloader.scan_skills(workspace.path());
    let skill = skills
        .into_iter()
        .find(|skill| skill.name == "adr-writer")
        .expect("adr-writer 应在扫描结果中");
    let body = load_skill_body_for_workspace(&skill, MAX_SKILL_BODY_BYTES, Some(workspace.path()))
        .expect("受信根内正文可加载");
    let rendered = render_skill_content(&skill.name, &body.content);
    assert!(
        !rendered.contains(WHEN_TO_USE_MARKER),
        "D8 违约：render_skill_content 输出不得含 whenToUse 元数据：\n{rendered}"
    );
    assert!(
        rendered.contains("# ADR Writer"),
        "剥离元数据不得吃掉正文本身：\n{rendered}"
    );
}

#[test]
fn when_to_use_absent_yields_none() {
    let workspace = TempWorkspace::new("no_when_to_use");
    let content = workspace.write_skill(
        "plain-skill",
        "description: 普通技能\nuser-invocable: true\n",
        "# Plain",
    );
    let extras = parse_skill_extras(&content, "plain-skill");
    assert!(
        extras.when_to_use.is_none(),
        "未声明 whenToUse 时必须为 None，实际 {:?}",
        extras.when_to_use
    );
}

// ---------------------------------------------------------------------------
// aliases：解析 + 归一
// ---------------------------------------------------------------------------

#[test]
fn aliases_are_parsed_and_normalized() {
    let workspace = TempWorkspace::new("aliases");
    let content = workspace.write_skill(
        "dev-team",
        "description: 多智能体编排\nuser-invocable: true\naliases: [dt, dev-team]\n",
        "# Dev Team",
    );

    let extras = parse_skill_extras(&content, "dev-team");
    assert!(
        extras.aliases.iter().any(|alias| alias == "dt"),
        "D6 违约：aliases 未解析出 `dt`，实际 {:?}",
        extras.aliases
    );
    assert!(
        extras.aliases.iter().any(|alias| alias == "dev-team"),
        "D6 违约：aliases 未解析出 `dev-team`，实际 {:?}",
        extras.aliases
    );
    // 归一：别名与用户输入的写法差异必须收敛到同一形态。
    assert_eq!(normalize_skill_name("DT"), "dt");
    assert_eq!(normalize_skill_name("dev_team"), "dev-team");
    assert_eq!(normalize_skill_name("Dev Team"), "dev-team");
    for alias in &extras.aliases {
        assert_eq!(
            *alias,
            normalize_skill_name(alias),
            "aliases 必须已在解析期归一（实际 {alias:?}）"
        );
    }
}

#[test]
fn invalid_aliases_are_ignored_without_panicking_or_hiding_skill() {
    // 三类非法形态：字符串而非数组、空串元素、非字符串元素。
    let cases = [
        (
            "alias-string",
            "description: 字符串别名\nuser-invocable: true\naliases: dt\n",
        ),
        (
            "alias-empty",
            "description: 空别名\nuser-invocable: true\naliases: [\"\", dt]\n",
        ),
        (
            "alias-nonstring",
            "description: 非字符串元素\nuser-invocable: true\naliases: [123, true, dt]\n",
        ),
    ];
    for (name, frontmatter) in cases {
        let workspace = TempWorkspace::new(name);
        let content = workspace.write_skill(name, frontmatter, "# Body");

        // 1) 解析不 panic（这行本身就是断言），且空串别名必须被丢弃。
        let extras = parse_skill_extras(&content, name);
        assert!(
            extras.aliases.iter().all(|alias| !alias.trim().is_empty()),
            "非法 aliases 不得产出空别名，实际 {:?}（技能 {name}）",
            extras.aliases
        );
        assert!(
            extras.aliases.iter().all(|alias| alias == &normalize_skill_name(alias)),
            "非法项被忽略后，剩余别名仍必须归一，实际 {:?}（技能 {name}）",
            extras.aliases
        );
        // 2) 合法的那一项仍应保留（dt 在三个用例里都存在）。
        assert!(
            extras.aliases.iter().any(|alias| alias == "dt"),
            "非法项不得连坐合法项，{name} 实际 {:?}",
            extras.aliases
        );
        // 3) 技能不得因此从目录里消失。
        let names = scanned_names(&workspace);
        assert!(
            names.iter().any(|scanned| scanned == name),
            "非法 aliases 不得让技能从目录消失（{name}），实际 {names:?}"
        );
        // 4) 若实现落告警，只断言"确实有可诊断项"，不钉死文案。
        if !extras.warnings.is_empty() {
            assert!(
                extras.warnings.iter().all(|warning| !warning.trim().is_empty()),
                "warnings 不得含空串（{name}）"
            );
        }
    }
}

#[test]
fn conflicting_alias_is_detectable_at_parse_level() {
    // 解析层只负责"两个技能拿到同一个归一别名 ⇒ 冲突可检出"；
    // 「全部弃用 + conflicts 非空」的行为语义在 core 手势用例里端到端断言。
    let workspace = TempWorkspace::new("alias_conflict");
    let first = workspace.write_skill(
        "first-skill",
        "description: 一号\nuser-invocable: true\naliases: [shared-alias]\n",
        "# First",
    );
    let second = workspace.write_skill(
        "second-skill",
        "description: 二号\nuser-invocable: true\naliases: [Shared_Alias]\n",
        "# Second",
    );

    let first_extras = parse_skill_extras(&first, "first-skill");
    let second_extras = parse_skill_extras(&second, "second-skill");
    let first_aliases: Vec<&str> = first_extras.aliases.iter().map(String::as_str).collect();
    let shared = normalize_skill_name("Shared_Alias");
    assert!(
        first_aliases.contains(&shared.as_str()),
        "一方未解析出 shared-alias，实际 {first_aliases:?}"
    );
    assert!(
        second_extras
            .aliases
            .iter()
            .map(|alias| normalize_skill_name(alias))
            .any(|alias| alias == shared),
        "大小写/下划线变体必须归一成同一别名（Shared_Alias → shared-alias），实际 {:?}",
        second_extras.aliases
    );
    // 两个技能都必须仍在目录里（冲突的处置发生在路由层，不是扫描层）。
    let names = scanned_names(&workspace);
    assert!(names.iter().any(|name| name == "first-skill"));
    assert!(names.iter().any(|name| name == "second-skill"));
}
