// 会话历史、滚动与导航。

use super::entries::entries_from_history;
use super::*;
use tracing::debug;

impl ViewState {
    /// 更新运行中排队消息列表；queued 走增量渲染，不入历史缓存。
    pub fn set_queued(&mut self, queued: Vec<String>) {
        self.queued = queued;
    }

    /// 取当前有效提示，顺带清除过期项。
    pub(crate) fn notice_text(&mut self) -> Option<&str> {
        let expired = self
            .notice
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() > NOTICE_TTL);
        if expired {
            self.notice = None;
        }
        self.notice.as_ref().map(|(text, _)| text.as_str())
    }

    /// 重置为新会话：清空 transcript 与状态，显示与启动一致的欢迎信息。
    pub fn reset_session(&mut self) {
        self.invalidate_history();
        self.close_completion();
        self.close_model_selector();
        self.close_resume_selector();
        self.close_tune_selector();
        self.entries.clear();
        self.preview_entries = None;
        self.pending.clear();
        self.status.clear();
        self.notice = None;
        self.usage = Usage::default();
        self.scroll = ScrollState::Follow;
        self.scroll_offset = 0;
        // 新会话不残留上一个会话的输入历史，否则上箭头会翻出旧会话输入。
        self.history.clear();
        self.history_index = 0;
        self.history_draft = None;
        self.entries.push(Entry::Help(WELCOME_TEXT.to_owned()));
    }

    /// 应用产品层发来的会话切换消息。
    pub fn apply_session_ui(&mut self, message: SessionUi) {
        match message {
            SessionUi::Reset {
                tool_summary,
                setup_notice,
            } => {
                self.reset_session();
                self.push_info_block(&tool_summary);
                if let Some(notice) = setup_notice {
                    self.push_warning_block(&notice);
                }
            }
            SessionUi::Loaded(messages) => {
                self.reset_session();
                self.push_history(messages);
            }
            SessionUi::Warning(notice) => {
                self.push_warning_block(&notice);
            }
        }
    }

    /// 回放恢复会话的历史消息。
    pub fn push_history(&mut self, messages: Vec<AgentMessage>) {
        self.invalidate_history();
        let (entries, usage) = entries_from_history(messages, self.show_thinking);
        // 回放最近一次非零 usage，使 -c 恢复后 footer 计数与上下文一致。
        if usage.total() > 0 {
            self.usage = usage;
        }
        self.entries.extend(entries);
        self.scroll = ScrollState::Follow;
    }

    /// 当前输入文本（多行以换行连接）。
    pub fn input_text(&self) -> String {
        self.textarea.lines().join("\n")
    }

    /// 用文本替换输入框内容，光标置于末尾。
    pub fn set_input(&mut self, text: &str) {
        self.textarea = Self::new_textarea(text);
    }

    /// 相对滚动会话历史，切到固定偏移。
    pub fn scroll_history(&mut self, delta: isize) {
        let current = self.scroll_offset as isize;
        let next = (current + delta).max(0) as usize;
        self.scroll = ScrollState::Fixed(next);
        self.scroll_offset = next;
    }

    /// 按滚轮方向滚动会话历史。
    pub fn scroll_history_wheel(&mut self, up: bool) {
        self.scroll_history(if up { -3 } else { 3 });
    }

    /// 跳到会话历史顶部。
    pub fn scroll_history_top(&mut self) {
        self.scroll = ScrollState::Fixed(0);
        self.scroll_offset = 0;
    }

    /// 跳到会话历史底部并恢复跟随。
    pub fn scroll_history_bottom(&mut self) {
        self.scroll = ScrollState::Follow;
    }

    /// 切换最近一段思考的展开状态。
    pub fn toggle_thinking(&mut self) {
        if let Some(Entry::Thinking { expanded, .. }) = self
            .entries
            .iter_mut()
            .rev()
            .find(|entry| matches!(entry, Entry::Thinking { .. }))
        {
            *expanded = !*expanded;
            self.invalidate_history();
        }
    }

    /// 切换最近一条工具记录的展开状态。
    pub fn toggle_expand(&mut self) {
        if let Some(Entry::Tool { expanded, .. }) = self
            .entries
            .iter_mut()
            .rev()
            .find(|entry| matches!(entry, Entry::Tool { .. }))
        {
            *expanded = !*expanded;
            self.invalidate_history();
        }
    }

    /// 上一条输入历史。
    pub fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        // 防御：history_index 与 history 不同步时先收敛，避免直接索引越界 panic。
        self.history_index = self.history_index.min(self.history.len());
        // 从当前新行离开时暂存草稿，保证返回时可恢复。
        if self.history_index == self.history.len() {
            self.history_draft = Some(self.input_text());
            debug!(
                index = self.history_index,
                len = self.history.len(),
                "history draft saved"
            );
        }
        self.history_index = self.history_index.saturating_sub(1);
        let text = self.history[self.history_index].clone();
        self.set_input(&text);
    }

    /// 下一条输入历史。
    pub fn history_next(&mut self) {
        // 已在新行时按 Down 为 no-op，避免清空未发送草稿。
        if self.history.is_empty() || self.history_index == self.history.len() {
            return;
        }
        // 防御：history_index 与 history 不同步时先收敛，避免索引越界 panic。
        self.history_index = self.history_index.min(self.history.len());
        self.history_index = (self.history_index + 1).min(self.history.len());
        let text = if self.history_index == self.history.len() {
            // 回到当前新行时恢复暂存草稿。
            let draft = self.history_draft.take().unwrap_or_default();
            debug!(
                index = self.history_index,
                len = self.history.len(),
                "history draft restored"
            );
            draft
        } else {
            self.history[self.history_index].clone()
        };
        self.set_input(&text);
    }
}
