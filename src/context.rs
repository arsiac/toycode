//! 上下文投影：token 估算与调用前的消息变换。

use std::sync::{Arc, RwLock};

use tc_ai::ContentBlock;
use tc_core::{AgentMessage, ContextTransform};

use crate::compact::is_summary_message;

/// 默认保留的 token 余量。
pub const DEFAULT_RESERVE_TOKENS: u64 = 16_384;

/// 图片按固定 token 估算。
const IMAGE_TOKENS: u64 = 1_200;

/// 摘要之后保留的最近消息条数。
const RECENT_DETAILS: usize = 6;

/// 估算消息序列占用的 token 数：以最近一次上报用量的 assistant 为锚点，其后按字符估算。
pub fn estimate_tokens(messages: &[AgentMessage]) -> u64 {
    let anchor = messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, message)| match message {
            AgentMessage::Assistant { usage, .. } if usage.total() > 0 => Some((index, *usage)),
            _ => None,
        });
    if let Some((index, usage)) = anchor {
        return usage.total() + estimate_chars(&messages[index + 1..]);
    }
    estimate_chars(messages)
}

fn estimate_chars(messages: &[AgentMessage]) -> u64 {
    messages.iter().map(estimate_message).sum()
}

fn estimate_message(message: &AgentMessage) -> u64 {
    match message {
        AgentMessage::System { text } | AgentMessage::User { text } => {
            ceil_div4(text.chars().count() as u64)
        }
        AgentMessage::Assistant { content, .. } => estimate_content(content),
        AgentMessage::ToolResult { content, .. } => ceil_div4(content.chars().count() as u64),
    }
}

fn estimate_content(content: &[ContentBlock]) -> u64 {
    content
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => ceil_div4(text.chars().count() as u64),
            ContentBlock::Thinking { thinking, .. } => ceil_div4(thinking.chars().count() as u64),
            ContentBlock::Image { .. } => IMAGE_TOKENS,
            ContentBlock::ToolCall { arguments, .. } => {
                ceil_div4(arguments.to_string().len() as u64)
            }
        })
        .sum()
}

fn ceil_div4(count: u64) -> u64 {
    count.div_ceil(4)
}

/// 判断 token 占用是否触及压缩阈值。
pub fn needs_compaction(tokens: u64, context_window: u32, reserve_tokens: u64) -> bool {
    tokens > (context_window as u64).saturating_sub(reserve_tokens)
}

/// 构造上下文变换：常驻层置顶，摘要替代旧历史，窗口只裁历史段。
pub fn transform_with_layers(
    summary: Arc<RwLock<Option<AgentMessage>>>,
    layers: Vec<AgentMessage>,
) -> ContextTransform {
    Arc::new(move |messages| {
        let guard = summary.read().expect("summary lock poisoned");
        let mut projected = layers.clone();
        match guard.as_ref() {
            None => projected.extend_from_slice(messages),
            Some(summary) => {
                let filtered: Vec<AgentMessage> = messages
                    .iter()
                    .filter(|message| !is_summary_message(message))
                    .cloned()
                    .collect();
                let keep_from = filtered.len().saturating_sub(RECENT_DETAILS);
                projected.push(summary.clone());
                projected.extend_from_slice(&filtered[keep_from..]);
            }
        }
        projected
    })
}

/// 构造仅含摘要的上下文变换。
pub fn transform_with_summary(summary: Arc<RwLock<Option<AgentMessage>>>) -> ContextTransform {
    transform_with_layers(summary, Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tc_ai::{StopReason, Usage};

    #[test]
    fn estimate_uses_char_div_four() {
        let messages = vec![AgentMessage::user("a".repeat(100))];
        assert_eq!(estimate_tokens(&messages), 25);
    }

    #[test]
    fn estimate_counts_image_fixed() {
        let messages = vec![AgentMessage::Assistant {
            content: vec![ContentBlock::Image {
                data: "x".to_owned(),
                mime_type: "image/png".to_owned(),
            }],
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
        }];
        assert_eq!(estimate_tokens(&messages), IMAGE_TOKENS);
    }

    #[test]
    fn estimate_prefers_recent_usage() {
        let usage = Usage {
            input_tokens: 100,
            output_tokens: 50,
            ..Usage::default()
        };
        let messages = vec![
            AgentMessage::user("old"),
            AgentMessage::Assistant {
                content: vec![],
                usage,
                stop_reason: StopReason::Stop,
            },
            AgentMessage::user("abcdefghijkl"),
        ];
        assert_eq!(estimate_tokens(&messages), 153);
    }

    #[test]
    fn estimate_anchors_on_last_nonzero_usage() {
        let usage = Usage {
            input_tokens: 100,
            output_tokens: 50,
            ..Usage::default()
        };
        let messages = vec![
            AgentMessage::Assistant {
                content: vec![],
                usage,
                stop_reason: StopReason::Stop,
            },
            AgentMessage::Assistant {
                content: vec![ContentBlock::Text {
                    text: "abcd".to_owned(),
                }],
                usage: Usage::default(),
                stop_reason: StopReason::Length,
            },
            AgentMessage::user("efgh"),
        ];
        assert_eq!(estimate_tokens(&messages), 152);
    }

    #[test]
    fn transform_keeps_summary_and_recent() {
        let summary = Arc::new(RwLock::new(Some(AgentMessage::system("summary"))));
        let transform = transform_with_summary(summary);
        let messages: Vec<AgentMessage> = (0..10)
            .map(|index| AgentMessage::user(format!("m{index}")))
            .collect();
        let projected = transform(&messages);
        assert_eq!(projected[0], AgentMessage::system("summary"));
        assert_eq!(projected.len(), RECENT_DETAILS + 1);
    }

    #[test]
    fn transform_without_summary_keeps_all() {
        let summary = Arc::new(RwLock::new(None));
        let transform = transform_with_summary(summary);
        let messages = vec![AgentMessage::user("a"), AgentMessage::user("b")];
        assert_eq!(transform(&messages), messages);
    }

    #[test]
    fn transform_excludes_stored_summary() {
        use crate::compact::SUMMARY_PREFIX;

        let stored = AgentMessage::system(format!("{SUMMARY_PREFIX}old"));
        let transform = transform_with_summary(Arc::new(RwLock::new(Some(stored.clone()))));
        let messages = vec![
            AgentMessage::user("a"),
            stored.clone(),
            AgentMessage::user("b"),
        ];
        let projected = transform(&messages);
        assert_eq!(projected[0], stored);
        assert_eq!(
            projected
                .iter()
                .filter(|message| is_summary_message(message))
                .count(),
            1
        );
    }

    #[test]
    fn transform_keeps_layers_with_summary() {
        let summary = Arc::new(RwLock::new(Some(AgentMessage::system("summary"))));
        let transform = transform_with_layers(summary, vec![AgentMessage::system("base")]);
        let messages: Vec<AgentMessage> = (0..10)
            .map(|index| AgentMessage::user(format!("m{index}")))
            .collect();
        let projected = transform(&messages);
        assert_eq!(projected[0], AgentMessage::system("base"));
        assert_eq!(projected[1], AgentMessage::system("summary"));
        assert_eq!(projected.len(), RECENT_DETAILS + 2);
    }

    #[test]
    fn transform_keeps_layers_without_summary() {
        let summary = Arc::new(RwLock::new(None));
        let transform = transform_with_layers(summary, vec![AgentMessage::system("base")]);
        let messages = vec![AgentMessage::user("a"), AgentMessage::user("b")];
        let projected = transform(&messages);
        assert_eq!(projected[0], AgentMessage::system("base"));
        assert_eq!(&projected[1..], messages.as_slice());
    }

    #[test]
    fn transform_does_not_mutate_messages() {
        let summary = Arc::new(RwLock::new(Some(AgentMessage::system("summary"))));
        let transform = transform_with_layers(summary, vec![AgentMessage::system("base")]);
        let messages = vec![AgentMessage::user("a"), AgentMessage::user("b")];
        let projected = transform(&messages);
        assert_eq!(projected.len(), 4);
        assert_eq!(messages, vec![AgentMessage::user("a"), AgentMessage::user("b")]);
    }

    #[test]
    fn compaction_threshold() {
        assert!(needs_compaction(120_000, 128_000, DEFAULT_RESERVE_TOKENS));
        assert!(!needs_compaction(100_000, 128_000, DEFAULT_RESERVE_TOKENS));
    }
}
