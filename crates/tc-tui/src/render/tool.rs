// 工具调用渲染：卡片/折叠行公共流程与各工具的 ToolRenderer 实现。

use super::*;
use tracing::trace;

const TOOL_BASH_BG: Color = Color::Rgb(52, 45, 35);
const TOOL_READ_BG: Color = Color::Rgb(30, 48, 56);
const TOOL_WRITE_BG: Color = Color::Rgb(34, 50, 41);
const TOOL_EDIT_BG: Color = Color::Rgb(45, 39, 55);
const TOOL_ERROR_BG: Color = Color::Rgb(58, 34, 36);
const TOOL_NEUTRAL_BG: Color = Color::Rgb(35, 40, 50);
const TOOL_INK: Color = Color::Rgb(0xD8, 0xE2, 0xEC);
const TOOL_INK_MUTED: Color = Color::Rgb(0x85, 0x95, 0xA5);
const TOOL_INK_FAINT: Color = Color::Rgb(0x4E, 0x5D, 0x6C);
const TOOL_ERROR: Color = Color::Rgb(0xF0, 0x73, 0x6A);
const TOOL_BASH: Color = Color::Rgb(0xE5, 0xA0, 0x3C);
const TOOL_READ: Color = Color::Rgb(0x56, 0xC8, 0xD8);
const TOOL_WRITE: Color = Color::Rgb(0x8F, 0xD4, 0x6A);
const TOOL_EDIT: Color = Color::Rgb(0xC7, 0x92, 0xE8);
const TOOL_DIFF_DEL: Color = Color::Rgb(0xB0, 0x6A, 0x62);

/// 工具调用渲染上下文。
pub(super) struct ToolData<'a> {
    /// 工具名称。
    pub(super) name: &'a str,
    /// 调用参数。
    pub(super) arguments: &'a Value,
    /// 输出文本。
    pub(super) output: &'a str,
    /// 是否失败。
    pub(super) is_error: bool,
    /// 是否结束。
    pub(super) finished: bool,
    /// 开始时间。
    pub(super) started_at: Option<Instant>,
    /// 耗时毫秒。
    pub(super) duration_ms: Option<u64>,
    /// 是否展开。
    pub(super) expanded: bool,
    /// 渲染器附加信息。
    pub(super) details: &'a Value,
}

/// 工具渲染器：按工具类型定义配色、摘要和展开正文。
pub(super) trait ToolRenderer: Sync {
    /// 是否匹配该工具名。
    fn matches(&self, name: &str) -> bool;
    /// 工具主色，用于工具名与运行中状态。
    fn color(&self) -> Color;
    /// 卡片背景色，低饱和区分工具类型。
    fn background(&self) -> Color;
    /// 单行摘要（不含工具名与耗时）。
    fn summary(&self, tool: &ToolData<'_>) -> String;
    /// 展开卡片正文，宽度为卡片内宽。
    fn body(&self, tool: &ToolData<'_>, inner_width: usize) -> Vec<Line<'static>>;
}

struct ShellRenderer;
struct ReadRenderer;
struct WriteRenderer;
struct EditRenderer;
struct GenericRenderer;

static SHELL_RENDERER: ShellRenderer = ShellRenderer;
static READ_RENDERER: ReadRenderer = ReadRenderer;
static WRITE_RENDERER: WriteRenderer = WriteRenderer;
static EDIT_RENDERER: EditRenderer = EditRenderer;
static GENERIC_RENDERER: GenericRenderer = GenericRenderer;
static RENDERERS: [&'static dyn ToolRenderer; 5] = [
    &SHELL_RENDERER,
    &READ_RENDERER,
    &WRITE_RENDERER,
    &EDIT_RENDERER,
    &GENERIC_RENDERER,
];

/// 渲染一条工具调用：统一使用背景色块展示，失败信息完整换行。
pub(super) fn render_tool(tool: &ToolData<'_>, width: usize) -> Vec<Line<'static>> {
    let renderer = renderer_for(tool.name);
    let lines = render_card(renderer, tool, width);
    trace!(
        name = tool.name,
        finished = tool.finished,
        expanded = tool.expanded,
        lines = lines.len(),
        "render tool call"
    );
    lines
}

fn renderer_for(name: &str) -> &'static dyn ToolRenderer {
    RENDERERS
        .iter()
        .copied()
        .find(|renderer| renderer.matches(name))
        .unwrap_or(&GENERIC_RENDERER)
}

/// 卡片正文行容器：按内宽折行并保留逐行样式。
struct BodyLines {
    width: usize,
    lines: Vec<Line<'static>>,
}

impl BodyLines {
    fn new(width: usize) -> Self {
        Self {
            width: width.max(1),
            lines: Vec::new(),
        }
    }

    fn push(&mut self, text: &str, style: Style) {
        if text.is_empty() {
            self.lines.push(Line::from(""));
            return;
        }
        for raw in text.lines() {
            let spans = vec![Span::styled(raw.to_owned(), style)];
            self.lines.extend(wrap_spans(spans, self.width));
        }
    }

    fn push_output(&mut self, tool: &ToolData<'_>, style: Style, tail: bool) {
        let all: Vec<&str> = tool.output.lines().collect();
        if all.is_empty() {
            return;
        }
        let limit = if tail { 5 } else { 10 };
        let (shown, hidden) = if tool.expanded || all.len() <= limit {
            (all.as_slice(), 0)
        } else if tail {
            let hidden = all.len() - limit;
            (&all[hidden..], hidden)
        } else {
            (&all[..limit], all.len() - limit)
        };
        for part in shown {
            self.push(part, style);
        }
        if hidden > 0 {
            self.push(
                &format!("... ({hidden} more lines, Ctrl+E to expand)"),
                Style::default().fg(TOOL_INK_FAINT),
            );
        }
    }
}

impl ToolRenderer for ShellRenderer {
    fn matches(&self, name: &str) -> bool {
        matches!(name, "bash" | "powershell")
    }

    fn color(&self) -> Color {
        TOOL_BASH
    }

    fn background(&self) -> Color {
        TOOL_BASH_BG
    }

    fn summary(&self, tool: &ToolData<'_>) -> String {
        let command = tool
            .arguments
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("");
        let timeout = tool
            .arguments
            .get("timeout")
            .and_then(Value::as_u64)
            .map(|value| format!(" (timeout {value}s)"))
            .unwrap_or_default();
        format!("$ {command}{timeout}")
    }

    fn body(&self, tool: &ToolData<'_>, inner_width: usize) -> Vec<Line<'static>> {
        let mut body = BodyLines::new(inner_width);
        body.push(&self.summary(tool), Style::default().fg(TOOL_INK));
        let output_style = if tool.is_error {
            Style::default().fg(TOOL_ERROR)
        } else {
            Style::default().fg(TOOL_INK_MUTED)
        };
        body.push_output(tool, output_style, true);
        body.lines
    }
}

impl ToolRenderer for ReadRenderer {
    fn matches(&self, name: &str) -> bool {
        name == "read"
    }

    fn color(&self) -> Color {
        TOOL_READ
    }

    fn background(&self) -> Color {
        TOOL_READ_BG
    }

    fn summary(&self, tool: &ToolData<'_>) -> String {
        format!(
            "{}{}",
            tool_path(tool.arguments),
            read_range(tool.arguments)
        )
    }

    fn body(&self, tool: &ToolData<'_>, inner_width: usize) -> Vec<Line<'static>> {
        let mut body = BodyLines::new(inner_width);
        body.push(&self.summary(tool), Style::default().fg(TOOL_INK));
        if let Some(detail) = read_detail(tool.output) {
            body.push(&detail, Style::default().fg(TOOL_INK_MUTED));
        }
        let output_style = if tool.is_error {
            Style::default().fg(TOOL_ERROR)
        } else {
            Style::default().fg(TOOL_INK_MUTED)
        };
        body.push_output(tool, output_style, false);
        body.lines
    }
}

impl ToolRenderer for WriteRenderer {
    fn matches(&self, name: &str) -> bool {
        name == "write"
    }

    fn color(&self) -> Color {
        TOOL_WRITE
    }

    fn background(&self) -> Color {
        TOOL_WRITE_BG
    }

    fn summary(&self, tool: &ToolData<'_>) -> String {
        tool_path(tool.arguments).to_owned()
    }

    fn body(&self, tool: &ToolData<'_>, inner_width: usize) -> Vec<Line<'static>> {
        let mut body = BodyLines::new(inner_width);
        body.push(&self.summary(tool), Style::default().fg(TOOL_INK));
        if tool.is_error {
            body.push_output(tool, Style::default().fg(TOOL_ERROR), false);
        } else if let Some(content) = tool.arguments.get("content").and_then(Value::as_str) {
            let lines: Vec<&str> = content.lines().collect();
            body.push(
                &format!("+{} lines", lines.len()),
                Style::default().fg(TOOL_INK_MUTED),
            );
            let preview = if tool.expanded {
                lines.len()
            } else {
                lines.len().min(5)
            };
            for part in &lines[..preview] {
                body.push(part, Style::default().fg(TOOL_INK));
            }
            let hidden = lines.len().saturating_sub(preview);
            if hidden > 0 {
                body.push(
                    &format!("... ({hidden} more lines, Ctrl+E to expand)"),
                    Style::default().fg(TOOL_INK_FAINT),
                );
            }
        }
        body.lines
    }
}

impl ToolRenderer for EditRenderer {
    fn matches(&self, name: &str) -> bool {
        name == "edit"
    }

    fn color(&self) -> Color {
        TOOL_EDIT
    }

    fn background(&self) -> Color {
        TOOL_EDIT_BG
    }

    fn summary(&self, tool: &ToolData<'_>) -> String {
        let path = tool_path(tool.arguments);
        let hunks = edit_hunk_count(tool);
        if hunks == 0 {
            path.to_owned()
        } else if hunks == 1 {
            format!("{path}   1 hunk")
        } else {
            format!("{path}   {hunks} hunks")
        }
    }

    fn body(&self, tool: &ToolData<'_>, inner_width: usize) -> Vec<Line<'static>> {
        let mut body = BodyLines::new(inner_width);
        body.push(&self.summary(tool), Style::default().fg(TOOL_INK));
        let diff = tool
            .details
            .get("diff")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !diff.is_empty() {
            push_diff(&mut body, diff);
        } else {
            body.push_output(tool, output_style(tool), false);
        }
        body.lines
    }
}

impl ToolRenderer for GenericRenderer {
    fn matches(&self, _name: &str) -> bool {
        true
    }

    fn color(&self) -> Color {
        TOOL_INK_MUTED
    }

    fn background(&self) -> Color {
        TOOL_NEUTRAL_BG
    }

    fn summary(&self, tool: &ToolData<'_>) -> String {
        compact_arguments(tool.arguments)
    }

    fn body(&self, tool: &ToolData<'_>, inner_width: usize) -> Vec<Line<'static>> {
        let mut body = BodyLines::new(inner_width);
        let summary = self.summary(tool);
        if !summary.is_empty() {
            body.push(&summary, Style::default().fg(TOOL_INK));
        }
        body.push_output(tool, output_style(tool), false);
        body.lines
    }
}

fn render_card(
    renderer: &dyn ToolRenderer,
    tool: &ToolData<'_>,
    width: usize,
) -> Vec<Line<'static>> {
    if width < 4 {
        return renderer.body(tool, width.max(1));
    }
    let content_width = width - 2;
    let background = if tool.is_error {
        TOOL_ERROR_BG
    } else {
        renderer.background()
    };
    let mut lines = Vec::new();
    // 顶部背景空行作为 block padding。
    lines.push(Line::from(Span::styled(
        " ".repeat(width),
        Style::default().bg(background),
    )));
    lines.push(header_line(width, tool.name, renderer.color(), background));
    for content in renderer.body(tool, content_width) {
        lines.push(body_line(content, width, content_width, background));
    }
    let status = tool_status(renderer, tool);
    lines.push(status_line(
        width,
        status.as_ref().map(|(text, style)| (text.as_str(), *style)),
        background,
    ));
    lines
}

fn header_line(width: usize, name: &str, color: Color, background: Color) -> Line<'static> {
    let bg = Style::default().bg(background);
    let name_style = Style::default()
        .fg(color)
        .bg(background)
        .add_modifier(Modifier::BOLD);
    let name = truncate_display_width(name, width.saturating_sub(1));
    let pad = width.saturating_sub(1 + display_width(&name));
    Line::from(vec![
        Span::styled(" ", bg),
        Span::styled(name, name_style),
        Span::styled(" ".repeat(pad), bg),
    ])
}

fn status_line(width: usize, status: Option<(&str, Style)>, background: Color) -> Line<'static> {
    let bg = Style::default().bg(background);
    match status {
        Some((text, style)) => {
            let text = truncate_display_width(text, width.saturating_sub(2));
            let left = width.saturating_sub(display_width(&text) + 1);
            Line::from(vec![
                Span::styled(" ".repeat(left), bg),
                Span::styled(text, style.bg(background)),
                Span::styled(" ", bg),
            ])
        }
        None => Line::from(Span::styled(" ".repeat(width), bg)),
    }
}

fn body_line(
    content: Line<'static>,
    width: usize,
    content_width: usize,
    background: Color,
) -> Line<'static> {
    let bg = Style::default().bg(background);
    let used = content.spans.iter().map(Span::width).sum::<usize>();
    let content = if used > content_width {
        Line::from(truncate_spans(content.spans, content_width))
    } else {
        content
    };
    let used = used.min(content_width);
    let pad = width.saturating_sub(used + 2);
    let mut spans = vec![Span::styled(" ", bg)];
    for mut span in content.spans {
        span.style = span.style.bg(background);
        spans.push(span);
    }
    spans.push(Span::styled(" ".repeat(pad), bg));
    spans.push(Span::styled(" ", bg));
    Line::from(spans)
}

fn tool_status(renderer: &dyn ToolRenderer, tool: &ToolData<'_>) -> Option<(String, Style)> {
    if !tool.finished {
        let text = match tool.started_at {
            Some(start) => format!("running · {:.1}s", start.elapsed().as_secs_f64()),
            None => "running".to_owned(),
        };
        return Some((text, Style::default().fg(renderer.color())));
    }
    let duration = tool.duration_ms.map(format_duration);
    if tool.is_error {
        let text = match duration {
            Some(time) => format!("error · {time}"),
            None => "error".to_owned(),
        };
        Some((text, Style::default().fg(TOOL_ERROR)))
    } else {
        duration.map(|time| (time, Style::default().fg(TOOL_INK_MUTED)))
    }
}

fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

fn output_style(tool: &ToolData<'_>) -> Style {
    if tool.is_error {
        Style::default().fg(TOOL_ERROR)
    } else {
        Style::default().fg(TOOL_INK_MUTED)
    }
}

fn tool_path(arguments: &Value) -> &str {
    arguments
        .get("path")
        .or_else(|| arguments.get("file_path"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn read_detail(output: &str) -> Option<String> {
    if output.is_empty() {
        return None;
    }
    let lines = output.lines().count();
    Some(format!("{lines} lines   {}", format_size(output.len())))
}

fn format_size(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / KB)
    } else {
        format!("{:.1} MB", bytes as f64 / (KB * KB))
    }
}

fn edit_hunk_count(tool: &ToolData<'_>) -> usize {
    let edits = tool
        .arguments
        .get("edits")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if edits > 0 {
        return edits;
    }
    if tool.arguments.get("old_text").is_some() || tool.arguments.get("new_text").is_some() {
        return 1;
    }
    tool.details
        .get("diff")
        .and_then(Value::as_str)
        .map_or(0, |diff| {
            diff.lines().filter(|line| line.starts_with("@@")).count()
        })
}

fn push_diff(body: &mut BodyLines, diff: &str) {
    for raw in diff.lines() {
        let style = if raw.starts_with("+++") || raw.starts_with("---") || raw.starts_with("@@") {
            Style::default().fg(TOOL_INK_FAINT)
        } else if raw.starts_with('+') {
            Style::default().fg(TOOL_WRITE)
        } else if raw.starts_with('-') {
            Style::default().fg(TOOL_DIFF_DEL)
        } else {
            Style::default().fg(TOOL_INK_MUTED)
        };
        body.push(raw, style);
    }
}

fn truncate_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let mut result = Vec::new();
    let mut used = 0usize;
    for span in spans {
        if used >= width {
            break;
        }
        let remaining = width - used;
        let span_width = display_width(&span.content);
        if span_width <= remaining {
            used += span_width;
            result.push(span);
        } else {
            let clipped = truncate_display_width(&span.content, remaining);
            if !clipped.is_empty() {
                result.push(Span::styled(clipped, span.style));
            }
            break;
        }
    }
    result
}

/// 读取范围参数格式化为 `:start-end`。
pub(super) fn read_range(args: &Value) -> String {
    match (
        args.get("offset").and_then(Value::as_u64),
        args.get("limit").and_then(Value::as_u64),
    ) {
        (Some(start), Some(count)) => format!(":{}-{}", start, start + count.saturating_sub(1)),
        (Some(start), None) => format!(":{start}"),
        _ => String::new(),
    }
}

/// 参数压缩为单行摘要，最多保留三个字段。
pub(super) fn compact_arguments(value: &Value) -> String {
    match value {
        Value::Object(map) => map
            .iter()
            .take(3)
            .map(|(key, value)| format!("{key}={}", compact_value(value)))
            .collect::<Vec<_>>()
            .join(" "),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// 单个参数值的紧凑文本表示。
pub(super) fn compact_value(value: &Value) -> String {
    match value {
        Value::String(text) => {
            let short: String = text.chars().take(40).collect();
            if text.chars().count() > 40 {
                format!("\"{short}…\"")
            } else {
                format!("\"{short}\"")
            }
        }
        other => other.to_string(),
    }
}
