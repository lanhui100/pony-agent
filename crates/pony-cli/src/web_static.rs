//! `pony web` 同源 SPA 静态资源托管模块。
//!
//! 职责：
//! - 安全托管 Vite 构建产物（`dist/`）：路径解码、拒绝 `..`/`\0`/`\` 与逃逸根目录的 symlink（403）。
//! - 静态资产返回基于 `(len, mtime)` 的弱 `ETag` + `Cache-Control: no-cache`，`HEAD` 与 `304` 零字节读取。
//! - 限制单文件大小上限（32 MiB）防止内存放大；SVG 资产附带 `Content-Security-Policy: sandbox`。
//! - SPA fallback：非 `/v1/*`、非 `/health` 且未命中实体文件的 `GET`/`HEAD` 返回 `index.html`，
//!   并在真实 `<head>` 标签后幂等注入 `<base href="./">`（跳过注释与 `<header>`）。

use crate::http_server::{
    error_response, internal_error_fallback, method_not_allowed_response, percent_decode_segment,
    ServerBody,
};
use bytes::Bytes;
use http::{header, HeaderValue, Method, Request, Response, StatusCode};
use hyper::body::Incoming;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

const MAX_STATIC_ASSET_BYTES: u64 = 32 * 1024 * 1024;
const HTML_CSP: &str = "frame-ancestors 'none'; object-src 'none'; base-uri 'self'";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StaticPathError {
    BadEncoding,
    Forbidden,
}

/// 已 canonicalize 的静态资源根目录。
#[derive(Debug, Clone)]
pub struct WebStaticRoot {
    canonical_root: PathBuf,
}

impl WebStaticRoot {
    /// 解析并校验静态资源根目录（必须存在且包含 `index.html`）。
    pub fn resolve(dir: &Path) -> Result<Self, String> {
        if !dir.exists() {
            return Err(format!(
                "web static dir '{}' does not exist; build the frontend first (`npm run build`) or pass --web-dir <path>",
                dir.display()
            ));
        }
        let canonical_root = std::fs::canonicalize(dir).map_err(|err| {
            format!(
                "failed to canonicalize web static dir '{}': {err}",
                dir.display()
            )
        })?;
        if !canonical_root.is_dir() {
            return Err(format!(
                "web static dir '{}' is not a directory",
                canonical_root.display()
            ));
        }
        let index_path = canonical_root.join("index.html");
        if !index_path.is_file() {
            return Err(format!(
                "web static dir '{}' is missing index.html; run `npm run build` first",
                canonical_root.display()
            ));
        }
        Ok(Self { canonical_root })
    }

    /// 根目录规范路径。
    #[must_use]
    pub fn root_path(&self) -> &Path {
        &self.canonical_root
    }

    /// 同步阻塞服务函数（设计为放入 `tokio::task::spawn_blocking` 中调用）。
    pub(crate) fn serve_blocking(
        &self,
        method: &Method,
        if_none_match: Option<&str>,
        raw_path: &str,
    ) -> Response<ServerBody> {
        if method != Method::GET && method != Method::HEAD {
            return method_not_allowed_response("GET, HEAD");
        }
        let is_head = method == Method::HEAD;

        match self.resolve_safe_asset_path(raw_path) {
            Err(StaticPathError::BadEncoding) => error_response(
                StatusCode::BAD_REQUEST,
                "invalid_path_encoding",
                "path contains malformed percent-encoding",
            ),
            Err(StaticPathError::Forbidden) => error_response(
                StatusCode::FORBIDDEN,
                "forbidden_path",
                "path traversal or forbidden static path is not allowed",
            ),
            Ok(Some(file_path)) => {
                if file_path
                    .file_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case("index.html"))
                    && file_path.parent() == Some(self.canonical_root.as_path())
                {
                    self.serve_index_html(is_head)
                } else {
                    serve_asset(&file_path, if_none_match, is_head)
                }
            }
            Ok(None) => self.serve_index_html(is_head),
        }
    }

    /// 将 HTTP URL 路径解析为根目录下的安全实体文件路径；返回 `Ok(None)` 表示走 SPA fallback。
    fn resolve_safe_asset_path(&self, raw_path: &str) -> Result<Option<PathBuf>, StaticPathError> {
        if raw_path.contains('\0') || raw_path.contains('\\') {
            return Err(StaticPathError::Forbidden);
        }
        let trimmed = raw_path.trim_start_matches('/');
        if trimmed.is_empty() {
            return Ok(None);
        }

        let mut rel = PathBuf::new();
        for raw_seg in trimmed.split('/') {
            if raw_seg.is_empty() {
                continue;
            }
            let decoded =
                percent_decode_segment(raw_seg).map_err(|()| StaticPathError::BadEncoding)?;
            if decoded.is_empty()
                || decoded.contains('\0')
                || decoded.contains('/')
                || decoded.contains('\\')
                || decoded == "."
                || decoded == ".."
            {
                return Err(StaticPathError::Forbidden);
            }
            rel.push(&decoded);
        }

        for comp in rel.components() {
            match comp {
                Component::Normal(_) => {}
                _ => return Err(StaticPathError::Forbidden),
            }
        }

        let candidate = self.canonical_root.join(&rel);
        match std::fs::symlink_metadata(&candidate) {
            Ok(_) => {}
            Err(_) => return Ok(None),
        }

        let canonical =
            std::fs::canonicalize(&candidate).map_err(|_| StaticPathError::Forbidden)?;
        if !canonical.starts_with(&self.canonical_root) {
            return Err(StaticPathError::Forbidden);
        }
        if canonical.is_file() {
            Ok(Some(canonical))
        } else {
            Ok(None)
        }
    }

    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "explicit HTTP HEAD method flag"
    )]
    fn serve_index_html(&self, is_head: bool) -> Response<ServerBody> {
        let index_path = self.canonical_root.join("index.html");
        let Ok(raw_html) = std::fs::read_to_string(&index_path) else {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "index_read_failed",
                "failed to read index.html",
            );
        };
        let patched = inject_base_href(&raw_html);
        let bytes = Bytes::from(patched.into_bytes());
        let len = bytes.len().to_string();
        let body = if is_head {
            ServerBody::Static(None)
        } else {
            ServerBody::Static(Some(bytes))
        };
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::CONTENT_LENGTH, len)
            .header(header::CACHE_CONTROL, "no-store")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .header("x-frame-options", "DENY")
            .header("referrer-policy", "no-referrer")
            .header("content-security-policy", HTML_CSP)
            .body(body)
            .unwrap_or_else(|_| internal_error_fallback())
    }
}

/// 提取请求头中的 `If-None-Match` 供 `spawn_blocking` 传入。
#[must_use]
pub fn extract_if_none_match(req: &Request<Incoming>) -> Option<String> {
    req.headers()
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string)
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "explicit HTTP HEAD method flag"
)]
fn serve_asset(path: &Path, if_none_match: Option<&str>, is_head: bool) -> Response<ServerBody> {
    let Ok(meta) = std::fs::metadata(path) else {
        return error_response(StatusCode::NOT_FOUND, "not_found", "asset not readable");
    };
    if meta.len() > MAX_STATIC_ASSET_BYTES {
        return error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "asset_too_large",
            "static asset exceeds 32 MiB limit",
        );
    }

    let etag = metadata_weak_etag(&meta);
    if if_none_match.is_some_and(|h| if_none_match_matches(h, &etag)) {
        let mut builder = Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::CACHE_CONTROL, "no-cache")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .header("referrer-policy", "no-referrer");
        if let Ok(val) = HeaderValue::from_str(&etag) {
            builder = builder.header(header::ETAG, val);
        }
        return builder
            .body(ServerBody::Static(None))
            .unwrap_or_else(|_| internal_error_fallback());
    }

    let mime = mime_type_for_path(path);
    let len = meta.len().to_string();
    let body = if is_head {
        ServerBody::Static(None)
    } else {
        let Ok(data) = std::fs::read(path) else {
            return error_response(StatusCode::NOT_FOUND, "not_found", "asset not readable");
        };
        ServerBody::Static(Some(Bytes::from(data)))
    };

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, len)
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header("referrer-policy", "no-referrer");
    if mime == "image/svg+xml" {
        builder = builder.header("content-security-policy", "sandbox");
    }
    if let Ok(val) = HeaderValue::from_str(&etag) {
        builder = builder.header(header::ETAG, val);
    }
    builder
        .body(body)
        .unwrap_or_else(|_| internal_error_fallback())
}

fn metadata_weak_etag(meta: &std::fs::Metadata) -> String {
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0u128, |d| d.as_nanos());
    format!("W/\"{:x}-{:x}\"", meta.len(), mtime_nanos)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// 在 HTML 文本中查找真实标签（纯字节切片操作，对任意多字节 UTF-8 零 panic；跳过注释并校验标签边界）。
fn find_html_tag_bounds(html: &str, tag_name: &str) -> Option<(usize, usize)> {
    let lower = html.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let needle = format!("<{tag_name}");
    let needle_bytes = needle.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"<!--") {
            if let Some(end_rel) = find_subslice(&bytes[i + 4..], b"-->") {
                i += 4 + end_rel + 3;
                continue;
            }
            return None;
        }
        if bytes[i..].starts_with(needle_bytes) {
            let after_name = i + needle_bytes.len();
            let boundary_ok = bytes
                .get(after_name)
                .is_some_and(|&b| b == b'>' || b == b'/' || b.is_ascii_whitespace());
            if boundary_ok {
                if let Some(close_rel) = bytes[after_name..].iter().position(|&b| b == b'>') {
                    return Some((i, after_name + close_rel + 1));
                }
                return None;
            }
        }
        i += 1;
    }
    None
}

/// 幂等在真实 `<head...>` 标签后插入 `<base href="./">`（跳过注释与 `<header>`/`<basefont>`）。
#[must_use]
pub fn inject_base_href(html: &str) -> String {
    if find_html_tag_bounds(html, "base").is_some() {
        return html.to_string();
    }
    if let Some((_, insert_at)) = find_html_tag_bounds(html, "head") {
        let mut out = String::with_capacity(html.len() + 20);
        out.push_str(&html[..insert_at]);
        out.push_str("<base href=\"./\">");
        out.push_str(&html[insert_at..]);
        return out;
    }
    html.to_string()
}

/// 计算轻量弱 ETag（FNV-1a 64-bit + 内容长度）。
#[must_use]
pub fn weak_etag(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("W/\"{:x}-{:016x}\"", bytes.len(), hash)
}

/// 解析 `If-None-Match` 头（支持 `*`、逗号分隔列表与弱比较）。
#[must_use]
pub fn if_none_match_matches(header_val: &str, current_etag: &str) -> bool {
    let normalized_current = strip_weak_prefix(current_etag.trim());
    for raw in header_val.split(',') {
        let candidate = raw.trim();
        if candidate == "*" {
            return true;
        }
        if strip_weak_prefix(candidate) == normalized_current {
            return true;
        }
    }
    false
}

fn strip_weak_prefix(etag: &str) -> String {
    let raw = etag.strip_prefix("W/").unwrap_or(etag);
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        if let Some(base) = inner.strip_suffix("-gzip") {
            return format!("\"{base}\"");
        }
    }
    raw.to_string()
}

#[must_use]
pub fn mime_type_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs" | "cjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inject_base_href_handles_comments_header_and_basefont() {
        let html = "<!doctype html><!-- <head><base href=\"/x\"> --><html><header>top</header><HEAD lang=\"en\"><title>Pony</title></HEAD><body><basefont size=\"3\"></body></html>";
        let out = inject_base_href(html);
        assert!(
            out.contains("<HEAD lang=\"en\"><base href=\"./\"><title>Pony</title>"),
            "out={out}"
        );
        assert_eq!(inject_base_href(&out), out);
        let zh = "<!doctype html><!-- 中文注释 --><html><head><title>小马助手</title></head><body>你好</body></html>";
        let zh_out = inject_base_href(zh);
        assert!(
            zh_out.contains("<head><base href=\"./\"><title>小马助手</title>"),
            "zh_out={zh_out}"
        );
    }

    #[test]
    fn weak_etag_and_if_none_match_work() {
        let tag = weak_etag(b"console.log('pony');");
        assert!(tag.starts_with("W/\""));
        assert!(if_none_match_matches(&tag, &tag));
        assert!(if_none_match_matches("*", &tag));
        assert!(if_none_match_matches(&format!("\"other\", {tag}"), &tag));
        assert!(!if_none_match_matches("\"different\"", &tag));
    }

    #[test]
    fn serve_blocking_handles_assets_spa_fallback_and_traversal() {
        let dir = std::env::temp_dir().join(format!("pony_web_static_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(
            dir.join("index.html"),
            "<!doctype html><html><head><title>App</title></head><body>ok</body></html>",
        )
        .unwrap();
        std::fs::write(dir.join("assets/app.js"), "console.log(1);").unwrap();

        let root = WebStaticRoot::resolve(&dir).unwrap();

        let resp = root.serve_blocking(&Method::GET, None, "/assets/app.js");
        assert_eq!(resp.status(), StatusCode::OK);
        let etag = resp
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        let resp_304 = root.serve_blocking(&Method::GET, Some(&etag), "/assets/app.js");
        assert_eq!(resp_304.status(), StatusCode::NOT_MODIFIED);

        let resp_spa = root.serve_blocking(&Method::GET, None, "/sessions/123");
        assert_eq!(resp_spa.status(), StatusCode::OK);
        assert_eq!(resp_spa.headers().get("x-frame-options").unwrap(), "DENY");

        let resp_trav = root.serve_blocking(&Method::GET, None, "/%2e%2e/secret");
        assert_eq!(resp_trav.status(), StatusCode::FORBIDDEN);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
