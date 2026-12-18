//! 终端 UI：差量渲染，只消费 tc-core 的事件流。

use std::path::PathBuf;

use tokio::sync::mpsc;

pub mod app;
pub mod clipboard;
pub mod editor;
pub mod print;
pub mod render;
pub mod selection;
pub mod view;

pub use app::run_tui;
pub use print::{print_json_events, print_text_events};
pub use tc_core as core;

use tc_core::AgentEvent;
use tc_core::AgentMessage;

/// TUI 静态配置：事件循环启动后不再变化。
#[derive(Debug, Clone)]
pub struct TuiEnv {
    /// 工作目录展示名（已做 home 缩略）。
    pub cwd: String,
    /// 编辑器中转文件目录。
    pub cache_dir: PathBuf,
    /// 是否渲染思考块。
    pub show_thinking: bool,
}

/// 产品层 ↔ TUI 的全部通信端点，由一次 `ui_channels()` 成对构造。
///
/// 除 `input`（TUI → 产品层的输出）外均为 receiver：14 receiver + 1 sender。
pub struct UiMailbox {
    /// Agent 事件流。
    pub events: mpsc::UnboundedReceiver<AgentEvent>,
    /// 活跃工具清单。
    pub status: mpsc::UnboundedReceiver<Option<Vec<String>>>,
    /// 错误提示。
    pub notices: mpsc::UnboundedReceiver<String>,
    /// 用户消息。
    pub user_messages: mpsc::UnboundedReceiver<String>,
    /// 页脚统计信息。
    pub footer_info: mpsc::UnboundedReceiver<FooterInfo>,
    /// 会话信息区文案。
    pub model_info: mpsc::UnboundedReceiver<String>,
    /// 模型选择器消息。
    pub model_ui: mpsc::UnboundedReceiver<ModelUi>,
    /// 会话切换消息。
    pub session_ui: mpsc::UnboundedReceiver<SessionUi>,
    /// 会话恢复面板消息。
    pub resume_ui: mpsc::UnboundedReceiver<ResumeUi>,
    /// 参数弹窗消息。
    pub tune_ui: mpsc::UnboundedReceiver<TuneUi>,
    /// 编辑器消息。
    pub editor_ui: mpsc::UnboundedReceiver<EditorUi>,
    /// Agent 运行状态。
    pub run_state: mpsc::UnboundedReceiver<bool>,
    /// 单行提示文案。
    pub hints: mpsc::UnboundedReceiver<String>,
    /// 排队中的输入列表。
    pub queued: mpsc::UnboundedReceiver<Vec<String>>,
    /// TUI 提交给产品层的输入。
    pub input: mpsc::UnboundedSender<UiInput>,
}

/// 页脚的附加统计信息。
#[derive(Debug, Clone, Default)]
pub struct FooterInfo {
    /// 上下文窗口大小。
    pub context_window: u64,
    /// 当前上下文 token 数。
    pub context_tokens: u64,
    /// provider 名称。
    pub provider: String,
    /// 模型名称。
    pub model: String,
    /// 当前模型是否开启思考。
    pub reasoning: bool,
    /// 当前模型的思考等级。
    pub reasoning_effort: Option<String>,
    /// 当前 git 分支。
    pub branch: String,
}

impl FooterInfo {
    /// 仅设置分支、其余取默认值的兜底构造（notice 模式）。
    pub fn with_branch(branch: String) -> Self {
        Self {
            branch,
            ..Self::default()
        }
    }
}

/// 模型选择器中的一条候选。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelChoiceInfo {
    /// provider 配置键。
    pub provider: String,
    /// provider 展示名称；缺省时展示配置键。
    pub provider_name: Option<String>,
    /// 模型 ID。
    pub id: String,
    /// 是否为默认模型。
    pub default: bool,
    /// 是否为当前模型。
    pub current: bool,
}

/// 产品层发给 TUI 的模型选择器消息。
pub enum ModelUi {
    /// 打开选择器。
    Open {
        /// 候选列表。
        choices: Vec<ModelChoiceInfo>,
        /// 预填的搜索词。
        search: String,
        /// 目录刷新状态。
        status: String,
    },
    /// 更新候选列表与刷新状态。
    Update {
        /// 候选列表。
        choices: Vec<ModelChoiceInfo>,
        /// 目录刷新状态。
        status: String,
    },
}

/// 会话恢复面板中的一条候选会话。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionPreviewInfo {
    /// 会话 ID，即去掉扩展名的文件名。
    pub id: String,
    /// 最后一条消息的时间戳，单位毫秒。
    pub last_activity_ms: u64,
    /// 消息条数。
    pub message_count: usize,
    /// 工具调用次数。
    pub tool_count: usize,
}

/// 产品层发给 TUI 的会话恢复面板消息。
pub enum ResumeUi {
    /// 打开抽屉并给出候选会话。
    Open {
        /// 可恢复的会话列表。
        sessions: Vec<SessionPreviewInfo>,
        /// 加载状态，如跳过的坏文件数量。
        status: String,
    },
    /// 抽屉中选中会话的历史消息，按正常历史样式渲染。
    Preview {
        /// 选中会话的消息序列。
        messages: Vec<AgentMessage>,
    },
}

/// 参数弹窗中的可编辑项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuneFieldKind {
    /// 上下文窗口。
    ContextWindow,
    /// 最大输出 token 数。
    MaxTokens,
    /// 是否开启思考。
    Reasoning,
    /// 思考等级。
    ReasoningEffort,
    /// 清除指令覆盖。
    Reset,
}

/// 参数弹窗中一行字段的展示信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuneFieldInfo {
    /// 字段类别。
    pub kind: TuneFieldKind,
    /// 展示名称。
    pub label: String,
    /// 当前生效值。
    pub value: String,
    /// 来源标签：cmd / cfg / inherited。
    pub source: String,
}

/// 产品层发给 TUI 的参数弹窗消息。
pub enum TuneUi {
    /// 打开弹窗，携带当前模型与字段快照。
    Open {
        /// 当前模型标识。
        model: String,
        /// 字段列表。
        fields: Vec<TuneFieldInfo>,
    },
    /// 刷新字段与来源。
    Update {
        /// 当前模型标识。
        model: String,
        /// 字段列表。
        fields: Vec<TuneFieldInfo>,
    },
}

/// 产品层发给 TUI 的编辑器消息。
pub enum EditorUi {
    /// 打开默认编辑器，保存后回填输入框。
    Open,
}

/// 产品层发给 TUI 的会话切换消息。
pub enum SessionUi {
    /// 清空 transcript、显示欢迎语并追加工具清单与配置引导。
    Reset {
        /// 欢迎区展示的工具摘要文本。
        tool_summary: String,
        /// 欢迎区追加的配置诊断与引导。
        setup_notice: Option<String>,
    },
    /// 用给定历史整体替换 transcript。
    Loaded(Vec<AgentMessage>),
    /// 追加配置诊断，不打断当前 transcript。
    Warning(String),
}

/// 用户从 TUI 提交的输入，交给产品层处理。
pub enum UiInput {
    /// 提交给 Agent 的问题。
    Prompt(String),
    /// 斜杠命令或中断。
    Command(String),
}
