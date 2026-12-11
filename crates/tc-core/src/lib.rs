//! 有状态 Agent、工具调用循环与事件流。

pub mod agent_loop;
pub mod event;
pub mod message;
pub mod tool;

pub use agent_loop::{
    AgentError, AgentOptions, ContextTransform, run_agent, run_agent_with_transform,
};
pub use event::{AgentEndReason, AgentEvent};
pub use message::{AgentMessage, convert_to_llm};
pub use tc_ai as model;
pub use tool::{AgentTool, ExecutionMode, ToolCall, ToolRegistry, ToolResult};
