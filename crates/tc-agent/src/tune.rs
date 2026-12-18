//! 参数调整：指令覆盖状态、字段快照与覆盖全量重建。

use tc_ai::Model;
use tc_config::{
    self, Config, Env, ModelChoice, ModelOverride, OverrideSource, Profile, apply_overrides,
};
use tc_core::AgentEvent;
use tc_tui::{TuneFieldInfo, TuneFieldKind, TuneUi};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::context::DEFAULT_RESERVE_TOKENS;

/// 合并 Config 与 Params 层为生效覆盖切片。
pub(crate) fn effective_for_config(config: &Config, state: &TuneState) -> Vec<ModelOverride> {
    // override.toml 可能由用户手改，provider 不存在的条目告警但不影响启动。
    for item in state.overrides() {
        if !config.providers.contains_key(&item.provider) {
            warn!(
                provider = %item.provider,
                model = %item.model,
                "params override provider not found, ignored"
            );
        }
    }
    tc_config::effective_overrides(&config.overrides, state.overrides())
}

/// 指令覆盖的运行时状态，独占 Params 层。
#[derive(Clone)]
pub(crate) struct TuneState {
    overrides: Vec<ModelOverride>,
}

impl TuneState {
    /// 从 override.toml 加载 Params 层。
    pub(crate) fn load(profile: Profile, env: &Env) -> Self {
        Self {
            overrides: tc_config::load_overrides(profile, env),
        }
    }

    /// 返回 Params 层覆盖切片。
    pub(crate) fn overrides(&self) -> &[ModelOverride] {
        &self.overrides
    }

    /// 设置单个字段，未写入字段保持 None。
    // 返回用于回显的确认文本，非法输入返回错误说明。
    pub(crate) fn set(
        &mut self,
        provider: &str,
        model_id: &str,
        key: &str,
        raw: &str,
    ) -> Result<String, String> {
        let entry = self.entry_mut(provider, model_id);
        match key {
            "context_window" => {
                let value: u32 = raw
                    .parse()
                    .map_err(|_| "context_window must be a positive integer".to_owned())?;
                if value == 0 {
                    return Err("context_window must be greater than zero".to_owned());
                }
                if (value as u64) < DEFAULT_RESERVE_TOKENS {
                    warn!(
                        context_window = value,
                        reserve = DEFAULT_RESERVE_TOKENS,
                        "context_window is below reserve, little output room remains"
                    );
                }
                entry.context_window = Some(value);
            }
            "max_tokens" => {
                let value: u32 = raw
                    .parse()
                    .map_err(|_| "max_tokens must be a positive integer".to_owned())?;
                if value == 0 {
                    return Err("max_tokens must be greater than zero".to_owned());
                }
                entry.max_tokens = Some(value);
            }
            "reasoning" => match raw {
                "true" => entry.reasoning = Some(true),
                "false" => entry.reasoning = Some(false),
                _ => return Err("reasoning must be true or false".to_owned()),
            },
            "reasoning_effort" => entry.reasoning_effort = Some(raw.to_owned()),
            _ => return Err(format!("unknown key: {key}")),
        }
        Ok(format!("{key} = {raw}"))
    }

    /// 切换当前模型的思考开关。
    pub(crate) fn toggle(&mut self, provider: &str, model_id: &str, current: bool) -> String {
        let next = !current;
        self.entry_mut(provider, model_id).reasoning = Some(next);
        format!("reasoning = {next}")
    }

    /// 清空当前模型的思考等级，使其回落继承值。
    pub(crate) fn clear_effort(&mut self, provider: &str, model_id: &str) -> String {
        self.entry_mut(provider, model_id).reasoning_effort = Some(String::new());
        "reasoning_effort cleared".to_owned()
    }

    /// 删除当前模型的全部指令覆盖。
    pub(crate) fn reset(&mut self, provider: &str, model_id: &str) -> String {
        self.overrides
            .retain(|item| !(item.provider == provider && item.model == model_id));
        format!("override reset for {provider}/{model_id}")
    }

    /// 持久化 Params 层到 override.toml。
    pub(crate) fn save(&self, profile: Profile, env: &Env) {
        tc_config::save_overrides(profile, env, &self.overrides);
    }

    /// 获取或创建当前模型的 Params 条目。
    fn entry_mut(&mut self, provider: &str, model_id: &str) -> &mut ModelOverride {
        if let Some(index) = self
            .overrides
            .iter()
            .position(|item| item.provider == provider && item.model == model_id)
        {
            return &mut self.overrides[index];
        }
        self.overrides.push(ModelOverride {
            provider: provider.to_owned(),
            model: model_id.to_owned(),
            source: OverrideSource::Params,
            context_window: None,
            max_tokens: None,
            reasoning: None,
            reasoning_effort: None,
        });
        self.overrides
            .last_mut()
            .expect("override entry just pushed")
    }
}

/// 从纯 base 全量重建全部候选的生效模型。
// reset 后旧覆盖自然消失，不会残留。
pub(crate) fn apply_all_overrides(choices: &mut [ModelChoice], overrides: &[ModelOverride]) {
    for choice in choices.iter_mut() {
        choice.model = choice.base_model.clone();
        apply_overrides(overrides, &choice.provider, &mut choice.model);
    }
}

/// 计算弹窗字段快照，包含当前值与来源标签。
pub(crate) fn field_infos(
    model: &tc_ai::Model,
    config_overrides: &[ModelOverride],
    cmd_overrides: &[ModelOverride],
) -> Vec<TuneFieldInfo> {
    let merged = tc_config::effective_overrides(config_overrides, cmd_overrides);
    let values = [
        (
            TuneFieldKind::ContextWindow,
            "context_window",
            model.context_window.to_string(),
        ),
        (
            TuneFieldKind::MaxTokens,
            "max_tokens",
            model.max_output_tokens.to_string(),
        ),
        (
            TuneFieldKind::Reasoning,
            "reasoning",
            model.reasoning.to_string(),
        ),
        (
            TuneFieldKind::ReasoningEffort,
            "reasoning_effort",
            model
                .reasoning_effort
                .clone()
                .unwrap_or_else(|| "(inherit)".to_owned()),
        ),
    ];
    let mut fields: Vec<TuneFieldInfo> = values
        .into_iter()
        .map(|(kind, label, value)| TuneFieldInfo {
            kind,
            label: label.to_owned(),
            source: field_source(&merged, &model.provider, &model.id, kind).to_owned(),
            value,
        })
        .collect();
    fields.push(TuneFieldInfo {
        kind: TuneFieldKind::Reset,
        label: "reset to defaults".to_owned(),
        value: String::new(),
        source: String::new(),
    });
    fields
}

/// 判断单个字段的覆盖来源。
// Params 优先于 Config，无覆盖则为 inherited。
fn field_source(
    overrides: &[ModelOverride],
    provider: &str,
    model_id: &str,
    kind: TuneFieldKind,
) -> &'static str {
    let is_set = |item: &ModelOverride| match kind {
        TuneFieldKind::ContextWindow => item.context_window.is_some(),
        TuneFieldKind::MaxTokens => item.max_tokens.is_some(),
        TuneFieldKind::Reasoning => item.reasoning.is_some(),
        TuneFieldKind::ReasoningEffort => item.reasoning_effort.is_some(),
        TuneFieldKind::Reset => false,
    };
    overrides
        .iter()
        .filter(|item| item.provider == provider && item.model == model_id && is_set(item))
        .map(|item| item.source)
        .max()
        .map(|source| match source {
            OverrideSource::Params => "cmd",
            OverrideSource::Config => "cfg",
        })
        .unwrap_or("inherited")
}

/// 从命令中提取 `/tune` 的参数；非 tune 命令返回 None。
// 兼容 tune-set/tune-toggle/tune-reset 等内部命令。
pub(crate) fn tune_arg(command: &str) -> Option<&str> {
    if command.starts_with("tune-") {
        return Some(command);
    }
    let rest = command.strip_prefix("tune")?;
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        Some(rest.trim())
    } else {
        None
    }
}

/// 解析 `tune-set key=value` 形式的内部命令。
pub(crate) fn tune_set_arg(command: &str) -> Option<(String, String)> {
    let rest = command.strip_prefix("tune-set ")?;
    let (key, value) = rest.trim().split_once('=')?;
    Some((key.trim().to_owned(), value.trim().to_owned()))
}

/// 文本后备：执行 `/tune key=value` 或 `/tune reset`。
// 返回供回显的确认文本。
pub(crate) fn apply_text_command(
    args: &str,
    provider: &str,
    model_id: &str,
    state: &mut TuneState,
) -> Result<String, String> {
    let args = args.trim();
    if args == "reset" {
        return Ok(state.reset(provider, model_id));
    }
    // 先全部校验并暂存，任一项非法则整体失败且原状态不变。
    let mut staged = state.clone();
    let mut messages = Vec::new();
    for token in args.split_whitespace() {
        let (key, value) = token
            .split_once('=')
            .ok_or_else(|| "usage: /tune <key>=<value> [...] | reset".to_owned())?;
        messages.push(staged.set(provider, model_id, key.trim(), value.trim())?);
    }
    if messages.is_empty() {
        return Err("usage: /tune <key>=<value> [...] | reset".to_owned());
    }
    *state = staged;
    Ok(messages.join(" "))
}

/// 提交一次参数变更的借用视图，收口长参数。
pub(crate) struct CommitCtx<'a> {
    pub(crate) config: &'a Config,
    pub(crate) env: &'a Env,
    pub(crate) profile: Profile,
    pub(crate) state: &'a TuneState,
    pub(crate) overrides: &'a mut Vec<ModelOverride>,
    pub(crate) choices: &'a mut [ModelChoice],
    pub(crate) model: &'a mut Model,
    pub(crate) tune_ui_tx: &'a mpsc::UnboundedSender<TuneUi>,
    pub(crate) events_tx: &'a mpsc::UnboundedSender<AgentEvent>,
}

/// 提交一次参数变更后的全量刷新：重建、持久化、同步页脚与弹窗。
// 从 base 重建保证 reset 能回落到继承值，不留旧覆盖。
pub(crate) fn commit(ctx: &mut CommitCtx<'_>) {
    *ctx.overrides = effective_for_config(ctx.config, ctx.state);
    apply_all_overrides(ctx.choices, ctx.overrides);
    if let Some(choice) = ctx
        .choices
        .iter()
        .find(|item| item.provider == ctx.model.provider && item.model.id == ctx.model.id)
    {
        ctx.model.context_window = choice.model.context_window;
        ctx.model.max_output_tokens = choice.model.max_tokens;
        ctx.model.reasoning = choice.model.reasoning;
        ctx.model.reasoning_effort = choice.model.reasoning_effort.clone();
    }
    ctx.state.save(ctx.profile, ctx.env);
    info!(
        provider = %ctx.model.provider,
        model = %ctx.model.id,
        context_window = ctx.model.context_window,
        max_tokens = ctx.model.max_output_tokens,
        reasoning = ctx.model.reasoning,
        reasoning_effort = ?ctx.model.reasoning_effort,
        "tune applied"
    );
    let _ = ctx.events_tx.send(AgentEvent::ModelSwitched {
        model: format!("{}/{}", ctx.model.provider, ctx.model.id),
    });
    let _ = ctx.tune_ui_tx.send(TuneUi::Update {
        model: format!("{}/{}", ctx.model.provider, ctx.model.id),
        fields: field_infos(ctx.model, &ctx.config.overrides, ctx.state.overrides()),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> Env {
        Env::default()
    }

    #[test]
    fn tune_arg_recognizes_commands() {
        assert_eq!(tune_arg("tune"), Some(""));
        assert_eq!(
            tune_arg("tune context_window=100"),
            Some("context_window=100")
        );
        assert_eq!(tune_arg("tune-toggle"), Some("tune-toggle"));
        assert_eq!(tune_arg("tunes"), None);
    }

    #[test]
    fn tune_set_arg_splits_key_and_value() {
        assert_eq!(
            tune_set_arg("tune-set context_window=200000"),
            Some(("context_window".to_owned(), "200000".to_owned()))
        );
        assert_eq!(tune_set_arg("tune-toggle"), None);
    }

    #[test]
    fn set_validates_values() {
        let mut state = TuneState::load(Profile::Dev, &env());
        assert!(state.set("p", "m", "context_window", "200000").is_ok());
        assert!(state.set("p", "m", "context_window", "0").is_err());
        assert!(state.set("p", "m", "reasoning", "yes").is_err());
        assert!(state.set("p", "m", "unknown", "1").is_err());
        assert!(state.set("p", "m", "reasoning_effort", "high").is_ok());
    }

    #[test]
    fn set_accepts_max_tokens_and_rejects_invalid() {
        let mut state = TuneState::load(Profile::Dev, &env());
        assert!(state.set("p", "m", "max_tokens", "32768").is_ok());
        assert_eq!(state.overrides()[0].max_tokens, Some(32768));
        assert!(state.set("p", "m", "max_tokens", "0").is_err());
        assert!(state.set("p", "m", "max_tokens", "abc").is_err());
    }

    #[test]
    fn set_accepts_context_window_below_reserve() {
        let mut state = TuneState::load(Profile::Dev, &env());
        assert!(state.set("p", "m", "context_window", "1024").is_ok());
        assert_eq!(
            state.overrides()[0].context_window,
            Some(1024),
            "small window is allowed with a warning"
        );
    }

    #[test]
    fn text_command_sets_multiple_keys_and_is_atomic() {
        let mut state = TuneState::load(Profile::Dev, &env());
        let message = apply_text_command(
            "context_window=200000 reasoning_effort=low",
            "p",
            "m",
            &mut state,
        )
        .unwrap();
        assert!(message.contains("context_window = 200000"));
        assert!(message.contains("reasoning_effort = low"));
        assert_eq!(state.overrides().len(), 1);
        assert_eq!(state.overrides()[0].context_window, Some(200000));
        assert_eq!(
            state.overrides()[0].reasoning_effort.as_deref(),
            Some("low")
        );

        let before = state.clone();
        assert!(
            apply_text_command("reasoning=true context_window=bad", "p", "m", &mut state).is_err()
        );
        assert_eq!(state.overrides(), before.overrides(), "no partial mutation");
    }

    #[test]
    fn reset_removes_current_model_override() {
        let mut state = TuneState::load(Profile::Dev, &env());
        state.set("p", "m", "context_window", "200000").unwrap();
        state.set("p", "other", "reasoning", "false").unwrap();
        assert_eq!(state.overrides().len(), 2);
        state.reset("p", "m");
        assert_eq!(state.overrides().len(), 1);
        assert_eq!(state.overrides()[0].model, "other");
    }

    #[test]
    fn field_infos_includes_max_tokens() {
        let mut model = Model::new("m", "p");
        model.max_output_tokens = 24576;
        let fields = field_infos(&model, &[], &[]);
        let field = fields
            .iter()
            .find(|field| field.kind == TuneFieldKind::MaxTokens)
            .expect("max_tokens field exists");
        assert_eq!(field.label, "max_tokens");
        assert_eq!(field.value, "24576");
        assert_eq!(field.source, "inherited");
    }

    #[test]
    fn commit_syncs_max_output_tokens() {
        use tc_config::ModelEntry;

        let root = std::env::temp_dir().join(format!(
            "toycode-tune-commit-{}-{}",
            std::process::id(),
            "max-tokens"
        ));
        let _ = std::fs::create_dir_all(&root);
        let env = Env {
            cwd: Some(root.clone()),
            ..Env::default()
        };
        let config = Config {
            agent: tc_config::AgentConfig::default(),
            defaults: tc_config::DefaultConfig::default(),
            logging: tc_config::LoggingConfig::default(),
            session: tc_config::SessionConfig::default(),
            display: tc_config::DisplayConfig::default(),
            tools: tc_config::ToolsConfig::default(),
            overrides: vec![ModelOverride {
                provider: "p".to_owned(),
                model: "m".to_owned(),
                source: OverrideSource::Config,
                context_window: None,
                max_tokens: Some(8192),
                reasoning: None,
                reasoning_effort: None,
            }],
            providers: std::collections::BTreeMap::new(),
        };
        let state = TuneState::load(Profile::Dev, &env);
        let mut overrides = Vec::new();
        let base = ModelEntry {
            id: "m".to_owned(),
            context_window: 128000,
            max_tokens: 16384,
            reasoning: true,
            reasoning_effort: None,
            cache: tc_ai::CacheConfig {
                cache_retention: tc_ai::CacheRetention::Short,
                supports_long_cache_retention: false,
                prompt_cache_key_mode: tc_ai::PromptCacheKeyMode::Auto,
                session_affinity: tc_ai::SessionAffinity::Auto,
                session_affinity_format: tc_ai::SessionAffinityFormat::Auto,
                supports_explicit_prompt_cache_mode: false,
            },
        };
        let mut choices = vec![tc_config::ModelChoice {
            provider: "p".to_owned(),
            provider_name: Some("p".to_owned()),
            kind: "openai-completions".to_owned(),
            base_url: "http://x".to_owned(),
            timeout: 30,
            max_retries: 2,
            api_key: None,
            default: false,
            base_model: base.clone(),
            model: base,
        }];
        let mut model = Model::new("m", "p");
        let (tune_ui_tx, _tune_ui_rx) = mpsc::unbounded_channel();
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        commit(&mut CommitCtx {
            config: &config,
            env: &env,
            profile: Profile::Dev,
            state: &state,
            overrides: &mut overrides,
            choices: &mut choices,
            model: &mut model,
            tune_ui_tx: &tune_ui_tx,
            events_tx: &events_tx,
        });
        assert_eq!(model.max_output_tokens, 8192);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn field_source_prefers_params_over_config() {
        let config = ModelOverride {
            provider: "p".to_owned(),
            model: "m".to_owned(),
            source: OverrideSource::Config,
            context_window: Some(100000),
            max_tokens: Some(16384),
            reasoning: None,
            reasoning_effort: None,
        };
        let cmd = ModelOverride {
            provider: "p".to_owned(),
            model: "m".to_owned(),
            source: OverrideSource::Params,
            context_window: None,
            max_tokens: None,
            reasoning: Some(false),
            reasoning_effort: Some(String::new()),
        };
        let merged = tc_config::effective_overrides(&[config], &[cmd]);
        assert_eq!(
            field_source(&merged, "p", "m", TuneFieldKind::ContextWindow),
            "cfg"
        );
        assert_eq!(
            field_source(&merged, "p", "m", TuneFieldKind::Reasoning),
            "cmd"
        );
        assert_eq!(
            field_source(&merged, "p", "m", TuneFieldKind::ReasoningEffort),
            "cmd"
        );
        assert_eq!(
            field_source(&merged, "p", "other", TuneFieldKind::Reasoning),
            "inherited"
        );
    }

    #[test]
    fn apply_all_overrides_is_reversible() {
        use tc_config::ModelEntry;
        let base = ModelEntry {
            id: "m".to_owned(),
            context_window: 128000,
            max_tokens: 16384,
            reasoning: true,
            reasoning_effort: Some("low".to_owned()),
            cache: tc_ai::CacheConfig {
                cache_retention: tc_ai::CacheRetention::Short,
                supports_long_cache_retention: false,
                prompt_cache_key_mode: tc_ai::PromptCacheKeyMode::Auto,
                session_affinity: tc_ai::SessionAffinity::Auto,
                session_affinity_format: tc_ai::SessionAffinityFormat::Auto,
                supports_explicit_prompt_cache_mode: false,
            },
        };
        let mut choices = vec![tc_config::ModelChoice {
            provider: "p".to_owned(),
            provider_name: Some("p".to_owned()),
            kind: "openai-completions".to_owned(),
            base_url: "http://x".to_owned(),
            timeout: 30,
            max_retries: 2,
            api_key: None,
            default: false,
            base_model: base.clone(),
            model: base.clone(),
        }];
        let cmd = ModelOverride {
            provider: "p".to_owned(),
            model: "m".to_owned(),
            source: OverrideSource::Params,
            context_window: Some(200000),
            max_tokens: Some(32768),
            reasoning: Some(false),
            reasoning_effort: Some(String::new()),
        };
        apply_all_overrides(&mut choices, &[cmd]);
        assert_eq!(choices[0].model.context_window, 200000);
        assert_eq!(choices[0].model.max_tokens, 32768);
        assert!(!choices[0].model.reasoning);
        assert_eq!(choices[0].model.reasoning_effort, None);

        apply_all_overrides(&mut choices, &[]);
        assert_eq!(choices[0].model, base, "reset must restore base");
    }

    #[test]
    fn rediscovered_model_receives_overrides() {
        use tc_config::ModelEntry;
        // 模拟启动期发现失败、会话中重新加入的纯 base 模型。
        let base = ModelEntry {
            id: "late".to_owned(),
            context_window: 128000,
            max_tokens: 16384,
            reasoning: true,
            reasoning_effort: None,
            cache: tc_ai::CacheConfig {
                cache_retention: tc_ai::CacheRetention::Short,
                supports_long_cache_retention: false,
                prompt_cache_key_mode: tc_ai::PromptCacheKeyMode::Auto,
                session_affinity: tc_ai::SessionAffinity::Auto,
                session_affinity_format: tc_ai::SessionAffinityFormat::Auto,
                supports_explicit_prompt_cache_mode: false,
            },
        };
        let mut choices = vec![tc_config::ModelChoice {
            provider: "p".to_owned(),
            provider_name: Some("p".to_owned()),
            kind: "openai-completions".to_owned(),
            base_url: "http://x".to_owned(),
            timeout: 30,
            max_retries: 2,
            api_key: None,
            default: false,
            base_model: base.clone(),
            model: base.clone(),
        }];
        assert_eq!(
            choices[0].model, choices[0].base_model,
            "discovered is pure base"
        );
        let config_override = ModelOverride {
            provider: "p".to_owned(),
            model: "late".to_owned(),
            source: OverrideSource::Config,
            context_window: Some(64000),
            max_tokens: Some(8192),
            reasoning: None,
            reasoning_effort: None,
        };
        apply_all_overrides(&mut choices, &[config_override]);
        assert_eq!(choices[0].model.context_window, 64000, "override applied");
        assert_eq!(choices[0].model.max_tokens, 8192, "override applied");
        assert!(choices[0].model.reasoning, "unset field keeps base");
    }
}
