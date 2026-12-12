//! MCP 客户端：把外部 server 的工具接入注册表。

pub mod client;
pub mod config;
pub mod tool;

pub use client::{ClientError, McpClient, ToolCallResult, ToolInfo};
pub use config::{ConfigError, ServerConfig};
pub use tool::McpTool;

use std::path::Path;
use std::sync::Arc;

use tc_core::ToolDefinition;
use thiserror::Error;

/// 工具装载错误。
#[derive(Debug, Error)]
pub enum LoadError {
    /// 读取配置失败。
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// 与 server 通信失败。
    #[error(transparent)]
    Client(#[from] ClientError),
}

/// 从配置目录加载所有 MCP 工具。
pub async fn load_tools(dir: &Path) -> Result<Vec<Arc<dyn ToolDefinition>>, LoadError> {
    let servers = config::load(dir)?;
    let mut tools: Vec<Arc<dyn ToolDefinition>> = Vec::new();
    for (server, entry) in servers {
        let client = match McpClient::start(&entry).await {
            Ok(client) => Arc::new(client),
            Err(error) => {
                tracing::warn!(server = %server, error = %error, "failed to start MCP server");
                continue;
            }
        };
        match client.list_tools().await {
            Ok(list) => {
                for tool in list {
                    tools.push(Arc::new(McpTool::new(&server, tool, Arc::clone(&client))));
                }
            }
            Err(error) => {
                tracing::warn!(server = %server, error = %error, "failed to list MCP tools");
            }
        }
    }
    Ok(tools)
}
