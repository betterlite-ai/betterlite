use std::convert::Infallible;

use betterlite_openai::small_chat_hosts::json_is_truthy;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;

// a stored litellm_settings row replaces the config value per call, and gpt_transformation's `if not` makes a stored "false" reorder too
#[must_use]
pub(crate) fn system_messages_first(overrides: &RuntimeOverrides, startup: bool) -> bool {
    overrides.current("openai_system_messages_first", &startup, |stored| {
        Ok::<bool, Infallible>(json_is_truthy(stored))
    })
}
