//! OpenAI SSE 字节流解析：分块、线格式与统一事件转换。

use std::collections::BTreeSet;

use async_stream::try_stream;
use futures::{Stream, StreamExt};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::{ContentBlock, ContentDelta, Error, Result, Role, StopReason, StreamEvent, Usage};

use super::{MAX_LINE_BYTES, clip_response};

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
                    if line.trim_start().starts_with('{') {
                        warn!(
                            model = %model,
                            line = %clip_response(line.trim()),
                            "provider returned non-SSE JSON line"
                        );
                    }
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

                let chunk: ChatChunk = serde_json::from_str(payload).map_err(|error| {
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
                usage: None,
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

/// 兼容部分兼容端点把缺省字段显式发成 null 的情况。
fn null_or_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Deserialize)]
struct ChatChunk {
    #[serde(default, deserialize_with = "null_or_default")]
    choices: Vec<Choice>,
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    #[serde(default, deserialize_with = "null_or_default")]
    delta: Delta,
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Delta {
    content: Option<String>,
    reasoning_content: Option<String>,
    #[serde(default, deserialize_with = "null_or_default")]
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

#[cfg(test)]
mod tests {
    use super::*;

    fn events_of(payloads: Vec<String>) -> Vec<StreamEvent> {
        let chunks: Vec<std::result::Result<Vec<u8>, std::io::Error>> = payloads
            .into_iter()
            .map(|payload| Ok(format!("data: {payload}\n\n").into_bytes()))
            .collect();
        let stream = parse_sse(
            futures::stream::iter(chunks),
            CancellationToken::new(),
            "test/model".to_owned(),
        );
        futures::executor::block_on(stream.collect::<Vec<_>>())
            .into_iter()
            .map(|result| result.expect("parse ok"))
            .collect()
    }

    #[test]
    fn parse_error_reports_model_and_payload() {
        let chunks: Vec<std::result::Result<Vec<u8>, std::io::Error>> =
            vec![Ok(b"data: {\"choices\":\"oops\"}\n\n".to_vec())];
        let stream = parse_sse(
            futures::stream::iter(chunks),
            CancellationToken::new(),
            "xunfei/spark-x2.6".to_owned(),
        );
        let results = futures::executor::block_on(stream.collect::<Vec<_>>());
        let error = results
            .into_iter()
            .find_map(|result| result.err())
            .expect("parse error expected");
        let message = error.to_string();
        assert!(message.contains("xunfei/spark-x2.6"), "{message}");
        assert!(message.contains("choices"), "{message}");
        assert!(matches!(error, Error::ParseResponse { .. }));
    }

    #[test]
    fn accepts_null_sequence_fields() {
        let payload = r#"{"choices":[{"delta":{"content":"Hi","reasoning_content":null,"role":null,"tool_calls":null},"finish_reason":null,"index":0,"logprobs":null}],"model":"spark-x2.6","object":"chat.completion.chunk"}"#;
        let events = events_of(vec![payload.into(), "[DONE]".into()]);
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
    }

    #[test]
    fn streams_text_and_usage() {
        let events = events_of(vec![
            r#"{"choices":[{"delta":{"content":"Hello"}}]}"#.into(),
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
            parse_sse(
                futures::stream::iter(chunks),
                CancellationToken::new(),
                "test/model".to_owned(),
            )
            .collect::<Vec<_>>(),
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
            parse_sse(
                futures::stream::iter(chunks),
                CancellationToken::new(),
                "test/model".to_owned(),
            )
            .collect::<Vec<_>>(),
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

    #[tokio::test]
    async fn cancel_interrupts_pending_stream() {
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        // 永远不产生数据的流：模拟模型思考期 SSE 长时间无字节到达。
        let input = futures::stream::pending::<std::result::Result<Vec<u8>, std::io::Error>>();
        let task = tokio::spawn(async move {
            parse_sse(input, task_cancel, "test/model".to_owned())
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
