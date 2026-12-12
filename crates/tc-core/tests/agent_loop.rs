//! Agent 循环测试：用假 Provider 与假工具验证工程壳。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tc_ai::{
    ContentBlock, ContentDelta, EventStream, LlmMessage, Model, Provider, RequestOptions, Role,
    StopReason, StreamEvent, ToolSpec, Usage,
};
use tc_core::{
    AgentEndReason, AgentEvent, AgentMessage, AgentOptions, AgentTool, ExecutionMode, Extension,
    ExtensionApi, ExtensionRegistry, HookEvent, Semantics, ToolRegistry, ToolResult, run_agent,
    run_agent_with_extensions,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct FakeProvider {
    turns: Mutex<VecDeque<Vec<StreamEvent>>>,
    seen: Mutex<Vec<Vec<LlmMessage>>>,
}

impl FakeProvider {
    fn new(turns: Vec<Vec<StreamEvent>>) -> Self {
        Self {
            turns: Mutex::new(turns.into()),
            seen: Mutex::new(Vec::new()),
        }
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
        _tools: &'a [ToolSpec],
        _options: &'a RequestOptions,
        _cancel: CancellationToken,
    ) -> EventStream<'a> {
        self.seen.lock().unwrap().push(messages.to_vec());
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

    run_agent(
        &provider,
        &model,
        &mut messages,
        Arc::new(registry),
        steering_rx,
        follow_rx,
        CancellationToken::new(),
        events_tx,
        AgentOptions::default(),
    )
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

    run_agent(
        &provider,
        &model,
        &mut messages,
        Arc::new(registry),
        steering_rx,
        follow_rx,
        CancellationToken::new(),
        events_tx,
        AgentOptions::default(),
    )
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
    };

    run_agent(
        &provider,
        &model,
        &mut messages,
        Arc::new(registry),
        steering_rx,
        follow_rx,
        CancellationToken::new(),
        events_tx,
        options,
    )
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

    run_agent(
        &provider,
        &model,
        &mut messages,
        Arc::new(ToolRegistry::new()),
        steering_rx,
        follow_rx,
        cancel,
        events_tx,
        AgentOptions::default(),
    )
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

    run_agent(
        &provider,
        &model,
        &mut messages,
        Arc::new(registry),
        steering_rx,
        follow_rx,
        CancellationToken::new(),
        events_tx,
        AgentOptions::default(),
    )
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

    run_agent(
        &provider,
        &model,
        &mut messages,
        Arc::new(ToolRegistry::new()),
        steering_rx,
        follow_rx,
        CancellationToken::new(),
        events_tx,
        AgentOptions::default(),
    )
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

    run_agent(
        &provider,
        &model,
        &mut messages,
        Arc::new(ToolRegistry::new()),
        steering_rx,
        follow_rx,
        CancellationToken::new(),
        events_tx,
        AgentOptions::default(),
    )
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
        api.add_hook(HookEvent::ToolCall, Semantics::Gate, Arc::new(|context| {
            if context
                .tool_call
                .as_ref()
                .is_some_and(|call| call.name == "echo")
            {
                return Err("echo denied".to_owned());
            }
            Ok(())
        }));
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

    run_agent_with_extensions(
        &provider,
        &Model::new("fake", "fake"),
        &mut messages,
        Arc::new(extensions),
        steering_rx,
        follow_rx,
        CancellationToken::new(),
        events_tx,
        AgentOptions::default(),
        None,
    )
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

    run_agent_with_extensions(
        &provider,
        &Model::new("fake", "fake"),
        &mut messages,
        Arc::new(extensions),
        steering_rx,
        follow_rx,
        CancellationToken::new(),
        events_tx,
        AgentOptions::default(),
        None,
    )
    .await
    .unwrap();

    let seen = provider.seen.lock().unwrap();
    let first = seen.first().expect("provider was called");
    assert!(first.iter().any(|message| {
        message.role == Role::System
            && message.content.iter().any(|block| matches!(
                block,
                ContentBlock::Text { text } if text.contains("NOTICE FROM EXTENSION")
            ))
    }));
    drop(_steering_tx);
    drop(_follow_tx);
}
