// 弹窗绘制：参数弹窗、模型选择器、会话抽屉。

use super::*;

/// 绘制覆盖式参数弹窗，样式与模型选择器一致。
pub(super) fn draw_tune_selector(frame: &mut Frame, view: &mut ViewState) {
    let Some(selector) = view.tune_selector.as_mut() else {
        return;
    };
    let area = frame.area();
    let width = area.width.saturating_sub(6).clamp(28, 72);
    let height = area
        .height
        .saturating_sub(4)
        .clamp(10, 16)
        .min(area.height)
        .max(1);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    let title = format!(" Tune · {} ", selector.model);
    frame.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .title(title)
            .border_style(Style::default().fg(FOCUS_BORDER)),
        rect,
    );
    let inner = Rect {
        x: rect.x + 1,
        y: rect.y + 1,
        width: rect.width.saturating_sub(2),
        height: rect.height.saturating_sub(2),
    };
    let lines: Vec<Line> = selector
        .fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let active = index == selector.selected;
            let marker = if active { "> " } else { "  " };
            let editing = selector.editing == Some(field.kind);
            let value = if editing {
                format!("{}_ (was {})", selector.buffer, field.value)
            } else {
                field.value.clone()
            };
            let text = if field.kind == crate::TuneFieldKind::Reset {
                format!("{marker}{}", field.label)
            } else {
                format!("{marker}{:<18}{:<24}({})", field.label, value, field.source)
            };
            let style = if active {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default()
            };
            Line::from(Span::styled(text, style))
        })
        .collect();
    // 按键提示固定在弹窗最下方，与字段区分离。
    let dock = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
    frame.render_widget(Paragraph::new(lines), dock[0]);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "  up/down select · Enter edit/toggle · Esc close",
            Style::default().fg(Color::DarkGray),
        ))),
        dock[1],
    );
}

/// 在底部输入区绘制模型选择器，样式与会话抽屉一致。
pub(super) fn draw_model_selector(frame: &mut Frame, view: &mut ViewState, area: Rect) {
    let Some(selector) = view.model_selector.as_mut() else {
        return;
    };
    if area.width < 3 || area.height < 3 {
        return;
    }
    // 与 pi 一致：上下各一条横线，无左右边框。标题嵌在顶线左侧。
    let rule_style = Style::default().fg(FOCUS_BORDER);
    let title = " Select model ";
    let title_width = display_width(title);
    let rule_width = area.width as usize;
    let top = if rule_width > title_width + 1 {
        format!("─{title}{}", "─".repeat(rule_width - title_width - 1))
    } else {
        "─".repeat(rule_width)
    };
    let rule = Rect {
        x: area.x,
        width: area.width,
        height: 1,
        ..area
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(top, rule_style))),
        rule,
    );
    let bottom = Rect {
        y: area.y + area.height - 1,
        ..rule
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled("─".repeat(rule_width), rule_style))),
        bottom,
    );
    let inner = Rect {
        x: area.x,
        y: area.y + 1,
        width: area.width,
        height: area.height.saturating_sub(2),
    };
    let width = inner.width as usize;
    // 状态文案按显示宽度折行，避免超长原因被 Paragraph 截断。
    let status_lines: Vec<String> = if selector.status.is_empty() {
        Vec::new()
    } else {
        wrap_text(&format!("  {}", selector.status), width)
    };
    // 有状态文案时在它与候选列表之间留一行空白。
    let status_margin = usize::from(!status_lines.is_empty());
    // 把帮助行固定在弹窗最后一行，内容区独立占用剩余高度。
    let dock = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
    let content = dock[0];
    // 内容区预留搜索、留白、间距、空行、计数与状态行，每个候选项占一行。
    let visible = selector
        .filtered
        .len()
        .min(MAX_MODEL_VISIBLE)
        .min((content.height as usize).saturating_sub(4 + status_lines.len() + status_margin));
    if visible > 0 {
        if selector.selected < selector.offset {
            selector.offset = selector.selected;
        } else if selector.selected.saturating_sub(selector.offset) >= visible {
            selector.offset = selector.selected + 1 - visible;
        }
    }
    let selector = view.model_selector.as_ref().unwrap();

    let muted = Style::default().fg(Color::Gray);
    let mut lines = Vec::new();
    // 状态行完整折行置于列表首行，truncate 只裁末尾候选。
    for segment in status_lines {
        lines.push(Line::from(Span::styled(
            segment,
            Style::default().fg(Color::Rgb(255, 165, 0)),
        )));
    }
    if status_margin > 0 {
        lines.push(Line::from(""));
    }
    for index in selector.offset..selector.offset + visible {
        let choice = &selector.choices[selector.filtered[index]];
        let selected = index == selector.selected;
        let cursor = if selected { ">" } else { " " };
        let check = if choice.current { "* " } else { "  " };
        let provider = choice.provider_name.as_deref().unwrap_or(&choice.provider);
        let model_style = if selected {
            Style::default()
                .fg(PICKER_SELECTED_FG)
                .bg(PICKER_SELECTED_BG)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        };
        let provider_style = if selected {
            Style::default()
                .fg(Color::Rgb(120, 150, 130))
                .bg(PICKER_SELECTED_BG)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        // 预留光标与勾选后，剩余宽度优先留给模型名，provider 放不下时截断。
        let prefix = format!("{cursor} {check}");
        let reserved = display_width(&prefix);
        let provider_room = width.saturating_sub(reserved + 4).max(1);
        let provider = truncate_display_width(&format!(" [{provider}]"), provider_room);
        let model_room = width
            .saturating_sub(reserved + display_width(&provider))
            .max(1);
        let id = truncate_display_width(&choice.id, model_room);
        let used = reserved + display_width(&id) + display_width(&provider);
        lines.push(Line::from(vec![
            Span::styled(prefix, model_style),
            Span::styled(id, model_style),
            Span::styled(provider, provider_style),
            Span::styled(" ".repeat(width.saturating_sub(used)), model_style),
        ]));
    }
    if selector.filtered.is_empty() {
        lines.push(Line::from(Span::styled("  No matching models", muted)));
    }
    lines.push(Line::from(Span::styled(
        format!("  ({}/{})", selector.selected + 1, selector.filtered.len()),
        muted,
    )));
    // 搜索框占首行，与列表之间留一行空白。
    let list_height = content.height.saturating_sub(2) as usize;
    lines.truncate(list_height);
    let list_area = Rect {
        y: content.y.saturating_add(2),
        height: content.height.saturating_sub(2).max(1),
        ..content
    };
    frame.render_widget(Paragraph::new(lines), list_area);
    // 搜索框复用聊天输入框的渲染与光标样式。
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "> ",
            Style::default().fg(FOCUS_BORDER),
        ))),
        Rect {
            x: content.x,
            y: content.y,
            width: 2.min(content.width),
            height: 1,
        },
    );
    frame.render_widget(
        &selector.query,
        Rect {
            x: content.x.saturating_add(2),
            y: content.y,
            width: content.width.saturating_sub(2),
            height: 1,
        },
    );
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "  ↑/↓ select · Enter confirm · Esc cancel",
            muted,
        ))),
        dock[1],
    );
}

/// 把毫秒时间戳格式化为相对时间。
pub(super) fn relative_time(timestamp_ms: u64) -> String {
    if timestamp_ms == 0 {
        return "unknown".to_owned();
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let elapsed = now.saturating_sub(timestamp_ms / 1000);
    if elapsed < 60 {
        "just now".to_owned()
    } else if elapsed < 3600 {
        format!("{}m ago", elapsed / 60)
    } else if elapsed < 86_400 {
        format!("{}h ago", elapsed / 3600)
    } else {
        format!("{}d ago", elapsed / 86_400)
    }
}

/// 选择器选中行底色。
pub(super) const PICKER_SELECTED_BG: Color = Color::Rgb(36, 43, 42);
/// 选择器选中行文字色。
pub(super) const PICKER_SELECTED_FG: Color = Color::Rgb(140, 220, 160);
/// 聚焦边框色。
pub(super) const FOCUS_BORDER: Color = Color::Rgb(130, 130, 160);
/// 失焦边框色。
pub(super) const DIM_BORDER: Color = Color::Rgb(70, 70, 70);

/// 在历史区域右侧绘制会话抽屉，背景与历史记录一致（终端默认底色）。
pub(super) fn draw_resume_list(frame: &mut Frame, view: &mut ViewState, area: Rect) {
    // 清掉抽屉打开前全宽 transcript 留下的残影，再使用默认底色绘制。
    frame.render_widget(Clear, area);
    let focused = view.resume_selector.is_some();
    frame.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .title(" Sessions ")
            .border_style(Style::default().fg(if focused { FOCUS_BORDER } else { DIM_BORDER }))
            .style(Style::default().fg(Color::White)),
        area,
    );
    let inner = Rect {
        x: area.x + 1,
        y: area.y + 1,
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2).max(1),
    };
    let dock = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(inner);
    let muted = Style::default().fg(Color::Gray);
    let status_text = view
        .resume_selector
        .as_ref()
        .map(|selector| {
            if selector.status.is_empty() {
                format!(" {} session(s)", selector.sessions.len())
            } else {
                format!(" {}", selector.status)
            }
        })
        .unwrap_or_default();
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(status_text, muted))),
        dock[0],
    );
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            " ↑/↓ select · Enter resume · Esc cancel",
            muted,
        ))),
        dock[2],
    );

    let visible_items = (dock[1].height as usize / 2).max(1);
    if let Some(selector) = view.resume_selector.as_mut() {
        if selector.selected < selector.offset {
            selector.offset = selector.selected;
        } else if selector.selected.saturating_sub(selector.offset) >= visible_items {
            selector.offset = selector.selected + 1 - visible_items;
        }
    }
    let Some(selector) = view.resume_selector.as_ref() else {
        return;
    };
    let width = dock[1].width as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();
    for (index, info) in selector
        .sessions
        .iter()
        .enumerate()
        .skip(selector.offset)
        .take(visible_items)
    {
        let selected = index == selector.selected;
        let cursor = if selected { "▌" } else { " " };
        let id = truncate_display_width(&info.id, width.saturating_sub(2));
        let first = format!("{cursor} {id}");
        let detail = truncate_display_width(
            &format!(
                "  {} · {} messages · {} tools",
                relative_time(info.last_activity_ms),
                info.message_count,
                info.tool_count
            ),
            width,
        );
        let style = if selected {
            Style::default()
                .fg(PICKER_SELECTED_FG)
                .bg(PICKER_SELECTED_BG)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };
        lines.push(fill_line(&first, style, width));
        lines.push(fill_line(&detail, style, width));
    }
    if lines.is_empty() {
        lines.push(fill_line("  No sessions", muted, width));
    }
    frame.render_widget(Paragraph::new(lines), dock[1]);
}
