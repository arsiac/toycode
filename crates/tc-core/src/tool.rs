//! 工具契约与注册表。

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tc_ai::ToolSpec;
use tokio_util::sync::CancellationToken;

/// 工具执行模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExecutionMode {
    /// 同批次可并发执行。
    #[default]
    Parallel,
    /// 必须串行执行。
    Sequential,
}

/// 工具执行结果。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResult {
    /// 回灌给模型的内容。
    pub content: String,
    /// 是否失败。
    pub is_error: bool,
    /// 给渲染器使用的附加信息。
    pub details: Value,
}

impl ToolResult {
    /// 构造成功结果。
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            details: Value::Null,
        }
    }

    /// 构造失败结果。
    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            details: Value::Null,
        }
    }
}

/// 模型发起的一次工具调用。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    /// 调用标识，用于关联结果。
    pub id: String,
    /// 工具名称。
    pub name: String,
    /// 调用参数。
    pub arguments: Value,
}

/// Agent 运行时需要的瘦工具接口。
#[async_trait]
pub trait AgentTool: Send + Sync {
    /// 工具名称。
    fn name(&self) -> &str;
    /// 工具说明。
    fn description(&self) -> &str;
    /// 参数的 JSON Schema。
    fn parameters(&self) -> &Value;
    /// 执行模式。
    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }
    /// 执行工具，可被取消。
    async fn execute(&self, id: &str, arguments: Value, cancel: CancellationToken) -> ToolResult;
}

/// 工具注册表，按名称索引。
#[derive(Default)]
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn AgentTool>>,
}

impl ToolRegistry {
    /// 创建空注册表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册一个工具。
    pub fn register(&mut self, tool: Arc<dyn AgentTool>) {
        self.tools.insert(tool.name().to_owned(), tool);
    }

    /// 按名称查找工具。
    pub fn get(&self, name: &str) -> Option<&Arc<dyn AgentTool>> {
        self.tools.get(name)
    }

    /// 返回全部工具定义，供模型使用。
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools
            .values()
            .map(|tool| ToolSpec {
                name: tool.name().to_owned(),
                description: tool.description().to_owned(),
                parameters: tool.parameters().clone(),
            })
            .collect()
    }
}
