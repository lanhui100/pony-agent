//! wave-p4 契约验收：README 安装面与安装脚本文档契约（C-P4-8/9）。
//!
//! 契约真值源：`.dev-team/contract-matrix-wave-p4-install-and-windows-update.md`
//! （C-P4-8 + v2 §5.4：安装 pony 段位于开发前提之前；一行安装标题只写 Linux，
//!   不承诺 macOS；两条精确安装命令；给 Agent 的一句话；SmartScreen 与不创建 ponycli）。

use std::path::Path;

const README: &str = include_str!("../../../README.md");

fn is_heading(line: &str) -> bool {
    line.trim_start().starts_with('#')
}

#[test]
fn readme_contains_install_commands_and_key_notes() {
    let required_lines = [
        "curl -fsSL https://raw.githubusercontent.com/lanhui100/pony-agent/main/scripts/install.sh | bash",
        "irm https://raw.githubusercontent.com/lanhui100/pony-agent/main/scripts/install.ps1 | iex",
    ];
    for expected in required_lines {
        assert!(
            README.lines().any(|line| line.trim() == expected),
            "README 必须包含精确一行安装命令：{expected:?}"
        );
    }
    for needle in ["给 Agent 的一句话", "pony --version", "SmartScreen", "pony update", "ponycli"] {
        assert!(README.contains(needle), "README 必须包含 {needle:?}");
    }
    let explains_no_ponycli = README
        .lines()
        .any(|line| line.contains("ponycli") && (line.contains('不') || line.contains('无') || line.contains('禁')));
    assert!(
        explains_no_ponycli,
        "README 必须说明安装脚本不创建 ponycli（含 ponycli 且带不/无/禁说明）"
    );
}

#[test]
fn readme_install_section_precedes_dev_prerequisites() {
    let lines: Vec<&str> = README.lines().collect();
    let install_idx = lines
        .iter()
        .position(|line| is_heading(line) && line.to_lowercase().contains("安装 pony"))
        .unwrap_or_else(|| panic!("README 必须新增「安装 pony」标题"));
    let dev_idx = lines
        .iter()
        .position(|line| is_heading(line) && line.contains("开发前提"))
        .unwrap_or_else(|| panic!("README 必须保留「开发前提」标题"));
    assert!(
        install_idx < dev_idx,
        "「安装 pony」标题（第 {} 行）必须早于「开发前提」（第 {} 行）",
        install_idx + 1,
        dev_idx + 1
    );
}

#[test]
fn readme_one_line_install_heading_promises_linux_only() {
    let headings: Vec<&str> = README.lines().filter(|line| is_heading(line)).collect();
    let linux_headings: Vec<&&str> = headings.iter().filter(|line| line.contains("Linux")).collect();
    assert!(!linux_headings.is_empty(), "README 必须存在含 Linux 的一行安装标题");
    for heading in &linux_headings {
        assert!(
            !heading.to_lowercase().contains("macos"),
            "一行安装标题不得承诺 macOS：{heading:?}"
        );
    }
    for heading in &headings {
        if heading.contains("一行") {
            assert!(heading.contains("Linux"), "一行安装标题必须含 Linux：{heading:?}");
        }
        if heading.contains("一行") || (heading.contains("安装") && heading.to_lowercase().contains("pony")) {
            assert!(
                !heading.to_lowercase().contains("macos"),
                "安装/一行标题不得写入 macOS 承诺：{heading:?}"
            );
        }
    }
}

#[test]
fn install_scripts_exist_in_repo() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for relative in ["scripts/install.sh", "scripts/install.ps1"] {
        let path = repo_root.join(relative);
        assert!(path.is_file(), "安装脚本必须存在：{}", path.display());
    }
}
