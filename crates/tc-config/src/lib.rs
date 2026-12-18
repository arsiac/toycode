//! 提供商配置：从 XDG 或开发目录读取 TOML 配置，并解析 API Key。
//!
//! 对 `tc-ai` 的依赖仅为了共享协议枚举（`CacheRetention` / `CacheConfig` 等）：
//! 配置层与请求层必须对同一组档位/开关字面量达成一致，复制枚举会引入漂移。
//! 这不是「配置依赖网络层」；长远若枚举增多可下沉到独立协议 crate。

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::PathBuf;

use thiserror::Error;

const APP_NAME: &str = "toycode";
const CONFIG_FILE: &str = "config.toml";

/// 首次启动时写入的默认配置模板。
pub(crate) const DEFAULT_CONFIG: &str = r#"# toycode configuration

[default]
# provider = "myapi"
# model = "gpt-4o-mini"
#
## Works when metadata is unavailable.
# context_window = 128000
# max_tokens = 16384
# reasoning = true
# reasoning_effort = ""

[logging]
level = "info"
keep_days = 7

[session]
keep_days = 7

[display]
thinking = true

[agent]
# Agent 最大轮次数；0 表示不限制。命令行 --max-turns 优先。
max_turns = 200
# 软压缩预留 token；达到 context_window - reserve_tokens 时压缩。
reserve_tokens = 16384
# 硬阈值预留 token；压缩后投影仍超 window - 此值则失败。0 表示禁用。
# 必须大于 0 且不超过 reserve_tokens。
hard_reserve_tokens = 2048

# Add a provider to get started:
# [provider.myapi]
# name = "My API"
# kind = "openai-completions" # or "openai-responses" / "anthropic" (Anthropic Messages API)
# base_url = "https://api.example.com/v1"
# api_key_env = "MY_API_KEY"
# env_file = ".env"
# max_retries = 2
#
# [[provider.myapi.models]]
# id = "gpt-4o-mini"
# context_window = 128000
# reasoning = true
# reasoning_effort = ""
# 提示词缓存保留档位：short（默认，服务商默认档）/ long（1h 或 24h，需 supports_long_cache_retention）
# / none（完全关闭缓存写入）。升级后默认 short，即开始写缓存；网关不支持 cache_control 时配 none。
# cache_retention = "short"
# 是否支持长保留；long 档位实际生效的前提。
# supports_long_cache_retention = false
# prompt_cache_key 发送模式：auto（completions 仅官方端点或 long+支持长保留才发；
# responses 无 host 白名单，auto 也发）/ enabled（总是发）/ disabled（只不发 key，
# 不影响保留字段）。完全关闭缓存用 cache_retention = "none"。
# prompt_cache_key_mode = "auto"
# 亲和头开关：auto（completions 仅 OpenRouter 发头；responses 有 session id 即发）
# / enabled（任意端点都发）/ disabled。
# session_affinity = "auto"
# 亲和头格式：auto / openai / openai-nosession（不认 session_id 的网关）/ openrouter。
# session_affinity_format = "auto"
# 是否接受 prompt_cache_options（Responses 显式缓存模式）；显式配置的模型按需声明。
# supports_explicit_prompt_cache_mode = false
# 注意：动态发现的模型不声明长保留能力，配 long 需在 models 里显式列出并声明上述字段。
"#;

/// 默认日志级别。
pub const DEFAULT_LOG_LEVEL: &str = "info";
/// 默认日志保留天数。
pub const DEFAULT_KEEP_DAYS: usize = 7;
/// 默认会话保留天数。
pub const DEFAULT_SESSION_KEEP_DAYS: usize = 7;
/// 默认是否显示思考内容。
pub const DEFAULT_SHOW_THINKING: bool = true;
/// 默认请求超时秒数。
pub const DEFAULT_PROVIDER_TIMEOUT_SECS: u64 = 300;
/// provider 请求失败后的最大重试次数，0 表示关闭重试。
pub const DEFAULT_MAX_RETRIES: u32 = 2;
/// 重试次数配置上界，防止误设超大值导致事实上的无限重试。
pub const MAX_RETRIES_LIMIT: u32 = 10;
/// 模型默认上下文窗口。
pub const DEFAULT_CONTEXT_WINDOW: u32 = 128_000;
/// 模型默认最大输出 token 数。
pub const DEFAULT_MAX_TOKENS: u32 = 16_384;
/// 模型默认开启思考。
pub const DEFAULT_REASONING: bool = true;
/// Agent 默认最大轮次数。
pub const DEFAULT_MAX_TURNS: usize = 200;
/// 上下文软压缩默认预留 token。
pub const DEFAULT_RESERVE_TOKENS: u64 = 16_384;
/// 上下文硬阈值默认预留 token。
pub const DEFAULT_HARD_RESERVE_TOKENS: u64 = 2_048;

mod loader;
mod model_ref;
mod paths;
pub mod selection;

pub use loader::{load, load_overrides, parse_env_file, save_overrides};
pub use model_ref::find_model_choice;
pub use paths::{cache_dir, config_dirs, config_file_path, data_dir};
pub use selection::{
    CliSelection, ModelSelection, ResolvedSelection, load_selection, resolve_selection,
    save_selection,
};

/// 指令覆盖的持久化文件名，位于 data_dir。
// 与 config.toml 的 [[override]] 分层存储。
pub const PARAMS_FILE: &str = "override.toml";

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

/// 一个模型的配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelEntry {
    /// 模型 ID。
    pub id: String,
    /// 上下文窗口大小。
    pub context_window: u32,
    /// 最大输出 token 数。
    pub max_tokens: u32,
    /// 是否开启思考。
    pub reasoning: bool,
    /// 思考等级，发送到 OpenAI 兼容端点的 reasoning_effort。
    pub reasoning_effort: Option<String>,
    /// 提示词缓存配置（档位、能力与发送模式）。
    pub cache: tc_ai::CacheConfig,
}

/// 覆盖来源：决定优先级与弹窗标签，Params 高于 Config。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OverrideSource {
    /// 来自 config.toml 的声明式覆盖。
    Config,
    /// 来自 override.toml 或 /tune 的指令覆盖。
    Params,
}

/// 模型级强制覆盖，按 (provider, model) 定位。
// reasoning_effort 为 Some("") 时表示显式清空该字段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelOverride {
    /// provider 配置键。
    pub provider: String,
    /// 模型 ID。
    pub model: String,
    /// 覆盖来源。
    pub source: OverrideSource,
    /// 上下文窗口大小。
    pub context_window: Option<u32>,
    /// 最大输出 token 数。
    pub max_tokens: Option<u32>,
    /// 是否开启思考。
    pub reasoning: Option<bool>,
    /// 思考等级；Some("") 表示显式清空。
    pub reasoning_effort: Option<String>,
}

/// `[default]` 段的全局默认值，模型未提供对应字段时使用。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DefaultConfig {
    /// 默认 provider 配置键。
    pub provider: Option<String>,
    /// 默认模型 ID。
    pub model: Option<String>,
    /// 默认上下文窗口。
    pub context_window: Option<u32>,
    /// 默认最大输出 token 数。
    pub max_tokens: Option<u32>,
    /// 默认是否开启思考。
    pub reasoning: Option<bool>,
    /// 默认思考等级。
    pub reasoning_effort: Option<String>,
}

/// 配置中的一个 provider 条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderEntry {
    /// 配置键，用于 `--provider` 选择。
    pub id: String,
    /// 展示名称；缺省时展示配置键。
    pub name: Option<String>,
    /// 服务商类型。
    pub kind: String,
    /// API 基础地址。
    pub base_url: String,
    /// 默认模型 ID；为空时取第一个模型。
    pub default_model: Option<String>,
    /// 配置的模型列表；为空时从 API 端点动态发现。
    pub models: Vec<ModelEntry>,
    /// 存放 API Key 的环境变量名。
    pub api_key_env: String,
    /// 环境变量文件名，相对配置目录。
    pub env_file: Option<PathBuf>,
    /// 请求超时秒数。
    pub timeout: u64,
    /// 请求失败后的最大重试次数。
    pub max_retries: u32,
}

/// 已解析出 API Key 的 provider 配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProvider {
    /// 配置键。
    pub id: String,
    /// 展示名称；缺省时展示配置键。
    pub name: Option<String>,
    /// 服务商类型。
    pub kind: String,
    /// API 基础地址。
    pub base_url: String,
    /// 默认模型 ID。
    pub default_model: Option<String>,
    /// 可用模型列表。
    pub models: Vec<ModelEntry>,
    /// 请求超时秒数。
    pub timeout: u64,
    /// 请求失败后的最大重试次数。
    pub max_retries: u32,
    /// 解析出的 API Key。
    pub api_key: String,
}

impl ResolvedProvider {
    /// 按 --model、配置默认、列表顺序选择模型。
    pub fn select_model(&self, requested: Option<&str>) -> Result<&ModelEntry, ConfigError> {
        if self.models.is_empty() {
            return Err(ConfigError::NoModels(self.id.clone()));
        }
        let id = requested
            .or(self.default_model.as_deref())
            .unwrap_or(&self.models[0].id);
        self.models
            .iter()
            .find(|model| model.id == id)
            .ok_or_else(|| ConfigError::ModelNotFound(self.id.clone(), id.to_owned()))
    }
}

/// `/model` 可切换的一个模型候选，携带重建 Provider 所需的连接信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    /// provider 配置键。
    pub provider: String,
    /// provider 展示名称；缺省时展示配置键。
    pub provider_name: Option<String>,
    /// 服务商类型。
    pub kind: String,
    /// API 基础地址。
    pub base_url: String,
    /// 请求超时秒数。
    pub timeout: u64,
    /// 请求失败后的最大重试次数。
    pub max_retries: u32,
    /// 解析出的 API Key，缺失时无法切换到该模型。
    pub api_key: Option<String>,
    /// 是否为 provider 配置的默认模型。
    pub default: bool,
    /// 未应用任何覆盖的纯基线，用于全量重建。
    pub base_model: ModelEntry,
    /// 当前生效的模型配置（base_model 应用覆盖后的结果）。
    pub model: ModelEntry,
}

/// 模型候选解析错误。
#[derive(Debug, Error)]
pub enum ModelChoiceError {
    /// 未找到模型。
    #[error("model not found: {0}")]
    NotFound(String),
    /// provider 缺少 API Key。
    #[error("provider {0} is missing API key")]
    ApiKeyMissing(String),
    /// 不支持的服务商类型。
    #[error("unsupported provider kind: {0}")]
    UnsupportedKind(String),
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

/// 显示配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayConfig {
    /// 是否显示思考内容。
    pub thinking: bool,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            thinking: DEFAULT_SHOW_THINKING,
        }
    }
}

/// Agent 运行上限配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentConfig {
    /// 最大轮次数；0 表示不限制。
    pub max_turns: usize,
    /// 软压缩预留 token。
    pub reserve_tokens: u64,
    /// 硬阈值预留 token；0 表示禁用硬闸。
    pub hard_reserve_tokens: u64,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_turns: DEFAULT_MAX_TURNS,
            reserve_tokens: DEFAULT_RESERVE_TOKENS,
            hard_reserve_tokens: DEFAULT_HARD_RESERVE_TOKENS,
        }
    }
}

/// 内置工具的启用与停用配置。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolsConfig {
    /// 显式启用的工具名，优先于平台默认与停用列表。
    pub enabled: Vec<String>,
    /// 从平台默认集中停用的工具名。
    pub disabled: Vec<String>,
}

/// 完整的运行配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// `[agent]` 段的运行上限配置。
    pub agent: AgentConfig,
    /// `[default]` 段的全局默认值。
    pub defaults: DefaultConfig,
    /// 日志配置。
    pub logging: LoggingConfig,
    /// 会话配置。
    pub session: SessionConfig,
    /// 显示配置。
    pub display: DisplayConfig,
    /// 工具启用与停用配置。
    pub tools: ToolsConfig,
    /// 仅 config.toml 的 [[override]]；Params 层由 TuneState 独占。
    pub overrides: Vec<ModelOverride>,
    /// provider 配置集合。
    pub providers: BTreeMap<String, ProviderEntry>,
}

/// 配置加载与解析错误。
#[derive(Debug, Error)]
pub enum ConfigError {
    /// 读取配置失败。
    #[error("failed to read config: {0}")]
    Read(#[from] io::Error),
    /// 解析配置失败。
    #[error("failed to parse config: {0}")]
    Parse(#[from] toml::de::Error),
    /// 配置中没有 provider。
    #[error("no providers configured")]
    NoProviders,
    /// 指定的 provider 不存在。
    #[error("provider not found: {0}")]
    ProviderNotFound(String),
    /// provider 没有可用模型。
    #[error("provider {0} has no models configured or discovered")]
    NoModels(String),
    /// 指定的模型不存在。
    #[error("model {1} not found in provider {0}")]
    ModelNotFound(String, String),
    /// 使用了已废弃的 model 字段。
    #[error(
        "provider {0} uses removed `model` field; use `models = [...]`, or `default_model` plus `[[provider.{0}.models]]`"
    )]
    RemovedModelField(String),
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
    /// override 重复。
    #[error("duplicate override for {0}/{1}")]
    DuplicateOverride(String, String),
    /// override 指向不存在的 provider。
    #[error("override provider not found: {0}")]
    OverrideProviderNotFound(String),
    /// override 三项参数全空。
    #[error("override for {0}/{1} has no fields")]
    EmptyOverride(String, String),
    /// 上下文窗口为零。
    #[error("context_window must be greater than zero")]
    InvalidContextWindow,
    /// 最大输出 token 数为零。
    #[error("max_tokens must be greater than zero")]
    InvalidMaxTokens,
    /// 硬阈值预留 token 超过软压缩预留 token。
    #[error("hard_reserve_tokens must not exceed reserve_tokens")]
    InvalidHardReserveTokens,
}

/// API Key 来源问题。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeyIssue {
    /// 环境变量未设置且未配置 env_file。
    EnvVarMissing {
        /// 期望的环境变量名。
        env_name: String,
    },
    /// env_file 指定的文件不存在或不可读。
    EnvFileMissing {
        /// env_file 路径。
        path: PathBuf,
        /// 期望的环境变量名。
        env_name: String,
    },
    /// env_file 存在但未包含目标变量。
    EnvFileKeyMissing {
        /// env_file 路径。
        path: PathBuf,
        /// 期望的环境变量名。
        env_name: String,
    },
}

impl std::fmt::Display for ApiKeyIssue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EnvVarMissing { env_name } => {
                write!(formatter, "environment variable {env_name} is not set")
            }
            Self::EnvFileMissing { path, env_name } => write!(
                formatter,
                "env file {} is missing or unreadable (expected variable {env_name})",
                path.display()
            ),
            Self::EnvFileKeyMissing { path, env_name } => {
                write!(
                    formatter,
                    "env file {} does not contain {env_name}",
                    path.display()
                )
            }
        }
    }
}

/// 诊断 provider 的 API Key 来源；会读取 env_file。
pub fn diagnose_api_key(entry: &ProviderEntry, env: &Env) -> Option<ApiKeyIssue> {
    if env.vars.contains_key(&entry.api_key_env) {
        return None;
    }
    let Some(path) = &entry.env_file else {
        return Some(ApiKeyIssue::EnvVarMissing {
            env_name: entry.api_key_env.clone(),
        });
    };
    match std::fs::read_to_string(path) {
        Ok(text) if parse_env_file(&text).contains_key(&entry.api_key_env) => None,
        Ok(_) => Some(ApiKeyIssue::EnvFileKeyMissing {
            path: path.clone(),
            env_name: entry.api_key_env.clone(),
        }),
        Err(_) => Some(ApiKeyIssue::EnvFileMissing {
            path: path.clone(),
            env_name: entry.api_key_env.clone(),
        }),
    }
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

/// 合并 Config 与 Params 两层覆盖，按 source 排序且不去重。
// 保留两层全部条目，由 apply_overrides 逐字段应用。
pub fn effective_overrides(
    config_overrides: &[ModelOverride],
    cmd_overrides: &[ModelOverride],
) -> Vec<ModelOverride> {
    let mut merged = Vec::with_capacity(config_overrides.len() + cmd_overrides.len());
    merged.extend_from_slice(config_overrides);
    merged.extend_from_slice(cmd_overrides);
    merged.sort_by_key(|item| item.source);
    merged
}

/// 按 (provider, model) 应用覆盖到模型配置。
// Some("") 的 reasoning_effort 显式清空为 None；其余 None 表示不覆盖。
pub fn apply_overrides(overrides: &[ModelOverride], provider: &str, model: &mut ModelEntry) {
    for item in overrides
        .iter()
        .filter(|item| item.provider == provider && item.model == model.id)
    {
        if let Some(value) = item.context_window {
            model.context_window = value;
        }
        if let Some(value) = item.max_tokens {
            model.max_tokens = value;
        }
        if let Some(value) = item.reasoning {
            model.reasoning = value;
        }
        if let Some(value) = &item.reasoning_effort {
            model.reasoning_effort = (!value.is_empty()).then(|| value.clone());
        }
    }
}

impl Config {
    /// 选取 provider 并解析 API Key，进程环境变量优先于 env_file。
    pub fn resolve(&self, id: Option<&str>, env: &Env) -> Result<ResolvedProvider, ConfigError> {
        if self.providers.is_empty() {
            return Err(ConfigError::NoProviders);
        }
        let selected = selection::resolve_selection(
            self,
            CliSelection {
                provider: id.map(str::to_owned),
                ..CliSelection::default()
            },
            None,
        )
        .provider;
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
            default_model: entry.default_model.clone(),
            models: entry.models.clone(),
            timeout: entry.timeout,
            max_retries: entry.max_retries,
            api_key,
        })
    }

    /// 列出所有 provider 已配置的模型；缺少 API Key 的 provider 仍参与列表。
    pub fn model_choices(&self, env: &Env) -> Vec<ModelChoice> {
        let mut choices = Vec::new();
        for (id, entry) in &self.providers {
            let api_key = self
                .resolve(Some(id), env)
                .ok()
                .map(|resolved| resolved.api_key);
            for model in &entry.models {
                choices.push(ModelChoice {
                    provider: id.clone(),
                    provider_name: entry.name.clone(),
                    kind: entry.kind.clone(),
                    base_url: entry.base_url.clone(),
                    timeout: entry.timeout,
                    max_retries: entry.max_retries,
                    api_key: api_key.clone(),
                    default: entry.default_model.as_deref() == Some(model.id.as_str())
                        || self.defaults.model.as_deref() == Some(model.id.as_str()),
                    base_model: model.clone(),
                    model: model.clone(),
                });
            }
        }
        choices
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::Env;

    pub(crate) fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("toycode-config-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    pub(crate) fn dev_env(root: &Path) -> Env {
        Env {
            cwd: Some(root.to_path_buf()),
            ..Env::default()
        }
    }

    pub(crate) const MULTI: &str = r#"
default = "local"

[provider.local]
name = "Local Service"
base_url = "http://127.0.0.1:11434/v1"
default_model = "qwen"
api_key_env = "LOCAL_KEY"
env_file = ".env"

[[provider.local.models]]
id = "qwen"
context_window = 131072
reasoning = true
reasoning_effort = "medium"

[[provider.local.models]]
id = "qwen2.5"

[provider.openai]
name = "OpenAI"
# kind = "openai-completions"
base_url = "https://api.openai.com/v1"
default_model = "gpt-4o-mini"
api_key_env = "OPENAI_KEY"

[[provider.openai.models]]
id = "gpt-4o-mini"
"#;
}

#[cfg(test)]
mod api_key_tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use crate::test_support::temp_dir;

    fn entry(env_file: Option<PathBuf>) -> ProviderEntry {
        ProviderEntry {
            id: "p".to_owned(),
            name: Some("P".to_owned()),
            kind: "openai-completions".to_owned(),
            base_url: "http://x".to_owned(),
            default_model: None,
            models: Vec::new(),
            api_key_env: "TOYCODE_TEST_KEY".to_owned(),
            env_file,
            timeout: 30,
            max_retries: 2,
        }
    }

    #[test]
    fn diagnose_api_key_returns_none_when_env_var_present() {
        let env = Env {
            vars: [("TOYCODE_TEST_KEY".to_owned(), "value".to_owned())]
                .into_iter()
                .collect(),
            ..Env::default()
        };
        assert_eq!(diagnose_api_key(&entry(None), &env), None);
    }

    #[test]
    fn diagnose_api_key_reports_missing_env_var() {
        let issue = diagnose_api_key(&entry(None), &Env::default());
        assert_eq!(
            issue,
            Some(ApiKeyIssue::EnvVarMissing {
                env_name: "TOYCODE_TEST_KEY".to_owned()
            })
        );
    }

    #[test]
    fn diagnose_api_key_reports_missing_env_file() {
        let root = temp_dir("diagnose-missing-file");
        let path = root.join("absent.env");
        let issue = diagnose_api_key(&entry(Some(path.clone())), &Env::default());
        assert_eq!(
            issue,
            Some(ApiKeyIssue::EnvFileMissing {
                path,
                env_name: "TOYCODE_TEST_KEY".to_owned()
            })
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn diagnose_api_key_reports_key_absent_from_env_file() {
        let root = temp_dir("diagnose-key-absent");
        let path = root.join("present.env");
        fs::write(&path, "OTHER=value\n").unwrap();
        let issue = diagnose_api_key(&entry(Some(path.clone())), &Env::default());
        assert_eq!(
            issue,
            Some(ApiKeyIssue::EnvFileKeyMissing {
                path,
                env_name: "TOYCODE_TEST_KEY".to_owned()
            })
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn api_key_issue_display_mentions_path_and_variable() {
        let issue = ApiKeyIssue::EnvFileKeyMissing {
            path: PathBuf::from("/tmp/key.env"),
            env_name: "KEY".to_owned(),
        };
        let text = issue.to_string();
        assert!(text.contains("/tmp/key.env"));
        assert!(text.contains("KEY"));
    }
}
