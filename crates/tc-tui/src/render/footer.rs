// 页脚绘制与 token 计数格式化。

use super::*;

pub(super) fn build_footer(view: &ViewState, width: u16) -> Vec<Line<'static>> {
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

pub(super) fn compact_tokens(count: u64) -> String {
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
