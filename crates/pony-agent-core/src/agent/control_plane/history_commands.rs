// history_commands: 历史 graph / 会话 runtime view / 分支变更 / inspect / delete 命令。
// 由 control_plane/mod.rs 的 HostControlPlane 巨型 impl 拆分而来，行为与结构保持一致。
use super::{HostControlPlane, GraphRunCheckpointQuery, GraphRunCheckpoint, SessionSnapshotQuery, SessionSnapshot, ExecutionCheckpointQuery, GraphRunSubmissionPlanQuery, HistoryGraphQuery, HistoryGraphView, HistoryCursorQuery, HistoryCursorState, CheckoutHistoryNodeCommand, HistoryCheckoutResponse, HistoryCheckoutMode, RestoreBranchHeadCommand, RestoreBranchHeadResponse, ForkFromHistoryNodeCommand, ForkFromHistoryNodeResponse, SwitchHistoryBranchCommand, SwitchHistoryBranchResponse, SessionRuntimeViewQuery, SessionRuntimeView, GraphRunSubmissionPlan, GraphRunPhase, RetrievedContextQuery, RetrievedContextState, DeleteSessionCommand, SessionOverview, HostInspectionQuery, HostInspectionSnapshot};

impl HostControlPlane {
    pub fn load_graph_run_checkpoint(
        &self,
        query: GraphRunCheckpointQuery,
    ) -> Option<GraphRunCheckpoint> {
        let graph_runs = self.graph_runs.lock().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] graph run lock poisoned");
            e.into_inner()
        });
        let run_id = query.run_id?;
        let run = graph_runs.load_run(&run_id)?;
        Some(self.graph_runner.build_checkpoint(&run))
    }

    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
    pub fn load_session_snapshot(&self, query: SessionSnapshotQuery) -> SessionSnapshot {
        let mut snapshot = self
            .sessions_rwlock
            .read()
            .unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            })
            .snapshot_at_readonly(query.session_id.as_deref(), None, &[]);
        let checkpoint = self.load_execution_checkpoint(ExecutionCheckpointQuery {
            turn_id: None,
            session_id: Some(snapshot.conversation_id.clone()),
        });
        let run =
            self.resolve_graph_run_for_retrieval(None, Some(snapshot.conversation_id.as_str()));
        let submission_plan = Some(self.resolve_graph_run_submission_plan(
            GraphRunSubmissionPlanQuery {
                session_id: Some(snapshot.conversation_id.clone()),
                node_id: None,
                run_id: run.as_ref().map(|item| item.id.clone()),
            },
        ));
        snapshot.run_control_audit_summary = Self::project_run_control_audit_summary(
            run.as_ref(),
            checkpoint.as_ref(),
            submission_plan.as_ref(),
            None,
        );
        snapshot
    }

    /// B148：稀疏会话库的**按需定向装载**（`pony resume` / `/resume` / 队友会话切换共用）。
    ///
    /// 全量模式与已装载会话 ⇒ 幂等 `true`；库内没有该会话 ⇒ `false`（调用方按新会话处理）。
    /// 调用顺序契约：`hydrate_session` → `load_session_runtime_view`，反了就只看到空会话。
    pub fn hydrate_session(&self, session_id: &str) -> bool {
        self.sessions_rwlock
            .write()
            .unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            })
            .hydrate_session(session_id)
    }

    /// ADR 0094：`pony resume <id>` 的按需恢复入口 —— legacy blob 行丢失但规范化表
    /// 仍有数据时，把该会话重建回内存并回写，后面的 `load_session_runtime_view`
    /// 才有历史可hydrate。返回 `true` = 会话可用。
    pub fn recover_session_from_normalized(&self, session_id: &str) -> bool {
        self.sessions_rwlock
            .write()
            .unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            })
            .recover_session_from_normalized(session_id)
    }

    pub fn load_history_graph(&self, query: HistoryGraphQuery) -> HistoryGraphView {
        let session_id = self.normalize_history_session_id(query.session_id);
        let (nodes, branches, cursor) = self
            .sessions_rwlock
            .write()
            .unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            })
            .load_history_graph(Some(session_id.as_str()));
        HistoryGraphView {
            session_id,
            nodes: nodes.iter().map(Self::history_node_view).collect(),
            branches: branches.iter().map(Self::history_branch_view).collect(),
            cursor: Self::history_cursor_state(&cursor),
        }
    }

    pub fn load_history_cursor(&self, query: HistoryCursorQuery) -> HistoryCursorState {
        let session_id = self.normalize_history_session_id(query.session_id);
        let cursor = self
            .sessions_rwlock
            .write()
            .unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            })
            .load_history_cursor(Some(session_id.as_str()));
        Self::history_cursor_state(&cursor)
    }

    /// PA-095 #6（实施后审核 P1）：补 flush 后的当前事件水位——命令自身的
    /// history-control 事件入账后的水位，保证"响应版本即下次通行版本"的
    /// 乐观锁 round-trip。只读内存状态（不触发 load 路径的 ensure/save 副作用，
    /// 那会把 checkout 的截断态"修复"回去）；None = 会话不存在/锁中毒（回退快照）。
    fn fresh_cursor_version(control_plane: &Self, session_id: Option<&str>) -> Option<u64> {
        let sessions = control_plane.sessions_rwlock.read().ok()?;
        sessions.current_event_watermark(session_id?)
    }

    pub fn checkout_history_node(
        &self,
        command: CheckoutHistoryNodeCommand,
    ) -> Result<HistoryCheckoutResponse, String> {
        let session_id = self.normalize_history_session_id(command.session_id);
        let requested_mode = command.mode;
        let mut sessions = self.sessions_rwlock.write().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
            e.into_inner()
        });
        let before_state = Self::project_message_state(&sessions.snapshot_at(
            Some(session_id.as_str()),
            None,
            &[],
        ));
        let snapshot = sessions.checkout_history_node(
            Some(session_id.as_str()),
            &command.node_id,
            Self::history_checkout_mode_to_session(requested_mode),
            command.expected_cursor_version,
        )?;
        drop(sessions);
        // PA-095 #3：同 fork——释放写锁后立即重试提交锁内发射的全局事件。
        let _ = crate::agent::turn_flow::flush_session_buffered_events(session_id.as_str());
        if let Ok(mut sessions) = self.sessions_rwlock.write() {
            sessions.finalize_event_watermark(session_id.as_str(), "");
        }
        // PA-095 #6（实施后审核 P1）：响应 cursor 取补 flush 后的最新状态——
        // 命令自身 history-control 事件已入日志并推进水位，"响应版本即下次
        // 通行版本"的乐观锁 round-trip 才成立（pre-flush 快照必然滞后一拍）。
        let message_state = Self::project_message_state(&snapshot);
        let message_delta = Self::diff_message_state(&before_state, &message_state);
        // PA-095 #6（实施后审核 P1）：结构取快照（load 路径有 ensure/save 副作用
        // 不可重读——会把 checkout 截断态修复回去），版本数值取补 flush 后的当前
        // 水位：命令自身 history-control 事件已入账，"响应版本即下次通行版本"。
        let mut cursor = Self::history_cursor_state(&snapshot.history_cursor);
        if let Some(watermark) = Self::fresh_cursor_version(self, Some(session_id.as_str())) {
            cursor.cursor_version = Some(watermark);
        }
        let applied_mode =
            Self::history_checkout_mode_from_session(snapshot.history_cursor.checkout_mode.clone());
        let degraded = matches!(
            snapshot.history_cursor.checkout_status,
            crate::agent::session::HistoryCheckoutStatus::DegradedToTranscriptOnly
        );
        let history_state_evidence = Self::project_history_state_evidence(&snapshot);
        Ok(HistoryCheckoutResponse {
            session_id,
            node_id: command.node_id,
            requested_mode,
            applied_mode,
            transcript_restore_applied: true,
            workspace_rollback_capable: snapshot
                .history_nodes
                .iter()
                .find(|node| Some(node.node_id.as_str()) == snapshot.resolved_node_id.as_deref())
                .is_some_and(|node| node.workspace_ref.rollback_capable),
            workspace_rollback_applied: requested_mode
                == HistoryCheckoutMode::TranscriptAndWorkspace
                && !degraded,
            degraded,
            degradation_reason: degraded.then(|| "workspace_rollback_unsupported".to_string()),
            history_state_evidence,
            history_state_audit_summary: Self::project_history_state_audit_summary(&snapshot),
            message_revision: message_state.revision,
            message_delta,
            cursor,
        })
    }

    pub fn restore_branch_head(
        &self,
        command: RestoreBranchHeadCommand,
    ) -> Result<RestoreBranchHeadResponse, String> {
        let session_id = self.normalize_history_session_id(command.session_id);
        let mut sessions = self.sessions_rwlock.write().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
            e.into_inner()
        });
        let before_state = Self::project_message_state(&sessions.snapshot_at(
            Some(session_id.as_str()),
            None,
            &[],
        ));
        let snapshot = sessions.restore_branch_head(
            Some(session_id.as_str()),
            command.branch_id.as_deref(),
            command.expected_cursor_version,
        )?;
        drop(sessions);
        // PA-095 #3：同 fork——释放写锁后立即重试提交锁内发射的全局事件。
        let _ = crate::agent::turn_flow::flush_session_buffered_events(session_id.as_str());
        if let Ok(mut sessions) = self.sessions_rwlock.write() {
            sessions.finalize_event_watermark(session_id.as_str(), "");
        }
        // PA-095 #6（实施后审核 P1）：响应 cursor 取补 flush 后的最新状态。
        let message_state = Self::project_message_state(&snapshot);
        let message_delta = Self::diff_message_state(&before_state, &message_state);
        let workspace_rollback_capable = snapshot
            .history_nodes
            .iter()
            .find(|node| Some(node.node_id.as_str()) == snapshot.resolved_node_id.as_deref())
            .is_some_and(|node| node.workspace_ref.rollback_capable);
        let mut cursor = Self::history_cursor_state(&snapshot.history_cursor);
        if let Some(watermark) = Self::fresh_cursor_version(self, Some(session_id.as_str())) {
            cursor.cursor_version = Some(watermark);
        }
        Ok(RestoreBranchHeadResponse {
            session_id,
            branch_id: snapshot.history_cursor.active_branch_id.clone(),
            restored_node_id: snapshot.resolved_node_id.clone(),
            transcript_restore_applied: true,
            workspace_rollback_capable,
            workspace_rollback_applied: false,
            degraded: false,
            degradation_reason: None,
            history_state_evidence: Self::project_history_state_evidence(&snapshot),
            history_state_audit_summary: Self::project_history_state_audit_summary(&snapshot),
            message_revision: message_state.revision,
            message_delta,
            cursor,
        })
    }

    pub fn fork_from_history_node(
        &self,
        command: ForkFromHistoryNodeCommand,
    ) -> Result<ForkFromHistoryNodeResponse, String> {
        let session_id = self.normalize_history_session_id(command.session_id);
        let mut sessions = self.sessions_rwlock.write().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
            e.into_inner()
        });
        let before_state = Self::project_message_state(&sessions.snapshot_at(
            Some(session_id.as_str()),
            None,
            &[],
        ));
        let before = sessions.load_history_cursor(Some(session_id.as_str()));
        let snapshot = sessions.fork_from_history_node(
            Some(session_id.as_str()),
            &command.node_id,
            command.expected_cursor_version,
        )?;
        drop(sessions);
        // PA-095 #3：写锁内经 emit_global_event 发射的 ForkCreated 在内联 flush
        // 时因锁忙被保留（try_write 化防自锁死锁）；释放锁后立即重试提交。
        let _ = crate::agent::turn_flow::flush_session_buffered_events(session_id.as_str());
        if let Ok(mut sessions) = self.sessions_rwlock.write() {
            sessions.finalize_event_watermark(session_id.as_str(), "");
        }
        // PA-095 #6（实施后审核 P1）：响应 cursor 取补 flush 后的最新状态。
        let message_state = Self::project_message_state(&snapshot);
        let message_delta = Self::diff_message_state(&before_state, &message_state);
        let created_branch_id = snapshot
            .history_cursor
            .active_branch_id
            .clone()
            .ok_or_else(|| "fork did not produce an active branch".to_string())?;
        let branch = snapshot
            .history_branches
            .iter()
            .find(|item| item.branch_id == created_branch_id)
            .cloned()
            .ok_or_else(|| "forked branch not found in snapshot".to_string())?;
        let mut branch_view = Self::history_branch_view(&branch);
        if branch_view.forked_from_branch_id.is_none() {
            branch_view.forked_from_branch_id = before.active_branch_id;
        }
        let mut cursor = Self::history_cursor_state(&snapshot.history_cursor);
        if let Some(watermark) = Self::fresh_cursor_version(self, Some(session_id.as_str())) {
            cursor.cursor_version = Some(watermark);
        }
        Ok(ForkFromHistoryNodeResponse {
            session_id,
            node_id: command.node_id,
            branch: branch_view,
            history_state_evidence: Self::project_history_state_evidence(&snapshot),
            history_state_audit_summary: Self::project_history_state_audit_summary(&snapshot),
            message_revision: message_state.revision,
            message_delta,
            cursor,
        })
    }

    pub fn switch_history_branch(
        &self,
        command: SwitchHistoryBranchCommand,
    ) -> Result<SwitchHistoryBranchResponse, String> {
        let session_id = self.normalize_history_session_id(command.session_id);
        let mut sessions = self.sessions_rwlock.write().unwrap_or_else(|e| {
            tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
            e.into_inner()
        });
        let before_state = Self::project_message_state(&sessions.snapshot_at(
            Some(session_id.as_str()),
            None,
            &[],
        ));
        let snapshot = sessions.switch_history_branch(
            Some(session_id.as_str()),
            &command.branch_id,
            command.expected_cursor_version,
        )?;
        drop(sessions);
        // PA-095 #3：同 fork——释放写锁后立即重试提交锁内发射的全局事件。
        let _ = crate::agent::turn_flow::flush_session_buffered_events(session_id.as_str());
        if let Ok(mut sessions) = self.sessions_rwlock.write() {
            sessions.finalize_event_watermark(session_id.as_str(), "");
        }
        // PA-095 #6（实施后审核 P1）：响应 cursor 取补 flush 后的最新状态。
        let message_state = Self::project_message_state(&snapshot);
        let message_delta = Self::diff_message_state(&before_state, &message_state);
        let mut cursor = Self::history_cursor_state(&snapshot.history_cursor);
        if let Some(watermark) = Self::fresh_cursor_version(self, Some(session_id.as_str())) {
            cursor.cursor_version = Some(watermark);
        }
        Ok(SwitchHistoryBranchResponse {
            session_id,
            branch_id: command.branch_id,
            node_id: snapshot.resolved_node_id.clone(),
            history_state_evidence: Self::project_history_state_evidence(&snapshot),
            history_state_audit_summary: Self::project_history_state_audit_summary(&snapshot),
            message_revision: message_state.revision,
            message_delta,
            cursor,
        })
    }

    pub fn load_session_runtime_view(&self, query: SessionRuntimeViewQuery) -> SessionRuntimeView {
        // 契约 C1（`.dev-team/contract-matrix-subagent-session-view.md`）：稀疏会话存储下
        // 未装载会话的 `snapshot_at_readonly` 只返回缺省快照（并记
        // `session_read_unloaded_denied`），表现为「点开子智能体/队友会话看不到历史」。
        // 调用顺序契约（见上方 `hydrate_session` 文档）在此强制成立：先按需定向装载，
        // 再读快照。TUI 的 `/agents` 进入路径本就先 hydrate，桌面端此前漏了这一步。
        if let Some(session_id) = query
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            self.hydrate_session(session_id);
        }
        let checkpoint = self.load_execution_checkpoint(ExecutionCheckpointQuery {
            turn_id: query.turn_id,
            session_id: query.session_id.clone(),
        });
        let resolved_session_id =
            self.normalize_history_session_id(query.session_id.or_else(|| {
                checkpoint
                    .as_ref()
                    .and_then(|checkpoint| checkpoint.session_id.clone())
            }));

        // If no explicit node_id, fall back to the session cursor's visible
        // node so that checkout_history_node state is preserved across
        // client reconnects / session switches without every client
        // having to track visibleNodeId.
        // 只读查询：直接从内存 sessions_view 读取 cursor，避免调用带写锁与 ensure/save 副作用的 load_history_cursor。
        let resolved_node_id = query.node_id.clone().or_else(|| {
            let sessions = self.sessions_rwlock.read().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            });
            sessions
                .get_session(resolved_session_id.as_str())
                .and_then(|session| {
                    let cursor = &session.history_cursor;
                    cursor.visible_node_id.as_ref().filter(|visible| {
                        cursor
                            .branch_head_node_id
                            .as_ref() != Some(*visible)
                    }).cloned()
                })
        });

        let run = self.resolve_graph_run_for_retrieval(
            query.run_id.as_deref(),
            Some(resolved_session_id.as_str()),
        );
        let submission_plan = Some(self.resolve_graph_run_submission_plan(
            GraphRunSubmissionPlanQuery {
                session_id: Some(resolved_session_id.clone()),
                node_id: resolved_node_id.clone(),
                run_id: query.run_id,
            },
        ));
        let session = self
            .sessions_rwlock
            .read()
            .unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            })
            .snapshot_at_readonly(
                Some(resolved_session_id.as_str()),
                resolved_node_id.as_deref(),
                &[],
            );
        let retrieved = self
            .runtime
            .read()
            .expect("runtime lock poisoned")
            .inspect_retrieved_context_at(
                Some(resolved_session_id.as_str()),
                resolved_node_id.as_deref(),
                run.as_ref(),
                checkpoint.as_ref(),
                None,
            );

        let resolved_visible_node_id = session.history_cursor.visible_node_id.clone();
        let active_branch_head_node_id = session.history_cursor.branch_head_node_id.clone();
        let is_at_branch_head = resolved_visible_node_id == active_branch_head_node_id;
        let message_state = Self::project_message_state(&session);
        SessionRuntimeView {
            message_state,
            history_state_evidence: Self::project_history_state_evidence(&session),
            history_state_audit_summary: Self::project_history_state_audit_summary(&session),
            run_control_audit_summary: Self::project_run_control_audit_summary(
                run.as_ref(),
                checkpoint.as_ref(),
                submission_plan.as_ref(),
                None,
            ),
            history_nodes: Some(
                session
                    .history_nodes
                    .iter()
                    .map(Self::history_node_view)
                    .collect(),
            ),
            history_branches: Some(
                session
                    .history_branches
                    .iter()
                    .map(Self::history_branch_view)
                    .collect(),
            ),
            history_cursor: Some(Self::history_cursor_state(&session.history_cursor)),
            control_boundary_evidence: Self::project_runtime_view_control_boundary_evidence(
                run.as_ref(),
            ),
            session,
            retrieved,
            checkpoint,
            submission_plan,
            authority_mode: "host_authoritative".to_string(),
            resolved_visible_node_id,
            active_branch_head_node_id,
            is_at_branch_head,
            cursor_version: Some(0),
        }
    }

    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
    pub fn resolve_graph_run_submission_plan(
        &self,
        query: GraphRunSubmissionPlanQuery,
    ) -> GraphRunSubmissionPlan {
        let (run, has_unresolved_ask_waits) = {
            // 锁纪律：`self.graph_runs` 是非重入 Mutex，绝不允许在持锁作用域内调用会再次加锁的
            // 方法（resolve_graph_run_for_retrieval / load_graph_run / load_execution_checkpoint /
            // load_active_graph_run_for_session）。run_id 命中时，run 快照与 ask-wait 判定必须在
            // 同一个 guard 内原子完成（避免撕裂读）；只有未命中 fallback 才锁外解析 + 独立短锁判 waits。
            let hit = query.run_id.as_deref().map(|run_id| {
                let store = self.graph_runs.lock().unwrap_or_else(|e| {
                    eprintln!("[pony-agent] graph run lock poisoned (run_id={run_id}): {e}");
                    e.into_inner()
                });
                store.load_run(run_id).map(|run| {
                    let unresolved = crate::agent::graph::has_unresolved_ask_waits(&store, &run.id);
                    (run, unresolved)
                })
            });
            if let Some(Some((hit_run, unresolved))) = hit { (Some(hit_run), unresolved) } else {
                let loaded_run =
                    self.resolve_graph_run_for_retrieval(None, query.session_id.as_deref());
                let unresolved = loaded_run
                    .as_ref()
                    .is_some_and(|r| {
                        let store = self.graph_runs.lock().unwrap_or_else(|e| {
                            eprintln!("[pony-agent] graph run lock poisoned (run_id={}, session_id={:?}), recovering: {e}", r.id, query.session_id);
                            e.into_inner()
                        });
                        crate::agent::graph::has_unresolved_ask_waits(&store, &r.id)
                    });
                (loaded_run, unresolved)
            }
        };

        if let Some(checkpoint) = self.load_execution_checkpoint(ExecutionCheckpointQuery {
            turn_id: None,
            session_id: query.session_id.clone(),
        }) {
            if let Some(command) = checkpoint.submission_command.clone() {
                let checkpoint_run = run.as_ref().filter(|run| {
                    checkpoint.run_id.as_deref().or(query.run_id.as_deref())
                        == Some(run.id.as_str())
                });
                let (command, run_id, source) = if has_unresolved_ask_waits {
                    ("start_graph_run_stream".to_string(), None, "checkpoint")
                } else {
                    Self::resolve_submission_command_against_run(checkpoint_run, &command)
                };
                return Self::build_graph_run_submission_plan(
                    command,
                    run_id,
                    if source == "default" {
                        "checkpoint"
                    } else {
                        "graph_run_reconciled"
                    },
                    Some(&checkpoint),
                );
            }
        }

        if let Some(run) = run.as_ref() {
            if has_unresolved_ask_waits {
                return Self::build_graph_run_submission_plan(
                    "start_graph_run_stream".to_string(),
                    None,
                    "graph_run_reconciled",
                    None,
                );
            }
            if run.phase == GraphRunPhase::Running {
                return Self::build_graph_run_submission_plan(
                    "continue_graph_run_stream".to_string(),
                    Some(run.id.clone()),
                    "graph_run",
                    None,
                );
            }
            let requested_command = match run.phase {
                GraphRunPhase::Completed | GraphRunPhase::Failed | GraphRunPhase::Cancelled => {
                    "start_graph_run_stream"
                }
                GraphRunPhase::Paused => "resume_graph_run_stream",
                _ => "continue_graph_run_stream",
            };
            let (command, run_id, source) =
                Self::resolve_submission_command_against_run(Some(run), requested_command);
            return Self::build_graph_run_submission_plan(command, run_id, source, None);
        }

        let _ = query.node_id;
        Self::build_graph_run_submission_plan(
            "start_graph_run_stream".to_string(),
            None,
            "default",
            None,
        )
    }

    pub fn load_retrieved_context(&self, query: RetrievedContextQuery) -> RetrievedContextState {
        let checkpoint = self.load_execution_checkpoint(ExecutionCheckpointQuery {
            turn_id: query.turn_id,
            session_id: query.session_id.clone(),
        });
        let resolved_session_id =
            self.normalize_history_session_id(query.session_id.or_else(|| {
                checkpoint
                    .as_ref()
                    .and_then(|checkpoint| checkpoint.session_id.clone())
            }));
        let run = self.resolve_graph_run_for_retrieval(
            query.run_id.as_deref(),
            Some(resolved_session_id.as_str()),
        );
        self.runtime
            .read()
            .expect("runtime lock poisoned")
            .inspect_retrieved_context_at(
                Some(resolved_session_id.as_str()),
                query.node_id.as_deref(),
                run.as_ref(),
                checkpoint.as_ref(),
                None,
            )
    }

    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
    pub fn delete_session(&self, command: DeleteSessionCommand) -> Vec<SessionOverview> {
        let remaining = self
            .sessions_rwlock
            .write()
            .unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            })
            .remove_session(&command.session_id);
        // ADR 0074: a deleted session's pending Asks are orphaned by GC, so a restart cannot
        // resurrect a panel for a conversation that no longer exists.
        let now_ms = self.ask_dispatcher.clock().now_ms();
        let reclaimed = self.gc_orphan_asks(std::slice::from_ref(&command.session_id), now_ms);
        if reclaimed > 0 {
            eprintln!(
                "[pony-agent] deleted session `{}` orphaned {reclaimed} pending Ask(s)",
                command.session_id
            );
        }
        // B130：goal sidecar 按 session 存（`agent/goal.rs::SESSION_GOALS`），会话删除后
        // 条目会永久残留并随删除次数单调增长；会话 id 若被复用还会读到上一会话的目标。
        // fail-soft：清理失败**不得**阻塞/回滚会话删除（删除已是用户可见的事实），
        // 但必须留结构化诊断，否则 sidecar 泄漏又变成静默债务。
        self.mailbox.clear_target(&command.session_id);
        self.session_cache.remove(&command.session_id);
        self.event_bus.clear_session(&command.session_id);
        // 会话级模型选择两态状态同理：只按 session_id 增长、无上限，且 id 被复用时会
        // 读到上一会话的「已选/已生效」（审查非阻断项指出 `clear_session` 零生产调用方）。
        // 幂等无副作用（`HashMap::remove`），会话不存在时静默返回。
        self.model_selection_registry().clear_session(&command.session_id);
        let _ = self.storage_port.sessions().delete_snapshot(&command.session_id);
        let clear_res = if self.has_custom_goal_scope {
            self.goal_scope().clear_goal(&command.session_id)
        } else {
            let _ = self.goal_scope().clear_goal(&command.session_id);
            crate::agent::goal::clear_goal(&command.session_id)
        };
        if let Err(error) = clear_res {
            crate::agent::otel::log::log_json_with_fields(
                "warn",
                "goal_clear_on_session_delete_failed",
                None,
                &[
                    ("stage", serde_json::json!("delete_session")),
                    ("session_id", serde_json::json!(command.session_id)),
                    ("error", serde_json::json!(error)),
                ],
            );
        }
        remaining
    }

    #[expect(clippy::needless_pass_by_value, reason = "保持既有参数值传递签名以维持跨模块与调用点兼容")]
    pub fn inspect(&self, query: HostInspectionQuery) -> HostInspectionSnapshot {
        let turn = self.load_execution_checkpoint(ExecutionCheckpointQuery {
            turn_id: query.turn_id.clone(),
            session_id: query.session_id.clone(),
        });
        let resolved_session_id = query.session_id.clone().or_else(|| {
            turn.as_ref()
                .and_then(|checkpoint| checkpoint.session_id.clone())
        });
        let run = (query.include_run || query.include_retrieved)
            .then(|| {
                self.resolve_graph_run_for_retrieval(
                    query.run_id.as_deref(),
                    resolved_session_id.as_deref(),
                )
            })
            .flatten();
        let retrieved = if query.include_retrieved {
            let runtime = self.runtime.read().expect("runtime lock poisoned");
            Some(runtime.inspect_retrieved_context(
                resolved_session_id.as_deref(),
                run.as_ref(),
                turn.as_ref(),
                None,
            ))
        } else {
            None
        };

        HostInspectionSnapshot {
            surface: "host-control-plane/v1".to_string(),
            turn,
            session: query.include_session.then(|| {
                self.load_session_snapshot(SessionSnapshotQuery {
                    session_id: resolved_session_id,
                })
            }),
            retrieved,
            sessions: query.include_sessions.then(|| self.list_sessions()),
            run: query.include_run.then_some(run).flatten(),
            runs: query.include_runs.then(|| self.list_graph_runs()),
        }
    }
}

#[cfg(test)]
mod b130_tests {
    use super::*;
    use crate::agent::goal::test_support::TempGoalStore;
    use crate::agent::goal::{
        clear_goal, create_goal, get_goal, reset_goal_store_for_test, CreateGoalArgs, GetGoalArgs,
        GOAL_STORE_PATH_ENV,
    };
    use std::fs;

    fn create_session_goal(session: &str) -> String {
        create_goal(CreateGoalArgs {
            session_id: Some(session.to_string()),
            objective: "会话删除后不得留下目标".to_string(),
            max_goal_rounds: Some(5),
        })
        .expect("create_goal")
        .goal
        .id
    }

    fn goal_of(session: &str) -> Option<crate::agent::goal::GoalData> {
        get_goal(GetGoalArgs {
            session_id: Some(session.to_string()),
        })
        .expect("get_goal")
        .goal
    }

    /// B130：删除会话必须同时清掉该会话的 goal 条目（内存 + 磁盘），且重复删除幂等。
    #[test]
    fn deleting_session_clears_goal_sidecar_entry() {
        let _lock = crate::agent::goal::test_support::lock();
        let store = TempGoalStore::install("delete-success");
        let runtime = crate::agent::runtime::AgentRuntimeBuilder::new()
            .session_store(crate::agent::session::SessionStore::memory_only())
            .build();
        let control_plane = HostControlPlane::with_runtime(runtime);
        let session = "b130-delete-success";
        let goal_id = create_session_goal(session);
        assert!(goal_of(session).is_some(), "前置：目标已创建");

        let _remaining = control_plane.delete_session(DeleteSessionCommand {
            session_id: session.to_string(),
        });

        assert!(goal_of(session).is_none(), "删除会话后内存中的目标必须消失");
        // 磁盘面：重新加载后仍不得残留（否则跨进程合并会把条目带回）。
        reset_goal_store_for_test();
        assert!(
            goal_of(session).is_none(),
            "删除会话后 sidecar 不得残留该会话目标"
        );
        let store_path = store.path();
        if store_path.exists() {
            let disk = fs::read_to_string(store_path).expect("read goal sidecar");
            assert!(
                !disk.contains(&goal_id),
                "sidecar 不得再出现被删目标的 id：{disk}"
            );
        }

        // 幂等：再次删除同一会话不报错、不复活目标。
        control_plane.delete_session(DeleteSessionCommand {
            session_id: session.to_string(),
        });
        assert!(goal_of(session).is_none());
    }

    /// B130 fail-soft：goal 清理落盘失败必须**不阻塞**会话删除，且内存记录回滚保留。
    ///
    /// 注入方式（不碰真实磁盘）：把 sidecar 的父目录替换为普通文件——`persist_goal_store`
    /// 的 `create_dir_all` 必然失败，但内存里的目标仍在（中间不 reset），于是 `clear_goal`
    /// 走到「落盘失败 ⇒ 回滚内存 ⇒ 返回 Err」的真实分支。
    #[test]
    fn goal_clear_failure_does_not_block_session_delete() {
        let _lock = crate::agent::goal::test_support::lock();
        let store = TempGoalStore::install("fail-soft");
        let runtime = crate::agent::runtime::AgentRuntimeBuilder::new()
            .session_store(crate::agent::session::SessionStore::memory_only())
            .build();
        let control_plane = HostControlPlane::with_runtime(runtime);
        let session = "b130-delete-fail-soft";
        create_session_goal(session);

        let blocked_parent = store.dir().join("blocked-parent");
        fs::write(&blocked_parent, b"not-a-directory").expect("write blocker file");
        std::env::set_var(GOAL_STORE_PATH_ENV, blocked_parent.join("goal_store.json"));

        // 不 panic 即证明会话删除未被 goal 清理失败阻断。
        let remaining = control_plane.delete_session(DeleteSessionCommand {
            session_id: session.to_string(),
        });
        assert!(
            !remaining
                .iter()
                .any(|overview| overview.conversation_id == session),
            "会话必须已从列表移除（删除语义不受 goal 清理失败影响）"
        );
        assert!(
            goal_of(session).is_some(),
            "clear 落盘失败必须回滚内存记录（不得谎报已删除）"
        );

        // 恢复可写路径后重试清理成功——证明失败只是「这次没清掉」，不是永久卡死。
        std::env::set_var(GOAL_STORE_PATH_ENV, store.path());
        assert!(
            clear_goal(session).expect("clear after restore"),
            "重试必须真删"
        );
        assert!(goal_of(session).is_none());
    }
}
