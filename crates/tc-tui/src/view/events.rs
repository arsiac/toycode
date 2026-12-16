// Agent 事件到视图状态的折算。

use tc_core::{AgentEndReason, StopNotice, stop_notice_text};

use super::*;

impl ViewState {
    /// 消费一个事件并更新状态。
    pub fn apply_event(&mut self, event: AgentEvent) {
        // 正文增量写入脱离缓存的 pending，无需失效；思考增量写入缓存内的 Entry::Thinking，必须失效。
        let invalidates = match &event {
            AgentEvent::MessageUpdate { thinking, .. } => *thinking,
            AgentEvent::MessageEnd { .. }
            | AgentEvent::ToolExecutionStart { .. }
            | AgentEvent::ToolExecutionUpdate { .. }
            | AgentEvent::ToolExecutionEnd { .. } => true,
            _ => false,
        };
        if invalidates {
            self.invalidate_history();
        }
        match event {
            AgentEvent::AgentStart => {
                self.status = "working".to_owned();
                // 与 TurnStart 同属 events 通道且先发，重置不会覆盖新轮次。
                self.turn_index = 0;
            }
            AgentEvent::TurnStart { index } => {
                self.status = format!("turn {index}");
                self.turn_index = index;
            }
            AgentEvent::MessageStart { .. } => {}
            AgentEvent::MessageUpdate { text, thinking } => {
                if thinking {
                    if let Some(Entry::Thinking { text: target, .. }) = self.entries.last_mut() {
                        target.push_str(&text);
                    } else {
                        self.entries.push(Entry::Thinking {
                            text,
                            expanded: self.show_thinking,
                        });
                    }
                } else {
                    self.pending.push_str(&text);
                }
            }
            AgentEvent::MessageEnd { content, usage, .. } => {
                let text: String = content
                    .into_iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text),
                        _ => None,
                    })
                    .collect();
                if !text.trim().is_empty() {
                    self.entries.push(Entry::Assistant(text));
                }
                self.pending.clear();
                self.usage = usage;
            }
            AgentEvent::ToolExecutionStart {
                id,
                name,
                arguments,
            } => self.entries.push(Entry::Tool {
                id,
                name,
                arguments,
                output: String::new(),
                is_error: false,
                finished: false,
                started_at: Some(Instant::now()),
                duration_ms: None,
                expanded: false,
                details: Value::Null,
            }),
            AgentEvent::ToolExecutionUpdate { id, output, .. } => {
                if let Some(Entry::Tool { output: target, .. }) = self.find_tool(&id) {
                    target.push_str(&output);
                }
            }
            AgentEvent::ToolExecutionEnd { id, result, .. } => {
                if let Some(Entry::Tool {
                    output,
                    is_error,
                    finished,
                    started_at,
                    duration_ms,
                    details,
                    ..
                }) = self.find_tool(&id)
                {
                    *output = result.content;
                    *is_error = result.is_error;
                    *finished = true;
                    *duration_ms = started_at.map(|start| start.elapsed().as_millis() as u64);
                    *details = result.details.clone();
                }
            }
            AgentEvent::TurnEnd { .. } => {}
            AgentEvent::AgentEnd { reason } => {
                self.status = match reason {
                    AgentEndReason::MaxTurns => "stopped at turn limit".to_owned(),
                    _ => format!("ended: {reason:?}"),
                }
            }
            AgentEvent::AgentBeforeSettle => {}
            AgentEvent::AgentSettled => self.status.clear(),
            AgentEvent::Compacted { summary } => {
                info!(chars = summary.chars().count(), "session compacted");
            }
            AgentEvent::SessionSaved { path } if !path.is_empty() => {
                info!(path = %path, "session saved");
            }
            AgentEvent::SessionSaved { .. } => {}
            // 模型切换已由 model.rs 的 log_model_switched 记录，此处静默避免重复。
            AgentEvent::ModelSwitched { .. } => {}
            AgentEvent::SessionForked {
                parent_id,
                child_id,
                ..
            } => {
                info!(%child_id, %parent_id, "session forked");
            }
            AgentEvent::TurnLimitReached {
                turns_executed,
                max_turns,
            } => {
                let notice = StopNotice::TurnLimit {
                    turns_executed,
                    max_turns,
                };
                self.push_error(format!(
                    "{} Continue with a new message or run /compact.",
                    stop_notice_text(&notice)
                ));
            }
            AgentEvent::ContextLimitFailed { reason } => self.push_error(reason),
            AgentEvent::CompactionFailed { reason } => self.push_error(reason),
        }
    }
}
