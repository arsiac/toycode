//! 默认四工具：read / write / edit / bash。

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use tc_core::{ExecutionMode, ToolDefinition, ToolResult, ToolUpdate, wrap_tool_definition};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

const MAX_OUTPUT_CHARS: usize = 20_000;
const DEFAULT_BASH_TIMEOUT_SECS: u64 = 30;

fn bound(text: String) -> String {
    if text.chars().count() <= MAX_OUTPUT_CHARS {
        return text;
    }
    let kept: String = text.chars().take(MAX_OUTPUT_CHARS).collect();
    format!("{kept}\n... [truncated]")
}

fn parse<T: for<'de> Deserialize<'de>>(arguments: &Value) -> Result<T, ToolResult> {
    serde_json::from_value(arguments.clone())
        .map_err(|error| ToolResult::error(format!("invalid arguments: {error}")))
}

#[derive(Debug, Deserialize)]
struct ReadArgs {
    path: String,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

/// 读取文本文件，支持行范围，输出有界。
pub struct ReadTool;

#[async_trait]
impl ToolDefinition for ReadTool {
    fn name(&self) -> &str {
        "read"
    }

    fn description(&self) -> &str {
        "Read a text file with optional line offset and limit."
    }

    fn parameters(&self) -> &Value {
        const SCHEMA: &str = r#"{"type":"object","properties":{"path":{"type":"string"},"offset":{"type":"integer"},"limit":{"type":"integer"}},"required":["path"]}"#;
        static SCHEMA_VALUE: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        SCHEMA_VALUE.get_or_init(|| serde_json::from_str(SCHEMA).expect("valid schema"))
    }

    async fn execute(&self, _id: &str, arguments: Value, _cancel: CancellationToken, _on_update: Option<Box<dyn Fn(ToolUpdate) + Send + Sync>>) -> ToolResult {
        let args: ReadArgs = match parse(&arguments) {
            Ok(args) => args,
            Err(result) => return result,
        };
        let text = match std::fs::read_to_string(&args.path) {
            Ok(text) => text,
            Err(error) => return ToolResult::error(format!("read failed: {error}")),
        };
        let lines: Vec<&str> = text.lines().collect();
        let start = args.offset.unwrap_or(0).min(lines.len());
        let end = match args.limit {
            Some(limit) => start.saturating_add(limit).min(lines.len()),
            None => lines.len(),
        };
        ToolResult::ok(bound(lines[start..end].join("\n")))
    }
}

#[derive(Debug, Deserialize)]
struct WriteArgs {
    path: String,
    content: String,
}

/// 创建或整体重写文件，自动建立父目录。
pub struct WriteTool;

#[async_trait]
impl ToolDefinition for WriteTool {
    fn name(&self) -> &str {
        "write"
    }

    fn description(&self) -> &str {
        "Create or overwrite a file. Parent directories are created."
    }

    fn parameters(&self) -> &Value {
        const SCHEMA: &str = r#"{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}"#;
        static SCHEMA_VALUE: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        SCHEMA_VALUE.get_or_init(|| serde_json::from_str(SCHEMA).expect("valid schema"))
    }

    async fn execute(&self, _id: &str, arguments: Value, _cancel: CancellationToken, _on_update: Option<Box<dyn Fn(ToolUpdate) + Send + Sync>>) -> ToolResult {
        let args: WriteArgs = match parse(&arguments) {
            Ok(args) => args,
            Err(result) => return result,
        };
        let path = Path::new(&args.path);
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            return ToolResult::error(format!("create directory failed: {error}"));
        }
        match std::fs::write(path, &args.content) {
            Ok(()) => ToolResult::ok(format!(
                "wrote {} bytes to {}",
                args.content.len(),
                args.path
            )),
            Err(error) => ToolResult::error(format!("write failed: {error}")),
        }
    }
}

#[derive(Debug, Deserialize)]
struct EditArgs {
    path: String,
    old_text: String,
    new_text: String,
}

/// 精确替换文本，要求 old_text 恰好出现一次。
pub struct EditTool;

#[async_trait]
impl ToolDefinition for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        "Replace an exact text occurrence in a file."
    }

    fn parameters(&self) -> &Value {
        const SCHEMA: &str = r#"{"type":"object","properties":{"path":{"type":"string"},"old_text":{"type":"string"},"new_text":{"type":"string"}},"required":["path","old_text","new_text"]}"#;
        static SCHEMA_VALUE: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        SCHEMA_VALUE.get_or_init(|| serde_json::from_str(SCHEMA).expect("valid schema"))
    }

    async fn execute(&self, _id: &str, arguments: Value, _cancel: CancellationToken, _on_update: Option<Box<dyn Fn(ToolUpdate) + Send + Sync>>) -> ToolResult {
        let args: EditArgs = match parse(&arguments) {
            Ok(args) => args,
            Err(result) => return result,
        };
        let text = match std::fs::read_to_string(&args.path) {
            Ok(text) => text,
            Err(error) => return ToolResult::error(format!("read failed: {error}")),
        };
        let mut parts = text.splitn(3, &args.old_text);
        let before = parts.next().unwrap_or_default();
        let after_first = parts.next();
        let after_second = parts.next();
        if after_first.is_none() {
            return ToolResult::error("old_text not found");
        }
        if after_second.is_some() {
            return ToolResult::error("old_text is not unique");
        }
        let updated = format!(
            "{before}{}{}",
            args.new_text,
            after_first.unwrap_or_default()
        );
        match std::fs::write(&args.path, updated) {
            Ok(()) => ToolResult::ok(format!("edited {}", args.path)),
            Err(error) => ToolResult::error(format!("write failed: {error}")),
        }
    }
}

#[derive(Debug, Deserialize)]
struct BashArgs {
    command: String,
    #[serde(default)]
    timeout: Option<u64>,
}

/// 执行 shell 命令，串行执行并支持取消与超时。
pub struct BashTool;

#[async_trait]
impl ToolDefinition for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        "Run a shell command and return stdout/stderr."
    }

    fn parameters(&self) -> &Value {
        const SCHEMA: &str = r#"{"type":"object","properties":{"command":{"type":"string"},"timeout":{"type":"integer"}},"required":["command"]}"#;
        static SCHEMA_VALUE: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        SCHEMA_VALUE.get_or_init(|| serde_json::from_str(SCHEMA).expect("valid schema"))
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    async fn execute(&self, _id: &str, arguments: Value, cancel: CancellationToken, _on_update: Option<Box<dyn Fn(ToolUpdate) + Send + Sync>>) -> ToolResult {
        let args: BashArgs = match parse(&arguments) {
            Ok(args) => args,
            Err(result) => return result,
        };
        let timeout = Duration::from_secs(args.timeout.unwrap_or(DEFAULT_BASH_TIMEOUT_SECS));
        let mut command = Command::new("sh");
        command.kill_on_drop(true);
        let child = match command
            .arg("-c")
            .arg(&args.command)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(error) => return ToolResult::error(format!("spawn failed: {error}")),
        };

        let output = tokio::select! {
            _ = cancel.cancelled() => return ToolResult::error("command cancelled"),
            _ = tokio::time::sleep(timeout) => {
                return ToolResult::error(format!("command timed out after {}s", timeout.as_secs()));
            }
            result = child.wait_with_output() => {
                match result {
                    Ok(output) => output,
                    Err(error) => return ToolResult::error(format!("wait failed: {error}")),
                }
            }
        };

        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.is_empty() {
            text.push_str("\n[stderr]\n");
            text.push_str(&stderr);
        }
        if !output.status.success() {
            text.push_str(&format!("\n[exit: {}]", output.status));
            return ToolResult::error(bound(text));
        }
        ToolResult::ok(bound(text))
    }
}

/// 返回默认工具的完整定义。
pub fn default_definitions() -> Vec<std::sync::Arc<dyn ToolDefinition>> {
    vec![
        std::sync::Arc::new(ReadTool),
        std::sync::Arc::new(WriteTool),
        std::sync::Arc::new(EditTool),
        std::sync::Arc::new(BashTool),
    ]
}

/// 创建默认工具注册表，由完整定义投影得到。
pub fn default_registry() -> tc_core::ToolRegistry {
    let mut registry = tc_core::ToolRegistry::new();
    for definition in default_definitions() {
        registry.register(wrap_tool_definition(definition));
    }
    registry
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn args(value: Value) -> Value {
        value
    }

    #[tokio::test]
    async fn write_read_and_edit_roundtrip() {
        let root = std::env::temp_dir().join(format!("toycode-tools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let path = root.join("nested/a.txt").to_string_lossy().into_owned();
        let cancel = CancellationToken::new();

        let written = WriteTool
            .execute(
                "w",
                args(json!({"path": path, "content": "hello world"})),
                cancel.clone(),
                None,
            )
            .await;
        assert!(!written.is_error);

        let read = ReadTool
            .execute("r", args(json!({"path": path})), cancel.clone(), None)
            .await;
        assert_eq!(read.content, "hello world");

        let edited = EditTool
            .execute(
                "e",
                args(json!({"path": path, "old_text": "world", "new_text": "rust"})),
                cancel.clone(),
                None,
            )
            .await;
        assert!(!edited.is_error);

        let read = ReadTool
            .execute("r2", args(json!({"path": path})), cancel, None)
            .await;
        assert_eq!(read.content, "hello rust");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn edit_rejects_missing_or_ambiguous_text() {
        let root = std::env::temp_dir().join(format!("toycode-tools-edit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("a.txt").to_string_lossy().into_owned();
        std::fs::write(&path, "one two two").unwrap();
        let cancel = CancellationToken::new();

        let missing = EditTool
            .execute(
                "e1",
                args(json!({"path": path, "old_text": "three", "new_text": "x"})),
                cancel.clone(),
                None,
            )
            .await;
        assert!(missing.is_error);

        let ambiguous = EditTool
            .execute(
                "e2",
                args(json!({"path": path, "old_text": "two", "new_text": "x"})),
                cancel,
                None,
            )
            .await;
        assert!(ambiguous.is_error);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one two two");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn bash_runs_command_and_reports_failure() {
        let cancel = CancellationToken::new();
        let ok = BashTool
            .execute(
                "b1",
                args(json!({"command": "printf hello"})),
                cancel.clone(),
                None,
            )
            .await;
        assert_eq!(ok.content, "hello");

        let failed = BashTool
            .execute("b2", args(json!({"command": "exit 3"})), cancel, None)
            .await;
        assert!(failed.is_error);
    }

    #[tokio::test]
    async fn bash_honours_cancellation() {
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            task_cancel.cancel();
        });
        let result = BashTool
            .execute("b", args(json!({"command": "sleep 5"})), cancel, None)
            .await;
        assert!(result.is_error);
        assert!(result.content.contains("cancelled"));
    }
}
