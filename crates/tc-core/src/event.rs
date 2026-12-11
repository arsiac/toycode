//! Agent 级事件流：只广播事实，不决定展示方式。

use serde_json::Value;
use tc_ai::{ContentBlock, Role, StopReason, Usage};

use crate::tool::ToolResult;

/// 一次运行的结束原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentEndReason {
    /// 正常完成。
    Completed,
    /// 被用户取消。
    Cancelled,
    /// 达到轮次上限。
    MaxTurns,
    /// 发生错误。
    Error,
}

/// Agent 广播的事件。
#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    /// 一次运行开始。
    AgentStart,
    /// 新一轮开始。
    TurnStart {
        /// 轮次序号。
        index: usize,
    },
    /// 模型消息开始。
    MessageStart {
        /// 消息角色。
        role: Role,
    },
    /// 文本或推理增量。
    MessageUpdate {
        /// 增量文本。
        text: String,
        /// 是否为推理内容。
        thinking: bool,
    },
    /// 模型消息结束。
    MessageEnd {
        /// 完整内容块。
        content: Vec<ContentBlock>,
        /// token 用量。
        usage: Usage,
        /// 停止原因。
        stop_reason: StopReason,
    },
    /// 工具开始执行。
    ToolExecutionStart {
        /// 调用 id。
        id: String,
        /// 工具名称。
        name: String,
        /// 调用参数。
        arguments: Value,
    },
    /// 工具进度更新。
    ToolExecutionUpdate {
        /// 调用 id。
        id: String,
        /// 工具名称。
        name: String,
        /// 输出片段。
        output: String,
    },
    /// 工具执行结束。
    ToolExecutionEnd {
        /// 调用 id。
        id: String,
        /// 工具名称。
        name: String,
        /// 执行结果。
        result: ToolResult,
    },
    /// 一轮结束。
    TurnEnd {
        /// 停止原因。
        stop_reason: StopReason,
    },
    /// 运行结束。
    AgentEnd {
        /// 结束原因。
        reason: AgentEndReason,
    },
    /// 结算前钩子点。
    AgentBeforeSettle,
    /// 运行完全空闲。
    AgentSettled,
}
