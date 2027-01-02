//! Build script for embedding the built frontend `dist/` directory into the `pony` binary.
//!
//! When `<CARGO_MANIFEST_DIR>/../../dist/index.html` exists as a regular file (not a symlink),
//! recursively collects all regular files under `dist/` up to 32 MiB each, normalizes their
//! relative paths to POSIX forward slashes, sorts them lexicographically, and generates
//! `$OUT_DIR/embedded_web_dist.rs` with `pub(super) static EMBEDDED_WEB_ASSETS`.
//!
//! When `dist/index.html` is absent or not a regular file, generates an empty slice so builds
//! without a frontend artifact still succeed cleanly.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

/// Maximum size for a single embedded asset (32 MiB).
const MAX_ASSET_BYTES: u64 = 32 * 1024 * 1024;

fn main() {
    println!("cargo::rerun-if-changed=../../dist");

    let manifest_dir = match env::var("CARGO_MANIFEST_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(err) => panic!("CARGO_MANIFEST_DIR is not set: {err}"),
    };
    let out_dir = match env::var("OUT_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(err) => panic!("OUT_DIR is not set: {err}"),
    };

    let dist_dir = manifest_dir.join("../../dist");
    let index_path = dist_dir.join("index.html");

    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    let has_valid_index = fs::symlink_metadata(&index_path).is_ok_and(|meta| meta.is_file());

    if has_valid_index {
        collect_dist_files(&dist_dir, &dist_dir, &mut entries);
        entries.sort_by(|a, b| a.0.cmp(&b.0));
    }

    let generated = render_embedded_module(&entries);
    let out_path = out_dir.join("embedded_web_dist.rs");
    if let Err(err) = fs::write(&out_path, generated) {
        panic!("failed to write {}: {err}", out_path.display());
    }
}

/// Recursively walks `dir`, skipping symlinks and files exceeding [`MAX_ASSET_BYTES`].
fn collect_dist_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    println!("cargo::rerun-if-changed={}", dir.display());

    let read_dir = match fs::read_dir(dir) {
        Ok(iter) => iter,
        Err(err) => panic!("failed to read directory {}: {err}", dir.display()),
    };

    for item in read_dir {
        let entry = match item {
            Ok(e) => e,
            Err(err) => panic!("failed to read directory entry in {}: {err}", dir.display()),
        };
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(err) => panic!("failed to stat {}: {err}", path.display()),
        };

        // Never follow symlinks when embedding static assets.
        if meta.file_type().is_symlink() {
            continue;
        }

        if meta.is_dir() {
            collect_dist_files(root, &path, out);
            continue;
        }

        if !meta.is_file() {
            continue;
        }

        if meta.len() > MAX_ASSET_BYTES {
            continue;
        }

        println!("cargo::rerun-if-changed={}", path.display());

        let rel = match path.strip_prefix(root) {
            Ok(r) => r,
            Err(err) => panic!(
                "failed to strip prefix {} from {}: {err}",
                root.display(),
                path.display()
            ),
        };
        let posix_rel = normalize_posix_path(rel);
        let canonical = match fs::canonicalize(&path) {
            Ok(c) => c,
            Err(err) => panic!("failed to canonicalize {}: {err}", path.display()),
        };

        out.push((posix_rel, canonical));
    }
}

/// Converts a relative path to a POSIX forward-slash string with no leading slash.
fn normalize_posix_path(path: &Path) -> String {
    let mut parts = Vec::new();
    for component in path.components() {
        let s = component.as_os_str().to_string_lossy();
        if !s.is_empty() && s != "/" && s != "\\" {
            parts.push(s);
        }
    }
    parts.join("/")
}

/// Renders the Rust source written to `$OUT_DIR/embedded_web_dist.rs`.
fn render_embedded_module(entries: &[(String, PathBuf)]) -> String {
    if entries.is_empty() {
        return String::from("pub(super) static EMBEDDED_WEB_ASSETS: &[(&str, &[u8])] = &[];\n");
    }

    let mut code = String::from("pub(super) static EMBEDDED_WEB_ASSETS: &[(&str, &[u8])] = &[\n");
    for (rel_key, canonical_path) in entries {
        let abs_str = canonical_path.to_string_lossy();
        let _ = writeln!(code, "    ({rel_key:?}, include_bytes!({abs_str:?})),");
    }
    code.push_str("];\n");
    code
}
