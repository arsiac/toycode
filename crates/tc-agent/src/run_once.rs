//! 非交互模式的单次运行与会话收尾。

use std::error::Error;
use std::sync::{Arc, RwLock};

use crate::compact;
use crate::context::{self, DEFAULT_RESERVE_TOKENS};
use crate::session::{Session, SessionManager};
use tc_ai::{Model, OpenAiProvider, Provider};
use tc_config::{self, Config, Env, ModelOverride, Profile};
use tc_core::{
    AgentEvent, AgentMessage, AgentOptions, AgentRun, ExtensionRegistry, RunAgentExtensionsParams,
    run_agent_with_extensions,
};
use tc_tui::{print_json_events, print_text_events};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::app::{build_transform, find_previous_summary, handle_command, load_session};
use crate::{RunMode, RunOptions};

/// 单次非交互运行的入参集合。
pub(crate) struct RunOnceParams<'a> {
    /// 运行环境。
    pub(crate) env: &'a Env,
    /// 全局配置。
    pub(crate) config: &'a Config,
    /// 模型提供者。
    pub(crate) provider: &'a OpenAiProvider,
    /// 本次使用的模型。
    pub(crate) model: &'a Model,
    /// 扩展注册表。
    pub(crate) extensions: Arc<ExtensionRegistry>,
    /// 运行选项。
    pub(crate) options: RunOptions,
    /// 可选模型列表，命令处理会更新它。
    pub(crate) choices: &'a mut Vec<tc_config::ModelChoice>,
    /// 当前模型覆盖项。
    pub(crate) overrides: &'a [ModelOverride],
}

/// 会话收尾的入参集合。
pub(crate) struct FinishSessionParams<'a> {
    /// 会话管理器。
    pub(crate) manager: &'a mut SessionManager,
    /// 当前会话。
    pub(crate) session: &'a mut Session,
    /// 本轮产生的消息。
    pub(crate) messages: Vec<AgentMessage>,
    /// 运行前的消息数，用于定位新增消息。
    pub(crate) before_len: usize,
    /// 压缩摘要写回位置。
    pub(crate) summary: Arc<RwLock<Option<AgentMessage>>>,
    /// 指令注入占用的 token 数。
    pub(crate) instruction_tokens: u64,
    /// 压缩使用的模型提供者。
    pub(crate) provider: &'a dyn Provider,
    /// 压缩使用的模型。
    pub(crate) model: &'a Model,
    /// 会话事件发送端。
    pub(crate) events: &'a mpsc::UnboundedSender<AgentEvent>,
}

/// 运行一次非交互会话：读入提示词、启动 agent、输出结果并保存会话。
pub(crate) async fn run_once(params: RunOnceParams<'_>) -> Result<(), Box<dyn Error>> {
    let RunOnceParams {
        env,
        config,
        provider,
        model,
        extensions,
        options,
        choices,
        overrides,
    } = params;
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let prompt = match options.prompt {
        Some(prompt) => prompt,
        None => lines.next_line().await?.unwrap_or_default(),
    };
    if prompt.trim().is_empty() {
        return Err("provide a prompt via arguments or stdin".into());
    }
    eprintln!("[provider] {} ({})", model.provider, model.id);

    if let Some(command) = prompt.strip_prefix('/') {
        return handle_command(
            command.trim(),
            config,
            env,
            provider,
            model,
            choices,
            overrides,
        )
        .await;
    }

    let mut manager = SessionManager::new(Profile::current(), env);
    let removed = manager.prune(config.session.keep_days)?;
    debug!(
        removed,
        keep_days = config.session.keep_days,
        "session prune finished"
    );
    if removed > 0 {
        eprintln!("[session] pruned {removed} expired session(s)");
    }
    let mut session = load_session(&mut manager, options.continue_session)?;
    let mut messages = session.context();
    let before_len = messages.len();
    debug!(entries = before_len, "session history loaded");
    messages.push(AgentMessage::user(prompt.clone()));
    session.append(AgentMessage::user(prompt));

    let (steering_tx, steering_rx) = mpsc::unbounded_channel::<String>();
    let steering_cancel = CancellationToken::new();
    let steering_task_cancel = steering_cancel.clone();
    tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            // 取消后不再注入缓冲行，避免下轮意外重发。
            if steering_task_cancel.is_cancelled() || steering_tx.send(line).is_err() {
                break;
            }
        }
    });
    // 非交互模式无 follow-up 来源；core 保留该能力，待设计确定后接线。
    let (follow_tx, follow_rx) = mpsc::unbounded_channel::<String>();
    drop(follow_tx);
    let (summary, transform, instruction_tokens) = build_transform(&session, env);

    let cancel = CancellationToken::new();
    let signal_cancel = cancel.clone();
    let signal_steering_cancel = steering_cancel.clone();
    let signal_task = tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        signal_cancel.cancel();
        signal_steering_cancel.cancel();
    });

    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let finish_events = events_tx.clone();
    let mode = options.mode;
    let printer = tokio::spawn(async move {
        match mode {
            RunMode::Json => print_json_events(&mut events_rx).await,
            _ => print_text_events(&mut events_rx).await,
        }
    });

    debug!(
        model = %model.id,
        provider = %model.provider,
        context_window = model.context_window,
        max_tokens = model.max_output_tokens,
        max_retries = provider.max_retries(),
        history = before_len,
        instruction_tokens,
        active_tools = ?extensions.active_tool_names(),
        "agent run starting"
    );
    let result = run_agent_with_extensions(RunAgentExtensionsParams {
        run: AgentRun {
            provider,
            model,
            messages: &mut messages,
            steering: steering_rx,
            follow_up: follow_rx,
            cancel,
            events: events_tx,
            options: AgentOptions::default(),
        },
        extensions,
        transform: Some(transform),
    })
    .await;

    signal_task.abort();
    // 收尾事件需在 printer 退出前发出，故先 finish 再等待 printer。
    let finish_result = if result.is_ok() {
        finish_session(FinishSessionParams {
            manager: &mut manager,
            session: &mut session,
            messages,
            before_len,
            summary,
            instruction_tokens,
            provider,
            model,
            events: &finish_events,
        })
        .await
    } else {
        Ok(())
    };
    drop(finish_events);
    let print_result = printer.await?;
    result?;
    finish_result?;
    Ok(print_result?)
}

/// 回写新消息、检查压缩阈值并保存会话。
pub(crate) async fn finish_session(params: FinishSessionParams<'_>) -> Result<(), Box<dyn Error>> {
    let FinishSessionParams {
        manager,
        session,
        messages,
        before_len,
        summary,
        instruction_tokens,
        provider,
        model,
        events,
    } = params;
    for message in messages.into_iter().skip(before_len + 1) {
        session.append(message);
    }
    let tokens = context::estimate_tokens(&session.context()) + instruction_tokens;
    let threshold = (model.context_window as u64).saturating_sub(DEFAULT_RESERVE_TOKENS);
    debug!(
        tokens,
        threshold,
        reserve = DEFAULT_RESERVE_TOKENS,
        context_window = model.context_window,
        "compaction check"
    );
    if context::needs_compaction(tokens, model.context_window, DEFAULT_RESERVE_TOKENS) {
        let previous_text = find_previous_summary(session);
        let generated = compact::compact(
            provider,
            model,
            &session.context(),
            previous_text.as_deref(),
            tokio_util::sync::CancellationToken::new(),
        )
        .await?;
        let stored = format!("{}{generated}", compact::SUMMARY_PREFIX);
        session.append(AgentMessage::system(stored.clone()));
        *summary.write().expect("summary lock poisoned") = Some(AgentMessage::system(stored));
        let _ = events.send(AgentEvent::Compacted { summary: generated });
    }
    manager.save(session)?;
    let path = manager
        .current_path()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let _ = events.send(AgentEvent::SessionSaved { path });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tc_ai::{ContentDelta, EventStream, LlmMessage, RequestOptions, StreamEvent, ToolSpec};

    struct FakeProvider {
        events: Vec<StreamEvent>,
    }

    impl Provider for FakeProvider {
        fn id(&self) -> &str {
            "fake"
        }

        fn stream<'a>(
            &'a self,
            _model: &'a Model,
            _messages: &'a [LlmMessage],
            _tools: &'a [ToolSpec],
            _options: &'a RequestOptions,
            _cancel: CancellationToken,
        ) -> EventStream<'a> {
            Box::pin(futures::stream::iter(
                self.events.clone().into_iter().map(Ok),
            ))
        }
    }

    #[tokio::test]
    async fn finish_session_emits_compacted_and_saved() {
        let root =
            std::env::temp_dir().join(format!("toycode-finish-events-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut manager = SessionManager::with_root(root.clone());
        let mut session = manager.create().unwrap();
        session.append(AgentMessage::user("hello"));
        let saved_path = manager.current_path().unwrap().display().to_string();

        // 极小窗口令阈值为 0，强制触发自动压缩。
        let model = Model::with_options("tiny", "fake", DEFAULT_RESERVE_TOKENS as u32, false, None);
        let provider = FakeProvider {
            events: vec![
                StreamEvent::ContentBlockDelta {
                    index: 0,
                    delta: ContentDelta::Text {
                        text: "handoff summary".to_owned(),
                    },
                },
                StreamEvent::MessageStop,
            ],
        };
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        finish_session(FinishSessionParams {
            manager: &mut manager,
            session: &mut session,
            messages: vec![AgentMessage::user("hello")],
            before_len: 0,
            summary: Arc::new(RwLock::new(None)),
            instruction_tokens: 0,
            provider: &provider,
            model: &model,
            events: &events_tx,
        })
        .await
        .unwrap();

        assert!(matches!(
            events_rx.try_recv().unwrap(),
            AgentEvent::Compacted { summary } if summary == "handoff summary"
        ));
        assert!(matches!(
            events_rx.try_recv().unwrap(),
            AgentEvent::SessionSaved { path } if path == saved_path
        ));
        assert!(events_rx.try_recv().is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn finish_session_emits_only_saved_without_compaction() {
        let root =
            std::env::temp_dir().join(format!("toycode-finish-saved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut manager = SessionManager::with_root(root.clone());
        let mut session = manager.create().unwrap();
        session.append(AgentMessage::user("hello"));

        // 大窗口不触发压缩，provider 不会被调用。
        let model = Model::with_options("wide", "fake", 128_000, false, None);
        let provider = FakeProvider { events: vec![] };
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        finish_session(FinishSessionParams {
            manager: &mut manager,
            session: &mut session,
            messages: vec![AgentMessage::user("hello")],
            before_len: 0,
            summary: Arc::new(RwLock::new(None)),
            instruction_tokens: 0,
            provider: &provider,
            model: &model,
            events: &events_tx,
        })
        .await
        .unwrap();

        assert!(matches!(
            events_rx.try_recv().unwrap(),
            AgentEvent::SessionSaved { .. }
        ));
        assert!(events_rx.try_recv().is_err());

        let _ = std::fs::remove_dir_all(&root);
    }
}
