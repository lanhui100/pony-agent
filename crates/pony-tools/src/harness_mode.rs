//! 会话级 Harness 模式存储（`Standard` | `Minimal`）。
//!
//! 优先级契约：单轮显式指定（`TurnInput.harness_mode` / CLI `--harness-mode`）
//! > 会话级覆盖（TUI `/mode minimal`）
//! > 全局持久化默认（`AppSettings.harness_mode`）
//! > `HarnessMode::Standard`。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};

pub use pony_protocol::harness_mode::{
    minimal_mode_allowed_tools, HarnessMode, VisionInputSupport, MINIMAL_MODE_BASE_TOOLS,
    MINIMAL_MODE_VISION_TOOL,
};

/// 显式会话级 Harness 模式存储，支持测试实例隔离与进程级默认入口。
#[derive(Debug, Clone, Default)]
pub struct HarnessModeStore {
    inner: Arc<Mutex<BTreeMap<String, HarnessMode>>>,
}

impl HarnessModeStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn global() -> &'static Self {
        static GLOBAL: OnceLock<HarnessModeStore> = OnceLock::new();
        GLOBAL.get_or_init(Self::new)
    }

    pub fn get(&self, session_id: &str) -> Option<HarnessMode> {
        let key = session_id.trim();
        if key.is_empty() {
            return None;
        }
        let map = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.get(key).copied()
    }

    pub fn set(&self, session_id: &str, mode: HarnessMode) {
        let key = session_id.trim();
        if key.is_empty() {
            return;
        }
        let mut map = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.insert(key.to_string(), mode);
    }

    pub fn clear(&self, session_id: &str) {
        let key = session_id.trim();
        if key.is_empty() {
            return;
        }
        let mut map = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.remove(key);
    }

    /// 按优先级解析本轮生效的 `HarnessMode`。
    pub fn resolve(
        &self,
        session_id: Option<&str>,
        explicit: Option<HarnessMode>,
        fallback: HarnessMode,
    ) -> HarnessMode {
        if let Some(mode) = explicit {
            return mode;
        }
        if let Some(session_mode) = session_id.and_then(|id| self.get(id)) {
            return session_mode;
        }
        fallback
    }
}

pub fn session_harness_mode(session_id: &str) -> Option<HarnessMode> {
    HarnessModeStore::global().get(session_id)
}

pub fn set_session_harness_mode(session_id: &str, mode: HarnessMode) {
    HarnessModeStore::global().set(session_id, mode);
}

pub fn clear_session_harness_mode(session_id: &str) {
    HarnessModeStore::global().clear(session_id);
}

pub fn resolve_harness_mode(
    session_id: Option<&str>,
    explicit: Option<HarnessMode>,
    fallback: HarnessMode,
) -> HarnessMode {
    HarnessModeStore::global().resolve(session_id, explicit, fallback)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_precedence_explicit_over_session_over_fallback() {
        let store = HarnessModeStore::new();
        assert_eq!(
            store.resolve(Some("s1"), None, HarnessMode::Standard),
            HarnessMode::Standard
        );
        assert_eq!(
            store.resolve(Some("s1"), None, HarnessMode::Minimal),
            HarnessMode::Minimal
        );

        store.set("s1", HarnessMode::Minimal);
        assert_eq!(
            store.resolve(Some("s1"), None, HarnessMode::Standard),
            HarnessMode::Minimal
        );
        assert_eq!(
            store.resolve(
                Some("s1"),
                Some(HarnessMode::Standard),
                HarnessMode::Minimal
            ),
            HarnessMode::Standard
        );

        store.clear("s1");
        assert_eq!(
            store.resolve(Some("s1"), None, HarnessMode::Standard),
            HarnessMode::Standard
        );
    }
}
