// 会话恢复列表、预览与切换。

use super::*;

/// 构造会话列表及 ID 到文件路径的映射，跳过空会话与损坏文件。
pub(super) fn collect_resume_sessions(
    manager: &SessionManager,
) -> (Vec<SessionPreviewInfo>, HashMap<String, PathBuf>, String) {
    let mut sessions = Vec::new();
    let mut paths = HashMap::new();
    let mut skipped = 0usize;
    for path in manager.list().unwrap_or_default() {
        let Some(id) = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
        else {
            skipped += 1;
            continue;
        };
        match Session::load_from(&path) {
            Ok(session) if !session.is_empty() => {
                sessions.push(SessionPreviewInfo {
                    id: id.clone(),
                    last_activity_ms: session.last_activity_ms(),
                    message_count: session.message_count(),
                    tool_count: session.tool_call_count(),
                });
                paths.insert(id, path);
            }
            Ok(_) => {}
            Err(error) => {
                error!(error = %error, path = %path.display(), "failed to load session for resume");
                skipped += 1;
            }
        }
    }
    let status = if skipped > 0 {
        format!("{skipped} session(s) skipped")
    } else {
        String::new()
    };
    (sessions, paths, status)
}

/// 读取指定会话的真实历史消息，作为抽屉左侧的正常历史预览。
pub(super) fn resume_preview_messages(
    paths: &HashMap<String, PathBuf>,
    id: &str,
) -> Result<Vec<AgentMessage>, Box<dyn Error>> {
    let path = paths
        .get(id)
        .ok_or_else(|| format!("unknown session: {id}"))?;
    Ok(Session::load_from(path)?.context())
}

/// 按 ID 加载会话，切换前保存当前会话。
pub(super) fn resume_select(
    manager: &mut SessionManager,
    session: &Session,
    paths: &HashMap<String, PathBuf>,
    id: &str,
) -> Result<Session, Box<dyn Error>> {
    let path = paths
        .get(id)
        .ok_or_else(|| format!("unknown session: {id}"))?;
    manager.save(session)?;
    Ok(manager.open(path)?)
}
