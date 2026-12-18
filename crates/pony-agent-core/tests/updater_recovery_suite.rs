//! wave-p4 独立复验：补齐 `updater_replace_suite.rs` 未覆盖的 FIX-1 行为（恢复源筛选 /
//! 恢复失败保护 / 安装失败保留备份 / 手动恢复备份不被清理 / UnsupportedPlatform 文案）。
//!
//! 约束：每例自建唯一临时目录并 Drop 清理；不使用 `#[should_panic]` / `catch_unwind`。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pony_agent_core::agent::updater::{
    cleanup_stale_update_files, install_atomically, install_via_two_step_rename,
    UpdateError,
};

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
            "pony-updater-recovery-{}-{seq}-{nanos}-{label}",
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

/// 用 `File::set_times` / `FileTimes` 把文件 mtime 回拨指定秒数。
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

#[cfg(unix)]
struct ReadOnlyDir {
    path: PathBuf,
}

#[cfg(unix)]
impl ReadOnlyDir {
    fn lock(path: &Path) -> Self {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o555))
            .unwrap_or_else(|err| panic!("设置只读权限 {} 失败：{err}", path.display()));
        Self {
            path: path.to_path_buf(),
        }
    }
}

#[cfg(unix)]
impl Drop for ReadOnlyDir {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o755));
    }
}

// ───────────── 1. 目标缺失时从 `.prev-<digits>` / `.old-<digits>` 中恢复 mtime 最新者 ─────────────

#[test]
fn cleanup_restores_newest_between_stale_prev_and_old() {
    let dir = TempDir::new("restore-newest-stale");
    let target = dir.join("pony");
    let older_prev = dir.join("pony.prev-111");
    let newer_old = dir.join("pony.old-222");
    write_file(&older_prev, b"PREV-OLDER");
    write_file(&newer_old, b"OLD-NEWER");
    // 两份都超过 45 分钟陈旧阈值，仅靠 mtime 区分新旧（old 比 prev 新）。
    set_mtime_secs_ago(&older_prev, 7_200);
    set_mtime_secs_ago(&newer_old, 3_000);

    cleanup_stale_update_files(&target);

    assert!(target.exists(), "目标缺失时必须由最新备份恢复");
    assert_eq!(
        read_file(&target),
        b"OLD-NEWER",
        "必须恢复为 mtime 最新者（.old-222），而非更旧的 .prev-111"
    );
    assert!(!newer_old.exists(), "被恢复到目标的 .old-222 不得继续留盘");
    assert!(!older_prev.exists(), "恢复后更旧的陈旧 .prev-111 必须被清理");
}

// ───────────── 2. 恢复候选排除目录与符号链接（仅常规文件可作恢复源） ─────────────

#[cfg(unix)]
#[test]
fn cleanup_restore_ignores_directory_and_symlink_backups() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new("restore-exclude");
    let target = dir.join("pony");
    let dir_candidate = dir.join("pony.prev-111");
    let symlink_candidate = dir.join("pony.prev-222");
    let regular_backup = dir.join("pony.prev-333");
    let symlink_source = dir.join("link-source");

    fs::create_dir(&dir_candidate)
        .unwrap_or_else(|err| panic!("创建目录候选 {} 失败：{err}", dir_candidate.display()));
    write_file(&symlink_source, b"SYMLINK-SOURCE");
    symlink(&symlink_source, &symlink_candidate)
        .unwrap_or_else(|err| panic!("创建符号链接候选 {} 失败：{err}", symlink_candidate.display()));
    write_file(&regular_backup, b"REGULAR-BACKUP");
    set_mtime_secs_ago(&regular_backup, 6_000);

    cleanup_stale_update_files(&target);

    let meta = fs::symlink_metadata(&target).expect("目标必须被恢复");
    assert!(
        meta.file_type().is_file(),
        "恢复出的目标必须是常规文件，不得是符号链接或目录"
    );
    assert_eq!(
        read_file(&target),
        b"REGULAR-BACKUP",
        "只能从常规备份 .prev-333 恢复，符号链接/目录不得作为恢复源"
    );
    assert!(!regular_backup.exists(), "被消费的常规备份应已 rename 成目标");
    assert!(
        fs::symlink_metadata(&dir_candidate).is_ok(),
        "目录候选 .prev-111 不得被当作恢复源或被误删"
    );
}

// ───────────── 3. 恢复失败（rename 不可写）不得删除任何备份 ─────────────

#[cfg(unix)]
#[test]
fn cleanup_restore_failure_keeps_all_backups_and_missing_target() {
    let root = TempDir::new("restore-fail");
    let locked_dir = root.join("ro");
    fs::create_dir(&locked_dir).expect("创建只读子目录");
    let target = locked_dir.join("pony");
    let backup_prev = locked_dir.join("pony.prev-123");
    let backup_old = locked_dir.join("pony.old-456");
    write_file(&backup_prev, b"BACKUP-PREV");
    write_file(&backup_old, b"BACKUP-OLD");
    set_mtime_secs_ago(&backup_old, 7_200);

    let _guard = ReadOnlyDir::lock(&locked_dir);
    cleanup_stale_update_files(&target);

    assert!(
        fs::symlink_metadata(&target).is_err(),
        "rename 失败时目标必须仍缺失"
    );
    assert!(backup_prev.exists(), "恢复失败时不得删除 .prev 备份");
    assert_eq!(read_file(&backup_prev), b"BACKUP-PREV", "备份内容不得改动");
    assert!(backup_old.exists(), "恢复失败时不得删除陈旧 .old 备份");
    assert_eq!(read_file(&backup_old), b"BACKUP-OLD", "备份内容不得改动");
}

// ───────────── 4. install_atomically 失败时目标/备份均不得被触碰 ─────────────

#[test]
fn install_atomically_failure_preserves_target_and_existing_backup() {
    let root = TempDir::new("atomic-fail");
    let missing_downloaded = root.join("missing-downloaded");

    // 4a：目标存在 ⇒ 目标内容不变。
    let target_dir = root.join("existing");
    fs::create_dir(&target_dir).expect("创建目标子目录");
    let target = target_dir.join("pony");
    write_file(&target, b"OLD-TARGET");

    let error = install_atomically(&missing_downloaded, &target)
        .expect_err("下载件缺失必须返回 Err");
    assert!(
        matches!(error, UpdateError::Io(_) | UpdateError::NotWritable(_)),
        "下载件缺失应归类为 Io / NotWritable，实际：{error:?}"
    );
    assert!(!error.user_message().is_empty(), "错误必须给出非空用户说明");
    assert_eq!(read_file(&target), b"OLD-TARGET", "失败时既有目标必须保持不变");

    // 4b：目标不存在 + 同目录已有 `.old-<digits>` 备份 ⇒ 备份必须保留。
    let absent_dir = root.join("absent");
    fs::create_dir(&absent_dir).expect("创建缺失目标子目录");
    let absent_target = absent_dir.join("pony");
    let backup = absent_dir.join("pony.old-777");
    write_file(&backup, b"KEEP-OLD-BACKUP");

    let error = install_atomically(&missing_downloaded, &absent_target)
        .expect_err("下载件缺失必须返回 Err（目标缺失场景）");
    assert!(
        matches!(error, UpdateError::Io(_) | UpdateError::NotWritable(_)),
        "下载件缺失应归类为 Io / NotWritable，实际：{error:?}"
    );
    assert!(
        !absent_target.exists(),
        "失败时不得凭空创建目标"
    );
    assert!(backup.exists(), "失败时已有 .old 备份必须保留");
    assert_eq!(read_file(&backup), b"KEEP-OLD-BACKUP", "备份内容不得改动");
}

// ───────────── 5. 两段式替换在目标父目录只读时失败且不破坏既有状态 ─────────────

#[cfg(unix)]
#[test]
fn two_step_rename_failure_on_readonly_parent_preserves_target_and_backup() {
    let root = TempDir::new("two-step-ro");
    let downloaded = root.join("downloaded");
    write_file(&downloaded, b"NEW-BINARY");

    let locked_dir = root.join("ro");
    fs::create_dir(&locked_dir).expect("创建只读目标目录");
    let target = locked_dir.join("pony");
    let backup = locked_dir.join("pony.prev-321");
    write_file(&target, b"OLD-TARGET");
    write_file(&backup, b"EXISTING-PREV-BACKUP");

    let _guard = ReadOnlyDir::lock(&locked_dir);
    let error = install_via_two_step_rename(&downloaded, &target)
        .expect_err("目标父目录只读必须返回 Err");

    assert!(
        matches!(error, UpdateError::NotWritable(_)),
        "只读目录导致的失败应归类为 NotWritable，实际：{error:?}"
    );
    assert!(!error.user_message().is_empty(), "错误文案必须非空");
    assert_eq!(read_file(&target), b"OLD-TARGET", "失败时既有目标内容不得改动");
    assert!(backup.exists(), "失败时既有 .prev 备份必须保留");
    assert_eq!(read_file(&backup), b"EXISTING-PREV-BACKUP", "备份内容不得改动");
    assert!(
        !locked_dir.join(format!("pony.new-{}", std::process::id())).exists(),
        "失败路径不得残留临时件"
    );
}

// ───────────── 6. 手动恢复备份 `.recover-manual-<pid>` 不被陈旧清理删除 ─────────────

#[test]
fn cleanup_keeps_manual_recovery_backup_even_when_stale() {
    let dir = TempDir::new("manual-recovery");
    let target = dir.join("pony");
    write_file(&target, b"CURRENT-TARGET");

    let recover = dir
        .path()
        .join(format!("pony.recover-manual-{}", std::process::id()));
    write_file(&recover, b"MANUAL-RECOVERY-BINARY");
    // 回拨 2 小时（远超 45 分钟陈旧阈值），目标存在，不得误删。
    set_mtime_secs_ago(&recover, 2 * 60 * 60);

    cleanup_stale_update_files(&target);

    assert!(recover.exists(), "recover-manual 备份不得被陈旧清理删除");
    assert_eq!(
        read_file(&recover),
        b"MANUAL-RECOVERY-BINARY",
        "recover-manual 备份内容不得改动"
    );
    assert_eq!(read_file(&target), b"CURRENT-TARGET", "目标本体不得被改动");
}

// ───────────── 7. UnsupportedPlatform 文案口径 ─────────────

#[test]
fn unsupported_platform_user_message_keeps_detail_and_drops_old_copy() {
    let message = UpdateError::UnsupportedPlatform("detail-xyz".to_string()).user_message();

    assert!(
        message.contains("detail-xyz"),
        "user_message 必须包含 detail：{message}"
    );
    for banned in ["桌面端安装包", "仅 Linux"] {
        assert!(
            !message.contains(banned),
            "UnsupportedPlatform 文案不得包含旧表述 {banned:?}：{message}"
        );
    }
}
