//! 命令行参数定义与解析。

use std::error::Error;
use std::path::PathBuf;

use clap::error::ErrorKind;
use clap::{Parser, ValueEnum};
use tc_agent::{RunMode, RunOptions};

/// 输出模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Mode {
    /// 无参数时的交互式界面，不作为 --mode 取值。
    #[value(skip)]
    Tui,
    /// 非交互文本输出。
    #[value(help = "Non-interactive text output")]
    Text,
    /// 逐行 JSON 事件。
    #[value(help = "JSON events, one per line")]
    Json,
}

/// clap 解析出的原始参数。
#[derive(Debug, Parser)]
#[command(name = "toycode", about = "A Pi-style Rust coding agent", version)]
struct RawCli {
    /// 提示词，作为位置参数传入。
    #[arg(
        value_name = "PROMPT",
        allow_hyphen_values = true,
        help = "Prompt text passed as positional arguments"
    )]
    prompt: Vec<String>,
    /// 选择配置中的 provider。
    #[arg(long, value_name = "ID", help = "Provider id from the configuration")]
    provider: Option<String>,
    /// 选择模型，默认取配置的 default_model 或第一个。
    #[arg(
        long,
        value_name = "ID",
        help = "Model id; defaults to default_model or the first model"
    )]
    model: Option<String>,
    /// 输出模式，不指定时进入 TUI。
    #[arg(long, value_enum, help = "Output mode; TUI when omitted")]
    mode: Option<Mode>,
    /// 续接最近的会话，默认新建会话。
    #[arg(
        short = 'c',
        long = "continue",
        help = "Resume the most recent session instead of starting a new one"
    )]
    continue_session: bool,
    /// 进入计划模式，仅保留只读工具。
    #[arg(long, help = "Enable plan mode with read-only tools")]
    plan: bool,
    /// Agent 最大轮次数，0 表示不限制。
    #[arg(
        long,
        value_name = "N",
        help = "Max agent turns; 0 means unlimited (overrides configuration)"
    )]
    max_turns: Option<usize>,
    /// 启动时切换到的工作目录。
    #[arg(
        long,
        value_name = "DIR",
        help = "Working directory; defaults to the current directory"
    )]
    cwd: Option<PathBuf>,
}

/// 解析后的命令行参数。
#[derive(Debug)]
pub struct Cli {
    /// 来自位置参数的提示词。
    pub prompt: Option<String>,
    /// 输出模式。
    pub mode: Mode,
    /// 选择的 provider ID。
    pub provider: Option<String>,
    /// 选择的模型 ID。
    pub model: Option<String>,
    /// 是否启用计划模式。
    pub plan: bool,
    /// 是否续接最近会话。
    pub continue_session: bool,
    /// 最大轮次数；None 表示回退到配置值。
    pub max_turns: Option<usize>,
    /// 启动时切换的工作目录；None 表示使用进程当前目录。
    pub cwd: Option<PathBuf>,
}

impl From<RawCli> for Cli {
    fn from(raw: RawCli) -> Self {
        Self {
            prompt: if raw.prompt.is_empty() {
                None
            } else {
                Some(raw.prompt.join(" "))
            },
            mode: raw.mode.unwrap_or(Mode::Tui),
            provider: raw.provider,
            model: raw.model,
            plan: raw.plan,
            continue_session: raw.continue_session,
            max_turns: raw.max_turns,
            cwd: raw.cwd,
        }
    }
}

impl From<Cli> for RunOptions {
    fn from(cli: Cli) -> Self {
        Self {
            prompt: cli.prompt,
            mode: match cli.mode {
                Mode::Tui => RunMode::Tui,
                Mode::Text => RunMode::Text,
                Mode::Json => RunMode::Json,
            },
            provider: cli.provider,
            model: cli.model,
            plan: cli.plan,
            continue_session: cli.continue_session,
            max_turns: cli.max_turns,
        }
    }
}

/// 解析进程参数；--help/--version 由 clap 处理，返回 None 表示已输出并应正常退出。
pub fn parse_args() -> Result<Option<Cli>, Box<dyn Error>> {
    match RawCli::try_parse() {
        Ok(raw) => Ok(Some(raw.into())),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) =>
        {
            print!("{error}");
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// 用给定的程序参数解析（补上 argv[0]），返回 clap 原始结果。
#[cfg(test)]
fn try_parse_cli<I, S>(args: I) -> std::result::Result<RawCli, clap::Error>
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString> + Clone,
{
    let mut argv = vec![std::ffi::OsString::from("toycode")];
    argv.extend(args.into_iter().map(Into::into));
    RawCli::try_parse_from(argv)
}

/// 从给定参数解析，供测试使用。
#[cfg(test)]
fn parse_args_from<I, S>(args: I) -> Result<Cli, Box<dyn Error>>
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString> + Clone,
{
    Ok(try_parse_cli(args)?.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_mode_enters_tui() {
        let cli = parse_args_from(["hello"]).unwrap();
        assert_eq!(cli.mode, Mode::Tui);
        assert_eq!(cli.prompt.as_deref(), Some("hello"));
        assert!(!cli.continue_session);
    }

    #[test]
    fn continue_flag_is_parsed() {
        assert!(parse_args_from(["-c"]).unwrap().continue_session);
        assert!(parse_args_from(["--continue"]).unwrap().continue_session);
        assert!(!parse_args_from(["hi"]).unwrap().continue_session);
    }

    #[test]
    fn mode_text_and_json() {
        let cli = parse_args_from(["--mode", "text", "hi"]).unwrap();
        assert_eq!(cli.mode, Mode::Text);
        let cli = parse_args_from(["--mode=json", "hi"]).unwrap();
        assert_eq!(cli.mode, Mode::Json);
    }

    #[test]
    fn rpc_is_rejected() {
        let error = parse_args_from(["--mode", "rpc"]).unwrap_err();
        assert!(error.to_string().contains("rpc"));
    }

    #[test]
    fn short_p_is_not_provider() {
        let cli = parse_args_from(["-p", "demo"]).unwrap();
        assert_eq!(cli.provider, None);
        assert_eq!(cli.prompt.as_deref(), Some("-p demo"));
    }

    #[test]
    fn provider_uses_long_option() {
        let cli = parse_args_from(["--provider", "local", "hi"]).unwrap();
        assert_eq!(cli.provider.as_deref(), Some("local"));
    }

    #[test]
    fn help_flag_is_handled_by_clap() {
        for args in [vec!["--help"], vec!["-h"], vec!["-h", "hi"]] {
            let error = try_parse_cli(args).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::DisplayHelp);
            assert!(error.to_string().contains("--provider"));
            assert!(error.to_string().contains("--model"));
            assert!(error.to_string().contains("--cwd"));
        }
    }

    #[test]
    fn cwd_flag_is_parsed() {
        let cli = parse_args_from(["--cwd", "/work", "hi"]).unwrap();
        assert_eq!(cli.cwd.as_deref(), Some(std::path::Path::new("/work")));
        let cli = parse_args_from(["--cwd=relative/dir"]).unwrap();
        assert_eq!(
            cli.cwd.as_deref(),
            Some(std::path::Path::new("relative/dir"))
        );
        assert_eq!(parse_args_from(["hi"]).unwrap().cwd, None);
    }

    #[test]
    fn cwd_flag_requires_value() {
        assert!(parse_args_from(["--cwd"]).is_err());
    }

    #[test]
    fn version_flag_is_handled_by_clap() {
        let error = try_parse_cli(["--version"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::DisplayVersion);
    }

    #[test]
    fn max_turns_overrides_configuration() {
        let cli = parse_args_from(["--max-turns", "7", "hi"]).unwrap();
        assert_eq!(cli.max_turns, Some(7));
        let cli = parse_args_from(["--max-turns=0", "hi"]).unwrap();
        assert_eq!(cli.max_turns, Some(0));
        assert_eq!(parse_args_from(["hi"]).unwrap().max_turns, None);
        assert!(parse_args_from(["--max-turns", "-1", "hi"]).is_err());
    }

    #[test]
    fn model_uses_long_option() {
        let cli = parse_args_from(["--model", "gpt-5", "hi"]).unwrap();
        assert_eq!(cli.model.as_deref(), Some("gpt-5"));
        let cli = parse_args_from(["--model=deepseek-r1", "hi"]).unwrap();
        assert_eq!(cli.model.as_deref(), Some("deepseek-r1"));
        assert!(parse_args_from(["--model"]).is_err());
    }
}
