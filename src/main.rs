//! 流式打印 assistant 文本与 usage。
//! 用 --provider 选择配置中的模型，执行 cargo run -- "问题"。

use std::error::Error;
use std::io::Write;
use std::sync::Arc;

use tc_ai::{Model, OpenAiProvider, Usage};
use tc_core::{AgentEvent, AgentMessage, AgentOptions, run_agent};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use toycode::config::{self, Config, Env};
use toycode::tools::default_registry;
use tracing::{error, info, warn};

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

fn parse_args() -> Result<(Option<String>, String), Box<dyn Error>> {
    let mut provider = None;
    let mut prompt = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-p" | "--provider" => provider = Some(args.next().ok_or("--provider requires an id")?),
            _ if arg.starts_with("--provider=") => {
                provider = Some(arg.trim_start_matches("--provider=").to_owned());
            }
            _ => prompt.push(arg),
        }
    }
    Ok((provider, prompt.join(" ")))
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

async fn run(env: &Env, config: &Config) -> Result<(), Box<dyn Error>> {
    let (provider_id, args_prompt) = parse_args()?;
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

    // stdin 后续行作为 steering 消息，在下一次模型调用前插入。
    let (steering_tx, steering_rx) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            if steering_tx.send(line).is_err() {
                break;
            }
        }
    });
    // follow-up 队列由后续 UI 或扩展注入，本里程碑没有 CLI 生产者。
    let (_follow_tx, follow_rx) = mpsc::unbounded_channel::<String>();

    let provider =
        OpenAiProvider::with_timeout(selected.base_url, selected.api_key, selected.timeout);
    let model = Model::new(selected.model, selected.kind);
    let tools = Arc::new(default_registry());
    let mut messages = vec![AgentMessage::user(prompt)];

    let cancel = CancellationToken::new();
    let signal_cancel = cancel.clone();
    let signal_task = tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        signal_cancel.cancel();
    });

    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let printer = tokio::spawn(async move { print_events(&mut events_rx).await });

    let result = run_agent(
        &provider,
        &model,
        &mut messages,
        tools,
        steering_rx,
        follow_rx,
        cancel,
        events_tx,
        AgentOptions::default(),
    )
    .await;

    signal_task.abort();
    let print_result = printer.await?;
    result?;
    Ok(print_result?)
}
