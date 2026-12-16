// 历史条目构建与条目推送。

use super::*;

pub(super) fn entries_from_history(
    messages: Vec<AgentMessage>,
    show_thinking: bool,
) -> (Vec<Entry>, Usage) {
    let mut entries = Vec::new();
    let mut usage = Usage::default();
    for message in messages {
        match message {
            AgentMessage::User { text } => entries.push(Entry::User(text)),
            AgentMessage::Assistant {
                content,
                usage: message_usage,
                ..
            } => {
                if message_usage.total() > 0 {
                    usage = message_usage;
                }
                // 会话里的块顺序不保证等于流式到达顺序，按运行时语义重排：思考、回答、工具。
                let mut texts = Vec::new();
                let mut calls = Vec::new();
                for block in content {
                    match block {
                        ContentBlock::Thinking { thinking, .. } => {
                            if !thinking.trim().is_empty() {
                                entries.push(Entry::Thinking {
                                    text: thinking,
                                    expanded: show_thinking,
                                });
                            }
                        }
                        ContentBlock::Text { text } => texts.push(text),
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                        } => calls.push((id, name, arguments)),
                        ContentBlock::Image { .. } => {}
                    }
                }
                for text in texts {
                    if !text.trim().is_empty() {
                        entries.push(Entry::Assistant(text));
                    }
                }
                for (id, name, arguments) in calls {
                    entries.push(Entry::Tool {
                        id,
                        name,
                        arguments,
                        output: String::new(),
                        is_error: false,
                        finished: false,
                        started_at: None,
                        duration_ms: None,
                        expanded: false,
                        details: Value::Null,
                    });
                }
            }
            AgentMessage::ToolResult {
                id,
                name,
                content,
                is_error,
                ..
            } => {
                if let Some(Entry::Tool {
                    output,
                    is_error: flag,
                    finished,
                    ..
                }) = find_tool_mut(&mut entries, &id)
                {
                    *output = content;
                    *flag = is_error;
                    *finished = true;
                } else {
                    // 压缩后可能只剩 ToolResult，插占位避免输出静默丢失。
                    entries.push(Entry::Tool {
                        id,
                        name,
                        arguments: Value::Null,
                        output: format!("[orphan] {content}"),
                        is_error,
                        finished: true,
                        started_at: None,
                        duration_ms: None,
                        expanded: false,
                        details: Value::Null,
                    });
                }
            }
            AgentMessage::System { .. } => {}
        }
    }
    (entries, usage)
}

/// 在条目列表中查找工具调用。
pub(super) fn find_tool_mut<'a>(entries: &'a mut [Entry], id: &str) -> Option<&'a mut Entry> {
    entries
        .iter_mut()
        .rev()
        .find(|entry| matches!(entry, Entry::Tool { id: tool_id, .. } if tool_id == id))
}

impl ViewState {
    /// 追加一条用户消息并跟随到底部。
    pub fn push_user(&mut self, text: impl Into<String>) {
        self.invalidate_history();
        self.entries.push(Entry::User(text.into()));
        self.scroll = ScrollState::Follow;
    }

    /// 追加错误提示并滚到末尾。
    pub fn push_error(&mut self, text: impl Into<String>) {
        self.invalidate_history();
        self.entries.push(Entry::Error(text.into()));
        self.scroll = ScrollState::Follow;
    }

    /// 追加一般信息，按行拆分为多条记录。
    pub fn push_info(&mut self, text: impl Into<String>) {
        self.invalidate_history();
        for line in text.into().lines() {
            self.entries.push(Entry::Info(line.to_owned()));
        }
        self.scroll = ScrollState::Follow;
    }

    /// 追加整段信息，作为单个条目渲染，行间不插入空行。
    pub fn push_info_block(&mut self, text: impl Into<String>) {
        let text = text.into();
        if text.is_empty() {
            return;
        }
        self.invalidate_history();
        self.entries.push(Entry::Info(text));
        self.scroll = ScrollState::Follow;
    }

    /// 追加整段警告，作为单个条目以警告色渲染。
    pub fn push_warning_block(&mut self, text: impl Into<String>) {
        let text = text.into();
        if text.is_empty() {
            return;
        }
        self.invalidate_history();
        self.entries.push(Entry::Warning(text));
        self.scroll = ScrollState::Follow;
    }

    /// 记录已提交的输入。
    pub fn remember(&mut self, text: impl Into<String>) {
        let text = text.into();
        // 已提交的输入固化进历史，草稿不再需要。
        self.history_draft = None;
        // 相邻重复不记录，避免连续发送相同消息时按多次上箭头。
        if self.history.last().is_some_and(|last| last == &text) {
            self.history_index = self.history.len();
            return;
        }
        self.history.push(text);
        self.history_index = self.history.len();
    }

    pub(super) fn find_tool(&mut self, id: &str) -> Option<&mut Entry> {
        find_tool_mut(&mut self.entries, id)
    }
}
