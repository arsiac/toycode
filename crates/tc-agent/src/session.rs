//! 会话：只追加的 JSONL 树，支持分支与活动路径回溯。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tc_core::AgentMessage;
use tc_core::model::ContentBlock;
use thiserror::Error;

use tc_config::{self, Env, Profile};

/// JSONL 中的一条记录。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEntry {
    /// 节点 id。
    pub id: String,
    /// 父节点 id；根节点为空。
    pub parent_id: Option<String>,
    /// 消息内容。
    pub message: AgentMessage,
    /// 写入时间（毫秒时间戳）。
    pub timestamp_ms: u64,
    /// 是否为活动叶节点；仅作元数据，消息本身仍只追加。
    #[serde(default)]
    pub is_leaf: bool,
}

/// 会话错误。
#[derive(Debug, Error)]
pub enum SessionError {
    /// 节点不存在。
    #[error("session node not found: {0}")]
    NodeNotFound(String),
    /// JSONL 解析失败。
    #[error("failed to parse session JSONL: {0}")]
    Parse(#[from] serde_json::Error),
    /// 会话中存在重复节点 id。
    #[error("duplicate session entry id: {0}")]
    DuplicateId(String),
    /// 文件读写失败。
    #[error("session io error: {0}")]
    Io(#[from] io::Error),
}

/// 只追加的会话树。
#[derive(Debug, Clone, Default)]
pub struct Session {
    entries: Vec<SessionEntry>,
    leaf: Option<String>,
}

impl Session {
    /// 创建空会话。
    pub fn new() -> Self {
        Self::default()
    }

    /// 用已有条目构造会话，优先取持久化的活动叶，旧数据回退到最后一条。
    pub fn from_entries(mut entries: Vec<SessionEntry>) -> Self {
        let leaf = entries
            .iter()
            .find(|entry| entry.is_leaf)
            .map(|entry| entry.id.clone())
            .or_else(|| entries.last().map(|entry| entry.id.clone()));
        if let Some(leaf) = &leaf
            && let Some(entry) = entries.iter_mut().find(|entry| &entry.id == leaf)
        {
            entry.is_leaf = true;
        }
        Self { entries, leaf }
    }

    /// 在活动叶节点后追加一条消息。
    pub fn append(&mut self, message: AgentMessage) -> String {
        let parent = self.leaf.clone();
        self.append_child(parent.as_deref(), message)
            .expect("leaf must be a known node")
    }

    /// 在指定父节点后追加一条消息，形成分支；未知父节点返回错误。
    pub fn append_child(
        &mut self,
        parent: Option<&str>,
        message: AgentMessage,
    ) -> Result<String, SessionError> {
        if let Some(parent) = parent {
            self.ensure_node(parent)?;
        }
        let id = new_entry_id();
        for entry in &mut self.entries {
            entry.is_leaf = false;
        }
        let entry = SessionEntry {
            id: id.clone(),
            parent_id: parent.map(str::to_owned),
            message,
            timestamp_ms: now_ms(),
            is_leaf: true,
        };
        self.entries.push(entry);
        self.leaf = Some(id.clone());
        Ok(id)
    }

    /// 切换活动叶节点。
    pub fn switch(&mut self, id: &str) -> Result<(), SessionError> {
        self.ensure_node(id)?;
        for entry in &mut self.entries {
            entry.is_leaf = entry.id == id;
        }
        self.leaf = Some(id.to_owned());
        Ok(())
    }

    /// 会话是否没有任何消息。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 当前活动叶节点。
    pub fn leaf(&self) -> Option<&str> {
        self.leaf.as_deref()
    }

    /// 全部条目。
    pub fn entries(&self) -> &[SessionEntry] {
        &self.entries
    }

    /// 活动叶节点的时间戳，缺失时回退到最后一条。
    pub fn last_activity_ms(&self) -> u64 {
        self.leaf
            .as_deref()
            .and_then(|id| self.entries.iter().find(|entry| entry.id == id))
            .or_else(|| self.entries.last())
            .map(|entry| entry.timestamp_ms)
            .unwrap_or_default()
    }

    /// 活动路径上的消息条数。
    pub fn message_count(&self) -> usize {
        self.context().len()
    }

    /// 活动路径上的工具调用次数。
    pub fn tool_call_count(&self) -> usize {
        self.context()
            .into_iter()
            .map(|message| match message {
                AgentMessage::Assistant { content, .. } => content
                    .iter()
                    .filter(|block| matches!(block, ContentBlock::ToolCall { .. }))
                    .count(),
                _ => 0,
            })
            .sum()
    }

    /// 从活动叶回溯到根，返回根在前的消息序列。
    pub fn context(&self) -> Vec<AgentMessage> {
        self.leaf
            .as_deref()
            .map(|id| self.trace(id))
            .unwrap_or_default()
    }

    /// 从指定节点回溯到根，不改变活动叶。
    pub fn context_at(&self, id: &str) -> Result<Vec<AgentMessage>, SessionError> {
        self.ensure_node(id)?;
        Ok(self.trace(id))
    }

    fn trace(&self, id: &str) -> Vec<AgentMessage> {
        let mut messages = Vec::new();
        let mut current = Some(id);
        while let Some(node) = current {
            let Some(entry) = self.entries.iter().find(|entry| entry.id == node) else {
                break;
            };
            messages.push(entry.message.clone());
            current = entry.parent_id.as_deref();
        }
        messages.reverse();
        messages
    }

    fn ensure_node(&self, id: &str) -> Result<(), SessionError> {
        if self.entries.iter().any(|entry| entry.id == id) {
            Ok(())
        } else {
            Err(SessionError::NodeNotFound(id.to_owned()))
        }
    }

    /// 序列化为 JSONL 文本。
    pub fn to_jsonl(&self) -> Result<String, SessionError> {
        let mut output = String::new();
        for entry in &self.entries {
            output.push_str(&serde_json::to_string(entry)?);
            output.push('\n');
        }
        Ok(output)
    }

    /// 从 JSONL 文本恢复会话。
    pub fn from_jsonl(text: &str) -> Result<Self, SessionError> {
        let entries = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(serde_json::from_str)
            .collect::<Result<Vec<SessionEntry>, _>>()?;
        let mut seen = std::collections::HashSet::new();
        for entry in &entries {
            if !seen.insert(entry.id.as_str()) {
                return Err(SessionError::DuplicateId(entry.id.clone()));
            }
        }
        Ok(Self::from_entries(entries))
    }

    /// 原子写入 JSONL：复用共享原子写，避免崩溃留下截断文件。
    pub fn save_to(&self, path: &Path) -> Result<(), SessionError> {
        crate::fsutil::atomic_write(path, &self.to_jsonl()?)?;
        Ok(())
    }

    /// 从 JSONL 文件加载。
    pub fn load_from(path: &Path) -> Result<Self, SessionError> {
        Self::from_jsonl(&fs::read_to_string(path)?)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

fn new_entry_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::SeqCst);
    // 加入 pid 与单调递增序号，避免进程重启后同毫秒序号归零导致 id 碰撞。
    format!("{:x}-{:x}-{:x}", now_ms(), std::process::id(), seq)
}

fn new_session_file_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::SeqCst);
    format!("{}_{}", now_ms(), seq)
}

/// 会话目录名：项目目录名加绝对路径哈希，避免同名项目互相覆盖。
fn encode_cwd(cwd: &Path) -> String {
    let name = cwd
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "root".to_owned());
    let digest = Sha256::digest(cwd.to_string_lossy().as_bytes());
    let hash: String = digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{name}-{hash}")
}

/// 会话文件的创建、恢复与列举。
#[derive(Debug, Clone)]
pub struct SessionManager {
    root: PathBuf,
    current: Option<PathBuf>,
}

impl SessionManager {
    /// 构造不落盘的内存管理器。
    pub fn in_memory() -> Self {
        Self {
            root: PathBuf::new(),
            current: None,
        }
    }

    /// 用指定根目录构造管理器，便于测试。
    pub fn with_root(root: PathBuf) -> Self {
        Self {
            root,
            current: None,
        }
    }

    /// 按当前 profile 与工作目录构造管理器。
    pub fn new(profile: Profile, env: &Env) -> Self {
        let cwd = env.cwd.clone().unwrap_or_default();
        let root = tc_config::data_dir(profile, env)
            .join("sessions")
            .join(encode_cwd(&cwd));
        Self {
            root,
            current: None,
        }
    }

    /// 创建新会话；只分配路径，待有内容时才落盘。
    pub fn create(&mut self) -> Result<Session, SessionError> {
        let session = Session::new();
        if self.root.as_os_str().is_empty() {
            return Ok(session);
        }
        let path = self.root.join(format!("{}.jsonl", new_session_file_id()));
        self.current = Some(path);
        Ok(session)
    }

    /// 恢复最近一次非空会话，没有则返回空。
    pub fn continue_recent(&mut self) -> Result<Option<Session>, SessionError> {
        for path in self.list()?.into_iter().rev() {
            let session = Session::load_from(&path)?;
            if session.is_empty() {
                continue;
            }
            self.current = Some(path);
            return Ok(Some(session));
        }
        Ok(None)
    }

    /// 打开指定路径的会话。
    pub fn open(&mut self, path: &Path) -> Result<Session, SessionError> {
        let session = Session::load_from(path)?;
        self.current = Some(path.to_owned());
        Ok(session)
    }

    /// 列举当前工作目录下的会话文件，按文件名排序。
    pub fn list(&self) -> Result<Vec<PathBuf>, SessionError> {
        if self.root.as_os_str().is_empty() {
            return Ok(Vec::new());
        }
        let mut paths = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path
                    .extension()
                    .is_some_and(|extension| extension == "jsonl")
                {
                    paths.push(path);
                }
            }
        }
        paths.sort();
        Ok(paths)
    }

    /// 保存当前会话；空会话不落盘，内存管理器不落盘。
    pub fn save(&self, session: &Session) -> Result<(), SessionError> {
        if session.is_empty() {
            return Ok(());
        }
        match &self.current {
            Some(path) => session.save_to(path),
            None => Ok(()),
        }
    }

    /// 当前会话文件路径。
    pub fn current_path(&self) -> Option<&Path> {
        self.current.as_deref()
    }

    /// 删除最后活动时间超过保留天数的会话，返回删除数量。
    pub fn prune(&self, keep_days: usize) -> Result<usize, SessionError> {
        if self.root.as_os_str().is_empty() {
            return Ok(0);
        }
        let cutoff = SystemTime::now() - Duration::from_secs(keep_days as u64 * 86_400);
        let mut removed = 0;
        if let Ok(entries) = fs::read_dir(&self.root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path
                    .extension()
                    .is_some_and(|extension| extension == "jsonl")
                {
                    continue;
                }
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                if !metadata.is_file() {
                    continue;
                }
                let Ok(modified) = metadata.modified() else {
                    continue;
                };
                if modified < cutoff && fs::remove_file(&path).is_ok() {
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tc_ai::{ContentBlock, StopReason, Usage};

    fn user(text: &str) -> AgentMessage {
        AgentMessage::user(text)
    }

    #[test]
    fn encode_cwd_uses_project_name_and_path_hash() {
        let cwd = Path::new("/home/user/my-project");
        let encoded = encode_cwd(cwd);
        assert!(encoded.starts_with("my-project-"));
        assert_eq!(encoded.len(), "my-project-".len() + 16);
        assert_eq!(encode_cwd(cwd), encoded);
        assert_ne!(encode_cwd(Path::new("/home/other/my-project")), encoded);
        let empty = encode_cwd(Path::new(""));
        assert!(empty.starts_with("root-"));
        assert_eq!(empty.len(), "root-".len() + 16);
    }

    #[test]
    fn appends_and_traces_context() {
        let mut session = Session::new();
        let first = session.append(user("a"));
        let second = session.append(user("b"));
        assert_ne!(first, second);
        assert_eq!(session.leaf(), Some(second.as_str()));
        assert_eq!(session.context(), vec![user("a"), user("b")]);
    }

    #[test]
    fn branches_and_switches() {
        let mut session = Session::new();
        session.append(user("root"));
        let root = session.entries()[0].id.clone();
        let branch_a = session.append(user("A"));
        session.switch(&root).unwrap();
        let branch_b = session.append(user("B"));

        assert_ne!(branch_a, branch_b);
        assert_eq!(session.context(), vec![user("root"), user("B")]);
        session.switch(&branch_a).unwrap();
        assert_eq!(session.context(), vec![user("root"), user("A")]);
        assert_eq!(
            session.context_at(&branch_b).unwrap(),
            vec![user("root"), user("B")]
        );
        assert_eq!(session.leaf(), Some(branch_a.as_str()));
    }

    #[test]
    fn leaf_survives_jsonl_roundtrip() {
        let mut session = Session::new();
        session.append(user("root"));
        let branch_a = session.append(user("A"));
        let branch_b = session.append(user("B"));
        session.switch(&branch_a).unwrap();

        let restored = Session::from_jsonl(&session.to_jsonl().unwrap()).unwrap();
        assert_eq!(restored.leaf(), Some(branch_a.as_str()));
        assert_ne!(restored.leaf(), Some(branch_b.as_str()));
        assert_eq!(restored.context(), vec![user("root"), user("A")]);
    }

    #[test]
    fn legacy_entries_default_to_last_leaf() {
        let make = |id: &str| SessionEntry {
            id: id.to_owned(),
            parent_id: None,
            message: user("x"),
            timestamp_ms: 0,
            is_leaf: false,
        };
        let session = Session::from_entries(vec![make("a"), make("b")]);
        assert_eq!(session.leaf(), Some("b"));
        assert!(session.entries()[1].is_leaf);
    }

    #[test]
    fn jsonl_roundtrip() {
        let mut session = Session::new();
        session.append(user("hello"));
        session.append(AgentMessage::Assistant {
            content: vec![ContentBlock::Text {
                text: "hi".to_owned(),
            }],
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
        });
        let restored = Session::from_jsonl(&session.to_jsonl().unwrap()).unwrap();
        assert_eq!(restored.context(), session.context());
        assert_eq!(restored.entries().len(), 2);
    }

    #[test]
    fn switch_rejects_unknown_node() {
        let mut session = Session::new();
        session.append(user("a"));
        assert!(matches!(
            session.switch("missing"),
            Err(SessionError::NodeNotFound(_))
        ));
        assert!(session.context_at("missing").is_err());
    }

    #[test]
    fn append_child_rejects_unknown_parent() {
        let mut session = Session::new();
        session.append(user("root"));
        let root = session.entries()[0].id.clone();
        assert!(matches!(
            session.append_child(Some("missing"), user("orphan")),
            Err(SessionError::NodeNotFound(_))
        ));
        assert_eq!(session.entries().len(), 1);
        assert_eq!(session.leaf(), Some(root.as_str()));
    }

    fn temp_root(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("toycode-session-{}-{name}", std::process::id()))
    }

    #[test]
    fn save_to_creates_parent_and_load_from_restores() {
        let root = temp_root("file");
        let path = root.join("nested").join("session.jsonl");
        let _ = std::fs::remove_dir_all(&root);

        let mut session = Session::new();
        session.append(user("a"));
        session.append(user("b"));
        session.save_to(&path).unwrap();

        let loaded = Session::load_from(&path).unwrap();
        assert_eq!(loaded.context(), vec![user("a"), user("b")]);
        assert_eq!(loaded.leaf(), session.leaf());
        assert_eq!(loaded.entries().len(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn save_to_leaves_no_tmp_files() {
        let root = temp_root("atomic");
        let path = root.join("session.jsonl");
        let _ = std::fs::remove_dir_all(&root);

        let mut session = Session::new();
        session.append(user("a"));
        session.save_to(&path).unwrap();

        let leftovers: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        assert_eq!(
            Session::load_from(&path).unwrap().context(),
            vec![user("a")]
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn save_to_cleans_stale_tmp_files() {
        let root = temp_root("stale-tmp");
        let path = root.join("session.jsonl");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let stale = root.join(".session.jsonl.tmp-99999");
        std::fs::write(&stale, "x").unwrap();

        let mut session = Session::new();
        session.append(user("a"));
        session.save_to(&path).unwrap();

        assert!(!stale.exists());
        assert_eq!(
            Session::load_from(&path).unwrap().context(),
            vec![user("a")]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn save_to_cleans_tmp_on_failure() {
        let root = temp_root("atomic-fail");
        let path = root.join("target.jsonl");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&path).unwrap(); // 目标是目录，rename 必失败

        let mut session = Session::new();
        session.append(user("a"));
        assert!(session.save_to(&path).is_err());

        let tmp = root.join(format!(".target.jsonl.tmp-{}", std::process::id()));
        assert!(!tmp.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn list_ignores_tmp_files() {
        let root = temp_root("list-tmp");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".a.jsonl.tmp-1"), "x").unwrap();

        let manager = SessionManager::with_root(root.clone());
        assert!(manager.list().unwrap().is_empty());
        assert_eq!(manager.prune(7).unwrap(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn manager_creates_saves_and_lists() {
        let root = temp_root("saves");
        let _ = std::fs::remove_dir_all(&root);
        let mut manager = SessionManager::with_root(root.clone());
        let mut session = manager.create().unwrap();
        session.append(user("hello"));
        manager.save(&session).unwrap();
        let paths = manager.list().unwrap();
        assert_eq!(paths.len(), 1);

        let restored = manager.open(&paths[0]).unwrap();
        assert_eq!(restored.context(), vec![user("hello")]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn create_does_not_write_empty_session() {
        let root = temp_root("empty");
        let _ = std::fs::remove_dir_all(&root);
        let mut manager = SessionManager::with_root(root.clone());
        let session = manager.create().unwrap();
        manager.save(&session).unwrap();
        assert!(manager.list().unwrap().is_empty());
        assert!(manager.current_path().is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn manager_continue_recent_skips_empty_sessions() {
        let root = temp_root("recent");
        let _ = std::fs::remove_dir_all(&root);
        let mut manager = SessionManager::with_root(root.clone());
        let mut first = manager.create().unwrap();
        first.append(user("first"));
        manager.save(&first).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let empty = manager.create().unwrap();
        manager.save(&empty).unwrap();
        let paths = manager.list().unwrap();
        assert_eq!(paths.len(), 1);

        let restored = manager.continue_recent().unwrap().unwrap();
        assert_eq!(restored.context(), vec![user("first")]);
        assert_eq!(manager.current_path(), Some(paths[0].as_path()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn in_memory_manager_does_not_write() {
        let mut manager = SessionManager::in_memory();
        let mut session = manager.create().unwrap();
        session.append(user("hello"));
        manager.save(&session).unwrap();
        assert!(manager.list().unwrap().is_empty());
        assert!(manager.current_path().is_none());
    }

    #[test]
    fn prune_removes_expired_sessions() {
        let root = temp_root("prune");
        let _ = std::fs::remove_dir_all(&root);
        let mut manager = SessionManager::with_root(root.clone());
        for text in ["a", "b", "c"] {
            let mut session = manager.create().unwrap();
            session.append(user(text));
            manager.save(&session).unwrap();
        }
        let paths = manager.list().unwrap();
        assert_eq!(paths.len(), 3);

        let expired = SystemTime::now() - Duration::from_secs(8 * 86_400);
        for path in &paths[..2] {
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_modified(expired).unwrap();
        }

        assert_eq!(manager.prune(7).unwrap(), 2);
        let remaining = manager.list().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0], paths[2]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_ignores_in_memory_manager() {
        let manager = SessionManager::in_memory();
        assert_eq!(manager.prune(7).unwrap(), 0);
    }

    #[test]
    fn from_jsonl_rejects_duplicate_ids() {
        let a = AgentMessage::user("a");
        let entry = SessionEntry {
            id: "dup".to_owned(),
            parent_id: None,
            message: a,
            timestamp_ms: 1,
            is_leaf: false,
        };
        let text = format!(
            "{}\n{}\n",
            serde_json::to_string(&entry).unwrap(),
            serde_json::to_string(&entry).unwrap()
        );
        assert!(matches!(
            Session::from_jsonl(&text),
            Err(SessionError::DuplicateId(id)) if id == "dup"
        ));
    }

    #[test]
    fn entry_id_includes_process_id() {
        let id = new_entry_id();
        let parts: Vec<&str> = id.split('-').collect();
        assert_eq!(parts.len(), 3, "id should contain time, pid and sequence: {id}");
        assert_eq!(parts[1], format!("{:x}", std::process::id()));
    }

    #[test]
    fn session_stats_read_context_and_tools() {
        let mut session = Session::new();
        session.append(user("first question"));
        session.append(AgentMessage::Assistant {
            content: vec![
                ContentBlock::Text {
                    text: "first answer".into(),
                },
                ContentBlock::ToolCall {
                    id: "t1".into(),
                    name: "read".into(),
                    arguments: serde_json::Value::Null,
                },
            ],
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
        });
        session.append(user("last question"));

        assert_eq!(session.message_count(), 3);
        assert_eq!(session.tool_call_count(), 1);
        assert!(session.last_activity_ms() > 0);
    }

    #[test]
    fn stats_follow_active_leaf() {
        let mut session = Session::new();
        session.append(user("discarded branch"));
        let fork = session.append_child(None, user("kept")).unwrap();
        session.switch(&fork).unwrap();

        assert_eq!(session.message_count(), 1);
        assert_eq!(session.tool_call_count(), 0);
    }

    #[test]
    fn empty_session_has_no_stats() {
        let session = Session::new();
        assert_eq!(session.last_activity_ms(), 0);
        assert_eq!(session.message_count(), 0);
        assert_eq!(session.tool_call_count(), 0);
    }
}
