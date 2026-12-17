//! wave-p4 契约验收：`pony update --help` 平台文案（C-P4-3/9）。
//!
//! 契约真值源：`.dev-team/contract-matrix-wave-p4-install-and-windows-update.md`
//! （C-P4-3：平台行改为已发布三平台并说明 Windows 自更新首次可能 SmartScreen；
//!   清除「当前仅发布 linux-x86_64」与「桌面端安装包」）。
//!
//! 约束（§5.6）：必须经 `env!("CARGO_BIN_EXE_pony")` 驱动真实二进制，不查 PATH；
//! stdin=null、环境隔离；红相以旧文案断言失败呈现。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const PONY_BIN: &str = env!("CARGO_BIN_EXE_pony");

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "pony-p4-help-{label}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path)
            .unwrap_or_else(|err| panic!("创建隔离临时目录 {} 失败：{err}", path.display()));
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run_update_help(root: &TempRoot) -> Output {
    let base = root.path();
    let system_path = std::env::var_os("PATH")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| std::ffi::OsString::from("/usr/local/bin:/usr/bin:/bin"));
    Command::new(PONY_BIN)
        .args(["update", "--help"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .env("PATH", system_path)
        .env("HOME", base.join("home"))
        .env("XDG_CONFIG_HOME", base.join("xdg-config"))
        .env("XDG_DATA_HOME", base.join("xdg-data"))
        .env("PONY_AGENT_DATA_DIR", base.join("pony-agent-data"))
        .env("TERM", "dumb")
        .output()
        .unwrap_or_else(|err| panic!("spawn {PONY_BIN} 失败：{err}"))
}

#[test]
fn update_help_lists_three_published_platforms_and_windows_support() {
    let root = TempRoot::new("contract");
    let output = run_update_help(&root);
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        output.status.code(),
        Some(0),
        "`pony update --help` 必须 exit 0，实际：{:?}\n输出：{combined}",
        output.status
    );
    for needle in ["linux-x86_64", "linux-aarch64", "windows-x86_64", "SmartScreen"] {
        assert!(
            combined.contains(needle),
            "`pony update --help` 输出必须包含 {needle:?}，实际输出：\n{combined}"
        );
    }
    for banned in ["当前仅发布 linux-x86_64", "桌面端安装包"] {
        assert!(
            !combined.contains(banned),
            "`pony update --help` 输出不得再含旧文案 {banned:?}，实际输出：\n{combined}"
        );
    }
}
