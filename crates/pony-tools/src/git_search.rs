use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FuzzyMatchItem {
    pub path: String,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FuzzyFileSearchArgs {
    pub query: String,
    pub max_results: Option<usize>,
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FuzzyFileSearchResult {
    pub matches: Vec<FuzzyMatchItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitDiffRemoteArgs {
    #[serde(alias = "targetRef")]
    pub target_ref: Option<String>,
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitDiffRemoteResult {
    pub diff: String,
    pub files_changed: Vec<String>,
    pub has_remote: bool,
}

#[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
#[expect(clippy::cast_precision_loss, reason = "指标/费用/进度浮点近似计算可接受 u64/usize 转 f64 精度损失")]
fn compute_fuzzy_score(query: &str, target: &str) -> Option<f64> {
    let q = query.to_lowercase();
    let t = target.to_lowercase();
    if q.is_empty() {
        return Some(1.0);
    }
    if t.contains(&q) {
        return Some(10.0 + (q.len() as f64 / t.len() as f64));
    }

    let mut q_chars = q.chars().peekable();
    let mut matched_count = 0;
    for c in t.chars() {
        if let Some(&qc) = q_chars.peek() {
            if c == qc {
                matched_count += 1;
                q_chars.next();
            }
        }
    }

    if q_chars.peek().is_none() {
        Some(f64::from(matched_count) / t.len() as f64)
    } else {
        None
    }
}

#[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
pub fn fuzzy_file_search(args: FuzzyFileSearchArgs) -> Result<FuzzyFileSearchResult, String> {
    let ws_root = if let Some(ref dir) = args.cwd {
        PathBuf::from(dir)
    } else {
        std::env::current_dir().map_err(|e| e.to_string())?
    };
    let canonical_ws = ws_root.canonicalize().map_err(|e| e.to_string())?;

    let max_results = args.max_results.unwrap_or(20);
    let mut matches = Vec::new();

    let walker = WalkBuilder::new(&canonical_ws)
        .hidden(true)
        .git_ignore(true)
        .build();

    for entry in walker.filter_map(Result::ok) {
        if entry.file_type().is_some_and(|ft| ft.is_file()) {
            if let Ok(rel) = entry.path().strip_prefix(&canonical_ws) {
                let rel_str = rel.to_string_lossy().to_string();
                if let Some(score) = compute_fuzzy_score(&args.query, &rel_str) {
                    matches.push(FuzzyMatchItem {
                        path: rel_str,
                        score,
                    });
                }
            }
        }
    }

    matches.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    matches.truncate(max_results);

    Ok(FuzzyFileSearchResult { matches })
}

pub fn git_diff_remote(args: GitDiffRemoteArgs) -> Result<GitDiffRemoteResult, String> {
    let ws_root = match args.cwd {
        Some(dir) => PathBuf::from(dir),
        None => std::env::current_dir().map_err(|e| e.to_string())?,
    };

    let owned_target = args.target_ref.unwrap_or_default();
    let raw_target_ref = {
        let trimmed = owned_target.trim();
        if trimmed.is_empty() {
            "HEAD"
        } else {
            trimmed
        }
    };
    let target_ref = crate::capabilities::git_read_extensions::validate_git_ref(raw_target_ref)?;
    if target_ref.contains(';') {
        return Err("Invalid target_ref parameter".to_string());
    }

    let mut command = Command::new("git");
    command
        .args([
            "--no-pager",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.pager=cat",
            "-c",
            "diff.external=",
            "-c",
            "protocol.ext.allow=never",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
        ])
        .arg(&target_ref)
        .current_dir(&ws_root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_EXTERNAL_DIFF");
    // Windows 弹窗修复：git 为控制台程序，直接 spawn 会闪一个控制台窗口。
    #[cfg(windows)]
    crate::process::hide_console_window(&mut command);

    let output = command.output();

    match output {
        Ok(out) => {
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                if stderr.to_ascii_lowercase().contains("not a git repository") {
                    return Ok(GitDiffRemoteResult {
                        diff: String::new(),
                        files_changed: Vec::new(),
                        has_remote: false,
                    });
                }
                return Err(format!(
                    "git diff failed (exit {}): {}",
                    out.status.code().unwrap_or(-1),
                    stderr.trim()
                ));
            }
            let diff_str = String::from_utf8_lossy(&out.stdout).to_string();
            let mut files_changed = Vec::new();
            for line in diff_str.lines() {
                if line.starts_with("diff --git a/") {
                    if let Some(part) = line.split_whitespace().nth(2) {
                        files_changed.push(part.trim_start_matches("a/").to_string());
                    }
                }
            }
            Ok(GitDiffRemoteResult {
                diff: diff_str,
                files_changed,
                has_remote: true,
            })
        }
        Err(_) => Ok(GitDiffRemoteResult {
            diff: String::new(),
            files_changed: Vec::new(),
            has_remote: false,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn run_git(repo: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn git_diff_remote_args_accepts_camel_case_target_ref_alias() {
        let camel: GitDiffRemoteArgs =
            serde_json::from_str(r#"{"targetRef":"abc123...def456"}"#).expect("camelCase");
        assert_eq!(camel.target_ref.as_deref(), Some("abc123...def456"));

        let snake: GitDiffRemoteArgs =
            serde_json::from_str(r#"{"target_ref":"abc123...def456"}"#).expect("snake_case");
        assert_eq!(snake.target_ref.as_deref(), Some("abc123...def456"));
    }

    #[test]
    fn git_diff_remote_reads_commit_range_from_trusted_base_and_errors_on_bad_ref() {
        let repo = std::env::temp_dir().join(format!(
            "pony_git_diff_remote_test_{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&repo).expect("create repo dir");

        run_git(&repo, &["init", "-q"]);
        run_git(&repo, &["config", "user.email", "test@example.com"]);
        run_git(&repo, &["config", "user.name", "Test"]);
        run_git(&repo, &["config", "commit.gpgsign", "false"]);

        fs::write(repo.join("sample.txt"), "base line\n").expect("write base");
        run_git(&repo, &["add", "sample.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "base"]);
        let base_sha = run_git(&repo, &["rev-parse", "HEAD"]);

        run_git(&repo, &["checkout", "-q", "-b", "pr-head"]);
        fs::write(repo.join("sample.txt"), "base line\npr change\n").expect("write head");
        run_git(&repo, &["add", "sample.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "head"]);
        let head_sha = run_git(&repo, &["rev-parse", "HEAD"]);

        // 模拟 pr-review.yml 的 trusted-base：工作树停在 base，但对象库含 head 提交
        run_git(&repo, &["checkout", "-q", &base_sha]);

        let range = format!("{base_sha}...{head_sha}");
        let res = git_diff_remote(GitDiffRemoteArgs {
            target_ref: Some(range),
            cwd: Some(repo.to_string_lossy().to_string()),
        })
        .expect("three-dot diff should succeed");
        assert!(res.has_remote);
        assert!(
            res.diff.contains("+pr change"),
            "expected diff to contain PR change, got: {}",
            res.diff
        );
        assert_eq!(res.files_changed, vec!["sample.txt".to_string()]);

        let err = git_diff_remote(GitDiffRemoteArgs {
            target_ref: Some("nonexistent-ref-000000".to_string()),
            cwd: Some(repo.to_string_lossy().to_string()),
        })
        .expect_err("invalid ref inside git repo must fail instead of returning empty diff");
        assert!(err.contains("git diff failed"), "unexpected err: {err}");

        let _ = fs::remove_dir_all(&repo);
    }
}
