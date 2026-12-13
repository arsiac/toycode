//! stdio JSON-RPC 2.0 客户端，负责与 MCP server 通信。

use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use crate::config::ServerConfig;

/// MCP 客户端错误。
#[derive(Debug, Error)]
pub enum ClientError {
    /// 启动 server 失败。
    #[error("failed to spawn MCP server: {0}")]
    Spawn(#[from] std::io::Error),
    /// 响应不是合法 JSON。
    #[error("invalid JSON from MCP server: {0}")]
    InvalidJson(#[from] serde_json::Error),
    /// server 返回错误。
    #[error("MCP server error: {0}")]
    Server(String),
    /// server 关闭了连接。
    #[error("MCP server closed the connection")]
    Closed,
    /// 请求超时。
    #[error("MCP request timed out")]
    Timeout,
}

/// server 暴露的工具信息。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolInfo {
    /// 原始工具名。
    pub name: String,
    /// 用途说明。
    pub description: String,
    /// 参数的 JSON Schema。
    pub input_schema: Value,
}

/// 一次工具调用的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallResult {
    /// 文本内容。
    pub content: String,
    /// 是否失败。
    pub is_error: bool,
}

struct Inner {
    child: Child,
    stdin: ChildStdin,
    reader: BufReader<ChildStdout>,
    next_id: u64,
    timeout: Duration,
}

/// 与单个 MCP server 的 stdio 会话。
pub struct McpClient {
    inner: Mutex<Inner>,
}

impl McpClient {
    /// 启动 server 并完成 initialize 握手。
    pub async fn start(config: &ServerConfig) -> Result<Self, ClientError> {
        let mut child = Command::new(&config.command)
            .args(&config.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdin = child.stdin.take().ok_or(ClientError::Closed)?;
        let stdout = child.stdout.take().ok_or(ClientError::Closed)?;
        // stderr 逐行转发到日志；child 被 kill 后 read_line 自然结束，任务随之退出。
        if let Some(stderr) = child.stderr.take() {
            let server = config.command.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::warn!(server = %server, "mcp stderr: {line}");
                }
            });
        }
        let timeout = Duration::from_secs(config.timeout_secs.unwrap_or(30));
        let client = Self {
            inner: Mutex::new(Inner {
                child,
                stdin,
                reader: BufReader::new(stdout),
                next_id: 1,
                timeout,
            }),
        };
        let params = json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "toycode", "version": "0.1.0" },
        });
        client.request("initialize", params).await?;
        client
            .notify("notifications/initialized", json!({}))
            .await?;
        Ok(client)
    }

    /// 列出 server 提供的工具。
    pub async fn list_tools(&self) -> Result<Vec<ToolInfo>, ClientError> {
        let value = self.request("tools/list", json!({})).await?;
        let tools = value
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(tools
            .iter()
            .filter_map(|tool| {
                let name = tool.get("name")?.as_str()?.to_owned();
                Some(ToolInfo {
                    name,
                    description: tool
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    input_schema: tool
                        .get("inputSchema")
                        .cloned()
                        .unwrap_or_else(|| json!({ "type": "object" })),
                })
            })
            .collect())
    }

    /// 调用 server 上的工具。
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
    ) -> Result<ToolCallResult, ClientError> {
        let value = self
            .request(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
            .await?;
        let is_error = value
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut parts = Vec::new();
        if let Some(content) = value.get("content").and_then(Value::as_array) {
            for item in content {
                if item.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(text) = item.get("text").and_then(Value::as_str)
                {
                    parts.push(text.to_owned());
                }
            }
        }
        if parts.is_empty()
            && let Some(structured) = value.get("structuredContent")
        {
            parts.push(structured.to_string());
        }
        Ok(ToolCallResult {
            content: parts.join("\n"),
            is_error,
        })
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), ClientError> {
        let mut inner = self.inner.lock().await;
        let message = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        let mut line = serde_json::to_string(&message)?;
        line.push('\n');
        inner.stdin.write_all(line.as_bytes()).await?;
        inner.stdin.flush().await?;
        Ok(())
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, ClientError> {
        let mut inner = self.inner.lock().await;
        let id = inner.next_id;
        inner.next_id += 1;
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let mut line = serde_json::to_string(&message)?;
        line.push('\n');
        inner.stdin.write_all(line.as_bytes()).await?;
        inner.stdin.flush().await?;

        let timeout = inner.timeout;
        let response = tokio::time::timeout(timeout, async {
            loop {
                let mut text = String::new();
                if inner.reader.read_line(&mut text).await? == 0 {
                    return Err(ClientError::Closed);
                }
                if text.trim().is_empty() {
                    continue;
                }
                let value: Value = serde_json::from_str(&text)?;
                if value.get("id").and_then(Value::as_u64) == Some(id) {
                    return Ok(value);
                }
            }
        })
        .await
        .map_err(|_| ClientError::Timeout)??;

        if let Some(error) = response.get("error") {
            return Err(ClientError::Server(error.to_string()));
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.inner.try_lock() {
            let _ = inner.child.start_kill();
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn initialize_payload_shape() {
        let params = json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "toycode", "version": "0.1.0" },
        });
        assert_eq!(params["clientInfo"]["name"], "toycode");
    }

    #[test]
    fn call_result_maps_text_content() {
        let value = json!({
            "content": [
                { "type": "text", "text": "first" },
                { "type": "text", "text": "second" }
            ],
            "isError": false
        });
        let mut parts = Vec::new();
        for item in value["content"].as_array().unwrap() {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                parts.push(text.to_owned());
            }
        }
        assert_eq!(parts.join("\n"), "first\nsecond");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_client_handshake_list_and_call() {
        let script = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  if [ -z "$id" ]; then continue; fi
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}\n' "$id" ;;
    *'"method":"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"echo text","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
    *'"method":"tools/call"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"pong"}],"isError":false}}\n' "$id" ;;
    *) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
  esac
done
"#;
        let config = ServerConfig {
            command: "sh".to_owned(),
            args: vec!["-c".to_owned(), script.to_owned()],
            timeout_secs: None,
        };
        let client = McpClient::start(&config).await.unwrap();
        let tools = client.list_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo");
        assert_eq!(tools[0].description, "echo text");
        let result = client
            .call_tool("echo", json!({ "text": "hi" }))
            .await
            .unwrap();
        assert_eq!(result.content, "pong");
        assert!(!result.is_error);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn configured_timeout_is_honoured() {
        // initialize 握手正常，但 tools/list 前 sleep 2 秒；1 秒超时应触发 Timeout。
        let script = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  if [ -z "$id" ]; then continue; fi
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
    *'"method":"tools/list"'*) sleep 2; printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[]}}\n' "$id" ;;
    *) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
  esac
done
"#;
        let config = ServerConfig {
            command: "sh".to_owned(),
            args: vec!["-c".to_owned(), script.to_owned()],
            timeout_secs: Some(1),
        };
        let client = McpClient::start(&config).await.unwrap();
        let error = client.list_tools().await.unwrap_err();
        assert!(
            matches!(error, ClientError::Timeout),
            "actual error: {error}"
        );
    }
}
