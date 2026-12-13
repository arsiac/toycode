//! 上次模型选择的记忆与启动选择解析。

use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tracing::warn;

use super::{Config, Env, Profile, data_dir};

/// 上次成功切换的模型选择。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ModelSelection {
    /// 记忆的 provider 配置键。
    pub provider: String,
    /// 记忆的模型 ID。
    pub model: String,
}

/// 命令行显式指定的 provider 与模型。
#[derive(Debug, Default, Clone)]
pub struct CliSelection {
    /// `--provider` 指定的键。
    pub provider: Option<String>,
    /// `--model` 指定的模型 ID。
    pub model: Option<String>,
}

/// 本次启动最终使用的 provider 与可选模型 ID。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSelection {
    /// 最终选中的 provider 配置键。
    pub provider: String,
    /// 传给 `select_choice` 的模型 ID，None 表示取目录兜底。
    pub model: Option<String>,
    /// 模型是否来自记忆，供启动容错区分来源。
    pub model_from_memory: bool,
}

/// 按显式配置、记忆与顺序兜底解析本次选择。调用方须保证 providers 非空。
pub fn resolve_selection(
    config: &Config,
    cli: CliSelection,
    remembered: Option<&ModelSelection>,
) -> ResolvedSelection {
    let provider = cli
        .provider
        .or_else(|| config.defaults.provider.clone())
        .or_else(|| {
            remembered
                .filter(|s| config.providers.contains_key(&s.provider))
                .map(|s| s.provider.clone())
        })
        .or_else(|| config.providers.keys().next().cloned())
        .expect("providers is not empty");
    let explicit = cli.model.or_else(|| config.defaults.model.clone());
    let (model, model_from_memory) = match explicit {
        Some(id) => (Some(id), false),
        None => match remembered.filter(|s| s.provider == provider) {
            Some(s) => (Some(s.model.clone()), true),
            None => (
                config
                    .providers
                    .get(&provider)
                    .and_then(|e| e.default_model.clone()),
                false,
            ),
        },
    };
    ResolvedSelection {
        provider,
        model,
        model_from_memory,
    }
}

/// 读取上次记忆；文件不存在时静默返回 None。
pub fn load_selection(profile: Profile, env: &Env) -> Option<ModelSelection> {
    let path = selection_file_path(profile, env);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            warn!(path = %path.display(), error = %error, "failed to read model selection");
            return None;
        }
    };
    match toml::from_str(&text) {
        Ok(selection) => Some(selection),
        Err(error) => {
            warn!(path = %path.display(), error = %error, "failed to parse model selection");
            None
        }
    }
}

/// 保存上次记忆，失败仅记录日志。
pub fn save_selection(profile: Profile, env: &Env, selection: &ModelSelection) {
    let dir = data_dir(profile, env);
    if let Err(error) = std::fs::create_dir_all(&dir) {
        warn!(path = %dir.display(), error = %error, "failed to create data directory");
        return;
    }
    let text = match toml::to_string(selection) {
        Ok(text) => text,
        Err(error) => {
            warn!(error = %error, "failed to serialize model selection");
            return;
        }
    };
    let tmp = dir.join(format!("selection.{}.tmp", std::process::id()));
    if let Err(error) = std::fs::write(&tmp, text) {
        warn!(path = %tmp.display(), error = %error, "failed to write model selection");
        return;
    }
    let target = dir.join("selection.toml");
    if let Err(error) = std::fs::rename(&tmp, &target) {
        warn!(path = %target.display(), error = %error, "failed to commit model selection");
    }
}

/// 返回记忆文件的路径。
fn selection_file_path(profile: Profile, env: &Env) -> PathBuf {
    data_dir(profile, env).join("selection.toml")
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;
    use crate::test_support::{MULTI, dev_env, temp_dir};
    use crate::{CONFIG_FILE, load};

    fn multi_config(root: &Path) -> Config {
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();
        load(Profile::Dev, &dev_env(root)).unwrap()
    }

    #[test]
    fn resolve_selection_provider_priority() {
        let root = temp_dir("selection-provider");
        let config = multi_config(&root);
        let remembered = ModelSelection {
            provider: "openai".into(),
            model: "gpt-4o-mini".into(),
        };

        let cli = CliSelection {
            provider: Some("openai".into()),
            ..CliSelection::default()
        };
        assert_eq!(
            resolve_selection(&config, cli, Some(&remembered)).provider,
            "openai"
        );

        let resolved = resolve_selection(&config, CliSelection::default(), Some(&remembered));
        assert_eq!(resolved.provider, "local");

        let mut config = config;
        config.defaults.provider = None;
        let resolved = resolve_selection(&config, CliSelection::default(), Some(&remembered));
        assert_eq!(resolved.provider, "openai");

        let mut stale = remembered;
        stale.provider = "deleted".into();
        let resolved = resolve_selection(&config, CliSelection::default(), Some(&stale));
        assert_eq!(resolved.provider, "local");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_selection_model_priority() {
        let root = temp_dir("selection-model");
        let mut config = multi_config(&root);
        config.defaults.provider = None;
        let remembered = ModelSelection {
            provider: "openai".into(),
            model: "gpt-4o-mini".into(),
        };

        let resolved = resolve_selection(&config, CliSelection::default(), Some(&remembered));
        assert_eq!(resolved.provider, "openai");
        assert_eq!(resolved.model.as_deref(), Some("gpt-4o-mini"));
        assert!(resolved.model_from_memory);

        let cli = CliSelection {
            model: Some("cli-model".into()),
            ..CliSelection::default()
        };
        let resolved = resolve_selection(&config, cli, Some(&remembered));
        assert_eq!(resolved.model.as_deref(), Some("cli-model"));
        assert!(!resolved.model_from_memory);

        config.defaults.model = Some("default-model".into());
        let resolved = resolve_selection(&config, CliSelection::default(), Some(&remembered));
        assert_eq!(resolved.model.as_deref(), Some("default-model"));
        assert!(!resolved.model_from_memory);

        config.defaults.model = None;
        config.defaults.provider = Some("local".into());
        let resolved = resolve_selection(&config, CliSelection::default(), Some(&remembered));
        assert_eq!(resolved.provider, "local");
        assert_eq!(resolved.model.as_deref(), Some("qwen"));
        assert!(!resolved.model_from_memory);

        config.defaults.provider = None;
        config.providers.get_mut("local").unwrap().default_model = None;
        let resolved = resolve_selection(&config, CliSelection::default(), None);
        assert_eq!(resolved.provider, "local");
        assert_eq!(resolved.model, None);
        assert!(!resolved.model_from_memory);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_selection_default_model_beats_provider_default() {
        let root = temp_dir("selection-behavior-change");
        let mut config = multi_config(&root);
        config.defaults.model = Some("global-model".into());
        let resolved = resolve_selection(&config, CliSelection::default(), None);
        assert_eq!(resolved.model.as_deref(), Some("global-model"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn load_selection_missing_file_returns_none() {
        let root = temp_dir("selection-missing");
        assert!(load_selection(Profile::Dev, &dev_env(&root)).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn load_selection_corrupt_file_returns_none() {
        let root = temp_dir("selection-corrupt");
        let dir = root.join(".dev/data");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("selection.toml"), "not = [valid").unwrap();
        assert!(load_selection(Profile::Dev, &dev_env(&root)).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_selection_roundtrip() {
        let root = temp_dir("selection-roundtrip");
        let env = dev_env(&root);
        let selection = ModelSelection {
            provider: "xunfei".into(),
            model: "spark".into(),
        };
        save_selection(Profile::Dev, &env, &selection);
        assert_eq!(load_selection(Profile::Dev, &env), Some(selection));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_selection_unwritable_dir_does_not_panic() {
        let root = temp_dir("selection-unwritable");
        fs::write(root.join(".dev"), "not a directory").unwrap();
        let env = dev_env(&root);
        let selection = ModelSelection {
            provider: "p".into(),
            model: "m".into(),
        };
        save_selection(Profile::Dev, &env, &selection);
        assert!(load_selection(Profile::Dev, &env).is_none());
        let _ = fs::remove_dir_all(&root);
    }
}
