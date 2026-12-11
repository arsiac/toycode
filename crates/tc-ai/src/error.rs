//! 统一错误类型与结果别名。

use thiserror::Error;

/// 模型层错误。
#[derive(Debug, Error)]
pub enum Error {
    /// HTTP 请求失败。
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),

    /// 响应解析失败。
    #[error("failed to parse response: {0}")]
    Json(#[from] serde_json::Error),

    /// API 返回错误状态码。
    #[error("API returned {status}: {body}")]
    Api {
        /// HTTP 状态码。
        status: u16,
        /// 响应正文。
        body: String,
    },

    /// SSE 流异常。
    #[error("SSE stream error: {0}")]
    Stream(String),

    /// 操作被取消。
    #[error("operation cancelled")]
    Cancelled,
}

/// 模型层结果别名。
pub type Result<T> = std::result::Result<T, Error>;
