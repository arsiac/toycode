//! 批量精确替换的匹配核心。

use serde::Deserialize;
use thiserror::Error;
use tracing::{debug, warn};
use unicode_normalization::UnicodeNormalization;

/// 一次 edit 中的一个替换项。
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct EditItem {
    /// 待替换的原文，必须在文件中恰好出现一次。
    pub(crate) old_text: String,
    /// 替换后的文本。
    pub(crate) new_text: String,
}

/// 批量匹配失败原因，展示文案为英文。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(crate) enum EditError {
    /// 未提供任何编辑项。
    #[error("no edits provided")]
    EmptyEdits,
    /// 某项 old_text 为空串。
    #[error("edits[{index}] old_text must not be empty")]
    EmptyOldText { index: usize },
    /// 某项 old_text 未在原文命中。
    #[error("edits[{index}] not found in file")]
    NotFound { index: usize },
    /// 某项 old_text 出现多次。
    #[error(
        "edits[{index}] old_text is not unique (found {occurrences} occurrences); add surrounding context to make it unique"
    )]
    NotUnique { index: usize, occurrences: usize },
    /// 两项命中区间在原文上重叠。
    #[error("edits[{first}] and edits[{second}] overlap; merge them into one edit")]
    Overlap { first: usize, second: usize },
    /// 整批应用后文本与原文逐字节相同。
    #[error("no changes made; result equals original")]
    NoChange,
}

/// 物理归一化文本并产出「输出字节起点 → 原文字节区间」映射，只用于比较定位。
fn normalize(text: &str) -> (String, Vec<(usize, usize, usize)>) {
    // 逐字符归一化：BOM 剥离、CRLF/CR 归一为单个 LF、智能引号/破折号/特殊空格映射、NFKC。
    // 映射按输出字节顺序记录，模糊命中换算直接用字节偏移定位。
    let mut tokens: Vec<(char, usize, usize)> = Vec::new();
    let mut is_first = true;
    let mut chars = text.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        if is_first && c == '\u{FEFF}' {
            is_first = false;
            continue;
        }
        is_first = false;
        if c == '\r' {
            // CRLF 归一为单个换行（跳过紧随的 \n）；孤立 \r 保留为 \n。
            let len = if chars.peek().is_some_and(|(_, next)| *next == '\n') {
                chars.next();
                2
            } else {
                1
            };
            tokens.push(('\n', index, len));
            continue;
        }
        let mapped = match c {
            '\u{2018}' | '\u{2019}' => '\'',
            '\u{201C}' | '\u{201D}' => '"',
            '\u{2013}' | '\u{2014}' | '\u{2015}' | '\u{2212}' => '-',
            '\u{00A0}' | '\u{2007}' | '\u{202F}' => ' ',
            _ => c,
        };
        let len = c.len_utf8();
        for composed in mapped.nfkc() {
            tokens.push((composed, index, len));
        }
    }
    // 逐行组装并 trim_end，映射记录输出字节起点与原文字节区间。
    let mut out = String::new();
    let mut map: Vec<(usize, usize, usize)> = Vec::new();
    let mut line: Vec<(char, usize, usize)> = Vec::new();
    let flush = |line: &mut Vec<(char, usize, usize)>,
                 out: &mut String,
                 map: &mut Vec<(usize, usize, usize)>| {
        while line
            .last()
            .is_some_and(|(last, _, _)| *last == ' ' || *last == '\t')
        {
            line.pop();
        }
        for (c, offset, len) in line {
            let out_pos = out.len();
            out.push(*c);
            map.push((out_pos, *offset, *len));
        }
    };
    for (c, offset, len) in tokens {
        if c == '\n' {
            flush(&mut line, &mut out, &mut map);
            let out_pos = out.len();
            out.push('\n');
            map.push((out_pos, offset, len));
            line.clear();
        } else {
            line.push((c, offset, len));
        }
    }
    flush(&mut line, &mut out, &mut map);
    (out, map)
}

/// 模糊命中：归一化文本中唯一命中，换算回原始字节区间；返回 (命中区间, 出现次数)。
fn fuzzy_find(original: &str, old_text: &str) -> (Option<(usize, usize)>, usize) {
    let (norm_text, text_map) = normalize(original);
    let (norm_old, _) = normalize(old_text);
    if norm_old.is_empty() {
        return (None, 0);
    }
    let mut found = None;
    let mut occurrences = 0;
    for (start, _) in norm_text.match_indices(&norm_old) {
        occurrences += 1;
        if found.is_none() {
            found = Some(start);
        }
    }
    if occurrences != 1 {
        // 多处命中不猜测，交由上层报 not unique。
        return (None, occurrences);
    }
    let start = found.unwrap();
    let end = start + norm_old.len();
    // 字节偏移直接定位：头条目 out_start == start，尾条目为 end 前最后一个字符。
    let head_index = text_map
        .binary_search_by_key(&start, |entry| entry.0)
        .unwrap();
    let head = text_map[head_index];
    let tail = text_map[..text_map.len()]
        .partition_point(|entry| entry.0 < end)
        .checked_sub(1)
        .map(|index| text_map[index])
        .unwrap_or(head);
    let range = (head.1, tail.1 + tail.2 - head.1);
    (Some(range), 1)
}

/// 在原文上批量应用替换：每项唯一命中、互不重叠，输出新文本。
pub(crate) fn apply_edits(
    original: &str,
    edits: &[EditItem],
    path: &str,
) -> Result<String, EditError> {
    if edits.is_empty() {
        return Err(EditError::EmptyEdits);
    }
    // 收集命中区间（基于原始文本坐标），精确优先，仅对未命中的项走归一化重试。
    let mut hits: Vec<(usize, usize, usize, &str)> = Vec::with_capacity(edits.len());
    for (index, edit) in edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            return Err(EditError::EmptyOldText { index });
        }
        let mut found = None;
        let mut occurrences = 0;
        for (start, _) in original.match_indices(&edit.old_text) {
            occurrences += 1;
            if found.is_none() {
                found = Some(start);
            }
        }
        if occurrences == 0 {
            let (hit, fuzzy_occurrences) = fuzzy_find(original, &edit.old_text);
            if let Some((start, len)) = hit {
                debug!("edit fuzzy matched edits[{}] in {}", index, path);
                hits.push((index, start, len, edit.new_text.as_str()));
                continue;
            }
            if fuzzy_occurrences > 1 {
                return Err(EditError::NotUnique {
                    index,
                    occurrences: fuzzy_occurrences,
                });
            }
            return Err(EditError::NotFound { index });
        }
        if occurrences > 1 {
            return Err(EditError::NotUnique { index, occurrences });
        }
        hits.push((
            index,
            found.unwrap(),
            edit.old_text.len(),
            edit.new_text.as_str(),
        ));
    }
    hits.sort_by_key(|hit| hit.1);
    for window in hits.windows(2) {
        let (first, prev_start, prev_len, _) = window[0];
        let (second, cur_start, _, _) = window[1];
        if prev_start + prev_len > cur_start {
            return Err(EditError::Overlap { first, second });
        }
    }
    // 逆序替换，避免偏移失效；区间外字节原样保留。
    let mut updated = original.to_owned();
    for (_, start, len, new_text) in hits.iter().rev() {
        updated.replace_range(*start..*start + *len, new_text);
    }
    if updated == original {
        return Err(EditError::NoChange);
    }
    Ok(updated)
}

/// unified diff 范围标签：count 为 1 时省略计数，为 0 时行号即锚点行（不再偏移）。
fn range_label(start: usize, count: usize) -> String {
    if count == 1 {
        format!("{start}")
    } else if count == 0 {
        format!("{start},0")
    } else {
        format!("{start},{count}")
    }
}

/// 生成行级 unified diff（context 4 行），返回 diff 文本与首个变化行号（1-based）。
/// 大文件直接跳过，避免全量 LCS 的 O(n*m) 内存与时间开销。
pub(crate) fn generate_diff(original: &str, updated: &str) -> (String, usize) {
    const MAX_DIFF_LINES: usize = 4_000;
    let a: Vec<&str> = original.lines().collect();
    let b: Vec<&str> = updated.lines().collect();
    if a.len() + b.len() > MAX_DIFF_LINES {
        warn!(
            "skip diff for large file: {} + {} lines exceeds limit",
            a.len(),
            b.len()
        );
        return (String::new(), 1);
    }
    // LCS 动态规划，回溯出 equal/delete/insert 操作序列。
    let mut dp = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            dp[i][j] = if a[i] == b[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    let mut ops: Vec<(u8, usize, usize)> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            ops.push((0, i, j));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            ops.push((1, i, 0));
            i += 1;
        } else {
            ops.push((2, 0, j));
            j += 1;
        }
    }
    while i < a.len() {
        ops.push((1, i, 0));
        i += 1;
    }
    while j < b.len() {
        ops.push((2, 0, j));
        j += 1;
    }
    let first_changed = ops
        .iter()
        .filter(|op| op.0 != 0)
        .map(|op| match op.0 {
            1 => op.1 + 1,
            _ => op.2 + 1,
        })
        .next()
        .unwrap_or(1);
    // 按变化段聚合 hunks，context 4 行。
    const CONTEXT: usize = 4;
    let mut diff = String::new();
    let mut idx = 0;
    while idx < ops.len() {
        if ops[idx].0 == 0 {
            idx += 1;
            continue;
        }
        let start = idx.saturating_sub(CONTEXT);
        let mut end = idx;
        while end < ops.len() && ops[end].0 == 0 {
            end += 1;
        }
        end = (end + CONTEXT).min(ops.len());
        let (mut a_start, mut b_start) = (usize::MAX, usize::MAX);
        let (mut a_count, mut b_count) = (0, 0);
        for &(tag, ai, bi) in &ops[start..end] {
            match tag {
                0 => {
                    a_start = a_start.min(ai);
                    b_start = b_start.min(bi);
                    a_count += 1;
                    b_count += 1;
                }
                1 => {
                    a_start = a_start.min(ai);
                    a_count += 1;
                }
                _ => {
                    b_start = b_start.min(bi);
                    b_count += 1;
                }
            }
        }
        // 纯插入段无原文行锚点时，用前一个 equal 的行号定位插入点（已是 1-based）。
        if a_start == usize::MAX {
            a_start = ops[..start]
                .iter()
                .rev()
                .find_map(|op| match op.0 {
                    0 => Some(op.1 + 1),
                    _ => None,
                })
                .unwrap_or(0);
        }
        if b_start == usize::MAX {
            b_start = ops[..start]
                .iter()
                .rev()
                .find_map(|op| match op.0 {
                    0 => Some(op.2 + 1),
                    _ => None,
                })
                .unwrap_or(0);
        }
        // count 为 0 时行号即锚点行，否则按 0-based 起点 +1。
        let a_label = if a_count == 0 { a_start } else { a_start + 1 };
        let b_label = if b_count == 0 { b_start } else { b_start + 1 };
        diff.push_str(&format!(
            "@@ -{} +{} @@\n",
            range_label(a_label, a_count),
            range_label(b_label, b_count)
        ));
        for &(tag, ai, bi) in &ops[start..end] {
            match tag {
                0 => diff.push_str(&format!(" {}\n", a[ai])),
                1 => diff.push_str(&format!("-{}\n", a[ai])),
                _ => diff.push_str(&format!("+{}\n", b[bi])),
            }
        }
        idx = end;
    }
    (diff, first_changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(old: &str, new: &str) -> EditItem {
        EditItem {
            old_text: old.to_owned(),
            new_text: new.to_owned(),
        }
    }

    #[test]
    fn applies_multiple_non_overlapping_blocks() {
        let result = apply_edits(
            "one two three",
            &[item("one", "1"), item("three", "3")],
            "t",
        )
        .unwrap();
        assert_eq!(result, "1 two 3");
    }

    #[test]
    fn rejects_empty_edits() {
        assert_eq!(apply_edits("abc", &[], "t"), Err(EditError::EmptyEdits));
    }

    #[test]
    fn rejects_empty_old_text() {
        let error = apply_edits("abc", &[item("", "x")], "t").unwrap_err();
        assert_eq!(error, EditError::EmptyOldText { index: 0 });
        assert!(error.to_string().contains("edits[0]"));
    }

    #[test]
    fn rejects_missing_and_ambiguous_with_index() {
        let missing = apply_edits("abc", &[item("z", "x")], "t").unwrap_err();
        assert!(missing.to_string().contains("edits[0] not found"));
        let ambiguous = apply_edits("abab", &[item("ab", "x")], "t").unwrap_err();
        assert!(
            ambiguous
                .to_string()
                .contains("edits[0] old_text is not unique")
        );
        assert!(ambiguous.to_string().contains("found 2 occurrences"));
    }

    #[test]
    fn fuzzy_ambiguous_hit_reports_not_unique() {
        // 原文两处智能引号、old_text 用直引号：精确失败后模糊空间多处命中，报 not unique 而非 not found。
        let error = apply_edits(
            "\u{201C}x\u{201D} \u{201C}x\u{201D}",
            &[item("\"x\"", "y")],
            "t",
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("edits[0] old_text is not unique")
        );
        assert!(error.to_string().contains("found 2 occurrences"));
        assert!(!error.to_string().contains("not found"));
    }

    #[test]
    fn rejects_overlapping_blocks() {
        let error = apply_edits(
            "one two three",
            &[item("one two", "X"), item("two three", "Y")],
            "t",
        )
        .unwrap_err();
        assert_eq!(
            error,
            EditError::Overlap {
                first: 0,
                second: 1
            }
        );
        assert!(error.to_string().contains("merge them into one edit"));
    }

    #[test]
    fn rejects_no_change() {
        assert_eq!(
            apply_edits("abc", &[item("abc", "abc")], "t"),
            Err(EditError::NoChange)
        );
        // 部分项相同而整体变化时允许。
        assert_eq!(
            apply_edits("abc", &[item("ab", "ab"), item("c", "C")], "t").unwrap(),
            "abC"
        );
    }

    #[test]
    fn keeps_text_outside_hits_byte_exact() {
        let original = "alpha\r\nbeta\r\n";
        let result = apply_edits(original, &[item("beta", "BETA")], "t").unwrap();
        assert_eq!(result, "alpha\r\nBETA\r\n");
    }

    #[test]
    fn fuzzy_match_tolerates_crlf_and_trailing_space() {
        // 精确失败后靠 CRLF/行尾空白容错命中，未改动字节保真。
        let original = "alpha\r\nbeta   \r\n";
        let result = apply_edits(original, &[item("beta", "BETA")], "t").unwrap();
        assert_eq!(result, "alpha\r\nBETA   \r\n");
    }

    #[test]
    fn fuzzy_match_crlf_old_text_with_newline() {
        // old_text 含换行：CRLF 不得产生双换行，命中区间换算回原始字节。
        let original = "a\r\nb\r\n";
        let result = apply_edits(original, &[item("a\nb", "A\nB")], "t").unwrap();
        assert_eq!(result, "A\nB\r\n");
    }

    #[test]
    fn fuzzy_match_tolerates_smart_quotes_and_dashes() {
        let original = "say \u{201C}hi\u{201D} \u{2014} went";
        let result = apply_edits(original, &[item("say \"hi\" - went", "OK")], "t").unwrap();
        assert_eq!(result, "OK");
    }

    #[test]
    fn fuzzy_match_tolerates_multibyte_text() {
        // CJK 原文：字节偏移不得当字符索引用，替换位置正确且不 panic。
        let original = "说\u{201C}你好\u{201D}";
        let result = apply_edits(original, &[item("说\"你好\"", "OK")], "t").unwrap();
        assert_eq!(result, "OK");
    }

    #[test]
    fn fuzzy_match_tolerates_bom() {
        let original = "\u{FEFF}one two";
        let result = apply_edits(original, &[item("one", "ONE")], "t").unwrap();
        assert_eq!(result, "\u{FEFF}ONE two");
    }

    #[test]
    fn fuzzy_mixed_with_precise_hit_in_one_batch() {
        // 同一批内一项精确命中、一项靠行尾空白容错命中，两处都正确且字节保真。
        let original = "one\r\ntwo\r\n";
        let result =
            apply_edits(original, &[item("one", "ONE"), item("two ", "TWO")], "t").unwrap();
        assert_eq!(result, "ONE\r\nTWO\r\n");
    }

    #[test]
    fn generate_diff_small_change_has_hunk() {
        let original: String = (1..=12).map(|i| format!("l{i}\n")).collect();
        let updated: String = (1..=12)
            .map(|i| {
                if i == 7 {
                    "changed\n".to_owned()
                } else {
                    format!("l{i}\n")
                }
            })
            .collect();
        let (diff, first) = generate_diff(&original, &updated);
        assert_eq!(first, 7);
        assert!(diff.contains("@@ -3,7 +3,7 @@"), "actual: {diff}");
        assert!(diff.contains("-l7"));
        assert!(diff.contains("+changed"));
    }

    #[test]
    fn generate_diff_skips_large_files() {
        let original: String = (0..3000).map(|i| format!("line {i}\n")).collect();
        let updated = format!("head\n{}", original);
        let (diff, _) = generate_diff(&original, &updated);
        assert!(diff.is_empty(), "large file diff should be skipped");
    }

    #[test]
    fn generate_diff_insertion_anchor_label() {
        let original = "a\nb\n";
        let updated = "a\nX\nb\n";
        let (diff, _) = generate_diff(original, updated);
        // 插入段带上下文：a 侧 2 行，b 侧 3 行。
        assert!(diff.contains("@@ -1,2 +1,3 @@"), "actual: {diff}");
        assert!(diff.contains(" a"));
        assert!(diff.contains(" b"));
        assert!(diff.contains("+X"));
    }
}
