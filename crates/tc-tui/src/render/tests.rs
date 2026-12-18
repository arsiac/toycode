use std::time::Duration;

use super::*;
use crate::ModelUi;
use crate::ResumeUi;

#[test]
fn info_block_renders_contiguous_lines() {
    let mut view = ViewState::new("/work", true);
    view.push_info_block("---\n[Tools]\n  enabled:  bash, edit");
    let rendered = build_lines(&view, 80);
    let texts: Vec<String> = rendered.iter().map(|line| line.to_string()).collect();
    let tools = texts
        .iter()
        .position(|text| text.contains("[Tools]"))
        .unwrap();
    let enabled = texts
        .iter()
        .position(|text| text.contains("enabled:"))
        .unwrap();
    assert_eq!(enabled, tools + 1, "info block lines must be contiguous");
}

#[test]
fn warning_block_uses_orange_style() {
    let mut view = ViewState::new("/work", true);
    view.push_warning_block("---\n[Providers]\n  No models available.");
    let rendered = build_lines(&view, 80);
    let warning = rendered
        .iter()
        .find(|line| line.to_string().contains("[Providers]"))
        .expect("warning line rendered");
    let color = warning
        .spans
        .first()
        .and_then(|span| span.style.fg)
        .expect("warning line has foreground color");
    assert_eq!(color, Color::Rgb(255, 165, 0));
}

#[test]
fn editor_has_no_side_borders_or_title() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
    let mut view = ViewState::new("/work", true);
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    let buffer = terminal.backend().buffer();
    for y in 0..buffer.area.height {
        let line: String = (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect();
        assert!(!line.contains("input"), "title leaked: {line}");
        assert!(!line.contains('│'), "side border leaked: {line}");
    }
}

#[test]
fn draw_hides_scrollbar_when_content_fits() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(20, 12)).unwrap();
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.push_user("short");
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    let buffer = terminal.backend().buffer();
    let has_bar = (0..buffer.area.height).any(|y| {
        (0..buffer.area.width).any(|x| {
            let symbol = buffer[(x, y)].symbol();
            symbol == "█" || symbol == "░"
        })
    });
    assert!(!has_bar);
}

#[test]
fn draw_writes_back_viewport_without_scrollbar() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(20, 14)).unwrap();
    let mut view = ViewState::new("/work", true);
    for i in 0..20 {
        view.entries.push(Entry::Assistant(format!("line {i}")));
    }
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    assert!(view.viewport.1 > 1);
    assert!(view.history_max_scroll > 0);

    let buffer = terminal.backend().buffer();
    let last_col = buffer.area.width - 1;
    let bar: Vec<&str> = (0..buffer.area.height)
        .map(|y| buffer[(last_col, y)].symbol())
        .collect();
    assert!(!bar.contains(&"█"));
    assert!(!bar.contains(&"░"));
}

#[test]
fn draw_switches_fixed_to_follow_at_bottom() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(20, 6)).unwrap();
    let mut view = ViewState::new("/work", true);
    for i in 0..20 {
        view.entries.push(Entry::Assistant(format!("line {i}")));
    }
    view.scroll = ScrollState::Fixed(usize::MAX);
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    assert!(matches!(view.scroll, ScrollState::Follow));
}

#[test]
fn editor_renders_multiline_input() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
    let mut view = ViewState::new("/work", true);
    view.set_input("aaa\nbbb");
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    let buffer = terminal.backend().buffer();
    let rows: Vec<String> = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        })
        .collect();
    assert!(rows.iter().any(|row| row.contains("aaa")));
    assert!(!rows.iter().any(|row| row.contains("> aaa")));
    assert!(rows.iter().any(|row| row.contains("bbb")));
}

#[test]
fn queued_messages_render_in_transcript() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
    let mut view = ViewState::new("/work", true);
    view.push_user("hello");
    view.set_queued(vec!["queued one".to_owned(), "queued two".to_owned()]);
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    let buffer = terminal.backend().buffer();
    let rows: Vec<String> = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        })
        .collect();
    assert!(rows.iter().any(|row| row.contains("[queued 1] queued one")));
    assert!(rows.iter().any(|row| row.contains("[queued 2] queued two")));
}

#[test]
fn completion_renders_selected_item_in_scrolled_window() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(80, 14)).unwrap();
    let mut view = ViewState::new("/work", true);
    view.suggestions = (0..7).map(|i| format!("/cmd{i}")).collect();
    view.completion_open = true;
    view.suggestion_index = 6;
    view.completion_offset = 2;
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    let buffer = terminal.backend().buffer();
    let rows: Vec<String> = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        })
        .collect();
    assert!(
        rows.iter().any(|row| row.contains("→ /cmd6")),
        "selected item should be within the window: {rows:?}"
    );
    assert!(!rows.iter().any(|row| row.contains("/cmd1")));
}

#[test]
fn completion_renders_command_description() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(80, 14)).unwrap();
    let mut view = ViewState::new("/work", true);
    view.suggestions = vec!["/plan".to_owned()];
    view.completion_open = true;
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    let buffer = terminal.backend().buffer();
    let rows: Vec<String> = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        })
        .collect();
    assert!(
        rows.iter()
            .any(|row| row.contains("/plan") && row.contains("Toggle read-only plan mode")),
        "command name and description should be visible: {rows:?}"
    );
}

#[test]
fn completion_truncates_description_to_window_width() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(30, 14)).unwrap();
    let mut view = ViewState::new("/work", true);
    view.suggestions = vec!["/plan".to_owned()];
    view.completion_open = true;
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    let buffer = terminal.backend().buffer();
    let rows: Vec<String> = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        })
        .collect();
    assert!(
        rows.iter()
            .any(|row| row.contains("/plan") && row.contains("Toggle read-only")),
        "command name and description head should be visible: {rows:?}"
    );
    assert!(
        !rows.iter().any(|row| row.contains("plan mode")),
        "description tail should be truncated, not wrapped: {rows:?}"
    );
}

#[test]
fn notice_renders_in_status_strip_not_transcript() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
    let mut view = ViewState::new("/work", true);
    view.push_user("hello");
    view.set_notice("Input cleared");
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    let buffer = terminal.backend().buffer();
    let rows: Vec<String> = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        })
        .collect();
    let notice_row = rows
        .iter()
        .position(|row| row.contains("Input cleared"))
        .expect("notice row");
    let user_row = rows
        .iter()
        .position(|row| row.contains("hello"))
        .expect("user row");
    assert!(notice_row > user_row);
    assert!(
        view.entries
            .iter()
            .all(|entry| !matches!(entry, Entry::Info(text) if text == "Input cleared"))
    );
}

#[test]
fn user_message_padding_uses_display_width() {
    let mut view = ViewState::new("/work", true);
    view.push_user("你好");
    let lines = build_lines(&view, 20);
    let line = lines
        .iter()
        .find(|line| format!("{line:?}").contains("你好"))
        .expect("user message line");
    assert_eq!(Span::raw(&*line.spans[0].content).width(), 20);
}

#[test]
fn entries_separated_by_blank_line() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries.push(Entry::Assistant("first".to_owned()));
    view.entries.push(Entry::Assistant("second".to_owned()));
    let lines = build_lines(&view, 40);
    let first = lines
        .iter()
        .position(|line| format!("{line:?}").contains("first"))
        .unwrap();
    let second = lines
        .iter()
        .position(|line| format!("{line:?}").contains("second"))
        .unwrap();
    assert_eq!(second, first + 2);
    let separator: String = lines[first + 1]
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(separator.is_empty());
}

#[test]
fn assistant_text_has_left_indent() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries.push(Entry::Assistant("hello".to_owned()));
    let lines = build_lines(&view, 40);
    assert_eq!(line_text(&lines[0]), "  hello");
}

#[test]
fn tool_output_has_full_width_block_background() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries.push(Entry::Tool {
        id: "t1".to_owned(),
        name: "bash".to_owned(),
        arguments: serde_json::json!({ "command": "echo hi" }),
        output: "line1\nline2".to_owned(),
        is_error: false,
        finished: true,
        started_at: None,
        duration_ms: Some(100),
        expanded: true,
        details: Value::Null,
    });
    let lines = build_lines(&view, 20);
    let output_lines: Vec<_> = lines
        .iter()
        .filter(|line| {
            let text = format!("{line:?}");
            text.contains("line1") || text.contains("line2")
        })
        .collect();
    assert_eq!(output_lines.len(), 2);
    for line in output_lines {
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(display_width(&text), 20);
        assert!(
            line.spans
                .iter()
                .all(|span| span.style.bg == Some(Color::Rgb(52, 45, 35)))
        );
    }
}

#[test]
fn user_and_tool_blocks_use_full_width_background() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.push_user("今天呢");
    let lines = build_lines(&view, 20);
    let first: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
    let last: String = lines
        .last()
        .unwrap()
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert!(first.trim().is_empty(), "user block needs top padding");
    assert!(last.trim().is_empty(), "user block needs bottom padding");
    assert!(lines[0].spans[0].style.bg.is_some());
    assert!(lines.last().unwrap().spans[0].style.bg.is_some());

    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries.push(Entry::Tool {
        id: "t1".to_owned(),
        name: "bash".to_owned(),
        arguments: serde_json::json!({ "command": "echo hi" }),
        output: "hello".to_owned(),
        is_error: false,
        finished: true,
        started_at: None,
        duration_ms: Some(100),
        expanded: true,
        details: Value::Null,
    });
    let lines = build_lines(&view, 20);
    let padding = line_text(&lines[0]);
    assert!(padding.trim().is_empty(), "tool block needs top padding");
    assert!(
        lines[0]
            .spans
            .iter()
            .all(|span| span.style.bg == Some(Color::Rgb(52, 45, 35)))
    );
    let header = lines
        .iter()
        .map(line_text)
        .find(|text| text.contains("bash"))
        .expect("tool header should show name");
    let last = line_text(lines.last().unwrap());
    assert!(header.contains("bash"));
    assert!(last.contains("100ms"), "tool footer should show status");
    assert!(
        lines
            .iter()
            .all(|line| line.spans.iter().all(|span| span.style.bg.is_some()))
    );
}

#[test]
fn wrapped_command_lines_have_full_width_background() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries.push(Entry::Tool {
        id: "t1".to_owned(),
        name: "bash".to_owned(),
        arguments: serde_json::json!({ "command": "a".repeat(100) }),
        output: "hello".to_owned(),
        is_error: false,
        finished: true,
        started_at: None,
        duration_ms: Some(100),
        expanded: true,
        details: Value::Null,
    });
    let width = 30;
    let lines = build_lines(&view, width);
    let mut filled = 0;
    for line in &lines {
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        if text.contains('a') {
            filled += 1;
            assert_eq!(Span::raw(&text).width(), width, "not full width: {text:?}");
            assert!(
                line.spans
                    .iter()
                    .all(|span| span.style.bg == Some(Color::Rgb(52, 45, 35)))
            );
        }
    }
    assert!(filled >= 2, "long command should wrap into several lines");
}

#[test]
fn blocks_cover_full_width_including_last_column() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.push_user("今天呢");
    view.entries.push(Entry::Tool {
        id: "t1".to_owned(),
        name: "bash".to_owned(),
        arguments: serde_json::json!({ "command": "echo hi" }),
        output: "hello".to_owned(),
        is_error: false,
        finished: true,
        started_at: None,
        duration_ms: Some(100),
        expanded: true,
        details: Value::Null,
    });
    let lines = build_lines(&view, 60);
    let user = lines
        .iter()
        .find(|line| format!("{line:?}").contains("今天呢"))
        .expect("user line");
    let command = lines
        .iter()
        .find(|line| format!("{line:?}").contains("echo hi"))
        .expect("command line");
    for line in [user, command] {
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(display_width(&text), 60);
    }
    assert!(user.spans.iter().all(|span| span.style.bg.is_some()));
    assert!(
        command
            .spans
            .iter()
            .all(|span| span.style.bg == Some(Color::Rgb(52, 45, 35)))
    );
}

#[test]
fn footer_shows_context_and_provider() {
    let mut view = ViewState::new("~/Sources/toycode", true);
    view.footer = crate::FooterInfo {
        context_window: 400_000,
        context_tokens: 1600,
        provider: "agnes".into(),
        model: "agnes-3.0-flash".into(),
        reasoning: true,
        reasoning_effort: Some("high".into()),
        branch: "master".into(),
    };
    let lines = build_footer(&view, 120);
    let text = lines
        .iter()
        .map(|line| format!("{line:?}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("master"));
    assert!(text.contains("400k"));
    assert!(text.contains("(agnes)"));
    assert!(text.contains("high"));
    assert!(!text.contains("off"));
}

#[test]
fn footer_shows_off_when_reasoning_disabled() {
    let mut view = ViewState::new("/work", true);
    view.footer = crate::FooterInfo {
        provider: "xunfei".into(),
        model: "spark-x2.6".into(),
        reasoning: false,
        ..crate::FooterInfo::default()
    };
    let lines = build_footer(&view, 120);
    let text = lines
        .iter()
        .map(|line| format!("{line:?}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("off"));
}

#[test]
fn thinking_renders_content_by_default() {
    use tc_core::AgentEvent;

    let mut view = ViewState::new("/work", true);
    view.apply_event(AgentEvent::MessageUpdate {
        text: "secret reasoning".into(),
        thinking: true,
    });
    let text = build_lines(&view, 80)
        .iter()
        .map(|line| format!("{line:?}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("secret reasoning"));
    assert!(!text.contains("Thinking..."));
}

#[test]
fn user_message_is_full_width_background_block() {
    let mut view = ViewState::new("/work", true);
    view.push_user("hello");
    let lines = build_lines(&view, 20);
    let line = lines
        .iter()
        .find(|line| format!("{line:?}").contains("hello"))
        .expect("user message line");
    let span = &line.spans[0];
    assert_eq!(span.content.chars().count(), 20);
    assert_eq!(span.style.bg, Some(Color::Rgb(44, 50, 62)));
    assert_eq!(span.style.fg, Some(Color::Rgb(245, 245, 255)));
}

#[test]
fn bash_card_renders_name_and_command_on_block() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries.push(Entry::Tool {
        id: "t1".to_owned(),
        name: "bash".to_owned(),
        arguments: serde_json::json!({ "command": "echo hello" }),
        output: "hello".to_owned(),
        is_error: false,
        finished: true,
        started_at: None,
        duration_ms: Some(100),
        expanded: true,
        details: Value::Null,
    });
    let lines = build_lines(&view, 40);
    let rendered = lines
        .iter()
        .map(|line| format!("{line:?}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("bash"), "tool name should be in header");
    assert!(!rendered.contains('╭'), "tool card should have no border");
    assert!(
        !rendered.contains("Took"),
        "timing should not use Took prefix"
    );
    assert!(
        rendered.contains("100ms"),
        "duration should sit on footer line"
    );
    let title = lines
        .iter()
        .find(|line| line_text(line).contains("bash"))
        .expect("tool header");
    let bash = title
        .spans
        .iter()
        .find(|span| span.content == "bash")
        .expect("tool name span");
    assert_eq!(bash.style.fg, Some(Color::Rgb(0xE5, 0xA0, 0x3C)));
    let command = lines
        .iter()
        .find(|line| format!("{line:?}").contains("echo hello"))
        .expect("command line");
    let cmd = command
        .spans
        .iter()
        .find(|span| span.content.contains("echo hello"))
        .expect("command span");
    assert_eq!(cmd.style.fg, Some(Color::Rgb(0xD8, 0xE2, 0xEC)));
}

#[test]
fn tool_summaries_follow_builtin_formats() {
    let render = |name: &str, arguments: Value| {
        let mut view = ViewState::new("/work", true);
        view.entries.clear();
        view.entries.push(Entry::Tool {
            id: "t1".to_owned(),
            name: name.to_owned(),
            arguments,
            output: String::new(),
            is_error: true,
            finished: true,
            started_at: None,
            duration_ms: None,
            expanded: false,
            details: Value::Null,
        });
        build_lines(&view, 80)
            .iter()
            .map(line_text)
            .collect::<Vec<_>>()
            .join("\n")
    };
    let read = render(
        "read",
        serde_json::json!({"path": "a.rs", "offset": 1, "limit": 3}),
    );
    assert!(read.contains("a.rs:1-3"), "read summary: {read}");
    let bash = render(
        "bash",
        serde_json::json!({"command": "cargo test", "timeout": 30}),
    );
    assert!(
        bash.contains("$ cargo test (timeout 30s)"),
        "bash summary: {bash}"
    );
    let powershell = render(
        "powershell",
        serde_json::json!({"command": "Get-ChildItem"}),
    );
    assert!(
        powershell.contains("$ Get-ChildItem"),
        "powershell summary: {powershell}"
    );
}

#[test]
fn running_tool_previews_output_and_reports_hidden_lines() {
    use tc_core::{AgentEvent, ToolResult};

    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.apply_event(AgentEvent::ToolExecutionStart {
        id: "t1".into(),
        name: "read".into(),
        arguments: serde_json::json!({ "path": "a.rs" }),
    });
    let output = (0..15)
        .map(|index| format!("line {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    view.apply_event(AgentEvent::ToolExecutionUpdate {
        id: "t1".into(),
        name: "read".into(),
        output: output.clone(),
    });
    let running = build_lines(&view, 80)
        .iter()
        .map(|line| format!("{line:?}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(running.contains("more lines"));
    assert!(running.contains("running"));
    assert!(running.contains("a.rs"));

    view.apply_event(AgentEvent::ToolExecutionEnd {
        id: "t1".into(),
        name: "read".into(),
        result: ToolResult::ok(output),
    });
    let finished = build_lines(&view, 80);
    assert!(finished.len() > 1, "completed tool keeps its card");
    let title = finished
        .iter()
        .map(line_text)
        .find(|text| text.contains("read"))
        .expect("read header");
    assert!(!title.contains('╭'), "tool card should have no border");
    let bottom = line_text(finished.last().unwrap());
    assert!(bottom.contains("ms"), "bottom status: {bottom}");
    assert!(!bottom.contains("running"));
}

#[test]
fn error_appears_once_in_transcript() {
    let mut view = ViewState::new("/work", true);
    view.push_error("provider unreachable");
    let count = build_lines(&view, 80)
        .iter()
        .filter(|line| format!("{line:?}").contains("provider unreachable"))
        .count();
    assert_eq!(count, 1);
}

#[test]
fn compact_arguments_limits_fields() {
    let args = serde_json::json!({"path": "a.rs", "flag": true, "extra": 1, "more": 2});
    let text = compact_arguments(&args);
    assert_eq!(text.split_whitespace().count(), 3);
    assert!(text.contains("flag="));
}

#[test]
fn selection_text_extracts_range_including_cjk() {
    let mut view = ViewState::new("/work", true);
    view.viewport = (80, 20);
    view.entries.clear();
    view.entries
        .push(Entry::Assistant("hello 你好 world".to_owned()));
    let lines = build_lines(&view, 80);
    let text = line_text(&lines[0]);
    let start_col = display_width(&text[..column_to_char_index(&text, 2)]) as u16;
    let end_col = display_width(&text[..column_to_char_index(&text, 11)]) as u16;
    view.selection = Some(Selection {
        anchor: SelectionPoint {
            line: 0,
            column: start_col,
        },
        focus: SelectionPoint {
            line: 0,
            column: end_col,
        },
    });
    let selected = selection_text(&view).expect("selection text");
    assert!(
        selected.contains("你好"),
        "selection should contain CJK: {selected}"
    );
}

#[test]
fn selection_text_returns_none_without_selection() {
    let view = ViewState::new("/work", true);
    assert!(selection_text(&view).is_none());
}

#[test]
fn highlight_selection_applies_reversed() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries.push(Entry::Assistant("abcdef".to_owned()));
    let mut lines = build_lines(&view, 80);
    // 助手行带两个空格前缀，列 4..6 对应文本 "cd"。
    let selection = Selection {
        anchor: SelectionPoint { line: 0, column: 4 },
        focus: SelectionPoint { line: 0, column: 6 },
    };
    highlight_selection(&mut lines, selection);
    let reversed: String = lines[0]
        .spans
        .iter()
        .filter(|span| span.style.add_modifier(Modifier::REVERSED) == span.style)
        .map(|span| span.content.as_ref())
        .collect();
    assert_eq!(reversed, "cd", "selection range should be reversed");
}

#[test]
fn word_selection_at_picks_word() {
    let mut view = ViewState::new("/work", true);
    view.viewport = (80, 20);
    view.entries.clear();
    view.entries
        .push(Entry::Assistant("hello world".to_owned()));
    let selection = word_selection_at(&view, SelectionPoint { line: 0, column: 2 }).expect("word");
    let lines = build_lines(&view, 80);
    let text = line_text(&lines[0]);
    let from = column_to_char_index(&text, selection.anchor.column);
    let to = column_to_char_index(&text, selection.focus.column);
    assert_eq!(&text[from..to], "hello");
}

#[test]
fn truncate_display_width_respects_cjk_width() {
    assert_eq!(truncate_display_width("你好世界", 4), "你好");
    assert_eq!(truncate_display_width("ab你好", 3), "ab");
    assert_eq!(display_width("你好"), 4);
    assert_eq!(truncate_display_width("こんにちは", 4), "こん");
    assert_eq!(truncate_display_width("안녕하세요", 4), "안녕");
    assert_eq!(display_width("こんにちは"), 10);
    assert_eq!(display_width("안녕하세요"), 10);
}

#[test]
fn long_input_expands_editor_height() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(40, 20)).unwrap();
    let mut view = ViewState::new("/work", true);
    view.set_input(&"a".repeat(200));
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    let buffer = terminal.backend().buffer();
    let input_rows = (0..buffer.area.height)
        .filter(|&y| (0..buffer.area.width).any(|x| buffer[(x, y)].symbol() == "a"))
        .count();
    assert!(
        input_rows >= 3,
        "long line should wrap, actual rows: {input_rows}"
    );
}

#[test]
fn resume_panel_sits_inside_history_and_keeps_editor() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    let mut view = ViewState::new("/work", true);
    view.apply_resume_ui(ResumeUi::Open {
        sessions: vec![
            crate::SessionPreviewInfo {
                id: "old".to_owned(),
                last_activity_ms: 1000,
                message_count: 2,
                tool_count: 1,
            },
            crate::SessionPreviewInfo {
                id: "new".to_owned(),
                last_activity_ms: 2000,
                message_count: 4,
                tool_count: 3,
            },
        ],
        status: String::new(),
    });
    view.apply_resume_ui(ResumeUi::Preview {
        messages: vec![
            tc_core::AgentMessage::user("new question"),
            tc_core::AgentMessage::user("assistant answer"),
        ],
    });
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    let buffer = terminal.backend().buffer();
    let text: String = (0..buffer.area.height)
        .flat_map(|y| (0..buffer.area.width).map(move |x| buffer[(x, y)].symbol().to_owned()))
        .collect();
    assert!(text.contains("Sessions"), "right session drawer is missing");
    assert!(
        text.contains("new question"),
        "left side should render the selected session history"
    );
    assert!(
        text.contains("assistant answer"),
        "history should be fully rendered in normal style"
    );
    assert!(text.contains("Enter resume"), "action hint is missing");
    assert!(text.contains("/work"), "footer should remain visible");
    assert!(
        text.contains("▌"),
        "selected row should have a persistent highlight"
    );
    assert!(text.contains("╭"), "drawer should have a rounded border");
    assert!(
        text.contains("4 messages") && text.contains("3 tools"),
        "session items should show stats on two lines"
    );
    let old_bg = Color::Rgb(24, 28, 42);
    let has_old_bg = (0..buffer.area.height)
        .any(|y| (0..buffer.area.width).any(|x| buffer[(x, y)].bg == old_bg));
    assert!(!has_old_bg, "drawer should not use a dark blue background");
    let has_selected_style = (0..buffer.area.height).any(|y| {
        (0..buffer.area.width).any(|x| {
            let cell = &buffer[(x, y)];
            cell.bg == PICKER_SELECTED_BG && cell.fg == PICKER_SELECTED_FG
        })
    });
    assert!(
        has_selected_style,
        "selected row should use green text on a dark green background"
    );
}

#[test]
fn resume_panel_fits_narrow_terminal() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(40, 14)).unwrap();
    let mut view = ViewState::new("/work", true);
    view.apply_resume_ui(ResumeUi::Open {
        sessions: vec![],
        status: "0 loaded".to_owned(),
    });
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    let buffer = terminal.backend().buffer();
    let text: String = (0..buffer.area.height)
        .flat_map(|y| (0..buffer.area.width).map(move |x| buffer[(x, y)].symbol().to_owned()))
        .collect();
    assert!(text.contains("Sessions"));
    assert!(text.contains("No sessions"));
    assert!(text.contains("/work"));
}

#[test]
fn model_selector_uses_picker_style() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(90, 30)).unwrap();
    let mut view = ViewState::new("/work", true);
    view.apply_model_ui(ModelUi::Open {
        choices: vec![
            crate::ModelChoiceInfo {
                provider: "local".to_owned(),
                provider_name: Some("Local Provider".to_owned()),
                id: "alpha".to_owned(),
                default: false,
                current: true,
            },
            crate::ModelChoiceInfo {
                provider: "cloud".to_owned(),
                provider_name: Some("Cloud".to_owned()),
                id: "beta".to_owned(),
                default: true,
                current: false,
            },
        ],
        search: String::new(),
        status: String::new(),
    });
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    let buffer = terminal.backend().buffer();
    let text: String = (0..buffer.area.height)
        .flat_map(|y| (0..buffer.area.width).map(move |x| buffer[(x, y)].symbol().to_owned()))
        .collect();
    assert!(text.contains("Select model"));
    assert!(
        text.contains("─ Select model ─"),
        "selector title should sit inside the top rule"
    );
    assert!(
        !text.contains("╭") && !text.contains("╰") && !text.contains("│"),
        "selector should not draw side borders"
    );
    // 搜索框复用聊天输入框：默认光标为反向显示的块，可左右移动。
    let has_cursor = (0..buffer.area.height).any(|y| {
        (0..buffer.area.width).any(|x| buffer[(x, y)].modifier.contains(Modifier::REVERSED))
    });
    assert!(has_cursor, "search line should show the input cursor");
    assert!(
        text.contains("> * alpha"),
        "selected row should have a cursor and check"
    );
    let search_row = (0..buffer.area.height)
        .find(|&y| (0..buffer.area.width).any(|x| buffer[(x, y)].symbol() == ">"));
    let first_item_row = (0..buffer.area.height).find(|&y| {
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>()
            .contains("alpha")
    });
    assert!(
        search_row.is_some_and(|search| first_item_row.is_some_and(|item| item == search + 2)),
        "one blank line should separate the search box and the list"
    );
    assert!(
        text.contains("alpha [Local Provider]"),
        "model and provider should share one line"
    );
    assert!(
        text.contains("* alpha"),
        "current model check should sit before the model name"
    );
    assert!(
        !text.contains("current") && !text.contains("default"),
        "current/default labels should not be rendered"
    );
    let has_selected_style = (0..buffer.area.height).any(|y| {
        (0..buffer.area.width).any(|x| {
            let cell = &buffer[(x, y)];
            cell.bg == PICKER_SELECTED_BG && cell.fg == PICKER_SELECTED_FG
        })
    });
    assert!(
        has_selected_style,
        "selected row should use green text on a dark green background"
    );

    let help_row = (0..buffer.area.height)
        .find(|&y| (0..buffer.area.width).any(|x| buffer[(x, y)].symbol() == "↑"));
    let bottom_border = (0..buffer.area.height)
        .find(|&y| (0..buffer.area.width).all(|x| buffer[(x, y)].symbol() == "─"));
    assert!(
        help_row.is_some_and(|help| bottom_border.is_some_and(|bottom| help + 1 == bottom)),
        "shortcut hint should sit on the line above the popup bottom border"
    );
}

#[test]
fn model_selector_status_wraps_fully_in_orange() {
    use ratatui::{Terminal, backend::TestBackend};

    let status = "Could not refresh xunfei (env file /home/emii/Sources/toycode/.dev/config/xunfei2.env is missing or unreadable (expected variable XUNFEI_API_KEY)); showing cached models.";
    let mut terminal = Terminal::new(TestBackend::new(90, 30)).unwrap();
    let mut view = ViewState::new("/work", true);
    let choices = (0..40)
        .map(|index| crate::ModelChoiceInfo {
            provider: "local".to_owned(),
            provider_name: Some("Local".to_owned()),
            id: format!("model-{index:02}"),
            default: false,
            current: index == 0,
        })
        .collect();
    view.apply_model_ui(ModelUi::Open {
        choices,
        search: String::new(),
        status: status.to_owned(),
    });
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    let buffer = terminal.backend().buffer();
    let rendered: String = (0..buffer.area.height)
        .flat_map(|y| (0..buffer.area.width).map(move |x| buffer[(x, y)].symbol().to_owned()))
        .collect();
    assert!(
        rendered.contains("Could not refresh xunfei"),
        "status start should be visible"
    );
    assert!(
        rendered.contains("cached models."),
        "status end should be visible"
    );
    let rows: Vec<String> = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().to_owned())
                .collect()
        })
        .collect();
    let status_end = rows
        .iter()
        .position(|row| row.contains("cached models."))
        .expect("status end row");
    let separator = rows[status_end + 1].trim().trim_matches('│').trim();
    assert!(
        separator.is_empty(),
        "status and candidates should be separated by a blank row"
    );
    let orange = (0..buffer.area.height)
        .any(|y| (0..buffer.area.width).any(|x| buffer[(x, y)].fg == Color::Rgb(255, 165, 0)));
    assert!(orange, "status lines should use orange");
}

#[test]
fn tune_hint_renders_at_popup_bottom() {
    use ratatui::{Terminal, backend::TestBackend};

    use crate::{TuneFieldInfo, TuneFieldKind, TuneUi};

    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let mut view = ViewState::new("/work", true);
    let field = |kind: TuneFieldKind, label: &str, value: &str| TuneFieldInfo {
        kind,
        label: label.to_owned(),
        value: value.to_owned(),
        source: "inherited".to_owned(),
    };
    view.apply_tune_ui(TuneUi::Open {
        model: "p/m".to_owned(),
        fields: vec![
            field(TuneFieldKind::ContextWindow, "context_window", "128000"),
            field(TuneFieldKind::MaxTokens, "max_tokens", "16384"),
            field(TuneFieldKind::Reasoning, "reasoning", "true"),
            field(
                TuneFieldKind::ReasoningEffort,
                "reasoning_effort",
                "(inherit)",
            ),
            TuneFieldInfo {
                kind: TuneFieldKind::Reset,
                label: "reset to defaults".to_owned(),
                value: String::new(),
                source: String::new(),
            },
        ],
    });
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    let buffer = terminal.backend().buffer();
    let hint_rows: Vec<u16> = (0..buffer.area.height)
        .filter(|&y| {
            let row: String = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect();
            row.contains("up/down select")
        })
        .collect();
    assert_eq!(hint_rows.len(), 1, "hint should occupy one row");
    let bottom = (0..buffer.area.height)
        .find(|&y| (0..buffer.area.width).all(|x| buffer[(x, y)].symbol() == "─"))
        .expect("panel bottom rule");
    assert_eq!(hint_rows[0], bottom - 1, "hint must sit on last inner row");
}

#[test]
fn running_title_shows_spinner_turn_and_elapsed() {
    let mut view = ViewState::new("/work", true);
    view.set_running(true);
    view.turn_index = 3;
    view.run_started_at = Some(Instant::now() - Duration::from_millis(12_300));
    let text = running_title(&view, 40).to_string();
    let frames = ["|", "/", "-", "\\"];
    assert!(
        frames.iter().any(|frame| text.contains(frame)),
        "spinner: {text}"
    );
    assert!(text.contains("turn 3"), "turn index: {text}");
    assert!(text.contains("12.3s"), "elapsed seconds: {text}");
}

#[test]
fn running_title_has_padding_and_fills_border() {
    let mut view = ViewState::new("/work", true);
    view.set_running(true);
    view.turn_index = 11;
    view.run_started_at = Some(Instant::now() - Duration::from_millis(99_100));
    let text = running_title(&view, 40).to_string();
    assert!(
        text.starts_with("── "),
        "leading bars before indicator: {text}"
    );
    assert!(
        text.contains(" turn 11 99.1s ─"),
        "padding around content: {text}"
    );
    assert_eq!(
        display_width(&text),
        40,
        "title must fill border width: {text}"
    );
}

#[test]
fn running_title_is_empty_when_idle() {
    let mut view = ViewState::new("/work", true);
    view.status = "idle".to_owned();
    assert_eq!(
        running_title(&view, 40).to_string(),
        "",
        "idle title must be empty"
    );
}

#[test]
fn running_title_spinner_cycles_all_frames() {
    let mut view = ViewState::new("/work", true);
    view.set_running(true);
    let expected = ["|", "/", "-", "\\"];
    for (index, frame) in expected.iter().enumerate() {
        let elapsed = (index * 100 + 10) as u64;
        view.run_started_at = Some(Instant::now() - Duration::from_millis(elapsed));
        let line = running_title(&view, 40);
        assert_eq!(
            line.spans[1].content.as_ref(),
            *frame,
            "frame at {elapsed}ms"
        );
    }
}

#[test]
fn draw_embeds_indicator_in_editor_top_border() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
    let mut view = ViewState::new("/work", true);
    view.set_running(true);
    view.turn_index = 2;
    view.status = "working".to_owned();
    view.run_started_at = Some(Instant::now() - Duration::from_millis(1_200));
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    let buffer = terminal.backend().buffer();
    let row_text = |y: u16| -> String {
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect()
    };
    let border_row = (0..buffer.area.height)
        .find(|&y| row_text(y).contains("turn 2"))
        .expect("indicator on editor top border");
    let border = row_text(border_row);
    assert!(
        border.chars().filter(|c| *c == '─').count() > 40,
        "indicator must sit on the border line: {border}"
    );
    let frames = ["|", "/", "-", "\\"];
    assert!(
        border.starts_with("── "),
        "leading bars on border: {border}"
    );
    let after_leading: String = border.chars().skip(3).collect();
    assert!(
        frames.iter().any(|frame| after_leading.starts_with(frame)),
        "spinner should follow leading bars: {border}"
    );
    assert!(
        border.ends_with('─'),
        "trailing bars to border end: {border}"
    );
    let status_row = row_text(border_row.saturating_sub(1));
    assert!(
        !status_row.contains("turn"),
        "status row must not repeat turn: {status_row}"
    );
}

#[test]
fn draw_idle_keeps_status_and_border_clean() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
    let mut view = ViewState::new("/work", true);
    view.status = "idle".to_owned();
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    let buffer = terminal.backend().buffer();
    let rows: Vec<String> = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        })
        .collect();
    let status_row = rows
        .iter()
        .position(|row| row.contains("idle"))
        .expect("idle status row");
    let border = rows.get(status_row + 1).expect("editor top border");
    assert!(
        border.chars().all(|c| c == '─'),
        "idle border must be a plain horizontal line: {border}"
    );
}

fn reversed_text(lines: &[Line<'static>]) -> String {
    lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .filter(|span| span.style.add_modifier.contains(Modifier::REVERSED))
        .map(|span| span.content.to_string())
        .collect()
}

#[test]
fn history_cache_reuses_lines_on_cursor_and_scroll() {
    use ratatui::{Terminal, backend::TestBackend};
    use ratatui_textarea::CursorMove;

    let mut terminal = Terminal::new(TestBackend::new(60, 10)).unwrap();
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    for i in 0..40 {
        view.entries.push(Entry::Assistant(format!("line {i}")));
    }
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    let revision = view.history_revision;
    let cached = view.history_cache.lines.as_ptr();

    view.set_input("abcd");
    view.textarea.move_cursor(CursorMove::Head);
    view.scroll_history(3);
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();

    assert_eq!(
        view.history_revision, revision,
        "cursor/scroll must not rebuild"
    );
    assert_eq!(
        view.history_cache.lines.as_ptr(),
        cached,
        "cached lines must be reused"
    );
    assert!(view.scroll_offset > 0, "scroll offset should have changed");
}

#[test]
fn selection_change_rebuilds_cached_highlight() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(40, 8)).unwrap();
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries.push(Entry::Assistant("abcdef".to_owned()));

    view.set_selection(Some(Selection {
        anchor: SelectionPoint { line: 0, column: 4 },
        focus: SelectionPoint { line: 0, column: 6 },
    }));
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    assert_eq!(reversed_text(&view.history_cache.lines), "cd");
    let revision = view.history_revision;

    view.set_selection(Some(Selection {
        anchor: SelectionPoint { line: 0, column: 6 },
        focus: SelectionPoint { line: 0, column: 8 },
    }));
    assert!(view.history_revision > revision);
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    assert_eq!(reversed_text(&view.history_cache.lines), "ef");
}

#[test]
fn draw_uses_visible_window_without_double_scroll() {
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    for i in 0..30 {
        view.entries.push(Entry::Assistant(format!("line {i}")));
    }
    view.scroll = ScrollState::Fixed(10);
    terminal.draw(|frame| draw(frame, &mut view)).unwrap();
    assert_eq!(view.scroll_offset, 10);

    let buffer = terminal.backend().buffer();
    let top: String = (0..buffer.area.width)
        .map(|x| buffer[(x, 0)].symbol().to_owned())
        .collect();
    assert!(
        top.contains("line 5"),
        "top row should be the line at offset 10: {top}"
    );
    assert!(
        !top.contains("line 0"),
        "offset must not be applied twice: {top}"
    );
}

#[test]
#[ignore = "manual performance baseline; run with --ignored --nocapture"]
fn benchmark_cache_hit_vs_forced_rebuild() {
    use ratatui::{Terminal, backend::TestBackend};
    use std::time::Instant;

    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    for i in 0..500 {
        view.entries
            .push(Entry::Assistant(format!("line {i} with some wide text")));
    }

    let mut measure = |view: &mut ViewState, force: bool| {
        let start = Instant::now();
        for _ in 0..200 {
            if force {
                view.invalidate_history();
            }
            terminal.draw(|frame| draw(frame, view)).unwrap();
        }
        start.elapsed()
    };
    let forced = measure(&mut view, true);
    let cached = measure(&mut view, false);
    println!("forced rebuild: {forced:?}, cache hit: {cached:?}");
}

#[test]
fn build_lines_and_segment_join_are_line_identical() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries.push(Entry::User("hi".to_owned()));
    view.entries
        .push(Entry::Assistant("**bold** and `code`".to_owned()));
    view.pending.push_str("- item\n> quote");
    view.set_queued(vec!["q1".to_owned(), "q2".to_owned()]);

    let full = build_lines(&view, 40);
    let entries = build_entry_lines(&view, 40);
    let segments = history_segments(&view, &entries, 40);
    let joined = segments.full_lines();

    assert_eq!(full.len(), joined.len(), "total line count must match");
    for (index, (left, right)) in full.iter().zip(joined.iter()).enumerate() {
        assert_eq!(
            format!("{left:?}"),
            format!("{right:?}"),
            "line {index} differs"
        );
    }
}

#[test]
fn visible_window_matches_full_lines_slice() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries.push(Entry::Assistant("one\ntwo".to_owned()));
    view.pending.push_str("- three");
    view.set_queued(vec!["q1".to_owned()]);
    let entries = build_entry_lines(&view, 40);
    let segments = history_segments(&view, &entries, 40);
    let full = segments.full_lines();
    for offset in 0..=full.len() {
        let window = segments.visible_window(offset, 3);
        let end = (offset + 3).min(full.len());
        let expected = if offset < end {
            full[offset..end].to_vec()
        } else {
            Vec::new()
        };
        assert_eq!(
            format!("{window:?}"),
            format!("{expected:?}"),
            "window at offset {offset}"
        );
    }
}

#[test]
fn empty_entries_pending_has_no_leading_gap() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.pending.push_str("hello");
    let lines = build_lines(&view, 40);
    assert_eq!(lines.len(), 1, "no gap before pending when entries empty");
    assert_eq!(line_text(&lines[0]), "  hello");
}

#[test]
fn thinking_stream_matches_final_render() {
    use tc_core::AgentEvent;
    let mut view = ViewState::new("/work", true);
    view.apply_event(AgentEvent::MessageUpdate {
        text: "**bo".into(),
        thinking: true,
    });
    let partial = build_lines(&view, 40);
    let partial_text: String = partial.iter().map(|line| line_text(line)).collect();
    assert!(
        partial_text.contains("**bo"),
        "unclosed marker stays literal: {partial_text}"
    );

    view.apply_event(AgentEvent::MessageUpdate {
        text: "ld**".into(),
        thinking: true,
    });
    let final_lines = build_lines(&view, 40);

    let mut expected = ViewState::new("/work", true);
    expected.apply_event(AgentEvent::MessageUpdate {
        text: "**bold**".into(),
        thinking: true,
    });
    let expected_lines = build_lines(&expected, 40);
    let final_debug: Vec<String> = final_lines.iter().map(|line| format!("{line:?}")).collect();
    let expected_debug: Vec<String> = expected_lines
        .iter()
        .map(|line| format!("{line:?}"))
        .collect();
    assert_eq!(
        final_debug, expected_debug,
        "incremental thinking must match one-shot render"
    );
}

#[test]
fn selection_highlight_preserves_span_styles() {
    let mut lines = render_markdown("**bold** plain `code`", Style::default(), 40);
    assert_eq!(lines.len(), 1);
    highlight_selection(
        &mut lines,
        Selection {
            anchor: SelectionPoint { line: 0, column: 2 },
            focus: SelectionPoint { line: 0, column: 6 },
        },
    );
    let spans = &lines[0].spans;
    let bold = spans
        .iter()
        .find(|s| s.content == "bold")
        .expect("bold span");
    assert!(bold.style.add_modifier.contains(Modifier::BOLD));
    assert!(bold.style.add_modifier.contains(Modifier::REVERSED));
    let plain = spans
        .iter()
        .find(|s| s.content.contains("plain"))
        .expect("plain span");
    assert!(!plain.style.add_modifier.contains(Modifier::REVERSED));
    let code = spans
        .iter()
        .find(|s| s.content == "code")
        .expect("code span");
    assert_eq!(code.style.fg, Some(Color::Rgb(255, 200, 120)));
    assert!(!code.style.add_modifier.contains(Modifier::REVERSED));
}

#[test]
fn copy_paths_yield_same_rendered_text() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries
        .push(Entry::Assistant("**bold** and `code`".to_owned()));
    let width = 40;
    let columns = line_text(&build_lines(&view, width)[0]).len() as u16;
    view.set_selection(Some(Selection {
        anchor: SelectionPoint { line: 0, column: 0 },
        focus: SelectionPoint {
            line: 0,
            column: columns,
        },
    }));
    let selected = selection_text(&view).expect("selection text");
    let fallback = rendered_last_assistant_text(&view, width).expect("fallback text");
    assert_eq!(selected, fallback, "copy paths must agree on rendered text");
}

#[test]
fn copy_paths_agree_for_multiline_markdown() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries
        .push(Entry::Assistant("# Title\n\n- a  \n- b".to_owned()));
    let width = 40;
    let full = build_lines(&view, width);
    let last_index = full.len() - 1;
    let last_column = line_text(&full[last_index]).len() as u16;
    view.set_selection(Some(Selection {
        anchor: SelectionPoint { line: 0, column: 0 },
        focus: SelectionPoint {
            line: last_index,
            column: last_column,
        },
    }));
    let selected = selection_text(&view).expect("selection text");
    let fallback = rendered_last_assistant_text(&view, width).expect("fallback text");
    assert_eq!(selected, fallback, "multiline copy paths must agree");
}

#[test]
fn pending_uses_same_style_as_final_assistant() {
    let mut streaming = ViewState::new("/work", true);
    streaming.entries.clear();
    streaming.pending.push_str("**bold** and `code`");
    let streaming_lines = build_lines(&streaming, 40);

    let mut final_view = ViewState::new("/work", true);
    final_view.entries.clear();
    final_view
        .entries
        .push(Entry::Assistant("**bold** and `code`".to_owned()));
    let final_lines = build_lines(&final_view, 40);

    assert_eq!(streaming_lines.len(), final_lines.len());
    for (index, (streaming_line, final_line)) in
        streaming_lines.iter().zip(final_lines.iter()).enumerate()
    {
        assert_eq!(
            format!("{streaming_line:?}"),
            format!("{final_line:?}"),
            "style differs at line {index}"
        );
    }
}

#[test]
fn edit_details_diff_renders_after_output() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries.push(Entry::Tool {
        id: "t1".to_owned(),
        name: "edit".to_owned(),
        arguments: serde_json::json!({ "path": "a.txt" }),
        output: "Successfully replaced 1 block(s) in a.txt.".to_owned(),
        is_error: false,
        finished: true,
        started_at: None,
        duration_ms: Some(10),
        expanded: true,
        details: serde_json::json!({
            "diff": "@@ -1 +1 @@\n-one\n+two\n",
            "first_changed_line": 1,
        }),
    });
    let lines = build_lines(&view, 40);
    let joined: String = lines.iter().map(|line| format!("{line:?}")).collect();
    assert!(joined.contains("-one"), "diff removed line should render");
    assert!(joined.contains("+two"), "diff added line should render");
    let removed = lines
        .iter()
        .find(|line| line_text(line).contains("-one"))
        .expect("removed diff line");
    let removed_span = removed
        .spans
        .iter()
        .find(|span| span.content.contains("-one"))
        .expect("removed diff span");
    assert_eq!(removed_span.style.fg, Some(Color::Rgb(0xB0, 0x6A, 0x62)));
    let added = lines
        .iter()
        .find(|line| line_text(line).contains("+two"))
        .expect("added diff line");
    let added_span = added
        .spans
        .iter()
        .find(|span| span.content.contains("+two"))
        .expect("added diff span");
    assert_eq!(added_span.style.fg, Some(Color::Rgb(0x8F, 0xD4, 0x6A)));
}

#[test]
fn edit_details_diff_renders_in_completed_card() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    let mut diff = String::from("@@ -1 +1 @@\n");
    for i in 0..30 {
        diff.push_str(&format!("-l{i}\n"));
    }
    view.entries.push(Entry::Tool {
        id: "t1".to_owned(),
        name: "edit".to_owned(),
        arguments: serde_json::json!({ "path": "a.txt" }),
        output: "ok".to_owned(),
        is_error: false,
        finished: true,
        started_at: None,
        duration_ms: Some(10),
        expanded: false,
        details: serde_json::json!({ "diff": diff }),
    });
    let lines = build_lines(&view, 40);
    assert!(lines.len() > 1, "completed edit keeps its card");
    let joined: String = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
    assert!(joined.contains("edit") && joined.contains("a.txt"));
    assert!(joined.contains("1 hunk"));
    assert!(joined.contains("-l0"), "completed card shows diff body");
}

#[test]
fn tool_details_without_diff_key_renders_nothing() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries.push(Entry::Tool {
        id: "t1".to_owned(),
        name: "read".to_owned(),
        arguments: serde_json::json!({ "path": "a.txt" }),
        output: "file content".to_owned(),
        is_error: false,
        finished: true,
        started_at: None,
        duration_ms: Some(10),
        expanded: true,
        details: Value::Null,
    });
    let lines = build_lines(&view, 40);
    let joined: String = lines.iter().map(|line| format!("{line:?}")).collect();
    assert!(!joined.contains("@@"), "null details must not render diff");
}

#[test]
fn completed_successful_tool_keeps_colored_card() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries.push(Entry::Tool {
        id: "t1".to_owned(),
        name: "bash".to_owned(),
        arguments: serde_json::json!({ "command": "cargo clippy" }),
        output: "clean".to_owned(),
        is_error: false,
        finished: true,
        started_at: None,
        duration_ms: Some(400),
        expanded: false,
        details: Value::Null,
    });
    let lines = build_lines(&view, 60);
    assert!(lines.len() > 1, "completed successful tool keeps its card");
    assert!(line_text(&lines[0]).trim().is_empty(), "top padding line");
    let header = lines
        .iter()
        .find(|line| line_text(line).contains("bash"))
        .expect("tool header");
    let title = line_text(header);
    assert!(title.contains("bash"));
    assert!(!title.contains('╭'));
    let bash = header
        .spans
        .iter()
        .find(|span| span.content == "bash")
        .expect("bash name span");
    assert_eq!(bash.style.fg, Some(Color::Rgb(0xE5, 0xA0, 0x3C)));
    assert!(bash.style.add_modifier.contains(Modifier::BOLD));
    let body = lines
        .iter()
        .find(|line| line_text(line).contains("$ cargo clippy"))
        .expect("command body line");
    let summary = body
        .spans
        .iter()
        .find(|span| span.content.contains("$ cargo clippy"))
        .expect("summary span");
    assert_eq!(summary.style.fg, Some(Color::Rgb(0xD8, 0xE2, 0xEC)));
    let bottom = line_text(lines.last().unwrap());
    assert!(bottom.contains("400ms"), "bottom status: {bottom}");
    for line in &lines {
        let text = line_text(line);
        assert_eq!(display_width(&text), 60);
        assert!(
            line.spans
                .iter()
                .all(|span| span.style.bg == Some(Color::Rgb(52, 45, 35)))
        );
    }
}

#[test]
fn failed_tool_renders_red_background_card() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries.push(Entry::Tool {
        id: "t1".to_owned(),
        name: "bash".to_owned(),
        arguments: serde_json::json!({ "command": "cargo test" }),
        output: "error: 3 tests failed\nexit 101".to_owned(),
        is_error: true,
        finished: true,
        started_at: None,
        duration_ms: Some(1200),
        expanded: false,
        details: Value::Null,
    });
    let lines = build_lines(&view, 60);
    assert!(lines.len() > 1, "failed tool keeps card block");
    let title = lines
        .iter()
        .map(line_text)
        .find(|text| text.contains("bash"))
        .expect("tool header");
    assert!(title.contains("bash"));
    let bottom = line_text(lines.last().unwrap());
    assert!(bottom.contains("error · 1.2s"), "bottom: {bottom}");
    for line in &lines {
        assert!(
            line.spans
                .iter()
                .all(|span| span.style.bg == Some(Color::Rgb(58, 34, 36)))
        );
    }
    let error_line = lines
        .iter()
        .find(|line| line_text(line).contains("3 tests failed"))
        .expect("error output line");
    let error_span = error_line
        .spans
        .iter()
        .find(|span| span.content.contains("3 tests failed"))
        .expect("error output span");
    assert_eq!(error_span.style.fg, Some(Color::Rgb(0xF0, 0x73, 0x6A)));
}

#[test]
fn failed_error_message_wraps_within_block() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries.push(Entry::Tool {
        id: "t1".to_owned(),
        name: "write".to_owned(),
        arguments: serde_json::json!({ "path": "/tmp/x.html", "content": "a" }),
        output: "write failed: No such file or directory".to_owned(),
        is_error: true,
        finished: true,
        started_at: None,
        duration_ms: Some(5),
        expanded: false,
        details: Value::Null,
    });
    let width = 30;
    let lines = build_lines(&view, width);
    assert!(
        lines.len() >= 5,
        "error message should wrap into several lines"
    );
    for line in &lines {
        assert_eq!(display_width(&line_text(line)), width);
    }
    let error_lines: Vec<String> = lines
        .iter()
        .map(line_text)
        .filter(|text| text.contains("write failed") || text.contains("directory"))
        .collect();
    assert!(
        error_lines.len() >= 2,
        "error should split across wrapped rows: {error_lines:?}"
    );
}

#[test]
fn failed_tool_card_uses_error_accent_and_keeps_tool_color() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries.push(Entry::Tool {
        id: "t1".to_owned(),
        name: "bash".to_owned(),
        arguments: serde_json::json!({ "command": "cargo test" }),
        output: "error: 3 tests failed\nexit 101".to_owned(),
        is_error: true,
        finished: true,
        started_at: None,
        duration_ms: Some(1200),
        expanded: true,
        details: Value::Null,
    });
    let lines = build_lines(&view, 50);
    let header = lines
        .iter()
        .find(|line| line_text(line).contains("bash"))
        .expect("tool header");
    let title = line_text(header);
    assert!(title.contains("bash"));
    assert!(!title.contains('╭'));
    let bash = header
        .spans
        .iter()
        .find(|span| span.content == "bash")
        .expect("bash name span");
    assert_eq!(bash.style.fg, Some(Color::Rgb(0xE5, 0xA0, 0x3C)));
    let bottom = lines.last().unwrap();
    let status = bottom
        .spans
        .iter()
        .find(|span| span.content.contains("error · 1.2s"))
        .expect("error status span");
    assert_eq!(status.style.fg, Some(Color::Rgb(0xF0, 0x73, 0x6A)));
    let error_line = lines
        .iter()
        .find(|line| line_text(line).contains("3 tests failed"))
        .expect("error output line");
    let error_span = error_line
        .spans
        .iter()
        .find(|span| span.content.contains("3 tests failed"))
        .expect("error output span");
    assert_eq!(error_span.style.fg, Some(Color::Rgb(0xF0, 0x73, 0x6A)));
    for line in lines
        .iter()
        .filter(|line| line_text(line).contains("error"))
    {
        assert!(
            line.spans
                .iter()
                .all(|span| span.style.bg == Some(Color::Rgb(58, 34, 36)))
        );
    }
}

#[test]
fn write_preview_lists_first_lines_and_remaining_count() {
    let content = (0..12)
        .map(|index| format!("content-{index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries.push(Entry::Tool {
        id: "t1".to_owned(),
        name: "write".to_owned(),
        arguments: serde_json::json!({ "path": "style.css", "content": content }),
        output: "wrote 118 bytes to style.css".to_owned(),
        is_error: false,
        finished: true,
        started_at: None,
        duration_ms: Some(8),
        expanded: false,
        details: Value::Null,
    });
    let lines = build_lines(&view, 60);
    let joined = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
    assert!(joined.contains("+12 lines"));
    for index in 0..5 {
        assert!(
            joined.contains(&format!("content-{index}")),
            "preview should show first lines: {joined}"
        );
    }
    assert!(
        !joined.contains("content-5"),
        "preview should hide later lines"
    );
    assert!(
        joined.contains("... (7 more lines, Ctrl+E to expand)"),
        "preview should report hidden count: {joined}"
    );
    for line in &lines {
        assert!(
            line.spans
                .iter()
                .all(|span| span.style.bg == Some(Color::Rgb(34, 50, 41)))
        );
    }

    let Entry::Tool { expanded, .. } = &mut view.entries[0] else {
        panic!("tool entry expected");
    };
    *expanded = true;
    let expanded_joined = build_lines(&view, 60)
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(expanded_joined.contains("content-11"));
    assert!(!expanded_joined.contains("more lines"));
}

#[test]
fn tool_renderers_dispatch_colors_by_name() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    let cases = [
        ("bash", Color::Rgb(0xE5, 0xA0, 0x3C), Color::Rgb(52, 45, 35)),
        ("read", Color::Rgb(0x56, 0xC8, 0xD8), Color::Rgb(30, 48, 56)),
        (
            "write",
            Color::Rgb(0x8F, 0xD4, 0x6A),
            Color::Rgb(34, 50, 41),
        ),
        ("edit", Color::Rgb(0xC7, 0x92, 0xE8), Color::Rgb(45, 39, 55)),
        (
            "custom",
            Color::Rgb(0x85, 0x95, 0xA5),
            Color::Rgb(35, 40, 50),
        ),
    ];
    for (name, color, background) in cases {
        view.entries.clear();
        view.entries.push(Entry::Tool {
            id: "t1".to_owned(),
            name: name.to_owned(),
            arguments: serde_json::json!({ "path": "a.txt" }),
            output: String::new(),
            is_error: false,
            finished: true,
            started_at: None,
            duration_ms: Some(5),
            expanded: false,
            details: Value::Null,
        });
        let lines = build_lines(&view, 80);
        let name_span = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .find(|span| span.content == name)
            .unwrap_or_else(|| panic!("tool {name} name span missing"));
        assert_eq!(
            name_span.style.fg,
            Some(color),
            "tool {name} should use its own accent color"
        );
        assert!(
            lines.iter().all(|line| line
                .spans
                .iter()
                .all(|span| span.style.bg == Some(background))),
            "tool {name} should use its own subtle background"
        );
    }
}

#[test]
fn card_lines_fit_narrow_width() {
    let mut view = ViewState::new("/work", true);
    view.entries.clear();
    view.entries.push(Entry::Tool {
        id: "t1".to_owned(),
        name: "read".to_owned(),
        arguments: serde_json::json!({ "path": "src/a/very/long/path.rs" }),
        output: "line".to_owned(),
        is_error: false,
        finished: false,
        started_at: None,
        duration_ms: None,
        expanded: false,
        details: Value::Null,
    });
    for width in [8usize, 12, 20] {
        let lines = build_lines(&view, width);
        for line in lines {
            let text = line_text(&line);
            assert_eq!(
                display_width(&text),
                width,
                "card line must fit width {width}: {text:?}"
            );
        }
    }
}
