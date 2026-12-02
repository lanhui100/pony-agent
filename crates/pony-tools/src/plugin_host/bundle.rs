//! P2-C：插件 Bundle 扩展声明（Sidecar + 桌面 UI 槽位）与路径 + SHA-256 双重信任注册表。
//!
//! 设计原则：
//! - 完整保留 `plugin.json`（[`PluginManifest`] v1 契约，不破坏 `tests/plugin_host_contract.rs`）；
//! - 可选 `bundle.json`（[`PluginBundleExtension`]，`deny_unknown_fields`）承载可执行入口、
//!   常驻 Sidecar 服务声明与桌面端沙箱 UI 槽位声明；
//! - **双重信任锚点**（fail-closed）：安装时记录规范化目录路径（`canonical_root`）与
//!   `plugin.json` / `bundle.json` / 可执行文件的 SHA-256 内容哈希；启用、校验或投影 UI 槽位前
//!   必须重新比对路径与实时内容哈希，任意篡改或符号链接逃逸一律拒绝。

use crate::plugin_host::manifest::PluginManifest;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_MANIFEST_BYTES: u64 = 1_048_576;
const MAX_EXECUTABLE_HASH_BYTES: u64 = 128 * 1024 * 1024;
const MAX_UI_SLOTS_PER_PLUGIN: usize = 8;

/// 插件声明的桌面端 UI 槽位挂载位置。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginUiPlacement {
    SidebarPanel,
    InspectorTab,
    ModalDrawer,
}

/// 插件声明的常驻 Sidecar 服务规范。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginSidecarSpec {
    /// 相对插件 Bundle 根目录的可执行文件路径（禁止绝对路径、`..` 与越界符号链接）。
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// 可选健康检查 URL（强制仅允许 loopback HTTP：`http://127.0.0.1` / `http://localhost`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default)]
    pub auto_start: bool,
}

/// 插件声明的桌面端沙箱 UI 槽位规范。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginUiSlotSpec {
    pub slot_id: String,
    pub title: String,
    /// 仅允许 `http://127.0.0.1...` / `http://localhost...` / `https://...`，禁止危险协议与凭据。
    pub entry_url: String,
    pub placement: PluginUiPlacement,
    /// 默认严格 iframe 沙箱策略（如 `"allow-scripts allow-forms"`）。
    #[serde(default = "default_sandbox_policy")]
    pub sandbox_policy: String,
}

fn default_sandbox_policy() -> String {
    "allow-scripts allow-forms".to_string()
}

/// 可选 `bundle.json` 扩展清单（与 `plugin.json` 并存，不修改 v1 manifest 冻结字段）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginBundleExtension {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidecar: Option<PluginSidecarSpec>,
    #[serde(default)]
    pub ui_slots: Vec<PluginUiSlotSpec>,
}

/// 持久化在 `registry.json` 中的已安装插件记录（含路径 + 内容哈希双重信任锚点）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledPluginRecord {
    pub name: String,
    pub version: String,
    pub enabled: bool,
    pub installed_at_ms: u64,
    pub canonical_root: String,
    pub manifest_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_ext_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable_rel_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidecar: Option<PluginSidecarSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidecar_sha256: Option<String>,
    #[serde(default)]
    pub ui_slots: Vec<PluginUiSlotSpec>,
}

/// 信任核验结果（路径 + 哈希双重校验）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginTrustVerification {
    pub name: String,
    pub trusted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub canonical_root: String,
    pub manifest_sha256: String,
}

/// 桌面端可直接渲染的已校验插件 UI 槽位视图（仅来自已启用且通过双重信任校验的插件）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedPluginUiSlot {
    pub plugin_name: String,
    pub plugin_version: String,
    pub slot_id: String,
    pub title: String,
    pub entry_url: String,
    pub placement: PluginUiPlacement,
    pub sandbox_policy: String,
    pub manifest_sha256: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegistryFile {
    schema_version: u32,
    plugins: BTreeMap<String, InstalledPluginRecord>,
}

/// 插件安装冲突策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginInstallMode {
    RejectExisting,
    OverwriteExisting,
}

/// 插件 Bundle 持久化注册表与双重信任校验器。
#[derive(Clone, Debug)]
pub struct PluginRegistry {
    registry_path: PathBuf,
}

impl PluginRegistry {
    /// 在指定目录下创建或加载 `registry.json`。
    #[must_use]
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            registry_path: dir.join("registry.json"),
        }
    }

    /// 默认本机插件注册表路径（`<data_local_dir>/pony-agent/plugins/registry.json`）。
    #[must_use]
    pub fn default_local() -> Self {
        let dir = dirs::data_local_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("pony-agent")
            .join("plugins");
        Self::in_dir(&dir)
    }

    /// 安装并信任登记一个本地插件 Bundle 目录（含 `plugin.json` 及可选 `bundle.json`）。
    pub fn install_bundle(&self, source_dir: &Path, mode: PluginInstallMode) -> Result<InstalledPluginRecord, String> {
        let canonical_root = canonicalize_bundle_root(source_dir)?;
        let manifest_path = canonical_root.join("plugin.json");
        let manifest_bytes = read_regular_file_bounded(&manifest_path, MAX_MANIFEST_BYTES)?;
        let manifest_text = std::str::from_utf8(&manifest_bytes)
            .map_err(|err| format!("plugin_manifest_invalid: plugin.json is not valid UTF-8: {err}"))?;
        let manifest = PluginManifest::parse(manifest_text)?;
        let manifest_sha256 = sha256_hex(&manifest_bytes);

        let (ext, bundle_ext_sha256) = load_optional_bundle_ext(&canonical_root)?;
        let executable_sha256 = match ext.executable.as_deref() {
            Some(rel) => {
                let resolved = resolve_contained_file(&canonical_root, rel)?;
                let bytes = read_regular_file_bounded(&resolved, MAX_EXECUTABLE_HASH_BYTES)?;
                Some(sha256_hex(&bytes))
            }
            None => None,
        };
        let sidecar_sha256 = match ext.sidecar.as_ref() {
            Some(sc) => {
                let resolved = resolve_contained_file(&canonical_root, &sc.command)?;
                let bytes = read_regular_file_bounded(&resolved, MAX_EXECUTABLE_HASH_BYTES)?;
                Some(sha256_hex(&bytes))
            }
            None => None,
        };

        let mut reg = self.load_registry()?;
        if mode == PluginInstallMode::RejectExisting && reg.plugins.contains_key(&manifest.name) {
            return Err(format!(
                "plugin_already_installed: plugin `{}` is already installed (use --force or remove first)",
                manifest.name
            ));
        }

        let record = InstalledPluginRecord {
            name: manifest.name.clone(),
            version: manifest.version,
            enabled: false,
            installed_at_ms: now_unix_ms(),
            canonical_root: canonical_root.to_string_lossy().into_owned(),
            manifest_sha256,
            bundle_ext_sha256,
            executable_rel_path: ext.executable,
            executable_sha256,
            sidecar: ext.sidecar,
            sidecar_sha256,
            ui_slots: ext.ui_slots,
        };
        reg.plugins.insert(record.name.clone(), record.clone());
        self.save_registry(&reg)?;
        Ok(record)
    }

    /// 列出所有已安装插件记录（按插件名有序）。
    pub fn list_plugins(&self) -> Result<Vec<InstalledPluginRecord>, String> {
        let reg = self.load_registry()?;
        Ok(reg.plugins.into_values().collect())
    }

    /// 对指定插件执行路径规范化 + 内容 SHA-256 双重信任核验。
    pub fn verify_plugin(&self, name: &str) -> Result<PluginTrustVerification, String> {
        let reg = self.load_registry()?;
        let rec = reg
            .plugins
            .get(name)
            .ok_or_else(|| format!("plugin_not_found: plugin `{name}` is not installed"))?;
        Ok(verify_record_trust(rec))
    }

    /// fail-closed 信任门：核验失败直接返回 `Err("plugin_trust_violation: ...")`。
    pub fn verify_trusted(&self, name: &str) -> Result<InstalledPluginRecord, String> {
        let reg = self.load_registry()?;
        let rec = reg
            .plugins
            .get(name)
            .ok_or_else(|| format!("plugin_not_found: plugin `{name}` is not installed"))?;
        let check = verify_record_trust(rec);
        if !check.trusted {
            return Err(format!(
                "plugin_trust_violation: {}",
                check.reason.unwrap_or_else(|| "trust verification failed".to_string())
            ));
        }
        Ok(rec.clone())
    }

    /// 启用插件：启用前必须通过路径 + 哈希双重信任校验（fail-closed）。
    pub fn enable_plugin(&self, name: &str) -> Result<InstalledPluginRecord, String> {
        let mut reg = self.load_registry()?;
        let rec = reg
            .plugins
            .get_mut(name)
            .ok_or_else(|| format!("plugin_not_found: plugin `{name}` is not installed"))?;
        let check = verify_record_trust(rec);
        if !check.trusted {
            return Err(format!(
                "plugin_trust_violation: refusing to enable tampered plugin `{name}`: {}",
                check.reason.unwrap_or_else(|| "verification failed".to_string())
            ));
        }
        rec.enabled = true;
        let updated = rec.clone();
        self.save_registry(&reg)?;
        Ok(updated)
    }

    /// 停用插件。
    pub fn disable_plugin(&self, name: &str) -> Result<InstalledPluginRecord, String> {
        let mut reg = self.load_registry()?;
        let rec = reg
            .plugins
            .get_mut(name)
            .ok_or_else(|| format!("plugin_not_found: plugin `{name}` is not installed"))?;
        rec.enabled = false;
        let updated = rec.clone();
        self.save_registry(&reg)?;
        Ok(updated)
    }

    /// 卸载插件记录（不删除用户源目录，仅从注册表移除）。
    pub fn remove_plugin(&self, name: &str) -> Result<bool, String> {
        let mut reg = self.load_registry()?;
        let removed = reg.plugins.remove(name).is_some();
        if removed {
            self.save_registry(&reg)?;
        }
        Ok(removed)
    }

    /// 返回当前桌面端可渲染的活跃插件 UI 槽位（自动过滤未启用或未通过实时信任校验的插件）。
    pub fn list_active_ui_slots(&self) -> Result<Vec<ResolvedPluginUiSlot>, String> {
        let reg = self.load_registry()?;
        let mut out = Vec::new();
        for rec in reg.plugins.values() {
            if !rec.enabled {
                continue;
            }
            if !verify_record_trust(rec).trusted {
                continue;
            }
            for slot in &rec.ui_slots {
                out.push(ResolvedPluginUiSlot {
                    plugin_name: rec.name.clone(),
                    plugin_version: rec.version.clone(),
                    slot_id: slot.slot_id.clone(),
                    title: slot.title.clone(),
                    entry_url: slot.entry_url.clone(),
                    placement: slot.placement,
                    sandbox_policy: slot.sandbox_policy.clone(),
                    manifest_sha256: rec.manifest_sha256.clone(),
                });
            }
        }
        Ok(out)
    }

    fn load_registry(&self) -> Result<RegistryFile, String> {
        match fs::read(&self.registry_path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|err| format!("plugin_registry_corrupt: {err}")),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(RegistryFile {
                schema_version: 1,
                plugins: BTreeMap::new(),
            }),
            Err(err) => Err(format!("plugin_registry_io_error: {err}")),
        }
    }

    fn save_registry(&self, reg: &RegistryFile) -> Result<(), String> {
        if let Some(parent) = self.registry_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("failed to create plugin registry dir: {err}"))?;
        }
        let encoded = serde_json::to_vec_pretty(reg)
            .map_err(|err| format!("failed to serialize plugin registry: {err}"))?;
        let tmp_name = format!(
            ".registry.{}.{}.tmp",
            std::process::id(),
            now_unix_ms()
        );
        let tmp_path = self.registry_path.with_file_name(tmp_name);
        fs::write(&tmp_path, &encoded)
            .map_err(|err| format!("failed to write temp registry: {err}"))?;
        if let Err(err) = fs::rename(&tmp_path, &self.registry_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("failed to commit plugin registry: {err}"));
        }
        Ok(())
    }
}

fn verify_record_trust(rec: &InstalledPluginRecord) -> PluginTrustVerification {
    let fail = |reason: String| PluginTrustVerification {
        name: rec.name.clone(),
        trusted: false,
        reason: Some(reason),
        canonical_root: rec.canonical_root.clone(),
        manifest_sha256: rec.manifest_sha256.clone(),
    };

    let root_path = Path::new(&rec.canonical_root);
    let Ok(live_root) = canonicalize_bundle_root(root_path) else {
        return fail("bundle directory missing or not a directory".to_string());
    };
    if live_root.to_string_lossy() != rec.canonical_root {
        return fail("canonical bundle path drifted (possible symlink swap)".to_string());
    }

    let manifest_path = live_root.join("plugin.json");
    let Ok(manifest_bytes) = read_regular_file_bounded(&manifest_path, MAX_MANIFEST_BYTES) else {
        return fail("plugin.json missing or unreadable".to_string());
    };
    let live_manifest_hash = sha256_hex(&manifest_bytes);
    if live_manifest_hash != rec.manifest_sha256 {
        return fail("plugin.json SHA-256 mismatch (manifest modified after install)".to_string());
    }

    if let Some(expected_ext_hash) = rec.bundle_ext_sha256.as_deref() {
        let ext_path = live_root.join("bundle.json");
        let Ok(ext_bytes) = read_regular_file_bounded(&ext_path, MAX_MANIFEST_BYTES) else {
            return fail("bundle.json missing or unreadable".to_string());
        };
        if sha256_hex(&ext_bytes) != expected_ext_hash {
            return fail("bundle.json SHA-256 mismatch".to_string());
        }
    }

    if let (Some(rel), Some(expected_hash)) = (
        rec.executable_rel_path.as_deref(),
        rec.executable_sha256.as_deref(),
    ) {
        let Ok(resolved) = resolve_contained_file(&live_root, rel) else {
            return fail(format!("executable `{rel}` escaped bundle root or missing"));
        };
        let Ok(bytes) = read_regular_file_bounded(&resolved, MAX_EXECUTABLE_HASH_BYTES) else {
            return fail(format!("executable `{rel}` unreadable"));
        };
        if sha256_hex(&bytes) != expected_hash {
            return fail(format!("executable `{rel}` SHA-256 mismatch"));
        }
    }

    if let (Some(sc), Some(expected_hash)) = (rec.sidecar.as_ref(), rec.sidecar_sha256.as_deref()) {
        let Ok(resolved) = resolve_contained_file(&live_root, &sc.command) else {
            return fail(format!("sidecar `{}` escaped bundle root or missing", sc.command));
        };
        let Ok(bytes) = read_regular_file_bounded(&resolved, MAX_EXECUTABLE_HASH_BYTES) else {
            return fail(format!("sidecar `{}` unreadable", sc.command));
        };
        if sha256_hex(&bytes) != expected_hash {
            return fail(format!("sidecar `{}` SHA-256 mismatch", sc.command));
        }
    }

    PluginTrustVerification {
        name: rec.name.clone(),
        trusted: true,
        reason: None,
        canonical_root: rec.canonical_root.clone(),
        manifest_sha256: rec.manifest_sha256.clone(),
    }
}

fn canonicalize_bundle_root(path: &Path) -> Result<PathBuf, String> {
    let canonical = fs::canonicalize(path)
        .map_err(|err| format!("plugin_bundle_invalid: cannot resolve `{}`: {err}", path.display()))?;
    if !canonical.is_dir() {
        return Err(format!(
            "plugin_bundle_invalid: `{}` is not a directory",
            canonical.display()
        ));
    }
    Ok(canonical)
}

fn read_regular_file_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|err| format!("plugin_bundle_invalid: cannot stat `{}`: {err}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "plugin_bundle_invalid: `{}` must be a regular file (symlinks rejected)",
            path.display()
        ));
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "plugin_bundle_invalid: `{}` exceeds max size of {max_bytes} bytes",
            path.display()
        ));
    }
    fs::read(path)
        .map_err(|err| format!("plugin_bundle_invalid: failed to read `{}`: {err}", path.display()))
}

fn resolve_contained_file(canonical_root: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel_path = Path::new(rel);
    if rel.trim().is_empty() || rel_path.is_absolute() {
        return Err(format!(
            "plugin_bundle_invalid: path `{rel}` must be a non-empty relative path"
        ));
    }
    for comp in rel_path.components() {
        if matches!(comp, Component::ParentDir | Component::RootDir | Component::Prefix(_)) {
            return Err(format!(
                "plugin_bundle_invalid: path traversal forbidden in `{rel}`"
            ));
        }
    }
    let joined = canonical_root.join(rel_path);
    let canonical_target = fs::canonicalize(&joined)
        .map_err(|err| format!("plugin_bundle_invalid: missing file `{rel}`: {err}"))?;
    if !canonical_target.starts_with(canonical_root) {
        return Err(format!(
            "plugin_bundle_invalid: `{rel}` resolves outside bundle root"
        ));
    }
    Ok(canonical_target)
}

fn load_optional_bundle_ext(
    canonical_root: &Path,
) -> Result<(PluginBundleExtension, Option<String>), String> {
    let ext_path = canonical_root.join("bundle.json");
    if !ext_path.exists() {
        return Ok((PluginBundleExtension::default(), None));
    }
    let bytes = read_regular_file_bounded(&ext_path, MAX_MANIFEST_BYTES)?;
    let ext: PluginBundleExtension = serde_json::from_slice(&bytes)
        .map_err(|err| format!("plugin_bundle_invalid: invalid bundle.json: {err}"))?;
    validate_bundle_ext(&ext)?;
    Ok((ext, Some(sha256_hex(&bytes))))
}

fn validate_bundle_ext(ext: &PluginBundleExtension) -> Result<(), String> {
    if let Some(sc) = ext.sidecar.as_ref() {
        if let Some(url) = sc.health_url.as_deref() {
            validate_loopback_http_url(url, "sidecar.healthUrl")?;
        }
    }
    if ext.ui_slots.len() > MAX_UI_SLOTS_PER_PLUGIN {
        return Err(format!(
            "plugin_bundle_invalid: uiSlots count {} exceeds limit {MAX_UI_SLOTS_PER_PLUGIN}",
            ext.ui_slots.len()
        ));
    }
    let mut seen_slot_ids = std::collections::HashSet::new();
    for slot in &ext.ui_slots {
        if slot.slot_id.trim().is_empty()
            || slot.slot_id.len() > 64
            || slot.slot_id.chars().any(char::is_control)
        {
            return Err("plugin_bundle_invalid: invalid uiSlot.slotId".to_string());
        }
        if !seen_slot_ids.insert(slot.slot_id.clone()) {
            return Err(format!(
                "plugin_bundle_invalid: duplicate uiSlot.slotId `{}`",
                slot.slot_id
            ));
        }
        if slot.title.trim().is_empty() || slot.title.len() > 128 {
            return Err("plugin_bundle_invalid: invalid uiSlot.title".to_string());
        }
        validate_ui_slot_url(&slot.entry_url)?;
        if slot.sandbox_policy.contains("allow-same-origin")
            && slot.sandbox_policy.contains("allow-scripts")
        {
            return Err(
                "plugin_bundle_invalid: unsafe sandboxPolicy combining allow-scripts and allow-same-origin"
                    .to_string(),
            );
        }
    }
    Ok(())
}

fn validate_loopback_http_url(url: &str, field: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) || trimmed.contains('@') {
        return Err(format!("plugin_bundle_invalid: invalid {field} URL"));
    }
    let rest = trimmed
        .strip_prefix("http://")
        .ok_or_else(|| format!("plugin_bundle_invalid: {field} must use http:// loopback"))?;
    let host_port = rest.split('/').next().unwrap_or("");
    let host = host_port.split(':').next().unwrap_or("");
    if host != "127.0.0.1" && host != "localhost" {
        return Err(format!(
            "plugin_bundle_invalid: {field} must target 127.0.0.1 or localhost"
        ));
    }
    Ok(())
}

fn validate_ui_slot_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) || trimmed.contains('@') {
        return Err("plugin_bundle_invalid: invalid uiSlot.entryUrl".to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("https://") {
        let host = rest.split('/').next().unwrap_or("");
        if host.is_empty() {
            return Err("plugin_bundle_invalid: uiSlot.entryUrl missing host".to_string());
        }
        return Ok(());
    }
    validate_loopback_http_url(trimmed, "uiSlot.entryUrl")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
