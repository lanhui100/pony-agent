//! 会话级模型选择 · TUI 落盘断言（W2 锚定）
//!
//! 契约真源：`.dev-team/contract-matrix-session-model-selection.md` §3 `C7`。
//!
//! C7：`select_current_model` 之后 `providers.json` 的 `selected_model_id` 必须等于新选中
//! 模型。这是**现状缺陷的回归锁**——今天 `select_current_model` 只改内存 `self.model`，
//! 不写盘，因此「界面说切了、下次启动仍是旧模型」。
//!
//! # 隔离
//!
//! 全程只读写临时目录内的 `providers.json`（经 `TuiState::provider_registry_path` 注入），
//! 不触碰真实 `~/.pony-agent`；用例结束由 `TempDir` 守卫递归删除。
//!
//! # 断言纪律
//!
//! 断言的是**磁盘上的真值**（重开 store 再读），不是内存字段——只断言 `state.model`
//! 等于新模型，恰恰会放过本契约要锁的那个缺陷。

use pony_tui as tui;

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use pony_agent_core::agent::config::{
    ProviderConfigView, ProviderModelConfig, ProviderRegistryStore, ProviderRegistryView,
};
use pony_agent_core::agent::provider::{ProviderAuthType, ProviderProtocol};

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
            "pony-agent-it-model-selection-{label}-{}-{stamp}",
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

/// 造一个模型配置（只填 C7 需要的字段，能力面用默认值）。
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

/// 造一份最小注册表视图：单 provider + 两个模型，默认选中第一个。
fn seeded_view() -> ProviderRegistryView {
    ProviderRegistryView {
        upstream_policy: Default::default(),
        failover_provider_ids: Vec::new(),
        preferred_model_ids: Vec::new(),
        delegation_pool: Vec::new(),
        selected_provider_id: Some("p-c7".to_string()),
        providers: vec![ProviderConfigView {
            id: "p-c7".to_string(),
            name: "p-c7".to_string(),
            protocol: ProviderProtocol::OpenAiCompletions,
            auth_type: ProviderAuthType::Auto,
            base_url: "https://p-c7.invalid/v1".to_string(),
            api_key_env_var: "P_C7_API_KEY".to_string(),
            api_key_value: String::new(),
            api_key_present: false,
            supported_protocols: vec![ProviderProtocol::OpenAiCompletions],
            endpoints: Vec::new(),
            models: vec![model_config("m-first"), model_config("m-second")],
            selected_model_id: Some("m-first".to_string()),
        }],
    }
}

/// C7：`select_current_model` 后 `providers.json` 的 `selected_model_id` 必须等于新选中模型。
#[test]
fn c7_select_current_model_persists_selected_model_id_to_registry() {
    // Arrange：临时注册表里默认选中 m-first，面板里可切到 m-second
    let dir = TempDir::new("c7");
    let registry_path = dir.join("providers.json");
    let store = ProviderRegistryStore::with_path(registry_path.clone());
    store.save_view(seeded_view()).expect("seed providers.json");
    assert_eq!(
        store.load_view().selected_provider_id.as_deref(),
        Some("p-c7"),
        "C7 前置：种子注册表必须落盘成功"
    );

    let mut state = tui::TuiState::default();
    state.provider_registry_path = Some(registry_path.clone());
    state.current_provider_id = "p-c7".to_string();
    state.model = "m-first".to_string();
    state.open_model_selector(vec![
        tui::ModelItem::new("m-first", "First"),
        tui::ModelItem::new("m-second", "Second"),
    ]);
    // 面板打开时按磁盘默认项重锚 ⇒ 从 m-first 出发再下移一格到 m-second
    state.next_model();

    // Act
    state.select_current_model();

    // Assert 1：内存里确实切到了新模型（否则下面的落盘断言无意义）
    assert_eq!(
        state.model, "m-second",
        "C7 前置：select_current_model 必须把当前模型切到面板选中项"
    );

    // Assert 2：磁盘真值必须跟着变（重开 store 读，不看内存缓存）
    let persisted = ProviderRegistryStore::with_path(registry_path.clone()).load_view();
    let persisted_model = persisted
        .providers
        .iter()
        .find(|provider| provider.id == "p-c7")
        .and_then(|provider| provider.selected_model_id.clone());
    assert_eq!(
        persisted_model.as_deref(),
        Some("m-second"),
        "C7: select_current_model 必须把 selected_model_id 落盘 —— 只改内存等于「界面说切了、\
         重启还是旧模型」的假成功，实际落盘 = {persisted_model:?}"
    );
}

/// C7（反向探针）：落盘必须**只改选中模型**，不得顺手把其它 provider 字段写坏。
#[test]
fn c7_persisting_selection_does_not_corrupt_other_registry_fields() {
    // Arrange
    let dir = TempDir::new("c7-probe");
    let registry_path = dir.join("providers.json");
    let store = ProviderRegistryStore::with_path(registry_path.clone());
    store.save_view(seeded_view()).expect("seed providers.json");

    let mut state = tui::TuiState::default();
    state.provider_registry_path = Some(registry_path.clone());
    state.current_provider_id = "p-c7".to_string();
    state.open_model_selector(vec![
        tui::ModelItem::new("m-first", "First"),
        tui::ModelItem::new("m-second", "Second"),
    ]);
    state.next_model();

    // Act
    state.select_current_model();

    // Assert：provider 身份与模型清单原样保留（只允许 selected_model_id 变）
    let persisted = ProviderRegistryStore::with_path(registry_path).load_view();
    let provider = persisted
        .providers
        .iter()
        .find(|provider| provider.id == "p-c7")
        .expect("C7: 落盘后 provider p-c7 必须仍存在");
    assert_eq!(
        provider.base_url, "https://p-c7.invalid/v1",
        "C7: 落盘不得改写 base_url"
    );
    assert_eq!(
        provider.models.len(),
        2,
        "C7: 落盘不得丢模型（实际 = {:?}）",
        provider
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        persisted.selected_provider_id.as_deref(),
        Some("p-c7"),
        "C7: 落盘不得改写 selected_provider_id"
    );
}
