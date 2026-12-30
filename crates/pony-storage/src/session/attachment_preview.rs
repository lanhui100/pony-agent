//! 会话图片附件只读预览加载器（独立文件，避免撑大 `store.rs`）。
//!
//! 安全边界：
//! - 仅允许读取 `attachment_root` 目录内的合法 `.dataurl` 图片附件（拒绝 `..`、绝对路径、符号链接越界）；
//! - 传入 `asset_id` 时严格 fail-closed（未命中时不回退到 `relative_path`）；
//! - 传入 `session_id` 时校验附件归属，防止跨会话读取；
//! - 通过 `resolve_attachment_preview_target` + `read_attachment_preview_data_url` 分离内存解析与磁盘 I/O，
//!   避免持有 `sessions_rwlock` 读锁执行磁盘读取；
//! - 使用单次 `File::open` + `Read::take(MAX + 1)` 消除 TOCTOU，并严格校验 `data:image/(png|jpeg|jpg|webp|gif);base64,<base64>`。

use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use super::SessionStore;

const MAX_ATTACHMENT_PREVIEW_BYTES: u64 = 16 * 1024 * 1024;

fn is_safe_relative_attachment_path(rel: &str) -> bool {
    let trimmed = rel.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return false;
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return false;
    }
    let mut has_normal = false;
    for component in path.components() {
        match component {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    has_normal
}

fn is_allowed_image_data_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Some(rest) = trimmed.strip_prefix("data:image/") else {
        return false;
    };
    let Some((mime_subtype, payload)) = rest.split_once(";base64,") else {
        return false;
    };
    if !matches!(
        mime_subtype.to_ascii_lowercase().as_str(),
        "png" | "jpeg" | "jpg" | "webp" | "gif"
    ) {
        return false;
    }
    !payload.is_empty()
        && payload
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
}

fn has_dataurl_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("dataurl"))
}

fn resolve_contained_attachment_path(attachment_root: &Path, relative_path: &str) -> Option<PathBuf> {
    if !is_safe_relative_attachment_path(relative_path) {
        return None;
    }
    let canonical_root = fs::canonicalize(attachment_root).ok()?;
    let candidate = attachment_root.join(relative_path.trim());
    let canonical_candidate = fs::canonicalize(&candidate).ok()?;
    if !canonical_candidate.starts_with(&canonical_root) {
        return None;
    }
    if !canonical_candidate.is_file() || !has_dataurl_extension(&canonical_candidate) {
        return None;
    }
    Some(canonical_candidate)
}

impl SessionStore {
    /// 纯内存解析待读取的附件根目录与相对路径（供外层在释放读锁后执行磁盘 I/O）。
    pub fn resolve_attachment_preview_target(
        &self,
        session_id: Option<&str>,
        relative_path: Option<&str>,
        asset_id: Option<&str>,
    ) -> Result<Option<(PathBuf, String)>, String> {
        let expected_session = session_id.map(str::trim).filter(|s| !s.is_empty());
        let trimmed_asset_id = asset_id.map(str::trim).filter(|id| !id.is_empty());

        let resolved_rel = if let Some(id) = trimmed_asset_id {
            // fail-closed：显式传入 asset_id 时仅信任注册表记录，未命中绝不回退到 relative_path
            let Some(asset) = self.attachment_assets.get(id) else {
                return Ok(None);
            };
            if let Some(expected) = expected_session {
                if asset.session_id != expected {
                    return Ok(None);
                }
            }
            asset.relative_path.clone()
        } else {
            let Some(rel) = relative_path.map(str::trim).filter(|p| !p.is_empty()) else {
                return Ok(None);
            };
            if !is_safe_relative_attachment_path(rel) {
                return Err("invalid attachment relative path".to_string());
            }
            if let Some(expected) = expected_session {
                let prefix = format!("{expected}/");
                if !rel.starts_with(&prefix) {
                    return Ok(None);
                }
            }
            rel.to_string()
        };

        if !is_safe_relative_attachment_path(&resolved_rel) {
            return Err("invalid attachment relative path".to_string());
        }
        if !resolved_rel.to_ascii_lowercase().ends_with(".dataurl") {
            return Ok(None);
        }

        Ok(Some((self.attachment_root.clone(), resolved_rel)))
    }

    /// 无锁磁盘读取：在 `attachment_root` 安全边界内流式读取 `.dataurl` 载荷并校验 MIME 与体积上限。
    pub fn read_attachment_preview_data_url(
        attachment_root: &Path,
        relative_path: &str,
    ) -> Result<Option<String>, String> {
        let Some(canonical_path) = resolve_contained_attachment_path(attachment_root, relative_path)
        else {
            return Ok(None);
        };

        let file = File::open(&canonical_path)
            .map_err(|error| format!("failed to open attachment preview: {error}"))?;
        let mut data_url = String::new();
        file.take(MAX_ATTACHMENT_PREVIEW_BYTES + 1)
            .read_to_string(&mut data_url)
            .map_err(|error| format!("failed to read attachment preview: {error}"))?;

        if u64::try_from(data_url.len()).unwrap_or(u64::MAX) > MAX_ATTACHMENT_PREVIEW_BYTES {
            return Err("attachment preview exceeds size limit".to_string());
        }

        let trimmed = data_url.trim();
        if !is_allowed_image_data_url(trimmed) {
            return Ok(None);
        }

        Ok(Some(trimmed.to_string()))
    }

    /// 便捷入口：解析并读取会话中持久化的图片附件 `data:image/...` 预览载荷。
    pub fn load_attachment_image_data_url(
        &self,
        session_id: Option<&str>,
        relative_path: Option<&str>,
        asset_id: Option<&str>,
    ) -> Result<Option<String>, String> {
        let Some((root, rel)) =
            self.resolve_attachment_preview_target(session_id, relative_path, asset_id)?
        else {
            return Ok(None);
        };
        Self::read_attachment_preview_data_url(&root, &rel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::TurnInputImage;

    const TINY_PNG_DATA_URL: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2dIAAAAASUVORK5CYII=";

    #[test]
    fn loads_saved_image_attachment_by_asset_id_and_relative_path_with_session_isolation() {
        let mut store = SessionStore::memory_only_without_bootstrap();
        let saved = store
            .save_input_attachments(
                "session-preview-test",
                &[TurnInputImage {
                    data_url: TINY_PNG_DATA_URL.to_string(),
                    mime_type: "image/png".to_string(),
                    name: Some("demo.png".to_string()),
                }],
            )
            .expect("save attachment");
        let att = &saved[0];

        assert_eq!(
            store
                .load_attachment_image_data_url(Some("session-preview-test"), None, Some(&att.asset_id))
                .expect("load by asset_id")
                .as_deref(),
            Some(TINY_PNG_DATA_URL)
        );
        assert_eq!(
            store
                .load_attachment_image_data_url(Some("session-preview-test"), Some(&att.relative_path), None)
                .expect("load by relative_path")
                .as_deref(),
            Some(TINY_PNG_DATA_URL)
        );

        // 跨会话读取被拒绝（返回 Ok(None)）
        assert_eq!(
            store
                .load_attachment_image_data_url(Some("other-session"), None, Some(&att.asset_id))
                .expect("cross-session asset_id denied"),
            None
        );
        assert_eq!(
            store
                .load_attachment_image_data_url(Some("other-session"), Some(&att.relative_path), None)
                .expect("cross-session relative_path denied"),
            None
        );

        // 未知 asset_id 严格 fail-closed，不回退到 relative_path
        assert_eq!(
            store
                .load_attachment_image_data_url(
                    Some("session-preview-test"),
                    Some(&att.relative_path),
                    Some("asset-does-not-exist"),
                )
                .expect("unknown asset_id fail-closed"),
            None
        );
    }

    #[test]
    fn rejects_path_traversal_null_bytes_svg_whitespace_and_oversized_payloads() {
        let store = SessionStore::memory_only_without_bootstrap();

        assert!(store
            .load_attachment_image_data_url(None, Some("../etc/passwd"), None)
            .is_err());
        assert!(store
            .load_attachment_image_data_url(None, Some("/etc/passwd"), None)
            .is_err());
        assert!(store
            .load_attachment_image_data_url(None, Some("s1/a\0b.dataurl"), None)
            .is_err());

        // 缺失文件返回 Ok(None)
        assert_eq!(
            store
                .load_attachment_image_data_url(Some("s1"), Some("s1/missing.dataurl"), None)
                .expect("missing file returns Ok(None)"),
            None
        );

        let dir = store.attachment_root.join("session-x");
        fs::create_dir_all(&dir).unwrap();

        // 非 .dataurl 文件返回 Ok(None)
        fs::write(dir.join("secret.txt"), "not an image").unwrap();
        assert_eq!(
            store
                .load_attachment_image_data_url(Some("session-x"), Some("session-x/secret.txt"), None)
                .expect("non-dataurl returns Ok(None)"),
            None
        );

        // 拒绝 text/html、svg+xml、空载荷与含空白字符的载荷
        for (file, payload) in [
            ("xss.dataurl", "data:text/html;base64,PHNjcmlwdD4="),
            ("svg.dataurl", "data:image/svg+xml;base64,PHN2Zy8+"),
            ("empty.dataurl", "data:image/png;base64,"),
            ("ws.dataurl", "data:image/png;base64,AAAA\nBBBB"),
        ] {
            fs::write(dir.join(file), payload).unwrap();
            assert_eq!(
                store
                    .load_attachment_image_data_url(
                        Some("session-x"),
                        Some(&format!("session-x/{file}")),
                        None,
                    )
                    .expect("invalid payload returns Ok(None)"),
                None,
                "expected None for {file}"
            );
        }

        // 超过 16 MiB 返回 Err
        let mut oversized = String::from("data:image/png;base64,");
        let limit = usize::try_from(MAX_ATTACHMENT_PREVIEW_BYTES).expect("preview limit fits usize");
        oversized.push_str(&"A".repeat(limit + 64));
        fs::write(dir.join("huge.dataurl"), oversized).unwrap();
        assert!(store
            .load_attachment_image_data_url(Some("session-x"), Some("session-x/huge.dataurl"), None)
            .is_err());

        // 符号链接越界测试（Unix）
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside_dir = std::env::temp_dir().join(format!(
                "pony-symlink-escape-test-{}",
                std::process::id()
            ));
            let _ = fs::create_dir_all(&outside_dir);
            let outside_file = outside_dir.join("outside.dataurl");
            fs::write(&outside_file, TINY_PNG_DATA_URL).unwrap();
            let link_path = dir.join("escape.dataurl");
            let _ = fs::remove_file(&link_path);
            symlink(&outside_file, &link_path).unwrap();
            assert_eq!(
                store
                    .load_attachment_image_data_url(
                        Some("session-x"),
                        Some("session-x/escape.dataurl"),
                        None,
                    )
                    .expect("symlink escape returns Ok(None)"),
                None
            );
            let _ = fs::remove_file(&outside_file);
            let _ = fs::remove_dir(&outside_dir);
        }
    }
}
