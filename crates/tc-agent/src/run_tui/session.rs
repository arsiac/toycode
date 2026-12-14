// 会话域斜杠命令与 TUI 命令。

use super::*;

/// 会话命令的借用视图，收口 handle_session_command 的长参数。
pub(super) struct SessionCtx<'a> {
    pub(super) hints: &'a mpsc::UnboundedSender<String>,
    pub(super) manager: &'a mut SessionManager,
    pub(super) session: &'a mut Session,
    pub(super) provider: &'a OpenAiProvider,
    pub(super) model: &'a Model,
    pub(super) events: &'a mpsc::UnboundedSender<AgentEvent>,
    pub(super) model_info: &'a mpsc::UnboundedSender<String>,
}

/// 处理会话相关的斜杠命令，返回是否已消费。
pub(super) async fn handle_session_command(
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
            let summary = crate::compact::compact(
                ctx.provider,
                ctx.model,
                &ctx.session.context(),
                previous.as_deref(),
                cancel,
            )
            .await?;
            ctx.session.append(AgentMessage::system(format!(
                "{}{summary}",
                crate::compact::SUMMARY_PREFIX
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

pub(super) fn handle_tui_command(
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
