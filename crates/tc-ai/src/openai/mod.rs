//! OpenAI 兼容 Provider：reqwest bytes_stream + SSE 解析。
//!
//! SSE 解析被单独抽成 [`parse_sse`]，可用合成字节流做无网络单测。

use std::time::Duration;

use async_stream::try_stream;
use futures::StreamExt;
use reqwest::header::HeaderMap;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    DiscoveredModel, Error, EventStream, LlmMessage, Model, Provider, RequestOptions, Result,
    ToolSpec,
};

mod request;
mod responses;
mod sse;

pub use sse::parse_sse;

use request::{TokenField, build_request};
use responses::{build_responses_request, parse_responses_sse};

/// OpenAI 兼容协议族。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenAiProtocol {
    /// chat/completions 端点。
    Completions,
    /// responses 端点。
    Responses,
}

/// 默认请求超时秒数。
pub const DEFAULT_TIMEOUT_SECS: u64 = 300;
/// tc-ai 侧默认重试次数，与 tc-config 的 DEFAULT_MAX_RETRIES 数值相同但独立定义。
const DEFAULT_MAX_RETRIES: u32 = 2;
/// 指数退避基线与上限。
const RETRY_BASE_DELAY: Duration = Duration::from_secs(1);
const RETRY_MAX_DELAY: Duration = Duration::from_secs(30);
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

/// 判断 HTTP 错误是否明确表示端点不支持 max_completion_tokens。
// best-effort 启发式：仅覆盖带字段名的 OpenAI 风格英文错误体。
fn should_fallback_to_max_tokens(status: u16, body: &str) -> bool {
    if !(400..500).contains(&status) || matches!(status, 401 | 403 | 429) {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    if !lower.contains("max_completion_tokens") {
        return false;
    }
    const UNSUPPORTED_MARKERS: &[&str] = &[
        "unrecognized",
        "unknown",
        "unsupported",
        "not supported",
        "not recognized",
        "unknown parameter",
        "unexpected argument",
        "extra inputs",
        "additional properties",
    ];
    UNSUPPORTED_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

/// 一次请求的失败结果：统一错误 + 可选的服务端重试提示。
struct RetryableError {
    error: Error,
    retry_after: Option<Duration>,
}

/// send_with_retry 的参数集合，避免超过 clippy 的 7 参阈值。
struct RetryRequest<'a> {
    client: &'a reqwest::Client,
    url: &'a str,
    api_key: &'a str,
    timeout: Duration,
    primary: &'a Value,
    fallback: Option<&'a Value>,
    model: &'a str,
    max_retries: u32,
    cancel: &'a CancellationToken,
}

/// 仅需重试的瞬时错误；确定性失败与本地超时不重试。
fn is_retryable(error: &Error) -> bool {
    match error {
        Error::Http(source) => !source.is_timeout(),
        Error::Api { status, .. } => matches!(*status, 408 | 429 | 500..=599),
        _ => false,
    }
}

/// 解析 Retry-After 头的整数秒值，其余格式回落指数退避。
fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    let secs = value.trim().parse::<u64>().ok()?;
    Some(Duration::from_secs(secs))
}

/// 指数退避：base * 2^attempt，封顶 max。
fn backoff_delay(attempt: u32, base: Duration, max: Duration) -> Duration {
    base.checked_mul(1u32 << attempt.min(31))
        .unwrap_or(max)
        .min(max)
}

/// 是否为 max_tokens 字段回退场景（复用已有启发式判断）。
fn is_fallback_error(error: &Error, fallback: Option<&Value>) -> bool {
    fallback.is_some()
        && matches!(error, Error::Api { status, body }
            if should_fallback_to_max_tokens(*status, body))
}

/// 发送一次请求并做状态码检查。
async fn send_request(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
    timeout: Duration,
    body: &Value,
    model: &str,
) -> std::result::Result<reqwest::Response, RetryableError> {
    debug!(model = %model, url = %url, "stream request");
    let response = client
        .post(url)
        .bearer_auth(api_key)
        .json(body)
        .timeout(timeout)
        .send()
        .await
        .map_err(|error| RetryableError {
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
            body = %clip_response(&text),
            "provider returned error status"
        );
        Err(RetryableError {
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

/// 按回退与重试策略发送请求，返回首个成功响应。
async fn send_with_retry(params: RetryRequest<'_>) -> Result<reqwest::Response> {
    let RetryRequest {
        client,
        url,
        api_key,
        timeout,
        primary,
        fallback,
        model,
        max_retries,
        cancel,
    } = params;
    let mut body = primary;
    let mut fell_back = false;
    let mut retries = 0;
    loop {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let failure = match send_request(client, url, api_key, timeout, body, model).await {
            Ok(response) => return Ok(response),
            Err(failure) => failure,
        };
        if !fell_back && is_fallback_error(&failure.error, fallback) {
            debug!(
                model = %model,
                "max_completion_tokens unsupported, retrying with max_tokens"
            );
            body = fallback.expect("is_fallback_error checked");
            fell_back = true;
            continue; // 回退不消耗重试预算，也不触发退避等待
        }
        if retries >= max_retries || !is_retryable(&failure.error) {
            if let Error::Api { status, body } = &failure.error {
                debug!(
                    model = %model,
                    status = *status,
                    body = %clip_response(body),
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

/// OpenAI 兼容 HTTP Provider。
#[derive(Debug, Clone)]
pub struct OpenAiProvider {
    base_url: String,
    api_key: String,
    client: reqwest::Client,
    timeout_secs: u64,
    protocol: OpenAiProtocol,
    max_retries: u32,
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
            protocol: OpenAiProtocol::Completions,
            max_retries: DEFAULT_MAX_RETRIES,
        }
    }

    /// 按协议构造 Provider，内部创建默认 HTTP 客户端。
    pub fn with_timeout_and_protocol(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        timeout_secs: u64,
        protocol: OpenAiProtocol,
    ) -> Self {
        let mut provider = Self::with_timeout(base_url, api_key, timeout_secs);
        provider.protocol = protocol;
        provider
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
        match self.protocol {
            OpenAiProtocol::Completions => "openai-completions",
            OpenAiProtocol::Responses => "openai-responses",
        }
    }

    fn stream<'a>(
        &'a self,
        model: &'a Model,
        messages: &'a [LlmMessage],
        tools: &'a [ToolSpec],
        options: &'a RequestOptions,
        cancel: CancellationToken,
    ) -> EventStream<'a> {
        let url = match self.protocol {
            OpenAiProtocol::Completions => format!("{}/chat/completions", self.base_url),
            OpenAiProtocol::Responses => format!("{}/responses", self.base_url),
        };
        let model_label = format!("{}/{}", model.provider, model.id);
        let api_key = self.api_key.clone();
        let client = self.client.clone();
        let timeout = Duration::from_secs(self.timeout_secs);
        let protocol = self.protocol;
        let request_model = model_label.clone();
        let request_url = url.clone();

        // 两种协议请求体不同；仅 completions 需要 max_tokens 回退体。
        let (body, fallback_body) = match protocol {
            OpenAiProtocol::Completions => (
                build_request(model, messages, tools, options, TokenField::Completion),
                Some(build_request(
                    model,
                    messages,
                    tools,
                    options,
                    TokenField::Legacy,
                )),
            ),
            OpenAiProtocol::Responses => (
                build_responses_request(model, messages, tools, options),
                None,
            ),
        };

        // CancellationToken 非 Copy：克隆一份给连接阶段，原 token 留给 parse_sse。
        let retry_cancel = cancel.clone();
        let max_retries = self.max_retries;
        // 在 async move 块里完成请求和状态码检查：stream() 本身不是 async，
        // 把请求 future 移入流内再 await，可避免 response 被 text() 消费后
        // 又调用 bytes_stream() 的借用冲突，同时不缓冲整个响应体。
        let request = async move {
            // 结构体必须在块内构造：块外构造只捕获引用，局部值未随结构体捕获会悬垂。
            send_with_retry(RetryRequest {
                client: &client,
                url: &request_url,
                api_key: &api_key,
                timeout,
                primary: &body,
                fallback: fallback_body.as_ref(),
                model: &request_model,
                max_retries,
                cancel: &retry_cancel,
            })
            .await
        };

        Box::pin(try_stream! {
            let response = request.await?;
            let mut events: EventStream<'_> = match protocol {
                OpenAiProtocol::Completions => {
                    Box::pin(parse_sse(response.bytes_stream(), cancel, model_label))
                }
                OpenAiProtocol::Responses => {
                    Box::pin(parse_responses_sse(response.bytes_stream(), cancel, model_label))
                }
            };
            while let Some(event) = events.next().await {
                yield event?;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn is_retryable_whitelists_transient_errors() {
        let api = |status| Error::Api {
            status,
            body: String::new(),
        };
        for status in [408, 429, 500, 502, 503, 504] {
            assert!(is_retryable(&api(status)), "status {status} should retry");
        }
        for status in [400, 401, 403, 404, 422] {
            assert!(
                !is_retryable(&api(status)),
                "status {status} must not retry"
            );
        }
        let parse_error = Error::ParseResponse {
            model: "m".to_owned(),
            payload: "x".to_owned(),
            source: serde_json::from_str::<Value>("{").unwrap_err(),
        };
        assert!(!is_retryable(&parse_error));
        assert!(!is_retryable(&Error::Stream("broken".to_owned())));
        assert!(!is_retryable(&Error::Cancelled));
    }

    #[test]
    fn parse_retry_after_accepts_integer_seconds_only() {
        let mut headers = HeaderMap::new();
        assert_eq!(parse_retry_after(&headers), None);
        headers.insert(reqwest::header::RETRY_AFTER, "5".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(5)));
        headers.insert(
            reqwest::header::RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(parse_retry_after(&headers), None);
        headers.insert(reqwest::header::RETRY_AFTER, "abc".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), None);
    }

    #[test]
    fn backoff_delay_grows_exponentially_and_caps() {
        let base = Duration::from_secs(1);
        let max = Duration::from_secs(30);
        assert_eq!(backoff_delay(0, base, max), Duration::from_secs(1));
        assert_eq!(backoff_delay(1, base, max), Duration::from_secs(2));
        assert_eq!(backoff_delay(2, base, max), Duration::from_secs(4));
        assert_eq!(backoff_delay(10, base, max), max);
        assert_eq!(backoff_delay(u32::MAX, base, max), max);
    }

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

    #[test]
    fn fallback_detection_requires_field_name_and_unsupported_wording() {
        let supported = [
            (
                400,
                "unrecognized request argument supplied: max_completion_tokens",
            ),
            (
                400,
                "{\"error\":\"Unknown parameter: max_completion_tokens\"}",
            ),
            (400, "max_completion_tokens is not supported"),
            (400, "Extra inputs are not permitted: max_completion_tokens"),
            (422, "unexpected argument max_completion_tokens"),
        ];
        for (status, body) in supported {
            assert!(
                should_fallback_to_max_tokens(status, body),
                "expected fallback for {status} {body}"
            );
        }

        let not_supported = [
            (400, "max_completion_tokens must be positive"),
            (400, "max_tokens is not supported"),
            (400, "bad request"),
            (401, "unrecognized argument max_completion_tokens"),
            (403, "unrecognized argument max_completion_tokens"),
            (429, "unrecognized argument max_completion_tokens"),
            (500, "unrecognized argument max_completion_tokens"),
            (400, "unrecognized argument"),
        ];
        for (status, body) in not_supported {
            assert!(
                !should_fallback_to_max_tokens(status, body),
                "unexpected fallback for {status} {body}"
            );
        }
    }

    #[tokio::test]
    async fn stream_falls_back_to_max_tokens_when_endpoint_rejects_completion_field() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            let first = String::from_utf8_lossy(&request);
            assert!(
                first.contains("max_completion_tokens"),
                "first body: {first}"
            );
            assert!(!first.contains("\"max_tokens\""), "first body: {first}");
            let error = r#"{"error":{"message":"Unrecognized request argument supplied: max_completion_tokens"}}"#;
            let response = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                error.len(),
                error
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            drop(socket);

            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            let second = String::from_utf8_lossy(&request);
            assert!(second.contains("\"max_tokens\""), "second body: {second}");
            assert!(
                !second.contains("max_completion_tokens"),
                "second body: {second}"
            );
            let chunk = r#"data: {"choices":[{"index":0,"delta":{"role":"assistant","content":"hi"},"finish_reason":null}]}

data: [DONE]

"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{chunk}"
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let provider = OpenAiProvider::new(format!("http://{addr}/v1"), "key");
        let model = Model::new("m", "openai");
        let events: Vec<_> = provider
            .stream(
                &model,
                &[LlmMessage::user("hi")],
                &[],
                &RequestOptions::default(),
                CancellationToken::new(),
            )
            .filter_map(|event| async move { event.ok() })
            .collect()
            .await;
        server.await.unwrap();
        assert!(
            events.iter().any(|event| matches!(
                event,
                crate::StreamEvent::ContentBlockDelta {
                    delta: crate::ContentDelta::Text { text },
                    ..
                } if text == "hi"
            )),
            "events: {events:?}"
        );
    }

    #[test]
    fn provider_id_reflects_protocol() {
        let completions = OpenAiProvider::new("http://x", "key");
        let responses = OpenAiProvider::with_timeout_and_protocol(
            "http://x",
            "key",
            DEFAULT_TIMEOUT_SECS,
            OpenAiProtocol::Responses,
        );
        assert_eq!(Provider::id(&completions), "openai-completions");
        assert_eq!(Provider::id(&responses), "openai-responses");
    }

    #[tokio::test]
    async fn stream_uses_responses_endpoint_and_parses_events() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            let text = String::from_utf8_lossy(&request);
            assert!(
                text.starts_with("POST /v1/responses HTTP/1.1"),
                "request: {text}"
            );
            assert!(text.contains("\"max_output_tokens\""), "request: {text}");
            assert!(text.contains("\"store\":false"), "request: {text}");
            let chunk = concat!(
                "event: response.output_text.delta\n",
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}\n\n",
                "event: response.completed\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":2,\"output_tokens\":1}}}\n\n",
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{chunk}"
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let provider = OpenAiProvider::with_timeout_and_protocol(
            format!("http://{addr}/v1"),
            "key",
            DEFAULT_TIMEOUT_SECS,
            OpenAiProtocol::Responses,
        );
        let model = Model::new("gpt-5", "openai-responses");
        let events: Vec<_> = provider
            .stream(
                &model,
                &[LlmMessage::user("hi")],
                &[],
                &RequestOptions::default(),
                CancellationToken::new(),
            )
            .filter_map(|event| async move { event.ok() })
            .collect()
            .await;
        server.await.unwrap();

        let text: String = events
            .iter()
            .filter_map(|event| match event {
                crate::StreamEvent::ContentBlockDelta {
                    delta: crate::ContentDelta::Text { text },
                    ..
                } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "hello");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, crate::StreamEvent::Usage(_)))
        );
        assert_eq!(events.last(), Some(&crate::StreamEvent::MessageStop));
    }

    const SSE_TEXT: &str =
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n";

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
                let mut request = [0u8; 4096];
                let _ = socket.read(&mut request).await;
                seen.push(String::from_utf8_lossy(&request).into_owned());
                let reason = match status {
                    200 => "OK",
                    400 => "Bad Request",
                    401 => "Unauthorized",
                    403 => "Forbidden",
                    429 => "Too Many Requests",
                    500 => "Internal Server Error",
                    503 => "Service Unavailable",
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
        (format!("http://{addr}/v1"), handle)
    }

    /// 消费一次流式请求，返回全部结果。
    async fn collect_stream(
        provider: &OpenAiProvider,
        cancel: CancellationToken,
    ) -> Vec<Result<crate::StreamEvent>> {
        let model = Model::new("m", "openai");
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
    async fn retries_on_429_respecting_retry_after() {
        let (url, server) =
            mock_server(vec![(429, "rate limited", Some(0)), (200, SSE_TEXT, None)]).await;
        let provider = OpenAiProvider::new(url, "key").with_max_retries(2);
        let events = collect_stream(&provider, CancellationToken::new()).await;
        assert_eq!(server.await.unwrap().len(), 2);
        assert!(
            events.iter().any(|event| matches!(
                event,
                Ok(crate::StreamEvent::ContentBlockDelta {
                    delta: crate::ContentDelta::Text { text }, ..
                }) if text == "hi"
            )),
            "events: {events:?}"
        );
    }

    #[tokio::test]
    async fn retries_on_consecutive_server_errors() {
        let (url, server) = mock_server(vec![
            (503, "busy", Some(0)),
            (503, "busy", Some(0)),
            (200, SSE_TEXT, None),
        ])
        .await;
        let provider = OpenAiProvider::new(url, "key").with_max_retries(2);
        let events = collect_stream(&provider, CancellationToken::new()).await;
        assert_eq!(server.await.unwrap().len(), 3);
        assert!(events.iter().all(|event| event.is_ok()));
    }

    #[tokio::test]
    async fn stops_after_retry_budget_exhausted() {
        let (url, server) = mock_server(vec![
            (500, "boom", Some(0)),
            (500, "boom", Some(0)),
            (500, "boom", Some(0)),
        ])
        .await;
        let provider = OpenAiProvider::new(url, "key").with_max_retries(2);
        let events = collect_stream(&provider, CancellationToken::new()).await;
        assert_eq!(server.await.unwrap().len(), 3);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Err(Error::Api { status: 500, .. })))
        );
    }

    #[tokio::test]
    async fn does_not_retry_auth_or_client_errors() {
        for status in [401, 403, 400] {
            let (url, server) = mock_server(vec![(status, "bad", None)]).await;
            let provider = OpenAiProvider::new(url, "key").with_max_retries(3);
            let events = collect_stream(&provider, CancellationToken::new()).await;
            assert_eq!(server.await.unwrap().len(), 1, "status {status}");
            assert!(events.iter().any(|event| event.is_err()));
        }
    }

    #[tokio::test]
    async fn fallback_precedes_retry_and_ignores_retry_after() {
        let (url, server) = mock_server(vec![
            (
                400,
                "Unrecognized request argument supplied: max_completion_tokens",
                Some(5),
            ),
            (503, "busy", Some(0)),
            (200, SSE_TEXT, None),
        ])
        .await;
        let provider = OpenAiProvider::new(url, "key").with_max_retries(2);
        let events = tokio::time::timeout(
            Duration::from_secs(2),
            collect_stream(&provider, CancellationToken::new()),
        )
        .await
        .expect("fallback must not wait on Retry-After");
        let seen = server.await.unwrap();
        assert_eq!(seen.len(), 3);
        assert!(seen[0].contains("max_completion_tokens"));
        assert!(seen[1].contains("\"max_tokens\"") && !seen[1].contains("max_completion_tokens"));
        assert!(events.iter().all(|event| event.is_ok()));
    }

    #[tokio::test]
    async fn retries_when_error_body_is_empty() {
        let (url, server) = mock_server(vec![(500, "", Some(0)), (200, SSE_TEXT, None)]).await;
        let provider = OpenAiProvider::new(url, "key").with_max_retries(2);
        let events = collect_stream(&provider, CancellationToken::new()).await;
        assert_eq!(server.await.unwrap().len(), 2);
        assert!(events.iter().all(|event| event.is_ok()));
    }

    #[tokio::test]
    async fn max_retries_zero_disables_retry() {
        let (url, server) = mock_server(vec![(500, "boom", Some(0))]).await;
        let provider = OpenAiProvider::new(url, "key").with_max_retries(0);
        let events = collect_stream(&provider, CancellationToken::new()).await;
        assert_eq!(server.await.unwrap().len(), 1);
        assert!(events.iter().any(|event| event.is_err()));
    }

    #[test]
    fn clone_preserves_max_retries() {
        let provider = OpenAiProvider::new("http://x", "key").with_max_retries(7);
        assert_eq!(provider.clone().max_retries(), 7);
    }

    #[tokio::test]
    async fn cancel_during_backoff_stops_retrying() {
        let (url, server) = mock_server(vec![(500, "boom", Some(30))]).await;
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            let provider = OpenAiProvider::new(url, "key").with_max_retries(3);
            collect_stream(&provider, task_cancel).await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
        let events = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("cancel must interrupt backoff")
            .unwrap();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Err(Error::Cancelled)))
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn timeout_is_not_retried() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let server_count = Arc::clone(&accepted);
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            server_count.fetch_add(1, Ordering::SeqCst);
            // 接受连接但不回响应，保持足够久以触发客户端超时。
            tokio::time::sleep(Duration::from_millis(1200)).await;
            drop(socket);
        });
        let provider =
            OpenAiProvider::with_timeout(format!("http://{addr}/v1"), "key", 1).with_max_retries(3);
        let events = collect_stream(&provider, CancellationToken::new()).await;
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Err(Error::Http(source)) if source.is_timeout()))
        );
        server.await.unwrap();
    }
}
