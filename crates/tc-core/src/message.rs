//! Agent 内部消息模型与向模型协议的投影。

use serde::{Deserialize, Serialize};
use tc_ai::{AssistantMessage, ContentBlock, LlmMessage, Role, StopReason, Usage};

/// Agent 内部消息：不与任何厂商协议绑定。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentMessage {
    /// 系统指令。
    System {
        /// 指令文本。
        text: String,
    },
    /// 用户输入或中途插入的指令。
    User {
        /// 输入文本。
        text: String,
    },
    /// 模型回复及其用量。
    Assistant {
        /// 回复内容块。
        content: Vec<ContentBlock>,
        /// token 用量。
        usage: Usage,
        /// 停止原因。
        stop_reason: StopReason,
    },
    /// 工具执行结果。
    ToolResult {
        /// 对应的工具调用 id。
        id: String,
        /// 工具名称。
        name: String,
        /// 结果内容。
        content: String,
        /// 是否失败。
        is_error: bool,
    },
}

impl AgentMessage {
    /// 构造用户消息。
    pub fn user(text: impl Into<String>) -> Self {
        Self::User { text: text.into() }
    }

    /// 构造系统消息。
    pub fn system(text: impl Into<String>) -> Self {
        Self::System { text: text.into() }
    }

    /// 构造工具结果消息。
    pub fn tool_result(
        id: impl Into<String>,
        name: impl Into<String>,
        content: String,
        is_error: bool,
    ) -> Self {
        Self::ToolResult {
            id: id.into(),
            name: name.into(),
            content,
            is_error,
        }
    }
}

impl From<AssistantMessage> for AgentMessage {
    fn from(value: AssistantMessage) -> Self {
        Self::Assistant {
            content: value.content,
            usage: value.usage,
            stop_reason: value.stop_reason,
        }
    }
}

/// 把内部消息投影为 Provider 可见的标准消息。
pub fn convert_to_llm(messages: &[AgentMessage]) -> Vec<LlmMessage> {
    messages
        .iter()
        .map(|message| match message {
            AgentMessage::System { text } => LlmMessage::text(Role::System, text.clone()),
            AgentMessage::User { text } => LlmMessage::user(text.clone()),
            AgentMessage::Assistant { content, .. } => LlmMessage {
                role: Role::Assistant,
                content: content.clone(),
                tool_call_id: None,
            },
            AgentMessage::ToolResult { id, content, .. } => {
                LlmMessage::tool_result(id, content.clone())
            }
        })
        .collect()
}
