//! Provider trait 与统一流式事件类型。

use std::pin::Pin;

use futures::Stream;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{ContentBlock, LlmMessage, Result, Role, StopReason, ToolSpec, Usage};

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
