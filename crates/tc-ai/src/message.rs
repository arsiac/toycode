//! 强类型消息模型：内容块、角色、用量与工具定义。

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 模型消息里的单个内容块。内部统一表示，Provider 适配层负责互转。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    /// 文本内容。
    Text {
        /// 文本正文。
        text: String,
    },
    /// 推理内容。
    Thinking {
        /// 推理文本。
        thinking: String,
        /// 服务商返回的推理签名（如有）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// 工具调用请求。
    ToolCall {
        /// 调用标识，用于关联工具结果。
        id: String,
        /// 工具名称。
        name: String,
        /// 调用参数。
        arguments: Value,
    },
    /// 图片内容。
    Image {
        /// base64 编码的图像数据。
        data: String,
        /// 图片的 MIME 类型。
        mime_type: String,
    },
}

/// 模型停止原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// 正常结束。
    Stop,
    /// 达到输出长度上限。
    Length,
    /// 请求调用工具。
    ToolUse,
    /// 发生错误。
    Error,
    /// 被取消。
    #[default]
    Aborted,
}

/// 每百万 token 的美元价格，由调用方提供。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TokenPrices {
    /// 输入价格。
    pub input: f64,
    /// 输出价格。
    pub output: f64,
    /// 缓存读取价格。
    pub cache_read: f64,
    /// 缓存写入价格。
    pub cache_write: f64,
}

/// 单次请求的 token 用量。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Usage {
    /// 输入 token 数。
    #[serde(default)]
    pub input_tokens: u64,
    /// 输出 token 数。
    #[serde(default)]
    pub output_tokens: u64,
    /// 缓存读取 token 数。
    #[serde(default)]
    pub cache_read_tokens: u64,
    /// 缓存写入 token 数。
    #[serde(default)]
    pub cache_write_tokens: u64,
}

impl Usage {
    /// 累加另一份用量。
    pub fn accumulate(&mut self, other: Usage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cache_write_tokens += other.cache_write_tokens;
    }

    /// 返回全部 token 数之和。
    /// OpenAI 兼容端点的 input_tokens 已含 cache_read_tokens，重复计入会虚高。
    pub fn total(&self) -> u64 {
        self.input_tokens + self.output_tokens + self.cache_write_tokens
    }

    /// 按价格表计算美元成本。
    pub fn cost_usd(&self, prices: &TokenPrices) -> f64 {
        let fresh_input = self.input_tokens.saturating_sub(self.cache_read_tokens);
        (fresh_input as f64 * prices.input
            + self.output_tokens as f64 * prices.output
            + self.cache_read_tokens as f64 * prices.cache_read
            + self.cache_write_tokens as f64 * prices.cache_write)
            / 1_000_000.0
    }
}

/// 一次 assistant 响应的聚合结果（由 StreamEvent 归并得到）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AssistantMessage {
    /// 响应包含的内容块。
    pub content: Vec<ContentBlock>,
    /// token 用量。
    pub usage: Usage,
    /// 停止原因。
    pub stop_reason: StopReason,
}

impl AssistantMessage {
    /// 按价格表计算本次响应的美元成本。
    pub fn cost_usd(&self, prices: &TokenPrices) -> f64 {
        self.usage.cost_usd(prices)
    }
}

/// 消息角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// 系统指令。
    System,
    /// 用户输入。
    User,
    /// 模型回复。
    Assistant,
    /// 工具结果。
    Tool,
}

/// 发给 Provider 的消息。内容块与角色分离，便于投影到不同协议。
#[derive(Debug, Clone, PartialEq)]
pub struct LlmMessage {
    /// 消息角色。
    pub role: Role,
    /// 消息内容块。
    pub content: Vec<ContentBlock>,
    /// role == Tool 时，对应的工具调用 id。
    pub tool_call_id: Option<String>,
}

impl LlmMessage {
    /// 用指定角色构造一条文本消息。
    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            content: vec![ContentBlock::Text { text: text.into() }],
            tool_call_id: None,
        }
    }

    /// 构造一条用户文本消息。
    pub fn user(text: impl Into<String>) -> Self {
        Self::text(Role::User, text)
    }

    /// 构造一条系统文本消息。
    pub fn system(text: impl Into<String>) -> Self {
        Self::text(Role::System, text)
    }

    /// 构造一条工具结果消息。
    pub fn tool_result(id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: vec![ContentBlock::Text { text: text.into() }],
            tool_call_id: Some(id.into()),
        }
    }
}

/// 工具定义（提供给模型，JSON Schema 描述参数）。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    /// 工具名称。
    pub name: String,
    /// 工具用途说明。
    pub description: String,
    /// 参数的 JSON Schema。
    pub parameters: Value,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_costs_by_category() {
        let usage = Usage {
            input_tokens: 1_000_000,
            output_tokens: 500_000,
            cache_read_tokens: 200_000,
            cache_write_tokens: 100_000,
        };
        let prices = TokenPrices {
            input: 2.0,
            output: 8.0,
            cache_read: 0.5,
            cache_write: 4.0,
        };
        let cost = usage.cost_usd(&prices);
        // input 已含 cache_read，按非缓存部分计价：0.8M×2 + 0.5M×8 + 0.2M×0.5 + 0.1M×4 = 6.1
        assert!((cost - 6.1).abs() < 1e-9);
        let assistant = AssistantMessage {
            usage,
            ..AssistantMessage::default()
        };
        assert!((assistant.cost_usd(&prices) - cost).abs() < 1e-9);
    }

    #[test]
    fn total_does_not_double_count_cache_read() {
        let usage = Usage {
            input_tokens: 11,
            output_tokens: 3,
            cache_read_tokens: 5,
            cache_write_tokens: 0,
        };
        assert_eq!(usage.total(), 14);
    }

    #[test]
    fn cost_does_not_double_count_cache_read() {
        let prices = TokenPrices {
            input: 1.0,
            output: 1.0,
            cache_read: 0.1,
            cache_write: 1.0,
        };
        let usage = Usage {
            input_tokens: 11,
            output_tokens: 0,
            cache_read_tokens: 5,
            cache_write_tokens: 0,
        };
        // 6 个非缓存输入按 1.0，5 个缓存按 0.1。
        let expected = (6.0 * 1.0 + 5.0 * 0.1) / 1_000_000.0;
        assert!((usage.cost_usd(&prices) - expected).abs() < 1e-12);
    }
}
