use tc_core::model::{Role, StopReason, Usage};

use super::*;

#[test]
fn builtin_commands_include_fork_lineage_and_editor() {
    assert!(BUILTIN_COMMANDS.contains(&"/fork"));
    assert!(BUILTIN_COMMANDS.contains(&"/lineage"));
    assert!(BUILTIN_COMMANDS.contains(&"/editor"));
}

#[test]
fn command_descriptions_match_spec() {
    // 测试即规格：逐项精确断言说明文案，漏配与配错都会失败。
    const EXPECTED: &[(&str, &str)] = &[
        ("/plan", "Toggle read-only plan mode"),
        ("/new", "Start a new session (current stays on disk)"),
        ("/resume", "Browse and restore a previous session"),
        ("/compact", "Compact context to free tokens"),
        ("/model", "Switch model or open model picker"),
        ("/tune", "Adjust settings or open tune dialog"),
        ("/editor", "Edit input in external editor"),
        ("/quit", "Exit toycode (alias: /quit and /exit)"),
        ("/exit", "Exit toycode (alias: /quit and /exit)"),
        ("/fork", "Fork a new session from here"),
        ("/lineage", "Show this session's fork lineage"),
    ];
    for name in BUILTIN_COMMANDS {
        assert!(
            EXPECTED.iter().any(|(expected, _)| expected == name),
            "no description spec for {name}"
        );
    }
    for &(name, desc) in EXPECTED {
        assert_eq!(
            command_description(name),
            desc,
            "description mismatch for {name}"
        );
    }
    assert_eq!(command_description("/unknown"), "");
}

#[test]
fn applies_message_and_tool_events() {
    let mut view = ViewState::new("/work", true);
    view.apply_event(AgentEvent::MessageUpdate {
        text: "hello".into(),
        thinking: false,
    });
    view.apply_event(AgentEvent::MessageEnd {
        content: vec![ContentBlock::Text {
            text: "hello".into(),
        }],
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
    });
    view.apply_event(AgentEvent::ToolExecutionStart {
        id: "t1".into(),
        name: "read".into(),
        arguments: serde_json::json!({"path": "a.rs"}),
    });
    view.apply_event(AgentEvent::ToolExecutionEnd {
        id: "t1".into(),
        name: "read".into(),
        result: tc_core::ToolResult::ok("content"),
    });
    assert!(matches!(view.entries[1], Entry::Assistant(_)));
    let Entry::Tool { output, .. } = &view.entries[2] else {
        panic!("tool entry expected");
    };
    assert_eq!(output, "content");
}

#[test]
fn textarea_has_no_cursor_line_underline() {
    let view = ViewState::new("/work", true);
    assert_eq!(view.textarea.cursor_line_style(), Style::default());
}

#[test]
fn set_input_reads_back_text() {
    let mut view = ViewState::new("/work", true);
    view.set_input("abcd");
    assert_eq!(view.input_text(), "abcd");
    view.set_input("a\nb");
    assert_eq!(view.input_text(), "a\nb");
}

#[test]
fn set_queued_updates_queued_messages() {
    let mut view = ViewState::new("/work", true);
    view.set_queued(vec!["first".to_owned(), "second".to_owned()]);
    assert_eq!(view.queued, vec!["first", "second"]);
    view.set_queued(Vec::new());
    assert!(view.queued.is_empty());
}

#[test]
fn completion_scrolls_to_keep_selection_visible() {
    let mut view = ViewState::new("/work", true);
    view.suggestions = (0..7).map(|i| format!("/cmd{i}")).collect();
    view.completion_open = true;
    for _ in 0..6 {
        view.move_suggestion(1);
    }
    assert_eq!(view.suggestion_index, 6);
    assert_eq!(view.completion_offset, 2);
    // 回退时窗口跟随。
    view.move_suggestion(-6);
    assert_eq!(view.suggestion_index, 0);
    assert_eq!(view.completion_offset, 0);
}

#[test]
fn completion_ranks_prefix_match_first() {
    let mut view = ViewState::new("/work", true);
    view.set_input("/e");
    view.update_completion();
    assert_eq!(
        view.suggestions,
        vec![
            "/editor".to_owned(),
            "/exit".to_owned(),
            "/new".to_owned(),
            "/resume".to_owned(),
            "/model".to_owned(),
            "/tune".to_owned(),
            "/lineage".to_owned()
        ]
    );
}

#[test]
fn completion_filters_and_applies() {
    let mut view = ViewState::new("/work", true);
    view.set_input("/q");
    view.update_completion();
    assert!(view.completion_open);
    assert_eq!(view.suggestions, vec!["/quit".to_owned()]);
    assert!(view.apply_suggestion());
    assert_eq!(view.input_text(), "/quit ");
    assert!(!view.completion_open);
}

#[test]
fn inserting_newline_closes_completion() {
    let mut view = ViewState::new("/work", true);
    view.set_input("/");
    view.update_completion();
    assert!(view.completion_open);
    view.textarea.insert_newline();
    view.update_completion();
    assert_eq!(view.input_text(), "/\n");
    assert!(!view.completion_open);
}

#[test]
fn completion_moves_selection() {
    let mut view = ViewState::new("/work", true);
    view.set_input("/");
    view.update_completion();
    assert_eq!(view.suggestion_index, 0);
    view.move_suggestion(1);
    assert_eq!(view.suggestion_index, 1);
    view.move_suggestion(-1);
    assert_eq!(view.suggestion_index, 0);
}

#[test]
fn model_selector_sorts_and_filters() {
    let mut view = ViewState::new("/work", true);
    view.apply_model_ui(ModelUi::Open {
        choices: vec![
            ModelChoiceInfo {
                provider: "a".into(),
                provider_name: Some("A".into()),
                id: "alpha".into(),
                default: false,
                current: false,
            },
            ModelChoiceInfo {
                provider: "b".into(),
                provider_name: Some("B".into()),
                id: "beta".into(),
                default: true,
                current: false,
            },
            ModelChoiceInfo {
                provider: "c".into(),
                provider_name: Some("C".into()),
                id: "gamma".into(),
                default: false,
                current: true,
            },
        ],
        search: String::new(),
        status: "Model catalogs refreshed.".into(),
    });
    let selector = view.model_selector.as_ref().unwrap();
    assert_eq!(
        selector
            .choices
            .iter()
            .map(|choice| choice.id.as_str())
            .collect::<Vec<_>>(),
        vec!["gamma", "beta", "alpha"]
    );
    let selector = view.model_selector.as_mut().unwrap();
    selector.set_query("alp".into());
    assert_eq!(selector.filtered.len(), 1);
    assert_eq!(selector.selected_ref().unwrap().id, "alpha");
}

#[test]
fn model_selector_search_cursor_moves_and_edits() {
    use crossterm::event::{KeyCode, KeyModifiers};

    let mut view = ViewState::new("/work", true);
    view.apply_model_ui(ModelUi::Open {
        choices: vec![ModelChoiceInfo {
            provider: "a".into(),
            provider_name: Some("A".into()),
            id: "alpha".into(),
            default: false,
            current: false,
        }],
        search: "abc".into(),
        status: String::new(),
    });
    let selector = view.model_selector.as_mut().unwrap();
    assert_eq!(selector.query_text(), "abc");
    // 光标默认在末尾，左移后删除、插入都作用在光标处。
    selector.input(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    selector.input(KeyEvent::from(KeyCode::Delete));
    assert_eq!(selector.query_text(), "ab");
    selector.input(KeyEvent::from(KeyCode::Char('X')));
    assert_eq!(selector.query_text(), "abX");
    selector.input(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    selector.input(KeyEvent::from(KeyCode::Backspace));
    assert_eq!(selector.query_text(), "aX");
}

#[test]
fn thinking_can_start_hidden() {
    let mut view = ViewState::new("/work", false);
    view.apply_event(AgentEvent::MessageUpdate {
        text: "secret".into(),
        thinking: true,
    });
    assert!(matches!(
        view.entries.last(),
        Some(Entry::Thinking {
            expanded: false,
            ..
        })
    ));
    view.toggle_thinking();
    assert!(matches!(
        view.entries.last(),
        Some(Entry::Thinking { expanded: true, .. })
    ));
}

#[test]
fn thinking_shows_by_default_and_toggles() {
    let mut view = ViewState::new("/work", true);
    view.apply_event(AgentEvent::MessageUpdate {
        text: "reasoning".into(),
        thinking: true,
    });
    assert!(matches!(
        view.entries.last(),
        Some(Entry::Thinking { expanded: true, .. })
    ));
    view.toggle_thinking();
    assert!(matches!(
        view.entries.last(),
        Some(Entry::Thinking {
            expanded: false,
            ..
        })
    ));
}

#[test]
fn scroll_history_switches_between_follow_and_fixed() {
    let mut view = ViewState::new("/work", true);
    assert!(matches!(view.scroll, ScrollState::Follow));

    view.scroll_history(-3);
    assert!(matches!(view.scroll, ScrollState::Fixed(0)));
    assert_eq!(view.scroll_offset, 0);

    view.scroll_offset = 10;
    view.scroll_history(-2);
    assert!(matches!(view.scroll, ScrollState::Fixed(8)));

    view.scroll_history_wheel(true);
    assert!(matches!(view.scroll, ScrollState::Fixed(5)));
    view.scroll_history_wheel(false);
    assert!(matches!(view.scroll, ScrollState::Fixed(8)));

    view.scroll_history_top();
    assert!(matches!(view.scroll, ScrollState::Fixed(0)));
    view.scroll_history_bottom();
    assert!(matches!(view.scroll, ScrollState::Follow));
}

#[test]
fn scroll_history_clamps_at_top() {
    let mut view = ViewState::new("/work", true);
    view.scroll_offset = 2;
    view.scroll_history(-10);
    assert!(matches!(view.scroll, ScrollState::Fixed(0)));
}

#[test]
fn push_error_appends_entry_and_scrolls() {
    let mut view = ViewState::new("/work", true);
    view.push_error("provider unreachable");
    assert!(
        matches!(view.entries.last(), Some(Entry::Error(text)) if text.contains("provider unreachable"))
    );
    assert!(matches!(view.scroll, ScrollState::Follow));
}

#[test]
fn push_info_splits_lines_into_entries() {
    let mut view = ViewState::new("/work", true);
    view.push_info("Available models:\n  local (local):\n    qwen *");
    assert!(matches!(&view.entries[1], Entry::Info(text) if text == "Available models:"));
    assert!(matches!(&view.entries[2], Entry::Info(text) if text == "  local (local):"));
    assert!(matches!(&view.entries[3], Entry::Info(text) if text == "    qwen *"));
    assert!(matches!(view.scroll, ScrollState::Follow));
}

#[test]
fn notice_expires_and_stays_out_of_entries() {
    let mut view = ViewState::new("/work", true);
    view.set_notice("Input cleared");
    assert_eq!(view.notice_text(), Some("Input cleared"));
    assert!(
        view.entries
            .iter()
            .all(|entry| !matches!(entry, Entry::Info(text) if text == "Input cleared"))
    );
    view.notice.as_mut().unwrap().1 = Instant::now() - NOTICE_TTL - Duration::from_millis(1);
    assert_eq!(view.notice_text(), None);
    assert!(view.notice.is_none());
}

#[test]
fn push_history_replays_messages_and_tools() {
    let mut view = ViewState::new("/work", true);
    view.push_history(vec![
        AgentMessage::user("old question"),
        AgentMessage::Assistant {
            content: vec![
                ContentBlock::Thinking {
                    thinking: "reasoning".into(),
                    signature: None,
                },
                ContentBlock::Text {
                    text: "old answer".into(),
                },
                ContentBlock::ToolCall {
                    id: "t1".into(),
                    name: "read".into(),
                    arguments: Value::Null,
                },
            ],
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
        },
        AgentMessage::ToolResult {
            id: "t1".into(),
            name: "read".into(),
            content: "file content".into(),
            is_error: false,
        },
    ]);

    assert!(matches!(&view.entries[1], Entry::User(text) if text == "old question"));
    assert!(matches!(
        &view.entries[2],
        Entry::Thinking { text, expanded: true } if text == "reasoning"
    ));
    assert!(matches!(&view.entries[3], Entry::Assistant(text) if text == "old answer"));
    assert!(matches!(
        &view.entries[4],
        Entry::Tool { output, finished: true, .. } if output == "file content"
    ));
}

#[test]
fn push_history_orders_thinking_before_answer() {
    let mut view = ViewState::new("/work", true);
    view.push_history(vec![AgentMessage::Assistant {
        content: vec![
            ContentBlock::Text {
                text: "answer".into(),
            },
            ContentBlock::Thinking {
                thinking: "thought".into(),
                signature: None,
            },
        ],
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
    }]);
    assert!(matches!(
        &view.entries[1],
        Entry::Thinking { text, .. } if text == "thought"
    ));
    assert!(matches!(&view.entries[2], Entry::Assistant(text) if text == "answer"));
}

#[test]
fn reset_session_clears_transcript() {
    let mut view = ViewState::new("/work", true);
    view.push_user("old question");
    view.apply_event(AgentEvent::MessageUpdate {
        text: "old answer".into(),
        thinking: false,
    });
    view.apply_event(AgentEvent::MessageEnd {
        content: vec![ContentBlock::Text {
            text: "old answer".into(),
        }],
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
    });
    view.pending = "partial".into();
    view.status = "working".into();

    view.reset_session();

    assert_eq!(view.entries.len(), 1);
    assert!(matches!(&view.entries[0], Entry::Help(text) if text == WELCOME_TEXT));
    assert!(view.notice_text().is_none());
    assert!(view.pending.is_empty());
    assert!(view.status.is_empty());
    assert!(matches!(view.scroll, ScrollState::Follow));
    assert_eq!(view.scroll_offset, 0);
}

#[test]
fn toggle_expands_latest_tool() {
    let mut view = ViewState::new("/work", true);
    view.apply_event(AgentEvent::MessageStart {
        role: Role::Assistant,
    });
    view.apply_event(AgentEvent::ToolExecutionStart {
        id: "t1".into(),
        name: "read".into(),
        arguments: Value::Null,
    });
    view.apply_event(AgentEvent::ToolExecutionStart {
        id: "t2".into(),
        name: "bash".into(),
        arguments: Value::Null,
    });
    view.toggle_expand();
    assert!(matches!(
        view.entries.last(),
        Some(Entry::Tool { expanded: true, .. })
    ));
}

#[test]
fn push_history_keeps_orphan_tool_result() {
    let mut view = ViewState::new("/work", true);
    view.push_history(vec![AgentMessage::ToolResult {
        id: "orphan".into(),
        name: "read".into(),
        content: "orphan output".into(),
        is_error: false,
    }]);
    assert!(view.entries.iter().any(|entry| matches!(
        entry,
        Entry::Tool { output, finished: true, .. } if output.contains("[orphan] orphan output")
    )));
}

#[test]
fn push_history_restores_usage() {
    let mut view = ViewState::new("/work", true);
    view.push_history(vec![AgentMessage::Assistant {
        content: vec![],
        usage: Usage {
            input_tokens: 120,
            output_tokens: 30,
            ..Usage::default()
        },
        stop_reason: StopReason::Stop,
    }]);
    assert_eq!(view.usage.input_tokens, 120);
    assert_eq!(view.usage.output_tokens, 30);
}

#[test]
fn remember_skips_adjacent_duplicates() {
    let mut view = ViewState::new("/work", true);
    view.remember("same");
    view.remember("same");
    view.remember("other");
    view.remember("other");
    view.remember("same");
    assert_eq!(view.history, vec!["same", "other", "same"]);
}

#[test]
fn history_navigation_restores_multiline_draft() {
    let mut view = ViewState::new("/work", true);
    view.remember("old");
    view.set_input("line1\nline2");

    view.history_prev();
    assert_eq!(view.input_text(), "old");
    view.history_next();
    assert_eq!(view.input_text(), "line1\nline2");
    assert_eq!(view.textarea.lines().len(), 2);
}

#[test]
fn history_navigation_round_trips_keep_draft() {
    let mut view = ViewState::new("/work", true);
    view.remember("old");
    view.remember("newer");
    view.set_input("draft");

    for _ in 0..3 {
        view.history_prev();
        assert_eq!(view.input_text(), "newer");
        view.history_next();
        assert_eq!(view.input_text(), "draft");
    }
    assert_eq!(view.history_index, view.history.len());
}

#[test]
fn remember_clears_draft_when_sending_recalled_entry() {
    let mut view = ViewState::new("/work", true);
    view.remember("old");
    view.set_input("draft");
    view.history_prev();
    assert_eq!(view.input_text(), "old");

    // 发送召回的历史条目：去重语义保留，旧草稿被清空。
    view.remember("old");
    assert_eq!(view.history, vec!["old"]);

    view.set_input("");
    view.history_prev();
    view.history_next();
    assert_eq!(view.input_text(), "");
}

fn session_info(id: &str, last: u64) -> SessionPreviewInfo {
    SessionPreviewInfo {
        id: id.to_owned(),
        last_activity_ms: last,
        message_count: 3,
        tool_count: 1,
    }
}

#[test]
fn resume_selector_sorts_newest_first_and_tracks_selection() {
    let mut view = ViewState::new("/work", true);
    view.apply_resume_ui(ResumeUi::Open {
        sessions: vec![
            session_info("old", 100),
            session_info("new", 300),
            session_info("mid", 200),
        ],
        status: String::new(),
    });
    let selector = view.resume_selector.as_ref().unwrap();
    assert_eq!(
        selector
            .sessions
            .iter()
            .map(|info| info.id.as_str())
            .collect::<Vec<_>>(),
        vec!["new", "mid", "old"]
    );
    let selector = view.resume_selector.as_mut().unwrap();
    selector.move_selection(1);
    assert_eq!(selector.selected_ref().unwrap().id, "mid");
    selector.move_selection(-1);
    assert_eq!(selector.selected_ref().unwrap().id, "new");
}

#[test]
fn resume_selector_closes_on_reset() {
    let mut view = ViewState::new("/work", true);
    view.apply_resume_ui(ResumeUi::Open {
        sessions: vec![session_info("one", 1)],
        status: String::new(),
    });
    assert!(view.resume_selector.is_some());
    view.reset_session();
    assert!(view.resume_selector.is_none());
}

#[test]
fn resume_preview_uses_history_entries_and_restores_on_close() {
    let mut view = ViewState::new("/work", true);
    view.push_user("current question");
    view.scroll = ScrollState::Fixed(3);
    view.apply_resume_ui(ResumeUi::Open {
        sessions: vec![session_info("one", 1)],
        status: String::new(),
    });
    view.apply_resume_ui(ResumeUi::Preview {
        messages: vec![
            AgentMessage::user("preview question"),
            AgentMessage::Assistant {
                content: vec![ContentBlock::Text {
                    text: "preview answer".into(),
                }],
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
            },
        ],
    });
    let preview = view.preview_entries.as_ref().unwrap();
    assert!(matches!(&preview[0], Entry::User(text) if text == "preview question"));
    assert!(matches!(&preview[1], Entry::Assistant(text) if text == "preview answer"));
    assert!(
        view.entries
            .iter()
            .any(|entry| matches!(entry, Entry::User(text) if text == "current question"))
    );

    view.close_resume_selector();
    assert!(view.preview_entries.is_none());
    assert!(matches!(view.scroll, ScrollState::Fixed(3)));
    assert!(
        view.entries
            .iter()
            .any(|entry| matches!(entry, Entry::User(text) if text == "current question"))
    );
}

#[test]
fn apply_session_ui_loaded_replays_history_and_resets_usage() {
    let mut view = ViewState::new("/work", true);
    view.usage = Usage {
        input_tokens: 900,
        output_tokens: 900,
        ..Usage::default()
    };
    view.push_user("stale");
    view.apply_session_ui(SessionUi::Loaded(vec![AgentMessage::user("fresh")]));

    assert!(
        view.entries
            .iter()
            .all(|entry| !matches!(entry, Entry::User(text) if text == "stale"))
    );
    assert!(view.entries.iter().any(|entry| matches!(
        entry,
        Entry::User(text) if text == "fresh"
    )));
    assert_eq!(view.usage.input_tokens, 0);
    assert!(matches!(view.scroll, ScrollState::Follow));
}

#[test]
fn apply_session_ui_reset_keeps_welcome_only() {
    let mut view = ViewState::new("/work", true);
    view.push_user("old");
    view.apply_session_ui(SessionUi::Reset {
        tool_summary: String::new(),
        setup_notice: None,
    });
    assert_eq!(view.entries.len(), 1);
    assert!(matches!(&view.entries[0], Entry::Help(text) if text == WELCOME_TEXT));
}

#[test]
fn apply_session_ui_reset_shows_setup_notice() {
    let mut view = ViewState::new("/work", true);
    view.apply_session_ui(SessionUi::Reset {
        tool_summary: "tools".to_owned(),
        setup_notice: Some("[Providers]\n  No provider configured".to_owned()),
    });
    assert_eq!(view.entries.len(), 3);
    assert!(matches!(&view.entries[0], Entry::Help(text) if text == WELCOME_TEXT));
    assert!(matches!(&view.entries[2], Entry::Warning(text) if text.contains("[Providers]")));
}

#[test]
fn apply_session_ui_reset_keeps_full_diagnostic_in_history() {
    let mut view = ViewState::new("/work", true);
    let notice = "---\n[Providers]\n  Provider xunfei unavailable".to_owned();
    view.apply_session_ui(SessionUi::Reset {
        tool_summary: String::new(),
        setup_notice: Some(notice.clone()),
    });
    assert!(view.entries.iter().any(|entry| matches!(
        entry,
        Entry::Warning(text) if text == &notice
    )));
}

#[test]
fn apply_session_ui_warning_keeps_history() {
    let mut view = ViewState::new("/work", true);
    view.push_history(vec![AgentMessage::user("seed")]);
    view.apply_session_ui(SessionUi::Warning("Provider first unavailable".to_owned()));
    assert!(matches!(
        view.entries.last(),
        Some(Entry::Warning(text)) if text.contains("Provider first unavailable")
    ));
    assert!(
        view.entries
            .iter()
            .any(|entry| matches!(entry, Entry::User(text) if text == "seed"))
    );
}

#[test]
fn selection_point_from_screen_maps_to_content() {
    let mut view = ViewState::new("/work", true);
    view.history_origin = (2, 3);
    view.viewport = (80, 20);
    view.scroll_offset = 5;
    let point = view.point_from_screen(12, 10).expect("point");
    assert_eq!(point.line, 5 + 7);
    assert_eq!(point.column, 10);
    assert!(view.point_from_screen(1, 10).is_none());
    assert!(view.point_from_screen(2, 3 + 20).is_none());
}

#[test]
fn edge_direction_detects_borders() {
    let mut view = ViewState::new("/work", true);
    view.history_origin = (0, 1);
    view.viewport = (80, 10);
    assert_eq!(view.edge_direction(1), -1);
    assert_eq!(view.edge_direction(5), 0);
    assert_eq!(view.edge_direction(10), 1);
}

#[test]
fn scroll_selection_clamps_to_max() {
    let mut view = ViewState::new("/work", true);
    view.history_max_scroll = 4;
    view.scroll_offset = 4;
    assert!(!view.scroll_selection(1), "at bottom should not move");
    assert!(view.scroll_selection(-1));
    assert_eq!(view.scroll_offset, 3);
    view.scroll_offset = 0;
    assert!(!view.scroll_selection(-1), "at top should not move");
}

#[test]
fn begin_selection_refuses_in_drawer() {
    let mut view = ViewState::new("/work", true);
    view.history_origin = (0, 0);
    view.viewport = (80, 20);
    view.preview_entries = Some(vec![Entry::Assistant("preview".to_owned())]);
    assert!(!view.begin_selection(4, 4));
    assert!(view.selection.is_none());
    view.preview_entries = None;
    assert!(view.begin_selection(4, 4));
    assert!(view.selection.is_some());
}

#[test]
fn last_assistant_text_returns_most_recent() {
    let mut view = ViewState::new("/work", true);
    view.push_info("info");
    assert!(view.last_assistant_text().is_none());
    view.entries.push(Entry::Assistant("first".to_owned()));
    view.entries.push(Entry::Assistant("second".to_owned()));
    assert_eq!(view.last_assistant_text(), Some("second"));
}

#[test]
fn turn_start_writes_turn_index_and_agent_start_resets_it() {
    let mut view = ViewState::new("/work", true);
    view.turn_index = 7;
    view.apply_event(AgentEvent::AgentStart);
    assert_eq!(view.turn_index, 0, "agent start should reset turn index");
    view.apply_event(AgentEvent::TurnStart { index: 3 });
    assert_eq!(view.turn_index, 3, "turn start should write turn index");
    assert_eq!(view.status, "turn 3");
}

#[test]
fn set_running_manages_timer_start_and_stop() {
    let mut view = ViewState::new("/work", true);
    view.set_running(true);
    assert!(view.running);
    let started = view.run_started_at.expect("start instant set");
    view.set_running(true);
    assert_eq!(
        view.run_started_at,
        Some(started),
        "duplicate start must not reset timer"
    );
    view.set_running(false);
    assert!(!view.running);
    assert_eq!(view.run_started_at, None, "stop should clear start instant");
}

#[test]
fn invalidate_history_bumps_revision_and_marks_dirty() {
    let mut view = ViewState::new("/work", true);
    view.dirty = false;
    let before = view.history_revision;
    view.invalidate_history();
    assert_eq!(view.history_revision, before + 1);
    assert!(view.dirty, "invalidation must request a redraw");
}

#[test]
fn history_events_invalidate_but_status_events_do_not() {
    let mut view = ViewState::new("/work", true);
    let before = view.history_revision;
    view.apply_event(AgentEvent::AgentStart);
    assert_eq!(
        view.history_revision, before,
        "status-only event keeps history cache"
    );

    view.apply_event(AgentEvent::MessageUpdate {
        text: "stream".into(),
        thinking: false,
    });
    assert_eq!(
        view.history_revision, before,
        "pending text renders incrementally, not cached"
    );
    let after_pending = view.history_revision;
    view.apply_event(AgentEvent::MessageUpdate {
        text: "reason".into(),
        thinking: true,
    });
    assert!(
        view.history_revision > after_pending,
        "thinking writes cached Entry::Thinking"
    );
    let after_thinking = view.history_revision;
    view.apply_event(AgentEvent::ToolExecutionStart {
        id: "t1".into(),
        name: "read".into(),
        arguments: serde_json::Value::Null,
    });
    assert!(view.history_revision > after_thinking);
}

#[test]
fn push_and_selection_mutators_invalidate_history() {
    let mut view = ViewState::new("/work", true);
    let revision = view.history_revision;
    view.push_user("hello");
    assert!(view.history_revision > revision);
    let revision = view.history_revision;
    view.set_queued(vec!["queued".into()]);
    assert_eq!(
        view.history_revision, revision,
        "queued renders incrementally, not cached"
    );
    let revision = view.history_revision;
    view.set_selection(Some(Selection {
        anchor: SelectionPoint { line: 0, column: 1 },
        focus: SelectionPoint { line: 0, column: 3 },
    }));
    assert!(view.history_revision > revision);
}

#[test]
fn live_elapsed_tool_detection_excludes_replayed_but_includes_shell_tools() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    assert!(!view.has_live_elapsed_tool());
    view.entries.push(Entry::Tool {
        id: "t1".into(),
        name: "read".into(),
        arguments: serde_json::Value::Null,
        output: String::new(),
        is_error: false,
        finished: false,
        started_at: None,
        duration_ms: None,
        expanded: false,
        details: Value::Null,
    });
    assert!(
        !view.has_live_elapsed_tool(),
        "replayed tool with no start time renders no live elapsed"
    );
    let Entry::Tool { started_at, .. } = &mut view.entries[0] else {
        panic!("tool entry expected");
    };
    *started_at = Some(Instant::now());
    assert!(view.has_live_elapsed_tool());
    let Entry::Tool { name, .. } = &mut view.entries[0] else {
        panic!("tool entry expected");
    };
    *name = "bash".into();
    assert!(
        view.has_live_elapsed_tool(),
        "shell tools render live status on card border"
    );
}

#[test]
fn periodic_redraw_tracks_running_notice_and_live_tool() {
    let mut view = ViewState::new("/work", true);
    assert!(!view.needs_periodic_redraw());
    view.set_running(true);
    assert!(view.needs_periodic_redraw());
    view.set_running(false);
    view.set_notice("Copied");
    assert!(view.needs_periodic_redraw());
}

#[test]
fn turn_limit_event_renders_interpolated_numbers() {
    let mut view = ViewState::new("/work", true);
    view.apply_event(AgentEvent::TurnLimitReached {
        turns_executed: 3,
        max_turns: 3,
    });
    let Some(Entry::Error(text)) = view.entries.last() else {
        panic!("expected an error entry");
    };
    assert!(text.contains("Agent stopped after 3 turns (limit 3)."));
    assert!(text.contains("/compact"));
    assert!(
        !text.contains('{'),
        "format placeholders must be interpolated"
    );
}

#[test]
fn failure_events_render_reason_as_error_entries() {
    let mut view = ViewState::new("/work", true);
    view.apply_event(AgentEvent::ContextLimitFailed {
        reason: "context limit reached".into(),
    });
    assert!(
        matches!(view.entries.last(), Some(Entry::Error(text)) if text == "context limit reached")
    );
    view.apply_event(AgentEvent::CompactionFailed {
        reason: "provider error".into(),
    });
    assert!(matches!(view.entries.last(), Some(Entry::Error(text)) if text == "provider error"));
}

#[test]
fn reset_session_clears_input_history() {
    let mut view = ViewState::new("/work", true);
    view.remember("first prompt");
    view.remember("second prompt");
    assert_eq!(view.history.len(), 2);

    view.reset_session();

    assert!(
        view.history.is_empty(),
        "input history must not leak across sessions"
    );
    assert_eq!(view.history_index, 0);
    assert!(view.history_draft.is_none());
}

#[test]
fn history_navigation_with_desynced_index_does_not_panic() {
    let mut view = ViewState::new("/work", true);
    view.remember("only prompt");
    // 人为构造 history_index 与 history.len() 不同步的状态，模拟待定位的
    // panic 路径；防御必须收敛索引而不 panic。
    view.history_index = view.history.len() + 5;

    view.history_prev();
    assert_eq!(view.input_text(), "only prompt");

    // 回到当前新行时恢复暂存草稿（此时为空串），不 panic。
    view.history_next();
    assert_eq!(view.input_text(), "");
}
