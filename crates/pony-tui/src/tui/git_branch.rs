//! Header 分支标签的纯文件探测（不 spawn 子进程、不新增依赖）。
//!
//! 口径见 ADR `2027-01-02-tui-header-git-branch`：从工作区目录向上查找 `.git`，
//! 支持普通仓库（`.git` 目录）、worktree / submodule（`.git` 文件 + `gitdir:` 指针）
//! 与 detached HEAD；任何读取失败一律 `None`（header 退回改动前逐字节一致的输出）。

use std::path::{Path, PathBuf};

/// 事件循环周期重读分支的间隔（AC3：≤2000ms）。
pub(crate) const GIT_BRANCH_REFRESH_MS: u64 = 2_000;

/// 读取 `workspace` 所属 git 仓库的当前分支名（纯文件读，不启动 git 进程）。
///
/// - 从 `workspace` 向上逐级查找 `.git`（支持 workspace 是仓库子目录）；
/// - `.git` 为目录：读 `<gitdir>/HEAD`；
/// - `.git` 为文件（worktree / submodule）：解析 `gitdir:` 行，相对路径按 `.git`
///   文件所在目录解析，读该 gitdir 下的 `HEAD`；
/// - `HEAD` 为 `ref: refs/heads/<name>` ⇒ 返回 `<name>`（保留 `/`，trim 空白）；
/// - detached HEAD（40/64 位 hex）⇒ 返回前 7 位短 hash；
/// - 无 git 仓库 / `HEAD` 不可读或无有效内容 ⇒ `None`。
pub(crate) fn detect_git_branch(workspace: &Path) -> Option<String> {
    let git_dir = find_git_dir(workspace)?;
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    parse_head(&head)
}

/// 从 `start` 向上逐级定位 `.git`：目录直接作为 gitdir；文件按 `gitdir:` 指针解析。
/// 首个 `.git` 命中即定局（不越过坏仓库去捡更上层仓库，避免误报无关分支）。
fn find_git_dir(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git);
        }
        if dot_git.is_file() {
            return resolve_gitdir_pointer(&dot_git);
        }
        current = dir.parent();
    }
    None
}

/// 解析 `.git` 文件（worktree / submodule）中的 `gitdir: <path>` 行。
/// 相对路径按 `.git` 文件所在目录解析；目标目录不存在 ⇒ `None`。
fn resolve_gitdir_pointer(dot_git_file: &Path) -> Option<PathBuf> {
    let content = std::fs::read_to_string(dot_git_file).ok()?;
    let raw = content
        .lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("gitdir:"))?
        .trim();
    if raw.is_empty() {
        return None;
    }
    let pointer = Path::new(raw);
    let git_dir = if pointer.is_absolute() {
        pointer.to_path_buf()
    } else {
        dot_git_file.parent()?.join(pointer)
    };
    git_dir.is_dir().then_some(git_dir)
}

/// 解析 `HEAD` 内容：符号引用取 `refs/heads/` 之后的完整分支名；detached 取前 7 位短 hash。
fn parse_head(content: &str) -> Option<String> {
    let trimmed = content.trim();
    if let Some(reference) = trimmed.strip_prefix("ref:") {
        let name = reference.trim().strip_prefix("refs/heads/")?;
        // fail-closed：多行残留（如 `HEAD` 被写坏成 `ref: refs/heads/main\nextra`）、
        // 空白或控制字符一律判为无有效内容（`feat/x` 这类合法名不含它们，照常通过）。
        if name.is_empty() || name.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
            return None;
        }
        return Some(name.to_string());
    }
    let is_hash = (trimmed.len() == 40 || trimmed.len() == 64)
        && trimmed.bytes().all(|byte| byte.is_ascii_hexdigit());
    is_hash.then(|| trimmed[..7].to_string())
}

impl crate::tui::TuiState {
    /// 重新探测 `workspace` 当前 git 分支；返回相对上次是否发生变化（供事件循环按需重绘）。
    ///
    /// 纯文件读（`detect_git_branch`），失败 / 非 git 目录 ⇒ `None`，不 panic。
    pub(crate) fn refresh_git_branch(&mut self) -> bool {
        let branch = detect_git_branch(&self.workspace);
        let changed = branch != self.git_branch;
        self.git_branch = branch;
        changed
    }

    /// 事件循环周期刷新：未到 `GIT_BRANCH_REFRESH_MS` 返回 `false`（且不动计时器）；
    /// 到点先更新计时器，再返回 `refresh_git_branch()` 的变化结果（值未变 ⇒ 不触发重绘）。
    pub(crate) fn git_branch_tick(&mut self, last: &mut std::time::Instant) -> bool {
        if last.elapsed() < std::time::Duration::from_millis(GIT_BRANCH_REFRESH_MS) {
            return false;
        }
        *last = std::time::Instant::now();
        self.refresh_git_branch()
    }
}
