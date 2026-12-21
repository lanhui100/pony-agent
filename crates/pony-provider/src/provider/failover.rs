use super::{
    cooldown_key_for, provider_log, Duration, Instant, ProviderDecision, ProviderManager,
    ProviderRequest, ResolvedProviderSelection, ToolDefinition, FAILOVER_BUDGET_MS,
    MAX_FAILOVER_HOPS,
};

impl ProviderManager {
    /// 构建指向候选 provider 的单跳执行器与对齐后的请求副本（重写 `model` 并收紧 `max_output_tokens`）。
    pub(super) fn build_failover_hop(
        &self,
        candidate: &ResolvedProviderSelection,
        request: &ProviderRequest,
        deadline: Option<Instant>,
    ) -> (ProviderManager, ProviderRequest) {
        let mut hop_manager = ProviderManager::new(candidate.clone()).with_policy(self.policy.clone());
        if let Some(dl) = deadline {
            hop_manager = hop_manager.with_attempt_deadline(dl);
        } else {
            hop_manager = hop_manager.with_aggregate_sync_deadline();
        }
        if let Some(reg) = &self.cooldown_registry {
            hop_manager = hop_manager.with_cooldown_registry(std::sync::Arc::clone(reg));
        }
        let mut hop_request = request.clone();
        let candidate_model = candidate.model.trim();
        if !candidate_model.is_empty() {
            hop_request.model = candidate_model.to_string();
        }
        if candidate.max_output_tokens > 0 {
            hop_request.max_output_tokens = if hop_request.max_output_tokens == 0 {
                candidate.max_output_tokens
            } else {
                hop_request.max_output_tokens.min(candidate.max_output_tokens)
            };
        }
        (hop_manager, hop_request)
    }

    /// 会话级粘性路由命中检测：若当前会话已因主模型故障转移而钉住健康备用模型，
    /// 直接复用该备用模型以保持 KV Cache 前缀热态，避免主备乒乓震荡。
    pub(super) fn pinned_session_target<'a>(
        &self,
        request: &'a ProviderRequest,
    ) -> Option<(&'a str, ResolvedProviderSelection)> {
        let cache_key = request
            .observation
            .prompt_cache_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())?;
        let target = self.cooldown_registry().pinned_session_failover(
            cache_key,
            &self.config,
            self.failover.as_ref(),
        )?;
        Some((cache_key, target))
    }

    /// 尝试走已钉住的会话粘性目标（同步路径）：
    /// - 命中并成功：刷新滑动 TTL，直接返回 `Some(Ok(decision))`；
    /// - 命中但失败：解除钉住，若属不可换手错误（如 400）则直接返回 `Some(Err(...))`，
    ///   否则返回 `None` 交由主链与剩余候选接力。
    pub(super) fn try_pinned_session_decide_with_tools(
        &self,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
    ) -> Option<(Result<ProviderDecision, String>, Option<String>)> {
        let (cache_key, pinned) = self.pinned_session_target(request)?;
        let (hop_manager, hop_request) = self.build_failover_hop(&pinned, request, None);
        let (result, raw_error) = hop_manager.decide_with_tools_single_hop(&hop_request, tools);
        match result {
            Ok(mut decision) => {
                self.cooldown_registry()
                    .pin_session_failover(cache_key, &self.config, &pinned);
                if !hop_request.model.trim().is_empty() {
                    decision.served_model = Some(hop_request.model);
                }
                pony_observability::otel::log::log_json_with_fields(
                    "info",
                    "provider_failover_sticky_hit",
                    None,
                    &[
                        ("primary_provider", serde_json::json!(self.config.provider_name)),
                        ("primary_model", serde_json::json!(self.config.model)),
                        ("sticky_provider", serde_json::json!(pinned.provider_name)),
                        ("sticky_model", serde_json::json!(pinned.model)),
                    ],
                );
                Some((Ok(decision), None))
            }
            Err(detail) => {
                self.cooldown_registry()
                    .clear_session_failover(cache_key, &self.config);
                let verdict_source = raw_error.as_deref().unwrap_or(detail.as_str());
                if !crate::retry::failover_eligible(verdict_source) {
                    return Some((Err(raw_error.unwrap_or(detail)), None));
                }
                Some((Err(detail), Some(cooldown_key_for(&pinned))))
            }
        }
    }

    /// PA-172 §3.3 F-a..F-h：有界换手编排（**只在 `decide_with_tools` 之后调用**）。
    ///
    /// 返回最后一次真实失败（G4：任何路径都不得把失败改写成成功）。
    /// 换手成功且请求携带 `prompt_cache_key` 时，写入会话级粘性钉住（防主备乒乓）。
    pub(super) fn failover_decide_with_tools(
        &self,
        primary_detail: String,
        primary_raw: Option<String>,
        request: &ProviderRequest,
        tools: &[ToolDefinition],
        skip_candidate_key: Option<&str>,
        sticky_failure_error: Option<&str>,
    ) -> Result<ProviderDecision, String> {
        let Some(chain) = self.failover.as_ref() else {
            return Err(primary_raw.unwrap_or(primary_detail));
        };
        let verbatim = |detail: String| primary_raw.clone().unwrap_or(detail);
        if self.config.api_key.is_none() {
            return Err(verbatim(primary_detail));
        }
        let verdict_source = primary_raw.as_deref().unwrap_or(primary_detail.as_str());
        if !crate::retry::failover_eligible(verdict_source) {
            return Err(verbatim(primary_detail));
        }
        let primary_error = primary_detail;
        let budget_started = Instant::now();
        let deadline = budget_started + Duration::from_millis(FAILOVER_BUDGET_MS);
        let mut last_error = primary_error;
        let mut hops = 0usize;
        let mut attempted: Vec<String> = vec![self.config.provider_name.clone()];
        for candidate in &chain.selections {
            if hops >= MAX_FAILOVER_HOPS {
                break;
            }
            let candidate_key = cooldown_key_for(candidate);
            if skip_candidate_key.is_some_and(|skip| skip == candidate_key) {
                pony_observability::otel::log::log_json_with_fields(
                    "warn",
                    "provider_failover_skipped_failed_sticky",
                    None,
                    &[
                        ("provider_name", serde_json::json!(candidate.provider_name)),
                        ("model", serde_json::json!(candidate.model)),
                        ("hop", serde_json::json!(hops + 1)),
                    ],
                );
                continue;
            }
            if let Some(remaining) = self.cooldown_registry().remaining(&candidate_key) {
                pony_observability::otel::log::log_json_with_fields(
                    "warn",
                    "provider_failover_skipped_cooldown",
                    None,
                    &[
                        ("provider_name", serde_json::json!(candidate.provider_name)),
                        ("model", serde_json::json!(candidate.model)),
                        ("remaining_ms", serde_json::json!(u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX))),
                        ("hop", serde_json::json!(hops + 1)),
                    ],
                );
                continue;
            }
            if deadline.saturating_duration_since(Instant::now()).is_zero() {
                break;
            }
            hops += 1;
            pony_observability::otel::log::log_json_with_fields(
                "warn",
                "provider_failover_switched",
                None,
                &[
                    ("from_provider", serde_json::json!(self.config.provider_name)),
                    ("to_provider", serde_json::json!(candidate.provider_name)),
                    (
                        "error_class",
                        serde_json::json!(crate::retry::classify_error_class(&last_error)),
                    ),
                    ("hop", serde_json::json!(hops)),
                    (
                        "elapsed_ms",
                        serde_json::json!(
                            u64::try_from(budget_started.elapsed().as_millis()).unwrap_or(u64::MAX)
                        ),
                    ),
                ],
            );
            let (hop_manager, hop_request) =
                self.build_failover_hop(candidate, request, Some(deadline));
            match hop_manager.decide_with_tools_single_hop(&hop_request, tools).0 {
                Ok(mut decision) => {
                    if !hop_request.model.trim().is_empty() {
                        decision.served_model = Some(hop_request.model);
                    }
                    if let Some(cache_key) = request
                        .observation
                        .prompt_cache_key
                        .as_deref()
                        .map(str::trim)
                        .filter(|k| !k.is_empty())
                    {
                        self.cooldown_registry()
                            .pin_session_failover(cache_key, &self.config, candidate);
                    }
                    provider_log(format!(
                        "decision:failover-success hop={} from={} to={}",
                        hops, self.config.provider_name, candidate.provider_name
                    ));
                    return Ok(decision);
                }
                Err(error) => {
                    last_error = error;
                    attempted.push(candidate.provider_name.clone());
                }
            }
        }
        if hops == 0 {
            if let Some(sticky_err) = sticky_failure_error {
                return Err(format!("{last_error}; sticky_backup_error={sticky_err}"));
            }
            return Err(last_error);
        }
        pony_observability::otel::log::log_json_with_fields(
            "warn",
            "provider_failover_exhausted",
            None,
            &[
                ("hops", serde_json::json!(hops)),
                (
                    "last_error_class",
                    serde_json::json!(crate::retry::classify_error_class(&last_error)),
                ),
                ("attempted_providers", serde_json::json!(attempted)),
            ],
        );
        Err(crate::retry::append_failover_exhausted_marker(
            &last_error, hops,
        ))
    }
}
