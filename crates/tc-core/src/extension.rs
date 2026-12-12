//! 扩展注册与生命周期钩子。

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    AgentMessage, AgentTool, ExecutionMode, ToolCall, ToolDefinition, ToolRegistry, ToolResult,
    ToolUpdate, wrap_tool_definition,
};

/// 钩子事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HookEvent {
    /// 运行开始。
    AgentStart,
    /// 一轮开始。
    TurnStart,
    /// 上下文变换后。
    Context,
    /// 模型请求前。
    BeforeProviderRequest,
    /// 工具执行开始。
    ToolExecutionStart,
    /// 工具调用拦截。
    ToolCall,
    /// 工具执行进度。
    ToolExecutionUpdate,
    /// 工具结果改写。
    ToolResult,
    /// 工具执行结束。
    ToolExecutionEnd,
    /// 运行结束。
    AgentEnd,
}

/// 钩子决策。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookDecision {
    /// 继续正常流程。
    Continue,
    /// 阻断当前操作。
    Block(String),
}

/// 钩子上下文，处理器可就地修改。
#[derive(Debug, Clone)]
pub struct HookContext {
    /// 当前事件。
    pub event: HookEvent,
    /// 待执行的工具调用。
    pub tool_call: Option<ToolCall>,
    /// 工具执行结果。
    pub tool_result: Option<ToolResult>,
    /// 上下文消息。
    pub messages: Vec<AgentMessage>,
    /// 额外系统提示词。
    pub system_prompt: String,
    /// 当前决策。
    pub decision: HookDecision,
}

impl HookContext {
    /// 构造指定事件的空上下文。
    pub fn new(event: HookEvent) -> Self {
        Self {
            event,
            tool_call: None,
            tool_result: None,
            messages: Vec::new(),
            system_prompt: String::new(),
            decision: HookDecision::Continue,
        }
    }
}

/// 钩子处理器，返回 Err 表示阻断或失败。
pub type HookHandler = Arc<dyn Fn(&mut HookContext) -> Result<(), String> + Send + Sync>;

/// 钩子组合语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Semantics {
    /// 忽略返回值，只观察。
    Notification,
    /// 后续处理器看到前面的改动。
    InPlace,
    /// 后续处理器基于前序上下文继续变换。
    Chain,
    /// 任一处理器失败即阻断。
    Gate,
    /// 最后一个返回动作的处理器胜出。
    LastOverride,
}

/// 一条钩子链。
#[derive(Clone)]
pub struct HookChain {
    semantics: Semantics,
    handlers: Vec<HookHandler>,
}

impl HookChain {
    /// 构造指定语义的空链。
    pub fn new(semantics: Semantics) -> Self {
        Self {
            semantics,
            handlers: Vec::new(),
        }
    }

    /// 追加处理器。
    pub fn push(&mut self, handler: HookHandler) {
        self.handlers.push(handler);
    }

    /// 返回组合语义。
    pub fn semantics(&self) -> Semantics {
        self.semantics
    }

    /// 按语义执行链。
    pub fn run(&self, context: &mut HookContext) -> Result<(), String> {
        match self.semantics {
            Semantics::Notification => {
                for handler in &self.handlers {
                    let _ = handler(context);
                }
                Ok(())
            }
            Semantics::InPlace | Semantics::Chain | Semantics::Gate => {
                for handler in &self.handlers {
                    handler(context)?;
                }
                Ok(())
            }
            Semantics::LastOverride => {
                let mut last = Ok(());
                for handler in &self.handlers {
                    last = handler(context);
                }
                last
            }
        }
    }
}

/// 扩展注册 API。
#[derive(Default)]
pub struct ExtensionApi {
    tools: Vec<Arc<dyn ToolDefinition>>,
    replacements: Vec<(String, Arc<dyn ToolDefinition>)>,
    hooks: Vec<(HookEvent, Semantics, HookHandler)>,
    commands: Vec<(String, CommandHandler)>,
}

impl ExtensionApi {
    /// 构造空注册 API。
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册新工具。
    pub fn register_tool(&mut self, tool: Arc<dyn ToolDefinition>) {
        self.tools.push(tool);
    }

    /// 替换同名工具，保留原版供 invoke_tool 调用。
    pub fn replace_tool(&mut self, name: &str, tool: Arc<dyn ToolDefinition>) {
        self.replacements.push((name.to_owned(), tool));
    }

    /// 注册钩子处理器。
    pub fn add_hook(&mut self, event: HookEvent, semantics: Semantics, handler: HookHandler) {
        self.hooks.push((event, semantics, handler));
    }

    /// 注册命令处理器。
    pub fn register_command(&mut self, name: &str, handler: CommandHandler) {
        self.commands.push((name.to_owned(), handler));
    }
}

/// 命令处理器。
pub type CommandHandler = Arc<dyn Fn(&CommandContext) + Send + Sync>;

/// 命令运行上下文。
pub struct CommandContext {
    /// 命令参数。
    pub args: String,
    active_tools: Arc<RwLock<Option<Vec<String>>>>,
}

impl CommandContext {
    /// 设置活跃工具名；None 表示恢复全部。
    pub fn set_active_tools(&self, names: Option<Vec<String>>) {
        *self
            .active_tools
            .write()
            .expect("active tools lock poisoned") = names;
    }
}

/// 扩展 trait：进程内编译装载。
pub trait Extension: Send + Sync {
    /// 扩展名称。
    fn name(&self) -> &str;
    /// 注册工具与钩子。
    fn register(&self, api: &mut ExtensionApi);
}

/// 以指定名称注册的工具别名，内部实现保持不变。
struct AliasedTool {
    name: String,
    inner: Arc<dyn AgentTool>,
}

#[async_trait]
impl AgentTool for AliasedTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn parameters(&self) -> &Value {
        self.inner.parameters()
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.inner.execution_mode()
    }

    async fn execute(&self, id: &str, arguments: Value, cancel: CancellationToken) -> ToolResult {
        self.inner.execute(id, arguments, cancel).await
    }

    async fn execute_with_updates(
        &self,
        id: &str,
        arguments: Value,
        cancel: CancellationToken,
        on_update: Option<Box<dyn Fn(ToolUpdate) + Send + Sync>>,
    ) -> ToolResult {
        self.inner
            .execute_with_updates(id, arguments, cancel, on_update)
            .await
    }
}

/// 扩展注册表：持有工具与钩子链。
#[derive(Default)]
pub struct ExtensionRegistry {
    tools: ToolRegistry,
    hooks: HashMap<HookEvent, Vec<HookChain>>,
    originals: HashMap<String, Arc<dyn AgentTool>>,
    names: Vec<String>,
    commands: HashMap<String, CommandHandler>,
    active_tools: Arc<RwLock<Option<Vec<String>>>>,
}

impl ExtensionRegistry {
    /// 创建空注册表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 用基础工具构造注册表。
    pub fn with_tools(tools: ToolRegistry) -> Self {
        Self {
            tools,
            ..Self::default()
        }
    }

    /// 装载一个扩展。
    pub fn load(&mut self, extension: &dyn Extension) {
        let mut api = ExtensionApi::new();
        extension.register(&mut api);
        self.names.push(extension.name().to_owned());
        for tool in api.tools {
            self.tools.register(wrap_tool_definition(tool));
        }
        for (name, tool) in api.replacements {
            let Some(original) = self.tools.get(&name).cloned() else {
                continue;
            };
            self.originals.entry(name.clone()).or_insert(original);
            let aliased = AliasedTool {
                name: name.clone(),
                inner: wrap_tool_definition(tool),
            };
            self.tools.register(Arc::new(aliased));
        }
        for (event, semantics, handler) in api.hooks {
            let chains = self.hooks.entry(event).or_default();
            if let Some(chain) = chains
                .iter_mut()
                .find(|chain| chain.semantics() == semantics)
            {
                chain.push(handler);
            } else {
                let mut chain = HookChain::new(semantics);
                chain.push(handler);
                chains.push(chain);
            }
        }
        for (name, handler) in api.commands {
            self.commands.insert(name, handler);
        }
    }

    /// 当前工具注册表。
    pub fn tools(&self) -> &ToolRegistry {
        &self.tools
    }

    /// 已装载扩展名称。
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// 运行命令，返回是否命中。
    pub fn run_command(&self, name: &str, args: &str) -> bool {
        let Some(handler) = self.commands.get(name) else {
            return false;
        };
        tracing::debug!(command = name, args, "extension command run");
        handler(&CommandContext {
            args: args.to_owned(),
            active_tools: Arc::clone(&self.active_tools),
        });
        true
    }

    /// 已注册命令名。
    pub fn command_names(&self) -> Vec<&str> {
        self.commands.keys().map(String::as_str).collect()
    }

    /// 当前活跃工具名；None 表示全部。
    pub fn active_tool_names(&self) -> Option<Vec<String>> {
        self.active_tools
            .read()
            .expect("active tools lock poisoned")
            .clone()
    }

    /// 触发钩子：记录每个错误并返回全部错误，不短路后续链。
    pub fn run_hooks(&self, event: HookEvent, context: &mut HookContext) -> Vec<String> {
        let mut errors = Vec::new();
        let Some(chains) = self.hooks.get(&event) else {
            return errors;
        };
        for chain in chains {
            if let Err(error) = chain.run(context) {
                tracing::warn!(?event, error = %error, "hook handler failed");
                errors.push(error);
            }
        }
        errors
    }

    /// 调用被替换前的原版工具。
    pub async fn invoke_tool(
        &self,
        name: &str,
        id: &str,
        arguments: Value,
        cancel: CancellationToken,
    ) -> Option<ToolResult> {
        let tool = self.originals.get(name)?;
        Some(tool.execute_with_updates(id, arguments, cancel, None).await)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use serde_json::json;

    use super::*;

    struct FakeDefinition {
        name: &'static str,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ToolDefinition for FakeDefinition {
        fn name(&self) -> &str {
            self.name
        }

        fn description(&self) -> &str {
            "fake tool"
        }

        fn parameters(&self) -> &Value {
            const SCHEMA: &str = r#"{"type":"object"}"#;
            static CACHE: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
            CACHE.get_or_init(|| serde_json::from_str(SCHEMA).unwrap())
        }

        async fn execute(
            &self,
            _id: &str,
            _arguments: Value,
            _cancel: CancellationToken,
            on_update: Option<Box<dyn Fn(ToolUpdate) + Send + Sync>>,
        ) -> ToolResult {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(callback) = on_update {
                callback(ToolUpdate::new("halfway"));
            }
            ToolResult::ok("done")
        }
    }

    struct TestExtension;

    impl Extension for TestExtension {
        fn name(&self) -> &str {
            "test"
        }

        fn register(&self, api: &mut ExtensionApi) {
            api.register_tool(Arc::new(FakeDefinition {
                name: "extra",
                calls: Arc::new(AtomicUsize::new(0)),
            }));
            api.add_hook(
                HookEvent::ToolCall,
                Semantics::Gate,
                Arc::new(|context| {
                    if context
                        .tool_call
                        .as_ref()
                        .is_some_and(|call| call.name == "deny")
                    {
                        return Err("denied".to_owned());
                    }
                    Ok(())
                }),
            );
        }
    }

    #[test]
    fn chain_notification_ignores_errors() {
        let mut chain = HookChain::new(Semantics::Notification);
        chain.push(Arc::new(|_| Err("boom".to_owned())));
        chain.push(Arc::new(|context| {
            context.system_prompt = "second".to_owned();
            Ok(())
        }));
        let mut context = HookContext::new(HookEvent::Context);
        assert!(chain.run(&mut context).is_ok());
        assert_eq!(context.system_prompt, "second");
    }

    #[test]
    fn chain_gate_propagates_error() {
        let mut chain = HookChain::new(Semantics::Gate);
        chain.push(Arc::new(|_| Err("blocked".to_owned())));
        chain.push(Arc::new(|context| {
            context.system_prompt = "unreachable".to_owned();
            Ok(())
        }));
        let mut context = HookContext::new(HookEvent::ToolCall);
        assert_eq!(chain.run(&mut context), Err("blocked".to_owned()));
        assert!(context.system_prompt.is_empty());
    }

    #[test]
    fn chain_last_override_uses_last_result() {
        let mut chain = HookChain::new(Semantics::LastOverride);
        chain.push(Arc::new(|_| Err("first".to_owned())));
        chain.push(Arc::new(|_| Ok(())));
        let mut context = HookContext::new(HookEvent::ToolResult);
        assert!(chain.run(&mut context).is_ok());
    }

    #[test]
    fn registry_loads_tools_and_hooks() {
        let mut registry = ExtensionRegistry::new();
        registry.load(&TestExtension);
        assert_eq!(registry.names(), ["test"]);
        let specs = registry.tools().specs();
        assert!(specs.iter().any(|spec| spec.name == "extra"));
        let mut context = HookContext::new(HookEvent::ToolCall);
        context.tool_call = Some(ToolCall {
            id: "1".to_owned(),
            name: "deny".to_owned(),
            arguments: json!({}),
        });
        assert_eq!(
            registry.run_hooks(HookEvent::ToolCall, &mut context),
            vec!["denied"]
        );
    }

    struct LastA;

    impl Extension for LastA {
        fn name(&self) -> &str {
            "last-a"
        }

        fn register(&self, api: &mut ExtensionApi) {
            api.add_hook(
                HookEvent::Context,
                Semantics::LastOverride,
                Arc::new(|context| {
                    context.system_prompt = "A".to_owned();
                    Ok(())
                }),
            );
        }
    }

    struct LastB;

    impl Extension for LastB {
        fn name(&self) -> &str {
            "last-b"
        }

        fn register(&self, api: &mut ExtensionApi) {
            api.add_hook(
                HookEvent::Context,
                Semantics::LastOverride,
                Arc::new(|context| {
                    context.system_prompt = "B".to_owned();
                    Ok(())
                }),
            );
        }
    }

    #[test]
    fn registry_groups_handlers_by_semantics() {
        let mut registry = ExtensionRegistry::new();
        registry.load(&LastA);
        registry.load(&LastB);
        let mut context = HookContext::new(HookEvent::Context);
        assert!(
            registry
                .run_hooks(HookEvent::Context, &mut context)
                .is_empty()
        );
        assert_eq!(context.system_prompt, "B");
    }

    struct FailingThenNotice;

    impl Extension for FailingThenNotice {
        fn name(&self) -> &str {
            "failing-then-notice"
        }

        fn register(&self, api: &mut ExtensionApi) {
            api.add_hook(
                HookEvent::Context,
                Semantics::InPlace,
                Arc::new(|_| Err("first".to_owned())),
            );
            api.add_hook(
                HookEvent::Context,
                Semantics::Notification,
                Arc::new(|context| {
                    context.system_prompt = "after".to_owned();
                    Ok(())
                }),
            );
        }
    }

    #[test]
    fn run_hooks_collects_errors_without_short_circuit() {
        let mut registry = ExtensionRegistry::new();
        registry.load(&FailingThenNotice);
        let mut context = HookContext::new(HookEvent::Context);
        assert_eq!(
            registry.run_hooks(HookEvent::Context, &mut context),
            vec!["first"]
        );
        assert_eq!(context.system_prompt, "after");
    }

    #[tokio::test]
    async fn wrapped_tool_reports_progress() {
        let calls = Arc::new(AtomicUsize::new(0));
        let tool = wrap_tool_definition(Arc::new(FakeDefinition {
            name: "extra",
            calls: Arc::clone(&calls),
        }));
        let updates = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&updates);
        let result = tool
            .execute_with_updates(
                "1",
                json!({}),
                CancellationToken::new(),
                Some(Box::new(move |_| {
                    seen.fetch_add(1, Ordering::SeqCst);
                })),
            )
            .await;
        assert_eq!(result, ToolResult::ok("done"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(updates.load(Ordering::SeqCst), 1);
    }

    struct ReplaceExtension;

    impl Extension for ReplaceExtension {
        fn name(&self) -> &str {
            "replacer"
        }

        fn register(&self, api: &mut ExtensionApi) {
            api.replace_tool(
                "base",
                Arc::new(FakeDefinition {
                    name: "different",
                    calls: Arc::new(AtomicUsize::new(0)),
                }),
            );
        }
    }

    #[tokio::test]
    async fn replace_tool_preserves_original() {
        let original_calls = Arc::new(AtomicUsize::new(0));
        let mut tools = ToolRegistry::new();
        tools.register(wrap_tool_definition(Arc::new(FakeDefinition {
            name: "base",
            calls: Arc::clone(&original_calls),
        })));
        let mut registry = ExtensionRegistry::with_tools(tools);
        registry.load(&ReplaceExtension);
        let result = registry
            .invoke_tool("base", "1", json!({}), CancellationToken::new())
            .await;
        assert_eq!(result, Some(ToolResult::ok("done")));
        assert_eq!(original_calls.load(Ordering::SeqCst), 1);
        let specs = registry.tools().specs();
        assert!(specs.iter().any(|spec| spec.name == "base"));
        assert!(!specs.iter().any(|spec| spec.name == "different"));
    }

    struct SecondReplaceExtension;

    impl Extension for SecondReplaceExtension {
        fn name(&self) -> &str {
            "replacer-2"
        }

        fn register(&self, api: &mut ExtensionApi) {
            api.replace_tool(
                "base",
                Arc::new(FakeDefinition {
                    name: "base",
                    calls: Arc::new(AtomicUsize::new(0)),
                }),
            );
        }
    }

    #[tokio::test]
    async fn multiple_replacements_keep_first_original() {
        let original_calls = Arc::new(AtomicUsize::new(0));
        let mut tools = ToolRegistry::new();
        tools.register(wrap_tool_definition(Arc::new(FakeDefinition {
            name: "base",
            calls: Arc::clone(&original_calls),
        })));
        let mut registry = ExtensionRegistry::with_tools(tools);
        registry.load(&ReplaceExtension);
        registry.load(&SecondReplaceExtension);
        let result = registry
            .invoke_tool("base", "1", json!({}), CancellationToken::new())
            .await;
        assert_eq!(result, Some(ToolResult::ok("done")));
        assert_eq!(original_calls.load(Ordering::SeqCst), 1);
    }
}
