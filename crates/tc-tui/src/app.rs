//! 终端事件循环：只消费事件流，不直接调用 Agent。

use std::io;
use std::path::{Path, PathBuf};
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
use tc_core::AgentEvent;
use tokio::sync::mpsc;
use tracing::debug;

use crate::EditorUi;
use crate::FooterInfo;
use crate::ModelUi;
use crate::ResumeUi;
use crate::SessionUi;
use crate::TuneFieldKind;
use crate::TuneUi;
use crate::UiInput;
use crate::clipboard;
use crate::editor;
use crate::render;
use crate::selection::{Gesture, SelectionGesture};
use crate::view::ViewState;

/// 启动 TUI 事件循环，Ctrl+D 退出。
#[allow(clippy::too_many_arguments)]
pub async fn run_tui(
    mut events: mpsc::UnboundedReceiver<AgentEvent>,
    input: mpsc::UnboundedSender<UiInput>,
    mut status: mpsc::UnboundedReceiver<Option<Vec<String>>>,
    mut notices: mpsc::UnboundedReceiver<String>,
    mut user_messages: mpsc::UnboundedReceiver<String>,
    mut footer_info: mpsc::UnboundedReceiver<FooterInfo>,
    mut model_info: mpsc::UnboundedReceiver<String>,
    mut model_ui: mpsc::UnboundedReceiver<ModelUi>,
    mut session_ui: mpsc::UnboundedReceiver<SessionUi>,
    mut resume_ui: mpsc::UnboundedReceiver<ResumeUi>,
    mut tune_ui: mpsc::UnboundedReceiver<TuneUi>,
    mut editor_ui: mpsc::UnboundedReceiver<EditorUi>,
    mut run_state: mpsc::UnboundedReceiver<bool>,
    mut hints: mpsc::UnboundedReceiver<String>,
    mut queued: mpsc::UnboundedReceiver<Vec<String>>,
    cwd: impl Into<String>,
    cache_dir: PathBuf,
    show_thinking: bool,
) -> io::Result<()> {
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
    let mut view = ViewState::new(cwd, show_thinking);
    let mut keys: Option<EventStream> = Some(EventStream::new());
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let mut scroll_tick = tokio::time::interval(Duration::from_millis(50));
    let mut gesture = SelectionGesture::new();
    // 拖拽期间边缘自动滚动的方向与指针位置。
    let mut auto_scroll: Option<(i8, u16, u16)> = None;
    let mut result = Ok(());
    // 启动积压消息按固定顺序吸收，保证会话重置先于首条用户消息渲染。
    while let Ok(ui) = session_ui.try_recv() {
        view.apply_session_ui(ui);
    }
    while let Ok(text) = user_messages.try_recv() {
        view.push_user(text);
    }

    loop {
        tokio::select! {
            event = events.recv() => match event {
                Some(event) => view.apply_event(event),
                None => break,
            },
            Some(active) = status.recv() => view.active_tools = active,
            Some(notice) = notices.recv() => view.push_error(notice),
            Some(text) = user_messages.recv() => view.push_user(text),
            Some(ui) = session_ui.recv() => view.apply_session_ui(ui),
            Some(ui) = resume_ui.recv() => view.apply_resume_ui(ui),
            Some(ui) = tune_ui.recv() => view.apply_tune_ui(ui),
            Some(EditorUi::Open) = editor_ui.recv() => {
                if let Err(error) =
                    open_external_editor(&mut terminal, &mut view, &mut keys, &cache_dir)
                {
                    result = Err(error);
                    break;
                }
            }
            Some(info) = footer_info.recv() => view.footer = info,
            Some(text) = model_info.recv() => view.push_info(text),
            Some(message) = model_ui.recv() => view.apply_model_ui(message),
            Some(running) = run_state.recv() => view.running = running,
            Some(text) = hints.recv() => view.set_notice(text),
            Some(list) = queued.recv() => view.set_queued(list),
            Some(event) = next_key(&mut keys) => match event {
                Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                    match handle_key(key, &mut view, &input) {
                        Ok(true) => break,
                        Ok(false) => {}
                        Err(error) => {
                            result = Err(error);
                            break;
                        }
                    }
                }
                Ok(Event::Mouse(mouse)) => handle_mouse(mouse, &mut view, &mut gesture, &mut auto_scroll),
                Ok(Event::Paste(text)) => handle_paste(&text, &mut view),
                _ => {}
            },
            signal = tokio::signal::ctrl_c() => {
                if signal.is_ok() && handle_ctrl_c(&mut view, &input) {
                    break;
                }
            },
            _ = scroll_tick.tick() => {
                if let Some((direction, column, row)) = auto_scroll
                    && view.scroll_selection(direction as isize)
                {
                    view.update_selection_focus_clamped(column, row);
                }
            }
            _ = tick.tick() => {
                if let Err(error) = terminal.draw(|frame| render::draw(frame, &mut view)) {
                    result = Err(error);
                    break;
                }
            }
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

/// 挂起终端、调用编辑器、恢复终端并回填输入框。
///
/// 仅终端生命周期错误经 Err 上报，编辑器侧错误内部消化为提示。
fn open_external_editor(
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

/// 将粘贴文本插入输入框，换行按文本保留而非提交。
fn handle_paste(text: &str, view: &mut ViewState) {
    view.clear_notice();
    // 部分终端粘贴时用 CR 作换行，textarea 只认 LF/CRLF，需先归一化。
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    view.textarea.insert_str(&normalized);
    view.update_completion();
}

/// 处理鼠标事件：滚轮滚动，左键拖拽/多击选择并复制。
fn handle_mouse(
    mouse: MouseEvent,
    view: &mut ViewState,
    gesture: &mut SelectionGesture,
    auto_scroll: &mut Option<(i8, u16, u16)>,
) {
    match mouse.kind {
        MouseEventKind::ScrollUp => {
            view.scroll_history_wheel(true);
            return;
        }
        MouseEventKind::ScrollDown => {
            view.scroll_history_wheel(false);
            return;
        }
        MouseEventKind::Down(MouseButton::Left) => {
            if view.resume_selector.is_none()
                && view.model_selector.is_none()
                && view.tune_selector.is_none()
            {
                view.begin_selection(mouse.column, mouse.row);
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if view.selection.is_some() {
                view.update_selection_focus_clamped(mouse.column, mouse.row);
                let direction = view.edge_direction(mouse.row);
                *auto_scroll = (direction != 0).then_some((direction, mouse.column, mouse.row));
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            let now = std::time::Instant::now();
            let detected = gesture.feed(mouse, now);
            *auto_scroll = None;
            match detected {
                Gesture::DragRelease => {
                    copy_selection_or_last(view);
                }
                Gesture::MultiClick { column, row, .. } => {
                    if let Some(point) = view.point_from_screen(column, row)
                        && let Some(selection) = render::word_selection_at(view, point)
                    {
                        view.selection = Some(selection);
                    }
                    copy_selection_or_last(view);
                }
                Gesture::None => {}
            }
            // 手势状态机在 Down/Drag 阶段已通过 feed 更新，这里再喂一次 Up 以完成判定。
        }
        _ => {}
    }
    // Down/Drag 阶段同样需要喂入手势状态机。
    if matches!(
        mouse.kind,
        MouseEventKind::Down(_) | MouseEventKind::Drag(_)
    ) {
        gesture.feed(mouse, std::time::Instant::now());
    }
}

/// 复制选中文本，无选择时复制最后一条助手消息，并给出状态提示。
fn copy_selection_or_last(view: &mut ViewState) {
    let text =
        render::selection_text(view).or_else(|| view.last_assistant_text().map(str::to_owned));
    let Some(text) = text else {
        return;
    };
    match clipboard::copy_to_clipboard(&text) {
        Ok(()) => view.set_notice("Copied"),
        Err(_) => view.set_notice("Clipboard unavailable"),
    }
}

/// Ctrl+C 级联处理：先清空输入，再中断 agent，最后双击退出。
/// 返回是否应当退出事件循环。
const CTRL_C_WINDOW: Duration = Duration::from_secs(2);

fn handle_ctrl_c(view: &mut ViewState, input: &mpsc::UnboundedSender<UiInput>) -> bool {
    if !view.input_text().is_empty() {
        view.set_input("");
        view.last_ctrl_c = None;
        view.set_notice("Input cleared");
        return false;
    }
    if view.running {
        let _ = input.send(UiInput::Command("interrupt".to_owned()));
        view.last_ctrl_c = None;
        return false;
    }
    let now = Instant::now();
    let repeated = view
        .last_ctrl_c
        .is_some_and(|last| now.duration_since(last) <= CTRL_C_WINDOW);
    view.last_ctrl_c = Some(now);
    if repeated {
        return true;
    }
    view.set_notice("Press Ctrl+C again to exit");
    false
}

/// Ctrl+D 双击退出：首次提示，窗口内第二次退出。
fn handle_ctrl_d(view: &mut ViewState) -> bool {
    let now = Instant::now();
    let repeated = view
        .last_ctrl_d
        .is_some_and(|last| now.duration_since(last) <= CTRL_C_WINDOW);
    view.last_ctrl_d = Some(now);
    if repeated {
        return true;
    }
    view.set_notice("Press Ctrl+D again to quit");
    false
}

fn handle_key(
    key: KeyEvent,
    view: &mut ViewState,
    input: &mpsc::UnboundedSender<UiInput>,
) -> io::Result<bool> {
    if view.tune_selector.is_some() {
        handle_tune_selector_key(key, view, input);
        return Ok(false);
    }
    if view.resume_selector.is_some() {
        handle_resume_selector_key(key, view, input);
        return Ok(false);
    }
    if view.model_selector.is_some() {
        handle_model_selector_key(key, view, input);
        return Ok(false);
    }
    // 用户开始操作时立即收起状态栏提示，不必等其过期。
    view.clear_notice();
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Char('c') if control => return Ok(handle_ctrl_c(view, input)),
        KeyCode::Char('d') if control => return Ok(handle_ctrl_d(view)),
        KeyCode::Char('x') if control => {
            copy_selection_or_last(view);
            view.clear_selection();
            return Ok(false);
        }
        KeyCode::Char('e') if control => {
            view.toggle_expand();
            return Ok(false);
        }
        KeyCode::Char('t') if control => {
            view.toggle_thinking();
            return Ok(false);
        }
        KeyCode::Char('j') if control => {
            view.textarea.insert_newline();
            view.update_completion();
            return Ok(false);
        }
        KeyCode::Enter if alt => {
            view.textarea.insert_newline();
            view.update_completion();
            return Ok(false);
        }
        KeyCode::Home if control => {
            view.scroll_history_top();
            return Ok(false);
        }
        KeyCode::End if control => {
            view.scroll_history_bottom();
            return Ok(false);
        }
        KeyCode::PageUp => {
            let page = view.viewport.1.saturating_sub(1).max(1) as isize;
            view.scroll_history(-page);
            return Ok(false);
        }
        KeyCode::PageDown => {
            let page = view.viewport.1.saturating_sub(1).max(1) as isize;
            view.scroll_history(page);
            return Ok(false);
        }
        KeyCode::Tab => {
            if view.completion_open {
                view.apply_suggestion();
            }
            return Ok(false);
        }
        KeyCode::Esc => {
            if view.completion_open {
                view.close_completion();
            } else if view.running {
                let _ = input.send(UiInput::Command("interrupt".to_owned()));
            }
            return Ok(false);
        }
        KeyCode::Enter => {
            if view.completion_open {
                let selected = view.suggestions.get(view.suggestion_index).cloned();
                let already_exact = view.input_text().trim() == selected.as_deref().unwrap_or("");
                view.apply_suggestion();
                if !already_exact {
                    return Ok(false);
                }
            }
            let text = view.input_text().trim().to_owned();
            if !text.is_empty() {
                if let Some(command) = text.strip_prefix('/') {
                    let _ = input.send(UiInput::Command(command.trim().to_owned()));
                } else {
                    let _ = input.send(UiInput::Prompt(text.clone()));
                }
                view.remember(text);
                view.set_input("");
            }
            return Ok(false);
        }
        KeyCode::Up => {
            if view.completion_open {
                view.move_suggestion(-1);
            } else if view.textarea.cursor().0 > 0 {
                view.textarea.move_cursor(CursorMove::Up);
            } else {
                view.history_prev();
            }
            return Ok(false);
        }
        KeyCode::Down => {
            if view.completion_open {
                view.move_suggestion(1);
            } else if view.textarea.cursor().0 + 1 < view.textarea.lines().len() {
                view.textarea.move_cursor(CursorMove::Down);
            } else {
                view.history_next();
            }
            return Ok(false);
        }
        _ => {}
    }
    view.textarea.input(key);
    view.update_completion();
    Ok(false)
}

/// 参数弹窗打开时的按键接管。
// 布尔项 Enter 直接切换，其余 Enter 进入编辑态，Esc 取消或关闭。
fn handle_tune_selector_key(
    key: KeyEvent,
    view: &mut ViewState,
    input: &mpsc::UnboundedSender<UiInput>,
) {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let mut close = false;
    let mut command = None;
    let Some(selector) = view.tune_selector.as_mut() else {
        return;
    };
    if selector.editing.is_some() {
        match key.code {
            KeyCode::Esc => {
                selector.editing = None;
                selector.buffer.clear();
            }
            KeyCode::Enter => {
                let buffer = selector.buffer.clone();
                let kind = selector.editing.take().expect("editing field exists");
                selector.buffer.clear();
                command = tune_edit_command(kind, &buffer);
            }
            KeyCode::Backspace => {
                selector.buffer.pop();
            }
            KeyCode::Char(c) if !control => selector.buffer.push(c),
            _ => {}
        }
    } else {
        match key.code {
            KeyCode::Esc => close = true,
            KeyCode::Char('c' | 'd') if control => close = true,
            KeyCode::Up => selector.selected = selector.selected.saturating_sub(1),
            KeyCode::Down => {
                if selector.selected + 1 < selector.fields.len() {
                    selector.selected += 1;
                }
            }
            KeyCode::Enter => {
                let selected = selector
                    .selected_field()
                    .map(|field| (field.kind, field.value.clone()));
                if let Some((kind, value)) = selected {
                    command = tune_enter_command(kind, &value);
                    if kind == TuneFieldKind::ContextWindow
                        || kind == TuneFieldKind::ReasoningEffort
                    {
                        // 清空缓冲便于直接输入新值；空串提交即清除该项覆盖。
                        selector.editing = Some(kind);
                        selector.buffer.clear();
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(command) = command {
        let _ = input.send(UiInput::Command(command));
    }
    if close {
        view.close_tune_selector();
    }
}

/// 编辑态提交时生成内部命令。
fn tune_edit_command(kind: TuneFieldKind, buffer: &str) -> Option<String> {
    let key = match kind {
        TuneFieldKind::ContextWindow => "context_window",
        TuneFieldKind::ReasoningEffort => "reasoning_effort",
        _ => return None,
    };
    Some(format!("tune-set {key}={buffer}"))
}

/// 非编辑态 Enter 时生成内部命令。
// 布尔项切换、重置项直接提交；文本项返回 None 仅进入编辑态。
fn tune_enter_command(kind: TuneFieldKind, value: &str) -> Option<String> {
    match kind {
        TuneFieldKind::Reasoning => Some("tune-toggle".to_owned()),
        TuneFieldKind::Reset => Some("tune-reset".to_owned()),
        TuneFieldKind::ReasoningEffort if value == "(inherit)" => None,
        _ => None,
    }
}

/// 选择器打开时的按键接管：返回是否消费该按键。
fn handle_model_selector_key(
    key: KeyEvent,
    view: &mut ViewState,
    input: &mpsc::UnboundedSender<UiInput>,
) {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let mut close = false;
    let mut selected = None;
    if let Some(selector) = view.model_selector.as_mut() {
        match key.code {
            KeyCode::Esc => close = true,
            KeyCode::Char('c' | 'd') if control => close = true,
            KeyCode::Up => selector.move_selection(-1),
            KeyCode::Down => selector.move_selection(1),
            KeyCode::PageUp => selector.move_selection(-(crate::view::MAX_MODEL_VISIBLE as isize)),
            KeyCode::PageDown => selector.move_selection(crate::view::MAX_MODEL_VISIBLE as isize),
            KeyCode::Enter => {
                selected = selector
                    .selected_ref()
                    .map(|choice| format!("{}/{}", choice.provider, choice.id));
                close = true;
            }
            // 其余按键交给搜索输入框，支持左右移动、插入与删除。
            _ => {
                selector.input(key);
            }
        }
    }
    if let Some(spec) = selected {
        let _ = input.send(UiInput::Command(format!("model-select {spec}")));
    }
    if close {
        view.close_model_selector();
    }
}

/// 会话恢复面板打开时的按键接管。
fn handle_resume_selector_key(
    key: KeyEvent,
    view: &mut ViewState,
    input: &mpsc::UnboundedSender<UiInput>,
) {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let mut close = false;
    let mut selected = None;
    let mut preview = None;
    if let Some(selector) = view.resume_selector.as_mut() {
        let before = selector.selected;
        match key.code {
            KeyCode::Esc => close = true,
            KeyCode::Char('c' | 'd') if control => close = true,
            KeyCode::Up => selector.move_selection(-1),
            KeyCode::Down => selector.move_selection(1),
            KeyCode::PageUp => {
                selector.move_selection(-(crate::view::MAX_SESSION_VISIBLE as isize))
            }
            KeyCode::PageDown => selector.move_selection(crate::view::MAX_SESSION_VISIBLE as isize),
            KeyCode::Enter => {
                selected = selector.selected_ref().map(|info| info.id.clone());
                close = true;
            }
            _ => {}
        }
        if selected.is_none() && selector.selected != before {
            preview = selector.selected_ref().map(|info| info.id.clone());
        }
    }
    if let Some(id) = preview {
        let _ = input.send(UiInput::Command(format!("resume-preview {id}")));
    }
    if let Some(id) = selected {
        let _ = input.send(UiInput::Command(format!("resume-select {id}")));
    }
    if close {
        view.close_resume_selector();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ModelChoiceInfo;
    use crate::ResumeUi;
    use crate::SessionPreviewInfo;

    #[tokio::test]
    async fn next_key_pending_when_stream_absent() {
        let mut keys: Option<EventStream> = None;
        let result = tokio::time::timeout(Duration::from_millis(20), next_key(&mut keys)).await;
        assert!(result.is_err(), "absent event stream should stay pending");
    }

    #[test]
    fn emacs_keys_come_from_textarea() {
        let (input_tx, _input_rx) = mpsc::unbounded_channel();
        let mut view = ViewState::new("/work", true);
        for ch in "hello".chars() {
            handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &mut view,
                &input_tx,
            )
            .unwrap();
        }
        assert_eq!(view.input_text(), "hello");
        handle_key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            &mut view,
            &input_tx,
        )
        .unwrap();
        handle_key(
            KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert_eq!(view.input_text(), "Xhello");
    }

    #[tokio::test]
    async fn model_selector_keys_filter_and_submit() {
        let (input_tx, mut input_rx) = mpsc::unbounded_channel();
        let mut view = ViewState::new("/work", true);
        view.apply_model_ui(ModelUi::Open {
            choices: vec![
                ModelChoiceInfo {
                    provider: "a".into(),
                    provider_name: "A".into(),
                    id: "alpha".into(),
                    default: false,
                    current: true,
                },
                ModelChoiceInfo {
                    provider: "b".into(),
                    provider_name: "B".into(),
                    id: "beta".into(),
                    default: true,
                    current: false,
                },
            ],
            search: String::new(),
            status: String::new(),
        });
        handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert_eq!(view.model_selector.as_ref().unwrap().selected, 1);
        for ch in "alp".chars() {
            handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &mut view,
                &input_tx,
            )
            .unwrap();
        }
        assert_eq!(view.model_selector.as_ref().unwrap().query_text(), "alp");
        assert_eq!(view.model_selector.as_ref().unwrap().selected, 0);
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert!(view.model_selector.is_none());
        match input_rx.recv().await.unwrap() {
            UiInput::Command(command) => assert_eq!(command, "model-select a/alpha"),
            UiInput::Prompt(_) => panic!("model selection expected"),
        }
    }

    #[tokio::test]
    async fn model_selector_cursor_moves_within_query() {
        let (input_tx, _input_rx) = mpsc::unbounded_channel();
        let mut view = ViewState::new("/work", true);
        view.apply_model_ui(ModelUi::Open {
            choices: vec![ModelChoiceInfo {
                provider: "a".into(),
                provider_name: "A".into(),
                id: "alpha".into(),
                default: false,
                current: false,
            }],
            search: "ab".into(),
            status: String::new(),
        });
        // 光标在末尾，左移一格后在 b 前插入 X，得到 aXb（而非 abX）。
        handle_key(
            KeyEvent::new(KeyCode::Left, KeyModifiers::NONE),
            &mut view,
            &input_tx,
        )
        .unwrap();
        handle_key(
            KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert_eq!(view.model_selector.as_ref().unwrap().query_text(), "aXb");
    }

    fn resume_test_info(id: &str, last: u64) -> SessionPreviewInfo {
        SessionPreviewInfo {
            id: id.to_owned(),
            last_activity_ms: last,
            message_count: 1,
            tool_count: 0,
        }
    }

    #[test]
    fn resume_selector_keys_navigate_and_submit() {
        let (input_tx, mut input_rx) = mpsc::unbounded_channel();
        let mut view = ViewState::new("/work", true);
        view.apply_resume_ui(ResumeUi::Open {
            sessions: vec![resume_test_info("old", 1), resume_test_info("new", 2)],
            status: String::new(),
        });
        handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert_eq!(view.resume_selector.as_ref().unwrap().selected, 1);
        match input_rx.try_recv().unwrap() {
            UiInput::Command(command) => assert_eq!(command, "resume-preview old"),
            UiInput::Prompt(_) => panic!("resume preview expected"),
        }
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert!(view.resume_selector.is_none());
        match input_rx.try_recv().unwrap() {
            UiInput::Command(command) => assert_eq!(command, "resume-select old"),
            UiInput::Prompt(_) => panic!("resume selection expected"),
        }
    }

    #[test]
    fn resume_selector_esc_closes_without_command() {
        let (input_tx, mut input_rx) = mpsc::unbounded_channel();
        let mut view = ViewState::new("/work", true);
        view.apply_resume_ui(ResumeUi::Open {
            sessions: vec![],
            status: String::new(),
        });
        handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert!(view.resume_selector.is_none());
        assert!(input_rx.try_recv().is_err());
    }

    #[test]
    fn resume_selector_swallows_typing() {
        let (input_tx, _input_rx) = mpsc::unbounded_channel();
        let mut view = ViewState::new("/work", true);
        view.apply_resume_ui(ResumeUi::Open {
            sessions: vec![],
            status: String::new(),
        });
        handle_key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert_eq!(view.input_text(), "");
    }

    #[test]
    fn paste_inserts_multiline_text() {
        let mut view = ViewState::new("/work", true);
        view.textarea.insert_str("a");
        handle_paste("b\nc\r\nd", &mut view);
        assert_eq!(view.input_text(), "ab\nc\nd");
        handle_paste("\n", &mut view);
        assert_eq!(view.input_text(), "ab\nc\nd\n");
    }

    #[test]
    fn paste_normalizes_bare_cr_newlines() {
        let mut view = ViewState::new("/work", true);
        handle_paste("line1\rline2", &mut view);
        assert_eq!(view.input_text(), "line1\nline2");
        assert_eq!(view.textarea.lines().len(), 2);
    }

    #[test]
    fn up_down_move_cursor_between_lines() {
        let (input_tx, _input_rx) = mpsc::unbounded_channel();
        let mut view = ViewState::new("/work", true);
        view.set_input("first\nsecond\nthird");
        view.textarea.move_cursor(CursorMove::Bottom);
        assert_eq!(view.textarea.cursor().0, 2);

        handle_key(
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert_eq!(view.textarea.cursor().0, 1);
        handle_key(
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert_eq!(view.textarea.cursor().0, 0);
        // 已在首行再按 Up 不应改动输入
        handle_key(
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert_eq!(view.input_text(), "first\nsecond\nthird");

        handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert_eq!(view.textarea.cursor().0, 1);
        handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert_eq!(view.textarea.cursor().0, 2);
    }

    #[test]
    fn up_down_fall_back_to_history_at_boundaries() {
        let (input_tx, _input_rx) = mpsc::unbounded_channel();
        let mut view = ViewState::new("/work", true);
        view.remember("old");
        view.remember("newer");

        // 单行输入光标即在首行，Up 回到上一条历史。
        handle_key(
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert_eq!(view.input_text(), "newer");
        handle_key(
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert_eq!(view.input_text(), "old");

        handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert_eq!(view.input_text(), "newer");
        handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert_eq!(view.input_text(), "");
    }

    fn ctrl_c_key() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
    }

    fn ctrl_d_key() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)
    }

    #[test]
    fn ctrl_d_prompts_then_exits_on_double_press() {
        let (input_tx, _input_rx) = mpsc::unbounded_channel();
        let mut view = ViewState::new("/work", true);
        assert!(!handle_key(ctrl_d_key(), &mut view, &input_tx).unwrap());
        assert_eq!(view.notice_text(), Some("Press Ctrl+D again to quit"));
        assert!(view.last_ctrl_d.is_some());
        assert!(handle_key(ctrl_d_key(), &mut view, &input_tx).unwrap());
    }

    #[test]
    fn esc_interrupts_running_agent() {
        let (input_tx, mut input_rx) = mpsc::unbounded_channel();
        let mut view = ViewState::new("/work", true);
        view.running = true;
        assert!(
            !handle_key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &mut view,
                &input_tx
            )
            .unwrap()
        );
        assert!(
            matches!(
                input_rx.try_recv().unwrap(),
                crate::UiInput::Command(command) if command == "interrupt"
            ),
            "interrupt expected"
        );
        view.running = false;
        view.completion_open = true;
        assert!(
            !handle_key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &mut view,
                &input_tx
            )
            .unwrap()
        );
        assert!(!view.completion_open);
        assert!(input_rx.try_recv().is_err());
    }

    #[test]
    fn ctrl_c_clears_input_first() {
        let (input_tx, mut input_rx) = mpsc::unbounded_channel();
        let mut view = ViewState::new("/work", true);
        view.set_input("draft");
        assert!(!handle_key(ctrl_c_key(), &mut view, &input_tx).unwrap());
        assert_eq!(view.input_text(), "");
        assert!(input_rx.try_recv().is_err());
        assert!(view.last_ctrl_c.is_none());
        assert_eq!(view.notice_text(), Some("Input cleared"));
        assert!(view.entries.iter().all(
            |entry| !matches!(entry, crate::view::Entry::Info(text) if text == "Input cleared")
        ));
    }

    #[test]
    fn typing_or_pasting_clears_notice() {
        let (input_tx, _input_rx) = mpsc::unbounded_channel();
        let mut view = ViewState::new("/work", true);
        view.set_notice("Input cleared");
        handle_key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert_eq!(view.notice_text(), None);
        assert_eq!(view.input_text(), "a");

        view.set_notice("Press Ctrl+C again to exit");
        handle_paste("b", &mut view);
        assert_eq!(view.notice_text(), None);
        assert_eq!(view.input_text(), "ab");
    }

    #[test]
    fn ctrl_c_prompts_then_exits_on_double_press() {
        let (input_tx, _input_rx) = mpsc::unbounded_channel();
        let mut view = ViewState::new("/work", true);
        assert!(!handle_key(ctrl_c_key(), &mut view, &input_tx).unwrap());
        assert_eq!(view.notice_text(), Some("Press Ctrl+C again to exit"));
        assert!(view.entries.iter().all(
            |entry| !matches!(entry, crate::view::Entry::Info(text) if text == "Press Ctrl+C again to exit")
        ));
        assert!(view.last_ctrl_c.is_some());
        assert!(handle_key(ctrl_c_key(), &mut view, &input_tx).unwrap());
    }

    #[test]
    fn ctrl_c_window_expiry_rearms_prompt() {
        let (input_tx, _input_rx) = mpsc::unbounded_channel();
        let mut view = ViewState::new("/work", true);
        view.last_ctrl_c = Some(Instant::now() - CTRL_C_WINDOW - Duration::from_millis(1));
        assert!(!handle_key(ctrl_c_key(), &mut view, &input_tx).unwrap());
        assert!(view.last_ctrl_c.is_some());
        assert!(handle_key(ctrl_c_key(), &mut view, &input_tx).unwrap());
    }

    #[test]
    fn ctrl_c_interrupts_running_agent() {
        let (input_tx, mut input_rx) = mpsc::unbounded_channel();
        let mut view = ViewState::new("/work", true);
        view.running = true;
        assert!(!handle_key(ctrl_c_key(), &mut view, &input_tx).unwrap());
        assert!(view.last_ctrl_c.is_none());
        match input_rx.try_recv().unwrap() {
            UiInput::Command(command) => assert_eq!(command, "interrupt"),
            UiInput::Prompt(_) => panic!("interrupt command expected"),
        }
    }

    #[test]
    fn ctrl_j_and_alt_enter_insert_newline() {
        let (input_tx, _input_rx) = mpsc::unbounded_channel();
        let mut view = ViewState::new("/work", true);
        view.textarea.insert_str("a");
        handle_key(
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert_eq!(view.input_text(), "a\n");
        handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            &mut view,
            &input_tx,
        )
        .unwrap();
        assert_eq!(view.input_text(), "a\n\n");
    }

    fn tune_fields() -> Vec<crate::TuneFieldInfo> {
        use crate::TuneFieldKind;
        vec![
            crate::TuneFieldInfo {
                kind: TuneFieldKind::ContextWindow,
                label: "context_window".to_owned(),
                value: "128000".to_owned(),
                source: "inherited".to_owned(),
            },
            crate::TuneFieldInfo {
                kind: TuneFieldKind::Reasoning,
                label: "reasoning".to_owned(),
                value: "true".to_owned(),
                source: "inherited".to_owned(),
            },
            crate::TuneFieldInfo {
                kind: TuneFieldKind::ReasoningEffort,
                label: "reasoning_effort".to_owned(),
                value: "(inherit)".to_owned(),
                source: "inherited".to_owned(),
            },
            crate::TuneFieldInfo {
                kind: TuneFieldKind::Reset,
                label: "reset to defaults".to_owned(),
                value: String::new(),
                source: String::new(),
            },
        ]
    }

    #[test]
    fn tune_selector_navigates_and_toggles_boolean() {
        let (input_tx, mut input_rx) = mpsc::unbounded_channel();
        let mut view = ViewState::new("/work", true);
        view.apply_tune_ui(TuneUi::Open {
            model: "p/m".to_owned(),
            fields: tune_fields(),
        });
        assert!(view.tune_selector.is_some());

        handle_key(KeyEvent::from(KeyCode::Down), &mut view, &input_tx).unwrap();
        assert_eq!(view.tune_selector.as_ref().unwrap().selected, 1);
        handle_key(KeyEvent::from(KeyCode::Enter), &mut view, &input_tx).unwrap();
        assert!(matches!(
            input_rx.try_recv().unwrap(),
            UiInput::Command(command) if command == "tune-toggle"
        ));

        handle_key(KeyEvent::from(KeyCode::Down), &mut view, &input_tx).unwrap();
        handle_key(KeyEvent::from(KeyCode::Down), &mut view, &input_tx).unwrap();
        handle_key(KeyEvent::from(KeyCode::Enter), &mut view, &input_tx).unwrap();
        assert!(matches!(
            input_rx.try_recv().unwrap(),
            UiInput::Command(command) if command == "tune-reset"
        ));
    }

    #[test]
    fn tune_selector_edits_numeric_field() {
        let (input_tx, mut input_rx) = mpsc::unbounded_channel();
        let mut view = ViewState::new("/work", true);
        view.apply_tune_ui(TuneUi::Open {
            model: "p/m".to_owned(),
            fields: tune_fields(),
        });
        handle_key(KeyEvent::from(KeyCode::Enter), &mut view, &input_tx).unwrap();
        assert_eq!(
            view.tune_selector.as_ref().unwrap().editing,
            Some(TuneFieldKind::ContextWindow)
        );
        for ch in "200000".chars() {
            handle_key(KeyEvent::from(KeyCode::Char(ch)), &mut view, &input_tx).unwrap();
        }
        handle_key(KeyEvent::from(KeyCode::Enter), &mut view, &input_tx).unwrap();
        assert!(matches!(
            input_rx.try_recv().unwrap(),
            UiInput::Command(command) if command == "tune-set context_window=200000"
        ));
        assert_eq!(view.tune_selector.as_ref().unwrap().editing, None);
    }

    #[test]
    fn tune_selector_esc_cancels_edit_then_closes() {
        let (input_tx, _input_rx) = mpsc::unbounded_channel();
        let mut view = ViewState::new("/work", true);
        view.apply_tune_ui(TuneUi::Open {
            model: "p/m".to_owned(),
            fields: tune_fields(),
        });
        handle_key(KeyEvent::from(KeyCode::Enter), &mut view, &input_tx).unwrap();
        handle_key(KeyEvent::from(KeyCode::Char('9')), &mut view, &input_tx).unwrap();
        handle_key(KeyEvent::from(KeyCode::Esc), &mut view, &input_tx).unwrap();
        assert_eq!(view.tune_selector.as_ref().unwrap().editing, None);
        handle_key(KeyEvent::from(KeyCode::Esc), &mut view, &input_tx).unwrap();
        assert!(view.tune_selector.is_none());
    }

    #[test]
    fn tune_selector_update_refreshes_fields() {
        let mut view = ViewState::new("/work", true);
        view.apply_tune_ui(TuneUi::Open {
            model: "p/m".to_owned(),
            fields: tune_fields(),
        });
        let mut fields = tune_fields();
        fields[0].value = "200000".to_owned();
        fields[0].source = "cmd".to_owned();
        view.apply_tune_ui(TuneUi::Update {
            model: "p/m".to_owned(),
            fields,
        });
        let selector = view.tune_selector.as_ref().unwrap();
        assert_eq!(selector.fields[0].value, "200000");
        assert_eq!(selector.fields[0].source, "cmd");
    }

}
