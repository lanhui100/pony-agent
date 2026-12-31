//! 会话级 **Autonomy 模式**（交互自治轴），与 [`pony_protocol::execution_policy::PermissionProfile`]
//! 正交，对标 [`crate::plan_mode`]。
//!
//! ## 为什么不动态修改 `tools` 列表
//!
//! 在交互会话（TUI / Desktop）中，`tools` 定义位于 Prefix KV-Cache 最顶端。若在会话中途
//! 动态增删 `ask_user`，会导致整条对话从 token 0 全量 Cache Miss。因此：
//! - CLI Headless 启动时继续由 `headless_*` recipe 静态不含 `ask_user`；
//! - 交互会话内切换 `Auto` 模式保持 `tools` 与冻结前缀零变动，通过两道防线确保无 HITL 打断：
//!   1. 尾部 `<system-reminder>` 增量注入 [`AUTONOMY_AUTO_POLICY`]（退出时由 `volatile_reminder_diff`
//!      发出 `Auto mode is inactive.`）；
//!   2. `governed_executor` 的 `autonomy_mode_gate` 硬拒绝 `ask_user`，不落盘、不弹窗、不挂起。
//!
//! ## 持久化
//!
//! 进程内 `Mutex` 注册表 + JSON sidecar（`*.tmp` + rename 原子写），键为 session id，
//! 由 `PONY_AGENT_AUTONOMY_MODE_STORE_PATH` 覆盖路径。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use pony_protocol::AutonomyMode;
use serde::{Deserialize, Serialize};

/// Auto（自动）模式激活期注入尾部 `<system-reminder>` 的策略段。
///
/// 仅进入动态上下文层，稳定层系统提示与 `tools` 数组零变更，保证 KV-Cache 100% 命中。
pub const AUTONOMY_AUTO_POLICY: &str = "Auto mode is active: the user authorized you to proceed autonomously toward the goal without asking clarifying questions. Do not call Ask; make reasonable decisions using your best judgment and note key assumptions in your final response.";

/// 切换至 Auto 模式时用于自动结算未决 `Pending` Ask 的合成回答文案。
pub const AUTO_MODE_SETTLE_ASK_ANSWER: &str = "用户已切换至自动（Auto）模式，授权你直接按推荐或最佳方案自主推进，无需等待确认。";

/// 一条会话的自治模式状态。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutonomyModeState {
    pub mode: AutonomyMode,
    #[serde(default)]
    pub revision: u64,
}

impl AutonomyModeState {
    #[must_use]
    pub const fn is_autonomous(&self) -> bool {
        self.mode.is_autonomous()
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedAutonomyStore {
    #[serde(default)]
    sessions: BTreeMap<String, AutonomyModeState>,
}

fn registry() -> &'static Mutex<BTreeMap<String, AutonomyModeState>> {
    static REGISTRY: OnceLock<Mutex<BTreeMap<String, AutonomyModeState>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(load_store_from_disk()))
}

fn store_path() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("PONY_AGENT_AUTONOMY_MODE_STORE_PATH") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    if let Ok(data_dir) = std::env::var("PONY_AGENT_DATA_DIR") {
        let trimmed = data_dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("autonomy_mode_store.json"));
        }
    }
    dirs::home_dir().map(|home| home.join(".pony-agent").join("autonomy_mode_store.json"))
}

fn load_store_from_disk() -> BTreeMap<String, AutonomyModeState> {
    let Some(path) = store_path() else {
        return BTreeMap::new();
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return BTreeMap::new();
    };
    serde_json::from_slice::<PersistedAutonomyStore>(&bytes)
        .map(|s| s.sessions)
        .unwrap_or_default()
}

fn save_store_to_disk(map: &BTreeMap<String, AutonomyModeState>) {
    let Some(path) = store_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            tracing::warn!(
                target: "autonomy_mode",
                path = %parent.display(),
                error = %err,
                "failed to create autonomy mode store directory"
            );
            return;
        }
    }
    let payload = PersistedAutonomyStore {
        sessions: map.clone(),
    };
    let bytes = match serde_json::to_vec_pretty(&payload) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(
                target: "autonomy_mode",
                error = %err,
                "failed to serialize autonomy mode store"
            );
            return;
        }
    };
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    if let Err(err) = std::fs::write(&tmp, &bytes) {
        tracing::warn!(
            target: "autonomy_mode",
            path = %tmp.display(),
            error = %err,
            "failed to write autonomy mode temp file"
        );
        return;
    }
    if let Err(err) = std::fs::rename(&tmp, &path) {
        tracing::warn!(
            target: "autonomy_mode",
            from = %tmp.display(),
            to = %path.display(),
            error = %err,
            "failed to atomically replace autonomy mode store"
        );
        let _ = std::fs::remove_file(&tmp);
    }
}

/// 读取指定会话的自治模式状态（默认 `Interactive`）。
#[must_use]
pub fn autonomy_mode_state(session_id: &str) -> AutonomyModeState {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return AutonomyModeState::default();
    }
    let guard = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.get(trimmed).cloned().unwrap_or_default()
}

/// 指定会话当前是否处于 `Autonomous`（自动）模式。
#[must_use]
pub fn is_autonomous(session_id: &str) -> bool {
    autonomy_mode_state(session_id).is_autonomous()
}

/// 设置指定会话的自治模式并持久化。
pub fn set_mode(session_id: &str, mode: AutonomyMode) -> AutonomyModeState {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return AutonomyModeState { mode, revision: 0 };
    }
    let mut guard = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = guard.entry(trimmed.to_string()).or_default();
    if entry.mode != mode {
        entry.mode = mode;
        entry.revision = entry.revision.saturating_add(1);
        let snapshot = entry.clone();
        save_store_to_disk(&guard);
        snapshot
    } else {
        entry.clone()
    }
}

/// 若指定会话处于 `Autonomous`（自动）模式，返回尾部 `<system-reminder>` 策略段；否则返回 `None`。
#[must_use]
pub fn volatile_policy_note(session_id: &str) -> Option<&'static str> {
    is_autonomous(session_id).then_some(AUTONOMY_AUTO_POLICY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autonomy_mode_toggles_and_produces_volatile_note() {
        let sid = format!("autonomy-unit-{}", std::process::id());
        let initial = set_mode(&sid, AutonomyMode::Interactive);
        assert!(!initial.is_autonomous());
        assert_eq!(volatile_policy_note(&sid), None);

        let auto = set_mode(&sid, AutonomyMode::Autonomous);
        assert!(auto.is_autonomous());
        assert_eq!(volatile_policy_note(&sid), Some(AUTONOMY_AUTO_POLICY));

        let back = set_mode(&sid, AutonomyMode::Interactive);
        assert!(!back.is_autonomous());
        assert!(back.revision > auto.revision);
        assert_eq!(volatile_policy_note(&sid), None);

        // 清理测试 session 键，避免污染本机 sidecar
        let mut guard = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(&sid);
        save_store_to_disk(&guard);
    }
}
