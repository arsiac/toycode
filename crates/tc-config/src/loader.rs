//! TOML 配置加载与 Raw 结构反序列化。

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::Path;

use serde::Deserialize;

use super::paths::{config_dirs, config_file_path, resolve_env_file};
use super::{
    CONFIG_FILE, Config, ConfigError, DEFAULT_CONFIG, DEFAULT_CONTEXT_WINDOW, DEFAULT_KEEP_DAYS,
    DEFAULT_LOG_LEVEL, DEFAULT_PROVIDER_TIMEOUT_SECS, DEFAULT_REASONING, DEFAULT_SESSION_KEEP_DAYS,
    DEFAULT_SHOW_THINKING, DefaultConfig, DisplayConfig, LoggingConfig, ModelEntry, Profile,
    ProviderEntry, SessionConfig, ToolsConfig,
};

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
            reasoning: value.reasoning,
            reasoning_effort: value.reasoning_effort,
        },
        None => DefaultConfig::default(),
    };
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
        let models = entry
            .models
            .unwrap_or_default()
            .into_iter()
            .map(|model| ModelEntry {
                id: model.id,
                context_window: model
                    .context_window
                    .or(defaults.context_window)
                    .unwrap_or(DEFAULT_CONTEXT_WINDOW),
                reasoning: model
                    .reasoning
                    .or(defaults.reasoning)
                    .unwrap_or(DEFAULT_REASONING),
                reasoning_effort: model
                    .reasoning_effort
                    .or_else(|| defaults.reasoning_effort.clone()),
            })
            .collect();
        providers.insert(
            id.clone(),
            ProviderEntry {
                name: entry.name.unwrap_or_else(|| id.clone()),
                id,
                kind: entry.kind.unwrap_or_else(|| "openai".to_owned()),
                base_url: entry.base_url,
                default_model: entry.default_model,
                models,
                api_key_env: entry.api_key_env,
                env_file,
                timeout: entry.timeout.unwrap_or(DEFAULT_PROVIDER_TIMEOUT_SECS),
            },
        );
    }
    Ok(Config {
        defaults,
        logging,
        session,
        display,
        tools,
        providers,
    })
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
    tools: Option<RawTools>,
    #[serde(default)]
    provider: BTreeMap<String, RawProvider>,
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
}

#[derive(Debug, Deserialize)]
struct RawModel {
    id: String,
    context_window: Option<u32>,
    reasoning: Option<bool>,
    reasoning_effort: Option<String>,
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
        assert!(local.models[0].reasoning);
        assert_eq!(local.models[0].reasoning_effort.as_deref(), Some("medium"));
        assert_eq!(local.models[1].context_window, DEFAULT_CONTEXT_WINDOW);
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
reasoning = true
reasoning_effort = "low"
"#;
        fs::write(dir.join(CONFIG_FILE), text).unwrap();
        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(config.defaults.provider.as_deref(), Some("local"));
        assert_eq!(config.defaults.model.as_deref(), Some("custom"));
        assert_eq!(config.defaults.context_window, Some(65536));
        assert_eq!(config.defaults.reasoning, Some(false));
        assert_eq!(config.defaults.reasoning_effort.as_deref(), Some("high"));

        let models = &config.providers["local"].models;
        assert_eq!(models[0].context_window, 65536);
        assert!(!models[0].reasoning);
        assert_eq!(models[0].reasoning_effort.as_deref(), Some("high"));
        assert_eq!(models[1].context_window, 1024);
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
        assert_eq!(config.providers["local"].name, "Local Service");
        assert_eq!(config.providers["openai"].kind, "openai");
        assert_eq!(config.providers["local"].env_file, Some(dir.join(".env")));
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
        assert_eq!(config.providers["local"].name, "Local Service");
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
}
