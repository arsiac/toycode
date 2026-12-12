//! 模型引用解析：`provider/model`、`provider:model` 与裸模型 ID。

use super::{ModelChoice, ModelChoiceError};

/// 拆分模型引用：优先冒号，其次按已知 provider 的最长前缀切分斜杠。
fn split_model_spec<'a>(spec: &'a str, choices: &[ModelChoice]) -> (Option<&'a str>, &'a str) {
    if let Some((provider, model)) = spec.split_once(':') {
        return (Some(provider.trim()), model.trim());
    }
    let mut best: Option<(&'a str, &'a str)> = None;
    for (index, _) in spec.match_indices('/') {
        let candidate = spec[..index].trim();
        let model = spec[index + 1..].trim();
        if candidate.is_empty() || model.is_empty() {
            continue;
        }
        for choice in choices {
            if choice.provider.eq_ignore_ascii_case(candidate)
                && best.is_none_or(|(previous, _)| candidate.len() > previous.len())
            {
                best = Some((candidate, model));
            }
        }
    }
    best.map(|(provider, model)| (Some(provider), model))
        .unwrap_or((None, spec.trim()))
}

/// 按 `provider/model`、`provider:model` 或模型 ID 查找候选。
pub fn find_model_choice<'a>(
    choices: &'a [ModelChoice],
    spec: &str,
) -> Result<&'a ModelChoice, ModelChoiceError> {
    let (provider, model_id) = split_model_spec(spec, choices);
    choices
        .iter()
        .find(|choice| {
            choice.model.id == model_id
                && provider.is_none_or(|id| choice.provider.eq_ignore_ascii_case(id))
        })
        .ok_or_else(|| ModelChoiceError::NotFound(spec.to_owned()))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::test_support::{MULTI, dev_env, temp_dir};
    use crate::{CONFIG_FILE, load};

    #[test]
    fn find_model_choice_matches_id_and_qualified_name() {
        let root = temp_dir("find-choice");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();
        let env = dev_env(&root);
        let config = load(crate::Profile::Dev, &env).unwrap();
        let choices = config.model_choices(&env);
        assert_eq!(
            find_model_choice(&choices, "qwen2.5").unwrap().provider,
            "local"
        );
        assert_eq!(
            find_model_choice(&choices, "openai:gpt-4o-mini")
                .unwrap()
                .provider,
            "openai"
        );
        assert_eq!(
            find_model_choice(&choices, "openai/gpt-4o-mini")
                .unwrap()
                .provider,
            "openai"
        );
        assert_eq!(
            find_model_choice(&choices, "LOCAL/qwen2.5")
                .unwrap()
                .provider,
            "local"
        );
        assert!(find_model_choice(&choices, "local/qwen").unwrap().default);
        assert!(
            !find_model_choice(&choices, "local/qwen2.5")
                .unwrap()
                .default
        );
        assert!(matches!(
            find_model_choice(&choices, "missing"),
            Err(ModelChoiceError::NotFound(_))
        ));
        assert!(matches!(
            find_model_choice(&choices, "local:gpt-4o-mini"),
            Err(ModelChoiceError::NotFound(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn find_model_choice_uses_qualified_name_for_provider() {
        let root = temp_dir("qualified-choice");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let text = r#"
[provider.a]
name = "A"
base_url = "http://a"
api_key_env = "A_KEY"

[[provider.a.models]]
id = "shared"

[provider.b]
name = "B"
base_url = "http://b"
api_key_env = "B_KEY"

[[provider.b.models]]
id = "shared"
"#;
        fs::write(dir.join(CONFIG_FILE), text).unwrap();
        let env = dev_env(&root);
        let config = load(crate::Profile::Dev, &env).unwrap();
        let choices = config.model_choices(&env);
        assert_eq!(
            find_model_choice(&choices, "b:shared").unwrap().provider,
            "b"
        );
        assert_eq!(
            find_model_choice(&choices, "b/shared").unwrap().provider,
            "b"
        );
        assert!(matches!(
            find_model_choice(&choices, "c:shared"),
            Err(ModelChoiceError::NotFound(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn find_model_choice_splits_provider_id_containing_slash() {
        let root = temp_dir("slash-provider");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let text = r#"
[provider."openrouter/free"]
name = "OpenRouter"
base_url = "http://x"
api_key_env = "K"

[[provider."openrouter/free".models]]
id = "anthropic/claude"
"#;
        fs::write(dir.join(CONFIG_FILE), text).unwrap();
        let env = dev_env(&root);
        let config = load(crate::Profile::Dev, &env).unwrap();
        let choices = config.model_choices(&env);
        let choice = find_model_choice(&choices, "openrouter/free/anthropic/claude").unwrap();
        assert_eq!(choice.model.id, "anthropic/claude");
        assert_eq!(choice.provider, "openrouter/free");
        let _ = fs::remove_dir_all(&root);
    }
}
