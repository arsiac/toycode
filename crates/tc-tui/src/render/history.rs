// 历史区绘制：行构建、折行与滚动条。

use super::*;

/// 历史行渲染缓存：版本号与宽度匹配时复用，避免每帧重建整段历史。
#[derive(Default)]
pub(crate) struct HistoryCache {
    /// 对应的历史行内容版本号。
    pub(crate) revision: u64,
    /// 构建时的历史区宽度。
    pub(crate) width: usize,
    /// 已完成折行与选择高亮的历史行。
    pub(crate) lines: Vec<Line<'static>>,
    /// 历史行总数，用于滚动计算。
    pub(crate) total: usize,
}

/// 在 transcript 最右一列绘制滚动条。
pub(super) fn draw_scrollbar(frame: &mut Frame, area: Rect, visible: usize, total: usize, offset: usize) {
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

pub(super) fn build_lines(view: &ViewState, width: usize) -> Vec<Line<'static>> {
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
pub(super) fn fill_line(content: &str, style: Style, width: usize) -> Line<'static> {
    let padding = width.saturating_sub(Span::raw(content).width());
    Line::from(Span::styled(
        format!("{content}{}", " ".repeat(padding)),
        style,
    ))
}

/// 按显示宽度折行，避免 Paragraph 二次折行时后续行丢失底色。
pub(super) fn wrap_text(content: &str, width: usize) -> Vec<String> {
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
pub(super) fn push_filled(block: &mut Vec<Line<'static>>, content: &str, style: Style, width: usize) {
    for segment in wrap_text(content, width) {
        block.push(fill_line(&segment, style, width));
    }
}

/// 追加折行后的普通文本行。
pub(super) fn push_plain(block: &mut Vec<Line<'static>>, content: &str, style: Style, width: usize) {
    for segment in wrap_text(content, width) {
        block.push(Line::from(Span::styled(segment, style)));
    }
}
