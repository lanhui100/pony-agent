use pony_agent_core::agent::otel;
use pony_cli::entry::{install_host_observability, run, ObservabilityBootstrap};
use std::sync::Mutex;

static OTEL_TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn b1_install_host_observability_bootstraps_and_shuts_down() {
    let _lock = OTEL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let guard: ObservabilityBootstrap = install_host_observability("acp", pony_cli::entry::HostLogTarget::StderrOnly);
    assert_eq!(otel::get_client_surface().as_deref(), Some("acp"));
    assert!(otel::config().is_some(), "bootstrap 后 OTEL config 应已就绪");

    drop(guard);
    assert!(otel::config().is_none(), "drop guard 后应完成 shutdown");
}

#[test]
fn b1_host_subcommand_help_returns_zero_without_side_effects() {
    let _lock = OTEL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    otel::shutdown();
    for subcommand in ["acp", "serve", "web"] {
        let args = vec![subcommand.to_string(), "--help".to_string()];
        assert_eq!(
            run("pony", &args),
            0,
            "{subcommand} --help 应零副作用快速返回 0"
        );
        assert!(
            otel::config().is_none(),
            "{subcommand} --help 不得触发 OTEL 初始化"
        );
    }
}
