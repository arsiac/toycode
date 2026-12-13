//! 共享的文件原子写与写入前竞态校验。

use std::fs;
use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// 生成与目标同目录的临时文件路径。
fn tmp_path(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(".{name}.tmp-{}", std::process::id()))
}

/// 清理上次崩溃遗留的临时文件；单进程写同一目录，不会误删并发写入。
fn clean_stale_tmp(path: &Path) {
    let Some(parent) = path.parent() else {
        return;
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(suffix) = name
            .strip_prefix('.')
            .and_then(|text| text.split_once(".tmp-").map(|(_, suffix)| suffix))
        else {
            continue;
        };
        if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// 原子写：写临时文件并 fsync，rename 替换目标，失败路径清理临时文件。
pub fn atomic_write(path: &Path, content: &str) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
        clean_stale_tmp(path);
    }
    let tmp = tmp_path(path);
    let permissions = fs::metadata(path)
        .ok()
        .map(|metadata| metadata.permissions());
    let result = (|| -> io::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        if let Some(permissions) = permissions {
            fs::set_permissions(&tmp, permissions)?;
        }
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// 读取文本并记录长度与修改时间，供写入前校验。
pub fn read_with_snapshot(path: &Path) -> io::Result<(String, u64, SystemTime)> {
    let text = fs::read_to_string(path)?;
    let metadata = fs::metadata(path)?;
    Ok((text, metadata.len(), metadata.modified()?))
}

/// 写入前校验文件未被外部改动，防止读改写之间的竞态。
pub fn check_unchanged(
    path: &Path,
    expected_len: u64,
    expected_mtime: SystemTime,
) -> Result<(), String> {
    let metadata =
        fs::metadata(path).map_err(|error| format!("file changed since read: {error}"))?;
    if metadata.len() != expected_len || metadata.modified().ok() != Some(expected_mtime) {
        return Err("file changed since read; re-read and retry".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("toycode-fsutil-{}-{name}", std::process::id()))
    }

    #[test]
    fn atomic_write_creates_file_without_tmp() {
        let root = temp_dir("write");
        let _ = fs::remove_dir_all(&root);
        let path = root.join("nested/a.txt");
        atomic_write(&path, "hello").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "hello");
        let leftovers: Vec<_> = fs::read_dir(root.join("nested"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn atomic_write_replaces_and_cleans_stale_tmp() {
        let root = temp_dir("replace");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("a.txt");
        fs::write(&path, "old").unwrap();
        let stale = root.join(".a.txt.tmp-99999");
        fs::write(&stale, "x").unwrap();

        atomic_write(&path, "new").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert!(!stale.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn atomic_write_cleans_tmp_on_failure() {
        let root = temp_dir("fail");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("target.txt");
        fs::create_dir_all(&path).unwrap(); // 目标是目录，rename 必失败

        assert!(atomic_write(&path, "x").is_err());
        assert!(!tmp_path(&path).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn atomic_write_rejects_unwritable_parent() {
        #[cfg(unix)]
        let path = PathBuf::from("/proc/toycode-no-such-dir/file.txt");
        // Windows 目录名含保留字符 <，create_dir_all 必失败。
        #[cfg(windows)]
        let path = std::env::temp_dir().join(r"toycode-no<such-dir\file.txt");
        assert!(atomic_write(&path, "x").is_err());
    }

    #[test]
    fn atomic_write_preserves_permissions() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let root = temp_dir("mode");
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let path = root.join("a.txt");
            fs::write(&path, "old").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();

            atomic_write(&path, "new").unwrap();
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn check_unchanged_detects_external_modification() {
        let root = temp_dir("race");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("a.txt");
        fs::write(&path, "original").unwrap();

        // 读取快照后，模拟外部进程在写前篡改文件。
        let (_, len, mtime) = read_with_snapshot(&path).unwrap();
        fs::write(&path, "tampered").unwrap();
        let later = SystemTime::now() + Duration::from_secs(1);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(later)
            .unwrap();

        assert!(check_unchanged(&path, len, mtime).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "tampered");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn check_unchanged_accepts_untouched_file() {
        let root = temp_dir("stable");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("a.txt");
        fs::write(&path, "same").unwrap();

        let (_, len, mtime) = read_with_snapshot(&path).unwrap();
        assert!(check_unchanged(&path, len, mtime).is_ok());
        let _ = fs::remove_dir_all(&root);
    }
}
