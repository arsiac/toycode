//! Agent 运行时：会话、上下文、模型选择与模式编排。

pub mod app;
pub mod compact;
pub mod context;
pub mod extensions;
pub mod fslock;
pub mod fsutil;
pub mod instructions;
pub mod model;
pub mod model_cache;
pub mod run_once;
pub mod run_tui;
pub mod session;
pub mod skills;
pub mod tools;
pub mod tune;

mod edit_match;

pub use app::run;

/// 非交互模式因停止原因返回的错误，Display 文案供 main 打印。
#[derive(Debug, thiserror::Error)]
pub enum RunStoppedError {
    /// 达到轮次上限。
    #[error("{0}")]
    TurnLimit(String),
    /// 上下文硬阈值失败。
    #[error("{0}")]
    ContextLimit(String),
    /// 截断重试耗尽等错误。
    #[error("{0}")]
    Error(String),
}

/// 输出模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    /// 交互式 TUI。
    Tui,
    /// 非交互文本输出。
    Text,
    /// 逐行 JSON 事件。
    Json,
}

/// 运行参数，由宿主解析 CLI 后转换传入。
#[derive(Debug, Clone)]
pub struct RunOptions {
    /// 来自位置参数的提示词。
    pub prompt: Option<String>,
    /// 输出模式。
    pub mode: RunMode,
    /// 选择的 provider ID。
    pub provider: Option<String>,
    /// 选择的模型 ID。
    pub model: Option<String>,
    /// 是否启用计划模式。
    pub plan: bool,
    /// 是否续接最近会话。
    pub continue_session: bool,
    /// 最大轮次数；None 表示回退到配置值，0 表示无限。
    pub max_turns: Option<usize>,
}
