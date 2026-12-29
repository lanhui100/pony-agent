//! 桌面端更新清单（`latest.json`）拉取命令（对齐 pony-speak 架构）。
//!
//! 职责边界：本文件只从 `tauri.conf.json` 的 `plugins.updater.endpoints` 读取端点列表
//! （单一真源：MinIO 镜像优先、GitHub 兜底），实际网络 I/O 委托给
//! `pony_agent_core::agent::updater::fetch_release_manifest_from_endpoints`。

use tauri::AppHandle;

fn configured_updater_endpoints(app: &AppHandle) -> Vec<String> {
    app.config()
        .plugins
        .0
        .get("updater")
        .and_then(|updater| updater.get("endpoints"))
        .and_then(|endpoints| endpoints.as_array())
        .map(|endpoints| {
            endpoints
                .iter()
                .filter_map(|endpoint| endpoint.as_str())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// 按 `plugins.updater.endpoints` 顺序（MinIO 首选、GitHub 兜底）拉取 `latest.json` 原文。
#[tauri::command]
pub(crate) async fn fetch_latest_release_manifest(app: AppHandle) -> Result<String, String> {
    let endpoints = configured_updater_endpoints(&app);
    pony_agent_core::agent::updater::fetch_release_manifest_from_endpoints(&endpoints).await
}
