//! Anthropic Messages SSE 字节流解析：分块、线格式与统一事件转换。

use std::collections::BTreeSet;

use async_stream::try_stream;
use futures::{Stream, StreamExt};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::{ContentBlock, ContentDelta, Error, Result, Role, StopReason, StreamEvent, Usage};

use crate::openai::{MAX_LINE_BYTES, clip_response};

#[derive(Default)]
struct ParseState {
    /// 已经发出 ContentBlockStart 的块索引。
    started: BTreeSet<usize>,
    /// tool_use 块索引：stop 时需补发空参数。
    tool_blocks: BTreeSet<usize>,
    /// 收到过 input_json_delta 的块索引。
    argument_blocks: BTreeSet<usize>,
    /// message_start 记录的输入侧 usage，等 message_delta 合并输出后一起发出。
    pending_usage: Option<Usage>,
    message_stopped: bool,
}

/// 把任意字节流按 Anthropic Messages SSE 协议解析为统一事件。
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
                    // Anthropic 有 event: 行，但以 data 行 JSON 的 type 字段为准。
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

                let event: Value = serde_json::from_str(payload).map_err(|error| {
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
                let events = handle_event(&event, &mut state)?;
                for event in events {
                    yield event;
                }
                if state.message_stopped {
                    break;
                }
            }
        }

        // 流提前结束（未收到 message_stop）时补齐块与结束事件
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

/// 处理单个 Anthropic SSE 事件，产出统一事件序列；error 事件直接终止解析。
fn handle_event(event: &Value, state: &mut ParseState) -> Result<Vec<StreamEvent>> {
    let mut out = Vec::new();
    let Some(event_type) = event.get("type").and_then(Value::as_str) else {
        return Ok(out);
    };
    match event_type {
        "message_start" => {
            let usage = event
                .pointer("/message/usage")
                .map(parse_input_usage)
                .unwrap_or_default();
            // output 尚未产出：先暂存，等 message_delta 合并后一起发。
            state.pending_usage = Some(usage);
        }
        "content_block_start" => {
            let index = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            let block_value = event.get("content_block");
            let block_type = block_value
                .and_then(|block| block.get("type"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            match block_type {
                "tool_use" => {
                    let id = block_value
                        .and_then(|block| block.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let name = block_value
                        .and_then(|block| block.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    state.tool_blocks.insert(index);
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
                    // tc-core 不从 start 块取 id/name，必须用 delta 注入。
                    out.push(StreamEvent::ContentBlockDelta {
                        index,
                        delta: ContentDelta::ToolCallId { index, id },
                    });
                    out.push(StreamEvent::ContentBlockDelta {
                        index,
                        delta: ContentDelta::ToolCallName { index, name },
                    });
                }
                "thinking" => {
                    ensure_start(
                        state,
                        &mut out,
                        index,
                        ContentBlock::Thinking {
                            thinking: String::new(),
                            signature: None,
                        },
                    );
                }
                // text 与未知类型一律按文本块处理。
                _ => {
                    ensure_start(
                        state,
                        &mut out,
                        index,
                        ContentBlock::Text {
                            text: String::new(),
                        },
                    );
                }
            }
        }
        "content_block_delta" => {
            let index = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            let delta = event.get("delta");
            let delta_type = delta
                .and_then(|delta| delta.get("type"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            match delta_type {
                "text_delta" => {
                    if let Some(text) = delta
                        .and_then(|delta| delta.get("text"))
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                    {
                        ensure_start(
                            state,
                            &mut out,
                            index,
                            ContentBlock::Text {
                                text: String::new(),
                            },
                        );
                        out.push(StreamEvent::ContentBlockDelta {
                            index,
                            delta: ContentDelta::Text {
                                text: text.to_owned(),
                            },
                        });
                    }
                }
                "thinking_delta" => {
                    if let Some(thinking) = delta
                        .and_then(|delta| delta.get("thinking"))
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                    {
                        ensure_start(
                            state,
                            &mut out,
                            index,
                            ContentBlock::Thinking {
                                thinking: String::new(),
                                signature: None,
                            },
                        );
                        out.push(StreamEvent::ContentBlockDelta {
                            index,
                            delta: ContentDelta::Thinking {
                                thinking: thinking.to_owned(),
                            },
                        });
                    }
                }
                "signature_delta" => {
                    if let Some(signature) = delta
                        .and_then(|delta| delta.get("signature"))
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                    {
                        // 仅元数据：写入签名，不产生 UI 事件。
                        out.push(StreamEvent::ContentBlockDelta {
                            index,
                            delta: ContentDelta::ThinkingSignature {
                                signature: signature.to_owned(),
                            },
                        });
                    }
                }
                "input_json_delta" => {
                    if let Some(partial) = delta
                        .and_then(|delta| delta.get("partial_json"))
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                    {
                        state.argument_blocks.insert(index);
                        // 片段必须原样拼接，不在 SSE 侧逐片解析。
                        out.push(StreamEvent::ContentBlockDelta {
                            index,
                            delta: ContentDelta::ToolCallArguments {
                                index,
                                arguments: partial.to_owned(),
                            },
                        });
                    }
                }
                _ => {}
            }
        }
        "content_block_stop" => {
            let index = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            // 先补发空参数再发 stop：tc-core 处理 stop 后即移除块，之后的 delta 是 no-op。
            if state.tool_blocks.contains(&index) && !state.argument_blocks.contains(&index) {
                out.push(StreamEvent::ContentBlockDelta {
                    index,
                    delta: ContentDelta::ToolCallArguments {
                        index,
                        arguments: "{}".to_owned(),
                    },
                });
            }
            ensure_stopped(&mut out, state, index);
        }
        "message_delta" => {
            let stop_reason = event
                .pointer("/delta/stop_reason")
                .and_then(Value::as_str)
                .map(map_stop_reason);
            let mut usage = state.pending_usage.unwrap_or_default();
            if let Some(delta_usage) = event.get("usage") {
                // 逐字段取 max：兼容计数全在 message_delta 的网关。
                merge_usage(&mut usage, delta_usage);
            }
            out.push(StreamEvent::MessageDelta {
                usage: Some(usage),
                stop_reason,
            });
            out.push(StreamEvent::Usage(usage));
        }
        "message_stop" => {
            let mut closing = Vec::new();
            close_blocks(state, &mut closing);
            out.extend(closing);
            state.message_stopped = true;
            out.push(StreamEvent::MessageStop);
        }
        "error" => {
            let message = event
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("unknown provider error");
            warn!(message = %message, "provider sent error event");
            // 流内失败直接传播错误，与 OpenAI 侧一致；不补发收尾事件。
            return Err(Error::Stream(clip_response(message)));
        }
        // ping 与未知事件忽略。
        _ => {}
    }
    Ok(out)
}

/// 发出块结束事件并从 started 集合移除，保证幂等。
fn ensure_stopped(out: &mut Vec<StreamEvent>, state: &mut ParseState, index: usize) {
    if state.started.remove(&index) {
        out.push(StreamEvent::ContentBlockStop { index });
    }
}

/// 把 Anthropic 停止原因映射为统一 StopReason。
fn map_stop_reason(reason: &str) -> StopReason {
    match reason {
        "max_tokens" => StopReason::Length,
        "tool_use" => StopReason::ToolUse,
        "refusal" => StopReason::Error,
        // end_turn / stop_sequence / pause_turn 与未知值统一按正常结束。
        _ => StopReason::Stop,
    }
}

/// 解析 message_start 的输入侧 usage，input 需并入缓存读取数。
fn parse_input_usage(value: &Value) -> Usage {
    Usage {
        input_tokens: value
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + value
                .get("cache_read_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        output_tokens: value
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_read_tokens: value
            .get("cache_read_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_write_tokens: value
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    }
}

/// 把 message_delta 的 usage 逐字段并入累计值：取较大者。
/// 兼容两种网关：完整计数在 message_start，或只在 message_delta。
fn merge_usage(usage: &mut Usage, delta: &Value) {
    let input = delta
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        + delta
            .get("cache_read_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
    let output = delta
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    usage.input_tokens = usage.input_tokens.max(input);
    usage.output_tokens = usage.output_tokens.max(output);
    usage.cache_read_tokens = usage.cache_read_tokens.max(
        delta
            .get("cache_read_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    );
    usage.cache_write_tokens = usage.cache_write_tokens.max(
        delta
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    /// 用合成字节块驱动 parse_sse，返回全部成功事件。
    fn events_of(chunks: Vec<String>) -> Vec<StreamEvent> {
        let items: Vec<std::result::Result<Vec<u8>, std::io::Error>> = chunks
            .into_iter()
            .map(|chunk| Ok(chunk.into_bytes()))
            .collect();
        futures::executor::block_on(
            parse_sse(
                futures::stream::iter(items),
                CancellationToken::new(),
                "test/model".to_owned(),
            )
            .collect::<Vec<_>>(),
        )
        .into_iter()
        .map(|result| result.expect("parse ok"))
        .collect()
    }

    /// 包一层 event: 行 + data: 行的标准 Anthropic 事件。
    fn sse(event: &str, data: &str) -> String {
        format!("event: {event}\ndata: {data}\n\n")
    }

    fn text_of(events: &[StreamEvent]) -> String {
        events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ContentBlockDelta {
                    delta: ContentDelta::Text { text },
                    ..
                } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn emits_message_start_first() {
        let events = events_of(vec![sse("message_stop", "{\"type\":\"message_stop\"}")]);
        assert_eq!(
            events.first(),
            Some(&StreamEvent::MessageStart {
                role: Role::Assistant
            })
        );
        assert_eq!(events.last(), Some(&StreamEvent::MessageStop));
    }

    #[test]
    fn streams_text_thinking_and_signature() {
        let events = events_of(vec![
            sse(
                "content_block_start",
                "{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\"}}",
            ),
            sse(
                "content_block_delta",
                "{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"let me\"}}",
            ),
            sse(
                "content_block_delta",
                "{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig==\"}}",
            ),
            sse(
                "content_block_stop",
                "{\"type\":\"content_block_stop\",\"index\":0}",
            ),
            sse(
                "content_block_start",
                "{\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}",
            ),
            sse(
                "content_block_delta",
                "{\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}",
            ),
            sse(
                "content_block_stop",
                "{\"type\":\"content_block_stop\",\"index\":1}",
            ),
            sse("message_stop", "{\"type\":\"message_stop\"}"),
        ]);
        let thinking: String = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ContentBlockDelta {
                    delta: ContentDelta::Thinking { thinking },
                    ..
                } => Some(thinking.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(thinking, "let me");
        assert_eq!(text_of(&events), "hello");
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::ContentBlockDelta {
                delta: ContentDelta::ThinkingSignature { signature },
                ..
            } if signature == "sig=="
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::ContentBlockStart {
                index: 0,
                block: ContentBlock::Thinking { .. }
            }
        )));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::ContentBlockStop { index: 1 }))
        );
    }

    #[test]
    fn streams_tool_use_with_id_name_and_fragmented_arguments() {
        let events = events_of(vec![
            sse(
                "content_block_start",
                "{\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"read\",\"input\":{}}}",
            ),
            sse(
                "content_block_delta",
                "{\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\"\"}}",
            ),
            sse(
                "content_block_delta",
                "{\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\":\\\"a.rs\\\"}\"}}",
            ),
            sse(
                "content_block_stop",
                "{\"type\":\"content_block_stop\",\"index\":2}",
            ),
            sse("message_stop", "{\"type\":\"message_stop\"}"),
        ]);
        // id/name 由 delta 注入（tc-core 不从 start 块读取）。
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::ContentBlockDelta {
                index: 2,
                delta: ContentDelta::ToolCallId { id, .. }
            } if id == "tu_1"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::ContentBlockDelta {
                index: 2,
                delta: ContentDelta::ToolCallName { name, .. }
            } if name == "read"
        )));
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
        assert_eq!(arguments, r#"{"path":"a.rs"}"#);
    }

    #[test]
    fn parallel_tool_blocks_keep_native_indexes_and_stop_fills_empty_arguments() {
        let events = events_of(vec![
            sse(
                "content_block_start",
                "{\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_a\",\"name\":\"read\",\"input\":{}}}",
            ),
            sse(
                "content_block_start",
                "{\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_b\",\"name\":\"list\",\"input\":{}}}",
            ),
            // 第一个工具有参数片段，第二个完全没有。
            sse(
                "content_block_delta",
                "{\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}",
            ),
            sse(
                "content_block_stop",
                "{\"type\":\"content_block_stop\",\"index\":1}",
            ),
            sse(
                "content_block_stop",
                "{\"type\":\"content_block_stop\",\"index\":2}",
            ),
            sse("message_stop", "{\"type\":\"message_stop\"}"),
        ]);
        // 块索引按原生 index 分桶，无额外序号映射。
        let arguments: Vec<(usize, &str)> = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ContentBlockDelta {
                    index,
                    delta: ContentDelta::ToolCallArguments { arguments, .. },
                } => Some((*index, arguments.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(arguments, vec![(1, "{}"), (2, "{}")]);
        // 补发的空参数必须先于对应块 stop。
        let fill_pos = events.iter().position(|event| {
            matches!(
                event,
                StreamEvent::ContentBlockDelta {
                    index: 2,
                    delta: ContentDelta::ToolCallArguments { .. }
                }
            )
        });
        let stop_pos = events
            .iter()
            .position(|event| matches!(event, StreamEvent::ContentBlockStop { index: 2 }));
        assert!(fill_pos < stop_pos, "fill must precede stop: {events:?}");
    }

    /// 讯飞等网关的 message_start.usage 只有 output_tokens，input 计数
    /// 全部在 message_delta.usage；逐字段 max 合并后应完整还原。
    #[test]
    fn usage_from_delta_only_gateway_shape() {
        let events = events_of(vec![
            sse(
                "message_start",
                "{\"type\":\"message_start\",\"message\":{\"usage\":{\"output_tokens\":0}}}",
            ),
            sse(
                "message_delta",
                "{\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":21,\"output_tokens\":158,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}",
            ),
            sse("message_stop", "{\"type\":\"message_stop\"}"),
        ]);
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Usage(usage)
                if usage.input_tokens == 21
                    && usage.output_tokens == 158
                    && usage.cache_read_tokens == 0
                    && usage.cache_write_tokens == 0
        )));
    }

    #[test]
    fn merges_usage_from_message_start_and_delta_with_cache_semantics() {
        let events = events_of(vec![
            sse(
                "message_start",
                "{\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":5,\"cache_creation_input_tokens\":2}}}",
            ),
            sse(
                "message_delta",
                "{\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}",
            ),
            sse("message_stop", "{\"type\":\"message_stop\"}"),
        ]);
        // input_tokens 已并入 cache_read；cache_write 独立。
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::MessageDelta {
                usage: Some(usage),
                stop_reason: Some(StopReason::Stop)
            } if usage.input_tokens == 15
                && usage.output_tokens == 3
                && usage.cache_read_tokens == 5
                && usage.cache_write_tokens == 2
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::Usage(usage)
                if usage.input_tokens == 15
                    && usage.output_tokens == 3
                    && usage.cache_read_tokens == 5
                    && usage.cache_write_tokens == 2
        )));
    }

    #[test]
    fn maps_stop_reasons() {
        let case = |reason: &str| {
            let payload = format!(
                "{{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"{reason}\"}},\"usage\":{{\"output_tokens\":1}}}}"
            );
            let events = events_of(vec![
                sse("message_delta", &payload),
                sse("message_stop", "{\"type\":\"message_stop\"}"),
            ]);
            events.iter().find_map(|event| match event {
                StreamEvent::MessageDelta { stop_reason, .. } => *stop_reason,
                _ => None,
            })
        };
        assert_eq!(case("end_turn"), Some(StopReason::Stop));
        assert_eq!(case("stop_sequence"), Some(StopReason::Stop));
        assert_eq!(case("pause_turn"), Some(StopReason::Stop));
        assert_eq!(case("max_tokens"), Some(StopReason::Length));
        assert_eq!(case("tool_use"), Some(StopReason::ToolUse));
        assert_eq!(case("refusal"), Some(StopReason::Error));
        assert_eq!(case("something_new"), Some(StopReason::Stop));
    }

    #[test]
    fn refusal_is_stream_stop_not_api_error() {
        let events = events_of(vec![sse(
            "message_delta",
            "{\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\"},\"usage\":{\"output_tokens\":1}}",
        )]);
        assert!(events.iter().any(|event| matches!(
            event,
            StreamEvent::MessageDelta {
                stop_reason: Some(StopReason::Error),
                ..
            }
        )));
    }

    #[test]
    fn error_event_yields_stream_error() {
        let chunks: Vec<std::result::Result<Vec<u8>, std::io::Error>> = vec![Ok(sse(
            "error",
            "{\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"overloaded\"}}",
        )
        .into_bytes())];
        let results = futures::executor::block_on(
            parse_sse(
                futures::stream::iter(chunks),
                CancellationToken::new(),
                "test/model".to_owned(),
            )
            .collect::<Vec<_>>(),
        );
        assert!(results.iter().any(|result| matches!(
            result,
            Err(Error::Stream(message)) if message.contains("overloaded")
        )));
    }

    #[test]
    fn ignores_ping_and_unknown_events() {
        let events = events_of(vec![
            "event: ping\ndata: {\"type\":\"ping\"}\n\n".to_owned(),
            sse("future_thing", "{\"type\":\"future_thing\",\"payload\":{}}"),
            sse(
                "content_block_start",
                "{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}",
            ),
            sse(
                "content_block_delta",
                "{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}",
            ),
            sse(
                "content_block_stop",
                "{\"type\":\"content_block_stop\",\"index\":0}",
            ),
            sse("message_stop", "{\"type\":\"message_stop\"}"),
        ]);
        assert_eq!(text_of(&events), "ok");
    }

    #[test]
    fn handles_chunks_split_mid_json() {
        let whole = format!(
            "{}{}{}",
            sse(
                "content_block_delta",
                "{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}",
            ),
            sse(
                "content_block_stop",
                "{\"type\":\"content_block_stop\",\"index\":0}",
            ),
            sse("message_stop", "{\"type\":\"message_stop\"}"),
        );
        let bytes = whole.into_bytes();
        let split = 40;
        let events = events_of(vec![
            String::from_utf8(bytes[..split].to_vec()).unwrap(),
            String::from_utf8(bytes[split..].to_vec()).unwrap(),
        ]);
        assert_eq!(text_of(&events), "Hi");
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
    fn closes_blocks_when_stream_ends_without_message_stop() {
        let events = events_of(vec![
            sse(
                "content_block_start",
                "{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}",
            ),
            sse(
                "content_block_delta",
                "{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}",
            ),
        ]);
        assert_eq!(text_of(&events), "partial");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::ContentBlockStop { index: 0 }))
        );
        assert_eq!(events.last(), Some(&StreamEvent::MessageStop));
    }

    #[test]
    fn message_stop_is_idempotent_and_stops_reading() {
        let events = events_of(vec![
            sse("message_stop", "{\"type\":\"message_stop\"}"),
            sse(
                "content_block_delta",
                "{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"late\"}}",
            ),
        ]);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, StreamEvent::MessageStop))
                .count(),
            1
        );
        assert_eq!(text_of(&events), "");
    }

    #[test]
    fn parse_error_reports_model_and_payload() {
        let chunks: Vec<std::result::Result<Vec<u8>, std::io::Error>> =
            vec![Ok(b"data: {broken json\n\n".to_vec())];
        let results = futures::executor::block_on(
            parse_sse(
                futures::stream::iter(chunks),
                CancellationToken::new(),
                "anthropic/claude".to_owned(),
            )
            .collect::<Vec<_>>(),
        );
        let error = results
            .into_iter()
            .find_map(|result| result.err())
            .expect("parse error expected");
        assert!(
            matches!(error, Error::ParseResponse { ref model, .. } if model == "anthropic/claude")
        );
    }

    #[test]
    fn cancel_during_read_stops_stream() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        // 含内容块事件的数据：若未被取消，会产生 ContentBlockStart。
        let chunks: Vec<std::result::Result<Vec<u8>, std::io::Error>> = vec![Ok(sse(
            "content_block_start",
            "{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}",
        )
        .into_bytes())];
        let results = futures::executor::block_on(
            parse_sse(
                futures::stream::iter(chunks),
                cancel,
                "test/model".to_owned(),
            )
            .collect::<Vec<_>>(),
        );
        // 首事件 MessageStart 不受取消影响；之后取消立即终止并正常收尾，
        // 不再消费输入数据（不产生 ContentBlockStart）。
        assert!(
            results
                .iter()
                .any(|result| matches!(result, Ok(StreamEvent::MessageStart { .. })))
        );
        assert!(
            results
                .iter()
                .any(|result| matches!(result, Ok(StreamEvent::MessageStop)))
        );
        assert!(
            !results
                .iter()
                .any(|result| matches!(result, Ok(StreamEvent::ContentBlockStart { .. })))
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
