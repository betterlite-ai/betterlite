mod tests;

use std::sync::Arc;

use betterlite_logging::registry::error::RegistryError;

use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::state::ServerState;

// the litellm_settings.callbacks names whose LiteLLM class is a proxy hook rather than a logger
const HOOK_NAMES: [&str; 5] = [
    "dynamic_rate_limiter",
    "dynamic_rate_limiter_v3",
    "anthropic_cache_control_hook",
    "vector_store_pre_call_hook",
    "compression_interception",
];

pub fn configured(
    state: &ServerState,
) -> Result<Vec<(String, Arc<dyn ProxyCallback>)>, RegistryError> {
    let mut hooks = Vec::new();
    for name in &state.config.sections.callback_settings.callbacks {
        if HOOK_NAMES.contains(&name.as_str()) {
            hooks.push((name.clone(), hook_for(name, state)?));
        }
    }
    Ok(hooks)
}

// B8747 builds anthropic_cache_control_hook and B8749 the dynamic rate limiters; until then each name stops startup
fn hook_for(name: &str, _state: &ServerState) -> Result<Arc<dyn ProxyCallback>, RegistryError> {
    Err(RegistryError::UnavailableAdapter {
        name: name.to_owned(),
    })
}
