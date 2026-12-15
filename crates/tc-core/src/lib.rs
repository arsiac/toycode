//! 有状态 Agent、工具调用循环与事件流。

pub mod agent_loop;
pub mod event;
pub mod extension;
pub mod message;
pub mod tool;

pub use agent_loop::{
    AgentError, AgentOptions, AgentRun, AgentRunOutcome, ContextTransform,
    RunAgentExtensionsParams, RunAgentParams, RunAgentTransformParams, run_agent,
    run_agent_with_extensions, run_agent_with_transform, turn_limit_reached,
};
pub use event::{AgentEndReason, AgentEvent, StopNotice, stop_notice_text};
pub use extension::{
    CommandContext, CommandHandler, Extension, ExtensionApi, ExtensionRegistry, HookChain,
    HookContext, HookDecision, HookEvent, HookHandler, Semantics,
};
pub use message::{AgentMessage, convert_to_llm};
pub use tc_ai as model;
pub use tool::{
    AgentTool, Approval, ExecutionMode, ToolCall, ToolDefinition, ToolRegistry, ToolResult,
    ToolUpdate, normalize_write_target, wrap_tool_definition,
};
