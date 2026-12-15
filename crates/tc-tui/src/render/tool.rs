// 工具调用参数与耗时的展示格式化。

use super::*;

pub(super) fn tool_title(name: &str, args: &Value) -> String {
    match name {
        "read" | "edit" | "write" => {
            let path = args
                .get("path")
                .or_else(|| args.get("file_path"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let range = if name == "read" {
                read_range(args)
            } else {
                String::new()
            };
            format!("{name} {path}{range}")
        }
        "bash" | "powershell" => {
            let command = args.get("command").and_then(Value::as_str).unwrap_or("");
            let timeout = args
                .get("timeout")
                .and_then(Value::as_u64)
                .map(|value| format!(" (timeout {value}s)"))
                .unwrap_or_default();
            format!("$ {command}{timeout}")
        }
        _ => format!("{name} {}", compact_arguments(args)),
    }
}

pub(super) fn read_range(args: &Value) -> String {
    match (
        args.get("offset").and_then(Value::as_u64),
        args.get("limit").and_then(Value::as_u64),
    ) {
        (Some(start), Some(count)) => format!(":{}-{}", start, start + count.saturating_sub(1)),
        (Some(start), None) => format!(":{start}"),
        _ => String::new(),
    }
}

pub(super) fn tool_timing(
    finished: bool,
    started_at: Option<Instant>,
    duration_ms: Option<u64>,
) -> String {
    if finished {
        format!(" Took {:.1}s", duration_ms.unwrap_or(0) as f64 / 1000.0)
    } else if let Some(start) = started_at {
        format!(" Elapsed {:.1}s", start.elapsed().as_secs_f64())
    } else {
        String::new()
    }
}

pub(super) fn compact_arguments(value: &Value) -> String {
    match value {
        Value::Object(map) => map
            .iter()
            .take(3)
            .map(|(key, value)| format!("{key}={}", compact_value(value)))
            .collect::<Vec<_>>()
            .join(" "),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub(super) fn compact_value(value: &Value) -> String {
    match value {
        Value::String(text) => {
            let short: String = text.chars().take(40).collect();
            if text.chars().count() > 40 {
                format!("\"{short}…\"")
            } else {
                format!("\"{short}\"")
            }
        }
        other => other.to_string(),
    }
}
