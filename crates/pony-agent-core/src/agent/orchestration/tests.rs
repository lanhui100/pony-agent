//! `orchestration` 的内联测试模块（从 `orchestration.rs` 机械外移）。
//!
//! 为什么外移：`orchestration.rs` 因后台子智能体结算与控制面扩展涨到 3553 行，
//! 越过 3000 行门禁（scripts/check-file-size.mjs）。测试模块占 658 行且零外部代码消费者，
//! 外移后生产文件回落到 2895 行，测试仍随 `cargo test -p pony-agent-core --lib` 一并编译运行。
//!
//! 契约不变：模块路径由 `orchestration::team_state_holder_tests` 变为
//! `orchestration::tests::team_state_holder_tests`（仅文档引用，无代码消费者）。

#[cfg(test)]
pub(super) mod team_activity_and_task_tests {
    use super::super::*;

    fn task(id: &str, status: &str, owner: Option<&str>, blocked_by: &[&str]) -> TeamTaskItem {
        TeamTaskItem {
            task_id: id.to_string(),
            subject: format!("task {id}"),
            description: "d".to_string(),
            status: status.to_string(),
            owner: owner.map(str::to_string),
            revision: 1,
            write_scopes: Vec::new(),
            blocked_by: blocked_by.iter().map(|dep| dep.to_string()).collect(),
            created_at_ms: 1,
        }
    }

    #[test]
    fn task_write_scope_overlap_is_advisory_and_never_blocks_creation() {
        // P2-4：任务级 write_scopes 明确为 advisory —— 重叠只告警，绝不拦写
        // （决策见 ADR `2026-12-09-task-write-scope-advisory`）。
        let uid = Uuid::new_v4().simple().to_string();
        let base = format!("advisory-{uid}");
        {
            let mut lock = TEAM_STATE.tasks();
            let map = lock.get_or_insert_with(HashMap::new);
            map.insert(
                format!("{base}-a"),
                TeamTaskItem {
                    task_id: format!("{base}-a"),
                    subject: "A".to_string(),
                    description: "d".to_string(),
                    status: "in_progress".to_string(),
                    owner: Some("worker-a".to_string()),
                    revision: 1,
                    write_scopes: vec!["src/agent".to_string()],
                    blocked_by: Vec::new(),
                    created_at_ms: 1,
                },
            );
            // 已完成任务不参与重叠判定（不再是并发写风险）。
            map.insert(
                format!("{base}-done"),
                TeamTaskItem {
                    task_id: format!("{base}-done"),
                    subject: "done".to_string(),
                    description: "d".to_string(),
                    status: "completed".to_string(),
                    owner: None,
                    revision: 1,
                    write_scopes: vec!["src/agent".to_string()],
                    blocked_by: Vec::new(),
                    created_at_ms: 1,
                },
            );
        }

        // 父子嵌套 ⇒ 告警；与已完成任务重叠 ⇒ 不告警。
        let warnings =
            task_write_scope_overlap_warnings(&["src".to_string()], Some(&format!("{base}-new")));
        assert_eq!(warnings.len(), 1, "只应与在办任务告警：{warnings:?}");
        assert!(
            warnings[0].contains(&format!("{base}-a")) && warnings[0].contains("advisory only"),
            "告警必须点名重叠任务并标明 advisory：{warnings:?}"
        );

        // 完全不重叠 ⇒ 无告警；空写域 ⇒ 无告警。
        assert!(
            task_write_scope_overlap_warnings(&["docs".to_string()], None).is_empty(),
            "不重叠不得告警"
        );
        assert!(task_write_scope_overlap_warnings(&[], None).is_empty());

        // 关键：重叠绝不拦写 —— 创建带重叠写域的任务必须成功。
        let created = team_task_create_as(
            TeamTaskCreateArgs {
                subject: "overlapping".to_string(),
                description: "d".to_string(),
                write_scopes: Some(vec!["src/agent".to_string()]),
                blocked_by: None,
            },
            &TeamCaller::lead(),
        )
        .expect("任务级写域重叠是 advisory，不得阻止创建");
        assert_eq!(created.write_scopes, vec!["src/agent".to_string()]);

        // 清场：避免污染同进程其它用例。
        let mut lock = TEAM_STATE.tasks();
        if let Some(map) = lock.as_mut() {
            map.remove(&format!("{base}-a"));
            map.remove(&format!("{base}-done"));
            map.remove(&created.task_id);
        }
    }

    #[test]
    fn wait_on_activity_times_out_without_edges() {
        let activity = TeamActivity::new();
        let started = Instant::now();
        let changed = wait_on_team_activity(&activity, 0, Duration::from_millis(80));
        assert!(!changed, "无团队边沿时必须超时返回 false（禁止假成功）");
        assert!(
            started.elapsed() >= Duration::from_millis(60),
            "必须真的等待，而不是立即返回"
        );
    }

    #[test]
    fn wait_on_activity_wakes_on_edge() {
        let activity = std::sync::Arc::new(TeamActivity::new());
        let bumper = std::sync::Arc::clone(&activity);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            bump_activity_instance(&bumper);
        });
        let started = Instant::now();
        let changed = wait_on_team_activity(&activity, 0, Duration::from_secs(5));
        handle.join().expect("bumper thread");
        assert!(changed, "边沿发生后等待者必须被唤醒");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "唤醒不得落到超时分支"
        );
    }

    #[test]
    fn wait_on_activity_returns_immediately_when_baseline_is_stale() {
        let activity = TeamActivity::new();
        bump_activity_instance(&activity);
        let started = Instant::now();
        assert!(wait_on_team_activity(&activity, 0, Duration::from_secs(5)));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "基线之后已有边沿时必须立即返回"
        );
    }

    #[test]
    fn task_text_budget_and_write_scopes_fail_closed() {
        assert!(validate_task_text("", "d").is_err());
        assert!(validate_task_text(&"x".repeat(MAX_TASK_SUBJECT_CHARS + 1), "d").is_err());
        assert!(validate_task_text(&"x".repeat(MAX_TASK_DESCRIPTION_CHARS + 1), "d").is_err());
        assert!(validate_task_text("ok", "d").is_ok());

        assert!(normalize_write_scopes(vec!["/etc".to_string()]).is_err());
        assert!(normalize_write_scopes(vec!["../x".to_string()]).is_err());
        assert!(normalize_write_scopes(vec![" ".to_string()]).is_err());
        assert!(normalize_write_scopes(vec!["./src".to_string()]).is_err());
        for bad_wildcard in ["src/*", "src/**/nested", "src/a?", "src/[ab]"] {
            let err = normalize_write_scopes(vec![bad_wildcard.to_string()])
                .expect_err(&format!("unsupported wildcard `{bad_wildcard}` must fail at validation"));
            assert!(
                err.contains("unsupported wildcard"),
                "错误必须点明不支持通配符：{err}"
            );
        }
        assert_eq!(
            normalize_write_scopes(vec![
                "src/a".to_string(),
                "src/a".to_string(),
                ".dev-team/x/**".to_string(),
                "src/b".to_string()
            ])
            .expect("normalize"),
            vec![
                "src/a".to_string(),
                ".dev-team/x/**".to_string(),
                "src/b".to_string()
            ]
        );
    }

    #[test]
    fn dependencies_are_validated_for_self_duplicates_cycles_and_readiness() {
        let mut map: HashMap<String, TeamTaskItem> = HashMap::new();
        map.insert("task-a".to_string(), task("task-a", "pending", None, &[]));
        map.insert(
            "task-b".to_string(),
            task("task-b", "pending", None, &["task-a"]),
        );

        assert!(validate_dependencies(&map, "task-c", &["task-a".to_string()]).is_ok());
        assert!(validate_dependencies(&map, "task-c", &["task-c".to_string()]).is_err());
        assert!(validate_dependencies(
            &map,
            "task-c",
            &["task-a".to_string(), "task-a".to_string()]
        )
        .is_err());
        assert!(validate_dependencies(&map, "task-c", &["task-missing".to_string()]).is_err());

        // task-b → task-a 无环；task-a → task-b 成环。
        assert!(!has_dependency_cycle(
            &map,
            "task-c",
            &["task-b".to_string()]
        ));
        assert!(has_dependency_cycle(
            &map,
            "task-a",
            &["task-b".to_string()]
        ));

        let mut ready_map: HashMap<String, TeamTaskItem> = HashMap::new();
        ready_map.insert("task-a".to_string(), task("task-a", "completed", None, &[]));
        assert!(task_ready(
            &ready_map,
            &task("task-b", "pending", None, &["task-a"])
        ));
        assert!(!task_ready(
            &ready_map,
            &task("task-b", "pending", None, &["task-a", "task-x"])
        ));
        ready_map.insert(
            "task-a".to_string(),
            task("task-a", "in_progress", None, &[]),
        );
        assert!(!task_ready(
            &ready_map,
            &task("task-b", "pending", None, &["task-a"])
        ));
    }

    #[test]
    fn task_mutation_authorization_is_owner_or_lead_only() {
        let lead = TeamCaller::lead();
        let teammate = TeamCaller {
            name: "reviewer".to_string(),
            is_lead: false,
            resolved: true,
        };
        let owned = task("task-a", "in_progress", Some("reviewer"), &[]);
        let foreign = task("task-b", "in_progress", Some("executor"), &[]);
        let unowned = task("task-c", "pending", None, &[]);
        assert!(authorize_task(&lead, &owned).is_ok());
        assert!(authorize_task(&teammate, &owned).is_ok());
        assert!(authorize_task(&teammate, &foreign).is_err());
        assert!(authorize_task(&teammate, &unowned).is_err());
    }
}

/// 2026-11-25：子智能体运行注册表与「宿主会话归属」的隔离语义。
///
/// 这些注册表只承载 TUI 可见性，不参与权限/生命周期裁决；用例断言的是**隔离与终态迁移**
/// 两条不变量（跨会话不得串话、引擎换 id 不得留幽灵「运行中」）。
#[cfg(test)]
pub(super) mod subagent_and_host_session_tests {
    use super::super::*;

    #[test]
    fn subagent_runs_are_isolated_per_parent_session() {
        let mine = "host-subagent-mine";
        let other = "host-subagent-other";
        register_subagent_run("subagent-mine-1", "梳理调用链", Some(mine));
        register_subagent_run("subagent-other-1", "别人的子代理", Some(other));
        // 无宿主归属（内部直调）不得串到任何会话。
        register_subagent_run("subagent-orphan", "无归属", None);

        let listed = list_subagent_runs_for_session(mine);
        let ids: Vec<&str> = listed.iter().map(|run| run.session_id.as_str()).collect();
        assert!(
            ids.contains(&"subagent-mine-1"),
            "本会话子代理必须可见：{ids:?}"
        );
        assert!(
            !ids.contains(&"subagent-other-1"),
            "别的会话的子代理不得串入：{ids:?}"
        );
        assert!(
            !ids.contains(&"subagent-orphan"),
            "无宿主归属的子代理不归任何会话：{ids:?}"
        );
        assert_eq!(listed[0].status, SubagentRunStatus::Running, "登记即运行中");

        // 空宿主会话 ⇒ 空列表（不把「无归属」读成「全量」）。
        assert!(list_subagent_runs_for_session("  ").is_empty());
    }

    #[test]
    fn finishing_a_subagent_run_updates_status_and_error() {
        let host = "host-subagent-finish";
        register_subagent_run("subagent-finish-1", "跑测试", Some(host));
        finish_subagent_run("subagent-finish-1", SubagentRunStatus::Failed, Some("boom"));
        let run = list_subagent_runs_for_session(host)
            .into_iter()
            .find(|run| run.session_id == "subagent-finish-1")
            .expect("记录必须存在");
        assert_eq!(run.status, SubagentRunStatus::Failed);
        assert_eq!(run.error.as_deref(), Some("boom"));
        assert!(run.status.needs_attention(), "失败必须计入需关注");
        assert!(!run.status.is_running(), "终态不再算运行中");
    }

    #[test]
    fn rebind_moves_run_to_engine_resolved_session_id() {
        let host = "host-subagent-rebind";
        register_subagent_run("subagent-pre-allocated", "迁移用例", Some(host));
        rebind_subagent_run("subagent-pre-allocated", "subagent-engine-real");
        let runs = list_subagent_runs_for_session(host);
        assert!(
            runs.iter()
                .any(|run| run.session_id == "subagent-engine-real"),
            "必须迁移到引擎真实 id：{runs:?}"
        );
        assert!(
            !runs
                .iter()
                .any(|run| run.session_id == "subagent-pre-allocated"),
            "旧 id 不得残留（否则页签留一条永不结束的运行中）：{runs:?}"
        );
    }

    #[test]
    fn teammate_host_session_round_trips_and_resolves_team_caller() {
        let host = "host-team-owner";
        // 队友子会话 → 宿主会话的反查依赖 `TEAM_STATE.teammate_sessions`（登记 teammate 时写入）。
        set_teammate_session("worker-host-test", "team-worker-host-test-0001");
        set_teammate_host_session("worker-host-test", host);

        assert_eq!(
            teammate_host_session("worker-host-test").as_deref(),
            Some(host),
            "队友宿主归属必须可回读"
        );
        assert_eq!(
            host_session_for_caller(Some("team-worker-host-test-0001")).as_deref(),
            Some(host),
            "队友会话必须反查到宿主会话"
        );
        assert_eq!(
            host_session_for_caller(Some(host)).as_deref(),
            Some(host),
            "宿主会话归属就是它自己"
        );
        assert!(host_session_for_caller(None).is_none(), "无上下文 ⇒ 无归属");
    }

    #[test]
    fn list_agents_for_session_drops_lead_and_foreign_members() {
        let host = "host-agents-owner";
        let other = "host-agents-other";
        let mut member = TeammateMember {
            target: "agent-host-test".to_string(),
            name: "Ada".to_string(),
            role: "executor".to_string(),
            status: TeammateStatus::Active,
            description: String::new(),
            is_driving: false,
            last_error: None,
            model: None,
            started_at_ms: None,
            finished_at_ms: None, preset_id: None,
            write_scopes: None,
            last_completed_message: None,
            runtime_status_text: None,
            output_preview: None,
        };
        {
            let mut lock = TEAM_STATE.teammates();
            let map = lock.get_or_insert_with(HashMap::new);
            map.insert(member.target.clone(), member.clone());
            member.target = "agent-host-other".to_string();
            member.name = "Bob".to_string();
            map.insert(member.target.clone(), member);
        }
        set_teammate_host_session("agent-host-test", host);
        set_teammate_host_session("agent-host-other", other);

        let mine = list_agents_for_session(host).expect("名册读取必须成功");
        let targets: Vec<&str> = mine.agents.iter().map(|m| m.target.as_str()).collect();
        assert!(
            targets.contains(&"agent-host-test"),
            "本会话队友必须可见：{targets:?}"
        );
        assert!(
            !targets.contains(&"agent-host-other"),
            "别的会话队友不得串入：{targets:?}"
        );
        assert!(
            !targets.contains(&"lead"),
            "伪成员 lead 不得进入会话视图：{targets:?}"
        );
    }

    #[test]
    fn team_task_list_for_session_filters_by_creator_host() {
        let host = "host-task-owner";
        let other = "host-task-other";
        let create = |subject: &str| {
            team_task_create(TeamTaskCreateArgs {
                subject: subject.to_string(),
                description: "d".to_string(),
                write_scopes: None,
                blocked_by: None,
            })
            .expect("任务创建必须成功")
        };
        let mine = create("本会话任务");
        let foreign = create("别的会话任务");
        set_team_task_host_session(&mine.task_id, host);
        set_team_task_host_session(&foreign.task_id, other);

        let listed = team_task_list_for_session(host).expect("任务列表必须成功");
        let ids: Vec<&str> = listed.tasks.iter().map(|t| t.task_id.as_str()).collect();
        assert!(
            ids.contains(&mine.task_id.as_str()),
            "本会话任务必须可见：{ids:?}"
        );
        assert!(
            !ids.contains(&foreign.task_id.as_str()),
            "别的会话任务不得串入：{ids:?}"
        );
    }
}

/// `TeamState` 作为「唯一持有者」的自证：复位真的把**每一张表**都清掉。
///
/// 用**局部实例**而不是进程全局状态：全局 `TEAM_STATE` 在 `cargo test --lib` 里被同进程
/// 并行用例共享，任何全局清零都会造成互染；局部实例既验证了复位覆盖面，又不碰生产状态。
#[cfg(test)]
pub(super) mod team_state_holder_tests {
    use super::super::*;

    #[test]
    fn reset_fields_clears_every_team_state_field() {
        // Arrange：把全部表写成非空（用字段访问器直写，避免依赖其他公开 API 的副作用）。
        use std::collections::HashSet;
        let mut state = TeamState::new();
        state
            .driving()
            .get_or_insert_with(HashSet::new)
            .insert("reset-target".to_string());
        state
            .interrupted()
            .get_or_insert_with(HashSet::new)
            .insert("reset-target".to_string());
        state.tasks().get_or_insert_with(HashMap::new);
        state.teammates().get_or_insert_with(HashMap::new);
        state.inboxes().get_or_insert_with(HashMap::new);
        state.teammate_providers().get_or_insert_with(HashMap::new);
        state.teammate_sessions().get_or_insert_with(HashMap::new);
        state
            .teammate_host_sessions()
            .get_or_insert_with(HashMap::new);
        state
            .team_task_host_sessions()
            .get_or_insert_with(HashMap::new);
        state
            .teammate_traceparents()
            .get_or_insert_with(HashMap::new);
        state.subagent_runs().get_or_insert_with(VecDeque::new);
        state
            .subagent_settlements()
            .get_or_insert_with(HashMap::new);
        state.delivery_dedups().get_or_insert_with(HashMap::new);
        state.teammate_write_scopes().get_or_insert_with(HashMap::new);
        state.teammate_allowed_tools().get_or_insert_with(HashMap::new);

        // Act
        state.reset_fields();

        // Assert：全部字段回到 `None`（复位语义是「回到未建表」，不是「清成空表」）。
        assert!(state.driving().is_none(), "driving 必须清空");
        assert!(state.interrupted().is_none(), "interrupted 必须清空");
        assert!(state.tasks().is_none(), "tasks 必须清空");
        assert!(state.teammates().is_none(), "teammates 必须清空");
        assert!(state.inboxes().is_none(), "inboxes 必须清空");
        assert!(
            state.teammate_providers().is_none(),
            "teammate_providers 必须清空"
        );
        assert!(
            state.teammate_sessions().is_none(),
            "teammate_sessions 必须清空"
        );
        assert!(
            state.teammate_host_sessions().is_none(),
            "teammate_host_sessions 必须清空"
        );
        assert!(
            state.team_task_host_sessions().is_none(),
            "team_task_host_sessions 必须清空"
        );
        assert!(
            state.teammate_traceparents().is_none(),
            "teammate_traceparents 必须清空"
        );
        assert!(state.subagent_runs().is_none(), "subagent_runs 必须清空");
        assert!(
            state.subagent_settlements().is_none(),
            "subagent_settlements 必须清空"
        );
        assert!(state.delivery_dedups().is_none(), "delivery_dedups 必须清空");
        assert!(
            state.teammate_write_scopes().is_none(),
            "teammate_write_scopes 必须清空"
        );
        assert!(
            state.teammate_allowed_tools().is_none(),
            "teammate_allowed_tools 必须清空"
        );
    }
}

#[cfg(test)]
pub(super) mod subagent_settlement_and_control_tests {
    use super::super::*;
    use crate::agent::subagent_runtime::{
        enter_active_subagent_scope, SubagentRunOutcome, SubagentRunRequest, SubagentRuntimeScope,
        SubagentTurnEngine,
    };
    use std::sync::{Arc, Mutex};

    struct MockControlEngine {
        seen_timeouts: Arc<Mutex<Vec<u64>>>,
        cancelled_ids: Arc<Mutex<Vec<String>>>,
        output_text: String,
    }

    impl SubagentTurnEngine for MockControlEngine {
        fn run_turn(&self, _prompt: &str, _timeout_ms: u64) -> Result<SubagentRunOutcome, String> {
            unreachable!("orchestration always invokes run_turn_request")
        }

        fn run_turn_request(
            &self,
            request: &SubagentRunRequest<'_>,
        ) -> Result<SubagentRunOutcome, String> {
            self.seen_timeouts.lock().unwrap().push(request.timeout_ms);
            Ok(SubagentRunOutcome {
                final_text: self.output_text.clone(),
                session_id: request
                    .session_id
                    .unwrap_or("subagent-mock-fallback")
                    .to_string(),
            })
        }

        fn cancel_session(&self, session_id: &str) -> bool {
            self.cancelled_ids
                .lock()
                .unwrap()
                .push(session_id.to_string());
            true
        }
    }

    #[test]
    fn subagent_defaults_to_zero_timeout_and_forwards_explicit_timeout() {
        let scope = Arc::new(SubagentRuntimeScope::new(Some(4)));
        let seen_timeouts = Arc::new(Mutex::new(Vec::new()));
        let cancelled_ids = Arc::new(Mutex::new(Vec::new()));
        scope.set_engine(Arc::new(MockControlEngine {
            seen_timeouts: Arc::clone(&seen_timeouts),
            cancelled_ids,
            output_text: "done".to_string(),
        }));
        let _guard = enter_active_subagent_scope(scope);

        let default_args: SubagentArgs = serde_json::from_value(serde_json::json!({
            "prompt": "check",
            "description": "默认不限时",
            "run_in_background": false
        }))
        .expect("反序列化 SubagentArgs 必须成功");
        assert!(default_args.timeout_ms.is_none());
        let _ = subagent_in_workspace_with_context(
            default_args,
            None,
            None,
            Some("host-timeout-default"),
            None,
        )
        .expect("默认超时 subagent 必须成功");

        let explicit_args = SubagentArgs {
            prompt: "check".to_string(),
            description: "显式限时".to_string(),
            run_in_background: Some(false),
            fork_from: None,
            resume_subagent_id: None,
            fork_context: Some(false),
            provider_id: None,
            model_id: None,
            write_scopes: None,
            allowed_tools: None,
            use_worktree: None,
            timeout_ms: Some(45_000),
            model: None,
            tier: None,
            required_capabilities: None,
            reasoning_effort: None, preset: None,
            timeout: None,
            external_agent: None,
            name: None,
            role: None,
        };
        let _ = subagent_in_workspace_with_context(
            explicit_args,
            None,
            None,
            Some("host-timeout-explicit"),
            None,
        )
        .expect("显式超时 subagent 必须成功");

        assert_eq!(*seen_timeouts.lock().unwrap(), vec![0, 45_000]);
    }

    #[test]
    fn background_settlement_records_output_preview_and_isolates_by_parent_session() {
        let host_a = format!("host-settle-a-{}", Uuid::new_v4());
        let host_b = format!("host-settle-b-{}", Uuid::new_v4());
        let sub_ok = format!("subagent-ok-{}", Uuid::new_v4());
        let sub_to = format!("subagent-to-{}", Uuid::new_v4());

        register_subagent_run(&sub_ok, "修复测试A", Some(&host_a));
        register_subagent_run(&sub_to, "检查B", Some(&host_b));

        settle_background_subagent(
            &sub_ok,
            Some(&host_a),
            "修复测试A",
            Ok(SubagentRunOutcome {
                final_text: "已修复 3 个类型错误".to_string(),
                session_id: sub_ok.clone(),
            }),
        );
        settle_background_subagent(
            &sub_to,
            Some(&host_b),
            "检查B",
            Err("subagent_timeout: cancelled after 50ms".to_string()),
        );

        let run_a = list_subagent_runs_for_session(&host_a)
            .into_iter()
            .find(|r| r.session_id == sub_ok)
            .expect("host_a 必须存在记录");
        assert_eq!(run_a.status, SubagentRunStatus::Completed);
        assert!(run_a.finished_at_ms.is_some());
        assert_eq!(
            run_a.output_preview.as_deref(),
            Some("已修复 3 个类型错误")
        );

        let drained_a = drain_subagent_settlements_for_session(&host_a);
        assert_eq!(drained_a.len(), 1);
        assert_eq!(drained_a[0].subagent_id, sub_ok);
        assert_eq!(drained_a[0].stop_reason, "completed");
        assert!(
            drain_subagent_settlements_for_session(&host_a).is_empty(),
            "drain 后不得重复消费"
        );

        let drained_b = drain_subagent_settlements_for_session(&host_b);
        assert_eq!(drained_b.len(), 1);
        assert_eq!(drained_b[0].subagent_id, sub_to);
        assert_eq!(drained_b[0].stop_reason, "timeout");
        assert!(drained_b[0]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("subagent_timeout")));

        let formatted = format_subagent_settlement_message(&[drained_a[0].clone(), drained_b[0].clone()]);
        assert!(formatted.contains("[子智能体结算通知]"));
        assert!(formatted.contains(&sub_ok));
        assert!(formatted.contains(&sub_to));
        assert!(formatted.contains("已完成"));
        assert!(formatted.contains("已超时"));
    }

    #[test]
    fn list_agents_for_session_includes_subagents_and_interrupt_cancels_engine() {
        let scope = Arc::new(SubagentRuntimeScope::new(Some(4)));
        let seen_timeouts = Arc::new(Mutex::new(Vec::new()));
        let cancelled_ids = Arc::new(Mutex::new(Vec::new()));
        scope.set_engine(Arc::new(MockControlEngine {
            seen_timeouts,
            cancelled_ids: Arc::clone(&cancelled_ids),
            output_text: "ok".to_string(),
        }));
        let _guard = enter_active_subagent_scope(scope);

        let host = format!("host-control-{}", Uuid::new_v4());
        let sub_id = format!("subagent-ctrl-{}", Uuid::new_v4());
        register_subagent_run(&sub_id, "控制面单测", Some(&host));

        let global_roster = list_agents().expect("全局名册必须成功");
        assert!(
            global_roster.subagents.is_empty(),
            "无参全局 list_agents() 必须维持 subagents 为空以兼容旧测试"
        );

        let session_roster = list_agents_for_session(&host).expect("会话名册必须成功");
        assert!(
            session_roster
                .subagents
                .iter()
                .any(|r| r.session_id == sub_id && r.status == SubagentRunStatus::Running),
            "会话名册必须包含运行中的子智能体"
        );

        let res = interrupt_agent_as(
            InterruptAgentArgs {
                target: sub_id.clone(),
                reason: Some("user stop".to_string()),
            },
            &TeamCaller::lead(),
        )
        .expect("interrupt_agent_as 必须支持中断 subagent_id");
        assert!(res.success);
        assert_eq!(res.previous_status, TeammateStatus::Running);
        assert_eq!(res.new_status, TeammateStatus::Interrupted);
        assert_eq!(cancelled_ids.lock().unwrap().as_slice(), &[sub_id.as_str()]);

        let updated = list_subagent_runs_for_session(&host)
            .into_iter()
            .find(|r| r.session_id == sub_id)
            .expect("子记录仍应保留");
        assert_eq!(updated.status, SubagentRunStatus::Failed);
        assert_eq!(updated.error.as_deref(), Some("subagent_cancelled"));
    }

    #[test]
    fn wait_agent_for_session_wakes_when_running_subagent_finishes() {
        let _global_lock = LEAD_INBOX_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let host = format!("host-wait-sub-{}", Uuid::new_v4());
        let other_host = format!("host-wait-other-{}", Uuid::new_v4());
        let sub_id = format!("subagent-wait-{}", Uuid::new_v4());
        register_subagent_run(&sub_id, "等待测试", Some(&host));

        let idle_other = wait_agent_for_session(
            WaitAgentArgs {
                timeout_ms: Some(10_000),
            },
            &TeamCaller::lead(),
            Some(&other_host),
        )
        .expect("无活跃对象时应立即返回");
        assert_eq!(
            idle_other.no_progress.as_ref().map(|p| p.reason.as_str()),
            Some("no-active-peer")
        );

        let finish_id = sub_id.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(60));
            finish_subagent_run_with_output(
                &finish_id,
                SubagentRunStatus::Completed,
                None,
                Some("ok"),
            );
        });

        let wait_res = wait_agent_for_session(
            WaitAgentArgs {
                timeout_ms: Some(10_000),
            },
            &TeamCaller::lead(),
            Some(&host),
        )
        .expect("有运行中子智能体时应等待并在结算时唤醒");
        handle.join().unwrap();
        assert!(!wait_res.timed_out);
        assert!(wait_res.no_progress.is_none());
    }

    #[test]
    fn settle_background_subagent_preserves_waiting_approval_cancelled_and_rebind() {
        let host = format!("host-settle-wa-{}", Uuid::new_v4());
        let pre_id = format!("subagent-pre-{}", Uuid::new_v4());
        let real_id = format!("subagent-real-{}", Uuid::new_v4());
        register_subagent_run(&pre_id, "等待审批子代理", Some(&host));
        set_subagent_run_status(&pre_id, SubagentRunStatus::WaitingApproval, None);

        // 覆盖 bg_id != resolved_id 的原子 rebind + 保态
        settle_background_subagent(
            &pre_id,
            Some(&host),
            "等待审批子代理",
            Ok(SubagentRunOutcome {
                final_text: "等待用户确认".to_string(),
                session_id: real_id.clone(),
            }),
        );
        assert_eq!(
            subagent_run_status(&real_id),
            Some(SubagentRunStatus::WaitingApproval),
            "rebind 后 WaitingApproval 不得被覆盖为 Completed"
        );

        let cancel_id = format!("subagent-cancel-{}", Uuid::new_v4());
        register_subagent_run(&cancel_id, "取消子代理", Some(&host));
        set_subagent_run_status(&cancel_id, SubagentRunStatus::Failed, Some("subagent_cancelled"));

        settle_background_subagent(
            &cancel_id,
            Some(&host),
            "取消子代理",
            Ok(SubagentRunOutcome {
                final_text: String::new(),
                session_id: cancel_id.clone(),
            }),
        );
        let cancelled_run = list_subagent_runs_for_session(&host)
            .into_iter()
            .find(|run| run.session_id == cancel_id)
            .expect("应保留取消子代理记录");
        assert_eq!(cancelled_run.status, SubagentRunStatus::Failed);
        assert_eq!(cancelled_run.error.as_deref(), Some("subagent_cancelled"));

        let notices = drain_subagent_settlements_for_session(&host);
        assert_eq!(notices.len(), 2);
        assert_eq!(notices[0].subagent_id, real_id);
        assert_eq!(notices[0].stop_reason, "waiting_approval");
        let rendered = format_single_settlement_line(&notices[0]);
        assert!(rendered.contains("等待审批"), "WaitingApproval 通知应格式化为等待审批: {rendered}");
        assert!(!rendered.contains("执行失败"), "WaitingApproval 不得误标为执行失败: {rendered}");
        assert_eq!(notices[1].stop_reason, "cancelled");
        assert_eq!(notices[1].error.as_deref(), Some("subagent_cancelled"));
    }

    #[test]
    fn settle_subagent_run_ok_preserves_waiting_approval_for_sync_path() {
        let host = format!("host-sync-wa-{}", Uuid::new_v4());
        let sub_id = format!("subagent-sync-wa-{}", Uuid::new_v4());
        register_subagent_run(&sub_id, "同步等待审批", Some(&host));
        set_subagent_run_status(&sub_id, SubagentRunStatus::WaitingApproval, None);

        let (status, label, err) = settle_subagent_run_ok(&sub_id, &sub_id, Some("请确认"));
        assert_eq!(status, SubagentRunStatus::WaitingApproval);
        assert_eq!(label, "waiting_approval");
        assert_eq!(err, None);
        assert_eq!(subagent_run_status(&sub_id), Some(SubagentRunStatus::WaitingApproval));

        // Failed 且 error 为 None 时不得被误判为 completed
        let empty_fail_id = format!("subagent-empty-fail-{}", Uuid::new_v4());
        register_subagent_run(&empty_fail_id, "无文案失败", Some(&host));
        set_subagent_run_status(&empty_fail_id, SubagentRunStatus::Failed, None);
        let (f_status, f_label, f_err) = settle_subagent_run_ok(&empty_fail_id, &empty_fail_id, None);
        assert_eq!(f_status, SubagentRunStatus::Failed);
        assert_eq!(f_label, "failed");
        assert_eq!(f_err, None);
    }

    struct TeammateCleanupGuard(Vec<String>);
    impl TeammateCleanupGuard {
        fn new(targets: impl IntoIterator<Item = String>) -> Self {
            Self(targets.into_iter().collect())
        }
    }
    impl Drop for TeammateCleanupGuard {
        fn drop(&mut self) {
            for raw in &self.0 {
                let target = normalize_target(raw);
                for key in [raw.as_str(), target.as_str()] {
                    if let Some(m) = TEAM_STATE.teammates().as_mut() { m.remove(key); }
                    if let Some(m) = TEAM_STATE.inboxes().as_mut() { m.remove(key); }
                    if let Some(m) = TEAM_STATE.teammate_sessions().as_mut() { m.remove(key); }
                    if let Some(m) = TEAM_STATE.teammate_host_sessions().as_mut() { m.remove(key); }
                    if let Some(m) = TEAM_STATE.teammate_write_scopes().as_mut() { m.remove(key); }
                    if let Some(m) = TEAM_STATE.teammate_allowed_tools().as_mut() { m.remove(key); }
                    if let Some(m) = TEAM_STATE.teammate_last_active_ms().as_mut() { m.remove(key); }
                }
            }
        }
    }
    static LEAD_INBOX_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn should_requeue_on_drive_error_blocks_post_turn_and_deterministic_rejections() {
        assert!(should_requeue_on_drive_error("subagent_busy: queue full"));
        assert!(should_requeue_on_drive_error("subagent_queue_full: congested"));
        assert!(!should_requeue_on_drive_error("subagent_timeout: cancelled"));
        assert!(!should_requeue_on_drive_error("subagent_cancelled"));
        assert!(!should_requeue_on_drive_error("subagent_engine_panicked"));
        assert!(!should_requeue_on_drive_error("subagent_engine_worker_disconnected"));
        assert!(!should_requeue_on_drive_error("write_scope_violation: modified outside"));
        assert!(!should_requeue_on_drive_error("subagent_recursion_denied: max depth 1"));
        assert!(!should_requeue_on_drive_error("prompt_too_large: 999999"));
    }

    #[test]
    fn write_scope_violation_does_not_requeue_already_executed_teammate_messages() {
        let _lead_lock = LEAD_INBOX_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        struct FailEngine(&'static str);
        impl crate::agent::subagent_runtime::SubagentTurnEngine for FailEngine {
            fn run_turn(&self, _prompt: &str, _timeout_ms: u64) -> Result<SubagentRunOutcome, String> {
                Err(self.0.to_string())
            }
        }

        let scope = Arc::new(SubagentRuntimeScope::new(Some(4)));
        scope.set_engine(Arc::new(FailEngine(
            "write_scope_violation: subagent modified files outside allowed write_scopes",
        )));
        let _guard = enter_active_subagent_scope(scope);

        let name = format!("tm-no-requeue-{}", &Uuid::new_v4().simple().to_string()[..8]);
        let _cleanup = TeammateCleanupGuard::new([name.clone()]);
        let (spawned, target, _prompt) = register_teammate(
            SpawnTeammateArgs {
                name,
                role: Some("executor".to_string()),
                description: "test no requeue".to_string(),
                prompt: String::new(),
                context: None,
                provider_id: None,
                model_id: None,
                write_scopes: Some(vec!["scripts/a.mjs".to_string()]),
                allowed_tools: None,
                use_worktree: None,
                model: None,
                tier: None,
                required_capabilities: None,
                reasoning_effort: None,
                preset: None,
                timeout: None,
                external_agent: None,
            },
            &TeamCaller::lead(),
        )
        .expect("register teammate");

        let _ = enqueue_message(SendMessageArgs {
            target: target.clone(),
            message: "do work once".to_string(),
            mode: Some(MessageDeliveryMode::Queue),
        })
        .expect("enqueue");

        let err = drive_teammate_turn(&target).expect_err("must return write_scope_violation");
        assert!(err.starts_with("write_scope_violation"));
        assert_eq!(
            inbox_pending_len(&target),
            0,
            "post-turn write_scope_violation must NOT requeue already executed message"
        );
        let roster = list_agents().expect("list_agents");
        let member = roster
            .agents
            .into_iter()
            .find(|m| m.target == spawned.member.target)
            .expect("member exists");
        assert_eq!(member.status, TeammateStatus::Failed);
        assert!(member.last_error.as_deref().is_some_and(|e| e.contains("write_scope_violation")));

        let lead_msgs = drain_inbox(ReadInboxArgs {
            target: LEAD_TARGET.to_string(),
        })
        .expect("drain lead inbox")
        .messages;
        assert!(
            lead_msgs
                .iter()
                .any(|m| m.content.contains(&target) && m.content.contains("not requeued") && m.content.contains("write_scope_violation")),
            "lead inbox should receive non-requeued failure notice, got {:?}",
            lead_msgs
        );
    }

    #[test]
    fn peer_write_scopes_isolates_host_sessions_and_none_host() {
        let _global_lock = LEAD_INBOX_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let uid = &Uuid::new_v4().simple().to_string()[..8];
        let a = format!("peer-a-{uid}");
        let b = format!("peer-b-{uid}");
        let foreign = format!("peer-foreign-{uid}");
        let hostless = format!("peer-hostless-{uid}");
        let _cleanup = TeammateCleanupGuard::new([a.clone(), b.clone(), foreign.clone(), hostless.clone()]);

        for (t, scope) in [
            (&a, "src/a.rs"),
            (&b, "src/b.rs"),
            (&foreign, "src/foreign.rs"),
            (&hostless, "src/hostless.rs"),
        ] {
            let _ = register_teammate(
                SpawnTeammateArgs {
                    name: t.clone(),
                    role: None,
                    description: "peer scope test".to_string(),
                    prompt: String::new(),
                    context: None,
                    provider_id: None,
                    model_id: None,
                    write_scopes: Some(vec![scope.to_string()]),
                    allowed_tools: None,
                    use_worktree: None,
                    model: None,
                    tier: None,
                    required_capabilities: None,
                    reasoning_effort: None, preset: None,
                    timeout: None,
                    external_agent: None,
                },
                &TeamCaller::lead(),
            )
            .expect("register");
            set_teammate_write_scopes(t, Some(vec![scope.to_string()]));
            set_teammate_status(t, TeammateStatus::Running);
        }

        let host_1 = format!("host-1-{uid}");
        let host_2 = format!("host-2-{uid}");
        set_teammate_host_session(&a, &host_1);
        set_teammate_host_session(&b, &host_1);
        set_teammate_host_session(&foreign, &host_2);

        let sess_a = format!("sess-a-{uid}");
        let sess_b = format!("sess-b-{uid}");
        let sess_hostless = format!("sess-hostless-{uid}");
        set_teammate_session(&a, &sess_a);
        set_teammate_session(&b, &sess_b);
        set_teammate_session(&hostless, &sess_hostless);

        // 带宿主 host_1 的队友 A 只应看到同宿主活跃队友 B，不应看到 host_2 或无宿主的队友
        assert_eq!(peer_write_scopes_for_session(&sess_a, now_unix_ms()), vec!["src/b.rs".to_string()]);
        assert_eq!(peer_write_scopes_for_session(&sess_b, now_unix_ms()), vec!["src/a.rs".to_string()]);
        // 无宿主的队友绝不得吸收其它带宿主会话的写域
        let from_hostless = peer_write_scopes_for_session(&sess_hostless, now_unix_ms());
        assert!(!from_hostless.contains(&"src/a.rs".to_string()));
        assert!(!from_hostless.contains(&"src/b.rs".to_string()));
        assert!(!from_hostless.contains(&"src/foreign.rs".to_string()));
    }

    #[test]
    fn peer_write_scopes_filters_stale_inactive_peers_but_keeps_turn_overlapping_peers() {
        let _global_lock = LEAD_INBOX_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let uid = &Uuid::new_v4().simple().to_string()[..8];
        let self_tm = format!("self-{uid}");
        let stale_tm = format!("stale-{uid}");
        let overlap_tm = format!("overlap-{uid}");
        let _cleanup = TeammateCleanupGuard::new([self_tm.clone(), stale_tm.clone(), overlap_tm.clone()]);

        for (t, scope) in [
            (&self_tm, "src/self.rs"),
            (&stale_tm, "src/stale.rs"),
            (&overlap_tm, "src/overlap.rs"),
        ] {
            let _ = register_teammate(
                SpawnTeammateArgs {
                    name: t.clone(),
                    role: None,
                    description: "liveness test".to_string(),
                    prompt: String::new(),
                    context: None,
                    provider_id: None,
                    model_id: None,
                    write_scopes: Some(vec![scope.to_string()]),
                    allowed_tools: None,
                    use_worktree: None,
                    model: None,
                    tier: None,
                    required_capabilities: None,
                    reasoning_effort: None, preset: None,
                    timeout: None,
                    external_agent: None,
                },
                &TeamCaller::lead(),
            )
            .expect("register");
            set_teammate_write_scopes(t, Some(vec![scope.to_string()]));
            set_teammate_host_session(t, &format!("host-{uid}"));
        }

        // stale_tm 早于本轮开始前就已经结束（Running -> Inactive）
        set_teammate_status(&stale_tm, TeammateStatus::Running);
        set_teammate_status(&stale_tm, TeammateStatus::Inactive);
        std::thread::sleep(std::time::Duration::from_millis(15));
        let turn_started_at_ms = now_unix_ms();

        // overlap_tm 在本轮开始之后才完成（与本轮存在时间重叠）
        std::thread::sleep(std::time::Duration::from_millis(5));
        set_teammate_status(&overlap_tm, TeammateStatus::Running);
        set_teammate_status(&overlap_tm, TeammateStatus::Inactive);

        let sess_self = format!("sess-self-{uid}");
        set_teammate_session(&self_tm, &sess_self);
        set_teammate_status(&self_tm, TeammateStatus::Running);

        let peers = peer_write_scopes_for_session(&sess_self, turn_started_at_ms);
        assert_eq!(peers, vec!["src/overlap.rs".to_string()]);
    }

    #[test]
    fn teammate_use_worktree_declaration_defaults_to_shared_and_round_trips() {
        // P2-5：队友侧 use_worktree 是**显式声明**，缺省必须回落共享工作区（不得默认隔离，
        // 否则现有队友的写域语义与并发假设全部改变）。
        let uid = &Uuid::new_v4().simple().to_string()[..8];
        let name = format!("wt-decl-{uid}");
        let _cleanup = TeammateCleanupGuard::new([name.clone()]);

        // 未声明 ⇒ false。
        let _ = spawn_teammate_in_workspace_with_provider_for_host_as(
            SpawnTeammateArgs {
                name: name.clone(),
                role: None,
                description: "wt default".to_string(),
                prompt: String::new(),
                context: None,
                provider_id: None,
                model_id: None,
                write_scopes: None,
                allowed_tools: None,
                use_worktree: None,
                model: None,
                tier: None,
                required_capabilities: None,
                reasoning_effort: None,
                preset: None,
                timeout: None,
                external_agent: None,
            },
            None,
            None,
            Some(&format!("host-wt-{uid}")),
            &TeamCaller::lead(),
        )
        .expect("spawn default");
        assert!(
            !teammate_use_worktree(&name),
            "未声明 use_worktree 必须回落共享工作区"
        );

        // 声明 true ⇒ 读到 true（驱动路径据此建/复用 worktree）。
        set_teammate_use_worktree(&name, Some(true));
        assert!(teammate_use_worktree(&name), "声明 true 必须可读回");

        // 清除 ⇒ 回落 false。
        set_teammate_use_worktree(&name, None);
        assert!(!teammate_use_worktree(&name), "清除后必须回落共享工作区");
    }

    #[test]
    fn teammate_write_scopes_normalizes_mixed_case_target_without_ghost_key() {
        let uid = &Uuid::new_v4().simple().to_string()[..8];
        let raw_name = format!("Mixed Case {uid}");
        let canonical = normalize_target(&raw_name);
        let _cleanup = TeammateCleanupGuard::new([raw_name.clone()]);

        let _ = spawn_teammate_in_workspace_with_provider_for_host_as(
            SpawnTeammateArgs {
                name: raw_name.clone(),
                role: None,
                description: "norm test".to_string(),
                prompt: String::new(),
                context: None,
                provider_id: None,
                model_id: None,
                write_scopes: Some(vec!["src/norm.rs".to_string()]),
                allowed_tools: Some(vec!["Read".to_string()]),
                use_worktree: None,
                model: None,
                tier: None,
                required_capabilities: None,
                reasoning_effort: None,
                preset: None,
                timeout: None,
                external_agent: None,
            },
            None,
            None,
            Some(&format!("host-norm-{uid}")),
            &TeamCaller::lead(),
        )
        .expect("spawn mixed case");

        assert_eq!(teammate_write_scopes(&raw_name), Some(vec!["src/norm.rs".to_string()]));
        assert_eq!(teammate_write_scopes(&canonical), Some(vec!["src/norm.rs".to_string()]));
        let lock = TEAM_STATE.teammate_write_scopes();
        let map = lock.as_ref().expect("write scopes map");
        assert!(!map.contains_key(&raw_name), "must not retain unnormalized ghost key");
        assert!(map.contains_key(&canonical));
        assert_eq!(
            teammate_host_session(&canonical).as_deref(),
            Some(format!("host-norm-{uid}").as_str())
        );
    }
}

// ─────────────────────────── P0 授权面：跨会话越权对抗用例 ───────────────────────────
//
// 覆盖审计会话 `pa_01a2564b-7d84-7b30-b1c1-ae3e79e1261f` 复核确认的 F-03 / F-04 / F-07：
// `TEAM_STATE` 是进程级静态量，模型可见的工具面历史上只校验「target 是否在成员表」，
// 不校验 target 的宿主归属 ⇒ 会话 A 能给会话 B 的队友发消息 / 打断它。
//
// 每条用例用**独立 target + 独立 host** 命名，并在 Drop 里清场，避免同进程并行测试互相污染。

#[cfg(test)]
pub(super) mod cross_session_authorization_tests {
    use super::super::*;

    fn seed_member(target: &str, host: &str) {
        {
            let mut lock = TEAM_STATE.teammates();
            let map = lock.get_or_insert_with(HashMap::new);
            map.insert(
                target.to_string(),
                TeammateMember {
                    target: target.to_string(),
                    name: target.to_string(),
                    role: "executor".to_string(),
                    status: TeammateStatus::Inactive,
                    description: String::new(),
                    is_driving: false,
                    last_error: None,
                    model: None,
                    started_at_ms: None,
                    finished_at_ms: None,
                    preset_id: None,
                    write_scopes: None,
                    last_completed_message: None,
                    runtime_status_text: None,
                    output_preview: None,
                },
            );
        }
        set_teammate_host_session(target, host);
    }

    struct MemberCleanup(&'static str);
    impl Drop for MemberCleanup {
        fn drop(&mut self) {
            let target = self.0;
            if let Some(map) = TEAM_STATE.teammates().as_mut() {
                map.remove(target);
            }
            if let Some(map) = TEAM_STATE.inboxes().as_mut() {
                map.remove(target);
            }
            if let Some(map) = TEAM_STATE.teammate_host_sessions().as_mut() {
                map.remove(target);
            }
        }
    }

    #[test]
    fn send_message_rejects_teammate_of_another_host_session() {
        let target = "xhost-send-victim";
        let _cleanup = MemberCleanup(target);
        seed_member(target, "host-xhost-B");

        let err = enqueue_message_in_host(
            SendMessageArgs {
                target: target.to_string(),
                message: "跨会话注入".to_string(),
                mode: Some(MessageDeliveryMode::Queue),
            },
            Some("host-xhost-A"),
        )
        .expect_err("会话 A 不得给会话 B 的队友投递消息");
        assert!(
            err.contains("another host session"),
            "错误必须点明跨会话归属：{err}"
        );
    }

    #[test]
    fn send_message_rejects_unknown_caller_host() {
        let target = "xhost-send-noctx";
        let _cleanup = MemberCleanup(target);
        seed_member(target, "host-xhost-C");

        let err = enqueue_message_in_host(
            SendMessageArgs {
                target: target.to_string(),
                message: "无归属调用".to_string(),
                mode: Some(MessageDeliveryMode::Queue),
            },
            None,
        )
        .expect_err("调用者宿主未知时必须拒绝（fail-closed，不得默认全权）");
        assert!(
            err.contains("known host session"),
            "错误必须点明缺少宿主上下文：{err}"
        );
    }

    #[test]
    fn send_message_rejects_teammate_without_host_registration() {
        let target = "xhost-send-orphan";
        {
            let mut lock = TEAM_STATE.teammates();
            let map = lock.get_or_insert_with(HashMap::new);
            map.insert(
                target.to_string(),
                TeammateMember {
                    target: target.to_string(),
                    name: target.to_string(),
                    role: "executor".to_string(),
                    status: TeammateStatus::Inactive,
                    description: String::new(),
                    is_driving: false,
                    last_error: None,
                    model: None,
                    started_at_ms: None,
                    finished_at_ms: None,
                    preset_id: None,
                    write_scopes: None,
                    last_completed_message: None,
                    runtime_status_text: None,
                    output_preview: None,
                },
            );
        }
        let _cleanup = MemberCleanup(target);

        let err = enqueue_message_in_host(
            SendMessageArgs {
                target: target.to_string(),
                message: "归属不可证".to_string(),
                mode: Some(MessageDeliveryMode::Queue),
            },
            Some("host-xhost-D"),
        )
        .expect_err("无宿主登记的队友归属不可证，必须拒绝");
        assert!(
            err.contains("no host session registration"),
            "错误必须点明登记缺失：{err}"
        );
    }

    #[test]
    fn interrupt_rejects_teammate_of_another_host_session() {
        let target = "xhost-interrupt-victim";
        let _cleanup = MemberCleanup(target);
        seed_member(target, "host-xhost-F");

        let err = interrupt_agent_as_for_host(
            InterruptAgentArgs {
                target: target.to_string(),
                reason: None,
            },
            &TeamCaller::lead(),
            Some("host-xhost-E"),
        )
        .expect_err("会话 E 的 Lead 不得中断会话 F 的队友");
        assert!(
            err.contains("another host session"),
            "错误必须点明跨会话归属：{err}"
        );
    }

    #[test]
    fn unknown_teammate_shaped_session_is_not_treated_as_lead() {
        // `team-*` 形态却反查不到成员登记（引擎回传了不同 session id / 映射被覆盖）：
        // 历史上 `from_session` 会 fallback 成 Lead，授权全线失效。
        let caller = TeamCaller::from_session(Some("team-ghost-00000000"));
        assert!(!caller.is_lead, "未登记的队友形态会话不得判为 Lead");
        assert!(!caller.resolved, "身份必须标记为未确证");
        let err = caller
            .require_resolved()
            .expect_err("未确证身份必须拒绝所有授权操作");
        assert!(
            err.contains("verified Team member identity"),
            "错误必须点明身份未确证：{err}"
        );
    }

    #[test]
    fn host_session_and_registered_teammate_resolve_normally() {
        // 反向锚点：正常宿主主会话与已登记队友**不得**被新门误伤。
        let host_caller = TeamCaller::from_session(Some("host-xhost-G"));
        assert!(host_caller.is_lead, "宿主主会话本身按 Lead 处理");
        assert!(host_caller.require_resolved().is_ok());

        set_teammate_session("xhost-registered", "team-xhost-registered-0001");
        let member = TeamCaller::from_session(Some("team-xhost-registered-0001"));
        assert_eq!(member.name, "xhost-registered");
        assert!(!member.is_lead);
        assert!(member.require_resolved().is_ok());
        TEAM_STATE
            .teammate_sessions()
            .as_mut()
            .and_then(|map| map.remove("xhost-registered"));
    }
}

// ─────────────────────────── P2-3：reopen / reassign 状态机用例 ───────────────────────────
//
// 两个动作都只给 Lead：回退他人已交付的工作、替别人交出任务属**编排权**而非执行权。
// 补的是两条此前不存在的回程票：
// - `completed` 是终态 → 验收不通过时只能 delete 重建（任务 id 与依赖链全丢）；
// - 队友 failed 后任务仍挂它名下 → 别人无法 claim（`task is owned by`）。

#[cfg(test)]
pub(super) mod task_reopen_reassign_tests {
    use super::super::*;

    struct TaskCleanup(&'static str);
    impl Drop for TaskCleanup {
        fn drop(&mut self) {
            if let Some(map) = TEAM_STATE.tasks().as_mut() {
                map.remove(self.0);
            }
            if let Some(map) = TEAM_STATE.team_task_host_sessions().as_mut() {
                map.remove(self.0);
            }
        }
    }

    fn seed_task(id: &str, status: &str, owner: Option<&str>) {
        let mut lock = TEAM_STATE.tasks();
        let map = lock.get_or_insert_with(HashMap::new);
        map.insert(
            id.to_string(),
            TeamTaskItem {
                task_id: id.to_string(),
                subject: format!("task {id}"),
                description: "d".to_string(),
                status: status.to_string(),
                owner: owner.map(str::to_string),
                revision: 1,
                write_scopes: Vec::new(),
                blocked_by: Vec::new(),
                created_at_ms: 1,
            },
        );
    }

    fn update_args(id: &str, action: TeamTaskAction, owner: Option<&str>) -> TeamTaskUpdateArgs {
        TeamTaskUpdateArgs {
            task_id: id.to_string(),
            expected_revision: 1,
            action,
            owner: owner.map(str::to_string),
            subject: None,
            description: None,
            write_scopes: None,
            blocked_by: None,
        }
    }

    fn teammate_caller(name: &str) -> TeamCaller {
        TeamCaller {
            name: name.to_string(),
            is_lead: false,
            resolved: true,
        }
    }

    #[test]
    fn reopen_returns_completed_task_to_pending_and_clears_owner() {
        let id = "reopen-completed";
        let _cleanup = TaskCleanup(id);
        seed_task(id, "completed", Some("worker-a"));

        let out = team_task_update_as(
            update_args(id, TeamTaskAction::Reopen, None),
            &TeamCaller::lead(),
        )
        .expect("Lead 必须能把已完成任务回退为待认领");
        assert_eq!(out.status, "pending", "reopen 后必须回到 pending");
        assert!(
            out.owner.is_none(),
            "reopen 必须清空 owner，否则没人能重新 claim（等于没回退）：{:?}",
            out.owner
        );
        assert_eq!(out.revision, 2, "CAS revision 必须递增");
    }

    #[test]
    fn reopen_rejects_non_completed_tasks() {
        for status in ["pending", "in_progress"] {
            let id = match status {
                "pending" => "reopen-pending",
                _ => "reopen-in-progress",
            };
            let _cleanup = TaskCleanup(id);
            seed_task(id, status, None);

            let err = team_task_update_as(
                update_args(id, TeamTaskAction::Reopen, None),
                &TeamCaller::lead(),
            )
            .expect_err("只有已完成任务可 reopen");
            assert!(
                err.contains("only a completed task can be reopened"),
                "{status} 状态必须被拒：{err}"
            );
        }
    }

    #[test]
    fn reopen_and_reassign_are_lead_only() {
        let id = "reopen-teammate-denied";
        let _cleanup = TaskCleanup(id);
        seed_task(id, "completed", Some("worker-a"));

        let err = team_task_update_as(
            update_args(id, TeamTaskAction::Reopen, None),
            &teammate_caller("worker-b"),
        )
        .expect_err("队友不得回退他人已交付的工作");
        assert!(
            err.contains("only the Team Lead can reopen"),
            "reopen 必须仅限 Lead：{err}"
        );

        let id2 = "reassign-teammate-denied";
        let _cleanup2 = TaskCleanup(id2);
        seed_task(id2, "in_progress", Some("worker-a"));
        let err = team_task_update_as(
            update_args(id2, TeamTaskAction::Reassign, Some("worker-b")),
            &teammate_caller("worker-b"),
        )
        .expect_err("队友不得自行改派");
        assert!(
            err.contains("only the Team Lead can reassign"),
            "reassign 必须仅限 Lead：{err}"
        );
    }

    #[test]
    fn reassign_moves_owner_and_rejects_unknown_or_wrong_state() {
        let id = "reassign-in-progress";
        let _cleanup = TaskCleanup(id);
        seed_task(id, "in_progress", Some("worker-a"));
        {
            let mut lock = TEAM_STATE.teammates();
            let map = lock.get_or_insert_with(HashMap::new);
            map.insert(
                "worker-b".to_string(),
                TeammateMember {
                    target: "worker-b".to_string(),
                    name: "worker-b".to_string(),
                    role: "executor".to_string(),
                    status: TeammateStatus::Inactive,
                    description: String::new(),
                    is_driving: false,
                    last_error: None,
                    model: None,
                    started_at_ms: None,
                    finished_at_ms: None,
                    preset_id: None,
                    write_scopes: None,
                    last_completed_message: None,
                    runtime_status_text: None,
                    output_preview: None,
                },
            );
        }

        let out = team_task_update_as(
            update_args(id, TeamTaskAction::Reassign, Some("worker-b")),
            &TeamCaller::lead(),
        )
        .expect("Lead 必须能把进行中任务改派给已登记成员");
        assert_eq!(
            out.owner.as_deref(),
            Some("worker-b"),
            "owner 必须换成改派目标"
        );

        // 目标不是已登记成员 ⇒ 拒绝（否则任务挂到不存在的名字上，又卡死一次）。
        let err = team_task_update_as(
            TeamTaskUpdateArgs {
                expected_revision: 2,
                ..update_args(id, TeamTaskAction::Reassign, Some("ghost-worker"))
            },
            &TeamCaller::lead(),
        )
        .expect_err("改派目标必须是已登记成员");
        assert!(
            err.contains("is not a registered team member"),
            "未登记成员必须被拒：{err}"
        );

        // 非进行中任务不可改派。
        let id2 = "reassign-pending";
        let _cleanup2 = TaskCleanup(id2);
        seed_task(id2, "pending", None);
        let err = team_task_update_as(
            update_args(id2, TeamTaskAction::Reassign, Some("worker-b")),
            &TeamCaller::lead(),
        )
        .expect_err("只有进行中任务可改派");
        assert!(
            err.contains("only an in-progress task can be reassigned"),
            "pending 状态必须被拒：{err}"
        );

        if let Some(map) = TEAM_STATE.teammates().as_mut() {
            map.remove("worker-b");
        }
    }

    #[test]
    fn interrupt_agent_for_host_allows_own_subagent_and_blocks_foreign_or_missing_host() {
        let uid = Uuid::new_v4().simple().to_string();
        let own_sub = format!("subagent-own-{uid}");
        let foreign_sub = format!("subagent-foreign-{uid}");
        let host_a = format!("host-a-{uid}");
        let host_b = format!("host-b-{uid}");

        register_subagent_run(&own_sub, "own task", Some(&host_a));
        register_subagent_run(&foreign_sub, "foreign task", Some(&host_b));

        // 无宿主上下文调 *_for_host 必须 fail-closed 拒绝（不得跳过归属门）
        let no_host_err = interrupt_agent_as_for_host(
            InterruptAgentArgs {
                target: own_sub.clone(),
                reason: None,
            },
            &TeamCaller::lead(),
            None,
        )
        .expect_err("caller_host=None 调 interrupt_agent_as_for_host 必须拒绝");
        assert!(no_host_err.contains("known host session"), "actual: {no_host_err}");

        // 同宿主后台 subagent 必须允许中断（即使它不在 teammate_host_sessions 表里）
        let ok = interrupt_agent_as_for_host(
            InterruptAgentArgs {
                target: own_sub.clone(),
                reason: Some("stop".to_string()),
            },
            &TeamCaller::lead(),
            Some(&host_a),
        )
        .expect("同宿主后台 subagent 必须可以中断");
        assert!(ok.success);

        // 跨宿主后台 subagent 必须拒绝
        let cross_err = interrupt_agent_as_for_host(
            InterruptAgentArgs {
                target: foreign_sub.clone(),
                reason: None,
            },
            &TeamCaller::lead(),
            Some(&host_a),
        )
        .expect_err("不得中断他宿主的后台 subagent");
        assert!(cross_err.contains("another host session"), "actual: {cross_err}");

        if let Some(runs) = TEAM_STATE.subagent_runs().as_mut() {
            runs.retain(|r| r.session_id != own_sub && r.session_id != foreign_sub);
        }
    }

    #[test]
    fn task_update_and_overlap_warnings_enforce_host_isolation() {
        struct OwnedTaskCleanup(Vec<String>);
        impl Drop for OwnedTaskCleanup {
            fn drop(&mut self) {
                if let Some(map) = TEAM_STATE.tasks().as_mut() {
                    for id in &self.0 {
                        map.remove(id);
                    }
                }
                if let Some(map) = TEAM_STATE.team_task_host_sessions().as_mut() {
                    for id in &self.0 {
                        map.remove(id);
                    }
                }
            }
        }

        let uid = Uuid::new_v4().simple().to_string();
        let host_a = format!("host-task-a-{uid}");
        let host_b = format!("host-task-b-{uid}");
        let task_a = format!("task-a-{uid}");
        let task_a2 = format!("task-a2-{uid}");
        let task_b = format!("task-b-{uid}");
        let member_b = format!("worker-b-{uid}");
        let scope_root = format!("isolated-{uid}");
        let scope_sub = format!("{scope_root}/agent");
        let _cleanup = OwnedTaskCleanup(vec![task_a.clone(), task_a2.clone(), task_b.clone()]);

        {
            let mut lock = TEAM_STATE.tasks();
            let map = lock.get_or_insert_with(HashMap::new);
            map.insert(
                task_a.clone(),
                TeamTaskItem {
                    task_id: task_a.clone(),
                    subject: "A own".to_string(),
                    description: "d".to_string(),
                    status: "in_progress".to_string(),
                    owner: Some("lead".to_string()),
                    revision: 1,
                    write_scopes: vec![scope_sub.clone()],
                    blocked_by: Vec::new(),
                    created_at_ms: 1,
                },
            );
            map.insert(
                task_b.clone(),
                TeamTaskItem {
                    task_id: task_b.clone(),
                    subject: "B secret".to_string(),
                    description: "d".to_string(),
                    status: "pending".to_string(),
                    owner: None,
                    revision: 1,
                    write_scopes: vec![scope_sub.clone()],
                    blocked_by: Vec::new(),
                    created_at_ms: 2,
                },
            );
        }
        set_team_task_host_session(&task_a, &host_a);
        set_team_task_host_session(&task_b, &host_b);
        {
            let mut lock = TEAM_STATE.teammates();
            let map = lock.get_or_insert_with(HashMap::new);
            map.insert(
                member_b.clone(),
                TeammateMember {
                    target: member_b.clone(),
                    name: member_b.clone(),
                    role: "executor".to_string(),
                    status: TeammateStatus::Inactive,
                    description: String::new(),
                    is_driving: false,
                    last_error: None,
                    model: None,
                    started_at_ms: None,
                    finished_at_ms: None,
                    preset_id: None,
                    write_scopes: None,
                    last_completed_message: None,
                    runtime_status_text: None,
                    output_preview: None,
                },
            );
        }
        set_teammate_host_session(&member_b, &host_b);

        // 1. 会话 A 不得修改会话 B 的任务
        let cross_update = team_task_update_as_for_host(
            update_args(&task_b, TeamTaskAction::Claim, Some("lead")),
            &TeamCaller::lead(),
            Some(&host_a),
        )
        .expect_err("会话 A 不得认领会话 B 的任务");
        assert!(cross_update.contains("Task not found"), "actual: {cross_update}");

        // 2. 会话 A 不得把任务改派给会话 B 的队友
        let cross_reassign = team_task_update_as_for_host(
            update_args(&task_a, TeamTaskAction::Reassign, Some(&member_b)),
            &TeamCaller::lead(),
            Some(&host_a),
        )
        .expect_err("不得改派给他会话队友");
        assert!(cross_reassign.contains("another host session"), "actual: {cross_reassign}");

        // 3. 按宿主过滤的重叠告警只看到同宿主任务，不得泄露会话 B 的任务标题/ID
        let warnings_a = task_write_scope_overlap_warnings_for_session(
            std::slice::from_ref(&scope_root),
            Some(&task_a2),
            Some(&host_a),
        );
        assert_eq!(warnings_a.len(), 1, "只应告警同宿主任务 A：{warnings_a:?}");
        assert!(
            warnings_a[0].contains(&task_a) && !warnings_a[0].contains(&task_b),
            "会话 A 不应看到会话 B 的重叠告警：{warnings_a:?}"
        );
        let warnings_none = task_write_scope_overlap_warnings_for_session(
            &[scope_root],
            Some(&task_a2),
            None,
        );
        assert!(warnings_none.is_empty(), "未知宿主不得返回任何告警");

        if let Some(map) = TEAM_STATE.teammates().as_mut() {
            map.remove(&member_b);
        }
        if let Some(map) = TEAM_STATE.teammate_host_sessions().as_mut() {
            map.remove(&member_b);
        }
    }

    #[test]
    fn validate_dependencies_and_task_ops_reject_deleted_dependencies() {
        struct TaskCleanup(Vec<String>);
        impl Drop for TaskCleanup {
            fn drop(&mut self) {
                if let Some(map) = TEAM_STATE.tasks().as_mut() {
                    for id in &self.0 {
                        map.remove(id);
                    }
                }
            }
        }

        let uid = Uuid::new_v4().simple().to_string();
        let deleted_id = format!("task-deleted-{uid}");
        let target_id = format!("task-target-{uid}");
        let _cleanup = TaskCleanup(vec![deleted_id.clone(), target_id.clone()]);

        let mut local_map = HashMap::new();
        local_map.insert(
            deleted_id.clone(),
            TeamTaskItem {
                task_id: deleted_id.clone(),
                subject: "removed".to_string(),
                description: "d".to_string(),
                status: "deleted".to_string(),
                owner: None,
                revision: 2,
                write_scopes: Vec::new(),
                blocked_by: Vec::new(),
                created_at_ms: 1,
            },
        );
        let err = validate_dependencies(&local_map, &target_id, std::slice::from_ref(&deleted_id))
            .expect_err("软删除任务不得作为依赖");
        assert!(err.contains("does not exist"), "actual: {err}");

        {
            let mut lock = TEAM_STATE.tasks();
            let map = lock.get_or_insert_with(HashMap::new);
            map.insert(deleted_id.clone(), local_map.remove(&deleted_id).unwrap());
            map.insert(
                target_id.clone(),
                TeamTaskItem {
                    task_id: target_id.clone(),
                    subject: "active".to_string(),
                    description: "d".to_string(),
                    status: "pending".to_string(),
                    owner: None,
                    revision: 1,
                    write_scopes: Vec::new(),
                    blocked_by: Vec::new(),
                    created_at_ms: 2,
                },
            );
        }

        let create_err = team_task_create_as(
            TeamTaskCreateArgs {
                subject: "blocked by deleted".to_string(),
                description: "d".to_string(),
                write_scopes: None,
                blocked_by: Some(vec![deleted_id.clone()]),
            },
            &TeamCaller::lead(),
        )
        .expect_err("创建任务不得依赖已删除任务");
        assert!(create_err.contains("does not exist"), "actual: {create_err}");

        let set_deps_err = team_task_update_as(
            TeamTaskUpdateArgs {
                task_id: target_id.clone(),
                expected_revision: 1,
                action: TeamTaskAction::SetDependencies,
                owner: None,
                subject: None,
                description: None,
                write_scopes: None,
                blocked_by: Some(vec![deleted_id.clone()]),
            },
            &TeamCaller::lead(),
        )
        .expect_err("SetDependencies 不得依赖已删除任务");
        assert!(
            set_deps_err.contains("does not exist"),
            "actual: {set_deps_err}"
        );
    }

    #[test]
    fn host_scoped_task_create_and_set_dependencies_reject_cross_host_deps() {
        struct TaskAndHostCleanup(Vec<String>);
        impl Drop for TaskAndHostCleanup {
            fn drop(&mut self) {
                if let Some(map) = TEAM_STATE.tasks().as_mut() {
                    for id in &self.0 {
                        map.remove(id);
                    }
                }
                if let Some(map) = TEAM_STATE.team_task_host_sessions().as_mut() {
                    for id in &self.0 {
                        map.remove(id);
                    }
                }
            }
        }

        let uid = Uuid::new_v4().simple().to_string();
        let host_a = format!("host-dep-a-{uid}");
        let host_b = format!("host-dep-b-{uid}");
        let mut cleanup = TaskAndHostCleanup(Vec::new());

        // 1. 缺失或空白宿主拒绝创建
        let no_host_err = team_task_create_as_for_host(
            TeamTaskCreateArgs {
                subject: "no host".to_string(),
                description: "d".to_string(),
                write_scopes: None,
                blocked_by: None,
            },
            &TeamCaller::lead(),
            None,
        )
        .expect_err("缺失宿主会话不得创建任务");
        assert!(
            no_host_err.contains("known host session"),
            "actual: {no_host_err}"
        );

        let blank_host_err = team_task_create_as_for_host(
            TeamTaskCreateArgs {
                subject: "blank host".to_string(),
                description: "d".to_string(),
                write_scopes: None,
                blocked_by: None,
            },
            &TeamCaller::lead(),
            Some("   "),
        )
        .expect_err("空白宿主会话不得创建任务");
        assert!(
            blank_host_err.contains("known host session"),
            "actual: {blank_host_err}"
        );

        // 2. 在 host_a 与 host_b 分别创建任务（自动登记宿主归属）
        let task_a1 = team_task_create_as_for_host(
            TeamTaskCreateArgs {
                subject: "A1".to_string(),
                description: "d".to_string(),
                write_scopes: None,
                blocked_by: None,
            },
            &TeamCaller::lead(),
            Some(&host_a),
        )
        .expect("host_a 创建 A1 应成功");
        cleanup.0.push(task_a1.task_id.clone());

        let task_b1 = team_task_create_as_for_host(
            TeamTaskCreateArgs {
                subject: "B1".to_string(),
                description: "d".to_string(),
                write_scopes: None,
                blocked_by: None,
            },
            &TeamCaller::lead(),
            Some(&host_b),
        )
        .expect("host_b 创建 B1 应成功");
        cleanup.0.push(task_b1.task_id.clone());

        // 校验自动登记的宿主归属
        assert!(
            team_task_get_for_session(
                TeamTaskGetArgs {
                    task_id: task_a1.task_id.clone()
                },
                &host_a
            )
            .is_ok(),
            "新建任务应自动归属 host_a"
        );

        // 3. host_a 创建任务不得依赖 host_b 的任务（fail-closed：提示 does not exist）
        let cross_create_err = team_task_create_as_for_host(
            TeamTaskCreateArgs {
                subject: "A depends on B".to_string(),
                description: "d".to_string(),
                write_scopes: None,
                blocked_by: Some(vec![task_b1.task_id.clone()]),
            },
            &TeamCaller::lead(),
            Some(&host_a),
        )
        .expect_err("跨宿主依赖创建必须被拒绝");
        assert!(
            cross_create_err.contains("does not exist"),
            "actual: {cross_create_err}"
        );

        // 4. host_a 创建任务依赖同宿主 A1 应成功
        let task_a2 = team_task_create_as_for_host(
            TeamTaskCreateArgs {
                subject: "A2".to_string(),
                description: "d".to_string(),
                write_scopes: None,
                blocked_by: Some(vec![task_a1.task_id.clone()]),
            },
            &TeamCaller::lead(),
            Some(&host_a),
        )
        .expect("同宿主依赖创建应成功");
        cleanup.0.push(task_a2.task_id.clone());
        assert_eq!(task_a2.blocked_by, vec![task_a1.task_id.clone()]);

        // 5. host_a 通过 SetDependencies 不得挂接 host_b 的任务，但可更新为同宿主依赖
        let cross_set_err = team_task_update_as_for_host(
            TeamTaskUpdateArgs {
                task_id: task_a2.task_id.clone(),
                expected_revision: task_a2.revision,
                action: TeamTaskAction::SetDependencies,
                owner: None,
                subject: None,
                description: None,
                write_scopes: None,
                blocked_by: Some(vec![task_b1.task_id.clone()]),
            },
            &TeamCaller::lead(),
            Some(&host_a),
        )
        .expect_err("SetDependencies 不得引入跨宿主依赖");
        assert!(
            cross_set_err.contains("does not exist"),
            "actual: {cross_set_err}"
        );

        let same_host_updated = team_task_update_as_for_host(
            TeamTaskUpdateArgs {
                task_id: task_a2.task_id.clone(),
                expected_revision: task_a2.revision,
                action: TeamTaskAction::SetDependencies,
                owner: None,
                subject: None,
                description: None,
                write_scopes: None,
                blocked_by: Some(Vec::new()),
            },
            &TeamCaller::lead(),
            Some(&host_a),
        )
        .expect("同宿主清空依赖应成功");
        assert!(same_host_updated.blocked_by.is_empty());
    }

    #[test]
    fn task_claim_trims_and_rejects_blank_requested_owner() {
        struct TaskCleanup(Vec<String>);
        impl Drop for TaskCleanup {
            fn drop(&mut self) {
                if let Some(map) = TEAM_STATE.tasks().as_mut() {
                    for id in &self.0 {
                        map.remove(id);
                    }
                }
            }
        }

        let t1 = team_task_create_as(
            TeamTaskCreateArgs {
                subject: "claim blank test 1".to_string(),
                description: "d".to_string(),
                write_scopes: None,
                blocked_by: None,
            },
            &TeamCaller::lead(),
        )
        .expect("创建 t1 应成功");
        let t2 = team_task_create_as(
            TeamTaskCreateArgs {
                subject: "claim blank test 2".to_string(),
                description: "d".to_string(),
                write_scopes: None,
                blocked_by: None,
            },
            &TeamCaller::lead(),
        )
        .expect("创建 t2 应成功");
        let _cleanup = TaskCleanup(vec![t1.task_id.clone(), t2.task_id.clone()]);

        for blank in ["", "   	  "] {
            let lead_err = team_task_update_as(
                TeamTaskUpdateArgs {
                    task_id: t1.task_id.clone(),
                    expected_revision: t1.revision,
                    action: TeamTaskAction::Claim,
                    owner: Some(blank.to_string()),
                    subject: None,
                    description: None,
                    write_scopes: None,
                    blocked_by: None,
                },
                &TeamCaller::lead(),
            )
            .expect_err("Lead 传入空白 owner 必须被拒绝");
            assert!(
                lead_err.contains("claim owner must not be empty"),
                "actual: {lead_err}"
            );

            let mate_err = team_task_update_as(
                TeamTaskUpdateArgs {
                    task_id: t1.task_id.clone(),
                    expected_revision: t1.revision,
                    action: TeamTaskAction::Claim,
                    owner: Some(blank.to_string()),
                    subject: None,
                    description: None,
                    write_scopes: None,
                    blocked_by: None,
                },
                &teammate_caller("coder"),
            )
            .expect_err("队友传入空白 owner 必须被拒绝");
            assert!(
                mate_err.contains("claim owner must not be empty"),
                "actual: {mate_err}"
            );
        }

        let trimmed_lead = team_task_update_as(
            TeamTaskUpdateArgs {
                task_id: t1.task_id.clone(),
                expected_revision: t1.revision,
                action: TeamTaskAction::Claim,
                owner: Some("  coder  ".to_string()),
                subject: None,
                description: None,
                write_scopes: None,
                blocked_by: None,
            },
            &TeamCaller::lead(),
        )
        .expect("Lead 传入带首尾空白的有效 owner 应归一化成功");
        assert_eq!(trimmed_lead.owner.as_deref(), Some("coder"));

        let trimmed_mate = team_task_update_as(
            TeamTaskUpdateArgs {
                task_id: t2.task_id.clone(),
                expected_revision: t2.revision,
                action: TeamTaskAction::Claim,
                owner: Some("  coder  ".to_string()),
                subject: None,
                description: None,
                write_scopes: None,
                blocked_by: None,
            },
            &teammate_caller("coder"),
        )
        .expect("队友传入带首尾空白的自身名字应归一化成功");
        assert_eq!(trimmed_mate.owner.as_deref(), Some("coder"));
    }
}

mod adversarial_lifecycle_regression_tests {
    use super::super::*;

    struct LocalTeammateCleanup(String);
    impl Drop for LocalTeammateCleanup {
        fn drop(&mut self) {
            if let Some(m) = TEAM_STATE.teammates().as_mut() {
                m.remove(&self.0);
            }
            if let Some(m) = TEAM_STATE.teammate_host_sessions().as_mut() {
                m.remove(&self.0);
            }
            if let Some(m) = TEAM_STATE.teammate_sessions().as_mut() {
                m.remove(&self.0);
            }
            if let Some(m) = TEAM_STATE.inboxes().as_mut() {
                m.remove(&self.0);
            }
            if let Some(s) = TEAM_STATE.driving().as_mut() {
                s.remove(&self.0);
            }
            if let Some(s) = TEAM_STATE.interrupted().as_mut() {
                s.remove(&self.0);
            }
        }
    }

    #[test]
    fn finish_subagent_run_preserves_frozen_finished_at_and_resets_when_running() {
        let uid = Uuid::new_v4().simple().to_string();
        let sid = format!("sub-freeze-{uid}");
        let host = format!("host-freeze-{uid}");
        register_subagent_run(&sid, "冻结校验", Some(&host));

        // 首次终态写入冻结时间戳
        finish_subagent_run_with_output(&sid, SubagentRunStatus::Failed, Some("subagent_cancelled"), None);
        let first_finished = list_subagent_runs_for_session(&host)
            .into_iter()
            .find(|r| r.session_id == sid)
            .and_then(|r| r.finished_at_ms)
            .expect("首次终态必须写入 finished_at_ms");

        // 人为回拨记录中的 finished_at_ms 以验证二次终态不覆写
        {
            let mut lock = TEAM_STATE.subagent_runs();
            if let Some(runs) = lock.as_mut() {
                if let Some(rec) = runs.iter_mut().find(|r| r.session_id == sid) {
                    rec.finished_at_ms = Some(first_finished.saturating_sub(5_000));
                }
            }
        }
        let pinned = first_finished.saturating_sub(5_000);
        finish_subagent_run_with_output(&sid, SubagentRunStatus::Failed, Some("late_error"), None);
        let after_second = list_subagent_runs_for_session(&host)
            .into_iter()
            .find(|r| r.session_id == sid)
            .and_then(|r| r.finished_at_ms);
        assert_eq!(after_second, Some(pinned), "二次终态写入不得覆写已冻结的 finished_at_ms");

        // 切回 Running 时必须清空 finished_at_ms
        finish_subagent_run_with_output(&sid, SubagentRunStatus::Running, None, None);
        let reopened = list_subagent_runs_for_session(&host)
            .into_iter()
            .find(|r| r.session_id == sid)
            .and_then(|r| r.finished_at_ms);
        assert_eq!(reopened, None, "切回 Running 时必须清空 finished_at_ms");
    }

    #[test]
    fn drive_teammate_empty_inbox_resets_running_and_normalizes_target() {
        let uid = Uuid::new_v4().simple().to_string();
        let target = format!("mate-empty-{uid}");
        let _cleanup = LocalTeammateCleanup(target.clone());
        let host = format!("host-empty-{uid}");
        let _ = register_teammate(
            SpawnTeammateArgs {
                name: target.clone(),
                role: Some("coder".to_string()),
                description: "test".to_string(),
                prompt: String::new(),
                context: None,
                provider_id: None,
                model_id: None,
                write_scopes: None,
                allowed_tools: None,
                use_worktree: None,
                model: None,
                tier: None,
                required_capabilities: None,
                reasoning_effort: None,
                preset: None,
                timeout: None,
                external_agent: None,
            },
            &TeamCaller::lead(),
        )
        .expect("注册测试队友应成功");
        set_teammate_host_session(&target, &host);
        set_teammate_status(&target, TeammateStatus::Running);

        // 传入带空格和大小写的目标名，仍应正确归一化并把 Running 收口回 Inactive
        let mixed_case = format!("  {}  ", target.to_uppercase());
        let res = drive_teammate_turn_in(&mixed_case, None).expect("空收件箱应正常返回 Ok(None)");
        assert_eq!(res, None);

        let status = TEAM_STATE
            .teammates()
            .as_ref()
            .and_then(|m| m.get(&target))
            .map(|m| m.status.clone());
        assert_eq!(status, Some(TeammateStatus::Inactive), "空收件箱退出时 Running 必须收口回 Inactive");
    }

    #[test]
    fn driving_guard_drop_recovers_unexpected_running_status_to_failed() {
        let uid = Uuid::new_v4().simple().to_string();
        let target = format!("mate-guard-{uid}");
        let _cleanup = LocalTeammateCleanup(target.clone());
        let host = format!("host-guard-{uid}");
        let _ = register_teammate(
            SpawnTeammateArgs {
                name: target.clone(),
                role: Some("coder".to_string()),
                description: "test".to_string(),
                prompt: String::new(),
                context: None,
                provider_id: None,
                model_id: None,
                write_scopes: None,
                allowed_tools: None,
                use_worktree: None,
                model: None,
                tier: None,
                required_capabilities: None,
                reasoning_effort: None,
                preset: None,
                timeout: None,
                external_agent: None,
            },
            &TeamCaller::lead(),
        )
        .expect("注册测试队友应成功");
        set_teammate_host_session(&target, &host);
        set_teammate_status(&target, TeammateStatus::Running);

        {
            let _guard = begin_driving(&target).expect("应能获取单飞守卫");
            // 模拟驱动异常提前退出而未手动更新状态
        }

        let member = TEAM_STATE
            .teammates()
            .as_ref()
            .and_then(|m| m.get(&target))
            .cloned()
            .expect("队友记录应存在");
        assert_eq!(member.status, TeammateStatus::Failed, "DrivingGuard::drop 必须把遗留 Running 收口为 Failed");
        assert!(member.last_error.is_some(), "应写入异常退出诊断信息");

        // 正常退出前调用 disarm()，即使窗口内有并发 Steer 将状态置为 Running 也不得误踩为 Failed
        set_teammate_status(&target, TeammateStatus::Running);
        set_teammate_error(&target, None);
        {
            let mut guard = begin_driving(&target).expect("应能重新获取单飞守卫");
            guard.disarm();
        }
        let after_disarm = TEAM_STATE
            .teammates()
            .as_ref()
            .and_then(|m| m.get(&target))
            .map(|m| m.status.clone());
        assert_eq!(
            after_disarm,
            Some(TeammateStatus::Running),
            "disarm() 后的正常析构不得把并发 Running 踩踏为 Failed"
        );
    }

    #[test]
    fn record_teammate_settlement_does_not_duplicate_lead_inbox() {
        let uid = Uuid::new_v4().simple().to_string();
        let host = format!("host-dedup-{uid}");
        let marker = format!("unique-teammate-preview-{uid}");

        record_teammate_settlement(SubagentSettlementNotice {
            parent_session_id: host.clone(),
            subagent_id: format!("team-{uid}"),
            description: "前端联调".to_string(),
            stop_reason: "completed".to_string(),
            output_preview: Some(marker.clone()),
            error: None,
            settled_at_ms: now_unix_ms(),
            actor_kind: Some(SettlementActorKind::Teammate),
        });

        // 结算队列应收到该通知
        let drained = drain_subagent_settlements_for_session(&host);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].actor_kind, Some(SettlementActorKind::Teammate));

        // Lead 收件箱中不得额外出现该 preview（避免与 send_message("lead") 双倍重复）
        let dup_in_lead = TEAM_STATE
            .inboxes()
            .as_ref()
            .and_then(|map| map.get(LEAD_TARGET))
            .is_some_and(|q| q.iter().any(|m| m.content.contains(&marker)));
        assert!(!dup_in_lead, "record_teammate_settlement 不得向 Lead 收件箱重复投递");
    }

    #[test]
    fn job_nonzero_exit_notifies_main_agent_immediately_without_waiting_for_timeout() {
        ensure_job_settlement_bridge_installed();
        let parent_session = format!("job-settle-latency-{}", Uuid::new_v4());
        let started_at = std::time::Instant::now();

        #[cfg(unix)]
        let args = pony_tools::jobs::JobStartArgs {
            command: "sh".to_string(),
            args: Some(vec![
                "-c".to_string(),
                "sleep 0.2; echo 'boom-stderr-42' >&2; exit 1".to_string(),
            ]),
            cwd: None,
            timeout_ms: Some(15_000),
            description: Some("0.2s 非零退出实测作业".to_string()),
        };

        #[cfg(windows)]
        let args = pony_tools::jobs::JobStartArgs {
            command: "cmd".to_string(),
            args: Some(vec![
                "/C".to_string(),
                "ping -n 1 127.0.0.1 >nul & echo boom-stderr-42 1>&2 & exit /b 1".to_string(),
            ]),
            cwd: None,
            timeout_ms: Some(15_000),
            description: Some("0.2s 非零退出实测作业".to_string()),
        };

        let started = crate::agent::jobs::job_start_scoped(args, None, Some(&parent_session))
            .expect("job_start_scoped 应成功启动");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut drained = Vec::new();
        while std::time::Instant::now() < deadline {
            drained = drain_subagent_settlements_for_session(&parent_session);
            if !drained.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let elapsed_ms = started_at.elapsed().as_millis();

        assert_eq!(
            drained.len(),
            1,
            "非 0 退出作业必须在 3s 内（远小于 15s timeout）向主会话投递唯一结算通知，实际耗时 {elapsed_ms}ms"
        );
        // 0.2s 进程运行 + watcher 探测 + stderr 冲刷，总耗时应远低于 15,000ms 超时兜底
        assert!(
            elapsed_ms < 2_500,
            "作业退出后通知时延过高（疑似退化为等超时）：elapsed={elapsed_ms}ms"
        );
        let notice = &drained[0];
        assert_eq!(notice.subagent_id, format!("job:{}", started.job_id));
        assert_eq!(notice.stop_reason, "failed");
        assert_eq!(notice.actor_kind, Some(SettlementActorKind::Job));
        assert!(
            settlement_notices_need_lead_wakeup(&drained),
            "非 0 退出作业结算通知必须触发空闲主会话自动唤醒"
        );
        let err = notice.error.as_deref().unwrap_or("");
        assert!(
            err.contains("exit_code=1") && err.contains("boom-stderr-42"),
            "非 0 退出结算通知必须携带 exit_code 与 stderr 摘要，实际 error={err:?}"
        );
        // 确认幂等：二次 drain 不应重复投递
        std::thread::sleep(std::time::Duration::from_millis(40));
        assert!(
            drain_subagent_settlements_for_session(&parent_session).is_empty(),
            "同一作业终态结算通知不得重复投递"
        );
    }


    #[test]
    fn pr253_tool_router_installs_bridge_formats_raw_job_id_and_skips_lead_inbox() {
        // 生产路径：仅构造 ToolRouter（不手调 ensure_job_settlement_bridge_installed）即完成桥接
        let _router = crate::agent::tools::ToolRouter::new();
        let parent_session = format!("job-e2e-router-{}", Uuid::new_v4());
        let marker = format!("stderr-marker-{}", Uuid::new_v4());

        let args = pony_tools::jobs::JobStartArgs {
            command: "sh".to_string(),
            args: Some(vec![
                "-c".to_string(),
                format!("echo '{marker}' >&2; exit 2"),
            ]),
            cwd: None,
            timeout_ms: Some(10_000),
            description: Some("生产路径桥接校验".to_string()),
        };
        let started = crate::agent::jobs::job_start_scoped(args, None, Some(&parent_session))
            .expect("job_start_scoped");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut drained = Vec::new();
        while std::time::Instant::now() < deadline {
            drained = drain_subagent_settlements_for_session(&parent_session);
            if !drained.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(drained.len(), 1);
        let formatted = format_subagent_settlement_message(&drained);
        assert!(
            formatted.contains(&started.job_id) && !formatted.contains(&format!("job:{}", started.job_id)),
            "格式化提示应直接展示真实 job_id 供 job_output/job_kill 调用，实际：{formatted}"
        );
        // 不得污染全局 lead 收件箱
        let leaked_in_lead = TEAM_STATE
            .inboxes()
            .as_ref()
            .and_then(|map| map.get(LEAD_TARGET))
            .is_some_and(|q| q.iter().any(|m| m.content.contains(&marker)));
        assert!(!leaked_in_lead, "后台作业结算不得写入全局 lead 收件箱");
    }

    #[test]
    fn teammate_timing_transitions_cover_steer_interrupt_and_panic_guard() {
        let target = "timing-state-machine-worker";
        let host = "host-timing-state-machine";
        {
            let mut lock = TEAM_STATE.teammates();
            let map = lock.get_or_insert_with(HashMap::new);
            map.insert(
                target.to_string(),
                TeammateMember {
                    target: target.to_string(),
                    name: target.to_string(),
                    role: "executor".to_string(),
                    status: TeammateStatus::Active,
                    description: String::new(),
                    is_driving: false,
                    last_error: None,
                    model: None,
                    started_at_ms: None,
                    finished_at_ms: None,
                    preset_id: None,
                    write_scopes: None,
                    last_completed_message: None,
                    runtime_status_text: None,
                    output_preview: None,
                },
            );
        }
        set_teammate_host_session(target, host);
        set_teammate_model(target, Some("gpt-5-mini"));

        let snapshot = || {
            TEAM_STATE
                .teammates()
                .as_ref()
                .and_then(|m| m.get(target))
                .cloned()
                .expect("member exists")
        };

        // 1. Active -> Steer(Running)：首次唤醒必须写入 started_at_ms，且模型名保留。
        enqueue_message_in_host(
            SendMessageArgs {
                target: target.to_string(),
                message: "第一轮".to_string(),
                mode: Some(MessageDeliveryMode::Steer),
            },
            Some(host),
        )
        .expect("steer enqueue 1");
        let s1 = snapshot();
        assert_eq!(s1.status, TeammateStatus::Running);
        assert_eq!(s1.model.as_deref(), Some("gpt-5-mini"));
        assert!(s1.started_at_ms.is_some(), "Steer 首次进入 Running 必须写入 started_at_ms");
        assert!(s1.finished_at_ms.is_none(), "Running 状态不得带 finished_at_ms");

        // 2. Running -> Inactive：正常收口必须冻结 finished_at_ms。
        set_teammate_status(target, TeammateStatus::Inactive);
        let s2 = snapshot();
        assert_eq!(s2.status, TeammateStatus::Inactive);
        assert!(s2.finished_at_ms.is_some(), "Inactive 必须冻结 finished_at_ms");

        // 3. Inactive -> Steer(Running)：再次唤醒必须清空 finished_at_ms 并开启新一轮计时。
        enqueue_message_in_host(
            SendMessageArgs {
                target: target.to_string(),
                message: "第二轮".to_string(),
                mode: Some(MessageDeliveryMode::Steer),
            },
            Some(host),
        )
        .expect("steer enqueue 2");
        let s3 = snapshot();
        assert_eq!(s3.status, TeammateStatus::Running);
        assert!(s3.started_at_ms.is_some());
        assert!(s3.finished_at_ms.is_none(), "Steer 重入 Running 必须清空上一轮 finished_at_ms");

        // 4. Running -> interrupt_agent(Interrupted)：中断必须立即冻结 finished_at_ms。
        interrupt_agent_as_for_host(
            InterruptAgentArgs {
                target: target.to_string(),
                reason: None,
            },
            &TeamCaller::lead(),
            Some(host),
        )
        .expect("interrupt");
        let s4 = snapshot();
        assert_eq!(s4.status, TeammateStatus::Interrupted);
        assert!(s4.finished_at_ms.is_some(), "interrupt_agent 必须冻结 finished_at_ms");

        // 5. Running -> DrivingGuard::drop(Failed)：panic 兜底收口必须冻结 finished_at_ms。
        set_teammate_status(target, TeammateStatus::Running);
        assert!(snapshot().finished_at_ms.is_none());
        {
            let _guard = DrivingGuard {
                target: target.to_string(),
                disarmed: false,
                registry: crate::agent::orchestration_registry::active_team_registry(),
            };
        }
        let s5 = snapshot();
        assert_eq!(s5.status, TeammateStatus::Failed);
        assert!(s5.finished_at_ms.is_some(), "DrivingGuard::drop 兜底 Failed 必须冻结 finished_at_ms");

        // 清理全局静态状态
        if let Some(map) = TEAM_STATE.teammates().as_mut() {
            map.remove(target);
        }
        if let Some(map) = TEAM_STATE.inboxes().as_mut() {
            map.remove(target);
        }
        if let Some(map) = TEAM_STATE.teammate_host_sessions().as_mut() {
            map.remove(target);
        }
    }

    #[test]
    fn wait_agent_for_session_wakes_immediately_when_background_job_finishes() {
        ensure_job_settlement_bridge_installed();
        let host_session = format!("wait-job-wakeup-{}", Uuid::new_v4());

        #[cfg(unix)]
        let (cmd, cmd_args) = (
            "sh".to_string(),
            Some(vec!["-c".to_string(), "sleep 0.2; echo job-done-42".to_string()]),
        );
        #[cfg(windows)]
        let (cmd, cmd_args) = (
            "cmd".to_string(),
            Some(vec!["/C".to_string(), "ping -n 2 127.0.0.1 >nul & echo job-done-42".to_string()]),
        );

        let _started = crate::agent::jobs::job_start_scoped(
            pony_tools::jobs::JobStartArgs {
                command: cmd,
                args: cmd_args,
                cwd: None,
                timeout_ms: Some(10_000),
                description: Some("后台构建作业".to_string()),
            },
            None,
            Some(&host_session),
        )
        .expect("start background job");

        let started_wait = std::time::Instant::now();
        let waited = wait_agent_for_session(
            WaitAgentArgs {
                timeout_ms: Some(15_000),
            },
            &TeamCaller::lead(),
            Some(&host_session),
        )
        .expect("wait_agent_for_session");

        assert!(!waited.timed_out, "后台作业结束后应立即唤醒而非等到 timeout");
        assert!(
            waited.no_progress.is_none(),
            "存在运行中后台作业时不得误报 no-active-peer，实际：{:?}",
            waited.no_progress
        );
        assert!(
            started_wait.elapsed() < std::time::Duration::from_secs(4),
            "唤醒耗时不应接近 timeout_ms，实际 {:?}",
            started_wait.elapsed()
        );
        // 清理并验证结算已入队
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut drained = Vec::new();
        while std::time::Instant::now() < deadline {
            drained = drain_subagent_settlements_for_session(&host_session);
            if !drained.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(drained.len(), 1, "后台作业退出后应已写入本会话 settlement 队列");
    }

    #[test]
    fn wait_agent_for_session_short_circuits_when_settlement_already_pending() {
        let host_session = format!("wait-pending-shortcircuit-{}", Uuid::new_v4());
        record_subagent_settlement(SubagentSettlementNotice {
            parent_session_id: host_session.clone(),
            subagent_id: "job:pre-settled-1".to_string(),
            description: "已完成的后台作业".to_string(),
            stop_reason: "completed".to_string(),
            output_preview: Some("all green".to_string()),
            error: None,
            settled_at_ms: 1,
            actor_kind: Some(SettlementActorKind::Job),
        });
        assert!(has_pending_settlements_for_session(&host_session));

        let started_wait = std::time::Instant::now();
        let waited = wait_agent_for_session(
            WaitAgentArgs {
                timeout_ms: Some(15_000),
            },
            &TeamCaller::lead(),
            Some(&host_session),
        )
        .expect("wait_agent_for_session");

        assert!(!waited.timed_out);
        assert!(waited.no_progress.is_none(), "已有未消费结算时不得返回 no-active-peer");
        assert!(
            started_wait.elapsed() < std::time::Duration::from_millis(500),
            "已有未消费结算时必须立即返回，避免丢边沿死等"
        );
        let drained = drain_subagent_settlements_for_session(&host_session);
        assert_eq!(drained.len(), 1);
        assert!(!has_pending_settlements_for_session(&host_session));
    }

    #[test]
    fn wait_agent_for_session_isolates_background_jobs_across_sessions() {
        let other_session = format!("wait-iso-other-{}", Uuid::new_v4());
        let my_session = format!("wait-iso-mine-{}", Uuid::new_v4());

        #[cfg(unix)]
        let (cmd, cmd_args) = ("sh".to_string(), Some(vec!["-c".to_string(), "sleep 5".to_string()]));
        #[cfg(windows)]
        let (cmd, cmd_args) = (
            "cmd".to_string(),
            Some(vec!["/C".to_string(), "ping -n 6 127.0.0.1 >nul".to_string()]),
        );

        let started = crate::agent::jobs::job_start_scoped(
            pony_tools::jobs::JobStartArgs {
                command: cmd,
                args: cmd_args,
                cwd: None,
                timeout_ms: Some(10_000),
                description: Some("其他会话作业".to_string()),
            },
            None,
            Some(&other_session),
        )
        .expect("start other session job");

        let started_wait = std::time::Instant::now();
        let waited = wait_agent_for_session(
            WaitAgentArgs {
                timeout_ms: Some(15_000),
            },
            &TeamCaller::lead(),
            Some(&my_session),
        )
        .expect("wait_agent_for_session");

        let _ = crate::agent::jobs::job_kill_scoped(
            pony_tools::jobs::JobKillArgs {
                job_id: started.job_id,
                reason: Some("test_cleanup".to_string()),
            },
            Some(&other_session),
        );
        let _ = drain_subagent_settlements_for_session(&other_session);

        assert!(!waited.timed_out);
        assert_eq!(
            waited.no_progress.as_ref().map(|p| p.reason.as_str()),
            Some("no-active-peer"),
            "其他会话的后台作业不得阻塞当前会话"
        );
        assert!(started_wait.elapsed() < std::time::Duration::from_millis(500));
    }

    #[test]
    fn wait_agent_for_session_isolates_teammates_across_sessions() {
        let host_a = format!("wait-tm-host-a-{}", Uuid::new_v4());
        let host_b = format!("wait-tm-host-b-{}", Uuid::new_v4());
        let target_a = format!("tm-iso-a-{}", Uuid::new_v4());
        {
            let mut lock = TEAM_STATE.teammates();
            let map = lock.get_or_insert_with(HashMap::new);
            map.insert(
                target_a.clone(),
                TeammateMember {
                    target: target_a.clone(),
                    name: target_a.clone(),
                    role: "executor".to_string(),
                    status: TeammateStatus::Running,
                    description: String::new(),
                    is_driving: true,
                    last_error: None,
                    model: None,
                    started_at_ms: Some(1),
                    finished_at_ms: None,
                    preset_id: None,
                    write_scopes: None,
                    last_completed_message: None,
                    runtime_status_text: None,
                    output_preview: None,
                },
            );
        }
        {
            let mut hosts = TEAM_STATE.teammate_host_sessions();
            hosts
                .get_or_insert_with(HashMap::new)
                .insert(target_a.clone(), host_a.clone());
        }

        let started_wait = std::time::Instant::now();
        let waited_b = wait_agent_for_session(
            WaitAgentArgs {
                timeout_ms: Some(15_000),
            },
            &TeamCaller::lead(),
            Some(&host_b),
        )
        .expect("wait_agent_for_session for host_b");

        if let Some(map) = TEAM_STATE.teammates().as_mut() {
            map.remove(&target_a);
        }
        if let Some(map) = TEAM_STATE.teammate_host_sessions().as_mut() {
            map.remove(&target_a);
        }

        assert!(!waited_b.timed_out);
        assert_eq!(
            waited_b.no_progress.as_ref().map(|p| p.reason.as_str()),
            Some("no-active-peer"),
            "其他会话的运行中队友不得阻塞当前空闲会话"
        );
        assert!(started_wait.elapsed() < std::time::Duration::from_millis(500));
    }

    #[test]
    fn wait_agent_for_session_wakes_immediately_when_promoted_job_finishes() {
        use pony_tools::tool_runtime::ProcessBackend;
        ensure_job_settlement_bridge_installed();
        let host_session = format!("wait-promoted-job-{}", Uuid::new_v4());
        let manager = pony_tools::process::ProcessManager::new();
        let sandbox = pony_tools::tool_runtime::SandboxRequest {
            workspace_root: ".".to_string(),
            allow_network: false,
            environment_allowlist: Vec::new(),
            isolate_environment: false,
        };
        #[cfg(unix)]
        let (program, args) = (
            "sh".to_string(),
            vec!["-c".to_string(), "sleep 0.2; echo promoted-ok-99".to_string()],
        );
        #[cfg(windows)]
        let (program, args) = (
            "cmd".to_string(),
            vec![
                "/C".to_string(),
                "ping -n 2 127.0.0.1 >nul & echo promoted-ok-99".to_string(),
            ],
        );

        let handle = manager
            .start(&pony_tools::tool_runtime::ProcessStartRequest {
                session_id: host_session.clone(),
                program,
                arguments: args,
                cwd: Some(".".to_string()),
                sandbox,
            })
            .expect("start process for promoted job");

        let job_id = pony_tools::jobs::register_promoted_with_description(
            pony_tools::jobs::PromotedJobSpec {
                manager,
                session_id: host_session.clone(),
                handle,
                command_line: "promoted-test".to_string(),
                first_stdout: String::new(),
                first_stderr: String::new(),
                stdout_truncated: false,
                stderr_truncated: false,
                cancel: None,
                owner: Some(host_session.clone()),
                cleanup_script: None,
                description: Some("转后台命令唤醒测试".to_string()),
            },
        )
        .expect("register_promoted_with_description");

        let started_wait = std::time::Instant::now();
        let waited = wait_agent_for_session(
            WaitAgentArgs {
                timeout_ms: Some(15_000),
            },
            &TeamCaller::lead(),
            Some(&host_session),
        )
        .expect("wait_agent_for_session");

        assert!(!waited.timed_out, "promoted 作业结束后应立即唤醒");
        assert!(waited.no_progress.is_none());
        assert!(started_wait.elapsed() < std::time::Duration::from_secs(4));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut drained = Vec::new();
        while std::time::Instant::now() < deadline {
            drained = drain_subagent_settlements_for_session(&host_session);
            if !drained.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].subagent_id, format!("job:{job_id}"));
    }

    #[test]
    fn settlement_signal_listener_pushes_session_id_and_auto_unsubscribes_on_false() {
        use std::sync::{atomic::{AtomicUsize, Ordering}, Arc};
        let target_session = format!("signal-push-{}", Uuid::new_v4());
        let observed = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls = Arc::new(AtomicUsize::new(0));

        let observed_ref = Arc::clone(&observed);
        let calls_ref = Arc::clone(&calls);
        let target_clone = target_session.clone();
        register_settlement_signal_listener(Arc::new(move |sid| {
            if sid != target_clone {
                return true;
            }
            calls_ref.fetch_add(1, Ordering::Relaxed);
            observed_ref.lock().unwrap().push(sid.to_string());
            // 首次返回 true，第二次返回 false 触发自动注销
            calls_ref.load(Ordering::Relaxed) < 2
        }));

        let mk_notice = |idx: usize| SubagentSettlementNotice {
            parent_session_id: target_session.clone(),
            subagent_id: format!("job:sig-{idx}"),
            description: "信号推送测试".to_string(),
            stop_reason: "completed".to_string(),
            output_preview: None,
            error: None,
            settled_at_ms: idx as u64,
            actor_kind: Some(SettlementActorKind::Job),
        };

        record_subagent_settlement(mk_notice(1));
        record_subagent_settlement(mk_notice(2));
        record_subagent_settlement(mk_notice(3));

        assert_eq!(calls.load(Ordering::Relaxed), 2, "返回 false 后监听器应自动注销，不再接收第 3 次推送");
        assert_eq!(
            *observed.lock().unwrap(),
            vec![target_session.clone(), target_session.clone()]
        );
        let _ = drain_subagent_settlements_for_session(&target_session);
    }

    #[test]
    fn format_teammate_display_name_capitalizes_english_names_and_preserves_non_english() {
        assert_eq!(format_teammate_display_name("alice"), "Alice");
        assert_eq!(format_teammate_display_name("  bob  "), "Bob");
        assert_eq!(format_teammate_display_name("john doe"), "John Doe");
        assert_eq!(format_teammate_display_name("mary-jane"), "Mary-Jane");
        assert_eq!(format_teammate_display_name("o'connor"), "O'Connor");
        assert_eq!(format_teammate_display_name("o\u{2019}connor"), "O\u{2019}Connor");
        assert_eq!(format_teammate_display_name("McDonald"), "McDonald");
        assert_eq!(format_teammate_display_name("Alice"), "Alice");
        assert_eq!(format_teammate_display_name("ALICE"), "ALICE");
        assert_eq!(format_teammate_display_name("QA"), "QA");
        assert_eq!(format_teammate_display_name("小明"), "小明");
        assert_eq!(format_teammate_display_name("订单专家"), "订单专家");
        assert_eq!(format_teammate_display_name("   "), "");
    }

    #[test]
    fn register_teammate_capitalizes_english_display_name_while_keeping_lowercase_target() {
        let suffix = Uuid::new_v4().simple().to_string();
        let raw_name = format!("  claire-{} ", &suffix[..6]);
        let expected_name = format!("Claire-{}", {
            let mut chars = suffix[..6].chars();
            match chars.next() {
                Some(first) if first.is_ascii_lowercase() => {
                    format!("{}{}", first.to_ascii_uppercase(), chars.as_str())
                }
                _ => suffix[..6].to_string(),
            }
        });
        let expected_target = normalize_target(&raw_name);
        let caller = TeamCaller::lead();

        let (result, target, _) = register_teammate(
            SpawnTeammateArgs {
                name: raw_name,
                role: Some("调研".to_string()),
                description: "测试英文名首字母大写".to_string(),
                prompt: String::new(),
                context: Some("fresh".to_string()),
                timeout: None,
                provider_id: None,
                model_id: None,
                model: None,
                tier: None,
                required_capabilities: None,
                reasoning_effort: None,
                write_scopes: None,
                allowed_tools: None,
                use_worktree: None,
                preset: None,
                external_agent: None,
            },
            &caller,
        )
        .expect("register_teammate must succeed");

        assert_eq!(target, expected_target);
        assert_eq!(result.member.target, expected_target);
        assert_eq!(result.member.name, expected_name);

        // 清理测试成员，不污染进程内名册
        if let Some(map) = TEAM_STATE.teammates().as_mut() {
            map.remove(&expected_target);
        }
        if let Some(map) = TEAM_STATE.inboxes().as_mut() {
            map.remove(&expected_target);
        }
        if let Some(map) = TEAM_STATE.teammate_sessions().as_mut() {
            map.remove(&expected_target);
        }
    }
}
