//! 内置工具：read / write / edit，shell 类按平台默认 bash 或 powershell。

use std::path::{Path, PathBuf};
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

/// 限制输出长度：优先按整行保留并说明截断行数，单行超长时按字符截断。
fn bound(text: String) -> String {
    let total_chars = text.chars().count();
    if total_chars <= MAX_OUTPUT_CHARS {
        return text;
    }
    let total_lines = text.lines().count();
    let mut kept = String::new();
    let mut used_chars = 0usize;
    let mut kept_lines = 0usize;
    for (index, line) in text.lines().enumerate() {
        let line_chars = line.chars().count();
        if index == 0 && line_chars > MAX_OUTPUT_CHARS {
            kept.extend(line.chars().take(MAX_OUTPUT_CHARS));
            kept_lines = 1;
            break;
        }
        let separator = usize::from(index > 0);
        if used_chars + separator + line_chars > MAX_OUTPUT_CHARS {
            break;
        }
        if separator > 0 {
            kept.push('\n');
        }
        kept.push_str(line);
        used_chars += separator + line_chars;
        kept_lines += 1;
    }
    let truncated_lines = total_lines.saturating_sub(kept_lines);
    if truncated_lines > 0 {
        let unit = if truncated_lines == 1 {
            "line"
        } else {
            "lines"
        };
        format!("{kept}\n... [truncated {truncated_lines} {unit}]")
    } else {
        let truncated_chars = total_chars - kept.chars().count();
        let unit = if truncated_chars == 1 {
            "char"
        } else {
            "chars"
        };
        format!("{kept}\n... [truncated {truncated_chars} {unit}]")
    }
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
        "Read a text file with optional line offset and limit. Prefer read to inspect files instead of shell commands (cat, sed, Get-Content)."
    }

    fn parameters(&self) -> &Value {
        const SCHEMA: &str = r#"{"type":"object","properties":{"path":{"type":"string"},"offset":{"type":"integer"},"limit":{"type":"integer"}},"required":["path"]}"#;
        static SCHEMA_VALUE: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        SCHEMA_VALUE.get_or_init(|| serde_json::from_str(SCHEMA).expect("valid schema"))
    }

    async fn execute(
        &self,
        _id: &str,
        arguments: Value,
        _cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolUpdate) + Send + Sync>>,
    ) -> ToolResult {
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
        "Create or overwrite a file. Parent directories are created. Use write only for new files or complete rewrites."
    }

    fn parameters(&self) -> &Value {
        const SCHEMA: &str = r#"{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}"#;
        static SCHEMA_VALUE: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        SCHEMA_VALUE.get_or_init(|| serde_json::from_str(SCHEMA).expect("valid schema"))
    }

    fn write_target(&self, arguments: &Value) -> Option<PathBuf> {
        arguments
            .get("path")?
            .as_str()
            .map(|path| tc_core::normalize_write_target(Path::new(path)))
    }

    async fn execute(
        &self,
        _id: &str,
        arguments: Value,
        _cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolUpdate) + Send + Sync>>,
    ) -> ToolResult {
        let args: WriteArgs = match parse(&arguments) {
            Ok(args) => args,
            Err(result) => return result,
        };
        let path = Path::new(&args.path);
        crate::fslock::with_path_lock(path, async {
            match crate::fsutil::atomic_write(path, &args.content) {
                Ok(()) => ToolResult::ok(format!(
                    "wrote {} bytes to {}",
                    args.content.len(),
                    args.path
                )),
                Err(error) => ToolResult::error(format!("write failed: {error}")),
            }
        })
        .await
    }
}

/// 批量替换参数：edits 数组；顶层单替换形态由 prepare_arguments 归一为 edits。
#[derive(Debug, Deserialize)]
struct EditArgs {
    #[serde(alias = "file_path")]
    path: String,
    #[serde(default)]
    edits: Vec<crate::edit_match::EditItem>,
}

/// 归一化调用参数：edits 字符串/单对象、顶层单替换形态统一为 edits 数组。
fn prepare_arguments(mut arguments: Value) -> Value {
    if let Some(text) = arguments.get("edits").and_then(Value::as_str)
        && let Ok(parsed) = serde_json::from_str::<Vec<Value>>(text)
    {
        arguments["edits"] = Value::Array(parsed);
    }
    if let Some(edits) = arguments.get("edits")
        && !edits.is_array()
        && edits.is_object()
    {
        arguments["edits"] = Value::Array(vec![edits.clone()]);
    }
    let has_top_level = arguments.get("old_text").is_some() || arguments.get("new_text").is_some();
    let edits_is_nonempty = arguments
        .get("edits")
        .and_then(Value::as_array)
        .is_some_and(|edits| !edits.is_empty());
    if has_top_level && !edits_is_nonempty {
        let mut edits = arguments
            .get("edits")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        edits.push(arguments.clone());
        arguments["edits"] = Value::Array(edits);
    }
    arguments
}

/// 精确替换文本，要求 old_text 恰好出现一次；一次调用可批量多替换。
pub struct EditTool;

#[async_trait]
impl ToolDefinition for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        "Replace exact text blocks in a file. Read the file first and provide a unique, exact old_text for each edit."
    }

    fn parameters(&self) -> &Value {
        const SCHEMA: &str = r#"{"type":"object","properties":{"path":{"type":"string"},"file_path":{"type":"string"},"edits":{"type":"array","items":{"type":"object","properties":{"old_text":{"type":"string"},"new_text":{"type":"string"}},"required":["old_text","new_text"]}},"old_text":{"type":"string"},"new_text":{"type":"string"}},"required":["path"]}"#;
        static SCHEMA_VALUE: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        SCHEMA_VALUE.get_or_init(|| serde_json::from_str(SCHEMA).expect("valid schema"))
    }

    fn write_target(&self, arguments: &Value) -> Option<PathBuf> {
        arguments
            .get("path")
            .or_else(|| arguments.get("file_path"))
            .and_then(Value::as_str)
            .map(|path| tc_core::normalize_write_target(Path::new(path)))
    }

    async fn execute(
        &self,
        _id: &str,
        arguments: Value,
        cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolUpdate) + Send + Sync>>,
    ) -> ToolResult {
        let args: EditArgs = match parse(&prepare_arguments(arguments)) {
            Ok(args) => args,
            Err(result) => return result,
        };
        let path = Path::new(&args.path);
        let path_display = args.path.clone();
        if cancel.is_cancelled() {
            return ToolResult::error("cancelled");
        }
        crate::fslock::with_path_lock(path, async {
            if cancel.is_cancelled() {
                return ToolResult::error("cancelled");
            }
            let (text, len, mtime) = match crate::fsutil::read_with_snapshot(path) {
                Ok(snapshot) => snapshot,
                Err(error) => return ToolResult::error(format!("read failed: {error}")),
            };
            let updated = match crate::edit_match::apply_edits(&text, &args.edits, &args.path) {
                Ok(updated) => updated,
                Err(error) => return ToolResult::error(error.to_string()),
            };
            if cancel.is_cancelled() {
                return ToolResult::error("cancelled");
            }
            if let Err(error) = crate::fsutil::check_unchanged(path, len, mtime) {
                return ToolResult::error(error);
            }
            match crate::fsutil::atomic_write(path, &updated) {
                Ok(()) => {
                    let (diff, first_changed_line) =
                        crate::edit_match::generate_diff(&text, &updated);
                    let mut details = serde_json::Map::new();
                    details.insert("diff".to_owned(), Value::String(diff));
                    details.insert(
                        "first_changed_line".to_owned(),
                        Value::from(first_changed_line),
                    );
                    ToolResult {
                        content: format!(
                            "Successfully replaced {} block(s) in {path_display}.",
                            args.edits.len()
                        ),
                        is_error: false,
                        details: Value::Object(details),
                    }
                }
                Err(error) => ToolResult::error(format!("write failed: {error}")),
            }
        })
        .await
    }
}

#[derive(Debug, Deserialize)]
struct ShellArgs {
    command: String,
    #[serde(default)]
    timeout: Option<u64>,
}

const SHELL_SCHEMA: &str = r#"{"type":"object","properties":{"command":{"type":"string"},"timeout":{"type":"integer"}},"required":["command"]}"#;

/// 返回 shell 类工具共用的参数 schema。
fn shell_parameters() -> &'static Value {
    static SCHEMA_VALUE: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    SCHEMA_VALUE.get_or_init(|| serde_json::from_str(SHELL_SCHEMA).expect("valid schema"))
}

/// 运行 shell 命令：捕获输出，支持取消与超时；spawn 失败时附加 spawn_hint。
async fn run_shell(
    program: &str,
    prefix: &[&str],
    arguments: &Value,
    cancel: CancellationToken,
    spawn_hint: &str,
) -> ToolResult {
    let args: ShellArgs = match parse(arguments) {
        Ok(args) => args,
        Err(result) => return result,
    };
    let timeout = Duration::from_secs(args.timeout.unwrap_or(DEFAULT_BASH_TIMEOUT_SECS));
    let mut command = Command::new(program);
    command.kill_on_drop(true);
    let child = match command
        .args(prefix)
        .arg(&args.command)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            return ToolResult::error(format!("spawn failed: {error}{spawn_hint}"));
        }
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
        shell_parameters()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    async fn execute(
        &self,
        _id: &str,
        arguments: Value,
        cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolUpdate) + Send + Sync>>,
    ) -> ToolResult {
        run_shell("sh", &["-c"], &arguments, cancel, "").await
    }
}

/// 执行 PowerShell 命令：Windows 用系统自带的 powershell.exe，其余平台需安装 pwsh。
pub struct PowerShellTool;

#[async_trait]
impl ToolDefinition for PowerShellTool {
    fn name(&self) -> &str {
        "powershell"
    }

    fn description(&self) -> &str {
        "Run a PowerShell command and return stdout/stderr."
    }

    fn parameters(&self) -> &Value {
        shell_parameters()
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    async fn execute(
        &self,
        _id: &str,
        arguments: Value,
        cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolUpdate) + Send + Sync>>,
    ) -> ToolResult {
        run_shell(
            powershell_program(std::env::consts::OS),
            &["-NoProfile", "-NonInteractive", "-Command"],
            &arguments,
            cancel,
            "\nhint: install PowerShell Core (pwsh) if the program is missing",
        )
        .await
    }
}

/// 按平台返回 PowerShell 程序名：Windows 为系统自带的 powershell.exe，其余平台为 pwsh。
fn powershell_program(os: &str) -> &'static str {
    if os == "windows" {
        "powershell.exe"
    } else {
        "pwsh"
    }
}

/// 按操作系统返回默认启用的内置工具名。
pub fn default_tool_names(os: &str) -> &'static [&'static str] {
    if os == "windows" {
        &["read", "write", "edit", "powershell"]
    } else {
        &["read", "write", "edit", "bash"]
    }
}

/// 在平台默认之上应用停用与显式启用，计算最终启用集。
pub fn enabled_tool_names(os: &str, config: &tc_config::ToolsConfig) -> Vec<String> {
    let mut names: Vec<String> = default_tool_names(os)
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    names.retain(|name| !config.disabled.contains(name));
    for name in &config.enabled {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    names
}

/// 返回默认工具的完整定义。
pub fn default_definitions() -> Vec<std::sync::Arc<dyn ToolDefinition>> {
    vec![
        std::sync::Arc::new(ReadTool),
        std::sync::Arc::new(WriteTool),
        std::sync::Arc::new(EditTool),
        std::sync::Arc::new(BashTool),
        std::sync::Arc::new(PowerShellTool),
    ]
}

/// 创建默认工具注册表，由完整定义投影得到。
pub fn default_registry() -> tc_core::ToolRegistry {
    configured_registry(std::env::consts::OS, &tc_config::ToolsConfig::default())
}

/// 按配置启用集创建工具注册表。
pub fn configured_registry(os: &str, config: &tc_config::ToolsConfig) -> tc_core::ToolRegistry {
    let enabled = enabled_tool_names(os, config);
    let mut registry = tc_core::ToolRegistry::new();
    for definition in default_definitions() {
        if enabled
            .iter()
            .any(|name| name.as_str() == definition.name())
        {
            registry.register(wrap_tool_definition(definition));
        }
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

    #[test]
    fn tool_descriptions_state_file_inspection_constraints() {
        assert!(
            ReadTool
                .description()
                .contains("Prefer read to inspect files")
        );
        assert!(
            WriteTool
                .description()
                .contains("Use write only for new files or complete rewrites.")
        );
        assert!(
            EditTool.description().contains(
                "Read the file first and provide a unique, exact old_text for each edit."
            )
        );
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
    async fn concurrent_edits_same_path_keep_both_changes() {
        let root = std::env::temp_dir().join(format!("toycode-tools-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("a.txt").to_string_lossy().into_owned();
        std::fs::write(&path, "one two three").unwrap();
        let cancel = CancellationToken::new();

        let edit_a = EditTool.execute(
            "e1",
            args(json!({"path": path, "old_text": "one", "new_text": "ONE"})),
            cancel.clone(),
            None,
        );
        let edit_b = EditTool.execute(
            "e2",
            args(json!({"path": path, "old_text": "three", "new_text": "THREE"})),
            cancel,
            None,
        );
        let (a, b) = tokio::join!(edit_a, edit_b);
        assert!(!a.is_error);
        assert!(!b.is_error);

        let final_text = std::fs::read_to_string(&path).unwrap();
        assert!(
            final_text.contains("ONE") && final_text.contains("THREE"),
            "both edits should be preserved, actual: {final_text}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn write_and_edit_leave_no_tmp_files() {
        let root =
            std::env::temp_dir().join(format!("toycode-tools-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("a.txt").to_string_lossy().into_owned();
        let cancel = CancellationToken::new();

        WriteTool
            .execute(
                "w",
                args(json!({"path": path, "content": "hello world"})),
                cancel.clone(),
                None,
            )
            .await;
        EditTool
            .execute(
                "e",
                args(json!({"path": path, "old_text": "world", "new_text": "rust"})),
                cancel,
                None,
            )
            .await;

        let leftovers: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello rust");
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
        assert!(missing.content.contains("edits[0] not found"));

        let ambiguous = EditTool
            .execute(
                "e2",
                args(json!({"path": path, "old_text": "two", "new_text": "x"})),
                cancel,
                None,
            )
            .await;
        assert!(ambiguous.is_error);
        assert!(
            ambiguous
                .content
                .contains("edits[0] old_text is not unique")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one two two");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn edit_success_result_carries_diff_details() {
        let root =
            std::env::temp_dir().join(format!("toycode-tools-details-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("a.txt").to_string_lossy().into_owned();
        std::fs::write(&path, "one two").unwrap();
        let cancel = CancellationToken::new();

        let edited = EditTool
            .execute(
                "e",
                args(json!({"path": path, "edits": [{"old_text": "one", "new_text": "ONE"}]})),
                cancel.clone(),
                None,
            )
            .await;
        assert!(!edited.is_error);
        let diff = edited.details.get("diff").and_then(Value::as_str);
        assert!(diff.is_some(), "details should carry diff");
        assert!(diff.unwrap().contains("-one"));
        assert_eq!(
            edited
                .details
                .get("first_changed_line")
                .and_then(Value::as_u64),
            Some(1)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn edit_applies_multiple_edits_in_one_call() {
        let root = std::env::temp_dir().join(format!("toycode-tools-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("a.txt").to_string_lossy().into_owned();
        std::fs::write(&path, "one two three").unwrap();
        let cancel = CancellationToken::new();

        let edited = EditTool
            .execute(
                "e",
                args(json!({
                    "path": path,
                    "edits": [
                        {"old_text": "one", "new_text": "ONE"},
                        {"old_text": "three", "new_text": "THREE"}
                    ]
                })),
                cancel.clone(),
                None,
            )
            .await;
        assert!(!edited.is_error);
        assert_eq!(
            edited.content,
            format!("Successfully replaced 2 block(s) in {path}.")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "ONE two THREE");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn edit_accepts_edits_as_json_string() {
        let root = std::env::temp_dir().join(format!("toycode-tools-str-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("a.txt").to_string_lossy().into_owned();
        std::fs::write(&path, "one two").unwrap();
        let cancel = CancellationToken::new();

        let edited = EditTool
            .execute(
                "e",
                args(json!({
                    "path": path,
                    "edits": "[{\"old_text\": \"one\", \"new_text\": \"ONE\"}]"
                })),
                cancel.clone(),
                None,
            )
            .await;
        assert!(!edited.is_error);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "ONE two");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn edit_accepts_single_edits_object() {
        let root = std::env::temp_dir().join(format!("toycode-tools-obj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("a.txt").to_string_lossy().into_owned();
        std::fs::write(&path, "one two").unwrap();
        let cancel = CancellationToken::new();

        let edited = EditTool
            .execute(
                "e",
                args(json!({
                    "path": path,
                    "edits": {"old_text": "one", "new_text": "ONE"}
                })),
                cancel.clone(),
                None,
            )
            .await;
        assert!(!edited.is_error);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "ONE two");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn edit_write_target_accepts_file_path_alias() {
        let target = EditTool.write_target(&json!({"file_path": "some/dir/a.txt"}));
        let expected = tc_core::normalize_write_target(Path::new("some/dir/a.txt"));
        assert_eq!(target, Some(expected));
    }

    #[tokio::test]
    async fn edit_rejects_empty_edits_and_empty_old_text() {
        let root = std::env::temp_dir().join(format!("toycode-tools-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("a.txt").to_string_lossy().into_owned();
        std::fs::write(&path, "one two").unwrap();
        let cancel = CancellationToken::new();

        let no_edits = EditTool
            .execute("e1", args(json!({"path": path})), cancel.clone(), None)
            .await;
        assert!(no_edits.is_error);
        assert!(no_edits.content.contains("no edits provided"));

        let empty_old = EditTool
            .execute(
                "e2",
                args(json!({"path": path, "edits": [{"old_text": "", "new_text": "x"}]})),
                cancel,
                None,
            )
            .await;
        assert!(empty_old.is_error);
        assert!(
            empty_old
                .content
                .contains("edits[0] old_text must not be empty")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one two");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn edit_rejects_overlapping_and_identical_edits() {
        let root = std::env::temp_dir().join(format!("toycode-tools-ovl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("a.txt").to_string_lossy().into_owned();
        std::fs::write(&path, "one two three").unwrap();
        let cancel = CancellationToken::new();

        let overlapping = EditTool
            .execute(
                "e1",
                args(json!({
                    "path": path,
                    "edits": [
                        {"old_text": "one two", "new_text": "X"},
                        {"old_text": "two three", "new_text": "Y"}
                    ]
                })),
                cancel.clone(),
                None,
            )
            .await;
        assert!(overlapping.is_error);
        assert!(overlapping.content.contains("overlap"));

        let identical = EditTool
            .execute(
                "e2",
                args(json!({"path": path, "edits": [{"old_text": "one", "new_text": "one"}]})),
                cancel,
                None,
            )
            .await;
        assert!(identical.is_error);
        assert!(identical.content.contains("no changes made"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one two three");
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

    #[test]
    fn default_tool_names_follow_platform() {
        assert_eq!(
            default_tool_names("linux"),
            &["read", "write", "edit", "bash"]
        );
        assert_eq!(
            default_tool_names("windows"),
            &["read", "write", "edit", "powershell"]
        );
    }

    #[test]
    fn powershell_program_follows_platform() {
        assert_eq!(powershell_program("windows"), "powershell.exe");
        assert_eq!(powershell_program("linux"), "pwsh");
        assert_eq!(powershell_program("macos"), "pwsh");
    }

    #[test]
    fn tools_config_overrides_platform_defaults() {
        let linux = tc_config::ToolsConfig {
            enabled: vec!["powershell".into()],
            disabled: vec!["bash".into()],
        };
        assert_eq!(
            enabled_tool_names("linux", &linux),
            ["read", "write", "edit", "powershell"]
        );

        let windows = tc_config::ToolsConfig {
            enabled: vec!["bash".into()],
            disabled: vec!["powershell".into()],
        };
        assert_eq!(
            enabled_tool_names("windows", &windows),
            ["read", "write", "edit", "bash"]
        );
    }

    #[test]
    fn enabled_wins_when_both_lists_contain_tool() {
        let config = tc_config::ToolsConfig {
            enabled: vec!["bash".into()],
            disabled: vec!["bash".into()],
        };
        assert!(enabled_tool_names("linux", &config).contains(&"bash".to_owned()));
    }

    #[test]
    fn configured_registry_exposes_only_enabled_tools() {
        let config = tc_config::ToolsConfig {
            enabled: vec!["powershell".into()],
            disabled: vec!["bash".into()],
        };
        let names: Vec<_> = configured_registry("linux", &config)
            .specs()
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        assert!(names.contains(&"powershell".to_owned()));
        assert!(!names.contains(&"bash".to_owned()));
    }

    #[tokio::test]
    async fn shell_runner_honours_cancellation() {
        // 依赖 sh；Windows 引入 CI 时需改用跨平台程序名或加平台门控。
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            task_cancel.cancel();
        });
        let result = run_shell("sh", &["-c"], &json!({"command": "sleep 5"}), cancel, "").await;
        assert!(result.is_error);
        assert!(result.content.contains("cancelled"));
    }

    #[test]
    fn bound_truncation_reports_omitted_line_count() {
        let total_lines = 3000;
        let text = (0..total_lines)
            .map(|index| format!("line {index:04}"))
            .collect::<Vec<_>>()
            .join("\n");
        let bounded = bound(text);
        let lines: Vec<&str> = bounded.lines().collect();
        let notice = lines.last().expect("truncation notice");
        assert!(notice.starts_with("... [truncated "), "notice: {notice}");
        assert!(notice.ends_with(" lines]"), "notice: {notice}");
        let omitted: usize = notice
            .trim_start_matches("... [truncated ")
            .trim_end_matches(" lines]")
            .parse()
            .expect("omitted line count");
        let kept_lines = lines.len() - 1;
        assert_eq!(kept_lines + omitted, total_lines);
        assert!(bounded.chars().count() < 20_100);
    }

    #[test]
    fn bound_single_long_line_reports_omitted_chars() {
        let bounded = bound("a".repeat(MAX_OUTPUT_CHARS + 5));
        assert!(
            bounded.ends_with("... [truncated 5 chars]"),
            "notice: {bounded}"
        );
    }
}
