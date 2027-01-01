//! Milestone 3 (`GET /v1/fs/list`) 远程安全目录浏览模块。
//!
//! 供 `pony web` 浏览器端目录选择器浏览宿主机的目录树，替代在远程访问场景下
//! 无法使用的原生 OS 文件选择弹窗（避免在远端主机弹出本地对话框）。

use crate::http_server::{
    error_response, json_response, query_param, run_blocking, ServerBody, ServerState,
};
use crate::web_auth::AuthPrincipal;
use http::{Response, StatusCode};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// 单次目录列举返回的最大条目数，防止超大目录拖垮浏览器或响应体。
pub const MAX_FS_LIST_ENTRIES: usize = 500;

/// 禁止远程浏览或授权的敏感凭证目录名（ASCII 大小写不敏感）。
pub(crate) const SENSITIVE_DIR_SEGMENTS: &[&str] = &[
    ".ssh", ".gnupg", ".aws", ".kube", ".docker", ".azure", ".gcloud",
];

/// 目录列举单条记录。
#[derive(Debug, Clone, Serialize)]
pub struct FsEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub is_symlink: bool,
}

/// `GET /v1/fs/list` JSON 响应体。
#[derive(Debug, Clone, Serialize)]
pub struct FsListResponse {
    pub current_path: String,
    pub parent_path: Option<String>,
    pub home_path: String,
    pub entries: Vec<FsEntry>,
    pub truncated: bool,
}

/// 判断路径中是否包含敏感凭证目录段（`SENSITIVE_DIR_SEGMENTS` 或相邻两段 `.config/gcloud`）。
pub(crate) fn has_sensitive_segment(path: &Path) -> bool {
    let mut prev_is_config = false;
    for component in path.components() {
        let Some(seg) = component.as_os_str().to_str() else {
            prev_is_config = false;
            continue;
        };
        if SENSITIVE_DIR_SEGMENTS
            .iter()
            .any(|bad| seg.eq_ignore_ascii_case(bad))
        {
            return true;
        }
        if prev_is_config && seg.eq_ignore_ascii_case("gcloud") {
            return true;
        }
        prev_is_config = seg.eq_ignore_ascii_case(".config");
    }
    false
}

/// 判断文件名是否为敏感凭证文件（ASCII 大小写不敏感）。
fn is_sensitive_file_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        ".env"
            | ".netrc"
            | ".npmrc"
            | ".pypirc"
            | ".htpasswd"
            | ".git-credentials"
            | ".pgpass"
            | "kubeconfig"
            | "id_rsa"
            | "id_ed25519"
            | "id_ecdsa"
            | "id_dsa"
            | "credentials"
            | "credentials.json"
    ) || [
        ".env.",
        "id_rsa.",
        "id_ed25519.",
        "id_ecdsa.",
        "id_dsa.",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
        || [".pem", ".key", ".p12", ".pfx", ".ppk"]
            .iter()
            .any(|suffix| lower.ends_with(suffix))
}

/// 处理 `GET /v1/fs/list?path=...&show_hidden=true|false&dirs_only=true|false`。
pub(crate) async fn handle_fs_list(
    principal: &AuthPrincipal,
    query: Option<&str>,
    state: &Arc<ServerState>,
) -> Response<ServerBody> {
    if !principal.can_manage_devices() {
        return error_response(
            StatusCode::FORBIDDEN,
            "forbidden_principal",
            "device tokens cannot browse host filesystem",
        );
    }

    let raw_path = query_param(query, "path")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let show_hidden = match parse_bool_param(query, "show_hidden", false) {
        Ok(v) => v,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, "invalid_query_param", msg),
    };
    let dirs_only = match parse_bool_param(query, "dirs_only", true) {
        Ok(v) => v,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, "invalid_query_param", msg),
    };

    let fs_root = state.fs_root.clone();
    let outcome = run_blocking(state, move || {
        list_directory_blocking(raw_path, fs_root, show_hidden, dirs_only)
    })
    .await;

    match outcome {
        Ok(Ok(resp)) => match serde_json::to_value(&resp) {
            Ok(val) => json_response(StatusCode::OK, &val),
            Err(_) => error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "serialize_error",
                "failed to serialize directory listing",
            ),
        },
        Ok(Err((status, code, msg))) => error_response(status, code, &msg),
        Err(resp) => resp,
    }
}

fn resolve_home_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let trimmed = profile.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "explicit boolean fallback for query flag"
)]
fn parse_bool_param(query: Option<&str>, key: &str, default: bool) -> Result<bool, String> {
    match query_param(query, key).as_deref() {
        None | Some("") => Ok(default),
        Some(v) if v.eq_ignore_ascii_case("true") || v == "1" => Ok(true),
        Some(v) if v.eq_ignore_ascii_case("false") || v == "0" => Ok(false),
        Some(other) => Err(format!(
            "invalid boolean value `{other}` for `{key}`; expected true|false|1|0"
        )),
    }
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "explicit directory listing filter flags"
)]
fn list_directory_blocking(
    raw_path: Option<String>,
    fs_root: Option<PathBuf>,
    show_hidden: bool,
    dirs_only: bool,
) -> Result<FsListResponse, (StatusCode, &'static str, String)> {
    let canonical_root = fs_root.map(|root| std::fs::canonicalize(&root).unwrap_or(root));
    let home_dir = if let Some(ref root) = canonical_root {
        root.clone()
    } else {
        let raw_home = resolve_home_dir();
        std::fs::canonicalize(&raw_home).unwrap_or(raw_home)
    };
    let target = raw_path.map_or_else(|| home_dir.clone(), PathBuf::from);

    if has_sensitive_segment(&target) {
        return Err((
            StatusCode::FORBIDDEN,
            "forbidden_path",
            "browsing sensitive credential directories is not allowed".to_string(),
        ));
    }

    let canonical = std::fs::canonicalize(&target).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => (
            StatusCode::NOT_FOUND,
            "not_found",
            "directory not found".to_string(),
        ),
        std::io::ErrorKind::PermissionDenied => (
            StatusCode::FORBIDDEN,
            "permission_denied",
            "permission denied".to_string(),
        ),
        _ => (
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "invalid directory path".to_string(),
        ),
    })?;

    if has_sensitive_segment(&canonical) {
        return Err((
            StatusCode::FORBIDDEN,
            "forbidden_path",
            "browsing sensitive credential directories is not allowed".to_string(),
        ));
    }

    if let Some(ref root) = canonical_root {
        if !canonical.starts_with(root) {
            return Err((
                StatusCode::FORBIDDEN,
                "forbidden_path",
                "browsing outside configured workspace root is not allowed".to_string(),
            ));
        }
    }

    if !canonical.is_dir() {
        return Err((
            StatusCode::BAD_REQUEST,
            "not_a_directory",
            "target path is not a directory".to_string(),
        ));
    }

    let read_dir = std::fs::read_dir(&canonical).map_err(|err| match err.kind() {
        std::io::ErrorKind::PermissionDenied => (
            StatusCode::FORBIDDEN,
            "permission_denied",
            "permission denied reading directory".to_string(),
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "io_error",
            "failed to read directory".to_string(),
        ),
    })?;

    let mut entries = Vec::new();
    for entry_res in read_dir {
        let Ok(entry) = entry_res else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if SENSITIVE_DIR_SEGMENTS
            .iter()
            .any(|bad| name.eq_ignore_ascii_case(bad))
        {
            continue;
        }
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        let entry_path = entry.path();
        if has_sensitive_segment(&entry_path) {
            continue;
        }
        let is_symlink = std::fs::symlink_metadata(&entry_path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if is_symlink {
            let Ok(resolved) = std::fs::canonicalize(&entry_path) else {
                // 断链或不可解析的符号链接按 fail-closed 隐藏
                continue;
            };
            if has_sensitive_segment(&resolved) {
                continue;
            }
            if canonical_root
                .as_ref()
                .is_some_and(|root| !resolved.starts_with(root))
            {
                continue;
            }
            if !resolved.is_dir()
                && resolved
                    .file_name()
                    .and_then(|f| f.to_str())
                    .is_some_and(is_sensitive_file_name)
            {
                continue;
            }
        }
        let is_dir = std::fs::metadata(&entry_path)
            .map(|m| m.is_dir())
            .unwrap_or(false);
        if (!is_dir || is_symlink) && is_sensitive_file_name(&name) {
            continue;
        }
        if dirs_only && !is_dir {
            continue;
        }
        entries.push(FsEntry {
            name,
            path: entry_path.to_string_lossy().into_owned(),
            is_dir,
            is_symlink,
        });
    }

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
            .then_with(|| a.name.cmp(&b.name))
    });

    let truncated = entries.len() > MAX_FS_LIST_ENTRIES;
    if truncated {
        entries.truncate(MAX_FS_LIST_ENTRIES);
    }

    let parent_path = if let Some(ref root) = canonical_root {
        if canonical == *root {
            None
        } else {
            canonical
                .parent()
                .filter(|p| p.starts_with(root))
                .map(|p| p.to_string_lossy().into_owned())
        }
    } else {
        canonical.parent().map(|p| p.to_string_lossy().into_owned())
    };

    Ok(FsListResponse {
        current_path: canonical.to_string_lossy().into_owned(),
        parent_path,
        home_path: home_dir.to_string_lossy().into_owned(),
        entries,
        truncated,
    })
}
