use super::*;

fn unique_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "{prefix}_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_skill(root: &Path, folder: &str, name: &str, description: &str) {
    let dir = root.join("skills").join(folder);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\n\n# Body\n"),
    )
    .unwrap();
}

#[test]
fn test_hotloader_cache_hit_and_reload() {
    let temp_dir = unique_dir("pony_test");

    let agents_md = temp_dir.join("AGENTS.md");
    fs::write(&agents_md, "# Test Rules v1\nDo not break.").unwrap();

    let hotloader = WorkspaceHotloader::new();
    // 显式注入空全局层，避免宿主机用户级指令影响断言。
    let (content, hit) = hotloader
        .resolve_constitution_with_globals(&temp_dir, &[])
        .unwrap();
    assert_eq!(content, "# Test Rules v1\nDo not break.");
    assert!(!hit);

    let (content2, hit2) = hotloader
        .resolve_constitution_with_globals(&temp_dir, &[])
        .unwrap();
    assert_eq!(content2, content);
    assert!(hit2);

    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(&agents_md, "# Test Rules v2\nUpdated.").unwrap();
    let (content3, hit3) = hotloader
        .resolve_constitution_with_globals(&temp_dir, &[])
        .unwrap();
    assert_eq!(content3, "# Test Rules v2\nUpdated.");
    assert!(!hit3);

    fs::remove_dir_all(&temp_dir).unwrap();
}

#[test]
fn test_global_homes_order_and_dedupe() {
    let home = PathBuf::from("/home/tester");
    let config = PathBuf::from("/home/tester/.config");
    let explicit = PathBuf::from("/home/tester/.config/pony-agent");

    let homes = resolve_global_agent_homes_from(Some(&explicit), Some(&config), Some(&home));
    assert_eq!(
        homes,
        vec![
            home.join(".agents"),
            home.join(".claude"),
            config.join("pony-agent"),
        ],
        "显式覆盖目录与产品根重合时只保留一次"
    );

    let from_home_only = resolve_global_agent_homes_from(None, None, Some(&home));
    assert_eq!(from_home_only.len(), 2);
    assert!(from_home_only[0].ends_with(".agents"));
    assert!(from_home_only[1].ends_with(".claude"));

    assert!(resolve_global_agent_homes_from(None, None, None).is_empty());
    assert!(
        resolve_global_agent_homes_from(Some(Path::new("")), None, None).is_empty(),
        "空环境变量不得产生兜底目录"
    );
}

#[test]
fn test_dsh_global_root_rank_is_reachable() {
    // 声明表（GlobalRootIdentity 文档）写了 `~/.dsh/skills`=500；本用例锁死该分支可达，
    // 否则「声明与实现不一致」会再次出现（PA-173 / ISSUE-20261111-007）。
    let identity = GlobalRootIdentity {
        env_home: None,
        home_dir: Some(PathBuf::from("/home/tester")),
        known: Vec::new(),
    };
    assert_eq!(identity.rank(Path::new("/home/tester/.dsh"), 0), 500);
    assert_eq!(identity.rank(Path::new("/home/tester/.agents"), 0), 510);
    assert_eq!(identity.rank(Path::new("/home/tester/.claude"), 0), 520);
    // 自定义技能根（无身份）落 450+ 兜底段：优于 `~/.dsh`、劣于产品自有根。
    assert_eq!(identity.rank(Path::new("/opt/skills-a"), 0), 450);
    assert_eq!(identity.rank(Path::new("/opt/skills-b"), 1), 451);
}

#[test]
fn test_custom_skill_dirs_parse_and_dedupe() {
    let raw = std::env::join_paths(["/a", "/a", "", "/b"]).unwrap();
    assert_eq!(
        resolve_custom_skill_dirs_from(Some(raw.as_os_str())),
        vec![PathBuf::from("/a"), PathBuf::from("/b")],
        "空项跳过、重复项按首次出现去重且保序"
    );
    assert!(resolve_custom_skill_dirs_from(None).is_empty());
}

#[test]
fn test_global_instructions_precede_project_instructions() {
    let workspace = unique_dir("pony_global_ws");
    let global_home = unique_dir("pony_global_home");
    fs::write(global_home.join("AGENTS.md"), "# Global Rules\nBe terse.").unwrap();
    fs::write(workspace.join("AGENTS.md"), "# Project Rules\nUse Rust.").unwrap();

    let hotloader = WorkspaceHotloader::new();
    let (content, hit) = hotloader
        .resolve_constitution_with_globals(&workspace, std::slice::from_ref(&global_home))
        .unwrap();

    assert!(!hit);
    assert!(
        content.contains("# Global Rules\nBe terse."),
        "全局层内容必须出现"
    );
    assert!(
        content.contains("# Project Rules\nUse Rust."),
        "项目层内容必须出现"
    );
    assert!(content.contains("Global user-level instructions"));
    assert!(content.contains("Project instructions"));
    assert!(
        content.find("Global user-level instructions").unwrap()
            < content.find("Project instructions").unwrap(),
        "全局层必须排在项目层之前（优先级更低）"
    );
    assert!(
        content.find("# Global Rules").unwrap() < content.find("# Project Rules").unwrap(),
        "项目层内容必须位于全局层内容之后"
    );

    let (cached, cached_hit) = hotloader
        .resolve_constitution_with_globals(&workspace, std::slice::from_ref(&global_home))
        .unwrap();
    assert!(cached_hit);
    assert_eq!(cached, content);

    fs::remove_dir_all(&workspace).ok();
    fs::remove_dir_all(&global_home).ok();
}

#[test]
fn test_global_only_instructions_and_global_cache_invalidation() {
    let workspace = unique_dir("pony_global_only_ws");
    let global_home = unique_dir("pony_global_only_home");
    let global_md = global_home.join("AGENTS.md");
    fs::write(&global_md, "# User Rules v1").unwrap();

    let hotloader = WorkspaceHotloader::new();
    let (content, hit) = hotloader
        .resolve_constitution_with_globals(&workspace, std::slice::from_ref(&global_home))
        .unwrap();
    assert!(!hit);
    assert!(content.contains("# User Rules v1"));
    assert!(content.contains("Global user-level instructions"));

    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(&global_md, "# User Rules v2").unwrap();
    let (content2, hit2) = hotloader
        .resolve_constitution_with_globals(&workspace, std::slice::from_ref(&global_home))
        .unwrap();
    assert!(!hit2, "全局层文件变更必须使缓存失效");
    assert!(content2.contains("# User Rules v2"));
    assert!(!content2.contains("# User Rules v1"));

    fs::remove_dir_all(&workspace).ok();
    fs::remove_dir_all(&global_home).ok();
}

#[test]
fn test_claude_compat_instruction_candidate_is_honored() {
    let workspace = unique_dir("pony_claude_ws");
    let global_home = unique_dir("pony_claude_home");
    fs::create_dir_all(global_home.join(".claude")).unwrap();
    fs::write(global_home.join(".claude/CLAUDE.md"), "# Claude Global").unwrap();

    let hotloader = WorkspaceHotloader::new();
    let (content, _) = hotloader
        .resolve_constitution_with_globals(&workspace, std::slice::from_ref(&global_home))
        .unwrap();
    assert!(content.contains("# Claude Global"));
    assert!(content.contains(".claude/CLAUDE.md"));

    fs::remove_dir_all(&workspace).ok();
    fs::remove_dir_all(&global_home).ok();
}

#[test]
fn test_scan_skills_merges_global_and_project_layers() {
    let workspace = unique_dir("pony_skill_ws");
    let global_home = unique_dir("pony_skill_home");
    write_skill(&global_home, "global-one", "global-one", "A global skill");
    let project_skill_dir = workspace.join(".agents").join("skills");
    fs::create_dir_all(project_skill_dir.join("project-one")).unwrap();
    fs::write(
        project_skill_dir.join("project-one").join("SKILL.md"),
        "---\nname: project-one\ndescription: A project skill\n---\n\n# Body\n",
    )
    .unwrap();

    let hotloader = WorkspaceHotloader::new();
    let (skills, hit) = hotloader.scan_skills_with_globals(&workspace, std::slice::from_ref(&global_home));

    assert!(!hit);
    assert_eq!(skills.len(), 2);
    let by_name = |target: &str| {
        skills
            .iter()
            .find(|skill| skill.name == target)
            .unwrap_or_else(|| panic!("missing skill {target}"))
    };
    assert_eq!(by_name("global-one").scope, AgentScope::Global);
    assert_eq!(by_name("project-one").scope, AgentScope::Project);

    let (again, hit_again) =
        hotloader.scan_skills_with_globals(&workspace, std::slice::from_ref(&global_home));
    assert!(hit_again, "未变更时第二次扫描必须命中缓存");
    assert_eq!(again, skills);

    fs::remove_dir_all(&workspace).ok();
    fs::remove_dir_all(&global_home).ok();
}

#[test]
fn test_project_skill_overrides_global_skill_with_same_folder_name() {
    let workspace = unique_dir("pony_override_ws");
    let global_home = unique_dir("pony_override_home");
    write_skill(&global_home, "review", "review", "Global review skill");
    let project_skill_dir = workspace.join(".agents").join("skills").join("review");
    fs::create_dir_all(&project_skill_dir).unwrap();
    fs::write(
        project_skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Project review skill\n---\n\n# Body\n",
    )
    .unwrap();

    let hotloader = WorkspaceHotloader::new();
    let (skills, _) = hotloader.scan_skills_with_globals(&workspace, std::slice::from_ref(&global_home));

    assert_eq!(skills.len(), 1, "同名技能只保留一个");
    assert_eq!(skills[0].description, "Project review skill");
    assert_eq!(skills[0].scope, AgentScope::Project);

    fs::remove_dir_all(&workspace).ok();
    fs::remove_dir_all(&global_home).ok();
}

#[test]
fn test_prompt_prefix_labels_skill_scope() {
    let hotloader = WorkspaceHotloader::new();
    let prefix = hotloader.build_cached_prompt_prefix(
        Some("rules"),
        &[HotloadedSkill {
            name: "audit".to_string(),
            description: "audit things".to_string(),
            user_invocable: true,
            allowed_tools: Vec::new(),
            path: PathBuf::from("/tmp/skills/audit/SKILL.md"),
            fingerprint: FileFingerprint {
                path: PathBuf::from("/tmp/skills/audit/SKILL.md"),
                mtime: None,
                file_size: 10,
                content_hash: 7,
            },
            scope: AgentScope::Global,
            rank: 0,
            disable_model_invocation: false,
            model_invocable: true,
        }],
    );
    assert!(prefix.contains("- `audit` [global]: audit things"));
}

#[test]
fn test_yaml_frontmatter_parsing() {
    let sample = r#"---
name: awesome-skill
description: Comprehensive auditing tool for code.
user-invocable: false
allowed-tools: Bash, Read
---

# Details
"#;
    let (name, desc, user_invocable, tools, disable_model_invocation, model_invocable) =
        parse_skill_metadata(sample, "fallback");
    assert_eq!(name, "awesome-skill");
    assert_eq!(desc, "Comprehensive auditing tool for code.");
    assert!(!user_invocable);
    assert_eq!(tools, vec!["Bash", "Read"]);
    assert!(!disable_model_invocation);
    assert!(model_invocable);
}

#[test]
fn l3_m8_epoch_compaction_and_turn0_to_turn1_replay_align_with_prefix_freeze() {
    let dir = unique_dir("l3_m8_epoch");
    let agents_md = dir.join("AGENTS.md");
    fs::write(&agents_md, "rule v1").unwrap();
    let loader = WorkspaceHotloader::new();
    let sid = "l3-m8-epoch-session";

    let (p0, d0) = loader.resolve_session_prompt_context_with_budget_and_catalog_for_epoch(
        sid, 0, None, &dir, &[], InstructionBudget::default(), SkillCatalogBudget::default(), None,
    );
    assert!(p0.contains("rule v1"));
    assert!(d0.is_none());

    fs::write(&agents_md, "rule v2").unwrap();
    let (p1, d1) = loader.resolve_session_prompt_context_with_budget_and_catalog_for_epoch(
        sid, 1, None, &dir, &[], InstructionBudget::default(), SkillCatalogBudget::default(), None,
    );
    assert_eq!(p1, p0, "Turn 1 must replay Turn 0 baseline");
    assert!(d1.as_deref().unwrap_or("").contains("constitution/rules updated"));

    let (p2, d2) = loader.resolve_session_prompt_context_with_budget_and_catalog_for_epoch(
        sid, 2, Some("compact-turn-1"), &dir, &[], InstructionBudget::default(), SkillCatalogBudget::default(), None,
    );
    assert!(p2.contains("rule v2"));
    assert!(d2.is_none(), "compaction refresh must clear stale delta notice");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn l3_m9_non_model_invocable_skill_never_emits_false_removed_notice() {
    let dir = unique_dir("l3_m9_hidden");
    let hidden_dir = dir.join(".agents/skills/hidden-tool");
    let visible_dir = dir.join(".agents/skills/visible-tool");
    fs::create_dir_all(&hidden_dir).unwrap();
    fs::create_dir_all(&visible_dir).unwrap();
    fs::write(
        hidden_dir.join("SKILL.md"),
        "---\nname: hidden-tool\ndescription: user only\ndisable-model-invocation: true\n---\nbody\n",
    )
    .unwrap();
    fs::write(
        visible_dir.join("SKILL.md"),
        "---\nname: visible-tool\ndescription: visible\n---\nbody\n",
    )
    .unwrap();

    let loader = WorkspaceHotloader::new();
    let sid = "l3-m9-hidden-session";
    let _ = loader.resolve_session_prompt_context_with_budget_and_catalog_for_epoch(
        sid, 0, None, &dir, &[], InstructionBudget::default(), SkillCatalogBudget::default(), None,
    );

    // Add another model-invocable skill mid-session so skills_changed == true
    let extra_dir = dir.join(".agents/skills/extra-tool");
    fs::create_dir_all(&extra_dir).unwrap();
    fs::write(
        extra_dir.join("SKILL.md"),
        "---\nname: extra-tool\ndescription: extra\n---\nbody\n",
    )
    .unwrap();

    let (_p1, d1) = loader.resolve_session_prompt_context_with_budget_and_catalog_for_epoch(
        sid, 1, None, &dir, &[], InstructionBudget::default(), SkillCatalogBudget::default(), None,
    );
    let notice = d1.expect("added visible skill should emit delta notice");
    assert!(notice.contains("extra-tool"), "notice={notice}");
    assert!(!notice.contains("Removed skills"), "hidden skill must not emit Removed skills: {notice}");
    assert!(!notice.contains("hidden-tool"), "hidden skill must not leak into delta notice: {notice}");
    let _ = fs::remove_dir_all(&dir);
}

/// B234：有界读取恰好读满上限、末尾切裂多字节字符时，候选仍须可用。
///
/// 旧实现只在 `bytes.len() > max_bytes` 时回退字符边界；`take(limit)` 读满即
/// `bytes.len() == limit`，末尾残缺序列被原样交给 `String::from_utf8` → 失败 →
/// 技能被静默丢弃（`omitted skill:<name> (NotAFile)`）→ `skill_load` 报 `unknown_skill`。
#[test]
fn test_compute_bounded_keeps_multibyte_prefix_split_by_limit() {
    let dir = unique_dir("pony_fp_split");
    let path = dir.join("SKILL.md");
    let mut content = String::from("---\nname: split-multibyte\ndescription: b234\n---\n\n");
    // 调整前缀长度，使 `SKILL_FRONTMATTER_READ_LIMIT` 落在 3 字节字符 `中` 的中间。
    while content.len() < SKILL_FRONTMATTER_READ_LIMIT
        && (SKILL_FRONTMATTER_READ_LIMIT - content.len()).is_multiple_of(3)
    {
        content.push(' ');
    }
    content.push_str(&"中".repeat(SKILL_FRONTMATTER_READ_LIMIT / 3 + 64));
    assert!(content.len() > SKILL_FRONTMATTER_READ_LIMIT);
    assert!(
        std::str::from_utf8(&content.as_bytes()[..SKILL_FRONTMATTER_READ_LIMIT]).is_err(),
        "前置条件：上限边界必须切裂多字节字符（否则测不到 B234）"
    );
    fs::write(&path, &content).unwrap();

    let (fingerprint, prefix) =
        FileFingerprint::compute_bounded(&path, SKILL_FRONTMATTER_READ_LIMIT)
            .expect("B234：切裂多字节字符的有界前缀不得导致整份候选被丢弃");
    // 指纹仍记录真实大小；正文只保留不越过上限的合法前缀。
    assert_eq!(fingerprint.file_size, content.len() as u64);
    assert!(!prefix.is_empty());
    assert!(prefix.len() <= SKILL_FRONTMATTER_READ_LIMIT);
    assert!(
        prefix.len() + 3 > SKILL_FRONTMATTER_READ_LIMIT,
        "最多只允许回退一个残缺字符，实际前缀 {} 字节",
        prefix.len()
    );
    assert!(
        content.as_bytes().starts_with(prefix.as_bytes()),
        "返回的正文必须是原文件前缀"
    );
    let (name, ..) = parse_skill_metadata(&prefix, "fallback");
    assert_eq!(name, "split-multibyte", "回退后 frontmatter 仍须可解析");

    fs::remove_dir_all(&dir).unwrap();
}

/// B234 反向门：前缀**内部**出现非法字节序列仍须 fail-closed，
/// 不得因为「尾部可能被截断」而把二进制/损坏文件当技能候选接受。
#[test]
fn test_compute_bounded_rejects_invalid_utf8_inside_prefix() {
    let dir = unique_dir("pony_fp_invalid");
    let path = dir.join("SKILL.md");
    let mut bytes = vec![b'a'; 128];
    bytes.push(0xFF);
    bytes.extend(vec![b'b'; SKILL_FRONTMATTER_READ_LIMIT + 64]);
    fs::write(&path, &bytes).unwrap();

    assert!(
        FileFingerprint::compute_bounded(&path, SKILL_FRONTMATTER_READ_LIMIT).is_none(),
        "内部非法 UTF-8 不得被当作「截断产物」接受（保持既有 fail-closed 语义）"
    );

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn test_session_kv_cache_preservation_on_mid_turn_edit() {
    let temp_dir = unique_dir("pony_session");

    let agents_md = temp_dir.join("AGENTS.md");
    fs::write(&agents_md, "# Baseline Rules").unwrap();

    let hotloader = WorkspaceHotloader::new();
    let session_id = "session_123";

    // 第 1 轮交互：创建基线
    let (prefix_turn_1, notice_turn_1) =
        hotloader.resolve_session_prompt_context_with_globals(session_id, 1, &temp_dir, &[]);
    assert!(prefix_turn_1.contains("# Baseline Rules"));
    assert!(notice_turn_1.is_none());

    // 用户在第 2 轮中途修改了 AGENTS.md 宪法文件
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(&agents_md, "# Modified Mid-Session Rules").unwrap();

    // 第 2 轮交互：静态前缀必须保持不变（KV-Cache 命中保护！），变动以增量 notice 输出
    let (prefix_turn_2, notice_turn_2) =
        hotloader.resolve_session_prompt_context_with_globals(session_id, 2, &temp_dir, &[]);
    assert_eq!(
        prefix_turn_1, prefix_turn_2,
        "头部静态前缀必须严格相等，确保 KV Cache 不被冲刷！"
    );
    assert!(notice_turn_2.is_some());
    assert!(notice_turn_2
        .unwrap()
        .contains("constitution/rules updated"));

    fs::remove_dir_all(&temp_dir).unwrap();
}

/// C6（L3-B #11）：基线未命中通知**只进结构化日志**，不得注入模型可见请求体。
///
/// 反例（修正前）：进程重启后 `turn_count > 1` 会把
/// `Notice: Session baseline was not retained …` 作为 `delta_notice` 返回，由
/// `context.rs` 追加进 volatile 段 ⇒ 同一份落盘会话两次恢复的请求体不逐字相同。
#[test]
fn test_session_baseline_miss_never_injects_prompt_notice() {
    let temp_dir = unique_dir("pony_session_baseline_notice");
    fs::write(temp_dir.join("AGENTS.md"), "# Baseline Rules").unwrap();

    // 第 1 轮：固化基线，无通知。
    let hotloader = WorkspaceHotloader::new();
    let (_, notice_turn_1) = hotloader.resolve_session_prompt_context_with_globals(
        "session_baseline_notice",
        1,
        &temp_dir,
        &[],
    );
    assert!(notice_turn_1.is_none(), "首轮固化基线不产生通知");

    // "进程重启"：全新 hotloader（进程内基线缓存为空）+ turn_count > 1。
    let restarted = WorkspaceHotloader::new();
    let (prefix_turn_2, notice_turn_2) = restarted
        .resolve_session_prompt_context_with_globals(
            "session_baseline_notice",
            2,
            &temp_dir,
            &[],
        );
    assert!(
        notice_turn_2.is_none(),
        "基线未命中通知不得注入请求体（C6 幂等），实际 = {notice_turn_2:?}"
    );
    // 前缀仍按当前事实重新固化（通知移除不等于能力丢失）。
    assert!(prefix_turn_2.contains("# Baseline Rules"));

    fs::remove_dir_all(&temp_dir).unwrap();
}

// ============================================================
// B142 / item-5：宪法预算裁决的结构化报告（ConstitutionBudgetReport）
// ============================================================

/// 构造一层合成宪法（不碰文件系统；预算渲染只依赖内容与快照的 oversized 标记）。
fn synthetic_layer(scope: AgentScope, name: &str, content: &str) -> ConstitutionLayer {
    ConstitutionLayer {
        scope,
        source_path: PathBuf::from(name),
        content: content.to_string(),
        fingerprint: FileFingerprint {
            path: PathBuf::from(name),
            mtime: None,
            file_size: content.len() as u64,
            content_hash: fnv1a_hash(content.as_bytes()),
        },
    }
}

/// 构造与层一一对应的来源快照（`oversized` 由调用方指定）。
fn synthetic_snapshot(
    scope: AgentScope,
    name: &str,
    content: &str,
    oversized: bool,
) -> ConstitutionSourceSnapshot {
    ConstitutionSourceSnapshot {
        scope,
        path: PathBuf::from(name),
        mtime: None,
        file_size: content.len() as u64,
        read_ok: true,
        oversized,
        content: content.to_string(),
        content_hash: fnv1a_hash(content.as_bytes()),
    }
}

/// 默认预算、无重复：报告必须为空（不得凭空产生省略记录）。
#[test]
fn constitution_report_is_empty_when_nothing_is_decided() {
    let layers = vec![
        synthetic_layer(AgentScope::Global, "global.md", "# Global\nrule A"),
        synthetic_layer(AgentScope::Project, "project.md", "# Project\nrule B"),
    ];
    let snapshots = vec![
        synthetic_snapshot(AgentScope::Global, "global.md", "# Global\nrule A", false),
        synthetic_snapshot(AgentScope::Project, "project.md", "# Project\nrule B", false),
    ];

    let (text, report) =
        render_constitution_with_budget(&snapshots, layers, InstructionBudget::default().max_bytes);
    assert!(text.contains("rule A") && text.contains("rule B"));
    assert!(
        report.is_empty(),
        "默认预算下不应有任何省略/截断记录，实际：{report:?}"
    );
}

/// 跨层同文去重必须被结构化记账（历史行为不产生文本标记 → 观测面曾完全不可见）。
#[test]
fn constitution_report_records_duplicate_layers() {
    let same = "# Rules\nsame body";
    let layers = vec![
        synthetic_layer(AgentScope::Global, "global.md", same),
        synthetic_layer(AgentScope::Project, "project.md", same),
    ];
    let snapshots = vec![
        synthetic_snapshot(AgentScope::Global, "global.md", same, false),
        synthetic_snapshot(AgentScope::Project, "project.md", same, false),
    ];

    let (text, report) =
        render_constitution_with_budget(&snapshots, layers, InstructionBudget::default().max_bytes);
    assert_eq!(text.matches("same body").count(), 1, "同文只应保留一份");
    assert_eq!(
        report.omitted,
        vec![OmittedConstitutionLayer {
            path: PathBuf::from("global.md"),
            reason: ConstitutionOmissionReason::DuplicateContent,
        }],
        "被去重丢弃的层必须记账（且只记被丢弃的那一层）"
    );
    assert!(report.truncated.is_none() && !report.clamped);
}

/// 预算不足时逐层省略必须记账为 `BudgetExceeded`，且文本严格不超预算。
#[test]
fn constitution_report_records_budget_omissions() {
    let long_a = format!("# A\n{}", "a".repeat(200));
    let long_b = format!("# B\n{}", "b".repeat(200));
    let layers = vec![
        synthetic_layer(AgentScope::Global, "global.md", &long_a),
        synthetic_layer(AgentScope::Project, "project.md", &long_b),
    ];
    let snapshots = vec![
        synthetic_snapshot(AgentScope::Global, "global.md", &long_a, false),
        synthetic_snapshot(AgentScope::Project, "project.md", &long_b, false),
    ];

    let budget_bytes = 120usize;
    let (text, report) = render_constitution_with_budget(&snapshots, layers, budget_bytes);
    assert!(
        text.len() <= budget_bytes,
        "渲染文本必须严格落在预算内：{} > {budget_bytes}",
        text.len()
    );
    assert!(
        report
            .omitted
            .iter()
            .any(|entry| entry.reason == ConstitutionOmissionReason::BudgetExceeded),
        "超预算被省略的层必须记账为 budget_exceeded，实际：{report:?}"
    );
    assert!(
        text.contains("omitted "),
        "模型可见文本仍须保留既有的 omitted 标记（报告不改行为）"
    );
}

/// 最高优先级层超限时记录截断账：原始字节、保留字节与路径可核对。
#[test]
fn constitution_report_records_top_layer_truncation() {
    let long = format!("# Project\n{}", "x".repeat(600));
    let layers = vec![synthetic_layer(AgentScope::Project, "project.md", &long)];
    let snapshots = vec![synthetic_snapshot(
        AgentScope::Project,
        "project.md",
        &long,
        true,
    )];

    let budget_bytes = 200usize;
    let (text, report) = render_constitution_with_budget(&snapshots, layers, budget_bytes);
    assert!(text.len() <= budget_bytes, "渲染文本必须落在预算内");
    let truncated = report
        .truncated
        .expect("最高优先级层放不下时必须产生截断记录");
    assert_eq!(truncated.path, PathBuf::from("project.md"));
    assert_eq!(truncated.original_bytes, long.len());
    assert!(
        truncated.included_bytes < truncated.original_bytes,
        "保留字节必须小于原始字节（{} vs {}）",
        truncated.included_bytes,
        truncated.original_bytes
    );
    assert!(text.contains("truncated project.md"), "模型可见文本仍须保留截断标记");
}

#[test]
fn session_baseline_and_request_header_survive_instance_restart() {
    let root = std::env::temp_dir().join(format!(
        "hotloader-persist-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
    ));
    let workspace = root.join("ws");
    let cache_dir = root.join("baselines");
    fs::create_dir_all(&workspace).expect("create workspace");
    fs::write(workspace.join("AGENTS.md"), "# Stable Policy v1").expect("write AGENTS.md");

    let loader1 = WorkspaceHotloader::with_persistence_dir(Some(cache_dir.clone()));
    let (prefix1, notice1) = loader1.resolve_session_prompt_context_with_budget_and_catalog(
        "sess-restart",
        1,
        &workspace,
        &[],
        InstructionBudget::default(),
        SkillCatalogBudget::unlimited(),
    );
    assert!(notice1.is_none());
    let h1 = loader1.freeze_or_load_request_header(
        &workspace,
        "sess-restart",
        &SessionRequestHeaderSnapshot {
            model: "deepseek-chat".to_string(),
            protocol: "openai-completions".to_string(),
            tool_names: vec!["Read".to_string(), "Bash".to_string()],
        },
    );
    assert_eq!(h1.tool_names.len(), 2);

    // 模拟重启并修改磁盘 AGENTS.md
    fs::write(workspace.join("AGENTS.md"), "# Modified Policy v2").expect("update AGENTS.md");
    let loader2 = WorkspaceHotloader::with_persistence_dir(Some(cache_dir));
    let (prefix2, notice2) = loader2.resolve_session_prompt_context_with_budget_and_catalog(
        "sess-restart",
        2,
        &workspace,
        &[],
        InstructionBudget::default(),
        SkillCatalogBudget::unlimited(),
    );
    assert_eq!(
        prefix1, prefix2,
        "跨进程重启后第 2 轮仍应命中持久化基线，头部前缀字节级一致"
    );
    assert!(notice2.is_some(), "工作区变更应通过 delta notice 上报");
    let h2 = loader2.freeze_or_load_request_header(
        &workspace,
        "sess-restart",
        &SessionRequestHeaderSnapshot {
            model: "other-model".to_string(),
            protocol: "openai-completions".to_string(),
            tool_names: vec!["Read".to_string()],
        },
    );
    assert_eq!(h2, h1, "首轮请求头快照跨重启应冻结保持一致");
    let _ = fs::remove_dir_all(&root);
}
