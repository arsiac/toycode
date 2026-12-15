// 弹窗打开时的按键接管。

use super::*;

/// 参数弹窗打开时的按键接管。
// 布尔项 Enter 直接切换，其余 Enter 进入编辑态，Esc 取消或关闭。
pub(super) fn handle_tune_selector_key(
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
                        || kind == TuneFieldKind::MaxTokens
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
pub(super) fn tune_edit_command(kind: TuneFieldKind, buffer: &str) -> Option<String> {
    let key = match kind {
        TuneFieldKind::ContextWindow => "context_window",
        TuneFieldKind::MaxTokens => "max_tokens",
        TuneFieldKind::ReasoningEffort => "reasoning_effort",
        _ => return None,
    };
    Some(format!("tune-set {key}={buffer}"))
}

/// 非编辑态 Enter 时生成内部命令。
// 布尔项切换、重置项直接提交；文本项返回 None 仅进入编辑态。
pub(super) fn tune_enter_command(kind: TuneFieldKind, value: &str) -> Option<String> {
    match kind {
        TuneFieldKind::Reasoning => Some("tune-toggle".to_owned()),
        TuneFieldKind::Reset => Some("tune-reset".to_owned()),
        TuneFieldKind::ReasoningEffort if value == "(inherit)" => None,
        _ => None,
    }
}

/// 选择器打开时的按键接管：返回是否消费该按键。
pub(super) fn handle_model_selector_key(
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
pub(super) fn handle_resume_selector_key(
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

