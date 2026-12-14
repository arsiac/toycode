// 历史区文本选择与高亮。

use super::*;

/// 规范化选择起止点，保证 anchor 在 focus 之前。
pub(super) fn ordered_selection(selection: Selection) -> (SelectionPoint, SelectionPoint) {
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
