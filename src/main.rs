//! 流式打印 assistant 文本与 usage。
//! 用 --provider 选择配置中的模型，执行 cargo run -- "问题"。

use std::error::Error;
use std::io::{Read, Write};

use futures::StreamExt;
use tc_ai::{
    ContentBlock, ContentDelta, LlmMessage, Model, OpenAiProvider, Provider, RequestOptions,
    StreamEvent, Usage,
};
use tokio_util::sync::CancellationToken;
use toycode::config::{self, Config, Env};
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

async fn run(env: &Env, config: &Config) -> Result<(), Box<dyn Error>> {
    let (provider_id, mut prompt) = parse_args()?;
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

    if prompt.trim().is_empty() {
        std::io::stdin().read_to_string(&mut prompt)?;
    }
    if prompt.trim().is_empty() {
        return Err("provide a prompt via arguments or stdin".into());
    }
    eprintln!("[provider] {} ({})", selected.name, selected.id);

    let provider =
        OpenAiProvider::with_timeout(selected.base_url, selected.api_key, selected.timeout);
    let model = Model::new(selected.model, selected.kind);
    let messages = vec![LlmMessage::user(prompt)];
    let options = RequestOptions::default();
    let cancel = CancellationToken::new();

    let mut stream = provider.stream(&model, &messages, &[], &options, cancel);
    let mut usage = Usage::default();

    while let Some(event) = stream.next().await {
        let event = event?;
        match event {
            StreamEvent::ContentBlockDelta {
                delta: ContentDelta::Text { text },
                ..
            } => {
                print!("{text}");
                std::io::stdout().flush()?;
            }
            StreamEvent::ContentBlockDelta {
                delta: ContentDelta::Thinking { thinking },
                ..
            } => {
                eprintln!("[thinking] {thinking}");
            }
            StreamEvent::ContentBlockStart {
                block: ContentBlock::ToolCall { id, name, .. },
                ..
            } => {
                eprintln!("\n[tool {id}] {name}");
            }
            StreamEvent::ContentBlockDelta {
                delta: ContentDelta::ToolCallArguments { arguments, .. },
                ..
            } => {
                eprint!("{arguments}");
            }
            StreamEvent::Usage(value) => usage = value,
            StreamEvent::MessageDelta { stop_reason, .. } => {
                info!(?stop_reason, "completion finished");
                eprintln!("\n[stop: {stop_reason:?}]");
            }
            _ => {}
        }
    }

    info!(
        input_tokens = usage.input_tokens,
        output_tokens = usage.output_tokens,
        "usage recorded"
    );
    eprintln!(
        "\n[usage] input={} output={} cache_read={} cache_write={} total={}",
        usage.input_tokens,
        usage.output_tokens,
        usage.cache_read_tokens,
        usage.cache_write_tokens,
        usage.total()
    );
    Ok(())
}
