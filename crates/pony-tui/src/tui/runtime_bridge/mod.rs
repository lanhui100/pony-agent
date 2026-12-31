//! TUI 运行时桥接子系统（按职责拆分为 turn_sink / bootstrap / control_requests / session_ops / goal_runner）。

mod bootstrap;
mod control_requests;
mod goal_runner;
mod session_ops;
mod turn_sink;

#[cfg(debug_assertions)]
pub use self::bootstrap::audit_ask_bootstrap_enabled;
pub(crate) use self::bootstrap::{run_tui, run_tui_demo_ask, tui_runtime_log_path};
pub use self::control_requests::{
    ApprovalPlan, SuspendedTurnContext, apply_approval_decision, apply_models_discovered,
    approval_continuation_prompt, approval_plan, compose_approval_resume_message,
};
#[cfg(test)]
pub(crate) use self::control_requests::is_ask_user_tool_result_label;
#[cfg(test)]
pub(crate) use self::control_requests::{ASK_NO_PENDING_NOTICE, ASK_TIMED_DEGRADED_NOTICE};
pub(crate) use self::control_requests::{
    ASK_RESUME_CONTINUATION_PROMPT, ask_answer_values, ask_selected_index,
    ASK_MINIMIZED_NOTICE,
    build_approval_resume_turn_input, close_pending_request_overlay,
    degrade_active_ask_to_pending_banner, dispatch_approval_resume,
    sync_collaboration_mode_to_control_plane, recall_pending_ask_overlay,
    report_control_request_error, spawn_model_discovery, PlanReviewAction, plan_review_answer_json, submit_ask_answer_json, submit_ask_answers,
    sync_pending_control_request,
};
pub use self::goal_runner::{
    session_has_pending_host_requests, session_pending_host_request_count,
};
pub(crate) use self::goal_runner::{
    apply_queue_feedback, report_goal_rounds_stopped, resume_goal_rounds_after_host_answer,
    run_goal_rounds, tui_queue_log,
};
#[cfg(test)]
pub(crate) use self::session_ops::enter_subagent_session;
pub(crate) use self::session_ops::{
    active_sub_session_is_background_running, is_turn_loop_in_flight, sync_active_sub_session_detail,
    ArchiveToggle, SelectionReset, apply_archive_plan, apply_harness_mode_switch, apply_plan_mode_switch, archive_command_arg, mode_command_arg,
    enter_selected_agent_session, enter_teammate_session, highlighted_session_id, hydrate_goal_state,
    hydrate_state_from_session, kill_selected_job, open_or_toggle_task_center_tab,
    plan_command_arg, refresh_session_selector, return_to_main_session,
    reveal_task_center_selection, sub_session_notice, sub_session_switch_blocked, switch_session_scope,
    switch_sub_session, task_center_tab_is_agents, task_center_tab_is_jobs,
    toggle_archived_session, workspace_display_label,
};
pub use self::turn_sink::{
    CurrentTurnIdRegistry, DeltaUiPayload, DynamicProviderResolver, TurnLoopInFlightRegistry,
    approve_pending_plan, build_turn_input, resolve_active_provider_id,
    resolve_resumed_workspace_binding, stream_delta_ui_payload, stream_usage_event,
};
pub(crate) use self::turn_sink::{
    CurrentTurnIdGuard, TuiTurnSink, TuiTurnSinkGuard, TurnLoopInFlightGuard,
    get_current_turn_id, handle_approve_command, install_tui_phase_observer_for_session,
    install_tui_retry_observer_for_session, panic_payload_message,
    register_tui_subagent_event_observer_in, SubagentEventObserverGuard, require_turn_session_id, take_all_current_turn_ids,
    take_current_turn_id,
};
#[cfg(test)]
pub(crate) use self::turn_sink::{
    clear_current_turn_id_if_matches, install_tui_retry_observer, set_current_turn_id,
};

#[cfg(test)]
pub(crate) use self::bootstrap::{TUI_RUNTIME_LOG_MAX_BYTES, rotate_runtime_log_if_oversized};
#[cfg(test)]
pub(crate) use self::control_requests::{
    APPROVAL_APPROVED_CONTINUATION_PROMPT, APPROVAL_DENIED_CONTINUATION_PROMPT, ask_answer_json,
    close_stale_pending_request,
};

#[cfg(test)]
pub(crate) use self::session_ops::enter_sub_session_at;

#[cfg(test)]
pub(crate) use turn_sink::register_tui_subagent_event_observer;
