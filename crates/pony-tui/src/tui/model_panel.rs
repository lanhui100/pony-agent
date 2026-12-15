//! 模型面板统一导航空间（ADR 0100）：优选栏前置 + 全部模型，索引与渲染行一一对应。
//!
//! 旧实现里优选行仅展示、`selected_model_index` 只覆盖 `model_list`，导致优选模型
//! 看得见选不中。本模块把索引空间收敛为「优选栏行数 + 全部模型行数」，高亮 / ↵ 确认 /
//! Ctrl+D / Ctrl+F 共用同一映射；同一模型允许在两栏各出现一次。
//!
//! 消费纪律：面板选中一律经 `model_panel_item_at` / `model_panel_index_of` 解释，
//! 禁止再把 `selected_model_index` 直接当 `model_list` 下标。

use super::*;

/// 统一导航空间总行数。
pub fn model_panel_len(state: &TuiState) -> usize {
    state.model_list.len() + preferred_count(state)
}

/// 优选栏行数（不克隆条目，供导航边界与索引偏移使用）。
fn preferred_count(state: &TuiState) -> usize {
    state
        .model_list
        .iter()
        .filter(|item| is_model_preferred(state, &item.id))
        .count()
}

/// 统一索引 → 模型条目：小于优选行数命中优选栏，否则偏移后命中全部模型列表。
pub fn model_panel_item_at(state: &TuiState, index: usize) -> Option<ModelItem> {
    let pref_count = preferred_count(state);
    if index < pref_count {
        model_preferred_items(state).get(index).cloned()
    } else {
        state.model_list.get(index - pref_count).cloned()
    }
}

/// 模型 id → 统一索引（优选栏优先）：Ctrl+F 切换优选 / 列表刷新后重锚选中项，
/// 保证索引空间变化时选中身份不漂移。
pub fn model_panel_index_of(state: &TuiState, id: &str) -> Option<usize> {
    let preferred = model_preferred_items(state);
    if let Some(pos) = preferred.iter().position(|item| item.id == id) {
        return Some(pos);
    }
    state
        .model_list
        .iter()
        .position(|item| item.id == id)
        .map(|pos| preferred.len() + pos)
}
/// 从 `providers.json` 视图同步默认模型、优选列表与委派池到 TUI 状态。
pub fn sync_model_preferences_from_view(
    state: &mut TuiState,
    view: &pony_agent_core::agent::config::ProviderRegistryView,
) {
    state.default_model_id = view
        .active_default_model_id()
        .map(str::to_string);
    state.preferred_model_ids.clone_from(&view.preferred_model_ids);
    state.delegation_pool.clone_from(&view.delegation_pool);
}

/// C7 落盘：把选中的模型写回 `providers.json` 的 `selected_model_id`（当前 provider 槽位）。
///
/// 真源仍是注册表视图：先 `load_view` → 改当前 provider 的 `selected_model_id` → `save_view`，
/// 与 `select_current_provider` 同款。两条失败都不静默吞：用户会以为选择已持久化，
/// 重启才发现回退，正是 C7 要消灭的缺陷形态。
pub fn persist_selected_model(state: &mut TuiState, model_id: &str) {
    let registry = state.registry_store();
    let mut view = registry.load_view();
    match view
        .providers
        .iter_mut()
        .find(|p| p.id == state.current_provider_id)
    {
        Some(provider) => {
            provider.selected_model_id = Some(model_id.to_string());
            if let Err(error) = registry.save_view(view) {
                state.set_status_notice(format!("模型切换保存失败: {error}"));
            }
        }
        None => state.set_status_notice(format!(
            "模型切换未落盘: 当前提供商 {} 不在注册表中",
            state.current_provider_id
        )),
    }
}

pub fn is_model_preferred(state: &TuiState, model_id: &str) -> bool {
    let needle = model_id.trim();
    !needle.is_empty() && state.preferred_model_ids.iter().any(|id| id.trim() == needle)
}

pub fn is_model_in_delegation_pool(state: &TuiState, model_id: &str) -> bool {
    let needle = model_id.trim();
    !needle.is_empty() && state.delegation_pool.iter().any(|id| id.trim() == needle)
}
