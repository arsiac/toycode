//! 流式打印 assistant 文本与 usage，并持久化会话。
//! 用 --provider 选择配置中的模型，执行 cargo run -- "问题"。

use std::error::Error;
use std::io::Write;
use std::sync::{Arc, RwLock};

use tc_ai::{ContentBlock, Model, OpenAiProvider, Usage};
use tc_core::{AgentEvent, AgentMessage, AgentOptions, ExtensionRegistry, run_agent_with_extensions};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use toycode::compact;
use toycode::config::{self, Config, Env, Profile};
use toycode::context::{self, DEFAULT_RESERVE_TOKENS};
use toycode::extensions::{PathGuardExtension, PlanModeExtension};
use toycode::instructions;
use toycode::session::{Session, SessionManager};
use toycode::tools::default_registry;
use tracing::{debug, error, info, warn};

#[tokio::main]
async fn main() {
    if let Err(failure) = execute().await {
        eprintln!("Error: {failure}");
        std::process::exit(1);
    }
}

async fn execute() -> Result<(), Box<dyn Error>> {
    let env = Env::from_process();
    let config = config::load(config::Profile::current(), &env)?;
    let _guard = toycode::logging::init(&env, &config.logging)?;
    info!(
        level = %config.logging.level,
        keep_days = config.logging.keep_days,
        "logging initialized"
    );

    let result = run(&env, &config).await;
    if let Err(ref failure) = result {
        error!(error = %failure, "run failed");
    }
    result
}

fn parse_args() -> Result<(Option<String>, bool, String), Box<dyn Error>> {
    let mut provider = None;
    let mut plan = false;
    let mut prompt = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-p" | "--provider" => provider = Some(args.next().ok_or("--provider requires an id")?),
            "--plan" => plan = true,
            _ if arg.starts_with("--provider=") => {
                provider = Some(arg.trim_start_matches("--provider=").to_owned());
            }
            _ => prompt.push(arg),
        }
    }
    Ok((provider, plan, prompt.join(" ")))
}

async fn print_events(events: &mut mpsc::UnboundedReceiver<AgentEvent>) -> std::io::Result<()> {
    let mut usage = Usage::default();
    while let Some(event) = events.recv().await {
        match event {
            AgentEvent::AgentStart => eprintln!("[agent] start"),
            AgentEvent::TurnStart { index } => eprintln!("\n[turn {index}]"),
            AgentEvent::MessageUpdate { text, thinking } => {
                if thinking {
                    eprint!("[thinking] {text}");
                } else {
                    print!("{text}");
                    std::io::stdout().flush()?;
                }
            }
            AgentEvent::MessageEnd {
                usage: message_usage,
                ..
            } => usage = message_usage,
            AgentEvent::ToolExecutionStart {
                id,
                name,
                arguments,
            } => eprintln!("\n[tool {id}] {name} {arguments}"),
            AgentEvent::ToolExecutionEnd { id, result, .. } => {
                if result.is_error {
                    eprintln!("[tool {id}] error: {}", result.content);
                } else {
                    eprintln!("[tool {id}] ok: {}", result.content);
                }
            }
            AgentEvent::TurnEnd { stop_reason } => eprintln!("[turn end: {stop_reason:?}]"),
            AgentEvent::AgentEnd { reason } => eprintln!("[agent] end: {reason:?}"),
            AgentEvent::AgentSettled => {
                eprintln!(
                    "\n[usage] input={} output={} cache_read={} cache_write={} total={}",
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.cache_read_tokens,
                    usage.cache_write_tokens,
                    usage.total()
                );
            }
            _ => {}
        }
    }
    Ok(())
}

fn message_preview(message: &AgentMessage) -> String {
    match message {
        AgentMessage::System { text } | AgentMessage::User { text } => text.clone(),
        AgentMessage::Assistant { content, .. } => content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" "),
        AgentMessage::ToolResult { name, content, .. } => format!("{name}: {content}"),
    }
}

fn find_previous_summary(session: &Session) -> Option<String> {
    session
        .context()
        .into_iter()
        .rev()
        .find_map(|message| compact::summary_text(&message).map(str::to_owned))
}

async fn handle_command(
    command: &str,
    env: &Env,
    provider: &OpenAiProvider,
    model: &Model,
) -> Result<(), Box<dyn Error>> {
    let mut manager = SessionManager::new(Profile::current(), env);
    match command {
        "tree" => {
            let Some(session) = manager.continue_recent()? else {
                eprintln!("[tree] no session found");
                return Ok(());
            };
            eprintln!("[tree] leaf: {:?}", session.leaf());
            for entry in session.entries() {
                let preview: String = message_preview(&entry.message).chars().take(60).collect();
                eprintln!("  {} <- {:?} {}", entry.id, entry.parent_id, preview);
            }
        }
        "new" => {
            manager.create()?;
            eprintln!("[new] session created: {:?}", manager.current_path());
        }
        "compact" => {
            let Some(mut session) = manager.continue_recent()? else {
                eprintln!("[compact] no session found");
                return Ok(());
            };
            let previous = find_previous_summary(&session);
            let summary =
                compact::compact(provider, model, &session.context(), previous.as_deref()).await?;
            session.append(AgentMessage::system(format!(
                "{}{summary}",
                compact::SUMMARY_PREFIX
            )));
            manager.save(&session)?;
            eprintln!("[compact] summary saved");
        }
        _ => return Err(format!("unknown command: /{command}").into()),
    }
    Ok(())
}

async fn run(env: &Env, config: &Config) -> Result<(), Box<dyn Error>> {
    let (provider_id, plan, args_prompt) = parse_args()?;
    let selected = config.resolve(provider_id.as_deref(), env)?;
    info!(
        provider = %selected.id,
        name = %selected.name,
        model = %selected.model,
        "provider selected"
    );
    if selected.kind != "openai" {
        warn!(kind = %selected.kind, "unsupported provider kind");
        return Err(format!("unsupported provider kind: {}", selected.kind).into());
    }

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let prompt = if args_prompt.trim().is_empty() {
        lines.next_line().await?.unwrap_or_default()
    } else {
        args_prompt
    };
    if prompt.trim().is_empty() {
        return Err("provide a prompt via arguments or stdin".into());
    }
    eprintln!("[provider] {} ({})", selected.name, selected.id);

    let provider =
        OpenAiProvider::with_timeout(selected.base_url, selected.api_key, selected.timeout);
    let model = Model::new(selected.model, selected.kind);

    if let Some(command) = prompt.strip_prefix('/') {
        return handle_command(command.trim(), env, &provider, &model).await;
    }

    let mut manager = SessionManager::new(Profile::current(), env);
    let removed = manager.prune(config.session.keep_days)?;
    debug!(removed, keep_days = config.session.keep_days, "session prune finished");
    if removed > 0 {
        eprintln!("[session] pruned {removed} expired session(s)");
    }
    let mut session = match manager.continue_recent()? {
        Some(session) => {
            debug!(path = ?manager.current_path(), "session resumed");
            session
        }
        None => {
            let created = manager.create()?;
            debug!(path = ?manager.current_path(), "session created");
            created
        }
    };
    let mut messages = session.context();
    let before_len = messages.len();
    debug!(entries = before_len, "session history loaded");
    messages.push(AgentMessage::user(prompt.clone()));
    session.append(AgentMessage::user(prompt));

    let (steering_tx, steering_rx) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            if steering_tx.send(line).is_err() {
                break;
            }
        }
    });
    let (_follow_tx, follow_rx) = mpsc::unbounded_channel::<String>();

    let previous = find_previous_summary(&session);
    let summary =
        Arc::new(RwLock::new(previous.map(|text| {
            AgentMessage::system(format!("{}{text}", compact::SUMMARY_PREFIX))
        })));
    let profile = Profile::current();
    let layers = instructions::build_layers(profile, env);
    let instruction_tokens = context::estimate_tokens(&layers);
    let transform = context::transform_with_layers(summary.clone(), layers);

    let mut extensions = ExtensionRegistry::with_tools(default_registry());
    extensions.load(&PathGuardExtension);
    extensions.load(&PlanModeExtension::new());
    if plan {
        extensions.run_command("plan", "");
    }
    for name in extensions.names() {
        info!(extension = %name, "extension loaded");
    }
    let extensions = Arc::new(extensions);
    let cancel = CancellationToken::new();
    let signal_cancel = cancel.clone();
    let signal_task = tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        signal_cancel.cancel();
    });

    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let printer = tokio::spawn(async move { print_events(&mut events_rx).await });

    debug!(
        model = %model.id,
        provider = %model.provider,
        context_window = model.context_window,
        max_output_tokens = model.max_output_tokens,
        history = before_len,
        instruction_tokens,
        active_tools = ?extensions.active_tool_names(),
        "agent run starting"
    );
    let result = run_agent_with_extensions(
        &provider,
        &model,
        &mut messages,
        extensions,
        steering_rx,
        follow_rx,
        cancel,
        events_tx,
        AgentOptions::default(),
        Some(transform),
    )
    .await;

    signal_task.abort();
    let print_result = printer.await?;
    result?;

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
        let previous_text = find_previous_summary(&session);
        let generated = compact::compact(
            &provider,
            &model,
            &session.context(),
            previous_text.as_deref(),
        )
        .await?;
        let stored = format!("{}{generated}", compact::SUMMARY_PREFIX);
        session.append(AgentMessage::system(stored.clone()));
        *summary.write().expect("summary lock poisoned") = Some(AgentMessage::system(stored));
        eprintln!("[compact] auto summary generated");
    }

    manager.save(&session)?;
    Ok(print_result?)
}
