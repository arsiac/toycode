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

/// 运行停止原因，用于会话说明与退出码判断。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopNotice {
    /// 达到轮次上限。
    TurnLimit {
        /// 已执行的轮次数（1-based）。
        turns_executed: usize,
        /// 配置的轮次上限。
        max_turns: usize,
    },
    /// 上下文硬阈值失败，轮次字段承接被覆盖的 TurnLimit。
    ContextLimit {
        /// 已执行的轮次数（1-based）。
        turns_executed: usize,
        /// 配置的轮次上限。
        max_turns: usize,
    },
    /// 截断重试耗尽等错误。
    Error,
}

/// StopNotice 转英文基础文案，供会话说明、退出码错误与 TUI 共用。
pub fn stop_notice_text(notice: &StopNotice) -> String {
    match notice {
        StopNotice::TurnLimit {
            turns_executed,
            max_turns,
        } => format!("Agent stopped after {turns_executed} turns (limit {max_turns})."),
        StopNotice::ContextLimit {
            turns_executed,
            max_turns,
        } => format!("Context limit reached after {turns_executed} turns (limit {max_turns})."),
        StopNotice::Error => "Agent stopped after truncation retries were exhausted.".to_owned(),
    }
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
    /// 达到轮次上限。
    TurnLimitReached {
        /// 已执行的轮次数（1-based）。
        turns_executed: usize,
        /// 配置的轮次上限。
        max_turns: usize,
    },
    /// 自动收尾的上下文硬阈值失败，作为本次运行的终态提示。
    ContextLimitFailed {
        /// 英文失败原因。
        reason: String,
    },
    /// 压缩失败但不结束运行，例如手动 /compact 失败。
    CompactionFailed {
        /// 英文失败原因。
        reason: String,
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
    fn limit_events_serialize_with_stable_shape() {
        let turn = AgentEvent::TurnLimitReached {
            turns_executed: 3,
            max_turns: 3,
        };
        assert_eq!(
            serde_json::to_value(&turn).unwrap(),
            serde_json::json!({ "TurnLimitReached": { "turns_executed": 3, "max_turns": 3 } })
        );
        let context = AgentEvent::ContextLimitFailed {
            reason: "context limit reached".into(),
        };
        assert_eq!(
            serde_json::to_value(&context).unwrap(),
            serde_json::json!({ "ContextLimitFailed": { "reason": "context limit reached" } })
        );
        let compaction = AgentEvent::CompactionFailed {
            reason: "provider error".into(),
        };
        assert_eq!(
            serde_json::to_value(&compaction).unwrap(),
            serde_json::json!({ "CompactionFailed": { "reason": "provider error" } })
        );
    }

    #[test]
    fn stop_notice_text_uses_one_turn_basis() {
        assert_eq!(
            stop_notice_text(&StopNotice::TurnLimit {
                turns_executed: 200,
                max_turns: 200,
            }),
            "Agent stopped after 200 turns (limit 200)."
        );
        assert_eq!(
            stop_notice_text(&StopNotice::ContextLimit {
                turns_executed: 5,
                max_turns: 200,
            }),
            "Context limit reached after 5 turns (limit 200)."
        );
        assert_eq!(
            stop_notice_text(&StopNotice::Error),
            "Agent stopped after truncation retries were exhausted."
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
