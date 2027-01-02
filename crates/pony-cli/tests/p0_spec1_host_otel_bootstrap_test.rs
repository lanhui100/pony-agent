use pony_agent_core::agent::otel;
use pony_agent_core::agent::otel::log::{
    is_console_output_enabled, set_console_output, set_stderr_output, ConsoleOutput,
};
use pony_cli::entry::{install_host_observability, run, HostLogTarget, ObservabilityBootstrap};
use std::sync::Mutex;

static OTEL_TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn b1_install_host_observability_bootstraps_and_shuts_down() {
    let _lock = OTEL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // StderrOnly 宿主面：控制台诊断必须保持开启，防止回退成静默（历史 P0 缺陷）。
    let guard: ObservabilityBootstrap =
        install_host_observability("acp", HostLogTarget::StderrOnly);
    assert_eq!(otel::get_client_surface().as_deref(), Some("acp"));
    assert!(otel::config().is_some(), "bootstrap 后 OTEL config 应已就绪");
    assert!(
        is_console_output_enabled(),
        "StderrOnly 宿主面安装后控制台诊断必须保持开启（走 stderr）"
    );

    drop(guard);
    assert!(otel::config().is_none(), "drop guard 后应完成 shutdown");

    // Standard 宿主面：按 text 口径抑制控制台诊断输出（落盘兜底）。
    let guard: ObservabilityBootstrap =
        install_host_observability("acp", HostLogTarget::Standard);
    assert!(
        !is_console_output_enabled(),
        "Standard 宿主面安装后控制台诊断应被抑制"
    );

    drop(guard);
    assert!(otel::config().is_none(), "drop guard 后应完成 shutdown");

    // 恢复进程级状态，避免污染同进程其它用例。
    set_console_output(ConsoleOutput::Enabled);
    set_stderr_output(false);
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
