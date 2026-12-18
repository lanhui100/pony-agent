//! wave-p5 验收测试：`ponycli` 兼容壳已退役（C-P5-1..C-P5-9）。
//!
//! 契约真值源：`.dev-team/contract-matrix-wave-p5-ponycli-retirement.md`。
//! 每条断言独立成测：子进程一律 `Stdio::null()`（非 TTY）+ 隔离最小环境，
//! 静态断言直接读仓库文件；无 `#[ignore]`、无 `#[should_panic]`、无恒真断言。

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// 被测主二进制（`pony-tui` 的 `[[bin]] name = "pony"`，cargo 注入）。
const PONY_BIN: &str = env!("CARGO_BIN_EXE_pony");

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read_repo_file(rel: &str) -> String {
    let path = repo_root().join(rel);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("读取 {} 失败: {err}", path.display()))
}

fn assert_file_excludes_ponycli(rel: &str) {
    let text = read_repo_file(rel);
    assert!(
        !text.to_lowercase().contains("ponycli"),
        "{rel} 不得再含 ponycli"
    );
}

/// 隔离最小环境的临时 HOME；Drop 时无条件清理。
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("pony-p5-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建隔离临时目录");
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn run_pony(args: &[&str], home: &Path) -> Output {
    let system_path = std::env::var_os("PATH")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| std::ffi::OsString::from("/usr/local/bin:/usr/bin:/bin"));
    Command::new(PONY_BIN)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .env("PATH", system_path)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("xdg-config"))
        .env("XDG_DATA_HOME", home.join("xdg-data"))
        .env("PONY_AGENT_DATA_DIR", home.join("pony-data"))
        .env("TERM", "dumb")
        .output()
        .unwrap_or_else(|err| panic!("spawn pony 失败: {err}"))
}

fn combined_text(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_no_ponycli_output(output: &Output, context: &str) {
    let text = combined_text(output);
    assert!(
        !text.to_lowercase().contains("ponycli"),
        "[{context}] 可见输出不得含 ponycli，实际输出:\n{text}"
    );
}

/// 从 JS 源码中提取所有 `bins = [...]` 赋值方括号内的名称列表。
fn assigned_bins_lists(src: &str) -> Vec<Vec<String>> {
    let mut lists = Vec::new();
    for line in src.lines() {
        let Some(idx) = line.find("bins = [") else {
            continue;
        };
        let rest = &line[idx + "bins = [".len()..];
        let Some(end) = rest.find(']') else {
            continue;
        };
        let names = rest[..end]
            .split(',')
            .map(|s| s.trim().trim_matches(|c| c == '"' || c == '\'' || c == '`'))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        lists.push(names);
    }
    lists
}

// ───────────────────────────── C-P5-3：pony 入口输出 ─────────────────────────────

#[test]
fn c_p5_3_pony_version_exits_zero_without_ponycli() {
    let home = TempHome::new("version");
    let output = run_pony(&["--version"], home.path());
    assert_eq!(
        output.status.code(),
        Some(0),
        "pony --version 必须退出 0，实际 status={:?}，输出:\n{}",
        output.status,
        combined_text(&output)
    );
    assert_no_ponycli_output(&output, "pony --version");
}

#[test]
fn c_p5_3_pony_help_exits_zero_without_ponycli() {
    let home = TempHome::new("help");
    let output = run_pony(&["--help"], home.path());
    assert_eq!(
        output.status.code(),
        Some(0),
        "pony --help 必须退出 0，实际 status={:?}，输出:\n{}",
        output.status,
        combined_text(&output)
    );
    assert_no_ponycli_output(&output, "pony --help");
}

// ───────────────────────────── C-P5-1：pony-cli 纯 lib ─────────────────────────────

#[test]
fn c_p5_1_pony_cli_cargo_toml_is_pure_lib() {
    let toml = read_repo_file("crates/pony-cli/Cargo.toml");
    assert!(
        !toml
            .lines()
            .any(|line| line.trim_start().starts_with("[[bin]]")),
        "crates/pony-cli/Cargo.toml 不得再含 [[bin]]"
    );
    assert!(
        !toml.to_lowercase().contains("ponycli"),
        "crates/pony-cli/Cargo.toml 不得再含 ponycli"
    );
    let main_rs = repo_root().join("crates/pony-cli/src/main.rs");
    assert!(
        !main_rs.exists(),
        "crates/pony-cli/src/main.rs 必须已删除：{}",
        main_rs.display()
    );
}

// ───────────────────────────── C-P5-5：package.json / install-cli ─────────────────────────────

#[test]
fn c_p5_5_package_json_scripts_drop_ponycli_bin() {
    let raw = read_repo_file("package.json");
    let pkg: serde_json::Value =
        serde_json::from_str(&raw).expect("package.json 必须是合法 JSON");
    let cli_build = pkg["scripts"]["cli:build"]
        .as_str()
        .expect("package.json 缺 scripts.cli:build");
    assert!(
        !cli_build.to_lowercase().contains("--bin ponycli"),
        "package.json cli:build 不得含 --bin ponycli：{cli_build}"
    );
    let release = pkg["scripts"]["cargo:check:release"]
        .as_str()
        .expect("package.json 缺 scripts.cargo:check:release");
    assert!(
        !(release.contains("-p pony-cli") && release.contains("--bins")),
        "package.json cargo:check:release 不得含 -p pony-cli ... --bins：{release}"
    );
}

#[test]
fn c_p5_5_install_cli_default_bins_only_pony() {
    let src = read_repo_file("scripts/install-cli.mjs");
    let lists = assigned_bins_lists(&src);
    assert!(
        !lists.is_empty(),
        "scripts/install-cli.mjs 未找到 bins = [...] 默认赋值"
    );
    for names in &lists {
        assert_eq!(
            names,
            &vec!["pony".to_string()],
            "scripts/install-cli.mjs 默认 bins 必须仅 pony，实际 {names:?}"
        );
    }
}

// ───────────────────────────── C-P5-4：pr-review 迁移 ─────────────────────────────

#[test]
fn c_p5_4_pr_review_mjs_migrated_to_pony() {
    let src = read_repo_file("scripts/pr-review.mjs");
    assert!(
        !src.to_lowercase().contains("ponycli"),
        "scripts/pr-review.mjs 不得再含 ponycli / PONYCLI_BIN"
    );
    assert!(
        src.contains("PONY_BIN"),
        "scripts/pr-review.mjs 必须支持 PONY_BIN"
    );
    assert!(
        src.contains("\"pony\"") || src.contains("'pony'"),
        "scripts/pr-review.mjs 必须保留 pony 默认回退"
    );
}

#[test]
fn c_p5_4_pr_review_workflow_has_no_ponycli() {
    assert_file_excludes_ponycli(".github/workflows/pr-review.yml");
}

// ───────────────────────────── C-P5-6：协议文案与扩展点表 ─────────────────────────────

#[test]
fn c_p5_6_schema_uses_pony_acp_list() {
    let src = read_repo_file("crates/pony-protocol/src/tool_contract/schema.rs");
    assert!(
        src.contains("pony acp --list"),
        "schema.rs 必须含 `pony acp --list` 文案"
    );
    assert!(
        !src.to_lowercase().contains("ponycli"),
        "schema.rs 不得再含 ponycli"
    );
}

#[test]
fn c_p5_6_extension_points_use_pony() {
    assert_file_excludes_ponycli("scripts/gen-extension-points.mjs");
    assert_file_excludes_ponycli("docs/architecture/extension-points.md");
}

// ───────────────────────────── C-P5-2：测试夹具助手 ─────────────────────────────

#[test]
fn c_p5_2_pony_test_support_exposes_pony_bin() {
    let src = read_repo_file("crates/pony-test-support/src/lib.rs");
    assert!(
        src.contains("pub fn pony_bin("),
        "pony-test-support 必须提供 pub fn pony_bin("
    );
    assert!(
        !src.contains("ponycli_bin"),
        "pony-test-support 不得残留 ponycli_bin"
    );
    assert!(
        !src.contains("CARGO_BIN_EXE_ponycli"),
        "pony-test-support 不得残留 CARGO_BIN_EXE_ponycli"
    );
}

// ───────────────────────────── C-P5-3：旧兼容契约测试退役 ─────────────────────────────

#[test]
fn c_p5_3_program_name_legacy_helpers_removed() {
    let src = read_repo_file("crates/pony-cli/src/program_name.rs");
    assert!(
        !src.contains("LEGACY_PROGRAM_NAME"),
        "program_name.rs 不得再含 LEGACY_PROGRAM_NAME"
    );
    assert!(
        !src.contains("fn render_program_name"),
        "program_name.rs 不得再含 render_program_name"
    );
}

#[test]
fn c_p5_3_single_binary_entry_c9_test_removed() {
    let src = read_repo_file("crates/pony-tui/tests/single_binary_entry.rs");
    assert!(
        !src.contains("c9_ponycli_compat_shell"),
        "single_binary_entry.rs 不得残留 c9_ponycli_compat_shell 兼容壳测试"
    );
}
