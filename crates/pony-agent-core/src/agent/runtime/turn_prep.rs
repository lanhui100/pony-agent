// turn_prep: 轮次准备（prepare_turn / plan_turn）与 planner / capability / skill 各类 envelope 与 trace 记录构建。
// 由 runtime/mod.rs 的 AgentRuntime 巨型 impl 拆分而来，行为与结构保持一致。
use super::*;
use crate::agent::capability_bridge::SkillDescriptor;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnPrepMode {
    Initial,
    PostCompactionRebuild,
}

impl AgentRuntime {
    pub(crate) fn prepare_turn(
        &self,
        input: &TurnInput,
        reject_empty: bool,
        ask_injection: Option<&GraphAskResumeInjection>,
    ) -> Result<PreparedTurn, String> {
        self.prepare_turn_with_options(
            input,
            reject_empty,
            ask_injection,
            TurnPrepMode::Initial,
            None,
        )
    }

    /// 压缩/溢出自救后的延迟系统提示词重建入口：跳过重复 `auto_compact_before_turn`、
    /// `plan_mode::commit_pending` 及重复手势告警日志，且可固定当前 turn 的 `provider`，
    /// 仅基于最新已压缩会话快照刷新 system prompt、`meter_line` 与 `planning_request`
    /// （正常 intra-turn hop 不调用，确保 KV cache 前缀冻结不变）。
    #[expect(clippy::fn_params_excessive_bools, reason = "mirrors prepare_turn reject_empty flag")]
    pub(super) fn rebuild_prepared_turn_after_compaction(
        &self,
        input: &TurnInput,
        reject_empty: bool,
        ask_injection: Option<&GraphAskResumeInjection>,
        pinned_provider: Option<&ProviderManager>,
    ) -> Result<PreparedTurn, String> {
        self.prepare_turn_with_options(
            input,
            reject_empty,
            ask_injection,
            TurnPrepMode::PostCompactionRebuild,
            pinned_provider,
        )
    }

    #[expect(clippy::fn_params_excessive_bools, reason = "mirrors prepare_turn reject_empty flag")]
    fn prepare_turn_with_options(
        &self,
        input: &TurnInput,
        reject_empty: bool,
        ask_injection: Option<&GraphAskResumeInjection>,
        mode: TurnPrepMode,
        pinned_provider: Option<&ProviderManager>,
    ) -> Result<PreparedTurn, String> {
        let user_message = if reject_empty {
            let trimmed = input.message.trim();
            if trimmed.is_empty() {
                return Err("Message is empty.".to_string());
            }
            trimmed.to_string()
        } else {
            normalize_user_message(&input.message)
        };

        let provider = pinned_provider
            .cloned()
            .unwrap_or_else(|| self.resolve_provider(input));
        let workspace_mode = input.workspace_mode.as_deref();
        if mode == TurnPrepMode::Initial {
            self.auto_compact_before_turn(input, &provider);
        }

        // 获取最终（可能已压缩）的快照
        let session = {
            let mut sessions = self.sessions.write().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            });
            sessions.snapshot_at(
                input.session_id.as_deref(),
                input.node_id.as_deref(),
                &input.history,
            )
        };

        let preliminary_retrieved = self.context_builder.retrieve_context_state(
            &user_message,
            &[],
            workspace_mode,
            &session,
            None,
            None,
        );
        let effective_images =
            self.resolve_turn_images(input, &preliminary_retrieved, &provider)?;
        let harness_mode = crate::agent::minimal_mode::resolve_turn_harness_mode(
            Some(session.conversation_id.as_str()),
            input.harness_mode,
        );
        let (tools, planner_skills) =
            self.resolve_tool_surface_and_skills(&provider, harness_mode);
        Self::freeze_turn_request_header(&preliminary_retrieved, &provider, &tools);
        let mut retrieved = if effective_images.is_empty() {
            preliminary_retrieved
        } else {
            self.context_builder.retrieve_context_state(
                &user_message,
                &effective_images,
                workspace_mode,
                &session,
                None,
                None,
            )
        };
        retrieved.turn_context.harness_mode = harness_mode;
        if harness_mode.is_minimal() {
            retrieved.turn_context.meter_line =
                Some(crate::agent::minimal_mode::build_minimal_meter_line(&provider, &session));
        } else if mode == TurnPrepMode::Initial {
            // P3：每轮 pre-step 边界（附件校验通过、组装请求前）提交待生效的 Plan 模式切换意图。
            let _ = crate::agent::plan_mode::commit_pending(&session.conversation_id);
        }
        let mut planning_request = self.context_builder.build_request(
            self.graph.name(),
            &provider,
            &retrieved,
            &planner_skills,
        );
        // B144：工具面含跨 turn 可变来源时记账（幂等；只观测，不改请求内容）。
        planning_request
            .observation
            .note_dynamic_tool_surface(!harness_mode.is_minimal() && crate::agent::mcp_config::tool_surface_is_dynamic());
        let build_context_observation = build_context_observation(&planning_request, &tools);
        let display_message = input
            .display_message
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| user_message.clone());

        // Phase-4 P0: seed a consumed Ask resume injection into the provider context as a
        // completed assistant tool-call + terminal tool-result pair (design.md Decision 5). The
        // pair is inserted immediately before the current user message so the model sees the
        // answer and continues instead of a fresh user turn.
        let ask_resume_native_pair = ask_injection.map(|injection| {
            inject_ask_resume_into_planning_request(&provider, injection, &mut planning_request)
        });

        // D3：点名技能的手势注入——**只在本首步**装配一次（turn_stream 步进复用同一请求对象），
        // 以 user 角色尾巴落地（绝不进 developer `system-reminder`）；Ask 续轮不注入。
        let mut skill_miss = None;
        if ask_resume_native_pair.is_none() && !harness_mode.is_minimal() {
            let session_id = input.session_id.as_deref().unwrap_or_default();
            let workspace_root =
                crate::agent::context::resolve_session_instruction_root(&retrieved);
            let budget_tokens = crate::agent::context::input_budget_tokens(&provider)
                .unwrap_or(crate::agent::compression::FALLBACK_INPUT_BUDGET_TOKENS);
            let gesture = crate::agent::skill_invocation::build_turn_injection(
                session_id,
                &user_message,
                &workspace_root,
                budget_tokens,
            );
            // ADVISORY：告警落结构化日志（truncated / alias_conflict / disabled 可按 session 检索）。
            if mode == TurnPrepMode::Initial {
                crate::agent::skill_invocation::log_gesture_warnings(session_id, &gesture.warnings);
            }
            if let Some(assembly) = gesture.assembly.as_ref() {
                crate::agent::skill_invocation::append_injection_as_user_tail(
                    &mut planning_request,
                    &assembly.text,
                );
            }
            skill_miss = gesture.miss;
        }

        Ok(PreparedTurn {
            user_message,
            display_message,
            retrieved,
            provider,
            tools,
            planner_skills,
            planning_request,
            build_context_observation,
            ask_resume_native_pair,
            skill_miss,
            harness_mode,
            surface_replace_generation: session.replace_generation,
        })
    }

    /// 当会话发生模型切换且新模型窗口严格更小时，解析上一轮使用的较大窗口 provider，
    /// 以便先用原模型完成摘要预压，避免新小模型在压缩请求本身溢出。
    fn auto_compact_before_turn(&self, input: &TurnInput, provider: &ProviderManager) {
        let snapshot = {
            let sessions = self.sessions.read().unwrap_or_else(|e| {
                tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                e.into_inner()
            });
            sessions.snapshot_at_readonly(
                input.session_id.as_deref(),
                input.node_id.as_deref(),
                &input.history,
            )
        };
        let config = crate::agent::compression::CompressionConfig::default();
        let pressure = crate::agent::compression::ContextPressure::from_layers(
            &snapshot.history,
            &snapshot.provider_native_transcript,
        )
        .with_measured_input_tokens(
            crate::agent::session::last_context_input_tokens(&snapshot)
                .map(|tokens| tokens as usize),
        );
        if pressure.is_measured_spike() {
            runtime_log(format!(
                "compact:measured_usage_spike session={} measured={:?} layered={} plausible_upper={}",
                snapshot.conversation_id,
                pressure.measured_input_tokens,
                pressure.layered_tokens(),
                pressure.plausible_measured_upper(),
            ));
        }
        if !crate::agent::compression::should_compress_pressure(pressure, provider, &config) {
            return;
        }
        let session_id = snapshot.conversation_id.clone();
        let harness_mode = crate::agent::minimal_mode::resolve_turn_harness_mode(
            Some(session_id.as_str()),
            input.harness_mode,
        );
        let workspace_mode = input.workspace_mode.as_deref();
        let outcome = if let Some(larger_provider) =
            self.previous_larger_window_provider(&snapshot, provider)
        {
            let larger_ctx =
                self.compaction_prefix_context(&larger_provider, harness_mode, workspace_mode);
            match compaction_ops::compact_session_with_sessions_for_mode_and_threshold(
                &self.sessions,
                larger_provider,
                Some(provider),
                &session_id,
                compaction_ops::CompactionMode::Auto,
                &larger_ctx,
            ) {
                Ok(outcome) => Ok(outcome),
                Err(first_err) => {
                    runtime_log(format!(
                        "compact:model_switch_fallback session={session_id} err={first_err}"
                    ));
                    let prefix_ctx =
                        self.compaction_prefix_context(provider, harness_mode, workspace_mode);
                    compaction_ops::compact_session_with_sessions_for_mode(
                        &self.sessions,
                        provider.clone(),
                        &session_id,
                        compaction_ops::CompactionMode::Auto,
                        &prefix_ctx,
                    )
                }
            }
        } else {
            let prefix_ctx =
                self.compaction_prefix_context(provider, harness_mode, workspace_mode);
            compaction_ops::compact_session_with_sessions_for_mode(
                &self.sessions,
                provider.clone(),
                &session_id,
                compaction_ops::CompactionMode::Auto,
                &prefix_ctx,
            )
        };
        match outcome {
            Ok(outcome) if outcome.compacted && outcome.reason == "pruned_tool_results" => {
                pony_observability::otel::log::emit_diagnostic_line(&format!(
                    "[pony-agent] auto compaction completed (stage-1 pruner): pruned {} oversized tool results, kept {} messages",
                    outcome.compressed_count, outcome.kept_count
                ));
            }
            Ok(outcome) if outcome.compacted => pony_observability::otel::log::emit_diagnostic_line(&format!(
                "[pony-agent] auto compaction completed: compressed {} messages, kept {}",
                outcome.compressed_count, outcome.kept_count
            )),
            Ok(outcome) => pony_observability::otel::log::emit_diagnostic_line(&format!(
                "[pony-agent] auto compaction skipped: {} (not splittable at retain budget)",
                outcome.reason
            )),
            Err(error) => pony_observability::otel::log::emit_diagnostic_line(&format!(
                "[pony-agent] session compression failed: {error}, continuing without compression"
            )),
        }
    }

    /// 单一真相源：按 `provider` 视觉能力与 `harness_mode` 解析当前生效的工具面与 planner skills。
    ///
    /// 主对话 `prepare_turn` 与 Prefix-Fork 压缩共用本函数，保证工具列表与系统前缀严格一致以复用 KV Cache。
    pub(crate) fn resolve_tool_surface_and_skills(
        &self,
        provider: &ProviderManager,
        harness_mode: pony_protocol::harness_mode::HarnessMode,
    ) -> (Vec<ToolDefinition>, Vec<SkillDescriptor>) {
        let vision_support =
            pony_protocol::harness_mode::VisionInputSupport::from(provider.supports_image_input());
        let effective_policy = crate::agent::minimal_mode::effective_tool_surface_policy(
            &self.tool_surface_policy,
            harness_mode,
            vision_support,
        );
        // ADR 0065 decision 8 / ADR 0066（T2）：Standard 模式 = 内建面 + 外部工具（MCP/插件）；
        // Minimal 模式仅取内建面并按极简白名单过滤（跳过外部 MCP 工具注入）。
        let mut tools = if harness_mode.is_minimal() {
            crate::agent::tools::builtin_tools()
        } else {
            crate::agent::mcp_config::surface_tool_definitions()
        };
        if !effective_policy.is_unrestricted() {
            tools.retain(|tool| effective_policy.is_allowed(tool.name));
        }
        let mut planner_skills = if harness_mode.is_minimal() {
            Vec::new()
        } else {
            self.capability_registry
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .list_skills_for_planner()
        };
        if !effective_policy.is_unrestricted() {
            planner_skills.retain(|skill| {
                effective_policy.is_allowed(&skill.skill_id)
                    && skill
                        .composed_capability_refs
                        .iter()
                        .all(|cap| effective_policy.is_allowed(cap))
            });
        }
        (tools, planner_skills)
    }

    fn freeze_turn_request_header(
        retrieved: &RetrievedContextState,
        provider: &ProviderManager,
        tools: &[ToolDefinition],
    ) {
        let Some(workspace_root) = retrieved
            .session_context
            .env_info
            .as_ref()
            .map(|env| env.cwd.as_str())
            .filter(|cwd| !cwd.trim().is_empty())
        else {
            return;
        };
        let header = crate::agent::workspace_hotloader::SessionRequestHeaderSnapshot {
            model: provider.model().to_string(),
            protocol: provider.protocol_label().to_string(),
            tool_names: tools.iter().map(|tool| tool.name.to_string()).collect(),
        };
        let frozen = crate::agent::workspace_hotloader::get_global_workspace_hotloader()
            .freeze_or_load_request_header(
                workspace_root,
                &retrieved.session_context.conversation_id,
                &header,
            );
        if frozen != header {
            runtime_log(format!(
                "context:header-drift session={} frozen_model={} current_model={} frozen_tools={} current_tools={}",
                retrieved.session_context.conversation_id,
                frozen.model,
                header.model,
                frozen.tool_names.len(),
                header.tool_names.len(),
            ));
        }
    }

    fn previous_larger_window_provider(
        &self,
        snapshot: &crate::agent::session::SessionSnapshot,
        new_provider: &ProviderManager,
    ) -> Option<ProviderManager> {
        let new_window = new_provider.context_window_tokens()?;
        let last_trace = snapshot.turn_trace_history.last()?;
        let prev_provider_name = last_trace.provider_name.as_deref()?;
        let prev_model = last_trace.provider_model.as_deref()?;
        if prev_provider_name == new_provider.name() && prev_model == new_provider.model() {
            return None;
        }
        let candidate = self.resolve_provider_for(Some(prev_provider_name), Some(prev_model), None);
        let prev_window = candidate.context_window_tokens()?;
        (prev_window > new_window).then_some(candidate)
    }

    pub(crate) fn plan_turn(&self, prepared: &PreparedTurn) -> Result<PlannedTurn, String> {
        let preflight_decision = self.planner.preflight_decision(
            &prepared.user_message,
            prepared.retrieved.planner_history(),
            &prepared.planner_skills,
        );
        let mut preflight_dispatch = self.dispatch_planner_hooks(
            PlannerHookPoint::TurnPreflight,
            &self.build_planner_preflight_envelope(
                &prepared.user_message,
                prepared.retrieved.planner_history(),
                &prepared.planner_skills,
                preflight_decision.as_ref(),
            ),
            preflight_decision,
            None,
        );
        if let Some(error) = preflight_dispatch.fail_turn_error.take() {
            return Err(error);
        }
        if let Some(error) = preflight_dispatch.blocked_error.take() {
            return Err(error);
        }
        let preflight_decision = preflight_dispatch.decision;
        let mut planner_hook_trace_records = preflight_dispatch.trace_records;
        planner_hook_trace_records.push(self.build_planner_preflight_trace_record(
            &prepared.user_message,
            &prepared.planner_skills,
            preflight_decision.as_ref(),
        ));

        let (mut first_decision, initial_decision_duration_ms, initial_decision_retry) =
            if prepared.provider.requires_provider_native_tool_flow() {
                // native tool flow（reasoning 模型，如 DeepSeek thinking 模式）下必须由
                // provider 生成决策：工具执行后的 follow-up 请求需要把 assistant 消息的
                // reasoning_content 完整回传给 API，本地 planner 决策没有该字段，
                // 会被 DeepSeek 等 thinking 模式以 invalid_request_error 拒绝。
                // F2（重试窗口纯净）：账本起点即 per-call 计时起点，重试/退避在
                // `provider_decision_with_mode` 内部，不共源就会被算进 dur。
                let started_at = crate::agent::retry::begin_provider_attempt_window();
                let decision = provider_decision_with_mode(
                    &prepared.provider,
                    &prepared.planning_request,
                    &prepared.tools,
                    crate::agent::turn_flow::LlmRequestMode::Initial,
                )?;
                // wave-acp-delegate C5.1：账本（window）随 `PlannedTurn` 一路带到 per-call
                // 记录结算点——只取 `.duration_ms` 会把重试事实丢掉。
                let pure_call_window =
                    crate::agent::retry::take_pure_call_window(started_at, None);
                (
                    decision,
                    Some(pure_call_window.duration_ms),
                    ProviderCallRetryMeta::from_window(pure_call_window.window.as_ref()),
                )
            } else {
                match preflight_decision {
                    // 本地 planner 已给决策 ⇒ 本跳没有 provider 调用（duration/重试元数据均无观测）。
                    Some(decision) => (decision, None, ProviderCallRetryMeta::single_attempt()),
                    None => {
                        // F2：同上（同步首跳 decision 的 per-call dur 必须纯净）。
                        let started_at = crate::agent::retry::begin_provider_attempt_window();
                        let decision = provider_decision_with_mode(
                            &prepared.provider,
                            &prepared.planning_request,
                            &prepared.tools,
                            crate::agent::turn_flow::LlmRequestMode::Initial,
                        )?;
                        let pure_call_window =
                            crate::agent::retry::take_pure_call_window(started_at, None);
                        (
                            decision,
                            Some(pure_call_window.duration_ms),
                            ProviderCallRetryMeta::from_window(pure_call_window.window.as_ref()),
                        )
                    }
                }
            };

        if let Some(tool_call) = first_decision.tool_call.take() {
            let normalized = normalize_tool_directive(
                tool_call,
                first_decision.assistant_message.take(),
                &first_decision.output_text,
                first_decision.reasoning_content.as_deref(),
                first_decision.reasoning_content_value.as_ref(),
            )?;
            first_decision.tool_call = normalized.tool_call;
            first_decision.assistant_message = normalized.assistant_message;
            if first_decision.tool_call.is_none()
                && first_decision.output_text.trim().is_empty()
                && !normalized.output_text.trim().is_empty()
            {
                first_decision.output_text = normalized.output_text;
            }
        }

        if let Some(error) = provider_failure_message(
            &first_decision.provider_mode,
            first_decision.fallback_reason.as_deref(),
        ) {
            return Err(error);
        }

        let resolved_tool_call = self.resolve_tool_call(
            &prepared.user_message,
            prepared.retrieved.planner_history(),
            &prepared.planner_skills,
            first_decision.tool_call.clone(),
            !prepared.provider.requires_provider_native_tool_flow(),
        );
        let mut tool_selection_dispatch = self.dispatch_planner_hooks(
            PlannerHookPoint::ToolSelection,
            &self.build_planner_tool_selection_envelope(
                &prepared.user_message,
                prepared.retrieved.planner_history(),
                &prepared.planner_skills,
                first_decision.tool_call.as_ref(),
                resolved_tool_call.as_ref(),
            ),
            None,
            resolved_tool_call,
        );
        if let Some(error) = tool_selection_dispatch.fail_turn_error.take() {
            return Err(error);
        }
        if let Some(error) = tool_selection_dispatch.blocked_error.take() {
            return Err(error);
        }
        let resolved_tool_call = tool_selection_dispatch.selected_tool_call;
        planner_hook_trace_records.extend(tool_selection_dispatch.trace_records);
        planner_hook_trace_records.push(self.build_planner_tool_selection_trace_record(
            &prepared.user_message,
            first_decision.tool_call.as_ref(),
            resolved_tool_call.as_ref(),
        ));

        Ok(PlannedTurn {
            first_decision,
            resolved_tool_call,
            initial_decision_duration_ms,
            initial_decision_retry,
            planner_hook_trace_records,
        })
    }

    pub(crate) fn build_planner_preflight_trace_record(
        &self,
        user_message: &str,
        planner_skills: &[crate::agent::capability_bridge::SkillDescriptor],
        decision: Option<&ProviderDecision>,
    ) -> HookTraceRecord {
        let summary = match decision.and_then(|decision| decision.tool_call.as_ref()) {
            Some(tool_call) => format!(
                "planner preflight produced normalized provider decision with tool `{}`",
                tool_call.name
            ),
            None if decision.is_some() => {
                "planner preflight produced normalized provider decision without tool call"
                    .to_string()
            }
            None => "planner preflight deferred first decision to provider resolution".to_string(),
        };
        build_observe_hook_trace_record(
            "planner.preflight.observe",
            TurnHookPoint::PlannerTurnPreflight,
            1,
            summary,
            Some(format!(
                "message={} skills={}",
                preview_text(user_message, 64),
                planner_skills.len()
            )),
        )
    }

    pub(crate) fn build_planner_tool_selection_trace_record(
        &self,
        user_message: &str,
        provider_tool_call: Option<&ToolCall>,
        resolved_tool_call: Option<&ToolCall>,
    ) -> HookTraceRecord {
        let provider_tool = provider_tool_call
            .map(|tool_call| tool_call.name.as_str())
            .unwrap_or("none");
        let resolved_tool = resolved_tool_call
            .map(|tool_call| tool_call.name.as_str())
            .unwrap_or("none");
        let summary = if provider_tool == resolved_tool {
            format!(
                "planner tool selection kept normalized tool path `{}`",
                resolved_tool
            )
        } else {
            format!(
                "planner tool selection rewrote normalized tool path from `{}` to `{}`",
                provider_tool, resolved_tool
            )
        };
        build_observe_hook_trace_record(
            "planner.tool_selection.observe",
            TurnHookPoint::PlannerToolSelection,
            1,
            summary,
            Some(format!("message={}", preview_text(user_message, 64))),
        )
    }

    pub(crate) fn build_planner_preflight_envelope(
        &self,
        user_message: &str,
        history: &[TurnHistoryMessage],
        available_skills: &[crate::agent::capability_bridge::SkillDescriptor],
        decision: Option<&ProviderDecision>,
    ) -> PlannerFactsEnvelope {
        PlannerFactsEnvelope {
            session_id: None,
            run_id: None,
            hook_point: PlannerHookPoint::TurnPreflight,
            source_boundary: "runtime.plan_turn.preflight".to_string(),
            planner_source: "turn_planner.preflight_decision".to_string(),
            user_message_summary: Some(preview_text(user_message, 64)),
            history_turn_count: history.len(),
            available_skill_ids: available_skills
                .iter()
                .map(|skill| skill.skill_id.clone())
                .collect(),
            provider_decision_summary: decision.map(summarize_provider_decision),
            provider_tool_call_name: decision
                .and_then(|decision| decision.tool_call.as_ref())
                .map(|tool_call| tool_call.name.clone()),
            graph_goal_summary: None,
            graph_step_count: None,
            current_decision_summary: decision.map(summarize_provider_decision),
        }
    }

    pub(crate) fn build_planner_tool_selection_envelope(
        &self,
        user_message: &str,
        history: &[TurnHistoryMessage],
        available_skills: &[crate::agent::capability_bridge::SkillDescriptor],
        provider_tool_call: Option<&ToolCall>,
        selected_tool_call: Option<&ToolCall>,
    ) -> PlannerFactsEnvelope {
        PlannerFactsEnvelope {
            session_id: None,
            run_id: None,
            hook_point: PlannerHookPoint::ToolSelection,
            source_boundary: "runtime.plan_turn.tool_selection".to_string(),
            planner_source: "turn_planner.select_tool_call".to_string(),
            user_message_summary: Some(preview_text(user_message, 64)),
            history_turn_count: history.len(),
            available_skill_ids: available_skills
                .iter()
                .map(|skill| skill.skill_id.clone())
                .collect(),
            provider_decision_summary: provider_tool_call
                .map(|tool_call| format!("provider suggested `{}`", tool_call.name)),
            provider_tool_call_name: provider_tool_call.map(|tool_call| tool_call.name.clone()),
            graph_goal_summary: None,
            graph_step_count: None,
            current_decision_summary: selected_tool_call
                .map(|tool_call| format!("selected `{}`", tool_call.name)),
        }
    }

    pub(crate) fn build_planner_graph_decision_trace_record(
        &self,
        run: &GraphRun,
        decision: &GraphDecision,
    ) -> HookTraceRecord {
        build_observe_hook_trace_record(
            "planner.graph_decision.observe",
            TurnHookPoint::PlannerGraphDecision,
            1,
            format!(
                "planner graph decision produced `{}` for run `{}`",
                graph_decision_kind_label(&decision.kind),
                run.id
            ),
            Some(format!(
                "run_phase={:?} target_phase={:?} reason={:?}",
                run.phase, decision.target_phase, decision.reason
            )),
        )
    }

    pub(crate) fn build_planner_graph_decision_envelope(
        &self,
        run: &GraphRun,
        decision: &GraphDecision,
    ) -> PlannerFactsEnvelope {
        PlannerFactsEnvelope {
            session_id: run.session_id.clone(),
            run_id: Some(run.id.clone()),
            hook_point: PlannerHookPoint::GraphDecision,
            source_boundary: "runtime.decide_graph_after_turn_with_planner".to_string(),
            planner_source: "graph_planner.decide_after_turn".to_string(),
            user_message_summary: None,
            history_turn_count: run.steps.len(),
            available_skill_ids: Vec::new(),
            provider_decision_summary: None,
            provider_tool_call_name: None,
            graph_goal_summary: Some(preview_text(&run.goal, 96)),
            graph_step_count: Some(run.steps.len()),
            current_decision_summary: Some(decision.summary.clone()),
        }
    }

    pub fn record_planner_graph_decision_trace(
        &self,
        session_id: Option<&str>,
        turn_id: &str,
        run: &GraphRun,
        decision: &GraphDecision,
    ) -> Option<HookTraceRecord> {
        let record = self.build_planner_graph_decision_trace_record(run, decision);
        if self.append_turn_trace_hook_records(session_id, turn_id, vec![record.clone()]) {
            Some(record)
        } else {
            None
        }
    }

    pub(crate) fn build_capability_resolution_trace_record(
        &self,
        tool_call: &ToolCall,
        execution: &CapabilityToolExecutionResult,
    ) -> HookTraceRecord {
        let summary = match (
            execution.capability.as_ref(),
            execution.failure_kind.as_ref(),
        ) {
            (Some(capability), None) => format!(
                "capability mediation resolved `{}` to `{}`",
                tool_call.name, capability.capability_id
            ),
            (Some(capability), Some(failure)) => format!(
                "capability mediation resolved `{}` to `{}` but execution failed with `{}`",
                tool_call.name,
                capability.capability_id,
                failure.as_str()
            ),
            (None, Some(failure)) => format!(
                "capability mediation failed to resolve `{}`: {}",
                tool_call.name,
                failure.as_str()
            ),
            (None, None) => {
                format!(
                    "capability mediation observed `{}` without resolution details",
                    tool_call.name
                )
            }
        };
        build_observe_hook_trace_record(
            "capability.resolve.observe",
            TurnHookPoint::CapabilityResolve,
            1,
            summary,
            Some(format!("tool={}", tool_call.name)),
        )
    }

    pub(crate) fn build_skill_resolution_trace_record(
        &self,
        request: &SkillInvocationRequest,
        execution: &SkillToolExecutionResult,
    ) -> HookTraceRecord {
        let summary = match (execution.skill.as_ref(), execution.failure_layer.as_ref()) {
            (Some(skill), None) => format!(
                "skill mediation resolved `{}` with {} composed capability actions",
                skill.skill_id,
                execution.capability_executions.len()
            ),
            (Some(skill), Some(layer)) => format!(
                "skill mediation resolved `{}` but failed at `{}`",
                skill.skill_id,
                layer.as_str()
            ),
            (None, Some(layer)) => format!(
                "skill mediation failed to resolve `{}` at `{}`",
                request.skill_id,
                layer.as_str()
            ),
            (None, None) => {
                format!(
                    "skill mediation observed `{}` without resolution details",
                    request.skill_id
                )
            }
        };
        build_observe_hook_trace_record(
            "skill.tool_actions.observe",
            TurnHookPoint::SkillToolActionsResolve,
            1,
            summary,
            Some(format!("skill_id={}", request.skill_id)),
        )
    }

    pub(crate) fn build_capability_mediation_envelope(
        &self,
        tool_call: &ToolCall,
    ) -> CapabilityMediationEnvelope {
        let registry = self.capability_registry.read().unwrap_or_else(|e| e.into_inner());
        let candidate_ids =
            candidate_capability_ids_for_tool_name(&registry, &tool_call.name);
        let resolved_capability = candidate_ids
            .first()
            .and_then(|capability_id| registry.inspect_capability(capability_id));
        CapabilityMediationEnvelope {
            session_id: None,
            run_id: None,
            hook_point: CapabilityMediationHookPoint::CapabilityResolve,
            source_boundary: "runtime.execute_registered_tool_call".to_string(),
            mediation_source: "capability_registry.resolve_tool_call".to_string(),
            requested_capability_id: resolved_capability
                .as_ref()
                .map(|capability| capability.capability_id.clone()),
            requested_skill_id: None,
            capability_kind: resolved_capability
                .as_ref()
                .map(|capability| capability.kind.as_str().to_string()),
            candidate_ids,
            argument_summary: tool_call.arguments.to_string(),
            source_id: resolved_capability
                .as_ref()
                .map(|capability| capability.source_id.clone()),
            source_kind: resolved_capability
                .as_ref()
                .map(|capability| capability.source_kind.as_str().to_string()),
        }
    }

    pub(crate) fn build_skill_mediation_envelope(
        &self,
        tool_call: &ToolCall,
        skill: &crate::agent::capability_bridge::SkillDescriptor,
    ) -> CapabilityMediationEnvelope {
        let source = self
            .capability_registry
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .inspect_skill_source(&skill.source_id);
        CapabilityMediationEnvelope {
            session_id: None,
            run_id: None,
            hook_point: CapabilityMediationHookPoint::SkillToolActionsResolve,
            source_boundary: "runtime.execute_registered_tool_call".to_string(),
            mediation_source: "capability_registry.resolve_skill_tool_actions".to_string(),
            requested_capability_id: None,
            requested_skill_id: Some(skill.skill_id.clone()),
            capability_kind: None,
            candidate_ids: skill.composed_capability_refs.clone(),
            argument_summary: tool_call.arguments.to_string(),
            source_id: Some(skill.source_id.clone()),
            source_kind: source.map(|source| source.source_kind.as_str().to_string()),
        }
    }

    pub(crate) fn build_mcp_source_ingress_envelope(
        &self,
        snapshot: &McpSourceSnapshot,
    ) -> CapabilityMediationEnvelope {
        CapabilityMediationEnvelope {
            session_id: None,
            run_id: None,
            hook_point: CapabilityMediationHookPoint::McpSourceIngress,
            source_boundary: "control_plane.apply_mcp_source_snapshot".to_string(),
            mediation_source: "capability_registry.replace_mcp_source_snapshot".to_string(),
            requested_capability_id: None,
            requested_skill_id: None,
            capability_kind: None,
            candidate_ids: snapshot
                .capabilities
                .iter()
                .map(|capability| capability.capability_id.clone())
                .collect(),
            argument_summary: "{}".to_string(),
            source_id: Some(snapshot.source.source_id.clone()),
            source_kind: Some(snapshot.source.source_kind.as_str().to_string()),
        }
    }

    pub(crate) fn build_skill_source_ingress_envelope(
        &self,
        snapshot: &SkillSourceSnapshot,
    ) -> CapabilityMediationEnvelope {
        CapabilityMediationEnvelope {
            session_id: None,
            run_id: None,
            hook_point: CapabilityMediationHookPoint::SkillSourceIngress,
            source_boundary: "control_plane.apply_skill_source_snapshot".to_string(),
            mediation_source: "capability_registry.replace_skill_source_snapshot".to_string(),
            requested_capability_id: None,
            requested_skill_id: None,
            capability_kind: None,
            candidate_ids: snapshot
                .skills
                .iter()
                .map(|skill| skill.skill_id.clone())
                .collect(),
            argument_summary: "{}".to_string(),
            source_id: Some(snapshot.source.source_id.clone()),
            source_kind: Some(snapshot.source.source_kind.as_str().to_string()),
        }
    }

    pub(crate) fn resolve_turn_images(
        &self,
        input: &TurnInput,
        retrieved: &RetrievedContextState,
        provider: &ProviderManager,
    ) -> Result<Vec<TurnInputImage>, String> {
        let mut images = input.images.clone();

        if images.is_empty()
            && provider.supports_image_input()
            && should_recall_recent_images(retrieved)
        {
            let recall_limit = recalled_image_limit(&retrieved.turn_context.user_message);
            images = self
                .sessions
                .read()
                .unwrap_or_else(|e| {
                    tracing::warn!(target: "control_plane", error = %e, "[pony-agent] sessions rwlock poisoned");
                    e.into_inner()
                })
                .load_recent_images(input.session_id.as_deref(), recall_limit);
        }

        let images = if images.is_empty() {
            images
        } else {
            super::image_normalization::normalize_turn_images(images)
        };

        validate_turn_images(&images)?;
        Ok(images)
    }
}

/// 出线缆前的工具名终局归一化：把「描述符 id 或任意已知形态的名字」收敛到**模型可见名**。
///
/// 与 `pony_protocol::tool_contract::product_visible_tool_name` 的唯一差别是**先剥 `builtin:`
/// 前缀**。原因：该函数走 `canonical_tool_name`，而它的匹配表只登记产品名与 primitive 名
/// （`Ask` / `ask_user` / `ask.user`），**不剥前缀**，于是事故形态 `builtin:ask_user` 未命中、
/// 被当作外部/动态工具名原样透传，防线对历史脏名完全无效（t1d 冻死用例抓到的缺口）。
///
/// **只剥 `builtin:`**：它是本仓内建工具的命名空间前缀，剥掉后剩下的 `ask_user` /
/// `plan_control` 正是已登记的 primitive 名，映射结果确定。`mcp:` / `skill:` / `dynamic:` 属于
/// 外部工具，其产品名就是注册名本身；若也剥前缀，外部工具可能恰好撞上内建 primitive 名而被
/// 静默改写成内建产品名，故这些前缀一律原样透传。
///
/// 映射语义真源仍是 `canonical_tool_name`（经 `product_visible_tool_name` 复用），本函数只做
/// 前缀还原，不新增第二份名字表。
fn ask_injection_wire_tool_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let primitive_or_product = trimmed.strip_prefix("builtin:").unwrap_or(trimmed);
    pony_protocol::tool_contract::product_visible_tool_name(primitive_or_product)
}

/// Phase-4 P0 (design.md Decision 5): seed a consumed Ask resume injection into the provider
/// request as a completed assistant tool-call + terminal tool-result pair, inserted immediately
/// before the current user message. The model sees the host's answer keyed to the original
/// tool-call id and continues, instead of a fresh user turn.
fn inject_ask_resume_into_planning_request(
    provider: &ProviderManager,
    injection: &GraphAskResumeInjection,
    request: &mut ProviderRequest,
) -> (Value, Value) {
    // **出线缆前的最后一跳归一化（防线，不是唯一防线）**：注入对象的源头已在
    // `build_session_injection` 落模型可见名，但已落盘的注入（跨版本升级、崩溃恢复、
    // `sweep_unlanded_answer_landings` 重建）可能带着历史脏名（例如描述符 id
    // `builtin:ask_user`）。这对合成消息会原样成为线缆上的 `function.name`，而
    // `openai_safe_tool_name` 只做字符合法化、不做语义映射，脏名会被上游以
    // `INVALID_TOOL_CALL` 拒绝整轮请求。因此在这里用单点真源收敛一次（含 `builtin:` 前缀
    // 剥离，见 `ask_injection_wire_tool_name`）；外部/动态工具名原样透传。
    let tool_name = ask_injection_wire_tool_name(&injection.tool_name);
    let tool_call = ToolCall {
        call_id: Some(injection.call_id.clone()),
        name: tool_name.clone(),
        arguments: injection
            .assistant_transcript
            .get("assistantMessage")
            .cloned()
            .unwrap_or_else(|| json!({})),
        plan: None,
    };
    let tool_result = ToolResult {
        tool_name,
        status: "ok".to_string(),
        output: injection.terminal_result.to_string(),
        duration_ms: 0,
    };
    let protocol = provider.protocol();
    let assistant_message =
        provider_native_assistant_tool_call_message_for_protocol(protocol, None, None, &tool_call);
    let tool_result_message =
        provider_native_tool_result_message_for_protocol(protocol, &tool_call, &tool_result);

    // 若原请求 native_messages 为空（非 native_tool_flow 或首轮恢复），先从 request.input
    // 物化完整上下文（system + history + User_N + reminder），再插入 Ask 问答对，
    // 防止 provider/mod.rs 因 native_messages 非空而丢弃整个 request.input。
        if request.native_messages.is_empty() && !request.input.is_empty() {
            request.native_messages =
                crate::agent::turn_prompt_content::native_messages_from_provider_input(
                    &request.input,
                );
        }

    let insert_at = request
        .native_messages
        .iter()
        .rposition(|message| {
            is_native_user_message(message) && !is_native_system_reminder_message(message)
        })
        .unwrap_or(request.native_messages.len());
    request
        .native_messages
        .insert(insert_at, assistant_message.clone());
    request
        .native_messages
        .insert(insert_at + 1, tool_result_message.clone());
    (assistant_message, tool_result_message)
}

fn is_native_user_message(message: &Value) -> bool {
    message.get("role").and_then(Value::as_str) == Some("user")
}

fn is_native_system_reminder_message(message: &Value) -> bool {
    message
        .get("content")
        .and_then(Value::as_str)
        .is_some_and(crate::agent::turn_prompt_content::is_system_reminder_message)
}
