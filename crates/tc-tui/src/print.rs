//! 非交互输出：文本渲染与 JSONL 事件流。

use std::io;
use std::io::Write;

use tc_core::model::Usage;
use tc_core::{AgentEvent, StopNotice, stop_notice_text};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

/// 文本模式：正文写 stdout，诊断写 stderr。
pub async fn print_text_events(events: &mut mpsc::UnboundedReceiver<AgentEvent>) -> io::Result<()> {
    let mut usage = Usage::default();
    while let Some(event) = events.recv().await {
        match event {
            AgentEvent::AgentStart => eprintln!("[agent] start"),
            AgentEvent::TurnStart { index } => eprintln!("\n[turn {index}]"),
            AgentEvent::MessageUpdate { text, thinking } => {
                if thinking {
                    eprint!("[thinking] {text}");
                } else {
                    print!("{text}");
                    io::stdout().flush()?;
                }
            }
            AgentEvent::MessageEnd {
                usage: message_usage,
                ..
            } => usage = message_usage,
            AgentEvent::ToolExecutionStart {
                id,
                name,
                arguments,
            } => eprintln!("\n[tool {id}] {name} {arguments}"),
            AgentEvent::ToolExecutionEnd { id, result, .. } => {
                if result.is_error {
                    eprintln!("[tool {id}] error: {}", result.content);
                } else {
                    eprintln!("[tool {id}] ok: {}", result.content);
                }
            }
            AgentEvent::TurnEnd { stop_reason } => eprintln!("[turn end: {stop_reason:?}]"),
            AgentEvent::AgentEnd { reason } => eprintln!("[agent] end: {reason:?}"),
            AgentEvent::TurnLimitReached {
                turns_executed,
                max_turns,
            } => {
                let notice = StopNotice::TurnLimit {
                    turns_executed,
                    max_turns,
                };
                eprintln!(
                    "[warning] {} Continue with a new message or run /compact.",
                    stop_notice_text(&notice)
                );
            }
            AgentEvent::ContextLimitFailed { reason } => eprintln!("[error] {reason}"),
            AgentEvent::CompactionFailed { reason } => eprintln!("[error] {reason}"),
            AgentEvent::AgentSettled => {
                eprintln!(
                    "\n[usage] input={} output={} cache_read={} cache_write={} total={}",
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.cache_read_tokens,
                    usage.cache_write_tokens,
                    usage.total()
                );
            }
            _ => {}
        }
    }
    Ok(())
}

/// JSON 模式：每个事件序列化为一行，写到 stdout。
pub async fn print_json_events(events: &mut mpsc::UnboundedReceiver<AgentEvent>) -> io::Result<()> {
    let mut stdout = tokio::io::stdout();
    while let Some(event) = events.recv().await {
        let line = serde_json::to_string(&event).map_err(io::Error::other)?;
        stdout.write_all(line.as_bytes()).await?;
        stdout.write_all(b"\n").await?;
        stdout.flush().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tc_core::AgentEndReason;

    use super::*;

    #[test]
    fn events_serialize_to_single_line() {
        let event = AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        };
        let line = serde_json::to_string(&event).unwrap();
        assert!(!line.contains('\n'));
        assert!(line.contains("Completed"));
    }
}
