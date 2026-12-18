use super::*;
use crate::ModelChoiceInfo;
use crate::ModelUi;
use crate::ResumeUi;
use crate::SessionPreviewInfo;
use crate::TuneUi;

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
                provider_name: Some("A".into()),
                id: "alpha".into(),
                default: false,
                current: true,
            },
            ModelChoiceInfo {
                provider: "b".into(),
                provider_name: Some("B".into()),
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
            provider_name: Some("A".into()),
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

#[test]
fn unsent_draft_survives_history_up_down() {
    let (input_tx, _input_rx) = mpsc::unbounded_channel();
    let mut view = ViewState::new("/work", true);
    view.remember("old");
    view.remember("newer");
    view.set_input("draft");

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
    assert_eq!(view.input_text(), "draft");
}

#[test]
fn down_on_new_line_does_not_clear_draft() {
    let (input_tx, _input_rx) = mpsc::unbounded_channel();
    let mut view = ViewState::new("/work", true);
    view.remember("old");
    view.set_input("draft");

    // 未浏览历史时按 Down 不应清空草稿。
    handle_key(
        KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        &mut view,
        &input_tx,
    )
    .unwrap();
    assert_eq!(view.input_text(), "draft");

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
    assert_eq!(view.input_text(), "draft");
    // 往返恢复后再按一次 Down 仍保留草稿。
    handle_key(
        KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        &mut view,
        &input_tx,
    )
    .unwrap();
    assert_eq!(view.input_text(), "draft");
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
    assert!(
        view.entries.iter().all(
            |entry| !matches!(entry, crate::view::Entry::Info(text) if text == "Input cleared")
        )
    );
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
            kind: TuneFieldKind::MaxTokens,
            label: "max_tokens".to_owned(),
            value: "16384".to_owned(),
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
    handle_key(KeyEvent::from(KeyCode::Down), &mut view, &input_tx).unwrap();
    assert_eq!(view.tune_selector.as_ref().unwrap().selected, 2);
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
fn tune_selector_edits_max_tokens() {
    let (input_tx, mut input_rx) = mpsc::unbounded_channel();
    let mut view = ViewState::new("/work", true);
    view.apply_tune_ui(TuneUi::Open {
        model: "p/m".to_owned(),
        fields: tune_fields(),
    });
    handle_key(KeyEvent::from(KeyCode::Down), &mut view, &input_tx).unwrap();
    handle_key(KeyEvent::from(KeyCode::Enter), &mut view, &input_tx).unwrap();
    assert_eq!(
        view.tune_selector.as_ref().unwrap().editing,
        Some(TuneFieldKind::MaxTokens)
    );
    for ch in "32768".chars() {
        handle_key(KeyEvent::from(KeyCode::Char(ch)), &mut view, &input_tx).unwrap();
    }
    handle_key(KeyEvent::from(KeyCode::Enter), &mut view, &input_tx).unwrap();
    assert!(matches!(
        input_rx.try_recv().unwrap(),
        UiInput::Command(command) if command == "tune-set max_tokens=32768"
    ));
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
fn mouse_move_does_not_request_redraw_but_scroll_does() {
    let mut view = ViewState::new("/work", true);
    let mut gesture = SelectionGesture::new();
    let mut auto_scroll = None;
    let moved = MouseEvent {
        kind: MouseEventKind::Moved,
        column: 3,
        row: 3,
        modifiers: KeyModifiers::NONE,
    };
    assert!(!handle_mouse(
        moved,
        &mut view,
        &mut gesture,
        &mut auto_scroll
    ));
    let scroll = MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 3,
        row: 3,
        modifiers: KeyModifiers::NONE,
    };
    assert!(handle_mouse(
        scroll,
        &mut view,
        &mut gesture,
        &mut auto_scroll
    ));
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
