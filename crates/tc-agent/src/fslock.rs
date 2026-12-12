//! 进程内按路径互斥，防止跨批次对同一文件的写竞争。

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use tc_core::normalize_write_target;
use tokio::sync::Mutex as AsyncMutex;

static LOCKS: OnceLock<Mutex<HashMap<std::path::PathBuf, Arc<AsyncMutex<()>>>>> = OnceLock::new();

fn locks() -> &'static Mutex<HashMap<std::path::PathBuf, Arc<AsyncMutex<()>>>> {
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 对同一绝对路径的写操作互斥；不同路径不阻塞。
pub async fn with_path_lock<T, Fut>(path: &Path, action: Fut) -> T
where
    Fut: Future<Output = T>,
{
    let key = normalize_write_target(path);
    let lock = {
        let mut map = locks().lock().unwrap_or_else(|error| error.into_inner());
        Arc::clone(map.entry(key).or_default())
    };
    let _guard = lock.lock().await;
    action.await
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn same_path_is_serialized() {
        static ACTIVE: AtomicUsize = AtomicUsize::new(0);
        static MAX: AtomicUsize = AtomicUsize::new(0);

        let path = Path::new("/tmp/toycode-fslock-same.txt");
        let task = || async {
            let now = ACTIVE.fetch_add(1, Ordering::SeqCst) + 1;
            MAX.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(30)).await;
            ACTIVE.fetch_sub(1, Ordering::SeqCst);
        };
        tokio::join!(with_path_lock(path, task()), with_path_lock(path, task()));
        assert_eq!(MAX.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn different_paths_run_concurrently() {
        static ACTIVE: AtomicUsize = AtomicUsize::new(0);
        static MAX: AtomicUsize = AtomicUsize::new(0);

        let task = || async {
            let now = ACTIVE.fetch_add(1, Ordering::SeqCst) + 1;
            MAX.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(30)).await;
            ACTIVE.fetch_sub(1, Ordering::SeqCst);
        };
        tokio::join!(
            with_path_lock(Path::new("/tmp/toycode-fslock-a.txt"), task()),
            with_path_lock(Path::new("/tmp/toycode-fslock-b.txt"), task()),
        );
        assert_eq!(MAX.load(Ordering::SeqCst), 2);
    }
}
