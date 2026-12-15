//! 终端事件循环：只消费事件流，不直接调用 Agent。

use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
use futures::StreamExt;
use ratatui::{Terminal, TerminalOptions, Viewport};
use ratatui::backend::CrosstermBackend;
use ratatui_textarea::CursorMove;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;
use tracing::debug;

use crate::EditorUi;
use crate::TuneFieldKind;
use crate::UiInput;
use crate::clipboard;
use crate::editor;
use crate::render;
use crate::selection::{Gesture, SelectionGesture};
use crate::view::ViewState;
use crate::{TuiEnv, UiMailbox};

mod dialogs;
mod ext_editor;
mod input;

#[cfg(test)]
mod tests;

use ext_editor::open_external_editor;
use input::{handle_ctrl_c, handle_key, handle_mouse, handle_paste};

#[cfg(test)]
use input::*;

/// 启动 TUI 事件循环，Ctrl+D 退出。
///
/// 端点按具名字段传递，调用方无需按位置对齐；解构后循环体逻辑不变。
pub async fn run_tui(mut mailbox: UiMailbox, env: TuiEnv) -> io::Result<()> {
    crossterm::terminal::enable_raw_mode()?;
    execute!(
        io::stdout(),
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    let backend = CrosstermBackend::new(io::stdout());
    // 用全屏 viewport 避免 ratatui 首帧发 DSR 查光标位置，与 EventStream 争抢 stdin。
    let mut terminal = Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: Viewport::Fullscreen,
        },
    )?;
    let mut view = ViewState::new(env.cwd.as_str(), env.show_thinking);
    let mut keys: Option<EventStream> = Some(EventStream::new());
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut scroll_tick = tokio::time::interval(Duration::from_millis(50));
    scroll_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut gesture = SelectionGesture::new();
    // 拖拽期间边缘自动滚动的方向与指针位置。
    let mut auto_scroll: Option<(i8, u16, u16)> = None;
    let mut result = Ok(());
    // 启动积压消息按固定顺序吸收，保证会话重置先于首条用户消息渲染。
    while let Ok(ui) = mailbox.session_ui.try_recv() {
        view.apply_session_ui(ui);
    }
    while let Ok(text) = mailbox.user_messages.try_recv() {
        view.push_user(text);
    }

    loop {
        tokio::select! {
            event = mailbox.events.recv() => match event {
                Some(event) => {
                    view.apply_event(event);
                    view.dirty = true;
                }
                None => break,
            },
            Some(active) = mailbox.status.recv() => {
                view.active_tools = active;
                view.dirty = true;
            },
            Some(notice) = mailbox.notices.recv() => {
                view.push_error(notice);
                view.dirty = true;
            },
            Some(text) = mailbox.user_messages.recv() => {
                view.push_user(text);
                view.dirty = true;
            },
            Some(ui) = mailbox.session_ui.recv() => {
                view.apply_session_ui(ui);
                view.dirty = true;
            },
            Some(ui) = mailbox.resume_ui.recv() => {
                view.apply_resume_ui(ui);
                view.dirty = true;
            },
            Some(ui) = mailbox.tune_ui.recv() => {
                view.apply_tune_ui(ui);
                view.dirty = true;
            },
            Some(EditorUi::Open) = mailbox.editor_ui.recv() => {
                if let Err(error) =
                    open_external_editor(&mut terminal, &mut view, &mut keys, &env.cache_dir)
                {
                    result = Err(error);
                    break;
                }
                view.dirty = true;
            }
            Some(info) = mailbox.footer_info.recv() => {
                view.footer = info;
                view.dirty = true;
            },
            Some(text) = mailbox.model_info.recv() => {
                view.push_info(text);
                view.dirty = true;
            },
            Some(message) = mailbox.model_ui.recv() => {
                view.apply_model_ui(message);
                view.dirty = true;
            },
            Some(running) = mailbox.run_state.recv() => {
                view.set_running(running);
                view.dirty = true;
            },
            Some(text) = mailbox.hints.recv() => {
                view.set_notice(text);
                view.dirty = true;
            },
            Some(list) = mailbox.queued.recv() => {
                view.set_queued(list);
                view.dirty = true;
            },
            Some(event) = next_key(&mut keys) => match event {
                Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                    match handle_key(key, &mut view, &mailbox.input) {
                        Ok(true) => break,
                        Ok(false) => view.dirty = true,
                        Err(error) => {
                            result = Err(error);
                            break;
                        }
                    }
                }
                Ok(Event::Mouse(mouse)) => {
                    if handle_mouse(mouse, &mut view, &mut gesture, &mut auto_scroll) {
                        view.dirty = true;
                    }
                }
                Ok(Event::Paste(text)) => {
                    handle_paste(&text, &mut view);
                    view.dirty = true;
                }
                Ok(Event::Resize(..)) => view.dirty = true,
                _ => {}
            },
            signal = tokio::signal::ctrl_c() => {
                if signal.is_ok() && handle_ctrl_c(&mut view, &mailbox.input) {
                    break;
                }
                view.dirty = true;
            },
            _ = scroll_tick.tick() => {
                if let Some((direction, column, row)) = auto_scroll
                    && view.scroll_selection(direction as isize)
                {
                    view.update_selection_focus_clamped(column, row);
                    view.dirty = true;
                }
            }
            _ = tick.tick() => {
                if view.needs_periodic_redraw() {
                    view.dirty = true;
                }
            }
        }
        if view.dirty {
            if let Err(error) = terminal.draw(|frame| render::draw(frame, &mut view)) {
                result = Err(error);
                break;
            }
            view.dirty = false;
        }
    }

    let restored = crossterm::terminal::disable_raw_mode().and_then(|()| {
        execute!(
            io::stdout(),
            LeaveAlternateScreen,
            DisableMouseCapture,
            DisableBracketedPaste
        )
    });
    result.and(restored)
}

/// 从可选事件流读取下一个按键；流被移除时永久 pending。
async fn next_key(keys: &mut Option<EventStream>) -> Option<io::Result<Event>> {
    match keys.as_mut() {
        Some(stream) => stream.next().await,
        None => std::future::pending().await,
    }
}

/// 编辑器结束后恢复终端与事件流的 guard，覆盖所有返回路径。
struct TerminalRestoreGuard<'a> {
    keys: &'a mut Option<EventStream>,
    err: &'a mut Option<io::Error>,
}

impl Drop for TerminalRestoreGuard<'_> {
    fn drop(&mut self) {
        let result = crossterm::terminal::enable_raw_mode().and_then(|()| {
            execute!(
                io::stdout(),
                EnterAlternateScreen,
                EnableMouseCapture,
                EnableBracketedPaste
            )
        });
        if let Err(error) = result {
            *self.err = Some(error);
        }
        // 无论恢复是否成功都重建事件流，否则后续按键无响应。
        *self.keys = Some(EventStream::new());
    }
}

