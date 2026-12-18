//! wave-p4 集成验收：Windows/跨平台共享的两段式替换、回滚与陈旧临时件清理（C-P4-1/2/3/9）。
//!
//! 契约真值源：`.dev-team/contract-matrix-wave-p4-install-and-windows-update.md`
//! （§1 C-P4-1/2/3/9 + §5 v2 裁决第 1/6 条）。
//!
//! 约束：自建唯一临时目录并 Drop 清理；不使用 `#[should_panic]` / `catch_unwind`
//! 吞 `unimplemented!` —— 红相以缺失实现/断言失败呈现。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pony_agent_core::agent::updater::{
    cleanup_stale_update_files, install_atomically, install_via_two_step_rename,
    rollback_install_from_backup, UpdateError,
};

/// 陈旧阈值 2700s（45 分钟）之上留 1 分钟余量，避免边界抖动。
const STALE_MTIME_SECS: u64 = 46 * 60;

/// 本测试用例独享的临时目录；Drop 时无条件清理。
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "pony-updater-replace-{}-{seq}-{nanos}-{label}",
            std::process::id()
        ));
        fs::create_dir_all(&path)
            .unwrap_or_else(|err| panic!("创建临时目录 {} 失败：{err}", path.display()));
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_file(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap_or_else(|err| panic!("写入 {} 失败：{err}", path.display()));
}

fn read_file(path: &Path) -> Vec<u8> {
    fs::read(path).unwrap_or_else(|err| panic!("读取 {} 失败：{err}", path.display()))
}

fn dir_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("列目录 {} 失败：{err}", dir.display()))
        .map(|entry| entry.expect("目录项可读").file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// 断言目标名对应的临时/备份件无残留（契约锁定命名 `<exe>.<tag>-<digits>` 与 `<exe>.part`）。
fn assert_no_temp_residue(dir: &Path, target_name: &str, context: &str) {
    let names = dir_names(dir);
    for name in &names {
        for tag in ["new", "prev", "old", "trash"] {
            let prefix = format!("{target_name}.{tag}-");
            assert!(
                !name.starts_with(&prefix),
                "[{context}] 残留临时件 {name}（目录：{names:?}）"
            );
        }
        assert_ne!(name, &format!("{target_name}.part"), "[{context}] 残留 .part（目录：{names:?}）");
    }
}

fn set_mtime_secs_ago(path: &Path, secs_ago: u64) {
    let when = SystemTime::now()
        .checked_sub(Duration::from_secs(secs_ago))
        .expect("系统时间可回拨");
    let file = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap_or_else(|err| panic!("打开 {} 设置 mtime 失败：{err}", path.display()));
    file.set_times(fs::FileTimes::new().set_modified(when))
        .unwrap_or_else(|err| panic!("设置 {} mtime 失败：{err}", path.display()));
}

// ───────────────────────── C-P4-2：两段式替换 ─────────────────────────

#[test]
fn two_step_replaces_existing_target_and_keeps_unrelated_file() {
    let dir = TempDir::new("two-step-ok");
    let downloaded = dir.join("downloaded");
    let target = dir.join("pony");
    let unrelated = dir.join("keep.txt");
    let new_bytes = b"NEW-BINARY-CONTENT";
    write_file(&downloaded, new_bytes);
    write_file(&target, b"OLD-BINARY-CONTENT");
    write_file(&unrelated, b"unrelated");

    let receipt = install_via_two_step_rename(&downloaded, &target)
        .expect("两段式替换必须成功（既有目标可替换）");

    assert_eq!(receipt.target, target, "收据 target 必须等于目标路径");
    assert_eq!(receipt.bytes, new_bytes.len() as u64, "收据 bytes 必须等于新件字节数");
    assert_eq!(read_file(&target), new_bytes, "目标内容必须替换为新件");
    assert_eq!(read_file(&unrelated), b"unrelated", "无关文件必须原样保留");
    assert_no_temp_residue(dir.path(), "pony", "two-step-ok");
}

#[test]
fn two_step_creates_target_when_absent() {
    let dir = TempDir::new("two-step-create");
    let downloaded = dir.join("downloaded");
    let target = dir.join("pony");
    let new_bytes = b"FRESH-BINARY";
    write_file(&downloaded, new_bytes);

    let receipt = install_via_two_step_rename(&downloaded, &target)
        .expect("目标不存在时必须直接 temp→target 成功");

    assert_eq!(receipt.target, target, "收据 target 必须等于目标路径");
    assert_eq!(receipt.bytes, new_bytes.len() as u64, "收据 bytes 必须等于新件字节数");
    assert_eq!(read_file(&target), new_bytes, "目标内容必须等于下载件");
    assert_no_temp_residue(dir.path(), "pony", "two-step-create");
}

#[test]
fn two_step_missing_downloaded_keeps_existing_target() {
    let dir = TempDir::new("two-step-missing");
    let missing_downloaded = dir.join("missing-downloaded");
    let target = dir.join("pony");
    write_file(&target, b"OLD-TARGET");

    let error = install_via_two_step_rename(&missing_downloaded, &target)
        .expect_err("下载件不存在必须报错");

    assert!(
        matches!(error, UpdateError::NotWritable(_) | UpdateError::Io(_)),
        "下载件缺失必须归类为 NotWritable 或 Io，实际：{error:?}"
    );
    assert_eq!(read_file(&target), b"OLD-TARGET", "失败时既有目标必须保持不变");
    assert!(!missing_downloaded.exists(), "不得凭空创建下载件");
    assert_no_temp_residue(dir.path(), "pony", "two-step-missing");
}

// ───────────────────────── C-P4-2：回滚 ─────────────────────────

#[test]
fn rollback_restores_backup_content_and_removes_backup() {
    let dir = TempDir::new("rollback");
    let target = dir.join("pony");
    let backup = dir.join("pony.prev-4242");
    write_file(&target, b"NEW-BINARY");
    write_file(&backup, b"OLD-BINARY");

    rollback_install_from_backup(&backup, &target).expect("回滚必须成功");

    assert_eq!(read_file(&target), b"OLD-BINARY", "回滚后目标必须恢复为备份内容");
    assert!(!backup.exists(), "回滚成功后备份必须已被 rename 走（不存在）");
    assert_no_temp_residue(dir.path(), "pony", "rollback");
}

// ───────────────────── C-P4-2/§5.1：cleanup_stale_update_files ─────────────────────

#[test]
fn cleanup_restores_newest_backup_when_target_missing() {
    let dir = TempDir::new("cleanup-restore");
    let target = dir.join("pony");
    let newest_prev = dir.join("pony.prev-456");
    let older_old = dir.join("pony.old-123");
    write_file(&newest_prev, b"PREV-LATEST");
    write_file(&older_old, b"OLD-STALE");
    set_mtime_secs_ago(&older_old, STALE_MTIME_SECS);

    cleanup_stale_update_files(&target);

    assert!(target.exists(), "目标缺失时必须先由最新备份恢复目标");
    assert_eq!(read_file(&target), b"PREV-LATEST", "恢复内容必须来自最新备份（prev）");
    assert!(!newest_prev.exists(), "被恢复到目标的 prev 备份不得继续留盘");
    assert!(!older_old.exists(), "恢复后陈旧（≥46 分钟）的 old 备份必须被清理");
    assert_no_temp_residue(dir.path(), "pony", "cleanup-restore");
}

#[test]
fn cleanup_deletes_stale_update_files_and_preserves_unrelated() {
    let dir = TempDir::new("cleanup-stale");
    let target = dir.join("pony.exe");
    write_file(&target, b"TARGET");

    let stale = [
        "pony.exe.old-123",
        "pony.exe.prev-456",
        "pony.exe.new-789",
        "pony.exe.trash-11",
        "pony.exe.part",
    ];
    for name in stale {
        let path = dir.join(name);
        write_file(&path, name.as_bytes());
        set_mtime_secs_ago(&path, STALE_MTIME_SECS);
    }

    let preserved = [
        ("pony.exe.new-notes", b"notes".as_slice()),
        ("pony.exe.old-backup", b"backup".as_slice()),
        ("pony.exe.partners", b"partners".as_slice()),
        ("pony.exe.update.lock", b"lock".as_slice()),
        ("keep.txt", b"keep".as_slice()),
    ];
    for (name, bytes) in preserved {
        let path = dir.join(name);
        write_file(&path, bytes);
        set_mtime_secs_ago(&path, STALE_MTIME_SECS);
    }

    cleanup_stale_update_files(&target);

    assert_eq!(read_file(&target), b"TARGET", "目标本体不得被清理");
    for name in stale {
        assert!(!dir.join(name).exists(), "陈旧匹配件 {name} 必须被删除");
    }
    for (name, bytes) in preserved {
        let path = dir.join(name);
        assert!(path.exists(), "非匹配文件 {name} 必须保留");
        assert_eq!(read_file(&path), bytes, "非匹配文件 {name} 内容不得改动");
    }
}

#[test]
fn cleanup_preserves_fresh_matching_files() {
    let dir = TempDir::new("cleanup-fresh");
    let target = dir.join("pony.exe");
    write_file(&target, b"TARGET");

    let fresh = [
        "pony.exe.old-123",
        "pony.exe.prev-456",
        "pony.exe.new-789",
        "pony.exe.trash-11",
        "pony.exe.part",
    ];
    for name in fresh {
        write_file(&dir.join(name), name.as_bytes());
    }

    cleanup_stale_update_files(&target);

    assert_eq!(read_file(&target), b"TARGET", "目标本体不得被清理");
    for name in fresh {
        let path = dir.join(name);
        assert!(path.exists(), "新鲜（<45 分钟）匹配件 {name} 不得被误删");
        assert_eq!(read_file(&path), name.as_bytes(), "新鲜匹配件 {name} 内容不得改动");
    }
}

// ───────────────────────── C-P4-3：文案与源码静态断言 ─────────────────────────

#[test]
fn unsupported_platform_user_message_drops_windows_installer_copy() {
    let message = UpdateError::UnsupportedPlatform("detail-xyz".to_string()).user_message();

    assert!(message.contains("detail-xyz"), "user_message 必须保留 detail：{message}");
    for banned in ["Windows 请改用桌面端安装包", "桌面端安装包", "仅 Linux"] {
        assert!(
            !message.contains(banned),
            "UnsupportedPlatform 文案不得再含旧表述 {banned:?}：{message}"
        );
    }
}

#[test]
fn updater_source_wires_two_step_and_drops_old_copy() {
    let source = include_str!("../src/agent/updater.rs");

    assert!(
        !source.contains("自更新仅在 Linux/macOS 支持"),
        "updater.rs 不得残留「自更新仅在 Linux/macOS 支持」旧文案/短路"
    );
    assert!(
        !source.contains("Windows 请改用桌面端安装包"),
        "updater.rs 不得残留「Windows 请改用桌面端安装包」旧文案"
    );
    for needle in [
        "install_via_two_step_rename",
        "rollback_install_from_backup",
        "cleanup_stale_update_files",
    ] {
        assert!(source.contains(needle), "updater.rs 必须包含公开函数 {needle}");
    }
    assert!(
        source.matches("rollback_install_from_backup(").count() >= 2,
        "rollback_install_from_backup 除定义外必须有调用点（回滚统一走该函数）"
    );
}

// ───────────────────────── 既有单次原子安装不回归 ─────────────────────────

#[test]
fn install_atomically_still_replaces_target() {
    let dir = TempDir::new("install-atomically");
    let downloaded = dir.join("downloaded");
    let target = dir.join("pony");
    let new_bytes = b"ATOMIC-NEW-BINARY";
    write_file(&downloaded, new_bytes);
    write_file(&target, b"ATOMIC-OLD-BINARY");

    let receipt = install_atomically(&downloaded, &target).expect("install_atomically 必须成功");

    assert_eq!(receipt.target, target, "收据 target 必须等于目标路径");
    assert_eq!(receipt.bytes, new_bytes.len() as u64, "收据 bytes 必须等于新件字节数");
    assert_eq!(read_file(&target), new_bytes, "目标内容必须替换为新件");
    assert_no_temp_residue(dir.path(), "pony", "install-atomically");
}
