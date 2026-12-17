//! 压缩：用 Provider 生成交接摘要，供上下文投影替换旧消息段。

use futures::StreamExt;
use tc_ai::{
    CacheRetention, ContentDelta, Error, LlmMessage, Model, Provider, RequestOptions, StreamEvent,
};
use tc_core::{AgentMessage, convert_to_llm};
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// 压缩摘要在会话中的文本前缀。
pub const SUMMARY_PREFIX: &str = "[compaction] ";

/// 取消息中的摘要文本；非摘要消息返回 None。
pub fn summary_text(message: &AgentMessage) -> Option<&str> {
    match message {
        AgentMessage::System { text } => text.strip_prefix(SUMMARY_PREFIX),
        _ => None,
    }
}

/// 判断消息是否为压缩摘要。
pub fn is_summary_message(message: &AgentMessage) -> bool {
    summary_text(message).is_some()
}

/// 摘要器系统提示词：限定只做摘要，不继续对话。
pub const SUMMARIZATION_SYSTEM_PROMPT: &str = "You are a summarizer, not an assistant. Do not continue the conversation or answer the user's request. Output only the handoff summary.";

/// 首次摘要提示词：定义交接结构。
pub const SUMMARIZATION_PROMPT: &str = "Summarize the conversation so another agent can continue without re-reading it. Preserve exact file paths, function names, and error messages. Use exactly these sections:\n\n## Goal\n## Constraints & Preferences\n## Progress (Done / In Progress / Blocked)\n## Key Decisions\n## Next Steps\n## Critical Context";

/// 已有摘要时的更新提示词。
pub const SUMMARIZATION_UPDATE_PROMPT: &str = "Merge the previous summary with the new conversation. Keep still-relevant facts, drop resolved items, and preserve exact file paths, function names, and error messages. Use exactly these sections:\n\n## Goal\n## Constraints & Preferences\n## Progress (Done / In Progress / Blocked)\n## Key Decisions\n## Next Steps\n## Critical Context";

/// 压缩错误。
#[derive(Debug, Error)]
pub enum CompactError {
    /// Provider 调用失败。
    #[error("provider error: {0}")]
    Provider(#[from] Error),
    /// 压缩被用户取消。
    #[error("compaction cancelled")]
    Cancelled,
}

/// 调用 Provider 生成交接摘要。
pub async fn compact(
    provider: &dyn Provider,
    model: &Model,
    messages: &[AgentMessage],
    previous: Option<&str>,
    cancel: CancellationToken,
) -> Result<String, CompactError> {
    debug!(
        model = %model.id,
        messages = messages.len(),
        update = previous.is_some(),
        "compaction started"
    );
    let instruction_text = match previous {
        Some(old) => format!(
            "{SUMMARIZATION_UPDATE_PROMPT}\n\n<previous-summary>\n{old}\n</previous-summary>"
        ),
        None => SUMMARIZATION_PROMPT.to_owned(),
    };

    let mut llm_messages = vec![
        LlmMessage::system(SUMMARIZATION_SYSTEM_PROMPT),
        LlmMessage::user(instruction_text),
    ];
    llm_messages.extend(convert_to_llm(messages));

    // 压缩前缀每轮内容不同且一次性使用，写缓存是纯浪费，还可能挤占真实会话条目。
    let request_options = RequestOptions {
        cache_retention: CacheRetention::None,
        session_id: None,
        ..Default::default()
    };
    let mut stream =
        Box::pin(provider.stream(model, &llm_messages, &[], &request_options, cancel.clone()));
    let mut summary = String::new();
    loop {
        if cancel.is_cancelled() {
            return Err(CompactError::Cancelled);
        }
        let Some(event) = stream.next().await else {
            break;
        };
        let event = event?;
        if let StreamEvent::ContentBlockDelta {
            delta: ContentDelta::Text { text },
            ..
        } = event
        {
            summary.push_str(&text);
        }
    }
    debug!(
        chars = summary.chars().count(),
        "compaction summary generated"
    );
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use std::sync::RwLock;

    use super::*;
    use tc_ai::{ContentBlock, EventStream, ToolSpec};

    #[derive(Default)]
    struct FakeProvider {
        events: Vec<StreamEvent>,
        seen: RwLock<Vec<Vec<LlmMessage>>>,
    }

    impl FakeProvider {
        fn new(events: Vec<StreamEvent>) -> Self {
            Self {
                events,
                seen: RwLock::new(Vec::new()),
            }
        }
    }

    impl Provider for FakeProvider {
        fn id(&self) -> &str {
            "fake"
        }

        fn stream<'a>(
            &'a self,
            _model: &'a Model,
            messages: &'a [LlmMessage],
            _tools: &'a [ToolSpec],
            _options: &'a RequestOptions,
            _cancel: CancellationToken,
        ) -> EventStream<'a> {
            self.seen
                .write()
                .expect("seen lock poisoned")
                .push(messages.to_vec());
            Box::pin(futures::stream::iter(
                self.events.clone().into_iter().map(Ok),
            ))
        }
    }

    fn llm_text(messages: &[LlmMessage]) -> String {
        messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn text_delta(text: &str) -> StreamEvent {
        StreamEvent::ContentBlockDelta {
            index: 0,
            delta: ContentDelta::Text {
                text: text.to_owned(),
            },
        }
    }

    #[tokio::test]
    async fn builds_summary_from_text_deltas() {
        let provider = FakeProvider::new(vec![
            text_delta("## Goal\n"),
            text_delta("Ship feature"),
            StreamEvent::MessageStop,
        ]);
        let summary = compact(
            &provider,
            &Model::new("m", "fake"),
            &[],
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(summary, "## Goal\nShip feature");
        let seen = provider.seen.read().expect("seen lock poisoned");
        let prompt = llm_text(&seen[0]);
        assert!(!prompt.contains("<previous-summary>"));
        assert!(prompt.contains("## Next Steps"));
    }

    #[tokio::test]
    async fn update_includes_previous_summary() {
        let provider = FakeProvider::new(vec![text_delta("merged")]);
        let messages = vec![AgentMessage::user("new turn")];
        let summary = compact(
            &provider,
            &Model::new("m", "fake"),
            &messages,
            Some("old summary"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(summary, "merged");
        let seen = provider.seen.read().expect("seen lock poisoned");
        let prompt = llm_text(&seen[0]);
        assert!(prompt.contains("<previous-summary>\nold summary\n</previous-summary>"));
        assert!(prompt.contains("Merge the previous summary"));
        assert!(prompt.contains("new turn"));
    }

    #[test]
    fn prompts_require_handoff_sections() {
        assert!(SUMMARIZATION_PROMPT.contains("## Next Steps"));
        assert!(SUMMARIZATION_SYSTEM_PROMPT.contains("summarizer"));
        assert!(SUMMARIZATION_UPDATE_PROMPT.contains("## Critical Context"));
    }
}
