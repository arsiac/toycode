// 键鼠输入路由与快捷键处理。

use super::dialogs::{
    handle_model_selector_key, handle_resume_selector_key, handle_tune_selector_key,
};
use super::*;

/// 将粘贴文本插入输入框，换行按文本保留而非提交。
pub(super) fn handle_paste(text: &str, view: &mut ViewState) {
    view.clear_notice();
    // 部分终端粘贴时用 CR 作换行，textarea 只认 LF/CRLF，需先归一化。
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    view.textarea.insert_str(&normalized);
    view.update_completion();
}

/// 处理鼠标事件：滚轮滚动，左键拖拽/多击选择并复制。
/// 返回视图是否实际变化，供调用方决定是否请求重绘（避免 Moved 空转）。
pub(super) fn handle_mouse(
    mouse: MouseEvent,
    view: &mut ViewState,
    gesture: &mut SelectionGesture,
    auto_scroll: &mut Option<(i8, u16, u16)>,
) -> bool {
    let mut changed = false;
    match mouse.kind {
        MouseEventKind::ScrollUp => {
            view.scroll_history_wheel(true);
            return true;
        }
        MouseEventKind::ScrollDown => {
            view.scroll_history_wheel(false);
            return true;
        }
        MouseEventKind::Down(MouseButton::Left) => {
            if view.resume_selector.is_none()
                && view.model_selector.is_none()
                && view.tune_selector.is_none()
            {
                let before = view.selection;
                view.begin_selection(mouse.column, mouse.row);
                changed = view.selection != before;
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if view.selection.is_some() {
                view.update_selection_focus_clamped(mouse.column, mouse.row);
                let direction = view.edge_direction(mouse.row);
                *auto_scroll = (direction != 0).then_some((direction, mouse.column, mouse.row));
                changed = true;
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            let now = std::time::Instant::now();
            let detected = gesture.feed(mouse, now);
            *auto_scroll = None;
            match detected {
                Gesture::DragRelease => {
                    copy_selection_or_last(view);
                    changed = true;
                }
                Gesture::MultiClick { column, row, .. } => {
                    if let Some(point) = view.point_from_screen(column, row)
                        && let Some(selection) = render::word_selection_at(view, point)
                    {
                        view.set_selection(Some(selection));
                    }
                    copy_selection_or_last(view);
                    changed = true;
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
    changed
}

/// 复制选中文本，无选择时复制最后一条助手消息，并给出状态提示。
pub(super) fn copy_selection_or_last(view: &mut ViewState) {
    let width = view.viewport.0 as usize;
    let text =
        render::selection_text(view).or_else(|| render::rendered_last_assistant_text(view, width));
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
pub(super) const CTRL_C_WINDOW: Duration = Duration::from_secs(2);

pub(super) fn handle_ctrl_c(view: &mut ViewState, input: &mpsc::UnboundedSender<UiInput>) -> bool {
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
pub(super) fn handle_ctrl_d(view: &mut ViewState) -> bool {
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

pub(super) fn handle_key(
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
