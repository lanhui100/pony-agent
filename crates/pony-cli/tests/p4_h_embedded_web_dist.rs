use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pony_agent_core::agent::control_plane::{HostControlPlane, HostControlPlaneBuilder};
use pony_agent_core::agent::runtime::AgentRuntimeBuilder;
use pony_agent_core::agent::session::SessionStore;
use pony_cli::http_server::{HttpControlPlaneServer, HttpServerConfig};
use pony_cli::web_cli::{resolve_web_static_source, WebStaticSource};
use pony_cli::web_static::WebStaticRoot;

static ENV_LOCK: Mutex<()> = Mutex::new(());

const SAMPLE_INDEX_HTML: &[u8] =
    b"<!doctype html><html><head><title>Embedded</title></head><body><div id=\"root\"></div></body></html>";
const SAMPLE_APP_JS: &[u8] = b"console.log('pony embedded ok');";

const EMPTY_ENTRIES: &[(&str, &[u8])] = &[];
const MISSING_INDEX_ENTRIES: &[(&str, &[u8])] = &[
    ("assets/app.js", SAMPLE_APP_JS),
    ("favicon.ico", b"\x00\x00\x01\x00"),
];
const VALID_ENTRIES: &[(&str, &[u8])] = &[
    ("assets/app.js", SAMPLE_APP_JS),
    ("index.html", SAMPLE_INDEX_HTML),
];

struct EnvVarGuard {
    _lock: MutexGuard<'static, ()>,
    key: &'static str,
    previous: Option<String>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let lock = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let previous = env::var(key).ok();
        env::set_var(key, value);
        Self {
            _lock: lock,
            key,
            previous,
        }
    }

    fn remove(key: &'static str) -> Self {
        let lock = ENV_LOCK.lock().expect("env lock should not be poisoned");
        let previous = env::var(key).ok();
        env::remove_var(key);
        Self {
            _lock: lock,
            key,
            previous,
        }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match self.previous.as_deref() {
            Some(prev) => env::set_var(self.key, prev),
            None => env::remove_var(self.key),
        }
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after unix epoch")
            .as_nanos();
        let path =
            env::temp_dir().join(format!("pony_p4_h_{label}_{}_{nanos}", std::process::id()));
        fs::create_dir_all(&path).expect("should create temp directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct HttpResponse {
    status_code: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    fn body_utf8(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn send_raw_http_blocking(
    addr: SocketAddr,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).expect("should connect to local http server");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("should set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("should set write timeout");

    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (name, value) in extra_headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");

    stream
        .write_all(request.as_bytes())
        .expect("should send http request");

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .expect("should read http response");

    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("http response should contain header terminator");
    let header_bytes = &raw[..header_end];
    let body = raw[header_end + 4..].to_vec();

    let header_text = String::from_utf8_lossy(header_bytes);
    let mut lines = header_text.split("\r\n");
    let status_line = lines.next().expect("http response should have status line");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .expect("status line should contain status code")
        .parse::<u16>()
        .expect("status code should be numeric");

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    HttpResponse {
        status_code,
        headers,
        body,
    }
}

async fn send_raw_http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
) -> HttpResponse {
    let method = method.to_string();
    let path = path.to_string();
    let headers: Vec<(String, String)> = extra_headers
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    tokio::task::spawn_blocking(move || {
        let header_refs: Vec<(&str, &str)> = headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        send_raw_http_blocking(addr, &method, &path, &header_refs)
    })
    .await
    .expect("http request task should not panic")
}

fn build_test_control_plane() -> Arc<HostControlPlane> {
    let runtime = AgentRuntimeBuilder::new()
        .session_store(SessionStore::memory_only())
        .build();
    Arc::new(HostControlPlaneBuilder::new().runtime(runtime).build())
}

fn extract_first_asset_path(index_html: &str) -> Option<String> {
    for attr in ["src=\"", "href=\""] {
        let mut remainder = index_html;
        while let Some(idx) = remainder.find(attr) {
            let after = &remainder[idx + attr.len()..];
            if let Some(end) = after.find('"') {
                let candidate = &after[..end];
                if !candidate.starts_with("http://")
                    && !candidate.starts_with("https://")
                    && !candidate.starts_with("//")
                    && !candidate.starts_with("data:")
                    && (candidate.ends_with(".js") || candidate.ends_with(".css"))
                {
                    let normalized = candidate
                        .strip_prefix("./")
                        .unwrap_or(candidate)
                        .trim_start_matches('/');
                    if !normalized.is_empty() {
                        return Some(format!("/{normalized}"));
                    }
                }
                remainder = &after[end + 1..];
            } else {
                break;
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// 1. WebStaticRoot::from_embedded_entries & embedded metadata contract
// ---------------------------------------------------------------------------

#[test]
fn from_embedded_entries_rejects_empty_slice() {
    let result = WebStaticRoot::from_embedded_entries(EMPTY_ENTRIES);
    assert!(
        result.is_err(),
        "from_embedded_entries must reject an empty slice"
    );
}

#[test]
fn from_embedded_entries_rejects_slice_missing_index_html() {
    let result = WebStaticRoot::from_embedded_entries(MISSING_INDEX_ENTRIES);
    assert!(
        result.is_err(),
        "from_embedded_entries must reject slices without index.html"
    );
}

#[test]
fn from_embedded_entries_accepts_sorted_slice_with_index_html() {
    let root = WebStaticRoot::from_embedded_entries(VALID_ENTRIES)
        .expect("sorted slice containing index.html should be accepted");
    assert_eq!(
        root.root_path(),
        Path::new("<embedded>"),
        "embedded WebStaticRoot::root_path should report <embedded>"
    );
}

#[test]
fn embedded_matches_has_embedded_assets_flag() {
    if WebStaticRoot::has_embedded_assets() {
        let root = WebStaticRoot::embedded()
            .expect("WebStaticRoot::embedded() must succeed when has_embedded_assets() is true");
        assert_eq!(root.root_path(), Path::new("<embedded>"));
    } else {
        let result = WebStaticRoot::embedded();
        assert!(
            result.is_err(),
            "WebStaticRoot::embedded() must fail when has_embedded_assets() is false"
        );
    }
}

// ---------------------------------------------------------------------------
// 2. WebStaticSource & resolve_web_static_source priority contract
// ---------------------------------------------------------------------------

#[test]
fn web_static_source_derives_required_traits() {
    let a = WebStaticSource::Embedded;
    let b = a.clone();
    assert_eq!(a, b);
    assert!(format!("{a:?}").contains("Embedded"));

    let dir_a = WebStaticSource::Directory(PathBuf::from("/tmp/example-dist"));
    let dir_b = dir_a.clone();
    assert_eq!(dir_a, dir_b);
    assert_ne!(dir_a, WebStaticSource::Embedded);
    assert!(format!("{dir_a:?}").contains("Directory"));
}

#[test]
fn resolve_web_static_source_prefers_explicit_over_env_and_embedded() {
    let explicit_dir = TempDirGuard::new("explicit_dist");
    fs::write(
        explicit_dir.path().join("index.html"),
        b"<html>explicit</html>",
    )
    .expect("should write explicit index.html");

    let env_dir = TempDirGuard::new("env_dist");
    fs::write(env_dir.path().join("index.html"), b"<html>env</html>")
        .expect("should write env index.html");

    let env_value = env_dir.path().to_string_lossy().into_owned();
    let _guard = EnvVarGuard::set("PONY_WEB_DIR", &env_value);

    let resolved = resolve_web_static_source(Some(explicit_dir.path()))
        .expect("explicit directory with index.html should resolve");
    assert_eq!(
        resolved,
        WebStaticSource::Directory(explicit_dir.path().to_path_buf()),
        "explicit --web-dir must take highest priority over PONY_WEB_DIR and embedded assets"
    );
}

#[test]
fn resolve_web_static_source_uses_pony_web_dir_env_when_no_explicit_arg() {
    let env_dir = TempDirGuard::new("env_only_dist");
    fs::write(env_dir.path().join("index.html"), b"<html>env-only</html>")
        .expect("should write env-only index.html");

    let env_value = env_dir.path().to_string_lossy().into_owned();
    let _guard = EnvVarGuard::set("PONY_WEB_DIR", &env_value);

    let resolved =
        resolve_web_static_source(None).expect("PONY_WEB_DIR containing index.html should resolve");
    assert_eq!(
        resolved,
        WebStaticSource::Directory(env_dir.path().to_path_buf()),
        "PONY_WEB_DIR must take precedence over embedded assets"
    );
}

#[test]
fn resolve_web_static_source_falls_back_to_embedded_when_available() {
    let _guard = EnvVarGuard::remove("PONY_WEB_DIR");

    let exe_has_dist = env::current_exe()
        .ok()
        .and_then(|p| {
            p.parent()
                .map(|d| d.join("dist").join("index.html").is_file())
        })
        .unwrap_or(false);

    if exe_has_dist {
        let resolved =
            resolve_web_static_source(None).expect("should resolve exe-adjacent dist when present");
        assert!(
            matches!(resolved, WebStaticSource::Directory(_)),
            "<exe_dir>/dist/index.html must take priority over embedded assets"
        );
        return;
    }

    if WebStaticRoot::has_embedded_assets() {
        let resolved = resolve_web_static_source(None)
            .expect("should resolve to embedded assets when no explicit/env/exe dist exists");
        assert_eq!(resolved, WebStaticSource::Embedded);
    } else {
        let cwd_has_dist = Path::new("./dist/index.html").is_file();
        let resolved = resolve_web_static_source(None);
        if cwd_has_dist {
            assert!(matches!(resolved, Ok(WebStaticSource::Directory(_))));
        } else {
            assert!(
                resolved.is_err(),
                "resolve_web_static_source must return Err when no source exists"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 3. HttpServerConfig defaults & builder contract
// ---------------------------------------------------------------------------

#[test]
fn http_server_config_web_embedded_defaults_false_and_toggles() {
    let default_cfg = HttpServerConfig::loopback(0);
    assert!(
        !default_cfg.web_embedded,
        "HttpServerConfig::web_embedded must default to false"
    );

    let enabled_cfg = default_cfg.with_web_embedded(true);
    assert!(
        enabled_cfg.web_embedded,
        "with_web_embedded(true) must enable web_embedded"
    );

    let disabled_cfg = enabled_cfg.with_web_embedded(false);
    assert!(
        !disabled_cfg.web_embedded,
        "with_web_embedded(false) must disable web_embedded"
    );
}

// ---------------------------------------------------------------------------
// 4. End-to-end HTTP serving with embedded assets
// ---------------------------------------------------------------------------

#[tokio::test]
async fn http_server_serves_embedded_frontend_end_to_end() {
    if !WebStaticRoot::has_embedded_assets() {
        assert!(
            WebStaticRoot::embedded().is_err(),
            "embedded() must return Err when assets are not compiled in"
        );
        return;
    }

    let plane = build_test_control_plane();
    let cfg = HttpServerConfig::loopback(0)
        .with_bearer_token(Some("test-token".to_string()))
        .with_web_embedded(true);
    let handle = HttpControlPlaneServer::bind(plane, cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    // GET /
    let get_root = send_raw_http(addr, "GET", "/", &[]).await;
    assert_eq!(get_root.status_code, 200, "GET / should return 200 OK");
    let root_html = get_root.body_utf8();
    assert!(
        !root_html.is_empty(),
        "GET / body should contain embedded index.html"
    );
    assert_eq!(
        get_root.header("x-frame-options"),
        Some("DENY"),
        "GET / should set x-frame-options: DENY"
    );
    assert_eq!(
        get_root.header("cache-control"),
        Some("no-store"),
        "GET / should set cache-control: no-store"
    );

    // HEAD /
    let head_root = send_raw_http(addr, "HEAD", "/", &[]).await;
    assert_eq!(head_root.status_code, 200, "HEAD / should return 200 OK");
    assert!(
        head_root.body.is_empty(),
        "HEAD / response body must be empty"
    );

    // SPA fallback route: /sessions/abc
    let spa = send_raw_http(addr, "GET", "/sessions/abc", &[]).await;
    assert_eq!(spa.status_code, 200, "SPA fallback should return 200 OK");
    let spa_html = spa.body_utf8();
    assert!(
        spa_html.contains("<base href=\"./\">"),
        "SPA fallback must inject <base href=\"./\">"
    );
    assert_eq!(
        spa.header("x-frame-options"),
        Some("DENY"),
        "SPA fallback must set x-frame-options: DENY"
    );
    assert_eq!(
        spa.header("cache-control"),
        Some("no-store"),
        "SPA fallback must set cache-control: no-store"
    );

    // Static asset with ETag + If-None-Match -> 304 Not Modified
    if let Some(asset_path) = extract_first_asset_path(&root_html) {
        let asset_resp = send_raw_http(addr, "GET", &asset_path, &[]).await;
        assert_eq!(
            asset_resp.status_code, 200,
            "GET {asset_path} should return 200 OK"
        );
        let etag = asset_resp
            .header("etag")
            .expect("static asset response should include ETag header");
        let not_modified =
            send_raw_http(addr, "GET", &asset_path, &[("If-None-Match", etag)]).await;
        assert_eq!(
            not_modified.status_code, 304,
            "GET {asset_path} with matching If-None-Match should return 304 Not Modified"
        );
    }

    // Path traversal rejection
    let traversal = send_raw_http(addr, "GET", "/%2e%2e/etc/passwd", &[]).await;
    assert_eq!(
        traversal.status_code, 403,
        "path traversal must be rejected with 403 Forbidden"
    );

    // Malformed percent-encoding rejection
    let malformed = send_raw_http(addr, "GET", "/%ZZ", &[]).await;
    assert_eq!(
        malformed.status_code, 400,
        "malformed percent-encoding must be rejected with 400 Bad Request"
    );

    // /v1/* API isolation must still enforce auth
    let api_unauth = send_raw_http(addr, "GET", "/v1/sessions", &[]).await;
    assert_eq!(
        api_unauth.status_code, 401,
        "/v1/* endpoints must still require authentication (401 Unauthorized)"
    );

    handle.shutdown().await;
}

#[tokio::test]
async fn http_server_web_dir_takes_precedence_over_web_embedded() {
    let custom_dir = TempDirGuard::new("precedence_dist");
    let custom_marker = "DISK_DIR_PRECEDENCE_MARKER";
    let custom_html = format!(
        "<!doctype html><html><head><title>Disk</title></head><body>{custom_marker}</body></html>"
    );
    fs::write(custom_dir.path().join("index.html"), custom_html.as_bytes())
        .expect("should write custom disk index.html");

    let plane = build_test_control_plane();
    let cfg = HttpServerConfig::loopback(0)
        .with_bearer_token(Some("test-token".to_string()))
        .with_web_dir(Some(custom_dir.path().to_path_buf()))
        .with_web_embedded(true);
    let handle = HttpControlPlaneServer::bind(plane, cfg)
        .await
        .expect("bind");
    let addr = handle.local_addr();

    let resp = send_raw_http(addr, "GET", "/", &[]).await;
    assert_eq!(resp.status_code, 200, "GET / should return 200 OK");
    let body = resp.body_utf8();
    assert!(
        body.contains(custom_marker),
        "when both web_dir and web_embedded are set, web_dir must take precedence"
    );

    handle.shutdown().await;
}
