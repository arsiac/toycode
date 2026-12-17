//! 工具契约与注册表。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;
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

/// 工具执行进度更新。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolUpdate {
    /// 进度文本。
    pub text: String,
}

impl ToolUpdate {
    /// 构造进度更新。
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into() }
    }
}

/// 规范化写目标路径：优先解析为绝对路径，不存在时回退到父目录解析加文件名。
pub fn normalize_write_target(path: &Path) -> PathBuf {
    if let Ok(resolved) = std::fs::canonicalize(path) {
        return resolved;
    }
    let Some(parent) = path.parent() else {
        return path.to_owned();
    };
    if let Ok(resolved_parent) = std::fs::canonicalize(parent) {
        return resolved_parent.join(path.file_name().unwrap_or_default());
    }
    path.to_owned()
}

/// 工具审批级别，仅作定义留存。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Approval {
    /// 无需审批。
    #[default]
    None,
    /// 执行前需审批。
    Required,
}

/// 工具执行结果。
#[derive(Debug, Clone, PartialEq, Serialize)]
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

/// 面向模型的完整工具定义。
#[async_trait]
pub trait ToolDefinition: Send + Sync {
    /// 工具名称。
    fn name(&self) -> &str;
    /// 展示名称。
    fn label(&self) -> &str {
        self.name()
    }
    /// 工具说明。
    fn description(&self) -> &str;
    /// 参数的 JSON Schema。
    fn parameters(&self) -> &Value;
    /// 审批级别。
    fn approval(&self) -> Approval {
        Approval::None
    }
    /// 执行模式。
    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }
    /// 写目标路径，用于同批冲突检测；只读工具返回 None。
    fn write_target(&self, _arguments: &Value) -> Option<PathBuf> {
        None
    }
    /// 渲染调用展示。
    fn render_call(&self, call: &ToolCall) -> String {
        format!("{}({})", call.name, call.arguments)
    }
    /// 渲染结果展示。
    fn render_result(&self, result: &ToolResult) -> String {
        result.content.clone()
    }
    /// 执行工具，可上报进度并取消。
    async fn execute(
        &self,
        id: &str,
        arguments: Value,
        cancel: CancellationToken,
        on_update: Option<Box<dyn Fn(ToolUpdate) + Send + Sync>>,
    ) -> ToolResult;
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
    /// 写目标路径，用于同批冲突检测；只读工具返回 None。
    fn write_target(&self, _arguments: &Value) -> Option<PathBuf> {
        None
    }
    /// 执行工具，可被取消。
    async fn execute(&self, id: &str, arguments: Value, cancel: CancellationToken) -> ToolResult;

    /// 带进度上报的执行，默认委托给 execute。
    async fn execute_with_updates(
        &self,
        id: &str,
        arguments: Value,
        cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolUpdate) + Send + Sync>>,
    ) -> ToolResult {
        self.execute(id, arguments, cancel).await
    }
}

/// 工具注册表，按名称索引；BTreeMap 保证 specs() 跨进程顺序稳定，
/// 供 Anthropic 工具断点与 OpenAI 前缀缓存复用。
#[derive(Default, Clone)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn AgentTool>>,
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

/// 把完整工具定义投影为运行时瘦接口。
pub fn wrap_tool_definition(definition: Arc<dyn ToolDefinition>) -> Arc<dyn AgentTool> {
    Arc::new(WrappedTool { definition })
}

struct WrappedTool {
    definition: Arc<dyn ToolDefinition>,
}

#[async_trait]
impl AgentTool for WrappedTool {
    fn name(&self) -> &str {
        self.definition.name()
    }

    fn description(&self) -> &str {
        self.definition.description()
    }

    fn parameters(&self) -> &Value {
        self.definition.parameters()
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.definition.execution_mode()
    }

    fn write_target(&self, arguments: &Value) -> Option<PathBuf> {
        self.definition.write_target(arguments)
    }

    async fn execute(&self, id: &str, arguments: Value, cancel: CancellationToken) -> ToolResult {
        self.definition.execute(id, arguments, cancel, None).await
    }

    async fn execute_with_updates(
        &self,
        id: &str,
        arguments: Value,
        cancel: CancellationToken,
        on_update: Option<Box<dyn Fn(ToolUpdate) + Send + Sync>>,
    ) -> ToolResult {
        self.definition
            .execute(id, arguments, cancel, on_update)
            .await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// 测试用静态工具：名字即注册键。
    struct StaticTool {
        name: String,
        schema: Value,
    }

    #[async_trait]
    impl AgentTool for StaticTool {
        fn name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> &str {
            "test tool"
        }

        fn parameters(&self) -> &Value {
            &self.schema
        }

        async fn execute(
            &self,
            _id: &str,
            _arguments: Value,
            _cancel: CancellationToken,
        ) -> ToolResult {
            ToolResult::ok("done")
        }
    }

    fn tool(name: &str) -> Arc<dyn AgentTool> {
        Arc::new(StaticTool {
            name: name.to_owned(),
            schema: json!({"type": "object", "properties": {}}),
        })
    }

    #[test]
    fn tool_specs_are_sorted_by_name() {
        let mut registry = ToolRegistry::new();
        // 乱序注册，specs() 必须按名称字典序输出且多次调用一致。
        for name in ["read", "bash", "grep", "edit", "ls"] {
            registry.register(tool(name));
        }
        let first: Vec<String> = registry
            .specs()
            .iter()
            .map(|spec| spec.name.clone())
            .collect();
        let mut expected = first.clone();
        expected.sort();
        assert_eq!(first, expected);
        assert_eq!(first, vec!["bash", "edit", "grep", "ls", "read"]);

        let second: Vec<String> = registry
            .specs()
            .iter()
            .map(|spec| spec.name.clone())
            .collect();
        assert_eq!(first, second, "specs() order must be stable across calls");
    }

    #[test]
    fn register_overwrites_same_name() {
        let mut registry = ToolRegistry::new();
        registry.register(tool("read"));
        registry.register(tool("read"));
        assert_eq!(registry.specs().len(), 1);
    }
}
