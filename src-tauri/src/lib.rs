pub use pony_agent_core::agent;
mod blocking_helper;
/// 宿主命令面：按业务域分文件，`lib.rs` 只做装配（B1795831358336 Phase 1）。
mod commands;
mod goal_events;
mod todo_events;
mod goal_resume;
mod platform;
mod tauri_adapter;
/// wave-60 C6（A1 裁决）：注册表需被 `src-tauri/tests/` 直接引用 ⇒ 改 `pub mod`。
pub mod turn_task_registry;

use crate::commands::diagnostics::StreamDebugMetricsState;
use crate::commands::settings::load_app_settings;
use crate::commands::{
    acp, ask, capability, diagnostics, goal, history, host, jobs, model, plan, session, settings,
    system, team, turn, update, workspace,
};
use crate::turn_task_registry::TurnTaskRegistry;
use tauri::Manager;

/// 退出路径的统一 OTel flush 出口（Wave-4 C5 / Wave-4.1 A5 / r2-dim1 attempt 2）：
/// 直接委托 core 单一真源 [`pony_agent_core::agent::otel::flush_on_exit`]（共享 3000ms 有界预算与
/// 全局幂等短路，配合 `otel::shutdown()` 的 100ms 握手等待，总退出阻塞严格受控）。
fn flush_otel_on_exit(stage: &str) {
    pony_agent_core::agent::otel::flush_on_exit(stage);
}

/// 进程级 run-event 处理器（Wave-4 C5 退出拦截）。
///
/// 抽成具名函数而非内联闭包：`run()` 已在代码规模棘轮上（`scripts/file-size-baseline.json`
/// 允许 ≤200 行），而这段退出语义自带 4 行注释——内联会把主装配函数挤出预算。
///
/// 语义（不得改动）：`ExitRequested` 与 `Exit` 两个分支都必须触发**有界** force_flush
/// （硬上限 3000ms，对齐 NFR `observability.exporter_flush_timeout_ms`），保证缓冲区中
/// 尚未发出的 span 在进程退出前完成投递；两条路径幂等，重复触发不得 panic / 死锁。
fn handle_run_event(_app_handle: &tauri::AppHandle, event: tauri::RunEvent) {
    match event {
        tauri::RunEvent::Exit => {
            let diag_dir = pony_agent_core::agent::flight_recorder::default_diagnostics_dir();
            if pony_agent_core::agent::flight_recorder::is_flight_recorder_enabled() {
                let _ = pony_agent_core::agent::flight_recorder::dump_snapshot_to_dir(
                    &diag_dir,
                    "exit",
                    Vec::new(),
                    false,
                );
            }
            flush_otel_on_exit("exit");
            // NFR resource_release：flush 后释放 OTel provider 及其导出 runtime（幂等）。
            pony_agent_core::agent::otel::shutdown();
        }
        // 退出请求（进程可能继续运行，如托盘常驻）同样有界 flush，但不释放 provider。
        tauri::RunEvent::ExitRequested { .. } => flush_otel_on_exit("exit_requested"),
        _ => {}
    }
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        // PA-103: updater/process plugins are registered so the capability permission IDs
        // (updater:allow-check, updater:allow-download-and-install, process:allow-restart)
        // resolve in this build. The tauri.conf.json updater block stays absent until the
        // release-owner gate provisions a real endpoint and public key; the frontend adapter
        // is disabled (SIGNED_UPDATER_ENABLED=false), so the plugin commands are never invoked.
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .manage(
            agent::control_plane::HostControlPlaneBuilder::desktop()
                .with_host_approval_resume()
                .with_default_lease_persistence()
                .with_local_plugins()
                .build(),
        )
        .manage(StreamDebugMetricsState::new())
        .manage(TurnTaskRegistry::with_max_concurrent(3))
        // O1-B：桌面端续轮驱动者继承「该会话最近一次提交的授权模式」（缺省 read_only）。
        .manage(goal_resume::SessionAuthorizationModes::default())
        .setup(|app| {
            setup_desktop_app(app);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            host::health_check,
            host::inspect_host,
            host::load_execution_checkpoint,
            host::load_graph_run_checkpoint,
            turn::run_turn,
            turn::start_graph_run,
            turn::start_graph_run_stream,
            turn::continue_graph_run,
            turn::continue_graph_run_stream,
            turn::resume_graph_run,
            turn::resume_graph_run_stream,
            turn::stop_turn,
            turn::steer_turn,
            turn::stop_graph_run,
            turn::fail_turn_for_watchdog,
            turn::graph_list_ask_waits,
            turn::graph_bind_ask_wait,
            turn::graph_resume_ask,
            ask::ask_list_pending,
            ask::collaboration_mode_get,
            ask::collaboration_mode_set,
            ask::ask_lifecycle_state,
            ask::ask_answer,
            ask::control_list_pending_approvals,
            ask::control_approve_request,
            ask::control_cancel_approval_request,
            ask::ask_cancel,
            ask::ask_expire,
            plan::plan_mode_get,
            plan::plan_mode_set,
            plan::plan_mode_commit,
            plan::plan_mode_review,
            goal::todo_list,
            goal::goal_get,
            goal::goal_budget_lines,
            goal::goal_create,
            goal::goal_update,
            goal::goal_command,
            team::team_get_roster,
            team::team_get_subagent_runs,
            team::team_get_tasks,
            team::team_get_history_agents,
            team::team_claim_task,
            team::team_complete_task,
            team::team_release_task,
            team::team_delete_task,
            team::team_edit_task,
            team::team_reopen_task,
            team::team_reassign_task,
            team::team_create_task,
            team::team_spawn_teammate,
            team::team_send_message,
            team::team_interrupt_agent,
            team::team_drain_settlements,
            team::team_requeue_settlements,
            jobs::job_list,
            jobs::job_output,
            jobs::job_kill,
            history::load_session_runtime_view,
            history::resolve_graph_run_submission_plan,
            history::load_retrieved_context,
            history::load_history_graph,
            history::load_history_cursor,
            history::checkout_history_node,
            history::restore_branch_head,
            history::fork_from_history_node,
            history::switch_history_branch,
            history::delete_session,
            history::compact_session,
            session::list_sessions,
            session::get_agent_state,
            session::session_rename,
            session::session_archive,
            session::session_unarchive,
            workspace::get_workspace_root,
            workspace::import_attachment,
            workspace::import_attachment_from_path,
            workspace::load_attachment_image_data_url,
            workspace::workspace_list,
            workspace::workspace_create,
            workspace::workspace_rename,
            workspace::workspace_delete,
            workspace::authorize_path,
            workspace::revoke_authorization,
            workspace::list_authorizations,
            settings::load_app_settings,
            settings::save_app_settings,
            settings::load_provider_registry,
            settings::save_provider_registry,
            settings::save_provider_registry_without_env_sync,
            settings::fetch_provider_models,
            settings::get_service_api_key,
            settings::set_service_api_key,
            settings::save_delegation_pool,
            model::set_session_model_selection,
            capability::list_available_tools,
            capability::list_capability_sources,
            capability::apply_mcp_source_snapshot,
            capability::mcp_health,
            capability::load_mcp_sources,
            capability::list_capabilities,
            capability::inspect_capability,
            capability::inspect_capability_source,
            capability::list_skills,
            capability::inspect_skill,
            capability::list_installed_plugins,
            capability::list_plugin_ui_slots,
            diagnostics::record_stream_debug_metrics,
            diagnostics::load_stream_debug_metrics,
            diagnostics::append_frontend_trace_events,
            diagnostics::query_frontend_trace_window,
            diagnostics::query_frontend_stall_snapshots,
            diagnostics::clear_frontend_trace_before,
            diagnostics::export_frontend_trace_json,
            diagnostics::export_frontend_trace_chrome_trace,
            diagnostics::get_flight_recorder_status,
            diagnostics::export_flight_recorder_snapshot,
            diagnostics::open_diagnostics_dir,
            system::open_url,
            system::ponysentry_capture,
            system::usage_governance_summary,
            update::fetch_latest_release_manifest,
            acp::acp_list_agents,
            acp::acp_probe_agents,
            acp::acp_delegate_start,
            acp::acp_delegate_cancel
        ])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                // 当用户点击关闭按钮时，拦截默认的关闭销毁行为，隐藏窗口并保持后台/托盘常驻
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .build(tauri::generate_context!())
        .expect("failed to build Pony Agent")
        .run(handle_run_event);
}

fn setup_desktop_app(app: &mut tauri::App) {
    // B130：goal 领域事件 → `goal://*` 宿主事件的唯一装配点。必须在任何 goal
    // 变更发生前完成安装（否则首批 create/update 无事件；UI 只能等 turn 结束再拉）。
    goal_events::install(app.handle().clone());
    todo_events::install(app.handle().clone());
    team::install_settlement_signal_bridge(app.handle().clone());
    if let Some(window) = app.get_webview_window("main") {
        platform::apply_icons(app);
        platform::apply_window_style(&window);
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        // 如需开发时打开 DevTools 调试面板，可解除下行注释或按 F12
        // #[cfg(debug_assertions)]
        // window.open_devtools();
    }
    if let Err(e) = platform::setup_tray(app) {
        eprintln!("[tray-warning] failed to setup tray icon: {e}");
    }

    // 契约 C2（`.dev-team/contract-matrix-subagent-session-view.md`）：
    // 把子代理事件镜像到同一条 Tauri 事件通道，桌面端因此能在「点开子智能体/队友会话」后
    // 与主会话一样实时渲染流式增量（此前 sink 只在自己肚子里攒，界面只能等整轮落盘再拉）。
    // 注册失败不阻塞启动：观察者缺失时事件只是不外发（子会话历史仍可在轮末回放）。
    app.state::<crate::agent::control_plane::HostControlPlane>()
        .with_team_registry(|| {
            pony_agent_core::agent::subagent_runtime::set_subagent_event_observer(
                std::sync::Arc::new(tauri_adapter::TauriTurnEventSink::new(app.handle().clone())),
            );
        });

    // Wave43 D2/D3：provider 进程启动时装配一次（开关只翻转 flag，不重建 provider）。
    // 装配失败必须降级为日志：trace 不可用绝不阻塞主业务启动。
    //
    // Wave-4 C4.2：桌面端结构化日志落盘（追加 + 512KiB 轮转），路径由 app_data_dir 解析；
    // 解析/创建失败只影响落盘，不影响 stdout 与主链路。
    if let Ok(app_data_dir) = app.path().app_data_dir() {
        pony_agent_core::agent::otel::log::set_log_file_path(
            app_data_dir.join("logs").join("pony-agent.log"),
        );
    }

    // Wave-4 C1：配置来源优先级 settings > env > 内置默认（公网端点 https://otel.ponyjob.top）。
    let app_settings = load_app_settings(app.handle().clone());
    // 后端性能飞行记录仪：默认开启（None ⇒ true），后台每 2s 采样并仅在异常时无感落盘。
    pony_agent_core::agent::flight_recorder::set_flight_recorder_enabled(
        app_settings.flight_recorder_enabled.unwrap_or(true),
    );
    pony_agent_core::agent::flight_recorder::start_background_sampler(
        pony_agent_core::agent::flight_recorder::default_diagnostics_dir(),
        || {
            // 当前会话/子代理计数由各路径实时上报，此处保持零锁采样。
            (0u64, 0u64, 0u64, 0u64, 0u64)
        },
    );
    let otel_settings = app_settings.otel_settings_snapshot();
    // wave-51 C1（审计 §4 P0-1）：resource `service.version` 取安装包版本（单一来源：
    // 宿主注入 > env `PONY_OTEL_SERVICE_VERSION` > core crate 版本）。
    let app_version = app.package_info().version.to_string();
    pony_agent_core::agent::otel::set_client_surface("desktop");
    if let Err(err) = pony_agent_core::agent::otel::init_with_service_version(
        pony_agent_core::agent::otel::OtelConfig::from_settings(Some(&otel_settings)),
        Some(app_version.as_str()),
    ) {
        // F4：走统一 JSON 日志面（stdout 单行 JSON），不得新增明文 eprintln 边界。
        pony_agent_core::agent::otel::log::log_json(
            "warn",
            &format!("otel 装配失败，trace 上报已禁用：{err}"),
            None,
        );
    }
}
