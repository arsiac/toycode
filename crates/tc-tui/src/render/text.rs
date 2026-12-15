// 文本显示宽度与字符索引工具。

use super::*;

/// 按终端显示宽度截断，避免 CJK 宽字符被按字符数截断造成错位。
pub(super) fn truncate_display_width(text: &str, width: usize) -> String {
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

pub(super) fn display_width(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

/// 显示列映射到字符索引；宽字符占两列，取覆盖该列的字符起点。
pub(super) fn column_to_char_index(text: &str, column: u16) -> usize {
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
pub(super) fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// 把逐行文本规整为复制文本：逐行去尾部空白，整体去首尾空白。
pub(super) fn normalize_copied_text(lines: Vec<String>) -> String {
    lines
        .into_iter()
        .map(|line| line.trim_end().to_owned())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

