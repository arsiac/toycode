//! 端到端验证：真实 HTTP 请求 + SSE 流式响应 -> 统一事件流。

use futures::StreamExt;
use tc_ai::{
    ContentDelta, LlmMessage, Model, OpenAiProvider, Provider, RequestOptions, StreamEvent, Usage,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn streams_text_and_usage_over_http() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();

    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 4096];
        let _ = socket.read(&mut request).await.unwrap();

        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"strea\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"med\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":2}}\n\n",
            "data: [DONE]\n\n",
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
    });

    let provider = OpenAiProvider::new(format!("http://{address}/v1"), "test-key");
    let model = Model::new("test-model", "openai");
    let messages = vec![LlmMessage::user("hi")];
    let options = RequestOptions::default();

    let events: Vec<StreamEvent> = provider
        .stream(&model, &messages, &[], &options, CancellationToken::new())
        .map(|event| event.expect("stream request ok"))
        .collect()
        .await;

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
    assert_eq!(text, "streamed");

    let usage = events.iter().find_map(|event| match event {
        StreamEvent::Usage(usage) => Some(*usage),
        _ => None,
    });
    assert_eq!(
        usage,
        Some(Usage {
            input_tokens: 9,
            output_tokens: 2,
            ..Usage::default()
        })
    );
    assert_eq!(events.last(), Some(&StreamEvent::MessageStop));
}

#[tokio::test]
async fn model_max_output_tokens_reaches_http_request() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 4096];
        let _ = socket.read(&mut request).await.unwrap();
        let text = String::from_utf8_lossy(&request);
        assert!(
            text.contains("\"max_completion_tokens\":12345"),
            "request body: {text}"
        );
        let body = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
        );
        let _ = socket.write_all(response.as_bytes()).await;
    });

    let provider = OpenAiProvider::new(format!("http://{address}/v1"), "test-key");
    let mut model = Model::new("test-model", "openai");
    model.max_output_tokens = 12345;
    let events: Vec<_> = provider
        .stream(
            &model,
            &[LlmMessage::user("hi")],
            &[],
            &RequestOptions::default(),
            CancellationToken::new(),
        )
        .map(|event| event.expect("stream request ok"))
        .collect()
        .await;
    server.await.unwrap();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, StreamEvent::MessageStart { .. }))
    );
}
