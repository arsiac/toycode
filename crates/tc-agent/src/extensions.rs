//! 示例扩展：路径保护与 Plan 模式。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tc_core::{Extension, ExtensionApi, HookContext, HookEvent, Semantics, ToolCall};

/// 不允许写入的路径组件。
const DENIED: &[&str] = &[".env", "node_modules", ".git"];

/// 判断是否会修改工作区：read 为只读例外，其余带写入目标的调用视为修改。
fn is_mutating(call: &ToolCall) -> bool {
    if call.name == "read" {
        return false;
    }
    call.arguments.get("path").is_some() || call.arguments.get("command").is_some()
}

/// 返回目标及其是否为命令字符串。
fn target_of(call: &ToolCall) -> Option<(&str, bool)> {
    if let Some(command) = call
        .arguments
        .get("command")
        .and_then(|value| value.as_str())
    {
        return Some((command, true));
    }
    let path = call.arguments.get("path")?.as_str()?;
    Some((path, false))
}

/// 路径按组件精确匹配，命令按片段匹配。
fn is_denied(target: &str, command: bool) -> bool {
    if command {
        return DENIED.iter().any(|fragment| target.contains(fragment));
    }
    std::path::Path::new(target).components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(|name| DENIED.contains(&name))
    })
}

/// 深度扫描参数树的所有字符串叶子，命中 DENIED 片段即视为危险。
fn deep_scan(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(text) => {
            DENIED.iter().any(|fragment| text.contains(fragment))
        }
        serde_json::Value::Array(items) => items.iter().any(deep_scan),
        serde_json::Value::Object(map) => map.values().any(deep_scan),
        _ => false,
    }
}

fn guard(context: &mut HookContext) -> Result<(), String> {
    let Some(call) = &context.tool_call else {
        return Ok(());
    };
    // MCP 工具参数 schema 任意，进入结构化的 path/command 检查前先做值扫描。
    if call.name.starts_with("mcp__") && deep_scan(&call.arguments) {
        return Err(format!("path denied in MCP arguments: {}", call.name));
    }
    if !is_mutating(call) {
        return Ok(());
    }
    match target_of(call) {
        Some((target, command)) if is_denied(target, command) => {
            Err(format!("path denied: {target}"))
        }
        _ => Ok(()),
    }
}

/// 路径保护扩展：拦截写入受保护路径。
pub struct PathGuardExtension;

impl Extension for PathGuardExtension {
    fn name(&self) -> &str {
        "path-guard"
    }

    fn register(&self, api: &mut ExtensionApi) {
        api.add_hook(HookEvent::ToolCall, Semantics::Gate, Arc::new(guard));
    }
}

/// Plan 模式扩展：只读预览，由 /plan 命令切换。
pub struct PlanModeExtension {
    enabled: Arc<AtomicBool>,
}

impl Default for PlanModeExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl PlanModeExtension {
    /// 创建默认关闭的 Plan 模式扩展。
    pub fn new() -> Self {
        Self {
            enabled: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 当前是否启用。
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }
}

impl Extension for PlanModeExtension {
    fn name(&self) -> &str {
        "plan-mode"
    }

    fn register(&self, api: &mut ExtensionApi) {
        let toggle = Arc::clone(&self.enabled);
        api.register_command(
            "plan",
            Arc::new(move |context| {
                let enabled = !toggle.load(Ordering::SeqCst);
                toggle.store(enabled, Ordering::SeqCst);
                let tools = if enabled {
                    vec!["read".to_owned()]
                } else {
                    Vec::new()
                };
                context.set_active_tools(if enabled { Some(tools) } else { None });
            }),
        );

        let gate = Arc::clone(&self.enabled);
        api.add_hook(
            HookEvent::ToolCall,
            Semantics::Gate,
            Arc::new(move |context| {
                if !gate.load(Ordering::SeqCst) {
                    return Ok(());
                }
                let Some(call) = &context.tool_call else {
                    return Ok(());
                };
                if is_mutating(call) {
                    return Err(format!("{} blocked in plan mode", call.name));
                }
                Ok(())
            }),
        );

        let notice = Arc::clone(&self.enabled);
        api.add_hook(
            HookEvent::BeforeProviderRequest,
            Semantics::Notification,
            Arc::new(move |context| {
                if notice.load(Ordering::SeqCst) {
                    context.system_prompt =
                        "PLAN MODE: inspect only; do not modify files or run mutating commands."
                            .to_owned();
                }
                Ok(())
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tc_core::{ExtensionRegistry, HookDecision};

    use super::*;

    fn call(name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "1".to_owned(),
            name: name.to_owned(),
            arguments,
        }
    }

    #[test]
    fn path_guard_blocks_denied_path() {
        let mut registry = ExtensionRegistry::new();
        registry.load(&PathGuardExtension);
        let mut context = HookContext::new(HookEvent::ToolCall);
        context.tool_call = Some(call("write", json!({"path": ".env"})));
        assert_eq!(
            registry.run_hooks(HookEvent::ToolCall, &mut context),
            vec!["path denied: .env"]
        );
    }

    #[test]
    fn path_guard_allows_safe_path() {
        let mut registry = ExtensionRegistry::new();
        registry.load(&PathGuardExtension);
        let mut context = HookContext::new(HookEvent::ToolCall);
        context.tool_call = Some(call("write", json!({"path": "README.md"})));
        assert!(
            registry
                .run_hooks(HookEvent::ToolCall, &mut context)
                .is_empty()
        );
        assert_eq!(context.decision, HookDecision::Continue);
    }

    #[test]
    fn plan_mode_blocks_mutating_tool() {
        let mut registry = ExtensionRegistry::new();
        registry.load(&PlanModeExtension::new());
        assert!(registry.run_command("plan", ""));
        let mut context = HookContext::new(HookEvent::ToolCall);
        context.tool_call = Some(call("bash", json!({"command": "echo ok"})));
        assert_eq!(
            registry.run_hooks(HookEvent::ToolCall, &mut context),
            vec!["bash blocked in plan mode"]
        );
    }

    #[test]
    fn path_guard_deep_scans_mcp_arguments() {
        let mut registry = ExtensionRegistry::new();
        registry.load(&PathGuardExtension);
        let mut context = HookContext::new(HookEvent::ToolCall);
        context.tool_call = Some(call(
            "mcp__demo__write",
            json!({"target": ".env", "nested": ["ok.txt", {"key": "node_modules"}]}),
        ));
        assert_eq!(
            registry.run_hooks(HookEvent::ToolCall, &mut context),
            vec!["path denied in MCP arguments: mcp__demo__write"]
        );
    }

    #[test]
    fn path_guard_allows_safe_mcp_arguments() {
        let mut registry = ExtensionRegistry::new();
        registry.load(&PathGuardExtension);
        let mut context = HookContext::new(HookEvent::ToolCall);
        context.tool_call = Some(call(
            "mcp__demo__write",
            json!({"target": "ok.txt", "nested": ["safe"]}),
        ));
        assert!(
            registry
                .run_hooks(HookEvent::ToolCall, &mut context)
                .is_empty()
        );
    }

    #[test]
    fn path_guard_allows_similarly_named_path() {
        let mut registry = ExtensionRegistry::new();
        registry.load(&PathGuardExtension);
        let mut context = HookContext::new(HookEvent::ToolCall);
        context.tool_call = Some(call("write", json!({"path": "my.env.backup"})));
        assert!(
            registry
                .run_hooks(HookEvent::ToolCall, &mut context)
                .is_empty()
        );
    }

    #[test]
    fn path_guard_covers_new_mutating_tool() {
        let mut registry = ExtensionRegistry::new();
        registry.load(&PathGuardExtension);
        let mut context = HookContext::new(HookEvent::ToolCall);
        context.tool_call = Some(call("powershell", json!({"command": "Set-Content .env"})));
        assert_eq!(
            registry.run_hooks(HookEvent::ToolCall, &mut context),
            vec!["path denied: Set-Content .env"]
        );
    }

    #[test]
    fn plan_mode_injects_notice() {
        let mut registry = ExtensionRegistry::new();
        registry.load(&PlanModeExtension::new());
        assert!(registry.run_command("plan", ""));
        let mut context = HookContext::new(HookEvent::BeforeProviderRequest);
        assert!(
            registry
                .run_hooks(HookEvent::BeforeProviderRequest, &mut context)
                .is_empty()
        );
        assert!(context.system_prompt.contains("PLAN MODE"));
    }

    #[test]
    fn plan_mode_toggles_active_tools() {
        let mut registry = ExtensionRegistry::new();
        registry.load(&PlanModeExtension::new());
        assert!(registry.active_tool_names().is_none());
        assert!(registry.run_command("plan", ""));
        assert_eq!(registry.active_tool_names(), Some(vec!["read".to_owned()]));
        assert!(registry.run_command("plan", ""));
        assert!(registry.active_tool_names().is_none());
    }
}
