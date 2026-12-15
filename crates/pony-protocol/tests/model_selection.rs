//! 会话级模型选择 · 协议层断言（W2 锚定）
//!
//! 契约真源：`.dev-team/contract-matrix-session-model-selection.md` §3 断言面。
//! 本文件只测 `pony-protocol` 的 **pub API**（集成测试），逐条对应契约 ID：
//!
//! - `C1` 两态折叠（`fold_pending` / `fold_retired` 的幂等与不清除语义）
//! - `C2` 读路径（`current_selection` = `pending ?? last_used ?? None`，**不**回落默认值）
//! - `C5` per-call 归因的 **wire 面**（`provider_model` additive；`None` ⇒ 键缺席，禁止空串占位）
//! - `C6` 枚举 additive（`ModelSelectionChanged` ⇒ `model_selection_changed`；旧记录仍可解析）
//!
//! C3 / C4 / C5 的**行为面** / C7 / C8 落在 core 与 TUI 测试文件（协议层无注册表可断言）。
//!
//! 断言纪律：每条断言都能真的失败（无 `assert!(true)`、无「只断言不 panic」、无空循环）。

use pony_protocol::model_selection::{
    current_selection, fold_pending, fold_retired, ModelSelection, ModelSelectionState,
    ReasoningEffort,
};
use pony_protocol::provider_types::PrefixMutationReason;
use pony_protocol::telemetry::ProviderCallCacheRecord;

/// 构造一个身份完整的选择（provider / model / 思考强度三者一起携带）。
fn selection(provider: &str, model: &str, effort: Option<ReasoningEffort>) -> ModelSelection {
    ModelSelection {
        provider_id: provider.to_string(),
        model_id: model.to_string(),
        reasoning_effort: effort,
    }
}

// ---------------------------------------------------------------------------
// C1 两态折叠
// ---------------------------------------------------------------------------

/// C1：`fold_pending` 只写 `pending`，`last_used` 原样保留；同一 selection 连续两次幂等。
#[test]
fn c1_fold_pending_writes_pending_only_and_is_idempotent() {
    // Arrange：已有「已生效」事实，pending 为空
    let used = selection("p-a", "m-used", Some(ReasoningEffort::High));
    let incoming = selection("p-b", "m-pending", None);
    let state = ModelSelectionState {
        last_used: Some(used.clone()),
        pending: None,
    };

    // Act：连续两次折叠同一 selection
    let once = fold_pending(&state, incoming.clone());
    let twice = fold_pending(&once, incoming.clone());

    // Assert：pending 落位、last_used 不被覆盖
    assert_eq!(
        once.pending,
        Some(incoming.clone()),
        "C1: fold_pending 必须把 selection 写进 pending"
    );
    assert_eq!(
        once.last_used,
        Some(used.clone()),
        "C1: 选择尚未生效时不得覆盖 last_used（否则「当前实际在用」失去证据）"
    );
    // Assert：幂等（无累加、无历史）
    assert_eq!(twice, once, "C1: 同一 selection 连续 set 两次必须完全等价");
}

/// C1：`fold_retired` 把 `used` 记入 `last_used` 并清空 `pending`。
#[test]
fn c1_fold_retired_promotes_last_used_and_clears_pending() {
    // Arrange：pending 有「已选未用」，last_used 有旧事实
    let old_used = selection("p-a", "m-old", None);
    let pending = selection("p-b", "m-pending", None);
    let retired = selection("p-b", "m-pending", Some(ReasoningEffort::Low));
    let state = ModelSelectionState {
        last_used: Some(old_used),
        pending: Some(pending),
    };

    // Act
    let next = fold_retired(&state, retired.clone());

    // Assert
    assert_eq!(
        next.last_used,
        Some(retired),
        "C1: 请求真的发出后，used 必须成为 last_used 事实"
    );
    assert_eq!(
        next.pending, None,
        "C1: fold_retired 必须清空 pending（保留会让读路径继续返回旧值）"
    );
}

// ---------------------------------------------------------------------------
// C2 读路径
// ---------------------------------------------------------------------------

/// C2：`current_selection` 返回 `pending ?? last_used`；两态皆空返回 `None`（不得回落默认值）。
#[test]
fn c2_current_selection_prefers_pending_then_last_used_then_none() {
    // Arrange：三种状态各一份
    let last_used = selection("p-a", "m-used", None);
    let pending = selection("p-b", "m-pending", Some(ReasoningEffort::Max));
    let only_last_used = ModelSelectionState {
        last_used: Some(last_used.clone()),
        pending: None,
    };
    let both = ModelSelectionState {
        last_used: Some(last_used.clone()),
        pending: Some(pending.clone()),
    };
    let empty = ModelSelectionState::default();

    // Act
    let resolved_only_last_used = current_selection(&only_last_used);
    let resolved_both = current_selection(&both);
    let resolved_empty = current_selection(&empty);

    // Assert
    assert_eq!(
        resolved_only_last_used,
        Some(&last_used),
        "C2: 无 pending 时必须回落 last_used"
    );
    assert_eq!(
        resolved_both,
        Some(&pending),
        "C2: pending 必须优先于 last_used（用户已选但未生效时，下一次请求就用它）"
    );
    assert_eq!(
        resolved_empty, None,
        "C2: 两态皆空必须返回 None —— 伪造默认值会把「用户没选过」伪装成「选了默认项」"
    );
}

/// C2（补充）：读路径是纯函数——不得因调用次数改变状态（无内部可变性）。
#[test]
fn c2_current_selection_is_pure_across_repeated_calls() {
    // Arrange
    let state = ModelSelectionState {
        last_used: Some(selection("p-a", "m-used", None)),
        pending: Some(selection("p-b", "m-pending", None)),
    };

    // Act
    let first = current_selection(&state).cloned();
    let second = current_selection(&state).cloned();
    let third = current_selection(&state).cloned();

    // Assert：三次结果一致，且 state 本身未被消费（借用后仍可再读）
    assert_eq!(first, second, "C2: 连续读取结果必须一致");
    assert_eq!(second, third, "C2: 连续读取结果必须一致");
    assert_eq!(
        current_selection(&state),
        Some(&selection("p-b", "m-pending", None)),
        "C2: 读取不得消费/清空 pending"
    );
}

// ---------------------------------------------------------------------------
// C5 per-call 归因的 wire 面
// ---------------------------------------------------------------------------

/// C5（wire 面）：`provider_model` 是 additive 字段——`None` ⇒ 键**缺席**，禁止空串占位。
#[test]
fn c5_provider_model_absent_when_unknown_and_verbatim_when_known() {
    // Arrange
    let unknown = ProviderCallCacheRecord::default();
    let known = ProviderCallCacheRecord {
        provider_model: Some("m-x".to_string()),
        ..ProviderCallCacheRecord::default()
    };

    // Act
    let unknown_json =
        serde_json::to_value(&unknown).expect("ProviderCallCacheRecord 必须可序列化");
    let known_json = serde_json::to_value(&known).expect("ProviderCallCacheRecord 必须可序列化");

    // Assert：未知 ⇒ 键缺席（不是 ""、不是 null）
    let unknown_object = unknown_json
        .as_object()
        .expect("per-call 记录必须序列化为 JSON 对象");
    assert!(
        !unknown_object.contains_key("providerModel"),
        "C5: provider_model 为 None 时键必须缺席（禁止空串/占位冒充真值），实际 = {unknown_json}"
    );
    // Assert：已知 ⇒ 原样携带
    assert_eq!(
        known_json.get("providerModel").and_then(|v| v.as_str()),
        Some("m-x"),
        "C5: 真实使用的模型必须逐字落到 wire 面，实际 = {known_json}"
    );
}

/// C5（wire 面）：旧记录（不含 `providerModel` 键）必须反序列化为 `None`，不得报错。
#[test]
fn c5_legacy_record_without_provider_model_deserializes_to_none() {
    // Arrange：序列化后剔除 additive 键，模拟旧记录
    let mut legacy = serde_json::to_value(ProviderCallCacheRecord::default())
        .expect("ProviderCallCacheRecord 必须可序列化");
    legacy
        .as_object_mut()
        .expect("per-call 记录必须序列化为 JSON 对象")
        .remove("providerModel");

    // Act
    let parsed: ProviderCallCacheRecord =
        serde_json::from_value(legacy.clone()).expect("旧记录必须仍可反序列化");

    // Assert
    assert_eq!(
        parsed.provider_model, None,
        "C5: 旧记录缺键必须解析为 None（未知），实际 json = {legacy}"
    );
}

// ---------------------------------------------------------------------------
// C6 枚举 additive
// ---------------------------------------------------------------------------

/// C6：`ModelSelectionChanged` 序列化为 `model_selection_changed`（snake_case wire 契约）。
#[test]
fn c6_model_selection_changed_serializes_to_snake_case() {
    // Arrange
    let reason = PrefixMutationReason::ModelSelectionChanged;

    // Act
    let wire = serde_json::to_string(&reason).expect("PrefixMutationReason 必须可序列化");

    // Assert
    assert_eq!(
        wire, "\"model_selection_changed\"",
        "C6: 新增变体必须走既有 snake_case wire 口径"
    );
}

/// C6：旧记录（不含新变体）反序列化不报错；新变体可从 wire 反序列化回来。
#[test]
fn c6_legacy_prefix_mutation_reasons_still_parse_and_new_variant_round_trips() {
    // Arrange：一条「旧」per-call 记录，只含既有变体
    let mut legacy = serde_json::to_value(ProviderCallCacheRecord::default())
        .expect("ProviderCallCacheRecord 必须可序列化");
    legacy
        .as_object_mut()
        .expect("per-call 记录必须序列化为 JSON 对象")
        .insert(
            "prefixMutationReasons".to_string(),
            serde_json::json!(["tool_surface_dynamic"]),
        );

    // Act：旧记录解析
    let parsed_legacy: ProviderCallCacheRecord =
        serde_json::from_value(legacy).expect("C6: 不含新变体的旧记录必须仍可解析");
    // Act：新变体往返
    let mut with_new = serde_json::to_value(ProviderCallCacheRecord::default())
        .expect("ProviderCallCacheRecord 必须可序列化");
    with_new
        .as_object_mut()
        .expect("per-call 记录必须序列化为 JSON 对象")
        .insert(
            "prefixMutationReasons".to_string(),
            serde_json::json!(["model_selection_changed"]),
        );
    let parsed_new: ProviderCallCacheRecord =
        serde_json::from_value(with_new).expect("C6: 新变体必须可反序列化");

    // Assert
    assert_eq!(
        parsed_legacy.prefix_mutation_reasons,
        vec![PrefixMutationReason::ToolSurfaceDynamic],
        "C6: 旧记录必须逐字还原既有变体"
    );
    assert_eq!(
        parsed_new.prefix_mutation_reasons,
        vec![PrefixMutationReason::ModelSelectionChanged],
        "C6: 新变体必须能从 wire 解析回枚举"
    );
    assert_ne!(
        parsed_legacy.prefix_mutation_reasons, parsed_new.prefix_mutation_reasons,
        "C6: 反向探针——两个变体不得被折叠成同一个值"
    );
}
