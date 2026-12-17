//! 模型候选选择、运行时 provider/model 构建与列表格式化。

use tc_ai::{AnthropicProvider, LlmProvider, Model};

/// 按 provider 与可选模型 ID 从目录中选取启动模型。
pub(crate) fn select_choice<'a>(
    choices: &'a [tc_config::ModelChoice],
    provider: &str,
    requested: Option<&str>,
) -> Result<&'a tc_config::ModelChoice, Box<dyn std::error::Error>> {
    let candidates: Vec<_> = choices
        .iter()
        .filter(|choice| choice.provider == provider)
        .collect();
    if candidates.is_empty() {
        return Err(tc_config::ConfigError::NoModels(provider.to_owned()).into());
    }
    let chosen = match requested {
        Some(id) => candidates
            .iter()
            .find(|choice| choice.model.id == id)
            .copied()
            .ok_or_else(|| {
                tc_config::ConfigError::ModelNotFound(provider.to_owned(), id.to_owned())
            })?,
        None => candidates
            .iter()
            .copied()
            .find(|choice| choice.default)
            .unwrap_or(candidates[0]),
    };
    Ok(chosen)
}

/// 用候选重建运行时 provider 与 model。
pub(crate) fn runtime_from_choice(
    choice: &tc_config::ModelChoice,
) -> Result<(LlmProvider, Model), tc_config::ModelChoiceError> {
    let api_key = choice
        .api_key
        .clone()
        .ok_or_else(|| tc_config::ModelChoiceError::ApiKeyMissing(choice.provider.clone()))?;
    let provider = if choice.kind == "anthropic" {
        AnthropicProvider::with_timeout(choice.base_url.clone(), api_key, choice.timeout)
            .with_max_retries(choice.max_retries)
            .into()
    } else {
        // OpenAI 两种 kind 映射对应协议；其余（含遗留 "openai"）仍报不支持。
        let protocol = match choice.kind.as_str() {
            "openai-completions" => tc_ai::OpenAiProtocol::Completions,
            "openai-responses" => tc_ai::OpenAiProtocol::Responses,
            _ => {
                return Err(tc_config::ModelChoiceError::UnsupportedKind(
                    choice.kind.clone(),
                ));
            }
        };
        tc_ai::OpenAiProvider::with_timeout_and_protocol(
            choice.base_url.clone(),
            api_key,
            choice.timeout,
            protocol,
        )
        .with_max_retries(choice.max_retries)
        .into()
    };
    let mut model = Model::with_options(
        choice.model.id.clone(),
        choice.provider.clone(),
        choice.model.context_window,
        choice.model.reasoning,
        choice.model.reasoning_effort.clone(),
    );
    model.max_output_tokens = choice.model.max_tokens;
    model.cache = choice.model.cache;
    Ok((provider, model))
}

/// 生成 `/model` 列表：当前 → 默认 → provider → ID 排序，当前模型以 `*` 标记。
pub(crate) fn format_model_list(choices: &[tc_config::ModelChoice], current: &Model) -> String {
    let mut ordered: Vec<&tc_config::ModelChoice> = choices.iter().collect();
    ordered.sort_by(|a, b| {
        let a_key = (
            a.provider != current.provider || a.model.id != current.id,
            !a.default,
            a.provider.as_str(),
            a.model.id.as_str(),
        );
        let b_key = (
            b.provider != current.provider || b.model.id != current.id,
            !b.default,
            b.provider.as_str(),
            b.model.id.as_str(),
        );
        a_key.cmp(&b_key)
    });
    let mut lines = vec!["Available models:".to_owned()];
    for choice in ordered {
        let active = choice.provider == current.provider && choice.model.id == current.id;
        lines.push(format!(
            "  {}/{}{}",
            choice.provider,
            choice.model.id,
            if active { " *" } else { "" }
        ));
    }
    if choices.is_empty() {
        lines.push("  (none)".to_owned());
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::testing::test_choice;

    #[test]
    fn select_choice_prefers_requested_then_default() {
        let mut choices = vec![
            test_choice("local", "a", Some("key")),
            test_choice("local", "b", Some("key")),
            test_choice("remote", "c", Some("key")),
        ];
        choices[1].default = true;
        assert_eq!(
            select_choice(&choices, "local", None).unwrap().model.id,
            "b"
        );
        assert_eq!(
            select_choice(&choices, "local", Some("b"))
                .unwrap()
                .model
                .id,
            "b"
        );
        assert!(select_choice(&choices, "missing", None).is_err());
        assert!(select_choice(&choices, "local", Some("c")).is_err());
    }

    #[test]
    fn runtime_from_choice_builds_model_and_validates() {
        let choice = test_choice("local", "a", Some("key"));
        let (provider, model) = runtime_from_choice(&choice).unwrap();
        assert_eq!(tc_ai::Provider::id(&provider), "openai-completions");
        assert_eq!(model.id, "a");
        assert_eq!(model.provider, "local");
        assert_eq!(model.context_window, 8192);
        assert_eq!(model.max_output_tokens, 16384);

        let mut responses = test_choice("local", "a", Some("key"));
        responses.kind = "openai-responses".to_owned();
        let (provider, _) = runtime_from_choice(&responses).unwrap();
        assert_eq!(tc_ai::Provider::id(&provider), "openai-responses");

        let mut legacy = test_choice("local", "a", Some("key"));
        legacy.kind = "openai".to_owned();
        assert!(matches!(
            runtime_from_choice(&legacy),
            Err(tc_config::ModelChoiceError::UnsupportedKind(_))
        ));

        let mut anthropic = test_choice("local", "a", Some("key"));
        anthropic.kind = "anthropic".to_owned();
        let (provider, _) = runtime_from_choice(&anthropic).unwrap();
        assert_eq!(tc_ai::Provider::id(&provider), "anthropic");

        let no_key = test_choice("local", "a", None);
        assert!(matches!(
            runtime_from_choice(&no_key),
            Err(tc_config::ModelChoiceError::ApiKeyMissing(_))
        ));
        let mut bad_kind = test_choice("local", "a", Some("key"));
        bad_kind.kind = "other".to_owned();
        assert!(matches!(
            runtime_from_choice(&bad_kind),
            Err(tc_config::ModelChoiceError::UnsupportedKind(_))
        ));
    }

    #[test]
    fn format_model_list_sorts_current_default_then_provider() {
        let mut choices = vec![
            test_choice("a", "one", Some("k1")),
            test_choice("b", "two", Some("k2")),
            test_choice("c", "three", Some("k3")),
        ];
        choices[1].default = true;
        let model = Model::with_options("three", "c", 8192, false, None);
        let list = format_model_list(&choices, &model);
        assert_eq!(list, "Available models:\n  c/three *\n  b/two\n  a/one");
    }

    #[test]
    fn runtime_from_choice_applies_max_retries() {
        let mut choice = test_choice("p", "m", Some("k"));
        choice.max_retries = 7;
        let (provider, _) = runtime_from_choice(&choice).unwrap();
        assert_eq!(provider.max_retries(), 7);
    }
}
