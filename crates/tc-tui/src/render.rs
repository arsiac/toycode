//! 差量渲染：按状态绘制 transcript 与底部 dock。

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use serde_json::Value;

use crate::view::{
    Entry, MAX_COMPLETION_VISIBLE, MAX_MODEL_VISIBLE, ScrollState, Selection, SelectionPoint,
    ViewState,
};

/// 绘制一帧。
pub fn draw(frame: &mut Frame, view: &mut ViewState) {
    let completion_height = if view.completion_open {
        view.suggestions
            .len()
            .saturating_sub(view.completion_offset)
            .min(MAX_COMPLETION_VISIBLE) as u16
    } else {
        0
    };
    // 按显示宽度估算折行后的视觉行数，避免长行被裁切。
    let editor_width = frame.area().width.saturating_sub(2).max(1) as usize;
    let input_lines = view
        .textarea
        .lines()
        .iter()
        .map(|line| {
            let width = display_width(line);
            width.div_ceil(editor_width).max(1)
        })
        .sum::<usize>()
        .min(8);
    let chunks = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(input_lines as u16 + 2),
        Constraint::Length(completion_height),
        Constraint::Length(2),
    ])
    .split(frame.area());
    let (transcript, status, editor, completion, footer) =
        (chunks[0], chunks[1], chunks[2], chunks[3], chunks[4]);

    // 恢复面板停靠在历史区域内：左侧显示选中会话预览，右侧是会话列表。
    let (history_area, resume_area) = if view.resume_selector.is_some() {
        let parts = Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)])
            .split(transcript);
        (parts[0], Some(parts[1]))
    } else {
        (transcript, None)
    };

    let text_width = history_area.width;
    // 抽屉打开时 preview_entries 替代 transcript，但始终用同一套历史渲染，保留背景与颜色。
    let mut lines = build_lines(view, text_width as usize);
    if let Some(selection) = view.selection {
        highlight_selection(&mut lines, selection);
    }
    let total_lines = lines.len();
    let visible = history_area.height as usize;
    let max_scroll = total_lines.saturating_sub(visible);
    let offset = match view.scroll {
        ScrollState::Follow => max_scroll,
        ScrollState::Fixed(n) => n.min(max_scroll),
    };
    view.viewport = (history_area.width, history_area.height);
    view.history_origin = (history_area.x, history_area.y);
    view.history_max_scroll = max_scroll;
    view.scroll_offset = offset;
    if matches!(view.scroll, ScrollState::Fixed(_)) && offset >= max_scroll {
        view.scroll = ScrollState::Follow;
    }
    let scroll = u16::try_from(offset).unwrap_or(u16::MAX);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        history_area,
    );
    if resume_area.is_none() && max_scroll > 0 {
        draw_scrollbar(frame, history_area, visible, total_lines, offset);
    }
    let notice = view.notice_text().map(str::to_owned);
    let status_text = notice.unwrap_or_else(|| view.status.clone());
    frame.render_widget(Paragraph::new(status_text), status);
    frame.render_widget(
        Block::default().borders(Borders::TOP | Borders::BOTTOM),
        editor,
    );
    let textarea_area = Rect {
        x: editor.x.saturating_add(1),
        y: editor.y.saturating_add(1),
        width: editor.width.saturating_sub(2),
        height: editor.height.saturating_sub(2).max(1),
    };
    frame.render_widget(&view.textarea, textarea_area);
    if view.completion_open {
        let items: Vec<Line<'static>> = view
            .suggestions
            .iter()
            .skip(view.completion_offset)
            .take(MAX_COMPLETION_VISIBLE)
            .enumerate()
            .map(|(offset_index, name)| {
                let index = view.completion_offset + offset_index;
                let selected = index == view.suggestion_index;
                let prefix = if selected { "→ " } else { "  " };
                let style = if selected {
                    Style::default().fg(Color::Cyan)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                Line::from(Span::styled(format!("{prefix}{name}"), style))
            })
            .collect();
        frame.render_widget(Paragraph::new(items), completion);
    }
    frame.render_widget(Paragraph::new(build_footer(view, footer.width)), footer);
    if view.model_selector.is_some() {
        draw_model_selector(frame, view);
    }
    if view.tune_selector.is_some() {
        draw_tune_selector(frame, view);
    }
    if let Some(area) = resume_area {
        draw_resume_list(frame, view, area);
    }
}

/// 绘制覆盖式参数弹窗，样式与模型选择器一致。
fn draw_tune_selector(frame: &mut Frame, view: &mut ViewState) {
    let Some(selector) = view.tune_selector.as_mut() else {
        return;
    };
    let area = frame.area();
    let width = area.width.saturating_sub(6).clamp(28, 72);
    let height = area.height.saturating_sub(4).clamp(10, 16).min(area.height).max(1);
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
                format!(
                    "{marker}{:<18}{:<24}({})",
                    field.label, value, field.source
                )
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

/// 绘制覆盖式模型选择器，样式与会话抽屉一致。
fn draw_model_selector(frame: &mut Frame, view: &mut ViewState) {
    let Some(selector) = view.model_selector.as_mut() else {
        return;
    };
    let area = frame.area();
    let width = area.width.saturating_sub(6).clamp(24, 80);
    let height = area
        .height
        .saturating_sub(4)
        .clamp(10, 24)
        .min(area.height)
        .max(1);
    let rect = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .title(" Select model ")
            .border_style(Style::default().fg(FOCUS_BORDER)),
        rect,
    );
    let inner = Rect {
        x: rect.x + 1,
        y: rect.y + 1,
        width: rect.width.saturating_sub(2),
        height: rect.height.saturating_sub(2),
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
    // 内容区预留搜索、留白、间距、空行、计数与状态行，每个候选项占两行。
    let visible =
        selector.filtered.len().min(MAX_MODEL_VISIBLE).min(
            (content.height as usize).saturating_sub(4 + status_lines.len() + status_margin) / 2,
        );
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
        let cursor = if selected { "▌" } else { " " };
        let marker = if choice.current {
            " ✓ current"
        } else if choice.default {
            " · default"
        } else {
            ""
        };
        let id = truncate_display_width(&choice.id, width.saturating_sub(marker.len() + 2));
        let first = format!("{cursor} {id}{marker}");
        let provider = if choice.provider_name.is_empty() {
            &choice.provider
        } else {
            &choice.provider_name
        };
        let second = truncate_display_width(&format!("  {provider} ({})", choice.provider), width);
        let style = if selected {
            Style::default()
                .fg(PICKER_SELECTED_FG)
                .bg(PICKER_SELECTED_BG)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };
        lines.push(fill_line(&first, style, width));
        lines.push(fill_line(&second, style, width));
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
fn relative_time(timestamp_ms: u64) -> String {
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
const PICKER_SELECTED_BG: Color = Color::Rgb(36, 43, 42);
/// 选择器选中行文字色。
const PICKER_SELECTED_FG: Color = Color::Rgb(140, 220, 160);
/// 聚焦边框色。
const FOCUS_BORDER: Color = Color::Rgb(130, 130, 160);
/// 失焦边框色。
const DIM_BORDER: Color = Color::Rgb(70, 70, 70);

/// 在历史区域右侧绘制会话抽屉，背景与历史记录一致（终端默认底色）。
fn draw_resume_list(frame: &mut Frame, view: &mut ViewState, area: Rect) {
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

/// 在 transcript 最右一列绘制滚动条。
fn draw_scrollbar(frame: &mut Frame, area: Rect, visible: usize, total: usize, offset: usize) {
    let height = area.height as usize;
    if height == 0 || total <= visible {
        return;
    }
    let thumb = (visible * visible / total).max(1).min(height);
    let max_offset = total - visible;
    let pos = offset * (height - thumb) / max_offset;
    let lines: Vec<Line<'static>> = (0..height)
        .map(|y| {
            let in_thumb = y >= pos && y < pos + thumb;
            let (symbol, color) = if in_thumb {
                ("█", Color::Cyan)
            } else {
                ("░", Color::DarkGray)
            };
            Line::from(Span::styled(symbol, Style::default().fg(color)))
        })
        .collect();
    frame.render_widget(
        Paragraph::new(lines),
        Rect {
            x: area.right().saturating_sub(1),
            y: area.y,
            width: 1,
            height: area.height,
        },
    );
}

fn build_lines(view: &ViewState, width: usize) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let entries = view.preview_entries.as_deref().unwrap_or(&view.entries);
    for entry in entries {
        let mut block: Vec<Line<'static>> = Vec::new();
        match entry {
            Entry::User(text) => {
                let style = Style::default()
                    .fg(Color::Rgb(245, 245, 255))
                    .bg(Color::Rgb(35, 40, 50));
                block.push(fill_line("", style, width));
                for part in text.lines() {
                    push_filled(&mut block, &format!(" {part} "), style, width);
                }
                block.push(fill_line("", style, width));
            }
            Entry::Assistant(text) => {
                for part in text.lines() {
                    push_plain(&mut block, &format!("  {part}"), Style::default(), width);
                }
            }
            Entry::Info(text) => {
                for part in text.lines() {
                    push_plain(
                        &mut block,
                        &format!("  {part}"),
                        Style::default().fg(Color::Cyan),
                        width,
                    );
                }
            }
            Entry::Warning(text) => {
                let style = Style::default().fg(Color::Rgb(255, 165, 0));
                for part in text.lines() {
                    push_plain(&mut block, &format!("  {part}"), style, width);
                }
            }
            Entry::Error(text) => push_plain(
                &mut block,
                &format!("  [error] {text}"),
                Style::default().fg(Color::Red),
                width,
            ),
            Entry::Help(text) => {
                for part in text.lines() {
                    push_plain(
                        &mut block,
                        &format!("  {part}"),
                        Style::default().fg(Color::DarkGray),
                        width,
                    );
                }
            }
            Entry::Thinking { text, expanded } => {
                let style = Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC);
                if *expanded {
                    for part in text.lines() {
                        push_plain(&mut block, &format!("  {part}"), style, width);
                    }
                } else {
                    block.push(Line::from(Span::styled("  Thinking...", style)));
                }
            }
            Entry::Tool {
                name,
                arguments,
                output,
                is_error,
                finished,
                started_at,
                duration_ms,
                expanded,
                ..
            } => {
                let (fg, bg) = if !*finished {
                    (Color::Yellow, Color::Rgb(60, 55, 25))
                } else if *is_error {
                    (Color::Red, Color::Rgb(70, 30, 30))
                } else {
                    (Color::Green, Color::Rgb(25, 60, 35))
                };
                let header_style = Style::default().fg(fg).bg(bg);
                let output_style = Style::default().fg(Color::White).bg(bg);
                block.push(fill_line("", header_style, width));
                if name == "bash" || name == "powershell" {
                    let command = tool_title(name, arguments);
                    if !command.is_empty() {
                        push_filled(
                            &mut block,
                            &format!("  {command}"),
                            Style::default().fg(Color::Cyan).bg(bg),
                            width,
                        );
                    }
                } else {
                    let status = if !*finished {
                        "…"
                    } else if *is_error {
                        "✗"
                    } else {
                        "✓"
                    };
                    let caret = if *expanded { "▾" } else { "▸" };
                    let timing = tool_timing(*finished, *started_at, *duration_ms);
                    let title =
                        format!("{caret} {}{} {status}", tool_title(name, arguments), timing);
                    push_filled(&mut block, &title, header_style, width);
                    block.push(fill_line("", header_style, width));
                }
                let output_lines: Vec<&str> = output.lines().collect();
                let shell = name == "bash" || name == "powershell";
                let limit = if shell { 5 } else { 10 };
                let hidden = output_lines.len().saturating_sub(limit);
                let shown: &[&str] = if *expanded {
                    &output_lines
                } else if shell && hidden > 0 {
                    &output_lines[hidden..]
                } else {
                    &output_lines[..output_lines.len().min(limit)]
                };
                for part in shown {
                    push_filled(&mut block, &format!("  {part}"), output_style, width);
                }
                if !*expanded && hidden > 0 {
                    push_filled(
                        &mut block,
                        &format!("  ... ({hidden} more lines, Ctrl+E to expand)"),
                        output_style,
                        width,
                    );
                }
                block.push(fill_line("", header_style, width));
            }
        }
        if block.is_empty() {
            continue;
        }
        if !lines.is_empty() {
            lines.push(Line::from(""));
        }
        lines.extend(block);
    }
    if !view.pending.is_empty() {
        if !lines.is_empty() {
            lines.push(Line::from(""));
        }
        push_plain(
            &mut lines,
            &format!("  {}", view.pending),
            Style::default().fg(Color::Cyan),
            width,
        );
    }
    if !view.queued.is_empty() && !lines.is_empty() {
        lines.push(Line::from(""));
    }
    for (index, text) in view.queued.iter().enumerate() {
        push_plain(
            &mut lines,
            &format!("  [queued {}] {text}", index + 1),
            Style::default().fg(Color::Yellow),
            width,
        );
    }
    lines
}

/// 生成铺满指定宽度的文本行，底色覆盖整行。
fn fill_line(content: &str, style: Style, width: usize) -> Line<'static> {
    let padding = width.saturating_sub(Span::raw(content).width());
    Line::from(Span::styled(
        format!("{content}{}", " ".repeat(padding)),
        style,
    ))
}

/// 按显示宽度折行，避免 Paragraph 二次折行时后续行丢失底色。
fn wrap_text(content: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![content.to_owned()];
    }
    let mut result = Vec::new();
    let mut current = String::new();
    let mut current_width = 0;
    for ch in content.chars() {
        let ch_width = Span::raw(ch.to_string()).width();
        if current_width + ch_width > width && !current.is_empty() {
            result.push(std::mem::take(&mut current));
            current_width = 0;
        }
        current.push(ch);
        current_width += ch_width;
    }
    result.push(current);
    result
}

/// 追加折行后铺满底色的行。
fn push_filled(block: &mut Vec<Line<'static>>, content: &str, style: Style, width: usize) {
    for segment in wrap_text(content, width) {
        block.push(fill_line(&segment, style, width));
    }
}

/// 追加折行后的普通文本行。
fn push_plain(block: &mut Vec<Line<'static>>, content: &str, style: Style, width: usize) {
    for segment in wrap_text(content, width) {
        block.push(Line::from(Span::styled(segment, style)));
    }
}

fn build_footer(view: &ViewState, width: u16) -> Vec<Line<'static>> {
    let mut cwd = view.cwd.clone();
    if !view.footer.branch.is_empty() {
        cwd.push_str(&format!(" ({})", view.footer.branch));
    }
    let width = width as usize;
    let usage = &view.usage;
    let mut stats = String::new();
    if view
        .active_tools
        .as_ref()
        .is_some_and(|tools| tools.len() == 1 && tools[0] == "read")
    {
        stats.push_str("[PLAN] ");
    }
    stats.push_str(&format!(
        "↑{} ↓{} ",
        compact_tokens(usage.input_tokens),
        compact_tokens(usage.output_tokens)
    ));
    if usage.cache_read_tokens > 0 || usage.cache_write_tokens > 0 {
        stats.push_str(&format!(
            "R{} W{} ",
            compact_tokens(usage.cache_read_tokens),
            compact_tokens(usage.cache_write_tokens)
        ));
        // input_tokens 已含 cache_read（OpenAI 口径），分母不再重复加缓存命中。
        let total = usage.input_tokens + usage.cache_write_tokens;
        if total > 0 {
            stats.push_str(&format!(
                "CH{:.1}% ",
                usage.cache_read_tokens as f64 / total as f64 * 100.0
            ));
        }
    }
    if view.footer.context_window > 0 {
        let percent = view.footer.context_tokens as f64 / view.footer.context_window as f64 * 100.0;
        stats.push_str(&format!(
            "{:.1}%/{} (auto) ",
            percent,
            compact_tokens(view.footer.context_window)
        ));
    }
    let thinking = if view.footer.reasoning {
        view.footer
            .reasoning_effort
            .clone()
            .unwrap_or_else(|| "on".to_owned())
    } else {
        "off".to_owned()
    };
    let model = if view.footer.provider.is_empty() {
        view.footer.model.clone()
    } else {
        format!(
            "({}) {} · {}",
            view.footer.provider, view.footer.model, thinking
        )
    };
    let left = truncate_display_width(&stats, width);
    let right = truncate_display_width(&model, width.saturating_sub(display_width(&left)));
    let padding = width.saturating_sub(display_width(&left) + display_width(&right));
    let cwd_line = Line::from(Span::styled(cwd, Style::default().fg(Color::DarkGray)));
    vec![
        cwd_line,
        Line::from(Span::styled(
            format!("{left}{}{right}", " ".repeat(padding)),
            Style::default().fg(Color::DarkGray),
        )),
    ]
}

/// 按终端显示宽度截断，避免 CJK 宽字符被按字符数截断造成错位。
fn truncate_display_width(text: &str, width: usize) -> String {
    let mut result = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > width {
            break;
        }
        result.push(ch);
        used += w;
    }
    result
}

fn display_width(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

/// 显示列映射到字符索引；宽字符占两列，取覆盖该列的字符起点。
fn column_to_char_index(text: &str, column: u16) -> usize {
    let target = column as usize;
    let mut used = 0usize;
    for (index, ch) in text.char_indices() {
        if used >= target {
            return index;
        }
        used += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
    }
    text.len()
}

/// 把行的多个 span 拼成一条纯文本，供选择提取。
fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// 规范化选择起止点，保证 anchor 在 focus 之前。
fn ordered_selection(selection: Selection) -> (SelectionPoint, SelectionPoint) {
    let a = (selection.anchor.line, selection.anchor.column);
    let b = (selection.focus.line, selection.focus.column);
    if a <= b {
        (selection.anchor, selection.focus)
    } else {
        (selection.focus, selection.anchor)
    }
}

/// 提取当前选择区文本；无选择或超出可见行时返回 `None`。
pub(crate) fn selection_text(view: &ViewState) -> Option<String> {
    let selection = view.selection?;
    let (start, end) = ordered_selection(selection);
    let lines = build_lines(view, view.viewport.0 as usize);
    let mut result = Vec::new();
    for line_index in start.line..=end.line {
        let line = lines.get(line_index)?;
        let text = line_text(line);
        let from = if line_index == start.line {
            column_to_char_index(&text, start.column)
        } else {
            0
        };
        let to = if line_index == end.line {
            column_to_char_index(&text, end.column)
        } else {
            text.len()
        };
        result.push(text[from..to].trim_end().to_owned());
    }
    Some(result.join("\n").trim().to_owned())
}

/// 在渲染行上给选择区加反显样式。
pub(crate) fn highlight_selection(lines: &mut [Line<'static>], selection: Selection) {
    let (start, end) = ordered_selection(selection);
    for line_index in start.line..=end.line {
        let Some(line) = lines.get_mut(line_index) else {
            break;
        };
        let text = line_text(line);
        let from = if line_index == start.line {
            column_to_char_index(&text, start.column)
        } else {
            0
        };
        let to = if line_index == end.line {
            column_to_char_index(&text, end.column)
        } else {
            text.len()
        };
        if from >= to {
            continue;
        }
        let style = line
            .spans
            .first()
            .map_or(Style::default(), |span| span.style);
        let prefix = text[..from].to_owned();
        let middle = text[from..to].to_owned();
        let suffix = text[to..].to_owned();
        let mut spans = Vec::new();
        if !prefix.is_empty() {
            spans.push(Span::styled(prefix, style));
        }
        if !middle.is_empty() {
            spans.push(Span::styled(middle, style.add_modifier(Modifier::REVERSED)));
        }
        if !suffix.is_empty() {
            spans.push(Span::styled(suffix, style));
        }
        line.spans = spans;
    }
}

/// 双击时按词边界选取：从点击列向两侧扩展到非字母数字边界。
pub(crate) fn word_selection_at(view: &ViewState, point: SelectionPoint) -> Option<Selection> {
    let lines = build_lines(view, view.viewport.0 as usize);
    let text = line_text(lines.get(point.line)?);
    let mut index = column_to_char_index(&text, point.column);
    if index >= text.len() {
        index = text.char_indices().last().map_or(0, |(index, _)| index);
    }
    let is_word = |ch: char| ch.is_alphanumeric() || ch == '_';
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut start = chars
        .iter()
        .position(|&(i, _)| i == index)
        .unwrap_or(chars.len());
    let mut end = start;
    if !chars.get(start).is_some_and(|&(_, ch)| is_word(ch)) {
        end = (start + 1).min(chars.len());
    } else {
        while start > 0 && is_word(chars[start - 1].1) {
            start -= 1;
        }
        while end < chars.len() && is_word(chars[end].1) {
            end += 1;
        }
    }
    let start_col = display_width(&text[..chars.get(start).map_or(text.len(), |&(i, _)| i)]) as u16;
    let end_col = display_width(&text[..chars.get(end).map_or(text.len(), |&(i, _)| i)]) as u16;
    Some(Selection {
        anchor: SelectionPoint {
            line: point.line,
            column: start_col,
        },
        focus: SelectionPoint {
            line: point.line,
            column: end_col,
        },
    })
}

fn compact_tokens(count: u64) -> String {
    if count < 1000 {
        count.to_string()
    } else if count < 10000 {
        format!("{:.1}k", count as f64 / 1000.0)
    } else if count < 1_000_000 {
        format!("{}k", (count as f64 / 1000.0).round() as u64)
    } else {
        format!("{:.1}M", count as f64 / 1_000_000.0)
    }
}

fn tool_title(name: &str, args: &Value) -> String {
    match name {
        "read" | "edit" | "write" => {
            let path = args
                .get("path")
                .or_else(|| args.get("file_path"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let range = if name == "read" {
                read_range(args)
            } else {
                String::new()
            };
            format!("{name} {path}{range}")
        }
        "bash" | "powershell" => {
            let command = args.get("command").and_then(Value::as_str).unwrap_or("");
            let timeout = args
                .get("timeout")
                .and_then(Value::as_u64)
                .map(|value| format!(" (timeout {value}s)"))
                .unwrap_or_default();
            format!("$ {command}{timeout}")
        }
        _ => format!("{name} {}", compact_arguments(args)),
    }
}

fn read_range(args: &Value) -> String {
    match (
        args.get("offset").and_then(Value::as_u64),
        args.get("limit").and_then(Value::as_u64),
    ) {
        (Some(start), Some(count)) => format!(":{}-{}", start, start + count.saturating_sub(1)),
        (Some(start), None) => format!(":{start}"),
        _ => String::new(),
    }
}

fn tool_timing(finished: bool, started_at: Option<Instant>, duration_ms: Option<u64>) -> String {
    if finished {
        format!(" Took {:.1}s", duration_ms.unwrap_or(0) as f64 / 1000.0)
    } else if let Some(start) = started_at {
        format!(" Elapsed {:.1}s", start.elapsed().as_secs_f64())
    } else {
        String::new()
    }
}

fn compact_arguments(value: &Value) -> String {
    match value {
        Value::Object(map) => map
            .iter()
            .take(3)
            .map(|(key, value)| format!("{key}={}", compact_value(value)))
            .collect::<Vec<_>>()
            .join(" "),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn compact_value(value: &Value) -> String {
    match value {
        Value::String(text) => {
            let short: String = text.chars().take(40).collect();
            if text.chars().count() > 40 {
                format!("\"{short}…\"")
            } else {
                format!("\"{short}\"")
            }
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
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
    fn draw_shows_scrollbar_and_writes_back_viewport() {
        use ratatui::{Terminal, backend::TestBackend};

        let mut terminal = Terminal::new(TestBackend::new(20, 14)).unwrap();
        let mut view = ViewState::new("/work", true);
        for i in 0..20 {
            view.entries.push(Entry::Assistant(format!("line {i}")));
        }
        terminal.draw(|frame| draw(frame, &mut view)).unwrap();
        assert!(view.viewport.1 > 1);

        let buffer = terminal.backend().buffer();
        let last_col = buffer.area.width - 1;
        let bar: Vec<&str> = (0..buffer.area.height)
            .map(|y| buffer[(last_col, y)].symbol())
            .collect();
        assert!(bar.contains(&"█"));
        assert!(bar.contains(&"░"));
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
        assert_eq!(lines[0].spans[0].content.as_ref(), "  hello");
    }

    #[test]
    fn tool_output_has_full_width_background() {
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
            assert_eq!(Span::raw(&*line.spans[0].content).width(), 20);
            assert!(line.spans[0].style.bg.is_some());
        }
    }

    #[test]
    fn message_blocks_have_vertical_padding() {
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
        });
        let lines = build_lines(&view, 20);
        let first: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        let last: String = lines
            .last()
            .unwrap()
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(first.trim().is_empty(), "tool block needs top padding");
        assert!(last.trim().is_empty(), "tool block needs bottom padding");
        assert!(lines[0].spans[0].style.bg.is_some());
        assert!(lines.last().unwrap().spans[0].style.bg.is_some());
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
                assert!(line.spans[0].style.bg.is_some());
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
            assert_eq!(Span::raw(&*line.spans[0].content).width(), 60);
            assert!(line.spans[0].style.bg.is_some());
        }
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
        assert_eq!(span.style.bg, Some(Color::Rgb(35, 40, 50)));
        assert_eq!(span.style.fg, Some(Color::Rgb(245, 245, 255)));
    }

    #[test]
    fn bash_command_renders_in_body_not_title() {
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
        });
        let lines = build_lines(&view, 40);
        let rendered = lines
            .iter()
            .map(|line| format!("{line:?}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!rendered.contains("bash"), "bash must not render a title");
        assert!(!rendered.contains("Took"), "bash must not render timing");
        let command = lines
            .iter()
            .find(|line| format!("{line:?}").contains("echo hello"))
            .expect("command line");
        assert_eq!(command.spans[0].style.fg, Some(Color::Cyan));
    }

    #[test]
    fn tool_titles_follow_builtin_formats() {
        let read = tool_title(
            "read",
            &serde_json::json!({"path": "a.rs", "offset": 1, "limit": 3}),
        );
        assert_eq!(read, "read a.rs:1-3");
        let bash = tool_title(
            "bash",
            &serde_json::json!({"command": "cargo test", "timeout": 30}),
        );
        assert_eq!(bash, "$ cargo test (timeout 30s)");
        let powershell = tool_title(
            "powershell",
            &serde_json::json!({"command": "Get-ChildItem"}),
        );
        assert_eq!(powershell, "$ Get-ChildItem");
    }

    #[test]
    fn tool_preview_reports_hidden_lines() {
        use tc_core::{AgentEvent, ToolResult};

        let mut view = ViewState::new("/work", true);
        view.apply_event(AgentEvent::ToolExecutionStart {
            id: "t1".into(),
            name: "read".into(),
            arguments: Value::Null,
        });
        let output = (0..15)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        view.apply_event(AgentEvent::ToolExecutionEnd {
            id: "t1".into(),
            name: "read".into(),
            result: ToolResult::ok(output),
        });
        let text = build_lines(&view, 80)
            .iter()
            .map(|line| format!("{line:?}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("more lines"));
        assert!(text.contains("Took"));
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
        let selection =
            word_selection_at(&view, SelectionPoint { line: 0, column: 2 }).expect("word");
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
                    provider_name: "Local Provider".to_owned(),
                    id: "alpha".to_owned(),
                    default: false,
                    current: true,
                },
                crate::ModelChoiceInfo {
                    provider: "cloud".to_owned(),
                    provider_name: "Cloud".to_owned(),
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
        assert!(text.contains("╭"), "selector should have a rounded border");
        // 搜索框复用聊天输入框：默认光标为反向显示的块，可左右移动。
        let has_cursor = (0..buffer.area.height).any(|y| {
            (0..buffer.area.width).any(|x| buffer[(x, y)].modifier.contains(Modifier::REVERSED))
        });
        assert!(has_cursor, "search line should show the input cursor");
        assert!(
            text.contains("▌"),
            "selected row should have a persistent highlight"
        );
        let search_row = (0..buffer.area.height)
            .find(|&y| (0..buffer.area.width).any(|x| buffer[(x, y)].symbol() == ">"));
        let first_item_row = (0..buffer.area.height)
            .find(|&y| (0..buffer.area.width).any(|x| buffer[(x, y)].symbol() == "▌"));
        assert!(
            search_row.is_some_and(|search| first_item_row.is_some_and(|item| item == search + 2)),
            "one blank line should separate the search box and the list"
        );
        assert!(
            text.contains("alpha") && text.contains("Local Provider"),
            "candidates should be shown on two lines"
        );
        assert!(
            text.contains("✓ current"),
            "current model marker should be kept"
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
            .find(|&y| (0..buffer.area.width).any(|x| buffer[(x, y)].symbol() == "╰"));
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
                provider_name: "Local".to_owned(),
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
                field(TuneFieldKind::Reasoning, "reasoning", "true"),
                field(TuneFieldKind::ReasoningEffort, "reasoning_effort", "(inherit)"),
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
            .find(|&y| (0..buffer.area.width).any(|x| buffer[(x, y)].symbol() == "╰"))
            .expect("popup bottom border");
        assert_eq!(hint_rows[0], bottom - 1, "hint must sit on last inner row");
    }

}
