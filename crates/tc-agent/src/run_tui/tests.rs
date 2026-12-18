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
        Command::Model { arg: String::new() }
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
    assert_eq!(parse_command("tune"), Command::Tune { arg: String::new() });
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
    let (senders, hint_rx, _) = test_senders_full();
    (senders, hint_rx)
}

fn test_senders_full() -> (
    TestSenders,
    mpsc::UnboundedReceiver<String>,
    mpsc::UnboundedReceiver<ModelUi>,
) {
    let (events, _) = mpsc::unbounded_channel();
    let (status, _) = mpsc::unbounded_channel();
    let (notices, _) = mpsc::unbounded_channel();
    let (footer_info, _) = mpsc::unbounded_channel();
    let (model_info, _) = mpsc::unbounded_channel();
    let (model_ui, model_ui_rx) = mpsc::unbounded_channel();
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
        model_ui_rx,
    )
}

#[tokio::test]
async fn idle_unknown_command_emits_hint() {
    let (senders, mut hint_rx) = test_senders();
    let senders = senders.view();
    let env = Env::default();
    let config = Config {
        agent: tc_config::AgentConfig::default(),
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
    let mut provider = LlmProvider::from(tc_ai::OpenAiProvider::new("http://localhost", "k"));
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
    let provider = LlmProvider::from(tc_ai::OpenAiProvider::new("http://localhost", "k"));
    let model = Model::new("m", "fake");
    let extensions = Arc::new(ExtensionRegistry::new());
    let cancel = CancellationToken::new();
    let mut choices = Vec::new();
    let mut pending_switch = VecDeque::new();
    let mut quitting = false;
    let mut run_ctx = RunCtx {
        provider: &provider,
        model: &model,
        choices: &mut choices,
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
    let provider = LlmProvider::from(tc_ai::OpenAiProvider::new("http://localhost", "k"));
    let model = Model::new("m", "fake");
    let extensions = Arc::new(ExtensionRegistry::new());
    let cancel = CancellationToken::new();
    let mut choices = Vec::new();
    let mut pending_switch = VecDeque::new();
    let mut quitting = false;
    let mut run_ctx = RunCtx {
        provider: &provider,
        model: &model,
        choices: &mut choices,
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
    assert_eq!(pending_switch.pop_front().unwrap(), "gpt-x");
}

#[tokio::test]
async fn running_model_command_opens_selector() {
    let (senders, _hint_rx, mut model_ui_rx) = test_senders_full();
    let senders = senders.view();
    let (compact_tx, compact_rx) = mpsc::unbounded_channel();
    let mut compact = CompactState {
        running: false,
        rx: compact_rx,
    };
    let mut manager = SessionManager::in_memory();
    let mut session = manager.create().unwrap();
    let provider = LlmProvider::from(tc_ai::OpenAiProvider::new("http://localhost", "k"));
    let model = Model::new("m", "fake");
    let extensions = Arc::new(ExtensionRegistry::new());
    let cancel = CancellationToken::new();
    let mut choices = vec![
        crate::model::testing::test_choice("fake", "m", Some("k")),
        crate::model::testing::test_choice("fake", "other", Some("k")),
    ];
    let mut pending_switch = VecDeque::new();
    let mut quitting = false;
    let mut run_ctx = RunCtx {
        provider: &provider,
        model: &model,
        choices: &mut choices,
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
    let flow = dispatch_running(parse_command("model"), &mut run_ctx).await;
    assert_eq!(flow, Flow::Continue);
    assert!(pending_switch.is_empty());
    match model_ui_rx.try_recv().unwrap() {
        ModelUi::Open {
            choices,
            search,
            status,
        } => {
            assert_eq!(choices.len(), 2);
            assert_eq!(search, "");
            assert!(status.contains("after this turn"));
            assert!(choices.iter().any(|choice| choice.current));
        }
        ModelUi::Update { .. } => panic!("selector should open"),
    }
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
    let provider = LlmProvider::from(tc_ai::OpenAiProvider::new("http://localhost", "k"));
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
    let handled = handle_session_command("lineage", &mut session_ctx, CancellationToken::new())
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

#[test]
fn apply_compact_summary_refreshes_summary_lock_and_guard() {
    use std::sync::RwLock;

    let mut manager = SessionManager::in_memory();
    let mut session = manager.create().unwrap();
    session.append(AgentMessage::user("hello"));
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (hint_tx, _hint_rx) = mpsc::unbounded_channel();
    let summary_lock = Arc::new(RwLock::new(Some(AgentMessage::system(format!(
        "{}old summary",
        crate::compact::SUMMARY_PREFIX
    )))));
    let mut guard = CompactionGuard::new(0);

    apply_compact_summary(
        Ok("new summary".to_owned()),
        &mut session,
        &mut manager,
        &events_tx,
        &hint_tx,
        &mut guard,
        &summary_lock,
    );

    let stored = AgentMessage::system(format!("{}new summary", crate::compact::SUMMARY_PREFIX));
    assert_eq!(summary_lock.read().unwrap().as_ref().unwrap(), &stored);
    assert_eq!(session.context().last().unwrap(), &stored);
    assert_eq!(guard.last_compacted_len, session.context().len());
    assert!(matches!(
        events_rx.try_recv().unwrap(),
        AgentEvent::Compacted { summary } if summary == "new summary"
    ));
    assert!(matches!(
        events_rx.try_recv().unwrap(),
        AgentEvent::SessionSaved { .. }
    ));
}

#[test]
fn apply_compact_summary_failure_emits_event_without_mutating_state() {
    use std::sync::RwLock;

    let mut manager = SessionManager::in_memory();
    let mut session = manager.create().unwrap();
    session.append(AgentMessage::user("hello"));
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (hint_tx, mut hint_rx) = mpsc::unbounded_channel();
    let summary_lock = Arc::new(RwLock::new(None));
    let mut guard = CompactionGuard::new(7);

    apply_compact_summary(
        Err("boom".to_owned()),
        &mut session,
        &mut manager,
        &events_tx,
        &hint_tx,
        &mut guard,
        &summary_lock,
    );

    assert!(matches!(
        events_rx.try_recv().unwrap(),
        AgentEvent::CompactionFailed { reason } if reason == "boom"
    ));
    assert!(events_rx.try_recv().is_err(), "no SessionSaved on failure");
    assert!(hint_rx.try_recv().unwrap().contains("boom"));
    assert!(summary_lock.read().unwrap().is_none());
    assert_eq!(guard.last_compacted_len, 7);
    assert_eq!(session.context().len(), 1);
}
