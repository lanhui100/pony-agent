//! Ctrl+T 任务抽屉的**归属与可见性**（2026-11-22 批次 C）：
//! 1. Jobs 页签只显示**当前会话**的后台任务（契约 B012，`job_list_scoped`）；
//! 2. Agents 页签同时显示 teammate 名册与**活跃 ACP 委派**（`acp_delegate` 运行期可见）。

use super::*;
use pony_agent_core::acp::registry::{ActiveDelegateGuard, DelegateRegistration};
use pony_agent_core::agent::jobs::{
    job_kill_scoped, job_start_scoped, JobKillArgs, JobStartArgs,
};

/// 打开抽屉并切到指定页签（其余状态保持默认空）。
fn drawer_state_on(tab: task_center::TaskCenterTab) -> TuiState {
    let mut state = TuiState {
        task_center: Some(task_center::TaskCenterState::new()),
        ..Default::default()
    };
    state.task_center.as_mut().expect("抽屉已打开").tab = tab;
    state
}

/// 登记一条活跃 ACP 委派（真实注册表，不做 mock；guard 在用例结束自动注销）。
fn register_delegate(host_session_id: Option<&str>, agent_id: &str) -> ActiveDelegateGuard {
    ActiveDelegateGuard::register(DelegateRegistration {
        agent_id: agent_id.to_string(),
        acp_session_id: format!("acp-{agent_id}-session"),
        host_session_id: host_session_id.map(str::to_string),
        cwd: "/tmp".to_string(),
    })
}

#[test]
fn agents_tab_lists_active_acp_delegate_for_current_session() {
    let session = "b270-acp-visible";
    let guard = register_delegate(Some(session), "opencode");

    let mut state = drawer_state_on(task_center::TaskCenterTab::Agents);
    state.session_id = session.to_string();
    state.acp_delegates = acp_delegates_from_runtime(session);
    assert_eq!(state.acp_delegates.len(), 1, "当前会话必须看到自己的 ACP 委派");
    assert_eq!(state.acp_delegates[0].agent_id, "opencode");

    let lines = task_center::content_lines(&state);
    let joined = lines
        .iter()
        .map(|(text, _)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        joined.contains("ACP 委派 · 外部进程"),
        "Agents 页签必须有 ACP 委派分区：{joined}"
    );
    assert!(
        !joined.contains("running"),
        "Agents 页签不得出现英文状态词（改用语义图标）：{joined}"
    );
    assert!(joined.contains("opencode"), "必须显示外部 agent 标识：{joined}");

    drop(guard);
    // 委派结束后（guard drop）同一快照立即消失：页签不残留「跑完还挂着」的条目。
    state.acp_delegates = acp_delegates_from_runtime(session);
    assert!(state.acp_delegates.is_empty(), "委派结束后不得残留");
    let lines = task_center::content_lines(&state);
    assert_eq!(lines.len(), 1, "无委派且无名册 ⇒ 一行空态：{lines:?}");
}

#[test]
fn acp_delegate_of_another_session_is_not_shown() {
    let guard = register_delegate(Some("b270-other-session"), "antigravity");
    let mine = "b270-my-session";
    assert!(
        acp_delegates_from_runtime(mine).is_empty(),
        "别的会话的 ACP 委派不得出现在本会话页签（跨会话可见性也算泄露）"
    );
    // 反例：宿主会话为空的无归属委派同样不串到任意会话。
    let unattributed = register_delegate(None, "opencode");
    assert!(
        acp_delegates_from_runtime(mine).is_empty(),
        "无宿主会话的委派不归任何会话"
    );
    drop(unattributed);
    drop(guard);
}

#[test]
fn jobs_tab_is_scoped_to_current_session() {
    let owner = "b269-jobs-owner";
    let other = "b269-jobs-other";
    // 真实起一个短命后台作业（用 sleep 保证在本用例期间仍 running），结束后显式 kill。
    let started = job_start_scoped(
        JobStartArgs {
            command: "sleep".to_string(),
            args: Some(vec!["5".to_string()]),
            cwd: None,
            timeout_ms: None,
            description: None,
        },
        None,
        Some(owner),
    )
    .expect("测试后台作业必须能启动");
    let job_id = started.job_id.clone();

    let mut state = drawer_state_on(task_center::TaskCenterTab::Jobs);
    state.session_id = owner.to_string();
    jobs_panel::sync_jobs_from_registry(&mut state);
    let view = state.jobs_state.as_ref().expect("同步后必须有作业快照");
    assert!(
        view.jobs.iter().any(|job| job.id == job_id),
        "作业 owner 会话必须能看到自己的后台任务：{view:?}"
    );

    // 换一个会话：同一条作业不可见（B012：非 owner 连存在性都不暴露）。
    state.session_id = other.to_string();
    jobs_panel::sync_jobs_from_registry(&mut state);
    let view = state.jobs_state.as_ref().expect("同步后必须有作业快照");
    assert!(
        !view.jobs.iter().any(|job| job.id == job_id),
        "非 owner 会话不得看到该后台任务：{view:?}"
    );

    // 清场：显式杀作业（失败不 panic，避免泄漏子进程）。
    let _ = job_kill_scoped(
        JobKillArgs {
            job_id,
            reason: Some("test cleanup".to_string()),
        },
        Some(owner),
    );
}

// ---------------------------------------------------------------------------
// 2026-11-25：Agents 分区准确性（伪成员 lead / 子代理 / 纯图标）与 Jobs kill
// ---------------------------------------------------------------------------

/// 伪成员 `lead` 不得出现在抽屉 Agents 页签（它就是宿主主会话）。
#[test]
fn agents_tab_hides_lead_pseudo_member() {
    let mut state = drawer_state_on(task_center::TaskCenterTab::Agents);
    state.agent_roster_state = Some(AgentRosterState::new(vec![
        AgentRosterEntry {
            target: "lead".to_string(),
            name: "Lead".to_string(),
            role: "lead".to_string(),
            status: "running".to_string(),
            pending_inbox: 0,
            driving: true,
            session_id: None,
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
        AgentRosterEntry {
            target: "worker-1".to_string(),
            name: "Ada".to_string(),
            role: "executor".to_string(),
            status: "inactive".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("sess-worker-1".to_string()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
    ]));
    let joined = task_center::content_lines(&state)
        .iter()
        .map(|(text, _)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("Ada"), "队友必须可见：{joined}");
    assert!(!joined.contains("Lead"), "伪成员 lead 不得上屏：{joined}");
    assert!(
        !joined.contains("running") && !joined.contains("inactive"),
        "不得出现英文状态词（改用语义图标）：{joined}"
    );
    assert_eq!(
        task_center::selectable_count(&state),
        1,
        "只有具备会话的队友才可进入"
    );
}

/// 子智能体分区必须展示本会话的 subagent 运行记录，且可被选为进入目标。
#[test]
fn agents_tab_lists_subagent_runs_and_allows_entering() {
    let mut state = drawer_state_on(task_center::TaskCenterTab::Agents);
    state.subagent_runs = vec![SubagentViewRow {
        session_id: "subagent-abc".to_string(),
        description: "梳理调用链".to_string(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::Completed,
        started_at_ms: 0,
        finished_at_ms: None,
        error: None,
        model: None,
    }];
    let joined = task_center::content_lines(&state)
        .iter()
        .map(|(text, _)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("子智能体"), "必须有子智能体分区：{joined}");
    assert!(joined.contains("梳理调用链"), "必须展示中文描述：{joined}");

    let picks = task_center::agent_picks(&state);
    assert_eq!(picks.len(), 1, "子代理必须可被选中：{picks:?}");
    assert_eq!(
        picks[0],
        task_center::AgentPick::Subagent {
            session_id: "subagent-abc".to_string()
        }
    );
    assert_eq!(task_center::selectable_count(&state), 1);
}

/// ACP 委派标注「外部进程 · 不可切入」，且不进入可选序列。
#[test]
fn acp_delegate_is_marked_external_and_not_selectable() {
    let mut state = drawer_state_on(task_center::TaskCenterTab::Agents);
    state.acp_delegates = vec![AcpDelegateRow {
        delegate_id: 7,
        agent_id: "opencode".to_string(),
        acp_session_id: "acp-1".to_string(),
        host_session_id: Some("host".to_string()),
        cwd: "/tmp/project".to_string(),
        started_at_ms: 0,
        description: Some("重构工具链".to_string()),
    }];
    let joined = task_center::content_lines(&state)
        .iter()
        .map(|(text, _)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("重构工具链"), "优先展示中文描述：{joined}");
    assert!(
        joined.contains("外部进程") && joined.contains("不可切入"),
        "必须标注外部进程不可切入：{joined}"
    );
    assert_eq!(
        task_center::selectable_count(&state),
        0,
        "ACP 委派不可被选中进入"
    );
}

/// 无描述时 ACP 行回退 cwd 末段目录名。
#[test]
fn acp_delegate_falls_back_to_cwd_segment() {
    let mut state = drawer_state_on(task_center::TaskCenterTab::Agents);
    state.acp_delegates = vec![AcpDelegateRow {
        delegate_id: 8,
        agent_id: "antigravity".to_string(),
        acp_session_id: "acp-2".to_string(),
        host_session_id: Some("host".to_string()),
        cwd: "/home/dm/projects/pony".to_string(),
        started_at_ms: 0,
        description: None,
    }];
    let joined = task_center::content_lines(&state)
        .iter()
        .map(|(text, _)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("pony"), "无描述时回退 cwd 末段：{joined}");
    assert!(!joined.contains("/home/dm"), "不得展示完整路径：{joined}");
}

/// Jobs 页签：优先中文描述，且不得出现 pid / owned / promoted / 英文状态词。
#[test]
fn jobs_tab_prefers_description_and_hides_internal_fields() {
    let mut state = drawer_state_on(task_center::TaskCenterTab::Jobs);
    state.jobs_state = Some(jobs_panel::JobsViewState {
        jobs: vec![jobs_panel::JobViewRow {
            id: "job-desc".to_string(),
            command: "npm run build -- --watch --mode development".to_string(),
            description: Some("构建前端产物".to_string()),
            status: jobs_panel::JobStatus::Running,
            started_at: 0,
            ended_at: None,
        }],
    });
    let joined = task_center::content_lines(&state)
        .iter()
        .map(|(text, _)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("构建前端产物"), "必须优先展示中文描述：{joined}");
    for forbidden in ["pid", "owned", "promoted", "running"] {
        assert!(
            !joined.contains(forbidden),
            "不得展示内部字段 {forbidden:?}：{joined}"
        );
    }
    assert!(
        !joined.contains("npm run build"),
        "有描述时不得再摊原始命令：{joined}"
    );
}

/// Jobs 页签：无描述时回退精简命令，并在运行中显示底部终止提示。
#[test]
fn jobs_tab_falls_back_to_compact_command_and_shows_kill_hint() {
    let mut state = drawer_state_on(task_center::TaskCenterTab::Jobs);
    state.jobs_state = Some(jobs_panel::JobsViewState {
        jobs: vec![jobs_panel::JobViewRow {
            id: "job-cmd".to_string(),
            command: "cargo   test\n  --all".to_string(),
            description: None,
            status: jobs_panel::JobStatus::Running,
            started_at: 0,
            ended_at: None,
        }],
    });
    let joined = task_center::content_lines(&state)
        .iter()
        .map(|(text, _)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("cargo test --all"), "命令必须单行化：{joined}");
    assert!(
        joined.contains("x / Ctrl+K 终止后台任务"),
        "有运行中作业时必须给终止提示：{joined}"
    );
}

#[cfg(windows)]
fn long_sleep_args() -> (String, Vec<String>) {
    (
        "cmd".to_string(),
        vec!["/C".to_string(), "ping -n 6 127.0.0.1 >nul".to_string()],
    )
}

#[cfg(not(windows))]
fn long_sleep_args() -> (String, Vec<String>) {
    ("sleep".to_string(), vec!["5".to_string()])
}

/// 进程级无归属作业（`owner = None`）与空白 `session_id` 不得串入具体会话的 Jobs 页签；
/// 同时内部无作用域直调 `job_list` 仍可看到无归属作业。
#[test]
fn jobs_tab_hides_unowned_jobs_and_blank_session_caller() {
    use pony_agent_core::agent::jobs::{job_kill, job_list, JobListArgs};

    let owner = "b269-jobs-strict-owner";
    let other = "b269-jobs-strict-other";
    let (cmd, args) = long_sleep_args();

    let unowned = job_start_scoped(
        JobStartArgs {
            command: cmd.clone(),
            args: Some(args.clone()),
            cwd: None,
            timeout_ms: None,
            description: Some("无归属测试任务".to_string()),
        },
        None,
        None,
    )
    .expect("无归属测试后台作业必须能启动");

    let owned = job_start_scoped(
        JobStartArgs {
            command: cmd,
            args: Some(args),
            cwd: None,
            timeout_ms: None,
            description: Some("当前会话专属任务".to_string()),
        },
        None,
        Some(owner),
    )
    .expect("归属测试后台作业必须能启动");

    let mut state = drawer_state_on(task_center::TaskCenterTab::Jobs);

    // 1) owner 会话：只见自己归属的作业，不见无归属作业。
    state.session_id = owner.to_string();
    jobs_panel::sync_jobs_from_registry(&mut state);
    let view = state.jobs_state.as_ref().expect("同步后必须有作业快照");
    assert!(
        view.jobs.iter().any(|job| job.id == owned.job_id),
        "owner 会话必须看到自己的后台任务：{view:?}"
    );
    assert!(
        !view.jobs.iter().any(|job| job.id == unowned.job_id),
        "无归属作业（owner=None）不得串入具体会话的 Jobs 页签：{view:?}"
    );

    // 2) 其他会话：既不见 owner 作业，也不见无归属作业。
    state.session_id = other.to_string();
    jobs_panel::sync_jobs_from_registry(&mut state);
    let view = state.jobs_state.as_ref().expect("同步后必须有作业快照");
    assert!(
        !view.jobs.iter().any(|job| job.id == owned.job_id || job.id == unowned.job_id),
        "其他会话不得看到归属他人的或无归属的作业：{view:?}"
    );

    // 3) 空白 session_id：fail-closed 返回空列表。
    state.session_id = "   ".to_string();
    jobs_panel::sync_jobs_from_registry(&mut state);
    let view = state.jobs_state.as_ref().expect("同步后必须有作业快照");
    assert!(
        view.jobs.is_empty(),
        "空白 session_id 必须 fail-closed 返回空列表：{view:?}"
    );

    // 4) 内部无作用域直调 `job_list`：仍保留全量语义（可见无归属作业）。
    let unscoped = job_list(JobListArgs {}).expect("job_list 必须成功");
    assert!(
        unscoped.jobs.iter().any(|job| job.job_id == unowned.job_id),
        "无作用域 job_list 仍应能看到无归属作业"
    );

    let _ = job_kill(JobKillArgs {
        job_id: unowned.job_id,
        reason: Some("test cleanup".to_string()),
    });
    let _ = job_kill_scoped(
        JobKillArgs {
            job_id: owned.job_id,
            reason: Some("test cleanup".to_string()),
        },
        Some(owner),
    );
}

/// 切换会话（`reset_session_scope` / `clear_messages`）必须清掉旧会话的 `jobs_state` /
/// `task_glance` / `last_glance_sync`，且打开抽屉 `sync_drawer_sources` 时立即同步新会话 jobs。
#[test]
fn reset_session_scope_clears_jobs_state_and_drawer_sync_refreshes_jobs() {
    let session_a = "jobs-reset-session-a";
    let session_b = "jobs-reset-session-b";
    let (cmd, args) = long_sleep_args();

    let job_a = job_start_scoped(
        JobStartArgs {
            command: cmd.clone(),
            args: Some(args.clone()),
            cwd: None,
            timeout_ms: None,
            description: Some("会话A后台任务".to_string()),
        },
        None,
        Some(session_a),
    )
    .expect("会话 A 测试作业必须启动");
    let job_b = job_start_scoped(
        JobStartArgs {
            command: cmd,
            args: Some(args),
            cwd: None,
            timeout_ms: None,
            description: Some("会话B后台任务".to_string()),
        },
        None,
        Some(session_b),
    )
    .expect("会话 B 测试作业必须启动");

    let mut state = drawer_state_on(task_center::TaskCenterTab::Jobs);
    state.session_id = session_a.to_string();
    jobs_panel::sync_jobs_from_registry(&mut state);
    state.task_glance.agents_running = 2;
    state.last_glance_sync = Some(std::time::Instant::now());
    assert!(
        state
            .jobs_state
            .as_ref()
            .is_some_and(|view| view.jobs.iter().any(|job| job.id == job_a.job_id)),
        "前置条件：会话 A 快照必须包含 job_a"
    );

    // 切到会话 B 并复位作用域：旧快照与节流锚点必须全部清空。
    state.session_id = session_b.to_string();
    state.reset_session_scope();
    assert!(state.jobs_state.is_none(), "reset_session_scope 必须清空 jobs_state");
    assert_eq!(
        state.task_glance,
        TaskGlance::default(),
        "reset_session_scope 必须清空 task_glance"
    );
    assert!(
        state.last_glance_sync.is_none(),
        "reset_session_scope 必须清空 last_glance_sync"
    );

    // 立刻打开抽屉触发 sync_drawer_sources：必须马上只看到会话 B 的作业，不含会话 A。
    let runtime = pony_agent_core::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(pony_test_support::memory_only_session_store())
        .build();
    let control_plane = HostControlPlaneBuilder::new().runtime(runtime).build();
    projection::sync_drawer_sources(&mut state, &control_plane);
    let view = state
        .jobs_state
        .as_ref()
        .expect("sync_drawer_sources 必须同步填充 jobs_state");
    assert!(
        view.jobs.iter().any(|job| job.id == job_b.job_id),
        "sync_drawer_sources 必须立即呈现会话 B 的作业：{view:?}"
    );
    assert!(
        !view.jobs.iter().any(|job| job.id == job_a.job_id),
        "sync_drawer_sources 后不得残留会话 A 的作业：{view:?}"
    );

    // 另一换会话入口 clear_messages 也必须清空 jobs_state / task_glance / last_glance_sync。
    state.task_glance.team_open = 1;
    state.last_glance_sync = Some(std::time::Instant::now());
    state.clear_messages();
    assert!(state.jobs_state.is_none(), "clear_messages 必须清空 jobs_state");
    assert_eq!(
        state.task_glance,
        TaskGlance::default(),
        "clear_messages 必须清空 task_glance"
    );
    assert!(
        state.last_glance_sync.is_none(),
        "clear_messages 必须清空 last_glance_sync"
    );

    let _ = job_kill_scoped(
        JobKillArgs {
            job_id: job_a.job_id,
            reason: Some("test cleanup".to_string()),
        },
        Some(session_a),
    );
    let _ = job_kill_scoped(
        JobKillArgs {
            job_id: job_b.job_id,
            reason: Some("test cleanup".to_string()),
        },
        Some(session_b),
    );
}

#[test]
fn jobs_detail_overlay_opens_and_reads_output_for_owned_job() {
    let session = "phase1-job-detail-owned";
    let started = job_start_scoped(
        JobStartArgs {
            command: "sh".to_string(),
            args: Some(vec!["-c".to_string(), "echo hello-job-detail-output".to_string()]),
            cwd: None,
            timeout_ms: Some(5_000),
            description: Some("打印详情测试输出".to_string()),
        },
        None,
        Some(session),
    )
    .expect("启动测试后台作业必须成功");

    // 等待短命令输出落入环形缓冲
    std::thread::sleep(std::time::Duration::from_millis(120));

    let mut state = drawer_state_on(task_center::TaskCenterTab::Jobs);
    state.session_id = session.to_string();
    jobs_panel::sync_jobs_from_registry(&mut state);
    assert!(
        state
            .jobs_state
            .as_ref()
            .is_some_and(|view| !view.jobs.is_empty()),
        "本会话作业必须可见"
    );

    let opened = jobs_panel::open_selected_job_detail(&mut state);
    assert!(opened, "选中作业应能打开详情覆盖层");
    assert_eq!(state.mode, InteractionMode::JobDetail);
    assert!(
        queue::is_modal_mode(&state.mode),
        "JobDetail 必须被判为模态（吞键、不派发队列消息）"
    );

    jobs_panel::refresh_job_detail(&mut state);
    let lines = jobs_panel::detail_render_lines(&state);
    let joined = lines.join("\n");
    assert!(joined.contains("sh -c echo hello-job-detail-output") || joined.contains("hello-job-detail-output"), "{joined}");
    assert!(joined.contains("hello-job-detail-output"), "{joined}");

    // 清理作业
    let _ = job_kill_scoped(
        JobKillArgs {
            job_id: started.job_id,
            reason: Some("test cleanup".to_string()),
        },
        Some(session),
    );
}

#[test]
fn jobs_detail_overlay_blocks_cross_session_access_b012() {
    let owner = "phase1-job-owner-a";
    let other = "phase1-job-other-b";
    let started = job_start_scoped(
        JobStartArgs {
            command: "sh".to_string(),
            args: Some(vec!["-c".to_string(), "echo secret-job-output".to_string()]),
            cwd: None,
            timeout_ms: Some(5_000),
            description: Some("私有作业".to_string()),
        },
        None,
        Some(owner),
    )
    .expect("启动测试后台作业必须成功");

    let mut state = drawer_state_on(task_center::TaskCenterTab::Jobs);
    state.session_id = other.to_string();
    // 即使手工构造了假视图行，open_selected_job_detail 也必须被 B012 拦截
    state.jobs_state = Some(jobs_panel::JobsViewState {
        jobs: vec![jobs_panel::JobViewRow {
            id: started.job_id.clone(),
            command: "echo secret-job-output".to_string(),
            description: Some("私有作业".to_string()),
            status: jobs_panel::JobStatus::Running,
            started_at: 1,
            ended_at: None,
        }],
    });

    let opened = jobs_panel::open_selected_job_detail(&mut state);
    assert!(!opened, "跨会话不得打开他人作业详情");
    assert_eq!(state.mode, InteractionMode::Normal);
    assert!(state.job_detail.is_none());
    assert!(
        !state.status_text.contains("secret-job-output"),
        "拒绝提示不得泄露作业输出"
    );

    let _ = job_kill_scoped(
        JobKillArgs {
            job_id: started.job_id,
            reason: Some("test cleanup".to_string()),
        },
        Some(owner),
    );
}

#[test]
fn jobs_detail_reset_and_large_output_render_do_not_overflow() {
    let mut state = drawer_state_on(task_center::TaskCenterTab::Jobs);
    state.mode = InteractionMode::JobDetail;
    let mut large_detail = jobs_panel::JobDetailState::new(
        "job-large".to_string(),
        "yes".to_string(),
        Some("超长输出防溢出测试".to_string()),
        jobs_panel::JobStatus::Completed,
        1,
        Some(0),
        140_000,
    );
    large_detail.append_output(&"a\n".repeat(70_000));
    state.job_detail = Some(large_detail);

    let backend = ratatui::backend::TestBackend::new(16, 20);
    let mut terminal = ratatui::Terminal::new(backend).expect("创建测试终端");
    terminal
        .draw(|f| {
            let area = f.area();
            jobs_panel::render_detail(f, area, &mut state);
        })
        .expect("超长输出与窄终端渲染不得 panic");

    jobs_panel::scroll_job_detail(&mut state, -5);
    assert!(
        !state.job_detail.as_ref().expect("detail").follow_tail,
        "向上滚动必须关闭 follow_tail"
    );

    state.reset_session_scope();
    assert_eq!(state.mode, InteractionMode::Normal);
    assert!(state.job_detail.is_none());
}

#[test]
fn task_center_hit_map_maps_tabs_and_wrapped_job_rows() {
    let mut state = drawer_state_on(task_center::TaskCenterTab::Jobs);
    state.jobs_state = Some(jobs_panel::JobsViewState {
        jobs: vec![
            jobs_panel::JobViewRow {
                id: "job-1".to_string(),
                command: "cargo test --workspace --all-targets".to_string(),
                description: Some("第一条比较长的后台任务描述用于触发窄宽度自动折行验证".to_string()),
                status: jobs_panel::JobStatus::Running,
                started_at: 1,
                ended_at: None,
            },
            jobs_panel::JobViewRow {
                id: "job-2".to_string(),
                command: "npm run build".to_string(),
                description: Some("第二条后台任务".to_string()),
                status: jobs_panel::JobStatus::Completed,
                started_at: 2,
                ended_at: None,
            },
        ],
    });

    let backend = ratatui::backend::TestBackend::new(40, 14);
    let mut terminal = ratatui::Terminal::new(backend).expect("创建测试终端");
    let mut captured = None;
    terminal
        .draw(|f| {
            let rect = ratatui::layout::Rect {
                x: 0,
                y: 2,
                width: 40,
                height: 10,
            };
            captured = task_center::render_with_hit_map(f, rect, &state);
        })
        .expect("渲染抽屉不得 panic");

    let hit_map = captured.expect("应产出命中表");
    assert_eq!(hit_map.tabs.len(), 4, "4 个页签均应有命中区间");
    for &(tab, x_start, x_end) in &hit_map.tabs {
        assert!(x_end > x_start);
        assert_eq!(
            task_center::hit_test(&hit_map, x_start, hit_map.tab_row_y),
            Some(task_center::TaskCenterClickHit::Tab(tab))
        );
    }

    // 抽屉外返回 None
    assert_eq!(task_center::hit_test(&hit_map, 5, 0), None);
    // 统计行（内容第 0 行）不是可选行，返回 InsideDrawer
    assert_eq!(
        task_center::hit_test(&hit_map, 5, hit_map.rect.y + 3),
        Some(task_center::TaskCenterClickHit::InsideDrawer)
    );
    // 两条作业均在 row_picks 中有映射（第一条折行后至少占 >=1 行，第二条映射到 pick 1）
    let job0_rows: Vec<u16> = hit_map
        .row_picks
        .iter()
        .filter_map(|&(y, idx)| (idx == 0).then_some(y))
        .collect();
    let job1_rows: Vec<u16> = hit_map
        .row_picks
        .iter()
        .filter_map(|&(y, idx)| (idx == 1).then_some(y))
        .collect();
    assert!(!job0_rows.is_empty(), "作业 0 应有可见行映射");
    assert!(!job1_rows.is_empty(), "作业 1 应有可见行映射");
    for y in job0_rows {
        assert_eq!(
            task_center::hit_test(&hit_map, 5, y),
            Some(task_center::TaskCenterClickHit::Row(0))
        );
    }
    for y in job1_rows {
        assert_eq!(
            task_center::hit_test(&hit_map, 5, y),
            Some(task_center::TaskCenterClickHit::Row(1))
        );
    }
}

#[test]
fn task_center_hit_map_maps_agents_teammates_and_subagents_and_skips_acp() {
    let mut state = drawer_state_on(task_center::TaskCenterTab::Agents);
    state.agent_roster_state = Some(AgentRosterState::new(vec![
        AgentRosterEntry {
            target: "worker-a".to_string(),
            name: "Worker A".to_string(),
            role: "coder".to_string(),
            status: "running".to_string(),
            driving: true,
            pending_inbox: 0,
            session_id: Some("teammate-a".to_string()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
        AgentRosterEntry {
            target: "worker-b".to_string(),
            name: "Worker B".to_string(),
            role: "tester".to_string(),
            status: "provisioning".to_string(),
            driving: false,
            pending_inbox: 0,
            session_id: None,
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
    ]));
    state.subagent_runs = vec![SubagentViewRow {
        session_id: "subagent-1".to_string(),
        description: "分析构建日志".to_string(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::Running,
        started_at_ms: 0,
        finished_at_ms: None,
        error: None,
        model: None,
    }];
    state.acp_delegates = vec![AcpDelegateRow {
        delegate_id: 1,
        agent_id: "opencode".to_string(),
        acp_session_id: "acp-1".to_string(),
        host_session_id: Some("host-1".to_string()),
        cwd: "/tmp/demo".to_string(),
        started_at_ms: 0,
        description: Some("外部代理".to_string()),
    }];

    let backend = ratatui::backend::TestBackend::new(80, 16);
    let mut terminal = ratatui::Terminal::new(backend).expect("创建测试终端");
    let mut captured = None;
    terminal
        .draw(|f| {
            let rect = ratatui::layout::Rect {
                x: 0,
                y: 0,
                width: 80,
                height: 14,
            };
            captured = task_center::render_with_hit_map(f, rect, &state);
        })
        .expect("渲染抽屉不得 panic");

    let hit_map = captured.expect("应产出命中表");
    let unique_picks: Vec<usize> = hit_map.row_picks.iter().map(|&(_, idx)| idx).collect();
    // 只有 worker-a (pick 0) 和 subagent-1 (pick 1) 可选；worker-b (无 session_id) 与 ACP 均不可选
    assert_eq!(unique_picks, vec![0, 1]);
}

#[test]
fn task_center_hit_map_scroll_and_lifecycle_invalidation() {
    let mut state = drawer_state_on(task_center::TaskCenterTab::Jobs);
    state.jobs_state = Some(jobs_panel::JobsViewState {
        jobs: (0..4)
            .map(|i| jobs_panel::JobViewRow {
                id: format!("job-{i}"),
                command: format!("echo job-{i}"),
                description: Some(format!("任务 {i}")),
                status: jobs_panel::JobStatus::Completed,
                started_at: 1,
                ended_at: None,
            })
            .collect(),
    });
    state.task_center.as_mut().expect("drawer").scroll = 2;

    let backend = ratatui::backend::TestBackend::new(60, 12);
    let mut terminal = ratatui::Terminal::new(backend).expect("创建测试终端");
    let mut captured = None;
    terminal
        .draw(|f| {
            let rect = ratatui::layout::Rect {
                x: 0,
                y: 0,
                width: 60,
                height: 8,
            };
            captured = task_center::render_with_hit_map(f, rect, &state);
        })
        .expect("渲染不得 panic");

    let hit_map = captured.expect("应产出命中表");
    assert_eq!(hit_map.tab, task_center::TaskCenterTab::Jobs);
    // 逻辑行 0 为统计行、1 为 job-0、2 为 job-1；scroll=2 后首条可见内容行为 job-1 (pick 1)
    assert_eq!(hit_map.row_picks.first(), Some(&(3, 1)));

    state.last_drawer_hit_map = Some(hit_map);
    state.invalidate_render_cache();
    assert!(state.last_drawer_hit_map.is_none());

    state.last_drawer_hit_map = Some(task_center::TaskCenterHitMap {
        tab: task_center::TaskCenterTab::Jobs,
        rect: ratatui::layout::Rect::new(0, 0, 10, 5),
        tab_row_y: 1,
        tabs: Vec::new(),
        row_picks: Vec::new(),
    });
    state.toggle_task_center();
    assert!(state.task_center.is_none());
    assert!(state.last_drawer_hit_map.is_none());

    state.toggle_task_center();
    state.last_drawer_hit_map = Some(task_center::TaskCenterHitMap {
        tab: task_center::TaskCenterTab::Goal,
        rect: ratatui::layout::Rect::new(0, 0, 10, 5),
        tab_row_y: 1,
        tabs: Vec::new(),
        row_picks: Vec::new(),
    });
    state.clear_messages();
    assert!(state.task_center.is_none());
    assert!(state.last_drawer_hit_map.is_none());
    assert!(queue::is_modal_mode(&InteractionMode::Rewind));
}

fn dump_terminal_buf(buf: &ratatui::buffer::Buffer) -> String {
    let mut out = String::new();
    for y in 0..buf.area.height {
        let mut x = 0;
        while x < buf.area.width {
            let sym = buf[(x, y)].symbol();
            out.push_str(sym);
            let w = u16::try_from(str_width(sym)).unwrap_or(1).max(1);
            x = x.saturating_add(w);
        }
        out.push('\n');
    }
    out
}

#[test]
fn jobs_detail_sanitizes_ansi_dcs_nf_c1_bidi_cr_clear_and_tabs() {
    let raw = "\x1b[32mPASS\x1b[0m\tunit\r\nDownloading 10%\rDownloading 50%\rDownloading 100%\r\x1b[K\n\x1b]0;title\x07\x1bPtmux;payload\x1b\\\x1b(B\u{009B}31m\u{202E}clean\n";
    let lines = jobs_panel::sanitize_job_output_lines(raw);
    assert_eq!(lines, vec!["PASS    unit", "Downloading 100%", "clean"]);

    // Header 文本也必须清洗转义序列
    let injected = jobs_panel::strip_ansi_and_controls("cmd \x1b]52;c;YQ==\x07\x1b[31m--flag");
    assert_eq!(injected, "cmd --flag");
}

#[test]
fn jobs_detail_keeps_fixed_header_visible_and_preserves_pause_on_wrap_toggle() {
    let mut state = drawer_state_on(task_center::TaskCenterTab::Jobs);
    state.mode = InteractionMode::JobDetail;
    state.is_streaming = true;
    let body = (1..=80)
        .map(|i| format!("log-line-{i:03} {}", "x".repeat(120)))
        .collect::<Vec<_>>()
        .join("\n");
    let mut detail = jobs_panel::JobDetailState::new(
        "job-sticky".to_string(),
        "cargo test --workspace".to_string(),
        Some("全量回归测试".to_string()),
        jobs_panel::JobStatus::Completed,
        1,
        Some(0),
        1000,
    );
    detail.append_output(&body);
    state.job_detail = Some(detail);

    let backend = ratatui::backend::TestBackend::new(100, 24);
    let mut terminal = ratatui::Terminal::new(backend).expect("创建测试终端");
    terminal
        .draw(|f| jobs_panel::render_detail(f, f.area(), &mut state))
        .expect("渲染三段式详情覆盖层");

    let screen = dump_terminal_buf(terminal.backend().buffer());
    assert!(screen.contains("全量回归测试"), "顶栏标题必须固定可见: {screen}");
    assert!(screen.contains("exit 0"), "顶栏退出码必须固定可见: {screen}");
    assert!(screen.contains("cargo test --workspace"), "固定命令区必须不被日志滚走: {screen}");
    assert!(screen.contains("log-line-080"), "follow_tail 开启时底部最新日志必须可见: {screen}");
    assert!(screen.contains("● 跟随"), "底部 Footer 必须显示跟随状态: {screen}");

    // 鼠标滚轮向上滚动应路由至 JobDetail（暂停 follow_tail），且不穿透滚动主聊天区
    state.scroll_offset = 0;
    crate::tui::event_loop::route_scroll_wheel(&mut state, -3);
    assert_eq!(state.scroll_offset, 0, "JobDetail 下滚轮不得穿透主聊天区");
    assert!(
        !state.job_detail.as_ref().expect("detail").follow_tail,
        "滚轮向上必须暂停 follow_tail"
    );

    // 暂停跟随态下按 w 切到 NoWrap（总视觉行数骤减），绝不可意外重开 follow_tail
    jobs_panel::toggle_job_detail_wrap(&mut state);
    terminal
        .draw(|f| jobs_panel::render_detail(f, f.area(), &mut state))
        .expect("渲染不折行暂停态");
    assert!(
        !state.job_detail.as_ref().expect("detail").follow_tail,
        "切换折行模式不得意外重开 follow_tail"
    );
    let screen2 = dump_terminal_buf(terminal.backend().buffer());
    assert!(screen2.contains("暂停(G回底)"), "Footer 必须保持暂停跟随: {screen2}");
    assert!(screen2.contains("不折行"), "Footer 必须显示不折行标识: {screen2}");

    // 流式态下写入本地反馈（如 c 复制）必须在弹窗 Footer 直接可见
    jobs_panel::set_job_detail_notice(&mut state, "已复制后台任务输出到剪贴板");
    terminal
        .draw(|f| jobs_panel::render_detail(f, f.area(), &mut state))
        .expect("渲染本地反馈");
    let screen3 = dump_terminal_buf(terminal.backend().buffer());
    assert!(
        screen3.contains("已复制后台任务输出到剪贴板"),
        "流式态下复制反馈必须在弹窗 Footer 内可见: {screen3}"
    );
}

#[test]
fn jobs_detail_command_expand_collapse_hints_empty_count_and_copy_cap() {
    let mut state = drawer_state_on(task_center::TaskCenterTab::Jobs);
    state.mode = InteractionMode::JobDetail;
    let long_cmd = (1..=8)
        .map(|i| format!("echo step-{i}-very-long-argument-segment"))
        .collect::<Vec<_>>()
        .join("\n");
    state.job_detail = Some(jobs_panel::JobDetailState::new(
        "job-cmd".to_string(),
        long_cmd,
        Some("多行长命令".to_string()),
        jobs_panel::JobStatus::Completed,
        1,
        Some(0),
        0,
    ));

    let backend = ratatui::backend::TestBackend::new(90, 22);
    let mut terminal = ratatui::Terminal::new(backend).expect("创建测试终端");
    terminal
        .draw(|f| jobs_panel::render_detail(f, f.area(), &mut state))
        .expect("渲染折叠长命令与空输出");
    let folded = dump_terminal_buf(terminal.backend().buffer());
    assert!(folded.contains("(e 展开)"), "折叠态必须提示 (e 展开): {folded}");
    assert!(folded.contains("0-0/0"), "空输出 Footer 行数必须为 0-0/0: {folded}");

    jobs_panel::toggle_job_detail_command_expand(&mut state);
    terminal
        .draw(|f| jobs_panel::render_detail(f, f.area(), &mut state))
        .expect("渲染展开长命令");
    let expanded = dump_terminal_buf(terminal.backend().buffer());
    assert!(expanded.contains("(e 收起)"), "展开态必须提示 (e 收起) 而非 (e 展开): {expanded}");
    assert!(!expanded.contains("(e 展开)"), "展开态不得出现 (e 展开): {expanded}");

    // 超过 1MB 输出时，detail_copy_payload 必须截断至 <= 1MB 并给出截断提示
    if let Some(detail) = state.job_detail.as_mut() {
        detail.append_output(&"中".repeat(450_000));
    }
    let (payload, notice) = jobs_panel::detail_copy_payload(&state).expect("应生成复制负载");
    assert!(payload.len() <= jobs_panel::JOB_DETAIL_COPY_MAX_BYTES);
    assert!(notice.contains("1MB"), "超限复制必须提示仅复制最新 1MB: {notice}");
}

#[test]
fn jobs_detail_shell_style_header_pid_prompt_and_frozen_elapsed() {
    let mut state = drawer_state_on(task_center::TaskCenterTab::Jobs);
    state.mode = InteractionMode::JobDetail;
    let detail = jobs_panel::JobDetailState::new(
        "job-shell-p0".to_string(),
        "cargo test -p pony-tui".to_string(),
        Some("终端样式验证".to_string()),
        jobs_panel::JobStatus::Running,
        1_000,
        None,
        0,
    )
    .with_process_meta(42_198, Some("owned".to_string()));
    state.job_detail = Some(detail);

    let backend = ratatui::backend::TestBackend::new(110, 20);
    let mut terminal = ratatui::Terminal::new(backend).expect("创建测试终端");
    terminal
        .draw(|f| jobs_panel::render_detail(f, f.area(), &mut state))
        .expect("渲染运行态 Shell 详情");
    let running_screen = dump_terminal_buf(terminal.backend().buffer());
    assert!(running_screen.contains("❯ 终端样式验证"), "顶栏应采用 Shell 提示符标题: {running_screen}");
    assert!(running_screen.contains("pid 42198"), "顶栏应展示进程 PID: {running_screen}");
    assert!(running_screen.contains("$ cargo test -p pony-tui"), "命令区应采用 $ 提示符样式: {running_screen}");
    assert!(running_screen.contains("等待进程输出"), "运行态空输出应提示等待进程输出: {running_screen}");

    // 模拟任务结束后保留最终耗时
    if let Some(d) = state.job_detail.as_mut() {
        d.status = jobs_panel::JobStatus::Completed;
        d.exit_code = Some(0);
        d.finished_at = Some(1_045);
    }
    terminal
        .draw(|f| jobs_panel::render_detail(f, f.area(), &mut state))
        .expect("渲染结束态 Shell 详情");
    let done_screen = dump_terminal_buf(terminal.backend().buffer());
    assert!(done_screen.contains("45s"), "结束态应保留最终耗时: {done_screen}");
    assert!(done_screen.contains("exit 0"), "结束态应显示退出码: {done_screen}");
}

#[test]
fn jobs_detail_p1_safe_sgr_search_line_numbers_and_horizontal_pan() {
    // 1) 白名单 SGR 解析：保留色彩与粗体，正确跳过 256 色参数，剥离 OSC/DCS/Bidi/清屏
    let raw = "\x1b[1;32mPASS\x1b[0m \x1b[38;5;196mhot\x1b[0m\n\x1b]0;evil\x07\x1b[2J\u{202E}\x1b[31mERROR\x1b[0m: timeout\n";
    let styled = jobs_panel::sanitize_job_output_styled_lines(raw);
    assert_eq!(styled.len(), 2);
    assert_eq!(styled[0][0].text, "PASS");
    assert!(styled[0][0].style.fg.is_some());
    assert_eq!(styled[0][0].style.modifiers & 1, 1);
    let plain_line1: String = styled[1].iter().map(|s| s.text.as_str()).collect();
    assert_eq!(plain_line1, "ERROR: timeout");

    // 2) TUI 行号、不折行横向平移、以及日志内搜索跳转
    let mut state = drawer_state_on(task_center::TaskCenterTab::Jobs);
    state.mode = InteractionMode::JobDetail;
    let mut detail = jobs_panel::JobDetailState::new(
        "job-p1".to_string(),
        "cargo test".to_string(),
        Some("P1 终端能力".to_string()),
        jobs_panel::JobStatus::Completed,
        1_000,
        Some(1),
        100,
    );
    let long_tail = format!("{}RIGHT_EDGE_TOKEN", "a".repeat(95));
    detail.append_output(&format!(
        "\x1b[32mstep 1 ok\x1b[0m\n{long_tail}\n\x1b[31mERROR alpha\x1b[0m\ninfo middle\n\x1b[31merror beta\x1b[0m\n"
    ));
    state.job_detail = Some(detail);

    let backend = ratatui::backend::TestBackend::new(80, 18);
    let mut terminal = ratatui::Terminal::new(backend).expect("创建测试终端");

    // 开启行号
    jobs_panel::toggle_job_detail_line_numbers(&mut state);
    terminal
        .draw(|f| jobs_panel::render_detail(f, f.area(), &mut state))
        .expect("渲染行号模式");
    let screen_ln = dump_terminal_buf(terminal.backend().buffer());
    assert!(screen_ln.contains(" 1 │ "), "开启行号后应渲染行号列: {screen_ln}");

    // 切换不折行并向右平移，能看到超长行右侧末尾
    jobs_panel::toggle_job_detail_wrap(&mut state);
    jobs_panel::pan_job_detail_horizontal(&mut state, 60);
    terminal
        .draw(|f| jobs_panel::render_detail(f, f.area(), &mut state))
        .expect("渲染不折行横向平移");
    let screen_pan = dump_terminal_buf(terminal.backend().buffer());
    assert!(screen_pan.contains("RIGHT_EDGE_TOKEN"), "横向平移后应可见长行右侧内容: {screen_pan}");
    assert!(screen_pan.contains("不折行(+60)"), "Footer 应显示横向偏移量: {screen_pan}");

    // 切回折行模式应自动清零 h_scroll
    jobs_panel::toggle_job_detail_wrap(&mut state);
    assert_eq!(state.job_detail.as_ref().expect("detail").h_scroll, 0);

    // 搜索 error（大小写不敏感）：输入 -> 确认 -> 下一个匹配 -> 清除
    jobs_panel::start_job_detail_search(&mut state);
    for ch in "error".chars() {
        jobs_panel::push_job_detail_search_char(&mut state, ch);
    }
    terminal
        .draw(|f| jobs_panel::render_detail(f, f.area(), &mut state))
        .expect("渲染搜索输入态");
    let screen_typing = dump_terminal_buf(terminal.backend().buffer());
    assert!(screen_typing.contains("/error█"), "搜索输入态应在 Footer 显示输入提示: {screen_typing}");

    jobs_panel::confirm_job_detail_search(&mut state);
    terminal
        .draw(|f| jobs_panel::render_detail(f, f.area(), &mut state))
        .expect("渲染搜索命中态");
    let screen_match1 = dump_terminal_buf(terminal.backend().buffer());
    assert!(screen_match1.contains("匹配 1/2"), "确认搜索后应显示 1/2 命中计数: {screen_match1}");
    assert!(!state.job_detail.as_ref().expect("detail").follow_tail, "跳转匹配应暂停自动跟随");

    jobs_panel::step_job_detail_search_match(&mut state, jobs_panel::JobSearchDirection::Next);
    terminal
        .draw(|f| jobs_panel::render_detail(f, f.area(), &mut state))
        .expect("渲染下一个搜索命中");
    let screen_match2 = dump_terminal_buf(terminal.backend().buffer());
    assert!(screen_match2.contains("匹配 2/2"), "按 n 后应前进至 2/2: {screen_match2}");

    jobs_panel::clear_job_detail_search(&mut state);
    assert!(state.job_detail.as_ref().expect("detail").search_query.is_empty());
}

#[test]
fn jobs_detail_p1_regressions_unicode_cjk_pan_narrow_search_and_malformed_sgr() {
    // 1) 超长 SGR (>64B)、截断 38;5/38;2、8-bit C1 与含 SGR 的裸 \r 覆写
    let overlong_sgr = format!("\x1b[{}mSAFE\x1b[0m", "31;".repeat(30));
    let malformed = format!("{overlong_sgr}\n\x1b[38;5mA\x1b[38;2;255mB\u{009B}31mC\n\x1b[32m10%\r\x1b[33m100%\r\x1b[K\n");
    let parsed = jobs_panel::sanitize_job_output_styled_lines(&malformed);
    assert_eq!(parsed.len(), 3);
    assert_eq!(parsed[0].iter().map(|s| s.text.as_str()).collect::<String>(), "SAFE");
    assert_eq!(parsed[1].iter().map(|s| s.text.as_str()).collect::<String>(), "ABC");
    assert_eq!(parsed[2].iter().map(|s| s.text.as_str()).collect::<String>(), "100%");

    // 2) Unicode 字节长抵消串（İ 2B->3B, K 3B->1B）搜索不 panic + 跨 SGR 片段搜索命中
    let mut state = drawer_state_on(task_center::TaskCenterTab::Jobs);
    state.mode = InteractionMode::JobDetail;
    let mut detail = jobs_panel::JobDetailState::new(
        "job-p1-reg".to_string(),
        "cargo test".to_string(),
        Some("P1 回归".to_string()),
        jobs_panel::JobStatus::Completed,
        1_000,
        Some(0),
        10,
    );
    let mut body = String::from("İİ中K\n");
    for i in 0..8 {
        body.push_str(&format!("filler-{i:02} {}\n", "x".repeat(52)));
    }
    body.push_str("\x1b[31mError\x1b[0m: timeout\n");
    for i in 0..10 {
        body.push_str(&format!("tail-{i:02}\n"));
    }
    detail.append_output(&body);
    state.job_detail = Some(detail);

    // 在 48 列窄终端先渲染记录 last_content_w（52 列 filler 行会折成 2 行）
    let backend = ratatui::backend::TestBackend::new(48, 16);
    let mut terminal = ratatui::Terminal::new(backend).expect("创建窄测试终端");
    terminal
        .draw(|f| jobs_panel::render_detail(f, f.area(), &mut state))
        .expect("窄屏初次渲染");

    // 搜索 "中" 不得因 UTF-8 边界崩溃
    jobs_panel::start_job_detail_search(&mut state);
    jobs_panel::push_job_detail_search_char(&mut state, '中');
    jobs_panel::confirm_job_detail_search(&mut state);
    terminal
        .draw(|f| jobs_panel::render_detail(f, f.area(), &mut state))
        .expect("渲染 Unicode 搜索命中");
    let s1 = dump_terminal_buf(terminal.backend().buffer());
    assert!(s1.contains("匹配 1/1"), "Unicode 长度抵消串应安全命中: {s1}");

    // 跨 SGR 片段搜索 "error: timeout" 必须命中且使用真实窄屏折行行号（> 9，而非 80 列时的 9）
    jobs_panel::clear_job_detail_search(&mut state);
    jobs_panel::start_job_detail_search(&mut state);
    for ch in "error: timeout".chars() {
        jobs_panel::push_job_detail_search_char(&mut state, ch);
    }
    jobs_panel::confirm_job_detail_search(&mut state);
    let jumped_row = state.job_detail.as_ref().expect("detail").scroll;
    assert!(jumped_row > 9, "窄屏折行后匹配视觉行号应大于 9，实际 {jumped_row}");
    terminal
        .draw(|f| jobs_panel::render_detail(f, f.area(), &mut state))
        .expect("渲染跨 SGR 片段搜索");
    let s2 = dump_terminal_buf(terminal.backend().buffer());
    assert!(s2.contains("匹配 1/1"), "跨 SGR 片段搜索应命中: {s2}");
    assert!(s2.contains("Error: timeout"), "跳转后屏幕应可见跨 SGR 命中行: {s2}");

    // 3) 不折行模式下多 Span 的 CJK 右边界不得拼接后续 ASCII Span
    let mut cjk_state = drawer_state_on(task_center::TaskCenterTab::Jobs);
    cjk_state.mode = InteractionMode::JobDetail;
    let mut cjk_detail = jobs_panel::JobDetailState::new(
        "job-cjk".to_string(),
        "echo".to_string(),
        Some("CJK".to_string()),
        jobs_panel::JobStatus::Completed,
        1_000,
        Some(0),
        0,
    );
    // 构造窄屏：32 列终端 => 弹窗宽 28 => inner 26 => content_w 22 => 10 个中文字(20列) + "中"(2列超出或刚好) + 变色 "Z"
    cjk_detail.append_output(&format!("{}\x1b[32mZ\x1b[0m\n", "中".repeat(12)));
    cjk_state.job_detail = Some(cjk_detail);
    jobs_panel::toggle_job_detail_wrap(&mut cjk_state);
    jobs_panel::pan_job_detail_horizontal(&mut cjk_state, 1);
    let backend_cjk = ratatui::backend::TestBackend::new(32, 14);
    let mut term_cjk = ratatui::Terminal::new(backend_cjk).expect("创建 CJK 测试终端");
    term_cjk
        .draw(|f| jobs_panel::render_detail(f, f.area(), &mut cjk_state))
        .expect("渲染 CJK 横向裁切");
    let s_cjk = dump_terminal_buf(term_cjk.backend().buffer());
    assert!(!s_cjk.contains('Z'), "CJK 右边界裁切后不得拼接后续 Span 的 Z: {s_cjk}");
}


#[test]
fn task_center_key_action_routes_only_tab_and_bare_up_down() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use event_loop::TaskCenterArrowFocus::{List, Scroll};
    use event_loop::TaskCenterKeyAction as Action;
    let key = |code, modifiers| KeyEvent::new(code, modifiers);

    // 切页签只认 Tab（正向）与 BackTab / Shift+Tab（反向）。
    assert_eq!(
        event_loop::task_center_key_action(&key(KeyCode::Tab, KeyModifiers::NONE), Scroll),
        Some(Action::NextTab)
    );
    assert_eq!(
        event_loop::task_center_key_action(&key(KeyCode::BackTab, KeyModifiers::NONE), Scroll),
        Some(Action::PrevTab)
    );
    assert_eq!(
        event_loop::task_center_key_action(&key(KeyCode::Tab, KeyModifiers::SHIFT), Scroll),
        Some(Action::PrevTab),
        "Kitty 协议下 Shift+Tab 上报为 Tab+SHIFT 时仍须反向切页签"
    );

    // 裸 ←/→ 不归抽屉（无论 List/Scroll）：留给 Composer 移动输入光标。
    for focus in [Scroll, List] {
        assert_eq!(
            event_loop::task_center_key_action(&key(KeyCode::Left, KeyModifiers::NONE), focus),
            None,
            "裸 ← 不得被抽屉消费，须留给 Composer 移动光标"
        );
        assert_eq!(
            event_loop::task_center_key_action(&key(KeyCode::Right, KeyModifiers::NONE), focus),
            None,
            "裸 → 不得被抽屉消费，须留给 Composer 移动光标"
        );
    }

    // ↑↓：List 时移行焦点，Scroll 时滚动一行；带修饰键一律不归抽屉。
    assert_eq!(
        event_loop::task_center_key_action(&key(KeyCode::Up, KeyModifiers::NONE), List),
        Some(Action::SelectPrev)
    );
    assert_eq!(
        event_loop::task_center_key_action(&key(KeyCode::Down, KeyModifiers::NONE), List),
        Some(Action::SelectNext)
    );
    assert_eq!(
        event_loop::task_center_key_action(&key(KeyCode::Up, KeyModifiers::NONE), Scroll),
        Some(Action::ScrollLineUp)
    );
    assert_eq!(
        event_loop::task_center_key_action(&key(KeyCode::Down, KeyModifiers::NONE), Scroll),
        Some(Action::ScrollLineDown)
    );
    assert_eq!(
        event_loop::task_center_key_action(&key(KeyCode::PageUp, KeyModifiers::NONE), Scroll),
        Some(Action::ScrollPageUp)
    );
    assert_eq!(
        event_loop::task_center_key_action(&key(KeyCode::PageDown, KeyModifiers::NONE), Scroll),
        Some(Action::ScrollPageDown)
    );
    assert_eq!(
        event_loop::task_center_key_action(&key(KeyCode::Esc, KeyModifiers::NONE), Scroll),
        Some(Action::Close)
    );
    let ctrl_up = key(KeyCode::Up, KeyModifiers::CONTROL);
    assert_eq!(event_loop::task_center_key_action(&ctrl_up, Scroll), None);
    assert_eq!(
        event_loop::task_center_key_action(&key(KeyCode::Down, KeyModifiers::CONTROL), Scroll),
        None
    );
    assert_eq!(
        event_loop::task_center_key_action(&key(KeyCode::Up, KeyModifiers::ALT), Scroll),
        None
    );
    assert_eq!(
        event_loop::task_center_key_action(&key(KeyCode::Up, KeyModifiers::SHIFT), Scroll),
        None
    );
    assert_eq!(
        event_loop::task_center_key_action(&key(KeyCode::Left, KeyModifiers::CONTROL), Scroll),
        None
    );
    assert_eq!(
        event_loop::task_center_key_action(&key(KeyCode::Right, KeyModifiers::CONTROL), Scroll),
        None
    );

    // 穿透抽屉后子会话导航快捷键仍完整命中。
    assert_eq!(
        sub_session_shortcut(&ctrl_up),
        Some(SubSessionShortcut::ReturnToMain),
        "Ctrl+↑ 穿透抽屉后必须命中 ReturnToMain 快捷键"
    );
    assert_eq!(
        sub_session_shortcut(&key(KeyCode::Left, KeyModifiers::CONTROL)),
        Some(SubSessionShortcut::Switch(SubSessionStep::Prev))
    );
    assert_eq!(
        sub_session_shortcut(&key(KeyCode::Right, KeyModifiers::CONTROL)),
        Some(SubSessionShortcut::Switch(SubSessionStep::Next))
    );
}

#[test]
fn sync_task_glance_refreshes_agent_roster_clamps_selection_and_reports_dirty() {
    let mut state = drawer_state_on(task_center::TaskCenterTab::Agents);
    state.session_id = format!("tui-roster-sync-{}", uuid::Uuid::new_v4());
    state.agent_roster_state = Some(AgentRosterState::new(vec![AgentRosterEntry {
        target: "stale-teammate".to_string(),
        name: "旧队友".to_string(),
        role: "worker".to_string(),
        status: "active".to_string(),
        pending_inbox: 0,
        driving: true,
        session_id: Some("sess-stale".to_string()),
        model: None,
        started_at_ms: None,
        finished_at_ms: None,
        last_error: None,
    }]));
    if let Some(center) = state.task_center.as_mut() {
        center.selected_index = 5;
        center.scroll = 3;
    }
    state.last_glance_sync = None;
    let control_plane = HostControlPlane::new();

    let dirty_first = status_bar::sync_task_glance(&mut state, &control_plane);
    assert!(
        dirty_first,
        "名册与 selected_index 发生变化时 sync_task_glance 必须返回 true 触发当帧重绘并刷新命中表"
    );

    let refreshed = state
        .agent_roster_state
        .as_ref()
        .expect("抽屉打开时 sync_task_glance 必须刷新 agent_roster_state");
    assert!(
        refreshed
            .entries
            .iter()
            .all(|entry| entry.target != "stale-teammate"),
        "旧名册条目应已被真实运行时快照替换"
    );
    assert_eq!(state.task_center.as_ref().map(|c| c.selected_index), Some(0));
    assert_eq!(state.task_center.as_ref().map(|c| c.scroll), Some(0));

    // 紧接着无变化再刷一次应返回 false
    state.last_glance_sync = None;
    let dirty_second = status_bar::sync_task_glance(&mut state, &control_plane);
    assert!(!dirty_second, "无状态变化时 sync_task_glance 应返回 false");
}

#[test]
fn sync_task_glance_does_not_reset_scroll_on_non_selectable_tabs() {
    let mut state = drawer_state_on(task_center::TaskCenterTab::Goal);
    state.session_id = format!("tui-goal-scroll-{}", uuid::Uuid::new_v4());
    if let Some(center) = state.task_center.as_mut() {
        center.scroll = 4;
    }
    state.last_glance_sync = None;
    let control_plane = HostControlPlane::new();

    status_bar::sync_task_glance(&mut state, &control_plane);
    assert_eq!(
        state.task_center.as_ref().map(|c| c.scroll),
        Some(4),
        "Goal/Tasks 等不可选页签的 scroll 不得被 500ms 刷新清零"
    );
}


#[test]
fn teammate_six_status_glyphs_and_current_session_badge_render_accurately() {
    let mut state = drawer_state_on(task_center::TaskCenterTab::Agents);
    state.session_id = "sess-active-sub".to_string();
    state.agent_roster_state = Some(AgentRosterState::new(vec![
        AgentRosterEntry {
            target: "tm-failed".to_string(),
            name: "失败队友".to_string(),
            role: "worker".to_string(),
            status: "failed".to_string(),
            pending_inbox: 0,
            driving: true,
            session_id: Some("sess-f".to_string()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
        AgentRosterEntry {
            target: "tm-interrupted".to_string(),
            name: "中断队友".to_string(),
            role: "worker".to_string(),
            status: "interrupted".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("sess-i".to_string()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
        AgentRosterEntry {
            target: "tm-running".to_string(),
            name: "运行队友".to_string(),
            role: "worker".to_string(),
            status: "running".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("sess-r".to_string()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
        AgentRosterEntry {
            target: "tm-prov".to_string(),
            name: "启动队友".to_string(),
            role: "worker".to_string(),
            status: "provisioning".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: None,
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
        AgentRosterEntry {
            target: "tm-active".to_string(),
            name: "待命队友".to_string(),
            role: "worker".to_string(),
            status: "active".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("sess-a".to_string()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
        AgentRosterEntry {
            target: "tm-inactive".to_string(),
            name: "停用队友".to_string(),
            role: "worker".to_string(),
            status: "inactive".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("sess-in".to_string()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
    ]));
    state.subagent_runs = vec![SubagentViewRow {
        session_id: "sess-active-sub".to_string(),
        description: "当前子智能体".to_string(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::WaitingApproval,
        started_at_ms: 0,
        finished_at_ms: None,
        error: None,
        model: None,
    }];

    let lines = task_center::content_lines(&state);
    let find_line = |needle: &str| -> String {
        lines
            .iter()
            .find(|(text, _)| text.contains(needle))
            .map(|(text, _)| text.clone())
            .unwrap_or_else(|| panic!("未找到包含 {needle} 的行: {lines:?}"))
    };
    assert!(find_line("失败队友").contains('✘'));
    assert!(find_line("失败队友").ends_with(" · 失败"));
    assert!(find_line("中断队友").contains('⊘'));
    assert!(find_line("中断队友").ends_with(" · 已中断"));
    assert!(find_line("运行队友").contains(scroll_motion::AGENT_RUNNING_FRAMES[0]));
    assert!(find_line("运行队友").ends_with(" · 运行中"));
    assert!(find_line("启动队友").contains('◌'));
    assert!(find_line("启动队友").ends_with(" · 启动中"));
    assert!(find_line("待命队友").contains('○'));
    assert!(
        find_line("待命队友").ends_with(" · 排队中"),
        "active（有待驱动消息）应显示「排队中」而不是「空闲」: {}",
        find_line("待命队友")
    );
    assert!(find_line("停用队友").contains('○'));
    assert!(
        find_line("停用队友").ends_with(" · 空闲"),
        "inactive（上一轮已收口）应显示「空闲」: {}",
        find_line("停用队友")
    );
    let sub_line = find_line("当前子智能体");
    assert!(
        sub_line.contains(GLYPH_PAUSED),
        "WaitingApproval 应显示 GLYPH_PAUSED（替代 Emoji 表现态 ⏸）: {sub_line}"
    );
    assert!(sub_line.contains("[当前]"), "当前所在子智能体行应显示 [当前] 徽标: {sub_line}");
}

/// 分区之间必须有呼吸空行；默认占位角色 `teammate` 不上屏，显式角色仍保留。
#[test]
fn agents_sections_are_separated_by_gap_and_default_teammate_role_is_hidden() {
    let mut state = drawer_state_on(task_center::TaskCenterTab::Agents);
    state.agent_roster_state = Some(AgentRosterState::new(vec![
        AgentRosterEntry {
            target: "alice".to_string(),
            name: "Alice".to_string(),
            role: "teammate".to_string(),
            status: "inactive".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("sess-alice".to_string()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
        AgentRosterEntry {
            target: "bob".to_string(),
            name: "Bob".to_string(),
            role: "reviewer".to_string(),
            status: "inactive".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("sess-bob".to_string()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
    ]));
    state.subagent_runs = vec![SubagentViewRow {
        session_id: "subagent-gap".to_string(),
        description: "梳理调用链".to_string(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::Completed,
        started_at_ms: 0,
        finished_at_ms: None,
        error: None,
        model: None,
    }];

    let lines: Vec<String> = task_center::content_lines(&state)
        .into_iter()
        .map(|(text, _)| text)
        .collect();
    let alice = lines
        .iter()
        .position(|text| text.contains("Alice"))
        .unwrap_or_else(|| panic!("未找到 Alice 行: {lines:?}"));
    assert!(
        !lines[alice].contains("teammate"),
        "默认占位角色 teammate 不得上屏: {}",
        lines[alice]
    );
    let bob = lines
        .iter()
        .position(|text| text.contains("Bob"))
        .unwrap_or_else(|| panic!("未找到 Bob 行: {lines:?}"));
    assert!(
        lines[bob].contains("（reviewer）"),
        "显式角色必须保留: {}",
        lines[bob]
    );
    let sub_title = lines
        .iter()
        .position(|text| text.trim() == "子智能体")
        .unwrap_or_else(|| panic!("未找到子智能体分区标题: {lines:?}"));
    assert!(
        lines[sub_title - 1].trim().is_empty(),
        "队友与子智能体分区之间必须留一空行: {:?}",
        &lines[alice..=sub_title]
    );
}

#[test]
fn sub_session_agents_tab_shows_clickable_return_to_main_at_pick_zero() {
    let mut state = drawer_state_on(task_center::TaskCenterTab::Agents);
    state.session_id = "subagent-curr".to_string();
    state.return_session_id = Some("main-sess-1".to_string());
    state.subagent_runs = vec![SubagentViewRow {
        session_id: "subagent-curr".to_string(),
        description: "检索代码".to_string(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::Completed,
        started_at_ms: 0,
        finished_at_ms: None,
        error: None,
        model: None,
    }];

    let picks = task_center::agent_picks(&state);
    assert_eq!(picks.len(), 2);
    assert_eq!(picks[0], task_center::AgentPick::ReturnToMain);
    assert_eq!(
        picks[1],
        task_center::AgentPick::Subagent {
            session_id: "subagent-curr".to_string()
        }
    );

    let backend = ratatui::backend::TestBackend::new(80, 14);
    let mut terminal = ratatui::Terminal::new(backend).expect("创建测试终端");
    let mut hit_map = None;
    terminal
        .draw(|f| {
            hit_map = task_center::render_with_hit_map(f, f.area(), &state);
        })
        .expect("渲染子会话 Agents 抽屉");
    let map = hit_map.expect("应生成命中表");
    let dumped = dump_terminal_buf(terminal.backend().buffer());
    assert!(dumped.contains("返回主会话"), "子会话内必须显示返回主会话行: {dumped}");
    // Row 0 必须对应 ReturnToMain (pick_idx == 0)，且紧随的 subagent 对应 pick_idx == 1
    let mut seen_picks: Vec<usize> = map.row_picks.iter().map(|&(_, idx)| idx).collect();
    seen_picks.dedup();
    assert_eq!(seen_picks, vec![0, 1]);
}

#[test]
fn teammate_glance_counts_match_six_status_semantics_and_teammate_current_badge() {
    let entries = vec![
        AgentRosterEntry {
            target: "lead".to_string(),
            name: "Lead".to_string(),
            role: "lead".to_string(),
            status: "running".to_string(),
            pending_inbox: 0,
            driving: true,
            session_id: Some("main".to_string()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
        AgentRosterEntry {
            target: "tm-failed".to_string(),
            name: "失败".to_string(),
            role: "worker".to_string(),
            status: "failed".to_string(),
            pending_inbox: 0,
            driving: true,
            session_id: Some("s-f".to_string()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
        AgentRosterEntry {
            target: "tm-interrupted".to_string(),
            name: "中断".to_string(),
            role: "worker".to_string(),
            status: "interrupted".to_string(),
            pending_inbox: 0,
            driving: true,
            session_id: Some("s-i".to_string()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
        AgentRosterEntry {
            target: "tm-running".to_string(),
            name: "运行".to_string(),
            role: "worker".to_string(),
            status: "running".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("s-r".to_string()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
        AgentRosterEntry {
            target: "tm-prov".to_string(),
            name: "启动".to_string(),
            role: "worker".to_string(),
            status: "provisioning".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: None,
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
        AgentRosterEntry {
            target: "tm-active".to_string(),
            name: "待命".to_string(),
            role: "worker".to_string(),
            status: "active".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("s-a".to_string()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
        AgentRosterEntry {
            target: "tm-inactive".to_string(),
            name: "停用".to_string(),
            role: "worker".to_string(),
            status: "inactive".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("s-in".to_string()),
            model: None,
            started_at_ms: None,
            finished_at_ms: None,
            last_error: None,
        },
    ];
    // running(1) + provisioning(1) = 2 running；failed(1) = 1 attention；lead/interrupted/active/inactive 均不计入 running
    assert_eq!(status_bar::count_teammate_glance(&entries), (2, 1));

    // 同时验证队友行 [当前] 徽标与 active vs inactive 样式区分
    let mut state = drawer_state_on(task_center::TaskCenterTab::Agents);
    state.session_id = "s-a".to_string();
    state.agent_roster_state = Some(AgentRosterState::new(entries));
    let lines = task_center::content_lines(&state);
    let active_line = lines.iter().find(|(t, _)| t.contains("待命")).expect("待命行");
    let inactive_line = lines.iter().find(|(t, _)| t.contains("停用")).expect("停用行");
    assert!(active_line.0.contains("[当前]"), "当前所在队友行应显示 [当前]: {}", active_line.0);
    assert_ne!(active_line.1, inactive_line.1, "active 与 inactive 应有样式区分");
}

#[test]
fn enter_sub_session_notice_return_to_main_and_current_session_short_circuit() {
    let main_id = format!("main-p2-{}", uuid::Uuid::new_v4());
    let sub_id = format!("subagent-p2-{}", uuid::Uuid::new_v4());
    let tm_id = format!("teammate-p2-{}", uuid::Uuid::new_v4());
    let mut store = pony_test_support::memory_only_session_store();
    for sid in [&main_id, &sub_id, &tm_id] {
        store.append_turn_fallible(Some(sid), "hello", "world", None, Vec::new()).expect("预置测试会话");
    }
    let runtime = pony_agent_core::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(store)
        .build();
    let control_plane = HostControlPlaneBuilder::new().runtime(runtime).build();
    let goal_cancel = GoalRoundCancelToken::new();
    let in_flight = TurnLoopInFlightRegistry::default();

    // 1. 运行中但尚未落库的子代理（B1797133267606）：同样应切入子会话详情视图并关闭抽屉
    let mut state = drawer_state_on(task_center::TaskCenterTab::Agents);
    state.session_id = main_id.clone();
    state.subagent_runs = vec![SubagentViewRow {
        session_id: "subagent-missing-store".to_string(),
        description: "未落库子代理".to_string(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::Running,
        started_at_ms: 0,
        finished_at_ms: None,
        error: None,
        model: None,
    }];
    enter_selected_agent_session(&mut state, &control_plane, &goal_cancel, &in_flight);
    assert!(state.task_center.is_none(), "运行中子代理进入详情后应关闭抽屉");
    assert_eq!(state.session_id, "subagent-missing-store");
    assert_eq!(state.return_session_id.as_deref(), Some(main_id.as_str()));
    assert!(
        state.messages.iter().any(|m| m.content.contains("正在运行中")),
        "未落库的运行中子代理详情页应展示运行中摘要: {:?}",
        state.messages
    );
    // 复原回主会话以便后续子用例验证
    state.session_id = main_id.clone();
    state.return_session_id = None;
    state.sub_session = None;
    state.messages.clear();

    // 1b. 失败态（error）且尚未落库的子代理：切入详情视图并展示错误摘要
    state.task_center = Some(task_center::TaskCenterState::open_tab(
        task_center::TaskCenterTab::Agents,
    ));
    state.subagent_runs = vec![SubagentViewRow {
        session_id: "subagent-failed-early".to_string(),
        description: "失败子代理".to_string(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::Failed,
        started_at_ms: 0,
        finished_at_ms: Some(1200),
        error: Some("provider timeout".to_string()),
        model: None,
    }];
    enter_selected_agent_session(&mut state, &control_plane, &goal_cancel, &in_flight);
    assert!(state.task_center.is_none(), "失败态子代理进入详情后应关闭抽屉");
    assert_eq!(state.session_id, "subagent-failed-early");
    assert_eq!(state.return_session_id.as_deref(), Some(main_id.as_str()));
    assert!(
        state.messages.iter().any(|m| {
            m.content.contains("执行失败")
                && m.content.contains(&format!("错误：{ERROR_SUMMARY_TRANSIENT}"))
                && !m.content.contains("provider timeout")
        }),
        "失败态子代理详情页应展示错误原因: {:?}",
        state.messages
    );
    state.session_id = main_id.clone();
    state.return_session_id = None;
    state.sub_session = None;
    state.messages.clear();

    // 1c. 真正不存在于存储与运行表的未知子代理：仍保持无法进入提示
    assert!(
        !crate::tui::runtime_bridge::enter_subagent_session(
            &mut state,
            &control_plane,
            "subagent-totally-unknown",
            &goal_cancel,
            &in_flight,
        ),
        "未知子代理应返回 false"
    );
    assert!(state.status_text.contains("无法进入"));

    // 2. enter_sub_session_at 区分 subagent 与 teammate 文案
    let candidates = vec![
        SubSessionCandidate {
            target: sub_id.clone(),
            name: "代码检索".to_string(),
            role: "subagent".to_string(),
            session_id: sub_id.clone(),
        },
        SubSessionCandidate {
            target: "alice".to_string(),
            name: "Alice".to_string(),
            role: "reviewer".to_string(),
            session_id: tm_id.clone(),
        },
    ];
    enter_sub_session_at(&mut state, &control_plane, &candidates, 0, &goal_cancel, &in_flight);
    assert_eq!(state.session_id, sub_id);
    assert_eq!(state.return_session_id.as_deref(), Some(main_id.as_str()));
    assert!(
        state.status_text.starts_with("子智能体 代码检索"),
        "子智能体 status_text 应以子智能体开头: {}",
        state.status_text
    );
    assert!(
        state
            .status_notice
            .as_ref()
            .is_some_and(|(m, _)| m.contains("已进入子智能体「代码检索」的会话")),
        "子智能体提示文案应包含子智能体名称: {:?}",
        state.status_notice
    );

    // 3. 点击/回车 [当前] 会话行：短路关闭抽屉且不触发 reset_session_scope（保留消息与滚动位置）
    state.task_center = Some(task_center::TaskCenterState {
        tab: task_center::TaskCenterTab::Agents,
        scroll: 0,
        selected_index: 1, // 0 = ReturnToMain, 1 = 当前 sub_id
    });
    state.subagent_runs = vec![SubagentViewRow {
        session_id: sub_id.clone(),
        description: "代码检索".to_string(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::Completed,
        started_at_ms: 0,
        finished_at_ms: None,
        error: None,
        model: None,
    }];
    state.scroll_offset = 42;
    state.queued_user_messages.push("待发草稿".to_string());
    enter_selected_agent_session(&mut state, &control_plane, &goal_cancel, &in_flight);
    assert!(state.task_center.is_none(), "点选 [当前] 行应关闭抽屉");
    assert_eq!(state.scroll_offset, 42, "点选 [当前] 行不得重置滚动位置");
    assert_eq!(state.queued_user_messages.len(), 1, "点选 [当前] 行不得清空排队消息");
    assert_eq!(state.status_text, "已在当前会话");

    // 4. 切换到 teammate：文案应为队友且 return_session_id 仍指向最初主会话
    enter_sub_session_at(&mut state, &control_plane, &candidates, 1, &goal_cancel, &in_flight);
    assert_eq!(state.session_id, tm_id);
    assert_eq!(state.return_session_id.as_deref(), Some(main_id.as_str()));
    assert!(
        state.status_text.starts_with("队友 alice"),
        "队友 status_text 应以队友开头: {}",
        state.status_text
    );
    assert!(
        state
            .status_notice
            .as_ref()
            .is_some_and(|(m, _)| m.contains("已进入队友 alice 的会话")),
        "队友提示文案应包含队友 target: {:?}",
        state.status_notice
    );

    // 5. 选中 ReturnToMain (pick_idx == 0) 真实返回主会话并关闭抽屉
    state.task_center = Some(task_center::TaskCenterState::open_tab(
        task_center::TaskCenterTab::Agents,
    ));
    enter_selected_agent_session(&mut state, &control_plane, &goal_cancel, &in_flight);
    assert!(state.task_center.is_none(), "返回主会话成功后应关闭抽屉");
    assert_eq!(state.session_id, main_id);
    assert!(state.return_session_id.is_none());
    assert!(state.sub_session.is_none());

    // 6. 已在主会话时再调用 return_to_main_session 返回 false 并给提示
    assert!(!return_to_main_session(&mut state, &control_plane, &goal_cancel, &in_flight));
    assert!(state.status_text.contains("当前已在主会话"));

    // 7. /main 与 /back 命令识别与流式期拦截口径
    assert_eq!(parse_command_input("/main"), Some("/main"));
    assert!(input_is_alias("/BACK", "/back"));
    assert_eq!(unknown_slash_command("/back"), None);
    assert!(!is_session_mutating_command("/main"));
    assert!(!is_session_mutating_command("/back"));
}



#[test]
fn streaming_enter_subagent_switches_non_destructively_and_stashes_main_stream() {
    let main_id = format!("main-stream-p3-{}", uuid::Uuid::new_v4());
    let sub_id = format!("subagent-stream-p3-{}", uuid::Uuid::new_v4());
    let mut store = pony_test_support::memory_only_session_store();
    store
        .append_turn_fallible(Some(&sub_id), "排查抽屉 bug", "已定位", None, Vec::new())
        .expect("预置子智能体会话");
    let runtime = pony_agent_core::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(store)
        .build();
    let control_plane = HostControlPlaneBuilder::new().runtime(runtime).build();
    let goal_cancel = GoalRoundCancelToken::new();
    let in_flight = TurnLoopInFlightRegistry::default();
    in_flight.lock().unwrap().insert(main_id.clone());

    let mut state = drawer_state_on(task_center::TaskCenterTab::Agents);
    state.session_id = main_id.clone();
    state.is_streaming = true;
    state.turn_in_flight = true;
    state.turn_lifecycle = crate::tui::BackgroundTurnLifecycle::Streaming;
    state.append_assistant_chunk("主会话实时输出中");
    state.queued_user_messages.push("主会话排队消息".to_string());
    state.subagent_runs = vec![SubagentViewRow {
        session_id: sub_id.clone(),
        description: "排查抽屉".to_string(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::Running,
        started_at_ms: 0,
        finished_at_ms: None,
        error: None,
        model: None,
    }];
    // 预置子智能体在后台已累积的实时流式进展
    let mut sub_live = crate::tui::SessionLiveView::default();
    sub_live.apply_background_event(&crate::tui::UiEvent::TurnStarted);
    sub_live.apply_background_event(&crate::tui::UiEvent::StreamToolCall("Read src/tui.rs".into()));
    sub_live.apply_background_event(&crate::tui::UiEvent::StreamDelta("子智能体实时进展".into()));
    state.session_live_views.insert(sub_id.clone(), sub_live);

    // 流式期 Agents 页签底部应提示可直接进入实时视图
    let drawer_lines = task_center::content_lines(&state);
    assert!(
        drawer_lines
            .iter()
            .any(|(line, _)| line.contains(task_center::AGENTS_STREAMING_HINT)),
        "流式期 Agents 页签底部应提示可进入实时视图：{drawer_lines:?}"
    );

    enter_selected_agent_session(&mut state, &control_plane, &goal_cancel, &in_flight);

    assert_eq!(state.session_id, sub_id, "流式期应无损切入子智能体实时视图");
    assert_eq!(
        state.return_session_id.as_deref(),
        Some(main_id.as_str()),
        "切入子会话必须保留主会话返回目标"
    );
    assert!(state.task_center.is_none(), "切换成功后抽屉应自动关闭");
    assert!(!goal_cancel.is_cancelled_for(&main_id), "切入子会话不得取消主会话 goal 续轮");
    assert!(state.is_streaming, "子智能体实时流式态应无损还原");
    assert!(
        state.messages.iter().any(|m| m.content.contains("子智能体实时进展")),
        "应直接展示子智能体后台累积的实时消息：{:?}",
        state.messages
    );
    let stashed_main = state
        .session_live_views
        .get(&main_id)
        .expect("主会话实时态应被换出到 session_live_views");
    assert!(stashed_main.is_streaming, "主会话流式标志应完整保留");
    assert_eq!(
        stashed_main.queued_user_messages,
        vec!["主会话排队消息".to_string()],
        "主会话排队消息不得丢失"
    );
    assert!(
        stashed_main.messages.iter().any(|m| m.content.contains("主会话实时输出中")),
        "主会话未落盘正文不得丢失"
    );
}

#[test]
fn streaming_return_to_main_restores_stashed_main_stream_and_stashes_subagent() {
    let main_id = format!("main-return-p3-{}", uuid::Uuid::new_v4());
    let sub_id = format!("subagent-return-p3-{}", uuid::Uuid::new_v4());
    let mut store = pony_test_support::memory_only_session_store();
    store
        .append_turn_fallible(Some(&main_id), "主任务", "主回复", None, Vec::new())
        .expect("预置主会话");
    store
        .append_turn_fallible(Some(&sub_id), "排查抽屉 bug", "已定位", None, Vec::new())
        .expect("预置子智能体会话");
    let runtime = pony_agent_core::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(store)
        .build();
    let control_plane = HostControlPlaneBuilder::new().runtime(runtime).build();
    let goal_cancel = GoalRoundCancelToken::new();
    let in_flight = TurnLoopInFlightRegistry::default();
    in_flight.lock().unwrap().insert(main_id.clone());

    let mut state = drawer_state_on(task_center::TaskCenterTab::Agents);
    state.session_id = sub_id.clone();
    state.return_session_id = Some(main_id.clone());
    state.is_streaming = true;
    state.turn_lifecycle = crate::tui::BackgroundTurnLifecycle::Streaming;
    state.append_assistant_chunk("子会话流式内容");
    state.subagent_runs = vec![SubagentViewRow {
        session_id: sub_id.clone(),
        description: "排查抽屉".to_string(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::Running,
        started_at_ms: 0,
        finished_at_ms: None,
        error: None,
        model: None,
    }];
    // 主会话在后台继续流式推进
    let mut main_live = crate::tui::SessionLiveView::default();
    main_live.apply_background_event(&crate::tui::UiEvent::TurnStarted);
    main_live.apply_background_event(&crate::tui::UiEvent::StreamDelta("主会话后台增量".into()));
    state.session_live_views.insert(main_id.clone(), main_live);
    state.task_center.as_mut().expect("抽屉已打开").selected_index = 0;

    enter_selected_agent_session(&mut state, &control_plane, &goal_cancel, &in_flight);

    assert_eq!(state.session_id, main_id, "流式期 ReturnToMain 应无损切回主会话");
    assert!(state.return_session_id.is_none(), "回到主会话后应清空返回目标");
    assert!(state.sub_session.is_none(), "回到主会话后应清空子会话身份");
    assert!(state.task_center.is_none(), "返回成功后抽屉应自动关闭");
    assert!(state.is_streaming, "主会话流式态应无损恢复");
    assert!(state.turn_in_flight, "主会话在飞标志应与注册表同步");
    assert!(
        state.messages.iter().any(|m| m.content.contains("主会话后台增量")),
        "主会话在后台期间收到的增量必须完整呈现：{:?}",
        state.messages
    );
    let stashed_sub = state
        .session_live_views
        .get(&sub_id)
        .expect("子会话实时态应换出到后台缓冲");
    assert!(stashed_sub.is_streaming);
    assert!(
        stashed_sub.messages.iter().any(|m| m.content.contains("子会话流式内容")),
        "子会话实时内容应保留在后台缓冲"
    );
}

#[test]
fn unpersisted_running_subagent_with_live_buffer_enters_without_placeholder() {
    let main_id = format!("main-live-unpersisted-{}", uuid::Uuid::new_v4());
    let sub_id = format!("subagent-live-unpersisted-{}", uuid::Uuid::new_v4());
    let store = pony_test_support::memory_only_session_store();
    let runtime = pony_agent_core::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(store)
        .build();
    let control_plane = HostControlPlaneBuilder::new().runtime(runtime).build();
    let goal_cancel = GoalRoundCancelToken::new();
    let in_flight = TurnLoopInFlightRegistry::default();

    let mut state = TuiState {
        session_id: main_id.clone(),
        subagent_runs: vec![SubagentViewRow {
        session_id: sub_id.clone(),
        description: "深度分析".to_string(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::Running,
        started_at_ms: 0,
        finished_at_ms: None,
        error: None,
        model: None,
    }],
        ..Default::default()
    };
    let mut sub_live = crate::tui::SessionLiveView::default();
    sub_live.apply_background_event(&crate::tui::UiEvent::TurnStarted);
    sub_live.apply_background_event(&crate::tui::UiEvent::StreamReasoning("思考根因".into()));
    sub_live.apply_background_event(&crate::tui::UiEvent::StreamDelta("正在验证".into()));
    state.session_live_views.insert(sub_id.clone(), sub_live);

    assert!(crate::tui::runtime_bridge::enter_subagent_session(
        &mut state,
        &control_plane,
        &sub_id,
        &goal_cancel,
        &in_flight,
    ));
    assert_eq!(state.session_id, sub_id);
    assert!(
        !state.sub_session.as_ref().expect("应有子会话上下文").showing_placeholder,
        "已有实时事件缓冲的子智能体不应退回占位文案"
    );
    assert!(state.is_streaming);
    assert!(state.messages.iter().any(|m| m.role == MessageRole::Thinking && m.content.contains("思考根因")));
    assert!(state.messages.iter().any(|m| m.role == MessageRole::Assistant && m.content.contains("正在验证")));
}

#[test]
fn list_row_marked_matches_list_row_width_and_text() {
    // 标记拆成独立 span 只是着色手段，行文本与总宽必须与 `list_row` 逐字一致。
    let plain = crate::tui::render::panels::list_row(false, "   subject", "@owner", 40);
    let marked = crate::tui::render::panels::list_row_marked(
        false,
        ratatui::text::Span::raw("   "),
        "subject",
        "@owner",
        40,
    );
    let text_of = |line: &ratatui::text::Line<'_>| {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
    };
    assert_eq!(
        text_of(&plain),
        text_of(&marked),
        "标记拆分不得改变行文本（含列位）"
    );
    assert_eq!(str_width(&text_of(&plain)), 40, "行宽必须精确等于请求宽度");

    // 窄宽度下 saturating_sub 归零，但固定前缀（选中条 + 标记）仍必须渲染且不 panic。
    for width in [0usize, 1, 5, 10] {
        let line = crate::tui::render::panels::list_row_marked(
            true,
            ratatui::text::Span::styled("   ✓", Style::default().fg(theme::CHECK)),
            "subject",
            "@owner",
            width,
        );
        assert!(
            text_of(&line).contains('✓'),
            "窄宽度下标记仍必须渲染（width={width}）"
        );
    }
}

/// 对抗回归 1：轮次完成或用户停止后，切换拦截提示必须立即清除（不得残留在终态），
/// 且流式期只写单一通道（不产生 4s/5s 双 TTL 复活）。
#[test]
fn switch_blocked_notice_clears_on_turn_finish_and_stop_without_double_ttl() {
    let mut state = TuiState {
        session_id: "main-sess".to_string(),
        is_streaming: true,
        streaming_turn_id: Some("turn-1".to_string()),
        ..Default::default()
    };
    let in_flight = TurnLoopInFlightRegistry::default();

    assert!(sub_session_switch_blocked(&mut state, &in_flight));
    assert!(
        state.status_notice.is_none(),
        "切换拦截提示不得双写 status_notice 造成双 TTL 复活"
    );
    assert!(state.queue_notice.is_some());

    // 场景 A：正常完成终态，拦截提示必须立即清除。
    state.finish_streaming_turn();
    let bar_after_finish: String = status_bar::status_line(&state, 120)
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(
        !bar_after_finish.contains("本轮进行中"),
        "轮次完成后底栏不得残留「本轮进行中」拦截提示：{bar_after_finish}"
    );

    // 场景 B：用户停止终态，拦截提示同样必须立即清除。
    state.is_streaming = true;
    state.streaming_turn_id = Some("turn-2".to_string());
    assert!(sub_session_switch_blocked(&mut state, &in_flight));
    state.apply_stop_terminal("turn-2", Some("user"));
    let bar_after_stop: String = status_bar::status_line(&state, 120)
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(
        !bar_after_stop.contains("本轮进行中"),
        "停止后底栏不得残留「本轮进行中」拦截提示：{bar_after_stop}"
    );
    assert!(
        bar_after_stop.contains("已停止"),
        "停止后底栏应正常显示停止结果：{bar_after_stop}"
    );
}

/// 对抗回归 2：
/// 1) 存在排队消息时，长拦截提示不得把 `排队 N 条` 整体切掉；
/// 2) 跨轮间隙（`!is_streaming && in_flight`）拦截后，即使下一轮 `TurnStarted` 把 `is_streaming` 翻为 `true`，提示仍持续可见。
#[test]
fn switch_blocked_notice_preserves_queued_count_and_survives_inter_round_transition() {
    let mut state = TuiState {
        session_id: "main-sess".to_string(),
        is_streaming: false,
        ..Default::default()
    };
    state.set_status_notice("上一轮旧提示");
    state.queued_user_messages.push("follow-up".to_string());
    let in_flight = TurnLoopInFlightRegistry::default();
    in_flight.lock().unwrap().insert("main-sess".to_string());

    assert!(sub_session_switch_blocked(&mut state, &in_flight));
    let bar_inter_round: String = status_bar::status_line(&state, 120)
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(
        bar_inter_round.contains("本轮进行中") && bar_inter_round.contains("排队 1 条"),
        "跨轮间隙应立即显示拦截提示并保留排队计数：{bar_inter_round}"
    );

    // 下一轮开始流式输出：提示不得突然消失，且排队计数仍保留。
    state.is_streaming = true;
    let bar_next_round: String = status_bar::status_line(&state, 120)
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(
        bar_next_round.contains("本轮进行中") && bar_next_round.contains("排队 1 条"),
        "进入下一流式轮后拦截提示与排队计数必须持续可见：{bar_next_round}"
    );
}

/// 对抗回归 3：
/// 1) `clear_switch_blocked_notice` 不得误清无关的 `queue_notice`（如「已加入队列」）；
/// 2) `apply_goal_rounds_stopped` 会清理跨轮间隙残留的拦截提示；
/// 3) `!is_streaming && turn_in_flight` 跨轮间隙时，Agents 页签同步显示 `AGENTS_STREAMING_HINT`；
/// 4) `sub_session_notice` 在流式/非流式下严格单通道分流并清理对侧旧通道。
#[test]
fn switch_blocked_cleanup_preserves_unrelated_queue_notice_and_agents_hint_tracks_in_flight() {
    let mut state = drawer_state_on(task_center::TaskCenterTab::Agents);
    state.session_id = "main-sess".to_string();
    state.is_streaming = true;
    state.queue_notice = Some(("已加入队列".to_string(), std::time::Instant::now()));

    // 无关队列提示在 finish / stop 时必须保留
    state.finish_streaming_turn();
    assert_eq!(
        state.queue_notice.as_ref().map(|(t, _)| t.as_str()),
        Some("已加入队列"),
        "finish_streaming_turn 不得误清无关 queue_notice"
    );

    // 跨轮间隙：!is_streaming && turn_in_flight
    state.is_streaming = false;
    state.turn_in_flight = true;
    state.agent_roster_state = Some(AgentRosterState::new(vec![AgentRosterEntry {
        target: "coder".to_string(),
        name: "Coder".to_string(),
        role: "executor".to_string(),
        status: "running".to_string(),
        pending_inbox: 0,
        driving: true,
        session_id: Some("sess-coder".to_string()),
        model: None,
        started_at_ms: None,
        finished_at_ms: None,
        last_error: None,
    }]));
    let drawer_lines = task_center::content_lines(&state);
    assert!(
        drawer_lines
            .iter()
            .any(|(line, _)| line.contains(task_center::AGENTS_STREAMING_HINT)),
        "跨轮间隙（!is_streaming && turn_in_flight）Agents 页签应显示不可切会话提示：{drawer_lines:?}"
    );

    // Goal 续轮停止后，跨轮间隙写入的切换拦截提示必须立即清除
    let in_flight = TurnLoopInFlightRegistry::default();
    in_flight.lock().unwrap().insert("main-sess".to_string());
    assert!(sub_session_switch_blocked(&mut state, &in_flight));
    state.apply_goal_rounds_stopped(
        pony_agent_core::agent::goal::GoalRoundStopReason::Cancelled,
        "已停止".to_string(),
    );
    assert!(
        state.queue_notice.is_none(),
        "apply_goal_rounds_stopped 必须清理残留的切换拦截提示"
    );

    // 单通道分流：流式/在飞期只写 queue_notice 并清旧 status_notice；非流式只写 status_notice 并清旧 queue_notice
    state.turn_in_flight = false;
    state.is_streaming = false;
    state.queue_notice = Some(("旧队列提示".to_string(), std::time::Instant::now()));
    sub_session_notice(&mut state, "已返回主会话");
    assert_eq!(
        state.status_notice.as_ref().map(|(t, _)| t.as_str()),
        Some("已返回主会话")
    );
    assert!(state.queue_notice.is_none());

    state.is_streaming = true;
    sub_session_notice(&mut state, "已终止后台任务");
    assert_eq!(
        state.queue_notice.as_ref().map(|(t, _)| t.as_str()),
        Some("已终止后台任务")
    );
    assert!(state.status_notice.is_none());

    // 会话作用域复位与 clear_messages 均须重置 turn_in_flight，避免跨会话状态泄漏
    state.turn_in_flight = true;
    state.reset_session_scope();
    assert!(!state.turn_in_flight);
    state.turn_in_flight = true;
    state.clear_messages();
    assert!(!state.turn_in_flight);
}

#[test]
fn pr252_adversarial_unpersisted_subsession_sync_return_and_running_guard() {
    use pony_agent_core::agent::tools::SubagentRunStatus;

    let control_plane = pony_agent_core::agent::control_plane::HostControlPlane::new();
    let goal_cancel = crate::GoalRoundCancelToken::new();
    let in_flight = crate::tui::runtime_bridge::TurnLoopInFlightRegistry::default();
    let mut state = TuiState {
        session_id: "unpersisted-main".to_string(),
        subagent_runs: vec![
        SubagentViewRow {
            session_id: "subagent-run-1".to_string(),
            description: "后台运行子代理".to_string(),
            status: SubagentRunStatus::Running,
            error: None,
            started_at_ms: 1,
            finished_at_ms: None,
            model: None,
        },
        SubagentViewRow {
            session_id: "subagent-wait-2".to_string(),
            description: "待审批子代理".to_string(),
            status: SubagentRunStatus::WaitingApproval,
            error: None,
            started_at_ms: 2,
            finished_at_ms: None,
            model: None,
        },
    ],
        ..Default::default()
    };

    // 1. 进入未落盘 Running 子会话：两个运行中子代理均进入可切换候选（1/2），且禁止并发提交普通消息
    assert!(crate::tui::runtime_bridge::enter_subagent_session(
        &mut state,
        &control_plane,
        "subagent-run-1",
        &goal_cancel,
        &in_flight,
    ));
    assert_eq!(
        state.sub_session.as_ref().and_then(|s| s.position),
        Some((1, 2))
    );
    assert!(crate::tui::runtime_bridge::active_sub_session_is_background_running(&state));

    // 2. 运行态跃迁为 Failed 后，sync_active_sub_session_detail 自动原地刷新占位摘要且解除运行锁
    state.subagent_runs[0].status = SubagentRunStatus::Failed;
    state.subagent_runs[0].error = Some("provider timeout".to_string());
    assert!(crate::tui::runtime_bridge::sync_active_sub_session_detail(
        &mut state,
        &control_plane,
        &in_flight,
    ));
    assert!(state.messages[0]
        .content
        .contains(&format!("错误：{ERROR_SUMMARY_TRANSIENT}")));
    assert!(!state.messages[0].content.contains("provider timeout"));
    assert!(!crate::tui::runtime_bridge::active_sub_session_is_background_running(&state));

    // 3. 嵌套切换到第二个未落盘子会话后，return_session_id 仍保真为主会话，且即使主会话未落盘也能成功返回
    assert!(crate::tui::runtime_bridge::enter_subagent_session(
        &mut state,
        &control_plane,
        "subagent-wait-2",
        &goal_cancel,
        &in_flight,
    ));
    assert_eq!(state.return_session_id.as_deref(), Some("unpersisted-main"));
    assert!(crate::tui::runtime_bridge::return_to_main_session(
        &mut state,
        &control_plane,
        &goal_cancel,
        &in_flight,
    ));
    assert_eq!(state.session_id, "unpersisted-main");
    assert!(state.sub_session.is_none());
    assert!(state.return_session_id.is_none());
}

#[test]
fn pr252_r2_sync_detail_clears_placeholder_preserves_modal_and_stops_polling() {
    use pony_agent_core::agent::control_plane::HostControlPlaneBuilder;
    use pony_agent_core::agent::tools::SubagentRunStatus;

    let main_id = "r2-main-session".to_string();
    let sub_id = "r2-sub-hydrate".to_string();

    // 1. 初始未落盘：先进入占位态
    let empty_cp = pony_agent_core::agent::control_plane::HostControlPlane::new();
    let goal_cancel = crate::GoalRoundCancelToken::new();
    let in_flight = crate::tui::runtime_bridge::TurnLoopInFlightRegistry::default();
    let mut state = TuiState {
        session_id: main_id.clone(),
        subagent_runs: vec![SubagentViewRow {
        session_id: sub_id.clone(),
        description: "异步分析子代理".to_string(),
        status: SubagentRunStatus::Running,
        error: None,
        started_at_ms: 1,
        finished_at_ms: None,
        model: None,
    }],
        ..Default::default()
    };

    assert!(crate::tui::runtime_bridge::enter_subagent_session(
        &mut state,
        &empty_cp,
        &sub_id,
        &goal_cancel,
        &in_flight,
    ));
    assert!(
        state
            .sub_session
            .as_ref()
            .is_some_and(|s| s.showing_placeholder),
        "未落盘子会话进入后必须标记 showing_placeholder = true"
    );
    assert!(state.messages[0].content.contains("正在运行中"));

    // 2. 模拟用户打开一个模态面板，且子会话已完成落盘
    state.mode = InteractionMode::ShortcutsHelp;
    let saved_status = state.status_text.clone();
    let mut store = pony_test_support::memory_only_session_store();
    store
        .append_turn_fallible(Some(&sub_id), "子任务指令", "子任务结论已落盘", None, Vec::new())
        .expect("预置已落盘子会话");
    let runtime = pony_agent_core::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(store)
        .build();
    let hydrated_cp = HostControlPlaneBuilder::new().runtime(runtime).build();

    assert!(crate::tui::runtime_bridge::sync_active_sub_session_detail(
        &mut state,
        &hydrated_cp,
        &in_flight,
    ));
    assert!(
        !state
            .sub_session
            .as_ref()
            .is_some_and(|s| s.showing_placeholder),
        "落盘回填后必须清除 showing_placeholder 标记"
    );
    assert!(
        !state
            .messages
            .iter()
            .any(|m| m.content.contains("正在运行中")),
        "原地回填必须先清空旧占位消息，不得残留到 messages[0]: {:?}",
        state.messages
    );
    assert!(state.messages.iter().any(|m| m.content.contains("子任务结论已落盘")));
    assert_eq!(state.mode, InteractionMode::ShortcutsHelp, "原地回填不得关闭当前打开的模态面板");
    assert_eq!(state.status_text, saved_status, "原地回填不得用 Resumed 覆写子会话状态栏");

    // 3. 再次调用 sync_active_sub_session_detail 必须返回 false（无自旋重刷）
    assert!(!crate::tui::runtime_bridge::sync_active_sub_session_detail(
        &mut state,
        &hydrated_cp,
        &in_flight,
    ));
}

#[test]
fn pr252_r3_sync_detail_skips_when_turn_loop_in_flight_even_if_not_streaming() {
    use pony_agent_core::agent::control_plane::HostControlPlaneBuilder;
    use pony_agent_core::agent::tools::SubagentRunStatus;

    let main_id = "r3-main-session".to_string();
    let sub_id = "r3-sub-in-flight".to_string();
    let empty_cp = pony_agent_core::agent::control_plane::HostControlPlane::new();
    let goal_cancel = crate::GoalRoundCancelToken::new();
    let in_flight = crate::tui::runtime_bridge::TurnLoopInFlightRegistry::default();
    let mut state = TuiState {
        session_id: main_id,
        subagent_runs: vec![SubagentViewRow {
        session_id: sub_id.clone(),
        description: "跨轮在飞子代理".to_string(),
        status: SubagentRunStatus::Running,
        error: None,
        started_at_ms: 1,
        finished_at_ms: None,
        model: None,
    }],
        ..Default::default()
    };

    assert!(crate::tui::runtime_bridge::enter_subagent_session(
        &mut state,
        &empty_cp,
        &sub_id,
        &goal_cancel,
        &in_flight,
    ));
    let before_messages: Vec<String> = state.messages.iter().map(|m| m.content.clone()).collect();

    let mut store = pony_test_support::memory_only_session_store();
    store
        .append_turn_fallible(Some(&sub_id), "子任务指令", "落盘快照消息", None, Vec::new())
        .expect("预置已落盘子会话");
    let runtime = pony_agent_core::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(store)
        .build();
    let hydrated_cp = HostControlPlaneBuilder::new().runtime(runtime).build();

    // 模拟跨轮假阴性窗口：is_streaming == false，但 turn_loop_in_flight 仍登记该会话在飞
    state.is_streaming = false;
    in_flight.lock().unwrap().insert(sub_id.clone());
    assert!(
        !crate::tui::runtime_bridge::sync_active_sub_session_detail(
            &mut state,
            &hydrated_cp,
            &in_flight,
        ),
        "在飞轮次窗口内即使 is_streaming=false 也不得触发破坏性 mem::take + hydrate"
    );
    let after_messages: Vec<String> = state.messages.iter().map(|m| m.content.clone()).collect();
    assert_eq!(after_messages, before_messages, "在飞窗口内 state.messages 必须逐字不变");
    assert!(
        state.sub_session.as_ref().is_some_and(|s| s.showing_placeholder),
        "被在飞守卫拦截时必须保留 showing_placeholder = true 供终态后刷新"
    );

    // 轮次真正结束后解除在飞登记，下一次 tick 可正常完成落盘回填
    in_flight.lock().unwrap().remove(&sub_id);
    assert!(crate::tui::runtime_bridge::sync_active_sub_session_detail(
        &mut state,
        &hydrated_cp,
        &in_flight,
    ));
    assert!(state.messages.iter().any(|m| m.content.contains("落盘快照消息")));
    assert!(!state.sub_session.as_ref().is_some_and(|s| s.showing_placeholder));
}


#[test]
fn current_turn_ids_registry_isolates_sessions_and_drains_all_on_exit() {
    use crate::tui::runtime_bridge::{
        CurrentTurnIdRegistry, get_current_turn_id, set_current_turn_id,
        take_all_current_turn_ids, take_current_turn_id,
    };

    let registry: CurrentTurnIdRegistry =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    set_current_turn_id(&registry, "main-sess", "turn-main-1".to_string());
    set_current_turn_id(&registry, "teammate-sess", "turn-tm-1".to_string());

    // 在子会话视角查找/摘取不会影响主会话
    assert_eq!(get_current_turn_id(&registry, "subagent-bg"), None);
    assert_eq!(take_current_turn_id(&registry, "subagent-bg"), None);
    assert_eq!(
        get_current_turn_id(&registry, "main-sess").as_deref(),
        Some("turn-main-1")
    );

    // 摘取 teammate 仅影响 teammate
    assert_eq!(
        take_current_turn_id(&registry, "teammate-sess").as_deref(),
        Some("turn-tm-1")
    );
    assert_eq!(
        get_current_turn_id(&registry, "main-sess").as_deref(),
        Some("turn-main-1")
    );

    // 退出清理全部排空
    set_current_turn_id(&registry, "teammate-sess", "turn-tm-2".to_string());
    let mut drained = take_all_current_turn_ids(&registry);
    drained.sort();
    assert_eq!(drained, vec!["turn-main-1".to_string(), "turn-tm-2".to_string()]);
    assert!(take_all_current_turn_ids(&registry).is_empty());
}

#[test]
fn background_only_live_view_merges_with_persisted_turn_1_without_dropping_history() {
    let main_id = format!("main-merge-{}", uuid::Uuid::new_v4());
    let sub_id = format!("subagent-merge-{}", uuid::Uuid::new_v4());
    let mut store = pony_test_support::memory_only_session_store();
    store
        .append_turn_fallible(Some(&sub_id), "第一轮问题", "第一轮回答", None, Vec::new())
        .expect("预置子会话第一轮持久化历史");
    let runtime = pony_agent_core::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(store)
        .build();
    let control_plane = HostControlPlaneBuilder::new().runtime(runtime).build();
    let goal_cancel = GoalRoundCancelToken::new();
    let in_flight = TurnLoopInFlightRegistry::default();

    let mut state = TuiState {
        session_id: main_id.clone(),
        subagent_runs: vec![SubagentViewRow {
        session_id: sub_id.clone(),
        description: "多轮子代理".to_string(),
        status: pony_agent_core::agent::tools::SubagentRunStatus::Running,
        error: None,
        started_at_ms: 1,
        finished_at_ms: None,
        model: None,
    }],
        ..Default::default()
    };

    // 模拟子会话第二轮在后台仅通过流事件累积（origin == BackgroundOnly）
    let mut live_view = crate::tui::SessionLiveView::default();
    assert_eq!(live_view.origin, crate::tui::LiveViewOrigin::BackgroundOnly);
    live_view.apply_background_event(&UiEvent::TurnStarted);
    live_view.apply_background_event(&UiEvent::StreamDelta("第二轮流式增量".to_string()));
    state.session_live_views.insert(sub_id.clone(), live_view);

    assert!(crate::tui::runtime_bridge::enter_subagent_session(
        &mut state,
        &control_plane,
        &sub_id,
        &goal_cancel,
        &in_flight,
    ));
    assert!(state.is_streaming);
    // 持久化第一轮（用户+助手）应完整保留在前面，后面紧跟第二轮流式助手消息
    assert!(
        state.messages.iter().any(|m| m.content.contains("第一轮问题")),
        "持久化第一轮用户消息不应丢失"
    );
    assert!(
        state.messages.iter().any(|m| m.content.contains("第一轮回答")),
        "持久化第一轮助手消息不应丢失"
    );
    let active_idx = state
        .active_assistant_index
        .expect("流式第二轮应保留偏移后的 active_assistant_index");
    assert_eq!(state.messages[active_idx].content, "第二轮流式增量");

    // 回到主会话后，再验证已 Settled 的 BackgroundOnly 视图优先使用持久化全量历史且不重复拼接
    assert!(return_to_main_session(&mut state, &control_plane, &goal_cancel, &in_flight));
    let mut settled_view = crate::tui::SessionLiveView::default();
    settled_view.apply_background_event(&UiEvent::TurnStarted);
    settled_view.apply_background_event(&UiEvent::StreamDelta("已落盘的旧增量".to_string()));
    settled_view.apply_background_event(&UiEvent::StreamCompleted);
    state.session_live_views.insert(sub_id.clone(), settled_view);

    assert!(crate::tui::runtime_bridge::enter_subagent_session(
        &mut state,
        &control_plane,
        &sub_id,
        &goal_cancel,
        &in_flight,
    ));
    assert!(!state.is_streaming);
    assert!(state.messages.iter().any(|m| m.content.contains("第一轮回答")));
    assert!(
        !state.messages.iter().any(|m| m.content.contains("已落盘的旧增量")),
        "Settled BackgroundOnly 视图不应把已落盘增量重复拼接到持久化历史之后"
    );
}

#[test]
fn switch_sub_session_ctrl_arrows_on_unpersisted_running_subagent_sets_placeholder() {
    let main_id = format!("main-ctrl-arrow-{}", uuid::Uuid::new_v4());
    let sub1 = format!("subagent-arrow-1-{}", uuid::Uuid::new_v4());
    let sub2 = format!("subagent-arrow-2-{}", uuid::Uuid::new_v4());
    let store = pony_test_support::memory_only_session_store();
    let runtime = pony_agent_core::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(store)
        .build();
    let control_plane = HostControlPlaneBuilder::new().runtime(runtime).build();
    let goal_cancel = GoalRoundCancelToken::new();
    let in_flight = TurnLoopInFlightRegistry::default();

    let mut state = TuiState {
        session_id: main_id,
        subagent_runs: vec![
        SubagentViewRow {
            session_id: sub1.clone(),
            description: "一号子代理".to_string(),
            status: pony_agent_core::agent::tools::SubagentRunStatus::Running,
            error: None,
            started_at_ms: 1,
            finished_at_ms: None,
            model: None,
        },
        SubagentViewRow {
            session_id: sub2.clone(),
            description: "二号子代理".to_string(),
            status: pony_agent_core::agent::tools::SubagentRunStatus::Running,
            error: None,
            started_at_ms: 2,
            finished_at_ms: None,
            model: None,
        },
    ],
        ..Default::default()
    };

    // 先进入一号，再用 Ctrl+→ 切到二号（均未落盘且无实时事件）
    assert!(crate::tui::runtime_bridge::enter_subagent_session(
        &mut state,
        &control_plane,
        &sub1,
        &goal_cancel,
        &in_flight,
    ));
    switch_sub_session(
        &mut state,
        &control_plane,
        SubSessionStep::Next,
        &goal_cancel,
        &in_flight,
    );
    assert_eq!(state.session_id, sub2);
    assert!(
        state.sub_session.as_ref().is_some_and(|s| s.showing_placeholder),
        "Ctrl+←/→ 切到未落盘无流事件的运行中子代理时应注入占位并置 showing_placeholder"
    );
    assert!(
        state.messages.iter().any(|m| m.content.contains("二号子代理")),
        "占位文案应包含目标子代理描述"
    );
}

#[test]
fn enter_sub_session_syncs_turn_in_flight_and_clears_stale_queue_notice() {
    let main_id = format!("main-notice-clean-{}", uuid::Uuid::new_v4());
    let sub_id = format!("subagent-notice-clean-{}", uuid::Uuid::new_v4());
    let mut store = pony_test_support::memory_only_session_store();
    store
        .append_turn_fallible(Some(&sub_id), "hi", "ok", None, Vec::new())
        .expect("预置子会话");
    let runtime = pony_agent_core::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(store)
        .build();
    let control_plane = HostControlPlaneBuilder::new().runtime(runtime).build();
    let goal_cancel = GoalRoundCancelToken::new();
    let in_flight = TurnLoopInFlightRegistry::default();

    let mut state = TuiState {
        session_id: main_id.clone(),
        subagent_runs: vec![SubagentViewRow {
        session_id: sub_id.clone(),
        description: "清理提示测试".to_string(),
        status: pony_agent_core::agent::tools::SubagentRunStatus::Completed,
        error: None,
        started_at_ms: 1,
        finished_at_ms: Some(2),
        model: None,
    }],
        ..Default::default()
    };
    // 在子会话缓存中预留一条陈旧 queue_notice（但子会话当前已非流式且不在飞）
    let cached = crate::tui::SessionLiveView {
        origin: crate::tui::LiveViewOrigin::CapturedFromViewport,
        has_live_events: true,
        queue_notice: Some(("陈旧排队提示".to_string(), std::time::Instant::now())),
        ..Default::default()
    };
    state.session_live_views.insert(sub_id.clone(), cached);

    assert!(crate::tui::runtime_bridge::enter_subagent_session(
        &mut state,
        &control_plane,
        &sub_id,
        &goal_cancel,
        &in_flight,
    ));
    assert!(
        state.queue_notice.is_none(),
        "进入非流式子会话时不应泄漏缓存中的旧 queue_notice"
    );
    assert!(state.status_notice.is_some());

    // 若目标会话处于 turn_in_flight（跨轮间隙），进入后应立即同步 turn_in_flight 并走 queue_notice 通道
    assert!(return_to_main_session(&mut state, &control_plane, &goal_cancel, &in_flight));
    in_flight.lock().unwrap().insert(sub_id.clone());
    assert!(crate::tui::runtime_bridge::enter_subagent_session(
        &mut state,
        &control_plane,
        &sub_id,
        &goal_cancel,
        &in_flight,
    ));
    assert!(state.turn_in_flight);
    assert!(state.queue_notice.is_some());
    assert!(state.status_notice.is_none());
}


#[test]
fn clear_current_turn_id_if_matches_only_clears_matching_turn() {
    use crate::tui::runtime_bridge::{
        CurrentTurnIdRegistry, clear_current_turn_id_if_matches, get_current_turn_id,
        set_current_turn_id,
    };

    let registry: CurrentTurnIdRegistry =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    set_current_turn_id(&registry, "sess-1", "turn-2".to_string());

    // 迟到的旧轮次终态不会误清更新的 turn_id
    clear_current_turn_id_if_matches(&registry, "sess-1", "turn-1");
    assert_eq!(get_current_turn_id(&registry, "sess-1").as_deref(), Some("turn-2"));

    // 精确匹配才清除
    clear_current_turn_id_if_matches(&registry, "sess-1", "turn-2");
    assert_eq!(get_current_turn_id(&registry, "sess-1"), None);
}

#[test]
fn current_turn_id_guard_clears_matching_turn_on_drop_and_preserves_newer_turn() {
    use crate::tui::runtime_bridge::{
        CurrentTurnIdGuard, CurrentTurnIdRegistry, get_current_turn_id,
    };
    let registry: CurrentTurnIdRegistry =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    {
        let _guard1 = CurrentTurnIdGuard::new(&registry, "sess-g", "turn-1".to_string());
        assert_eq!(get_current_turn_id(&registry, "sess-g").as_deref(), Some("turn-1"));
        // 模拟 goal 续轮在旧 guard drop 前覆盖为新 turn_id
        let _guard2 = CurrentTurnIdGuard::new(&registry, "sess-g", "turn-2".to_string());
        assert_eq!(get_current_turn_id(&registry, "sess-g").as_deref(), Some("turn-2"));
        drop(_guard1);
        // 旧 guard 退出不得误清 newer turn-2
        assert_eq!(get_current_turn_id(&registry, "sess-g").as_deref(), Some("turn-2"));
    }
    // guard2 退出后自动清理
    assert_eq!(get_current_turn_id(&registry, "sess-g"), None);
}

#[test]
fn running_subagent_viewport_shows_live_readonly_composer_placeholder() {
    fn render_first_row_compact(state: &mut TuiState, width: u16) -> String {
        let backend = ratatui::backend::TestBackend::new(width, 3);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        terminal
            .draw(|f| {
                crate::tui::render::composer::render_input(f, f.area(), state);
            })
            .expect("draw");
        let buf = terminal.backend().buffer();
        (0..width)
            .map(|x| buf[(x, 0)].symbol())
            .collect::<String>()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    let mut state = TuiState {
        session_id: "subagent-live-ph".to_string(),
        return_session_id: Some("main-live-ph".to_string()),
        sub_session: Some(SubSessionContext {
        target: "subagent-live-ph".to_string(),
        name: "探索代理".to_string(),
        role: "subagent".to_string(),
        position: Some((1, 1)),
        showing_placeholder: false,
    }),
        subagent_runs: vec![SubagentViewRow {
        session_id: "subagent-live-ph".to_string(),
        description: "探索代理".to_string(),
        status: pony_agent_core::agent::tools::SubagentRunStatus::Running,
        error: None,
        started_at_ms: 1,
        finished_at_ms: None,
        model: None,
    }],
        ..Default::default()
    };

    let compact = render_first_row_compact(&mut state, 80);
    assert!(
        compact.contains("子智能体后台运行中（实时视图）"),
        "运行中子智能体视口应展示实时只读占位提示，实际: {compact}"
    );
    // 极窄终端安全不 panic
    let _ = render_first_row_compact(&mut state, 4);
    let _ = render_first_row_compact(&mut state, 10);

    // 非空输入抑制占位文案
    state.set_input("draft");
    let with_draft = render_first_row_compact(&mut state, 80);
    assert!(with_draft.contains("draft"));
    assert!(!with_draft.contains("子智能体后台运行中"));
    state.clear_input();

    // 已完成子智能体恢复默认占位文案
    state.subagent_runs[0].status = pony_agent_core::agent::tools::SubagentRunStatus::Completed;
    let completed = render_first_row_compact(&mut state, 80);
    assert!(completed.contains("写下任务，或输入/查看命令"));

    // 队友会话与主会话均保持默认占位文案
    state.subagent_runs[0].status = pony_agent_core::agent::tools::SubagentRunStatus::Running;
    state.session_id = "teammate-sess".to_string();
    state.sub_session = Some(SubSessionContext {
        target: "teammate-sess".to_string(),
        name: "架构师".to_string(),
        role: "teammate".to_string(),
        position: Some((1, 1)),
        showing_placeholder: false,
    });
    let teammate = render_first_row_compact(&mut state, 80);
    assert!(teammate.contains("写下任务，或输入/查看命令"));

    state.session_id = "main-live-ph".to_string();
    state.return_session_id = None;
    state.sub_session = None;
    let main_view = render_first_row_compact(&mut state, 80);
    assert!(main_view.contains("写下任务，或输入/查看命令"));
}
