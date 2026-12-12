//! 应用编排：路径与会话辅助、上下文变换、命令分发与启动流程。

use std::error::Error;
use std::path::Path;
use std::sync::{Arc, RwLock};

use crate::compact;
use crate::context;
use crate::extensions::{PathGuardExtension, PlanModeExtension};
use crate::instructions;
use crate::session::{Session, SessionManager};
use crate::tools::default_registry;
use tc_ai::{Model, OpenAiProvider};
use tc_config::{self, Config, Env, Profile};
use tc_core::{AgentMessage, ContextTransform, ExtensionRegistry, wrap_tool_definition};
use tracing::{debug, info, warn};

use crate::model::{format_model_list, refresh_catalog, runtime_from_choice, select_choice};
use crate::run_once::run_once;
use crate::run_tui::run_tui_mode;
use crate::{RunMode, RunOptions};

/// 把工作目录缩写为 `~` 前缀形式。
pub(crate) fn short_cwd(cwd: &Path, home: Option<&String>) -> String {
    let text = cwd.display().to_string();
    if let Some(home) = home {
        let prefix = home.trim_end_matches('/');
        if let Some(rest) = text.strip_prefix(prefix)
            && (rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\'))
        {
            return if rest.is_empty() {
                "~".to_owned()
            } else {
                format!("~{rest}")
            };
        }
    }
    text
}

/// 读取当前目录的 git 分支名。
pub(crate) fn git_branch(cwd: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let branch = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    if branch.is_empty() || branch == "HEAD" {
        None
    } else {
        Some(branch)
    }
}

/// 从会话历史中查找上一个压缩摘要。
pub(crate) fn find_previous_summary(session: &Session) -> Option<String> {
    session
        .context()
        .into_iter()
        .rev()
        .find_map(|message| compact::summary_text(&message).map(str::to_owned))
}

/// 按启动参数加载会话：默认新建，-c/--continue 续接最近会话。
pub(crate) fn load_session(
    manager: &mut SessionManager,
    continue_session: bool,
) -> Result<Session, Box<dyn Error>> {
    if continue_session && let Some(session) = manager.continue_recent()? {
        debug!(path = ?manager.current_path(), "session resumed");
        return Ok(session);
    }
    let created = manager.create()?;
    debug!(path = ?manager.current_path(), "session created");
    Ok(created)
}

/// 构造带指令层与压缩摘要的上下文变换。
pub(crate) fn build_transform(
    session: &Session,
    env: &Env,
) -> (Arc<RwLock<Option<AgentMessage>>>, ContextTransform, u64) {
    let previous = find_previous_summary(session);
    let summary = Arc::new(RwLock::new(previous.map(|text| {
        AgentMessage::system(format!("{}{text}", compact::SUMMARY_PREFIX))
    })));
    let layers = instructions::build_layers(Profile::current(), env);
    let instruction_tokens = context::estimate_tokens(&layers);
    let transform = context::transform_with_layers(summary.clone(), layers);
    (summary, transform, instruction_tokens)
}

/// 处理非交互模式下的斜杠命令。
pub(crate) async fn handle_command(
    command: &str,
    config: &Config,
    env: &Env,
    provider: &OpenAiProvider,
    model: &Model,
    choices: &mut Vec<tc_config::ModelChoice>,
) -> Result<(), Box<dyn Error>> {
    let (name, arg) = command
        .split_once(char::is_whitespace)
        .unwrap_or((command, ""));
    let mut manager = SessionManager::new(Profile::current(), env);
    match name {
        "model" => {
            let arg = arg.trim();
            let cached = if arg.is_empty() {
                None
            } else {
                tc_config::find_model_choice(choices, arg).ok().cloned()
            };
            let status = if arg.is_empty() || cached.is_none() {
                Some(refresh_catalog(config, env, choices, None).await)
            } else {
                None
            };
            if arg.is_empty() {
                if let Some(status) = status {
                    eprintln!("[model] {status}");
                }
                for line in format_model_list(choices, model).lines() {
                    eprintln!("{line}");
                }
                return Ok(());
            }
            if let Some(choice) =
                cached.or_else(|| tc_config::find_model_choice(choices, arg).ok().cloned())
            {
                eprintln!(
                    "[model] target {}/{} (use --provider/--model to select at startup)",
                    choice.provider, choice.model.id
                );
            } else {
                let mut message = tc_config::ModelChoiceError::NotFound(arg.to_owned()).to_string();
                if let Some(status) = status {
                    message.push_str(&format!("; {status}"));
                }
                return Err(message.into());
            }
        }
        "new" => {
            manager.create()?;
            eprintln!("[new] session created: {:?}", manager.current_path());
        }
        "compact" => {
            let Some(mut session) = manager.continue_recent()? else {
                eprintln!("[compact] no session found");
                return Ok(());
            };
            let previous = find_previous_summary(&session);
            let summary =
                compact::compact(provider, model, &session.context(), previous.as_deref(), tokio_util::sync::CancellationToken::new()).await?;
            session.append(AgentMessage::system(format!(
                "{}{summary}",
                compact::SUMMARY_PREFIX
            )));
            manager.save(&session)?;
            eprintln!("[compact] summary saved");
        }
        _ => return Err(format!("unknown command: /{name}").into()),
    }
    Ok(())
}

/// 装载默认工具、MCP 工具与扩展，按参数开启计划模式。
async fn load_extensions(env: &Env, plan: bool) -> Result<Arc<ExtensionRegistry>, Box<dyn Error>> {
    let mut registry = default_registry();
    let dirs = tc_config::config_dirs(Profile::current(), env);
    if let Some(dir) = dirs.first() {
        match tc_mcp::load_tools(dir).await {
            Ok(tools) => {
                for tool in tools {
                    registry.register(wrap_tool_definition(tool));
                }
            }
            Err(error) => warn!(error = %error, "failed to load MCP tools"),
        }
    }
    let mut extensions = ExtensionRegistry::with_tools(registry);
    extensions.load(&PathGuardExtension);
    extensions.load(&PlanModeExtension::new());
    if plan {
        extensions.run_command("plan", "");
    }
    for name in extensions.names() {
        info!(extension = %name, "extension loaded");
    }
    Ok(Arc::new(extensions))
}

/// 启动入口：解析参数并选择输出模式。
pub async fn run(env: &Env, config: &Config, options: RunOptions) -> Result<(), Box<dyn Error>> {
    let mut choices = config.model_choices(env);
    let provider_id = options
        .provider
        .clone()
        .or_else(|| config.defaults.provider.clone())
        .or_else(|| {
            (config.providers.len() == 1).then(|| config.providers.keys().next().unwrap().clone())
        })
        .ok_or(tc_config::ConfigError::DefaultMissing)?;
    if !config.providers.contains_key(&provider_id) {
        return Err(tc_config::ConfigError::ProviderNotFound(provider_id).into());
    }
    let status = refresh_catalog(config, env, &mut choices, Some(&provider_id)).await;
    debug!(status = %status, provider = %provider_id, "model catalog snapshot ready");
    let requested = options
        .model
        .clone()
        .or_else(|| {
            config
                .providers
                .get(&provider_id)
                .and_then(|entry| entry.default_model.clone())
        })
        .or_else(|| config.defaults.model.clone());
    let choice = select_choice(&choices, &provider_id, requested.as_deref())?;
    if choice.kind != "openai" {
        warn!(kind = %choice.kind, "unsupported provider kind");
        return Err(format!("unsupported provider kind: {}", choice.kind).into());
    }
    info!(
        provider = %choice.provider,
        name = %choice.provider_name,
        model = %choice.model.id,
        context_window = choice.model.context_window,
        reasoning = choice.model.reasoning,
        "provider selected"
    );
    let (provider, model) = runtime_from_choice(choice)?;
    let extensions = load_extensions(env, options.plan).await?;

    let continue_session = options.continue_session;
    match options.mode {
        RunMode::Tui => {
            run_tui_mode(
                env,
                config,
                provider,
                model,
                &mut choices,
                extensions,
                continue_session,
            )
            .await
        }
        RunMode::Text | RunMode::Json => {
            run_once(
                env,
                config,
                &provider,
                &model,
                extensions,
                options,
                &mut choices,
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_cwd_abbreviates_home() {
        let home = "/home/emii".to_owned();
        assert_eq!(
            short_cwd(Path::new("/home/emii/Sources/toycode"), Some(&home)),
            "~/Sources/toycode"
        );
        assert_eq!(short_cwd(Path::new("/tmp/work"), Some(&home)), "/tmp/work");
    }

    #[test]
    fn load_session_defaults_to_fresh_and_resumes_on_flag() {
        let root =
            std::env::temp_dir().join(format!("toycode-load-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut manager = SessionManager::with_root(root.clone());
        let mut old = manager.create().unwrap();
        old.append(AgentMessage::user("old"));
        manager.save(&old).unwrap();

        let resumed = load_session(&mut manager, true).unwrap();
        assert_eq!(resumed.context(), vec![AgentMessage::user("old")]);

        let fresh = load_session(&mut manager, false).unwrap();
        assert!(fresh.context().is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }
}
