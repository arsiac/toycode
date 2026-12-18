//! TOML 配置加载与 Raw 结构反序列化。

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};
use tracing::warn;

use super::paths::{config_dirs, config_file_path, data_dir, resolve_env_file};
use super::{
    AgentConfig, CONFIG_FILE, Config, ConfigError, DEFAULT_CONFIG, DEFAULT_CONTEXT_WINDOW,
    DEFAULT_HARD_RESERVE_TOKENS, DEFAULT_KEEP_DAYS, DEFAULT_LOG_LEVEL, DEFAULT_MAX_RETRIES,
    DEFAULT_MAX_TOKENS, DEFAULT_MAX_TURNS, DEFAULT_PROVIDER_TIMEOUT_SECS, DEFAULT_REASONING,
    DEFAULT_RESERVE_TOKENS, DEFAULT_SESSION_KEEP_DAYS, DEFAULT_SHOW_THINKING, DefaultConfig,
    DisplayConfig, LoggingConfig, MAX_RETRIES_LIMIT, ModelEntry, ModelOverride, OverrideSource,
    PARAMS_FILE, Profile, ProviderEntry, SessionConfig, ToolsConfig,
};

/// 解析缓存保留档位；非法值 warn 后回退 short，不让缓存配置打挂启动。
fn parse_cache_retention(raw: Option<&str>) -> tc_ai::CacheRetention {
    match raw {
        Some("short") | None => tc_ai::CacheRetention::Short,
        Some("long") => tc_ai::CacheRetention::Long,
        Some("none") => tc_ai::CacheRetention::None,
        Some(value) => {
            warn!(value, "invalid cache_retention; falling back to short");
            tc_ai::CacheRetention::Short
        }
    }
}

/// 解析 prompt_cache_key 发送模式；非法值 warn 后回退 auto。
fn parse_prompt_cache_key_mode(raw: Option<&str>) -> tc_ai::PromptCacheKeyMode {
    match raw {
        Some("auto") | None => tc_ai::PromptCacheKeyMode::Auto,
        Some("enabled") => tc_ai::PromptCacheKeyMode::Enabled,
        Some("disabled") => tc_ai::PromptCacheKeyMode::Disabled,
        Some(value) => {
            warn!(value, "invalid prompt_cache_key_mode; falling back to auto");
            tc_ai::PromptCacheKeyMode::Auto
        }
    }
}

/// 解析亲和头开关；非法值 warn 后回退 auto。
fn parse_session_affinity(raw: Option<&str>) -> tc_ai::SessionAffinity {
    match raw {
        Some("auto") | None => tc_ai::SessionAffinity::Auto,
        Some("enabled") => tc_ai::SessionAffinity::Enabled,
        Some("disabled") => tc_ai::SessionAffinity::Disabled,
        Some(value) => {
            warn!(value, "invalid session_affinity; falling back to auto");
            tc_ai::SessionAffinity::Auto
        }
    }
}

/// 解析亲和头格式；非法值 warn 后回退 auto。
fn parse_session_affinity_format(raw: Option<&str>) -> tc_ai::SessionAffinityFormat {
    match raw {
        Some("auto") | None => tc_ai::SessionAffinityFormat::Auto,
        Some("openai") => tc_ai::SessionAffinityFormat::OpenAi,
        Some("openai-nosession") => tc_ai::SessionAffinityFormat::OpenAiNoSession,
        Some("openrouter") => tc_ai::SessionAffinityFormat::OpenRouter,
        Some(value) => {
            warn!(
                value,
                "invalid session_affinity_format; falling back to auto"
            );
            tc_ai::SessionAffinityFormat::Auto
        }
    }
}

/// 在候选目录中查找并加载第一份存在的配置；没有配置时生成默认配置。
pub fn load(profile: Profile, env: &super::Env) -> Result<Config, ConfigError> {
    let dirs = config_dirs(profile, env);
    for dir in &dirs {
        let path = dir.join(CONFIG_FILE);
        if !path.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&path).map_err(ConfigError::Read)?;
        return parse_config(&text, dir);
    }
    Ok(load_or_generate(&config_file_path(profile, env)))
}

/// 配置缺失时写入模板并返回配置，写盘或解析失败回退内存默认。
fn load_or_generate(path: &Path) -> Config {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let mut readable = false;
    if std::fs::create_dir_all(dir).is_ok() {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(mut file) => {
                if file.write_all(DEFAULT_CONFIG.as_bytes()).is_ok() {
                    readable = true;
                } else {
                    let _ = std::fs::remove_file(path);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => readable = true,
            Err(_) => {}
        }
    }
    if readable
        && let Ok(text) = std::fs::read_to_string(path)
        && let Ok(config) = parse_config(&text, dir)
    {
        return config;
    }
    parse_config(DEFAULT_CONFIG, dir).expect("bundled default config is valid")
}

/// 解析配置文本，按所在目录定位 env_file。
fn parse_config(text: &str, dir: &Path) -> Result<Config, ConfigError> {
    let raw: RawConfig = toml::from_str(text).map_err(ConfigError::Parse)?;
    let defaults = match raw.default {
        Some(RawDefault::Provider(provider)) => DefaultConfig {
            provider: Some(provider),
            ..DefaultConfig::default()
        },
        Some(RawDefault::Config(value)) => DefaultConfig {
            provider: value.provider,
            model: value.model,
            context_window: value.context_window,
            max_tokens: value.max_tokens,
            reasoning: value.reasoning,
            reasoning_effort: value.reasoning_effort,
        },
        None => DefaultConfig::default(),
    };
    if defaults.context_window == Some(0) {
        return Err(ConfigError::InvalidContextWindow);
    }
    if defaults.max_tokens == Some(0) {
        return Err(ConfigError::InvalidMaxTokens);
    }
    let logging = match raw.logging {
        Some(value) => LoggingConfig {
            level: value.level.unwrap_or_else(|| DEFAULT_LOG_LEVEL.to_owned()),
            keep_days: value.keep_days.unwrap_or(DEFAULT_KEEP_DAYS),
        },
        None => LoggingConfig::default(),
    };
    if logging.keep_days == 0 {
        return Err(ConfigError::InvalidKeepDays);
    }
    let session = match raw.session {
        Some(value) => SessionConfig {
            keep_days: value.keep_days.unwrap_or(DEFAULT_SESSION_KEEP_DAYS),
        },
        None => SessionConfig::default(),
    };
    if session.keep_days == 0 {
        return Err(ConfigError::InvalidSessionKeepDays);
    }
    let display = match raw.display {
        Some(value) => DisplayConfig {
            thinking: value.thinking.unwrap_or(DEFAULT_SHOW_THINKING),
        },
        None => DisplayConfig::default(),
    };
    let agent = match raw.agent {
        Some(value) => AgentConfig {
            max_turns: value.max_turns.unwrap_or(DEFAULT_MAX_TURNS),
            reserve_tokens: value.reserve_tokens.unwrap_or(DEFAULT_RESERVE_TOKENS),
            hard_reserve_tokens: value
                .hard_reserve_tokens
                .unwrap_or(DEFAULT_HARD_RESERVE_TOKENS),
        },
        None => AgentConfig::default(),
    };
    if agent.hard_reserve_tokens > agent.reserve_tokens {
        return Err(ConfigError::InvalidHardReserveTokens);
    }
    let tools = raw
        .tools
        .map_or_else(ToolsConfig::default, |value| ToolsConfig {
            enabled: value.enabled.unwrap_or_default(),
            disabled: value.disabled.unwrap_or_default(),
        });
    let mut providers = BTreeMap::new();
    for (id, entry) in raw.provider {
        if entry.model.is_some() {
            return Err(ConfigError::RemovedModelField(id));
        }
        if entry.api_key_env.trim().is_empty() {
            return Err(ConfigError::EmptyApiKeyEnv);
        }
        let env_file = match entry.env_file {
            Some(name) => Some(resolve_env_file(&name, dir)?),
            None => None,
        };
        let mut models = Vec::new();
        for model in entry.models.unwrap_or_default() {
            if model.context_window == Some(0) {
                return Err(ConfigError::InvalidContextWindow);
            }
            if model.max_tokens == Some(0) {
                return Err(ConfigError::InvalidMaxTokens);
            }
            models.push(ModelEntry {
                id: model.id,
                context_window: model
                    .context_window
                    .or(defaults.context_window)
                    .unwrap_or(DEFAULT_CONTEXT_WINDOW),
                max_tokens: model
                    .max_tokens
                    .or(defaults.max_tokens)
                    .unwrap_or(DEFAULT_MAX_TOKENS),
                reasoning: model
                    .reasoning
                    .or(defaults.reasoning)
                    .unwrap_or(DEFAULT_REASONING),
                reasoning_effort: model
                    .reasoning_effort
                    .or_else(|| defaults.reasoning_effort.clone()),
                cache: tc_ai::CacheConfig {
                    cache_retention: parse_cache_retention(model.cache_retention.as_deref()),
                    supports_long_cache_retention: model
                        .supports_long_cache_retention
                        .unwrap_or(false),
                    prompt_cache_key_mode: parse_prompt_cache_key_mode(
                        model.prompt_cache_key_mode.as_deref(),
                    ),
                    session_affinity: parse_session_affinity(model.session_affinity.as_deref()),
                    session_affinity_format: parse_session_affinity_format(
                        model.session_affinity_format.as_deref(),
                    ),
                    supports_explicit_prompt_cache_mode: model
                        .supports_explicit_prompt_cache_mode
                        .unwrap_or(false),
                },
            });
        }
        let max_retries = entry.max_retries.unwrap_or(DEFAULT_MAX_RETRIES);
        let max_retries = if max_retries > MAX_RETRIES_LIMIT {
            warn!(
                provider = %id,
                configured = max_retries,
                limit = MAX_RETRIES_LIMIT,
                "max_retries clamped to limit"
            );
            MAX_RETRIES_LIMIT
        } else {
            max_retries
        };
        providers.insert(
            id.clone(),
            ProviderEntry {
                name: entry.name,
                id,
                kind: entry
                    .kind
                    .unwrap_or_else(|| "openai-completions".to_owned()),
                base_url: entry.base_url,
                default_model: entry.default_model,
                models,
                api_key_env: entry.api_key_env,
                env_file,
                timeout: entry.timeout.unwrap_or(DEFAULT_PROVIDER_TIMEOUT_SECS),
                max_retries,
            },
        );
    }
    let overrides = parse_overrides(raw.override_, &providers)?;
    Ok(Config {
        agent,
        defaults,
        logging,
        session,
        display,
        tools,
        overrides,
        providers,
    })
}

/// 解析 config.toml 的 [[override]]，仅 Config 层并严格校验。
// 同一 (provider, model) 重复、provider 不存在或字段全空均报错。
fn parse_overrides(
    raw: Vec<RawOverride>,
    providers: &BTreeMap<String, ProviderEntry>,
) -> Result<Vec<ModelOverride>, ConfigError> {
    let mut seen = BTreeMap::new();
    let mut result = Vec::with_capacity(raw.len());
    for item in raw {
        if !providers.contains_key(&item.provider) {
            return Err(ConfigError::OverrideProviderNotFound(item.provider));
        }
        let key = (item.provider.clone(), item.model.clone());
        if seen.contains_key(&key) {
            return Err(ConfigError::DuplicateOverride(key.0, key.1));
        }
        seen.insert(key, ());
        if item.context_window == Some(0) {
            return Err(ConfigError::InvalidContextWindow);
        }
        if item.max_tokens == Some(0) {
            return Err(ConfigError::InvalidMaxTokens);
        }
        if item.context_window.is_none()
            && item.max_tokens.is_none()
            && item.reasoning.is_none()
            && item.reasoning_effort.is_none()
        {
            return Err(ConfigError::EmptyOverride(item.provider, item.model));
        }
        result.push(ModelOverride {
            provider: item.provider,
            model: item.model,
            source: OverrideSource::Config,
            context_window: item.context_window,
            max_tokens: item.max_tokens,
            reasoning: item.reasoning,
            reasoning_effort: item.reasoning_effort,
        });
    }
    Ok(result)
}

/// 读取 override.toml 的指令覆盖；宽容处理非法条目，不阻断启动。
// provider 不存在、字段非法或全空的条目被忽略并记日志。
pub fn load_overrides(profile: Profile, env: &super::Env) -> Vec<ModelOverride> {
    let path = data_dir(profile, env).join(PARAMS_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            warn!(path = %path.display(), error = %error, "failed to read params file");
            return Vec::new();
        }
    };
    let raw: RawParams = match toml::from_str(&text) {
        Ok(raw) => raw,
        Err(error) => {
            warn!(path = %path.display(), error = %error, "failed to parse params file");
            return Vec::new();
        }
    };
    let mut seen = BTreeMap::new();
    let mut result = Vec::with_capacity(raw.override_.len());
    for item in raw.override_ {
        let key = (item.provider.clone(), item.model.clone());
        if seen.contains_key(&key) {
            warn!(provider = %item.provider, model = %item.model, "duplicate params override ignored");
            continue;
        }
        if item.context_window == Some(0) {
            warn!(provider = %item.provider, model = %item.model, "invalid context_window ignored");
            continue;
        }
        if item.max_tokens == Some(0) {
            warn!(provider = %item.provider, model = %item.model, "invalid max_tokens ignored");
            continue;
        }
        if item.context_window.is_none()
            && item.max_tokens.is_none()
            && item.reasoning.is_none()
            && item.reasoning_effort.is_none()
        {
            warn!(provider = %item.provider, model = %item.model, "empty params override ignored");
            continue;
        }
        seen.insert(key, ());
        result.push(ModelOverride {
            provider: item.provider,
            model: item.model,
            source: OverrideSource::Params,
            context_window: item.context_window,
            max_tokens: item.max_tokens,
            reasoning: item.reasoning,
            reasoning_effort: item.reasoning_effort,
        });
    }
    result
}

/// 原子写入指令覆盖到 override.toml。
// 先写临时文件再 rename，失败仅记录日志，不影响会话。
pub fn save_overrides(profile: Profile, env: &super::Env, overrides: &[ModelOverride]) {
    let dir = data_dir(profile, env);
    if let Err(error) = std::fs::create_dir_all(&dir) {
        warn!(path = %dir.display(), error = %error, "failed to create data directory");
        return;
    }
    let items: Vec<RawOverride> = overrides
        .iter()
        .filter(|item| item.source == OverrideSource::Params)
        .map(|item| RawOverride {
            provider: item.provider.clone(),
            model: item.model.clone(),
            context_window: item.context_window,
            max_tokens: item.max_tokens,
            reasoning: item.reasoning,
            reasoning_effort: item.reasoning_effort.clone(),
        })
        .collect();
    let params = RawParams { override_: items };
    let text = match toml::to_string(&params) {
        Ok(text) => text,
        Err(error) => {
            warn!(error = %error, "failed to serialize params");
            return;
        }
    };
    let tmp = dir.join(format!("params.{}.tmp", std::process::id()));
    if let Err(error) = std::fs::write(&tmp, text) {
        warn!(path = %tmp.display(), error = %error, "failed to write params");
        return;
    }
    let target = dir.join(PARAMS_FILE);
    if let Err(error) = std::fs::rename(&tmp, &target) {
        warn!(path = %target.display(), error = %error, "failed to commit params");
    }
}

/// override.toml 顶层结构。
#[derive(Debug, Deserialize, Serialize)]
struct RawParams {
    #[serde(default, rename = "override")]
    override_: Vec<RawOverride>,
}

/// 解析 KEY=VALUE 文本，忽略注释与空行，去掉成对引号。
pub fn parse_env_file(text: &str) -> HashMap<String, String> {
    let mut values = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let value = value.trim();
        let value = if let Some(rest) = value.strip_prefix('"') {
            rest.split_once('"').map_or(rest, |(value, _)| value)
        } else if let Some(rest) = value.strip_prefix('\'') {
            rest.split_once('\'').map_or(rest, |(value, _)| value)
        } else {
            value.split(" #").next().unwrap_or(value).trim_end()
        };
        values.insert(key.to_owned(), value.to_owned());
    }
    values
}

#[derive(Debug, Deserialize)]
struct RawConfig {
    #[serde(default)]
    default: Option<RawDefault>,
    logging: Option<RawLogging>,
    session: Option<RawSession>,
    display: Option<RawDisplay>,
    agent: Option<RawAgent>,
    tools: Option<RawTools>,
    #[serde(default)]
    provider: BTreeMap<String, RawProvider>,
    #[serde(default, rename = "override")]
    override_: Vec<RawOverride>,
}

/// config.toml 与 override.toml 共用的 override 原始结构。
#[derive(Debug, Deserialize, Serialize)]
struct RawOverride {
    provider: String,
    model: String,
    context_window: Option<u32>,
    max_tokens: Option<u32>,
    reasoning: Option<bool>,
    reasoning_effort: Option<String>,
}

/// 兼容旧的顶层 `default = "provider"` 与新的 `[default]` 表。
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawDefault {
    /// 旧写法：默认 provider 的配置键。
    Provider(String),
    /// 新写法：默认值表。
    Config(RawDefaultConfig),
}

#[derive(Debug, Default, Deserialize)]
struct RawDefaultConfig {
    provider: Option<String>,
    model: Option<String>,
    context_window: Option<u32>,
    max_tokens: Option<u32>,
    reasoning: Option<bool>,
    reasoning_effort: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawLogging {
    level: Option<String>,
    keep_days: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct RawSession {
    keep_days: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct RawDisplay {
    thinking: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct RawAgent {
    max_turns: Option<usize>,
    reserve_tokens: Option<u64>,
    hard_reserve_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RawTools {
    enabled: Option<Vec<String>>,
    disabled: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct RawProvider {
    name: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    base_url: String,
    /// 已废弃字段，仅用于检测并给出明确错误。
    model: Option<String>,
    default_model: Option<String>,
    models: Option<Vec<RawModel>>,
    api_key_env: String,
    env_file: Option<String>,
    timeout: Option<u64>,
    max_retries: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct RawModel {
    id: String,
    context_window: Option<u32>,
    max_tokens: Option<u32>,
    reasoning: Option<bool>,
    reasoning_effort: Option<String>,
    /// 缓存保留档位；非法值 warn 后回退 short。
    cache_retention: Option<String>,
    /// 是否支持长保留。
    supports_long_cache_retention: Option<bool>,
    /// prompt_cache_key 发送模式；非法值 warn 后回退 auto。
    prompt_cache_key_mode: Option<String>,
    /// 亲和头开关；非法值 warn 后回退 auto。
    session_affinity: Option<String>,
    /// 亲和头格式；非法值 warn 后回退 auto。
    session_affinity_format: Option<String>,
    /// 是否接受 prompt_cache_options（Responses 显式缓存模式）。
    supports_explicit_prompt_cache_mode: Option<bool>,
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::test_support::{MULTI, dev_env, temp_dir};

    #[test]
    fn rejects_empty_api_key_env() {
        let root = temp_dir("empty-key-env");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let text = "[provider.p]\nname = 'p'\nbase_url = 'http://x'\napi_key_env = ''\n";
        fs::write(dir.join(CONFIG_FILE), text).unwrap();

        let error = load(Profile::Dev, &dev_env(&root)).unwrap_err();
        assert!(matches!(error, ConfigError::EmptyApiKeyEnv));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn provider_timeout_defaults_and_overrides() {
        let root = temp_dir("timeout");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();
        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(
            config.providers["local"].timeout,
            DEFAULT_PROVIDER_TIMEOUT_SECS
        );

        let custom =
            "[provider.p]\nname = 'p'\nbase_url = 'http://x'\napi_key_env = 'K'\ntimeout = 30\n";
        fs::write(dir.join(CONFIG_FILE), custom).unwrap();
        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(config.providers["p"].timeout, 30);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn provider_max_retries_defaults_override_and_clamp() {
        let root = temp_dir("max-retries");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();
        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(config.providers["local"].max_retries, DEFAULT_MAX_RETRIES);

        let custom =
            "[provider.p]\nname = 'p'\nbase_url = 'http://x'\napi_key_env = 'K'\nmax_retries = 4\n";
        fs::write(dir.join(CONFIG_FILE), custom).unwrap();
        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(config.providers["p"].max_retries, 4);

        let huge = "[provider.p]\nname = 'p'\nbase_url = 'http://x'\napi_key_env = 'K'\nmax_retries = 100\n";
        fs::write(dir.join(CONFIG_FILE), huge).unwrap();
        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(config.providers["p"].max_retries, MAX_RETRIES_LIMIT);

        let disabled =
            "[provider.p]\nname = 'p'\nbase_url = 'http://x'\napi_key_env = 'K'\nmax_retries = 0\n";
        fs::write(dir.join(CONFIG_FILE), disabled).unwrap();
        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(config.providers["p"].max_retries, 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cache_fields_parse_valid_values_and_fall_back_on_invalid() {
        let root = temp_dir("cache-fields");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let config = r#"
[provider.p]
name = "p"
base_url = "http://x"
api_key_env = "K"

[[provider.p.models]]
id = "valid"
cache_retention = "long"
supports_long_cache_retention = true
prompt_cache_key_mode = "enabled"
session_affinity = "enabled"
session_affinity_format = "openai-nosession"
supports_explicit_prompt_cache_mode = true

[[provider.p.models]]
id = "invalid"
cache_retention = "bogus"
supports_long_cache_retention = true
prompt_cache_key_mode = "bogus"
session_affinity = "bogus"
session_affinity_format = "bogus"
supports_explicit_prompt_cache_mode = true
"#;
        fs::write(dir.join(CONFIG_FILE), config).unwrap();
        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        let models = &config.providers["p"].models;
        let valid = &models[0];
        assert_eq!(valid.cache.cache_retention, tc_ai::CacheRetention::Long);
        assert!(valid.cache.supports_long_cache_retention);
        assert_eq!(
            valid.cache.prompt_cache_key_mode,
            tc_ai::PromptCacheKeyMode::Enabled
        );
        assert_eq!(
            valid.cache.session_affinity,
            tc_ai::SessionAffinity::Enabled
        );
        assert_eq!(
            valid.cache.session_affinity_format,
            tc_ai::SessionAffinityFormat::OpenAiNoSession
        );
        assert!(valid.cache.supports_explicit_prompt_cache_mode);

        // 非法值 warn 后回退默认，不打挂启动。
        let invalid = &models[1];
        assert_eq!(invalid.cache.cache_retention, tc_ai::CacheRetention::Short);
        assert!(invalid.cache.supports_long_cache_retention);
        assert_eq!(
            invalid.cache.prompt_cache_key_mode,
            tc_ai::PromptCacheKeyMode::Auto
        );
        assert_eq!(invalid.cache.session_affinity, tc_ai::SessionAffinity::Auto);
        assert_eq!(
            invalid.cache.session_affinity_format,
            tc_ai::SessionAffinityFormat::Auto
        );
        assert!(invalid.cache.supports_explicit_prompt_cache_mode);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn logging_config_defaults() {
        let root = temp_dir("log-defaults");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();

        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(
            config.logging,
            LoggingConfig {
                level: "info".into(),
                keep_days: 7,
            }
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn logging_config_from_file() {
        let root = temp_dir("log-custom");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let text = format!("{MULTI}\n[logging]\nlevel = 'debug'\nkeep_days = 3\n");
        fs::write(dir.join(CONFIG_FILE), text).unwrap();

        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(config.logging.level, "debug");
        assert_eq!(config.logging.keep_days, 3);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn logging_rejects_zero_keep_days() {
        let root = temp_dir("log-zero");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let text = format!("{MULTI}\n[logging]\nkeep_days = 0\n");
        fs::write(dir.join(CONFIG_FILE), text).unwrap();

        let error = load(Profile::Dev, &dev_env(&root)).unwrap_err();
        assert!(matches!(error, ConfigError::InvalidKeepDays));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn agent_config_defaults() {
        let root = temp_dir("agent-defaults");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();

        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(
            config.agent,
            AgentConfig {
                max_turns: DEFAULT_MAX_TURNS,
                reserve_tokens: DEFAULT_RESERVE_TOKENS,
                hard_reserve_tokens: DEFAULT_HARD_RESERVE_TOKENS,
            }
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn agent_config_from_file_allows_zero_and_partial() {
        let root = temp_dir("agent-custom");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let text = format!("{MULTI}\n[agent]\nmax_turns = 0\nreserve_tokens = 9000\n");
        fs::write(dir.join(CONFIG_FILE), text).unwrap();

        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(config.agent.max_turns, 0);
        assert_eq!(config.agent.reserve_tokens, 9000);
        assert_eq!(
            config.agent.hard_reserve_tokens,
            DEFAULT_HARD_RESERVE_TOKENS
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn agent_rejects_hard_reserve_over_reserve() {
        let root = temp_dir("agent-bad-hard");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let text = format!("{MULTI}\n[agent]\nreserve_tokens = 100\nhard_reserve_tokens = 200\n");
        fs::write(dir.join(CONFIG_FILE), text).unwrap();

        let error = load(Profile::Dev, &dev_env(&root)).unwrap_err();
        assert!(matches!(error, ConfigError::InvalidHardReserveTokens));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn agent_rejects_negative_max_turns() {
        let root = temp_dir("agent-negative");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let text = format!("{MULTI}\n[agent]\nmax_turns = -1\n");
        fs::write(dir.join(CONFIG_FILE), text).unwrap();

        let error = load(Profile::Dev, &dev_env(&root)).unwrap_err();
        assert!(matches!(error, ConfigError::Parse(_)));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn default_config_contains_agent_section() {
        assert!(DEFAULT_CONFIG.contains("[agent]"));
        assert!(DEFAULT_CONFIG.contains("max_turns"));
        assert!(DEFAULT_CONFIG.contains("reserve_tokens"));
        assert!(DEFAULT_CONFIG.contains("hard_reserve_tokens"));
    }

    #[test]
    fn session_config_defaults() {
        let root = temp_dir("session-defaults");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();

        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(config.session, SessionConfig { keep_days: 7 });
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn session_config_from_file() {
        let root = temp_dir("session-custom");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let text = format!("{MULTI}\n[session]\nkeep_days = 3\n");
        fs::write(dir.join(CONFIG_FILE), text).unwrap();

        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(config.session.keep_days, 3);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn session_rejects_zero_keep_days() {
        let root = temp_dir("session-zero");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let text = format!("{MULTI}\n[session]\nkeep_days = 0\n");
        fs::write(dir.join(CONFIG_FILE), text).unwrap();

        let error = load(Profile::Dev, &dev_env(&root)).unwrap_err();
        assert!(matches!(error, ConfigError::InvalidSessionKeepDays));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn display_thinking_defaults_and_overrides() {
        let root = temp_dir("display-thinking");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();
        assert!(
            load(Profile::Dev, &dev_env(&root))
                .unwrap()
                .display
                .thinking
        );

        fs::write(
            dir.join(CONFIG_FILE),
            format!("{MULTI}\n[display]\nthinking = false\n"),
        )
        .unwrap();
        assert!(
            !load(Profile::Dev, &dev_env(&root))
                .unwrap()
                .display
                .thinking
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tools_config_defaults_and_overrides() {
        let root = temp_dir("tools-config");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();
        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert!(config.tools.enabled.is_empty());
        assert!(config.tools.disabled.is_empty());

        let text = format!("{MULTI}\n[tools]\nenabled = ['powershell']\ndisabled = ['bash']\n");
        fs::write(dir.join(CONFIG_FILE), text).unwrap();
        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(config.tools.enabled, ["powershell"]);
        assert_eq!(config.tools.disabled, ["bash"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn models_parse_defaults_and_selection() {
        let root = temp_dir("models");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();
        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        let local = &config.providers["local"];
        assert_eq!(local.models.len(), 2);
        assert_eq!(local.models[0].context_window, 131072);
        assert_eq!(local.models[0].max_tokens, DEFAULT_MAX_TOKENS);
        assert!(local.models[0].reasoning);
        assert_eq!(local.models[0].reasoning_effort.as_deref(), Some("medium"));
        assert_eq!(local.models[1].context_window, DEFAULT_CONTEXT_WINDOW);
        assert_eq!(local.models[1].max_tokens, DEFAULT_MAX_TOKENS);
        assert!(local.models[1].reasoning);
        assert_eq!(local.models[1].reasoning_effort, None);

        let mut env = dev_env(&root);
        env.vars.insert("LOCAL_KEY".into(), "key".into());
        let provider = config.resolve(None, &env).unwrap();
        assert_eq!(provider.select_model(None).unwrap().id, "qwen");
        assert_eq!(
            provider.select_model(Some("qwen2.5")).unwrap().id,
            "qwen2.5"
        );
        assert!(matches!(
            provider.select_model(Some("missing")),
            Err(ConfigError::ModelNotFound(_, _))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn default_section_supplies_model_defaults() {
        let root = temp_dir("default-section");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let text = r#"
[default]
provider = "local"
model = "custom"
context_window = 65536
max_tokens = 32768
reasoning = false
reasoning_effort = "high"

[provider.local]
name = "Local"
base_url = "http://x"
default_model = "custom"
api_key_env = "K"

[[provider.local.models]]
id = "custom"

[[provider.local.models]]
id = "explicit"
context_window = 1024
max_tokens = 8192
reasoning = true
reasoning_effort = "low"
"#;
        fs::write(dir.join(CONFIG_FILE), text).unwrap();
        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(config.defaults.provider.as_deref(), Some("local"));
        assert_eq!(config.defaults.model.as_deref(), Some("custom"));
        assert_eq!(config.defaults.context_window, Some(65536));
        assert_eq!(config.defaults.max_tokens, Some(32768));
        assert_eq!(config.defaults.reasoning, Some(false));
        assert_eq!(config.defaults.reasoning_effort.as_deref(), Some("high"));

        let models = &config.providers["local"].models;
        assert_eq!(models[0].context_window, 65536);
        assert_eq!(models[0].max_tokens, 32768);
        assert!(!models[0].reasoning);
        assert_eq!(models[0].reasoning_effort.as_deref(), Some("high"));
        assert_eq!(models[1].context_window, 1024);
        assert_eq!(models[1].max_tokens, 8192);
        assert!(models[1].reasoning);
        assert_eq!(models[1].reasoning_effort.as_deref(), Some("low"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn provider_without_models_defers_to_discovery() {
        let root = temp_dir("no-models");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let text = "[provider.p]\nname = 'p'\nbase_url = 'http://x'\napi_key_env = 'K'\n";
        fs::write(dir.join(CONFIG_FILE), text).unwrap();
        let env = dev_env(&root);
        let config = load(Profile::Dev, &env).unwrap();
        assert!(config.providers["p"].models.is_empty());
        let mut env = env;
        env.vars.insert("K".into(), "key".into());
        let provider = config.resolve(Some("p"), &env).unwrap();
        assert!(provider.models.is_empty());
        assert!(matches!(
            provider.select_model(None),
            Err(ConfigError::NoModels(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn removed_model_field_reports_migration_hint() {
        let root = temp_dir("removed-model");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let text =
            "[provider.p]\nname = 'p'\nbase_url = 'http://x'\nmodel = 'm'\napi_key_env = 'K'\n";
        fs::write(dir.join(CONFIG_FILE), text).unwrap();
        let error = load(Profile::Dev, &dev_env(&root)).unwrap_err();
        assert!(matches!(error, ConfigError::RemovedModelField(ref id) if id == "p"));
        assert!(error.to_string().contains("models"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn loads_multiple_providers() {
        let root = temp_dir("multi");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();

        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(config.providers.len(), 2);
        assert_eq!(config.defaults.provider.as_deref(), Some("local"));
        assert_eq!(
            config.providers["local"].name.as_deref(),
            Some("Local Service")
        );
        assert_eq!(config.providers["openai"].kind, "openai-completions");
        assert_eq!(config.providers["local"].env_file, Some(dir.join(".env")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn provider_kind_is_preserved_without_migration() {
        let root = temp_dir("provider-kind");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let text = "[provider.legacy]\nname = 'legacy'\nkind = 'openai'\nbase_url = 'http://x'\napi_key_env = 'K'\n\n[[provider.legacy.models]]\nid = 'm'\n\n[provider.resp]\nname = 'resp'\nkind = 'openai-responses'\nbase_url = 'http://y'\napi_key_env = 'K'\n\n[[provider.resp.models]]\nid = 'm'\n\n[provider.default]\nname = 'default'\nbase_url = 'http://z'\napi_key_env = 'K'\n\n[[provider.default.models]]\nid = 'm'\n";
        fs::write(dir.join(CONFIG_FILE), text).unwrap();

        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(config.providers["legacy"].kind, "openai");
        assert_eq!(config.providers["resp"].kind, "openai-responses");
        assert_eq!(config.providers["default"].kind, "openai-completions");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn api_key_comes_from_env_file() {
        let root = temp_dir("envfile");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();
        fs::write(dir.join(".env"), "LOCAL_KEY='from-file'\n").unwrap();

        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        let provider = config.resolve(None, &dev_env(&root)).unwrap();
        assert_eq!(provider.api_key, "from-file");
        assert_eq!(provider.select_model(None).unwrap().id, "qwen");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn process_env_overrides_env_file() {
        let root = temp_dir("override");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();
        fs::write(dir.join(".env"), "LOCAL_KEY=from-file\n").unwrap();

        let mut env = dev_env(&root);
        env.vars.insert("LOCAL_KEY".into(), "from-process".into());
        let config = load(Profile::Dev, &env).unwrap();
        let provider = config.resolve(None, &env).unwrap();
        assert_eq!(provider.api_key, "from-process");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn provider_id_overrides_default() {
        let root = temp_dir("override-id");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();

        let mut env = dev_env(&root);
        env.vars.insert("OPENAI_KEY".into(), "openai-key".into());
        let config = load(Profile::Dev, &env).unwrap();
        let provider = config.resolve(Some("openai"), &env).unwrap();
        assert_eq!(provider.id, "openai");
        assert_eq!(provider.api_key, "openai-key");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_api_key_reports_env_name() {
        let root = temp_dir("missing-key");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();
        fs::write(dir.join(".env"), "").unwrap();

        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        let error = config.resolve(None, &dev_env(&root)).unwrap_err();
        assert!(matches!(error, ConfigError::ApiKeyMissing { .. }));
        assert!(error.to_string().contains("LOCAL_KEY"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_config_generates_default() {
        let root = temp_dir("missing-generate");
        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert!(config.providers.is_empty());
        assert_eq!(config.logging, LoggingConfig::default());
        assert_eq!(config.session, SessionConfig::default());
        assert!(config.display.thinking);
        let path = root.join(".dev/config").join(CONFIG_FILE);
        assert!(path.is_file());
        assert!(fs::read_to_string(path).unwrap().contains("[logging]"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn generated_config_is_reused() {
        let root = temp_dir("generated-reuse");
        let dir = root.join(".dev/config");
        load(Profile::Dev, &dev_env(&root)).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();
        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(config.providers.len(), 2);
        assert_eq!(config.defaults.provider.as_deref(), Some("local"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn load_or_generate_already_exists_is_parsed() {
        let root = temp_dir("generate-exists");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();
        let config = load_or_generate(&dir.join(CONFIG_FILE));
        assert_eq!(config.providers.len(), 2);
        assert_eq!(
            config.providers["local"].name.as_deref(),
            Some("Local Service")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn load_or_generate_falls_back_when_path_is_directory() {
        let root = temp_dir("generate-dir");
        let path = root.join(".dev/config").join(CONFIG_FILE);
        fs::create_dir_all(&path).unwrap();
        let config = load_or_generate(&path);
        assert!(config.providers.is_empty());
        assert_eq!(config.logging, LoggingConfig::default());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_provider_section_parses() {
        let root = temp_dir("empty-provider");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        // 旧配置漏写 provider 键现在按空 provider 处理，进入无 provider 启动分支。
        fs::write(dir.join(CONFIG_FILE), "[logging]\nlevel = 'debug'\n").unwrap();
        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert!(config.providers.is_empty());
        assert_eq!(config.logging.level, "debug");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn env_file_parser_handles_quotes_and_comments() {
        let values = parse_env_file(
            "# comment\nA=1\nexport B = \"two\"\nC='three' # trailing note\nD=x=y\n",
        );
        assert_eq!(values.get("A").map(String::as_str), Some("1"));
        assert_eq!(values.get("B").map(String::as_str), Some("two"));
        assert_eq!(values.get("C").map(String::as_str), Some("three"));
        assert_eq!(values.get("D").map(String::as_str), Some("x=y"));
    }

    #[test]
    fn model_choices_cover_all_providers() {
        let root = temp_dir("model-choices");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();
        let env = dev_env(&root);
        let config = load(Profile::Dev, &env).unwrap();
        let choices = config.model_choices(&env);
        let ids: Vec<_> = choices
            .iter()
            .map(|choice| format!("{}:{}", choice.provider, choice.model.id))
            .collect();
        assert_eq!(
            ids,
            vec!["local:qwen", "local:qwen2.5", "openai:gpt-4o-mini"]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn context_window_zero_rejected_in_default_and_model() {
        let root = temp_dir("zero-context-window");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let default_zero = "[default]\ncontext_window = 0\n";
        fs::write(dir.join(CONFIG_FILE), default_zero).unwrap();
        assert!(matches!(
            load(Profile::Dev, &dev_env(&root)),
            Err(ConfigError::InvalidContextWindow)
        ));

        let model_zero = r#"
[provider.p]
name = "p"
base_url = "http://x"
api_key_env = "K"

[[provider.p.models]]
id = "m"
context_window = 0
"#;
        fs::write(dir.join(CONFIG_FILE), model_zero).unwrap();
        assert!(matches!(
            load(Profile::Dev, &dev_env(&root)),
            Err(ConfigError::InvalidContextWindow)
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn config_override_parsed_with_config_source() {
        let root = temp_dir("config-override");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let text = format!(
            r#"
{MULTI}

[[override]]
provider = "local"
model = "qwen"
context_window = 200000
max_tokens = 16384
reasoning = false
reasoning_effort = "low"
"#
        );
        fs::write(dir.join(CONFIG_FILE), text).unwrap();
        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(config.overrides.len(), 1);
        let item = &config.overrides[0];
        assert_eq!(item.provider, "local");
        assert_eq!(item.model, "qwen");
        assert_eq!(item.source, OverrideSource::Config);
        assert_eq!(item.context_window, Some(200000));
        assert_eq!(item.max_tokens, Some(16384));
        assert_eq!(item.reasoning, Some(false));
        assert_eq!(item.reasoning_effort.as_deref(), Some("low"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn max_tokens_only_override_is_accepted() {
        let root = temp_dir("max-tokens-only-override");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let text = format!(
            r#"
{MULTI}

[[override]]
provider = "local"
model = "qwen"
max_tokens = 4096
"#
        );
        fs::write(dir.join(CONFIG_FILE), text).unwrap();
        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(config.overrides.len(), 1);
        assert_eq!(config.overrides[0].max_tokens, Some(4096));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn max_tokens_zero_rejected_in_default_model_and_override() {
        let root = temp_dir("zero-max-tokens");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), "[default]\nmax_tokens = 0\n").unwrap();
        assert!(matches!(
            load(Profile::Dev, &dev_env(&root)),
            Err(ConfigError::InvalidMaxTokens)
        ));

        let model_zero = r#"
[provider.p]
name = "p"
base_url = "http://x"
api_key_env = "K"

[[provider.p.models]]
id = "m"
max_tokens = 0
"#;
        fs::write(dir.join(CONFIG_FILE), model_zero).unwrap();
        assert!(matches!(
            load(Profile::Dev, &dev_env(&root)),
            Err(ConfigError::InvalidMaxTokens)
        ));

        let override_zero = format!(
            r#"
{MULTI}

[[override]]
provider = "local"
model = "qwen"
max_tokens = 0
"#
        );
        fs::write(dir.join(CONFIG_FILE), override_zero).unwrap();
        assert!(matches!(
            load(Profile::Dev, &dev_env(&root)),
            Err(ConfigError::InvalidMaxTokens)
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn config_override_rejects_duplicate_and_missing_provider() {
        let root = temp_dir("override-invalid");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let duplicate = format!(
            r#"
{MULTI}

[[override]]
provider = "local"
model = "qwen"
context_window = 1

[[override]]
provider = "local"
model = "qwen"
reasoning = true
"#
        );
        fs::write(dir.join(CONFIG_FILE), duplicate).unwrap();
        assert!(matches!(
            load(Profile::Dev, &dev_env(&root)),
            Err(ConfigError::DuplicateOverride(_, _))
        ));

        let missing = format!(
            r#"
{MULTI}

[[override]]
provider = "absent"
model = "m"
reasoning = true
"#
        );
        fs::write(dir.join(CONFIG_FILE), missing).unwrap();
        assert!(matches!(
            load(Profile::Dev, &dev_env(&root)),
            Err(ConfigError::OverrideProviderNotFound(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn params_overrides_roundtrip_and_tolerate_invalid() {
        let root = temp_dir("params-overrides");
        let env = dev_env(&root);
        let cmd = ModelOverride {
            provider: "p".to_owned(),
            model: "m".to_owned(),
            source: OverrideSource::Params,
            context_window: Some(200000),
            max_tokens: Some(32768),
            reasoning: Some(true),
            reasoning_effort: Some("high".to_owned()),
        };
        save_overrides(Profile::Dev, &env, std::slice::from_ref(&cmd));
        let loaded = load_overrides(Profile::Dev, &env);
        assert_eq!(loaded, vec![cmd]);
        assert_eq!(loaded[0].source, OverrideSource::Params);

        let dir = data_dir(Profile::Dev, &env);
        let invalid = r#"
[[override]]
provider = "p"
model = "m"
context_window = 0

[[override]]
provider = "p2"
model = "m2"
"#;
        fs::write(dir.join(PARAMS_FILE), invalid).unwrap();
        assert!(
            load_overrides(Profile::Dev, &env).is_empty(),
            "invalid fields and empty entries must be ignored"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn effective_overrides_keep_both_layers_without_dedup() {
        let config = ModelOverride {
            provider: "p".to_owned(),
            model: "m".to_owned(),
            source: OverrideSource::Config,
            context_window: Some(100000),
            max_tokens: Some(16384),
            reasoning: None,
            reasoning_effort: None,
        };
        let cmd = ModelOverride {
            provider: "p".to_owned(),
            model: "m".to_owned(),
            source: OverrideSource::Params,
            context_window: None,
            max_tokens: None,
            reasoning: Some(false),
            reasoning_effort: Some(String::new()),
        };
        let merged = crate::effective_overrides(&[config], &[cmd]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].source, OverrideSource::Config);
        assert_eq!(merged[1].source, OverrideSource::Params);
    }

    #[test]
    fn apply_overrides_rebuilds_and_clears_effort() {
        let base = ModelEntry {
            id: "m".to_owned(),
            context_window: 128000,
            max_tokens: 16384,
            reasoning: true,
            reasoning_effort: Some("low".to_owned()),
            cache: tc_ai::CacheConfig {
                cache_retention: tc_ai::CacheRetention::Short,
                supports_long_cache_retention: false,
                prompt_cache_key_mode: tc_ai::PromptCacheKeyMode::Auto,
                session_affinity: tc_ai::SessionAffinity::Auto,
                session_affinity_format: tc_ai::SessionAffinityFormat::Auto,
                supports_explicit_prompt_cache_mode: false,
            },
        };
        let cmd = ModelOverride {
            provider: "p".to_owned(),
            model: "m".to_owned(),
            source: OverrideSource::Params,
            context_window: Some(200000),
            max_tokens: Some(32768),
            reasoning: Some(false),
            reasoning_effort: Some(String::new()),
        };
        let mut model = base.clone();
        crate::apply_overrides(&[cmd], "p", &mut model);
        assert_eq!(model.context_window, 200000);
        assert_eq!(model.max_tokens, 32768);
        assert!(!model.reasoning);
        assert_eq!(model.reasoning_effort, None);

        let mut rebuilt = base;
        crate::apply_overrides(&[], "p", &mut rebuilt);
        assert_eq!(rebuilt, model_after_empty_overrides());
    }

    fn model_after_empty_overrides() -> ModelEntry {
        ModelEntry {
            id: "m".to_owned(),
            context_window: 128000,
            max_tokens: 16384,
            reasoning: true,
            reasoning_effort: Some("low".to_owned()),
            cache: tc_ai::CacheConfig {
                cache_retention: tc_ai::CacheRetention::Short,
                supports_long_cache_retention: false,
                prompt_cache_key_mode: tc_ai::PromptCacheKeyMode::Auto,
                session_affinity: tc_ai::SessionAffinity::Auto,
                session_affinity_format: tc_ai::SessionAffinityFormat::Auto,
                supports_explicit_prompt_cache_mode: false,
            },
        }
    }
}
