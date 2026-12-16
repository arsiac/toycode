//! 视图状态：把 AgentEvent 折算成可渲染的结构。

use std::time::{Duration, Instant};

use crossterm::event::KeyEvent;
use ratatui::style::Style;
use ratatui_textarea::{CursorMove, TextArea};
use serde_json::Value;
use tc_core::model::{ContentBlock, Usage};
use tc_core::{AgentEvent, AgentMessage};
use tracing::{debug, info};

use crate::render::HistoryCache;
use crate::{
    FooterInfo, ModelChoiceInfo, ModelUi, ResumeUi, SessionPreviewInfo, SessionUi, TuneFieldInfo,
    TuneFieldKind, TuneUi,
};

mod completion;
pub(crate) use completion::command_description;
mod entries;
mod events;
mod history;
mod selection;
mod selectors;

#[cfg(test)]
mod tests;

use selectors::{ModelSelectorState, ResumeSelectorState, TuneSelectorState};

#[cfg(test)]
use completion::*;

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
        /// 渲染器附加信息（如 edit 的 diff）。
        details: Value,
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
    /// 离开「当前新行」浏览历史时暂存的未发送草稿。
    pub(crate) history_draft: Option<String>,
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
    /// 当前轮次序号，由 TurnStart 事件写入。
    pub(crate) turn_index: usize,
    /// 本次运行起始时刻，None 表示未在运行。
    pub(crate) run_started_at: Option<Instant>,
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
    /// 是否有待绘制的帧；影响画面的变更都会置位。
    pub(crate) dirty: bool,
    /// 历史行内容版本号，变更时递增使渲染缓存失效。
    pub(crate) history_revision: u64,
    /// 历史行渲染缓存，由 render 层填充与读取。
    pub(crate) history_cache: HistoryCache,
}

/// 把历史消息转换为可渲染条目，返回最近一次非零用量。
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
            history_draft: None,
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
            turn_index: 0,
            run_started_at: None,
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
            dirty: true,
            history_revision: 0,
            history_cache: HistoryCache::default(),
        };
        view.entries.push(Entry::Help(WELCOME_TEXT.to_owned()));
        view
    }

    /// 设置状态栏瞬时提示，覆盖旧的提示。
    pub fn set_notice(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), Instant::now()));
    }

    /// 清除状态栏瞬时提示。
    pub fn clear_notice(&mut self) {
        self.notice = None;
    }

    /// 更新运行状态并维护计时起点。
    pub fn set_running(&mut self, running: bool) {
        if running && !self.running {
            self.run_started_at = Some(Instant::now());
            debug!("agent run started");
        } else if !running {
            // 先算耗时再清空起点，避免日志丢失本次运行时长。
            let elapsed = self
                .run_started_at
                .map(|start| start.elapsed())
                .unwrap_or_default();
            debug!(elapsed_ms = elapsed.as_millis(), "agent run stopped");
            self.run_started_at = None;
        }
        self.running = running;
    }

    /// 标记历史行内容已变更：递增版本号并请求重绘。
    pub(crate) fn invalidate_history(&mut self) {
        self.history_revision = self.history_revision.wrapping_add(1);
        self.dirty = true;
    }

    /// 是否存在正在显示、按时间变化的工具耗时。
    pub(crate) fn has_live_elapsed_tool(&self) -> bool {
        let entries = self.preview_entries.as_deref().unwrap_or(&self.entries);
        entries.iter().any(|entry| {
            matches!(
                entry,
                Entry::Tool {
                    finished: false,
                    started_at: Some(_),
                    name,
                    ..
                } if name != "bash" && name != "powershell"
            )
        })
    }

    /// 是否需要由周期 tick 驱动重绘（转圈、耗时、notice 过期、工具 Elapsed）。
    pub(crate) fn needs_periodic_redraw(&self) -> bool {
        self.running || self.notice.is_some() || self.has_live_elapsed_tool()
    }
}
