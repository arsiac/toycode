//! OpenAI 兼容 Provider：reqwest bytes_stream + SSE 解析。
//!
//! SSE 解析被单独抽成 [`parse_sse`]，可用合成字节流做无网络单测。

use std::collections::BTreeSet;
use std::time::Duration;

use async_stream::try_stream;
use futures::{Stream, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    ContentBlock, ContentDelta, Error, EventStream, LlmMessage, Model, Provider, RequestOptions,
    Result, Role, StopReason, StreamEvent, ToolSpec, Usage,
};

/// 默认请求超时秒数。
pub const DEFAULT_TIMEOUT_SECS: u64 = 300;
/// 单行 SSE 最大缓冲字节数。
const MAX_LINE_BYTES: usize = 1024 * 1024;

/// OpenAI 兼容 HTTP Provider。
#[derive(Debug, Clone)]
pub struct OpenAiProvider {
    base_url: String,
    api_key: String,
    client: reqwest::Client,
    timeout_secs: u64,
}

impl OpenAiProvider {
    /// 用 base URL 与 API Key 构造 Provider，超时取默认值。
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self::with_timeout(base_url, api_key, DEFAULT_TIMEOUT_SECS)
    }

    /// 用指定超时秒数构造 Provider。
    pub fn with_timeout(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        timeout_secs: u64,
    ) -> Self {
        Self::with_client_timeout(base_url, api_key, reqwest::Client::new(), timeout_secs)
    }

    /// 用自定义 HTTP 客户端构造 Provider，超时取默认值。
    pub fn with_client(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        client: reqwest::Client,
    ) -> Self {
        Self::with_client_timeout(base_url, api_key, client, DEFAULT_TIMEOUT_SECS)
    }

    /// 用自定义客户端与超时秒数构造 Provider，便于测试或定制连接参数。
    pub fn with_client_timeout(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        client: reqwest::Client,
        timeout_secs: u64,
    ) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            api_key: api_key.into(),
            client,
            timeout_secs,
        }
    }
}

impl Provider for OpenAiProvider {
    fn id(&self) -> &str {
        "openai"
    }

    fn stream<'a>(
        &'a self,
        model: &'a Model,
        messages: &'a [LlmMessage],
        tools: &'a [ToolSpec],
        options: &'a RequestOptions,
        cancel: CancellationToken,
    ) -> EventStream<'a> {
        let url = format!("{}/chat/completions", self.base_url);
        let api_key = self.api_key.clone();
        let client = self.client.clone();
        let timeout = Duration::from_secs(self.timeout_secs);
        let body = build_request(model, messages, tools, options);

        // 在 async move 块里完成请求和状态码检查：stream() 本身不是 async，
        // 把请求 future 移入流内再 await，可避免 response 被 text() 消费后
        // 又调用 bytes_stream() 的借用冲突，同时不缓冲整个响应体。
        let request = async move {
            let response = client
                .post(&url)
                .bearer_auth(&api_key)
                .json(&body)
                .timeout(timeout)
                .send()
                .await?;
            let status = response.status();
            if !status.is_success() {
                let text = response.text().await.unwrap_or_default();
                Err(Error::Api {
                    status: status.as_u16(),
                    body: text,
                })
            } else {
                Ok::<_, Error>(response)
            }
        };

        Box::pin(try_stream! {
            let response = request.await?;
            let mut events = Box::pin(parse_sse(response.bytes_stream(), cancel));
            while let Some(event) = events.next().await {
                yield event?;
            }
        })
    }
}

// ------------------------------ 请求构造 ------------------------------

fn build_request(
    model: &Model,
    messages: &[LlmMessage],
    tools: &[ToolSpec],
    options: &RequestOptions,
) -> Value {
    let mut serialized = Vec::with_capacity(messages.len());
    for message in messages {
        let mut item = json!({ "role": role_name(message.role) });
        item["content"] = content_to_value(&message.content, message.role == Role::Assistant);

        if message.role == Role::Assistant {
            let calls: Vec<Value> = message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolCall {
                        id,
                        name,
                        arguments,
                    } => Some(json!({
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": arguments.to_string()
                        }
                    })),
                    _ => None,
                })
                .collect();
            if !calls.is_empty() {
                item["tool_calls"] = json!(calls);
            }
        }

        if let Some(id) = &message.tool_call_id {
            item["tool_call_id"] = json!(id);
        }
        serialized.push(item);
    }

    let mut body = json!({
        "model": model.id,
        "messages": serialized,
        "stream": true,
        "stream_options": { "include_usage": true },
    });

    if !tools.is_empty() {
        body["tools"] = json!(
            tools
                .iter()
                .map(|tool| json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    }
                }))
                .collect::<Vec<_>>()
        );
    }
    if let Some(max_tokens) = options.max_tokens {
        body["max_completion_tokens"] = json!(max_tokens);
    }
    if let Some(temperature) = options.temperature {
        body["temperature"] = json!(temperature);
    }
    body
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

fn content_to_value(blocks: &[ContentBlock], assistant: bool) -> Value {
    let texts: Vec<&str> = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let images: Vec<(&str, &str)> = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Image { data, mime_type } => Some((data.as_str(), mime_type.as_str())),
            _ => None,
        })
        .collect();

    if images.is_empty() {
        if texts.is_empty() {
            // assistant 用 tool_calls 回复时，content 必须为 null
            if assistant {
                Value::Null
            } else {
                Value::String(String::new())
            }
        } else {
            Value::String(texts.join("\n"))
        }
    } else {
        let mut parts = Vec::with_capacity(texts.len() + images.len());
        for text in texts {
            parts.push(json!({ "type": "text", "text": text }));
        }
        for (data, mime) in images {
            parts.push(json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{mime};base64,{data}") }
            }));
        }
        Value::Array(parts)
    }
}

// ------------------------------ SSE 解析 ------------------------------

#[derive(Default)]
struct ParseState {
    /// 已经发出 ContentBlockStart 的块索引（0=文本，1=推理，>=2=工具调用）
    started: BTreeSet<usize>,
    message_stopped: bool,
}

/// 把任意字节流按 OpenAI SSE 协议解析为统一事件。
///
/// 泛型设计让它既能接 `response.bytes_stream()`，也能在单测里喂合成分块。
pub fn parse_sse<S, B, E>(
    input: S,
    cancel: CancellationToken,
) -> impl Stream<Item = Result<StreamEvent>>
where
    S: Stream<Item = std::result::Result<B, E>> + Send + 'static,
    B: AsRef<[u8]>,
    E: std::fmt::Display,
{
    try_stream! {
        let mut state = ParseState::default();
        let mut buffer: Vec<u8> = Vec::new();
        tokio::pin!(input);

        yield StreamEvent::MessageStart { role: Role::Assistant };

        while let Some(item) = input.next().await {
            if state.message_stopped {
                break;
            }
            if cancel.is_cancelled() {
                Err(Error::Cancelled)?;
            }
            let bytes = item.map_err(|e| Error::Stream(format!("failed to read response stream: {e}")))?;
            buffer.extend_from_slice(bytes.as_ref());
            if buffer.len() > MAX_LINE_BYTES && !buffer.contains(&b'\n') {
                Err(Error::Stream(format!("SSE line exceeds {MAX_LINE_BYTES} bytes")))?;
            }

            while let Some(pos) = buffer.iter().position(|byte| *byte == b'\n') {
                let raw: Vec<u8> = buffer.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&raw);
                let line = line.trim_end_matches('\n').trim_end_matches('\r');
                let Some(payload) = line.strip_prefix("data:") else {
                    continue;
                };
                let payload = payload.trim();
                if payload.is_empty() {
                    continue;
                }

                if payload == "[DONE]" {
                    let mut closing = Vec::new();
                    close_blocks(&mut state, &mut closing);
                    for event in closing {
                        yield event;
                    }
                    state.message_stopped = true;
                    yield StreamEvent::MessageStop;
                    break;
                }

                let chunk: ChatChunk = serde_json::from_str(payload)?;
                for event in handle_chunk(chunk, &mut state) {
                    yield event;
                }
            }
        }

        // 流提前结束（未收到 [DONE]）时补齐块与结束事件
        let mut closing = Vec::new();
        close_blocks(&mut state, &mut closing);
        for event in closing {
            yield event;
        }
        if !state.message_stopped {
            yield StreamEvent::MessageStop;
        }
    }
}

fn ensure_start(
    state: &mut ParseState,
    out: &mut Vec<StreamEvent>,
    index: usize,
    block: ContentBlock,
) {
    if state.started.insert(index) {
        out.push(StreamEvent::ContentBlockStart { index, block });
    }
}

fn close_blocks(state: &mut ParseState, out: &mut Vec<StreamEvent>) {
    for index in std::mem::take(&mut state.started) {
        out.push(StreamEvent::ContentBlockStop { index });
    }
}

fn handle_chunk(chunk: ChatChunk, state: &mut ParseState) -> Vec<StreamEvent> {
    let mut out = Vec::new();

    for choice in chunk.choices {
        for call in choice.delta.tool_calls {
            // 工具调用块从索引 2 开始，避开 text(0) 与 thinking(1)
            let block_index = 2 + call.index;
            ensure_start(
                state,
                &mut out,
                block_index,
                ContentBlock::ToolCall {
                    id: String::new(),
                    name: String::new(),
                    arguments: Value::Null,
                },
            );
            if let Some(id) = call.id {
                out.push(StreamEvent::ContentBlockDelta {
                    index: block_index,
                    delta: ContentDelta::ToolCallId {
                        index: call.index,
                        id,
                    },
                });
            }
            if let Some(name) = call.function.as_ref().and_then(|f| f.name.clone()) {
                out.push(StreamEvent::ContentBlockDelta {
                    index: block_index,
                    delta: ContentDelta::ToolCallName {
                        index: call.index,
                        name,
                    },
                });
            }
            if let Some(arguments) = call
                .function
                .as_ref()
                .and_then(|f| f.arguments.clone())
                .filter(|arguments| !arguments.is_empty())
            {
                out.push(StreamEvent::ContentBlockDelta {
                    index: block_index,
                    delta: ContentDelta::ToolCallArguments {
                        index: call.index,
                        arguments,
                    },
                });
            }
        }

        if let Some(text) = choice.delta.content.filter(|text| !text.is_empty()) {
            ensure_start(
                state,
                &mut out,
                0,
                ContentBlock::Text {
                    text: String::new(),
                },
            );
            out.push(StreamEvent::ContentBlockDelta {
                index: 0,
                delta: ContentDelta::Text { text },
            });
        }

        if let Some(thinking) = choice
            .delta
            .reasoning_content
            .filter(|text| !text.is_empty())
        {
            ensure_start(
                state,
                &mut out,
                1,
                ContentBlock::Thinking {
                    thinking: String::new(),
                    signature: None,
                },
            );
            out.push(StreamEvent::ContentBlockDelta {
                index: 1,
                delta: ContentDelta::Thinking { thinking },
            });
        }

        if let Some(reason) = choice.finish_reason {
            let stop_reason = match reason.as_str() {
                "length" => StopReason::Length,
                "tool_calls" | "function_call" => StopReason::ToolUse,
                "stop" => StopReason::Stop,
                _ => StopReason::Error,
            };
            close_blocks(state, &mut out);
            out.push(StreamEvent::MessageDelta {
                usage: Usage::default(),
                stop_reason: Some(stop_reason),
            });
        }
    }

    if let Some(usage) = chunk.usage {
        out.push(StreamEvent::Usage(Usage {
            input_tokens: usage.prompt_tokens,
            output_tokens: usage.completion_tokens,
            cache_read_tokens: usage
                .prompt_tokens_details
                .map_or(0, |details| details.cached_tokens),
            cache_write_tokens: 0,
        }));
    }

    out
}

// ------------------------------ 线格式 ------------------------------

#[derive(Debug, Deserialize)]
struct ChatChunk {
    #[serde(default)]
    choices: Vec<Choice>,
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    #[serde(default)]
    delta: Delta,
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Delta {
    content: Option<String>,
    reasoning_content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<DeltaToolCall>,
}

#[derive(Debug, Deserialize)]
struct DeltaToolCall {
    #[serde(default)]
    index: usize,
    id: Option<String>,
    #[serde(default)]
    function: Option<DeltaFunction>,
}

#[derive(Debug, Default, Deserialize)]
struct DeltaFunction {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct OpenAiUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    prompt_tokens_details: Option<PromptDetails>,
}

#[derive(Debug, Default, Deserialize)]
struct PromptDetails {
    #[serde(default)]
    cached_tokens: u64,
}

// ------------------------------ 测试 ------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    fn events_of(payloads: Vec<String>) -> Vec<StreamEvent> {
        let chunks: Vec<std::result::Result<Vec<u8>, std::io::Error>> = payloads
            .into_iter()
            .map(|payload| Ok(format!("data: {payload}\n\n").into_bytes()))
            .collect();
        let stream = parse_sse(futures::stream::iter(chunks), CancellationToken::new());
        futures::executor::block_on(stream.collect::<Vec<_>>())
            .into_iter()
            .map(|result| result.expect("parse ok"))
            .collect()
    }

    #[test]
    fn streams_text_and_usage() {
        let events = events_of(vec![
            r#"{"choices":[{"delta":{"role":"assistant","content":"Hello"}}]}"#.into(),
            r#"{"choices":[{"delta":{"content":" world"}}]}"#.into(),
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#.into(),
            r#"{"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":5}}}"#.into(),
            "[DONE]".into(),
        ]);

        let text: String = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ContentBlockDelta {
                    delta: ContentDelta::Text { text },
                    ..
                } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Hello world");

        let usage = events.iter().find_map(|event| match event {
            StreamEvent::Usage(usage) => Some(*usage),
            _ => None,
        });
        assert_eq!(
            usage,
            Some(Usage {
                input_tokens: 11,
                output_tokens: 3,
                cache_read_tokens: 5,
                cache_write_tokens: 0,
            })
        );
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::MessageDelta {
                stop_reason: Some(StopReason::Stop),
                ..
            }
        )));
        assert_eq!(events.last(), Some(&StreamEvent::MessageStop));
    }

    #[test]
    fn handles_chunks_split_mid_json() {
        let whole = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            r#"{"choices":[{"delta":{"content":"Hi"}}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":4,"completion_tokens":1}}"#
        );
        let bytes = whole.into_bytes();
        let split = 24; // 故意切在 JSON 中间
        let chunks: Vec<std::result::Result<Vec<u8>, std::io::Error>> =
            vec![Ok(bytes[..split].to_vec()), Ok(bytes[split..].to_vec())];
        let events: Vec<StreamEvent> = futures::executor::block_on(
            parse_sse(futures::stream::iter(chunks), CancellationToken::new()).collect::<Vec<_>>(),
        )
        .into_iter()
        .map(|event| event.expect("parse ok"))
        .collect();

        let text: String = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ContentBlockDelta {
                    delta: ContentDelta::Text { text },
                    ..
                } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Hi");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::Usage(_)))
        );
    }

    #[test]
    fn streams_tool_call_fragments() {
        let events = events_of(vec![
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"read","arguments":""}}]}}]}"#.into(),
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\""}}]}}]}"#.into(),
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":":\"src/main.rs\"}"}}]}}]}"#.into(),
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#.into(),
            "[DONE]".into(),
        ]);

        let start = events.iter().find(|event| {
            matches!(
                event,
                StreamEvent::ContentBlockStart {
                    index: 2,
                    block: ContentBlock::ToolCall { .. },
                }
            )
        });
        assert!(start.is_some());

        let arguments: String = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ContentBlockDelta {
                    delta: ContentDelta::ToolCallArguments { arguments, .. },
                    ..
                } => Some(arguments.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(arguments, r#"{"path":"src/main.rs"}"#);

        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::MessageDelta {
                stop_reason: Some(StopReason::ToolUse),
                ..
            }
        )));
    }

    #[test]
    fn streams_reasoning_content() {
        let events = events_of(vec![
            r#"{"choices":[{"delta":{"reasoning_content":"let me think"}}]}"#.into(),
            r#"{"choices":[{"delta":{"content":"answer"}}]}"#.into(),
            "[DONE]".into(),
        ]);
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::ContentBlockDelta {
                delta: ContentDelta::Thinking { .. },
                ..
            }
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::ContentBlockDelta {
                delta: ContentDelta::Text { .. },
                ..
            }
        )));
    }

    #[test]
    fn emits_message_start_first() {
        let events = events_of(vec!["[DONE]".into()]);
        assert_eq!(
            events.first(),
            Some(&StreamEvent::MessageStart {
                role: Role::Assistant
            })
        );
    }

    #[test]
    fn stops_reading_after_done() {
        let events = events_of(vec![
            r#"{"choices":[{"delta":{"content":"first"}}]}"#.into(),
            "[DONE]".into(),
            r#"{"choices":[{"delta":{"content":"second"}}]}"#.into(),
        ]);
        let text: String = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ContentBlockDelta {
                    delta: ContentDelta::Text { text },
                    ..
                } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "first");
    }

    #[test]
    fn rejects_oversized_sse_line() {
        let chunks: Vec<std::result::Result<Vec<u8>, std::io::Error>> =
            vec![Ok(vec![b'x'; MAX_LINE_BYTES + 1])];
        let events: Vec<Result<StreamEvent>> = futures::executor::block_on(
            parse_sse(futures::stream::iter(chunks), CancellationToken::new()).collect::<Vec<_>>(),
        );
        assert_eq!(events.len(), 2);
        assert!(events[1].as_ref().is_err());
        assert!(
            events[1]
                .as_ref()
                .unwrap_err()
                .to_string()
                .contains("exceeds")
        );
    }

    #[test]
    fn request_enables_streaming_usage_and_tools() {
        let model = Model::new("gpt-4o-mini", "openai");
        let messages = vec![LlmMessage::user("hello")];
        let tools = vec![ToolSpec {
            name: "read".into(),
            description: "read a file".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }];
        let body = build_request(&model, &messages, &tools, &RequestOptions::default());

        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["stream_options"]["include_usage"], json!(true));
        assert_eq!(body["tools"][0]["function"]["name"], json!("read"));
        assert_eq!(body["messages"][0]["content"], json!("hello"));
    }
}
