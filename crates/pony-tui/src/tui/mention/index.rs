//! 工作区文件异步索引与模糊匹配（Phase 1：`@` 文件补全数据源）。
//!
//! - 遵循 `.gitignore`（复用 `ignore::WalkBuilder`），跳过 `.git` / `target` / `node_modules`；
//! - 后台线程扫描并缓存，绝不阻塞 TUI 渲染主循环；
//! - 提供同步 `scan_workspace_entries` 供单测确定性验证。

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ignore::WalkBuilder;

/// 单工作区最大索引条目数（防止超大单仓撑爆内存或拖慢模糊检索）。
pub const MAX_INDEXED_FILES: usize = 20_000;

/// 索引自动刷新最小间隔（避免每次敲 `@` 都重扫磁盘）。
const INDEX_REFRESH_TTL: Duration = Duration::from_secs(30);

/// 索引中的单个工作区条目（文件或目录）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// 统一 `/` 分隔的工作区相对路径（目录末尾带 `/`）。
    pub rel_path: String,
    /// 文件名或目录名（用于高亮与文件名优先打分）。
    pub file_name: String,
    /// 是否为目录。
    pub is_dir: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoadState {
    Idle,
    Loading,
    Ready,
}

#[derive(Debug)]
struct IndexInner {
    root: PathBuf,
    entries: Vec<FileEntry>,
    state: LoadState,
    last_refreshed: Option<Instant>,
    version: u64,
    generation: u64,
}

/// 线程安全的工作区文件索引句柄，嵌入 `TuiState`。
#[derive(Debug, Clone)]
pub struct WorkspaceFileIndex {
    inner: Arc<Mutex<IndexInner>>,
}

impl Default for WorkspaceFileIndex {
    fn default() -> Self {
        Self::new(PathBuf::from("."))
    }
}

impl WorkspaceFileIndex {
    pub fn new(root: PathBuf) -> Self {
        Self {
            inner: Arc::new(Mutex::new(IndexInner {
                root,
                entries: Vec::new(),
                state: LoadState::Idle,
                last_refreshed: None,
                version: 0,
                generation: 0,
            })),
        }
    }

    /// 切换工作区根路径并重置缓存。
    pub fn reset_root(&self, root: PathBuf) {
        if let Ok(mut guard) = self.inner.lock() {
            if guard.root != root {
                guard.root = root;
                guard.entries.clear();
                guard.state = LoadState::Idle;
                guard.last_refreshed = None;
                guard.version = guard.version.wrapping_add(1);
                guard.generation = guard.generation.wrapping_add(1);
            }
        }
    }

    /// 若尚未加载或已过期，在后台线程触发一次异步扫描（非阻塞）。
    pub fn ensure_loaded_async(&self) {
        let (root_to_scan, my_gen) = {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            let stale = guard
                .last_refreshed
                .is_none_or(|t| t.elapsed() >= INDEX_REFRESH_TTL);
            if guard.state == LoadState::Loading || (guard.state == LoadState::Ready && !stale) {
                return;
            }
            guard.state = LoadState::Loading;
            guard.generation = guard.generation.wrapping_add(1);
            (guard.root.clone(), guard.generation)
        };

        let inner = Arc::clone(&self.inner);
        let root_for_err = root_to_scan.clone();
        let spawn_res = std::thread::Builder::new()
            .name("pony-tui-file-index".to_string())
            .spawn(move || {
                let entries = scan_workspace_entries(&root_to_scan, MAX_INDEXED_FILES);
                if let Ok(mut guard) = inner.lock() {
                    // 仅当扫描期间工作区根与代次均未切换时才回写（防止 A->B->A 竞态）。
                    if guard.root == root_to_scan && guard.generation == my_gen {
                        guard.entries = entries;
                        guard.state = LoadState::Ready;
                        guard.last_refreshed = Some(Instant::now());
                        guard.version = guard.version.wrapping_add(1);
                    }
                }
            });
        if spawn_res.is_err() {
            if let Ok(mut guard) = self.inner.lock() {
                if guard.root == root_for_err
                    && guard.generation == my_gen
                    && guard.state == LoadState::Loading
                {
                    guard.state = LoadState::Idle;
                }
            }
        }
    }

    /// 同步填充（主要用于单元测试与确定性基准）。
    pub fn set_entries_for_test(&self, entries: Vec<FileEntry>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.entries = entries;
            guard.state = LoadState::Ready;
            guard.last_refreshed = Some(Instant::now());
            guard.version = guard.version.wrapping_add(1);
        }
    }

    pub fn version(&self) -> u64 {
        self.inner.lock().map_or(0, |guard| guard.version)
    }

    /// 同步扫描并写入当前工作区索引。
    pub fn load_sync(&self) {
        let (root, my_gen) = {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            guard.generation = guard.generation.wrapping_add(1);
            (guard.root.clone(), guard.generation)
        };
        let entries = scan_workspace_entries(&root, MAX_INDEXED_FILES);
        if let Ok(mut guard) = self.inner.lock() {
            if guard.root == root && guard.generation == my_gen {
                guard.entries = entries;
                guard.state = LoadState::Ready;
                guard.last_refreshed = Some(Instant::now());
                guard.version = guard.version.wrapping_add(1);
            }
        }
    }

    pub fn is_loading(&self) -> bool {
        self.inner
            .lock()
            .is_ok_and(|guard| guard.state == LoadState::Loading && guard.entries.is_empty())
    }

    /// 按模糊查询返回排序后的前 `limit` 条候选。
    pub fn search(&self, query: &str, limit: usize) -> Vec<FileEntry> {
        let Ok(guard) = self.inner.lock() else {
            return Vec::new();
        };
        fuzzy_rank_entries(&guard.entries, query, limit)
    }

    /// 判断规范化后的相对路径是否存在于当前索引中。
    pub fn contains_rel_path(&self, rel: &str) -> bool {
        let normalized = normalize_rel_path_str(rel);
        let Ok(guard) = self.inner.lock() else {
            return false;
        };
        guard.entries.iter().any(|entry| {
            entry.rel_path == normalized
                || entry.rel_path.trim_end_matches('/') == normalized.trim_end_matches('/')
        })
    }
}

/// 扫描工作区文件和目录，遵循 `.gitignore` 且跳过常见构建/元数据目录。
pub fn scan_workspace_entries(root: &Path, max_entries: usize) -> Vec<FileEntry> {
    if !root.exists() {
        return Vec::new();
    }
    let mut entries = Vec::new();
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .parents(true)
        .follow_links(false)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let Some(name) = entry.file_name().to_str() else {
                return false;
            };
            !matches!(name, ".git" | "node_modules" | "target" | ".DS_Store")
        });

    for result in builder.build() {
        if entries.len() >= max_entries {
            break;
        }
        let Ok(dent) = result else {
            continue;
        };
        if dent.depth() == 0 {
            continue;
        }
        let Ok(rel) = dent.path().strip_prefix(root) else {
            continue;
        };
        let Some(rel_str) = path_to_posix(rel) else {
            continue;
        };
        if rel_str.is_empty() {
            continue;
        }
        let is_dir = dent.file_type().is_some_and(|ft| ft.is_dir());
        let file_name = rel
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&rel_str)
            .to_string();
        let rel_path = if is_dir {
            format!("{rel_str}/")
        } else {
            rel_str
        };
        entries.push(FileEntry {
            rel_path,
            file_name,
            is_dir,
        });
    }

    entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    entries
}

/// 将相对路径转为 `/` 分隔的安全 POSIX 字符串；拒绝 `..` 或绝对路径。
pub fn path_to_posix(path: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => parts.push(seg.to_str()?.to_string()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(parts.join("/"))
}

/// 规范化手工输入的相对路径（去除前导 `./`、统一 `/`）。
pub fn normalize_rel_path_str(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"');
    let unified = trimmed.replace('\\', "/");
    let stripped = unified.strip_prefix("./").unwrap_or(&unified);
    stripped.to_string()
}

/// 校验相对路径是否安全（不含 `..` / 绝对路径）且确实位于工作区内。
pub fn is_safe_workspace_rel_path(workspace_root: &Path, raw: &str) -> Option<String> {
    if raw.chars().any(|ch| ch.is_control() || matches!(ch, '<' | '>')) {
        return None;
    }
    let normalized = normalize_rel_path_str(raw);
    if normalized.is_empty()
        || normalized
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '<' | '>'))
    {
        return None;
    }
    let rel_no_slash = normalized.trim_end_matches('/');
    if rel_no_slash.is_empty() {
        return None;
    }
    let rel_path = Path::new(rel_no_slash);
    let safe_posix = path_to_posix(rel_path)?;
    if safe_posix.is_empty() {
        return None;
    }
    let full = workspace_root.join(&safe_posix);
    if !full.exists() {
        return None;
    }
    // 防符号链接逃逸（fail-closed）：任一侧无法 canonicalize 一律拒绝。
    let (Ok(canon_root), Ok(canon_full)) = (workspace_root.canonicalize(), full.canonicalize())
    else {
        return None;
    };
    if !canon_full.starts_with(&canon_root) {
        return None;
    }
    if full.is_dir() {
        Some(format!("{safe_posix}/"))
    } else {
        Some(safe_posix)
    }
}

/// 模糊匹配并排序候选文件条目。
pub fn fuzzy_rank_entries(entries: &[FileEntry], raw_query: &str, limit: usize) -> Vec<FileEntry> {
    if limit == 0 {
        return Vec::new();
    }
    let query = normalize_rel_path_str(raw_query).to_lowercase();
    if query.is_empty() {
        // 无过滤词时优先展示浅层文件与目录，保证首屏有信息量。
        let mut sorted: Vec<&FileEntry> = entries.iter().collect();
        sorted.sort_by(|a, b| {
            let depth_a = a.rel_path.trim_end_matches('/').matches('/').count();
            let depth_b = b.rel_path.trim_end_matches('/').matches('/').count();
            depth_a
                .cmp(&depth_b)
                .then_with(|| a.is_dir.cmp(&b.is_dir))
                .then_with(|| a.rel_path.cmp(&b.rel_path))
        });
        return sorted.into_iter().take(limit).cloned().collect();
    }

    let mut scored: Vec<(i32, &FileEntry)> = entries
        .iter()
        .filter_map(|entry| score_entry(entry, &query).map(|score| (score, entry)))
        .collect();

    scored.sort_by(|(sa, a), (sb, b)| {
        sb.cmp(sa)
            .then_with(|| a.is_dir.cmp(&b.is_dir))
            .then_with(|| a.rel_path.len().cmp(&b.rel_path.len()))
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });

    scored
        .into_iter()
        .take(limit)
        .map(|(_, entry)| entry.clone())
        .collect()
}

fn score_entry(entry: &FileEntry, query_lower: &str) -> Option<i32> {
    let name_lower = entry.file_name.to_lowercase();
    let path_lower = entry.rel_path.to_lowercase();

    // 1. 文件名精确 / 前缀 / 子串匹配权重最高
    if name_lower == query_lower {
        return Some(1000);
    }
    if name_lower.starts_with(query_lower) {
        return Some(850 - i32::try_from(name_lower.len()).unwrap_or(100));
    }
    if path_lower.starts_with(query_lower) {
        return Some(750 - i32::try_from(path_lower.len()).unwrap_or(200));
    }
    if let Some(pos) = name_lower.find(query_lower) {
        return Some(650 - i32::try_from(pos * 4).unwrap_or(100));
    }
    if let Some(pos) = path_lower.find(query_lower) {
        return Some(500 - i32::try_from(pos * 2).unwrap_or(200));
    }

    // 2. 子序列模糊匹配（路径分隔符/连字符/下划线/点后的首字母加分）
    subsequence_score(&path_lower, query_lower)
}

fn subsequence_score(haystack: &str, needle: &str) -> Option<i32> {
    let mut score: i32 = 100;
    let mut h_iter = haystack.chars().enumerate().peekable();
    let mut prev_match_idx: Option<usize> = None;
    let mut prev_char: Option<char> = None;

    for n_ch in needle.chars() {
        let mut matched = false;
        for (idx, h_ch) in h_iter.by_ref() {
            if h_ch == n_ch {
                if prev_match_idx.is_some_and(|p| p + 1 == idx) {
                    score += 18;
                }
                if idx == 0 || matches!(prev_char, Some('/' | '_' | '-' | '.')) {
                    score += 14;
                }
                prev_match_idx = Some(idx);
                prev_char = Some(h_ch);
                matched = true;
                break;
            }
            prev_char = Some(h_ch);
        }
        if !matched {
            return None;
        }
    }

    let length_penalty = i32::try_from(haystack.len()).unwrap_or(200);
    Some((score - length_penalty).max(1))
}
