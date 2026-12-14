// 运行中指示器：转圈动画、当前轮次与耗时，作为输入框顶边框的 title。

use std::time::Duration;

use super::*;

/// 转圈动画帧，用 ASCII 与文字共用字体基线，避免 braille 字形偏高。
const SPINNER_FRAMES: [&str; 4] = ["|", "/", "-", "\\"];
/// 每帧持续毫秒数，与 100ms 渲染 tick 对齐。
const SPINNER_FRAME_MS: u128 = 100;
/// 指示器左侧保留的横线格数。
const LEADING_BARS: usize = 2;

/// 按已耗时取转圈帧，每帧前进一格。
fn spinner_frame(elapsed: Duration) -> &'static str {
    let index = (elapsed.as_millis() / SPINNER_FRAME_MS) as usize % SPINNER_FRAMES.len();
    SPINNER_FRAMES[index]
}

/// 构造顶边框指示器：左留横线、内容两侧留空、右侧横线补满，否则返回空行。
pub(super) fn running_title(view: &ViewState, width: u16) -> Line<'static> {
    if !view.running {
        return Line::raw(String::new());
    }
    let elapsed = view
        .run_started_at
        .map(|start| start.elapsed())
        .unwrap_or_default();
    let spinner = spinner_frame(elapsed);
    let leading = format!("{} ", "─".repeat(LEADING_BARS));
    let text = format!(
        " turn {} {:.1}s ",
        view.turn_index,
        elapsed.as_secs_f64()
    );
    let used = display_width(&leading) + display_width(spinner) + display_width(&text);
    let remaining = (width as usize).saturating_sub(used);
    Line::from(vec![
        Span::raw(leading),
        Span::styled(spinner, Style::default().fg(Color::Cyan)),
        Span::raw(text),
        Span::raw("─".repeat(remaining)),
    ])
}
