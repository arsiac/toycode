//! 配置、缓存与数据目录解析，以及 env_file 路径校验。

use std::path::{Path, PathBuf};

use super::{APP_NAME, CONFIG_FILE, ConfigError, Env, Profile};

/// 按 profile 返回配置目录。
pub fn config_dirs(profile: Profile, env: &Env) -> Vec<PathBuf> {
    match profile {
        Profile::Dev => env
            .cwd
            .as_ref()
            .map(|cwd| vec![cwd.join(".dev").join("config")])
            .unwrap_or_default(),
        Profile::Release => env
            .config_dir
            .as_ref()
            .map(|dir| vec![dir.join(APP_NAME)])
            .unwrap_or_default(),
    }
}

/// 返回配置文件的写入目标；候选目录为空时用相对路径兜底。
pub fn config_file_path(profile: Profile, env: &Env) -> PathBuf {
    config_dirs(profile, env)
        .first()
        .cloned()
        .unwrap_or_else(|| match profile {
            Profile::Dev => PathBuf::from(".dev").join("config"),
            Profile::Release => PathBuf::from(".config").join(APP_NAME),
        })
        .join(CONFIG_FILE)
}

/// 返回应用专属缓存目录：开发构建用工作区 `.dev/cache`，发布构建用 XDG 缓存目录。
pub fn cache_dir(profile: Profile, env: &Env) -> PathBuf {
    match profile {
        Profile::Dev => env
            .cwd
            .clone()
            .unwrap_or_default()
            .join(".dev")
            .join("cache"),
        Profile::Release => env
            .cache_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from(".cache"))
            .join(APP_NAME),
    }
}

/// 返回应用专属数据目录：开发构建用工作区 `.dev/data`，发布构建用 XDG 数据目录。
pub fn data_dir(profile: Profile, env: &Env) -> PathBuf {
    match profile {
        Profile::Dev => env
            .cwd
            .clone()
            .unwrap_or_default()
            .join(".dev")
            .join("data"),
        Profile::Release => env
            .data_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from(".local/share"))
            .join(APP_NAME),
    }
}

/// env_file 只接受文件名，防止读取配置目录外的文件。
pub(crate) fn resolve_env_file(name: &str, dir: &Path) -> Result<PathBuf, ConfigError> {
    let trimmed = name.trim();
    let is_plain = !trimmed.is_empty()
        && !trimmed.contains('/')
        && !trimmed.contains('\\')
        && !trimmed.contains('\0')
        && Path::new(trimmed)
            .file_name()
            .and_then(|value| value.to_str())
            == Some(trimmed);
    if !is_plain {
        return Err(ConfigError::InvalidEnvFile(name.to_owned()));
    }
    let path = dir.join(trimmed);
    if let Ok(metadata) = std::fs::symlink_metadata(&path)
        && metadata.file_type().is_symlink()
    {
        return Err(ConfigError::InvalidEnvFile(name.to_owned()));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use crate::test_support::{MULTI, dev_env, temp_dir};
    use crate::{CONFIG_FILE, load};

    #[test]
    fn dev_dir_uses_cwd() {
        let env = Env {
            cwd: Some(PathBuf::from("/work")),
            ..Env::default()
        };
        assert_eq!(
            config_dirs(Profile::Dev, &env),
            vec![PathBuf::from("/work/.dev/config")]
        );
    }

    #[test]
    fn release_dir_uses_dirs_config_dir() {
        let env = Env {
            config_dir: Some(PathBuf::from("/home/u/.config")),
            ..Env::default()
        };
        assert_eq!(
            config_dirs(Profile::Release, &env),
            vec![PathBuf::from("/home/u/.config/toycode")]
        );
    }

    #[test]
    fn release_dir_without_config_dir_is_empty() {
        let env = Env::default();
        assert!(config_dirs(Profile::Release, &env).is_empty());
    }

    #[test]
    fn config_file_path_uses_profile_dirs() {
        let env = Env {
            cwd: Some(PathBuf::from("/work")),
            config_dir: Some(PathBuf::from("/home/u/.config")),
            ..Env::default()
        };
        assert_eq!(
            config_file_path(Profile::Dev, &env),
            PathBuf::from("/work/.dev/config/config.toml")
        );
        assert_eq!(
            config_file_path(Profile::Release, &env),
            PathBuf::from("/home/u/.config/toycode/config.toml")
        );
    }

    #[test]
    fn config_file_path_falls_back_when_dirs_unavailable() {
        let env = Env::default();
        assert_eq!(
            config_file_path(Profile::Dev, &env),
            PathBuf::from(".dev/config/config.toml")
        );
        assert_eq!(
            config_file_path(Profile::Release, &env),
            PathBuf::from(".config/toycode/config.toml")
        );
    }

    #[test]
    fn cache_dir_uses_dev_cache() {
        let env = Env {
            cwd: Some(PathBuf::from("/work")),
            ..Env::default()
        };
        assert_eq!(
            cache_dir(Profile::Dev, &env),
            PathBuf::from("/work/.dev/cache")
        );
    }

    #[test]
    fn cache_dir_uses_dirs_cache_dir() {
        let env = Env {
            cache_dir: Some(PathBuf::from("/home/u/.cache")),
            ..Env::default()
        };
        assert_eq!(
            cache_dir(Profile::Release, &env),
            PathBuf::from("/home/u/.cache/toycode")
        );
    }

    #[test]
    fn cache_dir_falls_back_when_unavailable() {
        let env = Env::default();
        assert_eq!(
            cache_dir(Profile::Release, &env),
            PathBuf::from(".cache/toycode")
        );
    }

    #[cfg(unix)]
    #[test]
    fn env_file_rejects_symlink() {
        use std::os::unix::fs::symlink;

        let root = temp_dir("symlink");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), MULTI).unwrap();
        symlink("/etc/passwd", dir.join(".env")).unwrap();

        let error = load(Profile::Dev, &dev_env(&root)).unwrap_err();
        assert!(matches!(error, ConfigError::InvalidEnvFile(_)));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn env_file_accepts_plain_filename() {
        let root = temp_dir("plain-name");
        let dir = root.join(".dev/config");
        fs::create_dir_all(&dir).unwrap();
        let text = MULTI.replace("env_file = \".env\"", "env_file = \"test.env\"");
        fs::write(dir.join(CONFIG_FILE), text).unwrap();

        let config = load(Profile::Dev, &dev_env(&root)).unwrap();
        assert_eq!(
            config.providers["local"].env_file,
            Some(dir.join("test.env"))
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn env_file_rejects_traversal() {
        let invalid = [
            "../secret.env",
            "/etc/passwd",
            "sub/test.env",
            "sub\\test.env",
            "..",
            ".",
            "test.env/../secret.env",
            "",
        ];
        for (index, name) in invalid.iter().enumerate() {
            let root = temp_dir(&format!("traversal-{index}"));
            let dir = root.join(".dev/config");
            fs::create_dir_all(&dir).unwrap();
            let text = format!(
                "[provider.p]\nname = 'p'\nbase_url = 'http://x'\napi_key_env = 'K'\nenv_file = '{name}'\n"
            );
            fs::write(dir.join(CONFIG_FILE), text).unwrap();

            let error = load(Profile::Dev, &dev_env(&root)).unwrap_err();
            assert!(matches!(error, ConfigError::InvalidEnvFile(_)), "{name}");
            let _ = fs::remove_dir_all(&root);
        }
    }
}
