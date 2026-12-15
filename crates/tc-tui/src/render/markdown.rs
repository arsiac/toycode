// 行级 Markdown 富文本渲染：把模型回复的 Markdown 子集转成 ratatui 带样式行。

use super::*;

/// 代码块前景色。
const MD_CODE_FG: Color = Color::Yellow;
/// 代码块底色。
const MD_CODE_BG: Color = Color::Rgb(45, 45, 58);
/// 行内代码前景色。
const MD_INLINE_CODE_FG: Color = Color::Rgb(255, 200, 120);
/// 链接前景色。
const MD_LINK_FG: Color = Color::Cyan;
/// 引用前景色。
const MD_QUOTE_FG: Color = Color::Gray;
/// 各级标题颜色。
const MD_HEADING_COLORS: [Color; 6] = [
    Color::Cyan,
    Color::LightGreen,
    Color::LightYellow,
    Color::LightBlue,
    Color::LightMagenta,
    Color::Gray,
];
/// 每行统一的两空格基准缩进。
const MD_INDENT: &str = "  ";

/// 把一行 Markdown 行内标记解析为带样式的 spans。
///
/// 未闭合标记按普通字符输出，保证流式截断输入可渲染。
pub(super) fn inline_spans(text: &str, base: Style) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    let mut spans = Vec::new();
    let mut plain = String::new();
    let mut i = 0;
    while i < chars.len() {
        // 反斜杠转义：\* -> *。
        if chars[i] == '\\' && i + 1 < chars.len() {
            plain.push(chars[i + 1]);
            i += 2;
            continue;
        }
        // 粗体 **text**。
        if chars[i] == '*'
            && chars.get(i + 1) == Some(&'*')
            && let Some(end) = find_pair(&chars, i + 2, "**")
        {
            flush_plain(&mut spans, &mut plain, base);
            let content: String = chars[i + 2..end].iter().collect();
            spans.push(Span::styled(content, base.add_modifier(Modifier::BOLD)));
            i = end + 2;
            continue;
        }
        // 行内代码 `text`。
        if chars[i] == '`'
            && let Some(end) = find_pair(&chars, i + 1, "`")
        {
            flush_plain(&mut spans, &mut plain, base);
            let content: String = chars[i + 1..end].iter().collect();
            spans.push(Span::styled(content, base.fg(MD_INLINE_CODE_FG)));
            i = end + 1;
            continue;
        }
        // 链接 [label](url)：url 省略，只渲染 label。
        if chars[i] == '['
            && let Some(close) = find_pair(&chars, i + 1, "]")
            && chars.get(close + 1) == Some(&'(')
            && let Some(end) = find_pair(&chars, close + 2, ")")
        {
            flush_plain(&mut spans, &mut plain, base);
            let label: String = chars[i + 1..close].iter().collect();
            spans.push(Span::styled(
                label,
                base.fg(MD_LINK_FG).add_modifier(Modifier::UNDERLINED),
            ));
            i = end + 1;
            continue;
        }
        // 斜体 *text* 或 _text_；连续 ** 由粗体分支处理，未闭合时不退化为斜体。
        if (chars[i] == '*' || chars[i] == '_')
            && !(chars[i] == '*' && chars.get(i + 1) == Some(&'*'))
            && let Some(end) = find_pair(&chars, i + 1, &chars[i].to_string())
        {
            flush_plain(&mut spans, &mut plain, base);
            let content: String = chars[i + 1..end].iter().collect();
            spans.push(Span::styled(content, base.add_modifier(Modifier::ITALIC)));
            i = end + 1;
            continue;
        }
        plain.push(chars[i]);
        i += 1;
    }
    flush_plain(&mut spans, &mut plain, base);
    spans
}

/// 把 Markdown 文本渲染为按宽度折行、带统一样式基准的行。
///
/// 内置两空格基准缩进；代码块开关行不输出内容；未闭合块延续到末尾。
pub(super) fn render_markdown(text: &str, base: Style, width: usize) -> Vec<Line<'static>> {
    let started = Instant::now();
    // 极窄终端（width<=2）不注入缩进，避免基准缩进吃掉全部可用宽度。
    let indent = if width > MD_INDENT.len() {
        MD_INDENT
    } else {
        ""
    };
    let inner = width.saturating_sub(indent.len()).max(1);
    let mut lines = Vec::new();
    let mut in_code = false;
    for raw in text.lines() {
        if in_code {
            if raw.trim_start().starts_with("```") {
                in_code = false;
            } else {
                lines.extend(wrap_spans(
                    vec![Span::styled(
                        raw.to_owned(),
                        base.fg(MD_CODE_FG).bg(MD_CODE_BG),
                    )],
                    inner,
                ));
            }
            continue;
        }
        if raw.trim_start().starts_with("```") {
            in_code = true;
            continue;
        }
        if is_horizontal_rule(raw) {
            lines.push(horizontal_line(inner, base));
            continue;
        }
        if let Some((level, content)) = parse_heading(raw) {
            let style = base
                .add_modifier(Modifier::BOLD)
                .fg(MD_HEADING_COLORS[level - 1]);
            lines.extend(wrap_spans(inline_spans(content, style), inner));
            continue;
        }
        if let Some((indent, content)) = parse_unordered(raw) {
            let mut spans = vec![prefix_span(&format!("{}• ", " ".repeat(indent)), base)];
            spans.extend(inline_spans(content, base));
            lines.extend(wrap_spans(spans, inner));
            continue;
        }
        if let Some((indent, number, content)) = parse_ordered(raw) {
            let mut spans = vec![prefix_span(
                &format!("{}{}. ", " ".repeat(indent), number),
                base,
            )];
            spans.extend(inline_spans(content, base));
            lines.extend(wrap_spans(spans, inner));
            continue;
        }
        if let Some((indent, content)) = parse_quote(raw) {
            let style = base.fg(MD_QUOTE_FG).add_modifier(Modifier::ITALIC);
            let mut spans = vec![prefix_span(&format!("{}│ ", " ".repeat(indent)), style)];
            spans.extend(inline_spans(content, style));
            lines.extend(wrap_spans(spans, inner));
            continue;
        }
        lines.extend(wrap_spans(inline_spans(raw, base), inner));
    }
    // 统一加基准缩进；继承该行首个内容 span 的样式，避免带底色块出现视觉缝。
    if !indent.is_empty() {
        for line in &mut lines {
            let style = line.spans.first().map_or(base, |span| span.style);
            line.spans.insert(0, Span::styled(indent.to_owned(), style));
        }
    }
    trace!(
        chars = text.chars().count(),
        elapsed_us = started.elapsed().as_micros(),
        "render markdown"
    );
    lines
}

/// 把多样式 spans 按显示宽度折行，保留各段样式。
///
/// 超宽单项切成多行；零宽/组合字符不触发换行；空 span 不产出。
pub(super) fn wrap_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    for span in spans {
        for ch in span.content.chars() {
            let ch_width = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if ch_width == 0 {
                push_char_to_spans(&mut current, ch, span.style);
                continue;
            }
            if used > 0 && used + ch_width > width {
                lines.push(line_from_spans(std::mem::take(&mut current)));
                used = 0;
            }
            push_char_to_spans(&mut current, ch, span.style);
            used += ch_width;
        }
    }
    if !current.is_empty() {
        lines.push(line_from_spans(current));
    }
    if lines.is_empty() {
        lines.push(line_from_spans(Vec::new()));
    }
    lines
}

/// 由 spans 构造一个 Line（显式字段避免依赖 From 实现）。
fn line_from_spans(spans: Vec<Span<'static>>) -> Line<'static> {
    Line {
        spans,
        style: Style::default(),
        alignment: None,
    }
}

/// 把单个字符追加到当前 spans 末段（样式相同时复用 span，避免碎片化）。
fn push_char_to_spans(spans: &mut Vec<Span<'static>>, ch: char, style: Style) {
    if let Some(last) = spans.last_mut()
        && last.style == style
    {
        last.content.to_mut().push(ch);
    } else {
        spans.push(Span::styled(ch.to_string(), style));
    }
}

/// 把暂存的纯文本刷成一个 span（非空时）。
fn flush_plain(spans: &mut Vec<Span<'static>>, plain: &mut String, base: Style) {
    if !plain.is_empty() {
        spans.push(Span::styled(std::mem::take(plain), base));
    }
}

/// 查找 mark 在 chars[start..] 中首次出现的位置。
fn find_pair(chars: &[char], start: usize, mark: &str) -> Option<usize> {
    let needle: Vec<char> = mark.chars().collect();
    if needle.is_empty() {
        return None;
    }
    (start..=chars.len().saturating_sub(needle.len()))
        .find(|&i| chars[i..i + needle.len()] == needle[..])
}

/// 解析标题，返回（级别 1..6，标题正文）。
fn parse_heading(raw: &str) -> Option<(usize, &str)> {
    let trimmed = raw.trim_start();
    let level = trimmed.chars().take_while(|&ch| ch == '#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &trimmed[level..];
    if !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    Some((level, rest.trim_start()))
}

/// 解析无序列表，返回（缩进空格数，正文）。
fn parse_unordered(raw: &str) -> Option<(usize, &str)> {
    let indent = raw.chars().take_while(|&ch| ch == ' ').count();
    let rest = &raw[indent..];
    for marker in ["- ", "* ", "+ "] {
        if let Some(content) = rest.strip_prefix(marker) {
            return Some((indent, content));
        }
    }
    None
}

/// 解析有序列表，返回（缩进空格数，序号，正文）。
fn parse_ordered(raw: &str) -> Option<(usize, &str, &str)> {
    let indent = raw.chars().take_while(|&ch| ch == ' ').count();
    let rest = &raw[indent..];
    let digits = rest.chars().take_while(|ch| ch.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let number = &rest[..digits];
    let content = rest[digits..].strip_prefix(". ")?;
    Some((indent, number, content))
}

/// 解析引用，返回（缩进空格数，正文）。
fn parse_quote(raw: &str) -> Option<(usize, &str)> {
    let indent = raw.chars().take_while(|&ch| ch == ' ').count();
    let rest = &raw[indent..];
    if rest == ">" {
        return Some((indent, ""));
    }
    let content = rest.strip_prefix("> ")?;
    Some((indent, content))
}

/// 判断是否为水平线（至少三个连续的 - / * / _，允许首尾空白）。
fn is_horizontal_rule(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.len() >= 3
        && (trimmed.chars().all(|ch| ch == '-')
            || trimmed.chars().all(|ch| ch == '*')
            || trimmed.chars().all(|ch| ch == '_'))
}

/// 生成一行水平线，继承所在文本的基调。
fn horizontal_line(width: usize, base: Style) -> Line<'static> {
    line_from_spans(vec![Span::styled(
        "─".repeat(width.max(1)),
        base.add_modifier(Modifier::DIM),
    )])
}

/// 生成列表符号前缀 span。
fn prefix_span(text: &str, base: Style) -> Span<'static> {
    Span::styled(text.to_owned(), base.fg(MD_LINK_FG))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .map(|line| line_text(line))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn inline_bold_italic_code_and_link() {
        let spans = inline_spans("**b** *i* `c` [x](url)", Style::default());
        assert!(
            spans
                .iter()
                .any(|s| s.content == "b" && s.style.add_modifier.contains(Modifier::BOLD))
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "i" && s.style.add_modifier.contains(Modifier::ITALIC))
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "c" && s.style.fg == Some(MD_INLINE_CODE_FG))
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "x" && s.style.add_modifier.contains(Modifier::UNDERLINED))
        );
        assert!(
            !spans.iter().any(|s| s.content.contains("url")),
            "link url must be omitted"
        );
    }

    #[test]
    fn unclosed_markers_stay_literal() {
        let spans = inline_spans("**bo `co [label](", Style::default());
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "**bo `co [label](");
    }

    #[test]
    fn block_elements_render_with_prefixes() {
        let rendered = text_of(&render_markdown(
            "# T\n- a\n2. b\n> q\n***",
            Style::default(),
            40,
        ));
        assert!(rendered.contains("T"), "{rendered}");
        assert!(rendered.contains("• a"), "{rendered}");
        assert!(rendered.contains("2. b"), "{rendered}");
        assert!(rendered.contains("│ q"), "{rendered}");
        assert!(rendered.contains('─'), "{rendered}");
    }

    #[test]
    fn every_line_has_two_space_indent() {
        let lines = render_markdown("# T\nplain\n- a", Style::default(), 40);
        assert_eq!(lines.len(), 3);
        for line in &lines {
            let text = line_text(line);
            assert!(text.starts_with("  "), "missing indent: {text:?}");
        }
    }

    #[test]
    fn code_block_keeps_indent_and_skips_fences() {
        let rendered = text_of(&render_markdown(
            "```\n  let x = 1;\n```",
            Style::default(),
            40,
        ));
        assert!(!rendered.contains("```"), "{rendered}");
        assert!(rendered.contains("  let x = 1;"), "{rendered}");
    }

    #[test]
    fn unclosed_code_block_runs_to_end() {
        let rendered = text_of(&render_markdown("```\nline", Style::default(), 40));
        assert!(rendered.contains("line"), "{rendered}");
    }

    #[test]
    fn wrap_spans_handles_wide_and_zero_width() {
        let spans = vec![Span::raw("中"), Span::raw("\u{0301}"), Span::raw("abc")];
        let lines = wrap_spans(spans, 2);
        assert!(lines.len() >= 2, "wide char should wrap: {lines:?}");
        let joined: String = lines.iter().map(|line| line_text(line)).collect();
        assert!(joined.contains('中'));
        assert!(joined.contains("abc"));
    }

    #[test]
    fn wrap_spans_empty_input_yields_one_empty_line() {
        let lines = wrap_spans(Vec::new(), 10);
        assert_eq!(lines.len(), 1);
        assert!(line_text(&lines[0]).is_empty());
    }
}
