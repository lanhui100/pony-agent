//! `TuiState` 上的 `@` 提及状态操作（独立成文件，避免膨胀 `state.rs`）。

use crate::tui::state::{InteractionMode, TuiState};

use super::{
    MentionSpan, TeammateCandidateInfo, build_grouped_candidates, detect_mention_trigger,
    shift_spans_on_delete, shift_spans_on_insert,
};

impl TuiState {
    /// 按当前输入缓冲与光标位置刷新 `@` 补全浮层状态。
    pub fn refresh_mention_popup(&mut self) {
        if self.mode != InteractionMode::Normal
            || (self.bots.mode == crate::tui::bots::state::ViewMode::Bots
                && self.task_center.is_none())
        {
            self.mention_popup.clear();
            return;
        }
        let Some(trigger) =
            detect_mention_trigger(&self.input_buffer, self.input_cursor, &self.mention_spans)
        else {
            self.mention_popup.clear();
            return;
        };
        // 不与折叠粘贴块重叠触发，避免替换破坏 CollapsedPasteSpan 边界。
        if self
            .collapsed_pastes
            .iter()
            .any(|p| p.start_char < trigger.cursor_char && p.end_char > trigger.at_char)
        {
            self.mention_popup.clear();
            return;
        }
        if self.mention_popup.dismissed_at_char == Some(trigger.at_char) {
            self.mention_popup.active_trigger = None;
            self.mention_popup.candidates.clear();
            return;
        }
        self.mention_popup.dismissed_at_char = None;
        if !trigger.query.trim().starts_with("bot:") {
            self.workspace_file_index.ensure_loaded_async();
        }
        let teammates = self.active_mention_teammates();
        let candidates = build_grouped_candidates(&trigger.query, &teammates, &self.workspace_file_index);
        let prev_selected = self.mention_popup.selected_index;
        self.mention_popup.active_trigger = Some(trigger);
        self.mention_popup.candidates = candidates;
        self.mention_popup.last_index_version = self.workspace_file_index.version();
        self.mention_popup.selected_index = if self.mention_popup.candidates.is_empty() {
            0
        } else {
            prev_selected.min(self.mention_popup.candidates.len() - 1)
        };
    }

    /// 返回当前宿主会话下可用于 `@` 补全与路由的活跃队友列表（受宿主会话隔离）。
    pub fn active_mention_teammates(&self) -> Vec<TeammateCandidateInfo> {
        if let Some(override_list) = &self.mention_popup.teammates_override {
            return override_list.clone();
        }
        let host_sid = crate::tui::projection::effective_host_session_id(self);
        if host_sid.trim().is_empty() {
            return Vec::new();
        }
        self.with_team_registry(|| {
            crate::tui::projection::agent_roster_state_for_session(host_sid).entries
        })
        .into_iter()
        .filter(|entry| !entry.target.eq_ignore_ascii_case("lead"))
        .map(|entry| TeammateCandidateInfo {
            target: entry.target,
            role: entry.role,
            status: entry.status,
        })
        .collect()
    }

    /// 后台文件索引版本递增时，自动刷新已打开的 `@` 浮层候选。
    pub fn sync_mention_popup_if_index_updated(&mut self) {
        if self.mention_popup.is_active()
            && self.mention_popup.last_index_version != self.workspace_file_index.version()
        {
            self.refresh_mention_popup();
        }
    }

    /// 确认当前高亮的 `@` 补全候选，替换 `@query` 并写入结构化 `MentionSpan`。
    pub fn accept_active_mention(&mut self) -> bool {
        if self.bots.mode == crate::tui::bots::state::ViewMode::Bots && self.task_center.is_none() {
            self.mention_popup.clear();
            return false;
        }
        let Some(trigger) = self.mention_popup.active_trigger.clone() else {
            return false;
        };
        let Some(candidate) = self.mention_popup.selected_candidate().cloned() else {
            return false;
        };
        let literal = candidate.format_insert_literal();
        let replacement = format!("{literal} ");
        let start_byte = self.input_byte_index(trigger.at_char);
        let end_byte = self.input_byte_index(trigger.cursor_char);
        self.input_buffer
            .replace_range(start_byte..end_byte, &replacement);

        let removed_chars = trigger.cursor_char.saturating_sub(trigger.at_char);
        let literal_chars = literal.chars().count();
        let inserted_chars = literal_chars + 1; // 含尾随空格
        self.collapsed_pastes
            .retain(|p| p.end_char <= trigger.at_char || p.start_char >= trigger.cursor_char);
        for paste in &mut self.collapsed_pastes {
            if paste.start_char >= trigger.cursor_char {
                paste.start_char = paste.start_char - removed_chars + inserted_chars;
                paste.end_char = paste.end_char - removed_chars + inserted_chars;
            }
        }
        shift_spans_on_delete(&mut self.mention_spans, trigger.at_char, trigger.cursor_char);
        shift_spans_on_insert(&mut self.mention_spans, trigger.at_char, inserted_chars);
        let new_span = MentionSpan {
            start_char: trigger.at_char,
            end_char: trigger.at_char + literal_chars,
            kind: candidate.kind,
            literal,
        };
        let pos = self
            .mention_spans
            .partition_point(|s| s.start_char < new_span.start_char);
        self.mention_spans.insert(pos, new_span);
        self.input_cursor = trigger.at_char + inserted_chars;
        self.input_desired_col = None;
        self.mention_popup.clear();
        true
    }

    /// 按 Esc 关闭活跃的 `@` 浮层（返回 true 表示已消费本次 Esc）。
    pub fn dismiss_mention_popup(&mut self) -> bool {
        if self.mention_popup.is_active() {
            self.mention_popup.dismiss();
            true
        } else {
            false
        }
    }

    /// Ctrl+W：向左删除一个词（光标紧跟在折叠粘贴块之后时整块删除）。
    pub fn delete_word_backward(&mut self) {
        let cursor = self.input_cursor.min(self.input_char_len());
        if let Some(span_idx) = self
            .collapsed_pastes
            .iter()
            .position(|span| cursor > span.start_char && cursor <= span.end_char)
        {
            self.remove_collapsed_paste_at(span_idx);
            return;
        }
        let chars: Vec<char> = self.input_buffer.chars().collect();
        let mut idx = cursor;
        while idx > 0 && chars[idx - 1].is_whitespace() {
            if self
                .collapsed_pastes
                .iter()
                .any(|span| idx > span.start_char && idx <= span.end_char)
            {
                break;
            }
            self.backspace();
            idx -= 1;
        }
        if let Some(span_idx) = self
            .collapsed_pastes
            .iter()
            .position(|span| idx > span.start_char && idx <= span.end_char)
        {
            self.remove_collapsed_paste_at(span_idx);
            return;
        }
        while idx > 0 && !chars[idx - 1].is_whitespace() {
            if self
                .collapsed_pastes
                .iter()
                .any(|span| idx > span.start_char && idx <= span.end_char)
            {
                break;
            }
            self.backspace();
            idx -= 1;
        }
    }

}
