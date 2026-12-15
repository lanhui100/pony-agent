//! 退避窗口封顶、Always 档位与 RetryNotifier 真实延迟的回归测试（从 `retry.rs` 外移，守住单文件规模棘轮）。

use super::*;

#[test]
fn decide_aborts_when_window_exceeds_single_wait_cap_using_raw_value() {
    let policy = ProviderRetryPolicy::new(BackoffConfig {
        initial_delay_ms: 500,
        multiplier: 2.0,
        max_delay_ms: 8_000,
        max_retries: 3,
        total_budget_ms: 20 * 60 * 1_000,
        jitter_kind: JitterKind::None,
    });
    let failure = FailureKind::TransientRetryable {
        details: "503".to_string(),
    };
    let budget = RetryBudget::new(3, 20 * 60 * 1_000);
    let ra = RetryAfter {
        seconds: Some(30 * 60),
    };
    let decision = policy.decide(&failure, &budget, 1, Some(&ra), StreamState::NoDelta);
    match decision {
        RetryDecision::Abort { reason } => {
            assert!(
                reason.contains("1800000"),
                "诊断必须报原始窗口 30min=1800000ms（不得被截成 600000），实际={reason}"
            );
        }
        other => panic!("超单次等待封顶必须 Abort，实际={other:?}"),
    }
}

#[test]
fn always_mode_window_only_raises_never_lowers_curve() {
    let policy = ProviderRetryPolicy::new(BackoffConfig {
        initial_delay_ms: 20_000,
        multiplier: 2.0,
        max_delay_ms: 40_000,
        max_retries: 2,
        total_budget_ms: 90_000,
        jitter_kind: JitterKind::None,
    })
    .with_mode(RetryMode::Always);
    let failure = FailureKind::TransientRetryable {
        details: "503".to_string(),
    };
    let budget = RetryBudget::new(2, 90_000);
    let ra = RetryAfter { seconds: Some(1) };
    let decision = policy.decide(&failure, &budget, 1, Some(&ra), StreamState::NoDelta);
    match decision {
        RetryDecision::Retry { delay_ms } => {
            assert_eq!(
                delay_ms, 20_000,
                "短窗口不得把已抬起的 20s 曲线压回 1s"
            );
        }
        other => panic!("Always 必须 Retry，实际={other:?}"),
    }
}

#[test]
fn retry_notice_reports_actual_delay_not_recomputed_curve() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    let seen = Arc::new(AtomicU64::new(u64::MAX));
    let seen_for_observer = Arc::clone(&seen);
    let _guard = install_retry_observer(Box::new(move |notice: &RetryNotice| {
        seen_for_observer.store(notice.delay_ms, Ordering::SeqCst);
    }));

    let notifier = RetryNotifier::new("followup_sync", "followup");
    let config = BackoffConfig::default();
    notifier.notify(1, &config, "provider 返回错误状态：503；retry_after=90", 90_000);

    assert_eq!(
        seen.load(Ordering::SeqCst),
        90_000,
        "通知里的 delay_ms 必须是真实退避值（90s），不得自算成曲线 500ms"
    );
}

/// B1797239629080：`ensure_not_cooling()` 产出的冷却短路文案（`rate_limited` 与 `quota`）
/// 必须命中 `classify_error_class` / `failover_eligible` / `is_rate_limit_cooldown_error`，
/// 同时保持 `ProviderRetryPolicy::classify` 为 NonRetryable（不触发单跳重试）。
#[test]
fn b1797239629080_cooldown_short_circuit_errors_are_failover_eligible() {
    let policy = ProviderRetryPolicy::new(BackoffConfig::default());

    let rate_limited_err = append_cooldown_marker(
        "provider primary-demo 处于限流冷却中（rate_limited），预计 60s 后恢复；本次未发起请求；retry_after=60",
        CooldownMarkerSource::ShortCircuit,
    );
    assert!(rate_limited_err.contains("provider_cooldown_active=short_circuit"));
    assert_eq!(classify_error_class(&rate_limited_err), "rate_limited");
    assert!(
        failover_eligible(&rate_limited_err),
        "rate_limited cooldown short-circuit must be failover_eligible"
    );
    assert!(is_rate_limit_cooldown_error(&rate_limited_err));
    assert!(is_rate_limit_error(&rate_limited_err));
    assert!(
        !policy.classify(&rate_limited_err).is_retryable(),
        "cooldown short-circuit must remain NonRetryable in classify()"
    );

    let quota_err = append_cooldown_marker(
        "provider primary-demo 处于限流冷却中（quota），预计 120s 后恢复；本次未发起请求；retry_after=120",
        CooldownMarkerSource::ShortCircuit,
    );
    assert_eq!(classify_error_class(&quota_err), "quota");
    assert!(
        failover_eligible(&quota_err),
        "quota cooldown short-circuit must be failover_eligible"
    );
    assert!(is_rate_limit_cooldown_error(&quota_err));
    assert!(
        !policy.classify(&quota_err).is_retryable(),
        "quota cooldown short-circuit must remain NonRetryable in classify()"
    );
}
