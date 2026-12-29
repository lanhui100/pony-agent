use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyPatchArgs {
    pub patch: String,
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyPatchResult {
    pub success: boolean_or_bool::Bool,
    pub files_modified: Vec<String>,
    pub files_created: Vec<String>,
    pub files_deleted: Vec<String>,
}

mod boolean_or_bool {
    pub(super) type Bool = bool;
}

#[derive(Debug)]
struct PatchHunk {
    old_start: usize,
    #[expect(dead_code, reason = "保留供跨平台、测试或后续特性接入使用的内部定义")]
    old_lines: usize,
    #[expect(dead_code, reason = "保留供跨平台、测试或后续特性接入使用的内部定义")]
    new_start: usize,
    #[expect(dead_code, reason = "保留供跨平台、测试或后续特性接入使用的内部定义")]
    new_lines: usize,
    lines: Vec<String>,
}

#[derive(Debug)]
struct FilePatch {
    old_file: String,
    new_file: String,
    hunks: Vec<PatchHunk>,
}

fn parse_unified_diff(patch: &str) -> Result<Vec<FilePatch>, String> {
    let mut files = Vec::new();
    let lines: Vec<&str> = patch.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        if let Some(stripped) = line.strip_prefix("--- ") {
            let old_file = stripped.trim().to_string();
            i += 1;
            if i >= lines.len() || !lines[i].starts_with("+++ ") {
                return Err("Expected +++ line after ---".to_string());
            }
            let new_file = lines[i][4..].trim().to_string();
            i += 1;

            let mut hunks = Vec::new();
            while i < lines.len() && lines[i].starts_with("@@ ") {
                let header = lines[i];
                let parts: Vec<&str> = header.split("@@").collect();
                if parts.len() < 3 {
                    return Err(format!("Malformed hunk header: {header}"));
                }
                let range_info = parts[1].trim();
                let ranges: Vec<&str> = range_info.split_whitespace().collect();
                if ranges.len() < 2 {
                    return Err(format!("Invalid hunk ranges: {range_info}"));
                }

                let parse_range = |s: &str| -> (usize, usize) {
                    let s = s.trim_start_matches('-').trim_start_matches('+');
                    if let Some((start, count)) = s.split_once(',') {
                        (start.parse().unwrap_or(0), count.parse().unwrap_or(0))
                    } else {
                        (s.parse().unwrap_or(0), 1)
                    }
                };

                let (old_start, old_lines) = parse_range(ranges[0]);
                let (new_start, new_lines) = parse_range(ranges[1]);

                i += 1;
                let mut hunk_lines = Vec::new();
                while i < lines.len() && !lines[i].starts_with("--- ") && !lines[i].starts_with("@@ ") {
                    hunk_lines.push(lines[i].to_string());
                    i += 1;
                }

                hunks.push(PatchHunk {
                    old_start,
                    old_lines,
                    new_start,
                    new_lines,
                    lines: hunk_lines,
                });
            }

            files.push(FilePatch {
                old_file,
                new_file,
                hunks,
            });
        } else {
            i += 1;
        }
    }

    Ok(files)
}

fn clean_path(p: &str) -> Option<String> {
    if p == "/dev/null" {
        return None;
    }
    let p = p.strip_prefix("a/").or_else(|| p.strip_prefix("b/")).unwrap_or(p);
    Some(p.to_string())
}

enum FileAction {
    Modify {
        old_path: Option<String>,
        path: String,
        #[expect(dead_code, reason = "保留供跨平台、测试或后续特性接入使用的内部定义")]
        original_crlf: bool,
        new_content: String,
    },
    Create { path: String, new_content: String },
    Delete { path: String },
}

/// C23/C24：工作区内目标路径的统一边界校验（fail-closed）。
///
/// - 拒绝空路径、`..` 穿越、绝对路径与非 Normal 组件；
/// - 对工作区内每一级组件做 `symlink_metadata`（lstat）：任一路径组件是符号链接即拒绝
///   —— 悬空符号链接的 `canonicalize` 会失败，不能以「canonicalize 失败 ⇒ 不存在」推断；
/// - 目标存在时直接 `canonicalize` 后要求 `starts_with(canonical_workspace)`；
/// - 目标尚不存在时逐级向上找最近已存在的祖先做 canonical 校验。
fn resolve_contained_target(
    workspace_root: &std::path::Path,
    canonical_workspace: &std::path::Path,
    rel: &str,
) -> Result<PathBuf, String> {
    if rel.is_empty() {
        return Err(format!("Path traversal rejected: {rel}"));
    }
    let relative = std::path::Path::new(rel);
    if relative.is_absolute()
        || relative
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_) | std::path::Component::CurDir))
    {
        return Err(format!("Path traversal rejected: {rel}"));
    }
    // 逐级 lstat：悬空符号链接（target 不存在）与指向外部的符号链接都要截住。
    let mut probe = workspace_root.to_path_buf();
    for component in relative.components() {
        if let std::path::Component::Normal(part) = component {
            probe.push(part);
            match std::fs::symlink_metadata(&probe) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(format!("Symlink escape rejected: {rel}"));
                }
                Ok(_) => {}
                // 仅「该级不存在」可停（更深必然不存在）；EACCES/EIO 等真实错误 fail-closed。
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(error) => {
                    return Err(format!("Failed to stat `{}`: {error}", probe.display()));
                }
            }
        }
    }
    let full_target = workspace_root.join(rel);
    let mut ancestor = full_target.as_path();
    loop {
        match ancestor.canonicalize() {
            Ok(canonical_ancestor) => {
                if !canonical_ancestor.starts_with(canonical_workspace) {
                    return Err(format!("Path escapes workspace: {rel}"));
                }
                return Ok(full_target);
            }
            Err(_) => match ancestor.parent() {
                Some(parent) if parent != ancestor => ancestor = parent,
                _ => return Err(format!("Path escapes workspace: {rel}")),
            },
        }
    }
}

pub fn apply_patch(args: ApplyPatchArgs) -> Result<ApplyPatchResult, String> {
    apply_patch_in_workspace(args, None)
}

/// 带会话工作区锚点的安全入口：当提供 `session_workspace_root` 时，`args.cwd` 只能落在其内部。
fn shift_line_index(base: usize, offset: isize) -> Option<usize> {
    if offset >= 0 {
        base.checked_add(offset.unsigned_abs())
    } else {
        base.checked_sub(offset.unsigned_abs())
    }
}

#[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
pub fn apply_patch_in_workspace(
    args: ApplyPatchArgs,
    session_workspace_root: Option<&std::path::Path>,
) -> Result<ApplyPatchResult, String> {
    let workspace_root = if let Some(session_root) = session_workspace_root {
        let canonical_session = session_root.canonicalize().map_err(|e| e.to_string())?;
        if let Some(ref cwd) = args.cwd {
            let candidate = PathBuf::from(cwd);
            let joined = if candidate.is_absolute() {
                candidate
            } else {
                canonical_session.join(candidate)
            };
            let canonical_cwd = joined
                .canonicalize()
                .map_err(|e| format!("Invalid patch cwd `{cwd}`: {e}"))?;
            if !canonical_cwd.starts_with(&canonical_session) {
                return Err(format!("Patch cwd escapes workspace: {cwd}"));
            }
            canonical_cwd
        } else {
            canonical_session
        }
    } else if let Some(ref cwd) = args.cwd {
        PathBuf::from(cwd)
    } else {
        std::env::current_dir().map_err(|e| e.to_string())?
    };
    let canonical_workspace = workspace_root.canonicalize().map_err(|e| e.to_string())?;

    let file_patches = parse_unified_diff(&args.patch)?;
    if file_patches.is_empty() {
        return Err("No patches found in input".to_string());
    }

    let mut actions = Vec::new();
    let mut files_modified = Vec::new();
    let mut files_created = Vec::new();
    let mut files_deleted = Vec::new();

    // 内存校验两阶段应用 (Dry-run)
    for fp in file_patches {
        let old_clean = clean_path(&fp.old_file);
        let new_clean = clean_path(&fp.new_file);

        match (old_clean, new_clean) {
            (None, Some(rel)) => {
                // 新增文件（C24：父目录不存在时逐级解析最近已存在祖先做 canonical 校验）
                resolve_contained_target(&workspace_root, &canonical_workspace, &rel)?;

                let mut new_lines = Vec::new();
                for hunk in fp.hunks {
                    for line in hunk.lines {
                        if let Some(content) = line.strip_prefix('+') {
                            new_lines.push(content.to_string());
                        }
                    }
                }
                let mut content = new_lines.join("\n");
                if !content.is_empty() {
                    content.push('\n');
                }
                actions.push(FileAction::Create {
                    path: rel.clone(),
                    new_content: content,
                });
                files_created.push(rel);
            }
            (Some(rel), None) => {
                // 删除文件（与改/建分支同口径：绝对路径、符号链接组件与工作区外路径一律拒绝）
                let full_target =
                    resolve_contained_target(&workspace_root, &canonical_workspace, &rel)?;
                if !full_target.exists() {
                    return Err(format!("Target file does not exist: {rel}"));
                }
                actions.push(FileAction::Delete { path: rel.clone() });
                files_deleted.push(rel);
            }
            (Some(old_rel), Some(new_rel)) => {
            // 修改文件（C23：old_rel / new_rel 同口径校验，绝对路径与符号链接逃逸均拒绝）
            let full_target =
                resolve_contained_target(&workspace_root, &canonical_workspace, &old_rel)?;
            resolve_contained_target(&workspace_root, &canonical_workspace, &new_rel)?;

            let raw_content = fs::read_to_string(&full_target).map_err(|e| e.to_string())?;
            let original_crlf = raw_content.contains("\r\n");

            let target_lines: Vec<String> = raw_content
                .lines()
                .map(|s| s.trim_end_matches('\r').to_string())
                .collect();

            let mut current_lines = target_lines;
            let mut line_offset: isize = 0;
            for hunk in fp.hunks {
                let mut old_ctx = Vec::new();
                let mut new_ctx = Vec::new();

                for line in hunk.lines {
                    if let Some(c) = line.strip_prefix(' ') {
                        old_ctx.push(c.to_string());
                        new_ctx.push(c.to_string());
                    } else if let Some(c) = line.strip_prefix('-') {
                        old_ctx.push(c.to_string());
                    } else if let Some(c) = line.strip_prefix('+') {
                        new_ctx.push(c.to_string());
                    }
                }

                // 尝试在 current_lines 中匹配 old_ctx（跟踪同一文件内前序 hunk 的累计行偏移）
                let match_pos = if old_ctx.is_empty() {
                    let base = hunk.old_start.saturating_sub(1);
                    let pos = if line_offset >= 0 {
                        base.saturating_add(line_offset.unsigned_abs())
                    } else {
                        base.saturating_sub(line_offset.unsigned_abs())
                    };
                    Some(pos.min(current_lines.len()))
                } else if hunk.old_start > 0 {
                    let try_at = |idx: usize| {
                        idx + old_ctx.len() <= current_lines.len()
                            && current_lines[idx..idx + old_ctx.len()] == old_ctx[..]
                    };
                    match shift_line_index(hunk.old_start - 1, line_offset) {
                        Some(shifted) if try_at(shifted) => Some(shifted),
                        _ if try_at(hunk.old_start - 1) => Some(hunk.old_start - 1),
                        _ => None,
                    }
                } else {
                    None
                };

                let pos = if let Some(exact) = match_pos {
                    Some(exact)
                } else if old_ctx.is_empty() {
                    Some(0)
                } else {
                    let matches: Vec<usize> = (0..=current_lines.len().saturating_sub(old_ctx.len()))
                        .filter(|&idx| current_lines[idx..idx + old_ctx.len()] == old_ctx[..])
                        .collect();
                    if matches.len() > 1 {
                        return Err(format!(
                            "Ambiguous hunk match in file {} (found {} candidate positions for context at line {})",
                            old_rel,
                            matches.len(),
                            hunk.old_start
                        ));
                    }
                    matches.into_iter().next()
                };

                if let Some(idx) = pos {
                    let new_len = isize::try_from(new_ctx.len()).unwrap_or(isize::MAX);
                    let old_len = isize::try_from(old_ctx.len()).unwrap_or(isize::MAX);
                    let delta = new_len.saturating_sub(old_len);
                    current_lines.splice(idx..idx + old_ctx.len(), new_ctx);
                    line_offset = line_offset.saturating_add(delta);
                } else {
                    return Err(format!(
                        "Hunk failed to match context in file {old_rel}: {old_ctx:?}"
                    ));
                }
            }

            let delimiter = if original_crlf { "\r\n" } else { "\n" };
            let mut final_content = current_lines.join(delimiter);
            if !final_content.is_empty() {
                final_content.push_str(delimiter);
            }

            let renamed_from = if old_rel == new_rel {
                None
            } else {
                Some(old_rel.clone())
            };
                actions.push(FileAction::Modify {
                    old_path: renamed_from,
                    path: new_rel.clone(),
                    original_crlf,
                    new_content: final_content,
                });
                files_modified.push(new_rel);
            }
            (None, None) => {}
        }
    }

    commit_patch_actions(&workspace_root, actions)?;

    Ok(ApplyPatchResult {
        success: true,
        files_modified,
        files_created,
        files_deleted,
    })
}


fn atomic_write_file(target: &std::path::Path, content: &[u8]) -> Result<(), String> {
    use std::io::Write;
    static PATCH_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let seq = PATCH_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("patch");
    let tmp_path = target.with_file_name(format!(
        ".{file_name}.pony_patch.{}.{}.tmp",
        std::process::id(),
        seq
    ));
    let existing_perms = fs::metadata(target).ok().map(|m| m.permissions());
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| format!("create temp patch file `{}` failed: {e}", tmp_path.display()))?;
        f.write_all(content)
            .map_err(|e| format!("write temp patch file `{}` failed: {e}", tmp_path.display()))?;
        f.sync_all()
            .map_err(|e| format!("sync temp patch file `{}` failed: {e}", tmp_path.display()))?;
    }
    if let Some(perms) = existing_perms {
        let _ = fs::set_permissions(&tmp_path, perms);
    }
    #[cfg(windows)]
    {
        if target.exists() {
            let bak_path = target.with_file_name(format!(
                ".{file_name}.pony_patch_bak.{}.{}.tmp",
                std::process::id(),
                seq
            ));
            fs::rename(target, &bak_path).map_err(|e| {
                let _ = fs::remove_file(&tmp_path);
                format!("stage backup for `{}` failed: {e}", target.display())
            })?;
            if let Err(e) = fs::rename(&tmp_path, target) {
                let _ = fs::rename(&bak_path, target);
                let _ = fs::remove_file(&tmp_path);
                return Err(format!("commit patch file `{}` failed: {e}", target.display()));
            }
            let _ = fs::remove_file(&bak_path);
            return Ok(());
        }
    }
    fs::rename(&tmp_path, target).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("commit patch file `{}` failed: {e}", target.display())
    })
}

fn refers_to_same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b)) {
            return ma.dev() == mb.dev() && ma.ino() == mb.ino();
        }
    }
    if let (Ok(ca), Ok(cb)) = (a.canonicalize(), b.canonicalize()) {
        return ca == cb;
    }
    false
}

fn commit_patch_actions(workspace_root: &std::path::Path, actions: Vec<FileAction>) -> Result<(), String> {
    enum RollbackOp {
        RestoreFile { path: PathBuf, original: Vec<u8> },
        RemoveCreated { path: PathBuf },
    }
    let mut rollback_log: Vec<RollbackOp> = Vec::new();
    let commit_result: Result<(), String> = (|| {
        for action in actions {
            match action {
                FileAction::Modify { old_path, path, new_content, .. } => {
                    let target = workspace_root.join(&path);
                    if target.exists() {
                        let orig = fs::read(&target).map_err(|e| e.to_string())?;
                        rollback_log.push(RollbackOp::RestoreFile { path: target.clone(), original: orig });
                    } else {
                        rollback_log.push(RollbackOp::RemoveCreated { path: target.clone() });
                    }
                    atomic_write_file(&target, new_content.as_bytes())?;
                    if let Some(old_rel) = old_path {
                        let old_target = workspace_root.join(&old_rel);
                        if old_target.exists() && !refers_to_same_file(&old_target, &target) {
                            let orig_old = fs::read(&old_target).map_err(|e| e.to_string())?;
                            rollback_log.push(RollbackOp::RestoreFile { path: old_target.clone(), original: orig_old });
                            fs::remove_file(&old_target).map_err(|e| e.to_string())?;
                        }
                    }
                }
                FileAction::Create { path, new_content } => {
                    let target = workspace_root.join(&path);
                    if target.exists() {
                        let orig = fs::read(&target).map_err(|e| e.to_string())?;
                        rollback_log.push(RollbackOp::RestoreFile { path: target.clone(), original: orig });
                    } else {
                        rollback_log.push(RollbackOp::RemoveCreated { path: target.clone() });
                    }
                    atomic_write_file(&target, new_content.as_bytes())?;
                }
                FileAction::Delete { path } => {
                    let target = workspace_root.join(&path);
                    if target.exists() {
                        let orig = fs::read(&target).map_err(|e| e.to_string())?;
                        rollback_log.push(RollbackOp::RestoreFile { path: target.clone(), original: orig });
                        fs::remove_file(&target).map_err(|e| e.to_string())?;
                    }
                }
            }
        }
        Ok(())
    })();
    if let Err(err) = commit_result {
        for op in rollback_log.into_iter().rev() {
            match op {
                RollbackOp::RestoreFile { path, original } => { let _ = atomic_write_file(&path, &original); }
                RollbackOp::RemoveCreated { path } => { let _ = fs::remove_file(&path); }
            }
        }
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempPatchDir(PathBuf);
    impl Drop for TempPatchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    impl std::ops::Deref for TempPatchDir {
        type Target = PathBuf;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }
    fn temp_patch_dir(label: &str) -> TempPatchDir {
        let dir = std::env::temp_dir().join(format!(
            "pony-patch-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).expect("create temp patch dir");
        TempPatchDir(dir)
    }

    #[test]
    fn apply_patch_rename_removes_old_file_and_allows_double_dot_filename() {
        let dir = temp_patch_dir("rename-and-dots");
        fs::write(dir.join("foo..bar.txt"), "hello\nworld\n").unwrap();
        let diff = "--- a/foo..bar.txt
+++ b/renamed..bar.txt
@@ -1,2 +1,2 @@
 hello
-world
+pony
";
        let res = apply_patch_in_workspace(
            ApplyPatchArgs {
                patch: diff.to_string(),
                cwd: None,
            },
            Some(&dir),
        )
        .expect("rename patch should succeed");
        assert!(res.success);
        assert!(!dir.join("foo..bar.txt").exists(), "old file must be removed on rename");
        assert_eq!(
            fs::read_to_string(dir.join("renamed..bar.txt")).unwrap(),
            "hello\npony\n"
        );
    }

    #[test]
    fn apply_patch_rejects_ambiguous_fallback_hunk() {
        let dir = temp_patch_dir("ambiguous");
        fs::write(dir.join("dup.txt"), "dup\nline\ndup\nline\n").unwrap();
        let diff = "--- a/dup.txt
+++ b/dup.txt
@@ -99,2 +99,2 @@
 dup
-line
+changed
";
        let err = apply_patch_in_workspace(
            ApplyPatchArgs {
                patch: diff.to_string(),
                cwd: None,
            },
            Some(&dir),
        )
        .expect_err("ambiguous hunk must fail");
        assert!(err.contains("Ambiguous hunk match"), "unexpected err: {err}");
        assert_eq!(fs::read_to_string(dir.join("dup.txt")).unwrap(), "dup\nline\ndup\nline\n");
    }
}
