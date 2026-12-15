// 输入补全的打分与状态。

use super::*;

/// 可补全的内置命令。
pub(super) const BUILTIN_COMMANDS: &[&str] = &[
    "/plan", "/new", "/resume", "/compact", "/model", "/tune", "/editor", "/quit", "/exit", "/fork",
    "/lineage",
];

/// 返回内置命令的补全说明；未知命令返回空串。
pub(crate) fn command_description(name: &str) -> &'static str {
    match name {
        "/plan" => "Toggle read-only plan mode",
        "/new" => "Start a new session (current stays on disk)",
        "/resume" => "Browse and restore a previous session",
        "/compact" => "Compact context to free tokens",
        "/model" => "Switch model or open model picker",
        "/tune" => "Adjust settings or open tune dialog",
        "/editor" => "Edit input in external editor",
        "/quit" | "/exit" => "Exit toycode (alias: /quit and /exit)",
        "/fork" => "Fork a new session from here",
        "/lineage" => "Show this session's fork lineage",
        _ => "",
    }
}

/// 命令匹配打分：前缀优于子串，子串优于子序列。
pub(super) fn command_match_score(name: &str, prefix: &str) -> Option<usize> {
    let bare = name.strip_prefix('/').unwrap_or(name);
    if bare.starts_with(prefix) {
        return Some(0);
    }
    if bare.contains(prefix) {
        return Some(1);
    }
    let mut chars = bare.chars();
    for expected in prefix.chars() {
        if !chars.any(|actual| actual == expected) {
            return None;
        }
    }
    Some(2)
}

impl ViewState {
    /// 根据当前输入更新补全候选。
    pub fn update_completion(&mut self) {
        let text = self.input_text();
        let text = text.trim_start();
        if !text.starts_with('/') || text.contains(' ') || text.contains('\n') {
            self.close_completion();
            return;
        }
        let prefix = &text[1..];
        let mut matched: Vec<(usize, String)> = BUILTIN_COMMANDS
            .iter()
            .filter_map(|name| {
                command_match_score(name, prefix).map(|score| (score, (*name).to_owned()))
            })
            .collect();
        matched.sort_by_key(|(score, _)| *score);
        self.suggestions = matched.into_iter().map(|(_, name)| name).collect();
        self.suggestion_index = 0;
        self.completion_offset = 0;
        self.completion_open = !self.suggestions.is_empty();
    }

    /// 移动补全选中项。
    pub fn move_suggestion(&mut self, delta: isize) {
        if !self.completion_open || self.suggestions.is_empty() {
            return;
        }
        let len = self.suggestions.len() as isize;
        self.suggestion_index = (self.suggestion_index as isize + delta).rem_euclid(len) as usize;
        let window = MAX_COMPLETION_VISIBLE;
        if self.suggestion_index < self.completion_offset {
            self.completion_offset = self.suggestion_index;
        } else if self.suggestion_index - self.completion_offset >= window {
            self.completion_offset = self.suggestion_index + 1 - window;
        }
    }

    /// 应用当前补全项，返回是否命中。
    pub fn apply_suggestion(&mut self) -> bool {
        let Some(selected) = self.suggestions.get(self.suggestion_index).cloned() else {
            return false;
        };
        self.set_input(&format!("{selected} "));
        self.close_completion();
        true
    }

    /// 关闭补全菜单。
    pub fn close_completion(&mut self) {
        self.completion_open = false;
        self.suggestions.clear();
    }

}

