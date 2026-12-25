use std::sync::Arc;

use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_guardrails::aporia_guardrail::Settings;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_registry::callback::CallbackScoping;
use betterlite_server_guardrails::guardrail_dispatch::callback::LiveCallback;
use betterlite_server_guardrails::guardrail_dispatch::prompt_vendors::aporia::legacy;

use super::error::BuildError;
use super::legacy_settings;
use crate::state::ServerState;

// the aporia_prompt_injection arm: AporiaGuardrail() takes no params, so the key and base come from APORIO_API_KEY and APORIO_API_BASE
pub fn build(state: &ServerState) -> Result<Arc<LiveCallback>, BuildError> {
    let ports = state.shared.guardrails.classes.ports();
    let settings =
        Settings::resolve(None, None, &state.shared.environment).map_err(BuildError::Aporia)?;
    // get_supported_event_hooks of AporiaGuardrail, which its __init__ hands to CustomGuardrail
    let base = GuardrailBase::new(
        legacy_settings(
            None,
            vec![
                GuardrailEventHooks::DuringCall,
                GuardrailEventHooks::PostCall,
            ],
            None,
            false,
        ),
        ports.strict_modes,
    )?;
    let live = legacy(settings, state.shared.client.client.clone(), base.clone());
    Ok(Arc::new(ports.live_callback(
        live,
        base,
        CallbackScoping::default(),
    )))
}
