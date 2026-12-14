//! TUI 模式编排：事件通道、命令分发与 agent 轮次循环。

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use crate::context;
use crate::session::{ForkResult, Session, SessionManager};
use tc_ai::{Model, OpenAiProvider};
use tc_config::{self, Config, Env, Profile};
use tc_core::{
    AgentEvent, AgentMessage, AgentOptions, ExtensionRegistry, run_agent_with_extensions,
};
use tc_tui::{
    EditorUi, FooterInfo, ModelUi, ResumeUi, SessionPreviewInfo, SessionUi, TuneUi, TuiEnv,
    UiInput, UiMailbox, run_tui,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::error;

use crate::app::{
    build_transform, find_previous_summary, git_branch, lineage_text, load_session,
    provider_setup_notice, short_cwd, tool_summary,
};
use crate::compact;
use crate::model::{ModelCmdCtx, apply_model_command, model_arg, select_model_runtime};
use crate::run_once::finish_session;
use crate::tune::{CommitCtx, TuneState, commit, field_infos, tune_arg, tune_set_arg};
use tc_config::ModelOverride;

/// TUI 模式的运行参数。
pub(crate) struct TuiRun<'a> {
    pub(crate) env: &'a Env,
    pub(crate) config: &'a Config,
    pub(crate) provider: OpenAiProvider,
    pub(crate) model: Model,
    pub(crate) choices: &'a mut Vec<tc_config::ModelChoice>,
    pub(crate) extensions: Arc<ExtensionRegistry>,
    pub(crate) continue_session: bool,
    pub(crate) initial_prompt: Option<String>,
    /// 启动期配置诊断，进入欢迎区展示。
    pub(crate) setup_notice: Option<String>,
    /// 指令覆盖的运行时状态。
    pub(crate) tune_state: TuneState,
    /// 当前生效的覆盖切片。
    pub(crate) overrides: Vec<ModelOverride>,
}

/// 产品层侧通信端点集合：14 个发送端与 `UiMailbox` 的 receiver 成对，
/// 外加 `input` receiver（本结构体唯一的 receiver）。
pub(crate) struct UiSockets {
    pub(crate) events: mpsc::UnboundedSender<AgentEvent>,
    pub(crate) status: mpsc::UnboundedSender<Option<Vec<String>>>,
    pub(crate) notices: mpsc::UnboundedSender<String>,
    pub(crate) user_messages: mpsc::UnboundedSender<String>,
    pub(crate) footer_info: mpsc::UnboundedSender<FooterInfo>,
    pub(crate) model_info: mpsc::UnboundedSender<String>,
    pub(crate) model_ui: mpsc::UnboundedSender<ModelUi>,
    pub(crate) session_ui: mpsc::UnboundedSender<SessionUi>,
    pub(crate) resume_ui: mpsc::UnboundedSender<ResumeUi>,
    pub(crate) tune_ui: mpsc::UnboundedSender<TuneUi>,
    pub(crate) editor_ui: mpsc::UnboundedSender<EditorUi>,
    pub(crate) run_state: mpsc::UnboundedSender<bool>,
    pub(crate) hints: mpsc::UnboundedSender<String>,
    pub(crate) queued: mpsc::UnboundedSender<Vec<String>>,
    /// TUI → 产品层的输入流；产品层侧 `recv()` 消费。
    pub(crate) input: mpsc::UnboundedReceiver<UiInput>,
}

/// 15 个通道一次建齐；建道与命名集中于此，消除两个调用点的顺序错位风险。
pub(crate) fn ui_channels() -> (UiMailbox, UiSockets) {
    let (events_tx, events_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let (input_tx, input_rx) = mpsc::unbounded_channel::<UiInput>();
    let (status_tx, status_rx) = mpsc::unbounded_channel::<Option<Vec<String>>>();
    let (notice_tx, notices_rx) = mpsc::unbounded_channel::<String>();
    let (user_tx, user_messages_rx) = mpsc::unbounded_channel::<String>();
    let (info_tx, footer_info_rx) = mpsc::unbounded_channel::<FooterInfo>();
    let (model_info_tx, model_info_rx) = mpsc::unbounded_channel::<String>();
    let (model_ui_tx, model_ui_rx) = mpsc::unbounded_channel::<ModelUi>();
    let (session_ui_tx, session_ui_rx) = mpsc::unbounded_channel::<SessionUi>();
    let (resume_ui_tx, resume_ui_rx) = mpsc::unbounded_channel::<ResumeUi>();
    let (tune_ui_tx, tune_ui_rx) = mpsc::unbounded_channel::<TuneUi>();
    let (editor_ui_tx, editor_ui_rx) = mpsc::unbounded_channel::<EditorUi>();
    let (run_state_tx, run_state_rx) = mpsc::unbounded_channel::<bool>();
    let (hint_tx, hints_rx) = mpsc::unbounded_channel::<String>();
    let (queue_tx, queued_rx) = mpsc::unbounded_channel::<Vec<String>>();
    (
        UiMailbox {
            events: events_rx,
            status: status_rx,
            notices: notices_rx,
            user_messages: user_messages_rx,
            footer_info: footer_info_rx,
            model_info: model_info_rx,
            model_ui: model_ui_rx,
            session_ui: session_ui_rx,
            resume_ui: resume_ui_rx,
            tune_ui: tune_ui_rx,
            editor_ui: editor_ui_rx,
            run_state: run_state_rx,
            hints: hints_rx,
            queued: queued_rx,
            input: input_tx,
        },
        UiSockets {
            events: events_tx,
            status: status_tx,
            notices: notice_tx,
            user_messages: user_tx,
            footer_info: info_tx,
            model_info: model_info_tx,
            model_ui: model_ui_tx,
            session_ui: session_ui_tx,
            resume_ui: resume_ui_tx,
            tune_ui: tune_ui_tx,
            editor_ui: editor_ui_tx,
            run_state: run_state_tx,
            hints: hint_tx,
            queued: queue_tx,
            input: input_rx,
        },
    )
}

/// 页脚信息唯一构造点：7 字段均由 model + branch + tokens 派生。
fn footer_info(model: &Model, branch: &str, tokens: u64) -> FooterInfo {
    FooterInfo {
        context_window: model.context_window as u64,
        context_tokens: tokens,
        provider: model.provider.clone(),
        model: model.id.clone(),
        reasoning: model.reasoning,
        reasoning_effort: model.reasoning_effort.clone(),
        branch: branch.to_owned(),
    }
}

/// 用户输入的斜杠命令，解析后按 family 分发。
#[derive(Debug, PartialEq, Eq)]
enum Command {
    /// /model [arg]；空 arg = 打开选择器。
    Model { arg: String },
    /// /model-select provider/model
    ModelSelect { spec: String },
    /// /tune [arg]；空 arg = 打开弹窗；含 tune-toggle/reset/clear-effort/tune-set。
    Tune { arg: String },
    /// /resume
    Resume,
    /// /resume-preview <id>
    ResumePreview { id: String },
    /// /resume-select <id>
    ResumeSelect { id: String },
    /// lineage / compact（handle_session_command 域）
    Session { name: String },
    /// quit|exit / plan / new / editor / fork（handle_tui_command 域）
    Tui { name: String },
    /// 运行中 Ctrl+C/Esc 转发的中断。
    Interrupt,
    /// 未识别命令，保留原文供 hint。
    Unknown { raw: String },
}

/// 分发结果：主循环据此决定 continue / break。
#[derive(Debug, PartialEq, Eq)]
enum Flow {
    /// 已消费，继续主循环。
    Continue,
    /// 退出。
    Quit,
    /// 运行中不支持，发 hint 后继续。
    Rejected(String),
    /// 未识别命令。
    Unknown,
}

/// 把命令字符串解析为值对象；解析顺序与三条分发链现状对齐。
fn parse_command(s: &str) -> Command {
    if let Some(arg) = model_arg(s) {
        return Command::Model {
            arg: arg.to_owned(),
        };
    }
    if let Some(spec) = s.strip_prefix("model-select ") {
        return Command::ModelSelect {
            spec: spec.trim().to_owned(),
        };
    }
    if let Some(arg) = tune_arg(s) {
        return Command::Tune {
            arg: arg.to_owned(),
        };
    }
    match s {
        "resume" => return Command::Resume,
        "lineage" | "compact" => return Command::Session { name: s.to_owned() },
        "quit" | "exit" => return Command::Tui { name: "quit".to_owned() },
        "plan" | "new" | "fork" => return Command::Tui { name: s.to_owned() },
        "interrupt" => return Command::Interrupt,
        _ => {}
    }
    if s == "editor" || s.starts_with("editor ") {
        return Command::Tui {
            name: "editor".to_owned(),
        };
    }
    if let Some(id) = s.strip_prefix("resume-preview ") {
        return Command::ResumePreview {
            id: id.trim().to_owned(),
        };
    }
    if let Some(id) = s.strip_prefix("resume-select ") {
        return Command::ResumeSelect {
            id: id.trim().to_owned(),
        };
    }
    Command::Unknown {
        raw: s.to_owned(),
    }
}

/// 发送端借用视图：dispatch 只发消息，不读 input receiver。
#[derive(Clone, Copy)]
struct UiSenders<'a> {
    events: &'a mpsc::UnboundedSender<AgentEvent>,
    status: &'a mpsc::UnboundedSender<Option<Vec<String>>>,
    notices: &'a mpsc::UnboundedSender<String>,
    footer_info: &'a mpsc::UnboundedSender<FooterInfo>,
    model_info: &'a mpsc::UnboundedSender<String>,
    model_ui: &'a mpsc::UnboundedSender<ModelUi>,
    session_ui: &'a mpsc::UnboundedSender<SessionUi>,
    resume_ui: &'a mpsc::UnboundedSender<ResumeUi>,
    tune_ui: &'a mpsc::UnboundedSender<TuneUi>,
    editor_ui: &'a mpsc::UnboundedSender<EditorUi>,
    hints: &'a mpsc::UnboundedSender<String>,
}

/// 后台压缩状态：每轮重建，running 用于去重提示，rx 收后台摘要。
struct CompactState {
    running: bool,
    rx: mpsc::UnboundedReceiver<Result<String, String>>,
}

/// 空闲链的借用视图：agent 未运行，可借 model/provider 的可变引用。
struct IdleCtx<'a> {
    env: &'a Env,
    config: &'a Config,
    choices: &'a mut Vec<tc_config::ModelChoice>,
    extensions: &'a Arc<ExtensionRegistry>,
    manager: &'a mut SessionManager,
    session: &'a mut Session,
    provider: &'a mut OpenAiProvider,
    model: &'a mut Model,
    tune_state: &'a mut TuneState,
    overrides: &'a mut Vec<ModelOverride>,
    resume_paths: &'a mut HashMap<String, PathBuf>,
    sockets: UiSenders<'a>,
    branch: &'a str,
    tool_summary: &'a str,
}

/// 运行链的借用视图：共享借用字段与 agent future 兼容，可变字段与其不相交。
struct RunCtx<'a> {
    provider: &'a OpenAiProvider,
    model: &'a Model,
    extensions: &'a Arc<ExtensionRegistry>,
    cancel: &'a CancellationToken,
    manager: &'a mut SessionManager,
    session: &'a mut Session,
    pending_switch: &'a mut VecDeque<String>,
    compact: &'a mut CompactState,
    compact_tx: &'a mpsc::UnboundedSender<Result<String, String>>,
    sockets: UiSenders<'a>,
    quitting: &'a mut bool,
}

/// 空闲链：match 全量 Command，未识别交给 Tui 域发 hint。
/// Prompt 不是 Command，由主循环在调用本函数前分流。
async fn dispatch_idle(cmd: Command, ctx: &mut IdleCtx<'_>) -> Result<Flow, Box<dyn Error>> {
    match cmd {
        Command::Model { arg } => {
            let switched = apply_model_command(
                &arg,
                &mut ModelCmdCtx {
                    config: ctx.config,
                    env: ctx.env,
                    choices: ctx.choices,
                    overrides: ctx.overrides,
                    provider: ctx.provider,
                    model: ctx.model,
                    model_ui_tx: ctx.sockets.model_ui,
                    info_tx: ctx.sockets.model_info,
                    notice_tx: ctx.sockets.notices,
                    events: ctx.sockets.events,
                },
            )
            .await;
            if let Some(selection) = switched {
                tc_config::save_selection(Profile::current(), ctx.env, &selection);
            }
        }
        Command::ModelSelect { spec } => {
            let switched = select_model_runtime(
                &spec,
                ctx.choices,
                ctx.provider,
                ctx.model,
                ctx.sockets.model_info,
                ctx.sockets.notices,
                ctx.sockets.events,
            );
            if let Some(selection) = switched {
                tc_config::save_selection(Profile::current(), ctx.env, &selection);
            }
        }
        Command::Tune { arg } => {
            if arg.is_empty() {
                let _ = ctx.sockets.tune_ui.send(TuneUi::Open {
                    model: format!("{}/{}", ctx.model.provider, ctx.model.id),
                    fields: field_infos(ctx.model, &ctx.config.overrides, ctx.tune_state.overrides()),
                });
            } else {
                let result = apply_tune_internal(&arg, ctx);
                if let Err(error) = result {
                    let _ = ctx.sockets.notices.send(error);
                }
                let tokens = context::estimate_tokens(&ctx.session.context());
                let _ = ctx
                    .sockets
                    .footer_info
                    .send(footer_info(ctx.model, ctx.branch, tokens));
            }
        }
        Command::Resume => {
            let (sessions, paths, status) = collect_resume_sessions(ctx.manager);
            // 抽屉打开即预览最新会话，左侧立刻显示其真实历史。
            let latest = sessions
                .iter()
                .max_by_key(|info| info.last_activity_ms)
                .map(|info| info.id.clone());
            *ctx.resume_paths = paths;
            let _ = ctx.sockets.resume_ui.send(ResumeUi::Open { sessions, status });
            if let Some(id) = latest
                && let Ok(messages) = resume_preview_messages(ctx.resume_paths, &id)
            {
                let _ = ctx.sockets.resume_ui.send(ResumeUi::Preview { messages });
            }
        }
        Command::ResumePreview { id } => {
            match resume_preview_messages(ctx.resume_paths, &id) {
                Ok(messages) => {
                    let _ = ctx.sockets.resume_ui.send(ResumeUi::Preview { messages });
                }
                Err(error) => {
                    let _ = ctx.sockets.hints.send(format!("Command failed: {error}"));
                }
            }
        }
        Command::ResumeSelect { id } => {
            let active = ctx
                .manager
                .current_path()
                .and_then(|path| path.file_stem())
                .is_some_and(|stem| stem.to_string_lossy() == id.as_str());
            if !active {
                match resume_select(ctx.manager, ctx.session, ctx.resume_paths, &id) {
                    Ok(loaded) => {
                        *ctx.session = loaded;
                        let messages = ctx.session.context();
                        let tokens = context::estimate_tokens(&messages);
                        let _ = ctx.sockets.session_ui.send(SessionUi::Loaded(messages));
                        let _ = ctx
                            .sockets
                            .footer_info
                            .send(footer_info(ctx.model, ctx.branch, tokens));
                        let _ = ctx.sockets.hints.send(format!("Resumed session {id}"));
                    }
                    Err(error) => {
                        let _ = ctx.sockets.hints.send(format!("Command failed: {error}"));
                    }
                }
            }
        }
        Command::Session { name } => {
            let consumed = {
                let mut session_ctx = SessionCtx {
                    hints: ctx.sockets.hints,
                    manager: ctx.manager,
                    session: ctx.session,
                    provider: ctx.provider,
                    model: ctx.model,
                    events: ctx.sockets.events,
                    model_info: ctx.sockets.model_info,
                };
                match handle_session_command(&name, &mut session_ctx, CancellationToken::new()).await
                {
                    Ok(true) => true,
                    Ok(false) => false,
                    Err(error) => {
                        let _ = ctx.sockets.hints.send(format!("Command failed: {error}"));
                        true
                    }
                }
            };
            if consumed {
                return Ok(Flow::Continue);
            }
            return dispatch_tui(&name, ctx).await;
        }
        Command::Tui { name } => return dispatch_tui(&name, ctx).await,
        Command::Interrupt => return Ok(Flow::Continue),
        Command::Unknown { raw } => {
            let _ = dispatch_tui(&raw, ctx).await?;
            return Ok(Flow::Unknown);
        }
    }
    Ok(Flow::Continue)
}

/// Tui 域命令：把 handle_tui_command 的结果映射为 Flow。
async fn dispatch_tui(name: &str, ctx: &mut IdleCtx<'_>) -> Result<Flow, Box<dyn Error>> {
    let handled = handle_tui_command(
        name,
        ctx.extensions,
        ctx.sockets.status,
        ctx.sockets.hints,
        ctx.manager,
        ctx.session,
    )?;
    match handled {
        TuiCommandResult::Quit => Ok(Flow::Quit),
        TuiCommandResult::Continue => Ok(Flow::Continue),
        TuiCommandResult::OpenEditor => {
            let _ = ctx.sockets.editor_ui.send(EditorUi::Open);
            Ok(Flow::Continue)
        }
        TuiCommandResult::NewSession(fresh) => {
            *ctx.session = fresh;
            let _ = ctx.sockets.session_ui.send(SessionUi::Reset {
                tool_summary: ctx.tool_summary.to_owned(),
                setup_notice: None,
            });
            let _ = ctx
                .sockets
                .footer_info
                .send(footer_info(ctx.model, ctx.branch, 0));
            Ok(Flow::Continue)
        }
        TuiCommandResult::Forked(result) => {
            // 取值全部在移动 session 之前完成。
            let messages = result.session.context();
            let child_id = result.child_id.clone();
            let parent_id = result.parent_id.clone();
            let fork_node_id = result.fork_node_id.clone();
            let lineage_error = result.lineage_error.clone();
            let _ = ctx.sockets.events.send(AgentEvent::SessionForked {
                parent_id: parent_id.clone(),
                child_id: child_id.clone(),
                fork_node_id: fork_node_id.clone(),
                lineage_error: lineage_error.clone(),
            });
            let tokens = context::estimate_tokens(&messages);
            let _ = ctx.sockets.session_ui.send(SessionUi::Loaded(messages));
            let _ = ctx
                .sockets
                .footer_info
                .send(footer_info(ctx.model, ctx.branch, tokens));
            *ctx.session = result.session;
            match lineage_error {
                Some(error) => {
                    let _ = ctx.sockets.hints.send(format!(
                        "Forked {child_id} but lineage write failed: {error}"
                    ));
                }
                None => {
                    let _ = ctx.sockets.hints.send(format!(
                        "Forked session {child_id} from {parent_id}@{fork_node_id}"
                    ));
                }
            }
            Ok(Flow::Continue)
        }
    }
}

/// 运行链的 session 兜底：交给 handle_session_command，未消费则发 Unknown hint。
async fn session_fallback(ctx: &mut RunCtx<'_>, name: &str) -> Flow {
    let consumed = {
        let mut session_ctx = SessionCtx {
            hints: ctx.sockets.hints,
            manager: ctx.manager,
            session: ctx.session,
            provider: ctx.provider,
            model: ctx.model,
            events: ctx.sockets.events,
            model_info: ctx.sockets.model_info,
        };
        handle_session_command(name, &mut session_ctx, ctx.cancel.clone()).await
    };
    match consumed {
        Ok(true) => Flow::Continue,
        Ok(false) => {
            let _ = ctx.sockets.hints.send(format!("Unknown command: /{name}"));
            Flow::Continue
        }
        Err(error) => {
            let _ = ctx.sockets.hints.send(format!("Command failed: {error}"));
            Flow::Continue
        }
    }
}

/// 运行中不支持的命令：发 hint 并返回 Flow::Rejected。
fn rejected(ctx: &RunCtx<'_>, what: &str) -> Flow {
    let hint = format!("Command unavailable while running: /{what}");
    let _ = ctx.sockets.hints.send(hint.clone());
    Flow::Rejected(hint)
}

/// 运行链：match 全量 Command，不支持的 family 返回 Flow::Rejected。
async fn dispatch_running(cmd: Command, ctx: &mut RunCtx<'_>) -> Flow {
    match cmd {
        Command::Interrupt => ctx.cancel.cancel(),
        Command::Model { arg } => ctx.pending_switch.push_back(arg),
        Command::ModelSelect { spec } => ctx.pending_switch.push_back(spec),
        Command::Resume | Command::ResumePreview { .. } | Command::ResumeSelect { .. } => {
            return rejected(ctx, "resume");
        }
        Command::Tune { .. } => {
            return rejected(ctx, "tune");
        }
        Command::Tui { name } => match name.as_str() {
            "plan" => {
                ctx.extensions.run_command("plan", "");
                let _ = ctx.sockets.status.send(ctx.extensions.active_tool_names());
            }
            "quit" => {
                ctx.cancel.cancel();
                *ctx.quitting = true;
            }
            "new" | "fork" => return rejected(ctx, &name),
            "editor" => return rejected(ctx, "editor"),
            other => return session_fallback(ctx, other).await,
        },
        Command::Session { name } => match name.as_str() {
            "compact" => {
                if ctx.compact.running {
                    let _ = ctx
                        .sockets
                        .hints
                        .send("Compaction already in progress".to_owned());
                } else {
                    spawn_compact(
                        ctx.provider,
                        ctx.model,
                        ctx.session,
                        ctx.cancel.clone(),
                        ctx.compact_tx.clone(),
                    );
                    ctx.compact.running = true;
                    let _ = ctx
                        .sockets
                        .hints
                        .send("Compacting in background...".to_owned());
                }
            }
            other => return session_fallback(ctx, other).await,
        },
        Command::Unknown { raw } => return session_fallback(ctx, &raw).await,
    }
    Flow::Continue
}

/// 为 provider 错误追加认证排查提示。
fn format_runtime_error(error: &dyn Error) -> String {
    let text = error.to_string();
    let unauthorized = error
        .source()
        .and_then(|source| source.downcast_ref::<tc_ai::Error>())
        .is_some_and(|error| error.is_unauthorized());
    if unauthorized {
        format!("{text} (check API key and base_url)")
    } else {
        text
    }
}

/// 启动 TUI 并驱动 agent 轮次循环。
#[allow(clippy::drop_non_drop)] // 显式 drop 借用视图以释放字段借用，见 §6.4 不变量
pub(crate) async fn run_tui_mode(run: TuiRun<'_>) -> Result<(), Box<dyn Error>> {
    let TuiRun {
        env,
        config,
        mut provider,
        mut model,
        choices,
        extensions,
        continue_session,
        initial_prompt,
        setup_notice,
        mut tune_state,
        mut overrides,
    } = run;
    let (mailbox, sockets) = ui_channels();
    // input receiver 移出消费；其余字段保留在 sockets 上，供 IdleCtx/RunCtx 借用。
    let mut input_rx = sockets.input;
    // events sender 需 owned，末尾 drop 才能让 TUI 的 events 分支关闭并退出。
    let events_tx = sockets.events;
    let status_tx = &sockets.status;
    let notice_tx = &sockets.notices;
    let user_tx = &sockets.user_messages;
    let info_tx = &sockets.footer_info;
    let model_info_tx = &sockets.model_info;
    let model_ui_tx = &sockets.model_ui;
    let session_ui_tx = &sockets.session_ui;
    let run_state_tx = &sockets.run_state;
    let hint_tx = &sockets.hints;
    let queue_tx = &sockets.queued;
    let senders = UiSenders {
        events: &events_tx,
        status: &sockets.status,
        notices: &sockets.notices,
        footer_info: &sockets.footer_info,
        model_info: &sockets.model_info,
        model_ui: &sockets.model_ui,
        session_ui: &sockets.session_ui,
        resume_ui: &sockets.resume_ui,
        tune_ui: &sockets.tune_ui,
        editor_ui: &sockets.editor_ui,
        hints: &sockets.hints,
    };
    let _ = status_tx.send(extensions.active_tool_names());
    let tool_summary_text = tool_summary(&extensions);
    let home = env.vars.get("HOME").or_else(|| env.vars.get("USERPROFILE"));
    let cwd_path = env.cwd.as_deref();
    let cwd = cwd_path
        .map(|path| short_cwd(path, home))
        .unwrap_or_default();
    let branch = cwd_path.and_then(git_branch).unwrap_or_default();
    let cache_dir = tc_config::cache_dir(Profile::current(), env);
    let tui = tokio::spawn(run_tui(
        mailbox,
        TuiEnv {
            cwd,
            cache_dir,
            show_thinking: config.display.thinking,
        },
    ));

    let mut manager = SessionManager::new(Profile::current(), env);
    let removed = manager.prune(config.session.keep_days)?;
    if removed > 0 {
        let _ = status_tx.send(Some(vec![format!("pruned {removed} session(s)")]));
    }
    let mut session = load_session(&mut manager, continue_session)?;
    if continue_session {
        let history = session.context();
        if !history.is_empty() {
            let _ = session_ui_tx.send(SessionUi::Loaded(history));
        }
        if let Some(notice) = &setup_notice {
            let _ = session_ui_tx.send(SessionUi::Warning(notice.clone()));
        }
    } else {
        let _ = session_ui_tx.send(SessionUi::Reset {
            tool_summary: tool_summary_text.clone(),
            setup_notice: setup_notice.clone(),
        });
    }
    let _ = info_tx.send(footer_info(
        &model,
        &branch,
        context::estimate_tokens(&session.context()),
    ));

    let mut pending: VecDeque<String> = VecDeque::new();
    // 命令行位置参数作为首条消息，进入 TUI 后立即发起。
    if let Some(prompt) = initial_prompt {
        pending.push_back(prompt);
    }
    let mut pending_switch: VecDeque<String> = VecDeque::new();
    let mut resume_paths: HashMap<String, PathBuf> = HashMap::new();
    let mut paused = false;
    loop {
        // 上一轮失败时不自动消费队列，先让用户看到错误；新输入会解除暂停。
        let next = if paused { None } else { pending.pop_front() };
        let prompt = match next {
            Some(prompt) => prompt,
            None => match input_rx.recv().await {
                Some(UiInput::Prompt(prompt)) => prompt,
                Some(UiInput::Command(command)) => {
                    let mut idle_ctx = IdleCtx {
                        env,
                        config,
                        choices,
                        extensions: &extensions,
                        manager: &mut manager,
                        session: &mut session,
                        provider: &mut provider,
                        model: &mut model,
                        tune_state: &mut tune_state,
                        overrides: &mut overrides,
                        resume_paths: &mut resume_paths,
                        sockets: senders,
                        branch: &branch,
                        tool_summary: &tool_summary_text,
                    };
                    let flow = match dispatch_idle(parse_command(&command), &mut idle_ctx).await {
                        Ok(flow) => flow,
                        Err(error) => {
                            error!(error = %error, "idle command failed");
                            let _ = hint_tx.send(format!("Command failed: {error}"));
                            Flow::Continue
                        }
                    };
                    drop(idle_ctx);
                    match flow {
                        Flow::Quit => break,
                        Flow::Continue | Flow::Unknown | Flow::Rejected(_) => {}
                    }
                    let _ = info_tx.send(footer_info(
                        &model,
                        &branch,
                        context::estimate_tokens(&session.context()),
                    ));
                    continue;
                }
                None => {
                    if !pending.is_empty() {
                        let _ =
                            hint_tx.send(format!("{} queued message(s) not sent", pending.len()));
                    }
                    break;
                }
            },
        };

        let _ = queue_tx.send(pending.iter().cloned().collect());
        let mut messages = session.context();
        let before_len = messages.len();
        messages.push(AgentMessage::user(prompt.clone()));
        let _ = user_tx.send(prompt.clone());
        session.append(AgentMessage::user(prompt));
        let (summary, transform, instruction_tokens) = build_transform(&session, env);

        let cancel = CancellationToken::new();
        let (steering_tx, steering_rx) = mpsc::unbounded_channel::<String>();
        drop(steering_tx);
        // follow-up（运行中续接）暂不接入 TUI；运行中输入走 pending 队列，下一轮发送。
        // core 层保留 follow_up 能力，待交互设计确定后再接线（见 fix-and-test-plan A1）。
        let (follow_tx, follow_rx) = mpsc::unbounded_channel::<String>();
        drop(follow_tx);
        let mut quitting = false;
        let _ = run_state_tx.send(true);
        // 压缩摘要在后台生成：期间主循环继续接收输入并推进 agent。
        let (compact_tx, compact_rx) = mpsc::unbounded_channel::<Result<String, String>>();
        let mut compact = CompactState {
            running: false,
            rx: compact_rx,
        };
        let result = {
            let agent = run_agent_with_extensions(
                &provider,
                &model,
                &mut messages,
                Arc::clone(&extensions),
                steering_rx,
                follow_rx,
                cancel.clone(),
                events_tx.clone(),
                AgentOptions::default(),
                Some(transform),
            );
            tokio::pin!(agent);
            loop {
                tokio::select! {
                    Some(input) = input_rx.recv() => match input {
                        UiInput::Prompt(text) => {
                            pending.push_back(text);
                            let _ = queue_tx.send(pending.iter().cloned().collect());
                        }
                        UiInput::Command(command) => {
                            let mut run_ctx = RunCtx {
                                provider: &provider,
                                model: &model,
                                extensions: &extensions,
                                cancel: &cancel,
                                manager: &mut manager,
                                session: &mut session,
                                pending_switch: &mut pending_switch,
                                compact: &mut compact,
                                compact_tx: &compact_tx,
                                sockets: senders,
                                quitting: &mut quitting,
                            };
                            let flow = dispatch_running(parse_command(&command), &mut run_ctx).await;
                            drop(run_ctx);
                            let _ = flow;
                        }
                    },
                    Some(summary) = compact.rx.recv() => {
                        compact.running = false;
                        apply_compact_summary(
                            summary,
                            &mut session,
                            &mut manager,
                            &events_tx,
                            hint_tx,
                        );
                        let _ = info_tx.send(footer_info(
                            &model,
                            &branch,
                            context::estimate_tokens(&session.context()),
                        ));
                    }
                    result = &mut agent => break result,
                }
            }
        };
        // agent 先结束时仍需收完后台摘要，避免丢失手动压缩结果。
        if compact.running && let Some(summary) = compact.rx.recv().await {
            apply_compact_summary(summary, &mut session, &mut manager, &events_tx, hint_tx);
            let _ = info_tx.send(footer_info(
                &model,
                &branch,
                context::estimate_tokens(&session.context()),
            ));
        }
        let _ = run_state_tx.send(false);
        if quitting {
            let _ = result;
            break;
        }
        match result {
            Ok(()) => {
                paused = false;
                if let Err(error) = finish_session(
                    &mut manager,
                    &mut session,
                    messages,
                    before_len,
                    summary,
                    instruction_tokens,
                    &provider,
                    &model,
                    &events_tx,
                )
                .await
                {
                    error!(error = %error, "failed to finish session");
                    let _ = notice_tx.send(format!("failed to save session: {error}"));
                }
            }
            Err(error) => {
                paused = true;
                error!(error = %error, "agent run failed");
                let _ = notice_tx.send(format_runtime_error(&error));
                if let Err(error) = manager.save(&session) {
                    error!(error = %error, "failed to save session after error");
                }
            }
        }
        // 运行中的多条 /model 按到达顺序依次应用。
        while let Some(arg) = pending_switch.pop_front() {
            let switched = apply_model_command(
                &arg,
                &mut ModelCmdCtx {
                    config,
                    env,
                    choices,
                    overrides: &overrides,
                    provider: &mut provider,
                    model: &mut model,
                    model_ui_tx,
                    info_tx: model_info_tx,
                    notice_tx,
                    events: &events_tx,
                },
            )
            .await;
            if let Some(selection) = switched {
                tc_config::save_selection(Profile::current(), env, &selection);
            }
        }
        let _ = status_tx.send(extensions.active_tool_names());
        let _ = info_tx.send(footer_info(
            &model,
            &branch,
            context::estimate_tokens(&session.context()),
        ));
    }
    drop(events_tx);
    tui.await??;
    Ok(())
}

/// notice-only TUI 的三组提示文案。
pub(crate) struct NoticeHints {
    /// `/model` 类命令的提示。
    pub(crate) model: String,
    /// 其他命令的提示。
    pub(crate) command: String,
    /// 普通输入的提示。
    pub(crate) prompt: String,
}

impl NoticeHints {
    /// 无 provider 场景的原文案。
    pub(crate) fn for_no_provider() -> Self {
        Self {
            model: "No provider configured".to_owned(),
            command: "Configure a provider first".to_owned(),
            prompt: "No provider configured. Configure one to send messages.".to_owned(),
        }
    }

    /// 有 provider 但无模型场景的文案。
    pub(crate) fn for_no_models() -> Self {
        Self {
            model: "No models available; check configuration".to_owned(),
            command: "No models available; check configuration".to_owned(),
            prompt: "No models available. Check configuration to send messages.".to_owned(),
        }
    }
}

/// 启动只展示提示的 TUI，等待用户退出。
pub(crate) async fn run_tui_notice(
    env: &Env,
    config: &Config,
    extensions: Arc<ExtensionRegistry>,
    notice: String,
    hints: NoticeHints,
) -> Result<(), Box<dyn Error>> {
    let (mailbox, sockets) = ui_channels();
    let UiSockets {
        events: events_tx,
        status: status_tx,
        notices: notice_tx,
        user_messages: user_tx,
        footer_info: info_tx,
        model_info: model_info_tx,
        model_ui: model_ui_tx,
        session_ui: session_ui_tx,
        resume_ui: resume_ui_tx,
        tune_ui: tune_ui_tx,
        editor_ui: editor_ui_tx,
        run_state: run_state_tx,
        hints: hint_tx,
        queued: queue_tx,
        input: mut input_rx,
    } = sockets;

    let _ = status_tx.send(extensions.active_tool_names());
    let _ = session_ui_tx.send(SessionUi::Reset {
        tool_summary: tool_summary(&extensions),
        setup_notice: Some(notice),
    });
    let home = env.vars.get("HOME").or_else(|| env.vars.get("USERPROFILE"));
    let cwd_path = env.cwd.as_deref();
    let cwd = cwd_path
        .map(|path| short_cwd(path, home))
        .unwrap_or_default();
    let branch = cwd_path.and_then(git_branch).unwrap_or_default();
    let cache_dir = tc_config::cache_dir(Profile::current(), env);
    let _ = info_tx.send(FooterInfo::with_branch(branch));
    drop((
        notice_tx,
        user_tx,
        model_info_tx,
        model_ui_tx,
        resume_ui_tx,
        tune_ui_tx,
        editor_ui_tx,
        run_state_tx,
        queue_tx,
    ));

    let tui = tokio::spawn(run_tui(
        mailbox,
        TuiEnv {
            cwd,
            cache_dir,
            show_thinking: config.display.thinking,
        },
    ));

    loop {
        match input_rx.recv().await {
            Some(UiInput::Command(command)) => {
                // notice 链仅用 parse_command 判定 quit；model/other 保持 starts_with 现状语义。
                if matches!(parse_command(&command), Command::Tui { name } if name == "quit") {
                    break;
                }
                let hint = if command.starts_with("model") {
                    hints.model.clone()
                } else {
                    hints.command.clone()
                };
                let _ = hint_tx.send(hint);
            }
            Some(UiInput::Prompt(_)) => {
                let _ = hint_tx.send(hints.prompt.clone());
            }
            None => break,
        }
    }
    drop(events_tx);
    tui.await??;
    Ok(())
}

/// 无 provider 时只启动 TUI 展示配置引导，等待用户退出。
pub(crate) async fn run_tui_setup(
    env: &Env,
    config: &Config,
    extensions: Arc<ExtensionRegistry>,
) -> Result<(), Box<dyn Error>> {
    run_tui_notice(
        env,
        config,
        extensions,
        provider_setup_notice(env),
        NoticeHints::for_no_provider(),
    )
    .await
}

/// TUI 命令处理结果。
enum TuiCommandResult {
    /// 退出程序。
    Quit,
    /// 无需额外处理。
    Continue,
    /// 新建会话，返回空会话供主循环替换。
    NewSession(Session),
    /// 分叉会话，返回结果供主循环替换与广播。
    Forked(ForkResult),
    /// 打开默认编辑器编辑提示词。
    OpenEditor,
}

/// 后台生成压缩摘要：只拿会话快照，不持有 `&mut session`。
fn spawn_compact<P: tc_ai::Provider + Clone + 'static>(
    provider: &P,
    model: &Model,
    session: &Session,
    cancel: CancellationToken,
    result_tx: mpsc::UnboundedSender<Result<String, String>>,
) {
    let snapshot = session.context();
    let previous = find_previous_summary(session);
    let provider = provider.clone();
    let model = model.clone();
    tokio::spawn(async move {
        let result = compact::compact(&provider, &model, &snapshot, previous.as_deref(), cancel)
            .await
            .map_err(|error| error.to_string());
        let _ = result_tx.send(result);
    });
}

/// 在主线程把后台摘要写回会话并广播事件。
fn apply_compact_summary(
    result: Result<String, String>,
    session: &mut Session,
    manager: &mut SessionManager,
    events: &mpsc::UnboundedSender<AgentEvent>,
    hint: &mpsc::UnboundedSender<String>,
) {
    match result {
        Ok(summary) => {
            session.append(AgentMessage::system(format!(
                "{}{summary}",
                compact::SUMMARY_PREFIX
            )));
            let _ = events.send(AgentEvent::Compacted {
                summary: summary.clone(),
            });
            match manager.save(session) {
                Ok(()) => {
                    let path = manager
                        .current_path()
                        .map(|path| path.display().to_string())
                        .unwrap_or_default();
                    let _ = events.send(AgentEvent::SessionSaved { path });
                    let _ = hint.send("Compaction summary saved".to_owned());
                }
                Err(error) => {
                    let _ = hint.send(format!("Failed to save compaction: {error}"));
                }
            }
        }
        Err(error) => {
            let _ = hint.send(format!("Compaction failed: {error}"));
        }
    }
}

/// 构造会话列表及 ID 到文件路径的映射，跳过空会话与损坏文件。
fn collect_resume_sessions(
    manager: &SessionManager,
) -> (Vec<SessionPreviewInfo>, HashMap<String, PathBuf>, String) {
    let mut sessions = Vec::new();
    let mut paths = HashMap::new();
    let mut skipped = 0usize;
    for path in manager.list().unwrap_or_default() {
        let Some(id) = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
        else {
            skipped += 1;
            continue;
        };
        match Session::load_from(&path) {
            Ok(session) if !session.is_empty() => {
                sessions.push(SessionPreviewInfo {
                    id: id.clone(),
                    last_activity_ms: session.last_activity_ms(),
                    message_count: session.message_count(),
                    tool_count: session.tool_call_count(),
                });
                paths.insert(id, path);
            }
            Ok(_) => {}
            Err(error) => {
                error!(error = %error, path = %path.display(), "failed to load session for resume");
                skipped += 1;
            }
        }
    }
    let status = if skipped > 0 {
        format!("{skipped} session(s) skipped")
    } else {
        String::new()
    };
    (sessions, paths, status)
}

/// 读取指定会话的真实历史消息，作为抽屉左侧的正常历史预览。
fn resume_preview_messages(
    paths: &HashMap<String, PathBuf>,
    id: &str,
) -> Result<Vec<AgentMessage>, Box<dyn Error>> {
    let path = paths
        .get(id)
        .ok_or_else(|| format!("unknown session: {id}"))?;
    Ok(Session::load_from(path)?.context())
}

/// 按 ID 加载会话，切换前保存当前会话。
fn resume_select(
    manager: &mut SessionManager,
    session: &Session,
    paths: &HashMap<String, PathBuf>,
    id: &str,
) -> Result<Session, Box<dyn Error>> {
    let path = paths
        .get(id)
        .ok_or_else(|| format!("unknown session: {id}"))?;
    manager.save(session)?;
    Ok(manager.open(path)?)
}

/// 处理弹窗发出的 tune 内部命令并统一提交。
fn apply_tune_internal(arg: &str, ctx: &mut IdleCtx<'_>) -> Result<(), String> {
    let (provider, model_id) = (ctx.model.provider.clone(), ctx.model.id.clone());
    match arg {
        "tune-toggle" => {
            ctx.tune_state
                .toggle(&provider, &model_id, ctx.model.reasoning);
        }
        "tune-reset" => {
            ctx.tune_state.reset(&provider, &model_id);
        }
        "tune-clear-effort" => {
            ctx.tune_state.clear_effort(&provider, &model_id);
        }
        other if other.starts_with("tune-set ") => {
            let (key, value) = tune_set_arg(other).ok_or("invalid tune-set command")?;
            ctx.tune_state.set(&provider, &model_id, &key, &value)?;
        }
        other => {
            crate::tune::apply_text_command(other, &provider, &model_id, ctx.tune_state)?;
        }
    }
    commit(&mut CommitCtx {
        config: ctx.config,
        env: ctx.env,
        profile: Profile::current(),
        state: ctx.tune_state,
        overrides: ctx.overrides,
        choices: ctx.choices,
        model: ctx.model,
        tune_ui_tx: ctx.sockets.tune_ui,
        events_tx: ctx.sockets.events,
    });
    Ok(())
}

/// 会话命令的借用视图，收口 handle_session_command 的长参数。
struct SessionCtx<'a> {
    hints: &'a mpsc::UnboundedSender<String>,
    manager: &'a mut SessionManager,
    session: &'a mut Session,
    provider: &'a OpenAiProvider,
    model: &'a Model,
    events: &'a mpsc::UnboundedSender<AgentEvent>,
    model_info: &'a mpsc::UnboundedSender<String>,
}

/// 处理会话相关的斜杠命令，返回是否已消费。
async fn handle_session_command(
    command: &str,
    ctx: &mut SessionCtx<'_>,
    cancel: CancellationToken,
) -> Result<bool, Box<dyn Error>> {
    match command {
        // `/lineage` 复用模型信息通道（push_info）落 transcript；因与 footer 的 `info_tx` 同名冲突，保留原名。
        "lineage" => {
            let _ = ctx.model_info.send(lineage_text(ctx.manager, ctx.session));
            Ok(true)
        }
        "compact" => {
            let previous = find_previous_summary(ctx.session);
            let summary = compact::compact(
                ctx.provider,
                ctx.model,
                &ctx.session.context(),
                previous.as_deref(),
                cancel,
            )
            .await?;
            ctx.session.append(AgentMessage::system(format!(
                "{}{summary}",
                compact::SUMMARY_PREFIX
            )));
            let _ = ctx.events.send(AgentEvent::Compacted {
                summary: summary.clone(),
            });
            ctx.manager.save(ctx.session)?;
            let path = ctx
                .manager
                .current_path()
                .map(|path| path.display().to_string())
                .unwrap_or_default();
            let _ = ctx.events.send(AgentEvent::SessionSaved { path });
            let _ = ctx.hints.send("Compaction summary saved".to_owned());
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn handle_tui_command(
    command: &str,
    extensions: &ExtensionRegistry,
    status_tx: &mpsc::UnboundedSender<Option<Vec<String>>>,
    hint_tx: &mpsc::UnboundedSender<String>,
    manager: &mut SessionManager,
    session: &Session,
) -> Result<TuiCommandResult, Box<dyn Error>> {
    match command {
        "exit" | "quit" => return Ok(TuiCommandResult::Quit),
        "plan" => {
            extensions.run_command("plan", "");
            let _ = status_tx.send(extensions.active_tool_names());
        }
        "new" => return Ok(TuiCommandResult::NewSession(manager.create()?)),
        // /editor 忽略参数，带参形式与裸指令等价。
        cmd if cmd == "editor" || cmd.starts_with("editor ") => {
            return Ok(TuiCommandResult::OpenEditor);
        }
        "fork" => match manager.fork(session) {
            Ok(result) => return Ok(TuiCommandResult::Forked(result)),
            Err(error) => {
                let _ = hint_tx.send(format!("Command failed: {error}"));
            }
        },
        other => {
            let _ = hint_tx.send(format!("Unknown command: /{other}"));
        }
    }
    Ok(TuiCommandResult::Continue)
}

#[cfg(test)]
#[allow(clippy::drop_non_drop)] // 测试里显式 drop 借用视图后再断言，表达借用释放点
mod tests {
    use super::*;
    use tc_ai::{ContentDelta, EventStream, LlmMessage, RequestOptions, StreamEvent, ToolSpec};

    #[tokio::test]
    async fn run_ctx_borrow_view_coexists_with_pinned_agent() {
        // 借用模式 spike：共享借用 + Arc 副本 + pinned future 与 RunCtx 共存。
        struct RunCtx<'a> {
            provider: &'a String,
            model: &'a String,
            extensions: &'a Arc<u8>,
            cancel: &'a CancellationToken,
            data: &'a mut Vec<u8>,
        }
        async fn dispatch(ctx: &mut RunCtx<'_>, touched: &mut bool) {
            *touched = !ctx.provider.is_empty()
                && !ctx.model.is_empty()
                && **ctx.extensions > 0
                && !ctx.cancel.is_cancelled()
                && !ctx.data.is_empty();
        }
        let (provider, model) = ("p".to_owned(), "m".to_owned());
        let extensions = Arc::new(1u8);
        let cancel = CancellationToken::new();
        let mut data = vec![1u8];
        let agent = async {
            let _ = (&provider, &model, Arc::clone(&extensions), cancel.clone());
        };
        tokio::pin!(agent);
        let mut ctx = RunCtx {
            provider: &provider,
            model: &model,
            extensions: &extensions,
            cancel: &cancel,
            data: &mut data,
        };
        let mut touched = false;
        dispatch(&mut ctx, &mut touched).await;
        assert!(touched);
    }

    #[test]
    fn parse_command_covers_all_families() {
        assert_eq!(
            parse_command("model"),
            Command::Model {
                arg: String::new()
            }
        );
        assert_eq!(
            parse_command("model gpt-x"),
            Command::Model {
                arg: "gpt-x".to_owned()
            }
        );
        assert_eq!(
            parse_command("model-select p/m"),
            Command::ModelSelect {
                spec: "p/m".to_owned()
            }
        );
        assert_eq!(
            parse_command("tune"),
            Command::Tune {
                arg: String::new()
            }
        );
        assert_eq!(
            parse_command("tune-set x=y"),
            Command::Tune {
                arg: "tune-set x=y".to_owned()
            }
        );
        assert_eq!(
            parse_command("tune-toggle"),
            Command::Tune {
                arg: "tune-toggle".to_owned()
            }
        );
        assert_eq!(parse_command("resume"), Command::Resume);
        assert_eq!(
            parse_command("resume-preview id"),
            Command::ResumePreview {
                id: "id".to_owned()
            }
        );
        assert_eq!(
            parse_command("resume-select id"),
            Command::ResumeSelect {
                id: "id".to_owned()
            }
        );
        assert_eq!(
            parse_command("lineage"),
            Command::Session {
                name: "lineage".to_owned()
            }
        );
        assert_eq!(
            parse_command("compact"),
            Command::Session {
                name: "compact".to_owned()
            }
        );
        assert_eq!(
            parse_command("plan"),
            Command::Tui {
                name: "plan".to_owned()
            }
        );
        assert_eq!(
            parse_command("new"),
            Command::Tui {
                name: "new".to_owned()
            }
        );
        assert_eq!(
            parse_command("fork"),
            Command::Tui {
                name: "fork".to_owned()
            }
        );
        assert_eq!(
            parse_command("editor"),
            Command::Tui {
                name: "editor".to_owned()
            }
        );
        assert_eq!(
            parse_command("editor xxx"),
            Command::Tui {
                name: "editor".to_owned()
            }
        );
        assert_eq!(
            parse_command("quit"),
            Command::Tui {
                name: "quit".to_owned()
            }
        );
        assert_eq!(
            parse_command("exit"),
            Command::Tui {
                name: "quit".to_owned()
            }
        );
        assert_eq!(parse_command("interrupt"), Command::Interrupt);
        assert_eq!(
            parse_command("modelx"),
            Command::Unknown {
                raw: "modelx".to_owned()
            }
        );
    }

    struct TestSenders {
        events: mpsc::UnboundedSender<AgentEvent>,
        status: mpsc::UnboundedSender<Option<Vec<String>>>,
        notices: mpsc::UnboundedSender<String>,
        footer_info: mpsc::UnboundedSender<FooterInfo>,
        model_info: mpsc::UnboundedSender<String>,
        model_ui: mpsc::UnboundedSender<ModelUi>,
        session_ui: mpsc::UnboundedSender<SessionUi>,
        resume_ui: mpsc::UnboundedSender<ResumeUi>,
        tune_ui: mpsc::UnboundedSender<TuneUi>,
        editor_ui: mpsc::UnboundedSender<EditorUi>,
        hints: mpsc::UnboundedSender<String>,
    }

    impl TestSenders {
        fn view(&self) -> UiSenders<'_> {
            UiSenders {
                events: &self.events,
                status: &self.status,
                notices: &self.notices,
                footer_info: &self.footer_info,
                model_info: &self.model_info,
                model_ui: &self.model_ui,
                session_ui: &self.session_ui,
                resume_ui: &self.resume_ui,
                tune_ui: &self.tune_ui,
                editor_ui: &self.editor_ui,
                hints: &self.hints,
            }
        }
    }

    fn test_senders() -> (TestSenders, mpsc::UnboundedReceiver<String>) {
        let (events, _) = mpsc::unbounded_channel();
        let (status, _) = mpsc::unbounded_channel();
        let (notices, _) = mpsc::unbounded_channel();
        let (footer_info, _) = mpsc::unbounded_channel();
        let (model_info, _) = mpsc::unbounded_channel();
        let (model_ui, _) = mpsc::unbounded_channel();
        let (session_ui, _) = mpsc::unbounded_channel();
        let (resume_ui, _) = mpsc::unbounded_channel();
        let (tune_ui, _) = mpsc::unbounded_channel();
        let (editor_ui, _) = mpsc::unbounded_channel();
        let (hints, hint_rx) = mpsc::unbounded_channel();
        (
            TestSenders {
                events,
                status,
                notices,
                footer_info,
                model_info,
                model_ui,
                session_ui,
                resume_ui,
                tune_ui,
                editor_ui,
                hints,
            },
            hint_rx,
        )
    }

    #[tokio::test]
    async fn idle_unknown_command_emits_hint() {
        let (senders, mut hint_rx) = test_senders();
        let senders = senders.view();
        let env = Env::default();
        let config = Config {
            defaults: tc_config::DefaultConfig::default(),
            logging: tc_config::LoggingConfig::default(),
            session: tc_config::SessionConfig::default(),
            display: tc_config::DisplayConfig::default(),
            tools: tc_config::ToolsConfig::default(),
            overrides: Vec::new(),
            providers: std::collections::BTreeMap::new(),
        };
        let mut choices = Vec::new();
        let extensions = Arc::new(ExtensionRegistry::new());
        let mut manager = SessionManager::in_memory();
        let mut session = manager.create().unwrap();
        let mut provider = OpenAiProvider::new("http://localhost", "k");
        let mut model = Model::new("m", "fake");
        let mut tune_state = TuneState::load(Profile::current(), &env);
        let mut overrides = Vec::new();
        let mut resume_paths = HashMap::new();
        let branch = "main".to_owned();
        let tool_summary = "tools".to_owned();
        let mut idle_ctx = IdleCtx {
            env: &env,
            config: &config,
            choices: &mut choices,
            extensions: &extensions,
            manager: &mut manager,
            session: &mut session,
            provider: &mut provider,
            model: &mut model,
            tune_state: &mut tune_state,
            overrides: &mut overrides,
            resume_paths: &mut resume_paths,
            sockets: senders,
            branch: &branch,
            tool_summary: &tool_summary,
        };
        let flow = dispatch_idle(parse_command("xyz-missing"), &mut idle_ctx)
            .await
            .unwrap();
        assert_eq!(flow, Flow::Unknown);
        drop(idle_ctx);
        assert_eq!(hint_rx.try_recv().unwrap(), "Unknown command: /xyz-missing");
    }

    #[tokio::test]
    async fn running_rejects_resume_with_hint() {
        let (senders, mut hint_rx) = test_senders();
        let senders = senders.view();
        let (compact_tx, compact_rx) = mpsc::unbounded_channel();
        let mut compact = CompactState {
            running: false,
            rx: compact_rx,
        };
        let mut manager = SessionManager::in_memory();
        let mut session = manager.create().unwrap();
        let provider = OpenAiProvider::new("http://localhost", "k");
        let model = Model::new("m", "fake");
        let extensions = Arc::new(ExtensionRegistry::new());
        let cancel = CancellationToken::new();
        let mut pending_switch = VecDeque::new();
        let mut quitting = false;
        let mut run_ctx = RunCtx {
            provider: &provider,
            model: &model,
            extensions: &extensions,
            cancel: &cancel,
            manager: &mut manager,
            session: &mut session,
            pending_switch: &mut pending_switch,
            compact: &mut compact,
            compact_tx: &compact_tx,
            sockets: senders,
            quitting: &mut quitting,
        };
        let flow = dispatch_running(parse_command("resume"), &mut run_ctx).await;
        assert_eq!(
            flow,
            Flow::Rejected("Command unavailable while running: /resume".to_owned())
        );
        drop(run_ctx);
        assert_eq!(
            hint_rx.try_recv().unwrap(),
            "Command unavailable while running: /resume"
        );
    }

    #[tokio::test]
    async fn running_queues_model_switch() {
        let (senders, _hint_rx) = test_senders();
        let senders = senders.view();
        let (compact_tx, compact_rx) = mpsc::unbounded_channel();
        let mut compact = CompactState {
            running: false,
            rx: compact_rx,
        };
        let mut manager = SessionManager::in_memory();
        let mut session = manager.create().unwrap();
        let provider = OpenAiProvider::new("http://localhost", "k");
        let model = Model::new("m", "fake");
        let extensions = Arc::new(ExtensionRegistry::new());
        let cancel = CancellationToken::new();
        let mut pending_switch = VecDeque::new();
        let mut quitting = false;
        let mut run_ctx = RunCtx {
            provider: &provider,
            model: &model,
            extensions: &extensions,
            cancel: &cancel,
            manager: &mut manager,
            session: &mut session,
            pending_switch: &mut pending_switch,
            compact: &mut compact,
            compact_tx: &compact_tx,
            sockets: senders,
            quitting: &mut quitting,
        };
        let flow = dispatch_running(parse_command("model gpt-x"), &mut run_ctx).await;
        assert_eq!(flow, Flow::Continue);
        drop(run_ctx);
        assert_eq!(pending_switch.pop_front().unwrap(), "gpt-x");
    }

    #[test]
    fn footer_info_maps_model_branch_and_tokens() {
        let mut model = Model::new("gpt-x", "openai");
        model.context_window = 64_000;
        model.reasoning = false;
        model.reasoning_effort = Some("high".to_owned());
        let info = footer_info(&model, "main", 123);
        assert_eq!(info.context_window, 64_000);
        assert_eq!(info.context_tokens, 123);
        assert_eq!(info.provider, "openai");
        assert_eq!(info.model, "gpt-x");
        assert!(!info.reasoning);
        assert_eq!(info.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(info.branch, "main");

        let fallback = FooterInfo::with_branch("dev".to_owned());
        assert_eq!(fallback.branch, "dev");
        assert_eq!(fallback.context_tokens, 0);
    }

    #[test]
    fn format_runtime_error_adds_guidance_for_agent_unauthorized() {
        let error = tc_core::AgentError::Provider(tc_ai::Error::Api {
            status: 401,
            body: "unauthorized".to_owned(),
        });
        assert!(format_runtime_error(&error).contains("check API key"));
    }

    #[test]
    fn format_runtime_error_leaves_other_errors_unchanged() {
        let error = tc_core::AgentError::Provider(tc_ai::Error::Api {
            status: 500,
            body: "boom".to_owned(),
        });
        assert_eq!(format_runtime_error(&error), error.to_string());

        let plain = tc_ai::Error::Api {
            status: 401,
            body: "unauthorized".to_owned(),
        };
        assert_eq!(format_runtime_error(&plain), plain.to_string());
    }

    #[derive(Clone)]
    struct GatedProvider {
        gate: Arc<tokio::sync::Notify>,
    }

    impl tc_ai::Provider for GatedProvider {
        fn id(&self) -> &str {
            "gated"
        }

        fn stream<'a>(
            &'a self,
            _model: &'a Model,
            _messages: &'a [LlmMessage],
            _tools: &'a [ToolSpec],
            _options: &'a RequestOptions,
            _cancel: CancellationToken,
        ) -> EventStream<'a> {
            let gate = Arc::clone(&self.gate);
            Box::pin(futures::stream::once(async move {
                gate.notified().await;
                Ok(StreamEvent::ContentBlockDelta {
                    index: 0,
                    delta: ContentDelta::Text {
                        text: "background summary".to_owned(),
                    },
                })
            }))
        }
    }

    #[tokio::test]
    async fn compact_runs_in_background_without_blocking_input() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let provider = GatedProvider {
            gate: Arc::clone(&gate),
        };
        let model = Model::with_options("m", "gated", 8192, false, None);
        let mut manager = SessionManager::in_memory();
        let session = manager.create().unwrap();
        let (compact_tx, mut compact_rx) = mpsc::unbounded_channel();
        let (input_tx, mut input_rx) = mpsc::unbounded_channel::<String>();

        spawn_compact(
            &provider,
            &model,
            &session,
            CancellationToken::new(),
            compact_tx,
        );

        // 后台摘要尚未完成时，输入通道依然可用。
        input_tx.send("second".to_owned()).unwrap();
        assert_eq!(input_rx.recv().await.unwrap(), "second");

        gate.notify_one();
        let summary = compact_rx.recv().await.unwrap().unwrap();
        assert_eq!(summary, "background summary");
    }

    #[test]
    fn quit_and_exit_request_shutdown() {
        let (status_tx, _status_rx) = mpsc::unbounded_channel();
        let (hint_tx, _hint_rx) = mpsc::unbounded_channel();
        let mut manager = SessionManager::in_memory();
        let session = Session::new();
        let extensions = ExtensionRegistry::new();
        assert!(matches!(
            handle_tui_command(
                "quit",
                &extensions,
                &status_tx,
                &hint_tx,
                &mut manager,
                &session
            )
            .unwrap(),
            TuiCommandResult::Quit
        ));
        assert!(matches!(
            handle_tui_command(
                "exit",
                &extensions,
                &status_tx,
                &hint_tx,
                &mut manager,
                &session
            )
            .unwrap(),
            TuiCommandResult::Quit
        ));
        assert!(matches!(
            handle_tui_command(
                "plan",
                &extensions,
                &status_tx,
                &hint_tx,
                &mut manager,
                &session
            )
            .unwrap(),
            TuiCommandResult::Continue
        ));
    }

    #[test]
    fn editor_command_opens_editor() {
        let (status_tx, _status_rx) = mpsc::unbounded_channel();
        let (hint_tx, _hint_rx) = mpsc::unbounded_channel();
        let mut manager = SessionManager::in_memory();
        let session = Session::new();
        let extensions = ExtensionRegistry::new();
        assert!(matches!(
            handle_tui_command(
                "editor",
                &extensions,
                &status_tx,
                &hint_tx,
                &mut manager,
                &session
            )
            .unwrap(),
            TuiCommandResult::OpenEditor
        ));
        // 参数按方案忽略，带参形式与裸指令等价。
        assert!(matches!(
            handle_tui_command(
                "editor foo bar",
                &extensions,
                &status_tx,
                &hint_tx,
                &mut manager,
                &session
            )
            .unwrap(),
            TuiCommandResult::OpenEditor
        ));
    }

    #[test]
    fn unknown_command_sends_hint() {
        let (status_tx, _status_rx) = mpsc::unbounded_channel();
        let (hint_tx, mut hint_rx) = mpsc::unbounded_channel();
        let mut manager = SessionManager::in_memory();
        let session = Session::new();
        let extensions = ExtensionRegistry::new();
        assert!(matches!(
            handle_tui_command(
                "foo",
                &extensions,
                &status_tx,
                &hint_tx,
                &mut manager,
                &session
            )
            .unwrap(),
            TuiCommandResult::Continue
        ));
        assert_eq!(hint_rx.try_recv().unwrap(), "Unknown command: /foo");
    }

    #[test]
    fn new_command_returns_fresh_session() {
        let (status_tx, _status_rx) = mpsc::unbounded_channel();
        let (hint_tx, _hint_rx) = mpsc::unbounded_channel();
        let mut manager = SessionManager::in_memory();
        let session = Session::new();
        let extensions = ExtensionRegistry::new();
        let result = handle_tui_command(
            "new",
            &extensions,
            &status_tx,
            &hint_tx,
            &mut manager,
            &session,
        )
        .unwrap();
        let TuiCommandResult::NewSession(fresh) = result else {
            panic!("new session expected");
        };
        assert!(fresh.context().is_empty());
    }

    #[test]
    fn fork_command_returns_forked_result() {
        let (status_tx, _status_rx) = mpsc::unbounded_channel();
        let (hint_tx, mut hint_rx) = mpsc::unbounded_channel();
        let mut manager = SessionManager::in_memory();
        let mut session = manager.create().unwrap();
        session.append(AgentMessage::user("seed"));
        let extensions = ExtensionRegistry::new();
        let result = handle_tui_command(
            "fork",
            &extensions,
            &status_tx,
            &hint_tx,
            &mut manager,
            &session,
        )
        .unwrap();
        let TuiCommandResult::Forked(forked) = result else {
            panic!("fork result expected");
        };
        assert_eq!(forked.session.context(), vec![AgentMessage::user("seed")]);
        assert!(hint_rx.try_recv().is_err(), "no hint on success");
    }

    #[test]
    fn fork_command_reports_error_as_hint() {
        let (status_tx, _status_rx) = mpsc::unbounded_channel();
        let (hint_tx, mut hint_rx) = mpsc::unbounded_channel();
        let mut manager = SessionManager::in_memory();
        let session = Session::new();
        let extensions = ExtensionRegistry::new();
        let result = handle_tui_command(
            "fork",
            &extensions,
            &status_tx,
            &hint_tx,
            &mut manager,
            &session,
        )
        .unwrap();
        assert!(matches!(result, TuiCommandResult::Continue));
        let hint = hint_rx.try_recv().unwrap();
        assert!(hint.contains("nothing to fork"), "unexpected hint: {hint}");
    }

    #[tokio::test]
    async fn lineage_command_writes_to_info_not_hint() {
        let (hint_tx, mut hint_rx) = mpsc::unbounded_channel();
        let (model_info_tx, mut model_info_rx) = mpsc::unbounded_channel();
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let mut manager = SessionManager::in_memory();
        let mut session = manager.create().unwrap();
        session.append(AgentMessage::user("hello"));
        let provider = tc_ai::OpenAiProvider::new("http://localhost", "k");
        let model = Model::new("m", "fake");
        let mut session_ctx = SessionCtx {
            hints: &hint_tx,
            manager: &mut manager,
            session: &mut session,
            provider: &provider,
            model: &model,
            events: &events_tx,
            model_info: &model_info_tx,
        };
        let handled =
            handle_session_command("lineage", &mut session_ctx, CancellationToken::new())
                .await
                .unwrap();
        assert!(handled);
        assert!(model_info_rx.try_recv().unwrap().contains("Root session"));
        assert!(
            hint_rx.try_recv().is_err(),
            "lineage must not use hint channel"
        );
    }

    fn resume_temp_root(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("toycode-resume-{}-{name}", std::process::id()))
    }

    #[test]
    fn collect_resume_sessions_skips_empty_and_bad_files() {
        let root = resume_temp_root("collect");
        let _ = std::fs::remove_dir_all(&root);
        let mut manager = SessionManager::with_root(root.clone());
        let mut session = manager.create().unwrap();
        session.append(AgentMessage::user("hello"));
        manager.save(&session).unwrap();
        std::fs::write(root.join("empty.jsonl"), "").unwrap();
        std::fs::write(root.join("bad.jsonl"), "not json").unwrap();

        let (sessions, paths, status) = collect_resume_sessions(&manager);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].message_count, 1);
        assert_eq!(paths.len(), 1);
        assert!(paths.contains_key(&sessions[0].id));
        assert_eq!(status, "1 session(s) skipped");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resume_preview_messages_loads_real_history() {
        let root = resume_temp_root("preview");
        let _ = std::fs::remove_dir_all(&root);
        let mut manager = SessionManager::with_root(root.clone());
        let mut session = manager.create().unwrap();
        session.append(AgentMessage::user("preview question"));
        manager.save(&session).unwrap();
        let id = manager
            .current_path()
            .and_then(|path| path.file_stem())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let (_, paths, _) = collect_resume_sessions(&manager);

        let messages = resume_preview_messages(&paths, &id).unwrap();
        assert_eq!(messages, vec![AgentMessage::user("preview question")]);
        assert!(resume_preview_messages(&paths, "missing").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resume_select_loads_target_and_rejects_unknown() {
        let root = resume_temp_root("select");
        let _ = std::fs::remove_dir_all(&root);
        let mut manager = SessionManager::with_root(root.clone());
        let mut target = manager.create().unwrap();
        target.append(AgentMessage::user("target content"));
        manager.save(&target).unwrap();
        let target_id = manager
            .current_path()
            .and_then(|path| path.file_stem())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let (_, paths, _) = collect_resume_sessions(&manager);
        let current = manager.create().unwrap();

        let loaded = resume_select(&mut manager, &current, &paths, &target_id).unwrap();
        assert_eq!(loaded.context(), vec![AgentMessage::user("target content")]);
        assert!(resume_select(&mut manager, &current, &paths, "missing").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
