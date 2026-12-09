//! L2-T 契约红相（P2）：真实 `SKILL.md` 别名冲突 → 手势解析全弃 + conflicts 非空。
//!
//! 契约来源：`.dev-team/design-skill-invocation.md` §2 D6（归一/别名冲突一律弃用并记录）
//! + Lead P2 放行指令。
//!
//! 为什么独立成文件：本用例依赖 P2 的 `parse_skill_extras`，与 P1 手势用例分文件可让 P1 的
//! 绿/红信号不被 P2 实现进度污染（P1 文件保持只依赖 P1 API）。
//!
//! 依赖 API（P2，暂缺 ⇒ 编译期红）：
//! ```text
//! pony_tools::workspace_hotloader::parse_skill_extras(content: &str, name: &str) -> SkillExtras
//!   // SkillExtras { aliases: Vec<String>, when_to_use: Option<String>, warnings: Vec<String> }
//! ```

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use pony_agent_core::agent::skill_invocation::{
    scan_skill_gestures, MessageSource, SkillGestureCandidate,
};
use pony_agent_core::agent::workspace_hotloader::parse_skill_extras;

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
        let path = std::env::temp_dir().join(format!("pony_alias_{prefix}_{nanos}_{seq}"));
        fs::create_dir_all(&path).expect("create temp workspace");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// 写入技能并返回 `SKILL.md` 全文。
    fn write_skill(&self, name: &str, aliases_line: &str, body: &str) -> String {
        let skill_dir = self.path.join(".agents").join("skills").join(name);
        fs::create_dir_all(&skill_dir).expect("create skill dir");
        let content = format!(
            "---\ndescription: {name} 测试技能\nuser-invocable: true\n{aliases_line}---\n\n{body}\n"
        );
        fs::write(skill_dir.join("SKILL.md"), &content).expect("write SKILL.md");
        content
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn alias_conflict_across_real_skill_files_drops_both() {
    let workspace = TempWorkspace::new("conflict");
    let first = workspace.write_skill("first-skill", "aliases: [shared-alias]\n", "# First");
    let second = workspace.write_skill("second-skill", "aliases: [Shared_Alias]\n", "# Second");

    let first_extras = parse_skill_extras(&first, "first-skill");
    let second_extras = parse_skill_extras(&second, "second-skill");

    let first_aliases: Vec<&str> = first_extras.aliases.iter().map(String::as_str).collect();
    let second_aliases: Vec<&str> = second_extras.aliases.iter().map(String::as_str).collect();
    assert!(
        first_aliases.contains(&"shared-alias"),
        "first-skill 未解析出 shared-alias，实际 {first_aliases:?}"
    );
    assert!(
        second_aliases.contains(&"shared-alias"),
        "second-skill 的 Shared_Alias 未归一到 shared-alias，实际 {second_aliases:?}"
    );

    let candidates = vec![
        SkillGestureCandidate {
            name: "first-skill",
            model_invocable: true,
            user_invocable: true,
            aliases: &first_aliases,
        },
        SkillGestureCandidate {
            name: "second-skill",
            model_invocable: true,
            user_invocable: true,
            aliases: &second_aliases,
        },
    ];
    let scan = scan_skill_gestures(MessageSource::User, "用 /shared-alias 干活", &candidates);
    assert!(
        scan.matched.is_empty(),
        "真实文件级别名冲突必须全弃（不许点 A 载 B），实际 {:?}",
        scan.matched
    );
    assert!(
        !scan.conflicts.is_empty(),
        "真实文件级别名冲突必须记录冲突名单（skill/alias_conflict 告警的来源）"
    );
    let conflicts = scan.conflicts.join(",");
    assert!(
        conflicts.contains("first-skill") && conflicts.contains("second-skill"),
        "冲突名单必须点名双方，实际 {:?}",
        scan.conflicts
    );
}

#[test]
fn unambiguous_alias_still_resolves_after_parse() {
    // 正样本对照：只有一个技能声明该别名时，必须正常解析（避免"为消除冲突而一刀切禁用别名"）。
    let workspace = TempWorkspace::new("single");
    let content = workspace.write_skill("solo-skill", "aliases: [dt]\n", "# Solo");
    let extras = parse_skill_extras(&content, "solo-skill");
    let aliases: Vec<&str> = extras.aliases.iter().map(String::as_str).collect();
    let candidates = vec![SkillGestureCandidate {
        name: "solo-skill",
        model_invocable: true,
        user_invocable: true,
        aliases: &aliases,
    }];
    let scan = scan_skill_gestures(MessageSource::User, "用 /dt 跑一遍", &candidates);
    assert_eq!(
        scan.matched,
        vec!["solo-skill".to_string()],
        "唯一别名必须正常命中"
    );
    assert!(scan.conflicts.is_empty(), "无冲突时不得记录冲突");
}
