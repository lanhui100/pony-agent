//! 模型面板统一导航空间（ADR 0100）：支持「全部（优选前置） / 优选 / 智选（跨提供商总览）」三种视图。
//!
//! 消费纪律：面板选中一律经 `model_panel_item_at` / `model_panel_index_of` 解释，
//! 禁止再把 `selected_model_index` 直接当 `model_list` 下标。

use super::{TuiState, ModelPanelFilter, ModelItem, model_preferred_items, InteractionMode};
use pony_agent_core::agent::model_selection::{
    ModelSelection, SessionModelSelectionRegistry,
};
use std::sync::Arc;

/// 统一导航空间总行数（随当前视图筛选变化）。
pub fn model_panel_len(state: &TuiState) -> usize {
    match state.model_panel_filter {
        ModelPanelFilter::All => state.model_list.len() + preferred_count(state),
        ModelPanelFilter::Preferred => preferred_count(state),
        ModelPanelFilter::SmartRoute => state.smart_route_items.len(),
    }
}

/// 优选栏行数（不克隆条目，供导航边界与索引偏移使用）。
fn preferred_count(state: &TuiState) -> usize {
    state
        .model_list
        .iter()
        .filter(|item| is_model_preferred(state, &item.id))
        .count()
}

/// 统一索引 → 模型条目。
pub fn model_panel_item_at(state: &TuiState, index: usize) -> Option<ModelItem> {
    match state.model_panel_filter {
        ModelPanelFilter::All => {
            let pref_count = preferred_count(state);
            if index < pref_count {
                model_preferred_items(state).get(index).cloned()
            } else {
                state.model_list.get(index - pref_count).cloned()
            }
        }
        ModelPanelFilter::Preferred => model_preferred_items(state).get(index).cloned(),
        ModelPanelFilter::SmartRoute => state.smart_route_items.get(index).cloned(),
    }
}

/// 模型 id → 统一索引：快捷键切换或列表刷新后重锚选中项，保证选中身份不漂移。
pub fn model_panel_index_of(state: &TuiState, id: &str) -> Option<usize> {
    match state.model_panel_filter {
        ModelPanelFilter::All => {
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
        ModelPanelFilter::Preferred => model_preferred_items(state)
            .iter()
            .position(|item| item.id == id),
        ModelPanelFilter::SmartRoute => state
            .smart_route_items
            .iter()
            .position(|item| item.id == id),
    }
}

/// 判断条目是否属于指定 provider：条目未带 provider_id 时按当前 provider 解释（与渲染口径一致）。
fn item_belongs_to_provider(item: &ModelItem, current_provider_id: &str, provider_id: &str) -> bool {
    let item_pid = if item.provider_id.trim().is_empty() {
        current_provider_id.trim()
    } else {
        item.provider_id.trim()
    };
    !provider_id.is_empty() && item_pid == provider_id
}

/// `(provider_id, model_id)` → 统一索引：跨提供商重锚时优先按复合键匹配，
/// 避免同名 `model_id` 在 All / Preferred / SmartRoute 任一视图漂移到另一 provider。
#[must_use]
pub fn model_panel_index_of_qualified(
    state: &TuiState,
    provider_id: &str,
    id: &str,
) -> Option<usize> {
    let pid = provider_id.trim();
    if !pid.is_empty() {
        let preferred = model_preferred_items(state);
        let find_qualified = |items: &[ModelItem]| {
            items.iter().position(|item| {
                item_belongs_to_provider(item, &state.current_provider_id, pid) && item.id == id
            })
        };
        match state.model_panel_filter {
            ModelPanelFilter::SmartRoute => {
                if let Some(pos) = find_qualified(&state.smart_route_items) {
                    return Some(pos);
                }
            }
            ModelPanelFilter::Preferred => {
                if let Some(pos) = find_qualified(&preferred) {
                    return Some(pos);
                }
            }
            ModelPanelFilter::All => {
                if let Some(pos) = find_qualified(&preferred) {
                    return Some(pos);
                }
                if let Some(pos) = find_qualified(&state.model_list) {
                    return Some(preferred.len() + pos);
                }
            }
        }
    }
    model_panel_index_of(state, id)
}

/// 判断字符串是否为桌面端/模板生成的内部模型 ID（例如 `model-<uuid>`、`model-<ts>-<hex>`、`model-<slug>-default`），
/// 与桌面端 `WorkspaceComposer.vue` 的 `INTERNAL_MODEL_NAME_PATTERN` 保持同口径（ASCII 大小写不敏感）。
pub(crate) fn is_internal_model_id(value: &str) -> bool {
    let trimmed = value.trim();
    let Some(prefix) = trimmed.get(..6) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case("model-") {
        return false;
    }
    let rest = &trimmed[6..];
    let is_uuid = {
        let mut parts = rest.split('-');
        let expected = [8usize, 4, 4, 4, 12];
        expected.iter().all(|&len| {
            parts
                .next()
                .is_some_and(|p| p.len() == len && p.bytes().all(|b| b.is_ascii_hexdigit()))
        }) && parts.next().is_none()
    };
    if is_uuid {
        return true;
    }
    if let Some((digits, hex)) = rest.split_once('-') {
        if !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
            && hex.len() == 6
            && hex.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return true;
        }
    }
    if rest.len() > 8
        && rest.is_char_boundary(rest.len() - 8)
        && rest[rest.len() - 8..].eq_ignore_ascii_case("-default")
    {
        let slug = &rest[..rest.len() - 8];
        if !slug.is_empty()
            && slug
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return true;
        }
    }
    false
}

/// 解析单条模型的展示标签：优先用户别名，其次有效模型名称，再其次上游模型名，最后回退模型 ID。
pub(crate) fn resolve_item_display_label(
    id: &str,
    name: &str,
    model: &str,
    alias: Option<&str>,
) -> Option<String> {
    if let Some(a) = alias.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(a.to_string());
    }
    let name = name.trim();
    if !name.is_empty() && !is_internal_model_id(name) {
        return Some(name.to_string());
    }
    let model = model.trim();
    if !model.is_empty() && !is_internal_model_id(model) {
        return Some(model.to_string());
    }
    let id = id.trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// 从 `providers.json` 视图同步默认模型、优选列表与智选池到 TUI 状态。
pub fn sync_model_preferences_from_view(
    state: &mut TuiState,
    view: &pony_agent_core::agent::config::ProviderRegistryView,
) {
    state.default_provider_id = view
        .selected_provider_id
        .as_deref()
        .and_then(|id| view.providers.iter().find(|p| p.id == id))
        .or_else(|| view.providers.first())
        .map(|p| p.id.clone());
    state.default_model_id = view.active_default_model_id().map(str::to_string);
    state.preferred_model_ids.clone_from(&view.preferred_model_ids);
    state.delegation_pool.clone_from(&view.delegation_pool);
    state.model_aliases.clear();
    let preferred_provider = if state.current_provider_id.trim().is_empty() {
        state.default_provider_id.as_deref()
    } else {
        Some(state.current_provider_id.trim())
    };
    let mut insert_provider = |provider: &pony_agent_core::agent::config::ProviderConfigView| {
        let pid = provider.id.trim();
        let pname = provider.name.trim();
        let entries: Vec<_> = provider
            .models
            .iter()
            .map(|model| {
                (
                    model.id.trim(),
                    model.model.trim(),
                    resolve_item_display_label(
                        &model.id,
                        &model.name,
                        &model.model,
                        model.alias.as_deref(),
                    ),
                )
            })
            .collect();
        // 第一遍：先写规范 `mid` 键（全部统一先写胜出，确保规范 ID 恒优先于 `upstream` 键）。
        for &(mid, _, ref label) in &entries {
            if mid.is_empty() {
                continue;
            }
            if !pid.is_empty() {
                state
                    .model_aliases
                    .entry(format!("{pid}/{mid}"))
                    .or_insert_with(|| label.clone());
            }
            if !pname.is_empty() {
                state
                    .model_aliases
                    .entry(format!("{pname}/{mid}"))
                    .or_insert_with(|| label.clone());
            }
            state
                .model_aliases
                .entry(mid.to_string())
                .or_insert_with(|| label.clone());
        }
        // 第二遍：再写 `upstream != mid` 的上游键（统一先写胜出，不覆盖规范 `mid` 或先序模型）。
        for &(mid, upstream, ref label) in &entries {
            if upstream.is_empty() || upstream == mid {
                continue;
            }
            if !pid.is_empty() {
                state
                    .model_aliases
                    .entry(format!("{pid}/{upstream}"))
                    .or_insert_with(|| label.clone());
            }
            if !pname.is_empty() {
                state
                    .model_aliases
                    .entry(format!("{pname}/{upstream}"))
                    .or_insert_with(|| label.clone());
            }
            state
                .model_aliases
                .entry(upstream.to_string())
                .or_insert_with(|| label.clone());
        }
    };
    // 优先写入当前/默认提供商的裸键，跨提供商冲突时以当前提供商为准。
    if let Some(target_pid) = preferred_provider {
        if let Some(provider) = view.providers.iter().find(|p| p.id.trim() == target_pid) {
            insert_provider(provider);
        }
    }
    for provider in &view.providers {
        if Some(provider.id.trim()) == preferred_provider {
            continue;
        }
        insert_provider(provider);
    }
}

impl TuiState {
    /// 解析模型展示名：优先返回用户自定义的模型别名，其次返回模型名称/上游模型名，未命中时回退原值。
    ///
    /// 纯内存查表（渲染期零读盘）：
    /// 1. 优先按 `{current_provider_id}/{raw}` 查表（兼容含 `/` 的模型名并防跨提供商串味）；
    /// 2. 直接按 `raw` 命中（支持 `provider/model` 或裸模型 ID/名）；
    /// 3. 兜底查 `model_list` 与 `smart_route_items`；
    /// 4. 全部未命中则返回 `raw` 原值。
    #[must_use]
    pub fn resolve_model_display_label(&self, raw: &str) -> String {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return String::new();
        }
        let current_pid = self.current_provider_id.trim();
        if !current_pid.is_empty() {
            if let Some(entry) = self.model_aliases.get(&format!("{current_pid}/{trimmed}")) {
                return entry
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| trimmed.to_string(), str::to_string);
            }
        }
        if let Some(entry) = self.model_aliases.get(trimmed) {
            return entry
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map_or_else(|| trimmed.to_string(), str::to_string);
        }
        let find_in_items = |items: &[ModelItem], allow_bare_cross_provider: bool| -> Option<Option<String>> {
            let label_of = |item: &ModelItem| {
                resolve_item_display_label(&item.id, &item.name, &item.model, item.alias.as_deref())
            };
            if let Some(found) = items.iter().find_map(|item| {
                let item_pid = item.provider_id.trim();
                let qualified_id = (!item_pid.is_empty())
                    .then(|| format!("{item_pid}/{}", item.id.trim()));
                let qualified_model = (!item_pid.is_empty())
                    .then(|| format!("{item_pid}/{}", item.model.trim()));
                let qualified_match = qualified_id.as_deref() == Some(trimmed)
                    || qualified_model.as_deref() == Some(trimmed);
                qualified_match.then(|| label_of(item))
            }) {
                return Some(found);
            }
            items.iter().find_map(|item| {
                let item_pid = item.provider_id.trim();
                let direct_match = (item.id.trim() == trimmed || item.model.trim() == trimmed)
                    && (allow_bare_cross_provider
                        || current_pid.is_empty()
                        || item_pid.is_empty()
                        || item_pid == current_pid);
                direct_match.then(|| label_of(item))
            })
        };
        if let Some(found) = find_in_items(&self.model_list, true)
            .or_else(|| find_in_items(&self.smart_route_items, false))
        {
            return found.unwrap_or_else(|| trimmed.to_string());
        }
        trimmed.to_string()
    }
}

/// C7 落盘：把选中的模型写回 `providers.json` 的 `selected_model_id`（当前 provider 槽位）。
/// 返回是否落盘成功——会话级「已选未用」必须以此为门控（失败则不写）。
/// 两条失败都不静默吞：用户会以为选择已持久化，重启才发现回退，正是 C7 要消灭的缺陷形态。
pub fn persist_selected_model(state: &mut TuiState, model_id: &str) -> bool {
    let registry = state.registry_store();
    let mut view = registry.load_view();
    let Some(provider) = view
        .providers
        .iter_mut()
        .find(|p| p.id == state.current_provider_id)
    else {
        state.set_status_notice(format!(
            "模型切换未落盘: 当前提供商 {} 不在注册表中",
            state.current_provider_id
        ));
        return false;
    };
    provider.selected_model_id = Some(model_id.to_string());
    if let Err(error) = registry.save_view(view) {
        state.set_status_notice(format!("模型切换保存失败: {error}"));
        return false;
    }
    true
}

/// 契约 §1.2：把「用户已选、尚未被任何真实调用消费」写进会话级两态状态。
/// 未接线 / 宿主拒绝空身份都静默跳过：落盘已成功、界面已说「已切换」，再弹提示只会误导用户。
pub fn publish_session_model_selection(state: &TuiState, model_id: &str) {
    let Some(registry) = state.model_selection_registry.as_ref() else {
        return;
    };
    registry.set_pending(
        &state.session_id,
        ModelSelection {
            provider_id: state.current_provider_id.clone(),
            model_id: model_id.to_string(),
            reasoning_effort: state.reasoning_effort,
        },
    );
}

/// 契约 §1.2：注入会话级注册表（唯一生产调用点：`run_tui` 拿到控制面之后）。
pub fn attach_model_selection_registry(
    state: &mut TuiState,
    registry: Arc<SessionModelSelectionRegistry>,
) {
    state.model_selection_registry = Some(registry);
}

pub fn is_model_preferred(state: &TuiState, model_id: &str) -> bool {
    let needle = model_id.trim();
    !needle.is_empty() && state.preferred_model_ids.iter().any(|id| id.trim() == needle)
}

/// 精确匹配（仅比较选择器字面量）。渲染/快捷键等消费方请改用
/// [`is_model_item_in_delegation_pool`]，它会按 `smart_route_items` 快照与别名口径判定。
pub fn is_model_in_delegation_pool(state: &TuiState, model_id: &str) -> bool {
    let needle = model_id.trim();
    !needle.is_empty() && state.delegation_pool.iter().any(|id| id.trim() == needle)
}

/// 按「`smart_route_items` 快照优先，否则别名口径」判定某个模型是否在智选池中。
///
/// 单源封装，避免调用方各自拼接别名导致口径漂移。
#[must_use]
pub fn is_model_item_in_delegation_pool(
    state: &TuiState,
    provider_id: &str,
    id: &str,
    model: &str,
) -> bool {
    let pid = provider_id.trim();
    if !state.smart_route_items.is_empty() {
        return state
            .smart_route_items
            .iter()
            .any(|s| s.id == id && (pid.is_empty() || s.provider_id == pid));
    }
    let aliases = delegation_pool_aliases(provider_id, id, model);
    aliases
        .iter()
        .any(|alias| is_model_in_delegation_pool(state, alias))
}

/// 兼容 `provider/id`、`provider/model`、`id`、`model` 四种口径判定模型是否在智选池中。
#[must_use]
pub fn delegation_pool_aliases(provider_id: &str, model_id: &str, model_name: &str) -> Vec<String> {
    let pid = provider_id.trim();
    let mid = model_id.trim();
    let mval = model_name.trim();
    let mut out = Vec::with_capacity(4);
    if !pid.is_empty() && !mid.is_empty() {
        out.push(format!("{pid}/{mid}"));
    }
    if !pid.is_empty() && !mval.is_empty() && mval != mid {
        out.push(format!("{pid}/{mval}"));
    }
    if !mid.is_empty() {
        out.push(mid.to_string());
    }
    if !mval.is_empty() && mval != mid {
        out.push(mval.to_string());
    }
    out
}

impl TuiState {
    pub fn open_model_selector(&mut self, list: Vec<ModelItem>) {
        self.model_list = list;
        self.model_panel_filter = ModelPanelFilter::All;
        // 每次打开都与磁盘 providers.json 对齐（单一真源）。
        let store = self.registry_store();
        let view = store.load_view();
        crate::sync_model_preferences_from_view(self, &view);
        self.smart_route_items = crate::tui::model_window_editor::smart_route_model_items(&store);
        self.selected_model_index = self
            .default_model_id
            .as_ref()
            .and_then(|id| model_panel_index_of(self, id))
            .unwrap_or(0);
        // 覆盖层：进入前模式入栈，关闭时按栈恢复（PlanMode 等非 Normal 模式不被静默丢弃）。
        self.begin_overlay(InteractionMode::SelectingModel);
    }

    pub fn cycle_model_panel_filter(&mut self) {
        let anchor = model_panel_item_at(self, self.selected_model_index)
            .map(|item| (item.provider_id, item.id));
        self.model_panel_filter = self.model_panel_filter.next();
        let total = model_panel_len(self);
        self.selected_model_index = match anchor {
            Some((provider_id, id)) => {
                let index = model_panel_index_of_qualified(self, &provider_id, &id)
                    .or_else(|| model_panel_index_of(self, &id));
                match (index, total) {
                    (Some(pos), _) if pos < total => pos,
                    (_, 0) => 0,
                    _ => total.saturating_sub(1),
                }
            }
            None => 0,
        };
    }

    pub fn cancel_model_selector(&mut self) {
        self.end_overlay();
        self.model_list.clear();
    }

    pub fn next_model(&mut self) {
        let total = model_panel_len(self);
        if total > 0 && self.selected_model_index + 1 < total {
            self.selected_model_index += 1;
        }
    }

    pub fn prev_model(&mut self) {
        if self.selected_model_index > 0 {
            self.selected_model_index -= 1;
        }
    }

    pub fn select_current_model(&mut self) -> Option<ModelItem> {
        let picked = model_panel_item_at(self, self.selected_model_index);
        if let Some(ref m) = picked {
            let switched_provider =
                !m.provider_id.trim().is_empty() && m.provider_id != self.current_provider_id;
            if switched_provider {
                self.current_provider_id.clone_from(&m.provider_id);
                let store = self.registry_store();
                crate::sync_model_preferences_from_view(self, &store.load_view());
            }
            self.model.clone_from(&m.id);
            if let Some(tokens) = m.context_window_tokens {
                self.context_window_tokens = tokens;
            }
            let display_name = resolve_item_display_label(
                &m.id,
                &m.name,
                &m.model,
                m.alias.as_deref(),
            )
            .unwrap_or_else(|| m.id.clone());
            self.status_text = format!("Switched model to {display_name}");
            // C7：落盘失败则不写会话级状态，避免「本次生效、重启回退」自相矛盾（契约 §1.2 / A1）。
            if persist_selected_model(self, &m.id) {
                publish_session_model_selection(self, &m.id);
            }
            // 覆盖层退出必须按栈恢复（不能硬写 Normal，否则会丢掉 PlanMode）。
            self.end_overlay();
        } else {
            // 空视图：保持选择面板打开，避免把「无模型可选」静默当作已确认。
            self.set_status_notice("当前视图没有可选模型");
        }
        picked
    }
}
