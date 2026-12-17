//! Provider trait 与统一流式事件类型。

use std::pin::Pin;

use futures::Stream;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{ContentBlock, LlmMessage, Result, Role, StopReason, ToolSpec, Usage};

/// 提示词缓存保留档位。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheRetention {
    /// 不写入缓存；除 Responses 显式缓存模式的 `mode:"explicit"` 外不发缓存字段。
    #[default]
    None,
    /// 服务商默认档位（Anthropic 5 分钟、OpenAI 默认）。
    Short,
    /// 长保留（Anthropic 1 小时、OpenAI 24h/30m）。
    Long,
}

/// prompt_cache_key 发送模式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptCacheKeyMode {
    /// 仅官方端点或「long + 支持长保留」发送。
    #[default]
    Auto,
    /// 总是发送。
    Enabled,
    /// 从不发送。
    Disabled,
}

/// 亲和头开关；auto 需表达「OpenRouter 自动开、其余自动关」，故为三态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionAffinity {
    /// OpenRouter 发头，其余不发。
    #[default]
    Auto,
    /// 任意端点都发头。
    Enabled,
    /// 不发头。
    Disabled,
}

/// 亲和头格式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionAffinityFormat {
    /// 按 host 检测：openrouter.ai → openrouter，其余 → openai。
    #[default]
    Auto,
    /// session_id + x-client-request-id + x-session-affinity。
    #[serde(rename = "openai")]
    OpenAi,
    /// x-client-request-id + x-session-affinity；不认 session_id 的端点。
    #[serde(rename = "openai-nosession")]
    OpenAiNoSession,
    /// 仅 x-session-id。
    #[serde(rename = "openrouter")]
    OpenRouter,
}

/// 提示词缓存相关配置：保留档位、能力开关与发送模式。
/// 抽成子结构后，`Model` / `ModelEntry` 各持一个字段，复制与默认值集中管理。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CacheConfig {
    /// 缓存保留档位。
    pub cache_retention: CacheRetention,
    /// 是否支持长保留（Anthropic 1h / OpenAI 24h）。
    pub supports_long_cache_retention: bool,
    /// prompt_cache_key 发送模式。
    pub prompt_cache_key_mode: PromptCacheKeyMode,
    /// 亲和头开关。
    pub session_affinity: SessionAffinity,
    /// 亲和头格式。
    pub session_affinity_format: SessionAffinityFormat,
    /// 是否接受 prompt_cache_options（Responses 显式缓存模式）。
    pub supports_explicit_prompt_cache_mode: bool,
}

/// 模型标识与上下文参数。
#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    /// 模型 ID。
    pub id: String,
    /// 所属 Provider 标识。
    pub provider: String,
    /// 上下文窗口大小。
    pub context_window: u32,
    /// 最大输出 token 数。
    pub max_output_tokens: u32,
    /// 是否开启思考。
    pub reasoning: bool,
    /// 思考等级，对应 OpenAI 兼容端点的 reasoning_effort。
    pub reasoning_effort: Option<String>,
    /// 提示词缓存配置（档位、能力与发送模式）。
    pub cache: CacheConfig,
}

impl Model {
    /// 用模型 ID 与 Provider 标识构造配置，其余取常用默认值。
    pub fn new(id: impl Into<String>, provider: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            provider: provider.into(),
            context_window: 128_000,
            max_output_tokens: 16_384,
            reasoning: true,
            reasoning_effort: None,
            // Model 默认服务商短档；None 是 RequestOptions 的默认，不等价。
            cache: CacheConfig {
                cache_retention: CacheRetention::Short,
                ..Default::default()
            },
        }
    }

    /// 用完整参数构造模型配置。
    pub fn with_options(
        id: impl Into<String>,
        provider: impl Into<String>,
        context_window: u32,
        reasoning: bool,
        reasoning_effort: Option<String>,
    ) -> Self {
        Self {
            id: id.into(),
            provider: provider.into(),
            context_window,
            max_output_tokens: 16_384,
            reasoning,
            reasoning_effort,
            cache: CacheConfig {
                cache_retention: CacheRetention::Short,
                ..Default::default()
            },
        }
    }
}

/// 从 OpenAI 兼容端点发现的模型元数据；可序列化为目录缓存。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredModel {
    /// 模型 ID。
    pub id: String,
    /// 上下文窗口。
    pub context_window: u32,
    /// 是否支持思考。
    pub reasoning: bool,
    /// 推荐思考等级。
    pub reasoning_effort: Option<String>,
    /// 接口是否显式给出上下文窗口。
    pub context_window_provided: bool,
    /// 接口是否显式给出思考能力。
    pub reasoning_provided: bool,
}

/// 单次请求的可选参数。
#[derive(Debug, Clone, Default)]
pub struct RequestOptions {
    /// 最大输出 token 数。
    pub max_tokens: Option<u32>,
    /// 采样温度。
    pub temperature: Option<f32>,
    /// 附加元数据。
    pub metadata: Option<Value>,
    /// 会话亲和键，派生 prompt_cache_key 与亲和头。
    pub session_id: Option<String>,
    /// 缓存保留档位。优先于 `Model.cache_retention`（后者只是配置来源），
    /// 请求级覆盖；None 档位保持既有调用方行为不变。
    pub cache_retention: CacheRetention,
}

/// 内容块的增量。文本/推理用 block 索引关联，工具调用额外带 index/id/name。
#[derive(Debug, Clone, PartialEq)]
pub enum ContentDelta {
    /// 文本增量。
    Text {
        /// 本次新增文本。
        text: String,
    },
    /// 推理增量。
    Thinking {
        /// 本次新增推理文本。
        thinking: String,
    },
    /// 推理签名增量：存 Responses 的 `reasoning.encrypted_content`，
    /// 供下轮回放生成 reasoning item。属元数据，TUI 不展示。
    ThinkingSignature {
        /// 推理签名（加密内容）。
        signature: String,
    },
    /// 工具调用 id 增量。
    ToolCallId {
        /// 工具调用序号。
        index: usize,
        /// 调用 id。
        id: String,
    },
    /// 工具名称增量。
    ToolCallName {
        /// 工具调用序号。
        index: usize,
        /// 工具名称。
        name: String,
    },
    /// 工具参数增量。
    ToolCallArguments {
        /// 工具调用序号。
        index: usize,
        /// 本次新增参数片段。
        arguments: String,
    },
}

/// Provider 广播的统一事件；不含任何 UI 语义。
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// 消息开始。
    MessageStart {
        /// 消息角色。
        role: Role,
    },
    /// 内容块开始：text/thinking 的 block 里 text/thinking 为空，由后续 delta 填充。
    ContentBlockStart {
        /// 内容块索引。
        index: usize,
        /// 初始内容块。
        block: ContentBlock,
    },
    /// 内容块增量。
    ContentBlockDelta {
        /// 内容块索引。
        index: usize,
        /// 增量内容。
        delta: ContentDelta,
    },
    /// 内容块结束。
    ContentBlockStop {
        /// 内容块索引。
        index: usize,
    },
    /// 消息级更新，携带停止原因。
    MessageDelta {
        /// 本次增量用量，无则留空。
        usage: Option<Usage>,
        /// 停止原因。
        stop_reason: Option<StopReason>,
    },
    /// 最终用量，来自流末尾独立 chunk，优先级高于增量。
    Usage(Usage),
    /// 消息结束。
    MessageStop,
}

/// Provider 事件流类型别名。
pub type EventStream<'a> = Pin<Box<dyn Stream<Item = Result<StreamEvent>> + Send + 'a>>;

/// 统一多 Provider 流式接口。差异被关在具体实现里。
pub trait Provider: Send + Sync {
    /// Provider 标识。
    fn id(&self) -> &str;

    /// 发起流式请求并返回统一事件流。
    fn stream<'a>(
        &'a self,
        model: &'a Model,
        messages: &'a [LlmMessage],
        tools: &'a [ToolSpec],
        options: &'a RequestOptions,
        cancel: CancellationToken,
    ) -> EventStream<'a>;
}
