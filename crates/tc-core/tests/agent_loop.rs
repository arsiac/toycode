//! Agent 循环测试：用假 Provider 与假工具验证工程壳。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tc_ai::{
    ContentBlock, ContentDelta, EventStream, LlmMessage, Model, Provider, RequestOptions, Role,
    StopReason, StreamEvent, ToolSpec, Usage,
};
use tc_core::{
    AgentEndReason, AgentEvent, AgentMessage, AgentOptions, AgentRun, AgentRunOutcome, AgentTool,
    ExecutionMode, Extension, ExtensionApi, ExtensionRegistry, HookEvent, RunAgentExtensionsParams,
    RunAgentParams, Semantics, ToolRegistry, ToolResult, normalize_write_target, run_agent,
    run_agent_with_extensions, turn_limit_reached,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// 记录并发峰值与执行顺序的假写工具，用于验证同批冲突检测。
struct FakeWriteTool {
    delay: Duration,
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    order: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl AgentTool for FakeWriteTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        "fake edit tool"
    }

    fn parameters(&self) -> &Value {
        static SCHEMA: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| json!({"type": "object"}))
    }

    fn write_target(&self, arguments: &Value) -> Option<PathBuf> {
        arguments
            .get("path")?
            .as_str()
            .map(|path| normalize_write_target(Path::new(path)))
    }

    async fn execute(&self, id: &str, _arguments: Value, _cancel: CancellationToken) -> ToolResult {
        let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        self.order.lock().unwrap().push(id.to_owned());
        tokio::time::sleep(self.delay).await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        ToolResult::ok(id.to_owned())
    }
}

struct FakeProvider {
    turns: Mutex<VecDeque<Vec<StreamEvent>>>,
    seen: Mutex<Vec<Vec<LlmMessage>>>,
    specs_seen: Mutex<Vec<Vec<String>>>,
}

impl FakeProvider {
    fn new(turns: Vec<Vec<StreamEvent>>) -> Self {
        Self {
            turns: Mutex::new(turns.into()),
            seen: Mutex::new(Vec::new()),
            specs_seen: Mutex::new(Vec::new()),
        }
    }

    fn specs_seen(&self) -> Vec<Vec<String>> {
        self.specs_seen.lock().unwrap().clone()
    }
}

impl Provider for FakeProvider {
    fn id(&self) -> &str {
        "fake"
    }

    fn stream<'a>(
        &'a self,
        _model: &'a Model,
        messages: &'a [LlmMessage],
        tools: &'a [ToolSpec],
        _options: &'a RequestOptions,
        _cancel: CancellationToken,
    ) -> EventStream<'a> {
        self.seen.lock().unwrap().push(messages.to_vec());
        self.specs_seen
            .lock()
            .unwrap()
            .push(tools.iter().map(|tool| tool.name.clone()).collect());
        let events = self.turns.lock().unwrap().pop_front().unwrap_or_default();
        Box::pin(futures::stream::iter(events.into_iter().map(Ok)))
    }
}

struct FakeTool {
    name: &'static str,
    mode: ExecutionMode,
    delay: Duration,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl AgentTool for FakeTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "fake tool"
    }

    fn parameters(&self) -> &Value {
        static SCHEMA: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| json!({"type": "object"}))
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.mode
    }

    async fn execute(
        &self,
        _id: &str,
        _arguments: Value,
        _cancel: CancellationToken,
    ) -> ToolResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        ToolResult::ok(self.name.to_owned())
    }
}

fn tool_call(tool_index: usize, id: &str, name: &str, arguments: Value) -> Vec<StreamEvent> {
    let block = 2 + tool_index;
    vec![
        StreamEvent::ContentBlockStart {
            index: block,
            block: ContentBlock::ToolCall {
                id: String::new(),
                name: String::new(),
                arguments: Value::Null,
            },
        },
        StreamEvent::ContentBlockDelta {
            index: block,
            delta: ContentDelta::ToolCallId {
                index: tool_index,
                id: id.into(),
            },
        },
        StreamEvent::ContentBlockDelta {
            index: block,
            delta: ContentDelta::ToolCallName {
                index: tool_index,
                name: name.into(),
            },
        },
        StreamEvent::ContentBlockDelta {
            index: block,
            delta: ContentDelta::ToolCallArguments {
                index: tool_index,
                arguments: arguments.to_string(),
            },
        },
        StreamEvent::ContentBlockStop { index: block },
    ]
}

fn assistant_turn(mut blocks: Vec<StreamEvent>, stop_reason: StopReason) -> Vec<StreamEvent> {
    let mut events = vec![StreamEvent::MessageStart {
        role: Role::Assistant,
    }];
    events.append(&mut blocks);
    events.push(StreamEvent::MessageDelta {
        usage: None,
        stop_reason: Some(stop_reason),
    });
    events.push(StreamEvent::MessageStop);
    events
}

fn text_turn(text: &str) -> Vec<StreamEvent> {
    assistant_turn(
        vec![
            StreamEvent::ContentBlockStart {
                index: 0,
                block: ContentBlock::Text {
                    text: String::new(),
                },
            },
            StreamEvent::ContentBlockDelta {
                index: 0,
                delta: ContentDelta::Text { text: text.into() },
            },
            StreamEvent::ContentBlockStop { index: 0 },
        ],
        StopReason::Stop,
    )
}

fn end_reason(events: &[AgentEvent]) -> Option<AgentEndReason> {
    events.iter().find_map(|event| match event {
        AgentEvent::AgentEnd { reason } => Some(*reason),
        _ => None,
    })
}

#[tokio::test]
async fn runs_tool_then_finishes() {
    let turns = vec![
        assistant_turn(tool_call(0, "c1", "echo", json!({})), StopReason::ToolUse),
        text_turn("done"),
    ];
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(FakeTool {
        name: "echo",
        mode: ExecutionMode::Parallel,
        delay: Duration::ZERO,
        calls: calls.clone(),
    }));

    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (_steering_tx, steering_rx) = mpsc::unbounded_channel();
    let (_follow_tx, follow_rx) = mpsc::unbounded_channel();
    let mut messages = vec![AgentMessage::user("go")];
    let provider = FakeProvider::new(turns);
    let model = Model::new("fake", "fake");

    run_agent(RunAgentParams {
        run: AgentRun {
            provider: &provider,
            model: &model,
            messages: &mut messages,
            steering: steering_rx,
            follow_up: follow_rx,
            cancel: CancellationToken::new(),
            events: events_tx,
            options: AgentOptions::default(),
        },
        tools: Arc::new(registry),
    })
    .await
    .unwrap();

    let mut events = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        events.push(event);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(end_reason(&events), Some(AgentEndReason::Completed));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolExecutionEnd { .. }))
    );
    assert!(
        messages
            .iter()
            .any(|message| matches!(message, AgentMessage::ToolResult { .. }))
    );
    drop(_steering_tx);
}

#[tokio::test]
async fn reasoning_signature_survives_into_next_request() {
    let mut first = vec![
        StreamEvent::MessageStart {
            role: Role::Assistant,
        },
        StreamEvent::ContentBlockStart {
            index: 1,
            block: ContentBlock::Thinking {
                thinking: String::new(),
                signature: None,
            },
        },
        StreamEvent::ContentBlockDelta {
            index: 1,
            delta: ContentDelta::Thinking {
                thinking: "think".into(),
            },
        },
        StreamEvent::ContentBlockDelta {
            index: 1,
            delta: ContentDelta::ThinkingSignature {
                signature: "enc".into(),
            },
        },
        StreamEvent::ContentBlockStop { index: 1 },
    ];
    first.extend(tool_call(0, "c1", "echo", json!({})));
    first.push(StreamEvent::MessageDelta {
        usage: None,
        stop_reason: Some(StopReason::ToolUse),
    });
    first.push(StreamEvent::MessageStop);

    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(FakeTool {
        name: "echo",
        mode: ExecutionMode::Parallel,
        delay: Duration::ZERO,
        calls: calls.clone(),
    }));

    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (_steering_tx, steering_rx) = mpsc::unbounded_channel();
    let (_follow_tx, follow_rx) = mpsc::unbounded_channel();
    let mut messages = vec![AgentMessage::user("go")];
    let provider = FakeProvider::new(vec![first, text_turn("done")]);
    let model = Model::new("fake", "fake");

    run_agent(RunAgentParams {
        run: AgentRun {
            provider: &provider,
            model: &model,
            messages: &mut messages,
            steering: steering_rx,
            follow_up: follow_rx,
            cancel: CancellationToken::new(),
            events: events_tx,
            options: AgentOptions::default(),
        },
        tools: Arc::new(registry),
    })
    .await
    .unwrap();

    while events_rx.try_recv().is_ok() {}
    let seen = provider.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(
        seen[1].iter().any(|message| {
            message.content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::Thinking {
                        signature: Some(signature),
                        ..
                    } if signature == "enc"
                )
            })
        }),
        "second turn messages: {:?}",
        seen[1]
    );
    drop(_steering_tx);
}

#[tokio::test]
async fn signature_from_block_start_survives_finish() {
    let first = assistant_turn(
        vec![
            StreamEvent::ContentBlockStart {
                index: 1,
                block: ContentBlock::Thinking {
                    thinking: String::new(),
                    signature: Some("from-start".into()),
                },
            },
            StreamEvent::ContentBlockDelta {
                index: 1,
                delta: ContentDelta::Thinking {
                    thinking: "think".into(),
                },
            },
            StreamEvent::ContentBlockStop { index: 1 },
        ],
        StopReason::ToolUse,
    );
    // 无工具调用时通过 follow_up 触发下一轮，断言聚合后的 assistant 消息保留签名。
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (_steering_tx, steering_rx) = mpsc::unbounded_channel();
    let (follow_tx, follow_rx) = mpsc::unbounded_channel();
    follow_tx.send("next".into()).unwrap();
    let mut messages = vec![AgentMessage::user("go")];
    let provider = FakeProvider::new(vec![first, text_turn("done")]);
    let model = Model::new("fake", "fake");

    run_agent(RunAgentParams {
        run: AgentRun {
            provider: &provider,
            model: &model,
            messages: &mut messages,
            steering: steering_rx,
            follow_up: follow_rx,
            cancel: CancellationToken::new(),
            events: events_tx,
            options: AgentOptions::default(),
        },
        tools: Arc::new(ToolRegistry::new()),
    })
    .await
    .unwrap();
    while events_rx.try_recv().is_ok() {}

    let seen = provider.seen.lock().unwrap();
    assert!(
        seen[1].iter().any(|message| {
            message.content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::Thinking {
                        signature: Some(signature),
                        ..
                    } if signature == "from-start"
                )
            })
        }),
        "second turn messages: {:?}",
        seen[1]
    );
    drop(_steering_tx);
}

#[tokio::test]
async fn parallel_results_keep_original_order() {
    let mut blocks = tool_call(0, "a", "slow", json!({}));
    blocks.extend(tool_call(1, "b", "fast", json!({})));
    let turns = vec![
        assistant_turn(blocks, StopReason::ToolUse),
        text_turn("done"),
    ];
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(FakeTool {
        name: "slow",
        mode: ExecutionMode::Parallel,
        delay: Duration::from_millis(120),
        calls: Arc::new(AtomicUsize::new(0)),
    }));
    registry.register(Arc::new(FakeTool {
        name: "fast",
        mode: ExecutionMode::Parallel,
        delay: Duration::ZERO,
        calls: Arc::new(AtomicUsize::new(0)),
    }));

    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (_steering_tx, steering_rx) = mpsc::unbounded_channel();
    let (_follow_tx, follow_rx) = mpsc::unbounded_channel();
    let mut messages = vec![AgentMessage::user("go")];
    let provider = FakeProvider::new(turns);
    let model = Model::new("fake", "fake");

    run_agent(RunAgentParams {
        run: AgentRun {
            provider: &provider,
            model: &model,
            messages: &mut messages,
            steering: steering_rx,
            follow_up: follow_rx,
            cancel: CancellationToken::new(),
            events: events_tx,
            options: AgentOptions::default(),
        },
        tools: Arc::new(registry),
    })
    .await
    .unwrap();

    let mut events = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        events.push(event);
    }
    let end_names: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolExecutionEnd { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(end_names, vec!["fast", "slow"]);

    let result_texts: Vec<String> = messages
        .iter()
        .filter_map(|message| match message {
            AgentMessage::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(result_texts, vec!["slow", "fast"]);
    drop(_steering_tx);
}

#[tokio::test]
async fn truncation_blocks_tool_execution() {
    let turns = vec![assistant_turn(
        tool_call(0, "c1", "echo", json!({})),
        StopReason::Length,
    )];
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(FakeTool {
        name: "echo",
        mode: ExecutionMode::Parallel,
        delay: Duration::ZERO,
        calls: calls.clone(),
    }));

    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (_steering_tx, steering_rx) = mpsc::unbounded_channel();
    let (_follow_tx, follow_rx) = mpsc::unbounded_channel();
    let mut messages = vec![AgentMessage::user("go")];
    let provider = FakeProvider::new(turns);
    let model = Model::new("fake", "fake");
    let options = AgentOptions {
        max_turns: 10,
        max_truncation_retries: 0,
        session_id: None,
    };

    run_agent(RunAgentParams {
        run: AgentRun {
            provider: &provider,
            model: &model,
            messages: &mut messages,
            steering: steering_rx,
            follow_up: follow_rx,
            cancel: CancellationToken::new(),
            events: events_tx,
            options,
        },
        tools: Arc::new(registry),
    })
    .await
    .unwrap();

    let mut events = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        events.push(event);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(end_reason(&events), Some(AgentEndReason::Error));
    assert!(
        messages
            .iter()
            .any(|message| matches!(message, AgentMessage::ToolResult { is_error: true, .. }))
    );
    drop(_steering_tx);
}

#[tokio::test]
async fn cancelled_before_start_skips_provider() {
    let provider = FakeProvider::new(vec![text_turn("never")]);
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (_steering_tx, steering_rx) = mpsc::unbounded_channel();
    let (_follow_tx, follow_rx) = mpsc::unbounded_channel();
    let mut messages = vec![AgentMessage::user("go")];
    let model = Model::new("fake", "fake");
    let cancel = CancellationToken::new();
    cancel.cancel();

    run_agent(RunAgentParams {
        run: AgentRun {
            provider: &provider,
            model: &model,
            messages: &mut messages,
            steering: steering_rx,
            follow_up: follow_rx,
            cancel,
            events: events_tx,
            options: AgentOptions::default(),
        },
        tools: Arc::new(ToolRegistry::new()),
    })
    .await
    .unwrap();

    let mut events = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        events.push(event);
    }
    assert_eq!(end_reason(&events), Some(AgentEndReason::Cancelled));
    assert!(provider.seen.lock().unwrap().is_empty());
    drop(_steering_tx);
}

#[tokio::test]
async fn steering_is_injected_before_next_call() {
    let turns = vec![
        assistant_turn(tool_call(0, "c1", "echo", json!({})), StopReason::ToolUse),
        text_turn("after"),
    ];
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (steering_tx, steering_rx) = mpsc::unbounded_channel::<String>();
    steering_tx.send("change direction".to_owned()).unwrap();
    drop(steering_tx);
    let (_follow_tx, follow_rx) = mpsc::unbounded_channel::<String>();
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(FakeTool {
        name: "echo",
        mode: ExecutionMode::Parallel,
        delay: Duration::ZERO,
        calls: Arc::new(AtomicUsize::new(0)),
    }));
    let mut messages = vec![AgentMessage::user("go")];
    let provider = FakeProvider::new(turns);
    let model = Model::new("fake", "fake");

    run_agent(RunAgentParams {
        run: AgentRun {
            provider: &provider,
            model: &model,
            messages: &mut messages,
            steering: steering_rx,
            follow_up: follow_rx,
            cancel: CancellationToken::new(),
            events: events_tx,
            options: AgentOptions::default(),
        },
        tools: Arc::new(registry),
    })
    .await
    .unwrap();

    let seen = provider.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(seen[1].iter().any(|message| matches!(
        message,
        LlmMessage {
            role: Role::User,
            content,
            ..
        } if matches!(content.first(), Some(ContentBlock::Text { text }) if text == "change direction")
    )));
    while events_rx.try_recv().is_ok() {}
    drop(_follow_tx);
}

#[tokio::test]
async fn follow_up_continues_same_run() {
    let turns = vec![text_turn("first"), text_turn("second")];
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (_steering_tx, steering_rx) = mpsc::unbounded_channel::<String>();
    let (follow_tx, follow_rx) = mpsc::unbounded_channel::<String>();
    follow_tx.send("one more".to_owned()).unwrap();
    drop(follow_tx);
    let mut messages = vec![AgentMessage::user("go")];
    let provider = FakeProvider::new(turns);
    let model = Model::new("fake", "fake");

    run_agent(RunAgentParams {
        run: AgentRun {
            provider: &provider,
            model: &model,
            messages: &mut messages,
            steering: steering_rx,
            follow_up: follow_rx,
            cancel: CancellationToken::new(),
            events: events_tx,
            options: AgentOptions::default(),
        },
        tools: Arc::new(ToolRegistry::new()),
    })
    .await
    .unwrap();

    let mut events = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        events.push(event);
    }
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentEvent::AgentStart))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentEvent::TurnStart { .. }))
            .count(),
        2
    );
    assert_eq!(end_reason(&events), Some(AgentEndReason::Completed));
    drop(_steering_tx);
}

#[tokio::test]
async fn final_usage_event_is_authoritative() {
    let expected = Usage {
        input_tokens: 11,
        output_tokens: 3,
        ..Usage::default()
    };
    let turns = vec![vec![
        StreamEvent::MessageStart {
            role: Role::Assistant,
        },
        StreamEvent::MessageDelta {
            usage: Some(Usage {
                input_tokens: 5,
                ..Usage::default()
            }),
            stop_reason: Some(StopReason::Stop),
        },
        StreamEvent::Usage(expected),
        StreamEvent::MessageDelta {
            usage: None,
            stop_reason: None,
        },
        StreamEvent::MessageStop,
    ]];
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (_steering_tx, steering_rx) = mpsc::unbounded_channel();
    let (_follow_tx, follow_rx) = mpsc::unbounded_channel();
    let mut messages = vec![AgentMessage::user("go")];
    let provider = FakeProvider::new(turns);
    let model = Model::new("fake", "fake");

    run_agent(RunAgentParams {
        run: AgentRun {
            provider: &provider,
            model: &model,
            messages: &mut messages,
            steering: steering_rx,
            follow_up: follow_rx,
            cancel: CancellationToken::new(),
            events: events_tx,
            options: AgentOptions::default(),
        },
        tools: Arc::new(ToolRegistry::new()),
    })
    .await
    .unwrap();

    let message_usage = messages.iter().find_map(|message| match message {
        AgentMessage::Assistant { usage, .. } => Some(*usage),
        _ => None,
    });
    assert_eq!(message_usage, Some(expected));
    let mut events = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        events.push(event);
    }
    let event_usage = events.iter().find_map(|event| match event {
        AgentEvent::MessageEnd { usage, .. } => Some(*usage),
        _ => None,
    });
    assert_eq!(event_usage, Some(expected));
    drop(_steering_tx);
    drop(_follow_tx);
}

struct BlockEchoExtension;

impl Extension for BlockEchoExtension {
    fn name(&self) -> &str {
        "block-echo"
    }

    fn register(&self, api: &mut ExtensionApi) {
        api.add_hook(
            HookEvent::ToolCall,
            Semantics::Gate,
            Arc::new(|context| {
                if context
                    .tool_call
                    .as_ref()
                    .is_some_and(|call| call.name == "echo")
                {
                    return Err("echo denied".to_owned());
                }
                Ok(())
            }),
        );
    }
}

#[tokio::test]
async fn extension_gate_blocks_tool_execution() {
    let turns = vec![
        assistant_turn(tool_call(0, "c1", "echo", json!({})), StopReason::ToolUse),
        text_turn("done"),
    ];
    let calls = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(FakeTool {
        name: "echo",
        mode: ExecutionMode::Parallel,
        delay: Duration::ZERO,
        calls: calls.clone(),
    }));
    let mut extensions = ExtensionRegistry::with_tools(tools);
    extensions.load(&BlockEchoExtension);

    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (_steering_tx, steering_rx) = mpsc::unbounded_channel();
    let (_follow_tx, follow_rx) = mpsc::unbounded_channel();
    let mut messages = vec![AgentMessage::user("go")];
    let provider = FakeProvider::new(turns);

    run_agent_with_extensions(RunAgentExtensionsParams {
        run: AgentRun {
            provider: &provider,
            model: &Model::new("fake", "fake"),
            messages: &mut messages,
            steering: steering_rx,
            follow_up: follow_rx,
            cancel: CancellationToken::new(),
            events: events_tx,
            options: AgentOptions::default(),
        },
        extensions: Arc::new(extensions),
        transform: None,
    })
    .await
    .unwrap();

    let mut events = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        events.push(event);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolExecutionEnd { result, .. }
            if result.is_error && result.content.contains("echo denied")
    )));
    assert_eq!(end_reason(&events), Some(AgentEndReason::Completed));
    drop(_steering_tx);
    drop(_follow_tx);
}

struct NoticeExtension;

impl Extension for NoticeExtension {
    fn name(&self) -> &str {
        "notice"
    }

    fn register(&self, api: &mut ExtensionApi) {
        api.add_hook(
            HookEvent::BeforeProviderRequest,
            Semantics::Notification,
            Arc::new(|context| {
                context.system_prompt = "NOTICE FROM EXTENSION".to_owned();
                Ok(())
            }),
        );
    }
}

#[tokio::test]
async fn extension_injects_system_prompt() {
    let provider = FakeProvider::new(vec![text_turn("done")]);
    let mut extensions = ExtensionRegistry::new();
    extensions.load(&NoticeExtension);

    let (events_tx, _events_rx) = mpsc::unbounded_channel();
    let (_steering_tx, steering_rx) = mpsc::unbounded_channel();
    let (_follow_tx, follow_rx) = mpsc::unbounded_channel();
    let mut messages = vec![AgentMessage::user("go")];

    run_agent_with_extensions(RunAgentExtensionsParams {
        run: AgentRun {
            provider: &provider,
            model: &Model::new("fake", "fake"),
            messages: &mut messages,
            steering: steering_rx,
            follow_up: follow_rx,
            cancel: CancellationToken::new(),
            events: events_tx,
            options: AgentOptions::default(),
        },
        extensions: Arc::new(extensions),
        transform: None,
    })
    .await
    .unwrap();

    let seen = provider.seen.lock().unwrap();
    let first = seen.first().expect("provider was called");
    assert!(first.iter().any(|message| {
        message.role == Role::System
            && message.content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::Text { text } if text.contains("NOTICE FROM EXTENSION")
                )
            })
    }));
    drop(_steering_tx);
    drop(_follow_tx);
}

struct ToggleExtension {
    active: Arc<AtomicBool>,
}

impl Extension for ToggleExtension {
    fn name(&self) -> &str {
        "toggle"
    }

    fn register(&self, api: &mut ExtensionApi) {
        let active = Arc::clone(&self.active);
        api.register_command(
            "toggle",
            Arc::new(move |ctx| {
                let enabled = !active.load(Ordering::SeqCst);
                active.store(enabled, Ordering::SeqCst);
                ctx.set_active_tools(if enabled {
                    Some(vec!["read".to_owned()])
                } else {
                    None
                });
            }),
        );
    }
}

async fn run_specs_turn(provider: &FakeProvider, extensions: Arc<ExtensionRegistry>) {
    let mut messages = vec![AgentMessage::user("go")];
    let (events_tx, _events_rx) = mpsc::unbounded_channel();
    let (_steering_tx, steering_rx) = mpsc::unbounded_channel();
    let (_follow_tx, follow_rx) = mpsc::unbounded_channel();
    run_agent_with_extensions(RunAgentExtensionsParams {
        run: AgentRun {
            provider,
            model: &Model::new("fake", "fake"),
            messages: &mut messages,
            steering: steering_rx,
            follow_up: follow_rx,
            cancel: CancellationToken::new(),
            events: events_tx,
            options: AgentOptions::default(),
        },
        extensions,
        transform: None,
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn provider_sees_active_toolset_and_restores_it() {
    let provider = FakeProvider::new(vec![text_turn("one"), text_turn("two"), text_turn("three")]);
    let mut registry = ToolRegistry::new();
    for name in ["read", "write", "edit", "bash"] {
        registry.register(Arc::new(FakeTool {
            name,
            mode: ExecutionMode::Parallel,
            delay: Duration::ZERO,
            calls: Arc::new(AtomicUsize::new(0)),
        }));
    }
    let mut extensions = ExtensionRegistry::with_tools(registry);
    extensions.load(&ToggleExtension {
        active: Arc::new(AtomicBool::new(false)),
    });
    let extensions = Arc::new(extensions);

    run_specs_turn(&provider, Arc::clone(&extensions)).await;
    assert!(extensions.run_command("toggle", ""));
    run_specs_turn(&provider, Arc::clone(&extensions)).await;
    assert!(extensions.run_command("toggle", ""));
    run_specs_turn(&provider, Arc::clone(&extensions)).await;

    let specs = provider.specs_seen();
    assert_eq!(specs.len(), 3);
    assert_eq!(specs[0].len(), 4);
    assert_eq!(specs[1], vec!["read".to_owned()]);
    assert_eq!(specs[2].len(), 4);
}

fn write_target_turn(path: &str) -> Vec<StreamEvent> {
    let mut blocks = tool_call(
        0,
        "e1",
        "edit",
        json!({"path": path, "old_text": "a", "new_text": "b"}),
    );
    blocks.extend(tool_call(
        1,
        "e2",
        "edit",
        json!({"path": path, "old_text": "c", "new_text": "d"}),
    ));
    assistant_turn(blocks, StopReason::ToolUse)
}

#[tokio::test]
async fn same_write_target_runs_serially() {
    let path = "/tmp/toycode-batch-same.txt";
    let turns = vec![write_target_turn(path), text_turn("done")];
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let order = Arc::new(Mutex::new(Vec::new()));

    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(FakeWriteTool {
        delay: Duration::from_millis(40),
        active: active.clone(),
        peak: peak.clone(),
        order: order.clone(),
    }));
    let (events_tx, _events_rx) = mpsc::unbounded_channel();
    let (_steering_tx, steering_rx) = mpsc::unbounded_channel();
    let (_follow_tx, follow_rx) = mpsc::unbounded_channel();
    let mut messages = vec![AgentMessage::user("go")];
    run_agent(RunAgentParams {
        run: AgentRun {
            provider: &FakeProvider::new(turns),
            model: &Model::new("fake", "fake"),
            messages: &mut messages,
            steering: steering_rx,
            follow_up: follow_rx,
            cancel: CancellationToken::new(),
            events: events_tx,
            options: AgentOptions::default(),
        },
        tools: Arc::new(registry),
    })
    .await
    .unwrap();
    drop(_steering_tx);
    drop(_follow_tx);

    assert_eq!(
        peak.load(Ordering::SeqCst),
        1,
        "calls to the same target should run serially"
    );
    assert_eq!(
        *order.lock().unwrap(),
        vec!["e1".to_owned(), "e2".to_owned()],
        "results should be fed back in call order"
    );
}

#[tokio::test]
async fn different_write_targets_run_concurrently() {
    let turns = vec![
        {
            let mut blocks =
                tool_call(0, "e1", "edit", json!({"path": "/tmp/toycode-batch-a.txt"}));
            blocks.extend(tool_call(
                1,
                "e2",
                "edit",
                json!({"path": "/tmp/toycode-batch-b.txt"}),
            ));
            assistant_turn(blocks, StopReason::ToolUse)
        },
        text_turn("done"),
    ];
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));

    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(FakeWriteTool {
        delay: Duration::from_millis(40),
        active: active.clone(),
        peak: peak.clone(),
        order: Arc::new(Mutex::new(Vec::new())),
    }));
    let (events_tx, _events_rx) = mpsc::unbounded_channel();
    let (_steering_tx, steering_rx) = mpsc::unbounded_channel();
    let (_follow_tx, follow_rx) = mpsc::unbounded_channel();
    let mut messages = vec![AgentMessage::user("go")];
    run_agent(RunAgentParams {
        run: AgentRun {
            provider: &FakeProvider::new(turns),
            model: &Model::new("fake", "fake"),
            messages: &mut messages,
            steering: steering_rx,
            follow_up: follow_rx,
            cancel: CancellationToken::new(),
            events: events_tx,
            options: AgentOptions::default(),
        },
        tools: Arc::new(registry),
    })
    .await
    .unwrap();
    drop(_steering_tx);
    drop(_follow_tx);

    assert_eq!(
        peak.load(Ordering::SeqCst),
        2,
        "calls to different targets should run concurrently"
    );
}

#[test]
fn turn_limit_helper_handles_zero_and_boundary() {
    assert!(!turn_limit_reached(0, 0));
    assert!(turn_limit_reached(200, 200));
    assert!(!turn_limit_reached(200, 0));
}

#[test]
fn default_options_allow_200_turns() {
    let options = AgentOptions::default();
    assert_eq!(options.max_turns, 200);
    assert_eq!(options.max_truncation_retries, 2);
    let json = serde_json::to_value(&options).unwrap();
    assert_eq!(json["max_turns"], 200);
}

fn echo_turn(index: usize) -> Vec<StreamEvent> {
    assistant_turn(
        tool_call(0, &format!("c{index}"), "echo", json!({})),
        StopReason::ToolUse,
    )
}

fn echo_registry() -> Arc<ToolRegistry> {
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(FakeTool {
        name: "echo",
        mode: ExecutionMode::Sequential,
        delay: Duration::ZERO,
        calls: Arc::new(AtomicUsize::new(0)),
    }));
    Arc::new(registry)
}

fn collect_events(rx: &mut mpsc::UnboundedReceiver<AgentEvent>) -> Vec<AgentEvent> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

#[tokio::test]
async fn max_turns_emits_turn_limit_reached_and_stops() {
    let turns = (0..4).map(echo_turn).collect();
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (_steering_tx, steering_rx) = mpsc::unbounded_channel();
    let (_follow_tx, follow_rx) = mpsc::unbounded_channel();
    let mut messages = vec![AgentMessage::user("go")];
    let outcome: AgentRunOutcome = run_agent(RunAgentParams {
        run: AgentRun {
            provider: &FakeProvider::new(turns),
            model: &Model::new("fake", "fake"),
            messages: &mut messages,
            steering: steering_rx,
            follow_up: follow_rx,
            cancel: CancellationToken::new(),
            events: events_tx,
            options: AgentOptions {
                max_turns: 3,
                max_truncation_retries: 2,
                session_id: None,
            },
        },
        tools: echo_registry(),
    })
    .await
    .unwrap();
    drop(_steering_tx);
    drop(_follow_tx);

    assert_eq!(outcome.reason, AgentEndReason::MaxTurns);
    assert_eq!(outcome.turns_executed, 3);
    let events = collect_events(&mut events_rx);
    assert_eq!(end_reason(&events), Some(AgentEndReason::MaxTurns));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::TurnLimitReached {
            turns_executed: 3,
            max_turns: 3,
        }
    )));
}

#[tokio::test]
async fn zero_max_turns_never_stops_on_turn_limit() {
    let mut turns: Vec<Vec<StreamEvent>> = (0..25).map(echo_turn).collect();
    turns.push(text_turn("done"));
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (_steering_tx, steering_rx) = mpsc::unbounded_channel();
    let (_follow_tx, follow_rx) = mpsc::unbounded_channel();
    let mut messages = vec![AgentMessage::user("go")];
    let outcome = run_agent(RunAgentParams {
        run: AgentRun {
            provider: &FakeProvider::new(turns),
            model: &Model::new("fake", "fake"),
            messages: &mut messages,
            steering: steering_rx,
            follow_up: follow_rx,
            cancel: CancellationToken::new(),
            events: events_tx,
            options: AgentOptions {
                max_turns: 0,
                max_truncation_retries: 2,
                session_id: None,
            },
        },
        tools: echo_registry(),
    })
    .await
    .unwrap();
    drop(_steering_tx);
    drop(_follow_tx);

    assert_eq!(outcome.reason, AgentEndReason::Completed);
    assert_eq!(outcome.turns_executed, 26);
    let events = collect_events(&mut events_rx);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::TurnLimitReached { .. }))
    );
}

#[tokio::test]
async fn follow_up_message_survives_turn_limit_boundary() {
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (_steering_tx, steering_rx) = mpsc::unbounded_channel();
    let (follow_tx, follow_rx) = mpsc::unbounded_channel();
    follow_tx.send("continue please".to_owned()).unwrap();
    // 第 1 轮为纯文本回复，恰好落在 max_turns；第二轮无预设事件，自然完成。
    let turns = vec![text_turn("first")];
    let mut messages = vec![AgentMessage::user("go")];
    let outcome = run_agent(RunAgentParams {
        run: AgentRun {
            provider: &FakeProvider::new(turns),
            model: &Model::new("fake", "fake"),
            messages: &mut messages,
            steering: steering_rx,
            follow_up: follow_rx,
            cancel: CancellationToken::new(),
            events: events_tx,
            options: AgentOptions {
                max_turns: 1,
                max_truncation_retries: 2,
                session_id: None,
            },
        },
        tools: echo_registry(),
    })
    .await
    .unwrap();
    drop(_steering_tx);
    drop(follow_tx);

    assert_eq!(outcome.reason, AgentEndReason::Completed);
    let events = collect_events(&mut events_rx);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::TurnLimitReached { .. }))
    );
    assert!(messages.iter().any(
        |message| matches!(message, AgentMessage::User { text } if text == "continue please")
    ));
}
