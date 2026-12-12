//! CLI 入口：无参数进入 TUI，--mode text/json 为非交互输出。
//! 用 --provider 选择配置中的模型，-c/--continue 续接最近会话。
//! 执行 cargo run -- "问题"。

use std::error::Error;

use tc_agent::{RunOptions, run};
use tc_config::{self, Env};
use toycode::cli::parse_args;
use tracing::{error, info};

#[tokio::main]
async fn main() {
    if let Err(failure) = execute().await {
        eprintln!("Error: {failure}");
        std::process::exit(1);
    }
}

async fn execute() -> Result<(), Box<dyn Error>> {
    let Some(cli) = parse_args()? else {
        return Ok(());
    };
    let env = Env::from_process();
    let config = tc_config::load(tc_config::Profile::current(), &env)?;
    let _guard = toycode::logging::init(&env, &config.logging)?;
    info!(
        level = %config.logging.level,
        keep_days = config.logging.keep_days,
        "logging initialized"
    );

    let result = run(&env, &config, RunOptions::from(cli)).await;
    if let Err(ref failure) = result {
        error!(error = %failure, "run failed");
    }
    result
}
