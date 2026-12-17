//! Anthropic 缓存断点生成：按保留档位产出 cache_control。

use serde_json::{Value, json};

use crate::CacheRetention;

/// 按保留档位生成 cache_control；长保留需模型声明支持。
pub(crate) fn cache_control(retention: CacheRetention, supports_long: bool) -> Option<Value> {
    match retention {
        CacheRetention::None => None,
        CacheRetention::Short => Some(json!({ "type": "ephemeral" })),
        CacheRetention::Long if supports_long => Some(json!({ "type": "ephemeral", "ttl": "1h" })),
        // 不支持长保留时省略 ttl 字段，即服务商默认档（5 分钟）。
        CacheRetention::Long => Some(json!({ "type": "ephemeral" })),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn none_retention_emits_nothing() {
        assert_eq!(cache_control(CacheRetention::None, true), None);
        assert_eq!(cache_control(CacheRetention::None, false), None);
    }

    #[test]
    fn short_retention_emits_ephemeral_without_ttl() {
        assert_eq!(
            cache_control(CacheRetention::Short, false),
            Some(json!({ "type": "ephemeral" }))
        );
    }

    #[test]
    fn long_retention_adds_ttl_only_when_supported() {
        assert_eq!(
            cache_control(CacheRetention::Long, true),
            Some(json!({ "type": "ephemeral", "ttl": "1h" }))
        );
        // 退化分支只发 ephemeral，不发 "5m"：部分兼容网关只接受两种原生形态。
        assert_eq!(
            cache_control(CacheRetention::Long, false),
            Some(json!({ "type": "ephemeral" }))
        );
    }
}
