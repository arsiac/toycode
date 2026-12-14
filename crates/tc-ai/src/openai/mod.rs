//! OpenAI 兼容 Provider：reqwest bytes_stream + SSE 解析。
//!
//! SSE 解析被单独抽成 [`parse_sse`]，可用合成字节流做无网络单测。

use std::time::Duration;

use async_stream::try_stream;
use futures::StreamExt;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    DiscoveredModel, Error, EventStream, LlmMessage, Model, Provider, RequestOptions, Result,
    ToolSpec,
};

mod request;
mod sse;

pub use sse::parse_sse;

use request::build_request;

/// 默认请求超时秒数。
pub const DEFAULT_TIMEOUT_SECS: u64 = 300;
/// 动态发现模型时缺省的上下文窗口。
pub const DEFAULT_CONTEXT_WINDOW: u32 = 128_000;
/// 单行 SSE 最大缓冲字节数。
const MAX_LINE_BYTES: usize = 1024 * 1024;
/// 日志与错误中保留的最大响应片段字符数。
const RESPONSE_SNIPPET_CHARS: usize = 2048;

/// 截断响应文本用于日志与错误，避免大响应体淹没日志。
fn clip_response(text: &str) -> String {
    let mut clipped: String = text.chars().take(RESPONSE_SNIPPET_CHARS).collect();
    if text.chars().count() > RESPONSE_SNIPPET_CHARS {
        clipped.push_str("...");
    }
    clipped
}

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

    /// 从 `/v1/models` 发现模型，并解析各家扩展的上下文与推理元数据。
    pub async fn fetch_models(&self) -> Result<Vec<DiscoveredModel>> {
        let url = format!("{}/models", self.base_url);
        debug!(url = %url, "discovering models");
        let response = self
            .client
            .get(&url)
            .bearer_auth(&self.api_key)
            .send()
            .await?;
        let status = response.status();
        let text = response.text().await?;
        if !status.is_success() {
            warn!(
                url = %url,
                status = status.as_u16(),
                body = %clip_response(&text),
                "model discovery failed"
            );
            return Err(Error::Api {
                status: status.as_u16(),
                body: text,
            });
        }
        let value: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(error) => {
                warn!(
                    url = %url,
                    error = %error,
                    body = %clip_response(&text),
                    "failed to parse model catalog"
                );
                return Err(error.into());
            }
        };
        let Some(data) = value.get("data").and_then(Value::as_array) else {
            return Ok(Vec::new());
        };
        Ok(data.iter().filter_map(parse_discovered_model).collect())
    }
}

/// 解析单个模型条目，缺失 id 的条目跳过。
fn parse_discovered_model(item: &Value) -> Option<DiscoveredModel> {
    let id = item.get("id")?.as_str()?;
    let context_window_raw = item
        .get("context_window")
        .or_else(|| item.get("context_length"))
        .or_else(|| item.get("max_model_len"))
        .or_else(|| {
            item.get("top_provider")
                .and_then(|value| value.get("context_length"))
        })
        .and_then(Value::as_u64);
    let context_window_provided = context_window_raw.is_some();
    // 越界的上下文值忽略，回落到默认窗口，避免 u64 截断回绕。
    let context_window = context_window_raw
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(DEFAULT_CONTEXT_WINDOW);

    let reasoning = item.get("reasoning");
    let (supported, effort) = match reasoning {
        Some(Value::Object(value)) => {
            let efforts: Vec<&str> = value
                .get("supported_efforts")
                .and_then(Value::as_array)
                .map(|values| values.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let effort = value
                .get("default_effort")
                .and_then(Value::as_str)
                .or_else(|| efforts.first().copied())
                .map(str::to_owned);
            (!efforts.is_empty(), effort)
        }
        _ => {
            let efforts: Vec<&str> = item
                .get("reasoning_efforts")
                .and_then(Value::as_array)
                .map(|values| values.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let enabled = reasoning
                .and_then(Value::as_bool)
                .unwrap_or(!efforts.is_empty());
            (enabled, efforts.first().copied().map(str::to_owned))
        }
    };
    let reasoning_provided = reasoning.is_some()
        || item
            .get("reasoning_efforts")
            .and_then(Value::as_array)
            .is_some_and(|values| !values.is_empty());
    Some(DiscoveredModel {
        id: id.to_owned(),
        context_window,
        reasoning: supported,
        reasoning_effort: effort,
        context_window_provided,
        reasoning_provided,
    })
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
        let model_label = format!("{}/{}", model.provider, model.id);
        let api_key = self.api_key.clone();
        let client = self.client.clone();
        let timeout = Duration::from_secs(self.timeout_secs);
        let body = build_request(model, messages, tools, options);
        let request_model = model_label.clone();
        let request_url = url.clone();

        // 在 async move 块里完成请求和状态码检查：stream() 本身不是 async，
        // 把请求 future 移入流内再 await，可避免 response 被 text() 消费后
        // 又调用 bytes_stream() 的借用冲突，同时不缓冲整个响应体。
        let request = async move {
            debug!(model = %request_model, url = %request_url, "stream request");
            let response = client
                .post(&request_url)
                .bearer_auth(&api_key)
                .json(&body)
                .timeout(timeout)
                .send()
                .await?;
            let status = response.status();
            if !status.is_success() {
                let text = response.text().await.unwrap_or_default();
                warn!(
                    model = %request_model,
                    url = %request_url,
                    status = status.as_u16(),
                    body = %clip_response(&text),
                    "provider returned error status"
                );
                Err(Error::Api {
                    status: status.as_u16(),
                    body: text,
                })
            } else {
                debug!(model = %request_model, status = status.as_u16(), "stream response ok");
                Ok::<_, Error>(response)
            }
        };

        Box::pin(try_stream! {
            let response = request.await?;
            let mut events = Box::pin(parse_sse(response.bytes_stream(), cancel, model_label));
            while let Some(event) = events.next().await {
                yield event?;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn discovered_models_parse_vendor_extensions() {
        let payload = json!({ "data": [
            { "id": "gpt-5", "context_window": 200000,
              "reasoning": { "supported_efforts": ["low", "high"], "default_effort": "high" } },
            { "id": "qwen", "context_length": 131072, "reasoning_efforts": ["medium"] },
            { "id": "vllm", "max_model_len": 262144 },
            { "id": "plain" },
            { "object": "model" }
        ] });
        let data = payload["data"].as_array().unwrap();
        let models: Vec<_> = data.iter().filter_map(parse_discovered_model).collect();
        assert_eq!(models.len(), 5 - 1);
        assert_eq!(models[0].context_window, 200000);
        assert!(models[0].reasoning);
        assert_eq!(models[0].reasoning_effort.as_deref(), Some("high"));
        assert_eq!(models[1].context_window, 131072);
        assert_eq!(models[1].reasoning_effort.as_deref(), Some("medium"));
        assert_eq!(models[2].context_window, 262144);
        assert!(!models[2].reasoning);
        assert_eq!(models[3].context_window, DEFAULT_CONTEXT_WINDOW);
        assert!(!models[3].reasoning);
    }

    #[tokio::test]
    async fn fetch_models_reads_openai_compatible_endpoint() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = r#"{"object":"list","data":[{"id":"m1","max_model_len":8192,"reasoning_efforts":["low"]}]}"#;
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 2048];
            let _ = socket.read(&mut request).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes()).await;
        });
        let provider = OpenAiProvider::new(format!("http://{addr}/v1"), "key");
        let models = provider.fetch_models().await.unwrap();
        server.await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "m1");
        assert_eq!(models[0].context_window, 8192);
        assert!(models[0].reasoning);
        assert_eq!(models[0].reasoning_effort.as_deref(), Some("low"));
    }
}
