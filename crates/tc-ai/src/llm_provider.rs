//! 统一 Provider 包装：屏蔽 OpenAI / Anthropic 等具体实现。

use tokio_util::sync::CancellationToken;

use crate::anthropic::AnthropicProvider;
use crate::openai::OpenAiProvider;
use crate::provider::{DiscoveredModel, EventStream, Model, Provider, RequestOptions};
use crate::{LlmMessage, Result, ToolSpec};

/// 统一 Provider 包装，agent 层持有它即可透明切换协议。
#[derive(Debug, Clone)]
pub enum LlmProvider {
    /// OpenAI 兼容协议（completions / responses）。
    OpenAi(OpenAiProvider),
    /// Anthropic Messages 协议。
    Anthropic(AnthropicProvider),
}

impl LlmProvider {
    /// 请求失败后的最大重试次数，两实现语义一致。
    pub fn max_retries(&self) -> u32 {
        match self {
            LlmProvider::OpenAi(provider) => provider.max_retries(),
            LlmProvider::Anthropic(provider) => provider.max_retries(),
        }
    }

    /// 从各家 `/models` 端点发现模型，鉴权头由具体实现决定。
    pub async fn fetch_models(&self) -> Result<Vec<DiscoveredModel>> {
        match self {
            LlmProvider::OpenAi(provider) => provider.fetch_models().await,
            LlmProvider::Anthropic(provider) => provider.fetch_models().await,
        }
    }
}

impl Provider for LlmProvider {
    fn id(&self) -> &str {
        match self {
            LlmProvider::OpenAi(provider) => provider.id(),
            LlmProvider::Anthropic(provider) => provider.id(),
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
        match self {
            LlmProvider::OpenAi(provider) => {
                provider.stream(model, messages, tools, options, cancel)
            }
            LlmProvider::Anthropic(provider) => {
                provider.stream(model, messages, tools, options, cancel)
            }
        }
    }
}

impl From<OpenAiProvider> for LlmProvider {
    fn from(provider: OpenAiProvider) -> Self {
        LlmProvider::OpenAi(provider)
    }
}

impl From<AnthropicProvider> for LlmProvider {
    fn from(provider: AnthropicProvider) -> Self {
        LlmProvider::Anthropic(provider)
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use tokio_util::sync::CancellationToken;

    use super::*;

    /// 最小 SSE 响应，仅供假 server 返回。
    const OPENAI_SSE: &str =
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n";

    /// 返回一个 OpenAI 风格 SSE 假 server 的地址与请求记录句柄。
    async fn spawn_openai_server() -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await;
            let first_line = String::from_utf8_lossy(&request)
                .lines()
                .next()
                .unwrap_or_default()
                .to_owned();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{OPENAI_SSE}",
                OPENAI_SSE.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            first_line
        });
        (format!("http://{addr}/v1"), handle)
    }

    /// 消费一次流式请求，返回全部结果。
    async fn collect(provider: &LlmProvider) -> Vec<Result<crate::StreamEvent>> {
        let model = Model::new("m", "openai");
        provider
            .stream(
                &model,
                &[LlmMessage::user("hi")],
                &[],
                &RequestOptions::default(),
                CancellationToken::new(),
            )
            .collect()
            .await
    }

    #[test]
    fn from_constructs_wrapped_variants() {
        let openai = LlmProvider::from(OpenAiProvider::new("http://x", "k"));
        let anthropic = LlmProvider::from(AnthropicProvider::new("http://x", "k"));
        assert!(matches!(openai, LlmProvider::OpenAi(_)));
        assert!(matches!(anthropic, LlmProvider::Anthropic(_)));
    }

    #[test]
    fn ids_delegate_to_variants() {
        let openai = LlmProvider::from(OpenAiProvider::with_timeout_and_protocol(
            "http://x",
            "k",
            300,
            crate::openai::OpenAiProtocol::Responses,
        ));
        let anthropic = LlmProvider::from(AnthropicProvider::new("http://x", "k"));
        assert_eq!(Provider::id(&openai), "openai-responses");
        assert_eq!(Provider::id(&anthropic), "anthropic");
    }

    #[test]
    fn max_retries_delegate_to_variants() {
        let openai = LlmProvider::from(OpenAiProvider::new("http://x", "k").with_max_retries(5));
        let anthropic =
            LlmProvider::from(AnthropicProvider::new("http://x", "k").with_max_retries(9));
        assert_eq!(openai.max_retries(), 5);
        assert_eq!(anthropic.max_retries(), 9);
    }

    #[tokio::test]
    async fn stream_delegates_to_openai_variant() {
        let (url, server) = spawn_openai_server().await;
        let provider = LlmProvider::from(OpenAiProvider::new(url, "k"));
        let events = collect(&provider).await;
        let first_line = server.await.unwrap();
        assert!(
            first_line.starts_with("POST /v1/chat/completions"),
            "{first_line}"
        );
        assert!(events.iter().any(|event| matches!(
            event,
            Ok(crate::StreamEvent::ContentBlockDelta {
                delta: crate::ContentDelta::Text { text }, ..
            }) if text == "hi"
        )));
        assert!(matches!(
            events.last(),
            Some(Ok(crate::StreamEvent::MessageStop))
        ));
    }
}
