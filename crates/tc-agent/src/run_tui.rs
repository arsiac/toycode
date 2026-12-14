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
    EditorUi, FooterInfo, ModelUi, ResumeUi, SessionPreviewInfo, SessionUi, TuneUi, UiInput,
    run_tui,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::error;

use crate::app::{
    build_transform, find_previous_summary, git_branch, lineage_text, load_session,
    provider_setup_notice, short_cwd, tool_summary,
};
use crate::compact;
use crate::model::{apply_model_command, model_arg, select_model_runtime};
use crate::run_once::finish_session;
use crate::tune::{TuneState, commit, field_infos, tune_arg, tune_set_arg};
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
    let (events_tx, events_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<UiInput>();
    let (status_tx, status_rx) = mpsc::unbounded_channel::<Option<Vec<String>>>();
    let (notice_tx, notice_rx) = mpsc::unbounded_channel::<String>();
    let (user_tx, user_rx) = mpsc::unbounded_channel::<String>();
    let (info_tx, info_rx) = mpsc::unbounded_channel::<FooterInfo>();
    let (model_info_tx, model_info_rx) = mpsc::unbounded_channel::<String>();
    let (model_ui_tx, model_ui_rx) = mpsc::unbounded_channel::<ModelUi>();
    let (session_ui_tx, session_ui_rx) = mpsc::unbounded_channel::<SessionUi>();
    let (resume_ui_tx, resume_ui_rx) = mpsc::unbounded_channel::<ResumeUi>();
    let (tune_ui_tx, tune_ui_rx) = mpsc::unbounded_channel::<TuneUi>();
    let (editor_ui_tx, editor_ui_rx) = mpsc::unbounded_channel::<EditorUi>();
    let (run_state_tx, run_state_rx) = mpsc::unbounded_channel::<bool>();
    let (hint_tx, hint_rx) = mpsc::unbounded_channel::<String>();
    let (queue_tx, queue_rx) = mpsc::unbounded_channel::<Vec<String>>();
    let _ = status_tx.send(extensions.active_tool_names());
    let summary = tool_summary(&extensions);
    let home = env.vars.get("HOME").or_else(|| env.vars.get("USERPROFILE"));
    let cwd_path = env.cwd.as_deref();
    let cwd = cwd_path
        .map(|path| short_cwd(path, home))
        .unwrap_or_default();
    let branch = cwd_path.and_then(git_branch).unwrap_or_default();
    let cache_dir = tc_config::cache_dir(Profile::current(), env);
    let tui = tokio::spawn(run_tui(
        events_rx,
        input_tx,
        status_rx,
        notice_rx,
        user_rx,
        info_rx,
        model_info_rx,
        model_ui_rx,
        session_ui_rx,
        resume_ui_rx,
        tune_ui_rx,
        editor_ui_rx,
        run_state_rx,
        hint_rx,
        queue_rx,
        cwd,
        cache_dir,
        config.display.thinking,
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
            tool_summary: summary.clone(),
            setup_notice: setup_notice.clone(),
        });
    }
    let _ = info_tx.send(FooterInfo {
        context_window: model.context_window as u64,
        context_tokens: context::estimate_tokens(&session.context()),
        provider: model.provider.clone(),
        model: model.id.clone(),
        reasoning: model.reasoning,
        reasoning_effort: model.reasoning_effort.clone(),
        branch: branch.clone(),
    });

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
                    if let Some(arg) = model_arg(&command) {
                        let switched = apply_model_command(
                            arg,
                            config,
                            env,
                            choices,
                            &overrides,
                            &mut provider,
                            &mut model,
                            &model_ui_tx,
                            &model_info_tx,
                            &notice_tx,
                            &events_tx,
                        )
                        .await;
                        if let Some(selection) = switched {
                            tc_config::save_selection(Profile::current(), env, &selection);
                        }
                    } else if let Some(spec) = command.strip_prefix("model-select ") {
                        let switched = select_model_runtime(
                            spec.trim(),
                            choices,
                            &mut provider,
                            &mut model,
                            &model_info_tx,
                            &notice_tx,
                            &events_tx,
                        );
                        if let Some(selection) = switched {
                            tc_config::save_selection(Profile::current(), env, &selection);
                        }
                    } else if let Some(arg) = tune_arg(&command) {
                        // 空参数打开弹窗；内部命令提交参数变更。
                        if arg.is_empty() {
                            let _ = tune_ui_tx.send(TuneUi::Open {
                                model: format!("{}/{}", model.provider, model.id),
                                fields: field_infos(&model, &config.overrides, tune_state.overrides()),
                            });
                        } else {
                            let result = apply_tune_internal(
                                arg,
                                config,
                                env,
                                &mut tune_state,
                                &mut overrides,
                                choices,
                                &mut model,
                                &tune_ui_tx,
                                &events_tx,
                            );
                            if let Err(error) = result {
                                let _ = notice_tx.send(error);
                            }
                            let tokens = context::estimate_tokens(&session.context());
                            let _ = info_tx.send(FooterInfo {
                                context_window: model.context_window as u64,
                                context_tokens: tokens,
                                provider: model.provider.clone(),
                                model: model.id.clone(),
                                reasoning: model.reasoning,
                                reasoning_effort: model.reasoning_effort.clone(),
                                branch: branch.clone(),
                            });
                        }
                    } else if command == "resume" {
                        let (sessions, paths, status) = collect_resume_sessions(&manager);
                        // 抽屉打开即预览最新会话，左侧立刻显示其真实历史。
                        let latest = sessions
                            .iter()
                            .max_by_key(|info| info.last_activity_ms)
                            .map(|info| info.id.clone());
                        resume_paths = paths;
                        let _ = resume_ui_tx.send(ResumeUi::Open { sessions, status });
                        if let Some(id) = latest
                            && let Ok(messages) = resume_preview_messages(&resume_paths, &id)
                        {
                            let _ = resume_ui_tx.send(ResumeUi::Preview { messages });
                        }
                    } else if let Some(id) = command.strip_prefix("resume-preview ") {
                        match resume_preview_messages(&resume_paths, id.trim()) {
                            Ok(messages) => {
                                let _ = resume_ui_tx.send(ResumeUi::Preview { messages });
                            }
                            Err(error) => {
                                let _ = hint_tx.send(format!("Command failed: {error}"));
                            }
                        }
                    } else if let Some(id) = command.strip_prefix("resume-select ") {
                        let id = id.trim().to_owned();
                        let active = manager
                            .current_path()
                            .and_then(|path| path.file_stem())
                            .is_some_and(|stem| stem.to_string_lossy() == id.as_str());
                        if !active {
                            match resume_select(&mut manager, &session, &resume_paths, &id) {
                                Ok(loaded) => {
                                    session = loaded;
                                    let messages = session.context();
                                    let tokens = context::estimate_tokens(&messages);
                                    let _ = session_ui_tx.send(SessionUi::Loaded(messages));
                                    let _ = info_tx.send(FooterInfo {
                                        context_window: model.context_window as u64,
                                        context_tokens: tokens,
                                        provider: model.provider.clone(),
                                        model: model.id.clone(),
                                        reasoning: model.reasoning,
                                        reasoning_effort: model.reasoning_effort.clone(),
                                        branch: branch.clone(),
                                    });
                                    let _ = hint_tx.send(format!("Resumed session {id}"));
                                }
                                Err(error) => {
                                    let _ = hint_tx.send(format!("Command failed: {error}"));
                                }
                            }
                        }
                    } else {
                        match handle_session_command(
                            &command,
                            &hint_tx,
                            &mut manager,
                            &mut session,
                            &provider,
                            &model,
                            CancellationToken::new(),
                            &events_tx,
                            &model_info_tx,
                        )
                        .await
                        {
                            Ok(true) => continue,
                            Ok(false) => {}
                            Err(error) => {
                                let _ = hint_tx.send(format!("Command failed: {error}"));
                                continue;
                            }
                        }
                        let handled = handle_tui_command(
                            &command,
                            &extensions,
                            &status_tx,
                            &hint_tx,
                            &mut manager,
                            &session,
                        )?;
                        match handled {
                            TuiCommandResult::Quit => break,
                            TuiCommandResult::Continue => continue,
                            TuiCommandResult::OpenEditor => {
                                let _ = editor_ui_tx.send(EditorUi::Open);
                                continue;
                            }
                            TuiCommandResult::NewSession(fresh) => {
                                session = fresh;
                                let _ = session_ui_tx.send(SessionUi::Reset {
                                    tool_summary: summary.clone(),
                                    setup_notice: None,
                                });
                                let _ = info_tx.send(FooterInfo {
                                    context_window: model.context_window as u64,
                                    context_tokens: 0,
                                    provider: model.provider.clone(),
                                    model: model.id.clone(),
                                    reasoning: model.reasoning,
                                    reasoning_effort: model.reasoning_effort.clone(),
                                    branch: branch.clone(),
                                });
                                continue;
                            }
                            TuiCommandResult::Forked(result) => {
                                // 取值全部在移动 session 之前完成。
                                let messages = result.session.context();
                                let child_id = result.child_id.clone();
                                let parent_id = result.parent_id.clone();
                                let fork_node_id = result.fork_node_id.clone();
                                let lineage_error = result.lineage_error.clone();
                                let _ = events_tx.send(AgentEvent::SessionForked {
                                    parent_id: parent_id.clone(),
                                    child_id: child_id.clone(),
                                    fork_node_id: fork_node_id.clone(),
                                    lineage_error: lineage_error.clone(),
                                });
                                let tokens = context::estimate_tokens(&messages);
                                let _ = session_ui_tx.send(SessionUi::Loaded(messages));
                                let _ = info_tx.send(FooterInfo {
                                    context_window: model.context_window as u64,
                                    context_tokens: tokens,
                                    provider: model.provider.clone(),
                                    model: model.id.clone(),
                                    reasoning: model.reasoning,
                                    reasoning_effort: model.reasoning_effort.clone(),
                                    branch: branch.clone(),
                                });
                                session = result.session;
                                match lineage_error {
                                    Some(error) => {
                                        let _ = hint_tx.send(format!(
                                            "Forked {child_id} but lineage write failed: {error}"
                                        ));
                                    }
                                    None => {
                                        let _ = hint_tx.send(format!(
                                            "Forked session {child_id} from {parent_id}@{fork_node_id}"
                                        ));
                                    }
                                }
                                continue;
                            }
                        }
                    }
                    let _ = info_tx.send(FooterInfo {
                        context_window: model.context_window as u64,
                        context_tokens: context::estimate_tokens(&session.context()),
                        provider: model.provider.clone(),
                        model: model.id.clone(),
                        reasoning: model.reasoning,
                        reasoning_effort: model.reasoning_effort.clone(),
                        branch: branch.clone(),
                    });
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
        let (compact_tx, mut compact_rx) = mpsc::unbounded_channel::<Result<String, String>>();
        let mut compact_running = false;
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
                        UiInput::Command(command) => match command.as_str() {
                            "interrupt" => cancel.cancel(),
                            "plan" => {
                                extensions.run_command("plan", "");
                                let _ = status_tx.send(extensions.active_tool_names());
                            }
                            "quit" | "exit" => {
                                cancel.cancel();
                                quitting = true;
                            }
                            other => {
                                if let Some(arg) = model_arg(other) {
                                    pending_switch.push_back(arg.to_owned());
                                } else if let Some(spec) = other.strip_prefix("model-select ") {
                                    pending_switch.push_back(spec.trim().to_owned());
                                } else if other == "new" || other == "fork" {
                                    // 运行中不支持新建/分叉会话，给出明确反馈而非静默丢弃。
                                    let _ = hint_tx.send(format!(
                                        "Command unavailable while running: /{other}"
                                    ));
                                } else if other == "resume"
                                    || other.starts_with("resume-preview ")
                                    || other.starts_with("resume-select ")
                                {
                                    let _ = hint_tx.send(
                                        "Command unavailable while running: /resume".to_owned(),
                                    );
                                } else if tune_arg(other).is_some() {
                                    let _ = hint_tx.send(
                                        "Command unavailable while running: /tune".to_owned(),
                                    );
                                } else if other == "editor" || other.starts_with("editor ") {
                                    let _ = hint_tx.send(
                                        "Command unavailable while running: /editor".to_owned(),
                                    );
                                } else if other == "compact" {
                                    if compact_running {
                                        let _ =
                                            hint_tx.send("Compaction already in progress".to_owned());
                                    } else {
                                        spawn_compact(
                                            &provider,
                                            &model,
                                            &session,
                                            cancel.clone(),
                                            compact_tx.clone(),
                                        );
                                        compact_running = true;
                                        let _ =
                                            hint_tx.send("Compacting in background...".to_owned());
                                    }
                                } else {
                                    match handle_session_command(
                                        other,
                                        &hint_tx,
                                        &mut manager,
                                        &mut session,
                                        &provider,
                                        &model,
                                        cancel.clone(),
                                        &events_tx,
                                        &model_info_tx,
                                    )
                                    .await
                                    {
                                        Ok(true) => {}
                                        Ok(false) => {
                                            let _ =
                                                hint_tx.send(format!("Unknown command: /{other}"));
                                        }
                                        Err(error) => {
                                            let _ = hint_tx.send(format!("Command failed: {error}"));
                                        }
                                    }
                                }
                            }
                        }
                    },
                    Some(summary) = compact_rx.recv() => {
                        compact_running = false;
                        apply_compact_summary(
                            summary,
                            &mut session,
                            &mut manager,
                            &events_tx,
                            &hint_tx,
                        );
                        let _ = info_tx.send(FooterInfo {
                            context_window: model.context_window as u64,
                            context_tokens: context::estimate_tokens(&session.context()),
                            provider: model.provider.clone(),
                            model: model.id.clone(),
                            reasoning: model.reasoning,
                            reasoning_effort: model.reasoning_effort.clone(),
                            branch: branch.clone(),
                        });
                    }
                    result = &mut agent => break result,
                }
            }
        };
        // agent 先结束时仍需收完后台摘要，避免丢失手动压缩结果。
        if compact_running && let Some(summary) = compact_rx.recv().await {
            apply_compact_summary(summary, &mut session, &mut manager, &events_tx, &hint_tx);
            let _ = info_tx.send(FooterInfo {
                context_window: model.context_window as u64,
                context_tokens: context::estimate_tokens(&session.context()),
                provider: model.provider.clone(),
                model: model.id.clone(),
                reasoning: model.reasoning,
                reasoning_effort: model.reasoning_effort.clone(),
                branch: branch.clone(),
            });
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
                config,
                env,
                choices,
                &overrides,
                &mut provider,
                &mut model,
                &model_ui_tx,
                &model_info_tx,
                &notice_tx,
                &events_tx,
            )
            .await;
            if let Some(selection) = switched {
                tc_config::save_selection(Profile::current(), env, &selection);
            }
        }
        let _ = status_tx.send(extensions.active_tool_names());
        let _ = info_tx.send(FooterInfo {
            context_window: model.context_window as u64,
            context_tokens: context::estimate_tokens(&session.context()),
            provider: model.provider.clone(),
            model: model.id.clone(),
            reasoning: model.reasoning,
            reasoning_effort: model.reasoning_effort.clone(),
            branch: branch.clone(),
        });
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
    let (events_tx, events_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<UiInput>();
    let (status_tx, status_rx) = mpsc::unbounded_channel::<Option<Vec<String>>>();
    let (notice_tx, notice_rx) = mpsc::unbounded_channel::<String>();
    let (user_tx, user_rx) = mpsc::unbounded_channel::<String>();
    let (info_tx, info_rx) = mpsc::unbounded_channel::<FooterInfo>();
    let (model_info_tx, model_info_rx) = mpsc::unbounded_channel::<String>();
    let (model_ui_tx, model_ui_rx) = mpsc::unbounded_channel::<ModelUi>();
    let (session_ui_tx, session_ui_rx) = mpsc::unbounded_channel::<SessionUi>();
    let (resume_ui_tx, resume_ui_rx) = mpsc::unbounded_channel::<ResumeUi>();
    let (tune_ui_tx, tune_ui_rx) = mpsc::unbounded_channel::<TuneUi>();
    let (run_state_tx, run_state_rx) = mpsc::unbounded_channel::<bool>();
    let (hint_tx, hint_rx) = mpsc::unbounded_channel::<String>();
    let (queue_tx, queue_rx) = mpsc::unbounded_channel::<Vec<String>>();
    let (editor_ui_tx, editor_ui_rx) = mpsc::unbounded_channel::<EditorUi>();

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
    let _ = info_tx.send(FooterInfo {
        branch,
        ..FooterInfo::default()
    });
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
        events_rx,
        input_tx,
        status_rx,
        notice_rx,
        user_rx,
        info_rx,
        model_info_rx,
        model_ui_rx,
        session_ui_rx,
        resume_ui_rx,
        tune_ui_rx,
        editor_ui_rx,
        run_state_rx,
        hint_rx,
        queue_rx,
        cwd,
        cache_dir,
        config.display.thinking,
    ));

    loop {
        match input_rx.recv().await {
            Some(UiInput::Command(command)) => {
                if command == "quit" || command == "exit" {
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
#[allow(clippy::too_many_arguments)]
fn apply_tune_internal(
    arg: &str,
    config: &Config,
    env: &Env,
    state: &mut TuneState,
    overrides: &mut Vec<ModelOverride>,
    choices: &mut [tc_config::ModelChoice],
    model: &mut Model,
    tune_ui_tx: &mpsc::UnboundedSender<TuneUi>,
    events_tx: &mpsc::UnboundedSender<AgentEvent>,
) -> Result<(), String> {
    let (provider, model_id) = (model.provider.clone(), model.id.clone());
    match arg {
        "tune-toggle" => {
            state.toggle(&provider, &model_id, model.reasoning);
        }
        "tune-reset" => {
            state.reset(&provider, &model_id);
        }
        "tune-clear-effort" => {
            state.clear_effort(&provider, &model_id);
        }
        other if other.starts_with("tune-set ") => {
            let (key, value) = tune_set_arg(other).ok_or("invalid tune-set command")?;
            state.set(&provider, &model_id, &key, &value)?;
        }
        other => {
            crate::tune::apply_text_command(other, &provider, &model_id, state)?;
        }
    }
    commit(
        config,
        env,
        Profile::current(),
        state,
        overrides,
        choices,
        model,
        tune_ui_tx,
        events_tx,
    );
    Ok(())
}

/// 处理会话相关的斜杠命令，返回是否已消费。
#[allow(clippy::too_many_arguments)]
async fn handle_session_command(
    command: &str,
    hint_tx: &mpsc::UnboundedSender<String>,
    manager: &mut SessionManager,
    session: &mut Session,
    provider: &OpenAiProvider,
    model: &Model,
    cancel: CancellationToken,
    events: &mpsc::UnboundedSender<AgentEvent>,
    model_info_tx: &mpsc::UnboundedSender<String>,
) -> Result<bool, Box<dyn Error>> {
    match command {
        // `/lineage` 复用模型信息通道（push_info）落 transcript；因与 footer 的 `info_tx` 同名冲突，保留原名。
        "lineage" => {
            let _ = model_info_tx.send(lineage_text(manager, session));
            Ok(true)
        }
        "compact" => {
            let previous = find_previous_summary(session);
            let summary = compact::compact(
                provider,
                model,
                &session.context(),
                previous.as_deref(),
                cancel,
            )
            .await?;
            session.append(AgentMessage::system(format!(
                "{}{summary}",
                compact::SUMMARY_PREFIX
            )));
            let _ = events.send(AgentEvent::Compacted {
                summary: summary.clone(),
            });
            manager.save(session)?;
            let path = manager
                .current_path()
                .map(|path| path.display().to_string())
                .unwrap_or_default();
            let _ = events.send(AgentEvent::SessionSaved { path });
            let _ = hint_tx.send("Compaction summary saved".to_owned());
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
mod tests {
    use super::*;
    use tc_ai::{ContentDelta, EventStream, LlmMessage, RequestOptions, StreamEvent, ToolSpec};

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
        let handled = handle_session_command(
            "lineage",
            &hint_tx,
            &mut manager,
            &mut session,
            &provider,
            &model,
            CancellationToken::new(),
            &events_tx,
            &model_info_tx,
        )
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
