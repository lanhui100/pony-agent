//! 桌面端零拷贝路径导入辅助：从 `control_plane/mod.rs` 拆出以保持单文件行数 ≤ 3000。

use super::HostControlPlane;

#[derive(Clone, Debug)]
pub struct ImportedPathAttachmentInfo {
    pub path: std::path::PathBuf,
    pub relative_path: Option<String>,
    pub name: String,
    pub size_bytes: u64,
    pub mime_type: String,
    pub route: String,
    pub data_url: Option<String>,
    pub content: Option<String>,
    pub truncated: bool,
}

impl HostControlPlane {
    /// 桌面端零拷贝路径导入：直接由宿主按路径复制到受控导入目录并返回前端构造
    /// `PendingAttachment` 所需的最小载荷（二进制文档零字节回传 IPC；图片附带 sniffed dataUrl；
    /// 文本文件附带截断至 64 KiB 的 UTF-8 内容）。
    pub fn import_attachment_from_path(
        &self,
        src_path: &str,
        workspace_id: Option<&str>,
    ) -> Result<ImportedPathAttachmentInfo, String> {
        use base64::Engine;

        const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;
        const MAX_TEXT_BYTES: u64 = 1024 * 1024;
        const MAX_DOCUMENT_BYTES: u64 = 20 * 1024 * 1024;
        const TEXT_INJECT_MAX_BYTES: usize = 64 * 1024;

        let trimmed = src_path.trim();
        if trimmed.is_empty() {
            return Err("[import_attachment_failed] 源路径不能为空".into());
        }
        let src = std::path::Path::new(trimmed);
        let name = src
            .file_name()
            .and_then(|value| value.to_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "[import_attachment_invalid_name] 无法解析源文件名".to_string())?
            .to_string();

        let ext = std::path::Path::new(&name)
            .extension()
            .and_then(|value| value.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();

        let (route, max_bytes, default_mime): (&str, u64, &str) = match ext.as_str() {
            "png" => ("image", MAX_IMAGE_BYTES, "image/png"),
            "jpg" | "jpeg" => ("image", MAX_IMAGE_BYTES, "image/jpeg"),
            "webp" => ("image", MAX_IMAGE_BYTES, "image/webp"),
            "gif" => ("image", MAX_IMAGE_BYTES, "image/gif"),
            "md" | "txt" | "ts" | "tsx" | "js" | "py" | "rs" | "vue" | "css" | "html" | "csv" => {
                ("text", MAX_TEXT_BYTES, "text/plain")
            }
            "json" => ("text", MAX_TEXT_BYTES, "application/json"),
            "pdf" => ("document", MAX_DOCUMENT_BYTES, "application/pdf"),
            "docx" => (
                "document",
                MAX_DOCUMENT_BYTES,
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            ),
            "pptx" => (
                "document",
                MAX_DOCUMENT_BYTES,
                "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            ),
            "xlsx" => (
                "document",
                MAX_DOCUMENT_BYTES,
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            ),
            _ => {
                return Err(format!(
                    "[import_attachment_unsupported_type] 暂不支持该文件类型：{name}"
                ));
            }
        };

        // 图片魔数预检：先于拷贝拒绝对符号链接的读取并校验前 12 字节，避免非法文件污染/覆盖 `.tmp/imports/`。
        let pre_sniffed_image_mime: Option<&'static str> = if route == "image" {
            use std::io::Read;
            let src_meta = std::fs::symlink_metadata(src)
                .map_err(|error| format!("[import_attachment_failed] 无法读取源文件：{error}"))?;
            if src_meta.file_type().is_symlink() {
                return Err("[import_attachment_failed] 不支持导入符号链接".into());
            }
            if !src_meta.is_file() {
                return Err("[import_attachment_failed] 源路径不是常规文件".into());
            }
            let mut header = [0u8; 12];
            let mut file = std::fs::File::open(src)
                .map_err(|error| format!("[import_attachment_failed] 无法读取源文件：{error}"))?;
            let n = file
                .read(&mut header)
                .map_err(|error| format!("[import_attachment_failed] 读取文件头失败：{error}"))?;
            let slice = &header[..n];
            let sniffed = if slice.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
                Some("image/png")
            } else if slice.starts_with(&[0xFF, 0xD8, 0xFF]) {
                Some("image/jpeg")
            } else if slice.len() >= 12 && &slice[0..4] == b"RIFF" && &slice[8..12] == b"WEBP" {
                Some("image/webp")
            } else if slice.starts_with(b"GIF8") {
                Some("image/gif")
            } else {
                None
            };
            Some(sniffed.ok_or_else(|| format!("[import_attachment_failed] 无效图片文件：{name}"))?)
        } else {
            None
        };

        let workspace_root = {
            let sessions = self.sessions_rwlock.read().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            });
            std::path::PathBuf::from(sessions.resolve_workspace_root(workspace_id)?)
        };

        let imported = crate::agent::attachment_import::import_attachment_from_path(
            src,
            &workspace_root,
            max_bytes,
        )?;
        let size_bytes = std::fs::metadata(&imported.path)
            .map_err(|error| format!("[import_attachment_failed] 无法读取目标文件元数据：{error}"))?
            .len();

        let mut mime_type = default_mime.to_string();
        let mut data_url: Option<String> = None;
        let mut content: Option<String> = None;
        let mut truncated = false;

        match route {
            "image" => {
                let bytes = std::fs::read(&imported.path).map_err(|error| {
                    format!("[import_attachment_failed] 读取导入图片失败：{error}")
                })?;
                if let Some(sniffed) = pre_sniffed_image_mime {
                    mime_type = sniffed.to_string();
                }
                let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                data_url = Some(format!("data:{mime_type};base64,{b64}"));
            }
            "text" => {
                let bytes = std::fs::read(&imported.path).map_err(|error| {
                    format!("[import_attachment_failed] 读取导入文本失败：{error}")
                })?;
                let decoded = String::from_utf8_lossy(&bytes);
                if decoded.len() > TEXT_INJECT_MAX_BYTES {
                    let mut end = TEXT_INJECT_MAX_BYTES;
                    while end > 0 && !decoded.is_char_boundary(end) {
                        end -= 1;
                    }
                    content = Some(decoded[..end].to_string());
                    truncated = true;
                } else {
                    content = Some(decoded.into_owned());
                }
            }
            _ => {}
        }

        Ok(ImportedPathAttachmentInfo {
            path: imported.path,
            relative_path: imported.relative_path,
            name,
            size_bytes,
            mime_type,
            route: route.to_string(),
            data_url,
            content,
            truncated,
        })
    }
}
