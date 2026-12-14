//! 视图状态：把 AgentEvent 折算成可渲染的结构。

use std::time::{Duration, Instant};

use crossterm::event::KeyEvent;
use ratatui::style::Style;
use ratatui_textarea::{CursorMove, TextArea};
use serde_json::Value;
use tc_core::model::{ContentBlock, Usage};
use tc_core::{AgentEvent, AgentMessage};
use tracing::info;

use crate::{
    FooterInfo, ModelChoiceInfo, ModelUi, ResumeUi, SessionPreviewInfo, SessionUi, TuneFieldInfo,
    TuneFieldKind, TuneUi,
};

/// 选择器一次最多显示的候选数。
pub(crate) const MAX_MODEL_VISIBLE: usize = 10;

/// 补全菜单一次最多显示的候选数。
pub(crate) const MAX_COMPLETION_VISIBLE: usize = 5;

/// 会话列表一次最多显示的行数。
pub(crate) const MAX_SESSION_VISIBLE: usize = 10;

/// 状态栏瞬时提示的显示时长。
pub(crate) const NOTICE_TTL: Duration = Duration::from_secs(3);

/// 启动与新会话共用的欢迎文案。
pub(crate) const WELCOME_TEXT: &str = concat!(
    "toycode v",
    env!("CARGO_PKG_VERSION"),
    "\n",
    "ctrl+c clear/exit · ctrl+d exit(2x) · / commands · ctrl+t thinking · ctrl+e expand\n",
    "Press ctrl+e to expand thinking or tool output.",
);

/// 覆盖式模型选择器的状态。
pub(crate) struct ModelSelectorState {
    /// 已排序的全部候选。
    pub(crate) choices: Vec<ModelChoiceInfo>,
    /// 过滤后候选在 choices 中的下标。
    pub(crate) filtered: Vec<usize>,
    /// 搜索输入框，复用聊天输入框的光标行为。
    pub(crate) query: TextArea<'static>,
    /// 过滤后列表的选中位置。
    pub(crate) selected: usize,
    /// 列表滚动窗口的起始索引。
    pub(crate) offset: usize,
    /// 目录刷新状态。
    pub(crate) status: String,
}

/// 模型引用与搜索词的模糊匹配打分，越小越靠前。
fn model_match_score(choice: &ModelChoiceInfo, query: &str) -> Option<usize> {
    if query.is_empty() {
        return Some(0);
    }
    let id = choice.id.to_lowercase();
    let qualified = format!("{}/{}", choice.provider.to_lowercase(), id);
    if id == query {
        return Some(0);
    }
    if id.starts_with(query) {
        return Some(1);
    }
    if qualified.starts_with(query) {
        return Some(2);
    }
    if id.contains(query) {
        return Some(3);
    }
    if qualified.contains(query) || choice.provider_name.to_lowercase().contains(query) {
        return Some(4);
    }
    let mut chars = qualified.chars();
    for expected in query.chars() {
        if !chars.any(|actual| actual == expected) {
            return None;
        }
    }
    Some(5)
}

impl ModelSelectorState {
    /// 按当前 → 默认 → provider → ID 排序候选。
    fn sort_choices(choices: &mut [ModelChoiceInfo]) {
        choices.sort_by(|a, b| {
            let a_key = (!a.current, !a.default, a.provider.as_str(), a.id.as_str());
            let b_key = (!b.current, !b.default, b.provider.as_str(), b.id.as_str());
            a_key.cmp(&b_key)
        });
    }

    fn new(choices: Vec<ModelChoiceInfo>, query: String, status: String) -> Self {
        let mut state = Self {
            choices,
            filtered: Vec::new(),
            query: Self::new_query(&query),
            selected: 0,
            offset: 0,
            status,
        };
        Self::sort_choices(&mut state.choices);
        state.filter();
        state
    }

    /// 替换候选并尽量保留当前选中项。
    fn update(&mut self, mut choices: Vec<ModelChoiceInfo>, status: String) {
        let selected = self
            .selected_ref()
            .map(|choice| (choice.provider.clone(), choice.id.clone()));
        Self::sort_choices(&mut choices);
        self.choices = choices;
        self.status = status;
        self.filter();
        if let Some((provider, id)) = selected
            && let Some(index) = self
                .filtered
                .iter()
                .position(|&i| self.choices[i].provider == provider && self.choices[i].id == id)
        {
            self.selected = index;
        }
    }

    /// 按当前搜索词重新过滤。
    fn filter(&mut self) {
        let query = self.query_text().trim().to_lowercase();
        let prefer_default = !query.is_empty() && "default".starts_with(&query);
        let mut matched: Vec<(usize, usize)> = self
            .choices
            .iter()
            .enumerate()
            .filter_map(|(index, choice)| {
                model_match_score(choice, &query).map(|score| {
                    (
                        if prefer_default && choice.default {
                            0
                        } else {
                            score + 1
                        },
                        index,
                    )
                })
            })
            .collect();
        matched.sort_by_key(|(score, _)| *score);
        self.filtered = matched.into_iter().map(|(_, index)| index).collect();
        self.selected = self.selected.min(self.filtered.len().saturating_sub(1));
        self.offset = self.selected.min(self.offset);
    }

    /// 构造与聊天输入框同款的搜索输入框。
    fn new_query(text: &str) -> TextArea<'static> {
        let mut textarea = TextArea::from([text.to_owned()]);
        textarea.set_cursor_line_style(Style::default());
        textarea.move_cursor(CursorMove::End);
        textarea
    }

    /// 当前搜索词。
    pub(crate) fn query_text(&self) -> &str {
        self.query.lines().first().map_or("", String::as_str)
    }

    /// 设置搜索词，光标回到末尾。
    #[cfg(test)]
    pub(crate) fn set_query(&mut self, query: String) {
        self.query = Self::new_query(&query);
        self.filter();
    }

    /// 处理搜索框编辑按键，光标可在文本中移动。
    pub(crate) fn input(&mut self, key: KeyEvent) -> bool {
        let changed = self.query.input(key);
        if changed {
            self.filter();
        }
        changed
    }

    /// 循环移动选中项。
    pub(crate) fn move_selection(&mut self, delta: isize) {
        if self.filtered.is_empty() {
            return;
        }
        let len = self.filtered.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
    }

    /// 当前选中的候选。
    pub(crate) fn selected_ref(&self) -> Option<&ModelChoiceInfo> {
        self.filtered
            .get(self.selected)
            .map(|&index| &self.choices[index])
    }
}

/// 参数弹窗的状态。
pub(crate) struct TuneSelectorState {
    /// 当前模型标识。
    pub(crate) model: String,
    /// 可编辑字段列表。
    pub(crate) fields: Vec<TuneFieldInfo>,
    /// 当前选中行。
    pub(crate) selected: usize,
    /// 正在编辑的字段，None 表示未编辑。
    pub(crate) editing: Option<TuneFieldKind>,
    /// 编辑缓冲区。
    pub(crate) buffer: String,
}

impl TuneSelectorState {
    fn new(model: String, fields: Vec<TuneFieldInfo>) -> Self {
        Self {
            model,
            fields,
            selected: 0,
            editing: None,
            buffer: String::new(),
        }
    }

    /// 更新字段快照并保留选中位置。
    fn update(&mut self, model: String, fields: Vec<TuneFieldInfo>) {
        self.model = model;
        self.fields = fields;
        self.selected = self.selected.min(self.fields.len().saturating_sub(1));
        self.editing = None;
        self.buffer.clear();
    }

    /// 当前选中字段。
    pub(crate) fn selected_field(&self) -> Option<&TuneFieldInfo> {
        self.fields.get(self.selected)
    }
}

/// 会话恢复面板的状态。
pub(crate) struct ResumeSelectorState {
    /// 按最后活动时间降序排列的候选会话。
    pub(crate) sessions: Vec<SessionPreviewInfo>,
    /// 当前选中的位置。
    pub(crate) selected: usize,
    /// 列表滚动窗口的起始索引。
    pub(crate) offset: usize,
    /// 加载状态。
    pub(crate) status: String,
    /// 打开抽屉前的滚动位置，关闭时恢复。
    pub(crate) saved_scroll: ScrollState,
}

impl ResumeSelectorState {
    fn new(
        mut sessions: Vec<SessionPreviewInfo>,
        status: String,
        saved_scroll: ScrollState,
    ) -> Self {
        sessions.sort_by(|a, b| {
            b.last_activity_ms
                .cmp(&a.last_activity_ms)
                .then_with(|| b.id.cmp(&a.id))
        });
        Self {
            sessions,
            selected: 0,
            offset: 0,
            status,
            saved_scroll,
        }
    }

    /// 循环移动选中项并让滚动窗口跟随。
    pub(crate) fn move_selection(&mut self, delta: isize) {
        if self.sessions.is_empty() {
            return;
        }
        let len = self.sessions.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
        let window = MAX_SESSION_VISIBLE;
        if self.selected < self.offset {
            self.offset = self.selected;
        } else if self.selected - self.offset >= window {
            self.offset = self.selected + 1 - window;
        }
    }

    /// 当前选中的会话。
    pub(crate) fn selected_ref(&self) -> Option<&SessionPreviewInfo> {
        self.sessions.get(self.selected)
    }
}

/// 可补全的内置命令。
const BUILTIN_COMMANDS: &[&str] = &[
    "/plan", "/new", "/resume", "/compact", "/model", "/tune", "/editor", "/quit", "/exit", "/fork",
    "/lineage",
];

/// 命令匹配打分：前缀优于子串，子串优于子序列。
fn command_match_score(name: &str, prefix: &str) -> Option<usize> {
    let bare = name.strip_prefix('/').unwrap_or(name);
    if bare.starts_with(prefix) {
        return Some(0);
    }
    if bare.contains(prefix) {
        return Some(1);
    }
    let mut chars = bare.chars();
    for expected in prefix.chars() {
        if !chars.any(|actual| actual == expected) {
            return None;
        }
    }
    Some(2)
}

/// 会话历史的滚动状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollState {
    /// 自动跟随底部。
    Follow,
    /// 固定偏移，从顶部算的行号。
    Fixed(usize),
}

/// transcript 中的一条记录。
pub enum Entry {
    /// 用户消息。
    User(String),
    /// 助手消息。
    Assistant(String),
    /// 一般信息，如模型列表。
    Info(String),
    /// 配置诊断与警告。
    Warning(String),
    /// 错误提示。
    Error(String),
    /// 启动帮助。
    Help(String),
    /// 思考过程。
    Thinking {
        /// 思考内容。
        text: String,
        /// 是否展开。
        expanded: bool,
    },
    /// 工具调用。
    Tool {
        /// 调用标识。
        id: String,
        /// 工具名称。
        name: String,
        /// 调用参数。
        arguments: Value,
        /// 输出文本。
        output: String,
        /// 是否失败。
        is_error: bool,
        /// 是否结束。
        finished: bool,
        /// 开始时间。
        started_at: Option<Instant>,
        /// 耗时毫秒。
        duration_ms: Option<u64>,
        /// 是否展开。
        expanded: bool,
    },
}

/// 历史区文本选择中的一点：内容为 `build_lines` 产出行的索引，列为行内显示列。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionPoint {
    /// 内容行索引。
    pub line: usize,
    /// 行内显示列（从 0 开始）。
    pub column: u16,
}

/// 历史区文本选择区，锚点与焦点均为内容坐标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    /// 选择起点。
    pub anchor: SelectionPoint,
    /// 选择终点。
    pub focus: SelectionPoint,
}

/// 可渲染的完整视图状态。
pub struct ViewState {
    pub(crate) entries: Vec<Entry>,
    pub(crate) pending: String,
    /// 运行中排队的消息，等待上一轮结束后发送。
    pub(crate) queued: Vec<String>,
    pub(crate) status: String,
    /// 状态栏瞬时提示及其起始时刻，不进入历史记录。
    pub(crate) notice: Option<(String, Instant)>,
    pub(crate) textarea: TextArea<'static>,
    pub(crate) history: Vec<String>,
    pub(crate) history_index: usize,
    pub(crate) usage: Usage,
    pub(crate) cwd: String,
    pub(crate) active_tools: Option<Vec<String>>,
    pub(crate) show_thinking: bool,
    pub(crate) footer: FooterInfo,
    pub(crate) suggestions: Vec<String>,
    pub(crate) suggestion_index: usize,
    /// 补全菜单滚动窗口的起始索引。
    pub(crate) completion_offset: usize,
    pub(crate) completion_open: bool,
    /// agent 是否正在运行，决定 Ctrl+C 是否用于中断。
    pub(crate) running: bool,
    /// 上次 Ctrl+C 的时刻，用于双击退出判定。
    pub(crate) last_ctrl_c: Option<Instant>,
    /// 上次 Ctrl+D 的时刻，用于双击退出判定。
    pub(crate) last_ctrl_d: Option<Instant>,
    pub(crate) model_selector: Option<ModelSelectorState>,
    pub(crate) resume_selector: Option<ResumeSelectorState>,
    pub(crate) tune_selector: Option<TuneSelectorState>,
    /// 抽屉预览期间替代 transcript 的历史条目，关闭抽屉后清空。
    pub(crate) preview_entries: Option<Vec<Entry>>,
    pub(crate) scroll: ScrollState,
    /// 最近一帧实际使用的行偏移，由渲染层写回。
    pub(crate) scroll_offset: usize,
    pub(crate) viewport: (u16, u16),
    /// 最近一帧历史区的左上角屏幕坐标，由渲染层写回。
    pub(crate) history_origin: (u16, u16),
    /// 最近一帧历史区的最大滚动行数，由渲染层写回。
    pub(crate) history_max_scroll: usize,
    /// 历史区文本选择；仅在抽屉关闭时可建立。
    pub(crate) selection: Option<Selection>,
}

/// 把历史消息转换为可渲染条目，返回最近一次非零用量。
fn entries_from_history(messages: Vec<AgentMessage>, show_thinking: bool) -> (Vec<Entry>, Usage) {
    let mut entries = Vec::new();
    let mut usage = Usage::default();
    for message in messages {
        match message {
            AgentMessage::User { text } => entries.push(Entry::User(text)),
            AgentMessage::Assistant {
                content,
                usage: message_usage,
                ..
            } => {
                if message_usage.total() > 0 {
                    usage = message_usage;
                }
                // 会话里的块顺序不保证等于流式到达顺序，按运行时语义重排：思考、回答、工具。
                let mut texts = Vec::new();
                let mut calls = Vec::new();
                for block in content {
                    match block {
                        ContentBlock::Thinking { thinking, .. } => {
                            if !thinking.trim().is_empty() {
                                entries.push(Entry::Thinking {
                                    text: thinking,
                                    expanded: show_thinking,
                                });
                            }
                        }
                        ContentBlock::Text { text } => texts.push(text),
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                        } => calls.push((id, name, arguments)),
                        ContentBlock::Image { .. } => {}
                    }
                }
                for text in texts {
                    if !text.trim().is_empty() {
                        entries.push(Entry::Assistant(text));
                    }
                }
                for (id, name, arguments) in calls {
                    entries.push(Entry::Tool {
                        id,
                        name,
                        arguments,
                        output: String::new(),
                        is_error: false,
                        finished: false,
                        started_at: None,
                        duration_ms: None,
                        expanded: false,
                    });
                }
            }
            AgentMessage::ToolResult {
                id,
                name,
                content,
                is_error,
                ..
            } => {
                if let Some(Entry::Tool {
                    output,
                    is_error: flag,
                    finished,
                    ..
                }) = find_tool_mut(&mut entries, &id)
                {
                    *output = content;
                    *flag = is_error;
                    *finished = true;
                } else {
                    // 压缩后可能只剩 ToolResult，插占位避免输出静默丢失。
                    entries.push(Entry::Tool {
                        id,
                        name,
                        arguments: Value::Null,
                        output: format!("[orphan] {content}"),
                        is_error,
                        finished: true,
                        started_at: None,
                        duration_ms: None,
                        expanded: false,
                    });
                }
            }
            AgentMessage::System { .. } => {}
        }
    }
    (entries, usage)
}

/// 在条目列表中查找工具调用。
fn find_tool_mut<'a>(entries: &'a mut [Entry], id: &str) -> Option<&'a mut Entry> {
    entries
        .iter_mut()
        .rev()
        .find(|entry| matches!(entry, Entry::Tool { id: tool_id, .. } if tool_id == id))
}

impl ViewState {
    /// 构造去掉当前行下划线的输入框。
    fn new_textarea(text: &str) -> TextArea<'static> {
        let lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
        let mut textarea = TextArea::from(lines);
        textarea.set_cursor_line_style(Style::default());
        textarea.move_cursor(CursorMove::End);
        textarea
    }

    /// 构造空视图。
    pub fn new(cwd: impl Into<String>, show_thinking: bool) -> Self {
        let mut view = Self {
            entries: Vec::new(),
            pending: String::new(),
            queued: Vec::new(),
            status: String::new(),
            notice: None,
            textarea: Self::new_textarea(""),
            history: Vec::new(),
            history_index: 0,
            usage: Usage::default(),
            cwd: cwd.into(),
            active_tools: None,
            show_thinking,
            footer: FooterInfo::default(),
            suggestions: Vec::new(),
            suggestion_index: 0,
            completion_offset: 0,
            completion_open: false,
            running: false,
            last_ctrl_c: None,
            last_ctrl_d: None,
            model_selector: None,
            resume_selector: None,
            tune_selector: None,
            preview_entries: None,
            scroll: ScrollState::Follow,
            scroll_offset: 0,
            viewport: (80, 24),
            history_origin: (0, 0),
            history_max_scroll: 0,
            selection: None,
        };
        view.entries.push(Entry::Help(WELCOME_TEXT.to_owned()));
        view
    }

    /// 追加一条用户消息并跟随到底部。
    pub fn push_user(&mut self, text: impl Into<String>) {
        self.entries.push(Entry::User(text.into()));
        self.scroll = ScrollState::Follow;
    }

    /// 追加错误提示并滚到末尾。
    pub fn push_error(&mut self, text: impl Into<String>) {
        self.entries.push(Entry::Error(text.into()));
        self.scroll = ScrollState::Follow;
    }

    /// 追加一般信息，按行拆分为多条记录。
    pub fn push_info(&mut self, text: impl Into<String>) {
        for line in text.into().lines() {
            self.entries.push(Entry::Info(line.to_owned()));
        }
        self.scroll = ScrollState::Follow;
    }

    /// 追加整段信息，作为单个条目渲染，行间不插入空行。
    pub fn push_info_block(&mut self, text: impl Into<String>) {
        let text = text.into();
        if text.is_empty() {
            return;
        }
        self.entries.push(Entry::Info(text));
        self.scroll = ScrollState::Follow;
    }

    /// 追加整段警告，作为单个条目以警告色渲染。
    pub fn push_warning_block(&mut self, text: impl Into<String>) {
        let text = text.into();
        if text.is_empty() {
            return;
        }
        self.entries.push(Entry::Warning(text));
        self.scroll = ScrollState::Follow;
    }

    /// 设置状态栏瞬时提示，覆盖旧的提示。
    pub fn set_notice(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), Instant::now()));
    }

    /// 清除状态栏瞬时提示。
    pub fn clear_notice(&mut self) {
        self.notice = None;
    }

    /// 以屏幕绝对坐标建立选择锚点；抽屉打开或坐标不在历史区内时不建立。
    pub(crate) fn begin_selection(&mut self, column: u16, row: u16) -> bool {
        if self.preview_entries.is_some() {
            self.selection = None;
            return false;
        }
        let Some(point) = self.point_from_screen(column, row) else {
            return false;
        };
        self.selection = Some(Selection {
            anchor: point,
            focus: point,
        });
        true
    }

    /// 清除历史区文本选择。
    pub(crate) fn clear_selection(&mut self) {
        self.selection = None;
    }

    /// 取最后一条助手消息文本，用于无选择时的复制。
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
        if let Some(selection) = self.selection.as_mut() {
            selection.focus = point;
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

    /// 更新运行中排队消息列表。
    pub fn set_queued(&mut self, queued: Vec<String>) {
        self.queued = queued;
    }

    /// 取当前有效提示，顺带清除过期项。
    pub(crate) fn notice_text(&mut self) -> Option<&str> {
        let expired = self
            .notice
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() > NOTICE_TTL);
        if expired {
            self.notice = None;
        }
        self.notice.as_ref().map(|(text, _)| text.as_str())
    }

    /// 重置为新会话：清空 transcript 与状态，显示与启动一致的欢迎信息。
    pub fn reset_session(&mut self) {
        self.close_completion();
        self.close_model_selector();
        self.close_resume_selector();
        self.close_tune_selector();
        self.entries.clear();
        self.preview_entries = None;
        self.pending.clear();
        self.status.clear();
        self.notice = None;
        self.usage = Usage::default();
        self.scroll = ScrollState::Follow;
        self.scroll_offset = 0;
        self.entries.push(Entry::Help(WELCOME_TEXT.to_owned()));
    }

    /// 应用产品层发来的会话切换消息。
    pub fn apply_session_ui(&mut self, message: SessionUi) {
        match message {
            SessionUi::Reset {
                tool_summary,
                setup_notice,
            } => {
                self.reset_session();
                self.push_info_block(&tool_summary);
                if let Some(notice) = setup_notice {
                    self.push_warning_block(&notice);
                }
            }
            SessionUi::Loaded(messages) => {
                self.reset_session();
                self.push_history(messages);
            }
            SessionUi::Warning(notice) => {
                self.push_warning_block(&notice);
            }
        }
    }

    /// 回放恢复会话的历史消息。
    pub fn push_history(&mut self, messages: Vec<AgentMessage>) {
        let (entries, usage) = entries_from_history(messages, self.show_thinking);
        // 回放最近一次非零 usage，使 -c 恢复后 footer 计数与上下文一致。
        if usage.total() > 0 {
            self.usage = usage;
        }
        self.entries.extend(entries);
        self.scroll = ScrollState::Follow;
    }

    /// 当前输入文本（多行以换行连接）。
    pub fn input_text(&self) -> String {
        self.textarea.lines().join("\n")
    }

    /// 用文本替换输入框内容，光标置于末尾。
    pub fn set_input(&mut self, text: &str) {
        self.textarea = Self::new_textarea(text);
    }

    /// 根据当前输入更新补全候选。
    pub fn update_completion(&mut self) {
        let text = self.input_text();
        let text = text.trim_start();
        if !text.starts_with('/') || text.contains(' ') || text.contains('\n') {
            self.close_completion();
            return;
        }
        let prefix = &text[1..];
        let mut matched: Vec<(usize, String)> = BUILTIN_COMMANDS
            .iter()
            .filter_map(|name| {
                command_match_score(name, prefix).map(|score| (score, (*name).to_owned()))
            })
            .collect();
        matched.sort_by_key(|(score, _)| *score);
        self.suggestions = matched.into_iter().map(|(_, name)| name).collect();
        self.suggestion_index = 0;
        self.completion_offset = 0;
        self.completion_open = !self.suggestions.is_empty();
    }

    /// 移动补全选中项。
    pub fn move_suggestion(&mut self, delta: isize) {
        if !self.completion_open || self.suggestions.is_empty() {
            return;
        }
        let len = self.suggestions.len() as isize;
        self.suggestion_index = (self.suggestion_index as isize + delta).rem_euclid(len) as usize;
        let window = MAX_COMPLETION_VISIBLE;
        if self.suggestion_index < self.completion_offset {
            self.completion_offset = self.suggestion_index;
        } else if self.suggestion_index - self.completion_offset >= window {
            self.completion_offset = self.suggestion_index + 1 - window;
        }
    }

    /// 应用当前补全项，返回是否命中。
    pub fn apply_suggestion(&mut self) -> bool {
        let Some(selected) = self.suggestions.get(self.suggestion_index).cloned() else {
            return false;
        };
        self.set_input(&format!("{selected} "));
        self.close_completion();
        true
    }

    /// 关闭补全菜单。
    pub fn close_completion(&mut self) {
        self.completion_open = false;
        self.suggestions.clear();
    }

    /// 应用产品层发来的模型选择器消息。
    pub fn apply_model_ui(&mut self, message: ModelUi) {
        match message {
            ModelUi::Open {
                choices,
                search,
                status,
            } => {
                self.close_completion();
                self.model_selector = Some(ModelSelectorState::new(choices, search, status));
            }
            ModelUi::Update { choices, status } => {
                if let Some(selector) = self.model_selector.as_mut() {
                    selector.update(choices, status);
                }
            }
        }
    }

    /// 关闭模型选择器。
    pub fn close_model_selector(&mut self) {
        self.model_selector = None;
    }

    /// 应用产品层发来的会话恢复抽屉消息。
    pub fn apply_resume_ui(&mut self, message: ResumeUi) {
        match message {
            ResumeUi::Open { sessions, status } => {
                self.close_completion();
                self.close_model_selector();
                let saved_scroll = self.scroll;
                self.resume_selector =
                    Some(ResumeSelectorState::new(sessions, status, saved_scroll));
                self.preview_entries = None;
            }
            ResumeUi::Preview { messages } => {
                if self.resume_selector.is_none() {
                    return;
                }
                let (entries, _) = entries_from_history(messages, self.show_thinking);
                self.preview_entries = Some(entries);
                self.scroll = ScrollState::Follow;
                self.scroll_offset = 0;
            }
        }
    }

    /// 关闭会话恢复抽屉，恢复原来的历史画面。
    pub fn close_resume_selector(&mut self) {
        if let Some(selector) = self.resume_selector.take() {
            self.preview_entries = None;
            self.scroll = selector.saved_scroll;
        }
    }

    /// 应用产品层发来的参数弹窗消息。
    pub fn apply_tune_ui(&mut self, message: TuneUi) {
        match message {
            TuneUi::Open { model, fields } => {
                self.close_completion();
                self.close_model_selector();
                self.close_resume_selector();
                self.tune_selector = Some(TuneSelectorState::new(model, fields));
            }
            TuneUi::Update { model, fields } => {
                if let Some(selector) = self.tune_selector.as_mut() {
                    selector.update(model, fields);
                }
            }
        }
    }

    /// 关闭参数弹窗。
    pub fn close_tune_selector(&mut self) {
        self.tune_selector = None;
    }

    /// 相对滚动会话历史，切到固定偏移。
    pub fn scroll_history(&mut self, delta: isize) {
        let current = self.scroll_offset as isize;
        let next = (current + delta).max(0) as usize;
        self.scroll = ScrollState::Fixed(next);
        self.scroll_offset = next;
    }

    /// 按滚轮方向滚动会话历史。
    pub fn scroll_history_wheel(&mut self, up: bool) {
        self.scroll_history(if up { -3 } else { 3 });
    }

    /// 跳到会话历史顶部。
    pub fn scroll_history_top(&mut self) {
        self.scroll = ScrollState::Fixed(0);
        self.scroll_offset = 0;
    }

    /// 跳到会话历史底部并恢复跟随。
    pub fn scroll_history_bottom(&mut self) {
        self.scroll = ScrollState::Follow;
    }

    /// 消费一个事件并更新状态。
    pub fn apply_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::AgentStart => self.status = "working".to_owned(),
            AgentEvent::TurnStart { index } => self.status = format!("turn {index}"),
            AgentEvent::MessageStart { .. } => {}
            AgentEvent::MessageUpdate { text, thinking } => {
                if thinking {
                    if let Some(Entry::Thinking { text: target, .. }) = self.entries.last_mut() {
                        target.push_str(&text);
                    } else {
                        self.entries.push(Entry::Thinking {
                            text,
                            expanded: self.show_thinking,
                        });
                    }
                } else {
                    self.pending.push_str(&text);
                }
            }
            AgentEvent::MessageEnd { content, usage, .. } => {
                let text: String = content
                    .into_iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text),
                        _ => None,
                    })
                    .collect();
                if !text.trim().is_empty() {
                    self.entries.push(Entry::Assistant(text));
                }
                self.pending.clear();
                self.usage = usage;
            }
            AgentEvent::ToolExecutionStart {
                id,
                name,
                arguments,
            } => self.entries.push(Entry::Tool {
                id,
                name,
                arguments,
                output: String::new(),
                is_error: false,
                finished: false,
                started_at: Some(Instant::now()),
                duration_ms: None,
                expanded: false,
            }),
            AgentEvent::ToolExecutionUpdate { id, output, .. } => {
                if let Some(Entry::Tool { output: target, .. }) = self.find_tool(&id) {
                    target.push_str(&output);
                }
            }
            AgentEvent::ToolExecutionEnd { id, result, .. } => {
                if let Some(Entry::Tool {
                    output,
                    is_error,
                    finished,
                    started_at,
                    duration_ms,
                    ..
                }) = self.find_tool(&id)
                {
                    *output = result.content;
                    *is_error = result.is_error;
                    *finished = true;
                    *duration_ms = started_at.map(|start| start.elapsed().as_millis() as u64);
                }
            }
            AgentEvent::TurnEnd { .. } => {}
            AgentEvent::AgentEnd { reason } => self.status = format!("ended: {reason:?}"),
            AgentEvent::AgentBeforeSettle => {}
            AgentEvent::AgentSettled => self.status.clear(),
            AgentEvent::Compacted { summary } => {
                info!(chars = summary.chars().count(), "session compacted");
            }
            AgentEvent::SessionSaved { path } if !path.is_empty() => {
                info!(path = %path, "session saved");
            }
            AgentEvent::SessionSaved { .. } => {}
            // 模型切换已由 model.rs 的 log_model_switched 记录，此处静默避免重复。
            AgentEvent::ModelSwitched { .. } => {}
            AgentEvent::SessionForked {
                parent_id,
                child_id,
                ..
            } => {
                info!(%child_id, %parent_id, "session forked");
            }
        }
    }

    /// 切换最近一段思考的展开状态。
    pub fn toggle_thinking(&mut self) {
        if let Some(Entry::Thinking { expanded, .. }) = self
            .entries
            .iter_mut()
            .rev()
            .find(|entry| matches!(entry, Entry::Thinking { .. }))
        {
            *expanded = !*expanded;
        }
    }

    /// 切换最近一条工具记录的展开状态。
    pub fn toggle_expand(&mut self) {
        if let Some(Entry::Tool { expanded, .. }) = self
            .entries
            .iter_mut()
            .rev()
            .find(|entry| matches!(entry, Entry::Tool { .. }))
        {
            *expanded = !*expanded;
        }
    }

    /// 上一条输入历史。
    pub fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        self.history_index = self.history_index.saturating_sub(1);
        let text = self.history[self.history_index].clone();
        self.set_input(&text);
    }

    /// 下一条输入历史。
    pub fn history_next(&mut self) {
        if self.history.is_empty() {
            return;
        }
        self.history_index = (self.history_index + 1).min(self.history.len());
        let text = self
            .history
            .get(self.history_index)
            .cloned()
            .unwrap_or_default();
        self.set_input(&text);
    }

    /// 记录已提交的输入。
    pub fn remember(&mut self, text: impl Into<String>) {
        let text = text.into();
        // 相邻重复不记录，避免连续发送相同消息时按多次上箭头。
        if self.history.last().is_some_and(|last| last == &text) {
            self.history_index = self.history.len();
            return;
        }
        self.history.push(text);
        self.history_index = self.history.len();
    }

    fn find_tool(&mut self, id: &str) -> Option<&mut Entry> {
        find_tool_mut(&mut self.entries, id)
    }
}

#[cfg(test)]
mod tests {
    use tc_core::model::{Role, StopReason, Usage};

    use super::*;

    #[test]
    fn builtin_commands_include_fork_lineage_and_editor() {
        assert!(BUILTIN_COMMANDS.contains(&"/fork"));
        assert!(BUILTIN_COMMANDS.contains(&"/lineage"));
        assert!(BUILTIN_COMMANDS.contains(&"/editor"));
    }

    #[test]
    fn applies_message_and_tool_events() {
        let mut view = ViewState::new("/work", true);
        view.apply_event(AgentEvent::MessageUpdate {
            text: "hello".into(),
            thinking: false,
        });
        view.apply_event(AgentEvent::MessageEnd {
            content: vec![ContentBlock::Text {
                text: "hello".into(),
            }],
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
        });
        view.apply_event(AgentEvent::ToolExecutionStart {
            id: "t1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "a.rs"}),
        });
        view.apply_event(AgentEvent::ToolExecutionEnd {
            id: "t1".into(),
            name: "read".into(),
            result: tc_core::ToolResult::ok("content"),
        });
        assert!(matches!(view.entries[1], Entry::Assistant(_)));
        let Entry::Tool { output, .. } = &view.entries[2] else {
            panic!("tool entry expected");
        };
        assert_eq!(output, "content");
    }

    #[test]
    fn textarea_has_no_cursor_line_underline() {
        let view = ViewState::new("/work", true);
        assert_eq!(view.textarea.cursor_line_style(), Style::default());
    }

    #[test]
    fn set_input_reads_back_text() {
        let mut view = ViewState::new("/work", true);
        view.set_input("abcd");
        assert_eq!(view.input_text(), "abcd");
        view.set_input("a\nb");
        assert_eq!(view.input_text(), "a\nb");
    }

    #[test]
    fn set_queued_updates_queued_messages() {
        let mut view = ViewState::new("/work", true);
        view.set_queued(vec!["first".to_owned(), "second".to_owned()]);
        assert_eq!(view.queued, vec!["first", "second"]);
        view.set_queued(Vec::new());
        assert!(view.queued.is_empty());
    }

    #[test]
    fn completion_scrolls_to_keep_selection_visible() {
        let mut view = ViewState::new("/work", true);
        view.suggestions = (0..7).map(|i| format!("/cmd{i}")).collect();
        view.completion_open = true;
        for _ in 0..6 {
            view.move_suggestion(1);
        }
        assert_eq!(view.suggestion_index, 6);
        assert_eq!(view.completion_offset, 2);
        // 回退时窗口跟随。
        view.move_suggestion(-6);
        assert_eq!(view.suggestion_index, 0);
        assert_eq!(view.completion_offset, 0);
    }

    #[test]
    fn completion_ranks_prefix_match_first() {
        let mut view = ViewState::new("/work", true);
        view.set_input("/e");
        view.update_completion();
        assert_eq!(
            view.suggestions,
            vec![
                "/editor".to_owned(),
                "/exit".to_owned(),
                "/new".to_owned(),
                "/resume".to_owned(),
                "/model".to_owned(),
                "/tune".to_owned(),
                "/lineage".to_owned()
            ]
        );
    }

    #[test]
    fn completion_filters_and_applies() {
        let mut view = ViewState::new("/work", true);
        view.set_input("/q");
        view.update_completion();
        assert!(view.completion_open);
        assert_eq!(view.suggestions, vec!["/quit".to_owned()]);
        assert!(view.apply_suggestion());
        assert_eq!(view.input_text(), "/quit ");
        assert!(!view.completion_open);
    }

    #[test]
    fn inserting_newline_closes_completion() {
        let mut view = ViewState::new("/work", true);
        view.set_input("/");
        view.update_completion();
        assert!(view.completion_open);
        view.textarea.insert_newline();
        view.update_completion();
        assert_eq!(view.input_text(), "/\n");
        assert!(!view.completion_open);
    }

    #[test]
    fn completion_moves_selection() {
        let mut view = ViewState::new("/work", true);
        view.set_input("/");
        view.update_completion();
        assert_eq!(view.suggestion_index, 0);
        view.move_suggestion(1);
        assert_eq!(view.suggestion_index, 1);
        view.move_suggestion(-1);
        assert_eq!(view.suggestion_index, 0);
    }

    #[test]
    fn model_selector_sorts_and_filters() {
        let mut view = ViewState::new("/work", true);
        view.apply_model_ui(ModelUi::Open {
            choices: vec![
                ModelChoiceInfo {
                    provider: "a".into(),
                    provider_name: "A".into(),
                    id: "alpha".into(),
                    default: false,
                    current: false,
                },
                ModelChoiceInfo {
                    provider: "b".into(),
                    provider_name: "B".into(),
                    id: "beta".into(),
                    default: true,
                    current: false,
                },
                ModelChoiceInfo {
                    provider: "c".into(),
                    provider_name: "C".into(),
                    id: "gamma".into(),
                    default: false,
                    current: true,
                },
            ],
            search: String::new(),
            status: "Model catalogs refreshed.".into(),
        });
        let selector = view.model_selector.as_ref().unwrap();
        assert_eq!(
            selector
                .choices
                .iter()
                .map(|choice| choice.id.as_str())
                .collect::<Vec<_>>(),
            vec!["gamma", "beta", "alpha"]
        );
        let selector = view.model_selector.as_mut().unwrap();
        selector.set_query("alp".into());
        assert_eq!(selector.filtered.len(), 1);
        assert_eq!(selector.selected_ref().unwrap().id, "alpha");
    }

    #[test]
    fn model_selector_search_cursor_moves_and_edits() {
        use crossterm::event::{KeyCode, KeyModifiers};

        let mut view = ViewState::new("/work", true);
        view.apply_model_ui(ModelUi::Open {
            choices: vec![ModelChoiceInfo {
                provider: "a".into(),
                provider_name: "A".into(),
                id: "alpha".into(),
                default: false,
                current: false,
            }],
            search: "abc".into(),
            status: String::new(),
        });
        let selector = view.model_selector.as_mut().unwrap();
        assert_eq!(selector.query_text(), "abc");
        // 光标默认在末尾，左移后删除、插入都作用在光标处。
        selector.input(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        selector.input(KeyEvent::from(KeyCode::Delete));
        assert_eq!(selector.query_text(), "ab");
        selector.input(KeyEvent::from(KeyCode::Char('X')));
        assert_eq!(selector.query_text(), "abX");
        selector.input(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        selector.input(KeyEvent::from(KeyCode::Backspace));
        assert_eq!(selector.query_text(), "aX");
    }

    #[test]
    fn thinking_can_start_hidden() {
        let mut view = ViewState::new("/work", false);
        view.apply_event(AgentEvent::MessageUpdate {
            text: "secret".into(),
            thinking: true,
        });
        assert!(matches!(
            view.entries.last(),
            Some(Entry::Thinking {
                expanded: false,
                ..
            })
        ));
        view.toggle_thinking();
        assert!(matches!(
            view.entries.last(),
            Some(Entry::Thinking { expanded: true, .. })
        ));
    }

    #[test]
    fn thinking_shows_by_default_and_toggles() {
        let mut view = ViewState::new("/work", true);
        view.apply_event(AgentEvent::MessageUpdate {
            text: "reasoning".into(),
            thinking: true,
        });
        assert!(matches!(
            view.entries.last(),
            Some(Entry::Thinking { expanded: true, .. })
        ));
        view.toggle_thinking();
        assert!(matches!(
            view.entries.last(),
            Some(Entry::Thinking {
                expanded: false,
                ..
            })
        ));
    }

    #[test]
    fn scroll_history_switches_between_follow_and_fixed() {
        let mut view = ViewState::new("/work", true);
        assert!(matches!(view.scroll, ScrollState::Follow));

        view.scroll_history(-3);
        assert!(matches!(view.scroll, ScrollState::Fixed(0)));
        assert_eq!(view.scroll_offset, 0);

        view.scroll_offset = 10;
        view.scroll_history(-2);
        assert!(matches!(view.scroll, ScrollState::Fixed(8)));

        view.scroll_history_wheel(true);
        assert!(matches!(view.scroll, ScrollState::Fixed(5)));
        view.scroll_history_wheel(false);
        assert!(matches!(view.scroll, ScrollState::Fixed(8)));

        view.scroll_history_top();
        assert!(matches!(view.scroll, ScrollState::Fixed(0)));
        view.scroll_history_bottom();
        assert!(matches!(view.scroll, ScrollState::Follow));
    }

    #[test]
    fn scroll_history_clamps_at_top() {
        let mut view = ViewState::new("/work", true);
        view.scroll_offset = 2;
        view.scroll_history(-10);
        assert!(matches!(view.scroll, ScrollState::Fixed(0)));
    }

    #[test]
    fn push_error_appends_entry_and_scrolls() {
        let mut view = ViewState::new("/work", true);
        view.push_error("provider unreachable");
        assert!(
            matches!(view.entries.last(), Some(Entry::Error(text)) if text.contains("provider unreachable"))
        );
        assert!(matches!(view.scroll, ScrollState::Follow));
    }

    #[test]
    fn push_info_splits_lines_into_entries() {
        let mut view = ViewState::new("/work", true);
        view.push_info("Available models:\n  local (local):\n    qwen *");
        assert!(matches!(&view.entries[1], Entry::Info(text) if text == "Available models:"));
        assert!(matches!(&view.entries[2], Entry::Info(text) if text == "  local (local):"));
        assert!(matches!(&view.entries[3], Entry::Info(text) if text == "    qwen *"));
        assert!(matches!(view.scroll, ScrollState::Follow));
    }

    #[test]
    fn notice_expires_and_stays_out_of_entries() {
        let mut view = ViewState::new("/work", true);
        view.set_notice("Input cleared");
        assert_eq!(view.notice_text(), Some("Input cleared"));
        assert!(
            view.entries
                .iter()
                .all(|entry| !matches!(entry, Entry::Info(text) if text == "Input cleared"))
        );
        view.notice.as_mut().unwrap().1 = Instant::now() - NOTICE_TTL - Duration::from_millis(1);
        assert_eq!(view.notice_text(), None);
        assert!(view.notice.is_none());
    }

    #[test]
    fn push_history_replays_messages_and_tools() {
        let mut view = ViewState::new("/work", true);
        view.push_history(vec![
            AgentMessage::user("old question"),
            AgentMessage::Assistant {
                content: vec![
                    ContentBlock::Thinking {
                        thinking: "reasoning".into(),
                        signature: None,
                    },
                    ContentBlock::Text {
                        text: "old answer".into(),
                    },
                    ContentBlock::ToolCall {
                        id: "t1".into(),
                        name: "read".into(),
                        arguments: Value::Null,
                    },
                ],
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
            },
            AgentMessage::ToolResult {
                id: "t1".into(),
                name: "read".into(),
                content: "file content".into(),
                is_error: false,
            },
        ]);

        assert!(matches!(&view.entries[1], Entry::User(text) if text == "old question"));
        assert!(matches!(
            &view.entries[2],
            Entry::Thinking { text, expanded: true } if text == "reasoning"
        ));
        assert!(matches!(&view.entries[3], Entry::Assistant(text) if text == "old answer"));
        assert!(matches!(
            &view.entries[4],
            Entry::Tool { output, finished: true, .. } if output == "file content"
        ));
    }

    #[test]
    fn push_history_orders_thinking_before_answer() {
        let mut view = ViewState::new("/work", true);
        view.push_history(vec![AgentMessage::Assistant {
            content: vec![
                ContentBlock::Text {
                    text: "answer".into(),
                },
                ContentBlock::Thinking {
                    thinking: "thought".into(),
                    signature: None,
                },
            ],
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
        }]);
        assert!(matches!(
            &view.entries[1],
            Entry::Thinking { text, .. } if text == "thought"
        ));
        assert!(matches!(&view.entries[2], Entry::Assistant(text) if text == "answer"));
    }

    #[test]
    fn reset_session_clears_transcript() {
        let mut view = ViewState::new("/work", true);
        view.push_user("old question");
        view.apply_event(AgentEvent::MessageUpdate {
            text: "old answer".into(),
            thinking: false,
        });
        view.apply_event(AgentEvent::MessageEnd {
            content: vec![ContentBlock::Text {
                text: "old answer".into(),
            }],
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
        });
        view.pending = "partial".into();
        view.status = "working".into();

        view.reset_session();

        assert_eq!(view.entries.len(), 1);
        assert!(matches!(&view.entries[0], Entry::Help(text) if text == WELCOME_TEXT));
        assert!(view.notice_text().is_none());
        assert!(view.pending.is_empty());
        assert!(view.status.is_empty());
        assert!(matches!(view.scroll, ScrollState::Follow));
        assert_eq!(view.scroll_offset, 0);
    }

    #[test]
    fn toggle_expands_latest_tool() {
        let mut view = ViewState::new("/work", true);
        view.apply_event(AgentEvent::MessageStart {
            role: Role::Assistant,
        });
        view.apply_event(AgentEvent::ToolExecutionStart {
            id: "t1".into(),
            name: "read".into(),
            arguments: Value::Null,
        });
        view.apply_event(AgentEvent::ToolExecutionStart {
            id: "t2".into(),
            name: "bash".into(),
            arguments: Value::Null,
        });
        view.toggle_expand();
        assert!(matches!(
            view.entries.last(),
            Some(Entry::Tool { expanded: true, .. })
        ));
    }

    #[test]
    fn push_history_keeps_orphan_tool_result() {
        let mut view = ViewState::new("/work", true);
        view.push_history(vec![AgentMessage::ToolResult {
            id: "orphan".into(),
            name: "read".into(),
            content: "orphan output".into(),
            is_error: false,
        }]);
        assert!(view.entries.iter().any(|entry| matches!(
            entry,
            Entry::Tool { output, finished: true, .. } if output.contains("[orphan] orphan output")
        )));
    }

    #[test]
    fn push_history_restores_usage() {
        let mut view = ViewState::new("/work", true);
        view.push_history(vec![AgentMessage::Assistant {
            content: vec![],
            usage: Usage {
                input_tokens: 120,
                output_tokens: 30,
                ..Usage::default()
            },
            stop_reason: StopReason::Stop,
        }]);
        assert_eq!(view.usage.input_tokens, 120);
        assert_eq!(view.usage.output_tokens, 30);
    }

    #[test]
    fn remember_skips_adjacent_duplicates() {
        let mut view = ViewState::new("/work", true);
        view.remember("same");
        view.remember("same");
        view.remember("other");
        view.remember("other");
        view.remember("same");
        assert_eq!(view.history, vec!["same", "other", "same"]);
    }

    fn session_info(id: &str, last: u64) -> SessionPreviewInfo {
        SessionPreviewInfo {
            id: id.to_owned(),
            last_activity_ms: last,
            message_count: 3,
            tool_count: 1,
        }
    }

    #[test]
    fn resume_selector_sorts_newest_first_and_tracks_selection() {
        let mut view = ViewState::new("/work", true);
        view.apply_resume_ui(ResumeUi::Open {
            sessions: vec![
                session_info("old", 100),
                session_info("new", 300),
                session_info("mid", 200),
            ],
            status: String::new(),
        });
        let selector = view.resume_selector.as_ref().unwrap();
        assert_eq!(
            selector
                .sessions
                .iter()
                .map(|info| info.id.as_str())
                .collect::<Vec<_>>(),
            vec!["new", "mid", "old"]
        );
        let selector = view.resume_selector.as_mut().unwrap();
        selector.move_selection(1);
        assert_eq!(selector.selected_ref().unwrap().id, "mid");
        selector.move_selection(-1);
        assert_eq!(selector.selected_ref().unwrap().id, "new");
    }

    #[test]
    fn resume_selector_closes_on_reset() {
        let mut view = ViewState::new("/work", true);
        view.apply_resume_ui(ResumeUi::Open {
            sessions: vec![session_info("one", 1)],
            status: String::new(),
        });
        assert!(view.resume_selector.is_some());
        view.reset_session();
        assert!(view.resume_selector.is_none());
    }

    #[test]
    fn resume_preview_uses_history_entries_and_restores_on_close() {
        let mut view = ViewState::new("/work", true);
        view.push_user("current question");
        view.scroll = ScrollState::Fixed(3);
        view.apply_resume_ui(ResumeUi::Open {
            sessions: vec![session_info("one", 1)],
            status: String::new(),
        });
        view.apply_resume_ui(ResumeUi::Preview {
            messages: vec![
                AgentMessage::user("preview question"),
                AgentMessage::Assistant {
                    content: vec![ContentBlock::Text {
                        text: "preview answer".into(),
                    }],
                    usage: Usage::default(),
                    stop_reason: StopReason::Stop,
                },
            ],
        });
        let preview = view.preview_entries.as_ref().unwrap();
        assert!(matches!(&preview[0], Entry::User(text) if text == "preview question"));
        assert!(matches!(&preview[1], Entry::Assistant(text) if text == "preview answer"));
        assert!(
            view.entries
                .iter()
                .any(|entry| matches!(entry, Entry::User(text) if text == "current question"))
        );

        view.close_resume_selector();
        assert!(view.preview_entries.is_none());
        assert!(matches!(view.scroll, ScrollState::Fixed(3)));
        assert!(
            view.entries
                .iter()
                .any(|entry| matches!(entry, Entry::User(text) if text == "current question"))
        );
    }

    #[test]
    fn apply_session_ui_loaded_replays_history_and_resets_usage() {
        let mut view = ViewState::new("/work", true);
        view.usage = Usage {
            input_tokens: 900,
            output_tokens: 900,
            ..Usage::default()
        };
        view.push_user("stale");
        view.apply_session_ui(SessionUi::Loaded(vec![AgentMessage::user("fresh")]));

        assert!(
            view.entries
                .iter()
                .all(|entry| !matches!(entry, Entry::User(text) if text == "stale"))
        );
        assert!(view.entries.iter().any(|entry| matches!(
            entry,
            Entry::User(text) if text == "fresh"
        )));
        assert_eq!(view.usage.input_tokens, 0);
        assert!(matches!(view.scroll, ScrollState::Follow));
    }

    #[test]
    fn apply_session_ui_reset_keeps_welcome_only() {
        let mut view = ViewState::new("/work", true);
        view.push_user("old");
        view.apply_session_ui(SessionUi::Reset {
            tool_summary: String::new(),
            setup_notice: None,
        });
        assert_eq!(view.entries.len(), 1);
        assert!(matches!(&view.entries[0], Entry::Help(text) if text == WELCOME_TEXT));
    }

    #[test]
    fn apply_session_ui_reset_shows_setup_notice() {
        let mut view = ViewState::new("/work", true);
        view.apply_session_ui(SessionUi::Reset {
            tool_summary: "tools".to_owned(),
            setup_notice: Some("[Providers]\n  No provider configured".to_owned()),
        });
        assert_eq!(view.entries.len(), 3);
        assert!(matches!(&view.entries[0], Entry::Help(text) if text == WELCOME_TEXT));
        assert!(matches!(&view.entries[2], Entry::Warning(text) if text.contains("[Providers]")));
    }

    #[test]
    fn apply_session_ui_reset_keeps_full_diagnostic_in_history() {
        let mut view = ViewState::new("/work", true);
        let notice = "---\n[Providers]\n  Provider xunfei unavailable".to_owned();
        view.apply_session_ui(SessionUi::Reset {
            tool_summary: String::new(),
            setup_notice: Some(notice.clone()),
        });
        assert!(view.entries.iter().any(|entry| matches!(
            entry,
            Entry::Warning(text) if text == &notice
        )));
    }

    #[test]
    fn apply_session_ui_warning_keeps_history() {
        let mut view = ViewState::new("/work", true);
        view.push_history(vec![AgentMessage::user("seed")]);
        view.apply_session_ui(SessionUi::Warning("Provider first unavailable".to_owned()));
        assert!(matches!(
            view.entries.last(),
            Some(Entry::Warning(text)) if text.contains("Provider first unavailable")
        ));
        assert!(
            view.entries
                .iter()
                .any(|entry| matches!(entry, Entry::User(text) if text == "seed"))
        );
    }

    #[test]
    fn selection_point_from_screen_maps_to_content() {
        let mut view = ViewState::new("/work", true);
        view.history_origin = (2, 3);
        view.viewport = (80, 20);
        view.scroll_offset = 5;
        let point = view.point_from_screen(12, 10).expect("point");
        assert_eq!(point.line, 5 + 7);
        assert_eq!(point.column, 10);
        assert!(view.point_from_screen(1, 10).is_none());
        assert!(view.point_from_screen(2, 3 + 20).is_none());
    }

    #[test]
    fn edge_direction_detects_borders() {
        let mut view = ViewState::new("/work", true);
        view.history_origin = (0, 1);
        view.viewport = (80, 10);
        assert_eq!(view.edge_direction(1), -1);
        assert_eq!(view.edge_direction(5), 0);
        assert_eq!(view.edge_direction(10), 1);
    }

    #[test]
    fn scroll_selection_clamps_to_max() {
        let mut view = ViewState::new("/work", true);
        view.history_max_scroll = 4;
        view.scroll_offset = 4;
        assert!(!view.scroll_selection(1), "at bottom should not move");
        assert!(view.scroll_selection(-1));
        assert_eq!(view.scroll_offset, 3);
        view.scroll_offset = 0;
        assert!(!view.scroll_selection(-1), "at top should not move");
    }

    #[test]
    fn begin_selection_refuses_in_drawer() {
        let mut view = ViewState::new("/work", true);
        view.history_origin = (0, 0);
        view.viewport = (80, 20);
        view.preview_entries = Some(vec![Entry::Assistant("preview".to_owned())]);
        assert!(!view.begin_selection(4, 4));
        assert!(view.selection.is_none());
        view.preview_entries = None;
        assert!(view.begin_selection(4, 4));
        assert!(view.selection.is_some());
    }

    #[test]
    fn last_assistant_text_returns_most_recent() {
        let mut view = ViewState::new("/work", true);
        view.push_info("info");
        assert!(view.last_assistant_text().is_none());
        view.entries.push(Entry::Assistant("first".to_owned()));
        view.entries.push(Entry::Assistant("second".to_owned()));
        assert_eq!(view.last_assistant_text(), Some("second"));
    }
}
