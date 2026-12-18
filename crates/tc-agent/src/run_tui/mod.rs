//! TUI 模式编排：事件通道、命令分发与 agent 轮次循环。

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use crate::context;
use crate::session::{ForkResult, Session, SessionManager};
use tc_ai::{LlmProvider, Model};
use tc_config::{self, Config, Env, Profile};
use tc_core::{
    AgentEndReason, AgentEvent, AgentMessage, AgentOptions, AgentRun, AgentRunOutcome,
    ExtensionRegistry, RunAgentExtensionsParams, StopNotice, run_agent_with_extensions,
};
use tc_tui::{
    EditorUi, FooterInfo, ModelUi, ResumeUi, SessionPreviewInfo, SessionUi, TuiEnv, TuneUi,
    UiInput, UiMailbox, run_tui,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::error;

use crate::app::{
    build_transform, find_previous_summary, git_branch, lineage_text, load_session,
    provider_setup_notice, short_cwd, tool_summary, visible_tool_names,
};
use crate::model::{
    ModelCmdCtx, apply_model_command, model_arg, open_model_selector, select_model_runtime,
};
use crate::run_once::{CompactionGuard, FinishSessionParams, finish_session};
use crate::tune::{CommitCtx, TuneState, commit, field_infos, tune_arg, tune_set_arg};
use tc_config::ModelOverride;

mod command;
mod compact;
mod dispatch;
mod resume;
mod session;
mod tune;

#[cfg(test)]
mod tests;

use command::{Command, Flow, parse_command};
use compact::apply_compact_summary;
use dispatch::{
    CompactState, IdleCtx, RunCtx, UiSenders, dispatch_idle, dispatch_running, format_runtime_error,
};

#[cfg(test)]
use compact::*;
#[cfg(test)]
use resume::*;
#[cfg(test)]
use session::*;

/// TUI 模式的运行参数。
pub(crate) struct TuiRun<'a> {
    pub(crate) env: &'a Env,
    pub(crate) config: &'a Config,
    pub(crate) provider: LlmProvider,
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
    /// 最大轮次数；None 表示回退到配置值。
    pub(crate) max_turns: Option<usize>,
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
/// 启动 TUI 并驱动 agent 轮次循环。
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
        max_turns,
    } = run;
    let max_turns = max_turns.unwrap_or(config.agent.max_turns);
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
    let mut compaction_guard = CompactionGuard::new(session.context().len());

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
        // stop_notice 每轮重置，只反映本轮结果，避免上一轮的停止原因污染下一轮。
        let mut stop_notice: Option<StopNotice> = None;
        let mut messages = session.context();
        let before_len = messages.len();
        messages.push(AgentMessage::user(prompt.clone()));
        let _ = user_tx.send(prompt.clone());
        session.append(AgentMessage::user(prompt));
        let tool_names = visible_tool_names(config, &extensions);
        let (summary_lock, transform, instruction_tokens) =
            build_transform(&session, env, &tool_names);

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
            let agent = run_agent_with_extensions(RunAgentExtensionsParams {
                run: AgentRun {
                    provider: &provider,
                    model: &model,
                    messages: &mut messages,
                    steering: steering_rx,
                    follow_up: follow_rx,
                    cancel: cancel.clone(),
                    events: events_tx.clone(),
                    options: AgentOptions {
                        max_turns,
                        max_truncation_retries: 2,
                        session_id: manager
                            .current_path()
                            .and_then(|path| path.file_stem())
                            .map(|stem| stem.to_string_lossy().into_owned()),
                    },
                },
                extensions: Arc::clone(&extensions),
                transform: Some(transform.clone()),
            });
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
                                choices,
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
                            &mut compaction_guard,
                            &summary_lock,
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
        if compact.running
            && let Some(summary) = compact.rx.recv().await
        {
            apply_compact_summary(
                summary,
                &mut session,
                &mut manager,
                &events_tx,
                hint_tx,
                &mut compaction_guard,
                &summary_lock,
            );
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
            Ok(outcome) => {
                paused = false;
                let AgentRunOutcome {
                    reason,
                    turns_executed,
                } = outcome;
                // TUI 不退出进程，但仍按 reason 写入 stop_notice 以追加会话说明。
                match reason {
                    AgentEndReason::MaxTurns => {
                        stop_notice = Some(StopNotice::TurnLimit {
                            turns_executed,
                            max_turns,
                        });
                    }
                    AgentEndReason::Error => stop_notice = Some(StopNotice::Error),
                    AgentEndReason::Completed | AgentEndReason::Cancelled => {}
                }
                if let Err(error) = finish_session(FinishSessionParams {
                    manager: &mut manager,
                    session: &mut session,
                    messages,
                    before_len,
                    summary: summary_lock,
                    instruction_tokens,
                    provider: &provider,
                    model: &model,
                    events: &events_tx,
                    transform: &transform,
                    reserve_tokens: config.agent.reserve_tokens,
                    hard_reserve_tokens: config.agent.hard_reserve_tokens,
                    guard: &mut compaction_guard,
                    stop_notice: &mut stop_notice,
                    cancel: cancel.clone(),
                    turns_executed,
                    max_turns,
                })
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
                // 本轮已产生的 assistant/tool 消息同样回写，避免只留下 user prompt。
                for message in messages.into_iter().skip(before_len + 1) {
                    session.append(message);
                }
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
