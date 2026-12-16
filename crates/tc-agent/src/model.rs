//! 模型目录快照、候选选择与运行时切换。

use crate::tune::apply_all_overrides;
use tc_ai::{DiscoveredModel, Model, OpenAiProtocol, OpenAiProvider};
use tc_config::{self, Config, DefaultConfig, Env, ModelOverride, ProviderEntry};
use tc_core::AgentEvent;
use tc_tui::{ModelChoiceInfo, ModelUi};
use tokio::sync::mpsc;
use tracing::{info, warn};

use std::time::Duration;

/// 模型目录刷新超时，失败时降级为已有缓存。
const CATALOG_REFRESH_TIMEOUT_SECS: u64 = 15;
/// 全部 provider 目录刷新的整体 deadline；超时按刷新失败、保留缓存处理。
const CATALOG_REFRESH_TOTAL_TIMEOUT_SECS: u64 = 30;

/// 目录刷新的可测试入口：时长参数从常量默认值注入，测试可传短值。
pub(crate) async fn refresh_catalog(
    config: &Config,
    env: &Env,
    choices: &mut Vec<tc_config::ModelChoice>,
    only: Option<&str>,
) -> CatalogReport {
    refresh_catalog_inner(
        config,
        env,
        choices,
        only,
        CATALOG_REFRESH_TIMEOUT_SECS,
        CATALOG_REFRESH_TOTAL_TIMEOUT_SECS,
    )
    .await
}

async fn refresh_catalog_inner(
    config: &Config,
    env: &Env,
    choices: &mut Vec<tc_config::ModelChoice>,
    only: Option<&str>,
    per_request_secs: u64,
    total_secs: u64,
) -> CatalogReport {
    let targets: Vec<_> = config
        .providers
        .iter()
        .filter(|(id, _)| only.is_none_or(|selected| selected == id.as_str()))
        .filter(|(id, _)| !choices.iter().any(|choice| choice.provider == id.as_str()))
        .map(|(id, entry)| (id.clone(), entry.clone()))
        .collect();
    if targets.is_empty() {
        return CatalogReport {
            status: "Model catalogs refreshed.".to_owned(),
            failures: Vec::new(),
        };
    }
    // 文案分母：本轮目标 provider 数量，targets 会被 move 进 future。
    let total_providers = targets.len();
    let targets_ids: Vec<String> = targets.iter().map(|(id, _)| id.clone()).collect();
    // 共用带总超时的 client：连接池共享，且超时覆盖每个请求的
    // 连接+响应全程——reqwest 默认无超时，半开连接会让 send().await
    // 永不返回而拖死整个启动。
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(per_request_secs))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            return CatalogReport {
                status: format!("model catalog refresh failed: {error}"),
                failures: targets
                    .into_iter()
                    .map(|(id, _)| (id, "failed to build HTTP client".to_owned()))
                    .collect(),
            };
        }
    };
    // 超时兜底只报总数，具体 provider 无法区分；分母先取出。
    let deadline_failed = total_providers;
    let found_or_deadline = tokio::time::timeout(
        Duration::from_secs(total_secs),
        futures::future::join_all(targets.into_iter().map(|(id, entry)| {
            let client = &client;
            async move {
                let resolved = config.resolve(Some(&id), env);
                let api_key = resolved.as_ref().ok().map(|value| value.api_key.clone());
                let reason = match resolved {
                    Ok(_) => None,
                    Err(error) => {
                        let issue = tc_config::diagnose_api_key(&entry, env);
                        warn!(provider = %id, error = %error, "provider key resolution failed");
                        Some(
                            issue
                                .map(|value| value.to_string())
                                .unwrap_or_else(|| error.to_string()),
                        )
                    }
                };
                let models = match api_key.clone() {
                    Some(key) => {
                        let provider = OpenAiProvider::with_client_timeout(
                            entry.base_url.clone(),
                            key,
                            client.clone(),
                            per_request_secs,
                        );
                        match provider.fetch_models().await {
                            Ok(models) => Ok(models),
                            Err(error) => Err(discovery_failure_reason(&error)),
                        }
                    }
                    None => Err(reason.expect("resolution failure always has a reason")),
                };
                (id.clone(), entry.clone(), api_key, models)
            }
        })),
    )
    .await;
    let found = match found_or_deadline {
        Ok(found) => found,
        Err(_) => {
            warn!(
                deadline_secs = total_secs,
                providers = deadline_failed,
                "model catalog refresh exceeded total deadline; showing cached models"
            );
            // 30s 兜底：超时后任务被 drop，已完成的候选无法与挂起的区分。
            // 如实报告刷新未完成——把本轮目标 provider 全部记为失败，
            // status 走"Could not refresh"降级文案，而不是假装成功。
            let failures: Vec<(String, String)> = config
                .providers
                .keys()
                .filter(|id| targets_ids.contains(id))
                .map(|id| {
                    (
                        id.clone(),
                        "catalog refresh exceeded total deadline; cached models shown".to_owned(),
                    )
                })
                .collect();
            return CatalogReport {
                status: format!(
                    "Could not refresh {} of {} provider(s); showing cached models",
                    failures.len(),
                    deadline_failed
                ),
                failures,
            };
        }
    };
    let mut failed: Vec<(String, String)> = Vec::new();
    for (id, entry, api_key, models) in found {
        match models {
            Ok(models) => {
                for item in models {
                    choices.push(discovered_choice(
                        &id,
                        &entry,
                        api_key.clone(),
                        item,
                        &config.defaults,
                    ));
                }
            }
            Err(reason) => {
                warn!(provider = %id, error = %reason, "model catalog refresh failed");
                failed.push((id, reason));
            }
        }
    }
    let status = if failed.is_empty() {
        "Model catalogs refreshed.".to_owned()
    } else {
        format!(
            "Could not refresh {} of {} provider(s); showing cached models",
            failed.len(),
            deadline_failed
        )
    };
    CatalogReport {
        status,
        failures: failed,
    }
}

/// 从端点发现结果构造模型候选。
fn discovered_choice(
    id: &str,
    entry: &ProviderEntry,
    api_key: Option<String>,
    item: DiscoveredModel,
    defaults: &DefaultConfig,
) -> tc_config::ModelChoice {
    let context_window = if item.context_window_provided {
        item.context_window
    } else {
        defaults.context_window.unwrap_or(item.context_window)
    };
    let reasoning = if item.reasoning_provided {
        item.reasoning
    } else {
        defaults.reasoning.unwrap_or(item.reasoning)
    };
    let model = tc_config::ModelEntry {
        id: item.id,
        context_window,
        max_tokens: defaults.max_tokens.unwrap_or(tc_config::DEFAULT_MAX_TOKENS),
        reasoning,
        reasoning_effort: item
            .reasoning_effort
            .or_else(|| defaults.reasoning_effort.clone()),
    };
    tc_config::ModelChoice {
        provider: id.to_owned(),
        provider_name: entry.name.clone(),
        kind: entry.kind.clone(),
        base_url: entry.base_url.clone(),
        timeout: entry.timeout,
        max_retries: entry.max_retries,
        api_key,
        default: entry.default_model.as_deref() == Some(model.id.as_str())
            || defaults.model.as_deref() == Some(model.id.as_str()),
        base_model: model.clone(),
        model,
    }
}

/// 模型目录刷新结果。
pub(crate) struct CatalogReport {
    /// 供日志与选择器展示的状态文案。
    pub(crate) status: String,
    /// 每个刷新失败的 provider 及其原因。
    pub(crate) failures: Vec<(String, String)>,
}

/// 把模型发现错误转成可操作的失败原因。
fn discovery_failure_reason(error: &tc_ai::Error) -> String {
    if error.is_unauthorized() {
        "API returned 401: check API key and base_url".to_owned()
    } else {
        error.to_string()
    }
}

/// 按 provider 与可选模型 ID 从目录中选取启动模型。
pub(crate) fn select_choice<'a>(
    choices: &'a [tc_config::ModelChoice],
    provider: &str,
    requested: Option<&str>,
) -> Result<&'a tc_config::ModelChoice, Box<dyn std::error::Error>> {
    let candidates: Vec<_> = choices
        .iter()
        .filter(|choice| choice.provider == provider)
        .collect();
    if candidates.is_empty() {
        return Err(tc_config::ConfigError::NoModels(provider.to_owned()).into());
    }
    let chosen = match requested {
        Some(id) => candidates
            .iter()
            .find(|choice| choice.model.id == id)
            .copied()
            .ok_or_else(|| {
                tc_config::ConfigError::ModelNotFound(provider.to_owned(), id.to_owned())
            })?,
        None => candidates
            .iter()
            .copied()
            .find(|choice| choice.default)
            .unwrap_or(candidates[0]),
    };
    Ok(chosen)
}

/// 用候选重建运行时 provider 与 model。
pub(crate) fn runtime_from_choice(
    choice: &tc_config::ModelChoice,
) -> Result<(OpenAiProvider, Model), tc_config::ModelChoiceError> {
    let protocol = match choice.kind.as_str() {
        "openai-completions" => OpenAiProtocol::Completions,
        "openai-responses" => OpenAiProtocol::Responses,
        _ => {
            return Err(tc_config::ModelChoiceError::UnsupportedKind(
                choice.kind.clone(),
            ));
        }
    };
    let api_key = choice
        .api_key
        .clone()
        .ok_or_else(|| tc_config::ModelChoiceError::ApiKeyMissing(choice.provider.clone()))?;
    let provider = OpenAiProvider::with_timeout_and_protocol(
        choice.base_url.clone(),
        api_key,
        choice.timeout,
        protocol,
    )
    .with_max_retries(choice.max_retries);
    let mut model = Model::with_options(
        choice.model.id.clone(),
        choice.provider.clone(),
        choice.model.context_window,
        choice.model.reasoning,
        choice.model.reasoning_effort.clone(),
    );
    model.max_output_tokens = choice.model.max_tokens;
    Ok((provider, model))
}

/// 生成 `/model` 列表：当前 → 默认 → provider → ID 排序，当前模型以 `*` 标记。
pub(crate) fn format_model_list(choices: &[tc_config::ModelChoice], current: &Model) -> String {
    let mut ordered: Vec<&tc_config::ModelChoice> = choices.iter().collect();
    ordered.sort_by(|a, b| {
        let a_key = (
            a.provider != current.provider || a.model.id != current.id,
            !a.default,
            a.provider.as_str(),
            a.model.id.as_str(),
        );
        let b_key = (
            b.provider != current.provider || b.model.id != current.id,
            !b.default,
            b.provider.as_str(),
            b.model.id.as_str(),
        );
        a_key.cmp(&b_key)
    });
    let mut lines = vec!["Available models:".to_owned()];
    for choice in ordered {
        let active = choice.provider == current.provider && choice.model.id == current.id;
        lines.push(format!(
            "  {}/{}{}",
            choice.provider,
            choice.model.id,
            if active { " *" } else { "" }
        ));
    }
    if choices.is_empty() {
        lines.push("  (none)".to_owned());
    }
    lines.join("\n")
}

/// 从 TUI 命令中提取 `/model` 的参数；非 model 命令返回 None。
pub(crate) fn model_arg(command: &str) -> Option<&str> {
    let rest = command.strip_prefix("model")?;
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        Some(rest.trim())
    } else {
        None
    }
}

/// 把目录转换为 TUI 选择器候选。
fn model_infos(choices: &[tc_config::ModelChoice], current: &Model) -> Vec<ModelChoiceInfo> {
    choices
        .iter()
        .map(|choice| ModelChoiceInfo {
            provider: choice.provider.clone(),
            provider_name: choice.provider_name.clone(),
            id: choice.model.id.clone(),
            default: choice.default,
            current: choice.provider == current.provider && choice.model.id == current.id,
        })
        .collect()
}

/// 打开（或刷新）TUI 覆盖式模型选择器。
fn open_model_selector(
    choices: &[tc_config::ModelChoice],
    model: &Model,
    search: &str,
    status: &str,
    model_ui_tx: &mpsc::UnboundedSender<ModelUi>,
) {
    let _ = model_ui_tx.send(ModelUi::Open {
        choices: model_infos(choices, model),
        search: search.to_owned(),
        status: status.to_owned(),
    });
}

/// 记录切换后实际生效的模型参数。
fn log_model_switched(model: &Model, provider: &OpenAiProvider) {
    info!(
        provider = %model.provider,
        model = %model.id,
        context_window = model.context_window,
        max_tokens = model.max_output_tokens,
        max_retries = provider.max_retries(),
        reasoning = model.reasoning,
        reasoning_effort = ?model.reasoning_effort,
        "model switched"
    );
}

/// `/model` 命令的借用视图，收口长参数。
pub(crate) struct ModelCmdCtx<'a> {
    pub(crate) config: &'a Config,
    pub(crate) env: &'a Env,
    pub(crate) choices: &'a mut Vec<tc_config::ModelChoice>,
    pub(crate) overrides: &'a [ModelOverride],
    pub(crate) provider: &'a mut OpenAiProvider,
    pub(crate) model: &'a mut Model,
    pub(crate) model_ui_tx: &'a mpsc::UnboundedSender<ModelUi>,
    pub(crate) info_tx: &'a mpsc::UnboundedSender<String>,
    pub(crate) notice_tx: &'a mpsc::UnboundedSender<String>,
    pub(crate) events: &'a mpsc::UnboundedSender<AgentEvent>,
}

/// 执行 TUI 的 `/model`：无参数或未命中时打开选择器，命中时切换模型。
pub(crate) async fn apply_model_command(
    arg: &str,
    ctx: &mut ModelCmdCtx<'_>,
) -> Option<tc_config::ModelSelection> {
    let arg = arg.trim();
    let cached = if arg.is_empty() {
        None
    } else {
        tc_config::find_model_choice(ctx.choices, arg).ok().cloned()
    };
    let report = if arg.is_empty() || cached.is_none() {
        let report = refresh_catalog(ctx.config, ctx.env, ctx.choices, None).await;
        // 重新发现的模型是纯 base，补应用覆盖后再供选择与切换。
        apply_all_overrides(ctx.choices, ctx.overrides);
        Some(report)
    } else {
        None
    };
    let status = report
        .as_ref()
        .map(|value| value.status.clone())
        .unwrap_or_default();
    if arg.is_empty() {
        open_model_selector(ctx.choices, ctx.model, "", &status, ctx.model_ui_tx);
        return None;
    }
    let choice = cached.or_else(|| tc_config::find_model_choice(ctx.choices, arg).ok().cloned());
    match choice {
        Some(choice) => match runtime_from_choice(&choice) {
            Ok((next_provider, next_model)) => {
                *ctx.provider = next_provider;
                *ctx.model = next_model;
                log_model_switched(ctx.model, ctx.provider);
                let _ = ctx.info_tx.send(format!(
                    "model switched to {}/{}",
                    choice.provider, choice.model.id
                ));
                let _ = ctx.events.send(AgentEvent::ModelSwitched {
                    model: format!("{}/{}", ctx.model.provider, ctx.model.id),
                });
                Some(tc_config::ModelSelection {
                    provider: choice.provider.clone(),
                    model: choice.model.id.clone(),
                })
            }
            Err(error) => {
                let _ = ctx.notice_tx.send(error.to_string());
                None
            }
        },
        None => {
            open_model_selector(ctx.choices, ctx.model, arg, &status, ctx.model_ui_tx);
            None
        }
    }
}

/// 切换模型并同步页脚。
pub(crate) fn select_model_runtime(
    spec: &str,
    choices: &[tc_config::ModelChoice],
    provider: &mut OpenAiProvider,
    model: &mut Model,
    info_tx: &mpsc::UnboundedSender<String>,
    notice_tx: &mpsc::UnboundedSender<String>,
    events: &mpsc::UnboundedSender<AgentEvent>,
) -> Option<tc_config::ModelSelection> {
    match tc_config::find_model_choice(choices, spec) {
        Ok(choice) => match runtime_from_choice(choice) {
            Ok((next_provider, next_model)) => {
                *provider = next_provider;
                *model = next_model;
                log_model_switched(model, provider);
                let _ = info_tx.send(format!(
                    "model switched to {}/{}",
                    choice.provider, choice.model.id
                ));
                let _ = events.send(AgentEvent::ModelSwitched {
                    model: format!("{}/{}", model.provider, model.id),
                });
                Some(tc_config::ModelSelection {
                    provider: choice.provider.clone(),
                    model: choice.model.id.clone(),
                })
            }
            Err(error) => {
                let _ = notice_tx.send(error.to_string());
                None
            }
        },
        Err(error) => {
            let _ = notice_tx.send(error.to_string());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    fn config_with_provider(base_url: String, env_file: Option<PathBuf>) -> Config {
        let mut providers = BTreeMap::new();
        providers.insert(
            "p".to_owned(),
            ProviderEntry {
                id: "p".to_owned(),
                name: "P".to_owned(),
                kind: "openai-completions".to_owned(),
                base_url,
                default_model: None,
                models: Vec::new(),
                api_key_env: "TOYCODE_TEST_KEY".to_owned(),
                env_file,
                timeout: 30,
                max_retries: 2,
            },
        );
        Config {
            agent: tc_config::AgentConfig::default(),
            defaults: DefaultConfig::default(),
            logging: tc_config::LoggingConfig::default(),
            session: tc_config::SessionConfig::default(),
            display: tc_config::DisplayConfig::default(),
            tools: tc_config::ToolsConfig::default(),
            overrides: Vec::new(),
            providers,
        }
    }

    #[tokio::test]
    async fn refresh_catalog_reports_missing_key_reason() {
        let config = config_with_provider("http://127.0.0.1:1/v1".to_owned(), None);
        let mut choices = Vec::new();
        let report = refresh_catalog(&config, &Env::default(), &mut choices, Some("p")).await;
        assert!(
            report
                .failures
                .iter()
                .any(|(_, reason)| reason.contains("TOYCODE_TEST_KEY")),
            "failures: {:?}",
            report.failures
        );
        assert!(report.failures.iter().any(|(id, _)| id == "p"));
    }

    #[tokio::test]
    async fn refresh_catalog_reports_unauthorized_reason() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            let response = "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":\"unauthorized\"}";
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        });

        let env = Env {
            vars: [("TOYCODE_TEST_KEY".to_owned(), "key".to_owned())]
                .into_iter()
                .collect(),
            ..Env::default()
        };
        let config = config_with_provider(format!("http://{address}/v1"), None);
        let mut choices = Vec::new();
        let report = refresh_catalog(&config, &env, &mut choices, Some("p")).await;
        assert!(
            report.status.contains("Could not refresh"),
            "status: {}",
            report.status
        );
        assert!(
            report
                .failures
                .iter()
                .any(|(_, reason)| reason.contains("401")),
            "failures: {:?}",
            report.failures
        );
        assert!(report.failures.iter().any(|(id, _)| id == "p"));
    }

    fn test_choice(provider: &str, model: &str, api_key: Option<&str>) -> tc_config::ModelChoice {
        tc_config::ModelChoice {
            provider: provider.to_owned(),
            provider_name: provider.to_uppercase(),
            kind: "openai-completions".to_owned(),
            base_url: "http://localhost/v1".to_owned(),
            timeout: 30,
            max_retries: 2,
            api_key: api_key.map(str::to_owned),
            default: false,
            base_model: tc_config::ModelEntry {
                id: model.to_owned(),
                context_window: 8192,
                max_tokens: 16384,
                reasoning: false,
                reasoning_effort: None,
            },
            model: tc_config::ModelEntry {
                id: model.to_owned(),
                context_window: 8192,
                max_tokens: 16384,
                reasoning: false,
                reasoning_effort: None,
            },
        }
    }

    #[test]
    fn select_choice_prefers_requested_then_default() {
        let mut choices = vec![
            test_choice("local", "a", Some("key")),
            test_choice("local", "b", Some("key")),
            test_choice("remote", "c", Some("key")),
        ];
        choices[1].default = true;
        assert_eq!(
            select_choice(&choices, "local", None).unwrap().model.id,
            "b"
        );
        assert_eq!(
            select_choice(&choices, "local", Some("b"))
                .unwrap()
                .model
                .id,
            "b"
        );
        assert!(select_choice(&choices, "missing", None).is_err());
        assert!(select_choice(&choices, "local", Some("c")).is_err());
    }

    #[test]
    fn runtime_from_choice_builds_model_and_validates() {
        let choice = test_choice("local", "a", Some("key"));
        let (provider, model) = runtime_from_choice(&choice).unwrap();
        assert_eq!(tc_ai::Provider::id(&provider), "openai-completions");
        assert_eq!(model.id, "a");
        assert_eq!(model.provider, "local");
        assert_eq!(model.context_window, 8192);
        assert_eq!(model.max_output_tokens, 16384);

        let mut responses = test_choice("local", "a", Some("key"));
        responses.kind = "openai-responses".to_owned();
        let (provider, _) = runtime_from_choice(&responses).unwrap();
        assert_eq!(tc_ai::Provider::id(&provider), "openai-responses");

        let mut legacy = test_choice("local", "a", Some("key"));
        legacy.kind = "openai".to_owned();
        assert!(matches!(
            runtime_from_choice(&legacy),
            Err(tc_config::ModelChoiceError::UnsupportedKind(_))
        ));

        let no_key = test_choice("local", "a", None);
        assert!(matches!(
            runtime_from_choice(&no_key),
            Err(tc_config::ModelChoiceError::ApiKeyMissing(_))
        ));
        let mut bad_kind = test_choice("local", "a", Some("key"));
        bad_kind.kind = "other".to_owned();
        assert!(matches!(
            runtime_from_choice(&bad_kind),
            Err(tc_config::ModelChoiceError::UnsupportedKind(_))
        ));
    }

    #[test]
    fn discovered_choice_applies_defaults_when_endpoint_omits_metadata() {
        let entry = ProviderEntry {
            id: "p".to_owned(),
            name: "P".to_owned(),
            kind: "openai-completions".to_owned(),
            base_url: "http://x".to_owned(),
            default_model: None,
            models: Vec::new(),
            api_key_env: "K".to_owned(),
            env_file: None,
            timeout: 30,
            max_retries: 2,
        };
        let defaults = DefaultConfig {
            provider: None,
            model: Some("discovered".to_owned()),
            context_window: Some(65536),
            max_tokens: Some(32768),
            reasoning: Some(true),
            reasoning_effort: Some("high".to_owned()),
        };
        let item = DiscoveredModel {
            id: "discovered".to_owned(),
            context_window: 128000,
            reasoning: false,
            reasoning_effort: None,
            context_window_provided: false,
            reasoning_provided: false,
        };
        let choice = discovered_choice("p", &entry, Some("key".to_owned()), item, &defaults);
        assert_eq!(choice.model.context_window, 65536);
        assert_eq!(choice.model.max_tokens, 32768);
        assert!(choice.model.reasoning);
        assert_eq!(choice.model.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(choice.max_retries, entry.max_retries);
        assert!(choice.default);

        let explicit = DiscoveredModel {
            id: "discovered".to_owned(),
            context_window: 4096,
            reasoning: false,
            reasoning_effort: Some("low".to_owned()),
            context_window_provided: true,
            reasoning_provided: true,
        };
        let choice = discovered_choice("p", &entry, Some("key".to_owned()), explicit, &defaults);
        assert_eq!(choice.model.context_window, 4096);
        assert!(!choice.model.reasoning);
        assert_eq!(choice.model.reasoning_effort.as_deref(), Some("low"));
        // 发现路径只产纯 base，覆盖由 apply_all_overrides 统一应用。
        assert_eq!(choice.model, choice.base_model);
    }

    #[test]
    fn format_model_list_sorts_current_default_then_provider() {
        let mut choices = vec![
            test_choice("a", "one", Some("k1")),
            test_choice("b", "two", Some("k2")),
            test_choice("c", "three", Some("k3")),
        ];
        choices[1].default = true;
        let model = Model::with_options("three", "c", 8192, false, None);
        let list = format_model_list(&choices, &model);
        assert_eq!(list, "Available models:\n  c/three *\n  b/two\n  a/one");
    }

    #[test]
    fn model_arg_extracts_only_model_command() {
        assert_eq!(model_arg("model"), Some(""));
        assert_eq!(model_arg("model gpt-4o"), Some("gpt-4o"));
        assert_eq!(model_arg("models"), None);
        assert_eq!(model_arg("new"), None);
    }

    #[tokio::test]
    async fn apply_model_command_opens_selector_and_switches() {
        let mut choices = vec![
            test_choice("a", "one", Some("k1")),
            test_choice("b", "two", Some("k2")),
        ];
        let (mut provider, mut model) = runtime_from_choice(&choices[0]).unwrap();
        let (model_ui_tx, mut model_ui_rx) = mpsc::unbounded_channel();
        let (info_tx, mut info_rx) = mpsc::unbounded_channel();
        let (notice_tx, mut notice_rx) = mpsc::unbounded_channel();
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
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
        let env = tc_config::Env::default();

        assert!(
            apply_model_command(
                "",
                &mut ModelCmdCtx {
                    config: &config,
                    env: &env,
                    choices: &mut choices,
                    overrides: &[],
                    provider: &mut provider,
                    model: &mut model,
                    model_ui_tx: &model_ui_tx,
                    info_tx: &info_tx,
                    notice_tx: &notice_tx,
                    events: &events_tx,
                },
            )
            .await
            .is_none()
        );
        match model_ui_rx.recv().await.unwrap() {
            ModelUi::Open {
                choices, search, ..
            } => {
                assert_eq!(choices.len(), 2);
                assert!(choices.iter().any(|choice| choice.current));
                assert!(search.is_empty());
            }
            ModelUi::Update { .. } => panic!("selector should open"),
        }
        assert!(notice_rx.try_recv().is_err());
        assert!(events_rx.try_recv().is_err());

        assert_eq!(
            apply_model_command(
                "b/two",
                &mut ModelCmdCtx {
                    config: &config,
                    env: &env,
                    choices: &mut choices,
                    overrides: &[],
                    provider: &mut provider,
                    model: &mut model,
                    model_ui_tx: &model_ui_tx,
                    info_tx: &info_tx,
                    notice_tx: &notice_tx,
                    events: &events_tx,
                },
            )
            .await,
            Some(tc_config::ModelSelection {
                provider: "b".to_owned(),
                model: "two".to_owned(),
            })
        );
        assert_eq!(model.id, "two");
        assert_eq!(model.provider, "b");
        assert!(
            info_rx
                .recv()
                .await
                .unwrap()
                .contains("model switched to b/two")
        );
        assert!(notice_rx.try_recv().is_err());
        assert!(matches!(
            events_rx.try_recv().unwrap(),
            AgentEvent::ModelSwitched { model } if model == "b/two"
        ));

        assert!(
            apply_model_command(
                "missing",
                &mut ModelCmdCtx {
                    config: &config,
                    env: &env,
                    choices: &mut choices,
                    overrides: &[],
                    provider: &mut provider,
                    model: &mut model,
                    model_ui_tx: &model_ui_tx,
                    info_tx: &info_tx,
                    notice_tx: &notice_tx,
                    events: &events_tx,
                },
            )
            .await
            .is_none()
        );
        match model_ui_rx.recv().await.unwrap() {
            ModelUi::Open { search, .. } => assert_eq!(search, "missing"),
            ModelUi::Update { .. } => panic!("selector should open"),
        }
    }

    #[test]
    fn runtime_from_choice_applies_max_retries() {
        let mut choice = test_choice("p", "m", Some("k"));
        choice.max_retries = 7;
        let (provider, _) = runtime_from_choice(&choice).unwrap();
        assert_eq!(provider.max_retries(), 7);
    }
    #[tokio::test]
    async fn refresh_catalog_total_deadline_reports_honest_status() {
        // server accept 后保持连接不回包：注入 total=1s、per_request=10s，
        // 整体 deadline 先于 client timeout 触发，验证如实报告降级而非挂死。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                // 读请求后保持 socket 不回包，制造半开连接。
                let mut request = [0u8; 4096];
                let _ = socket.read(&mut request).await;
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        });

        let env = Env {
            vars: [("TOYCODE_TEST_KEY".to_owned(), "key".to_owned())]
                .into_iter()
                .collect(),
            ..Env::default()
        };
        let config = config_with_provider(format!("http://{address}/v1"), None);
        let mut choices = Vec::new();
        let report = refresh_catalog_inner(&config, &env, &mut choices, Some("p"), 10, 1).await;
        assert!(
            report.status.contains("Could not refresh"),
            "status: {}",
            report.status
        );
        assert!(report.failures.iter().any(|(id, _)| id == "p"));
    }
}
