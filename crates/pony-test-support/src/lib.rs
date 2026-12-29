//! 共享测试夹具与内存存储桩（供工作区各 crate 集成测试复用，避免 `pony-agent-core`
//! 通过 dev-dependencies 自引用 `test-support` 特性触发二次编译）。

pub mod cassette_replay;

use pony_storage::session::SessionStore;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

static PROCESS_ENV_LOCK: Mutex<()> = Mutex::new(());

/// 同一集成测试套件二进制内所有修改或读取共享进程环境 / 全局 OTel 状态的用例共用一把锁。
pub fn env_lock() -> MutexGuard<'static, ()> {
    PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// B230：跨平台测试路径工具（剥离 Windows `\\?\` verbatim 前缀）。
pub fn deverbatim(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    let normalized = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    };
    PathBuf::from(normalized)
}

/// 将模块内测试函数名解析为当前集成测试二进制在 `cargo test -- --exact` 下的完整过滤名。
pub fn exact_filter(module_path: &str, fn_name: &str) -> String {
    match module_path.split_once("::") {
        Some((_, rel)) => format!("{rel}::{fn_name}"),
        None => fn_name.to_string(),
    }
}

/// 构造隔离的内存会话存储（不落盘、不触及真实用户会话库）。
///
/// 内存后端本体只有一份：`pony_storage::session::SessionStore::memory_only()`
/// （`#[doc(hidden)]`，仅测试形态使用）。本 crate 曾经自带一份逐字相同的
/// `MemorySessionBackend` + 临时附件目录回收逻辑，2026-11-28 收敛到单源 —— 两份
/// 各自演化时「测试是否真的不落盘」这条前提会悄悄分叉，而不会有任何用例变红。
pub fn memory_only_session_store() -> SessionStore {
    SessionStore::memory_only()
}

/// 解析 `pony` 可执行文件路径（供跨 crate 集成测试复用，避免编译期绑定单一 crate 的 bin 环境变量）。
///
/// 解析顺序：优先 `PONY_BIN` 环境变量 → 当前 target 目录的 `{debug,release}/pony[.exe]` →
/// 若尚未构建则按当前 `target-dir` 触发一次 `cargo build -p pony-tui --bin pony` 后定位。
/// 不复制、不硬链接。
pub fn pony_bin() -> PathBuf {
    static BIN_PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BIN_PATH
        .get_or_init(|| {
            if let Some(explicit) = std::env::var_os("PONY_BIN") {
                let p = PathBuf::from(explicit);
                if p.exists() {
                    return p;
                }
            }
            let exe_name = if cfg!(windows) { "pony.exe" } else { "pony" };
            let current = std::env::current_exe().expect("resolve current_exe");
            // current_exe: <target-dir>/<profile>/deps/<test-bin>
            let profile_dir = current
                .parent()
                .and_then(|p| p.parent())
                .expect("resolve target profile dir");
            let target_dir = profile_dir.parent().expect("resolve target dir");
            let mut candidates = vec![profile_dir.join(exe_name)];
            for profile in ["debug", "release"] {
                let candidate = target_dir.join(profile).join(exe_name);
                if !candidates.contains(&candidate) {
                    candidates.push(candidate);
                }
            }
            for candidate in &candidates {
                if candidate.exists() {
                    return candidate.clone();
                }
            }
            let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(|p| p.parent())
                .expect("resolve workspace root");
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let status = std::process::Command::new(cargo)
                .current_dir(workspace_root)
                .arg("build")
                .arg("--manifest-path")
                .arg(workspace_root.join("crates/pony-tui/Cargo.toml"))
                .arg("--target-dir")
                .arg(target_dir)
                .arg("--bin")
                .arg("pony")
                .status()
                .expect("spawn cargo build -p pony-tui --bin pony");
            assert!(status.success(), "构建 pony 失败（status={status:?}）");
            candidates
                .iter()
                .find(|candidate| candidate.exists())
                .cloned()
                .unwrap_or_else(|| {
                    panic!(
                        "构建后仍未找到 pony 二进制（target-dir={}）",
                        target_dir.display()
                    )
                })
        })
        .clone()
}
