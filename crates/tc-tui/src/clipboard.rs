//! 剪贴板写入：优先平台命令，失败或未配置时回退 OSC 52。

use std::env;
use std::io::{self, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

/// OSC 52 base64 编码后的长度上限。
const MAX_OSC52_ENCODED_LENGTH: usize = 100_000;
/// 平台剪贴板命令的超时。
const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);

/// 把文本写入剪贴板。成功返回 `Ok(())`，所有方式均失败时返回错误。
pub fn copy_to_clipboard(text: &str) -> io::Result<()> {
    for (program, args) in platform_commands() {
        if run_clipboard_command(&program, &args, text) {
            return Ok(());
        }
    }
    write_osc52(text)
}

/// 生成 OSC 52 写剪贴板序列；编码超限时返回 `None`。
fn osc52_sequence(text: &str) -> Option<String> {
    let encoded = BASE64.encode(text.as_bytes());
    if encoded.len() > MAX_OSC52_ENCODED_LENGTH {
        return None;
    }
    Some(format!("\x1b]52;c;{encoded}\x07"))
}

/// 直接向终端写 OSC 52 序列。
fn write_osc52(text: &str) -> io::Result<()> {
    let sequence = osc52_sequence(text).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "text exceeds the OSC 52 size limit",
        )
    })?;
    io::stdout().write_all(sequence.as_bytes())
}

/// 按平台与环境变量给出候选命令，按优先级排列。
fn platform_commands() -> Vec<(String, Vec<String>)> {
    let mut commands = Vec::new();
    if cfg!(target_os = "macos") {
        commands.push(("pbcopy".to_owned(), Vec::new()));
    } else if cfg!(target_os = "windows") {
        commands.push(("clip".to_owned(), Vec::new()));
    } else {
        if env::var_os("TERMUX_VERSION").is_some() {
            commands.push(("termux-clipboard-set".to_owned(), Vec::new()));
        }
        if env::var_os("WAYLAND_DISPLAY").is_some() {
            commands.push((
                "wl-copy".to_owned(),
                vec!["-t".to_owned(), "text/plain".to_owned()],
            ));
        }
        if env::var_os("DISPLAY").is_some() {
            commands.push((
                "xclip".to_owned(),
                vec!["-selection".to_owned(), "clipboard".to_owned()],
            ));
            commands.push((
                "xsel".to_owned(),
                vec!["--clipboard".to_owned(), "--input".to_owned()],
            ));
        }
    }
    commands
}

/// 运行单个剪贴板命令：文本写入 stdin，stdout/stderr 丢弃，避免守护进程占住管道。
fn run_clipboard_command(program: &str, args: &[String], text: &str) -> bool {
    let mut child = match Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    if let Some(mut stdin) = child.stdin.take()
        && stdin.write_all(text.as_bytes()).is_err()
    {
        let _ = child.kill();
        return false;
    }
    match child.wait_timeout(COMMAND_TIMEOUT) {
        Ok(Some(status)) => status.success(),
        _ => {
            let _ = child.kill();
            false
        }
    }
}

/// `Child` 超时等待的扩展，用轮询 `try_wait` 实现，避免额外依赖。
trait WaitTimeout {
    fn wait_timeout(&mut self, timeout: Duration) -> io::Result<Option<std::process::ExitStatus>>;
}

impl WaitTimeout for std::process::Child {
    fn wait_timeout(&mut self, timeout: Duration) -> io::Result<Option<std::process::ExitStatus>> {
        use std::thread::sleep;
        use std::time::Instant;

        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(Some(status));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc52_sequence_encodes_text() {
        let sequence = osc52_sequence("hello").expect("sequence");
        assert!(sequence.starts_with("\x1b]52;c;"));
        assert!(sequence.ends_with('\x07'));
        assert!(sequence.contains(&BASE64.encode("hello")));
    }

    #[test]
    fn osc52_sequence_rejects_oversized_text() {
        let text = "x".repeat(MAX_OSC52_ENCODED_LENGTH);
        assert!(osc52_sequence(&text).is_none());
    }

    #[test]
    fn osc52_sequence_accepts_multibyte_text() {
        let multibyte = "\u{4f60}\u{597d}\u{4e16}\u{754c}";
        let sequence = osc52_sequence(multibyte).expect("sequence");
        assert!(sequence.contains(&BASE64.encode(multibyte)));
    }

    #[test]
    fn run_clipboard_command_uses_stdin() {
        let ok = run_clipboard_command(
            "sh",
            &["-c".to_owned(), "cat >/dev/null".to_owned()],
            "text",
        );
        assert!(ok, "cat should succeed");
    }

    #[test]
    fn run_clipboard_command_reports_failure() {
        let ok = run_clipboard_command("sh", &["-c".to_owned(), "exit 1".to_owned()], "text");
        assert!(!ok, "nonzero exit should fail");
    }

    #[test]
    fn run_clipboard_command_handles_missing_program() {
        let ok = run_clipboard_command("no-such-clipboard-program-xyz", &[], "text");
        assert!(!ok, "spawn failure should be false");
    }
}
