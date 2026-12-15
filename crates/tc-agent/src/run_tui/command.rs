// 命令解析：值对象与 parse_command。

use super::*;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Command {
    /// /model [arg]；空 arg = 打开选择器。
    Model { arg: String },
    /// /model-select provider/model
    ModelSelect { spec: String },
    /// /tune [arg]；空 arg = 打开弹窗；含 tune-toggle/reset/clear-effort/tune-set。
    Tune { arg: String },
    /// /resume
    Resume,
    /// /resume-preview <id>
    ResumePreview { id: String },
    /// /resume-select <id>
    ResumeSelect { id: String },
    /// lineage / compact（handle_session_command 域）
    Session { name: String },
    /// quit|exit / plan / new / editor / fork（handle_tui_command 域）
    Tui { name: String },
    /// 运行中 Ctrl+C/Esc 转发的中断。
    Interrupt,
    /// 未识别命令，保留原文供 hint。
    Unknown { raw: String },
}

/// 分发结果：主循环据此决定 continue / break。
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Flow {
    /// 已消费，继续主循环。
    Continue,
    /// 退出。
    Quit,
    /// 运行中不支持，发 hint 后继续。
    Rejected(String),
    /// 未识别命令。
    Unknown,
}

/// 把命令字符串解析为值对象；解析顺序与三条分发链现状对齐。
pub(super) fn parse_command(s: &str) -> Command {
    if let Some(arg) = model_arg(s) {
        return Command::Model {
            arg: arg.to_owned(),
        };
    }
    if let Some(spec) = s.strip_prefix("model-select ") {
        return Command::ModelSelect {
            spec: spec.trim().to_owned(),
        };
    }
    if let Some(arg) = tune_arg(s) {
        return Command::Tune {
            arg: arg.to_owned(),
        };
    }
    match s {
        "resume" => return Command::Resume,
        "lineage" | "compact" => return Command::Session { name: s.to_owned() },
        "quit" | "exit" => {
            return Command::Tui {
                name: "quit".to_owned(),
            };
        }
        "plan" | "new" | "fork" => return Command::Tui { name: s.to_owned() },
        "interrupt" => return Command::Interrupt,
        _ => {}
    }
    if s == "editor" || s.starts_with("editor ") {
        return Command::Tui {
            name: "editor".to_owned(),
        };
    }
    if let Some(id) = s.strip_prefix("resume-preview ") {
        return Command::ResumePreview {
            id: id.trim().to_owned(),
        };
    }
    if let Some(id) = s.strip_prefix("resume-select ") {
        return Command::ResumeSelect {
            id: id.trim().to_owned(),
        };
    }
    Command::Unknown { raw: s.to_owned() }
}
