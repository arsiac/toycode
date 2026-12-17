//! OpenAI 提示词缓存键与亲和头的纯策略：截断、发送判定、host 检测与头构造。

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};

use crate::{
    CacheRetention, Model, PromptCacheKeyMode, RequestOptions, SessionAffinity,
    SessionAffinityFormat,
};

/// prompt_cache_key 的最大 Unicode 字符数（pi 的 OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH）。
const PROMPT_CACHE_KEY_MAX_CHARS: usize = 64;

/// 按 64 个 Unicode 字符截断 prompt_cache_key。
pub(crate) fn clamp_prompt_cache_key(key: &str) -> String {
    key.chars().take(PROMPT_CACHE_KEY_MAX_CHARS).collect()
}

/// host 是否为 api.openai.com；stream() 已解析过 URL，这里只做字符串比较。
pub(crate) fn is_official_openai_host(host: Option<&str>) -> bool {
    host == Some("api.openai.com")
}

/// host 是否属于 OpenRouter；子串匹配与 pi 的 baseUrl.includes 一致。
pub(crate) fn is_openrouter_host(host: Option<&str>) -> bool {
    host.is_some_and(|host| host.contains("openrouter.ai"))
}

/// completions 的 prompt_cache_key 发送判定：官方端点或「long + 支持长保留」。
pub(crate) fn should_send_prompt_cache_key(
    mode: PromptCacheKeyMode,
    retention: CacheRetention,
    supports_long: bool,
    host_is_official: bool,
) -> bool {
    retention != CacheRetention::None
        && (mode == PromptCacheKeyMode::Enabled
            || (mode == PromptCacheKeyMode::Auto
                && (host_is_official || (retention == CacheRetention::Long && supports_long))))
}

/// responses 的 prompt_cache_key 发送判定：无 host 白名单，只看档位与模式。
pub(crate) fn should_send_responses_prompt_cache_key(
    mode: PromptCacheKeyMode,
    retention: CacheRetention,
) -> bool {
    retention != CacheRetention::None && mode != PromptCacheKeyMode::Disabled
}

/// auto 格式的 host 检测：openrouter.ai → openrouter，其余 → openai。
fn resolve_format(host: Option<&str>, format: SessionAffinityFormat) -> SessionAffinityFormat {
    match format {
        SessionAffinityFormat::Auto => {
            if is_openrouter_host(host) {
                SessionAffinityFormat::OpenRouter
            } else {
                SessionAffinityFormat::OpenAi
            }
        }
        explicit => explicit,
    }
}

/// 向 completions 请求体注入 prompt_cache_key 与长保留字段。
/// mode 只控制 key；真正的「关闭缓存」由 cache_retention = none 负责（与 pi 一致），
/// retention 字段与 mode 无关，两个协议保持同一口径。
pub(crate) fn inject_completions_prompt_cache(
    body: &mut Value,
    model: &Model,
    options: &RequestOptions,
    host_is_official: bool,
) {
    if should_send_prompt_cache_key(
        model.cache.prompt_cache_key_mode,
        options.cache_retention,
        model.cache.supports_long_cache_retention,
        host_is_official,
    ) && let Some(session_id) = options.session_id.as_deref()
    {
        body["prompt_cache_key"] = json!(clamp_prompt_cache_key(session_id));
    }
    if options.cache_retention == CacheRetention::Long && model.cache.supports_long_cache_retention
    {
        body["prompt_cache_retention"] = json!("24h");
    }
}

/// 向 responses 请求体注入 prompt_cache_key 与长保留字段。
pub(crate) fn inject_responses_prompt_cache(
    body: &mut Value,
    model: &Model,
    options: &RequestOptions,
) {
    if should_send_responses_prompt_cache_key(
        model.cache.prompt_cache_key_mode,
        options.cache_retention,
    ) && let Some(session_id) = options.session_id.as_deref()
    {
        body["prompt_cache_key"] = json!(clamp_prompt_cache_key(session_id));
    }
    let explicit = model.cache.supports_explicit_prompt_cache_mode;
    match (
        options.cache_retention,
        model.cache.supports_long_cache_retention,
        explicit,
    ) {
        (CacheRetention::Long, true, false) => body["prompt_cache_retention"] = json!("24h"),
        (CacheRetention::Long, true, true) => {
            body["prompt_cache_options"] = json!({ "ttl": "30m" });
        }
        (CacheRetention::None, _, true) => {
            body["prompt_cache_options"] = json!({ "mode": "explicit" });
        }
        // 其余（含 long + 不支持长保留）两者都不发。
        _ => {}
    }
}

/// completions 亲和头：auto 下仅 OpenRouter 发（pi 的 sendSessionAffinityHeaders）。
/// 返回 None 表示不发；None 档位的 session id 由调用侧过滤。
pub(crate) fn completions_affinity_headers(
    host: Option<&str>,
    session_id: Option<&str>,
    affinity: SessionAffinity,
    format: SessionAffinityFormat,
) -> Option<HeaderMap> {
    let send = match affinity {
        SessionAffinity::Enabled => true,
        SessionAffinity::Auto => is_openrouter_host(host),
        SessionAffinity::Disabled => false,
    };
    let session_id = session_id.filter(|_| send)?;
    let format = resolve_format(host, format);
    let mut headers = HeaderMap::new();
    let value = HeaderValue::from_str(session_id).ok()?;
    match format {
        SessionAffinityFormat::OpenRouter => {
            headers.insert(HeaderName::from_static("x-session-id"), value);
        }
        SessionAffinityFormat::OpenAi => {
            headers.insert(HeaderName::from_static("session_id"), value.clone());
            headers.insert(
                HeaderName::from_static("x-client-request-id"),
                value.clone(),
            );
            headers.insert(HeaderName::from_static("x-session-affinity"), value);
        }
        SessionAffinityFormat::OpenAiNoSession => {
            headers.insert(
                HeaderName::from_static("x-client-request-id"),
                value.clone(),
            );
            headers.insert(HeaderName::from_static("x-session-affinity"), value);
        }
        // auto 已解析为 openai/openrouter，不会到达。
        SessionAffinityFormat::Auto => {}
    }
    Some(headers)
}

/// responses 亲和头：无 host 门控（auto 也发），但尊重 session_affinity = disabled；
/// 发 session-id（不带下划线）+ x-client-request-id。
pub(crate) fn responses_affinity_headers(
    host: Option<&str>,
    session_id: Option<&str>,
    affinity: SessionAffinity,
    format: SessionAffinityFormat,
) -> Option<HeaderMap> {
    if affinity == SessionAffinity::Disabled {
        return None;
    }
    let session_id = session_id?;
    let format = resolve_format(host, format);
    let mut headers = HeaderMap::new();
    let value = HeaderValue::from_str(session_id).ok()?;
    match format {
        SessionAffinityFormat::OpenRouter => {
            headers.insert(HeaderName::from_static("x-session-id"), value);
        }
        SessionAffinityFormat::OpenAi => {
            headers.insert(HeaderName::from_static("session-id"), value.clone());
            headers.insert(HeaderName::from_static("x-client-request-id"), value);
        }
        SessionAffinityFormat::OpenAiNoSession => {
            headers.insert(HeaderName::from_static("x-client-request-id"), value);
        }
        SessionAffinityFormat::Auto => {}
    }
    Some(headers)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{CacheRetention, PromptCacheKeyMode, SessionAffinity, SessionAffinityFormat};

    fn model() -> Model {
        Model::new("m", "openai")
    }

    #[test]
    fn clamps_key_to_64_unicode_characters() {
        let key = "会话亲和键-".repeat(40);
        assert_eq!(clamp_prompt_cache_key(&key).chars().count(), 64);
        assert_eq!(clamp_prompt_cache_key("short"), "short");
        // 多字节字符按字符而非字节截断，不产生半个字符。
        let multibyte = "会话".repeat(100);
        let clamped = clamp_prompt_cache_key(&multibyte);
        assert_eq!(clamped.chars().count(), 64);
        assert!(clamped.chars().all(|c| c == '会' || c == '话'));
    }

    #[test]
    fn official_host_detection_is_exact() {
        assert!(is_official_openai_host(Some("api.openai.com")));
        // 伪端点：host 不同即不匹配；URL 解析失败（None）保守不发。
        assert!(!is_official_openai_host(Some("api.openai.com.example.net")));
        assert!(!is_official_openai_host(Some("notapi.openai.com")));
        assert!(!is_official_openai_host(None));
    }

    #[test]
    fn openrouter_host_detection() {
        assert!(is_openrouter_host(Some("openrouter.ai")));
        assert!(!is_openrouter_host(Some("api.openai.com")));
        assert!(!is_openrouter_host(None));
    }

    #[test]
    fn completions_key_requires_retention_and_mode_or_whitelist() {
        // auto + 官方端点：发。
        assert!(should_send_prompt_cache_key(
            PromptCacheKeyMode::Auto,
            CacheRetention::Short,
            false,
            true
        ));
        // auto + 第三方 + short：不发。
        assert!(!should_send_prompt_cache_key(
            PromptCacheKeyMode::Auto,
            CacheRetention::Short,
            false,
            false
        ));
        // auto + 第三方 + long + supports_long：发（pi 的第二分支）。
        assert!(should_send_prompt_cache_key(
            PromptCacheKeyMode::Auto,
            CacheRetention::Long,
            true,
            false
        ));
        // auto + 第三方 + long + 不支持：不发。
        assert!(!should_send_prompt_cache_key(
            PromptCacheKeyMode::Auto,
            CacheRetention::Long,
            false,
            false
        ));
        // enabled 任意端点都发；disabled 与 none 一律不发。
        assert!(should_send_prompt_cache_key(
            PromptCacheKeyMode::Enabled,
            CacheRetention::Short,
            false,
            false
        ));
        assert!(!should_send_prompt_cache_key(
            PromptCacheKeyMode::Disabled,
            CacheRetention::Short,
            true,
            true
        ));
        assert!(!should_send_prompt_cache_key(
            PromptCacheKeyMode::Auto,
            CacheRetention::None,
            true,
            true
        ));
    }

    #[test]
    fn responses_key_has_no_host_whitelist() {
        assert!(should_send_responses_prompt_cache_key(
            PromptCacheKeyMode::Auto,
            CacheRetention::Short
        ));
        assert!(should_send_responses_prompt_cache_key(
            PromptCacheKeyMode::Enabled,
            CacheRetention::Short
        ));
        assert!(!should_send_responses_prompt_cache_key(
            PromptCacheKeyMode::Enabled,
            CacheRetention::None
        ));
        assert!(!should_send_responses_prompt_cache_key(
            PromptCacheKeyMode::Auto,
            CacheRetention::None
        ));
        assert!(!should_send_responses_prompt_cache_key(
            PromptCacheKeyMode::Disabled,
            CacheRetention::Long
        ));
    }

    #[test]
    fn completions_injection_matches_pi_fields() {
        let mut model = model();
        model.cache.prompt_cache_key_mode = PromptCacheKeyMode::Auto;
        let options = RequestOptions {
            session_id: Some("session-1".into()),
            cache_retention: CacheRetention::Short,
            ..RequestOptions::default()
        };
        // 官方端点且 short：只发 key。
        let mut body = json!({ "model": "m" });
        inject_completions_prompt_cache(&mut body, &model, &options, true);
        assert_eq!(body["prompt_cache_key"], json!("session-1"));
        assert!(body.get("prompt_cache_retention").is_none());

        // long + supports_long：key 与 24h 都发。
        model.cache.supports_long_cache_retention = true;
        let options = RequestOptions {
            session_id: Some("session-1".into()),
            cache_retention: CacheRetention::Long,
            ..RequestOptions::default()
        };
        let mut body = json!({ "model": "m" });
        inject_completions_prompt_cache(&mut body, &model, &options, false);
        assert_eq!(body["prompt_cache_key"], json!("session-1"));
        assert_eq!(body["prompt_cache_retention"], json!("24h"));

        // 无 session id：key 不发；此时 retention=short，24h 字段同样不发。
        let options = RequestOptions {
            cache_retention: CacheRetention::Short,
            ..RequestOptions::default()
        };
        let mut body = json!({ "model": "m" });
        inject_completions_prompt_cache(&mut body, &model, &options, true);
        assert!(body.get("prompt_cache_key").is_none());
        assert!(body.get("prompt_cache_retention").is_none());

        // disabled：key 不发，但 retention 与 mode 无关（与 responses 同一口径）。
        model.cache.prompt_cache_key_mode = PromptCacheKeyMode::Disabled;
        let options = RequestOptions {
            session_id: Some("session-1".into()),
            cache_retention: CacheRetention::Long,
            ..RequestOptions::default()
        };
        let mut body = json!({ "model": "m" });
        inject_completions_prompt_cache(&mut body, &model, &options, true);
        assert!(body.get("prompt_cache_key").is_none());
        assert_eq!(body["prompt_cache_retention"], json!("24h"));
    }

    #[test]
    fn responses_injection_covers_three_retention_branches() {
        let mut model = model();
        model.cache.supports_explicit_prompt_cache_mode = true;
        let make = |retention: CacheRetention| RequestOptions {
            session_id: Some("session-1".into()),
            cache_retention: retention,
            ..RequestOptions::default()
        };
        // long + supports_long + 显式模式：ttl 30m。
        model.cache.supports_long_cache_retention = true;
        let mut body = json!({ "model": "m" });
        inject_responses_prompt_cache(&mut body, &model, &make(CacheRetention::Long));
        assert_eq!(body["prompt_cache_key"], json!("session-1"));
        assert_eq!(body["prompt_cache_options"], json!({ "ttl": "30m" }));
        assert!(body.get("prompt_cache_retention").is_none());

        // long + supports_long + 旧模型：24h 旧字段。
        model.cache.supports_explicit_prompt_cache_mode = false;
        let mut body = json!({ "model": "m" });
        inject_responses_prompt_cache(&mut body, &model, &make(CacheRetention::Long));
        assert_eq!(body["prompt_cache_retention"], json!("24h"));
        assert!(body.get("prompt_cache_options").is_none());

        // none + 显式模式：mode explicit 关闭缓存。
        model.cache.supports_explicit_prompt_cache_mode = true;
        let mut body = json!({ "model": "m" });
        inject_responses_prompt_cache(&mut body, &model, &make(CacheRetention::None));
        assert!(body.get("prompt_cache_key").is_none());
        assert_eq!(body["prompt_cache_options"], json!({ "mode": "explicit" }));

        // long + 不支持长保留：key 仍发（responses 无白名单），保留字段不发。
        model.cache.supports_explicit_prompt_cache_mode = false;
        model.cache.supports_long_cache_retention = false;
        let mut body = json!({ "model": "m" });
        inject_responses_prompt_cache(&mut body, &model, &make(CacheRetention::Long));
        assert_eq!(body["prompt_cache_key"], json!("session-1"));
        assert!(body.get("prompt_cache_retention").is_none());
        assert!(body.get("prompt_cache_options").is_none());
    }

    #[test]
    fn completions_affinity_headers_follow_send_table() {
        // auto：OpenRouter 发 x-session-id；官方端点不发头（靠 prompt_cache_key 字段）。
        let headers = completions_affinity_headers(
            Some("openrouter.ai"),
            Some("session-1"),
            SessionAffinity::Auto,
            SessionAffinityFormat::Auto,
        );
        let headers = headers.expect("openrouter auto sends headers");
        assert_eq!(headers.get("x-session-id").unwrap(), "session-1");
        assert!(headers.get("session_id").is_none());
        assert!(headers.get("x-session-affinity").is_none());

        assert!(
            completions_affinity_headers(
                Some("api.openai.com"),
                Some("session-1"),
                SessionAffinity::Auto,
                SessionAffinityFormat::Auto,
            )
            .is_none()
        );

        // enabled + openai 格式：三头。
        let headers = completions_affinity_headers(
            Some("api.openai.com"),
            Some("session-1"),
            SessionAffinity::Enabled,
            SessionAffinityFormat::OpenAi,
        )
        .expect("enabled sends headers");
        assert_eq!(headers.get("session_id").unwrap(), "session-1");
        assert_eq!(headers.get("x-client-request-id").unwrap(), "session-1");
        assert_eq!(headers.get("x-session-affinity").unwrap(), "session-1");

        // enabled + openai-nosession：只发后两头。
        let headers = completions_affinity_headers(
            Some("proxy.example"),
            Some("session-1"),
            SessionAffinity::Enabled,
            SessionAffinityFormat::OpenAiNoSession,
        )
        .expect("enabled sends headers");
        assert!(headers.get("session_id").is_none());
        assert_eq!(headers.get("x-client-request-id").unwrap(), "session-1");
        assert_eq!(headers.get("x-session-affinity").unwrap(), "session-1");

        // disabled 与无 session id 一律不发。
        assert!(
            completions_affinity_headers(
                Some("openrouter.ai"),
                Some("session-1"),
                SessionAffinity::Disabled,
                SessionAffinityFormat::OpenAi,
            )
            .is_none()
        );
        assert!(
            completions_affinity_headers(
                Some("openrouter.ai"),
                None,
                SessionAffinity::Enabled,
                SessionAffinityFormat::OpenAi,
            )
            .is_none()
        );
    }

    #[test]
    fn responses_affinity_headers_use_hyphenated_session_id() {
        // responses 无门控：非 OpenRouter 也发 session-id + x-client-request-id。
        let headers = responses_affinity_headers(
            Some("api.openai.com"),
            Some("session-1"),
            SessionAffinity::Auto,
            SessionAffinityFormat::Auto,
        )
        .expect("responses sends headers");
        assert_eq!(headers.get("session-id").unwrap(), "session-1");
        assert_eq!(headers.get("x-client-request-id").unwrap(), "session-1");
        assert!(headers.get("x-session-affinity").is_none());
        assert!(headers.get("session_id").is_none());

        // OpenRouter 仍走 x-session-id。
        let headers = responses_affinity_headers(
            Some("openrouter.ai"),
            Some("session-1"),
            SessionAffinity::Auto,
            SessionAffinityFormat::Auto,
        )
        .expect("responses sends headers");
        assert_eq!(headers.get("x-session-id").unwrap(), "session-1");

        // 无 session id 不发。
        assert!(
            responses_affinity_headers(
                Some("api.openai.com"),
                None,
                SessionAffinity::Auto,
                SessionAffinityFormat::Auto,
            )
            .is_none()
        );
        // disabled：显式关闭，responses 也不发（与 completions 同一口径）。
        assert!(
            responses_affinity_headers(
                Some("api.openai.com"),
                Some("session-1"),
                SessionAffinity::Disabled,
                SessionAffinityFormat::Auto,
            )
            .is_none()
        );
        // enabled：任意端点都发。
        let headers = responses_affinity_headers(
            Some("proxy.example"),
            Some("session-1"),
            SessionAffinity::Enabled,
            SessionAffinityFormat::Auto,
        )
        .expect("enabled sends headers");
        assert_eq!(headers.get("session-id").unwrap(), "session-1");
        assert_eq!(headers.get("x-client-request-id").unwrap(), "session-1");
    }

    #[test]
    fn serde_strings_match_config_values() {
        // serde 值必须与配置手写解析值一致，否则 /tune 或外部配置 API 会读到不同字符串。
        let cases = [
            (SessionAffinityFormat::Auto, "auto"),
            (SessionAffinityFormat::OpenAi, "openai"),
            (SessionAffinityFormat::OpenAiNoSession, "openai-nosession"),
            (SessionAffinityFormat::OpenRouter, "openrouter"),
        ];
        for (value, expected) in cases {
            let text = serde_json::to_string(&value).unwrap();
            assert_eq!(text, format!("\"{}\"", expected), "serde of {value:?}");
            let parsed: SessionAffinityFormat = serde_json::from_str(&text).unwrap();
            assert_eq!(parsed, value, "serde roundtrip of {value:?}");
        }
    }
}
