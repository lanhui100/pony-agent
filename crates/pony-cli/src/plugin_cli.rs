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
use serde_json::json;
use std::path::PathBuf;

/// 若首参数为 `plugin`，接管执行并返回退出码；否则返回 `None`。
#[must_use]
pub fn run_plugin_subcommand_if_requested() -> Option<i32> {
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(String::as_str) != Some("plugin") {
        return None;
    }
    Some(execute_plugin_cli(&argv[2..]))
}

/// 可测试的 `ponycli plugin ...` 纯入口（返回退出码，结构化输出走 stdout，错误走 stderr）。
#[must_use]
pub fn execute_plugin_cli(args: &[String]) -> i32 {
    let Some(action) = args.first().map(String::as_str) else {
        print_plugin_help();
        return 2;
    };
    if matches!(action, "-h" | "--help") {
        print_plugin_help();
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
                print_plugin_help();
                return 0;
            }
            "--json" => {
                output_mode = OutputMode::Json;
                i += 1;
            }
            "--force" => {
                install_mode = PluginInstallMode::OverwriteExisting;
                i += 1;
            }
            "--registry-dir" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("[pony-plugin] missing value for --registry-dir");
                    return 2;
                };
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
        "install" => handle_install(&registry, positional.first().copied(), install_mode, output_mode),
        "list" => handle_list(&registry, output_mode),
        "enable" => handle_toggle(&registry, positional.first().copied(), ToggleAction::Enable, output_mode),
        "disable" => handle_toggle(&registry, positional.first().copied(), ToggleAction::Disable, output_mode),
        "verify" => handle_verify(&registry, positional.first().copied(), output_mode),
        "remove" => handle_remove(&registry, positional.first().copied(), output_mode),
        other => {
            eprintln!("[pony-plugin] unknown subcommand `{other}`");
            print_plugin_help();
            2
        }
    }
}

fn handle_install(registry: &PluginRegistry, target: Option<&str>, mode: PluginInstallMode, out: OutputMode) -> i32 {
    let Some(dir) = target else {
        eprintln!("[pony-plugin] usage: ponycli plugin install <bundle-dir> [--force]");
        return 2;
    };
    match registry.install_bundle(&PathBuf::from(dir), mode) {
        Ok(rec) => {
            if out == OutputMode::Json {
                println!("{}", serde_json::to_string(&rec).unwrap_or_default());
            } else {
                println!(
                    "Installed plugin {}@{} (sha256: {})",
                    rec.name, rec.version, rec.manifest_sha256
                );
            }
            0
        }
        Err(err) => {
            eprintln!("[pony-plugin] {err}");
            1
        }
    }
}

fn handle_list(registry: &PluginRegistry, out: OutputMode) -> i32 {
    match registry.list_plugins() {
        Ok(list) => {
            if out == OutputMode::Json {
                println!(
                    "{}",
                    serde_json::to_string(&json!({ "plugins": list })).unwrap_or_default()
                );
            } else if list.is_empty() {
                println!("No plugins installed.");
            } else {
                for rec in list {
                    let state = if rec.enabled { "enabled" } else { "disabled" };
                    println!("{}@{} [{}] {}", rec.name, rec.version, state, rec.canonical_root);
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

fn handle_toggle(registry: &PluginRegistry, target: Option<&str>, action: ToggleAction, out: OutputMode) -> i32 {
    let verb = match action {
        ToggleAction::Enable => "enable",
        ToggleAction::Disable => "disable",
    };
    let Some(name) = target else {
        eprintln!("[pony-plugin] usage: ponycli plugin {verb} <name>");
        return 2;
    };
    let res = match action {
        ToggleAction::Enable => registry.enable_plugin(name),
        ToggleAction::Disable => registry.disable_plugin(name),
    };
    match res {
        Ok(rec) => {
            if out == OutputMode::Json {
                println!("{}", serde_json::to_string(&rec).unwrap_or_default());
            } else {
                println!("Plugin {} is now {}d.", rec.name, verb);
            }
            0
        }
        Err(err) => {
            eprintln!("[pony-plugin] {err}");
            1
        }
    }
}

fn handle_verify(registry: &PluginRegistry, target: Option<&str>, out: OutputMode) -> i32 {
    let Some(name) = target else {
        eprintln!("[pony-plugin] usage: ponycli plugin verify <name>");
        return 2;
    };
    match registry.verify_plugin(name) {
        Ok(res) => {
            if out == OutputMode::Json {
                println!("{}", serde_json::to_string(&res).unwrap_or_default());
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

fn handle_remove(registry: &PluginRegistry, target: Option<&str>, out: OutputMode) -> i32 {
    let Some(name) = target else {
        eprintln!("[pony-plugin] usage: ponycli plugin remove <name>");
        return 2;
    };
    match registry.remove_plugin(name) {
        Ok(removed) => {
            if out == OutputMode::Json {
                println!(
                    "{}",
                    serde_json::to_string(&json!({ "name": name, "removed": removed }))
                        .unwrap_or_default()
                );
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

fn print_plugin_help() {
    eprintln!(
        "Usage: ponycli plugin <install|list|enable|disable|verify|remove> [args] [--registry-dir <dir>] [--json]\n\
         \n\
         Manages Pony Agent plugin bundles with dual path + SHA-256 trust verification."
    );
}
