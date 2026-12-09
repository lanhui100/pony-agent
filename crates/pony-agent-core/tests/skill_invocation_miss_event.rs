//! L2-T 契约红相（C7）：`skill/invocation_miss` 告警事件的字段、上限、机制区分与单发幂等。
//!
//! 契约来源：`.dev-team/design-skill-invocation.md` §2 D7（+ §6 v3 复核「mechanism 区分」），
//! Lead 裁决：Executor 提供唯一构造点
//! `pony_agent_core::agent::skill_invocation::invocation_miss_event(session_id, turn_id, names, mechanism) -> serde_json::Value`
//! （纯函数，测试可直接调）。
//!
//! ## 断言口径
//! 1. **字段齐全**：`session_id` / `turn_id` / `names` / `mechanism` / `truncated`；
//! 2. **`names` ≤8 且只含已解析技能名**：超限截断到 8 并置 `truncated=true`，不夹带原始 token；
//! 3. **机制可区分**：`mechanism=model_invocation_disabled` 不得被写成 `none`
//!    （否则「模型漏加载」统计被污染）；
//! 4. **同一轮只构造一次**：纯函数确定性 + 事件不含 step/时间戳等逐步变量字段，
//!    `(session_id, turn_id)` 足以作为单发去重键。
//!
//! ## 编译期红
//! 该构造点尚不存在 ⇒ 本 target 编译期红；不得为通过编译而放宽断言。

use serde_json::Value;

use pony_agent_core::agent::skill_invocation::invocation_miss_event;

/// 事件名唯一真源（D7）；若事件体内带名字字段，必须等于它。
const EVENT_NAME: &str = "skill/invocation_miss";

fn object_keys(event: &Value) -> Vec<String> {
    event
        .as_object()
        .unwrap_or_else(|| panic!("事件必须是 JSON 对象，实际 {event}"))
        .keys()
        .cloned()
        .collect()
}

fn names_of(event: &Value) -> Vec<String> {
    event
        .get("names")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("事件缺少 names 数组，实际 {event}"))
        .iter()
        .map(|name| {
            name.as_str()
                .unwrap_or_else(|| panic!("names 元素必须是字符串，实际 {name}"))
                .to_string()
        })
        .collect()
}

#[test]
fn event_carries_every_d7_field() {
    let event = invocation_miss_event(
        "session-abc",
        "turn-1",
        &["dev-team", "write-adr"],
        "none",
    );
    for field in ["session_id", "turn_id", "names", "mechanism", "truncated"] {
        assert!(
            event.get(field).is_some(),
            "D7 违约：事件缺少字段 `{field}`，实际键={:?}",
            object_keys(&event)
        );
    }
    assert_eq!(
        event.get("session_id").and_then(Value::as_str),
        Some("session-abc")
    );
    assert_eq!(
        event.get("turn_id").and_then(Value::as_str),
        Some("turn-1")
    );
    assert_eq!(
        names_of(&event),
        vec!["dev-team".to_string(), "write-adr".to_string()],
        "names 必须只回传调用方已解析出的技能名（不夹带原始 token）"
    );
    assert_eq!(event.get("mechanism").and_then(Value::as_str), Some("none"));
    assert_eq!(
        event.get("truncated").and_then(Value::as_bool),
        Some(false),
        "未超限时 truncated 必须为 false"
    );
}

#[test]
fn names_are_capped_at_eight_with_truncated_flag() {
    let twelve = [
        "s1", "s2", "s3", "s4", "s5", "s6", "s7", "s8", "s9", "s10", "s11", "s12",
    ];
    let event = invocation_miss_event("session-cap", "turn-cap", &twelve, "none");
    let names = names_of(&event);
    assert_eq!(names.len(), 8, "D7：names 最多 8 条，实际 {names:?}");
    assert_eq!(
        names,
        twelve[..8].iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        "截断必须保留首见顺序的前 8 个，不得重排"
    );
    assert_eq!(
        event.get("truncated").and_then(Value::as_bool),
        Some(true),
        "超过 8 条时 truncated 必须为 true"
    );

    let exact_eight = &twelve[..8];
    let boundary = invocation_miss_event("session-cap", "turn-cap2", exact_eight, "none");
    assert_eq!(names_of(&boundary).len(), 8);
    assert_eq!(
        boundary.get("truncated").and_then(Value::as_bool),
        Some(false),
        "恰好 8 条不算截断"
    );
}

#[test]
fn event_does_not_leak_raw_tokens_or_per_step_fields() {
    let event = invocation_miss_event("session-x", "turn-x", &["dev-team"], "none");
    let forbidden = [
        "step",
        "seq",
        "index",
        "timestamp",
        "raw",
        "token",
        "message",
        "prompt",
        "instruction",
        "elapsed",
    ];
    for key in object_keys(&event) {
        let lower = key.to_lowercase();
        for needle in forbidden {
            assert!(
                !lower.contains(needle),
                "D7 违约：事件带上 `{key}` 字段（逐步变量或原始输入），会造成每步重发/敏感串外泄"
            );
        }
    }
    let serialized = event.to_string();
    assert!(
        !serialized.contains("/dev-team"),
        "D7 违约：事件不得回显原始手势 token（如 /dev-team），实际 {serialized}"
    );
}

#[test]
fn model_invocation_disabled_is_not_counted_as_model_miss() {
    let disabled = invocation_miss_event(
        "session-y",
        "turn-y",
        &["human-only"],
        "model_invocation_disabled",
    );
    assert_eq!(
        disabled.get("mechanism").and_then(Value::as_str),
        Some("model_invocation_disabled"),
        "§6 裁决：user_invocable && !model_invocable 必须落独立机制，不得并入 none"
    );
    let plain_miss = invocation_miss_event("session-y", "turn-z", &["dev-team"], "none");
    assert_ne!(
        disabled, plain_miss,
        "禁用机制的事件必须与「模型漏加载」事件可区分（否则触发率统计被污染）"
    );
}

#[test]
fn same_turn_construction_is_deterministic_and_dedupable() {
    let first = invocation_miss_event("session-d", "turn-d", &["dev-team"], "none");
    let second = invocation_miss_event("session-d", "turn-d", &["dev-team"], "none");
    assert_eq!(
        first, second,
        "纯函数同一轮同一入参必须产出完全相同的事件（turn/end 单发去重的前提）"
    );
    let next_turn = invocation_miss_event("session-d", "turn-e", &["dev-team"], "none");
    assert_ne!(
        first, next_turn,
        "(session_id, turn_id) 必须能区分不同轮次，作为单发去重键"
    );
}

/// P2 补充 1：超过 8 个按首见顺序截断 + `truncated=true`；8 个及以内 `truncated=false`。
#[test]
fn names_above_eight_truncate_in_first_seen_order_and_flag_truncated() {
    let names = [
        "n1", "n2", "n3", "n4", "n5", "n6", "n7", "n8", "n9", "n10",
    ];
    let over = invocation_miss_event("session-p2a", "turn-p2a", &names, "none");
    let kept = names_of(&over);
    assert_eq!(kept.len(), 8, "D7：names 上限 8，实际 {kept:?}");
    assert_eq!(
        kept,
        names[..8].iter().map(|n| n.to_string()).collect::<Vec<_>>(),
        "截断必须按首见顺序保留前 8 个"
    );
    assert_eq!(
        over.get("truncated").and_then(Value::as_bool),
        Some(true),
        "超过 8 个必须置 truncated=true"
    );

    for count in [1usize, 8] {
        let subset = &names[..count];
        let event = invocation_miss_event("session-p2a", "turn-p2a2", subset, "none");
        assert_eq!(names_of(&event).len(), count);
        assert_eq!(
            event.get("truncated").and_then(Value::as_bool),
            Some(false),
            "{count} 个技能（≤8）不得置 truncated=true"
        );
    }
}

/// P2 补充 2：同一 `turn_id` 两次构造必须**逐字相等**（可按 turn 去重，不会因时间戳/随机值漂移）。
#[test]
fn same_turn_id_constructs_byte_identical_events() {
    let first = invocation_miss_event("session-p2b", "turn-p2b", &["dev-team", "write-adr"], "none");
    let second = invocation_miss_event("session-p2b", "turn-p2b", &["dev-team", "write-adr"], "none");
    assert_eq!(
        first.to_string(),
        second.to_string(),
        "同一 turn_id 的两次构造必须逐字相等（含字段顺序），否则按 turn 去重会漏发或重发"
    );
    assert!(
        first == second,
        "同一 turn_id 的两次构造在结构层也必须相等"
    );
}

#[test]
fn event_name_field_if_present_uses_the_single_source() {
    let event = invocation_miss_event("session-n", "turn-n", &["dev-team"], "none");
    for key in ["event", "event_name", "name", "kind"] {
        if let Some(value) = event.get(key) {
            assert_eq!(
                value.as_str(),
                Some(EVENT_NAME),
                "事件名字段 `{key}` 必须是唯一真源 `{EVENT_NAME}`，实际 {value}"
            );
        }
    }
}
