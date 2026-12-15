// 后台压缩摘要的生成与回写。

use std::sync::RwLock;

use super::*;

/// 后台生成压缩摘要：只拿会话快照，不持有 `&mut session`。
pub(super) fn spawn_compact<P: tc_ai::Provider + Clone + 'static>(
    provider: &P,
    model: &Model,
    session: &Session,
    cancel: CancellationToken,
    result_tx: mpsc::UnboundedSender<Result<String, String>>,
) {
    let snapshot = session.context();
    let previous = find_previous_summary(session);
    let provider = provider.clone();
    let model = model.clone();
    tokio::spawn(async move {
        let result =
            crate::compact::compact(&provider, &model, &snapshot, previous.as_deref(), cancel)
                .await
                .map_err(|error| error.to_string());
        let _ = result_tx.send(result);
    });
}

/// 在主线程把后台摘要写回会话并广播事件。
pub(super) fn apply_compact_summary(
    result: Result<String, String>,
    session: &mut Session,
    manager: &mut SessionManager,
    events: &mpsc::UnboundedSender<AgentEvent>,
    hint: &mpsc::UnboundedSender<String>,
    guard: &mut CompactionGuard,
    summary_lock: &Arc<RwLock<Option<AgentMessage>>>,
) {
    match result {
        Ok(summary) => {
            let stored = format!("{}{summary}", crate::compact::SUMMARY_PREFIX);
            session.append(AgentMessage::system(stored.clone()));
            // 刷新摘要 RwLock，使 transform 与硬阈值重估使用新摘要。
            *summary_lock.write().expect("summary lock poisoned") =
                Some(AgentMessage::system(stored));
            guard.last_compacted_len = session.context().len();
            let _ = events.send(AgentEvent::Compacted {
                summary: summary.clone(),
            });
            match manager.save(session) {
                Ok(()) => {
                    let path = manager
                        .current_path()
                        .map(|path| path.display().to_string())
                        .unwrap_or_default();
                    let _ = events.send(AgentEvent::SessionSaved { path });
                    let _ = hint.send("Compaction summary saved".to_owned());
                }
                Err(error) => {
                    error!(reason = %error, "compaction failed");
                    let _ = events.send(AgentEvent::CompactionFailed {
                        reason: error.to_string(),
                    });
                    let _ = hint.send(format!("Failed to save compaction: {error}"));
                }
            }
        }
        Err(error) => {
            error!(reason = %error, "compaction failed");
            let _ = events.send(AgentEvent::CompactionFailed {
                reason: error.clone(),
            });
            let _ = hint.send(format!("Compaction failed: {error}"));
        }
    }
}
