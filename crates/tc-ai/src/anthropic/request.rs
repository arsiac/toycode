//! Anthropic Messages 请求体构造。

use std::mem;

use serde_json::{Value, json};
use tracing::{debug, warn};

use crate::{ContentBlock, LlmMessage, Model, RequestOptions, Role, ToolSpec};

use super::cache::cache_control;

/// 收集单条消息里的全部文本块。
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

/// 供 mod.rs 组装请求参数与 SSE 侧共用的每请求字段。
pub(super) struct RequestInputs<'a> {
    /// 请求的模型。
    pub(super) model: &'a Model,
    /// 全部对话消息。
    pub(super) messages: &'a [LlmMessage],
    /// 可用工具定义。
    pub(super) tools: &'a [ToolSpec],
    /// 可选参数。
    pub(super) options: &'a RequestOptions,
}

/// thinking 预算随 reasoning_effort 的比例。
fn budget_ratio(effort: Option<&str>) -> f64 {
    match effort {
        Some("low") => 0.1,
        Some("high") => 0.5,
        // medium 与未配置统一取 0.25；未知值按 medium 处理。
        _ => 0.25,
    }
}

/// 构造 `/messages` 请求体。流式、系统提示聚合、工具结果折叠为 tool_result。
pub(super) fn build_request(inputs: &RequestInputs<'_>) -> Value {
    let RequestInputs {
        model,
        messages,
        tools,
        options,
    } = *inputs;
    let max_tokens = options.max_tokens.unwrap_or(model.max_output_tokens);

    let mut system_parts: Vec<&str> = Vec::new();
    let mut messages_json: Vec<Value> = Vec::new();
    // 累积当前 user 消息：Tool 结果与 User 内容折叠进同一条 user。
    let mut pending_user: Vec<Value> = Vec::new();
    let flush_user = |pending: &mut Vec<Value>, out: &mut Vec<Value>| {
        if !pending.is_empty() {
            out.push(json!({ "role": "user", "content": mem::take(pending) }));
        }
    };

    for message in messages {
        match message.role {
            Role::System => system_parts.extend(texts(message)),
            Role::User => {
                for block in &message.content {
                    match block {
                        ContentBlock::Text { text } => {
                            pending_user.push(json!({ "type": "text", "text": text }));
                        }
                        ContentBlock::Image { data, mime_type } => {
                            pending_user.push(json!({
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": mime_type,
                                    "data": data,
                                },
                            }));
                        }
                        _ => {}
                    }
                }
            }
            Role::Tool => match &message.tool_call_id {
                Some(id) => pending_user.push(json!({
                    "type": "tool_result",
                    "tool_use_id": id,
                    // 统一消息模型无失败标志，一律按成功结果发送，与 OpenAI 侧一致。
                    "content": texts(message).join("\n"),
                })),
                None => {
                    debug!(model = %model.id, "tool message without call_id skipped");
                }
            },
            Role::Assistant => {
                flush_user(&mut pending_user, &mut messages_json);
                let mut blocks: Vec<Value> = Vec::new();
                for block in &message.content {
                    match block {
                        ContentBlock::Text { text } => {
                            blocks.push(json!({ "type": "text", "text": text }));
                        }
                        ContentBlock::Thinking {
                            thinking,
                            signature,
                        } => {
                            // Anthropic 要求带 thinking 块的轮次必须回传逐字一致的签名。
                            if let Some(signature) =
                                signature.as_deref().filter(|value| !value.is_empty())
                            {
                                blocks.push(json!({
                                    "type": "thinking",
                                    "thinking": thinking,
                                    "signature": signature,
                                }));
                            } else if !thinking.is_empty() {
                                debug!(
                                    model = %model.id,
                                    "thinking block without signature downgraded to text"
                                );
                                blocks.push(json!({ "type": "text", "text": thinking }));
                            }
                        }
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            blocks.push(json!({
                                "type": "tool_use",
                                "id": id,
                                "name": name,
                                "input": tool_input(arguments, model.id.as_str()),
                            }));
                        }
                        ContentBlock::Image { .. } => {}
                    }
                }
                // Anthropic 不接受空 content 的 assistant 消息。
                if !blocks.is_empty() {
                    messages_json.push(json!({ "role": "assistant", "content": blocks }));
                }
            }
        }
    }
    flush_user(&mut pending_user, &mut messages_json);

    let retention = options.cache_retention;
    let supports_long = model.cache.supports_long_cache_retention;
    let cache = cache_control(retention, supports_long);
    if let Some(cache) = &cache {
        mark_last_user_block(&mut messages_json, cache);
    }

    let mut body = json!({
        "model": model.id,
        "stream": true,
        "max_tokens": max_tokens,
    });
    if !system_parts.is_empty() {
        if let Some(cache) = &cache {
            // system 以数组形式发送才能挂 cache_control。
            body["system"] = json!([{
                "type": "text",
                "text": system_parts.join("\n"),
                "cache_control": cache,
            }]);
        } else {
            body["system"] = json!(system_parts.join("\n"));
        }
    }
    body["messages"] = json!(messages_json);
    if !tools.is_empty() {
        let mut tool_array: Vec<Value> = tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.parameters,
                })
            })
            .collect();
        // 断点落在最后一项工具上；顺序由 ToolRegistry 的 BTreeMap 保证稳定。
        if let Some(cache) = &cache
            && let Some(last) = tool_array.last_mut()
        {
            last["cache_control"] = cache.clone();
        }
        body["tools"] = json!(tool_array);
    }

    let thinking_enabled = model.reasoning && max_tokens > 1024;
    if thinking_enabled {
        // budget_tokens 必须 < max_tokens 且 >= 1024；越界时直接关闭思考。
        let budget = ((max_tokens as f64 * budget_ratio(model.reasoning_effort.as_deref())) as u32)
            .max(1024)
            .min(max_tokens.saturating_sub(1));
        body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
        // Anthropic 要求 thinking enabled 时 temperature 为 1 或省略，否则 400。
        if let Some(temperature) = options.temperature {
            debug!(
                model = %model.id,
                temperature,
                "temperature ignored while thinking is enabled"
            );
        }
    } else {
        if model.reasoning && max_tokens <= 1024 {
            debug!(
                model = %model.id,
                max_tokens,
                "thinking disabled: max_tokens too small for a valid budget"
            );
        }
        if let Some(temperature) = options.temperature {
            body["temperature"] = json!(temperature);
        }
    }
    body
}

/// 仅当消息列表最后一条是 user 时，给其最后一个可缓存块打断点。
/// 对齐 pi 的 params[len-1] 检查：最后一条是 assistant（如仅 tool_use）时整条不打。
fn mark_last_user_block(messages_json: &mut [Value], cache: &Value) {
    let Some(last) = messages_json.last_mut() else {
        return;
    };
    if last.get("role").and_then(Value::as_str) != Some("user") {
        return;
    }
    let Some(content) = last.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    let Some(block) = content.last_mut() else {
        return;
    };
    // Anthropic 只对 text/image/tool_result 块写缓存。
    if block
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| matches!(kind, "text" | "image" | "tool_result"))
    {
        block["cache_control"] = cache.clone();
    }
}

/// 把工具调用参数规范化为 JSON 对象；无法解析时回退空对象。
fn tool_input(arguments: &Value, model: &str) -> Value {
    match arguments {
        Value::Object(map) => Value::Object(map.clone()),
        Value::String(raw) => match serde_json::from_str::<Value>(raw) {
            Ok(value @ Value::Object(_)) => value,
            Ok(_) => {
                warn!(
                    model = %model,
                    "tool call arguments is not a JSON object; using empty object"
                );
                Value::Object(serde_json::Map::new())
            }
            Err(_) => {
                warn!(
                    model = %model,
                    "tool call arguments is not valid JSON; using empty object"
                );
                Value::Object(serde_json::Map::new())
            }
        },
        _ => Value::Object(serde_json::Map::new()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::CacheRetention;

    fn default_options() -> RequestOptions {
        RequestOptions::default()
    }

    fn body_of(model: &Model, messages: &[LlmMessage]) -> Value {
        build_request(&RequestInputs {
            model,
            messages,
            tools: &[],
            options: &default_options(),
        })
    }

    #[test]
    fn aggregates_system_and_maps_user_content() {
        let model = Model::with_options("m", "anthropic", 128000, false, None);
        let messages = vec![
            LlmMessage::system("be nice"),
            LlmMessage::system("stay terse"),
            LlmMessage::user("hello"),
        ];
        let body = body_of(&model, &messages);
        assert_eq!(body["system"], json!("be nice\nstay terse"));
        assert_eq!(
            body["messages"],
            json!([{"role": "user", "content": [{"type": "text", "text": "hello"}]}])
        );
        assert_eq!(body["max_tokens"], json!(16384));
        assert_eq!(body["stream"], json!(true));
        assert!(body.get("thinking").is_none());
        assert!(body.get("temperature").is_none());
    }

    #[test]
    fn maps_images_and_folds_tool_results_into_user_message() {
        let model = Model::with_options("m", "anthropic", 128000, false, None);
        let messages = vec![
            LlmMessage {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolCall {
                    id: "tu_1".into(),
                    name: "read".into(),
                    arguments: json!({"path": "a.rs"}),
                }],
                tool_call_id: None,
            },
            LlmMessage::tool_result("tu_1", "file body"),
            LlmMessage::tool_result("tu_2", "second result"),
            LlmMessage {
                role: Role::User,
                content: vec![
                    ContentBlock::Text {
                        text: "and this".into(),
                    },
                    ContentBlock::Image {
                        data: "aGVsbG8=".into(),
                        mime_type: "image/png".into(),
                    },
                ],
                tool_call_id: None,
            },
        ];
        let body = body_of(&model, &messages);
        let messages_json = body["messages"].as_array().unwrap();
        assert_eq!(
            messages_json.len(),
            2,
            "tool results merge into one user message: {body}"
        );
        assert_eq!(messages_json[1]["role"], json!("user"));
        let content = messages_json[1]["content"].as_array().unwrap();
        assert_eq!(
            content[0],
            json!({"type": "tool_result", "tool_use_id": "tu_1", "content": "file body"})
        );
        assert_eq!(
            content[1],
            json!({"type": "tool_result", "tool_use_id": "tu_2", "content": "second result"})
        );
        assert_eq!(content[2], json!({"type": "text", "text": "and this"}));
        assert_eq!(
            content[3],
            json!({
                "type": "image",
                "source": {"type": "base64", "media_type": "image/png", "data": "aGVsbG8="}
            })
        );
    }

    #[test]
    fn replays_thinking_signature_and_downgrades_unsigned_blocks() {
        let model = Model::with_options("m", "anthropic", 128000, false, None);
        let messages = vec![LlmMessage {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: "hmm".into(),
                    signature: Some("sig==".into()),
                },
                ContentBlock::Thinking {
                    thinking: "unsigned".into(),
                    signature: None,
                },
                ContentBlock::Text {
                    text: "answer".into(),
                },
            ],
            tool_call_id: None,
        }];
        let body = body_of(&model, &messages);
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(
            content[0],
            json!({"type": "thinking", "thinking": "hmm", "signature": "sig=="})
        );
        assert_eq!(content[1], json!({"type": "text", "text": "unsigned"}));
        assert_eq!(content[2], json!({"type": "text", "text": "answer"}));
    }

    #[test]
    fn tool_use_input_parses_string_json_and_falls_back_to_empty_object() {
        let model = Model::with_options("m", "anthropic", 128000, false, None);
        let make = |arguments: Value| LlmMessage {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall {
                id: "t".into(),
                name: "read".into(),
                arguments,
            }],
            tool_call_id: None,
        };
        let body = body_of(
            &model,
            &[make(json!({"path": "a"})), make(json!(r#"{"x":1}"#))],
        );
        // 相邻 assistant 不合并：每条各自成消息。
        let messages_json = body["messages"].as_array().unwrap();
        assert_eq!(messages_json.len(), 2);
        assert_eq!(
            messages_json[0]["content"][0]["input"],
            json!({"path": "a"})
        );
        assert_eq!(messages_json[1]["content"][0]["input"], json!({"x": 1}));

        let body = body_of(&model, &[make(json!("not json")), make(json!([1, 2]))]);
        let messages_json = body["messages"].as_array().unwrap();
        assert_eq!(messages_json[0]["content"][0]["input"], json!({}));
        assert_eq!(messages_json[1]["content"][0]["input"], json!({}));
    }

    #[test]
    fn skips_empty_assistant_messages_and_tool_without_call_id() {
        let model = Model::with_options("m", "anthropic", 128000, false, None);
        let messages = vec![
            LlmMessage {
                role: Role::Assistant,
                content: vec![],
                tool_call_id: None,
            },
            LlmMessage {
                role: Role::Tool,
                content: vec![ContentBlock::Text {
                    text: "orphan".into(),
                }],
                tool_call_id: None,
            },
            LlmMessage::user("hi"),
        ];
        let body = body_of(&model, &messages);
        let messages_json = body["messages"].as_array().unwrap();
        assert_eq!(messages_json.len(), 1);
        assert_eq!(messages_json[0]["role"], json!("user"));
    }

    #[test]
    fn merges_adjacent_same_role_messages() {
        let model = Model::with_options("m", "anthropic", 128000, false, None);
        let messages = vec![
            LlmMessage::user("one"),
            LlmMessage::user("two"),
            LlmMessage::user("three"),
        ];
        let body = body_of(&model, &messages);
        let messages_json = body["messages"].as_array().unwrap();
        assert_eq!(messages_json.len(), 1);
        assert_eq!(
            messages_json[0]["content"],
            json!([
                {"type": "text", "text": "one"},
                {"type": "text", "text": "two"},
                {"type": "text", "text": "three"}
            ])
        );
    }

    #[test]
    fn tools_use_input_schema() {
        let model = Model::with_options("m", "anthropic", 128000, false, None);
        let tools = vec![ToolSpec {
            name: "read".into(),
            description: "read a file".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }];
        let body = build_request(&RequestInputs {
            model: &model,
            messages: &[LlmMessage::user("hi")],
            tools: &tools,
            options: &default_options(),
        });
        assert_eq!(
            body["tools"],
            json!([{
                "name": "read",
                "description": "read a file",
                "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}
            }])
        );
    }

    #[test]
    fn max_tokens_prefers_options() {
        let model = Model::with_options("m", "anthropic", 128000, false, None);
        let options = RequestOptions {
            max_tokens: Some(4096),
            ..RequestOptions::default()
        };
        let body = build_request(&RequestInputs {
            model: &model,
            messages: &[LlmMessage::user("hi")],
            tools: &[],
            options: &options,
        });
        assert_eq!(body["max_tokens"], json!(4096));
    }

    #[test]
    fn thinking_budget_follows_effort_and_stays_below_max_tokens() {
        let make = |effort: Option<&str>| {
            Model::with_options("m", "anthropic", 128000, true, effort.map(str::to_owned))
        };
        // max_tokens = 16384：low=10%、默认 25%、high=50%。
        for (effort, expected) in [
            (Some("low"), 1638),
            (None, 4096),
            (Some("medium"), 4096),
            (Some("high"), 8192),
            (Some("unknown"), 4096),
        ] {
            let body = body_of(&make(effort), &[LlmMessage::user("hi")]);
            assert_eq!(
                body["thinking"],
                json!({"type": "enabled", "budget_tokens": expected}),
                "effort {effort:?}"
            );
        }
        // budget_tokens 必须 < max_tokens；比例值低于 1024 时取下限。
        let mut model = make(Some("high"));
        model.max_output_tokens = 2048;
        let body = body_of(&model, &[LlmMessage::user("hi")]);
        let budget = body["thinking"]["budget_tokens"].as_u64().unwrap();
        assert_eq!(budget, 1024);
    }

    #[test]
    fn thinking_disabled_when_max_tokens_too_small_or_reasoning_off() {
        let mut model = Model::with_options("m", "anthropic", 128000, true, None);
        model.max_output_tokens = 1024;
        let body = body_of(&model, &[LlmMessage::user("hi")]);
        assert!(body.get("thinking").is_none(), "{body}");

        let off = Model::with_options("m", "anthropic", 128000, false, Some("high".into()));
        let body = body_of(&off, &[LlmMessage::user("hi")]);
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn temperature_ignored_while_thinking_enabled() {
        let model = Model::with_options("m", "anthropic", 128000, true, None);
        let options = RequestOptions {
            temperature: Some(0.7),
            ..RequestOptions::default()
        };
        let body = build_request(&RequestInputs {
            model: &model,
            messages: &[LlmMessage::user("hi")],
            tools: &[],
            options: &options,
        });
        assert!(body["thinking"].is_object(), "{body}");
        assert!(body.get("temperature").is_none(), "{body}");

        let off = Model::with_options("m", "anthropic", 128000, false, None);
        let body = build_request(&RequestInputs {
            model: &off,
            messages: &[LlmMessage::user("hi")],
            tools: &[],
            options: &options,
        });
        let temperature = body["temperature"].as_f64().unwrap();
        assert!((temperature - 0.7).abs() < 1e-6);
    }

    fn tool_spec() -> ToolSpec {
        ToolSpec {
            name: "read".into(),
            description: "read a file".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }
    }

    fn short_options() -> RequestOptions {
        RequestOptions {
            cache_retention: CacheRetention::Short,
            ..RequestOptions::default()
        }
    }

    #[test]
    fn retention_none_emits_no_cache_control() {
        let model = Model::with_options("claude-sonnet", "anthropic", 128000, false, None);
        let messages = vec![
            LlmMessage::system("be nice"),
            LlmMessage::system("stay terse"),
            LlmMessage::user("hello"),
        ];
        let tools = vec![tool_spec()];
        let body = build_request(&RequestInputs {
            model: &model,
            messages: &messages,
            tools: &tools,
            options: &RequestOptions::default(),
        });
        // None 档位与关闭缓存前的请求体逐字节一致。
        assert_eq!(
            body,
            json!({
                "model": "claude-sonnet",
                "stream": true,
                "max_tokens": 16384,
                "system": "be nice\nstay terse",
                "messages": [
                    {"role": "user", "content": [{"type": "text", "text": "hello"}]}
                ],
                "tools": [
                    {
                        "name": "read",
                        "description": "read a file",
                        "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}
                    }
                ],
            })
        );
    }

    #[test]
    fn short_retention_marks_system_last_tool_and_last_user_block() {
        let model = Model::with_options("claude-sonnet", "anthropic", 128000, false, None);
        let messages = vec![
            LlmMessage::system("be nice"),
            LlmMessage::system("stay terse"),
            LlmMessage::user("hello"),
        ];
        let tools = vec![tool_spec()];
        let body = build_request(&RequestInputs {
            model: &model,
            messages: &messages,
            tools: &tools,
            options: &short_options(),
        });
        assert_eq!(
            body,
            json!({
                "model": "claude-sonnet",
                "stream": true,
                "max_tokens": 16384,
                "system": [{
                    "type": "text",
                    "text": "be nice\nstay terse",
                    "cache_control": {"type": "ephemeral"}
                }],
                "messages": [
                    {
                        "role": "user",
                        "content": [{
                            "type": "text",
                            "text": "hello",
                            "cache_control": {"type": "ephemeral"}
                        }]
                    }
                ],
                "tools": [
                    {
                        "name": "read",
                        "description": "read a file",
                        "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}},
                        "cache_control": {"type": "ephemeral"}
                    }
                ],
            })
        );
    }

    #[test]
    fn long_retention_adds_ttl_only_when_supported() {
        let mut supported = Model::with_options("claude-sonnet", "anthropic", 128000, false, None);
        supported.cache.cache_retention = CacheRetention::Long;
        supported.cache.supports_long_cache_retention = true;
        let options = RequestOptions {
            cache_retention: CacheRetention::Long,
            ..RequestOptions::default()
        };
        let messages = vec![LlmMessage::system("be nice"), LlmMessage::user("hello")];
        let body = build_request(&RequestInputs {
            model: &supported,
            messages: &messages,
            tools: &[tool_spec()],
            options: &options,
        });
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
        assert_eq!(
            body["tools"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );

        let mut unsupported = Model::with_options("haiku", "anthropic", 128000, false, None);
        unsupported.cache.cache_retention = CacheRetention::Long;
        unsupported.cache.supports_long_cache_retention = false;
        let body = build_request(&RequestInputs {
            model: &unsupported,
            messages: &messages,
            tools: &[tool_spec()],
            options: &options,
        });
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(
            body["tools"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn assistant_last_message_gets_no_breakpoint() {
        let model = Model::with_options("claude-sonnet", "anthropic", 128000, false, None);
        // 最后一条是 assistant（仅 tool_use）：整条 messages 不打断点。
        let messages = vec![
            LlmMessage::system("be nice"),
            LlmMessage::user("hello"),
            LlmMessage {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolCall {
                    id: "tu_1".into(),
                    name: "read".into(),
                    arguments: json!({"path": "a.rs"}),
                }],
                tool_call_id: None,
            },
        ];
        let body = build_request(&RequestInputs {
            model: &model,
            messages: &messages,
            tools: &[tool_spec()],
            options: &short_options(),
        });
        assert_eq!(
            body["messages"],
            json!([
                {"role": "user", "content": [{"type": "text", "text": "hello"}]},
                {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "tu_1",
                        "name": "read",
                        "input": {"path": "a.rs"}
                    }]
                }
            ])
        );
        // system 与 tools 断点仍在。
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(
            body["tools"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn empty_last_user_content_gets_no_breakpoint() {
        let mut messages_json = vec![json!({"role": "user", "content": []})];
        mark_last_user_block(&mut messages_json, &json!({"type": "ephemeral"}));
        assert_eq!(messages_json[0], json!({"role": "user", "content": []}));
    }

    #[test]
    fn tool_result_and_image_last_blocks_get_breakpoints() {
        // tool_result 与 image 末块同样可缓存（Anthropic 三类可缓存块）。
        for last_type in ["tool_result", "image"] {
            let mut messages_json = vec![json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "ctx"},
                    {"type": last_type, "tool_use_id": "tu_1", "content": [{"type": "text", "text": "ok"}]}
                ]
            })];
            mark_last_user_block(&mut messages_json, &json!({"type": "ephemeral"}));
            let content = &messages_json[0]["content"];
            assert_eq!(content[0].get("cache_control"), None, "{last_type}");
            assert_eq!(
                content[1]["cache_control"],
                json!({"type": "ephemeral"}),
                "{last_type}"
            );
        }
    }
}
