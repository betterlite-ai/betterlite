use crate::state::ServerState;

const CALLBACK_NAME: &str = "prometheus";

// router_cooldown_event_callback finds the PrometheusLogger in litellm._async_success_callback or litellm.callbacks
pub fn attach(state: &ServerState) {
    let lists = &state.config.sections.callback_settings;
    let listed = lists
        .callbacks
        .iter()
        .chain(&lists.success_callback)
        .any(|name| name == CALLBACK_NAME);
    if !listed {
        return;
    }
    let (Some(runtime), Some(hooks)) = (
        state.token_limits.as_ref(),
        state.callback_loggers.prometheus(),
    ) else {
        return;
    };
    runtime.cooldowns.attach_observer(hooks);
}
