// tool_exec: provider 解析与 tool / capability / resource / skill 执行。
// 由 runtime/mod.rs 的 AgentRuntime 巨型 impl 拆分而来，行为与结构保持一致。
use super::{json, AgentRuntime, TurnInput, ProviderManager, ProviderReasoningEffort, runtime_log, Arc, TurnHistoryMessage, ToolCall, CapabilityToolExecutionResult, ToolExecutionContext, tool_result_failure_kind, is_out_of_scope_tool_result, CapabilityFailureKind, HookTraceRecord, Value, CapabilityMediationHookPoint, blocked_tool_result, build_blocked_skill_invocation_record, SkillInvocationRequest, default_permission_facts_for_name, build_skill_tool_result, build_blocked_capability_invocation_record, is_registry_resource_tool_name, build_observe_hook_trace_record, TurnHookPoint, is_registry_tool_search_name, SkillToolExecutionResult, SkillFailureLayer};

impl AgentRuntime {
    pub(crate) fn resolve_provider(&self, input: &TurnInput) -> ProviderManager {
        self.resolve_provider_for_session(
            input.session_id.as_deref(),
            input.provider_id.as_deref(),
            input.model_id.as_deref(),
            input.reasoning_effort,
        )
    }

    /// 按契约 §1 的优先级解析 provider：
    /// `显式 TurnInput.provider_id/model_id ?? registry.pending(session) ?? registry.last_used(session)
    ///  ?? provider registry 默认选中项`。
    ///
    /// 显式分支逐字等价既有行为：只要 `provider_id` 或 `model_id` 任一为 `Some`，
    /// **身份**（provider / model）就整体沿用入参，会话级选择绝不参与——否则「用户显式指定」
    /// 会被上一次的会话级残留静默改写。
    ///
    /// **思考强度是独立维度**：`TurnInput.reasoning_effort`（`runtime/types.rs`）与
    /// `provider_id` / `model_id` 无关，桌面端就是
    /// `providerId: selectedProvider?.id ?? null` + `reasoningEffort: currentReasoningEffort ?? null`
    /// 两条互不依赖的赋值（`src/stores/runtime/orchestration.ts`）。所以用户完全可能
    /// 「只设强度、不带模型」：此时 `explicit == false` 但 `reasoning_effort` 是 `Some`。
    /// 会话级分支因此**不得**整体替换强度，只能补缺：显式入参优先，缺失时才用会话级值
    /// （`reasoning_effort.or(selection.reasoning_effort)` —— `Option::or` 是「左边有值用左边」，
    /// 方向不能写反，否则会话级残留会静默覆盖用户本次显式指定的强度）。
    ///
    /// 会话级分支只在身份两者**都**为 `None`、且 runtime 已接线
    /// （`model_selection` 为 `Some`）且拿到了 `session_id` 时生效。
    pub(crate) fn resolve_provider_for_session(
        &self,
        session_id: Option<&str>,
        provider_id: Option<&str>,
        model_id: Option<&str>,
        reasoning_effort: Option<ProviderReasoningEffort>,
    ) -> ProviderManager {
        let explicit = provider_id.is_some() || model_id.is_some();
        let session_selection = if explicit {
            None
        } else {
            session_id
                .zip(self.model_selection.as_ref())
                .and_then(|(session_id, registry)| registry.current(session_id))
        };
        match session_selection {
            Some(selection) => self.resolve_provider_for(
                Some(selection.provider_id.as_str()),
                Some(selection.model_id.as_str()),
                // 强度维度只补缺、不替换：显式入参有值就恒用显式值（见上方文档）。
                reasoning_effort.or(selection.reasoning_effort),
            ),
            None => self.resolve_provider_for(provider_id, model_id, reasoning_effort),
        }
    }

    /// 会话级选择退休：`pending` → `last_used`（契约 §2 / B3）。
    ///
    /// 挂点语义是「请求**真的发出去了**」——不是「构造请求时」。提前退休会让「已选」在
    /// 尚未被任何调用消费前就变成「已生效」，正是两态设计要区分的那件事。
    ///
    /// `selection` 是**刚刚真的被用掉**的那份选择（由调用点判定），本函数只做一件守卫：
    /// 若 `registry` 当前态已不是这份选择（请求在飞期间用户又切了一次）则不写——
    /// 盲写会把新选择抹成旧值，表现为「切了没生效，而且再也切不过去」。
    ///
    /// **不再对显式身份早退**（审查 P1）：生产路径的 `TurnInput` 恒带界面当前选择
    /// （TUI `build_turn_input` / 桌面 `orchestration.ts`），若在此早退，用户在一个 turn
    /// 中途切模型后即使下一跳真的换了、也永远不会被退休——`pending` 永驻、`last_used`
    /// 永不更新，正是本波要修的洞。防误退靠两件事，都结构性可判：
    /// ① 调用点只在「请求真的发出并拿到响应」后调用（失败轮早 return）；
    /// ② 下面的 `registry.current == selection` 等值判定——没被本次请求消费的选择
    ///    （含显式压住的情形）在这里必然不等，写不进去。
    pub(crate) fn retire_session_model_selection(
        &self,
        input: &TurnInput,
        selection: &crate::agent::model_selection::ModelSelection,
    ) {
        let (Some(registry), Some(session_id)) =
            (self.model_selection.as_ref(), input.session_id.as_deref())
        else {
            return;
        };
        if registry.current(session_id).as_ref() != Some(selection) {
            runtime_log(format!(
                "turn:model-selection-retire-skip reason=selection-moved session={session_id} used_model={}",
                selection.model_id
            ));
            return;
        }
        registry.record_used(session_id, selection.clone());
    }

    /// 首跳退休：会话当前选择解析出的身份就是本次请求**实际用的** provider 时才退休。
    ///
    /// 与 [`Self::retire_session_model_selection`] 的分工：hop 内的调用点手里已有「刚刚用掉的
    /// selection」，可直接退；首跳没有这份句柄（`prepare_turn` 解析完到响应返回隔着一次网络
    /// 往返），只能用身份比对反推「这条 selection 是否真的对应本次请求」。
    pub(crate) fn retire_matching_session_model_selection(
        &self,
        input: &TurnInput,
        provider: &ProviderManager,
    ) {
        let (Some(registry), Some(session_id)) =
            (self.model_selection.as_ref(), input.session_id.as_deref())
        else {
            return;
        };
        let Some(selection) = registry.current(session_id) else {
            return;
        };
        let candidate = self.resolve_provider_for_session(
            Some(session_id),
            Some(selection.provider_id.as_str()),
            Some(selection.model_id.as_str()),
            selection.reasoning_effort,
        );
        if candidate.name() == provider.name()
            && candidate.model() == provider.model()
            && candidate.protocol_label() == provider.protocol_label()
        {
            self.retire_session_model_selection(input, &selection);
        }
    }

    pub(crate) fn resolve_provider_for(
        &self,
        provider_id: Option<&str>,
        model_id: Option<&str>,
        reasoning_effort: Option<ProviderReasoningEffort>,
    ) -> ProviderManager {
        let mut selection = self
            .provider_resolver
            .resolve_provider_selection(provider_id, model_id);

        if selection.capabilities.supports_reasoning {
            selection.reasoning_effort = reasoning_effort;
        } else {
            selection.reasoning_effort = None;
        }

        // PA-172 §3.5 W1：装配策略与换手链（旧 `ProviderManager::new` 语义冻结为
        // policy=default + 空链 ⇒ 未配置时行为零变更；此处把配置面真正接到生产路径）。
        let chain = self.provider_resolver.resolve_failover_chain(&selection);
        ProviderManager::new(selection)
            .with_policy(self.provider_resolver.upstream_policy())
            .with_failover(crate::agent::provider::ProviderFailoverChain::new(chain))
            .with_cooldown_registry(Arc::clone(&self.cooldown_registry))
    }

    /// 解析 provider 且保留模型配置自带的默认 `reasoning_effort`（供压缩调用保持与主对话一致）。
    pub(crate) fn resolve_provider_preserving_reasoning(
        &self,
        provider_id: Option<&str>,
        model_id: Option<&str>,
    ) -> ProviderManager {
        let mut selection = self
            .provider_resolver
            .resolve_provider_selection(provider_id, model_id);
        if !selection.capabilities.supports_reasoning {
            selection.reasoning_effort = None;
        }
        let chain = self.provider_resolver.resolve_failover_chain(&selection);
        ProviderManager::new(selection)
            .with_policy(self.provider_resolver.upstream_policy())
            .with_failover(crate::agent::provider::ProviderFailoverChain::new(chain))
            .with_cooldown_registry(Arc::clone(&self.cooldown_registry))
    }

    #[expect(clippy::fn_params_excessive_bools, reason = "保持既有显式布尔开关参数签名以维持调用契约")]
    pub(crate) fn resolve_tool_call(
        &self,
        user_message: &str,
        history: &[TurnHistoryMessage],
        available_skills: &[crate::agent::capability_bridge::SkillDescriptor],
        provider_tool_call: Option<ToolCall>,
        allow_local_fallback: bool,
        active_primitives: Option<&std::collections::BTreeSet<String>>,
    ) -> Option<ToolCall> {
        if allow_local_fallback {
            let fallback_primitives = active_primitives.or_else(|| {
                self.assembled_capabilities
                    .as_ref()
                    .map(|cap| &cap.active_primitives)
            });
            self.planner.select_tool_call_for_tools(
                user_message,
                history,
                available_skills,
                provider_tool_call,
                fallback_primitives,
            )
        } else {
            provider_tool_call
        }
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "保留供跨平台、测试或后续特性接入使用的内部定义"))]
    pub(crate) fn execute_capability_tool_call(
        &self,
        tool_call: &ToolCall,
    ) -> CapabilityToolExecutionResult {
        self.execute_capability_tool_call_with_context(tool_call, &ToolExecutionContext::default())
    }

    #[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
    #[expect(clippy::cast_possible_truncation, reason = "领域数值范围受限（时间戳/长度/终端坐标），截断转换在契约边界内安全")]
    pub(crate) fn execute_capability_tool_call_with_context(
        &self,
        tool_call: &ToolCall,
        context: &ToolExecutionContext,
    ) -> CapabilityToolExecutionResult {
        let registry = self.capability_registry.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let action = match registry.resolve_tool_call(tool_call) {
            Ok(action) => action,
            Err(failure_kind) => {
                runtime_log(format!(
                    "turn:capability-resolve-failure tool={} class={}",
                    tool_call.name,
                    failure_kind.as_str()
                ));
                return registry
                    .capability_failure_result(tool_call, failure_kind);
            }
        };

        runtime_log(format!(
            "turn:capability-resolved capability_id={} kind={} mode={}",
            action.capability.capability_id,
            action.capability.kind.as_str(),
            action.capability.invocation_mode.as_str()
        ));

        let started_at = std::time::Instant::now();
        let mut tool_result = self.tool_executor.execute_with_context(&action.tool_call, context);
        if tool_result.duration_ms == 0 {
            tool_result.duration_ms = started_at.elapsed().as_millis() as u64;
        }
        let failure_kind = if super::stream_support::tool_result_control_outcome_pending(&tool_result) {
            None
        } else if let Some(failure_kind) = tool_result_failure_kind(&tool_result) {
            Some(failure_kind)
        } else if is_out_of_scope_tool_result(&tool_result) {
            Some(CapabilityFailureKind::OutOfScope)
        } else if tool_result.status == "ok" {
            None
        } else {
            Some(CapabilityFailureKind::InvocationFailed)
        };

        CapabilityToolExecutionResult {
            capability: Some(action.capability),
            tool_call: action.tool_call,
            tool_result,
            failure_kind,
        }
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "保留供跨平台、测试或后续特性接入使用的内部定义"))]
    pub(crate) fn execute_registered_tool_call(
        &self,
        tool_call: &ToolCall,
    ) -> (
        crate::agent::tools::ToolResult,
        crate::agent::telemetry::CapabilityInvocationRecord,
        Vec<HookTraceRecord>,
    ) {
        self.execute_registered_tool_call_with_context(tool_call, &ToolExecutionContext::default())
    }

    fn check_tool_surface_policy(
        &self,
        tool_call: &ToolCall,
        context: &ToolExecutionContext,
    ) -> Option<(
        crate::agent::tools::ToolResult,
        crate::agent::telemetry::CapabilityInvocationRecord,
        Vec<HookTraceRecord>,
    )> {
        let reject = |message: String| {
            let result = crate::agent::tools::error_result(
                &tool_call.name,
                "tool_not_allowed",
                message,
                None,
            );
            let mut record =
                crate::agent::runtime::batch_plan::fallback_invocation_record(tool_call);
            record.failure_kind = Some("tool_not_allowed".to_string());
            record.failure_layer = Some("runtime_tool_surface_policy".to_string());
            Some((result, record, Vec::new()))
        };
        let effective_policy = crate::agent::minimal_mode::effective_tool_surface_policy(
            &self.tool_surface_policy,
            context.harness_mode,
            context.vision_input_support,
        );
        if !effective_policy.is_allowed(&tool_call.name) {
            return reject(format!(
                "tool_not_allowed: 工具 `{}` 不在当前允许的工具面内，已拒绝执行。",
                tool_call.name
            ));
        }
        if !effective_policy.is_unrestricted()
            && pony_protocol::tool_contract::names::canonical_tool_name(&tool_call.name)
                == Some("workspace_batch")
        {
            if let Some(calls) = tool_call.arguments.get("calls").and_then(Value::as_array) {
                for child in calls {
                    let child_name = child
                        .get("tool")
                        .or_else(|| child.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !child_name.is_empty() && !effective_policy.is_allowed(child_name) {
                        return reject(format!(
                            "tool_not_allowed: 批处理子调用 `{child_name}` 不在当前允许的工具面内，已拒绝执行。"
                        ));
                    }
                }
            }
        }
        None
    }

    pub(crate) fn execute_registered_tool_call_with_context(
        &self,
        tool_call: &ToolCall,
        context: &ToolExecutionContext,
    ) -> (
        crate::agent::tools::ToolResult,
        crate::agent::telemetry::CapabilityInvocationRecord,
        Vec<HookTraceRecord>,
    ) {
        if let Some(rejected) = self.check_tool_surface_policy(tool_call, context) {
            return rejected;
        }
        let skill_opt = self
            .capability_registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .match_executable_skill_tool_name(&tool_call.name);
        if let Some(skill) = skill_opt {
            let mediation_envelope = self.build_skill_mediation_envelope(tool_call, &skill);
            let mediation = self.dispatch_capability_mediation_hooks(
                CapabilityMediationHookPoint::SkillToolActionsResolve,
                &mediation_envelope,
            );
            if let Some(error) = mediation.fail_turn_error {
                return (
                    blocked_tool_result(tool_call, &error),
                    build_blocked_skill_invocation_record(tool_call, Some(&skill), &error),
                    mediation.trace_records,
                );
            }
            if let Some(error) = mediation.blocked_error {
                return (
                    blocked_tool_result(tool_call, &error),
                    build_blocked_skill_invocation_record(tool_call, Some(&skill), &error),
                    mediation.trace_records,
                );
            }

            let execution = self.execute_skill_tool_call_with_context(
                &SkillInvocationRequest {
                    skill_id: skill.skill_id.clone(),
                    arguments: mediation.arguments.clone(),
                },
                context,
            );
            let mut hook_trace_records = mediation.trace_records;
            hook_trace_records.push(self.build_skill_resolution_trace_record(
                &SkillInvocationRequest {
                    skill_id: skill.skill_id,
                    arguments: mediation.arguments,
                },
                &execution,
            ));
            let invocation_record = execution
                .capability_executions
                .first()
                .map(|result| {
                    result.invocation_record_with_skill_context(
                        execution.skill.as_ref(),
                        execution.failure_layer.as_ref(),
                    )
                })
                .unwrap_or(crate::agent::telemetry::CapabilityInvocationRecord {
                    tool_name: tool_call.name.clone(),
                    capability_id: None,
                    source_id: None,
                    source_kind: None,
                    capability_kind: None,
                    invocation_mode: None,
                    failure_kind: None,
                    requires_approval: None,
                    host_mediated: None,
                    permission_scope: None,
                    permission_facts: Some(default_permission_facts_for_name(&tool_call.name)),
                    skill_id: execution
                        .skill
                        .as_ref()
                        .map(|descriptor| descriptor.skill_id.clone()),
                    skill_source_id: execution
                        .skill
                        .as_ref()
                        .map(|descriptor| descriptor.source_id.clone()),
                    composed_capability_refs: execution
                        .skill
                        .as_ref()
                        .map(|descriptor| descriptor.composed_capability_refs.clone()),
                    composed_capability_kinds: execution.skill.as_ref().map(|descriptor| {
                        descriptor
                            .composed_capability_kinds
                            .iter()
                            .map(|kind| kind.as_str().to_string())
                            .collect()
                    }),
                    failure_layer: execution
                        .failure_layer
                        .as_ref()
                        .map(|layer| layer.as_str().to_string()),
                });

            let tool_result = build_skill_tool_result(tool_call, &execution);
            return (tool_result, invocation_record, hook_trace_records);
        }

        let mediation_envelope = self.build_capability_mediation_envelope(tool_call);
        let mediation = self.dispatch_capability_mediation_hooks(
            CapabilityMediationHookPoint::CapabilityResolve,
            &mediation_envelope,
        );
        if let Some(error) = mediation.fail_turn_error {
            return (
                blocked_tool_result(tool_call, &error),
                build_blocked_capability_invocation_record(tool_call, &error),
                mediation.trace_records,
            );
        }
        if let Some(error) = mediation.blocked_error {
            return (
                blocked_tool_result(tool_call, &error),
                build_blocked_capability_invocation_record(tool_call, &error),
                mediation.trace_records,
            );
        }
        if is_registry_resource_tool_name(&tool_call.name) {
            let mediated_tool_call = ToolCall {
                arguments: mediation.arguments,
                ..tool_call.clone()
            };
            let (tool_result, invocation_record) =
                self.execute_resource_registry_tool_call(&mediated_tool_call);
            let mut hook_trace_records = mediation.trace_records;
            hook_trace_records.push(build_observe_hook_trace_record(
                "capability.resolve.observe",
                TurnHookPoint::CapabilityResolve,
                1,
                format!(
                    "capability mediation resolved registry resource tool `{}`",
                    tool_call.name
                ),
                Some(format!("tool={}", tool_call.name)),
            ));
            return (tool_result, invocation_record, hook_trace_records);
        }
        if is_registry_tool_search_name(&tool_call.name) {
            let mediated_tool_call = ToolCall {
                arguments: mediation.arguments,
                ..tool_call.clone()
            };
            let (tool_result, invocation_record) =
                self.execute_tool_search_registry_tool_call(&mediated_tool_call);
            let mut hook_trace_records = mediation.trace_records;
            hook_trace_records.push(build_observe_hook_trace_record(
                "capability.resolve.observe",
                TurnHookPoint::CapabilityResolve,
                1,
                format!(
                    "capability mediation resolved registry discovery tool `{}`",
                    tool_call.name
                ),
                Some(format!("tool={}", tool_call.name)),
            ));
            return (tool_result, invocation_record, hook_trace_records);
        }
        let execution = self.execute_capability_tool_call_with_context(&ToolCall {
            arguments: mediation.arguments,
            ..tool_call.clone()
        }, context);
        let invocation_record = execution.invocation_record();
        let mut hook_trace_records = mediation.trace_records;
        hook_trace_records
            .push(self.build_capability_resolution_trace_record(tool_call, &execution));
        (execution.tool_result, invocation_record, hook_trace_records)
    }

    pub(crate) fn execute_resource_registry_tool_call(
        &self,
        tool_call: &ToolCall,
    ) -> (
        crate::agent::tools::ToolResult,
        crate::agent::telemetry::CapabilityInvocationRecord,
    ) {
        let Some(capability_id) = tool_call
            .arguments
            .get("capabilityId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            let tool_result = crate::agent::tools::ToolResult {
                tool_name: tool_call.name.clone(),
                status: "error".to_string(),
                output: json!({
                    "ok": false,
                    "tool": tool_call.name,
                    "error": {
                        "code": "missing_capability_id",
                        "kind": "missing_capability_id",
                        "message": "缺少必填参数 `capabilityId`。"
                    }
                })
                .to_string(),
                duration_ms: 0,
            };
            return (
                tool_result,
                build_blocked_capability_invocation_record(
                    tool_call,
                    "registry resource call missing capabilityId",
                ),
            );
        };

        let arguments = tool_call
            .arguments
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let request = crate::agent::capability_bridge::CapabilityInvocationRequest {
            capability_id: capability_id.to_string(),
            arguments,
        };

        enum ResourceSurfaceOutcome {
            Success(Value),
            Failure(CapabilityFailureKind),
        }

        // 先在短临界区内解析 capability，立即释放读锁，避免持锁跨同步 MCP 建连/资源 I/O。
        let resolved = {
            let registry = self
                .capability_registry
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            registry.resolve_invocation(&request)
        };

        let result = match resolved {
            // Phase 3 (P2): route live MCP resource reads through the governed, bounded
            // `McpResourceSurface` (source-revision bound + anti-echo). When no live MCP
            // channel/provider matches `action.capability.source_id`, fail closed with
            // `SourceUnavailable` (preserving design Decision 11 & PA-076 fail-closed contract).
            Ok(crate::agent::capability_bridge::CapabilityBridgeAction::Resource(action)) => {
                let op_result: Result<&str, &'static str> = match action.arguments.get("operation") {
                    None => Ok("read"),
                    Some(Value::String(raw)) => match raw.trim() {
                        "read" => Ok("read"),
                        "list" => Ok("list"),
                        "list_templates" | "templates" => Ok("list_templates"),
                        _ => Err("unsupported_operation"),
                    },
                    Some(_) => Err("non_string_operation"),
                };
                let outcome = match op_result {
                    Err(reason) => {
                        tracing::warn!(
                            target: "tool_exec",
                            capability_id = %action.capability.capability_id,
                            reason,
                            "MCP resource invocation rejected: invalid operation parameter"
                        );
                        ResourceSurfaceOutcome::Failure(CapabilityFailureKind::MalformedResponse)
                    }
                    Ok(op) => {
                        if let Some(channel) =
                            crate::agent::mcp_config::installed_mcp_tool_channel()
                        {
                            if let Some(provider) =
                                channel.provider_by_source_id(&action.capability.source_id)
                            {
                                let connect_ok = if provider.is_connected() {
                                    Ok(())
                                } else if provider.connect_mode()
                                    == crate::agent::mcp_config::McpConnectMode::Lazy
                                    && !provider.is_lazy_server_allowed_for_policy(
                                        self.execution_policy.as_ref(),
                                    )
                                {
                                    Err("lazy_server_disallowed_by_policy".to_string())
                                } else {
                                    let dispatcher = self.governed_dispatcher();
                                    channel
                                        .ensure_server_connected(
                                            provider.server_id(),
                                            dispatcher.as_deref(),
                                        )
                                        .map(|_| ())
                                };
                                match connect_ok {
                                    Err(err) => {
                                        tracing::warn!(
                                            target: "tool_exec",
                                            server_id = %provider.server_id(),
                                            error = %err,
                                            "MCP resource provider failed to connect"
                                        );
                                        ResourceSurfaceOutcome::Failure(
                                            CapabilityFailureKind::SourceUnavailable,
                                        )
                                    }
                                    Ok(()) => {
                                        let surface = channel.resource_surface();
                                        let source_id =
                                            crate::agent::tools::ToolProvider::source_id(
                                                provider.as_ref(),
                                            );
                                        let source_rev = provider.source_revision();
                                        enum SurfaceCallErr {
                                            MissingUri,
                                            Surface(String),
                                        }
                                        let call_outcome: Result<Value, SurfaceCallErr> = match op {
                                            "list" => surface
                                                .list_resources(source_id, &source_rev)
                                                .and_then(|res| {
                                                    serde_json::to_value(res)
                                                        .map_err(|e| e.to_string())
                                                })
                                                .map_err(SurfaceCallErr::Surface),
                                            "list_templates" => surface
                                                .list_resource_templates(source_id, &source_rev)
                                                .and_then(|res| {
                                                    serde_json::to_value(res)
                                                        .map_err(|e| e.to_string())
                                                })
                                                .map_err(SurfaceCallErr::Surface),
                                            "read" => match action
                                                .arguments
                                                .get("uri")
                                                .and_then(Value::as_str)
                                                .map(str::trim)
                                                .filter(|u| !u.is_empty())
                                            {
                                                Some(uri) => surface
                                                    .read_resource(source_id, &source_rev, uri)
                                                    .and_then(|res| {
                                                        serde_json::to_value(res)
                                                            .map_err(|e| e.to_string())
                                                    })
                                                    .map_err(SurfaceCallErr::Surface),
                                                None => Err(SurfaceCallErr::MissingUri),
                                            },
                                            _ => unreachable!("operation already validated"),
                                        };
                                        match call_outcome {
                                            Ok(content) => ResourceSurfaceOutcome::Success(content),
                                            Err(SurfaceCallErr::MissingUri) => {
                                                ResourceSurfaceOutcome::Failure(
                                                    CapabilityFailureKind::MalformedResponse,
                                                )
                                            }
                                            Err(SurfaceCallErr::Surface(err)) => {
                                                tracing::warn!(
                                                    target: "tool_exec",
                                                    server_id = %provider.server_id(),
                                                    operation = op,
                                                    error = %err,
                                                    "MCP resource surface call failed"
                                                );
                                                let kind = if err.starts_with(
                                                    "mcp_server_unavailable:",
                                                ) {
                                                    CapabilityFailureKind::SourceUnavailable
                                                } else if err.starts_with(
                                                    "MCP resource surface",
                                                ) && err.contains("echo")
                                                {
                                                    CapabilityFailureKind::MalformedResponse
                                                } else {
                                                    CapabilityFailureKind::InvocationFailed
                                                };
                                                ResourceSurfaceOutcome::Failure(kind)
                                            }
                                        }
                                    }
                                }
                            } else {
                                ResourceSurfaceOutcome::Failure(
                                    CapabilityFailureKind::SourceUnavailable,
                                )
                            }
                        } else {
                            ResourceSurfaceOutcome::Failure(
                                CapabilityFailureKind::SourceUnavailable,
                            )
                        }
                    }
                };
                let registry = self
                    .capability_registry
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match outcome {
                    ResourceSurfaceOutcome::Success(content) => {
                        registry.resource_fetch_success_result(action, content)
                    }
                    ResourceSurfaceOutcome::Failure(kind) => {
                        registry.resource_fetch_failure_result(&request, kind)
                    }
                }
            }
            // Any other resolved action (Tool / PromptTemplate) reaching the resource entrypoint
            // is a registry shape violation and fails closed without echoing arguments.
            Ok(_) => {
                let registry = self
                    .capability_registry
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                registry
                    .resource_fetch_failure_result(&request, CapabilityFailureKind::MalformedResponse)
            }
            Err(failure_kind) => {
                let registry = self
                    .capability_registry
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                registry.resource_fetch_failure_result(&request, failure_kind)
            }
        };

        let failure_kind = result.failure_kind.clone();
        let invocation_record = crate::agent::telemetry::CapabilityInvocationRecord {
            tool_name: tool_call.name.clone(),
            capability_id: result
                .capability
                .as_ref()
                .map(|capability| capability.capability_id.clone())
                .or_else(|| Some(result.requested_capability_id.clone())),
            source_id: result
                .capability
                .as_ref()
                .map(|capability| capability.source_id.clone()),
            source_kind: result
                .capability
                .as_ref()
                .map(|capability| capability.source_kind.as_str().to_string()),
            capability_kind: Some("resource".to_string()),
            invocation_mode: Some("read_only_fetch".to_string()),
            failure_kind: failure_kind.as_ref().map(|kind| kind.as_str().to_string()),
            requires_approval: result
                .capability
                .as_ref()
                .map(|capability| capability.requires_approval),
            host_mediated: result
                .capability
                .as_ref()
                .map(|capability| capability.host_mediated),
            permission_scope: result
                .capability
                .as_ref()
                .map(|capability| capability.permission_scope.clone()),
            permission_facts: result.capability.as_ref().map(|capability| {
                crate::agent::tools::ToolPermissionFacts {
                    requires_approval: Some(capability.requires_approval),
                    permission_scope: Some(capability.permission_scope.clone()),
                    host_mediated: Some(capability.host_mediated),
                    permission_profile: Some(if capability.source_kind.as_str() == "mcp" {
                        "mcp".to_string()
                    } else {
                        "builtin".to_string()
                    }),
                    approval_mode: Some("none".to_string()),
                    decision_source: Some("runtime".to_string()),
                }
            }),
            skill_id: None,
            skill_source_id: None,
            composed_capability_refs: None,
            composed_capability_kinds: None,
            failure_layer: None,
        };

        let tool_result = crate::agent::tools::ToolResult {
            tool_name: tool_call.name.clone(),
            status: if failure_kind.is_none() { "ok".to_string() } else { "error".to_string() },
            output: serde_json::to_string_pretty(&json!({
                "ok": failure_kind.is_none(),
                "tool": tool_call.name,
                "requestedCapabilityId": result.requested_capability_id,
                "capability": result.capability.as_ref().map(|capability| {
                    json!({
                        "capabilityId": capability.capability_id,
                        "sourceId": capability.source_id,
                        "kind": capability.kind.as_str(),
                        "label": capability.label,
                        "permissionScope": capability.permission_scope
                    })
                }),
                "arguments": result.arguments,
                "content": result.content,
                "error": failure_kind.as_ref().map(|kind| {
                    json!({
                        "code": kind.as_str(),
                        "kind": kind.as_str(),
                        "message": match kind {
                            CapabilityFailureKind::CapabilityNotFound => "未找到对应的 MCP resource capability。".to_string(),
                            CapabilityFailureKind::SourceUnavailable => "对应的 MCP resource source 当前不可用。".to_string(),
                            CapabilityFailureKind::PermissionDenied => "当前 MCP resource capability 需要额外审批或受管执行。".to_string(),
                            CapabilityFailureKind::OutOfScope => "MCP resource 请求超出了当前允许范围。".to_string(),
                            CapabilityFailureKind::MalformedResponse => "MCP resource capability 返回了不完整或异常的结构。".to_string(),
                            CapabilityFailureKind::InvocationFailed => "MCP resource capability 执行失败。".to_string(),
                        }
                    })
                }),
                "summary": {
                    "text": if failure_kind.is_none() {
                        "已完成 MCP resource 读取入口调用。"
                    } else {
                        "MCP resource 读取入口调用失败。"
                    }
                }
            }))
            .unwrap_or_else(|_| "{}".to_string()),
            duration_ms: 0,
        };

        (tool_result, invocation_record)
    }

    /// Wave 3：按实例 `AssembledCapabilities` + `ExecutionPolicy` + `ToolSurfacePolicy` 过滤 `ToolSearch` 候选。
    fn capability_visible_in_tool_search(
        &self,
        capability: &crate::agent::capability_bridge::CapabilityView,
    ) -> bool {
        let label = capability.label.as_str();
        let cap_id = capability.capability_id.as_str();
        let canonical = crate::agent::tools::canonical_tool_name(label)
            .or_else(|| crate::agent::tools::canonical_tool_name(cap_id))
            .unwrap_or(label);

        if !self.tool_surface_policy.is_unrestricted()
            && !self.tool_surface_policy.is_allowed(label)
            && !self.tool_surface_policy.is_allowed(cap_id)
        {
            return false;
        }
        if let Some(assembled) = self.assembled_capabilities.as_ref() {
            if capability.source_kind.as_str() == "mcp" {
                if !assembled.mounted_modules.contains("mcp_overlay") {
                    return false;
                }
            } else if !assembled.active_primitives.contains(canonical)
                && !assembled.active_primitives.contains(label)
                && !assembled.active_primitives.contains(cap_id)
            {
                return false;
            }
        }
        if let Some(policy) = self.execution_policy.as_ref() {
            let model_name =
                pony_protocol::tool_contract::names::model_visible_tool_name_opt(canonical)
                    .unwrap_or(label);
            if policy.is_tool_disallowed(model_name, canonical, cap_id)
                || !policy.is_tool_in_allowed_set(model_name, canonical, cap_id)
            {
                return false;
            }
            if policy.profile == pony_protocol::execution_policy::PermissionProfile::ReadOnly {
                let scope_lower = capability.permission_scope.to_ascii_lowercase();
                let safety_lower = capability.safety_class.to_ascii_lowercase();
                if scope_lower.contains("write")
                    || scope_lower.contains("exec")
                    || scope_lower.contains("shell")
                    || scope_lower.contains("mutate")
                    || scope_lower.contains("delete")
                    || safety_lower.contains("write")
                    || safety_lower.contains("exec")
                {
                    return false;
                }
            }
            if policy.interaction == pony_protocol::execution_policy::HostInteraction::NonInteractive
                && (capability.requires_approval
                    || matches!(canonical, "ask_user" | "echo_input" | "plan_control"))
            {
                return false;
            }
        }
        true
    }

    #[expect(clippy::as_conversions, reason = "受控领域数值/时长/坐标或 FFI 边界的显式类型转换")]
    pub(crate) fn execute_tool_search_registry_tool_call(
        &self,
        tool_call: &ToolCall,
    ) -> (
        crate::agent::tools::ToolResult,
        crate::agent::telemetry::CapabilityInvocationRecord,
    ) {
        let query = tool_call
            .arguments
            .get("query")
            .and_then(Value::as_str)
            .map_or("", str::trim);
        let source_id = tool_call
            .arguments
            .get("sourceId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let server_id = tool_call
            .arguments
            .get("serverId")
            .or_else(|| tool_call.arguments.get("server_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let load_all = tool_call
            .arguments
            .get("loadAll")
            .or_else(|| tool_call.arguments.get("load_all"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut selected_names: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        if let Some(raw_select) = tool_call.arguments.get("select") {
            match raw_select {
                Value::String(name) => {
                    let trimmed = name.trim();
                    if !trimmed.is_empty() {
                        selected_names.insert(trimmed.to_string());
                    }
                }
                Value::Array(items) => {
                    for item in items {
                        if let Some(name) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                            selected_names.insert(name.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
        let limit = tool_call
            .arguments
            .get("limit")
            .and_then(Value::as_u64)
            .map_or(8, |value| value.clamp(1, 20) as usize);

        let normalized_query = query.to_ascii_lowercase();
        let query_tokens: Vec<&str> = normalized_query
            .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
            .filter(|tok| !tok.is_empty())
            .collect();

        let mut candidates = self
            .capability_registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .list_capabilities(source_id, Some("tool"))
            .into_iter()
            .filter(|capability| self.capability_visible_in_tool_search(capability))
            .filter(|capability| {
                if !selected_names.is_empty() {
                    return selected_names.contains(&capability.label)
                        || selected_names.contains(&capability.capability_id);
                }
                if normalized_query.is_empty() {
                    return true;
                }
                let label = capability.label.to_ascii_lowercase();
                let description = capability.description.to_ascii_lowercase();
                let capability_id = capability.capability_id.to_ascii_lowercase();
                let canonical = crate::agent::tools::canonical_tool_name(&capability.label)
                    .unwrap_or(&capability.label);
                let alias_match =
                    pony_protocol::tool_contract::names::model_visible_tool_name_opt(canonical)
                        .is_some_and(|m| m.to_ascii_lowercase().contains(&normalized_query));
                label.contains(&normalized_query)
                    || description.contains(&normalized_query)
                    || capability_id.contains(&normalized_query)
                    || alias_match
            })
            .take(limit)
            .map(|capability| {
                let confidence = if normalized_query.is_empty() {
                    0.5
                } else {
                    let label = capability.label.to_ascii_lowercase();
                    let description = capability.description.to_ascii_lowercase();
                    let capability_id = capability.capability_id.to_ascii_lowercase();
                    if label == normalized_query || capability_id == normalized_query {
                        0.98
                    } else if label.contains(&normalized_query)
                        || capability_id.contains(&normalized_query)
                    {
                        0.85
                    } else if description.contains(&normalized_query) {
                        0.7
                    } else {
                        0.6
                    }
                };
                // Keep flat fields for backward compatibility while moving
                // default-tool discovery toward the structured `source` contract.
                json!({
                    "capabilityId": capability.capability_id,
                    "tool_name": capability.label,
                    "label": capability.label,
                    "description": capability.description,
                    "source": {
                        "sourceId": capability.source_id,
                        "sourceKind": capability.source_kind.as_str(),
                        "permissionScope": capability.permission_scope
                    },
                    "confidence": confidence,
                    "sourceId": capability.source_id,
                    "sourceKind": capability.source_kind.as_str(),
                    "invocationMode": capability.invocation_mode.as_str(),
                    "permissionScope": capability.permission_scope
                })
            })
            .collect::<Vec<_>>();

        // Wave 2 渐进式披露：检索已连接 MCP 通道中的延迟工具，经 ExecutionPolicy + ToolSurfacePolicy
        // + mcp_overlay 过滤后提升至当前 runtime 实例，避免策略旁路与跨实例污染。
        const MAX_LOAD_ALL_SERVER_TOOLS: usize = 10;
        let mut elevated_tools: Vec<String> = Vec::new();
        let mut load_all_refused_reason: Option<String> = None;
        let mcp_overlay_allowed = self
            .assembled_capabilities
            .as_ref()
            .is_none_or(|assembled| assembled.mounted_modules.contains("mcp_overlay"));

        if mcp_overlay_allowed {
            let mut seen_names: std::collections::BTreeSet<String> = candidates
                .iter()
                .filter_map(|item| item.get("tool_name").and_then(Value::as_str).map(String::from))
                .collect();

            let target_mcp_source = server_id
                .map(crate::agent::mcp_config::source_id_for)
                .or_else(|| {
                    source_id.map(|s| {
                        if s.starts_with("mcp:") {
                            s.to_string()
                        } else {
                            crate::agent::mcp_config::source_id_for(s)
                        }
                    })
                });

            // Phase 3 (P2)：同步已连接 server 的 `notifications/tools/list_changed`，并在目标命中
            // `connectMode: "lazy"` server 且当前 `ExecutionPolicy` 允许时按需建连与注册（按 server_id 去重）。
            if let Some(channel) = crate::agent::mcp_config::installed_mcp_tool_channel() {
                let dispatcher = self.governed_dispatcher();
                let _ = channel.sync_changed_tools(dispatcher.as_deref());
                let exec_policy = self.execution_policy.as_ref();
                let mut attempted_lazy: std::collections::HashSet<String> =
                    std::collections::HashSet::new();

                let mut maybe_wake_lazy = |provider: std::sync::Arc<
                    crate::agent::mcp_config::McpToolProvider,
                >| {
                    if provider.is_connected()
                        || provider.connect_mode()
                            != crate::agent::mcp_config::McpConnectMode::Lazy
                    {
                        return;
                    }
                    if !attempted_lazy.insert(provider.server_id().to_string()) {
                        return;
                    }
                    if !provider.is_lazy_server_allowed_for_policy(exec_policy) {
                        tracing::debug!(
                            target: "tool_exec",
                            server_id = %provider.server_id(),
                            "skipping lazy MCP server wakeup under restrictive execution policy"
                        );
                        return;
                    }
                    if let Err(err) = channel
                        .ensure_server_connected(provider.server_id(), dispatcher.as_deref())
                    {
                        tracing::warn!(
                            target: "tool_exec",
                            server_id = %provider.server_id(),
                            error = %err,
                            "lazy MCP server wakeup failed during tool_search"
                        );
                    }
                };

                // 1) 显式指定 serverId / sourceId 时唤醒对应 lazy server
                if let Some(ref target) = target_mcp_source {
                    if let Some(provider) = channel.provider_by_source_id(target) {
                        maybe_wake_lazy(provider);
                    }
                }
                // 2) `select` 指定了 `mcp__<server>__<tool>` 时唤醒对应 lazy server
                for sel in &selected_names {
                    if let Some(rest) =
                        sel.strip_prefix(crate::agent::mcp_config::MCP_TOOL_NAME_PREFIX)
                    {
                        if let Some((srv, _tool)) = rest.split_once("__") {
                            if let Some(provider) = channel.provider_by_server_id(srv) {
                                maybe_wake_lazy(provider);
                            }
                        }
                    }
                }
            }

            let mcp_descriptors: Vec<_> =
                crate::agent::mcp_config::all_external_tool_descriptors(
                    self.execution_policy.as_ref(),
                )
                .into_iter()
                .filter(|desc| {
                    self.tool_surface_policy.is_unrestricted()
                        || self.tool_surface_policy.is_allowed(&desc.identity.model_name)
                })
                .filter(|desc| {
                    if let Some(ref target) = target_mcp_source {
                        desc.handler_provenance.source_id == *target
                    } else if let Some(raw_source) = source_id {
                        desc.handler_provenance.source_id == raw_source
                    } else {
                        true
                    }
                })
                .collect();

            let mut matched_mcp: Vec<(&crate::agent::tools::ToolDescriptor, f64)> = Vec::new();
            if load_all && target_mcp_source.is_some() {
                if mcp_descriptors.len() > MAX_LOAD_ALL_SERVER_TOOLS {
                    load_all_refused_reason = Some(format!(
                        "server has {} tools (> {} limit for loadAll); refine with `query` or `select`",
                        mcp_descriptors.len(),
                        MAX_LOAD_ALL_SERVER_TOOLS
                    ));
                } else {
                    for desc in &mcp_descriptors {
                        matched_mcp.push((desc, 0.95));
                    }
                }
            } else {
                for desc in &mcp_descriptors {
                    let model_name = desc.identity.model_name.as_str();
                    if !selected_names.is_empty() {
                        if selected_names.contains(model_name)
                            || selected_names.contains(&desc.identity.descriptor_id)
                        {
                            matched_mcp.push((desc, 1.0));
                        }
                        continue;
                    }
                    if normalized_query.is_empty() {
                        matched_mcp.push((desc, 0.5));
                        continue;
                    }
                    let name_lower = model_name.to_ascii_lowercase();
                    let desc_lower = desc.description.to_ascii_lowercase();
                    let src_lower = desc.handler_provenance.source_id.to_ascii_lowercase();
                    let score = if name_lower == normalized_query {
                        0.99
                    } else if name_lower.contains(&normalized_query) {
                        0.88
                    } else if desc_lower.contains(&normalized_query) {
                        0.75
                    } else if !query_tokens.is_empty()
                        && query_tokens.iter().all(|tok| {
                            name_lower.contains(tok)
                                || desc_lower.contains(tok)
                                || src_lower.contains(tok)
                        })
                    {
                        0.72
                    } else if src_lower.contains(&normalized_query) {
                        0.65
                    } else {
                        0.0
                    };
                    if score > 0.0 {
                        matched_mcp.push((desc, score));
                    }
                }
                matched_mcp.sort_by(|left, right| {
                    right
                        .1
                        .total_cmp(&left.1)
                        .then_with(|| left.0.identity.model_name.cmp(&right.0.identity.model_name))
                });
                matched_mcp.truncate(limit);
            }

            let mut to_elevate: Vec<String> = Vec::new();
            for (desc, confidence) in matched_mcp {
                let is_deferred = desc.exposure == crate::agent::tools::ToolExposure::Deferred;
                if is_deferred {
                    to_elevate.push(desc.identity.model_name.clone());
                }
                if seen_names.insert(desc.identity.model_name.clone()) {
                    let permission_scope = desc
                        .permission_declaration
                        .scopes
                        .iter()
                        .next()
                        .map(|s| format!("{s:?}"))
                        .unwrap_or_else(|| "WorkspaceWrite".to_string());
                    candidates.push(json!({
                        "capabilityId": desc.identity.descriptor_id,
                        "tool_name": desc.identity.model_name,
                        "label": desc.identity.model_name,
                        "description": desc.description,
                        "inputSchema": desc.input_schema,
                        "schemaLoaded": is_deferred,
                        "source": {
                            "sourceId": desc.handler_provenance.source_id,
                            "sourceKind": "mcp",
                            "permissionScope": permission_scope
                        },
                        "confidence": confidence,
                        "sourceId": desc.handler_provenance.source_id,
                        "sourceKind": "mcp",
                        "invocationMode": "direct",
                        "permissionScope": permission_scope
                    }));
                }
            }
            if !to_elevate.is_empty() {
                let _newly = self.elevate_mcp_tools(to_elevate.clone());
                elevated_tools = to_elevate;
            }
        }

        let invocation_record = crate::agent::telemetry::CapabilityInvocationRecord {
            tool_name: tool_call.name.clone(),
            capability_id: None,
            source_id: source_id.map(ToString::to_string),
            source_kind: None,
            capability_kind: Some("tool".to_string()),
            invocation_mode: Some("discovery".to_string()),
            failure_kind: None,
            requires_approval: Some(false),
            host_mediated: Some(false),
            permission_scope: Some("capability.discovery".to_string()),
            permission_facts: Some(default_permission_facts_for_name(&tool_call.name)),
            skill_id: None,
            skill_source_id: None,
            composed_capability_refs: None,
            composed_capability_kinds: None,
            failure_layer: None,
        };

        let tool_result = crate::agent::tools::ToolResult {
            tool_name: tool_call.name.clone(),
            status: "ok".to_string(),
            output: serde_json::to_string_pretty(&json!({
                "ok": true,
                "tool": tool_call.name,
                "query": query,
                "sourceId": source_id,
                "serverId": server_id,
                "candidateCount": candidates.len(),
                "candidates": candidates,
                "elevatedCount": elevated_tools.len(),
                "elevatedTools": elevated_tools,
                "loadAllRefusedReason": load_all_refused_reason,
                "summary": {
                    "text": format!(
                        "已返回 {} 个工具候选（已提升 {} 个延迟 MCP 工具）。",
                        candidates.len(),
                        elevated_tools.len()
                    )
                }
            }))
            .unwrap_or_else(|_| "{}".to_string()),
            duration_ms: 0,
        };

        (tool_result, invocation_record)
    }

    #[cfg_attr(not(test), expect(dead_code, reason = "保留供跨平台、测试或后续特性接入使用的内部定义"))]
    pub(crate) fn execute_skill_tool_call(
        &self,
        request: &SkillInvocationRequest,
    ) -> SkillToolExecutionResult {
        self.execute_skill_tool_call_with_context(request, &ToolExecutionContext::default())
    }

    pub(crate) fn execute_skill_tool_call_with_context(
        &self,
        request: &SkillInvocationRequest,
        context: &ToolExecutionContext,
    ) -> SkillToolExecutionResult {
        let registry = self.capability_registry.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (skill, actions) = match registry.resolve_skill_tool_actions(request) {
            Ok(resolved) => resolved,
            Err(failure_layer) => {
                runtime_log(format!(
                    "turn:skill-resolve-failure skill_id={} layer={}",
                    request.skill_id,
                    failure_layer.as_str()
                ));
                return registry
                    .skill_failure_result(request, failure_layer);
            }
        };

        runtime_log(format!(
            "turn:skill-resolved skill_id={} source_id={} composed_refs={} kinds={}",
            skill.skill_id,
            skill.source_id,
            skill.composed_capability_refs.join(","),
            skill
                .composed_capability_kinds
                .iter()
                .map(pony_protocol::capability_types::CapabilityKind::as_str)
                .collect::<Vec<_>>()
                .join(",")
        ));

        let mut capability_executions = Vec::with_capacity(actions.len());
        let mut failure_layer = None;

        for action in actions {
            let tool_result = if self.tool_surface_policy.is_allowed(&action.tool_call.name) {
                self.tool_executor.execute_with_context(&action.tool_call, context)
            } else {
                crate::agent::tools::error_result(
                    &action.tool_call.name,
                    "tool_not_allowed",
                    format!(
                        "tool_not_allowed: Skill 组合动作 `{}` 不在当前允许的工具面内，已拒绝执行。",
                        action.tool_call.name
                    ),
                    None,
                )
            };
            let capability_failure = if super::stream_support::tool_result_control_outcome_pending(&tool_result) {
                None
            } else {
                tool_result_failure_kind(&tool_result).or_else(|| {
                    if is_out_of_scope_tool_result(&tool_result) {
                        Some(CapabilityFailureKind::OutOfScope)
                    } else if tool_result.status == "ok" {
                        None
                    } else {
                        Some(CapabilityFailureKind::InvocationFailed)
                    }
                })
            };
            if capability_failure.is_some() {
                failure_layer = Some(SkillFailureLayer::UnderlyingCapabilityExecution);
            }
            capability_executions.push(CapabilityToolExecutionResult {
                capability: Some(action.capability),
                tool_call: action.tool_call,
                tool_result,
                failure_kind: capability_failure,
            });
            if failure_layer.is_some() {
                break;
            }
        }

        SkillToolExecutionResult {
            skill: Some(skill),
            capability_executions,
            failure_layer,
        }
    }
}


#[cfg(test)]
mod tool_surface_policy_tests {
    use super::*;
    use crate::agent::runtime::{AgentRuntimeBuilder, ToolSurfacePolicy};
    use serde_json::json;

    #[test]
    fn tool_surface_policy_blocks_disallowed_tool_at_execution_entry() {
        let runtime = AgentRuntimeBuilder::new()
            .tool_surface_policy(ToolSurfacePolicy {
                allowed_tools: Some(vec!["Read".to_string()]),
                denied_tools: vec!["subagent".to_string()],
            })
            .build();

        let call = ToolCall {
            call_id: Some("call-denied-1".to_string()),
            name: "workspace_write_file".to_string(),
            arguments: json!({
                "path": "src/should_not_write.rs",
                "content": "forbidden",
                "description": "test"
            }),
            plan: None,
        };
        let (result, record, _) = runtime
            .execute_registered_tool_call_with_context(&call, &ToolExecutionContext::default());
        assert_ne!(result.status, "ok");
        assert!(
            result.output.contains("tool_not_allowed"),
            "expected tool_not_allowed, got: {}",
            result.output
        );
        assert_eq!(record.failure_kind.as_deref(), Some("tool_not_allowed"));
        assert_eq!(
            record.failure_layer.as_deref(),
            Some("runtime_tool_surface_policy")
        );
    }

    #[test]
    fn tool_surface_policy_filters_surface_tool_definitions() {
        let policy = ToolSurfacePolicy {
            allowed_tools: Some(vec!["Read".to_string(), "Edit".to_string(), "Subagent".to_string()]),
            denied_tools: vec!["subagent".to_string()],
        };
        let mut tools = crate::agent::mcp_config::surface_tool_definitions();
        tools.retain(|tool| policy.is_allowed(tool.name));
        let names: Vec<&str> = tools.iter().map(|t| t.name).collect();
        assert!(names.contains(&"workspace_read_file") || names.contains(&"Read"));
        assert!(!names.contains(&"subagent"));
        assert!(!names.contains(&"Subagent"));
        assert!(!names.contains(&"workspace_write_file"));
    }

    #[test]
    fn phase2_runtime_cancellation_and_budgets_are_enforced() {
        let token = Arc::new(pony_protocol::budget::CancellationToken::new());
        let runtime = AgentRuntimeBuilder::new()
            .turn_cancellation(Some(Arc::clone(&token)))
            .max_tool_followups(Some(7))
            .max_tokens(Some(1000))
            .build();

        assert!(!runtime.is_turn_cancelled());
        token.cancel();
        assert!(runtime.is_turn_cancelled());
        assert_eq!(runtime.effective_max_tool_followups(), 7);

        let below = crate::agent::provider::TokenUsage {
            input_tokens: Some(400),
            output_tokens: Some(200),
            total_tokens: Some(600),
            cache_hit_input_tokens: None,
            cache_hit_source: None,
            reasoning_tokens: None,
            cache_creation_input_tokens: None,
            origin: None,
        };
        assert_eq!(runtime.token_budget_exceeded(Some(&below)), None);

        let over = crate::agent::provider::TokenUsage {
            input_tokens: Some(800),
            output_tokens: Some(300),
            total_tokens: Some(1100),
            cache_hit_input_tokens: None,
            cache_hit_source: None,
            reasoning_tokens: None,
            cache_creation_input_tokens: None,
            origin: None,
        };
        assert_eq!(runtime.token_budget_exceeded(Some(&over)), Some((1100, 1000)));
    }

    #[test]
    fn tool_surface_policy_blocks_disallowed_child_inside_workspace_batch() {
        let runtime = AgentRuntimeBuilder::new()
            .tool_surface_policy(ToolSurfacePolicy {
                allowed_tools: Some(vec!["BatchExecute".to_string(), "Read".to_string()]),
                denied_tools: vec!["write".to_string()],
            })
            .build();

        let call = ToolCall {
            call_id: Some("call-batch-1".to_string()),
            name: "workspace_batch".to_string(),
            arguments: json!({
                "calls": [
                    { "tool": "workspace_write_file", "arguments": { "path": "a.txt", "content": "x", "description": "x" } }
                ]
            }),
            plan: None,
        };
        let (result, record, _) = runtime
            .execute_registered_tool_call_with_context(&call, &ToolExecutionContext::default());
        assert_ne!(result.status, "ok");
        assert!(result.output.contains("tool_not_allowed"), "got: {}", result.output);
        assert_eq!(record.failure_kind.as_deref(), Some("tool_not_allowed"));
    }
}
