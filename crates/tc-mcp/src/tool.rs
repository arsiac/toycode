//! 把 MCP 工具映射成本项目的工具定义。

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tc_core::{Approval, ExecutionMode, ToolDefinition, ToolResult, ToolUpdate};
use tokio_util::sync::CancellationToken;

use crate::client::{McpClient, ToolInfo};

/// 由 MCP server 工具投影出的定义。
pub struct McpTool {
    name: String,
    remote_name: String,
    description: String,
    parameters: Value,
    client: Arc<McpClient>,
}

impl McpTool {
    /// 用 server 名与工具信息构造，工具名加命名空间前缀。
    pub fn new(server: &str, tool: ToolInfo, client: Arc<McpClient>) -> Self {
        Self {
            name: format!("mcp__{server}__{}", tool.name),
            remote_name: tool.name,
            description: tool.description,
            parameters: tool.input_schema,
            client,
        }
    }
}

#[async_trait]
impl ToolDefinition for McpTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn label(&self) -> &str {
        &self.remote_name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> &Value {
        &self.parameters
    }

    fn approval(&self) -> Approval {
        Approval::Required
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    async fn execute(
        &self,
        _id: &str,
        arguments: Value,
        cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolUpdate) + Send + Sync>>,
    ) -> ToolResult {
        let call = self.client.call_tool(&self.remote_name, arguments);
        let result = tokio::select! {
            result = call => result,
            _ = cancel.cancelled() => return ToolResult::error("tool cancelled"),
        };
        match result {
            Ok(value) => ToolResult {
                content: value.content,
                is_error: value.is_error,
                details: Value::Null,
            },
            Err(error) => ToolResult::error(format!("MCP call failed: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::client::ToolInfo;

    #[tokio::test]
    async fn mcp_tool_requires_approval() {
        let script = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  if [ -z "$id" ]; then continue; fi
  printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
done
"#;
        let client = Arc::new(
            McpClient::start(&crate::ServerConfig {
                command: "sh".to_owned(),
                args: vec!["-c".to_owned(), script.to_owned()],
                timeout_secs: None,
            })
            .await
            .unwrap(),
        );
        let tool = McpTool::new(
            "demo",
            ToolInfo {
                name: "echo".to_owned(),
                description: String::new(),
                input_schema: serde_json::json!({"type": "object"}),
            },
            client,
        );
        assert_eq!(tool.approval(), Approval::Required);
    }
}
