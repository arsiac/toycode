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
use tracing::{info, warn};

use crate::{
    AgentEndReason, AgentEvent, AgentMessage, AgentTool, ExecutionMode, ExtensionRegistry,
    HookContext, HookDecision, HookEvent, ToolCall, ToolRegistry, ToolResult, ToolUpdate,
    convert_to_llm,
};

/// 判断是否已达到轮次上限；上限为 0 时永不触顶。
pub fn turn_limit_reached(turn: usize, max_turns: usize) -> bool {
    max_turns > 0 && turn >= max_turns
}

/// 一次运行的结束结果，供入口生成 stop_notice 而不依赖事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentRunOutcome {
    /// 结束原因。
    pub reason: AgentEndReason,
    /// 已执行的轮次数，与 TurnLimitReached.turns_executed 同源。
    pub turns_executed: usize,
}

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
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AgentOptions {
    /// 最大轮次数；0 表示不限制。
    pub max_turns: usize,
    /// 连续截断重试上限。
    pub max_truncation_retries: usize,
    /// 会话亲和键，派生 prompt_cache_key 与亲和头；无会话文件时为 None。
    pub session_id: Option<String>,
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            max_turns: 200,
            max_truncation_retries: 2,
            session_id: None,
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
    signature: Option<String>,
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
            ContentBlock::Thinking { signature, .. } => Self {
                kind: Some(BlockKind::Thinking),
                signature: signature.clone(),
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
                signature: self.signature,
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

/// 触顶时写 warn 日志并发事件，保证可日志检索且不依赖 UI。
fn announce_turn_limit(events: &mpsc::UnboundedSender<AgentEvent>, turn: usize, max_turns: usize) {
    warn!(turn, max_turns, "agent stopped at turn limit");
    emit(
        events,
        AgentEvent::TurnLimitReached {
            turns_executed: turn,
            max_turns,
        },
    );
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

/// 执行单条工具调用：上报进度、应用结果钩子并发出终态事件。
async fn execute_one(
    extensions: &ExtensionRegistry,
    tool: &Arc<dyn AgentTool>,
    call: &ToolCall,
    cancel: &CancellationToken,
    events: &mpsc::UnboundedSender<AgentEvent>,
) -> ToolResult {
    let update_events = events.clone();
    let update_id = call.id.clone();
    let update_name = call.name.clone();
    let on_update = Box::new(move |update: ToolUpdate| {
        emit(
            &update_events,
            AgentEvent::ToolExecutionUpdate {
                id: update_id.clone(),
                name: update_name.clone(),
                output: update.text,
            },
        );
    }) as Box<dyn Fn(ToolUpdate) + Send + Sync>;

    let mut result = tool
        .execute_with_updates(
            &call.id,
            call.arguments.clone(),
            cancel.clone(),
            Some(on_update),
        )
        .await;

    let mut hook_context = HookContext::new(HookEvent::ToolResult);
    hook_context.tool_call = Some(call.clone());
    hook_context.tool_result = Some(result.clone());
    let _ = extensions.run_hooks(HookEvent::ToolResult, &mut hook_context);
    if let Some(modified) = hook_context.tool_result {
        result = modified;
    }

    emit(
        events,
        AgentEvent::ToolExecutionEnd {
            id: call.id.clone(),
            name: call.name.clone(),
            result: result.clone(),
        },
    );
    result
}

/// 执行一批工具调用：并发任务真正并行，结果按原调用顺序回灌。
async fn execute_batch(
    extensions: Arc<ExtensionRegistry>,
    calls: Vec<ToolCall>,
    cancel: &CancellationToken,
    events: &mpsc::UnboundedSender<AgentEvent>,
) -> Vec<ToolResult> {
    let mut results: Vec<(usize, ToolResult)> = Vec::with_capacity(calls.len());
    // 三元组：(原索引, 写目标, 任务句柄)；写目标用于同批冲突检测。
    let mut pending: Vec<(usize, Option<std::path::PathBuf>, JoinHandle<ToolResult>)> = Vec::new();

    for (index, mut call) in calls.into_iter().enumerate() {
        emit(
            events,
            AgentEvent::ToolExecutionStart {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
            },
        );

        let Some(tool) = extensions.tools().get(&call.name).cloned() else {
            let result = ToolResult::error(format!("unknown tool: {}", call.name));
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

        if extensions
            .active_tool_names()
            .is_some_and(|active| !active.contains(&call.name))
        {
            info!(tool = %call.name, id = %call.id, "tool call rejected: not active");
            let result = ToolResult::error(format!("tool not active: {}", call.name));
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
        }

        let mut hook_context = HookContext::new(HookEvent::ToolCall);
        hook_context.tool_call = Some(call.clone());
        let errors = extensions.run_hooks(HookEvent::ToolCall, &mut hook_context);
        let blocked = errors
            .into_iter()
            .next()
            .or_else(|| match &hook_context.decision {
                HookDecision::Block(reason) => Some(reason.clone()),
                HookDecision::Continue => None,
            });
        if let Some(reason) = blocked {
            info!(tool = %call.name, id = %call.id, reason = %reason, "tool call blocked by hook");
            let result = ToolResult::error(reason);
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
        }
        // 工具名以查表结果为准，钩子只接受参数改写。
        if let Some(modified) = hook_context.tool_call {
            call.arguments = modified.arguments;
        }

        // 写目标用 hook 改写后的参数提取；与已提交任务目标冲突则退化为串行。
        let target = tool.write_target(&call.arguments);
        let conflict = target.as_ref().is_some_and(|target| {
            pending
                .iter()
                .any(|(_, pending_target, _)| pending_target.as_ref() == Some(target))
        });

        if tool.execution_mode() == ExecutionMode::Sequential || conflict {
            for (pending_index, _, handle) in pending.drain(..) {
                let result = handle
                    .await
                    .unwrap_or_else(|_| ToolResult::error("tool task failed"));
                results.push((pending_index, result));
            }
            let result = execute_one(&extensions, &tool, &call, cancel, events).await;
            results.push((index, result));
        } else {
            let task_extensions = Arc::clone(&extensions);
            let task_events = events.clone();
            let task_cancel = cancel.clone();
            let task_call = call.clone();
            let task_tool = Arc::clone(&tool);
            let handle = tokio::spawn(async move {
                execute_one(
                    &task_extensions,
                    &task_tool,
                    &task_call,
                    &task_cancel,
                    &task_events,
                )
                .await
            });
            pending.push((index, target, handle));
        }
    }

    for (index, _, handle) in pending {
        let result = handle
            .await
            .unwrap_or_else(|_| ToolResult::error("tool task failed"));
        results.push((index, result));
    }

    results.sort_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

/// Agent 运行的公共输入。
pub struct AgentRun<'a> {
    /// 模型提供者。
    pub provider: &'a dyn Provider,
    /// 本次运行使用的模型。
    pub model: &'a Model,
    /// 会话消息，运行过程中原地追加。
    pub messages: &'a mut Vec<AgentMessage>,
    /// 用户转向消息通道。
    pub steering: mpsc::UnboundedReceiver<String>,
    /// 运行后续接消息通道。
    pub follow_up: mpsc::UnboundedReceiver<String>,
    /// 取消令牌。
    pub cancel: CancellationToken,
    /// Agent 事件发送端。
    pub events: mpsc::UnboundedSender<AgentEvent>,
    /// 循环可调参数。
    pub options: AgentOptions,
}

/// run_agent 的入参：公共输入 + 工具注册表。
pub struct RunAgentParams<'a> {
    /// 公共输入。
    pub run: AgentRun<'a>,
    /// 工具注册表，内部据此构造扩展。
    pub tools: Arc<ToolRegistry>,
}

/// run_agent_with_transform 的入参：公共输入 + 工具 + 可选上下文变换。
pub struct RunAgentTransformParams<'a> {
    /// 公共输入。
    pub run: AgentRun<'a>,
    /// 工具注册表，内部据此构造扩展。
    pub tools: Arc<ToolRegistry>,
    /// 可选的上下文变换。
    pub transform: Option<ContextTransform>,
}

/// run_agent_with_extensions 的入参：公共输入 + 扩展注册表 + 可选变换。
pub struct RunAgentExtensionsParams<'a> {
    /// 公共输入。
    pub run: AgentRun<'a>,
    /// 扩展注册表。
    pub extensions: Arc<ExtensionRegistry>,
    /// 可选的上下文变换。
    pub transform: Option<ContextTransform>,
}

/// 运行一次完整 Agent 循环。
pub async fn run_agent(params: RunAgentParams<'_>) -> Result<AgentRunOutcome, AgentError> {
    let RunAgentParams { run, tools } = params;
    run_agent_with_transform(RunAgentTransformParams {
        run,
        tools,
        transform: None,
    })
    .await
}

/// 运行一次带上下文变换的 Agent 循环。
pub async fn run_agent_with_transform(
    params: RunAgentTransformParams<'_>,
) -> Result<AgentRunOutcome, AgentError> {
    let RunAgentTransformParams {
        run,
        tools,
        transform,
    } = params;
    let extensions = Arc::new(ExtensionRegistry::with_tools((*tools).clone()));
    run_agent_with_extensions(RunAgentExtensionsParams {
        run,
        extensions,
        transform,
    })
    .await
}

/// 运行一次带扩展的 Agent 循环。
pub async fn run_agent_with_extensions(
    params: RunAgentExtensionsParams<'_>,
) -> Result<AgentRunOutcome, AgentError> {
    let RunAgentExtensionsParams {
        run:
            AgentRun {
                provider,
                model,
                messages,
                mut steering,
                mut follow_up,
                cancel,
                events,
                options,
            },
        extensions,
        transform,
    } = params;
    emit(&events, AgentEvent::AgentStart);
    let mut hook_context = HookContext::new(HookEvent::AgentStart);
    let _ = extensions.run_hooks(HookEvent::AgentStart, &mut hook_context);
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
        let mut hook_context = HookContext::new(HookEvent::TurnStart);
        let _ = extensions.run_hooks(HookEvent::TurnStart, &mut hook_context);

        let mut context = match &transform {
            Some(transform) => transform(messages),
            None => messages.clone(),
        };
        let mut hook_context = HookContext::new(HookEvent::Context);
        hook_context.messages = context.clone();
        let _ = extensions.run_hooks(HookEvent::Context, &mut hook_context);
        context = hook_context.messages;

        let mut hook_context = HookContext::new(HookEvent::BeforeProviderRequest);
        hook_context.messages = context.clone();
        let _ = extensions.run_hooks(HookEvent::BeforeProviderRequest, &mut hook_context);
        context = hook_context.messages;
        if !hook_context.system_prompt.is_empty() {
            context.insert(0, AgentMessage::system(hook_context.system_prompt));
        }

        let llm_messages = convert_to_llm(&context);
        let specs = match extensions.active_tool_names() {
            Some(active) => extensions
                .tools()
                .specs()
                .into_iter()
                .filter(|spec| active.contains(&spec.name))
                .collect(),
            None => extensions.tools().specs(),
        };
        // 亲和键与缓存档位随会话传递；None 档位保持既有调用方行为不变。
        let request_options = RequestOptions {
            session_id: options.session_id.clone(),
            cache_retention: model.cache.cache_retention,
            ..Default::default()
        };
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
                            ContentDelta::ThinkingSignature { signature } => {
                                state.signature = Some(signature);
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
            if turn_limit_reached(turn, options.max_turns) {
                reason = AgentEndReason::MaxTurns;
                announce_turn_limit(&events, turn, options.max_turns);
                break 'agent;
            }
            continue;
        }
        truncation_retries = 0;

        let results = execute_batch(Arc::clone(&extensions), calls, &cancel, &events).await;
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
        if turn_limit_reached(turn, options.max_turns) {
            reason = AgentEndReason::MaxTurns;
            announce_turn_limit(&events, turn, options.max_turns);
            break 'agent;
        }
    }

    emit(&events, AgentEvent::AgentEnd { reason });
    let mut hook_context = HookContext::new(HookEvent::AgentEnd);
    let _ = extensions.run_hooks(HookEvent::AgentEnd, &mut hook_context);
    emit(&events, AgentEvent::AgentBeforeSettle);
    emit(&events, AgentEvent::AgentSettled);
    Ok(AgentRunOutcome {
        reason,
        turns_executed: turn,
    })
}
