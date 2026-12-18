//! Responses API 请求体构造与 SSE 解析。

use std::collections::{BTreeSet, HashMap};

use async_stream::try_stream;
use futures::{Stream, StreamExt};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    ContentBlock, ContentDelta, Error, LlmMessage, Model, RequestOptions, Result, Role, StopReason,
    StreamEvent, ToolSpec, Usage,
};

use super::{MAX_LINE_BYTES, clip_response};

/// 构造 Responses API 请求体。
pub(super) fn build_responses_request(
    model: &Model,
    messages: &[LlmMessage],
    tools: &[ToolSpec],
    options: &RequestOptions,
) -> Value {
    let mut instructions = Vec::new();
    let mut input = Vec::new();

    for message in messages {
        match message.role {
            Role::System => instructions.extend(texts(message)),
            Role::User => input.push(json!({
                "role": "user",
                "content": user_content(message),
            })),
            Role::Assistant => {
                let texts: Vec<&str> = texts(message);
                if !texts.is_empty() {
                    input.push(json!({
                        "role": "assistant",
                        "content": texts.iter().map(|text| json!({
                            "type": "output_text",
                            "text": text,
                        })).collect::<Vec<_>>(),
                    }));
                }
                for block in &message.content {
                    match block {
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                        } => input.push(json!({
                            "type": "function_call",
                            "call_id": id,
                            "name": name,
                            "arguments": arguments.to_string(),
                        })),
                        ContentBlock::Thinking {
                            signature: Some(signature),
                            ..
                        } if !signature.is_empty() => {
                            input.push(json!({
                                "type": "reasoning",
                                "summary": [],
                                "encrypted_content": signature,
                            }));
                        }
                        _ => {}
                    }
                }
            }
            Role::Tool => match &message.tool_call_id {
                Some(id) => input.push(json!({
                    "type": "function_call_output",
                    "call_id": id,
                    "output": texts(message).join("\n"),
                })),
                None => debug!(model = %model.id, "tool message without call_id skipped"),
            },
        }
    }

    let mut body = json!({
        "model": model.id,
        "input": input,
        "stream": true,
        "store": false,
        "max_output_tokens": options.max_tokens.unwrap_or(model.max_output_tokens),
    });
    if !instructions.is_empty() {
        body["instructions"] = json!(instructions.join("\n"));
    }
    if !tools.is_empty() {
        body["tools"] = json!(
            tools
                .iter()
                .map(|tool| json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                }))
                .collect::<Vec<_>>()
        );
    }
    if model.reasoning {
        let mut reasoning = json!({ "summary": "auto" });
        if let Some(effort) = &model.reasoning_effort {
            reasoning["effort"] = json!(effort);
        }
        body["reasoning"] = reasoning;
    }
    if let Some(temperature) = options.temperature {
        body["temperature"] = json!(temperature);
    }
    body
}

/// 提取消息中的纯文本块。
fn texts(message: &LlmMessage) -> Vec<&str> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// 把用户消息的文本与图片块映射为 Responses 输入内容。
fn user_content(message: &LlmMessage) -> Value {
    let mut parts = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Text { text } => parts.push(json!({
                "type": "input_text",
                "text": text,
            })),
            ContentBlock::Image { data, mime_type } => parts.push(json!({
                "type": "input_image",
                "image_url": format!("data:{mime_type};base64,{data}"),
            })),
            _ => {}
        }
    }
    Value::Array(parts)
}

#[derive(Default)]
struct ParseState {
    started: BTreeSet<usize>,
    /// item_id 到工具块索引的映射。
    tool_blocks: HashMap<String, usize>,
    /// 已拼接的工具参数，用于 output_item.done 兜底判断。
    tool_arguments: HashMap<usize, String>,
    /// 已发出 call_id 的工具块，按字段独立记账以支持补齐另一半。
    tool_ids: BTreeSet<usize>,
    /// 已发出 name 的工具块。
    tool_names: BTreeSet<usize>,
    next_tool: usize,
    message_stopped: bool,
}

impl ParseState {
    /// 按 item_id 取得（或惰性分配）工具块索引。
    fn tool_index(&mut self, item_id: &str) -> usize {
        if let Some(index) = self.tool_blocks.get(item_id) {
            return *index;
        }
        let index = 2 + self.next_tool;
        self.next_tool += 1;
        self.tool_blocks.insert(item_id.to_owned(), index);
        index
    }
}

/// 把 Responses SSE 字节流解析为统一事件。
pub(super) fn parse_responses_sse<S, B, E>(
    input: S,
    cancel: CancellationToken,
    model: String,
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

        loop {
            let item = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                item = input.next() => item,
            };
            let Some(item) = item else { break };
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
                    if !state.message_stopped {
                        let mut closing = Vec::new();
                        close_blocks(&mut state, &mut closing);
                        for event in closing {
                            yield event;
                        }
                        state.message_stopped = true;
                        yield StreamEvent::MessageStop;
                    }
                    break;
                }

                let value: Value = serde_json::from_str(payload).map_err(|error| {
                    warn!(
                        model = %model,
                        error = %error,
                        payload = %clip_response(payload),
                        "failed to parse SSE payload"
                    );
                    Error::ParseResponse {
                        model: model.clone(),
                        payload: clip_response(payload),
                        source: error,
                    }
                })?;
                for event in handle_event(value, &mut state)? {
                    yield event;
                }
            }
        }

        if !state.message_stopped {
            let mut closing = Vec::new();
            close_blocks(&mut state, &mut closing);
            for event in closing {
                yield event;
            }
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

/// 把单个 Responses 事件转换为统一事件。
fn handle_event(value: Value, state: &mut ParseState) -> Result<Vec<StreamEvent>> {
    let mut out = Vec::new();
    let Some(event_type) = value.get("type").and_then(Value::as_str) else {
        return Ok(out);
    };

    match event_type {
        "response.output_text.delta" => {
            if let Some(delta) = value.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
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
                    delta: ContentDelta::Text {
                        text: delta.to_owned(),
                    },
                });
            }
        }
        // reasoning_text.delta 是第三方兼容扩展，非官方事件。
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            if let Some(delta) = value.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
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
                    delta: ContentDelta::Thinking {
                        thinking: delta.to_owned(),
                    },
                });
            }
        }
        "response.output_item.added" | "response.output_item.done" => {
            let Some(item) = value.get("item") else {
                return Ok(out);
            };
            let Some(kind) = item.get("type").and_then(Value::as_str) else {
                return Ok(out);
            };
            match kind {
                "reasoning" => {
                    ensure_start(
                        state,
                        &mut out,
                        1,
                        ContentBlock::Thinking {
                            thinking: String::new(),
                            signature: None,
                        },
                    );
                    if event_type == "response.output_item.done"
                        && let Some(encrypted) =
                            item.get("encrypted_content").and_then(Value::as_str)
                        && !encrypted.is_empty()
                    {
                        out.push(StreamEvent::ContentBlockDelta {
                            index: 1,
                            delta: ContentDelta::ThinkingSignature {
                                signature: encrypted.to_owned(),
                            },
                        });
                    }
                }
                "function_call" => {
                    let item_id = value
                        .get("item_id")
                        .and_then(Value::as_str)
                        .or_else(|| item.get("id").and_then(Value::as_str))
                        .or_else(|| item.get("call_id").and_then(Value::as_str))
                        .unwrap_or_default()
                        .to_owned();
                    let index = state.tool_index(&item_id);
                    ensure_start(
                        state,
                        &mut out,
                        index,
                        ContentBlock::ToolCall {
                            id: String::new(),
                            name: String::new(),
                            arguments: Value::Null,
                        },
                    );
                    // 按字段独立记账：added 只发一半时，done 仍能补齐另一半。
                    if !state.tool_ids.contains(&index)
                        && let Some(id) = item.get("call_id").and_then(Value::as_str)
                    {
                        out.push(StreamEvent::ContentBlockDelta {
                            index,
                            delta: ContentDelta::ToolCallId {
                                index: index - 2,
                                id: id.to_owned(),
                            },
                        });
                        state.tool_ids.insert(index);
                    }
                    if !state.tool_names.contains(&index)
                        && let Some(name) = item.get("name").and_then(Value::as_str)
                    {
                        out.push(StreamEvent::ContentBlockDelta {
                            index,
                            delta: ContentDelta::ToolCallName {
                                index: index - 2,
                                name: name.to_owned(),
                            },
                        });
                        state.tool_names.insert(index);
                    }
                    // done 的 arguments 仅作兜底：已拼接出内容时忽略。
                    if event_type == "response.output_item.done"
                        && state
                            .tool_arguments
                            .get(&index)
                            .is_none_or(|arguments| arguments.is_empty())
                        && let Some(arguments) = item.get("arguments").and_then(Value::as_str)
                        && !arguments.is_empty()
                    {
                        out.push(StreamEvent::ContentBlockDelta {
                            index,
                            delta: ContentDelta::ToolCallArguments {
                                index: index - 2,
                                arguments: arguments.to_owned(),
                            },
                        });
                        // 回写状态，避免重复的 done 事件再次拼接同一份参数。
                        state.tool_arguments.insert(index, arguments.to_owned());
                    }
                }
                _ => {}
            }
        }
        "response.function_call_arguments.delta" => {
            let item_id = value
                .get("item_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if let Some(delta) = value.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                let index = state.tool_index(&item_id);
                state
                    .tool_arguments
                    .entry(index)
                    .or_default()
                    .push_str(delta);
                out.push(StreamEvent::ContentBlockDelta {
                    index,
                    delta: ContentDelta::ToolCallArguments {
                        index: index - 2,
                        arguments: delta.to_owned(),
                    },
                });
            }
        }
        "response.completed" | "response.incomplete" | "response.failed" => {
            let response = value.get("response");
            let usage = response.map(parse_usage).unwrap_or_default();
            out.push(StreamEvent::Usage(usage));

            let stop_reason = match event_type {
                "response.incomplete" => {
                    let reason = response
                        .and_then(|value| value.get("incomplete_details"))
                        .and_then(|value| value.get("reason"))
                        .and_then(Value::as_str);
                    if reason == Some("max_output_tokens") {
                        StopReason::Length
                    } else {
                        StopReason::Stop
                    }
                }
                "response.failed" => {
                    warn!(response = %clip_response(&value.to_string()), "response failed");
                    StopReason::Error
                }
                _ if !state.tool_blocks.is_empty() => StopReason::ToolUse,
                _ => StopReason::Stop,
            };
            close_blocks(state, &mut out);
            out.push(StreamEvent::MessageDelta {
                usage: None,
                stop_reason: Some(stop_reason),
            });
            state.message_stopped = true;
            out.push(StreamEvent::MessageStop);
        }
        "error" => {
            let message = value
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| value.get("error").and_then(Value::as_str))
                .unwrap_or("unknown error");
            warn!(error = %clip_response(message), "provider stream error");
            return Err(Error::Stream(clip_response(message)));
        }
        _ => {}
    }
    Ok(out)
}

/// 从 response.usage 提取统一用量。
fn parse_usage(response: &Value) -> Usage {
    let usage = response.get("usage");
    let field = |name: &str| {
        usage
            .and_then(|value| value.get(name))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let detail = |group: &str, name: &str| {
        usage
            .and_then(|value| value.get(group))
            .and_then(|value| value.get(name))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    Usage {
        input_tokens: field("input_tokens"),
        output_tokens: field("output_tokens"),
        cache_read_tokens: detail("input_tokens_details", "cached_tokens"),
        cache_write_tokens: detail("input_tokens_details", "cache_write_tokens"),
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;

    use super::*;

    fn events_of(payloads: Vec<String>) -> Vec<StreamEvent> {
        let chunks: Vec<std::result::Result<Vec<u8>, std::io::Error>> = payloads
            .into_iter()
            .map(|payload| Ok(format!("data: {payload}\n\n").into_bytes()))
            .collect();
        futures::executor::block_on(
            parse_responses_sse(
                futures::stream::iter(chunks),
                CancellationToken::new(),
                "test/model".to_owned(),
            )
            .collect::<Vec<_>>(),
        )
        .into_iter()
        .map(|event| event.expect("parse ok"))
        .collect()
    }

    fn model() -> Model {
        Model::new("gpt-5", "openai-responses")
    }

    #[test]
    fn request_maps_messages_tools_and_controls() {
        let mut model = model();
        model.max_output_tokens = 1234;
        model.reasoning_effort = Some("high".into());
        let messages = vec![
            LlmMessage::system("be concise"),
            LlmMessage::user("hi"),
            LlmMessage {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolCall {
                    id: "call_1".into(),
                    name: "read".into(),
                    arguments: json!({"path": "a.rs"}),
                }],
                tool_call_id: None,
            },
            LlmMessage::tool_result("call_1", "content"),
        ];
        let tools = vec![ToolSpec {
            name: "read".into(),
            description: "read file".into(),
            parameters: json!({"type": "object"}),
        }];
        let body = build_responses_request(&model, &messages, &tools, &RequestOptions::default());

        assert_eq!(body["instructions"], json!("be concise"));
        assert_eq!(body["input"][0]["role"], json!("user"));
        assert_eq!(body["input"][0]["content"][0]["type"], json!("input_text"));
        assert_eq!(body["input"][1]["type"], json!("function_call"));
        assert_eq!(body["input"][1]["call_id"], json!("call_1"));
        assert_eq!(body["input"][2]["type"], json!("function_call_output"));
        assert_eq!(body["input"][2]["call_id"], json!("call_1"));
        assert_eq!(body["tools"][0]["name"], json!("read"));
        assert!(body["tools"][0].get("function").is_none());
        assert_eq!(body["max_output_tokens"], json!(1234));
        assert_eq!(body["store"], json!(false));
        assert_eq!(body["reasoning"]["effort"], json!("high"));
        assert_eq!(body["reasoning"]["summary"], json!("auto"));
    }

    #[test]
    fn image_input_uses_string_image_url() {
        let message = LlmMessage {
            role: Role::User,
            content: vec![
                ContentBlock::Text {
                    text: "look".into(),
                },
                ContentBlock::Image {
                    data: "AAA".into(),
                    mime_type: "image/png".into(),
                },
            ],
            tool_call_id: None,
        };
        let body = build_responses_request(&model(), &[message], &[], &RequestOptions::default());
        let image = &body["input"][0]["content"][1];
        assert_eq!(image["type"], json!("input_image"));
        assert!(image["image_url"].is_string());
        assert_eq!(image["image_url"], json!("data:image/png;base64,AAA"));
    }

    #[test]
    fn reasoning_item_replayed_only_when_signature_non_empty() {
        let mut model = model();
        model.reasoning = false;
        let messages = vec![LlmMessage {
            role: Role::Assistant,
            content: vec![ContentBlock::Thinking {
                thinking: "secret".into(),
                signature: Some("enc".into()),
            }],
            tool_call_id: None,
        }];
        let body = build_responses_request(&model, &messages, &[], &RequestOptions::default());
        assert_eq!(body["input"][0]["type"], json!("reasoning"));
        assert_eq!(body["input"][0]["encrypted_content"], json!("enc"));
        assert!(body.get("reasoning").is_none());

        let messages = vec![LlmMessage {
            role: Role::Assistant,
            content: vec![ContentBlock::Thinking {
                thinking: "secret".into(),
                signature: Some(String::new()),
            }],
            tool_call_id: None,
        }];
        let body = build_responses_request(&model, &messages, &[], &RequestOptions::default());
        assert!(body["input"].as_array().unwrap().is_empty());
    }

    #[test]
    fn tool_message_without_call_id_is_skipped() {
        let messages = vec![LlmMessage::tool_result("ignored", "x")];
        let mut messages = messages;
        messages[0].tool_call_id = None;
        let body = build_responses_request(&model(), &messages, &[], &RequestOptions::default());
        assert!(body["input"].as_array().unwrap().is_empty());
    }

    #[test]
    fn streams_text_usage_and_stops() {
        let events = events_of(vec![
            r#"{"type":"response.output_text.delta","delta":"Hi"}"#.into(),
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":3,"output_tokens":2,"input_tokens_details":{"cached_tokens":1,"cache_write_tokens":4}}}}"#.into(),
            "[DONE]".into(),
        ]);
        assert_eq!(
            events.first(),
            Some(&StreamEvent::MessageStart {
                role: Role::Assistant
            })
        );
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
        assert_eq!(
            events.iter().find_map(|event| match event {
                StreamEvent::Usage(usage) => Some(*usage),
                _ => None,
            }),
            Some(Usage {
                input_tokens: 3,
                output_tokens: 2,
                cache_read_tokens: 1,
                cache_write_tokens: 4,
            })
        );
        assert_eq!(events.last(), Some(&StreamEvent::MessageStop));
    }

    #[test]
    fn reasoning_signature_requires_non_empty() {
        let events = events_of(vec![
            r#"{"type":"response.reasoning_summary_text.delta","delta":"think"}"#.into(),
            r#"{"type":"response.output_item.done","item":{"type":"reasoning","encrypted_content":"enc"}}"#.into(),
            r#"{"type":"response.output_item.done","item":{"type":"reasoning","encrypted_content":""}}"#.into(),
            r#"{"type":"response.completed","response":{"usage":{}}}"#.into(),
        ]);
        let signatures: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ContentBlockDelta {
                    delta: ContentDelta::ThinkingSignature { signature },
                    ..
                } => Some(signature.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(signatures, vec!["enc"]);
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::ContentBlockDelta {
                delta: ContentDelta::Thinking { .. },
                ..
            }
        )));
    }

    fn tool_id_and_name(events: &[StreamEvent]) -> (Option<&str>, Option<&str>) {
        let id = events.iter().find_map(|event| match event {
            StreamEvent::ContentBlockDelta {
                delta: ContentDelta::ToolCallId { id, .. },
                ..
            } => Some(id.as_str()),
            _ => None,
        });
        let name = events.iter().find_map(|event| match event {
            StreamEvent::ContentBlockDelta {
                delta: ContentDelta::ToolCallName { name, .. },
                ..
            } => Some(name.as_str()),
            _ => None,
        });
        (id, name)
    }

    #[test]
    fn tool_id_and_name_backfilled_when_added_has_partial_fields() {
        let cases = [
            (
                r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1"}}"#,
                r#"{"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read"}}"#,
            ),
            (
                r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1"}}"#,
                r#"{"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","name":"read"}}"#,
            ),
            (
                r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","name":"read"}}"#,
                r#"{"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","call_id":"call_1"}}"#,
            ),
        ];
        for (added, done) in cases {
            let events = events_of(vec![
                added.into(),
                done.into(),
                r#"{"type":"response.completed","response":{"usage":{}}}"#.into(),
            ]);
            assert_eq!(tool_id_and_name(&events), (Some("call_1"), Some("read")));
        }
    }

    #[test]
    fn duplicate_done_does_not_duplicate_fallback_arguments() {
        let done = r#"{"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","arguments":"{\"a\":1}"}}"#;
        let events = events_of(vec![
            done.into(),
            done.into(),
            r#"{"type":"response.completed","response":{"usage":{}}}"#.into(),
        ]);
        let arguments: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ContentBlockDelta {
                    delta: ContentDelta::ToolCallArguments { arguments, .. },
                    ..
                } => Some(arguments.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(arguments, vec![r#"{"a":1}"#]);
    }

    #[test]
    fn tool_call_fragments_join_by_item_id() {
        let events = events_of(vec![
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"a\""}"#.into(),
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":":1}"}"#.into(),
            r#"{"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read","arguments":"ignored"}}"#.into(),
            r#"{"type":"response.completed","response":{"usage":{}}}"#.into(),
        ]);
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
        assert_eq!(arguments, r#"{"a":1}"#);
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::MessageDelta {
                stop_reason: Some(StopReason::ToolUse),
                ..
            }
        )));
    }

    #[test]
    fn incomplete_maps_to_length_and_failed_to_error() {
        let events = events_of(vec![
            r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{}}}"#.into(),
        ]);
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::MessageDelta {
                stop_reason: Some(StopReason::Length),
                ..
            }
        )));

        let events = events_of(vec![
            r#"{"type":"response.failed","response":{"status":"failed","usage":{}}}"#.into(),
        ]);
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::MessageDelta {
                stop_reason: Some(StopReason::Error),
                ..
            }
        )));
    }

    #[test]
    fn error_event_surfaces_as_stream_error() {
        let chunks: Vec<std::result::Result<Vec<u8>, std::io::Error>> = vec![Ok(
            b"data: {\"type\":\"error\",\"message\":\"boom\"}\n\n".to_vec(),
        )];
        let results: Vec<Result<StreamEvent>> = futures::executor::block_on(
            parse_responses_sse(
                futures::stream::iter(chunks),
                CancellationToken::new(),
                "test/model".to_owned(),
            )
            .collect::<Vec<_>>(),
        );
        assert!(
            results
                .iter()
                .any(|result| matches!(result, Err(Error::Stream(_))))
        );
    }

    #[tokio::test]
    async fn cancel_interrupts_pending_stream() {
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        // 永远不产生数据的流：模拟模型思考期 SSE 长时间无字节到达。
        let input = futures::stream::pending::<std::result::Result<Vec<u8>, std::io::Error>>();
        let task = tokio::spawn(async move {
            parse_responses_sse(input, task_cancel, "test/model".to_owned())
                .collect::<Vec<_>>()
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        cancel.cancel();
        // cancel 后流应立即结束；若仍阻塞在 input.next() 上则会超时。
        let results = tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("cancel must interrupt pending stream promptly")
            .expect("parse task panicked");
        assert!(
            results
                .iter()
                .any(|result| matches!(result, Ok(StreamEvent::MessageStart { .. })))
        );
    }
}
