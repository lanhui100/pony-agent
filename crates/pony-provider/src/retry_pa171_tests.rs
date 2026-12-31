use super::*;

// ── PA-171 C3：限流/配额分类与冷却窗口（单一出口） ──────────────────────────────

#[test]
fn pa171_classify_error_class_follows_frozen_priority() {
    // C3-S1 优先级：quota → rate_limited → timeout → auth → network → bad_request → other。
    assert_eq!(
        classify_error_class("{\"error\":{\"type\":\"exceeded_current_quota_error\"}}"),
        "quota"
    );
    assert_eq!(
        classify_error_class("HTTP 429 quota exceeded for org"),
        "quota",
        "quota 优先级高于 rate_limited（C3-S1 冻结顺序）"
    );
    assert_eq!(classify_error_class("HTTP 429 Too Many Requests"), "rate_limited");
    assert_eq!(
        classify_error_class("调用 provider 失败：operation timed out after 45002ms"),
        "timeout"
    );
    assert_eq!(classify_error_class("provider 返回错误状态：401 Unauthorized"), "auth");
    assert_eq!(classify_error_class("connection reset by peer"), "network");
    assert_eq!(classify_error_class("HTTP 400 Bad Request"), "bad_request");
    assert_eq!(classify_error_class("boom: unexpected local invariant violation"), "other");
    // 冷却类别判据复用同一分类器。
    assert!(is_rate_limit_cooldown_error("HTTP 429 Too Many Requests"));
    assert!(is_rate_limit_cooldown_error("monthly quota exhausted"));
    assert!(!is_rate_limit_cooldown_error("operation timed out"));
    assert!(!is_rate_limit_cooldown_error("HTTP 503 Service Unavailable"));
}

#[test]
fn pa171_retry_after_marker_round_trips_and_drives_window() {
    let base = "provider 返回错误状态：429 Too Many Requests；响应正文：slow down";
    let with_marker = append_retry_after_marker(base, 3600);
    assert!(with_marker.contains(RETRY_AFTER_MARKER));
    assert_eq!(append_retry_after_marker(&with_marker, 60), with_marker, "幂等");
    assert_eq!(parse_retry_after_marker(&with_marker), Some(3600));
    assert_eq!(parse_retry_after_marker(base), None);
    assert_eq!(
        rate_limit_window_ms(&with_marker, (0, 0)),
        Some(3_600_000),
        "Retry-After 后缀是窗口的第一来源"
    );
    assert_eq!(
        rate_limit_recovery_hint(&with_marker).as_deref(),
        Some("预计 3600s 后恢复")
    );
}

#[test]
fn pa171_l3b_retry_after_marker_and_auth_are_body_proof() {
    // A3：正文里的同名 token 既不得短路权威头值写入，也不得被解析成窗口。
    let poisoned = "provider 返回错误状态：429 Too Many Requests；耗时=4031ms；响应正文：{\"note\":\"retry_after=999999\"}";
    let error = append_retry_after_marker(poisoned, 60);
    assert!(
        error.contains("retry_after=60"),
        "权威头值必须写进文本：{error}"
    );
    assert_eq!(parse_retry_after_marker(&error), Some(60));
    assert_eq!(rate_limit_window_ms(&error, (0, 0)), Some(60_000));
    assert_eq!(
        rate_limit_recovery_hint(&error).as_deref(),
        Some("预计 60s 后恢复")
    );
    assert_eq!(
        parse_retry_after_marker("无头；响应正文：retry_after=999999"),
        None,
        "正文段不得参与 marker 解析"
    );

    // A1：auth 只看头部段 + 词边界，不得被耗时数字或正文措辞劫持。
    for probe in [
        "provider 返回错误状态：429 Too Many Requests；耗时=4031ms；响应正文：{}",
        "provider 返回错误状态：429 Too Many Requests；耗时=401ms；响应正文：{}",
        "provider 返回错误状态：429 Too Many Requests；耗时=18ms；响应正文：for this api key",
    ] {
        assert!(!is_auth_error(probe), "429 不得被误判 auth：{probe}");
    }
    // A2 反向钉子：真 auth 仍判 auth（状态行 401/403 与措辞，词边界）。
    assert!(is_auth_error(
        "provider 返回错误状态：401 Unauthorized；响应正文：{\"message\":\"invalid api key\"}"
    ));
    assert!(is_auth_error(
        "provider 返回错误状态：403 Forbidden；耗时=4ms；响应正文：{}"
    ));
    assert!(!is_auth_error("provider 返回错误状态：503 Service Unavailable"));
}

#[test]
fn pa171_l3b_cooldown_active_marker_round_trips() {
    let plain = "provider 处于限流冷却中（quota）";
    assert!(!is_cooldown_active_error(plain));
    let marked = append_cooldown_active_marker(plain);
    assert!(is_cooldown_active_error(&marked));
    assert_eq!(append_cooldown_active_marker(&marked), marked, "幂等");
    assert!(marked.contains(COOLDOWN_ACTIVE_MARKER));
}

#[test]
fn pa171_utc_reset_hint_is_parsed_and_bounded_by_next_occurrence() {
    let text = "{\"error\":{\"type\":\"exceeded_current_quota_error\",\"message\":\"You've reached your 5-hour usage limit, resets at 06:01 UTC\"}}";
    // 05:00 UTC ⇒ 61 分钟；06:01/07:00 UTC（复位时刻已到/已过）⇒ 60s 软窗口，
    // **不得**跨日回绕成 ~24h（否则被 6h 上界截断 ⇒ 连续 6h 全短路）。
    println!(
        "[L3-A UTC] now=05:00 -> {:?}, now=06:01 -> {:?}, now=07:00 -> {:?}",
        rate_limit_window_ms(text, (5, 0)),
        rate_limit_window_ms(text, (6, 1)),
        rate_limit_window_ms(text, (7, 0))
    );
    assert_eq!(rate_limit_window_ms(text, (5, 0)), Some(61 * 60_000));
    assert_eq!(rate_limit_window_ms(text, (6, 1)), Some(60_000));
    assert_eq!(rate_limit_window_ms(text, (7, 0)), Some(60_000));
    assert!(
        rate_limit_window_ms(text, (23, 59)).unwrap_or(u64::MAX) <= 60_000,
        "复位时刻已过必须返回 ≤60s 软窗口，不得 ≥6h"
    );
    assert_eq!(
        rate_limit_recovery_hint(text).as_deref(),
        Some("预计 06:01 UTC 恢复")
    );
    assert_eq!(rate_limit_window_ms("no window marker here", (5, 0)), None);
}
