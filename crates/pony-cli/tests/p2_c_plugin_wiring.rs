//! P2-C 端到端插件生产接线测试：Bundle 安装、路径+SHA-256 双重信任校验、篡改拦截、Sidecar 与桌面 UI 槽位。

use pony_agent_core::agent::plugin_host::bundle::{PluginInstallMode, PluginRegistry, PluginUiPlacement};
use pony_cli::plugin_cli::execute_plugin_cli;
use std::fs;
use std::path::PathBuf;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pony-p2c-{label}-{}", uuid::Uuid::now_v7()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write_valid_bundle(dir: &PathBuf, name: &str) {
    fs::create_dir_all(dir.join("bin")).expect("mkdir bin");
    fs::write(
        dir.join("plugin.json"),
        format!(
            r#"{{
  "apiVersion": "pony-plugin-v1",
  "name": "{name}",
  "version": "1.0.0",
  "capabilities": ["tools"],
  "tools": [{{ "name": "ping", "description": "ping tool" }}]
}}"#
        ),
    )
    .expect("write plugin.json");
    fs::write(dir.join("bin/sidecar.sh"), "#!/bin/sh\necho ok\n").expect("write sidecar");
    fs::write(
        dir.join("bundle.json"),
        r#"{
  "sidecar": {
    "command": "bin/sidecar.sh",
    "args": ["--port", "9191"],
    "healthUrl": "http://127.0.0.1:9191/health",
    "port": 9191,
    "autoStart": true
  },
  "uiSlots": [
    {
      "slotId": "dashboard",
      "title": "Plugin Dashboard",
      "entryUrl": "http://127.0.0.1:9191/ui",
      "placement": "sidebar_panel",
      "sandboxPolicy": "allow-scripts allow-forms"
    }
  ]
}"#,
    )
    .expect("write bundle.json");
}

#[test]
fn p2_c_install_verify_enable_tamper_detection_and_ui_slots() {
    let root = temp_dir("lifecycle");
    let bundle_dir = root.join("my-bundle");
    let reg_dir = root.join("registry");
    write_valid_bundle(&bundle_dir, "demo-plugin");

    let reg = PluginRegistry::in_dir(&reg_dir);
    let rec = reg
        .install_bundle(&bundle_dir, PluginInstallMode::RejectExisting)
        .expect("install valid bundle");
    assert_eq!(rec.name, "demo-plugin");
    assert!(!rec.enabled, "newly installed plugin must default to disabled");
    assert_eq!(rec.manifest_sha256.len(), 64);
    assert!(rec.sidecar_sha256.is_some());

    // Disabled plugin must not expose active UI slots
    assert!(reg.list_active_ui_slots().expect("slots").is_empty());

    // Enable succeeds when trusted, and exposes UI slot
    let enabled = reg.enable_plugin("demo-plugin").expect("enable trusted");
    assert!(enabled.enabled);
    let slots = reg.list_active_ui_slots().expect("active slots");
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].slot_id, "dashboard");
    assert_eq!(slots[0].placement, PluginUiPlacement::SidebarPanel);

    // Tamper with plugin.json post-install -> trust fails closed & active UI slots withheld!
    fs::write(
        bundle_dir.join("plugin.json"),
        r#"{"apiVersion":"pony-plugin-v1","name":"demo-plugin","version":"1.0.1"}"#,
    )
    .expect("tamper plugin.json");

    let check = reg.verify_plugin("demo-plugin").expect("verify");
    assert!(!check.trusted);
    assert!(
        check.reason.as_deref().is_some_and(|r| r.contains("SHA-256 mismatch")),
        "unexpected reason: {:?}",
        check.reason
    );
    assert!(
        reg.list_active_ui_slots().expect("slots after tamper").is_empty(),
        "tampered plugin UI slots must be withheld fail-closed"
    );
    let err = reg
        .enable_plugin("demo-plugin")
        .expect_err("re-enabling tampered plugin must fail closed");
    assert!(err.contains("plugin_trust_violation"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn p2_c_rejects_unsafe_urls_sandbox_escape_and_path_traversal() {
    let root = temp_dir("security");
    let reg = PluginRegistry::in_dir(&root.join("registry"));

    // 1. javascript: entryUrl rejected
    let b1 = root.join("bad-url");
    write_valid_bundle(&b1, "bad-url-plugin");
    fs::write(
        b1.join("bundle.json"),
        r#"{"uiSlots":[{"slotId":"x","title":"X","entryUrl":"javascript:alert(1)","placement":"sidebar_panel"}]}"#,
    )
    .expect("write bad bundle");
    assert!(reg.install_bundle(&b1, PluginInstallMode::RejectExisting).is_err());

    // 2. Path traversal in sidecar.command rejected
    let b2 = root.join("bad-path");
    write_valid_bundle(&b2, "bad-path-plugin");
    fs::write(
        b2.join("bundle.json"),
        r#"{"sidecar":{"command":"../escape.sh"}}"#,
    )
    .expect("write traversal bundle");
    assert!(reg.install_bundle(&b2, PluginInstallMode::RejectExisting).is_err());

    // 3. Unsafe sandboxPolicy combining allow-scripts + allow-same-origin rejected
    let b3 = root.join("bad-sandbox");
    write_valid_bundle(&b3, "bad-sandbox-plugin");
    fs::write(
        b3.join("bundle.json"),
        r#"{"uiSlots":[{"slotId":"x","title":"X","entryUrl":"http://127.0.0.1:8080/ui","placement":"inspector_tab","sandboxPolicy":"allow-scripts allow-same-origin"}]}"#,
    )
    .expect("write bad sandbox");
    assert!(reg.install_bundle(&b3, PluginInstallMode::RejectExisting).is_err());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn p2_c_cli_subcommand_install_list_enable_verify_remove() {
    let root = temp_dir("cli");
    let bundle_dir = root.join("cli-bundle");
    let reg_dir = root.join("registry");
    write_valid_bundle(&bundle_dir, "cli-plugin");

    let r = reg_dir.to_string_lossy().into_owned();
    let b = bundle_dir.to_string_lossy().into_owned();
    let run = |args: &[&str]| -> i32 {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        execute_plugin_cli(&owned)
    };

    assert_eq!(run(&["install", &b, "--registry-dir", &r, "--json"]), 0);
    assert_eq!(run(&["list", "--registry-dir", &r, "--json"]), 0);
    assert_eq!(run(&["verify", "cli-plugin", "--registry-dir", &r, "--json"]), 0);
    assert_eq!(run(&["enable", "cli-plugin", "--registry-dir", &r, "--json"]), 0);
    assert_eq!(run(&["disable", "cli-plugin", "--registry-dir", &r, "--json"]), 0);
    assert_eq!(run(&["remove", "cli-plugin", "--registry-dir", &r, "--json"]), 0);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn p2_c_hardened_url_sandbox_post_install_bundle_drop_and_negative_cli() {
    let root = temp_dir("hardened");
    let reg_dir = root.join("registry");
    let reg = PluginRegistry::in_dir(&reg_dir);

    // 1. Uppercase sandboxPolicy bypass & disallowed token rejected
    let b_upper = root.join("upper-sb");
    write_valid_bundle(&b_upper, "upper-sb");
    fs::write(
        b_upper.join("bundle.json"),
        r#"{"uiSlots":[{"slotId":"s1","title":"T","entryUrl":"http://127.0.0.1:8080/ui","placement":"sidebar_panel","sandboxPolicy":"ALLOW-SCRIPTS ALLOW-SAME-ORIGIN"}]}"#,
    )
    .expect("write");
    assert!(reg.install_bundle(&b_upper, PluginInstallMode::RejectExisting).is_err());

    // 2. Malformed URLs (port overflow, backslash authority, whitespace) rejected
    for bad_url in [
        "http://127.0.0.1:99999/ui",
        "http://127.0.0.1:8080\\evil.com",
        "https://foo bar/baz",
        "https://?x=1",
    ] {
        let b_url = root.join("bad-u");
        let _ = fs::remove_dir_all(&b_url);
        write_valid_bundle(&b_url, "bad-u");
        fs::write(
            b_url.join("bundle.json"),
            serde_json::json!({
                "uiSlots": [{
                    "slotId": "u1",
                    "title": "U",
                    "entryUrl": bad_url,
                    "placement": "sidebar_panel"
                }]
            })
            .to_string(),
        )
        .expect("write");
        assert!(
            reg.install_bundle(&b_url, PluginInstallMode::RejectExisting).is_err(),
            "expected bad URL `{bad_url}` to be rejected"
        );
    }

    // 3. Post-install bundle.json injection when originally absent must fail trust verification
    let b_min = root.join("min-plugin");
    fs::create_dir_all(&b_min).expect("mkdir");
    fs::write(
        b_min.join("plugin.json"),
        r#"{"apiVersion":"pony-plugin-v1","name":"min-plugin","version":"1.0.0"}"#,
    )
    .expect("write plugin.json");
    reg.install_bundle(&b_min, PluginInstallMode::RejectExisting)
        .expect("install minimal");
    assert!(reg.verify_trusted("min-plugin").is_ok());

    fs::write(b_min.join("bundle.json"), "{}").expect("inject bundle.json");
    let check = reg.verify_plugin("min-plugin").expect("verify");
    assert!(!check.trusted);
    assert!(reg.verify_trusted("min-plugin").is_err());

    // 4. Negative CLI exit codes (duplicate install -> 1, verify tampered -> 1, bad flag -> 2, remove unknown -> 1)
    let r = reg_dir.to_string_lossy().into_owned();
    let m = b_min.to_string_lossy().into_owned();
    let run = |args: &[&str]| -> i32 {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        execute_plugin_cli(&owned)
    };
    assert_eq!(run(&["install", &m, "--registry-dir", &r]), 1);
    assert_eq!(run(&["verify", "min-plugin", "--registry-dir", &r]), 1);
    assert_eq!(run(&["remove", "does-not-exist", "--registry-dir", &r]), 1);
    assert_eq!(run(&["list", "--force", "--registry-dir", &r]), 2);
    assert_eq!(run(&["list", "--registry-dir", "--json"]), 2);

    let _ = fs::remove_dir_all(&root);
}
