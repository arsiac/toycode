//! 非交互模式的单次运行与会话收尾。

use std::error::Error;
use std::sync::{Arc, RwLock};

use crate::compact;
use crate::context;
use crate::session::{Session, SessionManager};
use tc_ai::{LlmProvider, Model, Provider};
use tc_config::{self, Config, Env, ModelOverride, Profile};
use tc_core::{
    AgentEndReason, AgentEvent, AgentMessage, AgentOptions, AgentRun, AgentRunOutcome,
    ContextTransform, ExtensionRegistry, RunAgentExtensionsParams, StopNotice,
    run_agent_with_extensions, stop_notice_text,
};
use tc_tui::{print_json_events, print_text_events};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use crate::app::{
    build_transform, find_previous_summary, handle_command, load_session, visible_tool_names,
};
use crate::{RunMode, RunOptions, RunStoppedError};

/// 停止原因说明前缀，写入会话以便恢复后可见。
pub(crate) const STOP_NOTICE_PREFIX: &str = "[agent-stop] ";

/// 压缩防重状态，由运行入口持有并跨收尾调用复用。
pub(crate) struct CompactionGuard {
    /// 上次成功压缩时的会话上下文消息数。
    pub(crate) last_compacted_len: usize,
}

impl CompactionGuard {
    pub(crate) fn new(len: usize) -> Self {
        Self {
            last_compacted_len: len,
        }
    }
}

/// 单次非交互运行的入参集合。
pub(crate) struct RunOnceParams<'a> {
    /// 运行环境。
    pub(crate) env: &'a Env,
    /// 全局配置。
    pub(crate) config: &'a Config,
    /// 模型提供者。
    pub(crate) provider: &'a LlmProvider,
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
    /// 上下文投影，用于压缩后硬阈值重估。
    pub(crate) transform: &'a ContextTransform,
    /// 软压缩预留 token。
    pub(crate) reserve_tokens: u64,
    /// 硬阈值预留 token；0 表示禁用。
    pub(crate) hard_reserve_tokens: u64,
    /// 压缩防重状态，跨收尾调用复用。
    pub(crate) guard: &'a mut CompactionGuard,
    /// 本轮停止原因；入口按 reason 写入，收尾可覆盖为上下文失败。
    pub(crate) stop_notice: &'a mut Option<StopNotice>,
    /// 压缩使用的取消令牌，复用运行令牌。
    pub(crate) cancel: CancellationToken,
    /// 本轮已执行轮次数，来自 AgentRunOutcome。
    pub(crate) turns_executed: usize,
    /// 合并后的轮次上限，用于停止原因文案。
    pub(crate) max_turns: usize,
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
    let mut compaction_guard = CompactionGuard::new(session.context().len());
    let mut stop_notice: Option<StopNotice> = None;
    let max_turns = options.max_turns.unwrap_or(config.agent.max_turns);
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
    let tool_names = visible_tool_names(config, &extensions);
    let (summary, transform, instruction_tokens) = build_transform(&session, env, &tool_names);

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
            cancel: cancel.clone(),
            events: events_tx,
            options: AgentOptions {
                max_turns,
                max_truncation_retries: 2,
                session_id: manager
                    .current_path()
                    .and_then(|path| path.file_stem())
                    .map(|stem| stem.to_string_lossy().into_owned()),
            },
        },
        extensions,
        transform: Some(transform.clone()),
    })
    .await;

    // 从结构化 outcome 取 reason 与轮次数写入 stop_notice，不依赖事件流。
    if let Ok(outcome) = &result {
        match outcome.reason {
            AgentEndReason::MaxTurns => {
                stop_notice = Some(StopNotice::TurnLimit {
                    turns_executed: outcome.turns_executed,
                    max_turns,
                });
            }
            AgentEndReason::Error => stop_notice = Some(StopNotice::Error),
            AgentEndReason::Completed | AgentEndReason::Cancelled => {}
        }
    }
    let turns_executed = result
        .as_ref()
        .map(|outcome: &AgentRunOutcome| outcome.turns_executed)
        .unwrap_or(0);

    // 信号处理器保持到运行结束：收尾压缩复用运行 token，Ctrl-C 可中断压缩且不发失败事件。
    drop(signal_task);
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
            transform: &transform,
            reserve_tokens: config.agent.reserve_tokens,
            hard_reserve_tokens: config.agent.hard_reserve_tokens,
            guard: &mut compaction_guard,
            stop_notice: &mut stop_notice,
            cancel,
            turns_executed,
            max_turns,
        })
        .await
    } else {
        // provider 错误时也回写已产生的消息，避免本轮 assistant/tool 结果丢失。
        for message in messages.into_iter().skip(before_len + 1) {
            session.append(message);
        }
        if let Err(error) = manager.save(&session) {
            error!(error = %error, "failed to save session after agent error");
        }
        Ok(())
    };
    drop(finish_events);
    let print_result = printer.await?;
    // 所有事件发完、printer 消费完后再返回错误，避免输出截断。
    result?;
    finish_result?;
    if let Some(notice) = stop_notice {
        let text = stop_notice_text(&notice);
        return Err(match notice {
            StopNotice::TurnLimit { .. } => Box::new(RunStoppedError::TurnLimit(text)),
            StopNotice::ContextLimit { .. } => Box::new(RunStoppedError::ContextLimit(text)),
            StopNotice::Error => Box::new(RunStoppedError::Error(text)),
        });
    }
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
        transform,
        reserve_tokens,
        hard_reserve_tokens,
        guard,
        stop_notice,
        cancel,
        turns_executed,
        max_turns,
    } = params;
    for message in messages.into_iter().skip(before_len + 1) {
        session.append(message);
    }

    // 软阈值：正常压缩；成功后更新 guard，避免同批消息反复压缩。
    let tokens = context::estimate_tokens(&session.context()) + instruction_tokens;
    let threshold = (model.context_window as u64).saturating_sub(reserve_tokens);
    debug!(
        tokens,
        threshold,
        reserve = reserve_tokens,
        context_window = model.context_window,
        "compaction check"
    );
    if context::needs_compaction(tokens, model.context_window, reserve_tokens)
        && session.context().len() > guard.last_compacted_len
    {
        let previous_text = find_previous_summary(session);
        match compact::compact(
            provider,
            model,
            &session.context(),
            previous_text.as_deref(),
            cancel.clone(),
        )
        .await
        {
            Ok(generated) => {
                let stored = format!("{}{generated}", compact::SUMMARY_PREFIX);
                session.append(AgentMessage::system(stored.clone()));
                *summary.write().expect("summary lock poisoned") =
                    Some(AgentMessage::system(stored));
                let _ = events.send(AgentEvent::Compacted { summary: generated });
                guard.last_compacted_len = session.context().len();
            }
            Err(_) if cancel.is_cancelled() => {
                debug!("compaction cancelled by run token");
            }
            Err(error) => {
                error!(reason = %error, "compaction failed");
                let _ = events.send(AgentEvent::CompactionFailed {
                    reason: error.to_string(),
                });
            }
        }
    }

    // 硬阈值：对投影重估（已含指令层），不再叠加 instruction_tokens。
    let mut context_failure = None;
    if hard_reserve_tokens == 0 {
        // 硬闸禁用。
    } else if hard_reserve_tokens >= model.context_window as u64 {
        warn!(
            hard_reserve_tokens,
            context_window = model.context_window,
            "hard reserve disabled: exceeds context window"
        );
    } else {
        let projected = transform(&session.context());
        let projected_tokens = context::estimate_tokens(&projected);
        if context::needs_compaction(projected_tokens, model.context_window, hard_reserve_tokens) {
            let (turns, limit) = match stop_notice.as_ref() {
                Some(StopNotice::TurnLimit {
                    turns_executed,
                    max_turns,
                }) => (*turns_executed, *max_turns),
                _ => (turns_executed, max_turns),
            };
            let notice = StopNotice::ContextLimit {
                turns_executed: turns,
                max_turns: limit,
            };
            context_failure = Some(stop_notice_text(&notice));
            *stop_notice = Some(notice);
        }
    }

    // 停止原因写入会话，恢复后可见。
    if let Some(notice) = stop_notice.as_ref() {
        session.append(AgentMessage::system(format!(
            "{}{}",
            STOP_NOTICE_PREFIX,
            stop_notice_text(notice)
        )));
    }

    manager.save(session)?;
    let path = manager
        .current_path()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let _ = events.send(AgentEvent::SessionSaved { path });
    if let Some(reason) = context_failure {
        error!(reason = %reason, "context limit reached");
        let _ = events.send(AgentEvent::ContextLimitFailed { reason });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::DEFAULT_RESERVE_TOKENS;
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

    struct FailingProvider;

    impl Provider for FailingProvider {
        fn id(&self) -> &str {
            "failing"
        }

        fn stream<'a>(
            &'a self,
            _model: &'a Model,
            _messages: &'a [LlmMessage],
            _tools: &'a [ToolSpec],
            _options: &'a RequestOptions,
            _cancel: CancellationToken,
        ) -> EventStream<'a> {
            Box::pin(futures::stream::once(async {
                Err(tc_ai::Error::Api {
                    status: 500,
                    body: "boom".into(),
                })
            }))
        }
    }

    fn text_transform(text: &str, repeats: usize) -> ContextTransform {
        let text = text.to_owned();
        Arc::new(move |_messages| {
            (0..repeats)
                .map(|_| AgentMessage::user(text.clone()))
                .collect()
        })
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
        let summary_lock = Arc::new(RwLock::new(None));
        let transform = context::transform_with_summary(summary_lock.clone());
        let mut guard = CompactionGuard::new(0);
        let mut stop_notice = None;

        finish_session(FinishSessionParams {
            manager: &mut manager,
            session: &mut session,
            messages: vec![AgentMessage::user("hello")],
            before_len: 0,
            summary: summary_lock,
            instruction_tokens: 0,
            provider: &provider,
            model: &model,
            events: &events_tx,
            transform: &transform,
            reserve_tokens: DEFAULT_RESERVE_TOKENS,
            hard_reserve_tokens: 0,
            guard: &mut guard,
            stop_notice: &mut stop_notice,
            cancel: CancellationToken::new(),
            turns_executed: 0,
            max_turns: 200,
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
        let summary_lock = Arc::new(RwLock::new(None));
        let transform = context::transform_with_summary(summary_lock.clone());
        let mut guard = CompactionGuard::new(0);
        let mut stop_notice = None;

        finish_session(FinishSessionParams {
            manager: &mut manager,
            session: &mut session,
            messages: vec![AgentMessage::user("hello")],
            before_len: 0,
            summary: summary_lock,
            instruction_tokens: 0,
            provider: &provider,
            model: &model,
            events: &events_tx,
            transform: &transform,
            reserve_tokens: DEFAULT_RESERVE_TOKENS,
            hard_reserve_tokens: 0,
            guard: &mut guard,
            stop_notice: &mut stop_notice,
            cancel: CancellationToken::new(),
            turns_executed: 0,
            max_turns: 200,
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

    async fn spawn_tool_use_server() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut request = vec![0u8; 8192];
                let _ = socket.read(&mut request).await;
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"echo\",\"arguments\":\"{}\"}}]}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                    "data: [DONE]\n\n",
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        format!("http://{addr}/v1")
    }

    fn run_once_env(root: &std::path::Path) -> Env {
        Env {
            cwd: Some(root.to_path_buf()),
            config_dir: Some(root.join(".dev/config")),
            cache_dir: Some(root.join(".dev/cache")),
            data_dir: Some(root.join(".dev/data")),
            vars: std::collections::HashMap::new(),
        }
    }

    fn run_once_config(max_turns: usize) -> Config {
        Config {
            agent: tc_config::AgentConfig {
                max_turns,
                reserve_tokens: DEFAULT_RESERVE_TOKENS,
                hard_reserve_tokens: 0,
            },
            defaults: tc_config::DefaultConfig::default(),
            logging: tc_config::LoggingConfig::default(),
            session: tc_config::SessionConfig::default(),
            display: tc_config::DisplayConfig::default(),
            tools: tc_config::ToolsConfig::default(),
            overrides: Vec::new(),
            providers: std::collections::BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn run_once_turn_limit_returns_typed_error_and_records_notice() {
        let base_url = spawn_tool_use_server().await;
        let root =
            std::env::temp_dir().join(format!("toycode-run-once-limit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let env = run_once_env(&root);
        let config = run_once_config(2);
        let provider = tc_ai::LlmProvider::from(tc_ai::OpenAiProvider::new(base_url, "test-key"));
        let model = Model::with_options("m", "openai-completions", 128_000, false, None);
        let mut choices = Vec::new();
        let extensions = Arc::new(tc_core::ExtensionRegistry::with_tools(
            tc_core::ToolRegistry::new(),
        ));
        let options = RunOptions {
            prompt: Some("go".to_owned()),
            mode: RunMode::Text,
            provider: None,
            model: None,
            plan: false,
            continue_session: false,
            max_turns: None,
        };

        let error = run_once(RunOnceParams {
            env: &env,
            config: &config,
            provider: &provider,
            model: &model,
            extensions,
            options,
            choices: &mut choices,
            overrides: &[],
        })
        .await
        .unwrap_err();

        assert!(matches!(
            error.downcast_ref::<RunStoppedError>(),
            Some(RunStoppedError::TurnLimit(_))
        ));
        assert_eq!(error.to_string(), "Agent stopped after 2 turns (limit 2).");

        let mut manager = SessionManager::new(Profile::current(), &env);
        let session = manager
            .continue_recent()
            .unwrap()
            .expect("session saved after turn limit");
        assert!(matches!(
            session.context().last(),
            Some(AgentMessage::System { text }) if text.starts_with(STOP_NOTICE_PREFIX)
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    async fn spawn_failing_after_first_server() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut first = true;
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut request = vec![0u8; 8192];
                let _ = socket.read(&mut request).await;
                let response = if first {
                    first = false;
                    let body = concat!(
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"echo\",\"arguments\":\"{}\"}}]}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                        "data: [DONE]\n\n",
                    );
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
                    )
                } else {
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"error\":\"boom\"}".to_owned()
                };
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        format!("http://{addr}/v1")
    }

    #[tokio::test]
    async fn run_once_provider_error_saves_partial_messages() {
        let base_url = spawn_failing_after_first_server().await;
        let root =
            std::env::temp_dir().join(format!("toycode-run-once-error-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let env = run_once_env(&root);
        let config = run_once_config(5);
        let provider = tc_ai::LlmProvider::from(tc_ai::OpenAiProvider::new(base_url, "test-key"));
        let model = Model::with_options("m", "openai-completions", 128_000, false, None);
        let mut choices = Vec::new();
        let extensions = Arc::new(tc_core::ExtensionRegistry::with_tools(
            tc_core::ToolRegistry::new(),
        ));
        let options = RunOptions {
            prompt: Some("go".to_owned()),
            mode: RunMode::Text,
            provider: None,
            model: None,
            plan: false,
            continue_session: false,
            max_turns: None,
        };

        let error = run_once(RunOnceParams {
            env: &env,
            config: &config,
            provider: &provider,
            model: &model,
            extensions,
            options,
            choices: &mut choices,
            overrides: &[],
        })
        .await
        .unwrap_err();
        assert!(error.downcast_ref::<tc_core::AgentError>().is_some());

        let mut manager = SessionManager::new(Profile::current(), &env);
        let session = manager
            .continue_recent()
            .unwrap()
            .expect("session saved after provider error");
        let context = session.context();
        assert!(
            context
                .iter()
                .any(|message| matches!(message, AgentMessage::Assistant { .. })),
            "assistant message from the failed turn must be persisted"
        );
        assert!(!context
            .iter()
            .any(|message| matches!(message, AgentMessage::System { text } if text.starts_with(STOP_NOTICE_PREFIX))));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn run_stopped_error_is_downcastable_for_exit_code() {
        let error: Box<dyn std::error::Error> = Box::new(RunStoppedError::Error(
            "Agent stopped after truncation retries were exhausted.".to_owned(),
        ));
        assert!(error.downcast_ref::<RunStoppedError>().is_some());
        assert!(matches!(
            error.downcast_ref::<RunStoppedError>(),
            Some(RunStoppedError::Error(_))
        ));
        assert_eq!(
            error.to_string(),
            "Agent stopped after truncation retries were exhausted."
        );
    }

    #[test]
    fn run_stopped_error_text_matches_stop_notice() {
        let notice = StopNotice::TurnLimit {
            turns_executed: 200,
            max_turns: 200,
        };
        let text = stop_notice_text(&notice);
        assert_eq!(text, "Agent stopped after 200 turns (limit 200).");
        assert_eq!(RunStoppedError::TurnLimit(text.clone()).to_string(), text);

        let context = StopNotice::ContextLimit {
            turns_executed: 3,
            max_turns: 200,
        };
        assert_eq!(
            RunStoppedError::ContextLimit(stop_notice_text(&context)).to_string(),
            "Context limit reached after 3 turns (limit 200)."
        );
    }

    fn drain_events(rx: &mut mpsc::UnboundedReceiver<AgentEvent>) -> Vec<AgentEvent> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    #[tokio::test]
    async fn hard_limit_fails_after_saving_and_keeps_notice() {
        let root = std::env::temp_dir().join(format!("toycode-hard-limit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut manager = SessionManager::with_root(root.clone());
        let mut session = manager.create().unwrap();
        session.append(AgentMessage::user("a".repeat(1000)));
        let model = Model::with_options("wide", "fake", 10_000, false, None);
        let provider = FakeProvider { events: vec![] };
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let transform = text_transform(&"a".repeat(1000), 100);
        let mut guard = CompactionGuard::new(0);
        let mut stop_notice = Some(StopNotice::TurnLimit {
            turns_executed: 3,
            max_turns: 3,
        });

        finish_session(FinishSessionParams {
            manager: &mut manager,
            session: &mut session,
            messages: vec![],
            before_len: 0,
            summary: Arc::new(RwLock::new(None)),
            instruction_tokens: 0,
            provider: &provider,
            model: &model,
            events: &events_tx,
            transform: &transform,
            reserve_tokens: 1000,
            hard_reserve_tokens: 100,
            guard: &mut guard,
            stop_notice: &mut stop_notice,
            cancel: CancellationToken::new(),
            turns_executed: 3,
            max_turns: 3,
        })
        .await
        .unwrap();

        let events = drain_events(&mut events_rx);
        let saved = events
            .iter()
            .position(|event| matches!(event, AgentEvent::SessionSaved { .. }))
            .expect("session saved");
        let failed = events
            .iter()
            .position(|event| matches!(event, AgentEvent::ContextLimitFailed { .. }))
            .expect("context limit failed");
        assert!(
            saved < failed,
            "SessionSaved must precede ContextLimitFailed"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::Compacted { .. }))
        );
        assert!(matches!(
            stop_notice,
            Some(StopNotice::ContextLimit {
                turns_executed: 3,
                max_turns: 3,
            })
        ));
        assert!(matches!(
            session.context().last(),
            Some(AgentMessage::System { text }) if text.starts_with(STOP_NOTICE_PREFIX)
        ));
        assert!(
            session.context().iter().any(
                |message| matches!(message, AgentMessage::User { text } if text.len() == 1000)
            )
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn small_projection_does_not_fail_hard_limit() {
        let root = std::env::temp_dir().join(format!("toycode-hard-ok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut manager = SessionManager::with_root(root.clone());
        let mut session = manager.create().unwrap();
        session.append(AgentMessage::user("a".repeat(1000)));
        let model = Model::with_options("wide", "fake", 10_000, false, None);
        let provider = FakeProvider { events: vec![] };
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let transform: ContextTransform = Arc::new(|messages| messages.to_vec());
        let mut guard = CompactionGuard::new(0);
        let mut stop_notice = None;

        finish_session(FinishSessionParams {
            manager: &mut manager,
            session: &mut session,
            messages: vec![],
            before_len: 0,
            summary: Arc::new(RwLock::new(None)),
            instruction_tokens: 0,
            provider: &provider,
            model: &model,
            events: &events_tx,
            transform: &transform,
            reserve_tokens: 1000,
            hard_reserve_tokens: 100,
            guard: &mut guard,
            stop_notice: &mut stop_notice,
            cancel: CancellationToken::new(),
            turns_executed: 0,
            max_turns: 200,
        })
        .await
        .unwrap();

        let events = drain_events(&mut events_rx);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::ContextLimitFailed { .. }))
        );
        assert!(stop_notice.is_none());
        assert!(!session
            .context()
            .iter()
            .any(|message| matches!(message, AgentMessage::System { text } if text.starts_with(STOP_NOTICE_PREFIX))));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn provider_compaction_failure_emits_event_and_still_saves() {
        let root =
            std::env::temp_dir().join(format!("toycode-compact-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut manager = SessionManager::with_root(root.clone());
        let mut session = manager.create().unwrap();
        session.append(AgentMessage::user("hello"));
        let model = Model::with_options("tiny", "fake", DEFAULT_RESERVE_TOKENS as u32, false, None);
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let transform = text_transform("hello", 1);
        let mut guard = CompactionGuard::new(0);
        let mut stop_notice = None;

        finish_session(FinishSessionParams {
            manager: &mut manager,
            session: &mut session,
            messages: vec![],
            before_len: 0,
            summary: Arc::new(RwLock::new(None)),
            instruction_tokens: 0,
            provider: &FailingProvider,
            model: &model,
            events: &events_tx,
            transform: &transform,
            reserve_tokens: DEFAULT_RESERVE_TOKENS,
            hard_reserve_tokens: 0,
            guard: &mut guard,
            stop_notice: &mut stop_notice,
            cancel: CancellationToken::new(),
            turns_executed: 0,
            max_turns: 200,
        })
        .await
        .unwrap();

        let events = drain_events(&mut events_rx);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::CompactionFailed { .. }))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::Compacted { .. }))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::SessionSaved { .. }))
        );
        assert!(stop_notice.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn guard_skips_repeated_compaction_on_same_messages() {
        let root = std::env::temp_dir().join(format!("toycode-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut manager = SessionManager::with_root(root.clone());
        let mut session = manager.create().unwrap();
        session.append(AgentMessage::user("hello"));
        let model = Model::with_options("tiny", "fake", DEFAULT_RESERVE_TOKENS as u32, false, None);
        let provider = FakeProvider {
            events: vec![
                StreamEvent::ContentBlockDelta {
                    index: 0,
                    delta: ContentDelta::Text {
                        text: "summary".to_owned(),
                    },
                },
                StreamEvent::MessageStop,
            ],
        };
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let summary_lock = Arc::new(RwLock::new(None));
        let transform = context::transform_with_summary(summary_lock.clone());
        let mut guard = CompactionGuard::new(0);
        let mut stop_notice = None;

        finish_session(FinishSessionParams {
            manager: &mut manager,
            session: &mut session,
            messages: vec![],
            before_len: 0,
            summary: summary_lock.clone(),
            instruction_tokens: 0,
            provider: &provider,
            model: &model,
            events: &events_tx,
            transform: &transform,
            reserve_tokens: DEFAULT_RESERVE_TOKENS,
            hard_reserve_tokens: 0,
            guard: &mut guard,
            stop_notice: &mut stop_notice,
            cancel: CancellationToken::new(),
            turns_executed: 0,
            max_turns: 200,
        })
        .await
        .unwrap();
        assert!(
            drain_events(&mut events_rx)
                .iter()
                .any(|event| matches!(event, AgentEvent::Compacted { .. }))
        );

        finish_session(FinishSessionParams {
            manager: &mut manager,
            session: &mut session,
            messages: vec![],
            before_len: 0,
            summary: summary_lock.clone(),
            instruction_tokens: 0,
            provider: &provider,
            model: &model,
            events: &events_tx,
            transform: &transform,
            reserve_tokens: DEFAULT_RESERVE_TOKENS,
            hard_reserve_tokens: 0,
            guard: &mut guard,
            stop_notice: &mut stop_notice,
            cancel: CancellationToken::new(),
            turns_executed: 0,
            max_turns: 200,
        })
        .await
        .unwrap();
        let events = drain_events(&mut events_rx);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::Compacted { .. }))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::SessionSaved { .. }))
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
