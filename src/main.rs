//! CLI 入口：无参数进入 TUI，--mode text/json 为非交互输出。
//! 用 --provider 选择配置中的模型，-c/--continue 续接最近会话，--cwd 指定工作目录。
//! 执行 cargo run -- "问题"。

use std::error::Error;
use std::path::{Path, PathBuf};

use tc_agent::{RunOptions, run};
use tc_config::{self, Env};
use toycode::cli::parse_args;
use tracing::{error, info};

#[tokio::main]
async fn main() {
    if let Err(failure) = execute().await {
        eprintln!("Error: {failure}");
        std::process::exit(1);
    }
}

async fn execute() -> Result<(), Box<dyn Error>> {
    let Some(cli) = parse_args()? else {
        return Ok(());
    };
    if let Some(cwd) = cli.cwd.clone() {
        apply_cwd(&cwd)?;
    }
    let env = Env::from_process();
    let config = tc_config::load(tc_config::Profile::current(), &env)?;
    let _guard = toycode::logging::init(&env, &config.logging)?;
    info!(
        level = %config.logging.level,
        keep_days = config.logging.keep_days,
        "logging initialized"
    );

    let result = run(&env, &config, RunOptions::from(cli)).await;
    if let Err(ref failure) = result {
        error!(error = %failure, "run failed");
    }
    result
}

/// 校验绝对路径为非空且已存在的目录。
fn validate_cwd(absolute: &Path, original: &Path) -> Result<(), String> {
    if original.as_os_str().is_empty() {
        return Err("invalid --cwd '': path is empty".to_owned());
    }
    let metadata = std::fs::metadata(absolute)
        .map_err(|error| format!("invalid --cwd '{}': {error}", original.display()))?;
    if !metadata.is_dir() {
        return Err(format!(
            "invalid --cwd '{}': not a directory",
            original.display()
        ));
    }
    Ok(())
}

/// 将 `--cwd` 按 `current` 解析为绝对路径并校验其为已存在目录。
fn resolve_cwd(current: &Path, value: &Path) -> Result<PathBuf, String> {
    let absolute = if value.is_absolute() {
        value.to_path_buf()
    } else {
        current.join(value)
    };
    validate_cwd(&absolute, value)?;
    Ok(absolute)
}

/// 解析并切换进程工作目录；错误保留用户传入的原值。
fn apply_cwd(value: &Path) -> Result<(), Box<dyn Error>> {
    let absolute = if value.is_absolute() {
        validate_cwd(value, value)?;
        value.to_path_buf()
    } else {
        let current = std::env::current_dir()
            .map_err(|error| format!("invalid --cwd '{}': {error}", value.display()))?;
        resolve_cwd(&current, value)?
    };
    std::env::set_current_dir(&absolute)
        .map_err(|error| format!("invalid --cwd '{}': {error}", value.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("toycode-cwd-{}-{name}", std::process::id()))
    }

    #[test]
    fn resolve_cwd_accepts_absolute_directory() {
        let root = temp_root("absolute");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let resolved = resolve_cwd(&root, &root).unwrap();
        assert_eq!(resolved, root);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_cwd_joins_relative_path() {
        let root = temp_root("relative");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let resolved = resolve_cwd(&root, Path::new("sub")).unwrap();
        assert_eq!(resolved, root.join("sub"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_cwd_rejects_file() {
        let root = temp_root("file");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("a.txt");
        std::fs::write(&file, "hello").unwrap();
        let error = resolve_cwd(&root, &file).unwrap_err();
        assert!(error.starts_with("invalid --cwd '"));
        assert!(error.contains("not a directory"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_cwd_rejects_missing_path() {
        let root = temp_root("missing");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let missing = root.join("missing");
        let error = resolve_cwd(&root, &missing).unwrap_err();
        assert!(error.starts_with("invalid --cwd '"));
        assert!(error.contains("missing"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_cwd_rejects_empty_path() {
        let root = temp_root("empty");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let error = resolve_cwd(&root, Path::new("")).unwrap_err();
        assert_eq!(error, "invalid --cwd '': path is empty");
        let _ = std::fs::remove_dir_all(&root);
    }
}
