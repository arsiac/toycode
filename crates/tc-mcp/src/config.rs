//! MCP server 配置，从配置目录的 mcp.json 读取。

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;
use thiserror::Error;

/// 配置加载错误。
#[derive(Debug, Error)]
pub enum ConfigError {
    /// 读取文件失败。
    #[error("failed to read mcp.json: {0}")]
    Read(#[from] std::io::Error),
    /// 解析失败。
    #[error("failed to parse mcp.json: {0}")]
    Parse(#[from] serde_json::Error),
}

/// 一个 server 的启动方式。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ServerConfig {
    /// 可执行程序。
    pub command: String,
    /// 启动参数。
    #[serde(default)]
    pub args: Vec<String>,
    /// 请求超时秒数，缺省 30。
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RawConfig {
    #[serde(default)]
    servers: BTreeMap<String, ServerConfig>,
}

/// 读取配置目录下的 mcp.json；文件缺失时返回空集合。
pub fn load(dir: &Path) -> Result<BTreeMap<String, ServerConfig>, ConfigError> {
    let path = dir.join("mcp.json");
    if !path.is_file() {
        return Ok(BTreeMap::new());
    }
    let text = std::fs::read_to_string(&path)?;
    let raw: RawConfig = serde_json::from_str(&text)?;
    Ok(raw.servers)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("toycode-mcp-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_config_is_empty() {
        let dir = temp_dir("missing");
        assert!(load(&dir).unwrap().is_empty());
    }

    #[test]
    fn loads_servers() {
        let dir = temp_dir("servers");
        fs::write(
            dir.join("mcp.json"),
            r#"{"servers":{"demo":{"command":"node","args":["server.js"]}}}"#,
        )
        .unwrap();
        let servers = load(&dir).unwrap();
        assert_eq!(servers["demo"].command, "node");
        assert_eq!(servers["demo"].args, vec!["server.js"]);
    }
}
