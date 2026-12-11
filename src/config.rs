//! 提供商配置：从 XDG 或开发目录读取 TOML 配置，并解析 API Key。

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use thiserror::Error;

const APP_NAME: &str = "toycode";
const CONFIG_FILE: &str = "config.toml";
/// 默认日志级别。
pub const DEFAULT_LOG_LEVEL: &str = "info";
/// 默认日志保留天数。
pub const DEFAULT_KEEP_DAYS: usize = 7;
/// 默认会话保留天数。
pub const DEFAULT_SESSION_KEEP_DAYS: usize = 7;
/// 默认请求超时秒数。
pub const DEFAULT_PROVIDER_TIMEOUT_SECS: u64 = 300;

/// 配置目录选择的构建类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// 开发构建，使用工作区的 `.dev/config`。
    Dev,
    /// 发布构建，使用系统配置目录。
    Release,
}

impl Profile {
    /// 按构建类型返回当前 profile。
    pub fn current() -> Self {
        if cfg!(debug_assertions) {
            Self::Dev
        } else {
            Self::Release
        }
    }
}

/// 配置中的一个 provider 条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderEntry {
    /// 配置键，用于 `--provider` 选择。
    pub id: String,
    /// 展示名称。
    pub name: String,
    /// 服务商类型。
    pub kind: String,
    /// API 基础地址。
    pub base_url: String,
    /// 使用的模型名。
    pub model: String,
    /// 存放 API Key 的环境变量名。
    pub api_key_env: String,
    /// 环境变量文件名，相对配置目录。
    pub env_file: Option<PathBuf>,
    /// 请求超时秒数。
    pub timeout: u64,
}

/// 已解析出 API Key 的 provider 配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProvider {
    /// 配置键。
    pub id: String,
    /// 展示名称。
    pub name: String,
    /// 服务商类型。
    pub kind: String,
    /// API 基础地址。
    pub base_url: String,
    /// 使用的模型名。
    pub model: String,
    /// 请求超时秒数。
    pub timeout: u64,
    /// 解析出的 API Key。
    pub api_key: String,
}

/// 日志配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggingConfig {
    /// 日志级别。
    pub level: String,
    /// 日志保留天数。
    pub keep_days: usize,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: DEFAULT_LOG_LEVEL.to_owned(),
            keep_days: DEFAULT_KEEP_DAYS,
        }
    }
}

/// 会话配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionConfig {
    /// 会话保留天数。
    pub keep_days: usize,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            keep_days: DEFAULT_SESSION_KEEP_DAYS,
        }
    }
}

/// 完整的运行配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// 默认 provider 的配置键。
    pub default: Option<String>,
    /// 日志配置。
    pub logging: LoggingConfig,
    /// 会话配置。
    pub session: SessionConfig,
    /// provider 配置集合。
    pub providers: BTreeMap<String, ProviderEntry>,
}

/// 配置加载与解析错误。
#[derive(Debug, Error)]
pub enum ConfigError {
    /// 未找到配置文件。
    #[error("config file {CONFIG_FILE} not found (searched: {0})")]
    NotFound(String),
    /// 读取配置失败。
    #[error("failed to read config: {0}")]
    Read(#[from] io::Error),
    /// 解析配置失败。
    #[error("failed to parse config: {0}")]
    Parse(#[from] toml::de::Error),
    /// 配置中没有 provider。
    #[error("no providers configured")]
    NoProviders,
    /// 未设置默认 provider。
    #[error("no default provider set; configure default or pass --provider")]
    DefaultMissing,
    /// 指定的 provider 不存在。
    #[error("provider not found: {0}")]
    ProviderNotFound(String),
    /// 缺少 API Key。
    #[error("provider {id} is missing API key: environment variable {env_name} is not set")]
    ApiKeyMissing {
        /// provider 配置键。
        id: String,
        /// 环境变量名。
        env_name: String,
    },
    /// 读取 env_file 失败。
    #[error("failed to read env file {path}: {source}")]
    EnvFileRead {
        /// 文件路径。
        path: PathBuf,
        /// 底层错误。
        source: io::Error,
    },
    /// env_file 不是合法文件名。
    #[error("env_file must be a file name inside the config directory: {0}")]
    InvalidEnvFile(String),
    /// 日志保留天数为零。
    #[error("logging.keep_days must be greater than zero")]
    InvalidKeepDays,
    /// 会话保留天数为零。
    #[error("session.keep_days must be greater than zero")]
    InvalidSessionKeepDays,
    /// 环境变量名为空。
    #[error("api_key_env must not be empty")]
    EmptyApiKeyEnv,
}

/// 进程环境快照，便于在不修改真实环境变量的情况下测试。
#[derive(Debug, Default)]
pub struct Env {
    /// 当前工作目录。
    pub cwd: Option<PathBuf>,
    /// 系统配置根目录，由 dirs 解析。
    pub config_dir: Option<PathBuf>,
    /// 系统缓存根目录，由 dirs 解析。
    pub cache_dir: Option<PathBuf>,
    /// 系统数据根目录，由 dirs 解析。
    pub data_dir: Option<PathBuf>,
    /// 进程环境变量快照。
    pub vars: HashMap<String, String>,
}

impl Env {
    /// 从当前进程采集环境快照。
    pub fn from_process() -> Self {
        Self {
            cwd: std::env::current_dir().ok(),
            config_dir: dirs::config_dir(),
            cache_dir: dirs::cache_dir(),
            data_dir: dirs::data_dir(),
            vars: std::env::vars().collect(),
        }
    }
}

/// 按 profile 返回配置目录。
pub fn config_dirs(profile: Profile, env: &Env) -> Vec<PathBuf> {
    match profile {
        Profile::Dev => env
            .cwd
            .as_ref()
            .map(|cwd| vec![cwd.join(".dev").join("config")])
            .unwrap_or_default(),
        Profile::Release => env
            .config_dir
            .as_ref()
            .map(|dir| vec![dir.join(APP_NAME)])
            .unwrap_or_default(),
    }
}

/// 返回应用专属缓存目录：开发构建用工作区 `.dev/cache`，发布构建用 XDG 缓存目录。
pub fn cache_dir(profile: Profile, env: &Env) -> PathBuf {
    match profile {
        Profile::Dev => env
            .cwd
            .clone()
            .unwrap_or_default()
            .join(".dev")
            .join("cache"),
        Profile::Release => env
            .cache_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from(".cache"))
            .join(APP_NAME),
    }
}

/// 返回应用专属数据目录：开发构建用工作区 `.dev/data`，发布构建用 XDG 数据目录。
pub fn data_dir(profile: Profile, env: &Env) -> PathBuf {
    match profile {
        Profile::Dev => env
            .cwd
            .clone()
            .unwrap_or_default()
            .join(".dev")
            .join("data"),
        Profile::Release => env
            .data_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from(".local/share"))
            .join(APP_NAME),
    }
}

/// env_file 只接受文件名，防止读取配置目录外的文件。
fn resolve_env_file(name: &str, dir: &Path) -> Result<PathBuf, ConfigError> {
    let trimmed = name.trim();
    let is_plain = !trimmed.is_empty()
        && !trimmed.contains('/')
        && !trimmed.contains('\\')
        && !trimmed.contains('\0')
        && Path::new(trimmed)
            .file_name()
            .and_then(|value| value.to_str())
            == Some(trimmed);
    if !is_plain {
        return Err(ConfigError::InvalidEnvFile(name.to_owned()));
    }
    let path = dir.join(trimmed);
    if let Ok(metadata) = std::fs::symlink_metadata(&path)
        && metadata.file_type().is_symlink()
    {
        return Err(ConfigError::InvalidEnvFile(name.to_owned()));
    }
    Ok(path)
}

/// 在候选目录中查找并加载第一份存在的配置。
pub fn load(profile: Profile, env: &Env) -> Result<Config, ConfigError> {
    let dirs = config_dirs(profile, env);
    for dir in &dirs {
        let path = dir.join(CONFIG_FILE);
        if !path.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&path).map_err(ConfigError::Read)?;
        let raw: RawConfig = toml::from_str(&text).map_err(ConfigError::Parse)?;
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
        let mut providers = BTreeMap::new();
        for (id, entry) in raw.provider {
            if entry.api_key_env.trim().is_empty() {
                return Err(ConfigError::EmptyApiKeyEnv);
            }
            let env_file = match entry.env_file {
                Some(name) => Some(resolve_env_file(&name, dir)?),
                None => None,
            };
            providers.insert(
                id.clone(),
                ProviderEntry {
                    name: entry.name.unwrap_or_else(|| id.clone()),
                    id,
                    kind: entry.kind.unwrap_or_else(|| "openai".to_owned()),
                    base_url: entry.base_url,
                    model: entry.model,
                    api_key_env: entry.api_key_env,
                    env_file,
                    timeout: entry.timeout.unwrap_or(DEFAULT_PROVIDER_TIMEOUT_SECS),
                },
            );
        }
        return Ok(Config {
            default: raw.default,
            logging,
            session,
            providers,
        });
    }
    let searched = dirs
        .iter()
        .map(|dir| dir.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(ConfigError::NotFound(searched))
}

impl Config {
    /// 选取 provider 并解析 API Key，进程环境变量优先于 env_file。
    pub fn resolve(&self, id: Option<&str>, env: &Env) -> Result<ResolvedProvider, ConfigError> {
        if self.providers.is_empty() {
            return Err(ConfigError::NoProviders);
        }
        let selected = match id {
            Some(id) => id.to_owned(),
            None => match &self.default {
                Some(default) => default.clone(),
                None if self.providers.len() == 1 => self.providers.keys().next().unwrap().clone(),
                None => return Err(ConfigError::DefaultMissing),
            },
        };
        let entry = self
            .providers
            .get(&selected)
            .ok_or_else(|| ConfigError::ProviderNotFound(selected.clone()))?;

        let mut api_key = env.vars.get(&entry.api_key_env).cloned();
        if api_key.is_none()
            && let Some(path) = &entry.env_file
        {
            let text =
                std::fs::read_to_string(path).map_err(|source| ConfigError::EnvFileRead {
                    path: path.clone(),
                    source,
                })?;
            api_key = parse_env_file(&text).get(&entry.api_key_env).cloned();
        }
        let api_key = api_key.ok_or_else(|| ConfigError::ApiKeyMissing {
            id: selected.clone(),
            env_name: entry.api_key_env.clone(),
        })?;

        Ok(ResolvedProvider {
            id: entry.id.clone(),
            name: entry.name.clone(),
            kind: entry.kind.clone(),
            base_url: entry.base_url.clone(),
            model: entry.model.clone(),
            timeout: entry.timeout,
            api_key,
        })
    }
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
    default: Option<String>,
    logging: Option<RawLogging>,
    session: Option<RawSession>,
    provider: BTreeMap<String, RawProvider>,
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
struct RawProvider {
    name: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    base_url: String,
    model: String,
    api_key_env: String,
    env_file: Option<String>,
    timeout: Option<u64>,
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("toycode-config-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn dev_env(root: &Path) -> Env {
        Env {
            cwd: Some(root.to_path_buf()),
            ..Env::default()
        }
    }

    const MULTI: &str = r#"
default = "local"

[provider.local]
name = "Local Service"
base_url = "http://127.0.0.1:11434/v1"
model = "qwen"
api_key_env = "LOCAL_KEY"
env_file = ".env"

[provider.openai]
name = "OpenAI"
base_url = "https://api.openai.com/v1"
model = "gpt-4o-mini"
api_key_env = "OPENAI_KEY"
"#;

    #[test]
    fn dev_dir_uses_cwd() {
        let env = Env {
            cwd: Some(PathBuf::from("/work")),
            ..Env::default()
        };
        assert_eq!(
            config_dirs(Profile::Dev, &env),
            vec![PathBuf::from("/work/.dev/config")]
        );
    }

    #[test]
    fn release_dir_uses_dirs_config_dir() {
        let env = Env {
            config_dir: Some(PathBuf::from("/home/u/.config")),
            ..Env::default()
        };
        assert_eq!(
            config_dirs(Profile::Release, &env),
            vec![PathBuf::from("/home/u/.config/toycode")]
        );
    }

    #[test]
    fn release_dir_without_config_dir_is_empty() {
        let env = Env::default();
        assert!(config_dirs(Profile::Release, &env).is_empty());
    }

    #[test]
    fn cache_dir_uses_dev_cache() {
        let env = Env {
            cwd: Some(PathBuf::from("/work")),
            ..Env::default()
        };
        assert_eq!(
            cache_dir(Profile::Dev, &env),
            PathBuf::from("/work/.dev/cache")
        );
    }

    #[test]
    fn cache_dir_uses_dirs_cache_dir() {
        let env = Env {
            cache_dir: Some(PathBuf::from("/home/u/.cache")),
            ..Env::default()
        };
        assert_eq!(
            cache_dir(Profile::Release, &env),
            PathBuf::from("/home/u/.cache/toycode")
        );
    }

    #[test]
    fn cache_dir_falls_back_when_unavailable() {
        let env = Env::default();
        assert_eq!(
            cache_dir(Profile::Release, &env),
            PathBuf::from(".cache/toycode")
        );
    }

    #[test]
    fn rejects_empty_api_key_env() {
        let root = temp_dir("empty-key-env");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let text =
            "[provider.p]\nname = 'p'\nbase_url = 'http://x'\nmodel = 'm'\napi_key_env = ''\n";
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

        let custom = "[provider.p]\nname = 'p'\nbase_url = 'http://x'\nmodel = 'm'\napi_key_env = 'K'\ntimeout = 30\n";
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
    fn loads_multiple_providers() {
        let root = temp_dir("multi");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();

        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(config.providers.len(), 2);
        assert_eq!(config.default.as_deref(), Some("local"));
        assert_eq!(config.providers["local"].name, "Local Service");
        assert_eq!(config.providers["openai"].kind, "openai");
        assert_eq!(config.providers["local"].env_file, Some(dir.join(".env")));
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn env_file_rejects_symlink() {
        use std::os::unix::fs::symlink;

        let root = temp_dir("symlink");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();
        symlink("/etc/passwd", dir.join(".env")).unwrap();

        let error = load(Profile::Dev, &dev_env(&root)).unwrap_err();
        assert!(matches!(error, ConfigError::InvalidEnvFile(_)));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn env_file_accepts_plain_filename() {
        let root = temp_dir("plain-name");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let text = MULTI.replace("env_file = \".env\"", "env_file = \"test.env\"");
        fs::write(dir.join(CONFIG_FILE), text).unwrap();

        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(
            config.providers["local"].env_file,
            Some(dir.join("test.env"))
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn env_file_rejects_traversal() {
        let invalid = [
            "../secret.env",
            "/etc/passwd",
            "sub/test.env",
            "sub\\test.env",
            "..",
            ".",
            "test.env/../secret.env",
            "",
        ];
        for (index, name) in invalid.iter().enumerate() {
            let root = temp_dir(&format!("traversal-{index}"));
            let dir = root.join(".dev/config");
            fs::create_dir_all(&dir).unwrap();
            let text = format!(
                "[provider.p]\nname = 'p'\nbase_url = 'http://x'\nmodel = 'm'\napi_key_env = 'K'\nenv_file = '{name}'\n"
            );
            fs::write(dir.join(CONFIG_FILE), text).unwrap();

            let error = load(Profile::Dev, &dev_env(&root)).unwrap_err();
            assert!(matches!(error, ConfigError::InvalidEnvFile(_)), "{name}");
            let _ = fs::remove_dir_all(&root);
        }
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
        assert_eq!(provider.model, "qwen");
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
    fn missing_config_reports_searched_dirs() {
        let root = temp_dir("missing");
        let error = load(Profile::Dev, &dev_env(&root)).unwrap_err();
        assert!(matches!(error, ConfigError::NotFound(_)));
        assert!(error.to_string().contains(".dev/config"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn env_file_parser_handles_quotes_and_comments() {
        let values = parse_env_file("# comment\nA=1\nexport B = \"two\"\nC='three' # trailing note\nD=x=y\n");
        assert_eq!(values.get("A").map(String::as_str), Some("1"));
        assert_eq!(values.get("B").map(String::as_str), Some("two"));
        assert_eq!(values.get("C").map(String::as_str), Some("three"));
        assert_eq!(values.get("D").map(String::as_str), Some("x=y"));
    }
}
