//! 模型偏好持久化：默认模型（Ctrl+D）与优选列表（Ctrl+F）。
//!
//! 存储与 `providers.json` 同目录（`<config_dir>/pony-agent/model-preferences.json`），
//! 但与注册表**解耦**：注册表结构被前端 TypeScript 契约锁定，偏好属于纯 UI 侧派生状态，
//! 因此单独成文件，避免污染 provider 契约与迁移链。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

/// 模型偏好快照。字段缺失一律按空处理（向前兼容旧文件）。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ModelPreferences {
    /// 默认模型 id（Ctrl+D 设定；`None` = 未设过）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// 优选模型 id 列表（Ctrl+F 切换；保持插入顺序，用于「优选」栏排序）。
    #[serde(default)]
    pub preferred: Vec<String>,
    /// 允许 Lead 委派子智能体/队友时选用的模型委派池（保持插入顺序，去重）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delegation_pool: Vec<String>,
}

impl ModelPreferences {
    pub fn is_preferred(&self, model_id: &str) -> bool {
        self.preferred.iter().any(|id| id == model_id)
    }

    /// 切换优选状态，返回切换后是否处于优选。
    pub fn toggle_preferred(&mut self, model_id: &str) -> bool {
        if let Some(pos) = self.preferred.iter().position(|id| id == model_id) {
            self.preferred.remove(pos);
            false
        } else {
            self.preferred.push(model_id.to_string());
            true
        }
    }

    /// 按优选顺序排序给定的模型 id 序列（未优选者保持原顺序排在后面）。
    pub fn order_preferred<'a, I>(&self, ids: I) -> Vec<String>
    where
        I: IntoIterator<Item = &'a str>,
    {
        let ids: Vec<&str> = ids.into_iter().collect();
        let mut out: Vec<String> = Vec::new();
        for pref in &self.preferred {
            if ids.iter().any(|id| *id == pref.as_str()) && !out.iter().any(|id| id == pref) {
                out.push(pref.clone());
            }
        }
        for id in ids {
            if !out.iter().any(|existing| existing == id) {
                out.push(id.to_string());
            }
        }
        out
    }

    pub fn is_in_delegation_pool(&self, model_id: &str) -> bool {
        let needle = model_id.trim();
        !needle.is_empty() && self.delegation_pool.iter().any(|id| id.trim() == needle)
    }

    /// 切换某模型是否进入委派池，返回切换后是否处于池中。
    pub fn toggle_delegation_pool(&mut self, model_id: &str) -> bool {
        let needle = model_id.trim();
        if needle.is_empty() {
            return false;
        }
        if let Some(pos) = self.delegation_pool.iter().position(|id| id.trim() == needle) {
            self.delegation_pool.remove(pos);
            false
        } else {
            self.delegation_pool.push(needle.to_string());
            true
        }
    }

    /// 整体替换委派池（自动 trim、忽略空串、去重并保持首次出现顺序）。
    pub fn set_delegation_pool(&mut self, model_ids: Vec<String>) {
        let mut deduped = Vec::new();
        for raw in model_ids {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !deduped.iter().any(|existing: &String| existing == trimmed) {
                deduped.push(trimmed.to_string());
            }
        }
        self.delegation_pool = deduped;
    }
}

/// JSON 文件存储（原子写：先写临时文件再 rename，避免半截文件）。
pub struct ModelPreferencesStore {
    path: PathBuf,
}

impl Default for ModelPreferencesStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ModelPreferencesStore {
    pub fn new() -> Self {
        let mut path = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
        path.push("pony-agent");
        path.push("model-preferences.json");
        Self { path }
    }

    pub fn with_path(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    /// 读取偏好；文件缺失/损坏一律退化为空偏好（绝不因为偏好文件坏掉而阻塞启动）。
    pub fn load(&self) -> ModelPreferences {
        let Ok(raw) = fs::read_to_string(&self.path) else {
            return ModelPreferences::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self, prefs: &ModelPreferences) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|error| format!("创建偏好目录失败: {error}"))?;
        }
        let payload = serde_json::to_string_pretty(prefs)
            .map_err(|error| format!("序列化模型偏好失败: {error}"))?;
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, payload).map_err(|error| format!("写入模型偏好失败: {error}"))?;
        fs::rename(&tmp, &self.path).map_err(|error| format!("落盘模型偏好失败: {error}"))?;
        Ok(())
    }

    /// Ctrl+D：设为默认模型并立即持久化。
    pub fn set_default_model(&self, model_id: &str) -> Result<ModelPreferences, String> {
        let mut prefs = self.load();
        prefs.default_model = Some(model_id.to_string());
        self.save(&prefs)?;
        Ok(prefs)
    }

    /// Ctrl+F：切换优选并立即持久化，返回切换后的偏好快照与「现在是否优选」。
    pub fn toggle_preferred(&self, model_id: &str) -> Result<(ModelPreferences, bool), String> {
        let mut prefs = self.load();
        let now_preferred = prefs.toggle_preferred(model_id);
        self.save(&prefs)?;
        Ok((prefs, now_preferred))
    }

    /// 切换模型是否加入委派池并持久化，返回切换后的偏好快照与「现在是否在池中」。
    pub fn toggle_delegation_pool(&self, model_id: &str) -> Result<(ModelPreferences, bool), String> {
        let mut prefs = self.load();
        if model_id.trim().is_empty() {
            return Ok((prefs, false));
        }
        let in_pool = prefs.toggle_delegation_pool(model_id);
        self.save(&prefs)?;
        Ok((prefs, in_pool))
    }

    /// 整体更新委派池并持久化。
    pub fn set_delegation_pool(&self, model_ids: Vec<String>) -> Result<ModelPreferences, String> {
        let mut prefs = self.load();
        prefs.set_delegation_pool(model_ids);
        self.save(&prefs)?;
        Ok(prefs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!("pony-model-prefs-{}-{}", std::process::id(), name))
            .join("model-preferences.json")
    }

    #[test]
    fn missing_file_loads_empty_preferences() {
        let store = ModelPreferencesStore::with_path(temp_path("missing"));
        assert_eq!(store.load(), ModelPreferences::default());
    }

    #[test]
    fn set_default_model_round_trips() {
        let path = temp_path("default");
        let store = ModelPreferencesStore::with_path(&path);
        store.set_default_model("gpt-5.4").unwrap();
        let loaded = ModelPreferencesStore::with_path(&path).load();
        assert_eq!(loaded.default_model.as_deref(), Some("gpt-5.4"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn toggle_preferred_is_idempotent_pair() {
        let path = temp_path("toggle");
        let store = ModelPreferencesStore::with_path(&path);
        let (prefs, on) = store.toggle_preferred("deepseek-v4-pro").unwrap();
        assert!(on);
        assert!(prefs.is_preferred("deepseek-v4-pro"));
        let (prefs, on) = store.toggle_preferred("deepseek-v4-pro").unwrap();
        assert!(!on);
        assert!(!prefs.is_preferred("deepseek-v4-pro"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn corrupted_file_degrades_to_default() {
        let path = temp_path("corrupted");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{not json").unwrap();
        let store = ModelPreferencesStore::with_path(&path);
        assert_eq!(store.load(), ModelPreferences::default());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn order_preferred_puts_marked_models_first() {
        let mut prefs = ModelPreferences::default();
        prefs.toggle_preferred("b");
        prefs.toggle_preferred("c");
        let ordered = prefs.order_preferred(["a", "b", "c"].into_iter());
        assert_eq!(ordered, vec!["b", "c", "a"]);
    }

    #[test]
    fn delegation_pool_toggle_and_set_round_trips() {
        let path = temp_path("delegation-pool");
        let store = ModelPreferencesStore::with_path(&path);
        let (prefs, on) = store.toggle_delegation_pool("gpt-5.4").unwrap();
        assert!(on);
        assert!(prefs.is_in_delegation_pool("gpt-5.4"));

        let prefs = store
            .set_delegation_pool(vec![
                "  gpt-5.4 ".to_string(),
                "".to_string(),
                "gemini-2.5-flash".to_string(),
                "gpt-5.4".to_string(),
            ])
            .unwrap();
        assert_eq!(prefs.delegation_pool, vec!["gpt-5.4", "gemini-2.5-flash"]);

        let loaded = ModelPreferencesStore::with_path(&path).load();
        assert_eq!(loaded.delegation_pool, vec!["gpt-5.4", "gemini-2.5-flash"]);

        let (prefs, on) = store.toggle_delegation_pool("gpt-5.4").unwrap();
        assert!(!on);
        assert_eq!(prefs.delegation_pool, vec!["gemini-2.5-flash"]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn legacy_preferences_without_delegation_pool_load_cleanly() {
        let path = temp_path("legacy-no-pool");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"defaultModel":"gpt-5.4","preferred":["gpt-5.4"]}"#).unwrap();
        let loaded = ModelPreferencesStore::with_path(&path).load();
        assert_eq!(loaded.default_model.as_deref(), Some("gpt-5.4"));
        assert!(loaded.delegation_pool.is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
