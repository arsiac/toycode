//! 鼠标选择手势：从 crossterm 的鼠标事件识别拖拽释放与多击释放。

use std::time::{Duration, Instant};

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

/// 两次点击判定为多击的时间窗。
const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(500);

/// 一次值得复制的鼠标手势。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gesture {
    /// 不构成复制手势。
    None,
    /// 左键拖拽后释放。
    DragRelease,
    /// 双击或三击后释放，附击数与点击位置。
    MultiClick {
        /// 连击次数。
        clicks: u8,
        /// 点击的列（终端绝对坐标）。
        column: u16,
        /// 点击的行（终端绝对坐标）。
        row: u16,
    },
}

/// 识别选择手势的状态机。
#[derive(Debug, Default)]
pub struct SelectionGesture {
    pressed: Option<Pressed>,
    moved: bool,
    last_click: Option<LastClick>,
}

#[derive(Debug, Clone, Copy)]
struct Pressed {
    column: u16,
    row: u16,
    clicks: u8,
}

#[derive(Debug, Clone, Copy)]
struct LastClick {
    time: Instant,
    column: u16,
    row: u16,
    clicks: u8,
}

impl SelectionGesture {
    /// 创建空手势状态。
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入一个鼠标事件，返回本次是否构成值得复制的手势。
    pub fn feed(&mut self, event: MouseEvent, now: Instant) -> Gesture {
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let clicks = self
                    .last_click
                    .filter(|last| {
                        now.duration_since(last.time) <= MULTI_CLICK_WINDOW
                            && last.column.abs_diff(event.column) <= 1
                            && last.row == event.row
                    })
                    .map_or(1, |last| last.clicks + 1);
                self.last_click = Some(LastClick {
                    time: now,
                    column: event.column,
                    row: event.row,
                    clicks,
                });
                self.pressed = Some(Pressed {
                    column: event.column,
                    row: event.row,
                    clicks,
                });
                self.moved = false;
                Gesture::None
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(pressed) = self.pressed
                    && (pressed.column != event.column || pressed.row != event.row)
                {
                    self.moved = true;
                }
                Gesture::None
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let Some(pressed) = self.pressed.take() else {
                    return Gesture::None;
                };
                if self.moved {
                    Gesture::DragRelease
                } else if pressed.clicks >= 2 {
                    Gesture::MultiClick {
                        clicks: pressed.clicks,
                        column: pressed.column,
                        row: pressed.row,
                    }
                } else {
                    Gesture::None
                }
            }
            _ => Gesture::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::MouseButton;

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }
    }

    fn down(g: &mut SelectionGesture, x: u16, y: u16, t: u64) -> Gesture {
        g.feed(
            mouse(MouseEventKind::Down(MouseButton::Left), x, y),
            Instant::now() + Duration::from_millis(t),
        )
    }

    fn drag(g: &mut SelectionGesture, x: u16, y: u16, t: u64) -> Gesture {
        g.feed(
            mouse(MouseEventKind::Drag(MouseButton::Left), x, y),
            Instant::now() + Duration::from_millis(t),
        )
    }

    fn up(g: &mut SelectionGesture, x: u16, y: u16, t: u64) -> Gesture {
        g.feed(
            mouse(MouseEventKind::Up(MouseButton::Left), x, y),
            Instant::now() + Duration::from_millis(t),
        )
    }

    #[test]
    fn drag_release_is_a_gesture() {
        let mut g = SelectionGesture::new();
        assert_eq!(down(&mut g, 5, 5, 0), Gesture::None);
        assert_eq!(drag(&mut g, 9, 5, 10), Gesture::None);
        assert_eq!(up(&mut g, 9, 5, 20), Gesture::DragRelease);
    }

    #[test]
    fn single_click_is_not_a_gesture() {
        let mut g = SelectionGesture::new();
        assert_eq!(down(&mut g, 20, 8, 0), Gesture::None);
        assert_eq!(up(&mut g, 20, 8, 10), Gesture::None);
    }

    #[test]
    fn double_click_is_a_gesture() {
        let mut g = SelectionGesture::new();
        assert_eq!(down(&mut g, 20, 8, 0), Gesture::None);
        assert_eq!(up(&mut g, 20, 8, 10), Gesture::None);
        assert_eq!(down(&mut g, 20, 8, 100), Gesture::None);
        assert_eq!(
            up(&mut g, 20, 8, 110),
            Gesture::MultiClick {
                clicks: 2,
                column: 20,
                row: 8
            }
        );
    }

    #[test]
    fn click_outside_window_resets_count() {
        let mut g = SelectionGesture::new();
        down(&mut g, 20, 8, 0);
        up(&mut g, 20, 8, 10);
        down(&mut g, 20, 8, 1000);
        assert_eq!(up(&mut g, 20, 8, 1010), Gesture::None);
    }

    #[test]
    fn release_without_press_is_not_a_gesture() {
        let mut g = SelectionGesture::new();
        assert_eq!(up(&mut g, 1, 1, 0), Gesture::None);
    }

    #[test]
    fn wheel_and_right_button_are_not_gestures() {
        let mut g = SelectionGesture::new();
        assert_eq!(
            g.feed(mouse(MouseEventKind::ScrollUp, 3, 3), Instant::now()),
            Gesture::None
        );
        assert_eq!(
            g.feed(
                mouse(MouseEventKind::Down(MouseButton::Right), 4, 4),
                Instant::now()
            ),
            Gesture::None
        );
        assert_eq!(
            g.feed(
                mouse(MouseEventKind::Drag(MouseButton::Right), 6, 4),
                Instant::now()
            ),
            Gesture::None
        );
        assert_eq!(
            g.feed(
                mouse(MouseEventKind::Up(MouseButton::Right), 6, 4),
                Instant::now()
            ),
            Gesture::None
        );
    }

    #[test]
    fn motion_without_moving_is_not_a_gesture() {
        let mut g = SelectionGesture::new();
        down(&mut g, 4, 4, 0);
        drag(&mut g, 4, 4, 10);
        assert_eq!(up(&mut g, 4, 4, 20), Gesture::None);
    }
}
