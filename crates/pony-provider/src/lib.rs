pub mod compression;
pub mod config;
pub mod delegation;
pub mod model_window;
pub mod provider;
pub mod retry;
pub mod runtime_helper;
pub mod secret_store;
pub use pony_protocol::tool_pruner;

/// 本地配置缺少 API Key 的精确错误标识（用于区分本地缺 key 与上游 HTTP 401 响应体，避免误跳过 failover）。
pub const LOCAL_MISSING_API_KEY_MARKER: &str =
    "missing API key; please save a key in the model config page";

/// 判断错误是否源于本地未配置 API Key（而非上游鉴权失败）。
#[must_use]
pub fn is_local_missing_api_key_error(err: &str) -> bool {
    err.contains(LOCAL_MISSING_API_KEY_MARKER)
}
