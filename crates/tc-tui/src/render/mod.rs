//! 差量渲染：按状态绘制 transcript 与底部 dock。

use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tracing::trace;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use serde_json::Value;

use crate::view::{
    Entry, MAX_COMPLETION_VISIBLE, MAX_MODEL_VISIBLE, ScrollState, Selection, SelectionPoint,
    ViewState, command_description,
};

mod dialogs;
mod footer;
mod history;
mod markdown;
mod selection;
mod status;
mod text;
mod tool;

#[cfg(test)]
mod tests;

use dialogs::*;
use footer::*;
use history::*;
use markdown::*;

pub(crate) use history::HistoryCache;
use status::*;
use text::*;
use tool::*;

pub(crate) use selection::{highlight_selection, selection_text, word_selection_at};

/// 绘制一帧。
pub fn draw(frame: &mut Frame, view: &mut ViewState) {
    let frame_start = Instant::now();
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
    // 模型选择器 / 参数弹窗接管底部输入区：按内容行数估算面板高度，至少保留历史与状态各一行。
    let panel_height = if let Some(selector) = view.model_selector.as_ref() {
        let visible = selector.filtered.len().min(MAX_MODEL_VISIBLE);
        // 面板：边框 2 + 搜索 1 + 留白 1 + 候选 + 计数 1 + 帮助 1，状态行另占一行与间距。
        let status = if selector.status.is_empty() { 0 } else { 2 };
        ((visible + 7 + status) as u16)
            .min(frame.area().height.saturating_sub(2))
            .max(5)
    } else if let Some(selector) = view.tune_selector.as_ref() {
        // 面板：上下横线 2 + 字段行 + 帮助 1。
        ((selector.fields.len() + 3) as u16)
            .min(frame.area().height.saturating_sub(2))
            .max(5)
    } else {
        0
    };
    let panel_open = view.model_selector.is_some() || view.tune_selector.is_some();
    let chunks = if panel_open {
        Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(panel_height),
        ])
        .split(frame.area())
    } else {
        Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(input_lines as u16 + 2),
            Constraint::Length(completion_height),
            Constraint::Length(2),
        ])
        .split(frame.area())
    };
    let (transcript, status, editor, completion, footer) = if panel_open {
        (
            chunks[0],
            chunks[1],
            Rect::default(),
            Rect::default(),
            Rect::default(),
        )
    } else {
        (chunks[0], chunks[1], chunks[2], chunks[3], chunks[4])
    };

    // 恢复面板停靠在历史区域内：左侧显示选中会话预览，右侧是会话列表。
    let (history_area, resume_area) = if view.resume_selector.is_some() {
        let parts = Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)])
            .split(transcript);
        (parts[0], Some(parts[1]))
    } else {
        (transcript, None)
    };

    let notice = view.notice_text().map(str::to_owned);
    let text_width = history_area.width as usize;
    // 仅 entries 段缓存；流式 pending/queued 每帧增量渲染，滚动与光标移动命中缓存。
    let mut cache_hit = true;
    if view.history_cache.revision != view.history_revision
        || view.history_cache.width != text_width
        || view.has_live_elapsed_tool()
    {
        cache_hit = false;
        // 抽屉打开时 preview_entries 替代 transcript，但始终用同一套历史渲染，保留背景与颜色。
        let rebuild_start = Instant::now();
        let revision = view.history_revision;
        let mut lines = build_entry_lines(view, text_width);
        if let Some(selection) = view.selection {
            highlight_selection(&mut lines, selection);
        }
        trace!(
            elapsed_us = rebuild_start.elapsed().as_micros(),
            "build entry lines"
        );
        view.history_cache = HistoryCache {
            revision,
            width: text_width,
            lines,
        };
    }

    let segments = history_segments(view, &view.history_cache.lines, text_width);
    let total_lines = segments.total();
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
    // 行已按 offset 切片，scroll 必须归零以免双重偏移；wrap 为 no-op（行已按宽度预折）。
    // 有 selection 时走完整行以覆盖 pending 段反显，其余帧只克隆可见窗口。
    let mut window = if view.selection.is_some() {
        let mut full = segments.full_lines();
        if let Some(selection) = view.selection {
            highlight_selection(&mut full, selection);
        }
        let end = (offset + visible).min(full.len());
        full[offset..end].to_vec()
    } else {
        segments.visible_window(offset, visible)
    };
    // 流式光标为绘制期 overlay，不进入行内容，避免污染复制与两路径相等测试。
    let (_, pending_end) = segments.pending_range();
    let last_index = offset + window.len().saturating_sub(1);
    if !view.pending.is_empty()
        && view.queued.is_empty()
        && last_index == pending_end.saturating_sub(1)
        && let Some(last) = window.last_mut()
    {
        last.spans
            .push(Span::styled("▍", Style::default().fg(Color::Cyan)));
    }
    frame.render_widget(
        Paragraph::new(window)
            .wrap(Wrap { trim: false })
            .scroll((0, 0)),
        history_area,
    );
    if resume_area.is_none() && max_scroll > 0 {
        draw_scrollbar(frame, history_area, visible, total_lines, offset);
    }
    // 运行中指示器嵌在 editor 顶边框，状态行只保留瞬时提示，避免轮次重复。
    let status_text = if view.running {
        notice.unwrap_or_default()
    } else {
        notice.unwrap_or_else(|| view.status.clone())
    };
    frame.render_widget(Paragraph::new(status_text), status);
    if !panel_open {
        frame.render_widget(
            Block::default()
                .borders(Borders::TOP | Borders::BOTTOM)
                .title(running_title(view, editor.width)),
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
            let width = completion.width as usize;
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
                    // 正常宽度下命令名与箭头完整，仅说明按剩余窗口宽度硬截断。
                    let head = format!("{prefix}{name}  ");
                    let desc_width = width.saturating_sub(display_width(&head));
                    let desc = truncate_display_width(command_description(name), desc_width);
                    Line::from(vec![
                        Span::styled(head, style),
                        Span::styled(desc, Style::default().fg(Color::DarkGray)),
                    ])
                })
                .collect();
            frame.render_widget(Paragraph::new(items), completion);
        }
        frame.render_widget(Paragraph::new(build_footer(view, footer.width)), footer);
    }
    if view.model_selector.is_some() {
        draw_model_selector(frame, view, chunks[2]);
    }
    if view.tune_selector.is_some() {
        draw_tune_selector(frame, view, chunks[2]);
    }
    if let Some(area) = resume_area {
        draw_resume_list(frame, view, area);
    }
    trace!(
        elapsed_us = frame_start.elapsed().as_micros(),
        cache_hit, "draw frame"
    );
}

/// 取最后一条助手消息的渲染后文本，供无选择时复制（所见即所得，与 selection_text 同口径）。
pub(crate) fn rendered_last_assistant_text(view: &ViewState, width: usize) -> Option<String> {
    let raw = view.last_assistant_text()?;
    let rendered = render_markdown(raw, Style::default(), width);
    let lines = rendered.iter().map(|line| line_text(line)).collect();
    Some(normalize_copied_text(lines))
}
