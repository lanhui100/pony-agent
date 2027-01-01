//! `pony --version` / `-V` 的进程级契约。
//!
//! 判据口径：这里断言的是**二进制行为**（stdout 内容 + 退出码），而不是内部函数——
//! 只测函数无法证明「没被吞掉」，而 B261 的症状正是「没有版本输出」。
//! 版本号本身不写死：真源是 workspace 的 `CARGO_PKG_VERSION`（同版本线，天然同源）。

use std::process::Command;

fn run_version_flag(flag: &str) -> std::process::Output {
    Command::new(pony_test_support::pony_bin())
        .arg(flag)
        // 隔离已知缺陷：无 token 的纯净环境里 TUI 引导会把 otel::init 警告打到 stdout，
        // 盖住 --version 首行（旧 ADR 登记 pending）；给测试进程一个占位 token 保持断言确定性。
        .env("PONY_OTEL_TOKEN", "ci-test-token")
        .output()
        .expect("spawn pony")
}

fn expected_first_line() -> String {
    format!(
        "pony {} · {}-{}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

fn assert_version_output(output: &std::process::Output, context: &str) {
    assert!(
        output.status.success(),
        "{context} 必须退出 0，实得 {:?}（stderr={}）",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut lines = stdout.lines();
    let first = lines.next().unwrap_or_else(|| panic!("{context} 无 stdout 首行"));
    assert_eq!(first.trim(), expected_first_line(), "{context} 首行不匹配");
    let second = lines.next().unwrap_or_else(|| panic!("{context} 无 stdout 第二行"));
    assert!(
        second.starts_with("binary: "),
        "{context} 第二行必须以 `binary: ` 开头，实际 {second:?}"
    );
}

#[test]
fn version_flag_prints_bin_and_package_version_with_zero_exit() {
    let output = run_version_flag("--version");
    assert_version_output(&output, "--version");
}

#[test]
fn short_version_flag_is_equivalent() {
    let output = run_version_flag("-V");
    assert_version_output(&output, "-V");
}

#[test]
fn version_flag_without_otel_token_keeps_stdout_clean() {
    let empty_home = std::env::temp_dir().join(format!(
        "pony-version-clean-home-{}",
        uuid::Uuid::now_v7()
    ));
    std::fs::create_dir_all(&empty_home).expect("create temp home");
    let output = Command::new(pony_test_support::pony_bin())
        .arg("--version")
        .env_remove("PONY_OTEL_TOKEN")
        .env("HOME", &empty_home)
        .env("XDG_CONFIG_HOME", &empty_home)
        .output()
        .expect("spawn pony without PONY_OTEL_TOKEN");
    let _ = std::fs::remove_dir_all(&empty_home);
    assert_version_output(&output, "--version (without PONY_OTEL_TOKEN)");
}
