//! Agent 级事件流：只广播事实，不决定展示方式。

use serde::Serialize;
use serde_json::Value;
use tc_ai::{ContentBlock, Role, StopReason, Usage};

use crate::tool::ToolResult;

/// 一次运行的结束原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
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
#[derive(Debug, Clone, PartialEq, Serialize)]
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
    /// 会话压缩完成。
    Compacted {
        /// 摘要文本。
        summary: String,
    },
    /// 会话已保存。
    SessionSaved {
        /// 会话文件路径；内存会话为空。
        path: String,
    },
    /// 模型已切换。
    ModelSwitched {
        /// 新模型标识。
        model: String,
    },
    /// 会话已分叉。
    SessionForked {
        /// 父会话 id。
        parent_id: String,
        /// 子会话 id。
        child_id: String,
        /// fork 点在父会话内的 entry id。
        fork_node_id: String,
        /// 血缘写入失败的错误文本；成功为 None。
        lineage_error: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_events_serialize_with_stable_shape() {
        let compacted = AgentEvent::Compacted {
            summary: "s".into(),
        };
        assert_eq!(
            serde_json::to_value(&compacted).unwrap(),
            serde_json::json!({ "Compacted": { "summary": "s" } })
        );
        let saved = AgentEvent::SessionSaved {
            path: "/tmp/a".into(),
        };
        assert_eq!(
            serde_json::to_value(&saved).unwrap(),
            serde_json::json!({ "SessionSaved": { "path": "/tmp/a" } })
        );
        let switched = AgentEvent::ModelSwitched { model: "m".into() };
        assert_eq!(
            serde_json::to_value(&switched).unwrap(),
            serde_json::json!({ "ModelSwitched": { "model": "m" } })
        );
        let forked = AgentEvent::SessionForked {
            parent_id: "p".into(),
            child_id: "c".into(),
            fork_node_id: "n".into(),
            lineage_error: Some("boom".into()),
        };
        assert_eq!(
            serde_json::to_value(&forked).unwrap(),
            serde_json::json!({ "SessionForked": {
                "parent_id": "p",
                "child_id": "c",
                "fork_node_id": "n",
                "lineage_error": "boom"
            } })
        );
    }

    #[test]
    fn forked_event_without_lineage_error_serializes_null() {
        let forked = AgentEvent::SessionForked {
            parent_id: "p".into(),
            child_id: "c".into(),
            fork_node_id: "n".into(),
            lineage_error: None,
        };
        assert_eq!(
            serde_json::to_value(&forked).unwrap(),
            serde_json::json!({ "SessionForked": {
                "parent_id": "p",
                "child_id": "c",
                "fork_node_id": "n",
                "lineage_error": null
            } })
        );
    }
}
