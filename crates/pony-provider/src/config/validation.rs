//! `providers.json` 严格格式与语义校验及偏好列表归一化。
//!
//! 单一真源（`providers.json`）在落盘前与加载时均执行严格校验：
//! - 拒绝顶层与 provider 级未知字段（防止旧键名、拼写错误静默漂移）；
//! - 校验 `providers` 非空、id 唯一、`selected_provider_id` 与各 provider 的 `selected_model_id` 引用有效；
//! - 校验 `preferred_model_ids` 与 `delegation_pool` 为非空字符串数组并去重保序。

use super::{ProviderConfigStorage, ProviderRegistryStorage, ProviderRegistryStore, ProviderRegistryView};
use std::fs;
use std::collections::HashSet;

const ALLOWED_TOP_LEVEL_KEYS: &[&str] = &[
    "providers",
    "selected_provider_id",
    "failover_provider_ids",
    "upstream_policy",
    "preferred_model_ids",
    "delegation_pool",
];

const ALLOWED_PROVIDER_KEYS: &[&str] = &[
    "id",
    "name",
    "protocol",
    "base_url",
    "auth_type",
    "api_key_env_var",
    "secret_ref",
    "api_key_value",
    "supported_protocols",
    "endpoints",
    "models",
    "selected_model_id",
];

/// 校验磁盘原始 JSON 结构（严格格式校验：拒绝未知字段与非法类型）。
pub(super) fn validate_registry_json(raw: &str) -> Result<(), String> {
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|err| format!("providers.json JSON 语法错误: {err}"))?;
    let Some(root) = value.as_object() else {
        return Err("providers.json 顶层必须是 JSON 对象".to_string());
    };

    for key in root.keys() {
        if !ALLOWED_TOP_LEVEL_KEYS.contains(&key.as_str()) {
            return Err(format!("providers.json 包含未定义的顶层字段 `{key}`"));
        }
    }

    if let Some(selected) = root.get("selected_provider_id") {
        match selected {
            serde_json::Value::Null => {}
            serde_json::Value::String(text) if !text.trim().is_empty() => {}
            _ => {
                return Err(
                    "providers.json 的 `selected_provider_id` 必须为非空字符串或 null".to_string(),
                );
            }
        }
    }

    validate_optional_string_array(root, "preferred_model_ids")?;
    validate_optional_string_array(root, "delegation_pool")?;

    let Some(providers) = root.get("providers").and_then(serde_json::Value::as_array) else {
        return Err("providers.json 缺少有效的 `providers` 数组".to_string());
    };
    if providers.is_empty() {
        return Err("providers.json 的 `providers` 不能为空".to_string());
    }

    for (idx, item) in providers.iter().enumerate() {
        let Some(provider_obj) = item.as_object() else {
            return Err(format!("providers[{idx}] 必须是 JSON 对象"));
        };
        for key in provider_obj.keys() {
            if !ALLOWED_PROVIDER_KEYS.contains(&key.as_str()) {
                return Err(format!("providers[{idx}] 包含未定义字段 `{key}`"));
            }
        }
        if let Some(selected_model) = provider_obj.get("selected_model_id") {
            match selected_model {
                serde_json::Value::Null => {}
                serde_json::Value::String(text) if !text.trim().is_empty() => {}
                _ => {
                    return Err(format!(
                        "providers[{idx}].selected_model_id 必须为非空字符串或 null"
                    ));
                }
            }
        }
        let Some(models) = provider_obj
            .get("models")
            .and_then(serde_json::Value::as_array)
        else {
            return Err(format!("providers[{idx}] 缺少有效的 `models` 数组"));
        };
        if models.is_empty() {
            return Err(format!("providers[{idx}].models 不能为空"));
        }
    }

    Ok(())
}

fn validate_optional_string_array(
    root: &serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> Result<(), String> {
    let Some(val) = root.get(field) else {
        return Ok(());
    };
    let Some(items) = val.as_array() else {
        return Err(format!("providers.json 的 `{field}` 必须是字符串数组"));
    };
    for (idx, item) in items.iter().enumerate() {
        let Some(text) = item.as_str() else {
            return Err(format!("providers.json 的 `{field}[{idx}]` 必须是字符串"));
        };
        if text.trim().is_empty() {
            return Err(format!("providers.json 的 `{field}[{idx}]` 不能为空字符串"));
        }
    }
    Ok(())
}

/// 校验反序列化后的注册表语义一致性（唯一性、引用完整性、非空约束）。
pub(super) fn validate_registry_storage_semantics(
    storage: &ProviderRegistryStorage,
) -> Result<(), String> {
    if storage.providers.is_empty() {
        return Err("providers.json 必须至少包含一个 provider".to_string());
    }

    let mut provider_ids = HashSet::with_capacity(storage.providers.len());
    for (idx, provider) in storage.providers.iter().enumerate() {
        validate_provider_semantics(idx, provider, &mut provider_ids)?;
    }

    if let Some(selected_provider) = storage.selected_provider_id.as_deref() {
        let trimmed = selected_provider.trim();
        if trimmed.is_empty() || !provider_ids.contains(trimmed) {
            return Err(format!(
                "providers.json 的 `selected_provider_id` (`{selected_provider}`) 不存在于 `providers` 列表中"
            ));
        }
    }

    for (idx, item) in storage.preferred_model_ids.iter().enumerate() {
        if item.trim().is_empty() {
            return Err(format!(
                "providers.json 的 `preferred_model_ids[{idx}]` 不能为空"
            ));
        }
    }
    for (idx, item) in storage.delegation_pool.iter().enumerate() {
        if item.trim().is_empty() {
            return Err(format!(
                "providers.json 的 `delegation_pool[{idx}]` 不能为空"
            ));
        }
    }

    Ok(())
}

fn validate_provider_semantics<'a>(
    idx: usize,
    provider: &'a ProviderConfigStorage,
    seen_provider_ids: &mut HashSet<&'a str>,
) -> Result<(), String> {
    let id = provider.id.trim();
    if id.is_empty() {
        return Err(format!("providers[{idx}].id 不能为空"));
    }
    if !seen_provider_ids.insert(id) {
        return Err(format!("providers.json 存在重复的 provider id `{id}`"));
    }
    if provider.name.trim().is_empty() {
        return Err(format!("providers[{idx}] (`{id}`) 的 `name` 不能为空"));
    }
    if provider.models.is_empty() {
        return Err(format!("providers[{idx}] (`{id}`) 的 `models` 不能为空"));
    }

    let mut model_ids = HashSet::with_capacity(provider.models.len());
    for (m_idx, model) in provider.models.iter().enumerate() {
        let mid = model.id.trim();
        if mid.is_empty() {
            return Err(format!("providers[{idx}].models[{m_idx}].id 不能为空"));
        }
        if !model_ids.insert(mid) {
            return Err(format!(
                "providers[{idx}] (`{id}`) 存在重复的模型 id `{mid}`"
            ));
        }
        if model.model.trim().is_empty() {
            return Err(format!(
                "providers[{idx}].models[{m_idx}] (`{mid}`) 的 `model` 不能为空"
            ));
        }
    }

    if let Some(selected_model) = provider.selected_model_id.as_deref() {
        let trimmed = selected_model.trim();
        if trimmed.is_empty() || !model_ids.contains(trimmed) {
            return Err(format!(
                "providers[{idx}] (`{id}`) 的 `selected_model_id` (`{selected_model}`) 不存在于该 provider 的 `models` 列表中"
            ));
        }
    }

    Ok(())
}

/// 字符串列表归一化：trim、忽略空串、去重并保持首次出现顺序。
pub(super) fn normalize_string_list(items: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(items.len());
    for raw in items {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing: &String| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}


impl ProviderRegistryView {
    /// 返回当前默认 provider 选中的默认模型 id（若未显式选中则回落该 provider 的首个模型）。
    #[must_use]
    pub fn active_default_model_id(&self) -> Option<&str> {
        let provider = self
            .selected_provider_id
            .as_deref()
            .and_then(|id| self.providers.iter().find(|p| p.id == id))
            .or_else(|| self.providers.first())?;
        provider
            .selected_model_id
            .as_deref()
            .and_then(|mid| provider.models.iter().find(|m| m.id == mid))
            .or_else(|| provider.models.first())
            .map(|m| m.id.as_str())
    }

    /// 返回当前显式选中的默认 provider + model 规范选择器 `<provider_id>/<model_id>`。
    #[must_use]
    pub fn active_default_model_selector(&self) -> Option<String> {
        let provider = self
            .selected_provider_id
            .as_deref()
            .and_then(|id| self.providers.iter().find(|p| p.id == id))?;
        let model = provider
            .selected_model_id
            .as_deref()
            .and_then(|mid| provider.models.iter().find(|m| m.id == mid))?;
        Some(format!("{}/{}", provider.id, model.id))
    }

    /// 判断模型 id 是否在优选列表中。
    #[must_use]
    pub fn is_preferred(&self, model_id: &str) -> bool {
        let needle = model_id.trim();
        !needle.is_empty()
            && self
                .preferred_model_ids
                .iter()
                .any(|id| id.trim() == needle)
    }

    /// 判断模型 id（或 `<provider_id>/<model_id>`）是否在委派池中。
    #[must_use]
    pub fn is_in_delegation_pool(&self, model_id: &str) -> bool {
        let needle = model_id.trim();
        !needle.is_empty()
            && self
                .delegation_pool
                .iter()
                .any(|id| id.trim() == needle)
    }
}

impl ProviderRegistryStore {
    /// 对磁盘上的 `providers.json` 执行严格格式与语义校验；文件不存在或任意违规均返回 `Err`。
    pub fn validate_disk_file(&self) -> Result<(), String> {
        let content = fs::read_to_string(&self.path)
            .map_err(|err| format!("读取 providers.json 失败: {err}"))?;
        validate_registry_json(&content)?;
        let storage: ProviderRegistryStorage = serde_json::from_str(&content)
            .map_err(|err| format!("反序列化 providers.json 失败: {err}"))?;
        validate_registry_storage_semantics(&storage)
    }

    /// 设置全局默认 provider 与模型并立即写回 `providers.json`（TUI Ctrl+D / Desktop / CLI 共用单一真源）。
    pub fn set_default_model(
        &self,
        provider_id: Option<&str>,
        model_id: &str,
    ) -> Result<ProviderRegistryView, String> {
        let needle = model_id.trim();
        if needle.is_empty() {
            return Err("默认模型 id 不能为空".to_string());
        }
        let mut view = self.load_view();
        let target_provider_idx = provider_id
            .and_then(|pid| view.providers.iter().position(|p| p.id == pid || p.name == pid))
            .or_else(|| {
                view.selected_provider_id
                    .as_deref()
                    .and_then(|pid| view.providers.iter().position(|p| p.id == pid))
            })
            .or_else(|| {
                view.providers.iter().position(|p| {
                    p.models
                        .iter()
                        .any(|m| m.id == needle || m.model == needle || m.name == needle)
                })
            })
            .ok_or_else(|| "未找到目标 provider".to_string())?;

        let provider = &mut view.providers[target_provider_idx];
        let matched_model_id = provider
            .models
            .iter()
            .find(|m| m.id == needle || m.model == needle || m.name == needle)
            .map(|m| m.id.clone())
            .ok_or_else(|| {
                format!(
                    "provider `{}` 下不存在模型 `{needle}`",
                    provider.id
                )
            })?;
        provider.selected_model_id = Some(matched_model_id);
        view.selected_provider_id = Some(provider.id.clone());
        self.save_view_without_env_sync(view)
    }

    /// 切换模型优选状态并持久化到 `providers.json`，返回更新后视图与「当前是否优选」。
    pub fn toggle_preferred_model(
        &self,
        model_id: &str,
    ) -> Result<(ProviderRegistryView, bool), String> {
        let needle = model_id.trim();
        if needle.is_empty() {
            return Err("优选模型 id 不能为空".to_string());
        }
        let mut view = self.load_view();
        let now_preferred = if let Some(pos) = view
            .preferred_model_ids
            .iter()
            .position(|id| id.trim() == needle)
        {
            view.preferred_model_ids.remove(pos);
            false
        } else {
            view.preferred_model_ids.push(needle.to_string());
            true
        };
        let saved = self.save_view_without_env_sync(view)?;
        Ok((saved, now_preferred))
    }

    /// 切换模型委派池状态并持久化到 `providers.json`，返回更新后视图与「当前是否在池中」。
    pub fn toggle_delegation_pool_model(
        &self,
        model_id: &str,
    ) -> Result<(ProviderRegistryView, bool), String> {
        let needle = model_id.trim();
        if needle.is_empty() {
            return Ok((self.load_view(), false));
        }
        let mut view = self.load_view();
        let now_in_pool = if let Some(pos) = view
            .delegation_pool
            .iter()
            .position(|id| id.trim() == needle)
        {
            view.delegation_pool.remove(pos);
            false
        } else {
            view.delegation_pool.push(needle.to_string());
            true
        };
        let saved = self.save_view_without_env_sync(view)?;
        Ok((saved, now_in_pool))
    }

    /// 整体替换委派池（自动 trim、去空、去重保序）并持久化到 `providers.json`。
    pub fn set_delegation_pool(
        &self,
        model_ids: Vec<String>,
    ) -> Result<ProviderRegistryView, String> {
        let mut view = self.load_view();
        view.delegation_pool = normalize_string_list(model_ids);
        self.save_view_without_env_sync(view)
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_registry_path(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir()
            .join(format!("pony-provider-strict-{label}-{}-{nanos}", std::process::id()))
            .join("providers.json")
    }

    #[test]
    fn strict_validation_rejects_unknown_top_level_and_provider_keys() {
        let unknown_top = r#"{"providers":[{"id":"p1","name":"P1","protocol":"openai-completions","base_url":"https://example.com/v1","api_key_env_var":"K","models":[{"id":"m1","name":"M1","model":"m1","temperature":0.2,"maxOutputTokens":4096}],"selected_model_id":"m1"}],"selected_provider_id":"p1","legacyKey":true}"#;
        let err = validate_registry_json(unknown_top).unwrap_err();
        assert!(err.contains("legacyKey"));

        let unknown_provider = r#"{"providers":[{"id":"p1","name":"P1","protocol":"openai-completions","base_url":"https://example.com/v1","api_key_env_var":"K","models":[{"id":"m1","name":"M1","model":"m1","temperature":0.2,"maxOutputTokens":4096}],"selected_model_id":"m1","extraProp":1}],"selected_provider_id":"p1"}"#;
        let err = validate_registry_json(unknown_provider).unwrap_err();
        assert!(err.contains("extraProp"));
    }

    #[test]
    fn strict_validation_rejects_dangling_selected_ids_and_backs_up_on_load() {
        let path = temp_registry_path("dangling");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let dangling = r#"{"providers":[{"id":"p1","name":"P1","protocol":"openai-completions","base_url":"https://example.com/v1","api_key_env_var":"K","models":[{"id":"m1","name":"M1","model":"m1","temperature":0.2,"maxOutputTokens":4096}],"selected_model_id":"m1"}],"selected_provider_id":"provider-ghost"}"#;
        fs::write(&path, dangling).unwrap();

        let store = ProviderRegistryStore::with_path(&path);
        let err = store.validate_disk_file().unwrap_err();
        assert!(err.contains("provider-ghost"));

        // load_view 回落默认注册表并保留 .invalid-* 备份
        let _ = store.load_view();
        let has_backup = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().starts_with("providers.json.invalid-"));
        assert!(has_backup);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn single_source_preferences_round_trip_and_pass_strict_validation() {
        let path = temp_registry_path("prefs-roundtrip");
        let store = ProviderRegistryStore::with_path(&path);
        let initial = store.load_view();
        let saved = store.save_view_without_env_sync(initial).unwrap();
        let first_provider = &saved.providers[0];
        let target_model = first_provider.models.last().unwrap().id.clone();

        let after_default = store
            .set_default_model(Some(&first_provider.id), &target_model)
            .unwrap();
        assert_eq!(after_default.selected_provider_id.as_deref(), Some(first_provider.id.as_str()));
        assert_eq!(after_default.active_default_model_id(), Some(target_model.as_str()));

        let (after_pref, is_pref) = store.toggle_preferred_model(&target_model).unwrap();
        assert!(is_pref);
        assert!(after_pref.is_preferred(&target_model));

        let (after_pool, in_pool) = store.toggle_delegation_pool_model(&target_model).unwrap();
        assert!(in_pool);
        assert!(after_pool.is_in_delegation_pool(&target_model));

        let after_set = store
            .set_delegation_pool(vec!["  m-a ".to_string(), "".to_string(), "m-a".to_string(), "m-b".to_string()])
            .unwrap();
        assert_eq!(after_set.delegation_pool, vec!["m-a", "m-b"]);

        store.validate_disk_file().expect("persisted providers.json must pass strict validation");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
