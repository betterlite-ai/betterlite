pub mod batch_redis;
mod tests;

use std::sync::Arc;

use betterlite_logging::registry::error::RegistryError;

use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::state::ServerState;

// the litellm_settings.callbacks names whose LiteLLM class is a proxy hook rather than a logger
pub(crate) const HOOK_NAMES: [&str; 5] = [
    "dynamic_rate_limiter",
    "dynamic_rate_limiter_v3",
    "anthropic_cache_control_hook",
    "vector_store_pre_call_hook",
    "compression_interception",
];

type NamedHook = (String, Arc<dyn ProxyCallback>);

pub fn configured(state: &ServerState) -> Result<Vec<NamedHook>, RegistryError> {
    let mut hooks = Vec::new();
    for name in &state.config.sections.callback_settings.callbacks {
        // The resolver still needs compression in HOOK_NAMES to bypass the logger catalog.
        if HOOK_NAMES.contains(&name.as_str()) && name != "compression_interception" {
            hooks.push((name.clone(), hook_for(name, state)?));
        }
    }
    Ok(hooks)
}

// Until B8747 and B8749 supply the builders, startup must report the first missing hook.
fn hook_for(name: &str, _state: &ServerState) -> Result<Arc<dyn ProxyCallback>, RegistryError> {
    Err(RegistryError::UnavailableAdapter {
        name: name.to_owned(),
    })
}
