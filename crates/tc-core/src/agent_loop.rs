//! Agent 循环：模型流式消费、工具执行与工程壳。

use std::collections::BTreeMap;
use std::sync::Arc;

use futures::StreamExt;
use serde_json::Value;
use tc_ai::{
    AssistantMessage, ContentBlock, ContentDelta, Model, Provider, RequestOptions, StopReason,
    StreamEvent, Usage,
};
use thiserror::Error;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::{
    AgentEndReason, AgentEvent, AgentMessage, ExecutionMode, ToolCall, ToolRegistry, ToolResult,
    convert_to_llm,
};

/// Agent 循环错误。
#[derive(Debug, Error)]
pub enum AgentError {
    /// Provider 调用失败。
    #[error("provider error: {0}")]
    Provider(#[from] tc_ai::Error),
}

/// 每轮模型调用前的上下文变换：把会话消息投影为模型可见消息。
pub type ContextTransform = Arc<dyn Fn(&[AgentMessage]) -> Vec<AgentMessage> + Send + Sync>;

/// 循环的可调参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentOptions {
    /// 最大轮次数。
    pub max_turns: usize,
    /// 连续截断重试上限。
    pub max_truncation_retries: usize,
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            max_turns: 20,
            max_truncation_retries: 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Text,
    Thinking,
    ToolCall,
}

#[derive(Default)]
struct BlockState {
    kind: Option<BlockKind>,
    text: String,
    thinking: String,
    id: String,
    name: String,
    arguments: String,
}

impl BlockState {
    fn from_block(block: &ContentBlock) -> Self {
        match block {
            ContentBlock::Text { .. } => Self {
                kind: Some(BlockKind::Text),
                ..Self::default()
            },
            ContentBlock::Thinking { .. } => Self {
                kind: Some(BlockKind::Thinking),
                ..Self::default()
            },
            ContentBlock::ToolCall { .. } => Self {
                kind: Some(BlockKind::ToolCall),
                ..Self::default()
            },
            ContentBlock::Image { .. } => Self::default(),
        }
    }

    fn finish(self) -> ContentBlock {
        match self.kind {
            Some(BlockKind::Thinking) => ContentBlock::Thinking {
                thinking: self.thinking,
                signature: None,
            },
            Some(BlockKind::ToolCall) => {
                let arguments = match serde_json::from_str(&self.arguments) {
                    Ok(value) => value,
                    Err(_) => Value::String(self.arguments),
                };
                ContentBlock::ToolCall {
                    id: self.id,
                    name: self.name,
                    arguments,
                }
            }
            _ => ContentBlock::Text { text: self.text },
        }
    }
}

fn emit(events: &mpsc::UnboundedSender<AgentEvent>, event: AgentEvent) {
    let _ = events.send(event);
}

fn extract_calls(content: &[ContentBlock]) -> Vec<ToolCall> {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolCall {
                id,
                name,
                arguments,
            } => Some(ToolCall {
                id: id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// 执行一批工具调用：并发任务真正并行，结果按原调用顺序回灌。
async fn execute_batch(
    tools: &Arc<ToolRegistry>,
    calls: Vec<ToolCall>,
    cancel: &CancellationToken,
    events: &mpsc::UnboundedSender<AgentEvent>,
) -> Vec<ToolResult> {
    let mut results: Vec<(usize, ToolResult)> = Vec::with_capacity(calls.len());
    let mut pending: Vec<(usize, JoinHandle<ToolResult>)> = Vec::new();

    for (index, call) in calls.into_iter().enumerate() {
        let Some(tool) = tools.get(&call.name).cloned() else {
            let result = ToolResult::error(format!("unknown tool: {}", call.name));
            emit(
                events,
                AgentEvent::ToolExecutionStart {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                },
            );
            emit(
                events,
                AgentEvent::ToolExecutionEnd {
                    id: call.id,
                    name: call.name,
                    result: result.clone(),
                },
            );
            results.push((index, result));
            continue;
        };

        emit(
            events,
            AgentEvent::ToolExecutionStart {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
            },
        );

        if tool.execution_mode() == ExecutionMode::Sequential {
            for (pending_index, handle) in pending.drain(..) {
                let result = handle
                    .await
                    .unwrap_or_else(|_| ToolResult::error("tool task failed"));
                results.push((pending_index, result));
            }
            let result = tool.execute(&call.id, call.arguments, cancel.clone()).await;
            emit(
                events,
                AgentEvent::ToolExecutionEnd {
                    id: call.id,
                    name: call.name,
                    result: result.clone(),
                },
            );
            results.push((index, result));
        } else {
            let task_events = events.clone();
            let task_cancel = cancel.clone();
            let task_id = call.id.clone();
            let task_name = call.name.clone();
            let handle = tokio::spawn(async move {
                let result = tool.execute(&task_id, call.arguments, task_cancel).await;
                emit(
                    &task_events,
                    AgentEvent::ToolExecutionEnd {
                        id: task_id,
                        name: task_name,
                        result: result.clone(),
                    },
                );
                result
            });
            pending.push((index, handle));
        }
    }

    for (index, handle) in pending {
        let result = handle
            .await
            .unwrap_or_else(|_| ToolResult::error("tool task failed"));
        results.push((index, result));
    }

    results.sort_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

/// 运行一次完整 Agent 循环。
#[allow(clippy::too_many_arguments)]
pub async fn run_agent(
    provider: &dyn Provider,
    model: &Model,
    messages: &mut Vec<AgentMessage>,
    tools: Arc<ToolRegistry>,
    steering: mpsc::UnboundedReceiver<String>,
    follow_up: mpsc::UnboundedReceiver<String>,
    cancel: CancellationToken,
    events: mpsc::UnboundedSender<AgentEvent>,
    options: AgentOptions,
) -> Result<(), AgentError> {
    run_agent_with_transform(
        provider, model, messages, tools, steering, follow_up, cancel, events, options, None,
    )
    .await
}

/// 运行一次带上下文变换的 Agent 循环。
#[allow(clippy::too_many_arguments)]
pub async fn run_agent_with_transform(
    provider: &dyn Provider,
    model: &Model,
    messages: &mut Vec<AgentMessage>,
    tools: Arc<ToolRegistry>,
    mut steering: mpsc::UnboundedReceiver<String>,
    mut follow_up: mpsc::UnboundedReceiver<String>,
    cancel: CancellationToken,
    events: mpsc::UnboundedSender<AgentEvent>,
    options: AgentOptions,
    transform: Option<ContextTransform>,
) -> Result<(), AgentError> {
    emit(&events, AgentEvent::AgentStart);
    let mut turn = 0;
    let mut truncation_retries = 0;
    let mut reason = AgentEndReason::Completed;

    'agent: loop {
        if cancel.is_cancelled() {
            reason = AgentEndReason::Cancelled;
            break 'agent;
        }
        while let Ok(text) = steering.try_recv() {
            messages.push(AgentMessage::user(text));
        }
        emit(&events, AgentEvent::TurnStart { index: turn });

        let context = match &transform {
            Some(transform) => transform(messages),
            None => messages.clone(),
        };
        let llm_messages = convert_to_llm(&context);
        let specs = tools.specs();
        let request_options = RequestOptions::default();
        let mut stream = Box::pin(provider.stream(
            model,
            &llm_messages,
            &specs,
            &request_options,
            cancel.clone(),
        ));
        let mut blocks: BTreeMap<usize, BlockState> = BTreeMap::new();
        let mut content = Vec::new();
        let mut usage = Usage::default();
        let mut stop_reason = StopReason::Aborted;

        while let Some(item) = stream.next().await {
            if cancel.is_cancelled() {
                reason = AgentEndReason::Cancelled;
                break;
            }
            match item? {
                StreamEvent::MessageStart { role } => {
                    emit(&events, AgentEvent::MessageStart { role });
                }
                StreamEvent::ContentBlockStart { index, block } => {
                    blocks
                        .entry(index)
                        .or_insert_with(|| BlockState::from_block(&block));
                }
                StreamEvent::ContentBlockDelta { index, delta } => {
                    if let Some(state) = blocks.get_mut(&index) {
                        match delta {
                            ContentDelta::Text { text } => {
                                state.text.push_str(&text);
                                emit(
                                    &events,
                                    AgentEvent::MessageUpdate {
                                        text,
                                        thinking: false,
                                    },
                                );
                            }
                            ContentDelta::Thinking { thinking } => {
                                state.thinking.push_str(&thinking);
                                emit(
                                    &events,
                                    AgentEvent::MessageUpdate {
                                        text: thinking,
                                        thinking: true,
                                    },
                                );
                            }
                            ContentDelta::ToolCallId { id, .. } => state.id = id,
                            ContentDelta::ToolCallName { name, .. } => state.name = name,
                            ContentDelta::ToolCallArguments { arguments, .. } => {
                                state.arguments.push_str(&arguments);
                            }
                        }
                    }
                }
                StreamEvent::ContentBlockStop { index } => {
                    if let Some(state) = blocks.remove(&index) {
                        content.push(state.finish());
                    }
                }
                StreamEvent::MessageDelta {
                    usage: delta_usage,
                    stop_reason: delta_stop,
                } => {
                    if let Some(value) = delta_usage {
                        usage = value;
                    }
                    if let Some(stop) = delta_stop {
                        stop_reason = stop;
                    }
                }
                StreamEvent::Usage(value) => usage = value,
                StreamEvent::MessageStop => {}
            }
        }
        for (_, state) in blocks {
            content.push(state.finish());
        }
        let assistant = AssistantMessage {
            content,
            usage,
            stop_reason,
        };
        emit(
            &events,
            AgentEvent::MessageEnd {
                content: assistant.content.clone(),
                usage: assistant.usage,
                stop_reason: assistant.stop_reason,
            },
        );
        messages.push(assistant.clone().into());

        if reason == AgentEndReason::Cancelled {
            break 'agent;
        }

        let calls = extract_calls(&assistant.content);
        emit(
            &events,
            AgentEvent::TurnEnd {
                stop_reason: assistant.stop_reason,
            },
        );
        turn += 1;

        if calls.is_empty() {
            if let Ok(text) = follow_up.try_recv() {
                messages.push(AgentMessage::user(text));
                if turn >= options.max_turns {
                    reason = AgentEndReason::MaxTurns;
                    break 'agent;
                }
                continue;
            }
            reason = AgentEndReason::Completed;
            break 'agent;
        }

        if assistant.stop_reason == StopReason::Length {
            truncation_retries += 1;
            for call in calls {
                let result = ToolResult::error("truncated tool call was not executed");
                emit(
                    &events,
                    AgentEvent::ToolExecutionStart {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: call.arguments,
                    },
                );
                emit(
                    &events,
                    AgentEvent::ToolExecutionEnd {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        result: result.clone(),
                    },
                );
                messages.push(AgentMessage::tool_result(
                    call.id,
                    call.name,
                    result.content,
                    result.is_error,
                ));
            }
            if truncation_retries > options.max_truncation_retries {
                reason = AgentEndReason::Error;
                break 'agent;
            }
            if turn >= options.max_turns {
                reason = AgentEndReason::MaxTurns;
                break 'agent;
            }
            continue;
        }
        truncation_retries = 0;

        let results = execute_batch(&tools, calls, &cancel, &events).await;
        for (call, result) in extract_calls(&assistant.content).into_iter().zip(results) {
            messages.push(AgentMessage::tool_result(
                call.id,
                call.name,
                result.content,
                result.is_error,
            ));
        }

        if cancel.is_cancelled() {
            reason = AgentEndReason::Cancelled;
            break 'agent;
        }
        if turn >= options.max_turns {
            reason = AgentEndReason::MaxTurns;
            break 'agent;
        }
    }

    emit(&events, AgentEvent::AgentEnd { reason });
    emit(&events, AgentEvent::AgentBeforeSettle);
    emit(&events, AgentEvent::AgentSettled);
    Ok(())
}
