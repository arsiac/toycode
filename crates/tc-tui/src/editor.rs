//! 默认编辑器调用：解析环境变量、临时文件中转、回填文本。

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use tracing::debug;

/// 编辑器中转文件所在的子目录名（位于 cache_dir 下）。
const EDITOR_DIR: &str = "editor";
/// 中转文件名前缀。
const PROMPT_PREFIX: &str = "prompt";
/// 中转文件的唯一序号，避免同进程并发调用撞名。
static PROMPT_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 平台兜底编辑器。
fn platform_fallback() -> (String, Vec<String>) {
    let program = if cfg!(windows) { "notepad.exe" } else { "vi" };
    (program.to_owned(), Vec::new())
}

/// 类 shell 分词：按空白切分，支持成对单/双引号，不处理转义。
fn split_command(input: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    for ch in input.chars() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    started = true;
                }
                c if c.is_whitespace() => {
                    if started {
                        parts.push(std::mem::take(&mut current));
                        started = false;
                    }
                }
                c => {
                    current.push(c);
                    started = true;
                }
            },
        }
    }
    if started {
        parts.push(current);
    }
    parts
}

/// 解析编辑器命令，优先级 VISUAL > EDITOR > 平台兜底。
///
/// `get_var` 注入环境变量读取，便于测试。非 UTF-8 或分词后程序名为空的配置
/// 视为无效并继续回退；平台兜底保证总有结果。
pub(crate) fn resolve_editor(
    get_var: impl Fn(&str) -> Option<OsString>,
) -> Option<(String, Vec<String>)> {
    for key in ["VISUAL", "EDITOR"] {
        let Some(value) = get_var(key) else {
            continue;
        };
        // 非 UTF-8 用替换字符降级，含 U+FFFD 视为无效配置。
        let raw = value
            .into_string()
            .unwrap_or_else(|lossy| lossy.to_string_lossy().into_owned());
        if raw.is_empty() || raw.contains('\u{FFFD}') {
            continue;
        }
        let mut parts = split_command(&raw).into_iter();
        let Some(program) = parts.next() else {
            continue;
        };
        if program.is_empty() {
            continue;
        }
        return Some((program, parts.collect()));
    }
    Some(platform_fallback())
}

/// 在 `base`（应用 cache_dir）的 editor 子目录下创建唯一中转文件。
///
/// unix 下 editor 目录为 `0o700`、文件为 `0o600`，避免提示词被其他用户读取。
fn create_temp_file(base: &Path) -> io::Result<PathBuf> {
    let dir = base.join(EDITOR_DIR);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&dir)?;
    }
    #[cfg(not(unix))]
    fs::create_dir_all(&dir)?;

    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    loop {
        let counter = PROMPT_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{PROMPT_PREFIX}-{pid}-{nanos}-{counter}.txt"));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            // create_new 抢占保证唯一，随后由调用方写入初值。
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

/// 中转文件清理 guard：离开作用域即删除，覆盖所有提前返回路径。
struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// 用给定编辑器编辑 `initial`，成功返回文本内容。
///
/// 未配置 / spawn 失败 / 非零退出返回 `Ok(None)`；临时文件 I/O 失败返回 `Err`。
pub(crate) fn edit_with(
    program: &str,
    args: &[String],
    initial: &str,
    base: &Path,
) -> io::Result<Option<String>> {
    if program.is_empty() {
        return Ok(None);
    }
    let path = create_temp_file(base)?;
    let _cleanup = TempFileGuard(path.clone());
    fs::write(&path, initial)?;
    // spawn 失败按“未能编辑”处理，不作为致命错误上报。
    let status = match Command::new(program).args(args).arg(&path).status() {
        Ok(status) => status,
        Err(error) => {
            debug!(%program, %error, "editor spawn failed");
            return Ok(None);
        }
    };
    debug!(%program, success = status.success(), code = ?status.code(), "editor exited");
    if !status.success() {
        return Ok(None);
    }
    fs::read_to_string(&path).map(Some)
}

/// 解析默认编辑器并编辑 `initial`，返回编辑后的文本。
///
/// 临时目录创建在 `base`（应用 cache_dir）下。
pub(crate) fn edit(initial: &str, base: &Path) -> io::Result<Option<String>> {
    let Some((program, args)) = resolve_editor(|key| env::var_os(key)) else {
        debug!("no editor configured");
        return Ok(None);
    };
    debug!(%program, args = args.len(), "resolved external editor");
    edit_with(&program, &args, initial, base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_command_splits_whitespace_and_quotes() {
        assert_eq!(split_command("  code   --wait  "), ["code", "--wait"]);
        assert_eq!(split_command("vim -u NONE"), ["vim", "-u", "NONE"]);
        assert_eq!(split_command("'' \"a b\" c"), ["", "a b", "c"]);
        assert!(split_command("   ").is_empty());
        assert_eq!(split_command("\"unclosed a"), ["unclosed a"]);
    }

    #[test]
    fn resolve_editor_prefers_visual_then_editor_then_fallback() {
        let visual = |_key: &str| Some(OsString::from("vim -u NONE"));
        let editor = |_key: &str| Some(OsString::from("nano"));
        let empty = |_key: &str| -> Option<OsString> { None };
        let (program, args) = resolve_editor(visual).unwrap();
        assert_eq!(program, "vim");
        assert_eq!(args, ["-u", "NONE"]);
        let (program, _) = resolve_editor(editor).unwrap();
        assert_eq!(program, "nano");
        let (program, _) = resolve_editor(empty).unwrap();
        assert_eq!(program, platform_fallback().0);
    }

    #[test]
    fn resolve_editor_skips_empty_and_non_utf8_values() {
        let empty_visual = |key: &str| match key {
            "VISUAL" => Some(OsString::from("   ")),
            _ => Some(OsString::from("nano")),
        };
        let (program, _) = resolve_editor(empty_visual).unwrap();
        assert_eq!(program, "nano");

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let bad = |key: &str| match key {
                "VISUAL" => Some(OsString::from_vec(vec![0xff, b'v', b'i'])),
                _ => Some(OsString::from("emacs -nw")),
            };
            let (program, args) = resolve_editor(bad).unwrap();
            assert_eq!(program, "emacs");
            assert_eq!(args, ["-nw"]);
        }
    }

    // 生产环境的 base 由调用方注入 cache_dir；测试用一个独立的可写目录。
    fn test_base() -> PathBuf {
        std::env::temp_dir().join(format!("toycode-editor-test-{}", std::process::id()))
    }

    #[test]
    fn temp_file_lives_under_editor_dir() {
        let base = test_base();
        let file = create_temp_file(&base).unwrap();
        let _guard = TempFileGuard(file.clone());
        assert_eq!(file.parent(), Some(base.join(EDITOR_DIR).as_path()));
        let name = file.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("prompt-") && name.ends_with(".txt"));
    }

    #[test]
    fn temp_file_guard_removes_file() {
        let file = create_temp_file(&test_base()).unwrap();
        assert!(file.exists());
        {
            let _guard = TempFileGuard(file.clone());
        }
        assert!(!file.exists());
    }

    #[cfg(unix)]
    #[test]
    fn temp_file_has_restricted_permissions() {
        use std::os::unix::fs::MetadataExt;
        let base = test_base();
        let file = create_temp_file(&base).unwrap();
        let file_mode = fs::metadata(&file).unwrap().mode() & 0o777;
        let dir_mode = fs::metadata(base.join(EDITOR_DIR)).unwrap().mode() & 0o777;
        let _guard = TempFileGuard(file);
        assert_eq!(file_mode, 0o600);
        assert_eq!(dir_mode, 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn edit_with_reads_back_written_text() {
        let script = "printf 'hello\\nworld' > \"$1\"";
        let result = edit_with(
            "sh",
            &["-c".to_owned(), script.to_owned(), "sh".to_owned()],
            "",
            &test_base(),
        )
        .unwrap();
        assert_eq!(result.as_deref(), Some("hello\nworld"));
    }

    #[cfg(unix)]
    #[test]
    fn edit_with_writes_initial_to_temp_file() {
        let script = "grep -q '^seed$' \"$1\"";
        let result = edit_with(
            "sh",
            &["-c".to_owned(), script.to_owned(), "sh".to_owned()],
            "seed",
            &test_base(),
        )
        .unwrap();
        assert_eq!(result.as_deref(), Some("seed"));
    }

    #[test]
    fn edit_with_reports_failure_as_none() {
        let base = test_base();
        let result = edit_with("sh", &["-c".to_owned(), "exit 1".to_owned()], "", &base).unwrap();
        assert!(result.is_none());
        let result = edit_with("no-such-editor-program-xyz", &[], "", &base).unwrap();
        assert!(result.is_none());
    }
}
