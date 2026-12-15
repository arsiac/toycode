// 历史区文本选择。

use super::*;

impl ViewState {
    /// 设置历史区文本选择，并使历史行缓存失效。
    pub(crate) fn set_selection(&mut self, selection: Option<Selection>) {
        self.selection = selection;
        self.invalidate_history();
    }

    /// 以屏幕绝对坐标建立选择锚点；抽屉打开或坐标不在历史区内时不建立。
    pub(crate) fn begin_selection(&mut self, column: u16, row: u16) -> bool {
        if self.preview_entries.is_some() {
            self.set_selection(None);
            return false;
        }
        let Some(point) = self.point_from_screen(column, row) else {
            return false;
        };
        self.set_selection(Some(Selection {
            anchor: point,
            focus: point,
        }));
        true
    }

    /// 清除历史区文本选择。
    pub(crate) fn clear_selection(&mut self) {
        self.set_selection(None);
    }

    /// 取最后一条助手消息的原始文本，作为渲染后复制的输入来源。
    pub(crate) fn last_assistant_text(&self) -> Option<&str> {
        self.entries.iter().rev().find_map(|entry| match entry {
            Entry::Assistant(text) => Some(text.as_str()),
            _ => None,
        })
    }

    /// 屏幕绝对坐标转内容坐标；不在历史区内返回 `None`。
    pub(crate) fn point_from_screen(&self, column: u16, row: u16) -> Option<SelectionPoint> {
        let (origin_x, origin_y) = self.history_origin;
        let (width, height) = self.viewport;
        let rel_x = column.checked_sub(origin_x)?;
        let rel_y = row.checked_sub(origin_y)?;
        if rel_x >= width || rel_y >= height {
            return None;
        }
        Some(SelectionPoint {
            line: self.scroll_offset + rel_y as usize,
            column: rel_x,
        })
    }

    /// 屏幕绝对坐标转内容坐标，但把越界部分夹到历史区内；用于拖拽越过边界时延伸选择。
    pub(crate) fn clamped_point_from_screen(
        &self,
        column: u16,
        row: u16,
    ) -> Option<SelectionPoint> {
        let (origin_x, origin_y) = self.history_origin;
        let (width, height) = self.viewport;
        if width == 0 || height == 0 {
            return None;
        }
        let rel_x = column.saturating_sub(origin_x).min(width - 1);
        let rel_y = row.saturating_sub(origin_y).min(height - 1);
        Some(SelectionPoint {
            line: self.scroll_offset + rel_y as usize,
            column: rel_x,
        })
    }

    /// 更新选择焦点，坐标越界时夹到历史区内。
    pub(crate) fn update_selection_focus_clamped(&mut self, column: u16, row: u16) {
        let Some(point) = self.clamped_point_from_screen(column, row) else {
            return;
        };
        let changed = match self.selection.as_mut() {
            Some(selection) if selection.focus != point => {
                selection.focus = point;
                true
            }
            _ => false,
        };
        if changed {
            self.invalidate_history();
        }
    }

    /// 指针相对历史区可见上下缘的方向：-1 顶缘、0 区内、1 底缘。
    pub(crate) fn edge_direction(&self, row: u16) -> i8 {
        let (_, origin_y) = self.history_origin;
        let bottom = origin_y + self.viewport.1.saturating_sub(1);
        if row <= origin_y {
            -1
        } else if row >= bottom {
            1
        } else {
            0
        }
    }

    /// 选择滚动一行，返回是否实际移动。
    pub(crate) fn scroll_selection(&mut self, delta: isize) -> bool {
        let before = self.scroll_offset;
        let next = (before as isize + delta).max(0) as usize;
        let next = next.min(self.history_max_scroll);
        if next == before {
            return false;
        }
        self.scroll_offset = next;
        self.scroll = if next >= self.history_max_scroll {
            ScrollState::Follow
        } else {
            ScrollState::Fixed(next)
        };
        true
    }

}

