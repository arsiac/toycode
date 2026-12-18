// 三个选择器的状态与交互。

use super::entries::entries_from_history;
use super::*;

pub(crate) struct ModelSelectorState {
    /// 已排序的全部候选。
    pub(crate) choices: Vec<ModelChoiceInfo>,
    /// 过滤后候选在 choices 中的下标。
    pub(crate) filtered: Vec<usize>,
    /// 搜索输入框，复用聊天输入框的光标行为。
    pub(crate) query: TextArea<'static>,
    /// 过滤后列表的选中位置。
    pub(crate) selected: usize,
    /// 列表滚动窗口的起始索引。
    pub(crate) offset: usize,
    /// 目录刷新状态。
    pub(crate) status: String,
}

/// 模型引用与搜索词的模糊匹配打分，越小越靠前。
fn model_match_score(choice: &ModelChoiceInfo, query: &str) -> Option<usize> {
    if query.is_empty() {
        return Some(0);
    }
    let id = choice.id.to_lowercase();
    let qualified = format!("{}/{}", choice.provider.to_lowercase(), id);
    if id == query {
        return Some(0);
    }
    if id.starts_with(query) {
        return Some(1);
    }
    if qualified.starts_with(query) {
        return Some(2);
    }
    if id.contains(query) {
        return Some(3);
    }
    let provider_name = choice
        .provider_name
        .as_deref()
        .unwrap_or_default()
        .to_lowercase();
    if qualified.contains(query) || provider_name.contains(query) {
        return Some(4);
    }
    let mut chars = qualified.chars();
    for expected in query.chars() {
        if !chars.any(|actual| actual == expected) {
            return None;
        }
    }
    Some(5)
}

impl ModelSelectorState {
    /// 按当前 → 默认 → provider → ID 排序候选。
    fn sort_choices(choices: &mut [ModelChoiceInfo]) {
        choices.sort_by(|a, b| {
            let a_key = (!a.current, !a.default, a.provider.as_str(), a.id.as_str());
            let b_key = (!b.current, !b.default, b.provider.as_str(), b.id.as_str());
            a_key.cmp(&b_key)
        });
    }

    fn new(choices: Vec<ModelChoiceInfo>, query: String, status: String) -> Self {
        let mut state = Self {
            choices,
            filtered: Vec::new(),
            query: Self::new_query(&query),
            selected: 0,
            offset: 0,
            status,
        };
        Self::sort_choices(&mut state.choices);
        state.filter();
        state
    }

    /// 替换候选并尽量保留当前选中项。
    fn update(&mut self, mut choices: Vec<ModelChoiceInfo>, status: String) {
        let selected = self
            .selected_ref()
            .map(|choice| (choice.provider.clone(), choice.id.clone()));
        Self::sort_choices(&mut choices);
        self.choices = choices;
        self.status = status;
        self.filter();
        if let Some((provider, id)) = selected
            && let Some(index) = self
                .filtered
                .iter()
                .position(|&i| self.choices[i].provider == provider && self.choices[i].id == id)
        {
            self.selected = index;
        }
    }

    /// 按当前搜索词重新过滤。
    fn filter(&mut self) {
        let query = self.query_text().trim().to_lowercase();
        let prefer_default = !query.is_empty() && "default".starts_with(&query);
        let mut matched: Vec<(usize, usize)> = self
            .choices
            .iter()
            .enumerate()
            .filter_map(|(index, choice)| {
                model_match_score(choice, &query).map(|score| {
                    (
                        if prefer_default && choice.default {
                            0
                        } else {
                            score + 1
                        },
                        index,
                    )
                })
            })
            .collect();
        matched.sort_by_key(|(score, _)| *score);
        self.filtered = matched.into_iter().map(|(_, index)| index).collect();
        self.selected = self.selected.min(self.filtered.len().saturating_sub(1));
        self.offset = self.selected.min(self.offset);
    }

    /// 构造与聊天输入框同款的搜索输入框。
    fn new_query(text: &str) -> TextArea<'static> {
        let mut textarea = TextArea::from([text.to_owned()]);
        textarea.set_cursor_line_style(Style::default());
        textarea.move_cursor(CursorMove::End);
        textarea
    }

    /// 当前搜索词。
    pub(crate) fn query_text(&self) -> &str {
        self.query.lines().first().map_or("", String::as_str)
    }

    /// 设置搜索词，光标回到末尾。
    #[cfg(test)]
    pub(crate) fn set_query(&mut self, query: String) {
        self.query = Self::new_query(&query);
        self.filter();
    }

    /// 处理搜索框编辑按键，光标可在文本中移动。
    pub(crate) fn input(&mut self, key: KeyEvent) -> bool {
        let changed = self.query.input(key);
        if changed {
            self.filter();
        }
        changed
    }

    /// 循环移动选中项。
    pub(crate) fn move_selection(&mut self, delta: isize) {
        if self.filtered.is_empty() {
            return;
        }
        let len = self.filtered.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
    }

    /// 当前选中的候选。
    pub(crate) fn selected_ref(&self) -> Option<&ModelChoiceInfo> {
        self.filtered
            .get(self.selected)
            .map(|&index| &self.choices[index])
    }
}

/// 参数弹窗的状态。
pub(crate) struct TuneSelectorState {
    /// 当前模型标识。
    pub(crate) model: String,
    /// 可编辑字段列表。
    pub(crate) fields: Vec<TuneFieldInfo>,
    /// 当前选中行。
    pub(crate) selected: usize,
    /// 正在编辑的字段，None 表示未编辑。
    pub(crate) editing: Option<TuneFieldKind>,
    /// 编辑缓冲区。
    pub(crate) buffer: String,
}

impl TuneSelectorState {
    fn new(model: String, fields: Vec<TuneFieldInfo>) -> Self {
        Self {
            model,
            fields,
            selected: 0,
            editing: None,
            buffer: String::new(),
        }
    }

    /// 更新字段快照并保留选中位置。
    fn update(&mut self, model: String, fields: Vec<TuneFieldInfo>) {
        self.model = model;
        self.fields = fields;
        self.selected = self.selected.min(self.fields.len().saturating_sub(1));
        self.editing = None;
        self.buffer.clear();
    }

    /// 当前选中字段。
    pub(crate) fn selected_field(&self) -> Option<&TuneFieldInfo> {
        self.fields.get(self.selected)
    }
}

/// 会话恢复面板的状态。
pub(crate) struct ResumeSelectorState {
    /// 按最后活动时间降序排列的候选会话。
    pub(crate) sessions: Vec<SessionPreviewInfo>,
    /// 当前选中的位置。
    pub(crate) selected: usize,
    /// 列表滚动窗口的起始索引。
    pub(crate) offset: usize,
    /// 加载状态。
    pub(crate) status: String,
    /// 打开抽屉前的滚动位置，关闭时恢复。
    pub(crate) saved_scroll: ScrollState,
}

impl ResumeSelectorState {
    fn new(
        mut sessions: Vec<SessionPreviewInfo>,
        status: String,
        saved_scroll: ScrollState,
    ) -> Self {
        sessions.sort_by(|a, b| {
            b.last_activity_ms
                .cmp(&a.last_activity_ms)
                .then_with(|| b.id.cmp(&a.id))
        });
        Self {
            sessions,
            selected: 0,
            offset: 0,
            status,
            saved_scroll,
        }
    }

    /// 循环移动选中项并让滚动窗口跟随。
    pub(crate) fn move_selection(&mut self, delta: isize) {
        if self.sessions.is_empty() {
            return;
        }
        let len = self.sessions.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
        let window = MAX_SESSION_VISIBLE;
        if self.selected < self.offset {
            self.offset = self.selected;
        } else if self.selected - self.offset >= window {
            self.offset = self.selected + 1 - window;
        }
    }

    /// 当前选中的会话。
    pub(crate) fn selected_ref(&self) -> Option<&SessionPreviewInfo> {
        self.sessions.get(self.selected)
    }
}

impl ViewState {
    /// 应用产品层发来的模型选择器消息。
    pub fn apply_model_ui(&mut self, message: ModelUi) {
        match message {
            ModelUi::Open {
                choices,
                search,
                status,
            } => {
                self.close_completion();
                self.model_selector = Some(ModelSelectorState::new(choices, search, status));
            }
            ModelUi::Update { choices, status } => {
                if let Some(selector) = self.model_selector.as_mut() {
                    selector.update(choices, status);
                }
            }
        }
    }

    /// 关闭模型选择器。
    pub fn close_model_selector(&mut self) {
        self.model_selector = None;
    }

    /// 应用产品层发来的会话恢复抽屉消息。
    pub fn apply_resume_ui(&mut self, message: ResumeUi) {
        match message {
            ResumeUi::Open { sessions, status } => {
                self.invalidate_history();
                self.close_completion();
                self.close_model_selector();
                let saved_scroll = self.scroll;
                self.resume_selector =
                    Some(ResumeSelectorState::new(sessions, status, saved_scroll));
                self.preview_entries = None;
            }
            ResumeUi::Preview { messages } => {
                if self.resume_selector.is_none() {
                    return;
                }
                self.invalidate_history();
                let (entries, _) = entries_from_history(messages, self.show_thinking);
                self.preview_entries = Some(entries);
                self.scroll = ScrollState::Follow;
                self.scroll_offset = 0;
            }
        }
    }

    /// 关闭会话恢复抽屉，恢复原来的历史画面。
    pub fn close_resume_selector(&mut self) {
        if let Some(selector) = self.resume_selector.take() {
            self.invalidate_history();
            self.preview_entries = None;
            self.scroll = selector.saved_scroll;
        }
    }

    /// 应用产品层发来的参数弹窗消息。
    pub fn apply_tune_ui(&mut self, message: TuneUi) {
        match message {
            TuneUi::Open { model, fields } => {
                self.close_completion();
                self.close_model_selector();
                self.close_resume_selector();
                self.tune_selector = Some(TuneSelectorState::new(model, fields));
            }
            TuneUi::Update { model, fields } => {
                if let Some(selector) = self.tune_selector.as_mut() {
                    selector.update(model, fields);
                }
            }
        }
    }

    /// 关闭参数弹窗。
    pub fn close_tune_selector(&mut self) {
        self.tune_selector = None;
    }
}
