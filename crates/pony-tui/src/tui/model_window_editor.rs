//! `/models` 面板的模型能力编辑器（面板内 `w`）。
//!
//! ## 为什么需要它
//!
//! 上下文窗口、布尔能力与采样策略都是**逐模型配置**（`providers[].models[]`），
//! 本编辑器提供 TUI 内直接编辑入口：
//! - 上下文窗口（常用规格快选 + `200000` / `200K` / `1M` 手输，留空恢复跟随预设）
//! - 多模态输入（图片 / 视频 / 音频）
//! - 核心能力（工具 / 流式 / 推理）
//! - 多模态输出（图片 / 视频 / 音频）
//! - 最大输出（常用规格快选 + `8000` / `64K` 手输）
//! - 采样温度（`←`/`→` 按 0.1 步进 + 手输 `0.0` ~ `2.0`）
//!
//! ## 纪律
//!
//! - **写入走 `agent::model_window`**：定点改键，未声明的模型保持未声明（不会被
//!   「保存一次就全部固化成默认值」）；本模块不碰 `save_view`。
//! - **留空 / `-` = 恢复跟随预设**（删键），不是写 0、也不是写预设默认值。
//! - **改布尔能力才落能力族**：预设分支会忽略声明布尔值，故仅当布尔能力与生效值
//!   存在差异时切 `capabilityPreset=custom` 并显式落全部 9 项布尔能力；只改窗口 /
//!   最大输出 / 采样温度时不固化 `custom`。
//! - **失败不静默**：解析错误 / 未命中模型 / 落盘失败一律留在面板里显示，不关面板、不谎报成功。
//! - 面板渲染只读 `state`（窗口与能力在列表构建时一次读盘），不在每帧访问文件系统。

use super::*;
use pony_agent_core::agent::config::{
    normalize_model_note, ModelTier, DEFAULT_CONTEXT_WINDOW_TOKENS, MODEL_NOTE_MAX_CHARS,
};
use pony_agent_core::agent::model_window::{
    find_context_window, format_context_window, format_temperature, list_context_windows,
    parse_context_window_input, parse_max_output_tokens_input, parse_temperature_input,
    update_model_capabilities, ModelCapabilitiesPatch, ModelCapabilityFlags,
    ModelCoreCapabilities, ModelInputCapabilities, ModelOutputCapabilities, CONTEXT_WINDOW_PRESETS,
    MAX_OUTPUT_TOKEN_PRESETS, MAX_TEMPERATURE, MIN_TEMPERATURE, TEMPERATURE_STEP,
};

/// 编辑器内的字段焦点（6 行依次切换）：
/// 上下文窗口 → 多模态输入 → 核心能力 → 多模态输出 → 最大输出 → 采样温度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CapabilityFocus {
    Window,
    Inputs,
    Core,
    Outputs,
    MaxOutput,
    Temperature,
    Tier,
    Note,
}

impl CapabilityFocus {
    const fn next(self) -> Self {
        match self {
            Self::Window => Self::Inputs,
            Self::Inputs => Self::Core,
            Self::Core => Self::Outputs,
            Self::Outputs => Self::MaxOutput,
            Self::MaxOutput => Self::Temperature,
            Self::Temperature => Self::Tier,
            Self::Tier => Self::Note,
            Self::Note => Self::Window,
        }
    }

    const fn prev(self) -> Self {
        match self {
            Self::Window => Self::Note,
            Self::Inputs => Self::Window,
            Self::Core => Self::Inputs,
            Self::Outputs => Self::Core,
            Self::MaxOutput => Self::Outputs,
            Self::Temperature => Self::MaxOutput,
            Self::Tier => Self::Temperature,
            Self::Note => Self::Tier,
        }
    }
}

/// 正在编辑的模型能力。`None`（`TuiState::model_window_edit`）= 编辑器未打开。
#[derive(Debug, Clone, PartialEq)]
pub struct ModelWindowEditState {
    pub provider_id: String,
    pub provider_name: String,
    pub model_id: String,
    /// 线上模型名（确认「改的是哪个模型」用，和 id 可能不同）。
    pub model: String,
    pub model_name: String,
    /// 磁盘上的显式声明（`None` = 未声明）。
    pub declared: Option<u32>,
    /// 生效窗口（声明 > 预设补缺）。
    pub effective: Option<u32>,
    /// 上下文窗口输入缓冲（预填声明值；未声明时留空 = 保持跟随预设）。
    pub buffer: String,
    /// 打开编辑器时的生效输入模态（回车保存时用来判断「真的改了吗」）。
    pub original_inputs: ModelInputCapabilities,
    /// 当前勾选的输入模态。
    pub inputs: ModelInputCapabilities,
    /// 打开编辑器时的生效核心能力。
    pub original_core: ModelCoreCapabilities,
    /// 当前勾选的核心能力。
    pub core: ModelCoreCapabilities,
    /// 打开编辑器时的生效输出模态。
    pub original_outputs: ModelOutputCapabilities,
    /// 当前勾选的输出模态。
    pub outputs: ModelOutputCapabilities,
    /// 打开编辑器时的最大输出长度。
    pub original_max_output_tokens: u32,
    /// 最大输出长度输入缓冲。
    pub max_output_buffer: String,
    /// 打开编辑器时的采样温度。
    pub original_temperature: f32,
    /// 采样温度输入缓冲。
    pub temperature_buffer: String,
    /// 打开编辑器时的显式等级声明。
    pub original_declared_tier: Option<ModelTier>,
    /// 当前选择的等级声明（`None` = 跟随预设推断）。
    pub declared_tier: Option<ModelTier>,
    /// 当前生效等级（含预设推断，供回显提示）。
    pub effective_tier: Option<ModelTier>,
    /// 打开编辑器时的备注。
    pub original_note: Option<String>,
    /// 简短备注输入缓冲（上限 60 字符）。
    pub note_buffer: String,
    pub(crate) focus: CapabilityFocus,
    /// 输入模态焦点下高亮的项：0 图片 / 1 视频 / 2 音频。
    pub input_index: usize,
    /// 核心能力焦点下高亮的项：0 工具 / 1 流式 / 2 推理。
    pub core_index: usize,
    /// 输出模态焦点下高亮的项：0 图片 / 1 视频 / 2 音频。
    pub output_index: usize,
    /// 上次提交的错误（解析失败 / 未命中 / 落盘失败），成功提交时清空。
    pub error: Option<String>,
}

impl ModelWindowEditState {
    /// 「当前生效窗口」的人读文案（含来源）：`200K（声明）` / `256K（预设）`。
    pub fn effective_label(&self) -> String {
        let value = self
            .effective
            .map(format_context_window)
            .unwrap_or_else(|| "—".to_string());
        if self.declared.is_some() {
            format!("{value}（声明）")
        } else {
            format!("{value}（预设）")
        }
    }

    /// 提交后要展示的新值提示（用于状态通知，不参与判定）。
    pub fn is_following_preset(&self) -> bool {
        self.declared.is_none()
    }

    fn current_window_tokens(&self) -> Option<u32> {
        parse_context_window_input(&self.buffer)
            .ok()
            .flatten()
            .or(self.effective)
    }

    fn current_max_output_tokens(&self) -> u32 {
        parse_max_output_tokens_input(&self.max_output_buffer)
            .ok()
            .unwrap_or(self.original_max_output_tokens)
    }

    fn current_temperature(&self) -> f32 {
        parse_temperature_input(&self.temperature_buffer)
            .ok()
            .unwrap_or(self.original_temperature)
    }

    fn cycle_preset(&mut self, step: isize) {
        let next = next_preset_value(CONTEXT_WINDOW_PRESETS, self.current_window_tokens(), step);
        self.buffer = format_context_window(next);
        self.error = None;
    }

    fn cycle_max_output_preset(&mut self, step: isize) {
        let next = next_preset_value(
            MAX_OUTPUT_TOKEN_PRESETS,
            Some(self.current_max_output_tokens()),
            step,
        );
        self.max_output_buffer = format_context_window(next);
        self.error = None;
    }

    fn step_temperature(&mut self, step: isize) {
        let delta = if step < 0 {
            -TEMPERATURE_STEP
        } else {
            TEMPERATURE_STEP
        };
        let next = ((self.current_temperature() + delta)
            .clamp(MIN_TEMPERATURE, MAX_TEMPERATURE)
            * 10.0)
            .round()
            / 10.0;
        self.temperature_buffer = format_temperature(next);
        self.error = None;
    }

    fn move_toggle_cursor(&mut self, delta: isize) {
        let cursor = match self.focus {
            CapabilityFocus::Inputs => &mut self.input_index,
            CapabilityFocus::Core => &mut self.core_index,
            CapabilityFocus::Outputs => &mut self.output_index,
            _ => return,
        };
        *cursor = wrap_index(*cursor, 3, delta);
    }

    fn toggle_current_switch(&mut self) {
        match self.focus {
            CapabilityFocus::Inputs => match self.input_index {
                0 => self.inputs.image = !self.inputs.image,
                1 => self.inputs.video = !self.inputs.video,
                _ => self.inputs.audio = !self.inputs.audio,
            },
            CapabilityFocus::Core => match self.core_index {
                0 => self.core.tools = !self.core.tools,
                1 => self.core.streaming = !self.core.streaming,
                _ => self.core.reasoning = !self.core.reasoning,
            },
            CapabilityFocus::Outputs => match self.output_index {
                0 => self.outputs.image = !self.outputs.image,
                1 => self.outputs.video = !self.outputs.video,
                _ => self.outputs.audio = !self.outputs.audio,
            },
            _ => return,
        }
        self.error = None;
    }

    fn active_text_buffer_mut(&mut self) -> Option<&mut String> {
        match self.focus {
            CapabilityFocus::Window => Some(&mut self.buffer),
            CapabilityFocus::MaxOutput => Some(&mut self.max_output_buffer),
            CapabilityFocus::Temperature => Some(&mut self.temperature_buffer),
            CapabilityFocus::Note => Some(&mut self.note_buffer),
            CapabilityFocus::Inputs
            | CapabilityFocus::Core
            | CapabilityFocus::Outputs
            | CapabilityFocus::Tier => None,
        }
    }

    fn cycle_tier(&mut self, step: isize) {
        const TIER_CYCLE: [Option<ModelTier>; 4] = [
            None,
            Some(ModelTier::Light),
            Some(ModelTier::Standard),
            Some(ModelTier::Advanced),
        ];
        let idx = TIER_CYCLE
            .iter()
            .position(|t| *t == self.declared_tier)
            .unwrap_or(0);
        let next = wrap_index(idx, TIER_CYCLE.len(), step);
        self.declared_tier = TIER_CYCLE[next];
        self.error = None;
    }

    fn handle_horizontal_step(&mut self, step: isize) {
        match self.focus {
            CapabilityFocus::Window => self.cycle_preset(step),
            CapabilityFocus::Inputs | CapabilityFocus::Core | CapabilityFocus::Outputs => {
                self.move_toggle_cursor(step);
            }
            CapabilityFocus::MaxOutput => self.cycle_max_output_preset(step),
            CapabilityFocus::Temperature => self.step_temperature(step),
            CapabilityFocus::Tier => self.cycle_tier(step),
            CapabilityFocus::Note => {}
        }
    }

    fn push_typed_char(&mut self, ch: char) -> bool {
        if self.focus == CapabilityFocus::Note {
            if ch.is_control() {
                return false;
            }
            if self.note_buffer.chars().count() >= MODEL_NOTE_MAX_CHARS {
                self.error = Some(format!("简短备注最多 {MODEL_NOTE_MAX_CHARS} 个字符"));
                return false;
            }
            self.note_buffer.push(ch);
            self.error = None;
            return true;
        }
        let allowed = match self.focus {
            CapabilityFocus::Window | CapabilityFocus::MaxOutput => accepts_window_char(ch),
            CapabilityFocus::Temperature => accepts_temperature_char(ch),
            CapabilityFocus::Inputs
            | CapabilityFocus::Core
            | CapabilityFocus::Outputs
            | CapabilityFocus::Tier
            | CapabilityFocus::Note => false,
        };
        if !allowed {
            return false;
        }
        if let Some(buf) = self.active_text_buffer_mut() {
            buf.push(ch);
            self.error = None;
            return true;
        }
        false
    }

    fn current_flags(&self) -> ModelCapabilityFlags {
        ModelCapabilityFlags {
            core: self.core,
            input_media: self.inputs,
            output_media: self.outputs,
        }
    }

    fn original_flags(&self) -> ModelCapabilityFlags {
        ModelCapabilityFlags {
            core: self.original_core,
            input_media: self.original_inputs,
            output_media: self.original_outputs,
        }
    }
}

fn wrap_index(current: usize, count: usize, delta: isize) -> usize {
    if delta < 0 {
        if current == 0 {
            count - 1
        } else {
            current - 1
        }
    } else if current + 1 >= count {
        0
    } else {
        current + 1
    }
}

fn next_preset_value(presets: &[u32], current: Option<u32>, step: isize) -> u32 {
    let index = current.and_then(|tokens| presets.iter().position(|preset| *preset == tokens));
    let len = presets.len();
    let next = if step < 0 {
        index.map_or(len - 1, |idx| if idx == 0 { len - 1 } else { idx - 1 })
    } else {
        index.map_or(0, |idx| (idx + 1) % len)
    };
    presets[next]
}

fn entry_to_model_item(
    entry: pony_agent_core::agent::model_window::ModelContextWindow,
) -> ModelItem {
    ModelItem {
        id: entry.model_id,
        name: entry.model_name,
        model: entry.model,
        provider_id: entry.provider_id,
        provider_name: entry.provider_name,
        declared_context_window: entry.declared,
        context_window_tokens: entry.effective,
        declared_tier: entry.declared_tier,
        tier: entry.effective_tier,
        note: entry.note,
    }
}

/// 某个 provider 的模型行：窗口声明、生效等级与简短备注随行携带，渲染期不读盘。
pub fn model_items_for_provider(
    store: &ProviderRegistryStore,
    provider_id: &str,
) -> Vec<ModelItem> {
    list_context_windows(store)
        .into_iter()
        .filter(|entry| entry.provider_id == provider_id)
        .map(entry_to_model_item)
        .collect()
}

fn smart_route_display_rank(tier: Option<ModelTier>) -> u8 {
    match tier {
        Some(ModelTier::Advanced) => 0,
        Some(ModelTier::Standard) => 1,
        Some(ModelTier::Light) => 2,
        None => 3,
    }
}

/// 跨所有提供商汇总已加入智选（Smart Route）的模型，按「高阶 → 标准 → 轻量 → 未分级」排序。
///
/// 直接复用核心路由 `build_delegation_pool_entries` 作为单一真源，避免 TUI 与路由匹配口径漂移。
pub fn smart_route_model_items(store: &ProviderRegistryStore) -> Vec<ModelItem> {
    let view = store.load_view();
    let resolved = pony_agent_core::agent::provider_delegation::build_delegation_pool_entries(&view);
    if resolved.is_empty() {
        return Vec::new();
    }
    let allowed: std::collections::HashSet<(String, String)> = resolved
        .into_iter()
        .map(|entry| (entry.provider_id, entry.model_id))
        .collect();
    let mut items: Vec<ModelItem> = list_context_windows(store)
        .into_iter()
        .filter(|entry| allowed.contains(&(entry.provider_id.clone(), entry.model_id.clone())))
        .map(entry_to_model_item)
        .collect();
    items.sort_by(|a, b| {
        smart_route_display_rank(a.tier)
            .cmp(&smart_route_display_rank(b.tier))
            .then_with(|| a.provider_name.cmp(&b.provider_name))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.id.cmp(&b.id))
    });
    items
}

impl TuiState {
    /// 打开「模型能力」编辑器：目标 = 模型面板当前高亮项 + 当前活动 provider。
    ///
    /// 返回 `Err` 时面板保持原样（不进入编辑态），由调用方把原因写进状态提示。
    pub fn open_model_window_editor(&mut self) -> Result<(), String> {
        let Some(item) = model_panel_item_at(self, self.selected_model_index) else {
            return Err("模型面板为空，没有可编辑的模型".to_string());
        };
        let provider_id = if item.provider_id.trim().is_empty() {
            resolve_active_provider_id(self).unwrap_or_else(|| self.current_provider_id.clone())
        } else {
            item.provider_id.clone()
        };
        let store = self.registry_store();
        let entry = find_context_window(&store, &provider_id, &item.id)
            .ok_or_else(|| format!("注册表里没有模型 `{}`（{provider_id}）", item.name))?;

        self.model_window_edit = Some(ModelWindowEditState {
            provider_id: entry.provider_id,
            provider_name: entry.provider_name,
            model_id: entry.model_id,
            model: entry.model,
            model_name: entry.model_name,
            // 预填「已声明的值」：未声明时留空，回车即保持跟随预设，不会误写一个默认值。
            buffer: entry
                .declared
                .map(|tokens| tokens.to_string())
                .unwrap_or_default(),
            declared: entry.declared,
            effective: entry.effective,
            original_inputs: entry.inputs,
            inputs: entry.inputs,
            original_core: entry.core,
            core: entry.core,
            original_outputs: entry.outputs,
            outputs: entry.outputs,
            original_max_output_tokens: entry.max_output_tokens,
            max_output_buffer: entry.max_output_tokens.to_string(),
            original_temperature: entry.temperature,
            temperature_buffer: format_temperature(entry.temperature),
            original_declared_tier: entry.declared_tier,
            declared_tier: entry.declared_tier,
            effective_tier: entry.effective_tier,
            original_note: entry.note.clone(),
            note_buffer: entry.note.unwrap_or_default(),
            focus: CapabilityFocus::Window,
            input_index: 0,
            core_index: 0,
            output_index: 0,
            error: None,
        });
        // 覆盖层入栈：编辑器退出后回到模型面板，而不是裸 Normal（面板仍开着）。
        self.begin_overlay(InteractionMode::EditingModelWindow);
        Ok(())
    }

    /// 编辑器按键裁决。返回 `true` 表示界面需要重绘。
    ///
    /// 模态吸收：除本节列出的键外一律吞掉，绝不漏进 Composer（否则窗口数字会被当成
    /// 用户消息发出去）。
    pub fn handle_model_window_editor_key(&mut self, key: &crossterm::event::KeyEvent) -> bool {
        if self.model_window_edit.is_none() {
            return false;
        }
        match key.code {
            KeyCode::Esc => {
                self.cancel_model_window_editor();
                true
            }
            KeyCode::Enter => self.commit_model_window_editor(),
            KeyCode::Tab | KeyCode::Down => {
                if let Some(edit) = self.model_window_edit.as_mut() {
                    edit.focus = edit.focus.next();
                    edit.error = None;
                }
                true
            }
            KeyCode::BackTab | KeyCode::Up => {
                if let Some(edit) = self.model_window_edit.as_mut() {
                    edit.focus = edit.focus.prev();
                    edit.error = None;
                }
                true
            }
            KeyCode::Left => {
                if let Some(edit) = self.model_window_edit.as_mut() {
                    edit.handle_horizontal_step(-1);
                }
                true
            }
            KeyCode::Right => {
                if let Some(edit) = self.model_window_edit.as_mut() {
                    edit.handle_horizontal_step(1);
                }
                true
            }
            KeyCode::Char(' ')
                if self.model_window_edit.as_ref().is_some_and(|edit| {
                    matches!(
                        edit.focus,
                        CapabilityFocus::Inputs | CapabilityFocus::Core | CapabilityFocus::Outputs
                    )
                }) =>
            {
                if let Some(edit) = self.model_window_edit.as_mut() {
                    edit.toggle_current_switch();
                }
                true
            }
            KeyCode::Backspace => {
                if let Some(edit) = self.model_window_edit.as_mut() {
                    if let Some(buf) = edit.active_text_buffer_mut() {
                        buf.pop();
                        edit.error = None;
                    }
                }
                true
            }
            KeyCode::Delete => {
                if let Some(edit) = self.model_window_edit.as_mut() {
                    if let Some(buf) = edit.active_text_buffer_mut() {
                        buf.clear();
                        edit.error = None;
                    }
                }
                true
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(edit) = self.model_window_edit.as_mut() {
                    if let Some(buf) = edit.active_text_buffer_mut() {
                        buf.clear();
                        edit.error = None;
                    }
                }
                true
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => self
                .model_window_edit
                .as_mut()
                .is_some_and(|edit| edit.push_typed_char(ch)),
            _ => false,
        }
    }

    /// 提交编辑器输入。返回 `true` 表示界面需要重绘（成功或失败都重绘：失败要显示原因）。
    pub fn commit_model_window_editor(&mut self) -> bool {
        let Some(edit) = self.model_window_edit.as_ref() else {
            return false;
        };
        let provider_id = edit.provider_id.clone();
        let model_id = edit.model_id.clone();
        let model = edit.model.clone();
        let model_name = edit.model_name.clone();
        let declared_window = edit.declared;
        let current_flags = edit.current_flags();
        let original_flags = edit.original_flags();
        let original_max_output = edit.original_max_output_tokens;
        let original_temp = edit.original_temperature;
        let original_declared_tier = edit.original_declared_tier;
        let desired_declared_tier = edit.declared_tier;
        let original_note = edit.original_note.clone();
        let desired_note = normalize_model_note(&edit.note_buffer);

        let parsed_window = match parse_context_window_input(&edit.buffer) {
            Ok(value) => value,
            Err(error) => return self.fail_model_window_editor(error),
        };
        let parsed_max_output = match parse_max_output_tokens_input(&edit.max_output_buffer) {
            Ok(value) => value,
            Err(error) => return self.fail_model_window_editor(error),
        };
        let parsed_temp = match parse_temperature_input(&edit.temperature_buffer) {
            Ok(value) => value,
            Err(error) => return self.fail_model_window_editor(error),
        };

        let window_changed = parsed_window != declared_window;
        let flags_changed = current_flags != original_flags;
        let max_output_changed = parsed_max_output != original_max_output;
        let temp_changed = (parsed_temp - original_temp).abs() > 1e-4;
        let tier_changed = desired_declared_tier != original_declared_tier;
        let note_changed = desired_note != original_note;

        // 没有任何变化就不写盘（避免「打开即保存」把文件 mtime 与内容无谓地刷一遍，
        // 也避免把预设补缺固化成显式声明）。
        if !window_changed
            && !flags_changed
            && !max_output_changed
            && !temp_changed
            && !tier_changed
            && !note_changed
        {
            let window = edit
                .effective
                .map(format_context_window)
                .unwrap_or_else(|| "—".to_string());
            self.model_window_edit = None;
            self.end_overlay();
            self.set_status_notice(format!("模型能力未变化 · {model_name} · {window}"));
            return true;
        }

        let patch = ModelCapabilitiesPatch {
            context_window: window_changed.then_some(parsed_window),
            flags: flags_changed.then_some(current_flags),
            max_output_tokens: max_output_changed.then_some(parsed_max_output),
            temperature: temp_changed.then_some(parsed_temp),
            tier: tier_changed.then_some(desired_declared_tier),
            note: note_changed.then_some(desired_note),
        };

        let store = self.registry_store();
        let entry = match update_model_capabilities(&store, &provider_id, &model_id, &patch) {
            Ok(entry) => entry,
            Err(error) => return self.fail_model_window_editor(error),
        };

        // 面板列表整份重读（同一 provider 下其它条目也可能被外部改过），
        // 再按模型 id 重锚选中项，避免刷新后高亮漂移到第一行。
        let list_provider_id = if self.current_provider_id.trim().is_empty() {
            provider_id.clone()
        } else {
            self.current_provider_id.clone()
        };
        self.model_list = model_items_for_provider(&store, &list_provider_id);
        self.smart_route_items = smart_route_model_items(&store);
        self.selected_model_index =
            model_panel_index_of_qualified(self, &provider_id, &model_id).unwrap_or(0);

        // 改的就是当前提供商下在用的模型 ⇒ 立即更新右上角上下文分母（不必等下一轮重读注册表）。
        let same_provider =
            self.current_provider_id.trim().is_empty() || provider_id == self.current_provider_id;
        if same_provider && (self.model == model_id || self.model == model) {
            self.context_window_tokens = entry
                .effective
                .or(entry.declared)
                .unwrap_or(DEFAULT_CONTEXT_WINDOW_TOKENS);
        }

        let window = entry
            .effective
            .map(format_context_window)
            .unwrap_or_else(|| "—".to_string());
        let notice = format!(
            "模型能力已更新 · {model_name} · 上下文 {window} · 多模态 {}",
            entry.inputs.label()
        );
        self.model_window_edit = None;
        self.end_overlay();
        self.set_status_notice(notice);
        true
    }

    fn fail_model_window_editor(&mut self, error: String) -> bool {
        if let Some(edit) = self.model_window_edit.as_mut() {
            edit.error = Some(error);
        }
        true
    }

    /// 取消编辑：丢弃缓冲，回到模型面板（不写盘）。
    pub fn cancel_model_window_editor(&mut self) {
        self.model_window_edit = None;
        if self.mode == InteractionMode::EditingModelWindow {
            self.end_overlay();
        }
    }
}

fn accepts_window_char(ch: char) -> bool {
    ch.is_ascii_digit() || matches!(ch, 'k' | 'K' | 'm' | 'M' | '_' | '.')
}

fn accepts_temperature_char(ch: char) -> bool {
    ch.is_ascii_digit() || ch == '.'
}

/// 居中面板矩形（`panel_rect` 是 `ui()` 里的局部闭包，模块内不可见；
/// 这里只做「限宽限高 + 居中」，与 `render_pending_empty_state` 同口径）。
fn editor_rect(area: Rect, want_w: u16, want_h: u16) -> Rect {
    let width = want_w.min(area.width.saturating_sub(4)).max(20);
    let height = want_h.min(area.height.saturating_sub(2)).max(6);
    Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    }
}

fn field_label_span(
    label: &str,
    active: CapabilityFocus,
    target: CapabilityFocus,
) -> Span<'static> {
    let focused = active == target;
    let marker = if focused { "› " } else { "  " };
    let style = if focused {
        Style::default().fg(theme::ACCENT)
    } else {
        faint()
    };
    Span::styled(format!("  {marker}{label}  "), style)
}

fn caret_span(tick: usize, active: CapabilityFocus, target: CapabilityFocus) -> Span<'static> {
    let text = if tick % 2 == 0 && active == target {
        CARET
    } else {
        ""
    };
    Span::styled(text, Style::default().fg(theme::ACCENT))
}

fn render_toggle_row(
    label: &str,
    items: [(&str, bool); 3],
    active: CapabilityFocus,
    target: CapabilityFocus,
    cursor: usize,
) -> Line<'static> {
    let mut spans = vec![field_label_span(label, active, target)];
    for (index, (name, enabled)) in items.into_iter().enumerate() {
        let selected = active == target && index == cursor;
        let check = if enabled { GLYPH_CHECK } else { GLYPH_CROSS };
        let lead = if selected { "▸" } else { " " };
        let style = if selected {
            Style::default().fg(theme::ACCENT)
        } else if enabled {
            ink()
        } else {
            faint()
        };
        // 勾选符号恒灰（`theme::CHECK`）：焦点由 `▸` 与文字色表达，勾选不参与强调色。
        // 禁用态 `✘` 与同行的 name 同档（`faint()`），避免一行内出现两种灰。
        let check_style = if enabled {
            Style::default().fg(theme::CHECK)
        } else {
            faint()
        };
        spans.push(Span::styled(format!("{lead}{name} "), style));
        spans.push(Span::styled(format!("{check} "), check_style));
    }
    Line::from(spans)
}

fn render_preset_row(presets: &[u32], current: Option<u32>) -> Line<'static> {
    let mut spans = vec![Span::styled("     常用规格  ", faint())];
    for preset in presets {
        let label = format_context_window(*preset);
        let selected = current == Some(*preset);
        let text = if selected {
            format!("[{label}]")
        } else {
            format!(" {label} ")
        };
        spans.push(Span::styled(
            text,
            if selected {
                Style::default().fg(theme::ACCENT)
            } else {
                faint()
            },
        ));
    }
    Line::from(spans)
}

/// 编辑器面板渲染（独立于 `ui()`，只在 `EditingModelWindow` 时被调用）。
pub fn render(f: &mut Frame, state: &TuiState) {
    let Some(edit) = state.model_window_edit.as_ref() else {
        return;
    };
    let rect = editor_rect(f.area(), 82, 21);
    let body = draw_panel(
        f,
        rect,
        "模型能力",
        "↑/↓/tab 切字段 · ←/→ 选规格/项 · 空格 开关 · ↵ 保存 · esc 取消",
    );
    let inner_w = body.width as usize;

    let mut rows: Vec<Line<'static>> = vec![
        Line::from(vec![
            Span::styled(format!("  {:<8}", "提供商"), faint()),
            Span::styled(edit.provider_name.clone(), muted()),
        ]),
        Line::from(vec![
            Span::styled(format!("  {:<8}", "模型"), faint()),
            Span::styled(edit.model_name.clone(), muted()),
        ]),
        Line::from(vec![
            Span::styled(format!("  {:<8}", "生效窗口"), faint()),
            Span::styled(edit.effective_label(), ink()),
        ]),
        blank(),
    ];

    // 1. 上下文窗口 + 常用规格
    let window_value = if edit.buffer.is_empty() {
        Span::styled(
            format!(
                "跟随预设（{}）",
                edit.effective
                    .map(format_context_window)
                    .unwrap_or_else(|| "—".to_string())
            ),
            faint(),
        )
    } else {
        Span::styled(edit.buffer.clone(), ink())
    };
    rows.push(Line::from(vec![
        field_label_span("上下文窗口", edit.focus, CapabilityFocus::Window),
        window_value,
        caret_span(state.spinner_tick, edit.focus, CapabilityFocus::Window),
    ]));
    rows.push(render_preset_row(
        CONTEXT_WINDOW_PRESETS,
        edit.current_window_tokens(),
    ));

    append_capability_rows(&mut rows, edit, state.spinner_tick);

    append_tier_and_note_rows(&mut rows, edit, state.spinner_tick, inner_w);

    f.render_widget(
        Paragraph::new(rows).style(Style::default().bg(theme::SURFACE)),
        body,
    );
}


fn append_capability_rows(
    rows: &mut Vec<Line<'static>>,
    edit: &ModelWindowEditState,
    spinner_tick: usize,
) {
    rows.push(render_toggle_row(
        "多模态输入",
        [
            ("图片", edit.inputs.image),
            ("视频", edit.inputs.video),
            ("音频", edit.inputs.audio),
        ],
        edit.focus,
        CapabilityFocus::Inputs,
        edit.input_index,
    ));
    rows.push(render_toggle_row(
        "核心能力  ",
        [
            ("工具", edit.core.tools),
            ("流式", edit.core.streaming),
            ("推理", edit.core.reasoning),
        ],
        edit.focus,
        CapabilityFocus::Core,
        edit.core_index,
    ));
    rows.push(render_toggle_row(
        "多模态输出",
        [
            ("图片", edit.outputs.image),
            ("视频", edit.outputs.video),
            ("音频", edit.outputs.audio),
        ],
        edit.focus,
        CapabilityFocus::Outputs,
        edit.output_index,
    ));
    let max_output_value = if edit.max_output_buffer.is_empty() {
        Span::styled("请输入正整数（如 64K）", faint())
    } else {
        Span::styled(edit.max_output_buffer.clone(), ink())
    };
    rows.push(Line::from(vec![
        field_label_span("最大输出  ", edit.focus, CapabilityFocus::MaxOutput),
        max_output_value,
        caret_span(spinner_tick, edit.focus, CapabilityFocus::MaxOutput),
    ]));
    rows.push(render_preset_row(
        MAX_OUTPUT_TOKEN_PRESETS,
        Some(edit.current_max_output_tokens()),
    ));
    let temp_value = if edit.temperature_buffer.is_empty() {
        Span::styled("0.0 ~ 2.0", faint())
    } else {
        Span::styled(edit.temperature_buffer.clone(), ink())
    };
    rows.push(Line::from(vec![
        field_label_span("采样温度  ", edit.focus, CapabilityFocus::Temperature),
        temp_value,
        caret_span(spinner_tick, edit.focus, CapabilityFocus::Temperature),
        Span::styled("   (←/→ ±0.1 · 0.0~2.0)", faint()),
    ]));
}

/// 按显示列宽从尾部保留最新输入（CJK 宽字符超宽时前加 `…`，保证光标与字数计数始终可见）。
fn tail_truncate_width(text: &str, max_width: usize) -> String {
    if str_width(text) <= max_width {
        return text.to_string();
    }
    if max_width <= 1 {
        return "…".to_string();
    }
    let budget = max_width - 1;
    let mut kept: Vec<char> = Vec::new();
    let mut used = 0;
    for ch in text.chars().rev() {
        let mut buf = [0u8; 4];
        let w = str_width(ch.encode_utf8(&mut buf));
        if used + w > budget {
            break;
        }
        kept.push(ch);
        used += w;
    }
    kept.reverse();
    let mut out = String::with_capacity(text.len());
    out.push('…');
    for ch in kept {
        out.push(ch);
    }
    out
}

fn append_tier_and_note_rows(
    rows: &mut Vec<Line<'static>>,
    edit: &ModelWindowEditState,
    spinner_tick: usize,
    inner_w: usize,
) {
    // 7. 能力等级（智选分层）
    let tier_display = match edit.declared_tier {
        Some(tier) => format!("{}（手动）", tier.display_label_zh()),
        None => match edit.effective_tier {
            Some(inferred) => format!("自动（推断：{}）", inferred.display_label_zh()),
            None => "自动（未分级）".to_string(),
        },
    };
    rows.push(Line::from(vec![
        field_label_span("能力等级  ", edit.focus, CapabilityFocus::Tier),
        Span::styled(
            tier_display,
            if edit.declared_tier.is_some() {
                Style::default().fg(theme::ACCENT).add_modifier(Modifier::BOLD)
            } else {
                ink()
            },
        ),
        Span::styled("   (←/→ 切换：自动/轻量/标准/高阶)", faint()),
    ]));

    // 8. 简短备注（≤60 字，注入智选上下文；CJK 超宽时尾部滑动窗口显示）
    let note_len = edit.note_buffer.chars().count();
    let counter_text = format!("   ({note_len}/{MODEL_NOTE_MAX_CHARS})");
    // 扣除标签 "  › 简短备注  " (16列) + 光标 (1列) + 计数宽度
    let note_budget = inner_w.saturating_sub(17 + str_width(&counter_text)).max(8);
    let note_value = if edit.note_buffer.is_empty() {
        Span::styled(
            truncate_width("可选，如：前端与样式强，响应快", note_budget),
            faint(),
        )
    } else {
        Span::styled(tail_truncate_width(&edit.note_buffer, note_budget), ink())
    };
    rows.push(Line::from(vec![
        field_label_span("简短备注  ", edit.focus, CapabilityFocus::Note),
        note_value,
        caret_span(spinner_tick, edit.focus, CapabilityFocus::Note),
        Span::styled(counter_text, faint()),
    ]));

    rows.push(Line::from(Span::styled(
        "  支持 200000 / 200K / 1M；留空 / - 跟随预设；空格 切换开关",
        faint(),
    )));
    if let Some(error) = edit.error.as_deref() {
        rows.push(Line::from(Span::styled(
            truncate_width(&format!("  {error}"), inner_w),
            Style::default().fg(theme::DANGER),
        )));
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    fn sample_edit_state() -> ModelWindowEditState {
        ModelWindowEditState {
            provider_id: "p".into(),
            provider_name: "P".into(),
            model_id: "m".into(),
            model: "m".into(),
            model_name: "M".into(),
            declared: Some(200_000),
            effective: Some(200_000),
            buffer: String::new(),
            original_inputs: ModelInputCapabilities::default(),
            inputs: ModelInputCapabilities::default(),
            original_core: ModelCoreCapabilities::default(),
            core: ModelCoreCapabilities::default(),
            original_outputs: ModelOutputCapabilities::default(),
            outputs: ModelOutputCapabilities::default(),
            original_max_output_tokens: 64_000,
            max_output_buffer: "64000".into(),
            original_temperature: 0.2,
            temperature_buffer: "0.2".into(),
            original_declared_tier: None,
            declared_tier: None,
            effective_tier: None,
            original_note: None,
            note_buffer: String::new(),
            focus: CapabilityFocus::Window,
            input_index: 0,
            core_index: 0,
            output_index: 0,
            error: None,
        }
    }

    #[test]
    fn accepts_only_window_expression_characters() {
        for ch in ['0', '9', 'k', 'K', 'm', 'M', '_', '.'] {
            assert!(accepts_window_char(ch), "{ch} 应被接受");
        }
        for ch in ['a', '中', '/', ' ', '-'] {
            assert!(!accepts_window_char(ch), "{ch} 不应进入窗口输入");
        }
    }

    #[test]
    fn effective_label_reports_source() {
        let declared = sample_edit_state();
        assert_eq!(declared.effective_label(), "200K（声明）");
        assert!(!declared.is_following_preset());

        let inherited = ModelWindowEditState {
            declared: None,
            effective: Some(DEFAULT_CONTEXT_WINDOW_TOKENS),
            ..declared
        };
        assert_eq!(inherited.effective_label(), "1M（预设）");
        assert!(inherited.is_following_preset());
    }

    #[test]
    fn cycling_presets_uses_common_specs_and_wraps() {
        let mut edit = ModelWindowEditState {
            declared: None,
            effective: Some(DEFAULT_CONTEXT_WINDOW_TOKENS),
            ..sample_edit_state()
        };
        // 空缓冲从「生效值 1M」起步（档位表末项）：→ 回绕到 256K，再 → 512K，再 → 1M。
        edit.cycle_preset(1);
        assert_eq!(edit.buffer, "256K");
        edit.cycle_preset(1);
        assert_eq!(edit.buffer, "512K");
        edit.cycle_preset(1);
        assert_eq!(edit.buffer, "1M");
        edit.cycle_preset(-1);
        assert_eq!(edit.buffer, "512K");
    }

    #[test]
    fn note_input_over_limit_reports_error_without_mutating_buffer() {
        let mut edit = sample_edit_state();
        edit.focus = CapabilityFocus::Note;
        edit.note_buffer = "测".repeat(MODEL_NOTE_MAX_CHARS);
        assert!(!edit.push_typed_char('x'));
        assert_eq!(edit.note_buffer.chars().count(), MODEL_NOTE_MAX_CHARS);
        assert_eq!(
            edit.error.as_deref(),
            Some("简短备注最多 60 个字符"),
            "满 60 字符后继续输入必须给出可见错误提示"
        );

        // 退格后的合法输入清空错误并写入
        edit.note_buffer.pop();
        assert!(edit.push_typed_char('x'));
        assert!(edit.error.is_none());
        assert_eq!(edit.note_buffer.chars().count(), MODEL_NOTE_MAX_CHARS);
    }
}
