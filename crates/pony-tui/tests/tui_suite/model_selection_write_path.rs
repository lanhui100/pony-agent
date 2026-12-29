//! 会话级模型选择 · W-A 写入点接线断言（A1–A4）
//!
//! 契约真源：`.dev-team/contract-matrix-model-selection-l2-l3.md` §1.4 断言面（W-A）。
//!
//! # 为什么这些断言存在
//!
//! `SessionModelSelectionRegistry`（`set_pending` / `record_used` / `current` /
//! `clear_session`）在上批次已交付，但**零生产调用方** ⇒ L2 会话级选择永远不生效。
//! 本文件锁的是「接线真的生效」这一事实，而不是「注册表 API 能跑」：
//!
//! - **A1**：TUI 切模型后，**磁盘**（`providers.json` 的 `selected_model_id`）与
//!   **进程内 registry**（`current(session_id)` 的 `model_id`）必须**同时**成立。
//!   只断言其中一个，会放过「界面说切了、下一跳还是旧模型」这类核心缺陷。
//! - **A2**：registry 未接线（`None`）时不得阻断落盘、不得 panic（fail-soft）。
//! - **A3**：`build_turn_input` 在 registry 为空时传**显式值**——这是既有行为的逐字
//!   回归锁（本期改动最容易顺手改坏的就是这条「零回归」前提）。
//! - **A4**：`build_turn_input` 在 registry 与界面选择**不同**时传 `None`，让会话级
//!   分支接管（L2 生效的关键）；**相同**时仍传显式值（反向探针，防止「一律传 None」
//!   这种过度修复把多会话隔离打穿）。
//!
//! # 隔离
//!
//! 全程只读写临时目录内的 `providers.json`（经 `TuiState::provider_registry_path` 注入），
//! 不触碰真实 `~/.pony-agent`；`TempDir` 守卫在用例结束时递归删除。
//!
//! # 断言纪律
//!
//! AAA 结构；每条断言的失败信息都写清「契约 ID + 实际值」；无 `assert!(true)`、
//! 无空循环、无「只断言不 panic」。

use pony_tui as tui;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use pony_agent_core::agent::config::{
    ProviderConfigView, ProviderModelConfig, ProviderRegistryStore, ProviderRegistryView,
};
use pony_agent_core::agent::provider::{ProviderAuthType, ProviderProtocol};
use pony_agent_core::agent::SessionModelSelectionRegistry;

/// 进程内唯一临时目录守卫：用例结束即递归删除（谁创建谁清理）。
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "pony-agent-it-wa-model-selection-{label}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create isolated temp dir");
        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 造一个模型配置（只填本断言面需要的字段，能力面用默认值）。
fn model_config(id: &str) -> ProviderModelConfig {
    ProviderModelConfig {
        note: None,
        alias: None,
        id: id.to_string(),
        name: id.to_string(),
        model: id.to_string(),
        temperature: 0.2,
        max_output_tokens: 1024,
        capability_preset: Default::default(),
        reasoning_effort: None,
        reasoning_budget_tokens: None,
        protocol: None,
        base_url: None,
        tier: None,
        capabilities: Default::default(),
    }
}

/// 造一份最小注册表视图：单 provider + 两个模型，默认选中 `m-first`。
fn seeded_view(provider_id: &str) -> ProviderRegistryView {
    ProviderRegistryView {
        upstream_policy: Default::default(),
        failover_provider_ids: Vec::new(),
        preferred_model_ids: Vec::new(),
        delegation_pool: Vec::new(),
        selected_provider_id: Some(provider_id.to_string()),
        providers: vec![ProviderConfigView {
            id: provider_id.to_string(),
            name: provider_id.to_string(),
            protocol: ProviderProtocol::OpenAiCompletions,
            auth_type: ProviderAuthType::Auto,
            base_url: format!("https://{provider_id}.invalid/v1"),
            api_key_env_var: "P_WA_API_KEY".to_string(),
            api_key_value: String::new(),
            api_key_present: false,
            supported_protocols: vec![ProviderProtocol::OpenAiCompletions],
            endpoints: Vec::new(),
            models: vec![model_config("m-first"), model_config("m-second")],
            selected_model_id: Some("m-first".to_string()),
        }],
    }
}

/// 读出落盘后的 provider 选中模型（**重开 store 读**，不看内存缓存）。
fn persisted_selected_model_id(registry_path: &std::path::Path, provider_id: &str) -> Option<String> {
    ProviderRegistryStore::with_path(registry_path)
        .load_view()
        .providers
        .iter()
        .find(|provider| provider.id == provider_id)
        .and_then(|provider| provider.selected_model_id.clone())
}

/// 带注入点构造 TuiState：临时 `providers.json` + 已接线的 registry 句柄。
fn state_with_registry(
    registry_path: &std::path::Path,
    provider_id: &str,
    session_id: &str,
    registry: Arc<SessionModelSelectionRegistry>,
) -> tui::TuiState {
    let mut state = tui::TuiState::default();
    state.provider_registry_path = Some(registry_path.to_path_buf());
    state.current_provider_id = provider_id.to_string();
    state.session_id = session_id.to_string();
    state.model = "m-first".to_string();
    // W-A 注入点：registry 句柄由 TuiState 持有（未接线时为 None）。
    state.model_selection_registry = Some(registry);
    state.open_model_selector(vec![
        tui::ModelItem::new("m-first", "First"),
        tui::ModelItem::new("m-second", "Second"),
    ]);
    state
}

// ---------------------------------------------------------------------------
// A1：落盘 + registry 两处必须同时成立
// ---------------------------------------------------------------------------

/// A1：TUI `select_current_model` 后，`providers.json` 的 `selected_model_id` 已更新
/// **且** `registry.current(session_id)` 的 `model_id` 等于新模型。
///
/// 两个真值缺一不可：
/// - 只看磁盘 ⇒ 放过「下一跳仍走旧模型」（registry 没写）；
/// - 只看 registry ⇒ 放过「重启回退旧模型」（没落盘）。
#[test]
fn a1_select_current_model_writes_disk_and_registry_together() {
    // Arrange：磁盘默认 m-first；registry 已接线但尚无任何记录。
    let dir = TempDir::new("a1");
    let registry_path = dir.join("providers.json");
    let store = ProviderRegistryStore::with_path(registry_path.clone());
    store
        .save_view(seeded_view("p-a1"))
        .expect("A1 前置：seed providers.json 必须成功");
    assert_eq!(
        persisted_selected_model_id(&registry_path, "p-a1").as_deref(),
        Some("m-first"),
        "A1 前置：种子注册表默认选中 m-first"
    );

    let registry = Arc::new(SessionModelSelectionRegistry::new());
    let mut state = state_with_registry(&registry_path, "p-a1", "sess-a1", Arc::clone(&registry));
    assert!(
        registry.current("sess-a1").is_none(),
        "A1 前置：切换前 registry 不得已有本会话记录"
    );
    // 面板打开时按磁盘默认项重锚 ⇒ 从 m-first 出发再下移一格到 m-second。
    state.next_model();

    // Act
    state.select_current_model();

    // Assert 1：磁盘真值（重开 store 读）
    let persisted = persisted_selected_model_id(&registry_path, "p-a1");
    assert_eq!(
        persisted.as_deref(),
        Some("m-second"),
        "A1: select_current_model 必须把 selected_model_id 落盘 —— 实际 = {persisted:?}"
    );

    // Assert 2：进程内 registry 真值（下一跳解析唯一的读路径）
    let session_current = registry.current("sess-a1");
    let model_id = session_current
        .as_ref()
        .map(|selection| selection.model_id.clone());
    let provider_id = session_current
        .as_ref()
        .map(|selection| selection.provider_id.clone());
    assert_eq!(
        model_id.as_deref(),
        Some("m-second"),
        "A1: select_current_model 必须把会话级 pending 写进 registry —— 只落盘等于\
         「下一跳仍走旧模型」的假成功，实际 registry = {model_id:?}"
    );
    assert_eq!(
        provider_id.as_deref(),
        Some("p-a1"),
        "A1: 会话级 pending 的 provider_id 必须是当前 provider —— 实际 = {provider_id:?}"
    );
}

// ---------------------------------------------------------------------------
// A2：registry 未接线 ⇒ 不 panic、不阻断落盘
// ---------------------------------------------------------------------------

/// A2：registry 为 `None`（未接线）时 `select_current_model` 不 panic、不阻断，
/// 落盘仍完成。
///
/// fail-soft 的方向是固定的：用户选择已写进 `providers.json`，就没丢；
/// registry 只是本进程的「下一跳」提示，缺它不该让切换失败。
#[test]
fn a2_select_current_model_without_registry_still_persists() {
    // Arrange：`TuiState::default()` 的注入点是 None（旧行为 / 未接线场景）。
    let dir = TempDir::new("a2");
    let registry_path = dir.join("providers.json");
    let store = ProviderRegistryStore::with_path(registry_path.clone());
    store
        .save_view(seeded_view("p-a2"))
        .expect("A2 前置：seed providers.json 必须成功");

    let mut state = tui::TuiState::default();
    state.provider_registry_path = Some(registry_path.clone());
    state.current_provider_id = "p-a2".to_string();
    state.session_id = "sess-a2".to_string();
    state.model = "m-first".to_string();
    assert!(
        state.model_selection_registry.is_none(),
        "A2 前置：未接线场景下注入点必须是 None（否则本用例测不到该分支）"
    );
    state.open_model_selector(vec![
        tui::ModelItem::new("m-first", "First"),
        tui::ModelItem::new("m-second", "Second"),
    ]);
    state.next_model();

    // Act（不 panic 由「跑完」证明，但断言的是落盘真值，不是「没崩」）
    state.select_current_model();

    // Assert：磁盘必须已完成写入
    let persisted = persisted_selected_model_id(&registry_path, "p-a2");
    assert_eq!(
        persisted.as_deref(),
        Some("m-second"),
        "A2: registry 为 None 时不得阻断落盘 —— 实际落盘 = {persisted:?}"
    );
    // Assert：内存选择同样生效（fail-soft 不等于「什么都不做」）
    assert_eq!(
        state.model, "m-second",
        "A2: registry 未接线时界面选择仍必须切到新模型"
    );
    // Assert：不得留下失败提示（故障被当成错误上报同样是阻断）
    // `status_notice` 是 `Option<(String, Instant)>`，只取文案，不带时间戳。
    let notice_text = state
        .status_notice
        .as_ref()
        .map(|(notice, _)| notice.clone());
    let rejected = notice_text
        .as_deref()
        .is_some_and(|notice| notice.contains("失败") || notice.contains("未落盘"));
    assert!(
        !rejected,
        "A2: registry 为 None 是合法的未接线状态，不得报「保存失败/未落盘」—— 实际 notice = {notice_text:?}"
    );
}

// ---------------------------------------------------------------------------
// A3：registry 为空 ⇒ 传显式值（既有行为逐字回归锁）
// ---------------------------------------------------------------------------

/// A3：`build_turn_input` 在 registry 为空时传**显式值**，其余字段逐字等价既有行为。
///
/// 这是本期改动最容易破坏的前提：`build_turn_input` 一旦无条件改传 `None`，
/// 所有「用户没切过模型」的首跳都会改走会话级分支 —— 回归风险不可接受。
#[test]
fn a3_build_turn_input_passes_explicit_values_when_registry_absent() {
    // Arrange：未接线的 state（registry = None），显式选择 p-a3 / m-a3。
    let mut state = tui::TuiState::default();
    state.session_id = "sess-a3".to_string();
    state.model = "m-a3".to_string();
    state.current_provider_id = "p-a3".to_string();
    state.active_workspace_id = Some("ws-a3".to_string());
    assert!(
        state.model_selection_registry.is_none(),
        "A3 前置：registry 为空才走「传显式值」分支"
    );

    // Act
    let input = tui::build_turn_input(
        &state,
        "hello".to_string(),
        "p-a3".to_string(),
        "m-a3".to_string(),
    );

    // Assert：provider/model 必须透传显式值（不是 None）
    assert_eq!(
        input.provider_id.as_deref(),
        Some("p-a3"),
        "A3: registry 为空时 provider_id 必须传显式值 —— 实际 = {:?}",
        input.provider_id
    );
    assert_eq!(
        input.model_id.as_deref(),
        Some("m-a3"),
        "A3: registry 为空时 model_id 必须传显式值 —— 实际 = {:?}",
        input.model_id
    );
    // Assert：其余字段逐字等价既有组装口径（一次断言一处，失败即可定位）
    assert_eq!(input.message, "hello", "A3: message 必须透传");
    assert_eq!(
        input.display_message, None,
        "A3: display_message 必须为 None"
    );
    assert_eq!(
        input.session_id.as_deref(),
        Some("sess-a3"),
        "A3: session_id 必须透传 state.session_id"
    );
    assert_eq!(
        input.workspace_id.as_deref(),
        Some("ws-a3"),
        "A3: workspace_id 必须取 state.active_workspace_id"
    );
    assert_eq!(input.node_id, None, "A3: node_id 必须为 None");
    assert_eq!(input.workspace_mode, None, "A3: workspace_mode 必须为 None");
    assert!(
        input.history.is_empty(),
        "A3: history 必须为空 Vec —— 实际 {} 条",
        input.history.len()
    );
    assert!(
        input.images.is_empty(),
        "A3: images 必须为空 Vec —— 实际 {} 条",
        input.images.len()
    );
}

// ---------------------------------------------------------------------------
// A4：registry 与界面选择不一致 ⇒ 双 None（L2 生效的关键）
// ---------------------------------------------------------------------------

/// A4：`build_turn_input` 在 `registry.current` 与界面选择**不同**时，
/// `provider_id` / `model_id` 均为 `None`（交给会话级分支，实现「下一跳切换」）。
///
/// # 构造方式
///
/// registry 的 `pending` 只能由生产代码写入（`select_current_model`），本用例因此
/// 先走一次真实切换把 `pending` 写成 `m-second`，再把界面选择回溯到旧值 `m-first`。
/// 这正是「桌面端已写会话级选择、TUI 界面仍显示旧模型」的真实错位形态。
#[test]
fn a4_build_turn_input_sends_none_when_registry_differs_from_ui() {
    // Arrange
    let dir = TempDir::new("a4-diff");
    let registry_path = dir.join("providers.json");
    let store = ProviderRegistryStore::with_path(registry_path.clone());
    store
        .save_view(seeded_view("p-a4"))
        .expect("A4 前置：seed providers.json 必须成功");

    let registry = Arc::new(SessionModelSelectionRegistry::new());
    let mut state = state_with_registry(&registry_path, "p-a4", "sess-a4", Arc::clone(&registry));
    state.next_model();
    state.select_current_model();
    // 前置核对：registry 已写下 m-second（否则下面的「不一致」无从谈起）
    assert_eq!(
        registry
            .current("sess-a4")
            .as_ref()
            .map(|selection| selection.model_id.clone())
            .as_deref(),
        Some("m-second"),
        "A4 前置：registry 必须已记录 m-second"
    );
    // 界面选择回溯到旧值 ⇒ registry(m-second) != 界面(m-first)
    state.model = "m-first".to_string();

    // Act
    let input = tui::build_turn_input(
        &state,
        "next hop".to_string(),
        "p-a4".to_string(),
        "m-first".to_string(),
    );

    // Assert：两者必须同时为 None（只掉一个是半接线，同样不成立）
    assert_eq!(
        input.provider_id, None,
        "A4: registry 与界面选择不同时 provider_id 必须为 None（会话级分支接管）—— 实际 = {:?}",
        input.provider_id
    );
    assert_eq!(
        input.model_id, None,
        "A4: registry 与界面选择不同时 model_id 必须为 None（会话级分支接管）—— 实际 = {:?}",
        input.model_id
    );
}

/// A4（反向探针）：registry 与界面选择**相同**时仍传显式值。
///
/// 防的是「一律传 None」这种过度修复：那会让每一次首跳都改走会话级分支，
/// 把显式选择与多会话隔离一起打穿。
#[test]
fn a4_build_turn_input_keeps_explicit_values_when_registry_matches_ui() {
    // Arrange：走一次真实切换 ⇒ registry.pending 与界面选择同为 m-second
    let dir = TempDir::new("a4-same");
    let registry_path = dir.join("providers.json");
    let store = ProviderRegistryStore::with_path(registry_path.clone());
    store
        .save_view(seeded_view("p-a4s"))
        .expect("A4 前置：seed providers.json 必须成功");

    let registry = Arc::new(SessionModelSelectionRegistry::new());
    let mut state = state_with_registry(&registry_path, "p-a4s", "sess-a4s", Arc::clone(&registry));
    state.next_model();
    state.select_current_model();
    assert_eq!(
        state.model, "m-second",
        "A4 反向前置：界面选择必须已切到 m-second"
    );
    assert_eq!(
        registry
            .current("sess-a4s")
            .as_ref()
            .map(|selection| selection.model_id.clone())
            .as_deref(),
        Some("m-second"),
        "A4 反向前置：registry 必须与界面选择一致"
    );

    // Act
    let input = tui::build_turn_input(
        &state,
        "same hop".to_string(),
        "p-a4s".to_string(),
        "m-second".to_string(),
    );

    // Assert：一致时保持既有行为（显式值）
    assert_eq!(
        input.provider_id.as_deref(),
        Some("p-a4s"),
        "A4 反向: registry 与界面一致时 provider_id 必须仍传显式值 —— 实际 = {:?}",
        input.provider_id
    );
    assert_eq!(
        input.model_id.as_deref(),
        Some("m-second"),
        "A4 反向: registry 与界面一致时 model_id 必须仍传显式值 —— 实际 = {:?}",
        input.model_id
    );
}
