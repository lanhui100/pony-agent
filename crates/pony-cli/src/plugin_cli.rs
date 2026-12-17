//! `ponycli plugin` 生产命令行入口（P2-C）。
//!
//! 子命令：
//! - `ponycli plugin install <bundle-dir> [--force] [--registry-dir <dir>] [--json]`
//! - `ponycli plugin list [--registry-dir <dir>] [--json]`
//! - `ponycli plugin enable <name> [--registry-dir <dir>] [--json]`
//! - `ponycli plugin disable <name> [--registry-dir <dir>] [--json]`
//! - `ponycli plugin verify <name> [--registry-dir <dir>] [--json]`
//! - `ponycli plugin remove <name> [--registry-dir <dir>] [--json]`

use pony_agent_core::agent::plugin_host::bundle::{PluginInstallMode, PluginRegistry};
use serde::Serialize;
use serde_json::json;
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputMode {
    Text,
    Json,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToggleAction {
    Enable,
    Disable,
}

/// 若首参数为 `plugin`，接管执行并返回退出码；否则返回 `None`。
///
/// `argv` 为含 argv[0] 的完整注入参数（契约 C3：不直读进程 argv）。
#[must_use]
pub fn run_plugin_subcommand_if_requested(argv: &[String], program_name: &str) -> Option<i32> {
    if argv.get(1).map(String::as_str) != Some("plugin") {
        return None;
    }
    Some(execute_plugin_cli_with_program(&argv[2..], program_name))
}

/// 可测试的 `ponycli plugin ...` 纯入口（返回退出码，结构化输出走 stdout，错误走 stderr）。
#[must_use]
pub fn execute_plugin_cli(args: &[String]) -> i32 {
    execute_plugin_cli_with_program(args, crate::program_name::LEGACY_PROGRAM_NAME)
}

/// 同 [`execute_plugin_cli`]，但用户可见程序名按入口渲染（契约 C4）。
fn execute_plugin_cli_with_program(args: &[String], program_name: &str) -> i32 {
    let Some(action) = args.first().map(String::as_str) else {
        print_plugin_help_stderr(program_name);
        return 2;
    };
    if matches!(action, "-h" | "--help") {
        print_plugin_help_stdout(program_name);
        return 0;
    }

    let mut registry_dir: Option<PathBuf> = None;
    let mut output_mode = OutputMode::Text;
    let mut install_mode = PluginInstallMode::RejectExisting;
    let mut positional: Vec<&str> = Vec::new();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_plugin_help_stdout(program_name);
                return 0;
            }
            "--json" => {
                output_mode = OutputMode::Json;
                i += 1;
            }
            "--force" => {
                if action != "install" {
                    eprintln!("[pony-plugin] `--force` is only valid for `install`");
                    return 2;
                }
                install_mode = PluginInstallMode::OverwriteExisting;
                i += 1;
            }
            "--registry-dir" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("[pony-plugin] missing value for --registry-dir");
                    return 2;
                };
                if val.is_empty() || val.starts_with('-') {
                    eprintln!("[pony-plugin] invalid value `{val}` for --registry-dir");
                    return 2;
                }
                registry_dir = Some(PathBuf::from(val));
                i += 2;
            }
            other if other.starts_with('-') => {
                eprintln!("[pony-plugin] unknown flag `{other}`");
                return 2;
            }
            other => {
                positional.push(other);
                i += 1;
            }
        }
    }

    let registry = match registry_dir.as_deref() {
        Some(dir) => PluginRegistry::in_dir(dir),
        None => PluginRegistry::default_local(),
    };

    match action {
        "install" => handle_install(&registry, &positional, install_mode, output_mode, program_name),
        "list" => handle_list(&registry, &positional, output_mode),
        "enable" => handle_toggle(&registry, &positional, ToggleAction::Enable, output_mode, program_name),
        "disable" => handle_toggle(&registry, &positional, ToggleAction::Disable, output_mode, program_name),
        "verify" => handle_verify(&registry, &positional, output_mode, program_name),
        "remove" => handle_remove(&registry, &positional, output_mode, program_name),
        other => {
            eprintln!("[pony-plugin] unknown subcommand `{other}`");
            print_plugin_help_stderr(program_name);
            2
        }
    }
}

fn emit_json<T: Serialize>(value: &T) -> i32 {
    match serde_json::to_string(value) {
        Ok(encoded) => {
            println!("{encoded}");
            0
        }
        Err(err) => {
            eprintln!("[pony-plugin] failed to encode JSON output: {err}");
            1
        }
    }
}

fn handle_install(
    registry: &PluginRegistry,
    positional: &[&str],
    mode: PluginInstallMode,
    out: OutputMode,
    program_name: &str,
) -> i32 {
    if positional.len() != 1 {
        eprintln!(
            "[pony-plugin] usage: {prog} plugin install <bundle-dir> [--force]",
            prog = crate::program_name::program_label(program_name)
        );
        return 2;
    }
    match registry.install_bundle(&PathBuf::from(positional[0]), mode) {
        Ok(rec) => {
            if out == OutputMode::Json {
                return emit_json(&rec);
            }
            println!(
                "Installed plugin {}@{} (sha256: {})",
                rec.name, rec.version, rec.manifest_sha256
            );
            0
        }
        Err(err) => {
            eprintln!("[pony-plugin] {err}");
            1
        }
    }
}

fn handle_list(registry: &PluginRegistry, positional: &[&str], out: OutputMode) -> i32 {
    if !positional.is_empty() {
        eprintln!("[pony-plugin] `list` does not accept positional arguments");
        return 2;
    }
    match registry.list_plugins() {
        Ok(list) => {
            if out == OutputMode::Json {
                return emit_json(&json!({ "plugins": list }));
            }
            if list.is_empty() {
                println!("No plugins installed.");
            } else {
                for rec in list {
                    let state = if rec.enabled { "enabled" } else { "disabled" };
                    println!(
                        "{}@{} [{}] {}",
                        rec.name, rec.version, state, rec.canonical_root
                    );
                }
            }
            0
        }
        Err(err) => {
            eprintln!("[pony-plugin] {err}");
            1
        }
    }
}

fn handle_toggle(
    registry: &PluginRegistry,
    positional: &[&str],
    action: ToggleAction,
    out: OutputMode,
    program_name: &str,
) -> i32 {
    let verb = match action {
        ToggleAction::Enable => "enable",
        ToggleAction::Disable => "disable",
    };
    if positional.len() != 1 {
        eprintln!(
            "[pony-plugin] usage: {prog} plugin {verb} <name>",
            prog = crate::program_name::program_label(program_name)
        );
        return 2;
    }
    let name = positional[0];
    let res = match action {
        ToggleAction::Enable => registry.enable_plugin(name),
        ToggleAction::Disable => registry.disable_plugin(name),
    };
    match res {
        Ok(rec) => {
            if out == OutputMode::Json {
                return emit_json(&rec);
            }
            println!("Plugin {} is now {verb}d.", rec.name);
            0
        }
        Err(err) => {
            eprintln!("[pony-plugin] {err}");
            1
        }
    }
}

fn handle_verify(
    registry: &PluginRegistry,
    positional: &[&str],
    out: OutputMode,
    program_name: &str,
) -> i32 {
    if positional.len() != 1 {
        eprintln!(
            "[pony-plugin] usage: {prog} plugin verify <name>",
            prog = crate::program_name::program_label(program_name)
        );
        return 2;
    }
    match registry.verify_plugin(positional[0]) {
        Ok(res) => {
            if out == OutputMode::Json {
                if emit_json(&res) != 0 {
                    return 1;
                }
            } else if res.trusted {
                println!("Plugin {} TRUSTED (sha256: {})", res.name, res.manifest_sha256);
            } else {
                eprintln!(
                    "[pony-plugin] Plugin {} UNTRUSTED: {}",
                    res.name,
                    res.reason.as_deref().unwrap_or("verification failed")
                );
            }
            i32::from(!res.trusted)
        }
        Err(err) => {
            eprintln!("[pony-plugin] {err}");
            1
        }
    }
}

fn handle_remove(
    registry: &PluginRegistry,
    positional: &[&str],
    out: OutputMode,
    program_name: &str,
) -> i32 {
    if positional.len() != 1 {
        eprintln!(
            "[pony-plugin] usage: {prog} plugin remove <name>",
            prog = crate::program_name::program_label(program_name)
        );
        return 2;
    }
    let name = positional[0];
    match registry.remove_plugin(name) {
        Ok(removed) => {
            if out == OutputMode::Json {
                if emit_json(&json!({ "name": name, "removed": removed })) != 0 {
                    return 1;
                }
            } else if removed {
                println!("Removed plugin {name}.");
            } else {
                eprintln!("[pony-plugin] plugin `{name}` not found");
            }
            i32::from(!removed)
        }
        Err(err) => {
            eprintln!("[pony-plugin] {err}");
            1
        }
    }
}

fn plugin_help_text(program_name: &str) -> String {
    format!(
        "Usage: {prog} plugin <install|list|enable|disable|verify|remove> [args] [--registry-dir <dir>] [--json]\n\nManages Pony Agent plugin bundles with dual path + SHA-256 trust verification.",
        prog = crate::program_name::program_label(program_name)
    )
}

fn print_plugin_help_stdout(program_name: &str) {
    println!("{}", plugin_help_text(program_name));
}

fn print_plugin_help_stderr(program_name: &str) {
    eprintln!("{}", plugin_help_text(program_name));
}
