//! 2027-01-02：TUI header 工作区标签后追加 `:<当前分支>`（ADR `2027-01-02-tui-header-git-branch`）。
//!
//! 覆盖 AC2 纯文件探测（普通仓库 / 含 `/` 分支 / detached / `.git` 文件 worktree 相对与绝对
//! gitdir / 仓库子目录 / 非 git 目录 / 坏 HEAD）与 AC1/AC3/AC4 渲染/状态刷新/宽度布局。

use super::git_branch::{detect_git_branch, GIT_BRANCH_REFRESH_MS};
use super::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 自清理临时目录：测试结束（含 panic）时 Drop 删除，避免在 /tmp 留垃圾。
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "pony-tui-git-branch-{}-{}-{}",
            std::process::id(),
            tag,
            seq
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent dir");
    }
    std::fs::write(path, content).expect("write fixture file");
}

/// 普通仓库夹具：`<root>/workspace/.git/HEAD` 写入给定内容。
fn repo_with_head(tag: &str, head: &str) -> TempDir {
    let dir = TempDir::new(tag);
    write(&dir.path().join("workspace/.git/HEAD"), head);
    dir
}

#[test]
fn normal_git_dir_reads_branch_from_head() {
    let repo = repo_with_head("normal", "ref: refs/heads/main\n");
    assert_eq!(
        detect_git_branch(&repo.path().join("workspace")).as_deref(),
        Some("main")
    );
}

#[test]
fn branch_name_with_slash_is_kept_intact() {
    let repo = repo_with_head("slash", "ref: refs/heads/feat/x\n");
    assert_eq!(
        detect_git_branch(&repo.path().join("workspace")).as_deref(),
        Some("feat/x")
    );
}

#[test]
fn branch_name_is_trimmed() {
    let repo = repo_with_head("trim", "  ref:   refs/heads/release/2027-01  \r\n");
    assert_eq!(
        detect_git_branch(&repo.path().join("workspace")).as_deref(),
        Some("release/2027-01")
    );
}

#[test]
fn detached_head_returns_seven_char_short_hash() {
    let sha1 = "0123456789abcdef0123456789abcdef01234567";
    let repo = repo_with_head("detached40", &format!("{sha1}\n"));
    assert_eq!(
        detect_git_branch(&repo.path().join("workspace")).as_deref(),
        Some("0123456")
    );

    let sha256 = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    let repo64 = repo_with_head("detached64", &format!("{sha256}\n"));
    assert_eq!(
        detect_git_branch(&repo64.path().join("workspace")).as_deref(),
        Some("abcdef0")
    );
}

#[test]
fn git_file_worktree_relative_gitdir_is_resolved_from_dot_git_parent() {
    let root = TempDir::new("worktree-rel");
    // `<root>/mainrepo/.git/worktrees/wt/HEAD`，`<root>/workspace/.git` 文件用相对路径指向它。
    write(
        &root.path().join("mainrepo/.git/worktrees/wt/HEAD"),
        "ref: refs/heads/wt-branch\n",
    );
    write(
        &root.path().join("workspace/.git"),
        "gitdir: ../mainrepo/.git/worktrees/wt\n",
    );
    assert_eq!(
        detect_git_branch(&root.path().join("workspace")).as_deref(),
        Some("wt-branch")
    );
}

#[test]
fn git_file_worktree_absolute_gitdir_is_supported() {
    let root = TempDir::new("worktree-abs");
    let gitdir = root.path().join("elsewhere/gitdir");
    write(&gitdir.join("HEAD"), "ref: refs/heads/abs-branch\n");
    write(
        &root.path().join("workspace/.git"),
        &format!("gitdir: {}\n", gitdir.display()),
    );
    assert_eq!(
        detect_git_branch(&root.path().join("workspace")).as_deref(),
        Some("abs-branch")
    );
}

#[test]
fn subdirectory_workspace_finds_enclosing_repo() {
    let repo = repo_with_head("subdir", "ref: refs/heads/main\n");
    let nested = repo.path().join("workspace/crates/app/src");
    std::fs::create_dir_all(&nested).expect("create nested workspace dir");
    assert_eq!(detect_git_branch(&nested).as_deref(), Some("main"));
}

#[test]
fn non_git_directory_returns_none() {
    let dir = TempDir::new("no-git");
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(&ws).expect("create workspace dir");
    assert_eq!(detect_git_branch(&ws), None);
}

#[test]
fn unreadable_or_invalid_head_returns_none() {
    // `.git` 目录存在但没有 HEAD。
    let missing_head = TempDir::new("missing-head");
    std::fs::create_dir_all(missing_head.path().join("workspace/.git"))
        .expect("create bare .git dir");
    assert_eq!(
        detect_git_branch(&missing_head.path().join("workspace")),
        None
    );

    // 非法内容 / 空内容 / 非 heads 引用 / 长度不对的 hex / 多行残留 / 空白或控制字符
    // 均视为无有效内容（fail-closed）。
    for (tag, head) in [
        ("empty", ""),
        ("garbage", "not-a-valid-head\n"),
        ("tag-ref", "ref: refs/tags/v1.0.0\n"),
        ("short-hex", "0123456789abcdef\n"),
        ("multiline-ref", "ref: refs/heads/main\nextra\n"),
        ("branch-with-space", "ref: refs/heads/feat x\n"),
        ("branch-with-control", "ref: refs/heads/feat\u{0007}x\n"),
    ] {
        let repo = repo_with_head(tag, head);
        assert_eq!(
            detect_git_branch(&repo.path().join("workspace")),
            None,
            "坏 HEAD `{head:?}` 应返回 None"
        );
    }

    // `.git` 文件缺 `gitdir:` 行，或指针指向不存在的目录。
    let bad_pointer = TempDir::new("bad-pointer");
    write(
        &bad_pointer.path().join("workspace/.git"),
        "not a pointer\n",
    );
    assert_eq!(
        detect_git_branch(&bad_pointer.path().join("workspace")),
        None
    );
    write(
        &bad_pointer.path().join("workspace/.git"),
        "gitdir: ../does-not-exist\n",
    );
    assert_eq!(
        detect_git_branch(&bad_pointer.path().join("workspace")),
        None
    );
}

#[test]
fn tui_state_refresh_tracks_workspace_branch_changes() {
    let repo = repo_with_head("state-refresh", "ref: refs/heads/main\n");
    let mut state = TuiState::default();
    state.workspace = repo.path().join("workspace");
    assert_eq!(state.git_branch, None, "Default 起步必须是 None");

    assert!(
        state.refresh_git_branch(),
        "首次读取从 None 变为 Some ⇒ 应报告变化以触发重绘"
    );
    assert_eq!(state.git_branch.as_deref(), Some("main"));
    assert!(
        !state.refresh_git_branch(),
        "分支未变 ⇒ 不得报告变化（不引入额外重绘）"
    );

    // 模拟 `git checkout`：事件循环下一轮周期重读必须跟上。
    write(
        &state.workspace.join(".git/HEAD"),
        "ref: refs/heads/next-branch\n",
    );
    assert!(state.refresh_git_branch(), "分支切换后重读应报告变化");
    assert_eq!(state.git_branch.as_deref(), Some("next-branch"));

    // 切到非 git 目录：清空为 None 且不 panic。
    let plain = TempDir::new("state-nogit");
    state.workspace = plain.path().join("workspace");
    std::fs::create_dir_all(&state.workspace).expect("create workspace dir");
    assert!(state.refresh_git_branch(), "Some → None 也是变化");
    assert_eq!(state.git_branch, None);
    assert!(!state.refresh_git_branch());
}

#[test]
fn git_branch_refresh_interval_is_within_two_seconds() {
    assert!(
        GIT_BRANCH_REFRESH_MS > 0 && GIT_BRANCH_REFRESH_MS <= 2_000,
        "事件循环分支重读周期必须 ≤2000ms，实际 {GIT_BRANCH_REFRESH_MS}ms"
    );
}

/// 从 ratatui Buffer 提取首行（跳过宽字符续格，避免 CJK 字间出现伪空格）。
fn header_row(state: &mut TuiState, width: u16) -> String {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let backend = TestBackend::new(width, 24);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal
        .draw(|f| crate::tui::ui(f, state))
        .expect("draw frame");
    let buf = terminal.backend().buffer();
    let mut row = String::new();
    let mut skip_next = false;
    for x in 0..buf.area.width {
        if skip_next {
            skip_next = false;
            continue;
        }
        let sym = buf[(x, 0)].symbol();
        row.push_str(sym);
        if crate::tui::str_width(sym) >= 2 {
            skip_next = true;
        }
    }
    row
}

/// 夹具状态：workspace 目录名固定为 `workspace`（home_dir=None ⇒ 标签就是目录名）。
fn header_state(workspace: &Path, branch: Option<&str>) -> TuiState {
    let mut state = TuiState::default();
    state.workspace = workspace.to_path_buf();
    state.home_dir = None;
    state.git_branch = branch.map(str::to_string);
    state
}

fn workspace_fixture(tag: &str) -> (TempDir, PathBuf) {
    let dir = TempDir::new(tag);
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(&ws).expect("create workspace dir");
    (dir, ws)
}

#[test]
fn header_renders_branch_suffix_and_no_branch_matches_old_output() {
    let (_dir, ws) = workspace_fixture("render-branch");

    let mut with_branch = header_state(&ws, Some("main"));
    let row = header_row(&mut with_branch, 100);
    // 黄金行：宽度 100 ⇒ content_w=94、x=3，右槽为空 ⇒ 尾部全是填充空白。
    assert_eq!(
        row.trim_end(),
        "   PONY  ·  workspace:main",
        "header 应为 `PONY  ·  workspace:main`，实际 = {row:?}"
    );

    let mut without_branch = header_state(&ws, None);
    let baseline = header_row(&mut without_branch, 100);
    assert_eq!(
        baseline.trim_end(),
        "   PONY  ·  workspace",
        "无分支 header 必须与改动前逐字节一致"
    );
    assert!(
        !baseline.contains(':'),
        "无分支时整行不得出现 `:`，实际 = {baseline:?}"
    );
}

#[test]
fn header_keeps_slash_branch_untruncated() {
    let (_dir, ws) = workspace_fixture("render-slash");
    let mut state = header_state(&ws, Some("feat/x"));
    let row = header_row(&mut state, 100);
    assert!(
        row.contains("PONY  ·  workspace:feat/x"),
        "含 `/` 的分支必须原样显示，实际 = {row:?}"
    );
}

#[test]
fn minimal_suffix_keeps_branch_before_it_and_width_accounts_both() {
    let (_dir, ws) = workspace_fixture("render-minimal");
    let minimal_state = |branch: Option<&str>| {
        let mut state = header_state(&ws, branch);
        state.harness_mode = Some(pony_agent_core::agent::harness_mode::HarnessMode::Minimal);
        // 造出右槽指标：右槽对齐列可验证 left_w 是否计入「分支 + MINIMAL 后缀」。
        state.last_context_tokens = 50_000;
        state.context_window_tokens = 200_000;
        state
    };

    let mut with_branch = minimal_state(Some("main"));
    let row = header_row(&mut with_branch, 100);
    assert!(
        row.contains("PONY  ·  workspace:main  ·  MINIMAL"),
        "分支必须紧贴工作区标签且位于 MINIMAL 后缀之前，实际 = {row:?}"
    );
    let right_meta = header_metrics_text(&with_branch);
    assert!(
        row.contains(&right_meta),
        "MINIMAL + 分支下右槽指标必须完整可见，实际 = {row:?}"
    );
    assert_eq!(
        str_width(row.trim_end()),
        3 + 94,
        "右槽必须贴紧内容右缘（left_w 计入分支与 MINIMAL），实际 = {row:?}"
    );

    let mut without_branch = minimal_state(None);
    let baseline = header_row(&mut without_branch, 100);
    assert!(
        baseline.contains("PONY  ·  workspace  ·  MINIMAL"),
        "无分支时 MINIMAL 标签保持旧形态，实际 = {baseline:?}"
    );
    assert!(
        !baseline.contains(':'),
        "无分支 MINIMAL 行不得出现 `:`，实际 = {baseline:?}"
    );
    assert_eq!(str_width(baseline.trim_end()), 3 + 94);
}

#[test]
fn header_branch_width_is_counted_in_all_three_layout_tiers() {
    let (_dir, ws) = workspace_fixture("render-tiers");
    let with_metrics = |branch: Option<&str>| {
        let mut state = header_state(&ws, branch);
        // 造出右槽指标（上下文段）以驱动三档布局分支。
        state.last_context_tokens = 50_000;
        state.context_window_tokens = 200_000;
        state
    };

    let mut with_branch = with_metrics(Some("main"));
    let right_meta = header_metrics_text(&with_branch);
    let right_w = str_width(&right_meta);
    assert!(
        right_w >= 13,
        "夹具前提：右槽指标簇宽度应 ≥13（实际 {right_w}，文本 {right_meta:?}）"
    );
    let left_w_branch = 4 + 5 + str_width("workspace:main"); // 品牌 + `  ·  ` + 含分支标签
    let left_w_plain = 4 + 5 + str_width("workspace");

    // ── 宽档：分支与无分支右槽都完整可见且右边缘列一致（对齐不被分支挤偏）──
    let wide_branch = header_row(&mut with_branch, 100);
    let mut without_branch = with_metrics(None);
    let wide_plain = header_row(&mut without_branch, 100);
    assert!(wide_branch.contains("workspace:main"));
    assert!(
        wide_branch.contains(&right_meta),
        "宽档右槽指标必须完整可见，实际 = {wide_branch:?}"
    );
    assert!(wide_plain.contains(&right_meta));
    assert_eq!(
        str_width(wide_branch.trim_end()),
        str_width(wide_plain.trim_end()),
        "分支存在与否不得改变右槽对齐列（宽档）"
    );

    // ── 中档：pad 落在 (left_w+12, left_w+right_w]，右槽降级但分支标签完整 ──
    let medium_pad = left_w_branch + 13;
    let medium_width = (medium_pad + 6) as u16; // content_w = width - 2*GUTTER(3)
    let mut medium_state = with_metrics(Some("main"));
    let medium_row = header_row(&mut medium_state, medium_width);
    assert!(
        medium_row.contains("workspace:main"),
        "中档 header 必须完整展示分支标签，实际 = {medium_row:?}"
    );
    assert_eq!(
        str_width(medium_row.trim_end()),
        3 + medium_pad,
        "中档右槽必须仍贴紧内容右缘（left_w 已含分支宽度），实际 = {medium_row:?}"
    );

    // ── 窄档：pad = left_w(含分支)+12 时已放不下右槽 ⇒ 分支宽度必须把右槽挤掉 ──
    let narrow_pad = left_w_branch + 12;
    let narrow_width = (narrow_pad + 6) as u16;
    let mut narrow_branch = with_metrics(Some("main"));
    let narrow_row = header_row(&mut narrow_branch, narrow_width);
    assert!(narrow_row.contains("workspace:main"));
    assert!(
        !narrow_row.contains("上下文"),
        "窄档（pad={narrow_pad}）已被含分支的 left_w={left_w_branch} 挤掉右槽，实际 = {narrow_row:?}"
    );

    // 同一宽度下无分支（left_w 少 5 列）仍能进入中档展示右槽 —— 反证分支宽度确实计入了 left_w。
    let mut narrow_plain = with_metrics(None);
    let narrow_plain_row = header_row(&mut narrow_plain, narrow_width);
    assert!(
        narrow_pad <= left_w_plain + right_w,
        "夹具前提：同宽度下无分支应放得下右槽（pad={narrow_pad}, left_w={left_w_plain}, right_w={right_w}）"
    );
    assert!(
        narrow_plain_row.contains("上下文"),
        "同一宽度下无分支应展示右槽指标（分支多占 5 列才会挤掉它），实际 = {narrow_plain_row:?}"
    );
}
