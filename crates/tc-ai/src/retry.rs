//! 跨 Provider 共享的重试策略：可重试判定、Retry-After 解析与指数退避。

use std::time::Duration;

use reqwest::header::HeaderMap;

use crate::Error;

/// 指数退避基线。
pub(crate) const RETRY_BASE_DELAY: Duration = Duration::from_secs(1);
/// 指数退避上限。
pub(crate) const RETRY_MAX_DELAY: Duration = Duration::from_secs(30);

/// 一次请求的失败结果：统一错误 + 可选的服务端重试提示。
pub(crate) struct RetryableError {
    /// 统一错误。
    pub(crate) error: Error,
    /// 服务端 Retry-After 提示。
    pub(crate) retry_after: Option<Duration>,
}

/// 仅需重试的瞬时错误；确定性失败与本地超时不重试。
pub(crate) fn is_retryable(error: &Error) -> bool {
    match error {
        Error::Http(source) => !source.is_timeout(),
        Error::Api { status, .. } => matches!(*status, 408 | 429 | 500..=599),
        _ => false,
    }
}

/// 解析 Retry-After 头的整数秒值，其余格式回落指数退避。
pub(crate) fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    let secs = value.trim().parse::<u64>().ok()?;
    Some(Duration::from_secs(secs))
}

/// 指数退避：base * 2^attempt，封顶 max。
pub(crate) fn backoff_delay(attempt: u32, base: Duration, max: Duration) -> Duration {
    base.checked_mul(1u32 << attempt.min(31))
        .unwrap_or(max)
        .min(max)
}

#[cfg(test)]
mod tests {
    use serde_json::Value;
    use std::time::Duration;

    use super::*;

    #[test]
    fn is_retryable_whitelists_transient_errors() {
        let api = |status| Error::Api {
            status,
            body: String::new(),
        };
        for status in [408, 429, 500, 502, 503, 504] {
            assert!(is_retryable(&api(status)), "status {status} should retry");
        }
        for status in [400, 401, 403, 404, 422] {
            assert!(
                !is_retryable(&api(status)),
                "status {status} must not retry"
            );
        }
        let parse_error = Error::ParseResponse {
            model: "m".to_owned(),
            payload: "x".to_owned(),
            source: serde_json::from_str::<Value>("{").unwrap_err(),
        };
        assert!(!is_retryable(&parse_error));
        assert!(!is_retryable(&Error::Stream("broken".to_owned())));
        assert!(!is_retryable(&Error::Cancelled));
    }

    #[test]
    fn parse_retry_after_accepts_integer_seconds_only() {
        let mut headers = HeaderMap::new();
        assert_eq!(parse_retry_after(&headers), None);
        headers.insert(reqwest::header::RETRY_AFTER, "5".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(5)));
        headers.insert(
            reqwest::header::RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(parse_retry_after(&headers), None);
        headers.insert(reqwest::header::RETRY_AFTER, "abc".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), None);
    }

    #[test]
    fn backoff_delay_grows_exponentially_and_caps() {
        let base = Duration::from_secs(1);
        let max = Duration::from_secs(30);
        assert_eq!(backoff_delay(0, base, max), Duration::from_secs(1));
        assert_eq!(backoff_delay(1, base, max), Duration::from_secs(2));
        assert_eq!(backoff_delay(2, base, max), Duration::from_secs(4));
        assert_eq!(backoff_delay(10, base, max), max);
        assert_eq!(backoff_delay(u32::MAX, base, max), max);
    }
}
