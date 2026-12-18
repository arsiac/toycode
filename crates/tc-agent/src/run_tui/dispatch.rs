// 命令分发：借用视图与三条分发链。

use super::compact::spawn_compact;
use super::resume::{collect_resume_sessions, resume_preview_messages, resume_select};
use super::session::{SessionCtx, handle_session_command, handle_tui_command};
use super::tune::apply_tune_internal;
use super::*;

#[derive(Clone, Copy)]
pub(super) struct UiSenders<'a> {
    pub(super) events: &'a mpsc::UnboundedSender<AgentEvent>,
    pub(super) status: &'a mpsc::UnboundedSender<Option<Vec<String>>>,
    pub(super) notices: &'a mpsc::UnboundedSender<String>,
    pub(super) footer_info: &'a mpsc::UnboundedSender<FooterInfo>,
    pub(super) model_info: &'a mpsc::UnboundedSender<String>,
    pub(super) model_ui: &'a mpsc::UnboundedSender<ModelUi>,
    pub(super) session_ui: &'a mpsc::UnboundedSender<SessionUi>,
    pub(super) resume_ui: &'a mpsc::UnboundedSender<ResumeUi>,
    pub(super) tune_ui: &'a mpsc::UnboundedSender<TuneUi>,
    pub(super) editor_ui: &'a mpsc::UnboundedSender<EditorUi>,
    pub(super) hints: &'a mpsc::UnboundedSender<String>,
}

/// 后台压缩状态：每轮重建，running 用于去重提示，rx 收后台摘要。
pub(super) struct CompactState {
    pub(super) running: bool,
    pub(super) rx: mpsc::UnboundedReceiver<Result<String, String>>,
}

/// 空闲链的借用视图：agent 未运行，可借 model/provider 的可变引用。
pub(super) struct IdleCtx<'a> {
    pub(super) env: &'a Env,
    pub(super) config: &'a Config,
    pub(super) choices: &'a mut Vec<tc_config::ModelChoice>,
    pub(super) extensions: &'a Arc<ExtensionRegistry>,
    pub(super) manager: &'a mut SessionManager,
    pub(super) session: &'a mut Session,
    pub(super) provider: &'a mut LlmProvider,
    pub(super) model: &'a mut Model,
    pub(super) tune_state: &'a mut TuneState,
    pub(super) overrides: &'a mut Vec<ModelOverride>,
    pub(super) resume_paths: &'a mut HashMap<String, PathBuf>,
    pub(super) sockets: UiSenders<'a>,
    pub(super) branch: &'a str,
    pub(super) tool_summary: &'a str,
}

/// 运行链的借用视图：共享借用字段与 agent future 兼容，可变字段与其不相交。
pub(super) struct RunCtx<'a> {
    pub(super) provider: &'a LlmProvider,
    pub(super) model: &'a Model,
    pub(super) choices: &'a mut Vec<tc_config::ModelChoice>,
    pub(super) extensions: &'a Arc<ExtensionRegistry>,
    pub(super) cancel: &'a CancellationToken,
    pub(super) manager: &'a mut SessionManager,
    pub(super) session: &'a mut Session,
    pub(super) pending_switch: &'a mut VecDeque<String>,
    pub(super) compact: &'a mut CompactState,
    pub(super) compact_tx: &'a mpsc::UnboundedSender<Result<String, String>>,
    pub(super) sockets: UiSenders<'a>,
    pub(super) quitting: &'a mut bool,
}

/// 空闲链：match 全量 Command，未识别交给 Tui 域发 hint。
/// Prompt 不是 Command，由主循环在调用本函数前分流。
pub(super) async fn dispatch_idle(
    cmd: Command,
    ctx: &mut IdleCtx<'_>,
) -> Result<Flow, Box<dyn Error>> {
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
                    fields: field_infos(
                        ctx.model,
                        &ctx.config.overrides,
                        ctx.tune_state.overrides(),
                    ),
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
            let _ = ctx
                .sockets
                .resume_ui
                .send(ResumeUi::Open { sessions, status });
            if let Some(id) = latest
                && let Ok(messages) = resume_preview_messages(ctx.resume_paths, &id)
            {
                let _ = ctx.sockets.resume_ui.send(ResumeUi::Preview { messages });
            }
        }
        Command::ResumePreview { id } => match resume_preview_messages(ctx.resume_paths, &id) {
            Ok(messages) => {
                let _ = ctx.sockets.resume_ui.send(ResumeUi::Preview { messages });
            }
            Err(error) => {
                let _ = ctx.sockets.hints.send(format!("Command failed: {error}"));
            }
        },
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
                match handle_session_command(&name, &mut session_ctx, CancellationToken::new())
                    .await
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
pub(super) async fn dispatch_tui(
    name: &str,
    ctx: &mut IdleCtx<'_>,
) -> Result<Flow, Box<dyn Error>> {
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
pub(super) async fn session_fallback(ctx: &mut RunCtx<'_>, name: &str) -> Flow {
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
pub(super) fn rejected(ctx: &RunCtx<'_>, what: &str) -> Flow {
    let hint = format!("Command unavailable while running: /{what}");
    let _ = ctx.sockets.hints.send(hint.clone());
    Flow::Rejected(hint)
}

/// 运行链：match 全量 Command，不支持的 family 返回 Flow::Rejected。
pub(super) async fn dispatch_running(cmd: Command, ctx: &mut RunCtx<'_>) -> Flow {
    match cmd {
        Command::Interrupt => ctx.cancel.cancel(),
        Command::Model { arg } => {
            if arg.is_empty() {
                // 运行中同样可以浏览并选择模型；切换排队到本轮结束后生效。
                open_model_selector(
                    ctx.choices,
                    ctx.model,
                    "",
                    "Model switch applies after this turn.",
                    ctx.sockets.model_ui,
                );
            } else {
                ctx.pending_switch.push_back(arg);
            }
        }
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
pub(super) fn format_runtime_error(error: &dyn Error) -> String {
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
