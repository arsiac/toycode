//! Anthropic Messages Provider：reqwest bytes_stream + SSE 解析。
//!
//! 鉴权用 `x-api-key` + `anthropic-version` 双头，与 OpenAI 兼容协议并列。

use std::time::Duration;

use async_stream::try_stream;
use futures::StreamExt;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::retry::{
    RETRY_BASE_DELAY, RETRY_MAX_DELAY, backoff_delay, is_retryable, parse_retry_after,
};
use crate::{
    DiscoveredModel, Error, EventStream, LlmMessage, Model, Provider, RequestOptions, Result,
    ToolSpec,
};

mod cache;
mod request;
mod sse;

pub use sse::parse_sse;

use request::{RequestInputs, build_request};
use sse::parse_sse as parse_stream;

/// Anthropic 版本头，第三方兼容网关同样识别。
const ANTHROPIC_VERSION: &str = "2023-06-01";
/// 默认请求超时秒数，与 OpenAI 侧一致。
pub const DEFAULT_TIMEOUT_SECS: u64 = 300;
/// tc-ai 侧默认重试次数，与 OpenAI 侧独立定义。
const DEFAULT_MAX_RETRIES: u32 = 2;

/// Anthropic Messages HTTP Provider。
#[derive(Debug, Clone)]
pub struct AnthropicProvider {
    base_url: String,
    api_key: String,
    client: reqwest::Client,
    timeout_secs: u64,
    max_retries: u32,
}

impl AnthropicProvider {
    /// 用 base URL 与 API Key 构造 Provider，超时取默认值。
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self::with_timeout(base_url, api_key, DEFAULT_TIMEOUT_SECS)
    }

    /// 用指定超时秒数构造 Provider，内部创建默认 HTTP 客户端。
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
            max_retries: DEFAULT_MAX_RETRIES,
        }
    }

    /// 设置请求失败后的最大重试次数，0 表示关闭。
    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// 返回请求失败后的最大重试次数。
    pub fn max_retries(&self) -> u32 {
        self.max_retries
    }

    /// 从 `/models` 发现模型；该端点不提供上下文与推理元数据，一律用默认值。
    pub async fn fetch_models(&self) -> Result<Vec<DiscoveredModel>> {
        let url = format!("{}/models", self.base_url);
        debug!(url = %url, "discovering models");
        let response = self
            .client
            .get(&url)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .send()
            .await?;
        let status = response.status();
        let text = response.text().await?;
        if !status.is_success() {
            warn!(
                url = %url,
                status = status.as_u16(),
                body = %crate::openai::clip_response(&text),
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
                    body = %crate::openai::clip_response(&text),
                    "failed to parse model catalog"
                );
                return Err(error.into());
            }
        };
        let Some(data) = value.get("data").and_then(Value::as_array) else {
            return Ok(Vec::new());
        };
        Ok(data
            .iter()
            .filter_map(|item| {
                let id = item.get("id")?.as_str()?;
                Some(DiscoveredModel {
                    id: id.to_owned(),
                    context_window: crate::openai::DEFAULT_CONTEXT_WINDOW,
                    reasoning: true,
                    reasoning_effort: None,
                    context_window_provided: false,
                    reasoning_provided: false,
                })
            })
            .collect())
    }
}

/// 一次流式请求的失败结果：统一错误 + 可选的服务端重试提示。
struct AnthropicRetryableError {
    error: Error,
    retry_after: Option<Duration>,
}

/// send_with_retry 的参数集合，避免超过 clippy 的 7 参阈值。
struct StreamRequest<'a> {
    client: &'a reqwest::Client,
    url: &'a str,
    api_key: &'a str,
    timeout: Duration,
    body: &'a Value,
    model: &'a str,
    max_retries: u32,
    cancel: &'a CancellationToken,
}

/// 发送一次请求并做状态码检查，鉴权头与 OpenAI 侧不同。
async fn send_request(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
    timeout: Duration,
    body: &Value,
    model: &str,
) -> std::result::Result<reqwest::Response, AnthropicRetryableError> {
    debug!(model = %model, url = %url, "stream request");
    let response = client
        .post(url)
        .header("x-api-key", api_key)
        .header("anthropic-version", ANTHROPIC_VERSION)
        .json(body)
        .timeout(timeout)
        .send()
        .await
        .map_err(|error| AnthropicRetryableError {
            error: Error::Http(error),
            retry_after: None,
        })?;
    let status = response.status();
    if !status.is_success() {
        let retry_after = parse_retry_after(response.headers());
        let text = response.text().await.unwrap_or_default();
        warn!(
            model = %model,
            url = %url,
            status = status.as_u16(),
            body = %crate::openai::clip_response(&text),
            "provider returned error status"
        );
        Err(AnthropicRetryableError {
            error: Error::Api {
                status: status.as_u16(),
                body: text,
            },
            retry_after,
        })
    } else {
        debug!(model = %model, status = status.as_u16(), "stream response ok");
        Ok(response)
    }
}

/// 按重试策略发送请求，返回首个成功响应；语义与 OpenAI 侧一致。
async fn send_with_retry(params: StreamRequest<'_>) -> Result<reqwest::Response> {
    let StreamRequest {
        client,
        url,
        api_key,
        timeout,
        body,
        model,
        max_retries,
        cancel,
    } = params;
    let mut retries = 0;
    loop {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let failure = match send_request(client, url, api_key, timeout, body, model).await {
            Ok(response) => return Ok(response),
            Err(failure) => failure,
        };
        if retries >= max_retries || !is_retryable(&failure.error) {
            if let Error::Api { status, body } = &failure.error {
                debug!(
                    model = %model,
                    status = *status,
                    body = %crate::openai::clip_response(body),
                    "no retry for provider error"
                );
            }
            return Err(failure.error);
        }
        let delay = failure
            .retry_after
            .unwrap_or_else(|| backoff_delay(retries, RETRY_BASE_DELAY, RETRY_MAX_DELAY))
            .min(RETRY_MAX_DELAY);
        retries += 1;
        warn!(
            model = %model,
            retry = retries,
            delay_ms = delay.as_millis() as u64,
            "retrying provider request"
        );
        tokio::select! {
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

impl Provider for AnthropicProvider {
    fn id(&self) -> &str {
        "anthropic"
    }

    fn stream<'a>(
        &'a self,
        model: &'a Model,
        messages: &'a [LlmMessage],
        tools: &'a [ToolSpec],
        options: &'a RequestOptions,
        cancel: CancellationToken,
    ) -> EventStream<'a> {
        let url = format!("{}/messages", self.base_url);
        let model_label = format!("{}/{}", model.provider, model.id);
        let api_key = self.api_key.clone();
        let client = self.client.clone();
        let timeout = Duration::from_secs(self.timeout_secs);
        let request_model = model_label.clone();
        let request_url = url.clone();
        let body = build_request(&RequestInputs {
            model,
            messages,
            tools,
            options,
        });
        let max_retries = self.max_retries;

        // CancellationToken 非 Copy：克隆一份给连接阶段，原 token 留给 parse_sse。
        let retry_cancel = cancel.clone();
        let request = async move {
            // 结构体必须在块内构造：块外构造只捕获引用，局部值未随结构体捕获会悬垂。
            send_with_retry(StreamRequest {
                client: &client,
                url: &request_url,
                api_key: &api_key,
                timeout,
                body: &body,
                model: &request_model,
                max_retries,
                cancel: &retry_cancel,
            })
            .await
        };

        Box::pin(try_stream! {
            let response = request.await?;
            let mut events = Box::pin(parse_stream(response.bytes_stream(), cancel, model_label));
            while let Some(event) = events.next().await {
                yield event?;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ContentDelta, Role, StreamEvent};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const SSE_TEXT: &str = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":5,\"cache_creation_input_tokens\":2}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    /// 假 server：按序返回 (状态码, 响应体, Retry-After)，记录每次请求原文。
    async fn mock_server(
        replies: Vec<(u16, &'static str, Option<u64>)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (status, body, retry_after) in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0u8; 8192];
                let _ = socket.read(&mut request).await;
                seen.push(String::from_utf8_lossy(&request).into_owned());
                let reason = match status {
                    200 => "OK",
                    401 => "Unauthorized",
                    429 => "Too Many Requests",
                    500 => "Internal Server Error",
                    _ => "OK",
                };
                let retry_header = retry_after
                    .map(|secs| format!("Retry-After: {secs}\r\n"))
                    .unwrap_or_default();
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n{retry_header}\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                drop(socket);
            }
            seen
        });
        (format!("http://{addr}"), handle)
    }

    /// 消费一次流式请求，返回全部结果。
    async fn collect_stream(
        provider: &AnthropicProvider,
        cancel: CancellationToken,
    ) -> Vec<Result<StreamEvent>> {
        let model = Model::new("claude-sonnet", "anthropic");
        provider
            .stream(
                &model,
                &[LlmMessage::user("hi")],
                &[],
                &RequestOptions::default(),
                cancel,
            )
            .collect()
            .await
    }

    #[tokio::test]
    async fn stream_posts_anthropic_headers_and_parses_events() {
        let (url, server) = mock_server(vec![(200, SSE_TEXT, None)]).await;
        let provider = AnthropicProvider::new(url, "key");
        let events = collect_stream(&provider, CancellationToken::new()).await;
        let seen = server.await.unwrap();
        assert_eq!(seen.len(), 1);
        assert!(
            seen[0].starts_with("POST /messages HTTP/1.1"),
            "{}",
            seen[0]
        );
        assert!(seen[0].contains("x-api-key: key"), "{}", seen[0]);
        assert!(
            seen[0].contains("anthropic-version: 2023-06-01"),
            "{}",
            seen[0]
        );
        assert!(seen[0].contains("\"max_tokens\""), "{}", seen[0]);
        assert!(seen[0].contains("\"stream\":true"), "{}", seen[0]);

        assert!(
            matches!(
                events.first(),
                Some(Ok(StreamEvent::MessageStart {
                    role: Role::Assistant
                }))
            ),
            "events: {events:?}"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            Ok(StreamEvent::ContentBlockDelta {
                delta: ContentDelta::Text { text }, ..
            }) if text == "hi"
        )));
        // usage 口径：input 含 cache_read；cache_write 独立保留。
        assert!(events.iter().any(|event| matches!(
            event,
            Ok(StreamEvent::Usage(usage))
                if usage.input_tokens == 15
                    && usage.cache_read_tokens == 5
                    && usage.cache_write_tokens == 2
                    && usage.output_tokens == 3
        )));
        assert!(
            matches!(events.last(), Some(Ok(StreamEvent::MessageStop))),
            "events: {events:?}"
        );
        assert_eq!(Provider::id(&provider), "anthropic");
    }

    #[tokio::test]
    async fn retries_on_429_respecting_retry_after() {
        let (url, server) =
            mock_server(vec![(429, "rate limited", Some(0)), (200, SSE_TEXT, None)]).await;
        let provider = AnthropicProvider::new(url, "key").with_max_retries(2);
        let events = collect_stream(&provider, CancellationToken::new()).await;
        assert_eq!(server.await.unwrap().len(), 2);
        assert!(events.iter().all(|event| event.is_ok()));
    }

    #[tokio::test]
    async fn does_not_retry_auth_errors() {
        let (url, server) = mock_server(vec![(401, "bad", None)]).await;
        let provider = AnthropicProvider::new(url, "key").with_max_retries(3);
        let events = collect_stream(&provider, CancellationToken::new()).await;
        assert_eq!(server.await.unwrap().len(), 1);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Err(Error::Api { status: 401, .. })))
        );
    }

    #[tokio::test]
    async fn fetch_models_reads_anthropic_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = r#"{"data":[{"id":"claude-sonnet-4","display_name":"Claude Sonnet 4"},{"type":"model"}]}"#;
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes()).await;
        });
        let provider = AnthropicProvider::new(format!("http://{addr}"), "key");
        let models = provider.fetch_models().await.unwrap();
        server.await.unwrap();
        assert_eq!(models.len(), 1, "entries without id are skipped");
        assert_eq!(models[0].id, "claude-sonnet-4");
        assert_eq!(
            models[0].context_window,
            crate::openai::DEFAULT_CONTEXT_WINDOW
        );
        assert!(models[0].reasoning);
        assert!(!models[0].context_window_provided);
    }

    #[test]
    fn clone_preserves_max_retries() {
        let provider = AnthropicProvider::new("http://x", "key").with_max_retries(7);
        assert_eq!(provider.clone().max_retries(), 7);
    }
}
