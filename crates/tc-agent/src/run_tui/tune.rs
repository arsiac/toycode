// 弹窗 tune 内部命令处理。

use super::*;
use super::dispatch::IdleCtx;

/// 处理弹窗发出的 tune 内部命令并统一提交。
pub(super) fn apply_tune_internal(arg: &str, ctx: &mut IdleCtx<'_>) -> Result<(), String> {
    let (provider, model_id) = (ctx.model.provider.clone(), ctx.model.id.clone());
    match arg {
        "tune-toggle" => {
            ctx.tune_state
                .toggle(&provider, &model_id, ctx.model.reasoning);
        }
        "tune-reset" => {
            ctx.tune_state.reset(&provider, &model_id);
        }
        "tune-clear-effort" => {
            ctx.tune_state.clear_effort(&provider, &model_id);
        }
        other if other.starts_with("tune-set ") => {
            let (key, value) = tune_set_arg(other).ok_or("invalid tune-set command")?;
            ctx.tune_state.set(&provider, &model_id, &key, &value)?;
        }
        other => {
            crate::tune::apply_text_command(other, &provider, &model_id, ctx.tune_state)?;
        }
    }
    commit(&mut CommitCtx {
        config: ctx.config,
        env: ctx.env,
        profile: Profile::current(),
        state: ctx.tune_state,
        overrides: ctx.overrides,
        choices: ctx.choices,
        model: ctx.model,
        tune_ui_tx: ctx.sockets.tune_ui,
        events_tx: ctx.sockets.events,
    });
    Ok(())
}

