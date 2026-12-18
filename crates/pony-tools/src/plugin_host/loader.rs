//! P2-2（B1796122744899）：`PluginHostProvider` 生产装载器与常驻 Sidecar 生命周期管理。
//!
//! 契约：
//! 1. 仅装载 `enabled == true` 且通过 `PluginRegistry::verify_plugin`（路径 + SHA-256 双重校验）的插件；
//!    未通过校验的插件 fail-closed 跳过并记录在 [`PluginLoadReport::skipped`]，绝不 spawn。
//! 2. 工具插件经 `PluginSupervisor::spawn` → `initialize()` → `PluginHostProvider` →
//!    `GovernedDispatcher::register_tool_provider` 接入唯一治理管线（ADR 0065）。
//! 3. Sidecar 服务由 [`PluginSidecarManager`] 统一托管：`env_clear()` + `ENV_ALLOWLIST` + 独立进程组，
//!    宿主 `Drop` 或显式 `stop_all()` 时同步终止并回收，不留孤儿进程。

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::dispatcher::GovernedDispatcher;
use crate::plugin_host::bundle::{InstalledPluginRecord, PluginRegistry};
use crate::plugin_host::capability::ENV_ALLOWLIST;
use crate::plugin_host::manifest::PluginManifest;
use crate::plugin_host::{PluginHostConfig, PluginHostProvider, PluginSupervisor};

/// 单次插件生产装载回执。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginLoadReport {
    /// 成功注册到 `GovernedDispatcher` 的工具插件名列表。
    pub loaded_tools: Vec<String>,
    /// 成功启动常驻 Sidecar 的插件名列表。
    pub started_sidecars: Vec<String>,
    /// 被跳过或失败的插件 `(plugin_name, reason)`（单插件失败不阻断其余插件与宿主启动）。
    pub skipped: Vec<(String, String)>,
}

/// 常驻 Sidecar 进程状态快照。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SidecarStatus {
    pub plugin_name: String,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_url: Option<String>,
    pub running: bool,
}

struct RunningSidecar {
    child: Child,
    pid: u32,
    port: Option<u16>,
    health_url: Option<String>,
}

/// 插件常驻 Sidecar 进程生命周期管理器。
#[derive(Default)]
pub struct PluginSidecarManager {
    running: Mutex<BTreeMap<String, RunningSidecar>>,
}

impl std::fmt::Debug for PluginSidecarManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self
            .running
            .lock()
            .map(|guard| guard.len())
            .unwrap_or(0);
        f.debug_struct("PluginSidecarManager")
            .field("running_count", &count)
            .finish()
    }
}

impl Drop for PluginSidecarManager {
    fn drop(&mut self) {
        self.stop_all();
    }
}

impl PluginSidecarManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// 按已通过信任校验的 [`InstalledPluginRecord`] 启动插件 Sidecar。
    /// 若同名 Sidecar 已在运行则幂等返回当前状态。
    pub fn start_for_record(
        &self,
        record: &InstalledPluginRecord,
    ) -> Result<SidecarStatus, String> {
        let spec = record
            .sidecar
            .as_ref()
            .ok_or_else(|| format!("plugin `{}` does not declare a sidecar", record.name))?;

        let mut guard = self
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = guard.get_mut(&record.name) {
            if matches!(existing.child.try_wait(), Ok(None)) {
                return Ok(SidecarStatus {
                    plugin_name: record.name.clone(),
                    pid: existing.pid,
                    port: existing.port,
                    health_url: existing.health_url.clone(),
                    running: true,
                });
            }
            guard.remove(&record.name);
        }

        let canonical_root = PathBuf::from(&record.canonical_root);
        let cmd_path = resolve_contained_relative_path(&canonical_root, &spec.command)?;

        let mut cmd = Command::new(&cmd_path);
        cmd.args(&spec.args)
            .current_dir(&canonical_root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .env_clear();

        for key in ENV_ALLOWLIST {
            if let Ok(val) = std::env::var(key) {
                cmd.env(key, val);
            }
        }
        cmd.env("PONY_PLUGIN_NAME", &record.name);
        if let Some(port) = spec.port {
            cmd.env("PONY_SIDECAR_PORT", port.to_string());
        }

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }

        let child = cmd.spawn().map_err(|err| {
            format!(
                "plugin_sidecar_spawn_failed: failed to spawn sidecar for `{}` ({}): {err}",
                record.name,
                cmd_path.display()
            )
        })?;
        let pid = child.id();
        let status = SidecarStatus {
            plugin_name: record.name.clone(),
            pid,
            port: spec.port,
            health_url: spec.health_url.clone(),
            running: true,
        };
        guard.insert(
            record.name.clone(),
            RunningSidecar {
                child,
                pid,
                port: spec.port,
                health_url: spec.health_url.clone(),
            },
        );
        Ok(status)
    }

    /// 停止并回收指定插件的 Sidecar 进程组。
    pub fn stop_plugin(&self, plugin_name: &str) -> Result<bool, String> {
        let removed = {
            let mut guard = self
                .running
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.remove(plugin_name)
        };
        let Some(mut sidecar) = removed else {
            return Ok(false);
        };
        terminate_and_reap(&mut sidecar);
        Ok(true)
    }

    /// 停止并回收全部托管的 Sidecar 进程组。
    pub fn stop_all(&self) {
        let entries: Vec<RunningSidecar> = {
            let mut guard = self
                .running
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard).into_values().collect()
        };
        for mut sidecar in entries {
            terminate_and_reap(&mut sidecar);
        }
    }

    /// 列出全部已登记 Sidecar 的实时运行状态。
    pub fn list_running(&self) -> Vec<SidecarStatus> {
        let mut guard = self
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .iter_mut()
            .map(|(name, sidecar)| {
                let alive = matches!(sidecar.child.try_wait(), Ok(None));
                SidecarStatus {
                    plugin_name: name.clone(),
                    pid: sidecar.pid,
                    port: sidecar.port,
                    health_url: sidecar.health_url.clone(),
                    running: alive,
                }
            })
            .collect()
    }
}

fn terminate_and_reap(sidecar: &mut RunningSidecar) {
    #[cfg(unix)]
    {
        if let Ok(pgid) = i32::try_from(sidecar.pid) {
            // 必须确保 pgid > 1：Sidecar 启动时通过 process_group(0) 建立独立进程组（pgid == pid），
            // 直接调用 libc::kill(-pgid, SIGKILL) 严格定向该进程组，避免外部 `kill -9 -<pid>`
            // 因缺少 `--` 被 procps-ng 解析成 `kill(-1, SIGKILL)` 误杀当前 UID 全部进程。
            if pgid > 1 {
                // SAFETY: pgid > 1 来自本管理器以 process_group(0) 启动的子进程，
                // `-pgid <= -2` 只向该子进程组投递 SIGKILL，不读写任何内存。
                unsafe {
                    libc::kill(-pgid, libc::SIGKILL);
                }
            }
        }
    }
    let _ = sidecar.child.kill();
    let _ = sidecar.child.wait();
}

/// 严格校验相对路径不越界出 `canonical_root`（禁止绝对路径、`..` 与越界符号链接）。
fn resolve_contained_relative_path(canonical_root: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return Err(format!(
            "plugin_path_invalid: path `{rel}` must be relative to bundle root"
        ));
    }
    for comp in rel_path.components() {
        if matches!(comp, Component::ParentDir | Component::RootDir | Component::Prefix(_)) {
            return Err(format!(
                "plugin_path_invalid: path `{rel}` contains forbidden traversal component"
            ));
        }
    }
    let joined = canonical_root.join(rel_path);
    let canonical_target = std::fs::canonicalize(&joined).map_err(|err| {
        format!(
            "plugin_path_invalid: target `{}` cannot be resolved: {err}",
            joined.display()
        )
    })?;
    let canonical_base = std::fs::canonicalize(canonical_root).map_err(|err| {
        format!(
            "plugin_path_invalid: bundle root `{}` cannot be resolved: {err}",
            canonical_root.display()
        )
    })?;
    if !canonical_target.starts_with(&canonical_base) {
        return Err(format!(
            "plugin_path_invalid: resolved path `{}` escapes bundle root `{}`",
            canonical_target.display(),
            canonical_base.display()
        ));
    }
    Ok(canonical_target)
}

/// 扫描 `registry` 中全部已启用且通过双重信任校验的插件，将工具接入 `dispatcher` 并启动 `auto_start` Sidecar。
pub fn load_trusted_plugins(
    registry: &PluginRegistry,
    dispatcher: &GovernedDispatcher,
    sidecars: Option<&PluginSidecarManager>,
    workspace_root: &Path,
) -> Result<PluginLoadReport, String> {
    let records = registry.list_plugins()?;
    let mut report = PluginLoadReport::default();

    for record in records {
        if !record.enabled {
            continue;
        }
        let trust = match registry.verify_plugin(&record.name) {
            Ok(v) => v,
            Err(err) => {
                report.skipped.push((record.name.clone(), err));
                continue;
            }
        };
        if !trust.trusted {
            let reason = trust
                .reason
                .unwrap_or_else(|| "trust verification failed".to_string());
            report.skipped.push((record.name.clone(), reason));
            continue;
        }

        if let Some(exec_rel) = record.executable_rel_path.as_deref() {
            match load_single_tool_plugin(&record, exec_rel, workspace_root, dispatcher) {
                Ok(()) => report.loaded_tools.push(record.name.clone()),
                Err(err) => report.skipped.push((record.name.clone(), err)),
            }
        }

        if let (Some(manager), Some(spec)) = (sidecars, record.sidecar.as_ref()) {
            if spec.auto_start {
                match manager.start_for_record(&record) {
                    Ok(_) => report.started_sidecars.push(record.name.clone()),
                    Err(err) => report.skipped.push((format!("{}:sidecar", record.name), err)),
                }
            }
        }
    }

    Ok(report)
}

fn load_single_tool_plugin(
    record: &InstalledPluginRecord,
    exec_rel: &str,
    workspace_root: &Path,
    dispatcher: &GovernedDispatcher,
) -> Result<(), String> {
    let canonical_root = PathBuf::from(&record.canonical_root);
    let manifest_path = canonical_root.join("plugin.json");
    let raw_manifest = std::fs::read_to_string(&manifest_path)
        .map_err(|err| format!("plugin_manifest_read_failed: {err}"))?;
    let manifest = PluginManifest::parse(&raw_manifest)?;
    let command = resolve_contained_relative_path(&canonical_root, exec_rel)?;

    let config = PluginHostConfig {
        workspace_root: workspace_root.to_path_buf(),
        ..PluginHostConfig::default()
    };

    let mut supervisor = PluginSupervisor::spawn(manifest, command, config)?;
    supervisor.initialize()?;
    let provider = Arc::new(PluginHostProvider::new(supervisor));
    dispatcher
        .register_tool_provider(provider)
        .map_err(|err| format!("plugin_register_failed: {err}"))?;
    Ok(())
}
