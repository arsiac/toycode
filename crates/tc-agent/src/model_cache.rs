//! Provider 模型目录的持久化缓存：加载、原子落盘与新鲜度判定。

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tc_ai::DiscoveredModel;
use tc_config::{self, Profile};
use tracing::warn;

/// 目录缓存格式版本；不匹配时按空缓存处理。
const CACHE_VERSION: u32 = 1;

/// 模型目录缓存中条目的存活时长。
pub(crate) const MODEL_CATALOG_TTL_SECS: u64 = 4 * 3600;

/// 单个 provider 的目录缓存条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProviderCacheEntry {
    /// 最近一次成功刷新的 Unix 秒数。
    pub(crate) refreshed_at: u64,
    /// 最近一次成功刷新的模型目录。
    pub(crate) models: Vec<DiscoveredModel>,
}

/// 按 provider 组织的模型目录缓存。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ModelCatalogCache {
    /// 缓存格式版本。
    version: u32,
    /// 各 provider 的缓存条目，按 id 排序保证输出稳定。
    providers: std::collections::BTreeMap<String, ProviderCacheEntry>,
}

impl ModelCatalogCache {
    /// 返回空缓存（版本为当前格式）。
    fn empty() -> Self {
        Self {
            version: CACHE_VERSION,
            providers: std::collections::BTreeMap::new(),
        }
    }

    /// 返回指定 provider 的缓存条目。
    pub(crate) fn get(&self, id: &str) -> Option<&ProviderCacheEntry> {
        self.providers.get(id)
    }

    /// 插入或覆盖指定 provider 的缓存条目。
    pub(crate) fn insert(&mut self, id: impl Into<String>, entry: ProviderCacheEntry) {
        self.providers.insert(id.into(), entry);
    }

    /// 判断缓存中是否存在非空条目（用于 deadline 兜底时决定是否确保落盘）。
    pub(crate) fn has_any(&self) -> bool {
        self.providers
            .values()
            .any(|entry| !entry.models.is_empty())
    }
}

/// 加载目录缓存；文件缺失、不可读、损坏或版本不符时返回空缓存。
pub(crate) fn load(profile: Profile, env: &tc_config::Env) -> ModelCatalogCache {
    let path = cache_file_path(profile, env);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ModelCatalogCache::empty();
        }
        Err(error) => {
            warn!(path = %path.display(), error = %error, "failed to read model catalog cache");
            return ModelCatalogCache::empty();
        }
    };
    let cache: ModelCatalogCache = match serde_json::from_str(&text) {
        Ok(cache) => cache,
        Err(error) => {
            warn!(path = %path.display(), error = %error, "failed to parse model catalog cache");
            return ModelCatalogCache::empty();
        }
    };
    if cache.version != CACHE_VERSION {
        warn!(
            path = %path.display(),
            version = cache.version,
            "model catalog cache version mismatch, treating as empty"
        );
        return ModelCatalogCache::empty();
    }
    cache
}

/// 保存目录缓存，失败仅记录日志。
pub(crate) fn save(profile: Profile, env: &tc_config::Env, cache: &ModelCatalogCache) {
    let dir = tc_config::cache_dir(profile, env);
    if let Err(error) = fs::create_dir_all(&dir) {
        warn!(path = %dir.display(), error = %error, "failed to create cache directory");
        return;
    }
    let text = match serde_json::to_string(cache) {
        Ok(text) => text,
        Err(error) => {
            warn!(error = %error, "failed to serialize model catalog cache");
            return;
        }
    };
    let tmp = dir.join(format!("model_catalog.{}.tmp", std::process::id()));
    if let Err(error) = fs::write(&tmp, text) {
        warn!(path = %tmp.display(), error = %error, "failed to write model catalog cache");
        return;
    }
    let target = dir.join("model_catalog.json");
    if let Err(error) = fs::rename(&tmp, &target) {
        warn!(path = %target.display(), error = %error, "failed to commit model catalog cache");
    }
}

/// 判断缓存条目是否仍在存活期内；未来时间戳（时钟回拨）按新鲜处理。
pub(crate) fn is_fresh(entry: &ProviderCacheEntry, now_secs: u64) -> bool {
    now_secs.saturating_sub(entry.refreshed_at) < MODEL_CATALOG_TTL_SECS
}

/// 返回缓存文件路径。
fn cache_file_path(profile: Profile, env: &tc_config::Env) -> PathBuf {
    tc_config::cache_dir(profile, env).join("model_catalog.json")
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use tc_ai::DiscoveredModel;

    use super::*;

    fn test_env(root: &std::path::Path) -> tc_config::Env {
        tc_config::Env {
            cwd: Some(root.to_owned()),
            ..tc_config::Env::default()
        }
    }

    fn sample() -> ModelCatalogCache {
        let mut cache = ModelCatalogCache::empty();
        cache.insert(
            "p".to_owned(),
            ProviderCacheEntry {
                refreshed_at: 1_765_000_000,
                models: vec![DiscoveredModel {
                    id: "m".to_owned(),
                    context_window: 128_000,
                    reasoning: true,
                    reasoning_effort: None,
                    context_window_provided: false,
                    reasoning_provided: false,
                }],
            },
        );
        cache
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "toycode-model-cache-{tag}-{}-{}",
            std::process::id(),
            MODEL_CATALOG_TTL_SECS
        ));
        let _ = fs::remove_dir_all(&path);
        path
    }

    #[test]
    fn save_load_roundtrip() {
        let root = temp_dir("roundtrip");
        let env = test_env(&root);
        save(Profile::Dev, &env, &sample());
        let loaded = load(Profile::Dev, &env);
        assert_eq!(loaded, sample());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn load_missing_file_returns_empty_cache() {
        let root = temp_dir("missing");
        let env = test_env(&root);
        let cache = load(Profile::Dev, &env);
        assert!(cache.get("p").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn load_corrupt_file_returns_empty_cache() {
        let root = temp_dir("corrupt");
        fs::create_dir_all(root.join(".dev/cache")).unwrap();
        fs::write(root.join(".dev/cache/model_catalog.json"), "not json").unwrap();
        let cache = load(Profile::Dev, &test_env(&root));
        assert!(cache.get("p").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn load_version_mismatch_returns_empty_cache() {
        let root = temp_dir("version");
        fs::create_dir_all(root.join(".dev/cache")).unwrap();
        let mut cache = sample();
        cache.version = 99;
        fs::write(
            root.join(".dev/cache/model_catalog.json"),
            serde_json::to_string(&cache).unwrap(),
        )
        .unwrap();
        let loaded = load(Profile::Dev, &test_env(&root));
        assert!(loaded.get("p").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_creates_missing_directory_on_first_run() {
        let root = temp_dir("first-run");
        let env = test_env(&root);
        save(Profile::Dev, &env, &sample());
        let loaded = load(Profile::Dev, &env);
        assert_eq!(loaded, sample());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_overwrites_previous_file() {
        let root = temp_dir("atomic");
        fs::create_dir_all(root.join(".dev/cache")).unwrap();
        let path = root.join(".dev/cache/model_catalog.json");
        fs::write(&path, "previous").unwrap();
        save(Profile::Dev, &test_env(&root), &sample());
        let loaded = load(Profile::Dev, &test_env(&root));
        assert_eq!(loaded, sample());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn save_rename_failure_keeps_previous_file_intact() {
        use std::fs::set_permissions;
        use std::os::unix::fs::PermissionsExt;

        let root = temp_dir("atomic-rename");
        fs::create_dir_all(root.join(".dev/cache")).unwrap();
        let path = root.join(".dev/cache/model_catalog.json");
        fs::write(&path, "previous").unwrap();
        // 目录只读：create_dir_all 成功但 rename 失败，验证旧文件不损坏。
        set_permissions(root.join(".dev/cache"), fs::Permissions::from_mode(0o555)).unwrap();
        let env = tc_config::Env {
            cwd: Some(root.clone()),
            ..tc_config::Env::default()
        };
        save(Profile::Dev, &env, &sample());
        assert_eq!(fs::read_to_string(&path).unwrap(), "previous");
        set_permissions(root.join(".dev/cache"), fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn freshness_boundary() {
        let entry = ProviderCacheEntry {
            refreshed_at: 1_000,
            models: Vec::new(),
        };
        assert!(is_fresh(&entry, 1_000 + MODEL_CATALOG_TTL_SECS - 1));
        assert!(!is_fresh(&entry, 1_000 + MODEL_CATALOG_TTL_SECS));
        // 时钟回拨：未来时间戳按新鲜处理，避免反复请求。
        assert!(is_fresh(&entry, 500));
    }
}
