//! 日志：写入 XDG 缓存目录，按天轮转并保留配置的天数。

use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;
use tracing::subscriber::set_global_default;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::ParseError;
use tracing_subscriber::fmt;
use tracing_subscriber::layer::SubscriberExt;

use tc_config::{Env, LoggingConfig, Profile, cache_dir};

const LOG_DIR: &str = "logs";
const LOG_FILE: &str = "toycode.log";

/// 日志初始化错误。
#[derive(Debug, Error)]
pub enum LoggingError {
    /// 配置的日志级别无法解析。
    #[error("invalid logging.level: {0}")]
    InvalidLevel(#[from] ParseError),
    /// 文件系统操作失败。
    #[error("failed to initialize logging: {0}")]
    Io(#[from] io::Error),
    /// 全局订阅者已被设置。
    #[error("logging subscriber already initialized: {0}")]
    AlreadyInitialized(String),
}

/// 解析日志级别过滤器。
fn build_filter(level: &str) -> Result<EnvFilter, ParseError> {
    EnvFilter::try_new(level)
}

fn build_appender(dir: &Path, keep_days: usize) -> Result<RollingFileAppender, LoggingError> {
    RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix(LOG_FILE)
        .max_log_files(keep_days)
        .build(dir)
        .map_err(|error| io::Error::other(error.to_string()).into())
}

/// 初始化全局 tracing 订阅者，返回的 guard 需保持存活以刷新日志。
pub fn init(env: &Env, logging: &LoggingConfig) -> Result<WorkerGuard, LoggingError> {
    let dir: PathBuf = cache_dir(Profile::current(), env).join(LOG_DIR);
    std::fs::create_dir_all(&dir)?;
    let appender = build_appender(&dir, logging.keep_days)?;
    let (writer, guard) = tracing_appender::non_blocking(appender);
    let filter = build_filter(&logging.level)?;
    let subscriber = tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_writer(writer).with_ansi(false));
    set_global_default(subscriber)
        .map_err(|error| LoggingError::AlreadyInitialized(error.to_string()))?;
    Ok(guard)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_level() {
        assert!(build_filter("info").is_ok());
        assert!(build_filter("foo=bar=baz").is_err());
    }

    #[test]
    fn init_creates_log_directory() {
        let root = std::env::temp_dir().join(format!("toycode-logging-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let env = Env {
            cwd: Some(root.clone()),
            ..Env::default()
        };
        let config = LoggingConfig {
            level: "info".to_owned(),
            keep_days: 7,
        };

        let guard = init(&env, &config).expect("init ok");
        let logs = root.join(".dev/cache/logs");
        assert!(logs.is_dir());
        assert!(!logs.join(LOG_FILE).exists());
        assert!(
            std::fs::read_dir(&logs)
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().starts_with(LOG_FILE))
        );
        drop(guard);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prunes_logs_beyond_keep_days() {
        let root = std::env::temp_dir().join(format!("toycode-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join(".dev/cache/logs");
        std::fs::create_dir_all(&dir).unwrap();
        for day in 1..=7 {
            std::fs::write(dir.join(format!("{LOG_FILE}.2020-01-{day:02}")), b"old").unwrap();
        }

        let _appender = build_appender(&dir, 3).expect("appender ok");

        let remaining: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains("2020-01-"))
            .collect();
        assert!(
            remaining.len() <= 3,
            "expected at most 3 old log files after pruning, got {}",
            remaining.len()
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
