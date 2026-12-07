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
    let mut state = TuiState::default();
    state.task_center = Some(task_center::TaskCenterState::new());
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
        },
        AgentRosterEntry {
            target: "worker-1".to_string(),
            name: "Ada".to_string(),
            role: "executor".to_string(),
            status: "inactive".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("sess-worker-1".to_string()),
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
        error: None,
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
            },
            jobs_panel::JobViewRow {
                id: "job-2".to_string(),
                command: "npm run build".to_string(),
                description: Some("第二条后台任务".to_string()),
                status: jobs_panel::JobStatus::Completed,
                started_at: 2,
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
        },
        AgentRosterEntry {
            target: "worker-b".to_string(),
            name: "Worker B".to_string(),
            role: "tester".to_string(),
            status: "provisioning".to_string(),
            driving: false,
            pending_inbox: 0,
            session_id: None,
        },
    ]));
    state.subagent_runs = vec![SubagentViewRow {
        session_id: "subagent-1".to_string(),
        description: "分析构建日志".to_string(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::Running,
        started_at_ms: 0,
        error: None,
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
fn task_center_arrow_guard_lets_ctrl_up_reach_return_to_main() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let bare_up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
    let bare_down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
    let ctrl_up = KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL);
    let ctrl_down = KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL);
    let alt_up = KeyEvent::new(KeyCode::Up, KeyModifiers::ALT);
    let shift_up = KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT);
    let ctrl_left = KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL);

    assert!(event_loop::task_center_consumes_arrow_key(&bare_up));
    assert!(event_loop::task_center_consumes_arrow_key(&bare_down));
    assert!(!event_loop::task_center_consumes_arrow_key(&ctrl_up));
    assert!(!event_loop::task_center_consumes_arrow_key(&ctrl_down));
    assert!(!event_loop::task_center_consumes_arrow_key(&alt_up));
    assert!(!event_loop::task_center_consumes_arrow_key(&shift_up));
    assert!(!event_loop::task_center_consumes_arrow_key(&ctrl_left));
    assert_eq!(
        sub_session_shortcut(&ctrl_up),
        Some(SubSessionShortcut::ReturnToMain),
        "Ctrl+↑ 穿透抽屉后必须命中 ReturnToMain 快捷键"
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
        "名册与 selected_index 发生变化时 sync_task_glance 必须返回 true 触发重绘与命中表失效"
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
        },
        AgentRosterEntry {
            target: "tm-interrupted".to_string(),
            name: "中断队友".to_string(),
            role: "worker".to_string(),
            status: "interrupted".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("sess-i".to_string()),
        },
        AgentRosterEntry {
            target: "tm-running".to_string(),
            name: "运行队友".to_string(),
            role: "worker".to_string(),
            status: "running".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("sess-r".to_string()),
        },
        AgentRosterEntry {
            target: "tm-prov".to_string(),
            name: "启动队友".to_string(),
            role: "worker".to_string(),
            status: "provisioning".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: None,
        },
        AgentRosterEntry {
            target: "tm-active".to_string(),
            name: "待命队友".to_string(),
            role: "worker".to_string(),
            status: "active".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("sess-a".to_string()),
        },
        AgentRosterEntry {
            target: "tm-inactive".to_string(),
            name: "停用队友".to_string(),
            role: "worker".to_string(),
            status: "inactive".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("sess-in".to_string()),
        },
    ]));
    state.subagent_runs = vec![SubagentViewRow {
        session_id: "sess-active-sub".to_string(),
        description: "当前子智能体".to_string(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::WaitingApproval,
        started_at_ms: 0,
        error: None,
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
    assert!(find_line("中断队友").contains('⊘'));
    assert!(find_line("运行队友").contains('●'));
    assert!(find_line("启动队友").contains('◌'));
    assert!(find_line("待命队友").contains('○'));
    assert!(find_line("停用队友").contains('○'));
    let sub_line = find_line("当前子智能体");
    assert!(sub_line.contains('⏸'), "WaitingApproval 应显示 ⏸: {sub_line}");
    assert!(sub_line.contains("[当前]"), "当前所在子智能体行应显示 [当前] 徽标: {sub_line}");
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
        error: None,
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
        },
        AgentRosterEntry {
            target: "tm-failed".to_string(),
            name: "失败".to_string(),
            role: "worker".to_string(),
            status: "failed".to_string(),
            pending_inbox: 0,
            driving: true,
            session_id: Some("s-f".to_string()),
        },
        AgentRosterEntry {
            target: "tm-interrupted".to_string(),
            name: "中断".to_string(),
            role: "worker".to_string(),
            status: "interrupted".to_string(),
            pending_inbox: 0,
            driving: true,
            session_id: Some("s-i".to_string()),
        },
        AgentRosterEntry {
            target: "tm-running".to_string(),
            name: "运行".to_string(),
            role: "worker".to_string(),
            status: "running".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("s-r".to_string()),
        },
        AgentRosterEntry {
            target: "tm-prov".to_string(),
            name: "启动".to_string(),
            role: "worker".to_string(),
            status: "provisioning".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: None,
        },
        AgentRosterEntry {
            target: "tm-active".to_string(),
            name: "待命".to_string(),
            role: "worker".to_string(),
            status: "active".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("s-a".to_string()),
        },
        AgentRosterEntry {
            target: "tm-inactive".to_string(),
            name: "停用".to_string(),
            role: "worker".to_string(),
            status: "inactive".to_string(),
            pending_inbox: 0,
            driving: false,
            session_id: Some("s-in".to_string()),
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

    // 1. 不可加载目标：保持抽屉打开
    let mut state = drawer_state_on(task_center::TaskCenterTab::Agents);
    state.session_id = main_id.clone();
    state.subagent_runs = vec![SubagentViewRow {
        session_id: "subagent-missing-store".to_string(),
        description: "未落库子代理".to_string(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::Running,
        started_at_ms: 0,
        error: None,
    }];
    enter_selected_agent_session(&mut state, &control_plane, &goal_cancel, &in_flight);
    assert!(state.task_center.is_some(), "目标不可加载时抽屉必须保持打开");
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
    enter_sub_session_at(&mut state, &control_plane, &candidates, 0, &goal_cancel);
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
        error: None,
    }];
    state.scroll_offset = 42;
    state.queued_user_messages.push("待发草稿".to_string());
    enter_selected_agent_session(&mut state, &control_plane, &goal_cancel, &in_flight);
    assert!(state.task_center.is_none(), "点选 [当前] 行应关闭抽屉");
    assert_eq!(state.scroll_offset, 42, "点选 [当前] 行不得重置滚动位置");
    assert_eq!(state.queued_user_messages.len(), 1, "点选 [当前] 行不得清空排队消息");
    assert_eq!(state.status_text, "已在当前会话");

    // 4. 切换到 teammate：文案应为队友且 return_session_id 仍指向最初主会话
    enter_sub_session_at(&mut state, &control_plane, &candidates, 1, &goal_cancel);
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
    assert!(is_session_mutating_command("/main"));
    assert!(is_session_mutating_command("/back"));
}


#[test]
fn streaming_enter_subagent_opens_readonly_preview_without_mutating_session() {
    let main_id = format!("main-stream-p3-{}", uuid::Uuid::new_v4());
    let sub_id = format!("subagent-stream-p3-{}", uuid::Uuid::new_v4());
    let mut store = pony_test_support::memory_only_session_store();
    store
        .append_turn_fallible(Some(&main_id), "主任务", "主回复", None, Vec::new())
        .expect("预置主会话");
    store
        .append_turn_fallible(
            Some(&sub_id),
            "排查抽屉 bug",
            "已定位到 [31mstatus_bar.rs[0m",
            None,
            Vec::new(),
        )
        .expect("预置子智能体会话");
    let runtime = pony_agent_core::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(store)
        .build();
    let control_plane = HostControlPlaneBuilder::new().runtime(runtime).build();
    let goal_cancel = GoalRoundCancelToken::new();
    let in_flight = TurnLoopInFlightRegistry::default();

    let mut state = drawer_state_on(task_center::TaskCenterTab::Agents);
    state.session_id = main_id.clone();
    state.mode = InteractionMode::PlanMode;
    state.is_streaming = true;
    state.subagent_runs = vec![SubagentViewRow {
        session_id: sub_id.clone(),
        description: "排查抽屉".to_string(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::Running,
        started_at_ms: 0,
        error: None,
    }];

    // 流式期点选子智能体：打开只读预览，不切 session_id，不打断流式态
    enter_selected_agent_session(&mut state, &control_plane, &goal_cancel, &in_flight);
    assert_eq!(state.mode, InteractionMode::AgentPreview);
    assert!(is_modal_mode(&state.mode), "AgentPreview 必须是模态覆盖层");
    assert!(state.task_center.is_none(), "打开只读预览后应收起底部抽屉");
    assert_eq!(state.session_id, main_id, "只读预览不得修改主会话 session_id");
    assert!(state.return_session_id.is_none(), "只读预览不得写入 return_session_id");
    assert!(state.is_streaming, "只读预览不得打断主会话流式态");

    // 渲染检查：含标题、运行中状态、只读提示，且 ANSI 转义已清洗
    let backend = ratatui::backend::TestBackend::new(90, 22);
    let mut terminal = ratatui::Terminal::new(backend).expect("创建测试终端");
    terminal
        .draw(|f| agent_preview::render_agent_preview(f, f.area(), &mut state))
        .expect("渲染只读预览");
    let dumped = dump_terminal_buf(terminal.backend().buffer());
    assert!(dumped.contains("子智能体 · 排查抽屉"), "预览标题应含子智能体描述: {dumped}");
    assert!(dumped.contains("运行中"), "预览标题应含状态: {dumped}");
    assert!(dumped.contains("只读预览"), "预览应标明只读: {dumped}");
    assert!(dumped.contains("status_bar.rs"), "预览正文应包含子会话回复: {dumped}");
    assert!(!dumped.contains("["), "预览正文不得残留原始 ANSI 转义");

    // 滚轮路由到 AgentPreview 且不穿透主消息区
    state.scroll_offset = 0;
    event_loop::route_scroll_wheel(&mut state, -3);
    assert_eq!(state.scroll_offset, 0, "AgentPreview 下滚轮不得穿透主聊天区");
    assert!(
        state.agent_preview.as_ref().is_some_and(|p| !p.follow_tail),
        "向上滚动应暂停 follow_tail"
    );

    // 500ms 刷新检测状态变更并返回 dirty
    state.subagent_runs[0].status =
        pony_agent_core::agent::orchestration::SubagentRunStatus::Completed;
    assert!(
        agent_preview::refresh_agent_preview(&mut state, &control_plane),
        "状态变更时 refresh_agent_preview 应返回 true"
    );
    assert_eq!(
        state.agent_preview.as_ref().map(|p| p.status_label.as_str()),
        Some("已完成")
    );
    assert!(
        !agent_preview::refresh_agent_preview(&mut state, &control_plane),
        "无变更时 refresh_agent_preview 应返回 false"
    );

    // 窄终端（20x6）渲染不得 panic，且 g/G 顶底滚动正常
    let narrow = ratatui::backend::TestBackend::new(20, 6);
    let mut narrow_term = ratatui::Terminal::new(narrow).expect("创建窄终端");
    narrow_term
        .draw(|f| agent_preview::render_agent_preview(f, f.area(), &mut state))
        .expect("窄终端渲染只读预览不得 panic");
    agent_preview::scroll_agent_preview_top(&mut state);
    assert_eq!(state.agent_preview.as_ref().map(|p| p.scroll), Some(0));
    assert!(state.agent_preview.as_ref().is_some_and(|p| !p.follow_tail));
    agent_preview::scroll_agent_preview_bottom(&mut state);
    assert!(state.agent_preview.as_ref().is_some_and(|p| p.follow_tail));

    // 关闭预览必须还原进入前的模式（PlanMode）
    agent_preview::close_agent_preview(&mut state);
    assert_eq!(state.mode, InteractionMode::PlanMode);
    assert!(state.agent_preview.is_none());

    // 流式期 ReturnToMain 仍必须被拦截（不打开预览、不切会话）
    state.return_session_id = Some(main_id.clone());
    state.session_id = sub_id.clone();
    state.task_center = Some(task_center::TaskCenterState::open_tab(
        task_center::TaskCenterTab::Agents,
    ));
    enter_selected_agent_session(&mut state, &control_plane, &goal_cancel, &in_flight);
    assert_eq!(state.session_id, sub_id, "流式期 ReturnToMain 必须被拦截");
    assert_ne!(state.mode, InteractionMode::AgentPreview);
    assert!(state.task_center.is_some(), "被拦截时抽屉应保持打开");
}


#[test]
fn agent_preview_teammate_title_sanitization_incremental_entries_and_reset_cleanup() {
    let main_id = format!("main-p3-extra-{}", uuid::Uuid::new_v4());
    let tm_id = format!("teammate-p3-extra-{}", uuid::Uuid::new_v4());
    let store = pony_test_support::memory_only_session_store();
    let runtime = pony_agent_core::agent::runtime::AgentRuntimeBuilder::new()
        .session_store(store)
        .build();
    let control_plane = HostControlPlaneBuilder::new().runtime(runtime).build();
    let goal_cancel = GoalRoundCancelToken::new();
    let in_flight = TurnLoopInFlightRegistry::default();
    in_flight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(main_id.clone());

    let mut state = drawer_state_on(task_center::TaskCenterTab::Agents);
    state.session_id = main_id.clone();
    state.is_streaming = false; // 仅 turn_loop_in_flight 在飞，仍应进入只读预览
    state.agent_roster_state = Some(AgentRosterState::new(vec![AgentRosterEntry {
        target: "alice".to_string(),
        name: "Alice[31m
Hacker[0m".to_string(),
        role: "reviewer	pro".to_string(),
        status: "running".to_string(),
        pending_inbox: 0,
        driving: true,
        session_id: Some(tm_id.clone()),
    }]));

    // 1. 打开队友只读预览：标题应清洗 ANSI 与换行，空历史显示占位提示
    enter_selected_agent_session(&mut state, &control_plane, &goal_cancel, &in_flight);
    assert_eq!(state.mode, InteractionMode::AgentPreview);
    let preview = state.agent_preview.as_ref().expect("应创建队友预览");
    assert_eq!(preview.title, "队友 · Alice Hacker（reviewer pro）");
    assert_eq!(preview.status_label, "运行中");
    assert!(preview.entries.is_empty());

    // 2. 队友状态变更 + 错误条目/消息增量刷新
    if let Some(roster) = state.agent_roster_state.as_mut() {
        roster.entries[0].status = "interrupted".to_string();
        roster.entries[0].driving = false;
    }
    assert!(
        agent_preview::refresh_agent_preview(&mut state, &control_plane),
        "队友状态变更时 refresh_agent_preview 应返回 true"
    );
    assert_eq!(
        state.agent_preview.as_ref().map(|p| p.status_label.as_str()),
        Some("已中断")
    );
    // 模拟子智能体运行产生 error 条目并验证增量刷新（preview.entries != next_entries）
    state.subagent_runs = vec![SubagentViewRow {
        session_id: tm_id.clone(),
        description: "测试".to_string(),
        status: pony_agent_core::agent::orchestration::SubagentRunStatus::Failed,
        started_at_ms: 0,
        error: Some("boom [31merr[0m".to_string()),
    }];
    assert!(
        agent_preview::refresh_agent_preview(&mut state, &control_plane),
        "entries 新增错误条目时 refresh_agent_preview 应返回 true"
    );
    let entries = &state.agent_preview.as_ref().unwrap().entries;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].role_label, "错误");
    assert_eq!(entries[0].body, "boom err");

    // 3. reset_session_scope 必须同时复位 mode 与 agent_preview（防止隐形模态锁死）
    state.reset_session_scope();
    assert_eq!(state.mode, InteractionMode::Normal);
    assert!(state.agent_preview.is_none());

    // 4. clear_messages 同样必须复位 AgentPreview 模态与状态
    assert!(agent_preview::open_agent_preview(
        &mut state,
        &control_plane,
        &task_center::AgentPick::Subagent {
            session_id: tm_id.clone(),
        },
    ));
    assert_eq!(state.mode, InteractionMode::AgentPreview);
    state.clear_messages();
    assert_eq!(state.mode, InteractionMode::Normal);
    assert!(state.agent_preview.is_none());
}
