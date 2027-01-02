// turn_prep: 轮次准备（prepare_turn / plan_turn）与 planner / capability / skill 各类 envelope 与 trace 记录构建。
// 由 runtime/mod.rs 的 AgentRuntime 巨型 impl 拆分而来，行为与结构保持一致。
use super::{json, ProviderManager, ProviderEventMeta, TurnInput, ProviderRequest, Value, TurnEventSink, AgentRuntime, ToolDefinition, ToolCall, ToolResult, BuildContextObservation, provider_event_meta, build_context_observation, GraphAskResumeInjection, PreparedTurn, normalize_user_message, Arc, ProviderMessage, runtime_log, emit_stream_event_with_step, compaction_ops, RetrievedContextState, PlannedTurn, PlannerHookPoint, provider_decision_with_mode, ProviderCallRetryMeta, normalize_tool_directive, provider_failure_message, ProviderDecision, HookTraceRecord, build_observe_hook_trace_record, TurnHookPoint, preview_text, TurnHistoryMessage, PlannerFactsEnvelope, summarize_provider_decision, GraphRun, GraphDecision, graph_decision_kind_label, CapabilityToolExecutionResult, SkillInvocationRequest, SkillToolExecutionResult, CapabilityMediationEnvelope, candidate_capability_ids_for_tool_name, CapabilityMediationHookPoint, McpSourceSnapshot, SkillSourceSnapshot, TurnInputImage, should_recall_recent_images, recalled_image_limit, validate_turn_images, provider_native_assistant_tool_call_message_for_protocol, provider_native_tool_result_message_for_protocol};
use crate::agent::capability_bridge::SkillDescriptor;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnPrepMode {
    Initial,
    PostCompactionRebuild,
}

/// hop 边界可换绑的 provider 槽位（W-B 契约 §2.2）。
///
/// 不改 `handle_stream_tool_turn` 的 `provider` 参数签名（会传染全部调用方与 11 处使用点），
/// 改用「槽位 + 按段取用」：`None` ⇒ 从未换绑，逐字沿用基线句柄。
pub(crate) struct HopRebindSlot<'a> {
    baseline: &'a ProviderManager,
    baseline_meta: &'a ProviderEventMeta,
    rebound: Option<ProviderManager>,
    rebound_meta: Option<ProviderEventMeta>,
    book: HopRebindBook,
}

/// hop 边界换绑的记账（P1 审查：`applied` 与 `skipped` 语义不同，**必须分开**）。
///
/// - `applied`：**真正换绑成功**、本跳会用它发请求的选择 ⇒ 响应到手后退休为 `last_used`；
/// - `skipped`：解析过但结论是「本轮不切」（解析回当前身份 / 目标不可用 / 跨族重建失败），
///   只用于防每跳重复解析，**绝不**进入退休路径；
/// - `turn_start_selection`：本轮起点（`prepare_turn` 解析 provider 那一刻）读到的会话级
///   选择快照，用来区分「起点前已存在的 pending」与「本轮中途写进来的新选择」。
#[derive(Default)]
pub(crate) struct HopRebindBook {
    pub(crate) applied: Option<crate::agent::model_selection::ModelSelection>,
    pub(crate) skipped: Option<crate::agent::model_selection::ModelSelection>,
    pub(crate) turn_start_selection: Option<crate::agent::model_selection::ModelSelection>,
    /// 本跳是否已因**窗口收缩**按新预算裁剪过请求面（W-C × #302 压缩的交点）。
    ///
    /// 为什么需要这个标记：换绑成功且新模型窗口更小时，`rebind_provider_at_hop_boundary`
    /// 已经把这一跳要发出去的 `request.input` 与 native 转录裁进新预算（面 1 + 面 2），
    /// 请求本身是安全的。但 #302 的 hop 边界压缩（`prepare_hop_boundary_compaction`）
    /// 在换绑**之后**运行，它读的是**会话快照全量历史**（`snapshot.history` /
    /// `provider_native_transcript`），完全看不到上面那份裁剪结果，于是会拿超限历史去
    /// 请求压缩——而压缩请求本身仍受新模型小窗口约束，直接被 400 拒掉（实测
    /// `context_length_exceeded: 42196 > 32768`）。
    ///
    /// 语义边界：只抑制「同一跳、窗口刚收缩过」的压缩。换绑没发生或窗口没缩时该字段为
    /// `false`，压缩行为逐字不变（#302 的既有语义完全保留）。
    pub(crate) shrunk_this_hop: bool,
}

/// 显式 `TurnInput` 身份是否给「本轮中途改写的会话级选择」让位（审查 P1）。
///
/// 背景：生产路径（TUI 的 `build_turn_input`、桌面 `orchestration.ts`）回传的是**界面当前
/// 选择**，因此 `input.provider_id/model_id` 在生产里恒为 `Some(..)`。若按字面实现
/// 「显式即整轮否决」，用户在一个 turn 中途切换的模型对在飞的 turn 永远不生效——正是
/// 本波要修的用户痛点，也是 ADR 主场景。
///
/// 判据只用两个结构事实：
/// - 无显式身份 ⇒ 让位（会话级选择本来就该参与解析）；
/// - 有显式身份 ⇒ 只有当会话级选择**相对本轮起点被改写过**（`turn_start_selection`
///   与当前 `selection` 不等）才让位。起点前就存在的 `pending` 仍由显式身份压住，
///   契约 §1 / B2「显式优先不变」因此逐字保持（C3 用例锁的就是这条）。
fn explicit_allows_mid_turn_rebind(
    input: &TurnInput,
    selection: &crate::agent::model_selection::ModelSelection,
    turn_start_selection: Option<&crate::agent::model_selection::ModelSelection>,
) -> bool {
    if input.provider_id.is_none() && input.model_id.is_none() {
        return true;
    }
    turn_start_selection != Some(selection)
}

/// 精准提取本轮运行时生成的尾部 `<system-reminder>`（最多 1 条），避免用户正文恰巧以
/// `<system-reminder>` 开头时被误吞；并覆盖 Turn 1 `FullReplay` 切入 native 工具流的首轮。
fn extract_initial_runtime_reminder_tail(
    planning_request: &ProviderRequest,
    provider: &ProviderManager,
    user_message: &str,
) -> Vec<Value> {
    let is_wrapped_reminder = |text: &str| {
        let trimmed = text.trim();
        crate::agent::turn_prompt_content::is_system_reminder_message(trimmed)
            && trimmed.ends_with(crate::agent::turn_prompt_content::SYSTEM_REMINDER_CLOSE)
            && text != user_message
    };
    if let Some(last) = planning_request.native_messages.last() {
        if last.get("role").and_then(Value::as_str) == Some("user")
            && last
                .get("content")
                .and_then(Value::as_str)
                .is_some_and(is_wrapped_reminder)
        {
            return vec![last.clone()];
        }
        return Vec::new();
    }
    if provider.persists_native_tool_transcript() {
        if let Some(last) = planning_request.input.last() {
            if matches!(last.role, crate::agent::provider::ProviderRole::Developer)
                && is_wrapped_reminder(&last.content)
            {
                return vec![json!({ "role": "user", "content": last.content })];
            }
        }
    }
    Vec::new()
}

/// hop 边界换绑的入参打包（参数太多，逐个传会淹没调用点）。
pub(crate) struct HopBoundaryCtx<'a, S: TurnEventSink> {
    pub runtime: &'a AgentRuntime,
    pub sink: &'a S,
    pub turn_id: &'a str,
    pub input: &'a TurnInput,
    pub tools: &'a [ToolDefinition],
    pub completed_hops: usize,
    pub planning_request: &'a mut ProviderRequest,
    pub accumulated_messages: &'a mut Vec<Value>,
    pub prior_batches: &'a [(Option<Value>, Vec<ToolCall>, Vec<ToolResult>)],
    pub context_observation: &'a mut BuildContextObservation,
    pub active_provider_meta: &'a mut ProviderEventMeta,
}

impl<'a> HopRebindSlot<'a> {
    pub(crate) fn new(
        baseline: &'a ProviderManager,
        baseline_meta: &'a ProviderEventMeta,
        turn_start_selection: Option<crate::agent::model_selection::ModelSelection>,
    ) -> Self {
        Self {
            baseline,
            baseline_meta,
            rebound: None,
            rebound_meta: None,
            book: HopRebindBook {
                applied: None,
                skipped: None,
                turn_start_selection,
                shrunk_this_hop: false,
            },
        }
    }

    /// 工具段取用的句柄（换绑前 = 基线）。
    pub(crate) fn provider(&self) -> &ProviderManager {
        self.rebound.as_ref().unwrap_or(self.baseline)
    }

    /// followup 段取用的 meta（换绑后 = 新 provider 的 meta）。
    pub(crate) fn meta(&self) -> &ProviderEventMeta {
        self.rebound_meta.as_ref().unwrap_or(self.baseline_meta)
    }

    /// 在 hop 边界应用会话级「已选未用」；成功时刷新观测并发出切换 notice。
    pub(crate) fn rebind_if_needed<S: TurnEventSink>(&mut self, ctx: HopBoundaryCtx<'_, S>) {
        let HopBoundaryCtx {
            runtime,
            sink,
            turn_id,
            input,
            tools,
            completed_hops,
            planning_request,
            accumulated_messages,
            prior_batches,
            context_observation,
            active_provider_meta,
        } = ctx;
        let Self {
            baseline,
            rebound,
            book,
            ..
        } = self;
        let current: &ProviderManager = rebound.as_ref().unwrap_or(*baseline);
        let Some(rebounded) = runtime.rebind_provider_at_hop_boundary(
            input,
            current,
            book,
            planning_request,
            accumulated_messages,
            prior_batches,
        ) else {
            return;
        };
        let meta = provider_event_meta(&rebounded);
        *context_observation = build_context_observation(planning_request, tools);
        *active_provider_meta = meta.clone();
        AgentRuntime::emit_model_selection_applied(
            sink,
            turn_id,
            &rebounded,
            &meta,
            context_observation,
            input.session_id.clone(),
            completed_hops,
        );
        self.rebound_meta = Some(meta);
        self.rebound = Some(rebounded);
    }

    /// 本跳换绑侧的裁剪状态（供 hop 边界压缩门控直接消费，调用点不必自己转换）。
    pub(crate) fn rebind_trim(&self) -> super::overflow_rescue::RebindTrim {
        if self.book.shrunk_this_hop {
            super::overflow_rescue::RebindTrim::AlreadyTrimmed
        } else {
            super::overflow_rescue::RebindTrim::Untrimmed
        }
    }

    /// 请求已真实发出并拿到响应后退休（B3）；失败轮不会走到这里。
    ///
    /// 只退休 `applied`（真换绑成功那一份）。`skipped` 是「解析过但没换」的记账，
    /// 它对应的选择从未被任何请求消费，退休它等于伪造 `last_used`（P1 审查项）。
    ///
    /// 只读不 take：`retire_session_model_selection` 自带「registry.current 与本次用掉的
    /// 选择等值」判定，重复调用幂等；而 `&mut` 会与循环里仍在用的 `provider()` 借用冲突。
    pub(crate) fn retire_applied(&self, runtime: &AgentRuntime, input: &TurnInput) {
        if let Some(selection) = self.book.applied.as_ref() {
            runtime.retire_session_model_selection(input, selection);
        }
    }
}


impl AgentRuntime {
    #[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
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

        // 起点快照：必须在 `resolve_provider` **之前**取——本轮中途用户改写 pending 后，
        // 重跑 `prepare_turn`（溢出自救）会得到新快照，那正是新的起点。
        let turn_start_selection = self
            .model_selection
            .as_ref()
            .zip(input.session_id.as_deref())
            .and_then(|(registry, session_id)| registry.current(session_id));
        // 溢出自救重跑时 main 固定了 provider（`pinned_provider`）；两者正交：
        // 快照只用于 hop 边界判「是否发生了中途改写」，pinned 决定本轮首跳用谁。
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
        let (capability_snapshot, planner_skills) =
            self.resolve_capability_snapshot_and_skills(&provider, harness_mode);
        let tools = capability_snapshot.model_tools.clone();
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
        retrieved.turn_context.execution_boundary_summary =
            self.tool_executor.execution_boundary_summary();
        if harness_mode.is_minimal() {
            retrieved.turn_context.meter_line =
                Some(crate::agent::minimal_mode::build_minimal_meter_line(&provider, &session));
        } else if mode == TurnPrepMode::Initial {
            // P3：每轮 pre-step 边界（附件校验通过、组装请求前）提交待生效的 Plan 模式切换意图。
            let _ = crate::agent::plan_mode::commit_pending(&session.conversation_id);
        }
        let mut planning_request = self.context_builder.build_request_with_capability_snapshot(
            self.graph.name(),
            &provider,
            &retrieved,
            &planner_skills,
            Some(&capability_snapshot),
        );
        let mut post_user_native_tail =
            extract_initial_runtime_reminder_tail(&planning_request, &provider, &user_message);
        // B144：工具面含跨 turn 可变来源时记账（幂等；只观测，不改请求内容）。
        planning_request
            .observation
            .note_dynamic_tool_surface(capability_snapshot.tool_surface_is_dynamic);
        let build_context_observation = build_context_observation(&planning_request, &tools);
        let display_message = input
            .display_message
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty()).map_or_else(|| user_message.clone(), str::to_string);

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
        let skill_load_active = capability_snapshot.active_primitives.contains("skill_load");
        if ask_resume_native_pair.is_none() && !harness_mode.is_minimal() && skill_load_active {
            let session_id = input.session_id.as_deref().unwrap_or_default();
            let workspace_root =
                crate::agent::context::resolve_session_instruction_root(&retrieved);
            let budget_tokens = crate::agent::context::input_budget_tokens(&provider)
                .unwrap_or(crate::agent::compression::FALLBACK_INPUT_BUDGET_TOKENS);
            let gesture = crate::agent::skill_invocation::build_turn_injection_with_policy(
                session_id,
                &user_message,
                &workspace_root,
                budget_tokens,
                self.execution_policy
                    .as_ref()
                    .is_none_or(|p| p.allow_global_skill_symlink_escape),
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
                if provider.persists_native_tool_transcript() {
                    post_user_native_tail.push(json!({
                        "role": "user",
                        "content": assembly.text,
                    }));
                }
            }
            skill_miss = gesture.miss;
        }

        self.apply_unified_before_model_call_hooks(input, &mut planning_request)?;

        Ok(PreparedTurn {
            user_message,
            display_message,
            retrieved,
            provider,
            tools,
            capability_snapshot,
            planner_skills,
            planning_request,
            build_context_observation,
            ask_resume_native_pair,
            skill_miss,
            harness_mode,
            turn_start_selection,
            surface_replace_generation: session.replace_generation,
            post_user_native_tail,
        })
    }

    /// 触发统一 Hook `BeforeModelCall` 调度并应用 append-only `AppendMessage` 补丁。
    fn apply_unified_before_model_call_hooks(
        &self,
        input: &TurnInput,
        planning_request: &mut ProviderRequest,
    ) -> Result<(), String> {
        if !self.unified_hooks.is_empty() {
            let hook_ctx = crate::agent::unified_hooks::HookContext {
                session_id: input.session_id.clone().unwrap_or_default(),
                turn_id: String::new(),
                ..crate::agent::unified_hooks::HookContext::default()
            };
            let hook_event = crate::agent::unified_hooks::HookEvent::new(
                crate::agent::unified_hooks::HookPoint::BeforeModelCall,
                hook_ctx,
                json!({
                    "model": planning_request.model,
                    "messageCount": planning_request.input.len(),
                }),
            );
            let dispatcher = Arc::clone(&self.unified_hooks);
            let dispatch_result = match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    if matches!(
                        handle.runtime_flavor(),
                        tokio::runtime::RuntimeFlavor::MultiThread
                    ) {
                        tokio::task::block_in_place(|| handle.block_on(dispatcher.dispatch(&hook_event)))
                    } else {
                        std::thread::spawn(move || {
                            tokio::runtime::Builder::new_current_thread()
                                .enable_all()
                                .build()
                                .map_err(|err| {
                                    crate::agent::unified_hooks::HookError::non_retryable(
                                        "hook_runtime_init_failed",
                                        err.to_string(),
                                    )
                                })
                                .and_then(|rt| rt.block_on(dispatcher.dispatch(&hook_event)))
                        })
                        .join()
                        .unwrap_or_else(|_| {
                            Err(crate::agent::unified_hooks::HookError::non_retryable(
                                "hook_dispatch_panicked",
                                "unified hook dispatch thread panicked",
                            ))
                        })
                    }
                }
                Err(_) => tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|err| {
                        crate::agent::unified_hooks::HookError::non_retryable(
                            "hook_runtime_init_failed",
                            err.to_string(),
                        )
                    })
                    .and_then(|rt| rt.block_on(dispatcher.dispatch(&hook_event))),
            };
            match dispatch_result.map_err(|err| format!("hook_error:{}:{}", err.code, err.message))? {
                crate::agent::hook_executors::HookDispatchOutcome::Allowed { patches, .. } => {
                    for patch in patches {
                        if let crate::agent::unified_hooks::HookPatch::AppendMessage {
                            role,
                            content,
                            ..
                        } = patch
                        {
                            let provider_role = match role {
                                crate::agent::unified_hooks::HookMessageRole::System
                                | crate::agent::unified_hooks::HookMessageRole::Developer
                                | crate::agent::unified_hooks::HookMessageRole::Tool => {
                                    crate::agent::provider::ProviderRole::Developer
                                }
                                crate::agent::unified_hooks::HookMessageRole::User
                                | crate::agent::unified_hooks::HookMessageRole::Assistant => {
                                    crate::agent::provider::ProviderRole::User
                                }
                            };
                            planning_request.input.push(ProviderMessage {
                                role: provider_role,
                                content,
                            });
                        }
                    }
                }
                crate::agent::hook_executors::HookDispatchOutcome::Denied { reason, .. } => {
                    return Err(format!("hook_denied: {reason}"));
                }
                crate::agent::hook_executors::HookDispatchOutcome::Terminated { reason, .. } => {
                    return Err(format!("hook_terminated: {reason}"));
                }
                crate::agent::hook_executors::HookDispatchOutcome::Suspended {
                    request_id,
                    prompt,
                    ..
                } => {
                    return Err(format!("hook_suspended:{request_id}:{prompt}"));
                }
            }
        }

        Ok(())
    }

    // ── W-B（L2）：hop 边界重解析 ─────────────────────────────────────────────

    /// hop 边界重解析：把会话级「已选未用」在本 hop 的请求上真正生效（契约矩阵 §2）。
    ///
    /// 为什么在 hop 循环里而不是 `prepare_turn`：那里一圈只跑一次，而用户完全可以在一个 turn
    /// **中途**换模型；契约要的是「下一跳生效」（对标 dsh 的 applies at the next step）。
    ///
    /// 返回值：`Some(新 provider)` ⇒ 调用方换用并把观测/请求头一起刷新；`None` ⇒ 一切照旧。
    /// 「照旧」覆盖四种无事发生：未接线 / 无会话标识 / 无选择 / 选到的就是当前身份。
    ///
    /// 事务性：请求头与转录先在副本上算完再一次性提交——任何失败都不留
    /// 「provider 换了、`request.model` 还是旧的」这种半状态（那正是本波要修的洞）。
    /// 失败**不** panic（契约 B5 / BA1）：只留痕并保留旧 provider。
    pub(crate) fn rebind_provider_at_hop_boundary(
        &self,
        input: &TurnInput,
        current: &ProviderManager,
        book: &mut HopRebindBook,
        planning_request: &mut ProviderRequest,
        accumulated_messages: &mut Vec<Value>,
        prior_batches: &[(Option<Value>, Vec<ToolCall>, Vec<ToolResult>)],
    ) -> Option<ProviderManager> {
        // 未接线（`None`）/ 无会话标识 / 无选择 ⇒ 整段跳过（零行为变更）。
        let registry = self.model_selection.as_ref()?;
        let session_id = input.session_id.as_deref()?;
        let selection = registry.current(session_id)?;
        // ① 显式身份是否让位（契约 §1 / B2 与审查 P1 的交点）：判据见
        //    `explicit_allows_mid_turn_rebind` —— 起点前已存在的 pending 仍由显式压住，
        //    本轮中途被改写的新选择则必须能在下一跳生效。
        if !explicit_allows_mid_turn_rebind(input, &selection, book.turn_start_selection.as_ref()) {
            return None;
        }
        // ② 防重复解析（BA3）：同一选择解析过一次就够，无论上次是成功还是跳过。
        if book.applied.as_ref() == Some(&selection) || book.skipped.as_ref() == Some(&selection) {
            return None;
        }
        let candidate = self.resolve_provider_for_session(
            Some(session_id),
            Some(selection.provider_id.as_str()),
            Some(selection.model_id.as_str()),
            selection.reasoning_effort,
        );
        // ③ 解析回同一身份（注册表别名 / 未知 id 被 `resolve_selection` 静默回落）⇒
        //    没有可切换的事实。必须记账，否则每跳都会重复解析（BA3）；同时留痕，
        //    让「选了却没换」在日志里可判，而不是玄学。
        if candidate.name() == current.name()
            && candidate.model() == current.model()
            && candidate.protocol_label() == current.protocol_label()
        {
            book.skipped = Some(selection.clone());
            runtime_log(format!(
                "turn:model-selection-rebind-skip reason=resolves-to-current provider={} model={} requested_provider={} requested_model={}",
                current.name(),
                current.model(),
                selection.provider_id,
                selection.model_id
            ));
            return None;
        }
        // ③b 解析结果**可用性**校验（契约 B5 / BA1：fail-soft，不得 panic 也不得照用）。
        //
        // `resolve_selection` 对未知身份是**静默回落**（找不到 provider 会退到注册表选中项 /
        // 第一个 provider），所以「解析出来了」不等于「可用」。若把无凭证 / 无 endpoint 的
        // selection 直接采用，这一跳的请求根本发不出去，turn 会被拖成 failed——比「没换成」
        // 更难排查。判定只用**结构性事实**（有没有 key、有没有地址），不猜业务意图。
        let candidate_selection = candidate.selection();
        if candidate_selection.api_key.is_none() || candidate_selection.base_url.trim().is_empty()
        {
            book.skipped = Some(selection);
            runtime_log(format!(
                "turn:model-selection-rebind-unusable provider={} model={} has_api_key={} has_base_url={} action=keep-current",
                candidate.name(),
                candidate.model(),
                candidate_selection.api_key.is_some(),
                !candidate_selection.base_url.trim().is_empty()
            ));
            return None;
        }
        // ④ 转录重建判定（契约 §2.4）：协议族 / native tool flow / 模型任一变化，
        //    本 turn 已累积的转录就不再处于同一可复用口径。
        let family_changed =
            candidate.protocol().is_openai_family() != current.protocol().is_openai_family();
        let transcript_sensitive = family_changed
            || candidate.requires_provider_native_tool_flow()
                != current.requires_provider_native_tool_flow()
            || candidate.model() != current.model();
        let mut next_request = planning_request.clone();
        // ⑤c-1 面 1（审查 P1 retrim-overwritten-by-transcript-rebuild）：
        //      窗口收缩**先**裁 `request.input`，且必须早于下面的转录重建 —— 重建以
        //      `request.input` 为基线物化，先重建后裁剪等于让裁剪结果被重建结果覆盖。
        let shrunk_window_budget = Self::shrunk_window_budget(current, &candidate);
        let input_messages_truncated = match shrunk_window_budget {
            Some(new_budget) => Self::trim_request_input_for_window(&mut next_request, new_budget),
            None => 0,
        };
        if family_changed {
            // 跨族：旧 native transcript 的块形状（Anthropic 的 `tool_use` 块 / OpenAI 的
            // `tool_calls`）在新族里直接非法 ⇒ 必须先降到族无关的 role/content 物化，
            // **再**重建。顺序不能反：重建以 `native_messages` 为基线，先重建后替换等于
            // 把旧族块原样搬进新族请求（复用 Ask 续轮同一函数，不新增实现）。
            next_request.native_messages =
                crate::agent::turn_prompt_content::native_messages_from_provider_input(
                    &next_request.input,
                );
        }
        let mut next_accumulated: Option<Vec<Value>> = None;
        if transcript_sensitive {
            match candidate.rebuild_followup_messages_for_batches(&next_request, prior_batches) {
                Ok(rebuilt) => next_accumulated = Some(rebuilt),
                Err(error) if family_changed => {
                    // fail-soft：跨族且重建失败 ⇒ **不切换**。带着旧族转录发新族请求必然
                    // 400（或更糟：静默丢工具往返），比「这次没生效」更难排查。
                    book.skipped = Some(selection);
                    runtime_log(format!(
                        "turn:model-selection-rebind-failed provider={}->{} model={}->{} error={error} action=keep-current",
                        current.name(),
                        candidate.name(),
                        current.model(),
                        candidate.model()
                    ));
                    return None;
                }
                Err(error) => {
                    // 同族重建失败：转录形状仍兼容，保留原累积消息继续切换。
                    runtime_log(format!(
                        "turn:model-selection-rebind-transcript-kept error={error} reason=same-protocol-family"
                    ));
                }
            }
        }
        // ⑤ 请求头三字段必须跟 provider 走：全仓请求体只读 `request.model`，
        //    换了 provider 不改它 ⇒ 端点换了、模型没换（本波要修的就是这个洞）。
        next_request.model = candidate.model().to_string();
        next_request.temperature = candidate.temperature();
        next_request.max_output_tokens = candidate.max_output_tokens();
        // ⑤b W-C 任务 3（L3）：思考强度降级。强度**不在** `ProviderRequest` 上（它是
        //    provider 自身 config 的一部分：`selection().reasoning_effort`），所以这里不改请求头，
        //    而是判定「换过去之后强度是否还成立」并登记事实。
        //    为什么要登记而不是静默：`resolve_provider_for_session` 对不支持 reasoning 的
        //    provider 会把强度置 None（既有行为），用户看不到这条降级；而本轮前缀在
        //    强度维度上已不可复现，必须让缓存归因知道「这次换了模型且强度变了」。
        let old_effort = current.selection().reasoning_effort;
        let new_effort = candidate.selection().reasoning_effort;
        if old_effort.is_some() && !candidate.selection().capabilities.supports_reasoning {
            runtime_log(format!(
                "turn:model-selection-reasoning-downgraded provider={} model={} from={old_effort:?} to={new_effort:?} reason=new-model-lacks-reasoning reason_code={:?}",
                candidate.name(),
                candidate.model(),
                pony_protocol::provider_types::PrefixMutationReason::ModelSelectionChanged
            ));
        } else if old_effort != new_effort {
            runtime_log(format!(
                "turn:model-selection-reasoning-changed provider={} model={} from={old_effort:?} to={new_effort:?} reason_code={:?}",
                candidate.name(),
                candidate.model(),
                pony_protocol::provider_types::PrefixMutationReason::ModelSelectionChanged
            ));
        }
        // ⑤d 登记「本轮前缀在模型维度不可复现」（契约 §3.1）。换模型 ⇒ 上游换了缓存命名
        //    空间，旧前缀在新模型上不可命中；强度若同时降级，连历史正文的解析口径都可能变。
        //    写进请求的 `observation.prefix_mutation_reasons`，让缓存归因与 trace 都能看见，
        //    而不是只留一条日志（日志是给人看的，归因字段才是给机器用的）。
        if !next_request
            .observation
            .prefix_mutation_reasons
            .contains(&pony_protocol::provider_types::PrefixMutationReason::ModelSelectionChanged)
        {
            next_request
                .observation
                .prefix_mutation_reasons
                .push(pony_protocol::provider_types::PrefixMutationReason::ModelSelectionChanged);
        }
        let transcript_rebuilt = next_accumulated.is_some();
        *planning_request = next_request;
        if let Some(rebuilt) = next_accumulated {
            *accumulated_messages = rebuilt;
        }
        // ⑤c-2 面 2：把**最终要发出去的** native 转录裁进新预算。位置必须在
        //      `*accumulated_messages = rebuilt` **之后** —— 重建结果才是这一跳的 wire
        //      载体（`openai_messages_with_tool_result` 在 accumulated 非空时直接采用它），
        //      先裁后重建会让裁剪结果被覆盖（审查 P1）。
        if let Some(new_budget) = shrunk_window_budget {
            // 登记「本跳已按新窗口裁剪」：hop 边界压缩据此跳过（否则它读会话全量历史，
            // 拿超限内容去请求压缩会被新模型小窗口 400）。见 `shrunk_this_hop` 文档。
            book.shrunk_this_hop = true;
            let (native_tokens_before, native_tokens_after, pruned) =
                Self::prune_accumulated_for_window(accumulated_messages, new_budget);
            runtime_log(format!(
                "turn:model-selection-window-shrunk provider={} model={} new_budget={new_budget} input_messages_truncated={input_messages_truncated} native_tokens_before={native_tokens_before} native_tokens_after={native_tokens_after} pruned_results={pruned} action=re-trim",
                candidate.name(),
                candidate.model()
            ));
        }
        book.applied = Some(selection);
        runtime_log(format!(
            "turn:model-selection-rebind provider={}->{} model={}->{} protocol={}->{} family_changed={} transcript_rebuilt={}",
            current.name(),
            candidate.name(),
            current.model(),
            candidate.model(),
            current.protocol_label(),
            candidate.protocol_label(),
            family_changed,
            transcript_rebuilt
        ));
        Some(candidate)
    }

    /// W-C 任务 2（L3）：换绑成功后发一条「已生效」notice（`turn:model_selection_applied`）。
    ///
    /// 复用既有 `emit_stream_event_with_step` 与既有 `kind` 约定：不新增协议类型、
    /// 不改 `TurnEventSink` trait。文案回答「什么时候起用新模型」，让 UI 把「已选」（用户点了）
    /// 与「已生效」（本跳起真的在用）区分开。失败/未换绑路径不经过这里 ⇒ 零行为变更路径静默。
    pub(crate) fn emit_model_selection_applied<S: TurnEventSink>(
        sink: &S,
        turn_id: &str,
        rebound: &ProviderManager,
        rebound_meta: &ProviderEventMeta,
        context_observation: &BuildContextObservation,
        session_id: Option<String>,
        completed_hops: usize,
    ) {
        emit_stream_event_with_step(
            sink,
            "turn:model_selection_applied",
            turn_id.to_string(),
            "model_selection_applied",
            Some("calling_model"),
            Some(format!(
                "下一条消息起使用 {}/{}",
                rebound.name(),
                rebound.model()
            )),
            None,
            Some(rebound_meta),
            None,
            None,
            None,
            Some(context_observation.clone()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            session_id,
            u32::try_from(completed_hops).ok(),
            None,
        );
    }

    /// W-C 任务 1（L3）：窗口收缩判据——新模型输入预算严格更小时返回新预算。
    ///
    /// 判据按「输入预算」而非裸窗口（Lead 裁决 2）：`input_budget_tokens` 已扣掉输出预留
    /// 与安全边距，按裸窗口判会让「估算刚好卡在窗口线上」的请求仍被上游拒。
    fn shrunk_window_budget(
        current: &ProviderManager,
        candidate: &ProviderManager,
    ) -> Option<usize> {
        let old_budget = crate::agent::context::input_budget_tokens(current)?;
        let new_budget = crate::agent::context::input_budget_tokens(candidate)?;
        (new_budget < old_budget).then_some(new_budget)
    }

    /// 面 1：把 `request.input`（role/content 物化历史）裁进新预算。
    ///
    /// 保留位 = **稳定系统前缀 + 最后一条（本轮用户消息）**，与 `build_layered_turn_context`
    /// 自己的裁剪口径同源（那里 `reserved_messages = content.normalized_prefix(..)`）。
    /// 只保最后一条会让「丢最旧」把 system/指令层一起丢掉——模型失去全部行为约束，
    /// 比 400 更难排查。其余历史复用既有真值源 `truncate_history_messages`，不新造算法。
    fn trim_request_input_for_window(request: &mut ProviderRequest, new_budget: usize) -> usize {
        use crate::agent::provider::ProviderRole;
        let prefix_len = request
            .input
            .iter()
            .take_while(|message| {
                matches!(message.role, ProviderRole::System | ProviderRole::Developer)
            })
            .count()
            .min(request.input.len().saturating_sub(1));
        let mut reserved: Vec<_> = request.input.iter().take(prefix_len).cloned().collect();
        reserved.extend(request.input.last().cloned());
        let history: Vec<_> = request
            .input
            .iter()
            .skip(prefix_len)
            .take(request.input.len().saturating_sub(prefix_len + 1))
            .cloned()
            .collect();
        let (mut kept, truncated) =
            crate::agent::context::truncate_history_messages(history, &reserved, Some(new_budget));
        let mut next = reserved;
        // 顺序：前缀 → 保留的中间段 → 当前用户消息（`reserved` 末位是它，已移出）。
        let current_user = next.pop();
        next.append(&mut kept);
        next.extend(current_user);
        request.input = next;
        truncated
    }

    /// 面 2：把**最终要发出去的** native 转录（`accumulated_messages`）裁进新预算。
    ///
    /// 工具往返配对由 pruner 保证（保留尾部 2 条保护窗口），不新造裁剪算法。
    fn prune_accumulated_for_window(
        accumulated_messages: &mut [Value],
        new_budget: usize,
    ) -> (usize, usize, usize) {
        let before_tokens =
            crate::agent::compression::estimate_native_transcript_tokens(accumulated_messages);
        let pruned = if before_tokens > new_budget {
            crate::agent::tool_pruner::prune_older_tool_results_in_place(
                accumulated_messages,
                2,
                crate::agent::tool_pruner::PruneBudget::TRANSCRIPT,
            )
        } else {
            0
        };
        let after_tokens =
            crate::agent::compression::estimate_native_transcript_tokens(accumulated_messages);
        (before_tokens, after_tokens, pruned)
    }

    /// 当会话发生模型切换且新模型窗口严格更小时，解析上一轮使用的较大窗口 provider，
    /// 以便先用原模型完成摘要预压，避免新小模型在压缩请求本身溢出。
    #[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
    #[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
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
        let config = crate::agent::compression::CompressionConfig::from_env();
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

    /// 单一真相源：按 `provider` 视觉能力、`harness_mode` 与实例 `AssembledCapabilities`/`ExecutionPolicy`
    /// 一次性冻结 `TurnCapabilitySnapshot` 与过滤后的 `planner_skills`。
    ///
    /// 主对话 `prepare_turn` 与 Prefix-Fork 压缩共用本函数，保证工具列表与系统前缀逐字节一致以复用 KV Cache。
    pub(crate) fn resolve_capability_snapshot_and_skills(
        &self,
        provider: &ProviderManager,
        harness_mode: pony_protocol::harness_mode::HarnessMode,
    ) -> (
        crate::agent::capabilities::TurnCapabilitySnapshot,
        Vec<SkillDescriptor>,
    ) {
        let vision_support =
            pony_protocol::harness_mode::VisionInputSupport::from(provider.supports_image_input());
        let effective_policy = crate::agent::minimal_mode::effective_tool_surface_policy(
            &self.tool_surface_policy,
            harness_mode,
            vision_support,
        );
        let exec_policy = self.execution_policy.as_ref();
        let policy_allows_tool = |name: &str| execution_policy_allows_tool(name, exec_policy);
        let elevated_mcp_names: Vec<String> = self.elevated_mcp_tools();

        let allow_mcp_for_runtime = self.is_mcp_overlay_allowed(harness_mode);

        let collect_external_tools = || -> Vec<crate::agent::tools::ToolDefinition> {
            let mut external =
                crate::agent::mcp_config::projected_external_tool_definitions(exec_policy);
            if !elevated_mcp_names.is_empty() {
                let mut seen: std::collections::BTreeSet<&str> =
                    external.iter().map(|tool| tool.name).collect();
                for model_name in &elevated_mcp_names {
                    if let Some(def) =
                        crate::agent::mcp_config::external_tool_definition_for_model_name(
                            model_name,
                            exec_policy,
                        )
                    {
                        if seen.insert(def.name) {
                            external.push(def);
                        }
                    }
                }
                external.sort_by(|left, right| left.name.cmp(right.name));
            }
            external
        };

        let (tools, active_primitives, tool_surface_is_dynamic, rendered_base_prompt, rendered_team_policy) =
            if let Some(assembled) = self.assembled_capabilities.as_ref() {
                let mut tools = assembled.model_tools.clone();
                let projected_external = if allow_mcp_for_runtime {
                    collect_external_tools()
                } else {
                    Vec::new()
                };
                let is_dynamic = !projected_external.is_empty();
                tools.extend(projected_external);
                if !effective_policy.is_unrestricted() {
                    tools.retain(|tool| effective_policy.is_allowed(tool.name));
                }
                if exec_policy.is_some() {
                    tools.retain(|tool| policy_allows_tool(tool.name));
                }
                let mut active_primitives: std::collections::BTreeSet<String> = assembled
                    .active_primitives
                    .iter()
                    .filter(|primitive| {
                        (effective_policy.is_unrestricted()
                            || effective_policy.is_allowed(primitive.as_str()))
                            && policy_allows_tool(primitive.as_str())
                    })
                    .cloned()
                    .collect();
                for tool in &tools {
                    let key = crate::agent::tools::canonical_tool_name(tool.name)
                        .unwrap_or(tool.name);
                    active_primitives.insert(key.to_string());
                }
                let rendered_base = Arc::from(
                    crate::agent::system_prompt_template::render_base_system_prompt_for(
                        &active_primitives,
                    ),
                );
                let rendered_team =
                    crate::agent::system_prompt_template::render_orchestration_policy_for(
                        &active_primitives,
                        crate::agent::context::agent_team_policy_enabled(),
                    )
                    .map(Arc::from);
                (tools, active_primitives, is_dynamic, rendered_base, rendered_team)
            } else {
                // 遗留未装配路径：保留既有行为（Standard = 内建 + 外部；Minimal = 极简内建白名单）。
                let (mut tools, is_dynamic) = if harness_mode.is_minimal() {
                    (crate::agent::tools::builtin_tools(), false)
                } else if exec_policy.is_some() || !elevated_mcp_names.is_empty() {
                    let mut defs = crate::agent::tools::builtin_tools();
                    let projected = collect_external_tools();
                    let dynamic = !projected.is_empty();
                    defs.extend(projected);
                    (defs, dynamic)
                } else {
                    (
                        crate::agent::mcp_config::surface_tool_definitions(),
                        crate::agent::mcp_config::tool_surface_is_dynamic(),
                    )
                };
                if !effective_policy.is_unrestricted() {
                    tools.retain(|tool| effective_policy.is_allowed(tool.name));
                }
                if exec_policy.is_some() {
                    tools.retain(|tool| policy_allows_tool(tool.name));
                }
                let active_primitives: std::collections::BTreeSet<String> = tools
                    .iter()
                    .map(|tool| {
                        crate::agent::tools::canonical_tool_name(tool.name)
                            .unwrap_or(tool.name)
                            .to_string()
                    })
                    .collect();
                let unrestricted_legacy =
                    self.tool_surface_policy.is_unrestricted() && exec_policy.is_none();
                let (rendered_base, rendered_team) = if unrestricted_legacy {
                    (
                        Arc::from(crate::agent::context::base_system_prompt()),
                        crate::agent::context::agent_team_policy_enabled()
                            .then(|| Arc::from(crate::agent::context::agent_team_policy_prompt())),
                    )
                } else {
                    (
                        Arc::from(
                            crate::agent::system_prompt_template::render_base_system_prompt_for(
                                &active_primitives,
                            ),
                        ),
                        crate::agent::system_prompt_template::render_orchestration_policy_for(
                            &active_primitives,
                            crate::agent::context::agent_team_policy_enabled(),
                        )
                        .map(Arc::from),
                    )
                };
                (tools, active_primitives, is_dynamic, rendered_base, rendered_team)
            };

        let (rendered_base_prompt, rendered_team_policy, rendered_preset_persona) =
            if let Some(immutable) = self.immutable_system_prompt.as_ref() {
                (Arc::clone(immutable), None, None)
            } else {
                let rendered_base_prompt = if allow_mcp_for_runtime {
                    Self::append_deferred_mcp_catalog_prompt(rendered_base_prompt, exec_policy)
                } else {
                    rendered_base_prompt
                };
                (
                    rendered_base_prompt,
                    rendered_team_policy,
                    self.preset_persona_prompt.clone(),
                )
            };

        let snapshot = crate::agent::capabilities::TurnCapabilitySnapshot {
            model_tools: tools,
            active_primitives,
            tool_surface_is_dynamic,
            rendered_base_prompt,
            rendered_team_policy,
            rendered_preset_persona,
            immutable_system_prompt: self.immutable_system_prompt.clone(),
            execution_policy: exec_policy.cloned().map(std::sync::Arc::new),
        };

        let planner_skills = self.collect_planner_skills_for_snapshot(
            harness_mode,
            &snapshot,
            &effective_policy,
            exec_policy,
            &policy_allows_tool,
        );
        (snapshot, planner_skills)
    }

    fn collect_planner_skills_for_snapshot<F: Fn(&str) -> bool>(
        &self,
        harness_mode: pony_protocol::harness_mode::HarnessMode,
        snapshot: &crate::agent::capabilities::TurnCapabilitySnapshot,
        effective_policy: &super::ToolSurfacePolicy,
        exec_policy: Option<&pony_protocol::execution_policy::ExecutionPolicy>,
        policy_allows_tool: &F,
    ) -> Vec<SkillDescriptor> {
        if harness_mode.is_minimal() || !snapshot.active_primitives.contains("skill_load") {
            return Vec::new();
        }
        let mut planner_skills = self
            .capability_registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .list_skills_for_planner();
        if !effective_policy.is_unrestricted() {
            planner_skills.retain(|skill| {
                effective_policy.is_allowed(&skill.skill_id)
                    && skill
                        .composed_capability_refs
                        .iter()
                        .all(|cap| effective_policy.is_allowed(cap))
            });
        }
        if self.assembled_capabilities.is_some() || exec_policy.is_some() {
            planner_skills.retain(|skill| {
                policy_allows_tool(&skill.skill_id)
                    && exec_policy.is_none_or(|p| p.is_skill_allowed(&skill.skill_id))
                    && skill.composed_capability_refs.iter().all(|cap| {
                        policy_allows_tool(cap)
                            && (self.assembled_capabilities.is_none()
                                || snapshot.allows_tool_name(cap))
                    })
            });
        }
        planner_skills
    }



    /// 渐进式披露：将延迟加载 MCP server 级紧凑目录注入固定系统提示词前缀（按 ExecutionPolicy 过滤，不含单工具 schema，跨轮不变保 KV-cache）。
    fn append_deferred_mcp_catalog_prompt(
        rendered_base_prompt: Arc<str>,
        exec_policy: Option<&pony_protocol::execution_policy::ExecutionPolicy>,
    ) -> Arc<str> {
        match crate::agent::mcp_config::deferred_server_catalog_prompt_for_policy(exec_policy) {
            Some(catalog) => Arc::from(format!("{rendered_base_prompt}\n\n{catalog}")),
            None => rendered_base_prompt,
        }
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

    #[expect(clippy::single_match_else, reason = "保持 match 分支结构以清晰区分主路径与回退路径")]
    pub(crate) fn plan_turn(&self, prepared: &PreparedTurn) -> Result<PlannedTurn, String> {
        let preflight_decision = self.planner.preflight_decision_for_tools(
            &prepared.user_message,
            prepared.retrieved.planner_history(),
            &prepared.planner_skills,
            Some(&prepared.capability_snapshot.active_primitives),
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
            Some(&prepared.capability_snapshot.active_primitives),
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

    #[expect(clippy::unused_self, reason = "保持方法接收者签名以维持模块接口一致性")]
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

    #[expect(clippy::unused_self, reason = "保持方法接收者签名以维持模块接口一致性")]
    pub(crate) fn build_planner_tool_selection_trace_record(
        &self,
        user_message: &str,
        provider_tool_call: Option<&ToolCall>,
        resolved_tool_call: Option<&ToolCall>,
    ) -> HookTraceRecord {
        let provider_tool = provider_tool_call
            .map_or("none", |tool_call| tool_call.name.as_str());
        let resolved_tool = resolved_tool_call
            .map_or("none", |tool_call| tool_call.name.as_str());
        let summary = if provider_tool == resolved_tool {
            format!(
                "planner tool selection kept normalized tool path `{resolved_tool}`"
            )
        } else {
            format!(
                "planner tool selection rewrote normalized tool path from `{provider_tool}` to `{resolved_tool}`"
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

    #[expect(clippy::unused_self, reason = "保持方法接收者签名以维持模块接口一致性")]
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

    #[expect(clippy::unused_self, reason = "保持方法接收者签名以维持模块接口一致性")]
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

    #[expect(clippy::unused_self, reason = "保持方法接收者签名以维持模块接口一致性")]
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

    #[expect(clippy::unused_self, reason = "保持方法接收者签名以维持模块接口一致性")]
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

    #[expect(clippy::unused_self, reason = "保持方法接收者签名以维持模块接口一致性")]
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

    #[expect(clippy::unused_self, reason = "保持方法接收者签名以维持模块接口一致性")]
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
        let registry = self.capability_registry.read().unwrap_or_else(std::sync::PoisonError::into_inner);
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
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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

    #[expect(clippy::unused_self, reason = "保持方法接收者签名以维持模块接口一致性")]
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

    #[expect(clippy::unused_self, reason = "保持方法接收者签名以维持模块接口一致性")]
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

/// Locate an available vision-capable helper model from the configured delegation pool
/// without switching the active main model.
#[expect(dead_code, reason = "helper for vision bridge fallback wiring")]
pub(crate) fn resolve_vision_bridge_candidate(
    registry: &pony_provider::config::ProviderRegistryView,
    is_selection_available: impl Fn(&pony_provider::config::ResolvedProviderSelection) -> bool,
    resolve_fn: impl Fn(&str, &str) -> pony_provider::config::ResolvedProviderSelection,
) -> Option<pony_provider::delegation::DelegationResolution> {
    use pony_provider::config::ModelCapabilityTag;
    use pony_provider::delegation::{resolve_delegation_selection, DelegationTargetRequest};

    let request = DelegationTargetRequest {
        model: None,
        tier: None,
        required_capabilities: vec![ModelCapabilityTag::ImageInput],
        reasoning_effort: None,
        default_policy: pony_provider::delegation::DelegationDefaultPolicy::PreserveHostSelection,
    };
    resolve_delegation_selection(registry, None, &request, is_selection_available, resolve_fn).ok()
}

/// Actionable diagnostic note when the active model lacks `supportsImageInput`
/// and no vision-capable bridge helper is available.
#[expect(dead_code, reason = "helper for vision bridge fallback wiring")]
pub(crate) fn build_non_vision_image_fallback_note(
    image_paths: &[String],
    bridge_model: Option<&str>,
) -> String {
    let paths_summary = if image_paths.is_empty() {
        "none recorded".to_string()
    } else {
        image_paths.join(", ")
    };
    if let Some(model) = bridge_model.map(str::trim).filter(|m| !m.is_empty()) {
        format!(
            "Active model has supportsImageInput=false. Do not claim to see image pixels directly. \
             A vision-capable helper model (`{model}`) is available in the delegation pool for \
             visual inspection via `subagent` with `required_capabilities: [\"image_input\"]`. \
             Image path(s): {paths_summary}."
        )
    } else {
        format!(
            "Active model has supportsImageInput=false and no vision-capable helper model is \
             currently available in the delegation pool. Image payload(s) were omitted from the \
             provider request. Preserve and reference the workspace image path(s) ({paths_summary}), \
             and ask the user to provide OCR/text details, switch to a vision-capable model, or \
             configure an image-capable model in `delegation_pool`."
        )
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
/// before the current user message. The model sees the host's answer keyed to that tool-call id
/// and continues, instead of a fresh user turn.
///
/// 若 `injection.call_id` 已出现在历史 native_messages 中（典型：Ask 挂起前的 pending 调用
/// 仍在 `provider_native_transcript` 里），必须为新注入的合成 pair 派生唯一 id——复用同一 id
/// 会让历史出现两个同 id 的 assistant `tool_calls`，严格 OpenAI 兼容上游（如 gemini-app2api）
/// 会以 400 `INVALID_TOOL_CALL` 拒绝整轮请求。
fn inject_ask_resume_into_planning_request(
    provider: &ProviderManager,
    injection: &GraphAskResumeInjection,
    request: &mut ProviderRequest,
) -> (Value, Value) {
    // 若原请求 native_messages 为空（非 native_tool_flow 或首轮恢复），先从 request.input
    // 物化完整上下文（system + history + User_N + reminder），再插入 Ask 问答对，
    // 防止 provider/mod.rs 因 native_messages 非空而丢弃整个 request.input。
    if request.native_messages.is_empty() && !request.input.is_empty() {
        request.native_messages =
            crate::agent::turn_prompt_content::native_messages_from_provider_input(
                &request.input,
            );
    }

    // **出线缆前的最后一跳归一化（防线，不是唯一防线）**：注入对象的源头已在
    // `build_session_injection` 落模型可见名，但已落盘的注入（跨版本升级、崩溃恢复、
    // `sweep_unlanded_answer_landings` 重建）可能带着历史脏名（例如描述符 id
    // `builtin:ask_user`）。这对合成消息会原样成为线缆上的 `function.name`，而
    // `openai_safe_tool_name` 只做字符合法化、不做语义映射，脏名会被上游以
    // `INVALID_TOOL_CALL` 拒绝整轮请求。因此在这里用单点真源收敛一次（含 `builtin:` 前缀
    // 剥离，见 `ask_injection_wire_tool_name`）；外部/动态工具名原样透传。
    let tool_name = ask_injection_wire_tool_name(&injection.tool_name);
    let call_id = unique_ask_resume_call_id(&injection.call_id, &request.native_messages);
    let tool_call = ToolCall {
        call_id: Some(call_id),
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
        images: Vec::new(),
    };
    let protocol = provider.protocol();
    let assistant_message =
        provider_native_assistant_tool_call_message_for_protocol(protocol, None, None, &tool_call);
    let tool_result_message =
        provider_native_tool_result_message_for_protocol(protocol, &tool_call, &tool_result);

    let insert_at = request
        .native_messages
        .iter()
        .rposition(pony_protocol::tool_pruner::is_real_native_user_message)
        .unwrap_or(request.native_messages.len());
    request
        .native_messages
        .insert(insert_at, assistant_message.clone());
    request
        .native_messages
        .insert(insert_at + 1, tool_result_message.clone());
    (assistant_message, tool_result_message)
}

/// 为 Ask 恢复注入 pair 生成不与历史冲突的 call_id（见 `inject_ask_resume_into_planning_request`）。
fn unique_ask_resume_call_id(base: &str, native_messages: &[Value]) -> String {
    let mut used = std::collections::BTreeSet::new();
    for message in native_messages {
        if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                if let Some(id) = call.get("id").and_then(Value::as_str) {
                    used.insert(id.to_string());
                }
            }
        }
        if let Some(id) = message.get("tool_call_id").and_then(Value::as_str) {
            used.insert(id.to_string());
        }
    }
    if !used.contains(base) {
        return base.to_string();
    }
    let base: String = base.chars().take(240).collect();
    for suffix in 1u32.. {
        let candidate = format!("{base}_r{suffix}");
        if !used.contains(&candidate) {
            return candidate;
        }
    }
    unreachable!("bounded suffix space cannot be exhausted")
}

fn execution_policy_allows_tool(
    name: &str,
    exec_policy: Option<&pony_protocol::execution_policy::ExecutionPolicy>,
) -> bool {
    static WRITE_OR_EXEC: std::sync::OnceLock<std::collections::BTreeSet<String>> =
        std::sync::OnceLock::new();
    let Some(policy) = exec_policy else {
        return true;
    };
    let builtin_write_or_exec = WRITE_OR_EXEC.get_or_init(|| {
        let mut set = std::collections::BTreeSet::new();
        if let Ok(snap) = crate::agent::tools::ToolRegistrySnapshot::builtin() {
            for d in snap.descriptors {
                let is_write_or_exec = matches!(
                    d.kind,
                    crate::agent::tools::ToolKind::Write | crate::agent::tools::ToolKind::Execute
                ) || d.permission_declaration.scopes.iter().any(|scope| {
                    matches!(
                        scope,
                        crate::agent::tools::ToolPermissionScope::WorkspaceWrite
                            | crate::agent::tools::ToolPermissionScope::WorkspaceExecute
                    )
                });
                if is_write_or_exec {
                    set.insert(d.identity.primitive_name);
                }
            }
        }
        set
    });
    let primitive = crate::agent::tools::canonical_tool_name(name).unwrap_or(name);
    let model_name =
        pony_protocol::tool_contract::names::model_visible_tool_name_opt(primitive).unwrap_or(name);
    if policy.is_tool_disallowed(model_name, primitive, name)
        || !policy.is_tool_in_allowed_set(model_name, primitive, name)
    {
        return false;
    }
    if policy.profile == pony_protocol::execution_policy::PermissionProfile::ReadOnly
        && builtin_write_or_exec.contains(primitive)
        && primitive != pony_protocol::tool_contract::tool_ids::TOOL_TEAM_TASK_UPDATE
    {
        return false;
    }
    if policy.interaction == pony_protocol::execution_policy::HostInteraction::NonInteractive
        && matches!(primitive, "ask_user" | "echo_input" | "plan_control")
    {
        return false;
    }
    true
}

#[cfg(test)]
mod execution_policy_readonly_tests {
    use super::execution_policy_allows_tool;
    use pony_protocol::execution_policy::{ExecutionPolicy, PermissionProfile};

    #[test]
    fn readonly_profile_allows_team_task_update_while_blocking_workspace_writes() {
        let ro = ExecutionPolicy::non_interactive(PermissionProfile::ReadOnly);
        assert!(
            execution_policy_allows_tool("team_task_update", Some(&ro)),
            "只读队友必须可见 team_task_update 以认领/办结自身看板任务"
        );
        assert!(
            execution_policy_allows_tool("send_message", Some(&ro)),
            "只读队友必须可见 send_message 以向 lead 汇报"
        );
        assert!(
            !execution_policy_allows_tool("workspace_write_file", Some(&ro)),
            "只读队友仍必须禁止工作区写文件工具 workspace_write_file"
        );
        assert!(
            !execution_policy_allows_tool("Write", Some(&ro)),
            "只读队友仍必须禁止模型面写文件工具 Write"
        );
        assert!(
            !execution_policy_allows_tool("Run", Some(&ro)),
            "只读队友仍必须禁止执行类工具 Run"
        );
    }
}

#[cfg(test)]
mod ask_resume_call_id_tests {
    use super::unique_ask_resume_call_id;
    use serde_json::json;

    #[test]
    fn reuses_call_id_when_absent_from_history() {
        let messages = vec![json!({"role": "user", "content": "继续"})];
        assert_eq!(unique_ask_resume_call_id("call_ask", &messages), "call_ask");
    }

    #[test]
    fn derives_unique_call_id_when_history_already_contains_it() {
        let messages = vec![
            json!({"role":"assistant","content":null,"tool_calls":[{"id":"call_ask","type":"function","function":{"name":"Ask","arguments":"{}"}}]}),
            json!({"role":"tool","tool_call_id":"call_ask","content":"{\"pending\":true}"}),
        ];
        assert_eq!(
            unique_ask_resume_call_id("call_ask", &messages),
            "call_ask_r1"
        );
    }

    #[test]
    fn skips_already_taken_suffixes() {
        let messages = vec![
            json!({"role":"assistant","content":null,"tool_calls":[{"id":"call_ask","type":"function","function":{"name":"Ask","arguments":"{}"}}]}),
            json!({"role":"assistant","content":null,"tool_calls":[{"id":"call_ask_r1","type":"function","function":{"name":"Ask","arguments":"{}"}}]}),
        ];
        assert_eq!(
            unique_ask_resume_call_id("call_ask", &messages),
            "call_ask_r2"
        );
    }
}
