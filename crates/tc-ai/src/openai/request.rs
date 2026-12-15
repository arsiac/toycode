//! OpenAI 兼容请求体构造。

use serde_json::{Value, json};

use crate::{ContentBlock, LlmMessage, Model, RequestOptions, Role, ToolSpec};

/// 输出 token 上限使用的请求字段名。
pub(crate) enum TokenField {
    /// OpenAI 新写法 max_completion_tokens。
    Completion,
    /// 兼容端点旧写法 max_tokens。
    Legacy,
}

/// 构造 chat/completions 请求体，包含工具、推理等级与流式 usage 选项。
pub(super) fn build_request(
    model: &Model,
    messages: &[LlmMessage],
    tools: &[ToolSpec],
    options: &RequestOptions,
    token_field: TokenField,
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
    let max_tokens = options.max_tokens.unwrap_or(model.max_output_tokens);
    let key = match token_field {
        TokenField::Completion => "max_completion_tokens",
        TokenField::Legacy => "max_tokens",
    };
    body[key] = json!(max_tokens);
    if let Some(temperature) = options.temperature {
        body["temperature"] = json!(temperature);
    }
    if !model.reasoning {
        body["reasoning_effort"] = json!("none");
    } else if let Some(effort) = &model.reasoning_effort {
        body["reasoning_effort"] = json!(effort);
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn reasoning_effort_goes_into_request_body() {
        let reasoning = Model::with_options("r", "openai", 128000, true, Some("high".into()));
        let body = build_request(
            &reasoning,
            &[LlmMessage::user("hi")],
            &[],
            &RequestOptions::default(),
            TokenField::Completion,
        );
        assert_eq!(body["reasoning_effort"], json!("high"));

        let non_reasoning = Model::with_options("n", "openai", 128000, false, None);
        let body = build_request(
            &non_reasoning,
            &[LlmMessage::user("hi")],
            &[],
            &RequestOptions::default(),
            TokenField::Completion,
        );
        assert_eq!(body["reasoning_effort"], json!("none"));

        let unspecified = Model::new("u", "openai");
        let body = build_request(
            &unspecified,
            &[LlmMessage::user("hi")],
            &[],
            &RequestOptions::default(),
            TokenField::Completion,
        );
        assert!(body.get("reasoning_effort").is_none());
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
        let body = build_request(
            &model,
            &messages,
            &tools,
            &RequestOptions::default(),
            TokenField::Completion,
        );

        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["stream_options"]["include_usage"], json!(true));
        assert_eq!(body["tools"][0]["function"]["name"], json!("read"));
        assert_eq!(body["messages"][0]["content"], json!("hello"));
    }

    #[test]
    fn token_limit_uses_model_default_and_selected_field() {
        let mut model = Model::new("m", "openai");
        model.max_output_tokens = 16384;

        let body = build_request(
            &model,
            &[LlmMessage::user("hi")],
            &[],
            &RequestOptions::default(),
            TokenField::Completion,
        );
        assert_eq!(body["max_completion_tokens"], json!(16384));
        assert!(body.get("max_tokens").is_none());

        let body = build_request(
            &model,
            &[LlmMessage::user("hi")],
            &[],
            &RequestOptions::default(),
            TokenField::Legacy,
        );
        assert_eq!(body["max_tokens"], json!(16384));
        assert!(body.get("max_completion_tokens").is_none());

        let options = RequestOptions {
            max_tokens: Some(4096),
            ..RequestOptions::default()
        };
        let body = build_request(
            &model,
            &[LlmMessage::user("hi")],
            &[],
            &options,
            TokenField::Completion,
        );
        assert_eq!(body["max_completion_tokens"], json!(4096));
    }
}
