//! `/model` 命令解析、选择器交互与运行时模型切换。

use super::runtime_from_choice;
use tc_ai::{LlmProvider, Model};
use tc_config;
use tc_core::AgentEvent;
use tc_tui::{ModelChoiceInfo, ModelUi};
use tokio::sync::mpsc;
use tracing::info;

/// 从 TUI 命令中提取 `/model` 的参数；非 model 命令返回 None。
pub(crate) fn model_arg(command: &str) -> Option<&str> {
    let rest = command.strip_prefix("model")?;
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        Some(rest.trim())
    } else {
        None
    }
}

/// 把目录转换为 TUI 选择器候选。
pub(crate) fn model_infos(
    choices: &[tc_config::ModelChoice],
    current: &Model,
) -> Vec<ModelChoiceInfo> {
    choices
        .iter()
        .map(|choice| ModelChoiceInfo {
            provider: choice.provider.clone(),
            provider_name: choice.provider_name.clone(),
            id: choice.model.id.clone(),
            default: choice.default,
            current: choice.provider == current.provider && choice.model.id == current.id,
        })
        .collect()
}

/// 打开（或刷新）TUI 覆盖式模型选择器。
pub(crate) fn open_model_selector(
    choices: &[tc_config::ModelChoice],
    model: &Model,
    search: &str,
    status: &str,
    model_ui_tx: &mpsc::UnboundedSender<ModelUi>,
) {
    let _ = model_ui_tx.send(ModelUi::Open {
        choices: model_infos(choices, model),
        search: search.to_owned(),
        status: status.to_owned(),
    });
}

/// 记录切换后实际生效的模型参数。
fn log_model_switched(model: &Model, provider: &LlmProvider) {
    info!(
        provider = %model.provider,
        model = %model.id,
        context_window = model.context_window,
        max_tokens = model.max_output_tokens,
        max_retries = provider.max_retries(),
        reasoning = model.reasoning,
        reasoning_effort = ?model.reasoning_effort,
        "model switched"
    );
}

/// `/model` 命令的借用视图，收口长参数。
pub(crate) struct ModelCmdCtx<'a> {
    pub(crate) choices: &'a mut Vec<tc_config::ModelChoice>,
    pub(crate) provider: &'a mut LlmProvider,
    pub(crate) model: &'a mut Model,
    pub(crate) model_ui_tx: &'a mpsc::UnboundedSender<ModelUi>,
    pub(crate) info_tx: &'a mpsc::UnboundedSender<String>,
    pub(crate) notice_tx: &'a mpsc::UnboundedSender<String>,
    pub(crate) events: &'a mpsc::UnboundedSender<AgentEvent>,
}

/// 执行 TUI 的 `/model`：无参数或未命中时打开选择器，命中时切换模型。
pub(crate) async fn apply_model_command(
    arg: &str,
    ctx: &mut ModelCmdCtx<'_>,
) -> Option<tc_config::ModelSelection> {
    let arg = arg.trim();
    if arg.is_empty() {
        open_model_selector(ctx.choices, ctx.model, "", "", ctx.model_ui_tx);
        return None;
    }
    let choice = tc_config::find_model_choice(ctx.choices, arg).ok().cloned();
    match choice {
        Some(choice) => match runtime_from_choice(&choice) {
            Ok((next_provider, next_model)) => {
                *ctx.provider = next_provider;
                *ctx.model = next_model;
                log_model_switched(ctx.model, ctx.provider);
                let _ = ctx.info_tx.send(format!(
                    "model switched to {}/{}",
                    choice.provider, choice.model.id
                ));
                let _ = ctx.events.send(AgentEvent::ModelSwitched {
                    model: format!("{}/{}", ctx.model.provider, ctx.model.id),
                });
                Some(tc_config::ModelSelection {
                    provider: choice.provider.clone(),
                    model: choice.model.id.clone(),
                })
            }
            Err(error) => {
                let _ = ctx.notice_tx.send(error.to_string());
                None
            }
        },
        None => {
            open_model_selector(ctx.choices, ctx.model, arg, "", ctx.model_ui_tx);
            None
        }
    }
}

/// 切换模型并同步页脚。
pub(crate) fn select_model_runtime(
    spec: &str,
    choices: &[tc_config::ModelChoice],
    provider: &mut LlmProvider,
    model: &mut Model,
    info_tx: &mpsc::UnboundedSender<String>,
    notice_tx: &mpsc::UnboundedSender<String>,
    events: &mpsc::UnboundedSender<AgentEvent>,
) -> Option<tc_config::ModelSelection> {
    match tc_config::find_model_choice(choices, spec) {
        Ok(choice) => match runtime_from_choice(choice) {
            Ok((next_provider, next_model)) => {
                *provider = next_provider;
                *model = next_model;
                log_model_switched(model, provider);
                let _ = info_tx.send(format!(
                    "model switched to {}/{}",
                    choice.provider, choice.model.id
                ));
                let _ = events.send(AgentEvent::ModelSwitched {
                    model: format!("{}/{}", model.provider, model.id),
                });
                Some(tc_config::ModelSelection {
                    provider: choice.provider.clone(),
                    model: choice.model.id.clone(),
                })
            }
            Err(error) => {
                let _ = notice_tx.send(error.to_string());
                None
            }
        },
        Err(error) => {
            let _ = notice_tx.send(error.to_string());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::testing::test_choice;

    #[test]
    fn model_arg_extracts_only_model_command() {
        assert_eq!(model_arg("model"), Some(""));
        assert_eq!(model_arg("model gpt-4o"), Some("gpt-4o"));
        assert_eq!(model_arg("models"), None);
        assert_eq!(model_arg("new"), None);
    }

    #[tokio::test]
    async fn apply_model_command_opens_selector_and_switches() {
        let mut choices = vec![
            test_choice("a", "one", Some("k1")),
            test_choice("b", "two", Some("k2")),
        ];
        let (mut provider, mut model) = runtime_from_choice(&choices[0]).unwrap();
        let (model_ui_tx, mut model_ui_rx) = mpsc::unbounded_channel();
        let (info_tx, mut info_rx) = mpsc::unbounded_channel();
        let (notice_tx, mut notice_rx) = mpsc::unbounded_channel();
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        assert!(
            apply_model_command(
                "",
                &mut ModelCmdCtx {
                    choices: &mut choices,
                    provider: &mut provider,
                    model: &mut model,
                    model_ui_tx: &model_ui_tx,
                    info_tx: &info_tx,
                    notice_tx: &notice_tx,
                    events: &events_tx,
                },
            )
            .await
            .is_none()
        );
        let ModelUi::Open {
            choices: open_choices,
            search,
            ..
        } = model_ui_rx.recv().await.unwrap();
        assert_eq!(open_choices.len(), 2);
        assert!(open_choices.iter().any(|choice| choice.current));
        assert!(search.is_empty());
        assert!(notice_rx.try_recv().is_err());
        assert!(events_rx.try_recv().is_err());

        assert_eq!(
            apply_model_command(
                "b/two",
                &mut ModelCmdCtx {
                    choices: &mut choices,
                    provider: &mut provider,
                    model: &mut model,
                    model_ui_tx: &model_ui_tx,
                    info_tx: &info_tx,
                    notice_tx: &notice_tx,
                    events: &events_tx,
                },
            )
            .await,
            Some(tc_config::ModelSelection {
                provider: "b".to_owned(),
                model: "two".to_owned(),
            })
        );
        assert_eq!(model.id, "two");
        assert_eq!(model.provider, "b");
        assert!(
            info_rx
                .recv()
                .await
                .unwrap()
                .contains("model switched to b/two")
        );
        assert!(notice_rx.try_recv().is_err());
        assert!(matches!(
            events_rx.try_recv().unwrap(),
            AgentEvent::ModelSwitched { model } if model == "b/two"
        ));

        assert!(
            apply_model_command(
                "missing",
                &mut ModelCmdCtx {
                    choices: &mut choices,
                    provider: &mut provider,
                    model: &mut model,
                    model_ui_tx: &model_ui_tx,
                    info_tx: &info_tx,
                    notice_tx: &notice_tx,
                    events: &events_tx,
                },
            )
            .await
            .is_none()
        );
        let ModelUi::Open { search, .. } = model_ui_rx.recv().await.unwrap();
        assert_eq!(search, "missing");
    }
}
