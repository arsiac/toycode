// 外部编辑器调用与终端恢复。

use super::*;

/// 仅终端生命周期错误经 Err 上报，编辑器侧错误内部消化为提示。
pub(super) fn open_external_editor(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    view: &mut ViewState,
    keys: &mut Option<EventStream>,
    cache_dir: &Path,
) -> io::Result<()> {
    // 停掉 crossterm 后台读线程，避免与编辑器争抢 stdin。
    drop(keys.take());

    crossterm::terminal::disable_raw_mode()?;
    execute!(
        io::stdout(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste
    )?;

    let mut restore_err: Option<io::Error> = None;
    let guard = TerminalRestoreGuard {
        keys,
        err: &mut restore_err,
    };
    let outcome = editor::edit("", cache_dir);
    // 显式 drop：立即恢复终端，再检查恢复错误并回填。
    drop(guard);
    if let Some(error) = restore_err {
        return Err(error);
    }

    // 重建 Terminal 丢弃旧 buffer，下一帧全量重绘。避免用 terminal.clear()——
    // 后者会发 DSR 查光标位置，与刚 drop、尚未退出的 EventStream 读线程争抢 stdin。
    let backend = CrosstermBackend::new(io::stdout());
    *terminal = Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: Viewport::Fullscreen,
        },
    )?;

    // 只记录结果形态，不记录文本内容，避免日志泄露提示词。
    match &outcome {
        Ok(Some(text)) => debug!(chars = text.chars().count(), "editor returned text"),
        Ok(None) => debug!("editor returned no text"),
        Err(error) => debug!(%error, "editor I/O error"),
    }
    match outcome {
        Ok(Some(text)) => {
            // 编辑器保存时普遍追加结尾换行，回填前去掉，避免输入框末尾多一空行。
            let trimmed = text.trim_end_matches(['\n', '\r']);
            if trimmed.is_empty() {
                view.set_notice("No changes from editor");
            } else {
                view.set_input(trimmed);
                view.update_completion();
                view.set_notice("Loaded from editor");
            }
        }
        Ok(None) => {
            view.set_notice("Editor not configured or exited with an error (set VISUAL or EDITOR)")
        }
        Err(_) => view.set_notice("Editor exited with an error (temporary file I/O failed)"),
    }
    Ok(())
}

