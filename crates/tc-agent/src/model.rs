//! 模型目录快照、候选选择与运行时切换。

mod catalog;
mod command;
mod selection;

pub(crate) use catalog::refresh_catalog;
pub(crate) use command::{
    ModelCmdCtx, apply_model_command, model_arg, open_model_selector, select_model_runtime,
};
pub(crate) use selection::{format_model_list, runtime_from_choice, select_choice};

/// 跨模块共享的测试夹具。
#[cfg(test)]
pub(crate) mod testing {
    /// 构造测试用模型候选。
    pub(crate) fn test_choice(
        provider: &str,
        model: &str,
        api_key: Option<&str>,
    ) -> tc_config::ModelChoice {
        tc_config::ModelChoice {
            provider: provider.to_owned(),
            provider_name: Some(provider.to_uppercase()),
            kind: "openai-completions".to_owned(),
            base_url: "http://localhost/v1".to_owned(),
            timeout: 30,
            max_retries: 2,
            api_key: api_key.map(str::to_owned),
            default: false,
            base_model: tc_config::ModelEntry {
                id: model.to_owned(),
                context_window: 8192,
                max_tokens: 16384,
                reasoning: false,
                reasoning_effort: None,
                cache: tc_ai::CacheConfig {
                    cache_retention: tc_ai::CacheRetention::Short,
                    supports_long_cache_retention: false,
                    prompt_cache_key_mode: tc_ai::PromptCacheKeyMode::Auto,
                    session_affinity: tc_ai::SessionAffinity::Auto,
                    session_affinity_format: tc_ai::SessionAffinityFormat::Auto,
                    supports_explicit_prompt_cache_mode: false,
                },
            },
            model: tc_config::ModelEntry {
                id: model.to_owned(),
                context_window: 8192,
                max_tokens: 16384,
                reasoning: false,
                reasoning_effort: None,
                cache: tc_ai::CacheConfig {
                    cache_retention: tc_ai::CacheRetention::Short,
                    supports_long_cache_retention: false,
                    prompt_cache_key_mode: tc_ai::PromptCacheKeyMode::Auto,
                    session_affinity: tc_ai::SessionAffinity::Auto,
                    session_affinity_format: tc_ai::SessionAffinityFormat::Auto,
                    supports_explicit_prompt_cache_mode: false,
                },
            },
        }
    }
}
