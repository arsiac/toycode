//! 应用编排：路径与会话辅助、上下文变换、命令分发与启动流程。

use std::error::Error;
use std::path::Path;
use std::sync::{Arc, RwLock};

use crate::compact;
use crate::context;
use crate::extensions::{PathGuardExtension, PlanModeExtension};
use crate::instructions;
use crate::session::{Session, SessionManager};
use crate::tools::{configured_registry, default_definitions, enabled_tool_names};
use tc_ai::{LlmProvider, Model};
use tc_config::{self, Config, Env, Profile};
use tc_core::{AgentMessage, ContextTransform, ExtensionRegistry, wrap_tool_definition};
use tracing::{debug, info, warn};

use crate::model::{format_model_list, refresh_catalog, runtime_from_choice, select_choice};
use crate::run_once::{RunOnceParams, run_once};
use crate::run_tui::{NoticeHints, TuiRun, run_tui_mode, run_tui_notice, run_tui_setup};
use crate::tune::{TuneState, apply_all_overrides, effective_for_config};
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

/// 生成当前会话的血缘文本，供 `/lineage` 落 transcript 与非交互输出复用。
pub(crate) fn lineage_text(manager: &SessionManager, session: &Session) -> String {
    if session.is_empty() {
        return "No active session".to_owned();
    }
    let current_id = manager
        .current_path()
        .and_then(|path| path.file_stem())
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let index = manager.lineage();
    let listed = manager.list().unwrap_or_default();
    let file_exists = |id: &str| {
        listed.iter().any(|path| {
            path.file_stem()
                .is_some_and(|stem| stem.to_string_lossy() == id)
        })
    };
    let mut parts = Vec::new();
    if let Some(record) = index.parent_of(&current_id) {
        let mut parent = format!("Forked from {}@{}", record.parent_id, record.fork_node_id);
        if !file_exists(&record.parent_id) {
            parent.push_str(" (pruned)");
        }
        parts.push(parent);
    } else {
        parts.push("Root session".to_owned());
    }
    const MAX_CHILDREN: usize = 5;
    let children: Vec<_> = index
        .children_of(&current_id)
        .into_iter()
        .filter(|(id, _)| file_exists(id))
        .collect();
    if children.is_empty() {
        parts.push("children: 0".to_owned());
        return parts.join("; ");
    }
    let shown: Vec<String> = children
        .iter()
        .take(MAX_CHILDREN)
        .map(|(id, node)| format!("{id}@{node}"))
        .collect();
    let extra = children.len().saturating_sub(MAX_CHILDREN);
    let list = if extra > 0 {
        format!("{} (+{})", shown.join(", "), extra)
    } else {
        shown.join(", ")
    };
    parts.push(format!("children: {} ({})", children.len(), list));
    parts.join("; ")
}

/// 生成欢迎区的工具清单摘要。
pub(crate) fn tool_summary(extensions: &ExtensionRegistry) -> String {
    let mut names: Vec<String> = extensions
        .tools()
        .specs()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    names.sort_unstable();
    let builtin: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|name| !name.starts_with("mcp__"))
        .collect();
    let mcp: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|name| name.starts_with("mcp__"))
        .collect();
    let mut registered: Vec<String> = default_definitions()
        .iter()
        .map(|tool| tool.name().to_owned())
        .collect();
    registered.sort_unstable();
    let disabled: Vec<&str> = registered
        .iter()
        .map(String::as_str)
        .filter(|name| !names.iter().any(|n| n.as_str() == *name))
        .collect();

    let mut lines = vec!["---".to_owned(), "[Tools]".to_owned()];
    lines.push(format!("  enabled:  {}", builtin.join(", ")));
    if !mcp.is_empty() {
        lines.push(format!("  mcp:      {}", mcp.join(", ")));
    }
    lines.push(format!(
        "  disabled: {}",
        if disabled.is_empty() {
            "none".to_owned()
        } else {
            disabled.join(", ")
        }
    ));
    lines.join("\n")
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

/// 计算当前轮次可见的工具名：静态启用集与扩展当前白名单的交集。
pub(crate) fn visible_tool_names(config: &Config, extensions: &ExtensionRegistry) -> Vec<String> {
    let mut names = enabled_tool_names(std::env::consts::OS, &config.tools);
    if let Some(active) = extensions.active_tool_names() {
        names.retain(|name| active.contains(name));
    }
    names
}

/// 构造带指令层与压缩摘要的上下文变换。
pub(crate) fn build_transform(
    session: &Session,
    env: &Env,
    tools: &[String],
) -> (Arc<RwLock<Option<AgentMessage>>>, ContextTransform, u64) {
    let previous = find_previous_summary(session);
    let summary = Arc::new(RwLock::new(previous.map(|text| {
        AgentMessage::system(format!("{}{text}", compact::SUMMARY_PREFIX))
    })));
    let layers = instructions::build_layers(Profile::current(), env, tools);
    let instruction_tokens = context::estimate_tokens(&layers);
    let transform = context::transform_with_layers(summary.clone(), layers);
    (summary, transform, instruction_tokens)
}

/// 处理非交互模式下的斜杠命令。
pub(crate) async fn handle_command(
    command: &str,
    config: &Config,
    env: &Env,
    provider: &LlmProvider,
    model: &Model,
    choices: &mut Vec<tc_config::ModelChoice>,
    overrides: &[tc_config::ModelOverride],
) -> Result<(), Box<dyn Error>> {
    let (name, arg) = command
        .split_once(char::is_whitespace)
        .unwrap_or((command, ""));
    let mut manager = SessionManager::new(Profile::current(), env);
    match name {
        "tune" => {
            let mut state = TuneState::load(Profile::current(), env);
            let message =
                crate::tune::apply_text_command(arg, &model.provider, &model.id, &mut state)
                    .map_err(|error| -> Box<dyn Error> { error.into() })?;
            let merged = effective_for_config(config, &state);
            apply_all_overrides(choices, &merged);
            state.save(Profile::current(), env);
            eprintln!("[tune] {message}");
        }
        "model" => {
            let arg = arg.trim();
            let cached = if arg.is_empty() {
                None
            } else {
                tc_config::find_model_choice(choices, arg).ok().cloned()
            };
            let status = if arg.is_empty() || cached.is_none() {
                let report = refresh_catalog(config, env, choices, None).await;
                apply_all_overrides(choices, overrides);
                Some(report.status)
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
            let summary = compact::compact(
                provider,
                model,
                &session.context(),
                previous.as_deref(),
                tokio_util::sync::CancellationToken::new(),
            )
            .await?;
            session.append(AgentMessage::system(format!(
                "{}{summary}",
                compact::SUMMARY_PREFIX
            )));
            manager.save(&session)?;
            eprintln!("[compact] summary saved");
        }
        "fork" => {
            let Some(session) = manager.continue_recent()? else {
                eprintln!("[fork] no session found");
                return Ok(());
            };
            match manager.fork(&session) {
                Ok(result) => match result.lineage_error {
                    Some(error) => eprintln!(
                        "[fork] forked {} but lineage write failed: {error}",
                        result.child_id
                    ),
                    None => eprintln!(
                        "[fork] forked {} from {}@{}",
                        result.child_id, result.parent_id, result.fork_node_id
                    ),
                },
                Err(error) => eprintln!("[fork] {error}"),
            }
        }
        "lineage" => {
            let Some(session) = manager.continue_recent()? else {
                eprintln!("[lineage] no session found");
                return Ok(());
            };
            eprintln!("{}", lineage_text(&manager, &session));
        }
        _ => return Err(format!("unknown command: /{name}").into()),
    }
    Ok(())
}

/// 装载默认工具、MCP 工具与扩展，按参数开启计划模式。
async fn load_extensions(
    env: &Env,
    config: &tc_config::Config,
    plan: bool,
) -> Result<Arc<ExtensionRegistry>, Box<dyn Error>> {
    let mut registry = configured_registry(std::env::consts::OS, &config.tools);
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

/// 生成欢迎区的 provider 配置引导。
pub(crate) fn provider_setup_notice(env: &Env) -> String {
    let path = tc_config::config_file_path(Profile::current(), env);
    format!(
        "---\n[Providers]\n  No provider configured in {}.\n  Add [provider.<id>] with base_url and api_key_env,\n  then set [default] provider or pass --provider <id>.",
        path.display()
    )
}

/// 非交互模式缺少 provider 时的错误。
fn setup_error(env: &Env) -> Box<dyn Error> {
    format!(
        "No provider configured. Add [provider.<id>] to {} with base_url and api_key_env, then set [default] provider or pass --provider <id>.",
        tc_config::config_file_path(Profile::current(), env).display()
    )
    .into()
}

/// 判断目录中是否有指定 provider 的候选模型。
fn has_candidates(choices: &[tc_config::ModelChoice], provider: &str) -> bool {
    choices.iter().any(|choice| choice.provider == provider)
}

/// 按优先级找到第一个有候选模型的 provider。
fn first_available_provider<'a>(
    choices: &[tc_config::ModelChoice],
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    candidates
        .into_iter()
        .find(|id| has_candidates(choices, id))
}

/// 生成自动降级时的欢迎区提示。
fn fallback_notice(from: &str, reason: &str, to: &str) -> String {
    format!("Provider {from} unavailable: {reason}. Using {to} instead.")
}

/// 把刷新失败汇总成欢迎区诊断。
fn provider_diagnostics(failures: &[(String, String)]) -> Option<String> {
    if failures.is_empty() {
        return None;
    }
    Some(
        failures
            .iter()
            .map(|(id, reason)| format!("Provider {id} unavailable: {reason}"))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// 把降级说明与其他 provider 的失败合并为单条诊断。
fn merge_fallback_notice(base: String, failures: &[(String, String)], selected: &str) -> String {
    let others: Vec<(String, String)> = failures
        .iter()
        .filter(|(id, _)| id != selected)
        .cloned()
        .collect();
    match provider_diagnostics(&others) {
        Some(diagnostics) => format!("{base}\n{diagnostics}"),
        None => base,
    }
}

/// 生成无模型时欢迎区的配置诊断。
fn provider_issue_notice(status: &str) -> String {
    format!(
        "---\n[Providers]\n  No models available.\n  {status}\n  Check api_key_env / env_file and base_url, then restart or use /model."
    )
}

/// 非交互模式无可用模型时的错误。
fn no_models_error(status: &str) -> Box<dyn Error> {
    format!("No models available. {status}").into()
}

/// 按选择结果从目录选出启动模型，记忆来源失效时回退。
fn choose_start_model<'a>(
    choices: &'a [tc_config::ModelChoice],
    selection: &tc_config::ResolvedSelection,
) -> Result<&'a tc_config::ModelChoice, Box<dyn Error>> {
    match select_choice(choices, &selection.provider, selection.model.as_deref()) {
        Ok(choice) => Ok(choice),
        Err(error) if selection.model_from_memory => {
            warn!(error = %error, "remembered model unavailable, falling back");
            select_choice(choices, &selection.provider, None)
        }
        Err(error) => Err(error),
    }
}

/// 校验服务商类型白名单。
fn validate_provider_kind(kind: &str) -> std::result::Result<(), String> {
    if matches!(
        kind,
        "openai-completions" | "openai-responses" | "anthropic"
    ) {
        Ok(())
    } else {
        Err(format!("unsupported provider kind: {kind}"))
    }
}

/// 启动入口：解析参数并选择输出模式。
pub async fn run(env: &Env, config: &Config, options: RunOptions) -> Result<(), Box<dyn Error>> {
    if config.providers.is_empty() {
        let extensions = load_extensions(env, config, options.plan).await?;
        return match options.mode {
            RunMode::Tui => run_tui_setup(env, config, extensions).await,
            RunMode::Text | RunMode::Json => Err(setup_error(env)),
        };
    }
    let mut choices = config.model_choices(env);
    let remembered = tc_config::load_selection(Profile::current(), env);
    let selection = tc_config::resolve_selection(
        config,
        tc_config::CliSelection {
            provider: options.provider.clone(),
            model: options.model.clone(),
        },
        remembered.as_ref(),
    );
    let provider_id = selection.provider.clone();
    if !config.providers.contains_key(&provider_id) {
        return Err(tc_config::ConfigError::ProviderNotFound(provider_id).into());
    }
    let tune_state = TuneState::load(Profile::current(), env);
    let overrides = effective_for_config(config, &tune_state);
    let report = refresh_catalog(config, env, &mut choices, None).await;
    apply_all_overrides(&mut choices, &overrides);
    info!(status = %report.status, provider = %provider_id, "model catalog snapshot ready");
    let (choice, notice) = if has_candidates(&choices, &provider_id) {
        (
            choose_start_model(&choices, &selection)?,
            provider_diagnostics(&report.failures),
        )
    } else {
        let mut preferred = vec![provider_id.as_str()];
        preferred.extend(config.providers.keys().map(String::as_str));
        let fallback = first_available_provider(&choices, preferred)
            .filter(|id| *id != provider_id.as_str())
            .map(str::to_owned);
        match fallback {
            Some(fallback_id) => {
                let reason = report
                    .failures
                    .iter()
                    .find(|(id, _)| id == &provider_id)
                    .map(|(_, reason)| reason.as_str())
                    .unwrap_or("no models available");
                let base_notice = fallback_notice(&provider_id, reason, &fallback_id);
                let notice = merge_fallback_notice(base_notice, &report.failures, &provider_id);
                warn!(
                    from = %provider_id,
                    to = %fallback_id,
                    %reason,
                    "provider unavailable, using fallback"
                );
                let choice = choose_start_model(
                    &choices,
                    &tc_config::ResolvedSelection {
                        provider: fallback_id,
                        model: None,
                        model_from_memory: false,
                    },
                )?;
                (choice, Some(notice))
            }
            None => {
                let extensions = load_extensions(env, config, options.plan).await?;
                return match options.mode {
                    RunMode::Tui => {
                        run_tui_notice(
                            env,
                            config,
                            extensions,
                            provider_issue_notice(&report.status),
                            NoticeHints::for_no_models(),
                        )
                        .await
                    }
                    RunMode::Text | RunMode::Json => Err(no_models_error(&report.status)),
                };
            }
        }
    };
    if let Err(message) = validate_provider_kind(&choice.kind) {
        warn!(kind = %choice.kind, "unsupported provider kind");
        return Err(message.into());
    }
    info!(
        provider = %choice.provider,
        name = ?choice.provider_name,
        kind = %choice.kind,
        model = %choice.model.id,
        context_window = choice.model.context_window,
        max_tokens = choice.model.max_tokens,
        max_retries = choice.max_retries,
        reasoning = choice.model.reasoning,
        "provider selected"
    );
    let (provider, model) = runtime_from_choice(choice)?;
    let extensions = load_extensions(env, config, options.plan).await?;

    let continue_session = options.continue_session;
    let initial_prompt = options.prompt.clone();
    match options.mode {
        RunMode::Tui => {
            run_tui_mode(TuiRun {
                env,
                config,
                provider,
                model,
                choices: &mut choices,
                extensions,
                continue_session,
                initial_prompt,
                setup_notice: notice.clone(),
                tune_state,
                overrides,
                max_turns: options.max_turns,
            })
            .await
        }
        RunMode::Text | RunMode::Json => {
            if let Some(notice) = &notice {
                for line in notice.lines() {
                    eprintln!("[warning] {line}");
                }
            }
            run_once(RunOnceParams {
                env,
                config,
                provider: &provider,
                model: &model,
                extensions,
                options,
                choices: &mut choices,
                overrides: &overrides,
            })
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use super::*;
    use crate::session::{LineageRecord, save_lineage};

    #[test]
    fn provider_kind_whitelist_rejects_legacy_openai() {
        assert!(validate_provider_kind("openai-completions").is_ok());
        assert!(validate_provider_kind("openai-responses").is_ok());
        assert!(validate_provider_kind("anthropic").is_ok());
        assert_eq!(
            validate_provider_kind("openai").unwrap_err(),
            "unsupported provider kind: openai"
        );
    }

    #[test]
    fn has_candidates_detects_provider() {
        let choices = vec![test_choice("local", "first")];
        assert!(has_candidates(&choices, "local"));
        assert!(!has_candidates(&choices, "remote"));
    }

    #[test]
    fn first_available_provider_prefers_available() {
        let choices = vec![test_choice("second", "model-b")];
        assert_eq!(
            first_available_provider(&choices, ["second", "first"]),
            Some("second")
        );
        assert_eq!(
            first_available_provider(&choices, ["first", "second"]),
            Some("second")
        );
        assert_eq!(first_available_provider(&choices, ["first", "third"]), None);
    }

    #[test]
    fn fallback_notice_includes_from_reason_and_to() {
        let notice = fallback_notice("first", "API returned 401", "second");
        assert!(notice.contains("first"));
        assert!(notice.contains("API returned 401"));
        assert!(notice.contains("second"));
    }

    #[test]
    fn provider_diagnostics_lists_all_failures() {
        assert!(provider_diagnostics(&[]).is_none());
        let failures = vec![
            ("xunfei".to_owned(), "env file missing".to_owned()),
            ("cloud".to_owned(), "API returned 401".to_owned()),
        ];
        let text = provider_diagnostics(&failures).expect("diagnostics for failures");
        assert!(text.contains("Provider xunfei unavailable: env file missing"));
        assert!(text.contains("Provider cloud unavailable: API returned 401"));
        assert_eq!(text.lines().count(), 2);
    }

    #[test]
    fn merge_fallback_notice_drops_selected_provider_failure() {
        let failures = vec![
            ("first".to_owned(), "API returned 401".to_owned()),
            ("third".to_owned(), "env file missing".to_owned()),
        ];
        let base = fallback_notice("first", "API returned 401", "second");
        let text = merge_fallback_notice(base, &failures, "first");
        assert_eq!(text.matches("Provider first unavailable").count(), 1);
        assert!(text.contains("Using second instead."));
        assert!(text.contains("Provider third unavailable: env file missing"));
    }

    #[test]
    fn provider_issue_notice_includes_status_and_guidance() {
        let status = "Could not refresh agens-cn (API returned 401: check API key and base_url); showing cached models.";
        let notice = provider_issue_notice(status);
        assert!(notice.contains("[Providers]"));
        assert!(notice.contains("No models available."));
        assert!(notice.contains(status));
        assert!(notice.contains("Check api_key_env / env_file and base_url"));
    }

    #[test]
    fn no_models_error_includes_status() {
        let error = no_models_error("environment variable KEY is not set");
        assert!(error.to_string().contains("No models available."));
        assert!(
            error
                .to_string()
                .contains("environment variable KEY is not set")
        );
    }

    fn empty_config() -> Config {
        Config {
            agent: tc_config::AgentConfig::default(),
            defaults: tc_config::DefaultConfig::default(),
            logging: tc_config::LoggingConfig::default(),
            session: tc_config::SessionConfig::default(),
            display: tc_config::DisplayConfig::default(),
            tools: tc_config::ToolsConfig::default(),
            overrides: Vec::new(),
            providers: BTreeMap::new(),
        }
    }

    #[test]
    fn provider_setup_notice_includes_config_path() {
        let env = Env {
            cwd: Some(PathBuf::from("/work")),
            ..Env::default()
        };
        let notice = provider_setup_notice(&env);
        let expected = PathBuf::from("/work")
            .join(".dev")
            .join("config")
            .join("config.toml")
            .display()
            .to_string();
        assert!(notice.contains("[Providers]"));
        assert!(notice.contains(&expected), "notice: {notice}");
        assert!(notice.contains("base_url and api_key_env"));
    }

    #[tokio::test]
    async fn run_without_provider_in_text_mode_returns_guidance() {
        let error = run(
            &Env::default(),
            &empty_config(),
            RunOptions {
                prompt: Some("hi".to_owned()),
                mode: RunMode::Text,
                provider: None,
                model: None,
                plan: false,
                continue_session: false,
                max_turns: None,
            },
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("No provider configured"));
    }

    fn test_choice(provider: &str, model: &str) -> tc_config::ModelChoice {
        tc_config::ModelChoice {
            provider: provider.to_owned(),
            provider_name: Some(provider.to_owned()),
            kind: "openai-completions".to_owned(),
            base_url: "http://localhost".to_owned(),
            timeout: 30,
            max_retries: 2,
            api_key: Some("key".to_owned()),
            default: false,
            base_model: tc_config::ModelEntry {
                id: model.to_owned(),
                context_window: 8192,
                max_tokens: 16384,
                reasoning: false,
                reasoning_effort: None,
                cache: tc_ai::CacheConfig {
                    cache_retention: tc_ai::CacheRetention::Short,
                    supports_long_cache_retention: false,
                    prompt_cache_key_mode: tc_ai::PromptCacheKeyMode::Auto,
                    session_affinity: tc_ai::SessionAffinity::Auto,
                    session_affinity_format: tc_ai::SessionAffinityFormat::Auto,
                    supports_explicit_prompt_cache_mode: false,
                },
            },
            model: tc_config::ModelEntry {
                id: model.to_owned(),
                context_window: 8192,
                max_tokens: 16384,
                reasoning: false,
                reasoning_effort: None,
                cache: tc_ai::CacheConfig {
                    cache_retention: tc_ai::CacheRetention::Short,
                    supports_long_cache_retention: false,
                    prompt_cache_key_mode: tc_ai::PromptCacheKeyMode::Auto,
                    session_affinity: tc_ai::SessionAffinity::Auto,
                    session_affinity_format: tc_ai::SessionAffinityFormat::Auto,
                    supports_explicit_prompt_cache_mode: false,
                },
            },
        }
    }

    #[test]
    fn choose_start_model_selects_requested_model() {
        let choices = vec![
            test_choice("local", "first"),
            test_choice("local", "second"),
        ];
        let selection = tc_config::ResolvedSelection {
            provider: "local".to_owned(),
            model: Some("second".to_owned()),
            model_from_memory: true,
        };
        assert_eq!(
            choose_start_model(&choices, &selection).unwrap().model.id,
            "second"
        );
    }

    #[test]
    fn choose_start_model_falls_back_for_stale_memory() {
        let choices = vec![
            test_choice("local", "first"),
            test_choice("local", "second"),
        ];
        let selection = tc_config::ResolvedSelection {
            provider: "local".to_owned(),
            model: Some("stale".to_owned()),
            model_from_memory: true,
        };
        assert_eq!(
            choose_start_model(&choices, &selection).unwrap().model.id,
            "first"
        );
    }

    #[test]
    fn choose_start_model_reports_stale_explicit_model() {
        let choices = vec![test_choice("local", "first")];
        let selection = tc_config::ResolvedSelection {
            provider: "local".to_owned(),
            model: Some("stale".to_owned()),
            model_from_memory: false,
        };
        assert!(choose_start_model(&choices, &selection).is_err());
    }

    struct NamedTool(&'static str);

    #[async_trait::async_trait]
    impl tc_core::AgentTool for NamedTool {
        fn name(&self) -> &str {
            self.0
        }

        fn description(&self) -> &str {
            "fake tool"
        }

        fn parameters(&self) -> &serde_json::Value {
            static SCHEMA: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
            SCHEMA.get_or_init(|| serde_json::json!({"type": "object"}))
        }

        async fn execute(
            &self,
            _id: &str,
            _arguments: serde_json::Value,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> tc_core::ToolResult {
            tc_core::ToolResult::ok("done")
        }
    }

    #[test]
    fn tool_summary_lists_enabled_and_disabled() {
        let registry = configured_registry("linux", &tc_config::ToolsConfig::default());
        let extensions = ExtensionRegistry::with_tools(registry);
        let summary = tool_summary(&extensions);
        assert!(summary.contains("[Tools]"));
        assert!(summary.contains("  enabled:  bash, edit, read, write"));
        assert!(summary.contains("  disabled: powershell"));
    }

    #[test]
    fn tool_summary_groups_mcp_and_disabled() {
        let mut registry = configured_registry("windows", &tc_config::ToolsConfig::default());
        registry.register(std::sync::Arc::new(NamedTool("mcp__demo__read")));
        let extensions = ExtensionRegistry::with_tools(registry);
        let summary = tool_summary(&extensions);
        assert!(summary.contains("  enabled:  edit, powershell, read, write"));
        assert!(summary.contains("  mcp:      mcp__demo__read"));
        assert!(summary.contains("  disabled: bash"));
        assert!(!summary.contains("disabled: none"));
    }

    #[test]
    fn lineage_text_truncates_children_by_count() {
        let root = std::env::temp_dir().join(format!(
            "toycode-lineage-text-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut manager = SessionManager::with_root(root.clone());
        let mut parent = manager.create().unwrap();
        parent.append(AgentMessage::user("seed"));
        manager.save(&parent).unwrap();
        let parent_id = manager
            .current_path()
            .and_then(|path| path.file_stem())
            .unwrap()
            .to_string_lossy()
            .into_owned();

        for index in 0..7 {
            let child_id = format!("c{index}");
            let record = LineageRecord {
                parent_id: parent_id.clone(),
                fork_node_id: format!("n{index}"),
                created_ms: index,
            };
            save_lineage(&root, &child_id, &record).unwrap();
            std::fs::write(root.join(format!("{child_id}.jsonl")), "").unwrap();
        }
        let text = lineage_text(&manager, &parent);
        assert!(text.contains("children: 7 ("));
        assert!(
            text.contains(" (+2)"),
            "expected 5 shown + 2 hidden: {text}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lineage_text_ignores_ghost_children() {
        let root = std::env::temp_dir().join(format!(
            "toycode-lineage-ghost-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut manager = SessionManager::with_root(root.clone());
        let mut parent = manager.create().unwrap();
        parent.append(AgentMessage::user("seed"));
        manager.save(&parent).unwrap();
        let parent_id = manager
            .current_path()
            .and_then(|path| path.file_stem())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let record = LineageRecord {
            parent_id: parent_id.clone(),
            fork_node_id: "n".into(),
            created_ms: 1,
        };
        save_lineage(&root, "ghost", &record).unwrap();
        let text = lineage_text(&manager, &parent);
        assert!(
            text.contains("children: 0"),
            "ghost child must be filtered: {text}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn noninteractive_fork_and_lineage_are_handled() {
        let cwd = std::env::temp_dir().join(format!(
            "toycode-app-command-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&cwd);
        std::fs::create_dir_all(&cwd).unwrap();
        let env = Env {
            cwd: Some(cwd.clone()),
            // Release profile 用 data_dir，显式指向临时目录避免污染工作区。
            data_dir: Some(cwd.clone()),
            ..Default::default()
        };
        let mut manager = SessionManager::new(Profile::current(), &env);
        let mut session = manager.create().unwrap();
        session.append(AgentMessage::user("seed"));
        manager.save(&session).unwrap();
        let parent_id = manager
            .current_path()
            .and_then(|path| path.file_stem())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let files_before = manager.list().unwrap().len();

        let config = Config {
            agent: tc_config::AgentConfig::default(),
            defaults: tc_config::DefaultConfig::default(),
            logging: tc_config::LoggingConfig::default(),
            session: tc_config::SessionConfig::default(),
            display: tc_config::DisplayConfig::default(),
            tools: tc_config::ToolsConfig::default(),
            overrides: Vec::new(),
            providers: std::collections::BTreeMap::new(),
        };
        let provider = LlmProvider::from(tc_ai::OpenAiProvider::new("http://localhost", "k"));
        let model = Model::new("m", "fake");
        let mut choices = Vec::new();

        handle_command("fork", &config, &env, &provider, &model, &mut choices, &[])
            .await
            .unwrap();
        assert_eq!(
            manager.list().unwrap().len(),
            files_before + 1,
            "fork creates a child file"
        );
        assert_eq!(manager.lineage().children_of(&parent_id).len(), 1);

        handle_command(
            "lineage",
            &config,
            &env,
            &provider,
            &model,
            &mut choices,
            &[],
        )
        .await
        .unwrap();
        let _ = std::fs::remove_dir_all(&cwd);
    }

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
