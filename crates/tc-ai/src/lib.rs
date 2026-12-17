//! 统一多 Provider 流式 LLM API：强类型消息、usage/cost、协议适配。
//! 包含消息类型、Provider trait 与 OpenAI 兼容流式实现。

pub mod anthropic;
pub mod error;
pub mod llm_provider;
pub mod message;
pub mod openai;
pub mod provider;
pub(crate) mod retry;

pub use anthropic::AnthropicProvider;
pub use error::{Error, Result};
pub use llm_provider::LlmProvider;
pub use message::{
    AssistantMessage, ContentBlock, LlmMessage, Role, StopReason, TokenPrices, ToolSpec, Usage,
};
pub use openai::{OpenAiProtocol, OpenAiProvider};
pub use provider::{
    CacheConfig, CacheRetention, ContentDelta, DiscoveredModel, EventStream, Model,
    PromptCacheKeyMode, Provider, RequestOptions, SessionAffinity, SessionAffinityFormat,
    StreamEvent,
};
