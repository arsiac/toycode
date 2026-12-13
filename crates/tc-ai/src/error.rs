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

    /// SSE 数据块解析失败，携带模型与响应片段。
    #[error("failed to parse {model} response: {source} (payload: {payload})")]
    ParseResponse {
        /// 请求的 provider 与模型。
        model: String,
        /// 截断后的响应片段。
        payload: String,
        /// JSON 解析错误。
        #[source]
        source: serde_json::Error,
    },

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

impl Error {
    /// 是否为认证失败。
    pub fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Api { status: 401, .. })
    }
}

/// 模型层结果别名。
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_unauthorized_only_for_401() {
        assert!(
            Error::Api {
                status: 401,
                body: String::new()
            }
            .is_unauthorized()
        );
        assert!(
            !Error::Api {
                status: 403,
                body: String::new()
            }
            .is_unauthorized()
        );
        assert!(
            !Error::Api {
                status: 500,
                body: String::new()
            }
            .is_unauthorized()
        );
        assert!(!Error::Stream("network error".to_owned()).is_unauthorized());
    }
}
