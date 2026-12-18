//! 模型目录发现、缓存刷新与失败降级。

use crate::model_cache;
use tc_ai::{DiscoveredModel, LlmProvider};
use tc_config::{self, Config, DefaultConfig, Env, Profile, ProviderEntry};
use tracing::{debug, warn};

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 模型目录刷新超时，失败时降级为已有缓存。
const CATALOG_REFRESH_TIMEOUT_SECS: u64 = 15;
/// 全部 provider 目录刷新的整体 deadline；超时按刷新失败、保留缓存处理。
const CATALOG_REFRESH_TOTAL_TIMEOUT_SECS: u64 = 30;

/// 单个 provider 的刷新任务结果。
type TaskResult = (
    String,
    ProviderEntry,
    Option<String>,
    Result<Vec<DiscoveredModel>, String>,
    Option<String>,
    Option<model_cache::ProviderCacheEntry>,
);

/// 目录刷新的可注入参数：超时、profile 与当前时间，测试可显式控制。
struct RefreshParams {
    /// 单请求超时秒数。
    per_request_secs: u64,
    /// 整体 deadline 秒数。
    total_secs: u64,
    /// 当前构建 profile，决定缓存目录。
    profile: Profile,
    /// 当前 Unix 秒数，判定缓存新鲜度。
    now_secs: u64,
}

/// 目录刷新的可测试入口：参数从常量默认值注入，测试可传短值。
pub(crate) async fn refresh_catalog(
    config: &Config,
    env: &Env,
    choices: &mut Vec<tc_config::ModelChoice>,
    only: Option<&str>,
) -> CatalogReport {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    refresh_catalog_inner(
        config,
        env,
        choices,
        only,
        RefreshParams {
            per_request_secs: CATALOG_REFRESH_TIMEOUT_SECS,
            total_secs: CATALOG_REFRESH_TOTAL_TIMEOUT_SECS,
            profile: Profile::current(),
            now_secs,
        },
    )
    .await
}

async fn refresh_catalog_inner(
    config: &Config,
    env: &Env,
    choices: &mut Vec<tc_config::ModelChoice>,
    only: Option<&str>,
    params: RefreshParams,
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
    // 缓存只读共享给各任务；成功刷新的写入在汇总阶段统一应用。
    let mut cache = model_cache::load(params.profile, env);
    let mut dirty = false;
    // 共用带总超时的 client：连接池共享，且超时覆盖每个请求的
    // 连接+响应全程——reqwest 默认无超时，半开连接会让 send().await
    // 永不返回而拖死整个启动。
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(params.per_request_secs))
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
    // 新鲜缓存命中同步产出候选，不进 join_all，也不会被整体 deadline 波及。
    // 需要发请求的 targets 才进超时等待。
    let mut immediate: Vec<TaskResult> = Vec::new();
    let mut pending: Vec<(String, ProviderEntry)> = Vec::new();
    for (id, entry) in targets.iter() {
        let fresh = cache
            .get(id.as_str())
            .filter(|entry| model_cache::is_fresh(entry, params.now_secs));
        let Some(cached) = fresh else {
            pending.push((id.clone(), entry.clone()));
            continue;
        };
        debug!(provider = %id, "cache hit, skipping refresh");
        // 命中只跳过 HTTP，仍需本地解析 key 供候选使用。
        let resolved = config.resolve(Some(id), env);
        let api_key = resolved.as_ref().ok().map(|value| value.api_key.clone());
        let reason = match resolved {
            Ok(_) => None,
            Err(error) => {
                let issue = tc_config::diagnose_api_key(entry, env);
                warn!(provider = %id, error = %error, "provider key resolution failed");
                Some(
                    issue
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| error.to_string()),
                )
            }
        };
        let models = match api_key.clone() {
            Some(_) => Ok(cached.models.clone()),
            None => Err(reason
                .clone()
                .expect("resolution failure always has a reason")),
        };
        immediate.push((id.clone(), entry.clone(), api_key, models, reason, None));
    }
    // 文案分母：正常路径按全部目标 provider 计；deadline 路径只计
    // 真正发起请求者（新鲜命中未被波及，不算失败）。
    let pending_ids: Vec<String> = pending.iter().map(|(id, _)| id.clone()).collect();
    let pending_failed = pending.len();
    let total_targets = targets.len();
    let found_or_deadline = tokio::time::timeout(
        Duration::from_secs(params.total_secs),
        futures::future::join_all(pending.into_iter().map(|(id, entry)| {
            let client = &client;
            let cache = &cache;
            async move {
                // 无新鲜缓存：解析 key 后请求；失败时降级到过期缓存。
                let resolved = config.resolve(Some(&id), env);
                let api_key = resolved.as_ref().ok().map(|value| value.api_key.clone());
                let key_reason = match resolved {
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
                let fetch = match api_key.clone() {
                    Some(key) => {
                        // 模型发现端点与 stream 协议无关：OpenAI 两种 kind 均用
                        // 默认 Completions，Anthropic 用原生双头。
                        let provider: LlmProvider = match entry.kind.as_str() {
                            "anthropic" => tc_ai::AnthropicProvider::with_client_timeout(
                                entry.base_url.clone(),
                                key,
                                client.clone(),
                                params.per_request_secs,
                            )
                            .into(),
                            _ => tc_ai::OpenAiProvider::with_client_timeout(
                                entry.base_url.clone(),
                                key,
                                client.clone(),
                                params.per_request_secs,
                            )
                            .into(),
                        };
                        match provider.fetch_models().await {
                            Ok(models) => Ok(models),
                            Err(error) => Err(discovery_failure_reason(&error)),
                        }
                    }
                    None => Err(key_reason
                        .clone()
                        .expect("resolution failure always has a reason")),
                };
                // 失败但有过期缓存：降级兜底；key 缺失时同样走此分支。
                // failure_reason 即使降级也携带，供 TUI 提示失败。
                let failure_reason = match &fetch {
                    Ok(_) => key_reason,
                    Err(reason) => Some(reason.clone()),
                };
                // 只有 fetch 真正成功才推进时间戳；降级可用不等于刷新成功，
                // 否则失败后 4 小时内零 HTTP、不再提示，掩盖配置错误。
                let cache_write = match &fetch {
                    Ok(models) => Some(model_cache::ProviderCacheEntry {
                        refreshed_at: params.now_secs,
                        models: models.clone(),
                    }),
                    Err(_) => None,
                };
                if cache_write.is_some() {
                    debug!(provider = %id, "cache refreshed");
                }
                let models = match fetch {
                    Ok(models) => Ok(models),
                    Err(reason) => match cache.get(id.as_str()) {
                        Some(cached) => {
                            debug!(provider = %id, "falling back to cached models");
                            Ok(cached.models.clone())
                        }
                        None => Err(reason),
                    },
                };
                (
                    id.clone(),
                    entry.clone(),
                    api_key,
                    models,
                    failure_reason,
                    cache_write,
                )
            }
        })),
    )
    .await;
    // deadline 超时后挂起任务被 drop，已完成的候选无法区分；
    // 对 pending 全部按 deadline 失败处理：有缓存且 key 可解析则降级，
    // 否则仅记失败。immediate（新鲜命中）不受波及。
    let results: Vec<TaskResult> = match found_or_deadline {
        Ok(found) => {
            let mut results = immediate;
            results.extend(found);
            results
        }
        Err(_) => {
            warn!(
                deadline_secs = params.total_secs,
                providers = pending_failed,
                "model catalog refresh exceeded total deadline; showing cached models"
            );
            let mut results = immediate;
            // deadline 分支未推进时间戳；缓存通常未变更，仅在已有条目时确保落盘。
            if cache.has_any() {
                model_cache::save(params.profile, env, &cache);
            }
            results.extend(apply_deadline_cache_fallback(
                config,
                env,
                &cache,
                &pending_ids,
                "catalog refresh exceeded total deadline; cached models shown",
            ));
            results
        }
    };
    let mut failed: Vec<(String, String)> = Vec::new();
    for (id, entry, api_key, models, failure_reason, cache_write) in results {
        if let Some(entry_cache) = cache_write {
            cache.insert(id.clone(), entry_cache);
            dirty = true;
        }
        match models {
            Ok(models) => {
                if api_key.is_none() {
                    // key 缺失的候选不可切换，跳过并如实记失败。
                    failed.push((
                        id,
                        failure_reason.unwrap_or_else(|| "API key missing".to_owned()),
                    ));
                    continue;
                }
                for item in models {
                    choices.push(discovered_choice(
                        &id,
                        &entry,
                        api_key.clone(),
                        item,
                        &config.defaults,
                    ));
                }
                if let Some(reason) = failure_reason {
                    // 缓存降级：候选已产出，仍需向 TUI 提示失败。
                    warn!(
                        provider = %id,
                        error = %reason,
                        "model catalog refresh failed; cached models shown"
                    );
                    failed.push((id, reason));
                }
            }
            Err(reason) => {
                warn!(provider = %id, error = %reason, "model catalog refresh failed");
                failed.push((id, reason));
            }
        }
    }
    if dirty {
        model_cache::save(params.profile, env, &cache);
    }
    let status = if failed.is_empty() {
        "Model catalogs refreshed.".to_owned()
    } else {
        with_failure_details(
            format!(
                "Could not refresh {} of {} provider(s); showing cached models",
                failed.len(),
                total_targets
            ),
            &failed,
        )
    };
    CatalogReport {
        status,
        failures: failed,
    }
}

/// deadline 超时后的缓存降级：无缓存或 key 未解析则仅记失败。
fn apply_deadline_cache_fallback(
    config: &Config,
    env: &Env,
    cache: &model_cache::ModelCatalogCache,
    targets_ids: &[String],
    reason: &str,
) -> Vec<TaskResult> {
    // 任务被 drop，其内解析的 key 不可复用；此处同步重解析（纯本地）。
    // 有缓存则降级产出候选，仍记失败；无缓存或 key 未解析则仅记失败。
    let mut results = Vec::new();
    for id in targets_ids {
        // targets_ids 源自 config.providers，条目必然存在；断言防未来口径漂移。
        let entry = config
            .providers
            .get(id)
            .expect("target id must exist in config");
        let api_key = match config.resolve(Some(id), env) {
            Ok(resolved) => resolved.api_key,
            Err(_) => {
                results.push((
                    id.clone(),
                    entry.clone(),
                    None,
                    Err(reason.to_owned()),
                    Some(reason.to_owned()),
                    None,
                ));
                continue;
            }
        };
        let Some(cached) = cache.get(id.as_str()) else {
            results.push((
                id.clone(),
                entry.clone(),
                Some(api_key),
                Err(reason.to_owned()),
                Some(reason.to_owned()),
                None,
            ));
            continue;
        };
        debug!(provider = %id, "deadline exceeded, falling back to cached models");
        results.push((
            id.clone(),
            entry.clone(),
            Some(api_key),
            Ok(cached.models.clone()),
            Some(reason.to_owned()),
            None,
        ));
    }
    results
}

/// 在状态摘要后追加逐 provider 失败明细，与欢迎区诊断同文案。
fn with_failure_details(status: String, failures: &[(String, String)]) -> String {
    let mut text = status;
    for (id, reason) in failures {
        text.push_str(&format!("\nProvider {id} unavailable: {reason}"));
    }
    text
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
        // 动态发现的模型默认走服务商短档缓存，不声明长保留能力。
        cache: tc_ai::CacheConfig {
            cache_retention: tc_ai::CacheRetention::Short,
            supports_long_cache_retention: false,
            prompt_cache_key_mode: tc_ai::PromptCacheKeyMode::Auto,
            session_affinity: tc_ai::SessionAffinity::Auto,
            session_affinity_format: tc_ai::SessionAffinityFormat::Auto,
            supports_explicit_prompt_cache_mode: false,
        },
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
                name: Some("P".to_owned()),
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

    #[test]
    fn discovered_choice_applies_defaults_when_endpoint_omits_metadata() {
        let entry = ProviderEntry {
            id: "p".to_owned(),
            name: Some("P".to_owned()),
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

        let config = config_with_provider(format!("http://{address}/v1"), None);
        let mut choices = Vec::new();
        let (env, profile) = isolated_env(&std::env::temp_dir());
        let report = refresh_catalog_inner(
            &config,
            &env,
            &mut choices,
            Some("p"),
            RefreshParams {
                per_request_secs: 10,
                total_secs: 1,
                profile,
                now_secs: 1_765_000_000,
            },
        )
        .await;
        assert!(
            report.status.contains("Could not refresh"),
            "status: {}",
            report.status
        );
        assert!(report.failures.iter().any(|(id, _)| id == "p"));
    }

    /// 隔离缓存的测试环境：显式 Profile::Dev + 临时 cwd。
    fn isolated_env(root: &std::path::Path) -> (tc_config::Env, Profile) {
        (
            tc_config::Env {
                cwd: Some(root.to_owned()),
                ..tc_config::Env::default()
            },
            Profile::Dev,
        )
    }

    /// 构造带测试 key 的 env（Env 未派生 Clone，手工重建字段）。
    fn env_with_key(base: &tc_config::Env) -> tc_config::Env {
        tc_config::Env {
            cwd: base.cwd.clone(),
            config_dir: base.config_dir.clone(),
            cache_dir: base.cache_dir.clone(),
            data_dir: base.data_dir.clone(),
            vars: [("TOYCODE_TEST_KEY".to_owned(), "key".to_owned())]
                .into_iter()
                .collect(),
        }
    }

    /// 向缓存写入指定 provider 的条目。
    fn seed_cache(env: &tc_config::Env, id: &str, refreshed_at: u64, models: Vec<DiscoveredModel>) {
        let mut cache = model_cache::load(Profile::Dev, env);
        cache.insert(
            id.to_owned(),
            model_cache::ProviderCacheEntry {
                refreshed_at,
                models,
            },
        );
        model_cache::save(Profile::Dev, env, &cache);
    }

    fn cached_model(id: &str) -> DiscoveredModel {
        DiscoveredModel {
            id: id.to_owned(),
            context_window: 64_000,
            reasoning: true,
            reasoning_effort: None,
            context_window_provided: true,
            reasoning_provided: true,
        }
    }

    /// 持有 mock 服务句柄与请求计数，供缓存用例复用。
    struct MockCatalog {
        /// 接收请求的地址。
        address: String,
        /// 已收到的请求数。
        requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl MockCatalog {
        /// 启动一个返回指定状态码的 mock 服务。
        async fn responding(status: &'static str) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = requests.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let mut request = [0u8; 4096];
                    let _ = socket.read(&mut request).await;
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{{\"object\":\"list\",\"data\":[]}}"
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    socket.shutdown().await.unwrap();
                }
            });
            Self {
                address: format!("http://{address}/v1"),
                requests,
            }
        }

        /// 启动一个接受连接但不回包的 mock 服务（制造超时）。
        async fn silent() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = requests.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let mut request = [0u8; 4096];
                    let _ = socket.read(&mut request).await;
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
            });
            Self {
                address: format!("http://{address}/v1"),
                requests,
            }
        }

        /// 返回已收到的请求数。
        fn count(&self) -> usize {
            self.requests.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[tokio::test]
    async fn refresh_catalog_cache_hit_skips_http_request() {
        let root = std::env::temp_dir().join(format!("toycode-cache-hit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (env, profile) = isolated_env(&root);
        let catalog = MockCatalog::silent().await;
        let env_with_key = env_with_key(&env);

        seed_cache(&env, "p", 1_765_000_000, vec![cached_model("cached-model")]);
        let config = config_with_provider(catalog.address.clone(), None);
        let mut choices = Vec::new();
        let report = refresh_catalog_inner(
            &config,
            &env_with_key,
            &mut choices,
            Some("p"),
            RefreshParams {
                per_request_secs: 5,
                total_secs: 30,
                profile,
                now_secs: 1_765_000_000 + 60,
            },
        )
        .await;
        assert_eq!(catalog.count(), 0, "fresh cache must not hit the network");
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].model.id, "cached-model");
        assert_eq!(choices[0].api_key.as_deref(), Some("key"));
        assert!(report.failures.is_empty());
        assert_eq!(report.status, "Model catalogs refreshed.");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn refresh_catalog_cache_hit_reports_missing_key() {
        let root =
            std::env::temp_dir().join(format!("toycode-cache-hit-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (env, profile) = isolated_env(&root);
        let catalog = MockCatalog::silent().await;
        seed_cache(&env, "p", 1_765_000_000, vec![cached_model("cached-model")]);
        let config = config_with_provider(catalog.address.clone(), None);
        let mut choices = Vec::new();
        // Env 不含 key：新鲜命中仍需本地解析 key，失败则不产出候选。
        let report = refresh_catalog_inner(
            &config,
            &env,
            &mut choices,
            Some("p"),
            RefreshParams {
                per_request_secs: 5,
                total_secs: 30,
                profile,
                now_secs: 1_765_000_000 + 60,
            },
        )
        .await;
        assert_eq!(catalog.count(), 0);
        assert!(choices.is_empty(), "no candidate without api key");
        assert!(report.failures.iter().any(|(id, _)| id == "p"));
        assert!(
            report
                .failures
                .iter()
                .any(|(_, reason)| reason.contains("TOYCODE_TEST_KEY")),
            "failures: {:?}",
            report.failures
        );
        assert!(
            report.status.contains("Provider p unavailable:"),
            "status: {}",
            report.status
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn refresh_catalog_expired_cache_degrades_on_failure() {
        let root =
            std::env::temp_dir().join(format!("toycode-cache-expired-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (env, profile) = isolated_env(&root);
        let catalog = MockCatalog::responding("401 Unauthorized").await;
        seed_cache(&env, "p", 1_700_000_000, vec![cached_model("cached-model")]);
        let env_with_key = env_with_key(&env);
        let config = config_with_provider(catalog.address.clone(), None);
        let mut choices = Vec::new();
        let report = refresh_catalog_inner(
            &config,
            &env_with_key,
            &mut choices,
            Some("p"),
            RefreshParams {
                per_request_secs: 5,
                total_secs: 30,
                profile,
                now_secs: 1_765_000_000,
            },
        )
        .await;
        assert_eq!(catalog.count(), 1, "expired cache must re-request");
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].model.id, "cached-model");
        assert!(report.failures.iter().any(|(id, _)| id == "p"));
        assert!(
            report
                .failures
                .iter()
                .any(|(_, reason)| reason.contains("401")),
            "failures: {:?}",
            report.failures
        );
        assert!(report.status.contains("Could not refresh"));
        assert!(
            report.status.contains("Provider p unavailable:"),
            "status: {}",
            report.status
        );
        // 失败降级不得推进时间戳：下次仍会重试。
        let reloaded = model_cache::load(profile, &env);
        assert_eq!(
            reloaded.get("p").map(|entry| entry.refreshed_at),
            Some(1_700_000_000),
            "failed refresh must not advance refreshed_at"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn refresh_catalog_success_writes_cache_and_avoids_second_request() {
        let root = std::env::temp_dir().join(format!("toycode-cache-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (env, profile) = isolated_env(&root);
        let catalog = MockCatalog::responding("200 OK").await;
        let env_with_key = env_with_key(&env);
        let config = config_with_provider(catalog.address.clone(), None);
        let now = 1_765_000_000;
        let mut choices = Vec::new();
        let report = refresh_catalog_inner(
            &config,
            &env_with_key,
            &mut choices,
            Some("p"),
            RefreshParams {
                per_request_secs: 5,
                total_secs: 30,
                profile,
                now_secs: now,
            },
        )
        .await;
        assert_eq!(report.status, "Model catalogs refreshed.");
        assert_eq!(catalog.count(), 1);
        assert!(choices.is_empty(), "mock returns an empty catalog");
        // 第二次调用：刷新已落盘且新鲜，零 HTTP。
        let report = refresh_catalog_inner(
            &config,
            &env_with_key,
            &mut choices,
            Some("p"),
            RefreshParams {
                per_request_secs: 5,
                total_secs: 30,
                profile,
                now_secs: now + 60,
            },
        )
        .await;
        assert_eq!(catalog.count(), 1, "second call must be served from cache");
        assert_eq!(report.status, "Model catalogs refreshed.");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn refresh_catalog_deadline_degrades_with_cached_models() {
        let root =
            std::env::temp_dir().join(format!("toycode-cache-deadline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (env, profile) = isolated_env(&root);
        let catalog = MockCatalog::silent().await;
        seed_cache(&env, "p", 1_700_000_000, vec![cached_model("cached-model")]);
        let env_with_key = env_with_key(&env);
        let config = config_with_provider(catalog.address.clone(), None);
        let mut choices = Vec::new();
        let report = refresh_catalog_inner(
            &config,
            &env_with_key,
            &mut choices,
            Some("p"),
            RefreshParams {
                per_request_secs: 10,
                total_secs: 1,
                profile,
                now_secs: 1_765_000_000,
            },
        )
        .await;
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].model.id, "cached-model");
        assert_eq!(choices[0].api_key.as_deref(), Some("key"));
        assert!(report.failures.iter().any(|(id, _)| id == "p"));
        assert!(report.status.contains("Could not refresh"));
        assert!(
            report.status.contains("Provider p unavailable:"),
            "status: {}",
            report.status
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn refresh_catalog_deadline_without_key_skips_cached_candidate() {
        let root =
            std::env::temp_dir().join(format!("toycode-cache-deadline-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (env, profile) = isolated_env(&root);
        let catalog = MockCatalog::silent().await;
        seed_cache(&env, "p", 1_700_000_000, vec![cached_model("cached-model")]);
        let config = config_with_provider(catalog.address.clone(), None);
        let mut choices = Vec::new();
        // key 未解析：不产出候选，仅记失败。
        let report = refresh_catalog_inner(
            &config,
            &env,
            &mut choices,
            Some("p"),
            RefreshParams {
                per_request_secs: 10,
                total_secs: 1,
                profile,
                now_secs: 1_765_000_000,
            },
        )
        .await;
        assert!(choices.is_empty(), "must not push api_key: None candidate");
        assert!(report.failures.iter().any(|(id, _)| id == "p"));
        assert!(report.status.contains("Could not refresh"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn refresh_catalog_deadline_spares_fresh_cache_hit_provider() {
        let root = std::env::temp_dir().join(format!(
            "toycode-cache-deadline-spare-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let (env, profile) = isolated_env(&root);
        let hang = MockCatalog::silent().await;
        let mut providers = std::collections::BTreeMap::new();
        providers.insert(
            "fresh".to_owned(),
            ProviderEntry {
                id: "fresh".to_owned(),
                name: Some("Fresh".to_owned()),
                kind: "openai-completions".to_owned(),
                base_url: "http://127.0.0.1:1/v1".to_owned(),
                default_model: None,
                models: Vec::new(),
                api_key_env: "TOYCODE_TEST_KEY".to_owned(),
                env_file: None,
                timeout: 30,
                max_retries: 2,
            },
        );
        providers.insert(
            "hang".to_owned(),
            ProviderEntry {
                id: "hang".to_owned(),
                name: Some("Hang".to_owned()),
                kind: "openai-completions".to_owned(),
                base_url: hang.address.clone(),
                default_model: None,
                models: Vec::new(),
                api_key_env: "TOYCODE_TEST_KEY".to_owned(),
                env_file: None,
                timeout: 30,
                max_retries: 2,
            },
        );
        let config = Config {
            agent: tc_config::AgentConfig::default(),
            defaults: DefaultConfig::default(),
            logging: tc_config::LoggingConfig::default(),
            session: tc_config::SessionConfig::default(),
            display: tc_config::DisplayConfig::default(),
            tools: tc_config::ToolsConfig::default(),
            overrides: Vec::new(),
            providers,
        };
        seed_cache(
            &env,
            "fresh",
            1_765_000_000,
            vec![cached_model("cached-model")],
        );
        let env_with_key = env_with_key(&env);
        let mut choices = Vec::new();
        let now = 1_765_000_000 + 60;
        let report = refresh_catalog_inner(
            &config,
            &env_with_key,
            &mut choices,
            None,
            RefreshParams {
                per_request_secs: 10,
                total_secs: 1,
                profile,
                now_secs: now,
            },
        )
        .await;
        // 新鲜命中的 fresh 不应被 hang 的超时误判为失败。
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].provider, "fresh");
        assert_eq!(choices[0].api_key.as_deref(), Some("key"));
        assert!(
            !report.failures.iter().any(|(id, _)| id == "fresh"),
            "failures: {:?}",
            report.failures
        );
        assert!(report.failures.iter().any(|(id, _)| id == "hang"));
        assert!(
            report
                .status
                .contains("Could not refresh 1 of 2 provider(s)"),
            "分母按全部目标 provider 计: {}",
            report.status
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn refresh_catalog_success_status_counts_all_targets() {
        // A 新鲜命中但 key 解析失败、B 请求成功时，
        // 分母应为全部目标（2），而非仅发起请求者（1）。
        let root =
            std::env::temp_dir().join(format!("toycode-cache-denominator-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (env, profile) = isolated_env(&root);
        let ok = MockCatalog::responding("200 OK").await;
        let mut providers = std::collections::BTreeMap::new();
        providers.insert(
            "fresh".to_owned(),
            ProviderEntry {
                id: "fresh".to_owned(),
                name: Some("Fresh".to_owned()),
                kind: "openai-completions".to_owned(),
                base_url: "http://127.0.0.1:1/v1".to_owned(),
                default_model: None,
                models: Vec::new(),
                api_key_env: "TOYCODE_MISSING_KEY".to_owned(),
                env_file: None,
                timeout: 30,
                max_retries: 2,
            },
        );
        providers.insert(
            "ok".to_owned(),
            ProviderEntry {
                id: "ok".to_owned(),
                name: Some("Ok".to_owned()),
                kind: "openai-completions".to_owned(),
                base_url: ok.address.clone(),
                default_model: None,
                models: Vec::new(),
                api_key_env: "TOYCODE_TEST_KEY".to_owned(),
                env_file: None,
                timeout: 30,
                max_retries: 2,
            },
        );
        let config = Config {
            agent: tc_config::AgentConfig::default(),
            defaults: DefaultConfig::default(),
            logging: tc_config::LoggingConfig::default(),
            session: tc_config::SessionConfig::default(),
            display: tc_config::DisplayConfig::default(),
            tools: tc_config::ToolsConfig::default(),
            overrides: Vec::new(),
            providers,
        };
        seed_cache(
            &env,
            "fresh",
            1_765_000_000,
            vec![cached_model("cached-model")],
        );
        let env_with_key = env_with_key(&env);
        let mut choices = Vec::new();
        let report = refresh_catalog_inner(
            &config,
            &env_with_key,
            &mut choices,
            None,
            RefreshParams {
                per_request_secs: 5,
                total_secs: 30,
                profile,
                now_secs: 1_765_000_000 + 60,
            },
        )
        .await;
        // fresh 命中但 key 缺失：记失败；ok 请求成功。
        assert!(report.failures.iter().any(|(id, _)| id == "fresh"));
        assert!(!report.failures.iter().any(|(id, _)| id == "ok"));
        assert!(
            report
                .status
                .contains("Could not refresh 1 of 2 provider(s)"),
            "分母应为全部目标: {}",
            report.status
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
