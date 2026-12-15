use super::{preview_text, provider_log};
use crate::config::UpstreamPolicy;
use crate::retry::{
    compute_delay, is_rate_limit_error, BackoffConfig, JitterKind, ProviderRetryPolicy,
    RetryBudget, RetryDecision, SingleHopRetryReport, Sleeper, StdThreadSleeper, StreamState,
};
use std::time::{Duration, Instant};

pub(super) fn provider_status_error(
    status: reqwest::StatusCode,
    elapsed_ms: u128,
    body: &str,
    retry_after: Option<&str>,
) -> String {
    // B139：状态码结构化留痕（唯一写入点）——per-call 记录据此把配额抖动样本筛出来。
    pony_protocol::telemetry::record_upstream_status(status.as_u16());
    let base = format!("provider 返回错误状态：{status}；耗时={elapsed_ms}ms；响应正文：{body}");
    match retry_after.and_then(parse_retry_after_header_seconds) {
        Some(secs) => crate::retry::append_retry_after_marker(&base, secs),
        None => base,
    }
}

/// `Retry-After` 头只接受秒数形态（HTTP-date 形态推迟，不影响冷却默认窗口）。
pub(super) fn parse_retry_after_header_seconds(value: &str) -> Option<u64> {
    value.trim().parse::<u64>().ok()
}

/// PA-171 C3-P1：`Retry-After` 必须在 `response.text()` **之前**读取（text 消费响应体）。
pub(super) fn response_retry_after_header(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

pub(super) fn extract_provider_error_detail(err: &str) -> String {
    // 透传错误响应正文给前端，由前端根据 JSON 结构自适应展示
    if let Some(body_start) = err.find("响应正文：") {
        let body = &err[body_start + "响应正文：".len()..];
        return preview_text(body, 400);
    }
    preview_text(err, 240)
}

pub use pony_protocol::dsml::{display_dsml_protocol_text, sanitize_dsml_protocol_text, strip_dsml_protocol_text};


/// PA-100/PA-171/B1797239095876：重试作用域。rate-limit 长退避只对 followup 生效——对话首跳
/// （decision/decision_stream）命中限流/配额时默认**首跳即 Abort**（C3-P2：0 次 sleep，
/// 冷却由 HTTP 出口登记），但命中显式短窗口 429（`entered` 且 `Retry-After <= 30s` 且装得进
/// 剩余预算）时与 followup 同口径等过冷却后重试；非限流瞬时错误仍走短退避快败进既有 fallback，
/// 避免用户在看到任何输出前先白等一分钟。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProviderRetryScope {
    Decision,
    Followup,
}

/// 基线默认包装（未注入策略的调用点/既有单测保持 `UpstreamPolicy::default()` 语义）。
#[cfg(test)]
pub(super) fn provider_timeout_backoff_config() -> BackoffConfig {
    UpstreamPolicy::default().short_backoff_config()
}

/// rate-limit 专用调度（仅 Followup 作用域）：两次重试 sleep 20s→40s（budget 90s），
/// 覆盖分钟级 TPM 窗口的大部分。切换到该配置时重建 RetryBudget 并结转 elapsed_ms，
/// 指数基数以切换点为基准重置（见 retry_provider_scoped_with_sleeper）。
/// 口径说明（PA-100 code-review A P2-1）：budget 只计 sleep 时间（record_attempt），
/// 不含每次请求自身的执行耗时；最坏 wall-clock = 60s sleep + 各次 followup 的
/// provider 超时耗时，且同步路径无取消通道（既有限制）。
pub(super) fn provider_rate_limit_backoff_config() -> BackoffConfig {
    BackoffConfig {
        max_retries: 2,
        initial_delay_ms: 20_000,
        multiplier: 2.0,
        max_delay_ms: 40_000,
        total_budget_ms: 90_000,
        jitter_kind: JitterKind::None,
    }
}

#[cfg(test)]
pub(super) fn retry_provider_timeout<T, F>(label: &str, operation: F) -> Result<T, String>
where
    F: FnMut() -> Result<T, String>,
{
    retry_provider_timeout_with_policy(label, &UpstreamPolicy::default(), operation)
}

/// PA-172 §2.1：策略驱动的 decision 作用域重试（`ProviderManager` 内部唯一入口）。
///
/// 生产路径已改为 [`retry_provider_decision_stream_with_policy`]（带可见增量守卫，
/// B1795488338107 评审 B1）；本包装仅保留给既有单测的调度断言（无 hint 语义）。
#[cfg(test)]
pub(super) fn retry_provider_timeout_with_policy<T, F>(
    label: &str,
    policy: &UpstreamPolicy,
    operation: F,
) -> Result<T, String>
where
    F: FnMut() -> Result<T, String>,
{
    retry_provider_scoped_with_sleeper_and_config(
        label,
        ProviderRetryScope::Decision,
        policy.short_backoff_config(),
        policy.retry_mode,
        operation,
        &StdThreadSleeper,
        None,
    )
}

/// B1795488338107 评审 B1：带 `no_more_retries_hint` 的 decision 流式重试包装。
///
/// 决策流式臂此前传 `None`（`decide_with_tools_stream_bounded`），意味着「已向调用方
/// 发出可见文本增量」这一既成事实对重试循环不可见——断流后重试会把半截增量与新
/// attempt 的输出重复上屏。与 followup 流式臂同一接线方式（不新增调度语义）。
pub(super) fn retry_provider_decision_stream_with_policy<T, F>(
    label: &str,
    policy: &UpstreamPolicy,
    operation: F,
    no_more_retries_hint: &dyn Fn() -> bool,
) -> Result<T, String>
where
    F: FnMut() -> Result<T, String>,
{
    retry_provider_scoped_with_sleeper_and_config(
        label,
        ProviderRetryScope::Decision,
        policy.short_backoff_config(),
        policy.retry_mode,
        operation,
        &StdThreadSleeper,
        Some(no_more_retries_hint),
    )
}

/// PA-174 F2：把单次退避 sleep 夹到**注入的聚合 deadline** 剩余预算内。
///
/// 背景：聚合 deadline 若只参与「每次 attempt 的 HTTP 超时」，最后一段退避（最长 8s）仍会
/// 整段睡过 deadline，同步调用总墙钟被拖长（Test Agent 实测 8600ms 预算 → 11.77s 墙钟）。
/// 截断到 `min(delay, remaining)` 后，下一次 attempt 在发请求前即命中既有
/// 「剩余=0 ⇒ 不可重试 Abort」路径收尾。
///
/// `deadline == None` ⇒ 与 [`StdThreadSleeper`] **逐字等价**（既有调用点零变化）。
pub(super) struct DeadlineSleeper {
    deadline: Option<Instant>,
}

impl Sleeper for DeadlineSleeper {
    fn sleep(
        &self,
        duration: Duration,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(), crate::retry::Cancelled> {
        let bounded = match self.deadline {
            Some(deadline) => duration.min(deadline.saturating_duration_since(Instant::now())),
            None => duration,
        };
        StdThreadSleeper.sleep(bounded, cancelled)
    }
}

/// PA-174 F2：decision 作用域的 deadline 版包装（`deadline=None` 等价既有包装）。
pub(super) fn retry_provider_timeout_with_policy_deadline<T, F>(
    label: &str,
    policy: &UpstreamPolicy,
    deadline: Option<Instant>,
    operation: F,
) -> Result<T, String>
where
    F: FnMut() -> Result<T, String>,
{
    retry_provider_scoped_with_sleeper_and_config(
        label,
        ProviderRetryScope::Decision,
        policy.short_backoff_config(),
        policy.retry_mode,
        operation,
        &DeadlineSleeper { deadline },
        None,
    )
}

/// PA-174 F2：followup 作用域的 deadline 版包装（`deadline=None` 等价 PA-172 的无 deadline 语义）。
///
/// 无 deadline 的旧包装 `retry_provider_followup_timeout_with_policy` 已随 PA-174 的
/// 「所有同步入口都必须带聚合预算」收口而删除（调用点全部改为传 `deadline`）。
pub(super) fn retry_provider_followup_timeout_with_policy_deadline<T, F>(
    label: &str,
    policy: &UpstreamPolicy,
    deadline: Option<Instant>,
    operation: F,
) -> Result<T, String>
where
    F: FnMut() -> Result<T, String>,
{
    retry_provider_scoped_with_sleeper_and_config(
        label,
        ProviderRetryScope::Followup,
        policy.short_backoff_config(),
        policy.retry_mode,
        operation,
        &DeadlineSleeper { deadline },
        None,
    )
}

/// 流式 followup 专用包装（PA-100 code-review B P1-2）：`no_more_retries_hint`
/// 返回 true 表示本次流已向调用方发出增量、任何后续重试都必然失败——循环在
/// sleep 前立即放弃，且禁止切换 rate-limit 长退避。否则"增量已发出后撞限流"
/// 会白睡 20s+40s，再经 sync fallback 又是 60s，单工具跳不可取消阻塞 >2 分钟。
/// PA-172 §2.1：策略驱动的流式 followup 重试（`ProviderManager` 内部唯一入口）。
pub(super) fn retry_provider_followup_stream_timeout_with_policy<T, F>(
    label: &str,
    policy: &UpstreamPolicy,
    operation: F,
    no_more_retries_hint: &dyn Fn() -> bool,
) -> Result<T, String>
where
    F: FnMut() -> Result<T, String>,
{
    retry_provider_scoped_with_sleeper_and_config(
        label,
        ProviderRetryScope::Followup,
        policy.short_backoff_config(),
        policy.retry_mode,
        operation,
        &StdThreadSleeper,
        Some(no_more_retries_hint),
    )
}

#[cfg(test)]
pub(super) fn retry_provider_scoped_with_sleeper<T, F>(
    label: &str,
    scope: ProviderRetryScope,
    operation: F,
    sleeper: &dyn Sleeper,
    no_retry_hint: Option<&dyn Fn() -> bool>,
) -> Result<T, String>
where
    F: FnMut() -> Result<T, String>,
{
    retry_provider_scoped_with_sleeper_and_config(
        label,
        scope,
        provider_timeout_backoff_config(),
        crate::retry::RetryMode::Normal,
        operation,
        sleeper,
        no_retry_hint,
    )
}

/// PA-172 §2.1：策略驱动版重试（配置由调用方给出；其余调度语义与旧入口逐字一致）。
pub(super) fn retry_provider_scoped_with_sleeper_and_config<T, F>(
    label: &str,
    scope: ProviderRetryScope,
    config: BackoffConfig,
    mode: crate::retry::RetryMode,
    operation: F,
    sleeper: &dyn Sleeper,
    no_retry_hint: Option<&dyn Fn() -> bool>,
) -> Result<T, String>
where
    F: FnMut() -> Result<T, String>,
{
    // T2-B：旧入口委托带报告版本并丢弃报告，生产行为（重试/退避/日志/返回）零变。
    retry_provider_scoped_with_report_config(
        label,
        scope,
        config,
        mode,
        operation,
        sleeper,
        no_retry_hint,
    )
    .0
}

/// T2-B：单跳重试 + 观测报告。调度语义与旧函数完全一致，仅额外累计报告字段：
///
/// - `attempts_total` = `operation` 调用次数（含最终成功的一次）；
/// - `slept_ms` = sleep-only 累计（成功执行的 sleep 之和，不含请求自身耗时）；
/// - `switched_to_rl` = 本跳内是否切换过 rate-limit 长退避；
/// - `exhausted_reason` = 终态 `budget.exhausted_reason()`。
#[cfg(test)]
pub(super) fn retry_provider_scoped_with_report<T, F>(
    label: &str,
    scope: ProviderRetryScope,
    operation: F,
    sleeper: &dyn Sleeper,
    no_retry_hint: Option<&dyn Fn() -> bool>,
) -> (Result<T, String>, SingleHopRetryReport)
where
    F: FnMut() -> Result<T, String>,
{
    retry_provider_scoped_with_report_config(
        label,
        scope,
        provider_timeout_backoff_config(),
        crate::retry::RetryMode::Normal,
        operation,
        sleeper,
        no_retry_hint,
    )
}

/// B1795506800001 / B1797239095876：**短窗口 429 的预算内等待**准入判定（唯一处）。
///
/// 准入必须**同时**满足（任一不满足 ⇒ 维持既有冷却短路 Abort）：
/// `Decision` 或 `Followup` 作用域 + `entered` 来源（`short_circuit` 绝不等待）+ `rate_limited`
/// + `0 < Retry-After <= SHORT_429_WAIT_MAX_MS` + `window + 抖动余量` 装得进剩余预算
/// + 本跳等待次数未超上限。
pub(super) fn eligible_short_429_wait_ms(
    scope: ProviderRetryScope,
    err: &str,
    short_429_waits: u32,
    budget: &RetryBudget,
) -> Option<u64> {
    if budget.is_exhausted()
        || !matches!(
            scope,
            ProviderRetryScope::Decision | ProviderRetryScope::Followup
        )
        || crate::retry::cooldown_marker_source(err)
            != Some(crate::retry::CooldownMarkerSource::Entered)
        || crate::retry::classify_error_class(err) != "rate_limited"
        || short_429_waits >= crate::retry::SHORT_429_MAX_WAITS
    {
        return None;
    }
    crate::retry::parse_retry_after_marker(err)
        .map(|secs| secs.saturating_mul(1_000))
        .filter(|window| *window > 0 && *window <= crate::retry::SHORT_429_WAIT_MAX_MS)
        .map(|window| window + crate::retry::COOLDOWN_EXPIRY_SLACK_MS)
        .filter(|wait| *wait <= budget.total_budget_ms.saturating_sub(budget.elapsed_ms))
}

pub(super) struct ScopedRetryDecisionCtx<'a> {
    attempts_total: u32,
    budget: &'a mut RetryBudget,
    active_config: &'a mut BackoffConfig,
    rl_active: &'a mut bool,
    attempt: &'a mut u32,
    retry_notify: &'a crate::retry::RetryNotifier,
}

/// 单次失败的退避判决：按需切换 RL 曲线并调用 `decide`，返回下一次 sleep 毫秒数（`None` 表示 Abort）。
pub(super) fn decide_scoped_retry_next_delay(
    label: &str,
    scope: ProviderRetryScope,
    mode: crate::retry::RetryMode,
    err: &str,
    failure: &crate::retry::FailureKind,
    ctx: &mut ScopedRetryDecisionCtx<'_>,
) -> Option<u64> {
    let use_rate_limit =
        scope == ProviderRetryScope::Followup && failure.is_retryable() && is_rate_limit_error(err);
    let retry_after = if failure.is_retryable() {
        crate::retry::retry_after_from_error(err)
    } else {
        None
    };

    if use_rate_limit && !*ctx.rl_active {
        *ctx.rl_active = true;
        *ctx.active_config = provider_rate_limit_backoff_config();
        let mut carried =
            RetryBudget::new(ctx.active_config.max_retries, ctx.active_config.total_budget_ms);
        carried.elapsed_ms = ctx.budget.elapsed_ms;
        *ctx.budget = carried;
        *ctx.attempt = 1;
        let rl_policy = ProviderRetryPolicy::new(*ctx.active_config).with_mode(mode);
        let decision = rl_policy.decide(
            failure,
            ctx.budget,
            *ctx.attempt,
            retry_after.as_ref(),
            StreamState::NoDelta,
        );
        provider_log(format!(
            "{label}:attempt={} failed class={failure:?} \
             decision={decision:?} scope={scope:?} switch=rate_limit",
            ctx.attempts_total
        ));
        return match decision {
            RetryDecision::Retry { delay_ms } => {
                ctx.retry_notify
                    .notify(ctx.attempts_total, ctx.active_config, err, delay_ms);
                Some(delay_ms)
            }
            _ => None,
        };
    }

    let active_policy = ProviderRetryPolicy::new(*ctx.active_config).with_mode(mode);
    // `decide` 的 `attempt` 是 1-based 下一次尝试序号；`attempt` 在普通分支后自增。
    let decision = active_policy.decide(
        failure,
        ctx.budget,
        ctx.attempt.saturating_add(1),
        retry_after.as_ref(),
        StreamState::NoDelta,
    );
    provider_log(format!(
        "{}:attempt={}/{} failed class={:?} decision={:?} scope={:?}",
        label,
        ctx.attempts_total,
        ctx.active_config.max_retries + 1,
        failure,
        decision,
        scope
    ));
    match decision {
        RetryDecision::Retry { delay_ms } => {
            ctx.retry_notify
                .notify(ctx.attempts_total, ctx.active_config, err, delay_ms);
            *ctx.attempt += 1;
            Some(delay_ms)
        }
        _ => None,
    }
}

/// PA-172 §2.1：策略驱动版单跳重试（`base_config` 由调用方给出，其余语义逐字不变）。
pub(super) fn retry_provider_scoped_with_report_config<T, F>(
    label: &str,
    scope: ProviderRetryScope,
    base_config: BackoffConfig,
    mode: crate::retry::RetryMode,
    mut operation: F,
    sleeper: &dyn Sleeper,
    no_retry_hint: Option<&dyn Fn() -> bool>,
) -> (Result<T, String>, SingleHopRetryReport)
where
    F: FnMut() -> Result<T, String>,
{
    let scope_label: &'static str = match scope {
        ProviderRetryScope::Decision => "decision",
        ProviderRetryScope::Followup => "followup",
    };
    let report = |budget: &RetryBudget,
                  attempts_total: u32,
                  slept_ms: u64,
                  switched_to_rl: bool|
     -> SingleHopRetryReport {
        SingleHopRetryReport {
            attempts_total,
            slept_ms,
            switched_to_rl,
            scope: scope_label,
            exhausted_reason: budget.exhausted_reason(),
        }
    };
    let policy = ProviderRetryPolicy::new(base_config).with_mode(mode);
    let mut budget = RetryBudget::new(base_config.max_retries, base_config.total_budget_ms);
    let mut active_config = base_config;
    let mut rl_active = false;
    let mut attempt = 0_u32;
    let mut attempts_total = 0_u32;
    let mut slept_ms = 0_u64;
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    let mut last_failure: Option<String> = None;
    let mut pending_delay_ms: Option<u64> = None;
    let mut short_429_waits = 0_u32;
    let retry_notify = crate::retry::RetryNotifier::new(label, scope_label);

    loop {
        if attempt > 0 {
            if super::http_client::current_http_cancellation_requested() {
                return (
                    Err(format!(
                        "{}: {label}: retry sleep cancelled",
                        super::client::ProviderStreamGuard::CANCELLED_ERROR_CODE
                    )),
                    report(&budget, attempts_total, slept_ms, rl_active),
                );
            }
            if no_retry_hint.is_some_and(|hint| hint()) {
                let terminal =
                    last_failure.unwrap_or_else(|| "retry aborted by caller".to_string());
                return (
                    Err(terminal),
                    report(&budget, attempts_total, slept_ms, rl_active),
                );
            }
            let delay = match pending_delay_ms.take() {
                Some(delay_ms) => Duration::from_millis(delay_ms),
                None => compute_delay(attempt, &active_config, 0.5),
            };
            if sleeper.sleep(delay, &cancelled).is_err()
                || super::http_client::current_http_cancellation_requested()
            {
                return (
                    Err(format!(
                        "{}: {label}: retry sleep cancelled",
                        super::client::ProviderStreamGuard::CANCELLED_ERROR_CODE
                    )),
                    report(&budget, attempts_total, slept_ms, rl_active),
                );
            }
            let slept = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
            budget.record_attempt(slept);
            slept_ms += slept;
            crate::retry::note_provider_attempt_backoff_slept(slept);
            if let Some(last) = last_failure.as_deref() {
                retry_notify.notify_started(attempts_total, &active_config, last);
            }
        }
        let attempt_started_at = Instant::now();
        let attempt_result = operation();
        let attempt_elapsed_ms = u64::try_from(attempt_started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        match attempt_result {
            Ok(value) => {
                crate::retry::note_provider_attempt_succeeded(
                    attempt_started_at,
                    attempt_elapsed_ms,
                );
                return (
                    Ok(value),
                    report(&budget, attempts_total + 1, slept_ms, rl_active),
                );
            }
            Err(err) => {
                attempts_total += 1;
                crate::retry::note_provider_attempt_failed(attempt_elapsed_ms);
                let last_error = extract_provider_error_detail(&err);
                last_failure = Some(err.clone());
                let failure = policy.classify(&err);
                if super::http_client::current_http_cancellation_requested() {
                    return (
                        Err(format!(
                            "{}: {label}: retry aborted by cancellation",
                            super::client::ProviderStreamGuard::CANCELLED_ERROR_CODE
                        )),
                        report(&budget, attempts_total, slept_ms, rl_active),
                    );
                }
                if no_retry_hint.is_some_and(|hint| hint()) {
                    return (
                        Err(last_error),
                        report(&budget, attempts_total, slept_ms, rl_active),
                    );
                }
                let short_429_wait_ms =
                    eligible_short_429_wait_ms(scope, &err, short_429_waits, &budget);
                if crate::retry::is_cooldown_active_error(&err) && short_429_wait_ms.is_none() {
                    return (
                        Err(last_error),
                        report(&budget, attempts_total, slept_ms, rl_active),
                    );
                }
                if let Some(wait_ms) = short_429_wait_ms {
                    short_429_waits += 1;
                    provider_log(format!(
                        "{label}:attempt={attempts_total} cooldown_entered_short_window=true \
                         short_429_wait_ms={wait_ms} waits_used={short_429_waits} \
                         scope={scope:?} wait_then_retry"
                    ));
                    pending_delay_ms = Some(wait_ms);
                    retry_notify.notify(attempts_total, &active_config, &err, wait_ms);
                    attempt += 1;
                    continue;
                }
                if scope == ProviderRetryScope::Decision
                    && crate::retry::is_rate_limit_cooldown_error(&err)
                {
                    return (
                        Err(last_error),
                        report(&budget, attempts_total, slept_ms, rl_active),
                    );
                }
                match decide_scoped_retry_next_delay(
                    label,
                    scope,
                    mode,
                    &err,
                    &failure,
                    &mut ScopedRetryDecisionCtx {
                        attempts_total,
                        budget: &mut budget,
                        active_config: &mut active_config,
                        rl_active: &mut rl_active,
                        attempt: &mut attempt,
                        retry_notify: &retry_notify,
                    },
                ) {
                    Some(delay_ms) => pending_delay_ms = Some(delay_ms),
                    None => {
                        return (
                            Err(last_error),
                            report(&budget, attempts_total, slept_ms, rl_active),
                        );
                    }
                }
            }
        }
    }
}
